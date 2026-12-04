//! Canonical scheduling constraint types, HTTP/version constants, direct-attach ticket
//! schemas, and validation logic shared across the control plane, worker, SDK, CLI, and
//! benchmark harnesses.
//!
//! All types in this module are pure Rust data structures with zero external serialization
//! dependencies so every tier can share one source of truth for defaults, bounds, field
//! names, and validation rules.

use core::fmt;
use core::str::FromStr;

use crate::{BINARY_VERSION, BINARY_VERSION_TAG, MIN_DISK_MIB, MIN_RAM_MIB, MIN_VCPU_MILLIS};

/// HTTP header carrying the sender's monotonic `vN` binary version tag (e.g. `"v1"`).
pub const X_RVISOR_BINARY_VERSION_HEADER: &str = "X-Rvisor-Binary-Version";

/// Query parameter name carrying a direct interactive attach ticket.
pub const ATTACH_TICKET_QUERY_PARAM: &str = "ticket";

/// HTTP path of the version metadata endpoint.
pub const VERSION_ENDPOINT_PATH: &str = "/v1/version";

/// Prefix required for [`AttachTicketResponse::fallback_attach_url`].
pub const SANDBOXES_PATH_PREFIX: &str = "/v1/sandboxes/";

/// Maximum byte length of a logical region name (e.g. `"us-west"`, `"eu-west"`).
pub const MAX_REGION_NAME_LEN: usize = 32;

/// Maximum number of CPU capability flags allowed in [`JobSchedulingConstraints::cpu_caps`].
pub const MAX_CPU_CAPS: usize = 64;

/// Maximum byte length of a single CPU capability flag or CPU class identifier.
pub const MAX_CPU_TOKEN_LEN: usize = 64;

/// Required hexadecimal character length of an attach `session_id` (128-bit ID).
pub const ATTACH_SESSION_ID_HEX_LEN: usize = 32;

/// Canonical wire/JSON field names for scheduling constraints, version metadata,
/// and direct interactive attach tickets.
pub mod fields {
    pub const BINARY_VERSION: &str = "binary_version";
    pub const BINARY_VERSION_TAG: &str = "binary_version_tag";

    pub const ARCH: &str = "arch";
    pub const OS: &str = "os";
    pub const CPU_CAPS: &str = "cpu_caps";
    pub const CPU_PERF: &str = "cpu_perf";
    pub const CPU_CLASS: &str = "cpu_class";
    pub const GPU: &str = "gpu";
    pub const GPU_KIND: &str = "kind";
    pub const GPU_COUNT: &str = "count";
    pub const REGION: &str = "region";
    pub const VCPUS: &str = "vcpus";
    pub const VCPUS_LIMIT: &str = "vcpus_limit";
    pub const RAM_MIB: &str = "ram_mib";
    pub const RAM_MIB_LIMIT: &str = "ram_mib_limit";
    pub const DISK_MIB: &str = "disk_mib";
    pub const SENSITIVE: &str = "sensitive";

    pub const ATTACH_KIND: &str = "kind";
    pub const ATTACH_OFFSET: &str = "offset";
    pub const ATTACH_KILL_ON_CLOSE: &str = "kill_on_close";
    pub const ATTACH_TICKET: &str = "ticket";
    pub const ATTACH_TARGET_ADDR: &str = "target_addr";
    pub const ATTACH_TARGET_KIND: &str = "target_kind";
    pub const ATTACH_SESSION_ID: &str = "session_id";
    pub const ATTACH_EXPIRES_AT_UNIX_MS: &str = "expires_at_unix_ms";
    pub const ATTACH_FALLBACK_ATTACH_URL: &str = "fallback_attach_url";
}

/// Binary version payload returned by [`VERSION_ENDPOINT_PATH`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct VersionInfo {
    pub binary_version: u64,
    pub binary_version_tag: &'static str,
}

impl VersionInfo {
    /// Return the current workspace binary version metadata.
    pub const fn current() -> Self {
        Self {
            binary_version: BINARY_VERSION,
            binary_version_tag: BINARY_VERSION_TAG,
        }
    }
}

