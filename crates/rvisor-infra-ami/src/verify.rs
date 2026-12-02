//! Fast worker `Hello` verification against the frozen [`MachineRegistry`].
//!
//! Workers never benchmark at boot. Instead, a booting worker collects cheap sysfs/CPUID/PCI
//! facts into [`HostHardwareFacts`] and sends them at `Hello`; the control plane verifies them
//! against the frozen registry in O(log N) time with [`MachineRegistry::verify_hello_facts`].

use std::fmt;

use rvisor_protocol::HostProbe;

use crate::probe::{ProbeError, gpu_facts_from_host_probe};
use crate::registry::{MachineCatalogEntry, MachineRegistry};
use crate::version::{BinaryVersion, VersionRolloutWindow};

/// Basis-points denominator (`10_000` bps = 100.00%).
const BPS_DENOM: u128 = 10_000;

/// Fast sysfs/CPUID/PCI hardware facts reported by a worker at `Hello`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostHardwareFacts {
    /// Cloud-provider instance type or bare-metal machine class (for example `"c7g.8xlarge"`).
    pub machine_type: String,
    /// Observed CPU architecture (`"x86_64"` or `"aarch64"`).
    pub arch: String,
    /// Observed online vCPU count from `/sys/devices/system/cpu`.
    pub observed_vcpus: u32,
    /// Observed usable RAM in MiB from `/proc/meminfo` (`MemTotal`).
    pub observed_ram_mib: u64,
    /// Observed ephemeral disk capacity in MiB.
    pub observed_disk_mib: u64,
    /// Observed CPU ISA capability bitmask (CPUID / `AT_HWCAP`).
    pub observed_cpu_caps_mask: u64,
    /// Observed NUMA node count from `/sys/devices/system/node`.
    pub observed_numa_nodes: u16,
    /// Observed GPU model identifier from PCI/driver probe, if any.
    pub observed_gpu_kind: Option<String>,
    /// Observed GPU device count.
    pub observed_gpu_count: u16,
    /// Monotonic `vN` version of the worker binary.
    pub binary_version: BinaryVersion,
}

impl HostHardwareFacts {
    /// Populate `observed_gpu_kind` and `observed_gpu_count` from a worker's [`HostProbe`]
    /// (`gpu_classes` and `gpu_count`).
    ///
    /// When `probe.gpu_classes` is non-empty, both `observed_gpu_kind` and `observed_gpu_count`
    /// are derived via [`gpu_facts_from_host_probe`]. When `probe.gpu_classes` is empty,
    /// `observed_gpu_count` is updated from `probe.gpu_count` and `observed_gpu_kind` is cleared
    /// if `probe.gpu_count == 0`.
    pub fn apply_host_probe_gpu_classes(&mut self, probe: &HostProbe) -> Result<(), ProbeError> {
        let (kind, count) = gpu_facts_from_host_probe(probe)?;
        self.observed_gpu_count = count;
        if kind.is_some() || count == 0 {
            self.observed_gpu_kind = kind;
        }
        Ok(())
    }
}

/// Configurable tolerance bounds for [`MachineRegistry::verify_hello_facts`].
///
/// Ratios are expressed in basis points (`10_000` = 100.00%) to avoid floating-point rounding
/// ambiguity. By default, observed RAM is accepted within `[90%, 102%]` of the frozen profile
/// (accounting for kernel/firmware/crashkernel reservations) and observed disk within
/// `[90%, 105%]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyTolerances {
    /// Lower bound on observed RAM in basis points of `profile.ram_mib` (default: `9000` = 90%).
    pub ram_min_ratio_bps: u16,
    /// Upper bound on observed RAM in basis points of `profile.ram_mib` (default: `10200` = 102%).
    pub ram_max_ratio_bps: u16,
    /// Lower bound on observed disk in basis points of `profile.disk_mib` (default: `9000` = 90%).
    pub disk_min_ratio_bps: u16,
    /// Upper bound on observed disk in basis points of `profile.disk_mib` (default: `10500` = 105%).
    pub disk_max_ratio_bps: u16,
    /// If `true`, require exact NUMA node count match for every machine class; if `false`,
    /// exact NUMA match is enforced for `sensitive_pool_eligible` classes and non-sensitive
    /// classes only require `observed_numa_nodes >= 1`.
    pub strict_numa_for_all: bool,
    /// Optional `N`/`N-1` rollout window enforced against `facts.binary_version`.
    pub allowed_versions: Option<VersionRolloutWindow>,
}

