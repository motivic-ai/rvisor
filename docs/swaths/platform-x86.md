# platform-x86 handbook

What the x86-64 platform gives the rest of rvisor, what a caller has to respect, and where the numbers are. Status, in-flight work, next steps and the traps we fell into are in [`docs/roadmap/platform-x86.md`](../roadmap/platform-x86.md); it is not repeated here.

Owns: the x86-64 module of `rvisor-kernel-arch` (shared contract: changes go through `[contract]` pull requests) and, in `rvisor-kernel-platform`, `LinuxHost`, `BackingRegistry`, the three x86-64 backends and the x86-64 vDSO. Requests: an issue titled `[to:platform-x86] ...`.

## Backends

All three implement `rvisor_kernel_core::Platform` and enforce the same `X86_64_LAYOUT` (Rule H2), so a guest address, a signal frame or a snapshot means the same on each. The warden picks with `RVISOR_PLATFORM=auto|systrap|kvm|ptrace`; `auto` is systrap.

| | `SeccompTrapPlatform` (systrap, the default) | `KvmPlatform` | `PtracePlatform` |
|---|---|---|---|
| Needs | Linux with seccomp; `FSGSBASE` for syscall-site patching | `/dev/kvm` | `ptrace` |
| Guest runs in | one stub process per address space, one stub thread per vCPU, under two seccomp filters | a VM per platform, guest in ring 3, warden on the host | one traced stub per address space |
| Syscall cost | lowest without KVM; glibc-shaped sites are patched to skip the signal ([#350](https://github.com/motivic-ai/rvisor/pull/350)) | a VM exit per syscall (nested here: slow; bare metal unmeasured) | two context switches through the tracer |
| Guest `CPUID` | the host's (no masking) | masked; `XCR0` is x87+SSE only, so no AVX in the guest | the host's |
| Dirty pages | `PAGEMAP_SCAN` through `Host::dirty_pages` | `KVM_GET_DIRTY_LOG`, exact at 4 KiB | as systrap |
| vCPU may move between host threads | yes | yes | no: create, run and destroy on one thread |
| Use it for | everything, unless told otherwise | function tests of the KVM path; not the default until measured on bare metal | a reference when the other two disagree |

`caps()` reports these differences (`cpu_feature_masking`, `native_dirty_tracking`, `precise_fault_access`, `device_mapping`, `vcpu_thread_movable`, `fp_state`); branch on the capability, never on the backend's name.

## What a caller has to respect

- **Memory comes in two kinds.** `Host::alloc_region` is private warden memory and cannot be mapped into a guest. `Host::alloc_backing` is a swappable `memfd`; `Platform::map` takes extents of it by `RegionId`. Keep a backing registered for as long as any address space maps it: a guest `fork` makes a new stub that has to map it again.
- **`map`, `protect` and `unmap` may be called while vCPUs of that space run.** `protect` and `unmap` return only once no vCPU can observe the old mapping; the caller does not stop vCPUs first. On systrap they go to a separate thread of the stub and never wait for a running vCPU to trap; on KVM they kick the vCPUs of the space.
- **`kick` is latched.** A kick before `run` makes the next `run` return `Exit::Kicked` at once; a kick during `run` returns it promptly. A kick is never lost.
- **`run` carries general registers only.** FP and vector state stay in the vCPU and move with `get_fp_state`/`set_fp_state`, sized by `caps().fp_state`. On systrap and ptrace this is FXSAVE today, which loses AVX state across a signal handler ([issue 384](https://github.com/motivic-ai/rvisor/issues/384), being fixed); a caller should size its buffers from `caps()` and not assume 512 bytes.
- **One vCPU, one guest thread at a time.** Up to 256 vCPUs per address space on systrap. A vCPU is not tied to a space: `run(vcpu, space, ..)` takes both.
- **Syscall-site patching is invisible to the guest and to snapshots** (the patched bytes live in a stub-private copy of the page, never in the backing), with one documented gap: a write made by the kernel straight into the backing of a page that is currently patched is not seen through that page until the page is next protected or mapped. Guest writes are unaffected. See the design note below and [issue 360](https://github.com/motivic-ai/rvisor/issues/360). `RVISOR_SYSTRAP_PATCH=0` turns patching off.
- **The vDSO pages are ours to build and the kernel's to map.** `rvisor_kernel_platform::vdso` builds the image and updates the `vvar` page; the warden maps both at the fixed `vdso_reserved` addresses ([#297](https://github.com/motivic-ai/rvisor/pull/297)).
- **Stub memory is hostile.** Nothing the warden reads from memory a guest can write is trusted: not a completion, not a result, not a descriptor number. If you add a path between warden and stub, read the module documentation at the top of `systrap/x86_64.rs` first.

## Known limits

- `KvmPlatform` guests have no AVX on `main` yet (an x86-64-v3 binary gets `SIGILL`; pass-through implemented on `platform-x86-kvm-avx` awaiting PR #466), and every KVM number we have is from nested virtualisation.
- Guest `CPUID` cannot be masked on systrap and ptrace on this host (`ARCH_SET_CPUID` is unavailable), so a snapshot taken on one CPU model is only safe to restore on a host with at least the same features. The CPU-feature baseline for moves between hosts is future work (roadmap).
- On `main` before PR #576 lands, a guest `fork` is slow on systrap; PR #576 cuts it to `1.81–1.93×` of `runsc` at 0 dirty pages and `1.51–1.58×` faster than `runsc` at 1024 dirty pages (`fork_cost`).
- Device mappings (`MapSource::Device`) are ptrace-only on `main` until PR #503 (enqueued in merge queue, issue 365) lands on systrap.

## Numbers

Every number is in a `BENCHMARKS.md` beside the code that produced it, with the command, commit, machine and raw output:

- [`crates/rvisor-kernel-platform/BENCHMARKS.md`](../../crates/rvisor-kernel-platform/BENCHMARKS.md): trap cost, page faults, MM operations, dirty-page scanning, multi-vCPU systrap, syscall-site patching, vDSO `clock_gettime`, the K2 ring-0 prototypes, and the warden scoreboard (native | `runsc` | rvisor) recorded after each platform change.
- [`crates/rvisor-bench/BENCHMARKS.md`](../../crates/rvisor-bench/BENCHMARKS.md) (devex): the end-to-end runtime scoreboard, `cargo xtask bench runtime --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace`.

One command per benchmark: `cargo bench -p rvisor-kernel-platform --bench <trap_cost|runsc_scoreboard|systrap_mt|dirty_pages|k2_ring0|k3_patch_and_k4>`.

## Design notes

- [`docs/designs/k3-patching-and-k4-mpk.md`](../designs/k3-patching-and-k4-mpk.md): syscall-site patching as built, and why in-process MPK isolation was rejected for multi-tenant hosts.
- [`docs/designs/k2-ring0-kvm.md`](../designs/k2-ring0-kvm.md): the warden in guest ring 0; waits on a bare-metal measurement.

## The development host

AMD Zen 5 (16 cores, 32 threads), 80 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. KVM is nested (AMD-V under Hyper-V), so it is good for function and useless for timing. No protection keys, no `ARCH_SET_CPUID`. AVX-512 is present. The host is shared, so every benchmark is repeated and reported with its spread. Not verified here: bare-metal KVM, Intel hardware (one nested-KVM run on a rented Intel machine is recorded in the platform `BENCHMARKS.md`), kernels before 6.7 other than through injected fallbacks.
