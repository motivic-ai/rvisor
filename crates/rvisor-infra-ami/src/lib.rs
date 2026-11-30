#![forbid(unsafe_code)]

//! Minimal worker machine image (AMI) build/hillclimbing ops and the offline frozen Machine
//! Registry (`rvisor-infra-ami`).
//!
//! Hyperscaler instance types and bare-metal machine classes are profiled offline so the
//! autoscaler knows exact capacity (`cpu`, `ram`, `disk`, `gpus`, `cpu_caps`, NUMA geometry,
//! baseline `cpu_perf` score) up front without boot-time benchmarking. Workers report fast
//! sysfs/CPUID/PCI facts at `Hello` purely to verify against the registry. Owned by the `control`
//! swath.

pub mod manifest;
pub mod registry;
pub mod verify;
pub mod version;

pub use manifest::{
    AmiManifest, AmiManifestError, BootBudgetViolation, BootStage, BootStageBudget, BootSummary,
    BootTrace, StagePercentiles,
};
pub use registry::{
    ARCH_AARCH64, ARCH_X86_64, CloudProvider, CpuClassRequirement, MachineCatalogEntry,
    MachineProfile, MachineQuery, MachineRegistry, MachineSpec, NumaGeometry, RegistryError,
    cpu_caps, resolve_cpu_class,
};
pub use verify::{HelloVerifyError, HostHardwareFacts, VerifiedHostProfile, VerifyTolerances};
pub use version::{BinaryVersion, BinaryVersionParseError, VersionRolloutWindow, VersionSkewError};
