# Platform (arm64) swath handbook

For the other leads: what the arm64 side of `rvisor-kernel-arch` and `rvisor-kernel-platform` gives you on `main` today, what it does not, and how to run it. Plans, open decisions and traps are in `docs/roadmap/platform-arm64.md`; every number is in `crates/rvisor-kernel-platform/BENCHMARKS.md` with its command, commit, machine and raw output.

Talk to this swath in an issue titled `[to:platform-arm64] ...`. Shapes shared with the x86-64 side are agreed on issue #7. Hardware this swath lacks is tracked on issue #14.

## What you can rely on

### Backends (`rvisor_kernel_platform`, Linux arm64, 4 KiB host pages only)

| | `SeccompTrapPlatform` | `PtracePlatform` |
|---|---|---|
| Role | the arm64 warden's default | fallback, `RVISOR_PLATFORM=ptrace` |
| How a guest syscall is caught | `SECCOMP_RET_TRAP` in a stub process, hand-off over shared memory | `PTRACE_SYSEMU` |
| `caps().precise_fault_access` | `true` (read, write or execute from `ESR_EL1`) | `false` (`Access::UNKNOWN`; the memory manager infers) |
| `caps().device_mapping` | `false` | `true` (the gpu swath's #364) |
| `caps().cpu_feature_masking`, `native_dirty_tracking` | `false`, `false` | `false`, `false` |
| `caps().vcpu_thread_movable` | `true` | `true` |
| FP state carried | FPSIMD, 528 bytes (`DEFAULT_FP_LAYOUT`) | the same |
| Several vCPUs of one address space at once | **no, until #322**: they share one stub thread, so a guest thread that spins without trapping starves its siblings (issue #298) | yes |
| Needs | `seccomp`, `pidfd_open`, memfd sealing; works under Docker's default seccomp filter, with one caveat: under an outer `SECCOMP_RET_ERRNO` profile (Docker default, Kubernetes `RuntimeDefault`) a narrow set of calls (container-blocked syscall numbers with `x0`'s low half at -514 or -516 and a non-trivial high half) gets the outer errno instead of rvisor's handling. Workers with no outer filter are unaffected | `ptrace` of its own children; works under Docker's default filter |

Both enforce `ARM64_LAYOUT` from `rvisor-kernel-arch` (Rule H2): guest mappings only inside `user_mappable`, the stub entirely inside `stub_reserved`, the signal-return trampoline at its fixed page. Both are built with `new()` or `with_registry(Arc<BackingRegistry>)`; the seccomp-trap one also takes a `SeccompTrapConfig` (`with_config`, `with_registry_and_config`), whose one knob is how long both sides spin before sleeping on a futex (default 50 µs; `SeccompTrapConfig::pure_futex()` for none).

There is no arm64 `KvmPlatform`. It cannot be developed on the hardware the project has (roadmap, step 7).

Three limits a caller will meet:

