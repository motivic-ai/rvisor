#![forbid(unsafe_code)]

//! Minimal worker machine image (AMI) build/hillclimbing ops and the offline frozen Machine
//! Registry (`rvisor-infra-ami`).
//!
//! Hyperscaler instance types and bare-metal machine classes are profiled offline so the
//! autoscaler knows exact capacity (`cpu`, `ram`, `disk`, `gpus`, `cpu_caps`, NUMA geometry,
//! baseline `cpu_perf` score) up front without boot-time benchmarking. Workers report fast
//! sysfs/CPUID/PCI facts at `Hello` purely to verify against the registry. Owned by the `control`
//! swath.

pub mod catalog;
pub mod driver_layer;
pub mod hillclimb;
pub mod manifest;
pub mod probe;
pub mod registry;
pub mod verify;
pub mod version;

pub use catalog::{
    AmiGateError, AmiRolloutDecision, AmiRolloutGate, AmiSignerKey, AmiTrustedKey,
    CATALOG_SCHEMA_VERSION, CatalogError, KNOWN_ARM64_CPU_CAPS_MASK, KNOWN_X86_CPU_CAPS_MASK,
    MAX_CATALOG_JSON_BYTES, MAX_CATALOG_PROFILES, MIN_MEMORY_MIB, MachineCatalogSnapshot,
    SignedAmiBundle, validate_profile,
};

pub use driver_layer::{
    CHECKPOINT_HELPER_BIN, DriverLayerArch, DriverLayerEntryKind, DriverLayerError,
    DriverLayerPopulateConfig, DriverLayerReport, PopulatedDriverFile,
    populate_nvidia_driver_layer,
};
pub use hillclimb::{
    HillclimbError, HillclimbPolicy, HillclimbReport, HillclimbVerdict, StageDelta,
    evaluate_ami_candidate,
};
pub use manifest::{
    AmiManifest, AmiManifestError, BootBudgetViolation, BootStage, BootStageBudget, BootSummary,
    BootTrace, HostFeatures, StagePercentiles,
};
pub use probe::{
    ProbeError, SysfsProbePaths, collect_host_hardware_facts, collect_linux_host_facts,
    gpu_facts_from_host_probe, gpu_facts_from_slot_classes, gpu_kind_from_slot_class,
    nvidia_gpu_kind_from_pci_device, parse_cpu_list_count, parse_cpuinfo_caps_mask,
    parse_meminfo_total_mib, probe_ephemeral_disk_mib, probe_pci_gpus,
};
pub use registry::{
    ARCH_AARCH64, ARCH_X86_64, CloudProvider, CpuClassRequirement, MachineCatalogEntry,
    MachineProfile, MachineQuery, MachineRegistry, MachineSpec, NumaGeometry, RegistryError,
    cpu_caps, resolve_cpu_class,
};
pub use verify::{HelloVerifyError, HostHardwareFacts, VerifiedHostProfile, VerifyTolerances};
pub use version::{BinaryVersion, BinaryVersionParseError, VersionRolloutWindow, VersionSkewError};
