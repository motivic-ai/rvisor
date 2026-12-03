//! Immutable worker AMI manifest metadata and launch-to-join boot hillclimbing telemetry.

use std::collections::BTreeSet;
use std::fmt;

use sha2::{Digest as _, Sha256};

use crate::registry::{ARCH_AARCH64, ARCH_X86_64, MachineRegistry};
use crate::version::{BinaryVersion, VersionRolloutWindow};

/// What a host image provides beyond its kernel and sysctls, as a bit set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct HostFeatures(u32);

impl HostFeatures {
    pub const NONE: Self = Self(0);
    /// `/dev/userfaultfd` belongs to the Vivid monitor's group: the image has the files in
    /// `host/vivid/` installed.
    pub const VIVID_USERFAULTFD: Self = Self(1 << 0);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The feature a manifest file names, exactly as spelled here.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "vivid-userfaultfd" => Some(Self::VIVID_USERFAULTFD),
            _ => None,
        }
    }
}

const USERFAULTFD_SYSCTL: &str = "vm.unprivileged_userfaultfd";

/// Immutable metadata for a baked worker machine image (AMI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmiManifest {
    /// Cloud image identifier (for example `"ami-0a1b2c3d4e5f67890"` or GCP image URI).
    pub ami_id: String,
    /// Target deployment region (for example `"us-west"` or `"eu-west"`).
    pub region: String,
    /// Target CPU architecture (`"x86_64"` or `"aarch64"`).
    pub arch: String,
    /// Baked Linux kernel release string (for example `"6.12.18-rvisor"`).
    pub kernel_version: String,
    /// Monotonic `vN` version of the baked `rvisor-worker` binary.
    pub worker_version: BinaryVersion,
    /// Monotonic `vN` version of the baked `rvisor-warden` binary.
    pub warden_version: BinaryVersion,
    /// SHA-256 digest of the immutable squashfs/ext4 rootfs image.
    pub rootfs_sha256: [u8; 32],
    /// Ordered kernel boot parameters baked into the image.
    pub kernel_cmdline: Vec<String>,
    /// Key-value `sysctl` tuning profile applied during early boot.
    pub sysctl_profile: Vec<(String, String)>,
    /// SHA-256 digest of the frozen [`MachineRegistry`] baked into this AMI.
    pub registry_digest: [u8; 32],
    /// Host features the image carries.
    pub host_features: HostFeatures,
}

impl AmiManifest {
    /// Deterministic SHA-256 digest covering all manifest fields.
    ///
    /// `kernel_cmdline` preserves order (kernel parameter order can be significant), while
    /// `sysctl_profile` is canonicalized in sorted `(key, value)` order so semantically identical
    /// sysctl maps produce identical digests.
    pub fn manifest_digest(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"rvisor-infra-ami/ami-manifest/v2\0");
        update_len_prefixed_str(&mut hasher, &self.ami_id);
        update_len_prefixed_str(&mut hasher, &self.region);
        update_len_prefixed_str(&mut hasher, &self.arch);
        update_len_prefixed_str(&mut hasher, &self.kernel_version);
        hasher.update(self.worker_version.raw().to_le_bytes());
        hasher.update(self.warden_version.raw().to_le_bytes());
        hasher.update(self.rootfs_sha256);

        hasher.update((self.kernel_cmdline.len() as u64).to_le_bytes());
        for arg in &self.kernel_cmdline {
            update_len_prefixed_str(&mut hasher, arg);
        }

        let mut sorted_sysctls: Vec<(&str, &str)> = self
            .sysctl_profile
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        sorted_sysctls.sort_unstable();
        hasher.update((sorted_sysctls.len() as u64).to_le_bytes());
        for (k, v) in sorted_sysctls {
            update_len_prefixed_str(&mut hasher, k);
            update_len_prefixed_str(&mut hasher, v);
        }