impl Default for VerifyTolerances {
    fn default() -> Self {
        Self {
            ram_min_ratio_bps: 9_000,
            ram_max_ratio_bps: 10_200,
            disk_min_ratio_bps: 9_000,
            disk_max_ratio_bps: 10_500,
            strict_numa_for_all: false,
            allowed_versions: None,
        }
    }
}

impl VerifyTolerances {
    /// Attach a [`VersionRolloutWindow`] to enforce during `Hello` verification.
    pub const fn with_allowed_versions(mut self, window: VersionRolloutWindow) -> Self {
        self.allowed_versions = Some(window);
        self
    }

    /// Enforce exact NUMA node count match even on non-sensitive machine classes.
    pub const fn with_strict_numa(mut self, strict: bool) -> Self {
        self.strict_numa_for_all = strict;
        self
    }
}

/// Verified host profile returned by [`MachineRegistry::verify_hello_facts`].
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedHostProfile {
    /// Matched frozen catalog entry.
    pub entry: MachineCatalogEntry,
    /// Worker-observed usable RAM in MiB.
    pub observed_ram_mib: u64,
    /// Worker-observed ephemeral disk in MiB.
    pub observed_disk_mib: u64,
    /// Worker-observed CPU capability mask (superset of `entry.cpu_caps_mask`).
    pub observed_cpu_caps_mask: u64,
    /// Worker-observed NUMA node count.
    pub observed_numa_nodes: u16,
    /// Verified worker binary version.
    pub binary_version: BinaryVersion,
    /// SHA-256 digest of the [`MachineRegistry`] that verified this host.
    pub registry_digest: [u8; 32],
}

/// Structured error returned when worker `Hello` hardware facts fail verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelloVerifyError {
    /// `machine_type` does not exist in the frozen [`MachineRegistry`].
    UnknownMachineType { machine_type: String },
    /// Observed CPU architecture did not match the frozen profile.
    ArchMismatch { expected: String, observed: String },
    /// Observed vCPU count did not match `profile.cpu_millis / 1000`.
    CpuCountMismatch {
        expected_vcpus: u32,
        observed_vcpus: u32,
    },
    /// Observed RAM fell outside the configured tolerance window.
    RamOutOfBounds {
        expected_mib: u64,
        min_allowed_mib: u64,
        max_allowed_mib: u64,
        observed_mib: u64,
    },
    /// Observed ephemeral disk fell outside the configured tolerance window.
    DiskOutOfBounds {
        expected_mib: u64,
        min_allowed_mib: u64,
        max_allowed_mib: u64,
        observed_mib: u64,
    },
    /// Observed CPU capability bitmask was missing one or more required bits.
    MissingCpuCaps {
        required_mask: u64,
        observed_mask: u64,
        missing_mask: u64,
    },
    /// Observed NUMA node count failed verification.
    NumaMismatch {
        expected_nodes: u16,
        observed_nodes: u16,
        strict: bool,
    },
    /// Observed GPU kind or count did not match the frozen profile.
    GpuMismatch {
        expected_kind: Option<String>,
        expected_count: u16,
        observed_kind: Option<String>,
        observed_count: u16,
    },
    /// Worker binary version was invalid (`v0`) or outside the allowed rollout window.
    UnsupportedBinaryVersion {
        observed: BinaryVersion,
        min_supported: Option<BinaryVersion>,
        max_supported: Option<BinaryVersion>,
    },
}