/// Validation and parsing errors for scheduling constraints and attach tickets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConstraintError {
    /// Unrecognized guest CPU architecture string.
    InvalidArch(String),
    /// Unrecognized guest operating system string.
    InvalidOs(String),
    /// Unrecognized interactive attach kind string.
    InvalidAttachKind(String),
    /// Unrecognized interactive attach target kind string.
    InvalidAttachTargetKind(String),
    /// Requested vCPU millicores are below [`MIN_VCPU_MILLIS`].
    VcpuBelowMinimum { requested: u32, min: u32 },
    /// vCPU limit is less than requested vCPUs.
    VcpuLimitBelowRequested { requested: u32, limit: u32 },
    /// Floating-point vCPU value is NaN, infinite, non-positive, or out of range.
    InvalidVcpuValue,
    /// Requested RAM in MiB is below [`MIN_RAM_MIB`].
    RamBelowMinimum { requested: u64, min: u64 },
    /// RAM limit is less than requested RAM.
    RamLimitBelowRequested { requested: u64, limit: u64 },
    /// Requested root disk size in MiB is below [`MIN_DISK_MIB`].
    DiskBelowMinimum { requested: u64, min: u64 },
    /// `sensitive` sandboxes cannot burst (`limit > requested` on vCPU or RAM).
    SensitiveCannotBurst,
    /// GPU kind string is empty, exceeds 16 bytes, or contains non-graphic/whitespace characters.
    InvalidGpuKind(String),
    /// GPU count must be at least 1.
    InvalidGpuCount(u16),
    /// Logical region name is empty, too long, or contains invalid characters.
    InvalidRegionName(String),
    /// Too many CPU capability flags were specified.
    TooManyCpuCaps { count: usize, max: usize },
    /// A CPU capability flag is empty, too long, or contains invalid characters.
    InvalidCpuCap(String),
    /// A CPU capability flag was specified more than once.
    DuplicateCpuCap(String),
    /// CPU class name is empty, too long, or contains invalid characters.
    InvalidCpuClass(String),
    /// Normalized CPU performance score is zero, NaN, infinite, non-positive, or out of range.
    InvalidCpuPerf,
    /// An [`AttachTicketResponse`] field failed validation.
    InvalidAttachTicket(&'static str),
}

impl fmt::Display for ConstraintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArch(s) => write!(f, "invalid guest architecture: {s:?}"),
            Self::InvalidOs(s) => write!(f, "invalid guest OS: {s:?}"),
            Self::InvalidAttachKind(s) => write!(f, "invalid attach kind: {s:?}"),
            Self::InvalidAttachTargetKind(s) => write!(f, "invalid attach target kind: {s:?}"),
            Self::VcpuBelowMinimum { requested, min } => {
                write!(f, "vcpu request {requested}m is below minimum {min}m")
            }
            Self::VcpuLimitBelowRequested { requested, limit } => {
                write!(f, "vcpu limit {limit}m is below requested {requested}m")
            }
            Self::InvalidVcpuValue => {
                write!(f, "vcpu value must be finite, positive, and within range")
            }
            Self::RamBelowMinimum { requested, min } => {
                write!(f, "ram request {requested} MiB is below minimum {min} MiB")
            }
            Self::RamLimitBelowRequested { requested, limit } => {
                write!(
                    f,
                    "ram limit {limit} MiB is below requested {requested} MiB"
                )
            }
            Self::DiskBelowMinimum { requested, min } => {
                write!(f, "disk request {requested} MiB is below minimum {min} MiB")
            }
            Self::SensitiveCannotBurst => {
                write!(
                    f,
                    "sensitive sandboxes cannot burst (vcpu and ram limits must equal requested)"
                )
            }
            Self::InvalidGpuKind(s) => write!(
                f,
                "gpu.kind must contain 1 to 16 ASCII graphic bytes: {s:?}"
            ),
            Self::InvalidGpuCount(n) => write!(f, "invalid gpu count: {n} (must be >= 1)"),
            Self::InvalidRegionName(s) => write!(f, "invalid logical region name: {s:?}"),
            Self::TooManyCpuCaps { count, max } => {
                write!(f, "too many cpu_caps: {count} exceeds maximum {max}")
            }
            Self::InvalidCpuCap(s) => write!(f, "invalid cpu capability: {s:?}"),
            Self::DuplicateCpuCap(s) => write!(f, "duplicate cpu capability: {s:?}"),
            Self::InvalidCpuClass(s) => write!(f, "invalid cpu class: {s:?}"),
            Self::InvalidCpuPerf => {
                write!(
                    f,
                    "cpu_perf score must be finite, strictly positive, and within range"
                )
            }
            Self::InvalidAttachTicket(msg) => write!(f, "invalid attach ticket: {msg}"),
        }
    }
}