        hasher.update(self.registry_digest);
        hasher.update(self.host_features.bits().to_le_bytes());
        hasher.finalize().into()
    }

    /// Validate structural invariants of this AMI manifest.
    pub fn validate(&self) -> Result<(), AmiManifestError> {
        if self.ami_id.trim().is_empty() {
            return Err(AmiManifestError::EmptyField("ami_id"));
        }
        if self.region.trim().is_empty() {
            return Err(AmiManifestError::EmptyField("region"));
        }
        if self.arch != ARCH_X86_64 && self.arch != ARCH_AARCH64 {
            return Err(AmiManifestError::UnsupportedArch(self.arch.clone()));
        }
        if self.kernel_version.trim().is_empty() {
            return Err(AmiManifestError::EmptyField("kernel_version"));
        }
        if !self.worker_version.is_valid() {
            return Err(AmiManifestError::InvalidBinaryVersion {
                component: "worker",
                version: self.worker_version,
            });
        }
        if !self.warden_version.is_valid() {
            return Err(AmiManifestError::InvalidBinaryVersion {
                component: "warden",
                version: self.warden_version,
            });
        }
        if !VersionRolloutWindow::is_skew_compatible(self.worker_version, self.warden_version) {
            return Err(AmiManifestError::WorkerWardenSkew {
                worker_version: self.worker_version,
                warden_version: self.warden_version,
            });
        }
        if self.rootfs_sha256 == [0u8; 32] {
            return Err(AmiManifestError::ZeroDigest("rootfs_sha256"));
        }
        if self.registry_digest == [0u8; 32] {
            return Err(AmiManifestError::ZeroDigest("registry_digest"));
        }
        if self.kernel_cmdline.iter().any(|arg| arg.trim().is_empty()) {
            return Err(AmiManifestError::EmptyKernelCmdlineArg);
        }

        let mut seen_keys = BTreeSet::new();
        for (key, value) in &self.sysctl_profile {
            if key.trim().is_empty() {
                return Err(AmiManifestError::EmptySysctlKey);
            }
            if value.trim().is_empty() {
                return Err(AmiManifestError::EmptySysctlValue(key.clone()));
            }
            if !seen_keys.insert(key.as_str()) {
                return Err(AmiManifestError::DuplicateSysctlKey(key.clone()));
            }
            if key == USERFAULTFD_SYSCTL
                && value.trim() != "0"
                && self.host_features.contains(HostFeatures::VIVID_USERFAULTFD)
            {
                return Err(AmiManifestError::UnrestrictedUserfaultfd(value.clone()));
            }
        }

        Ok(())
    }

    /// Validate the manifest and confirm that its `registry_digest` matches `registry`.
    pub fn validate_against_registry(
        &self,
        registry: &MachineRegistry,
    ) -> Result<(), AmiManifestError> {
        self.validate()?;
        let expected = registry.registry_digest();
        if self.registry_digest != expected {
            return Err(AmiManifestError::RegistryDigestMismatch {
                expected,
                observed: self.registry_digest,
            });
        }
        Ok(())
    }
}