impl fmt::Display for HelloVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownMachineType { machine_type } => {
                write!(
                    f,
                    "unknown machine_type '{machine_type}' in frozen registry"
                )
            }
            Self::ArchMismatch { expected, observed } => {
                write!(
                    f,
                    "arch mismatch: expected '{expected}', observed '{observed}'"
                )
            }
            Self::CpuCountMismatch {
                expected_vcpus,
                observed_vcpus,
            } => write!(
                f,
                "vCPU count mismatch: expected {expected_vcpus}, observed {observed_vcpus}"
            ),
            Self::RamOutOfBounds {
                expected_mib,
                min_allowed_mib,
                max_allowed_mib,
                observed_mib,
            } => write!(
                f,
                "RAM out of bounds: observed {observed_mib} MiB not in [{min_allowed_mib}, {max_allowed_mib}] MiB (profile {expected_mib} MiB)"
            ),
            Self::DiskOutOfBounds {
                expected_mib,
                min_allowed_mib,
                max_allowed_mib,
                observed_mib,
            } => write!(
                f,
                "disk out of bounds: observed {observed_mib} MiB not in [{min_allowed_mib}, {max_allowed_mib}] MiB (profile {expected_mib} MiB)"
            ),
            Self::MissingCpuCaps {
                required_mask,
                observed_mask,
                missing_mask,
            } => write!(
                f,
                "missing required CPU caps: required 0x{required_mask:016x}, observed 0x{observed_mask:016x}, missing 0x{missing_mask:016x}"
            ),
            Self::NumaMismatch {
                expected_nodes,
                observed_nodes,
                strict,
            } => write!(
                f,
                "NUMA node count mismatch (strict={strict}): expected {expected_nodes}, observed {observed_nodes}"
            ),
            Self::GpuMismatch {
                expected_kind,
                expected_count,
                observed_kind,
                observed_count,
            } => write!(
                f,
                "GPU mismatch: expected ({expected_kind:?}, {expected_count}), observed ({observed_kind:?}, {observed_count})"
            ),
            Self::UnsupportedBinaryVersion {
                observed,
                min_supported,
                max_supported,
            } => write!(
                f,
                "unsupported worker binary version {observed} (allowed: {min_supported:?}..={max_supported:?})"
            ),
        }
    }
}

impl std::error::Error for HelloVerifyError {}

