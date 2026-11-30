# `rvisor-infra-ami`

Owned by the `control` swath.

## Scope

- Minimal worker AMI build scripts, kernel/boot tuning, and launch-to-join hillclimbing (target:
  fastest possible instance launch -> worker start -> SVID attestation -> first job accept).
- Offline profiler and frozen **Machine Registry** mapping hyperscaler instance types and bare-metal
  machine classes to exact CPU, RAM, disk, GPU, NUMA/chiplet geometry, capability sets, and baseline
  `cpu_perf` scores. Workers never benchmark at boot; worker `Hello` verifies fast sysfs/CPUID/PCI
  facts against the registry.
- Monotonic `vN` binary versioning metadata shared with AMI baking and worker/warden CD rollouts.
