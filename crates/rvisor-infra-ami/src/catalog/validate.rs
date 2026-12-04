//! Structural, NUMA, GPU, and arch-isolated `cpu_caps` validation for machine catalog entries.

use std::collections::BTreeSet;

use crate::registry::{ARCH_AARCH64, ARCH_X86_64, MachineCatalogEntry};

use super::{
    CATALOG_SCHEMA_VERSION, CatalogError, KNOWN_ARM64_CPU_CAPS_MASK, KNOWN_X86_CPU_CAPS_MASK,
    MAX_CATALOG_PROFILES, MIN_MEMORY_MIB, MachineCatalogSnapshot,
};

pub(super) fn validate_snapshot(snapshot: &MachineCatalogSnapshot) -> Result<(), CatalogError> {
    if snapshot.schema_version != CATALOG_SCHEMA_VERSION {
        return Err(CatalogError::UnsupportedSchemaVersion {
            expected: CATALOG_SCHEMA_VERSION,
            observed: snapshot.schema_version,
        });
    }
    if snapshot.profiles.is_empty() {
        return Err(CatalogError::EmptyCatalog);
    }
    if snapshot.profiles.len() > MAX_CATALOG_PROFILES {
        return Err(CatalogError::TooManyProfiles {
            count: snapshot.profiles.len(),
            max: MAX_CATALOG_PROFILES,
        });
    }

    let mut seen_machine_types = BTreeSet::new();
    for entry in &snapshot.profiles {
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
