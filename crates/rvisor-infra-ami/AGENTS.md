# `rvisor-infra-ami`

Offline frozen Machine Registry, signed AMI catalog & rollout gate, Linux host hardware fact prober, worker `Hello` verification, monotonic binary versioning, and boot hillclimbing evaluator.

Owned by the `control` swath. Keep the crate `#![forbid(unsafe_code)]`.

## Module Layout

- `src/registry.rs`: Frozen offline `MachineRegistry`, `MachineProfile`, `MachineCatalogEntry`, `MachineSpec`, `MachineQuery`, `NumaGeometry`, `CloudProvider`, `CpuClassRequirement`, `resolve_cpu_class`, and architecture CPU capability bitmasks (`ARCH_AARCH64`, `ARCH_X86_64`, `cpu_caps`).
- `src/catalog.rs`: `MachineCatalogSnapshot` JSON import/export (`CATALOG_SCHEMA_VERSION`), arch-bit validation (`validate_profile`, `KNOWN_ARM64_CPU_CAPS_MASK`, `KNOWN_X86_CPU_CAPS_MASK`), Ed25519 `SignedAmiBundle`, `AmiSignerKey`/`AmiTrustedKey`, and `AmiRolloutGate` (`AmiRolloutDecision`).
- `src/probe.rs`: Fast Linux sysfs/procfs/PCI hardware probers (`collect_linux_host_facts`, `collect_host_hardware_facts`, `SysfsProbePaths`, `parse_cpu_list_count`, `parse_cpuinfo_caps_mask`, `parse_meminfo_total_mib`, `probe_ephemeral_disk_mib`, `probe_pci_gpus`, `nvidia_gpu_kind_from_pci_device`, `gpu_facts_from_host_probe`, `gpu_facts_from_slot_classes`, `gpu_kind_from_slot_class`).
- `src/verify.rs`: Worker `Hello` fact verification against the frozen registry (`HostHardwareFacts`, `VerifiedHostProfile`, `VerifyTolerances`, `HelloVerifyError`).
- `src/version.rs`: Monotonic `BinaryVersion(u64)` (`vN` text parser/formatter) and `VersionRolloutWindow` skew enforcement (`VersionSkewError`).
- `src/manifest.rs`: `AmiManifest`, `HostFeatures` (including `VIVID_USERFAULTFD`), `BootStage`, `BootStageBudget`, `BootTrace`, `BootSummary`, `StagePercentiles`, and `BootBudgetViolation`.
- `src/hillclimb.rs`: AMI launch-to-join boot hillclimbing evaluator (`evaluate_ami_candidate`, `HillclimbPolicy`, `HillclimbReport`, `HillclimbVerdict`, `StageDelta`).

## Core Invariants

- **No boot-time benchmarking:** Hyperscaler instance types and bare-metal classes are profiled offline into `MachineRegistry` (`cpu`, `ram`, `disk`, `gpus`, `cpu_caps`, NUMA geometry, baseline `cpu_perf`). At `Hello`, workers only report fast sysfs/CPUID/PCI facts verified against the registry by `verify.rs`.
- **Signed catalog rollouts:** Production AMI catalog updates are Ed25519-signed (`SignedAmiBundle`) and gated through `AmiRolloutGate`; unknown CPU capability bits for the declared architecture are rejected.

## Verification

```sh
cargo xtask test rvisor-infra-ami
cargo xtask check
```