fn scale_bps_floor(value: u64, bps: u16) -> u64 {
    let scaled = (u128::from(value) * u128::from(bps)) / BPS_DENOM;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

fn scale_bps_ceil(value: u64, bps: u16) -> u64 {
    let scaled = (u128::from(value) * u128::from(bps)).div_ceil(BPS_DENOM);
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

impl MachineRegistry {
    /// Verify fast sysfs/CPUID/PCI facts reported by a worker at `Hello` against this frozen
    /// registry.
    pub fn verify_hello_facts(
        &self,
        facts: &HostHardwareFacts,
        tolerances: &VerifyTolerances,
    ) -> Result<VerifiedHostProfile, HelloVerifyError> {
        if !facts.binary_version.is_valid() {
            return Err(HelloVerifyError::UnsupportedBinaryVersion {
                observed: facts.binary_version,
                min_supported: tolerances.allowed_versions.map(|w| w.min_supported()),
                max_supported: tolerances.allowed_versions.map(|w| w.current()),
            });
        }
        if let Some(window) = tolerances.allowed_versions
            && !window.is_supported(facts.binary_version)
        {
            return Err(HelloVerifyError::UnsupportedBinaryVersion {
                observed: facts.binary_version,
                min_supported: Some(window.min_supported()),
                max_supported: Some(window.current()),
            });
        }

        let Some(entry) = self.get(&facts.machine_type) else {
            return Err(HelloVerifyError::UnknownMachineType {
                machine_type: facts.machine_type.clone(),
            });
        };

        if facts.arch != entry.profile.arch {
            return Err(HelloVerifyError::ArchMismatch {
                expected: entry.profile.arch.clone(),
                observed: facts.arch.clone(),
            });
        }

        let expected_vcpus = entry.profile.vcpus();
        if facts.observed_vcpus != expected_vcpus {
            return Err(HelloVerifyError::CpuCountMismatch {
                expected_vcpus,
                observed_vcpus: facts.observed_vcpus,
            });
        }

        let min_ram = scale_bps_floor(entry.profile.ram_mib, tolerances.ram_min_ratio_bps);
        let max_ram = scale_bps_ceil(entry.profile.ram_mib, tolerances.ram_max_ratio_bps);
        if facts.observed_ram_mib < min_ram || facts.observed_ram_mib > max_ram {
            return Err(HelloVerifyError::RamOutOfBounds {
                expected_mib: entry.profile.ram_mib,
                min_allowed_mib: min_ram,
                max_allowed_mib: max_ram,
                observed_mib: facts.observed_ram_mib,
            });
        }

        let min_disk = scale_bps_floor(entry.profile.disk_mib, tolerances.disk_min_ratio_bps);
        let max_disk = scale_bps_ceil(entry.profile.disk_mib, tolerances.disk_max_ratio_bps);
        if facts.observed_disk_mib < min_disk || facts.observed_disk_mib > max_disk {
            return Err(HelloVerifyError::DiskOutOfBounds {
                expected_mib: entry.profile.disk_mib,
                min_allowed_mib: min_disk,
                max_allowed_mib: max_disk,
                observed_mib: facts.observed_disk_mib,
            });
        }

        let missing_caps = entry.cpu_caps_mask & !facts.observed_cpu_caps_mask;
        if missing_caps != 0 {
            return Err(HelloVerifyError::MissingCpuCaps {
                required_mask: entry.cpu_caps_mask,
                observed_mask: facts.observed_cpu_caps_mask,
                missing_mask: missing_caps,
            });
        }

        let strict_numa = entry.sensitive_pool_eligible || tolerances.strict_numa_for_all;
        if strict_numa {
            if facts.observed_numa_nodes != entry.profile.numa_nodes {
                return Err(HelloVerifyError::NumaMismatch {
                    expected_nodes: entry.profile.numa_nodes,
                    observed_nodes: facts.observed_numa_nodes,
                    strict: true,
                });
            }
        } else if facts.observed_numa_nodes == 0 {
            return Err(HelloVerifyError::NumaMismatch {
                expected_nodes: entry.profile.numa_nodes,
                observed_nodes: facts.observed_numa_nodes,
                strict: false,
            });
        }

        if facts.observed_gpu_count != entry.profile.gpu_count
            || facts.observed_gpu_kind != entry.profile.gpu_kind
        {
            return Err(HelloVerifyError::GpuMismatch {
                expected_kind: entry.profile.gpu_kind.clone(),
                expected_count: entry.profile.gpu_count,
                observed_kind: facts.observed_gpu_kind.clone(),
                observed_count: facts.observed_gpu_count,
            });
        }

        Ok(VerifiedHostProfile {
            entry: entry.clone(),
            observed_ram_mib: facts.observed_ram_mib,
            observed_disk_mib: facts.observed_disk_mib,
            observed_cpu_caps_mask: facts.observed_cpu_caps_mask,
            observed_numa_nodes: facts.observed_numa_nodes,
            binary_version: facts.binary_version,
            registry_digest: self.registry_digest(),
        })
    }

    /// Validate a worker's [`HostProbe`] GPU inventory (`gpu_count` and `gpu_classes`) against
    /// the frozen [`MachineProfile`] for `machine_type`.
    ///
    /// - When `probe.gpu_classes` is non-empty, derives the canonical GPU kind and physical
    ///   count via [`gpu_facts_from_host_probe`] and enforces exact model and count agreement
    ///   (rejecting heterogeneous GPUs and model/count mismatches).
    /// - When `probe.gpu_classes` is empty (CPU-only host or legacy v2/v3 join without
    ///   `gpu_classes`), validates `probe.gpu_count == entry.profile.gpu_count`.
    pub fn verify_host_probe_gpu_classes(
        &self,
        machine_type: &str,
        probe: &HostProbe,
    ) -> Result<(), HelloVerifyError> {
        let entry = self
            .get(machine_type)
            .ok_or_else(|| HelloVerifyError::UnknownMachineType {
                machine_type: machine_type.to_owned(),
            })?;

        if probe.gpu_classes.is_empty() {
            if probe.gpu_count != entry.profile.gpu_count {
                return Err(HelloVerifyError::GpuMismatch {
                    expected_kind: entry.profile.gpu_kind.clone(),
                    expected_count: entry.profile.gpu_count,
                    observed_kind: None,
                    observed_count: probe.gpu_count,
                });
            }
            return Ok(());
        }

        let (observed_kind, observed_count) = match gpu_facts_from_host_probe(probe) {
            Ok(pair) => pair,
            Err(ProbeError::HeterogeneousGpus { first, other }) => {
                return Err(HelloVerifyError::GpuMismatch {
                    expected_kind: entry.profile.gpu_kind.clone(),
                    expected_count: entry.profile.gpu_count,
                    observed_kind: Some(format!("heterogeneous:{first}+{other}")),
                    observed_count: probe.gpu_count,
                });
            }
            Err(_) => {
                return Err(HelloVerifyError::GpuMismatch {
                    expected_kind: entry.profile.gpu_kind.clone(),
                    expected_count: entry.profile.gpu_count,
                    observed_kind: None,
                    observed_count: probe.gpu_count,
                });
            }
        };

        if observed_count != entry.profile.gpu_count || observed_kind != entry.profile.gpu_kind {
            return Err(HelloVerifyError::GpuMismatch {
                expected_kind: entry.profile.gpu_kind.clone(),
                expected_count: entry.profile.gpu_count,
                observed_kind,
                observed_count,
            });
        }
        Ok(())
    }

    /// Verify both `Hello` [`HostHardwareFacts`] and [`HostProbe::gpu_classes`] consistency
    /// against the frozen [`MachineRegistry`].
    pub fn verify_hello_facts_with_probe(
        &self,
        facts: &HostHardwareFacts,
        probe: &HostProbe,
        tolerances: &VerifyTolerances,
    ) -> Result<VerifiedHostProfile, HelloVerifyError> {
        let verified = self.verify_hello_facts(facts, tolerances)?;
        self.verify_host_probe_gpu_classes(&facts.machine_type, probe)?;
        Ok(verified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::{GpuClass, GpuSlotClass, HostArch};

    fn base_probe(gpu_count: u16, gpu_classes: Vec<GpuSlotClass>) -> HostProbe {
        HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0u8; 32],
            total_memory_mib: 65_536,
            total_cpu_millis: 16_000,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count,
            kernel_major: 6,
            kernel_minor: 8,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0u8; 32],
            gpu_classes,
        }
    }

    fn h100_slot(count: u16, mig_profile: &str) -> GpuSlotClass {
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x2330,
                memory_mib: if mig_profile.is_empty() {
                    81_920
                } else {
                    10_240
                },
                driver_version: "580.105.08".into(),
                mig_profile: mig_profile.into(),
            },
            model: "NVIDIA H100 80GB HBM3".into(),
            count,
        }
    }

    fn l4_slot(count: u16) -> GpuSlotClass {
        GpuSlotClass {
            class: GpuClass {
                pci_vendor_id: 0x10de,
                pci_device_id: 0x27b8,
                memory_mib: 23_034,
                driver_version: "580.105.08".into(),
                mig_profile: String::new(),
            },
            model: "NVIDIA L4".into(),
            count,
        }
    }

    #[test]
    fn host_probe_gpu_classes_verify_against_builtin_machine_registry() {
        let registry = MachineRegistry::builtin();

        // Find the builtin H100 (8x nvidia-h100) and CPU entries.
        let h100_entry = registry
            .entries()
            .find(|e| e.profile.gpu_kind.as_deref() == Some("nvidia-h100"))
            .expect("builtin H100 class");
        let cpu_entry = registry
            .entries()
            .find(|e| e.profile.gpu_count == 0)
            .expect("builtin CPU class");

        // 1. Whole-card H100 matches builtin H100 class.
        let h100_probe = base_probe(
            h100_entry.profile.gpu_count,
            vec![h100_slot(h100_entry.profile.gpu_count, "")],
        );
        registry
            .verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &h100_probe)
            .expect("whole-card H100 should verify");

        // 2. H100 partitioned into whole-card + MIG slices still maps to nvidia-h100 with physical count.
        let mig_probe = base_probe(
            h100_entry.profile.gpu_count,
            vec![h100_slot(7, "1g.10gb"), h100_slot(7, "")],
        );
        registry
            .verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &mig_probe)
            .expect("H100 with MIG slices should verify against H100 machine class");

        // 3. Apply probe GPU classes into HostHardwareFacts and run combined verify_hello_facts_with_probe.
        let mut facts = HostHardwareFacts {
            machine_type: h100_entry.profile.machine_type.clone(),
            arch: h100_entry.profile.arch.clone(),
            observed_vcpus: h100_entry.profile.cpu_millis / 1000,
            observed_ram_mib: h100_entry.profile.ram_mib,
            observed_disk_mib: h100_entry.profile.disk_mib,
            observed_cpu_caps_mask: h100_entry.cpu_caps_mask,
            observed_numa_nodes: h100_entry.profile.numa_nodes,
            observed_gpu_kind: None,
            observed_gpu_count: 0,
            binary_version: BinaryVersion::new(1).unwrap(),
        };
        facts.apply_host_probe_gpu_classes(&h100_probe).unwrap();
        assert_eq!(facts.observed_gpu_kind.as_deref(), Some("nvidia-h100"));
        assert_eq!(facts.observed_gpu_count, h100_entry.profile.gpu_count);
        registry
            .verify_hello_facts_with_probe(&facts, &h100_probe, &VerifyTolerances::default())
            .expect("combined hello + probe verification succeeds");

        // 4. Model mismatch (L4 probe claiming H100 machine class) is rejected.
        let l4_mismatch_probe = base_probe(
            h100_entry.profile.gpu_count,
            vec![l4_slot(h100_entry.profile.gpu_count)],
        );
        let err = registry
            .verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &l4_mismatch_probe)
            .unwrap_err();
        assert!(matches!(
            err,
            HelloVerifyError::GpuMismatch {
                expected_kind: Some(ref exp),
                observed_kind: Some(ref obs),
                ..
            } if exp == "nvidia-h100" && obs == "nvidia-l4"
        ));

        // 5. Heterogeneous GPUs on one host are rejected.
        let hetero_probe = base_probe(
            h100_entry.profile.gpu_count,
            vec![h100_slot(4, ""), l4_slot(4)],
        );
        assert!(matches!(
            registry.verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &hetero_probe),
            Err(HelloVerifyError::GpuMismatch { .. })
        ));

        // 6. Empty gpu_classes: matches CPU machine class (0 GPUs) and legacy count-only check,
        //    and rejects count mismatch.
        let cpu_probe = base_probe(0, Vec::new());
        registry
            .verify_host_probe_gpu_classes(&cpu_entry.profile.machine_type, &cpu_probe)
            .expect("CPU probe matches CPU machine class");
        assert!(matches!(
            registry.verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &cpu_probe),
            Err(HelloVerifyError::GpuMismatch {
                expected_count,
                observed_count: 0,
                ..
            }) if expected_count == h100_entry.profile.gpu_count
        ));
    }
}