/// Validation error for [`AmiManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmiManifestError {
    /// A required string field was empty or whitespace-only.
    EmptyField(&'static str),
    /// Architecture was neither `"x86_64"` nor `"aarch64"`.
    UnsupportedArch(String),
    /// A baked binary version was `v0`.
    InvalidBinaryVersion {
        component: &'static str,
        version: BinaryVersion,
    },
    /// Baked worker and warden versions exceeded the `N`/`N-1` skew bound.
    WorkerWardenSkew {
        worker_version: BinaryVersion,
        warden_version: BinaryVersion,
    },
    /// A required SHA-256 digest was all zeroes.
    ZeroDigest(&'static str),
    /// A kernel command-line entry was empty or whitespace-only.
    EmptyKernelCmdlineArg,
    /// A sysctl entry had an empty key.
    EmptySysctlKey,
    /// A sysctl entry had an empty value.
    EmptySysctlValue(String),
    /// Two sysctl entries specified the same key.
    DuplicateSysctlKey(String),
    /// The image grants the Vivid monitor's group `/dev/userfaultfd` and also sets
    /// `vm.unprivileged_userfaultfd` to this non-zero value.
    UnrestrictedUserfaultfd(String),
    /// Manifest `registry_digest` did not match the active [`MachineRegistry`].
    RegistryDigestMismatch {
        expected: [u8; 32],
        observed: [u8; 32],
    },
}

impl fmt::Display for AmiManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyField(field) => write!(f, "AMI manifest field '{field}' must not be empty"),
            Self::UnsupportedArch(arch) => write!(f, "unsupported AMI arch '{arch}'"),
            Self::InvalidBinaryVersion { component, version } => {
                write!(f, "invalid {component} binary version {version}")
            }
            Self::WorkerWardenSkew {
                worker_version,
                warden_version,
            } => write!(
                f,
                "baked worker ({worker_version}) and warden ({warden_version}) exceed N/N-1 skew"
            ),
            Self::ZeroDigest(field) => write!(f, "AMI manifest digest '{field}' must not be zero"),
            Self::EmptyKernelCmdlineArg => {
                f.write_str("AMI manifest kernel_cmdline contains an empty argument")
            }
            Self::EmptySysctlKey => {
                f.write_str("AMI manifest sysctl_profile contains an empty key")
            }
            Self::EmptySysctlValue(key) => {
                write!(f, "AMI manifest sysctl '{key}' has an empty value")
            }
            Self::DuplicateSysctlKey(key) => {
                write!(
                    f,
                    "AMI manifest sysctl_profile contains duplicate key '{key}'"
                )
            }
            Self::UnrestrictedUserfaultfd(value) => write!(
                f,
                "AMI manifest sysctl '{USERFAULTFD_SYSCTL}' is '{value}' on an image with the \
                 vivid-userfaultfd host feature; it must be 0"
            ),
            Self::RegistryDigestMismatch { .. } => {
                f.write_str("AMI manifest registry_digest does not match active MachineRegistry")
            }
        }
    }
}

impl std::error::Error for AmiManifestError {}

/// Individual launch-to-join boot stage tracked for AMI hillclimbing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BootStage {
    /// Cloud API instance launch to kernel entry.
    InstanceLaunch,
    /// Linux kernel initialization to PID 1 exec.
    KernelBoot,
    /// PID 1 init to `rvisor-worker` process start.
    InitToWorker,
    /// Worker SVID attestation exchange.
    SvidAttest,
    /// Worker `Hello` / `Join` round trip with control plane.
    HelloJoin,
    /// Join accepted to first job ready to accept.
    FirstJobReady,
    /// End-to-end launch-to-first-job-ready total.
    Total,
}

impl BootStage {
    /// Stable lowercase stage name for telemetry and diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InstanceLaunch => "instance_launch",
            Self::KernelBoot => "kernel_boot",
            Self::InitToWorker => "init_to_worker",
            Self::SvidAttest => "svid_attest",
            Self::HelloJoin => "hello_join",
            Self::FirstJobReady => "first_job_ready",
            Self::Total => "total",
        }
    }
}

impl fmt::Display for BootStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-stage launch-to-join latency budgets (in milliseconds) used to gate AMI regressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootStageBudget {
    /// Maximum allowed `instance_launch_ms`.
    pub max_instance_launch_ms: u64,
    /// Maximum allowed `kernel_boot_ms`.
    pub max_kernel_boot_ms: u64,
    /// Maximum allowed `init_to_worker_ms`.
    pub max_init_to_worker_ms: u64,
    /// Maximum allowed `svid_attest_ms`.
    pub max_svid_attest_ms: u64,
    /// Maximum allowed `hello_join_ms`.
    pub max_hello_join_ms: u64,
    /// Maximum allowed `first_job_ready_ms`.
    pub max_first_job_ready_ms: u64,
    /// Maximum allowed end-to-end total milliseconds.
    pub max_total_ms: u64,
}