impl std::error::Error for ConstraintError {}

/// Target guest CPU architecture.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum GuestArch {
    X86_64,
    Aarch64,
}

impl GuestArch {
    /// Canonical lowercase wire string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    /// Parse from canonical wire string (`"x86_64"` or `"aarch64"`).
    pub fn parse(s: &str) -> Result<Self, ConstraintError> {
        match s {
            "x86_64" => Ok(Self::X86_64),
            "aarch64" => Ok(Self::Aarch64),
            _ => Err(ConstraintError::InvalidArch(s.to_owned())),
        }
    }
}

impl fmt::Display for GuestArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GuestArch {
    type Err = ConstraintError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Target guest operating system.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum GuestOs {
    #[default]
    Linux,
}

impl GuestOs {
    /// Canonical lowercase wire string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
        }
    }

    /// Parse from canonical wire string (`"linux"`).
    pub fn parse(s: &str) -> Result<Self, ConstraintError> {
        match s {
            "linux" => Ok(Self::Linux),
            _ => Err(ConstraintError::InvalidOs(s.to_owned())),
        }
    }
}

impl fmt::Display for GuestOs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GuestOs {
    type Err = ConstraintError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Requested (guaranteed) and limit (burst ceiling) resource allocation.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ResourceRange<T> {
    pub requested: T,
    pub limit: T,
}

impl<T> ResourceRange<T> {
    /// Construct a non-bursting range where `requested == limit`.
    pub const fn fixed(v: T) -> Self
    where
        T: Copy,
    {
        Self {
            requested: v,
            limit: v,
        }
    }

    /// Construct a range with explicit `requested` and `limit` bounds.
    pub const fn burstable(requested: T, limit: T) -> Self {
        Self { requested, limit }
    }

    /// Return `true` when `limit > requested`.
    pub fn is_burstable(&self) -> bool
    where
        T: PartialOrd,
    {
        self.limit > self.requested
    }
}

/// GPU device requirement for scheduling.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct GpuRequirement {
    pub kind: String,
    pub count: u16,
}

impl GpuRequirement {
    /// Validate that `kind` contains 1 to 16 ASCII graphic bytes (no whitespace) and `count >= 1`.
    pub fn validate(&self) -> Result<(), ConstraintError> {
        if crate::GpuKind::new(&self.kind).is_err() {
            return Err(ConstraintError::InvalidGpuKind(self.kind.clone()));
        }
        if self.count < 1 {
            return Err(ConstraintError::InvalidGpuCount(self.count));
        }
        Ok(())
    }
}

/// Validate a logical region identifier (e.g. `"us-west"`, `"latam"`, `"eu-west"`, `"jp-east"`).
///
/// Must be non-empty, at most [`MAX_REGION_NAME_LEN`] bytes, composed only of lowercase ASCII
/// alphanumerics and `'-'`, and neither start nor end with `'-'`.
pub fn validate_region_name(s: &str) -> Result<(), ConstraintError> {
    if s.is_empty()
        || s.len() > MAX_REGION_NAME_LEN
        || s.starts_with('-')
        || s.ends_with('-')
        || !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(ConstraintError::InvalidRegionName(s.to_owned()));
    }
    Ok(())
}

/// Validated logical region name wrapper.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct LogicalRegion(String);

impl LogicalRegion {
    /// Validate and construct a [`LogicalRegion`].
    pub fn parse(s: impl Into<String>) -> Result<Self, ConstraintError> {
        let s = s.into();
        validate_region_name(&s)?;
        Ok(Self(s))
    }

