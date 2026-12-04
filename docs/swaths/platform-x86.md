# platform-x86 handbook

What the x86-64 platform gives the rest of rvisor, what a caller has to respect, and where the numbers are. Status, in-flight work, next steps and the traps we fell into are in [`docs/roadmap/platform-x86.md`](../roadmap/platform-x86.md); it is not repeated here.

Owns: the x86-64 module of `rvisor-kernel-arch` (shared contract: changes go through `[contract]` pull requests), the x86-64 side of `rvisor-kernel-platform` (`LinuxHost`, `BackingRegistry`, the three x86-64 warden backends, the x86-64 vDSO, `cpu::host_cpu_features()`, `x86_64_host_info()` / `x86_64_ami_cpu_caps_mask()`, `x86_64_microarch_level()`, and the cross-ISA KVM machine interface `src/kvm/`), and the x86-64 side of `rvisor-vivid` (the Vivid VMM core, virtio-mmio transport/devices, Linux direct boot, snapshot/restore, and `rvisor-vivid-monitor`). Requests: an issue titled `[to:platform-x86] ...`.

## Backends

All three implement `rvisor_kernel_core::Platform` and enforce the same `X86_64_LAYOUT` (Rule H2), so a guest address, a signal frame or a snapshot means the same on each. The warden picks with `RVISOR_PLATFORM=auto|systrap|kvm|ptrace`; `auto` is systrap.