impl Default for BootStageBudget {
    fn default() -> Self {
        Self {
            max_instance_launch_ms: 8_000,
            max_kernel_boot_ms: 1_500,
            max_init_to_worker_ms: 500,
            max_svid_attest_ms: 300,
            max_hello_join_ms: 200,
            max_first_job_ready_ms: 500,
            max_total_ms: 10_000,
        }
    }
}

/// Single stage budget violation reported by [`BootTrace::check_budget`] or
/// [`BootSummary::check_p95_budget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootBudgetViolation {
    /// Stage that exceeded its latency budget.
    pub stage: BootStage,
    /// Observed latency in milliseconds.
    pub observed_ms: u64,
    /// Configured budget ceiling in milliseconds.
    pub budget_ms: u64,
}

impl fmt::Display for BootBudgetViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "boot stage '{}' exceeded budget: {} ms > {} ms",
            self.stage, self.observed_ms, self.budget_ms
        )
    }
}

/// Launch-to-join boot telemetry sample for a single worker instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootTrace {
    /// Cloud API launch request to kernel start (ms).
    pub instance_launch_ms: u64,
    /// Kernel boot to userspace init (ms).
    pub kernel_boot_ms: u64,
    /// Init startup to `rvisor-worker` process entry (ms).
    pub init_to_worker_ms: u64,
    /// SVID attestation latency (ms).
    pub svid_attest_ms: u64,
    /// `Hello` / `Join` handshake latency (ms).
    pub hello_join_ms: u64,
    /// Post-join initialization until first job accepted (ms).
    pub first_job_ready_ms: u64,
}

impl BootTrace {
    /// Total launch-to-first-job-ready latency in milliseconds (saturating sum).
    pub const fn total_ms(&self) -> u64 {
        self.instance_launch_ms
            .saturating_add(self.kernel_boot_ms)
            .saturating_add(self.init_to_worker_ms)
            .saturating_add(self.svid_attest_ms)
            .saturating_add(self.hello_join_ms)
            .saturating_add(self.first_job_ready_ms)
    }

    /// Check every stage and the end-to-end total against `budget`.
    ///
    /// Returns `Ok(())` if all stages are within budget, or `Err(violations)` listing every
    /// violated stage in canonical order.
    pub fn check_budget(&self, budget: &BootStageBudget) -> Result<(), Vec<BootBudgetViolation>> {
        check_stage_values([
            (
                BootStage::InstanceLaunch,
                self.instance_launch_ms,
                budget.max_instance_launch_ms,
            ),
            (
                BootStage::KernelBoot,
                self.kernel_boot_ms,
                budget.max_kernel_boot_ms,
            ),
            (
                BootStage::InitToWorker,
                self.init_to_worker_ms,
                budget.max_init_to_worker_ms,
            ),
            (
                BootStage::SvidAttest,
                self.svid_attest_ms,
                budget.max_svid_attest_ms,
            ),
            (
                BootStage::HelloJoin,
                self.hello_join_ms,
                budget.max_hello_join_ms,
            ),
            (
                BootStage::FirstJobReady,
                self.first_job_ready_ms,
                budget.max_first_job_ready_ms,
            ),
            (BootStage::Total, self.total_ms(), budget.max_total_ms),
        ])
    }

    /// Compute p50, p95, and max summaries across a slice of boot samples.
    ///
    /// Returns `None` if `samples` is empty.
    pub fn summarize(samples: &[Self]) -> Option<BootSummary> {
        if samples.is_empty() {
            return None;
        }
        Some(BootSummary {
            sample_count: samples.len(),
            instance_launch: summarize_stage(samples.iter().map(|s| s.instance_launch_ms)),
            kernel_boot: summarize_stage(samples.iter().map(|s| s.kernel_boot_ms)),
            init_to_worker: summarize_stage(samples.iter().map(|s| s.init_to_worker_ms)),
            svid_attest: summarize_stage(samples.iter().map(|s| s.svid_attest_ms)),
            hello_join: summarize_stage(samples.iter().map(|s| s.hello_join_ms)),
            first_job_ready: summarize_stage(samples.iter().map(|s| s.first_job_ready_ms)),
            total: summarize_stage(samples.iter().map(Self::total_ms)),
        })
    }
}

