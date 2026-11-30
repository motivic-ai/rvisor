# platform-x86 handbook

What the x86-64 platform gives the rest of rvisor, what a caller has to respect, and where the numbers are. Status, in-flight work, next steps and the traps we fell into are in [`docs/roadmap/platform-x86.md`](../roadmap/platform-x86.md); it is not repeated here.

Owns: the x86-64 module of `rvisor-kernel-arch` (shared contract: changes go through `[contract]` pull requests) and, in `rvisor-kernel-platform`, `LinuxHost`, `BackingRegistry`, the three x86-64 backends, the x86-64 vDSO, and `cpu::host_cpu_features()`. Requests: an issue titled `[to:platform-x86] ...`.

## Backends

All three implement `rvisor_kernel_core::Platform` and enforce the same `X86_64_LAYOUT` (Rule H2), so a guest address, a signal frame or a snapshot means the same on each. The warden picks with `RVISOR_PLATFORM=auto|systrap|kvm|ptrace`; `auto` is systrap.

| | `SeccompTrapPlatform` (systrap, the default) | `KvmPlatform` | `PtracePlatform` |
|---|---|---|---|
| Needs | Linux with seccomp; `FSGSBASE` for syscall-site patching | `/dev/kvm` | `ptrace` |
| Guest runs in | one stub process per address space, one stub thread per vCPU, under two seccomp filters | a VM per platform, guest in ring 3, warden on the host | one traced stub per address space |
| Syscall cost | lowest without KVM; glibc-shaped sites are patched to skip the signal ([#350](https://github.com/motivic-ai/rvisor/pull/350)) | a VM exit per syscall (nested here: slow; bare metal unmeasured) | two context switches through the tracer |
| Guest `CPUID` & vector ISA | the host's (no masking); full XSAVE across signals ([#466](https://github.com/motivic-ai/rvisor/pull/466)) | masked/coherent `CPUID` + `XCR0` with AVX / AVX2 / AVX-512 XSAVE pass-through ([#715](https://github.com/motivic-ai/rvisor/pull/715)) | the host's; full XSAVE across signals ([#466](https://github.com/motivic-ai/rvisor/pull/466)) |
| Device mappings (`MapSource::Device`) | supported (descriptor passed via `SCM_RIGHTS` per map, never cached; [#503](https://github.com/motivic-ai/rvisor/pull/503), [#598](https://github.com/motivic-ai/rvisor/pull/598)) | unsupported (`caps().device_mapping == false`) | supported |
| Dirty pages | `PAGEMAP_SCAN` through `Host::dirty_pages` | `KVM_GET_DIRTY_LOG` on `main` (`KVM_CAP_DIRTY_LOG_RING` with legacy fallback in PR [#653](https://github.com/motivic-ai/rvisor/pull/653)), exact at 4 KiB | as systrap |
| vCPU may move between host threads | yes | yes | no: create, run and destroy on one thread |
| Use it for | everything, unless told otherwise | function tests of the KVM path; not the default until measured on bare metal | a reference when the other two disagree |

`caps()` reports these differences (`cpu_feature_masking`, `native_dirty_tracking`, `precise_fault_access`, `device_mapping`, `vcpu_thread_movable`, `fp_state`); branch on the capability, never on the backend's name.

## What a caller has to respect

- **Memory comes in two kinds.** `Host::alloc_region` is private warden memory and cannot be mapped into a guest. `Host::alloc_backing` is a swappable `memfd`; `Platform::map` takes extents of it by `RegionId`. Keep a backing registered for as long as any address space maps it: a guest `fork` makes a new stub that has to map it again.
- **`map`, `protect` and `unmap` may be called while vCPUs of that space run.** `protect` and `unmap` return only once no vCPU can observe the old mapping; the caller does not stop vCPUs first. On systrap they go to a separate thread of the stub and never wait for a running vCPU to trap; on KVM they kick the vCPUs of the space (skipping shootdowns when no page-table entry changed, [#629](https://github.com/motivic-ai/rvisor/pull/629)).
- **`kick` is latched.** A kick before `run` makes the next `run` return `Exit::Kicked` at once; a kick during `run` returns it promptly. A kick is never lost.
- **`run` carries general registers only.** FP and vector state stay in the vCPU and move with `get_fp_state`/`set_fp_state`, sized by `caps().fp_state`. Full XSAVE state (AVX / AVX2 / AVX-512) is preserved across signal delivery and `rt_sigreturn` on all three x86-64 backends ([#466](https://github.com/motivic-ai/rvisor/pull/466), [#715](https://github.com/motivic-ai/rvisor/pull/715)); callers must size buffers from `caps().fp_state` and never assume 512 bytes. Extended XSAVE storage in task tables/snapshots for mid-instruction snapshot and `fork` is tracked in [issue #384](https://github.com/motivic-ai/rvisor/issues/384).
- **One vCPU, one guest thread at a time.** Up to 256 vCPUs per address space on systrap. A vCPU is not tied to a space: `run(vcpu, space, ..)` takes both.
- **Syscall-site patching is invisible to the guest and to snapshots** (the patched bytes live in a stub-private copy of the page, never in the backing), and `rvisor-kernel-mm`'s `copy_out` faults an unshared write-protected executable page before writing it so kernel writes stay coherent ([#498](https://github.com/motivic-ai/rvisor/pull/498)). `RVISOR_SYSTRAP_PATCH=0` turns patching off.
- **The vDSO pages are ours to build and the kernel's to map.** `rvisor_kernel_platform::vdso` builds the image and updates the `vvar` page; the warden maps both at the fixed `vdso_reserved` addresses (PR [#297](https://github.com/motivic-ai/rvisor/pull/297)).
- **CPU feature probing and compatibility:** `rvisor_kernel_platform::cpu::host_cpu_features()` probes host x86-64 CPUID/XCR0 features and `CpuFeatures::guest_view()` derives the guest-visible feature set for snapshot/migration compatibility and worker CPU fingerprinting ([#625](https://github.com/motivic-ai/rvisor/pull/625)).
- **Stub memory is hostile.** Nothing the warden reads from memory a guest can write is trusted: not a completion, not a result, not a descriptor number. If you add a path between warden and stub, read the module documentation at the top of `systrap/x86_64.rs` first.

## Known limits

- Every KVM timing number we have is from nested virtualisation (bare-metal KVM remains hardware-gated under [issue #261](https://github.com/motivic-ai/rvisor/issues/261)).
- Guest `CPUID` cannot be masked on systrap and ptrace where `ARCH_SET_CPUID` is unavailable (`caps().cpu_feature_masking == false`), so a snapshot taken on one CPU model must be restored on a host whose `CpuFeatures` are a superset of the recorded `guest_view()` (`docs/designs/x86-64-cpu-baseline.md`).
- `MapSource::Device` is supported on `PtracePlatform` and `SeccompTrapPlatform`, not `KvmPlatform`.

## Numbers

Every number is in a `BENCHMARKS.md` beside the code that produced it, with the command, commit, machine and raw output:

- [`crates/rvisor-kernel-platform/BENCHMARKS.md`](../../crates/rvisor-kernel-platform/BENCHMARKS.md): trap cost, page faults, MM operations, dirty-page scanning, multi-vCPU systrap, syscall-site patching, device mappings, `fork_cost`, vDSO `clock_gettime`, the K2 ring-0 prototypes, and the warden scoreboard (native | `runsc` | rvisor) recorded after each platform change.
- [`crates/rvisor-bench/BENCHMARKS.md`](../../crates/rvisor-bench/BENCHMARKS.md) (devex): the end-to-end runtime scoreboard, `cargo xtask bench runtime --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace`.

One command per benchmark: `cargo bench -p rvisor-kernel-platform --bench <trap_cost|trap_split|runsc_scoreboard|systrap_mt|systrap_smp|fork_cost|device_map|dirty_pages|cpu_features|k2_ring0|k3_patch_and_k4>`.

## Design notes

- [`docs/designs/k3-patching-and-k4-mpk.md`](../designs/k3-patching-and-k4-mpk.md): syscall-site patching as built, and why in-process MPK isolation was rejected for multi-tenant hosts.
- [`docs/designs/k2-ring0-kvm.md`](../designs/k2-ring0-kvm.md): the warden in guest ring 0; waits on a bare-metal measurement.
- [`docs/designs/x86-64-cpu-baseline.md`](../designs/x86-64-cpu-baseline.md): x86-64 host CPU feature probing, `guest_view()` semantics, and snapshot/migration baseline rules ([#625](https://github.com/motivic-ai/rvisor/pull/625)).

## The development host

AMD Zen 5 (16 cores, 32 threads), 80 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. KVM is nested (AMD-V under Hyper-V), so it is good for function and useless for timing. No protection keys, no `ARCH_SET_CPUID`. AVX-512 is present. The host is shared, so every benchmark is repeated and reported with its spread. Not verified here: bare-metal KVM, Intel hardware (one nested-KVM run on a rented Intel machine is recorded in the platform `BENCHMARKS.md`), kernels before 6.7 other than through injected fallbacks.