| | `SeccompTrapPlatform` (systrap, the default) | `KvmPlatform` | `PtracePlatform` |
|---|---|---|---|
| Needs | Linux with seccomp; `FSGSBASE` for syscall-site patching | `/dev/kvm` | `ptrace` |
| Guest runs in | one stub process per address space (default 1-stub fresh pool, `RVISOR_SYSTRAP_STUB_POOL`), one stub thread per vCPU, under two seccomp filters | a VM per platform, guest in ring 3, warden on the host | one traced stub per address space (default 1-stub fresh pool, `RVISOR_PTRACE_STUB_POOL`, [#2795](https://github.com/motivic-ai/rvisor/pull/2795)) |
| Syscall cost | lowest without KVM; glibc-shaped sites are patched ([#350](https://github.com/motivic-ai/rvisor/pull/350)), adaptive hand-off spin default ([#515](https://github.com/motivic-ai/rvisor/pull/515)), sharded zero-copy `run()` ([#1177](https://github.com/motivic-ai/rvisor/pull/1177)) | a VM exit per syscall; Ring-0 `sysretq` + `iretq` fast paths skip `KVM_SYNC_X86_SREGS` on syscalls and page faults ([#2739](https://github.com/motivic-ai/rvisor/pull/2739)) (nested here: slow; bare metal unmeasured) | two context switches through the tracer; tracer/vCPU/MM co-pinned with restore-on-drop ([#1280](https://github.com/motivic-ai/rvisor/pull/1280)) |
| Guest `CPUID` & vector ISA | the host's (no masking); full XSAVE across signals ([#466](https://github.com/motivic-ai/rvisor/pull/466)) | masked/coherent `CPUID` + `XCR0` with AVX / AVX2 / AVX-512 XSAVE pass-through ([#715](https://github.com/motivic-ai/rvisor/pull/715)) | the host's; full XSAVE across signals ([#466](https://github.com/motivic-ai/rvisor/pull/466)) |
| Device mappings (`MapSource::Device`) | supported (descriptor passed via `SCM_RIGHTS` per map, never cached; [#503](https://github.com/motivic-ai/rvisor/pull/503), [#598](https://github.com/motivic-ai/rvisor/pull/598)) | unsupported (`caps().device_mapping == false`) | supported |
| Dirty pages | `cachestat_hybrid` (`cachestat` + `PAGEMAP_SCAN` / `pread64` fallback) through `Host::dirty_pages` ([#1075](https://github.com/motivic-ai/rvisor/pull/1075)) | `KVM_CAP_DIRTY_LOG_RING` with automatic `KVM_GET_DIRTY_LOG` fallback ([#653](https://github.com/motivic-ai/rvisor/pull/653)), exact at 4 KiB over 2 MiB `PDE_PS` | as systrap |
| Live stub handover (M8/M10) | supported via 5-FD `SCM_RIGHTS` export/import + MM-thread lifeline ([#1153](https://github.com/motivic-ai/rvisor/pull/1153)) | checkpoint/restore & M11 pre-copy dirty convergence ([#1133](https://github.com/motivic-ai/rvisor/pull/1133)) | checkpoint/restore |
| vCPU may move between host threads | yes | yes | no: create, run and destroy on one thread |
| Use it for | everything, unless told otherwise | function tests of the KVM & M11 dirty-ring paths; not the default until measured on bare metal | a reference when the other two disagree |

`caps()` reports these differences (`cpu_feature_masking`, `native_dirty_tracking`, `precise_fault_access`, `device_mapping`, `vcpu_thread_movable`, `fp_state`); branch on the capability, never on the backend's name.

## What a caller has to respect

- **Memory comes in two kinds.** `Host::alloc_region` is private warden memory and cannot be mapped into a guest. `Host::alloc_backing` is a swappable `memfd`; `Platform::map` takes extents of it by `RegionId`. Keep a backing registered for as long as any address space maps it: a guest `fork` makes a new stub that has to map it again. Callers needing a `CLOEXEC` descriptor for an existing backing (for example GPU device I/O) use `BackingRegistry::dup_backing_fd(RegionId)` ([#1168](https://github.com/motivic-ai/rvisor/pull/1168)) instead of `/proc/self/fd`.
- **`map`, `protect` and `unmap` may be called while vCPUs of that space run.** `protect` and `unmap` return only once no vCPU can observe the old mapping; the caller does not stop vCPUs first. On systrap they go to a separate thread of the stub and never wait for a running vCPU to trap; on KVM they kick the vCPUs of the space (skipping shootdowns when no page-table entry changed, [#629](https://github.com/motivic-ai/rvisor/pull/629)).
- **`kick` is latched.** A kick before `run` makes the next `run` return `Exit::Kicked` at once; a kick during `run` returns it promptly. A kick is never lost.
- **`run` carries general registers only.** FP and vector state stay in the vCPU and move with `get_fp_state`/`set_fp_state`, sized by `caps().fp_state`. Full XSAVE state (AVX / AVX2 / AVX-512) is preserved across signal delivery and `rt_sigreturn` on all three x86-64 backends ([#466](https://github.com/motivic-ai/rvisor/pull/466), [#715](https://github.com/motivic-ai/rvisor/pull/715)); callers must size buffers from `caps().fp_state` and never assume 512 bytes. Extended XSAVE storage in task tables/snapshots for mid-instruction snapshot and `fork` is tracked in [issue #1382](https://github.com/motivic-ai/rvisor/issues/1382).
- **One vCPU, one guest thread at a time.** Up to 256 vCPUs per address space on systrap. A vCPU is not tied to a space: `run(vcpu, space, ..)` takes both.
- **Syscall-site patching is invisible to the guest and to snapshots** (the patched bytes live in a stub-private copy of the page, never in the backing), `rvisor-kernel-mm`'s `copy_out` faults an unshared write-protected executable page before writing it ([#498](https://github.com/motivic-ai/rvisor/pull/498)), and live stub export unpatches all sites before transfer ([#1153](https://github.com/motivic-ai/rvisor/pull/1153)). `RVISOR_SYSTRAP_PATCH=0` turns patching off.
- **Live stub handover (M8/M10):** Configure `SeccompTrapConfig::lifeline_ns > 0` to enable transferable stubs (zero extra threads; MM thread polls the lifeline socket via `FUTEX_WAIT` timeout + `recvfrom(MSG_PEEK)`). Call `export_space_live` -> transmit `LiveStubExportV1` + `LIVE_STUB_FD_COUNT` (5) FDs over `SCM_RIGHTS` -> `import_space_live` -> `commit_space_handoff` (or `abort_space_handoff` to roll back on Blue). Wired into `rvisor-warden` over `RVHO` in [#1232](https://github.com/motivic-ai/rvisor/pull/1232) (and GPU handover in [#1190](https://github.com/motivic-ai/rvisor/pull/1190)).
- **The vDSO pages are ours to build and the kernel's to map.** `rvisor_kernel_platform::vdso` builds the image and updates the `vvar` page; `rvisor-warden` maps both at the fixed `vdso_reserved` addresses ([#297](https://github.com/motivic-ai/rvisor/pull/297), [#1050](https://github.com/motivic-ai/rvisor/pull/1050)).
- **CPU feature probing & Machine Registry host facts:** `rvisor_kernel_platform::cpu::host_cpu_features()` and `CpuFeatures::guest_view()` drive snapshot/migration compatibility ([#625](https://github.com/motivic-ai/rvisor/pull/625), wired into `rvisor-warden` in [#1083](https://github.com/motivic-ai/rvisor/pull/1083)); `x86_64_host_info()` and `x86_64_ami_cpu_caps_mask()` expose host facts and AMI scheduling capability masks ([#1042](https://github.com/motivic-ai/rvisor/pull/1042), wired into `rvisor-worker` in [#1186](https://github.com/motivic-ai/rvisor/pull/1186)).
- **Stub memory is hostile.** Nothing the warden reads from memory a guest can write is trusted: not a completion, not a result, not a descriptor number. If you add a path between warden and stub, read the module documentation at the top of `systrap/x86_64.rs` first.

## Vivid (x86-64 KVM VMM and monitor)

Vivid (`crates/rvisor-vivid`, `#![forbid(unsafe_code)]`) is the second job runtime beside the warden: a virtual machine monitor where the guest runs its own Linux kernel over KVM. All KVM and guest-memory `unsafe` lives behind safe handles in `rvisor-kernel-platform/src/kvm/` (`Kvm`, `Vm`, `VcpuFd`, `VmExit`, `Machine`, `MachineArch`, `GuestRam`). See [`crates/rvisor-vivid/AGENTS.md`](../../crates/rvisor-vivid/AGENTS.md) and [`docs/designs/vivid-machine.md`](../designs/vivid-machine.md) for full contracts.

- **Boot and devices:** Uncompressed ELF64 Linux direct boot with optional uncompressed cpio initial RAM disk (`--initrd`), virtio over MMIO with split virtqueues, fixed device order (`hvc0` console, optional `/dev/vda` root block, optional `/dev/hvc1` lossless guest-agent byte channel, extra disks `/dev/vdb`.., and `virtio-pmem` mapped memory devices `/dev/pmem0`.. supporting private file mappings or `Mapped::Lazy` userfaultfd-backed resolvers). On x86-64, 6 virtio IRQ lines (ISA 5, 6, 7, 9, 10, 11) and guest physical address width bounded by guest CPUID leaf `0x8000_0008`.
- **Save and restore:** Saves machine configuration, ISA state blob (version 3+ carries a 44-byte header with architecture magic, format version, and SHA-256 machine-view digest so workers can check placement compatibility without booting a monitor), and virtio device state. Supports partly resident RAM restore (`restore_partial` via kernel-mode `userfaultfd`) and `restore_touched_ranges` to prefetch RAM pages a restore itself touches before guest entry.
- **Monitor binary (`rvisor-vivid-monitor`):** Speaks the `rvisor-warden-control` protocol (`StartColdBoot`, `Ready`, `Exec` via `--agent` with `#2530` `admitted_at` deadlines and `close_admission()` drain [#2662](https://github.com/motivic-ai/rvisor/pull/2662), bounded socket send buffer [#2651](https://github.com/motivic-ai/rvisor/pull/2651), `Terminate`, lease fence, atomic `ExitJournal`, `Exited`), supports `--lower-disk` + `--upper-disk` overlay roots with `--initrd`, and `--probe` prints one capability line (`kvm=<0|1> userfaultfd=<0|1> arch=x86_64 overlay=1 agent=1 [view=<sha256>]`). `JobRuntime::Vivid = 2` is reserved in `rvisor-protocol`.
- **Guest fixture:** Built with `cargo xtask fixtures --vivid --vivid-agent built --vivid-initrd --arch x86_64` (pinned Linux 6.1.193, BusyBox + `rvisor-vivid-agent`, `rootfs.ext4`, `rootfs-quota.ext4`, `initrd.cpio`, `MANIFEST`). Point `RVISOR_VIVID_FIXTURE` at the directory.

## Known limits

- Every KVM timing number we have is from nested virtualisation (bare-metal KVM remains hardware-gated under [issue #261](https://github.com/motivic-ai/rvisor/issues/261)).
- Guest `CPUID` cannot be masked on systrap and ptrace where `ARCH_SET_CPUID` is unavailable (`caps().cpu_feature_masking == false`), so a snapshot taken on one CPU model must be restored on a host whose `CpuFeatures` are a superset of the recorded `guest_view()` (`docs/designs/x86-64-cpu-baseline.md`).
- `MapSource::Device` is supported on `PtracePlatform` and `SeccompTrapPlatform`, not `KvmPlatform`.
- In Vivid on x86-64 without ACPI, a Linux guest halts rather than powering off (`guest_reset_and_power_off_are_reported_distinctly` remains `#[ignore]`; design section 7); boot with `reboot=k` for clean reset.

## Numbers

Every number is in a `BENCHMARKS.md` beside the code that produced it, with the command, commit, machine and raw output:

- [`crates/rvisor-kernel-platform/BENCHMARKS.md`](../../crates/rvisor-kernel-platform/BENCHMARKS.md): trap cost, page faults, MM operations, dirty-page scanning (`dirty_pages`, `kvm_dirty_log`), multi-vCPU systrap (`systrap_mt`), adaptive hand-off spin (`systrap_wait`), syscall-site patching, device mappings, `fork_cost`, live stub handover (`live_handover`), vDSO `clock_gettime`, `vcpu_reuse`, `guest_ram_copy`, `ram_missing`, `mm_range_piece`, stub pool, the K2 ring-0 prototypes, and the post-Phase-2 three-column `runtime` + `workloads` scoreboards (`native | runsc | rvisor`).
- [`crates/rvisor-vivid/BENCHMARKS.md`](../../crates/rvisor-vivid/BENCHMARKS.md): `console_probe`, `restore_ram`, `mapped_cold`, `mapped_ahead`, `restore_partial`, and `root_layouts` (private ext4 copy vs shared EROFS lower + private ext4 upper).
- [`crates/rvisor-bench/BENCHMARKS.md`](../../crates/rvisor-bench/BENCHMARKS.md) (devex): the end-to-end runtime scoreboard, `cargo xtask bench runtime --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace`.

One command per benchmark:
- `cargo bench -p rvisor-kernel-platform --bench <trap_cost|trap_split|runsc_scoreboard|systrap_mt|systrap_wait|fork_cost|live_handover|device_map|dirty_pages|kvm_dirty_log|cpu_features|k2_ring0|k3_patch_and_k4|vcpu_reuse|guest_ram_copy|ram_missing|mm_range_piece>`
- `RVISOR_VIVID_FIXTURE=<dir> cargo bench -p rvisor-vivid --bench <console_probe|restore_ram|mapped_cold|mapped_ahead|restore_partial|root_layouts>`

## Design notes

- [`docs/designs/vivid-machine.md`](../designs/vivid-machine.md): Vivid VMM architecture, cross-ISA KVM machine boundary, virtio-mmio devices, Linux direct boot, save/restore, and open power-off question.
- [`docs/designs/k3-patching-and-k4-mpk.md`](../designs/k3-patching-and-k4-mpk.md): syscall-site patching as built, and why in-process MPK isolation was rejected for multi-tenant hosts.
- [`docs/designs/k2-ring0-kvm.md`](../designs/k2-ring0-kvm.md): the warden in guest ring 0; waits on a bare-metal measurement.
- [`docs/designs/x86-64-cpu-baseline.md`](../designs/x86-64-cpu-baseline.md): x86-64 host CPU feature probing, `guest_view()` semantics, and snapshot/migration baseline rules ([#625](https://github.com/motivic-ai/rvisor/pull/625)).

## The development host

AMD Zen 5 (16 cores, 32 threads), 80 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. KVM is nested (AMD-V under Hyper-V), so it is good for function and useless for timing. No protection keys, no `ARCH_SET_CPUID`. AVX-512 is present. The host is shared, so every benchmark is repeated and reported with its spread. Not verified here: bare-metal KVM, Intel hardware (one nested-KVM run on a rented Intel machine is recorded in the platform `BENCHMARKS.md`), kernels before 6.7 other than through injected fallbacks.