    /// Return the region name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LogicalRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for LogicalRegion {
    type Err = ConstraintError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Convert a floating-point vCPU count (e.g. `0.125`, `2.5`) into millicores (`125`, `2500`).
///
/// Rejects NaN, infinity, non-positive values, values that round to `0` millicores, and values
/// overflowing `u32`.
pub fn vcpus_f32_to_millis(vcpus: f32) -> Result<u32, ConstraintError> {
    if !vcpus.is_finite() || vcpus <= 0.0 {
        return Err(ConstraintError::InvalidVcpuValue);
    }
    let scaled = (f64::from(vcpus) * 1000.0).round();
    if scaled < 1.0 || scaled > f64::from(u32::MAX) {
        return Err(ConstraintError::InvalidVcpuValue);
    }
    Ok(scaled as u32)
}

/// Convert a normalized Machine Registry CPU performance score (e.g. `1.50`) into hundredths
/// (`150`).
///
/// Rejects NaN, infinity, non-positive values (`<= 0.0`), values that round to `0`, and values
/// overflowing `u32`.
pub fn from_f32_score(score: f32) -> Result<u32, ConstraintError> {
    if !score.is_finite() || score <= 0.0 {
        return Err(ConstraintError::InvalidCpuPerf);
    }
    let scaled = (f64::from(score) * 100.0).round();
    if scaled < 1.0 || scaled > f64::from(u32::MAX) {
        return Err(ConstraintError::InvalidCpuPerf);
    }
    Ok(scaled as u32)
}

fn is_valid_cpu_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_CPU_TOKEN_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Canonical scheduling constraints and resource bounds for a job/sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobSchedulingConstraints {
    pub arch: Option<GuestArch>,
    pub os: GuestOs,
    pub cpu_caps: Vec<String>,
    /// Normalized Machine Registry CPU performance score in hundredths (e.g. `150` = `1.50`).
    pub cpu_perf: Option<u32>,
    /// CPU microarchitecture class (e.g. `"zen5"`, `"graviton4"`).
    pub cpu_class: Option<String>,
    pub gpu: Option<GpuRequirement>,
    pub region: Option<String>,
    pub vcpus_millis: ResourceRange<u32>,
    pub ram_mib: ResourceRange<u64>,
    pub disk_mib: u64,
    pub sensitive: bool,
}

impl Default for JobSchedulingConstraints {
    fn default() -> Self {
        Self {
            arch: None,
            os: GuestOs::Linux,
            cpu_caps: Vec::new(),
            cpu_perf: None,
            cpu_class: None,
            gpu: None,
            region: None,
            vcpus_millis: ResourceRange::fixed(MIN_VCPU_MILLIS),
            ram_mib: ResourceRange::fixed(u64::from(MIN_RAM_MIB)),
            disk_mib: MIN_DISK_MIB,
            sensitive: false,
        }
    }
}

impl JobSchedulingConstraints {
    /// Convert a floating-point vCPU count into millicores. See [`vcpus_f32_to_millis`].
    pub fn vcpus_f32_to_millis(vcpus: f32) -> Result<u32, ConstraintError> {
        vcpus_f32_to_millis(vcpus)
    }

    /// Convert a floating-point Machine Registry score into hundredths. See [`from_f32_score`].
    pub fn from_f32_score(score: f32) -> Result<u32, ConstraintError> {
        from_f32_score(score)
    }