/// Summary percentiles for one boot stage across a set of [`BootTrace`] samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagePercentiles {
    /// 50th percentile (nearest-rank) in milliseconds.
    pub p50_ms: u64,
    /// 95th percentile (nearest-rank) in milliseconds.
    pub p95_ms: u64,
    /// Maximum observed value in milliseconds.
    pub max_ms: u64,
}

/// Aggregated p50/p95/max launch-to-join summary across multiple [`BootTrace`] samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootSummary {
    /// Number of samples aggregated.
    pub sample_count: usize,
    /// `instance_launch_ms` percentiles.
    pub instance_launch: StagePercentiles,
    /// `kernel_boot_ms` percentiles.
    pub kernel_boot: StagePercentiles,
    /// `init_to_worker_ms` percentiles.
    pub init_to_worker: StagePercentiles,
    /// `svid_attest_ms` percentiles.
    pub svid_attest: StagePercentiles,
    /// `hello_join_ms` percentiles.
    pub hello_join: StagePercentiles,
    /// `first_job_ready_ms` percentiles.
    pub first_job_ready: StagePercentiles,
    /// End-to-end `total_ms` percentiles.
    pub total: StagePercentiles,
}

impl BootSummary {
    /// Check every stage's p95 latency against `budget`.
    pub fn check_p95_budget(
        &self,
        budget: &BootStageBudget,
    ) -> Result<(), Vec<BootBudgetViolation>> {
        check_stage_values([
            (
                BootStage::InstanceLaunch,
                self.instance_launch.p95_ms,
                budget.max_instance_launch_ms,
            ),
            (
                BootStage::KernelBoot,
                self.kernel_boot.p95_ms,
                budget.max_kernel_boot_ms,
            ),
            (
                BootStage::InitToWorker,
                self.init_to_worker.p95_ms,
                budget.max_init_to_worker_ms,
            ),
            (
                BootStage::SvidAttest,
                self.svid_attest.p95_ms,
                budget.max_svid_attest_ms,
            ),
            (
                BootStage::HelloJoin,
                self.hello_join.p95_ms,
                budget.max_hello_join_ms,
            ),
            (
                BootStage::FirstJobReady,
                self.first_job_ready.p95_ms,
                budget.max_first_job_ready_ms,
            ),
            (BootStage::Total, self.total.p95_ms, budget.max_total_ms),
        ])
    }
}

fn check_stage_values(checks: [(BootStage, u64, u64); 7]) -> Result<(), Vec<BootBudgetViolation>> {
    let mut violations = Vec::new();
    for (stage, observed_ms, budget_ms) in checks {
        if observed_ms > budget_ms {
            violations.push(BootBudgetViolation {
                stage,
                observed_ms,
                budget_ms,
            });
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn nearest_rank_percentile(sorted: &[u64], pct: usize) -> u64 {
    debug_assert!(!sorted.is_empty());
    let n = sorted.len();
    let rank = (n * pct).div_ceil(100);
    let idx = rank.saturating_sub(1).min(n - 1);
    sorted[idx]
}

fn summarize_stage(values: impl Iterator<Item = u64>) -> StagePercentiles {
    let mut sorted: Vec<u64> = values.collect();
    sorted.sort_unstable();
    StagePercentiles {
        p50_ms: nearest_rank_percentile(&sorted, 50),
        p95_ms: nearest_rank_percentile(&sorted, 95),
        max_ms: *sorted.last().expect("non-empty sample set"),
    }
}

fn update_len_prefixed_str(hasher: &mut Sha256, s: &str) {
    let bytes = s.as_bytes();
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}