- **A guest is still told nothing about the CPU.** `AT_HWCAP` and `AT_HWCAP2` are 0 on arm64 until the kernel swath sets them (#457): glibc and libgcc take baseline code, no LSE atomics, no CRC, AES or SHA instructions (CRC32C 56x and SHA-256 7.9x slower on Neoverse V1). The policy is decided and its platform half is on `main` (`docs/designs/arm64-cpu-baseline.md`): the guest is to be shown `CpuFeatures::guest_view()` of `host_cpu_features()`, the bits whose instructions keep no state beyond the general registers, NZCV and FPSIMD (`hwcap::GUEST`, `hwcap2::GUEST`), and never SVE, SME, PAC, BTI, MTE or `HWCAP_CPUID`. `mrs` of the ID registers still returns the host's values.
- **SVE state is not carried, and pointer-authentication keys are off.** Only the FPSIMD image is saved and restored. A guest that runs SVE anyway keeps `z` and `p` (and, by the same mechanism, `FFR`) on `SeccompTrapPlatform` until the next FP reload (signal delivery, `rt_sigreturn`, stop-the-world, a vCPU move) and loses them at every resume on `PtracePlatform` (`tests/arm64_cpu_state.rs`, run at 128 and 256 bits); one that obeys its auxv never runs SVE. Every stub turns the guest's PAC address keys off, so signed pointers survive a restore into another process; the cost per trap is about one 41.7 ns tick on the M3 Pro and has not been measured cleanly on native hardware, and on a PAC host with a kernel before 5.13 it cannot be done (`guest_pac_keys_disabled()` returns false).
- **The host needs a 48-bit user address space.** `ARM64_LAYOUT` puts the stub at `0x7f00_0000_0000` and above. The constructors check only the page size, so a 39-bit host fails later, when the first address space is created. Read from the layout; not run on such a host.

### Host (`LinuxHost`, `PortableHost`, `BackingRegistry`)

- `LinuxHost` implements `rvisor_kernel_core::Host` with raw syscalls and no external crate, the same code on arm64 and x86-64. `alloc_region` returns a fresh private anonymous mapping every time (zero-filled, advised `MADV_NOHUGEPAGE`); backings a guest maps are memfds registered in the `BackingRegistry`, which keeps each descriptor open for as long as a platform may still map it.
- `dirty_pages` uses `PAGEMAP_SCAN` where the kernel has it (6.7 and later) and falls back to batched `pread64` of `/proc/self/pagemap`; private file mappings always use the fallback.
- `register_readonly_file` and `register_readonly_path` give a source id for `map_readonly_private`; a descriptor not opened `O_RDONLY` is refused.
- `PortableHost` keeps non-Linux builds (macOS) compiling and unit-testable. It runs no guest.

### Arch module (`rvisor_kernel_arch::arm64`, a shared contract crate)

`Regs`, `FpState`, `CpuFeatures`, `ARM64_LAYOUT`, the `Arch` trait items, the arm64 `rt_sigframe` (4,688 bytes, `fpsimd_context` only) with `build_rt_sigframe`, `parse_rt_sigframe` and `restore_rt_sigframe`, the trampoline bytes, the arm64 syscall numbers, and the shared ELF64 parser and initial-stack builder. `#![forbid(unsafe_code)]`, no dependency but `rvisor-kernel-abi`. Changes go through `[contract]` pull requests.

### vDSO

`build_arm64_vdso_image`, `install_arm64_vdso`, `VvarUpdater` and friends exist and are tested at platform level: `__kernel_clock_gettime`, `__kernel_gettimeofday`, `__kernel_clock_getres`, `__kernel_rt_sigreturn`, one `vvar` page read under a seqlock. **The warden does not map them into guests on `main`**, so every guest `clock_gettime` traps. #297 wires them through `guest_vdso_for_host` and `PooledVvar` (with it, `install_arm64_vdso` has only test callers, and the `vvar` page is rebuilt on restore rather than carried in the snapshot); a guest `clock_gettime` then costs 22.5 ns in the development VM instead of a trap.

## What it costs

Native arm64 machine (4 vCPUs Neoverse-V1, Linux 7.0, a rented VM), medians of 5 runs; the rvisor column is the backend under a 6-syscall runner:

| | native | `runsc --platform=systrap` | `SeccompTrapPlatform` | `PtracePlatform` |
|---|---:|---:|---:|---:|
| `getpid` | 0.22 µs | 3.83 µs | 2.35 µs | 30.2 µs |
| `mmap` + touch, per 4 KiB page (rvisor: one platform fault per page; native and `runsc`: their kernel's choice) | 1.36 µs | 2.29 µs | 10.5 µs | 48.1 µs |
| the same, range installed up front | | | 1.85 µs | 1.91 µs |

Per-operation costs on the same machine shape, another session: seccomp-trap `map` 5.1 µs, `protect` 1.0 µs, `unmap` 1.4 µs for a 4 KiB range; ptrace about 18 µs each.

What that means for callers:

- A fault costs a trap plus a `map`; installing the whole range at `mmap` cost 1.85 µs per page against 10.5 µs faulting each page (seccomp-trap, native). Install ranges, not pages, wherever the policy allows. How one `map` call's cost grows with its length was not measured on arm64.
- A trap on the default backend is cheaper than `runsc`'s on arm64. On ptrace a trap costs about 13 times as much, a lazy fault about 5 times and an MM operation 4 to 18 times; an installed range costs the same. Use ptrace to debug, not to measure.
- The seccomp-trap hand-off spins for up to 50 µs on both sides. On a host with fewer cores than running vCPUs that has not been measured.

## How to run the arm64 side

On an arm64 Linux host, plain `cargo`. On an arm64 Mac, in the development container:

```sh
cargo xtask linux-test rvisor-kernel-platform            # the crate's tests
docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 \
  timeout 900 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
```

Other benches: `trap_cost`, `dirty_pages`. `runsc_scoreboard` leaves the `runsc` cells empty, with the reason, where `runsc` is not installed.

The container has no `curl`, and `cargo xtask fixtures` needs it once for busybox (issue #388): fetch the package on the host and save it as `target/fixtures/downloads/aarch64-busybox-static-1.37.0-r14.apk` first (the name must match exactly; its checksum is verified).

## What cannot be checked on this swath's machine

The development machine is an Apple M3 Pro; Linux arm64 runs in Docker's VM (Linux 6.12, 11 vCPUs, 7.7 GiB, Docker's seccomp filter). It has no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE, a 24 MHz counter and THP `always`. So arm64 KVM, write-protect dirty tracking, any `runsc` column, anything about SVE state, and anything about many cores or much memory are measured on a rented native arm64 machine through the orchestrator (issue #14) or not at all, and are reported as such. Bare-metal arm64 has not been available.