    /// Validate all resource bounds, burst rules, and optional placement constraints.
    pub fn validate(&self) -> Result<(), ConstraintError> {
        if self.vcpus_millis.requested < MIN_VCPU_MILLIS {
            return Err(ConstraintError::VcpuBelowMinimum {
                requested: self.vcpus_millis.requested,
                min: MIN_VCPU_MILLIS,
            });
        }
        if self.vcpus_millis.limit < self.vcpus_millis.requested {
            return Err(ConstraintError::VcpuLimitBelowRequested {
                requested: self.vcpus_millis.requested,
                limit: self.vcpus_millis.limit,
            });
        }

        let min_ram = u64::from(MIN_RAM_MIB);
        if self.ram_mib.requested < min_ram {
            return Err(ConstraintError::RamBelowMinimum {
                requested: self.ram_mib.requested,
                min: min_ram,
            });
        }
        if self.ram_mib.limit < self.ram_mib.requested {
            return Err(ConstraintError::RamLimitBelowRequested {
                requested: self.ram_mib.requested,
                limit: self.ram_mib.limit,
            });
        }

        if self.disk_mib < MIN_DISK_MIB {
            return Err(ConstraintError::DiskBelowMinimum {
                requested: self.disk_mib,
                min: MIN_DISK_MIB,
            });
        }

        if self.sensitive && (self.vcpus_millis.is_burstable() || self.ram_mib.is_burstable()) {
            return Err(ConstraintError::SensitiveCannotBurst);
        }

        if let Some(gpu) = &self.gpu {
            gpu.validate()?;
        }

        if let Some(region) = &self.region {
            validate_region_name(region)?;
        }

        if self.cpu_caps.len() > MAX_CPU_CAPS {
            return Err(ConstraintError::TooManyCpuCaps {
                count: self.cpu_caps.len(),
                max: MAX_CPU_CAPS,
            });
        }
        for (idx, cap) in self.cpu_caps.iter().enumerate() {
            if !is_valid_cpu_token(cap) {
                return Err(ConstraintError::InvalidCpuCap(cap.clone()));
            }
            if self.cpu_caps[..idx].iter().any(|prev| prev == cap) {
                return Err(ConstraintError::DuplicateCpuCap(cap.clone()));
            }
        }

        if let Some(cpu_class) = &self.cpu_class
            && !is_valid_cpu_token(cpu_class)
        {
            return Err(ConstraintError::InvalidCpuClass(cpu_class.clone()));
        }

        if let Some(cpu_perf) = self.cpu_perf
            && cpu_perf == 0
        {
            return Err(ConstraintError::InvalidCpuPerf);
        }

        Ok(())
    }
}

/// Interactive attach session kind.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum AttachKind {
    Pty,
    Exec,
}

impl AttachKind {
    /// Canonical lowercase wire string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pty => "pty",
            Self::Exec => "exec",
        }
    }

    /// Parse from canonical wire string (`"pty"` or `"exec"`).
    pub fn parse(s: &str) -> Result<Self, ConstraintError> {
        match s {
            "pty" => Ok(Self::Pty),
            "exec" => Ok(Self::Exec),
            _ => Err(ConstraintError::InvalidAttachKind(s.to_owned())),
        }
    }
}

impl fmt::Display for AttachKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AttachKind {
    type Err = ConstraintError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Network hop targeted by a direct interactive attach ticket.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum AttachTargetKind {
    Worker,
    Edge,
}

impl AttachTargetKind {
    /// Canonical lowercase wire string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Edge => "edge",
        }
    }

    /// Parse from canonical wire string (`"worker"` or `"edge"`).
    pub fn parse(s: &str) -> Result<Self, ConstraintError> {
        match s {
            "worker" => Ok(Self::Worker),
            "edge" => Ok(Self::Edge),
            _ => Err(ConstraintError::InvalidAttachTargetKind(s.to_owned())),
        }
    }
}

impl fmt::Display for AttachTargetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AttachTargetKind {
    type Err = ConstraintError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Request payload for minting a direct interactive attach ticket.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct AttachTicketRequest {
    pub kind: AttachKind,
    pub offset: u64,
    pub kill_on_close: bool,
}

/// Response payload containing a direct interactive attach ticket and fallback path.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct AttachTicketResponse {
    pub ticket: String,
    pub target_addr: String,
    pub target_kind: AttachTargetKind,
    pub session_id: String,
    pub expires_at_unix_ms: u64,
    pub fallback_attach_url: String,
}

impl AttachTicketResponse {
    /// Validate required fields on an attach ticket response:
    /// - `ticket` and `target_addr` are non-empty ASCII graphic strings
    /// - `session_id` is a 32-character hexadecimal string
    /// - `fallback_attach_url` starts with [`SANDBOXES_PATH_PREFIX`] (`"/v1/sandboxes/"`)
    pub fn validate(&self) -> Result<(), ConstraintError> {
        if self.ticket.is_empty() || !self.ticket.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ConstraintError::InvalidAttachTicket(
                "ticket must be non-empty ASCII graphic",
            ));
        }
        if self.target_addr.is_empty() || !self.target_addr.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ConstraintError::InvalidAttachTicket(
                "target_addr must be non-empty ASCII graphic",
            ));
        }
        if self.session_id.len() != ATTACH_SESSION_ID_HEX_LEN
            || !self.session_id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(ConstraintError::InvalidAttachTicket(
                "session_id must be a 32-character hex string",
            ));
        }
        if !self.fallback_attach_url.starts_with(SANDBOXES_PATH_PREFIX) {
            return Err(ConstraintError::InvalidAttachTicket(
                "fallback_attach_url must start with \"/v1/sandboxes/\"",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_info_matches_crate_constants() {
        let info = VersionInfo::current();
        assert_eq!(info.binary_version, BINARY_VERSION);
        assert_eq!(info.binary_version_tag, BINARY_VERSION_TAG);
        assert_eq!(X_RVISOR_BINARY_VERSION_HEADER, "X-Rvisor-Binary-Version");
        assert_eq!(ATTACH_TICKET_QUERY_PARAM, "ticket");
        assert_eq!(VERSION_ENDPOINT_PATH, "/v1/version");
    }

    #[test]
    fn default_constraints_match_spec_and_validate() {
        let c = JobSchedulingConstraints::default();
        assert_eq!(c.arch, None);
        assert_eq!(c.os, GuestOs::Linux);
        assert!(c.cpu_caps.is_empty());
        assert_eq!(c.cpu_perf, None);
        assert_eq!(c.cpu_class, None);
        assert_eq!(c.gpu, None);
        assert_eq!(c.region, None);
        assert_eq!(c.vcpus_millis, ResourceRange::fixed(125));
        assert!(!c.vcpus_millis.is_burstable());
        assert_eq!(c.ram_mib, ResourceRange::fixed(256));
        assert!(!c.ram_mib.is_burstable());
        assert_eq!(c.disk_mib, 10_240);
        assert!(!c.sensitive);
        assert_eq!(c.validate(), Ok(()));
    }

    #[test]
    fn guest_arch_and_os_roundtrip_and_reject_invalid() {
        assert_eq!(GuestArch::X86_64.as_str(), "x86_64");
        assert_eq!(GuestArch::Aarch64.as_str(), "aarch64");
        assert_eq!(GuestArch::parse("x86_64"), Ok(GuestArch::X86_64));
        assert_eq!(GuestArch::parse("aarch64"), Ok(GuestArch::Aarch64));
        assert_eq!("x86_64".parse::<GuestArch>(), Ok(GuestArch::X86_64));
        assert_eq!(
            GuestArch::parse("arm64"),
            Err(ConstraintError::InvalidArch("arm64".into()))
        );
        assert_eq!(
            GuestArch::parse("X86_64"),
            Err(ConstraintError::InvalidArch("X86_64".into()))
        );

        assert_eq!(GuestOs::Linux.as_str(), "linux");
        assert_eq!(GuestOs::parse("linux"), Ok(GuestOs::Linux));
        assert_eq!("linux".parse::<GuestOs>(), Ok(GuestOs::Linux));
        assert_eq!(
            GuestOs::parse("windows"),
            Err(ConstraintError::InvalidOs("windows".into()))
        );
    }

    #[test]
    fn vcpus_f32_to_millis_conversions_and_rejections() {
        assert_eq!(vcpus_f32_to_millis(0.125), Ok(125));
        assert_eq!(JobSchedulingConstraints::vcpus_f32_to_millis(1.5), Ok(1500));
        assert_eq!(vcpus_f32_to_millis(4.0), Ok(4000));
        assert_eq!(vcpus_f32_to_millis(0.001), Ok(1));

        for bad in [
            0.0,
            -0.5,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            0.0001,
            f32::MAX,
        ] {
            assert_eq!(
                vcpus_f32_to_millis(bad),
                Err(ConstraintError::InvalidVcpuValue),
                "expected error for vcpus={bad:?}"
            );
        }
    }

    #[test]
    fn from_f32_score_conversions_and_rejections() {
        assert_eq!(from_f32_score(1.50), Ok(150));
        assert_eq!(JobSchedulingConstraints::from_f32_score(1.0), Ok(100));
        assert_eq!(from_f32_score(0.01), Ok(1));

        for bad in [
            0.0,
            -1.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            0.001,
            f32::MAX,
        ] {
            assert_eq!(
                from_f32_score(bad),
                Err(ConstraintError::InvalidCpuPerf),
                "expected error for score={bad:?}"
            );
        }
    }

    #[test]
    fn resource_bounds_and_burst_validation() {
        let mut c = JobSchedulingConstraints {
            vcpus_millis: ResourceRange::burstable(125, 2000),
            ram_mib: ResourceRange::burstable(256, 4096),
            disk_mib: 20_480,
            ..Default::default()
        };
        assert!(c.vcpus_millis.is_burstable());
        assert!(c.ram_mib.is_burstable());
        assert_eq!(c.validate(), Ok(()));

        // vCPU below minimum
        c.vcpus_millis = ResourceRange::fixed(100);
        assert_eq!(
            c.validate(),
            Err(ConstraintError::VcpuBelowMinimum {
                requested: 100,
                min: MIN_VCPU_MILLIS,
            })
        );

        // vCPU limit < requested
        c.vcpus_millis = ResourceRange::burstable(500, 250);
        assert_eq!(
            c.validate(),
            Err(ConstraintError::VcpuLimitBelowRequested {
                requested: 500,
                limit: 250,
            })
        );
        c.vcpus_millis = ResourceRange::fixed(500);

        // RAM below minimum
        c.ram_mib = ResourceRange::fixed(128);
        assert_eq!(
            c.validate(),
            Err(ConstraintError::RamBelowMinimum {
                requested: 128,
                min: u64::from(MIN_RAM_MIB),
            })
        );

        // RAM limit < requested
        c.ram_mib = ResourceRange::burstable(512, 256);
        assert_eq!(
            c.validate(),
            Err(ConstraintError::RamLimitBelowRequested {
                requested: 512,
                limit: 256,
            })
        );
        c.ram_mib = ResourceRange::fixed(512);

        // Disk below minimum
        c.disk_mib = 1024;
        assert_eq!(
            c.validate(),
            Err(ConstraintError::DiskBelowMinimum {
                requested: 1024,
                min: MIN_DISK_MIB,
            })
        );
    }

    #[test]
    fn sensitive_rejects_vcpu_or_ram_bursting() {
        let mut c = JobSchedulingConstraints {
            sensitive: true,
            ..Default::default()
        };
        assert_eq!(c.validate(), Ok(()));

        c.vcpus_millis = ResourceRange::burstable(250, 500);
        assert_eq!(c.validate(), Err(ConstraintError::SensitiveCannotBurst));

        c.vcpus_millis = ResourceRange::fixed(250);
        c.ram_mib = ResourceRange::burstable(512, 1024);
        assert_eq!(c.validate(), Err(ConstraintError::SensitiveCannotBurst));

        c.ram_mib = ResourceRange::fixed(512);
        assert_eq!(c.validate(), Ok(()));
    }

    #[test]
    fn region_gpu_cpu_caps_class_and_perf_validation() {
        for good in ["us-west", "latam", "eu-west", "jp-east", "a", "region-1"] {
            assert_eq!(validate_region_name(good), Ok(()));
            assert_eq!(
                LogicalRegion::parse(good).map(|r| r.as_str().to_owned()),
                Ok(good.into())
            );
        }
        let too_long = "a".repeat(MAX_REGION_NAME_LEN + 1);
        for bad in [
            "",
            "US-WEST",
            "us_west",
            "us west",
            "-us-west",
            "us-west-",
            too_long.as_str(),
        ] {
            assert_eq!(
                validate_region_name(bad),
                Err(ConstraintError::InvalidRegionName(bad.into())),
                "expected invalid region for {bad:?}"
            );
        }

        // GPU
        let valid_gpu = GpuRequirement {
            kind: "h100-sxm".into(),
            count: 2,
        };
        assert_eq!(valid_gpu.validate(), Ok(()));
        assert_eq!(
            GpuRequirement {
                kind: String::new(),
                count: 1,
            }
            .validate(),
            Err(ConstraintError::InvalidGpuKind(String::new()))
        );
        assert_eq!(
            GpuRequirement {
                kind: "h100 sxm".into(),
                count: 1,
            }
            .validate(),
            Err(ConstraintError::InvalidGpuKind("h100 sxm".into()))
        );
        assert_eq!(
            GpuRequirement {
                kind: "h100".into(),
                count: 0,
            }
            .validate(),
            Err(ConstraintError::InvalidGpuCount(0))
        );

        // Full valid constraints
        let mut c = JobSchedulingConstraints {
            arch: Some(GuestArch::X86_64),
            cpu_caps: vec!["avx512f".into(), "aes-ni".into(), "sse4_2".into()],
            cpu_perf: Some(150),
            cpu_class: Some("zen5".into()),
            gpu: Some(valid_gpu),
            region: Some("us-west".into()),
            ..Default::default()
        };
        assert_eq!(c.validate(), Ok(()));

        // Duplicate cpu_caps
        c.cpu_caps.push("avx512f".into());
        assert_eq!(
            c.validate(),
            Err(ConstraintError::DuplicateCpuCap("avx512f".into()))
        );
        c.cpu_caps.pop();

        // Invalid cpu_cap
        c.cpu_caps.push("bad cap".into());
        assert_eq!(
            c.validate(),
            Err(ConstraintError::InvalidCpuCap("bad cap".into()))
        );
        c.cpu_caps.pop();

        // Too many cpu_caps
        c.cpu_caps = (0..=MAX_CPU_CAPS).map(|i| format!("cap{i}")).collect();
        assert_eq!(
            c.validate(),
            Err(ConstraintError::TooManyCpuCaps {
                count: MAX_CPU_CAPS + 1,
                max: MAX_CPU_CAPS,
            })
        );
        c.cpu_caps.clear();

        // Invalid cpu_class
        c.cpu_class = Some(String::new());
        assert_eq!(
            c.validate(),
            Err(ConstraintError::InvalidCpuClass(String::new()))
        );
        c.cpu_class = Some("graviton4".into());

        // Zero cpu_perf
        c.cpu_perf = Some(0);
        assert_eq!(c.validate(), Err(ConstraintError::InvalidCpuPerf));
    }

    #[test]
    fn attach_ticket_types_and_validation() {
        assert_eq!(AttachKind::Pty.as_str(), "pty");
        assert_eq!(AttachKind::Exec.as_str(), "exec");
        assert_eq!(AttachKind::parse("pty"), Ok(AttachKind::Pty));
        assert_eq!(AttachKind::parse("exec"), Ok(AttachKind::Exec));
        assert_eq!(
            AttachKind::parse("ssh"),
            Err(ConstraintError::InvalidAttachKind("ssh".into()))
        );

        assert_eq!(AttachTargetKind::Worker.as_str(), "worker");
        assert_eq!(AttachTargetKind::Edge.as_str(), "edge");
        assert_eq!(
            AttachTargetKind::parse("worker"),
            Ok(AttachTargetKind::Worker)
        );
        assert_eq!(AttachTargetKind::parse("edge"), Ok(AttachTargetKind::Edge));
        assert_eq!(
            AttachTargetKind::parse("api"),
            Err(ConstraintError::InvalidAttachTargetKind("api".into()))
        );

        let req = AttachTicketRequest {
            kind: AttachKind::Pty,
            offset: 0,
            kill_on_close: false,
        };
        assert_eq!(req.kind, AttachKind::Pty);

        let valid_resp = AttachTicketResponse {
            ticket: "tok_abc123".into(),
            target_addr: "10.0.0.5:9443".into(),
            target_kind: AttachTargetKind::Worker,
            session_id: "0123456789abcdef0123456789abcdef".into(),
            expires_at_unix_ms: 1_700_000_060_000,
            fallback_attach_url: "/v1/sandboxes/sb_123/attach".into(),
        };
        assert_eq!(valid_resp.validate(), Ok(()));

        let mut bad = valid_resp.clone();
        bad.ticket = String::new();
        assert!(matches!(
            bad.validate(),
            Err(ConstraintError::InvalidAttachTicket(_))
        ));

        let mut bad = valid_resp.clone();
        bad.target_addr = "10.0.0.5:9443 bad".into();
        assert!(matches!(
            bad.validate(),
            Err(ConstraintError::InvalidAttachTicket(_))
        ));

        let mut bad = valid_resp.clone();
        bad.session_id = "0123456789abcdef".into();
        assert!(matches!(
            bad.validate(),
            Err(ConstraintError::InvalidAttachTicket(_))
        ));

        let mut bad = valid_resp.clone();
        bad.session_id = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz".into();
        assert!(matches!(
            bad.validate(),
            Err(ConstraintError::InvalidAttachTicket(_))
        ));

        let mut bad = valid_resp;
        bad.fallback_attach_url = "/v2/sandboxes/sb_123/attach".into();
        assert!(matches!(
            bad.validate(),
            Err(ConstraintError::InvalidAttachTicket(_))
        ));
    }
}
