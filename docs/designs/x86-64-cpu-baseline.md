# x86-64 guest CPU: what a guest is shown, and what the platform carries

**Status:** platform and contract half built (`rvisor-kernel-arch::x86_64::cpuid_guest` and `CpuFeatures::guest_view`; `rvisor-kernel-platform::host_cpu_features` on Linux x86-64); scheduling fingerprints (`control`, #519) and snapshot baseline recording/checking (`kernel`, M11) consume `host_cpu_features().guest_view()`.
**Peer doc:** `docs/designs/arm64-cpu-baseline.md`.

## What an x86-64 guest sees across backends

Unlike arm64 (where userspace discovers optional ISA features primarily from `AT_HWCAP` / `AT_HWCAP2`), x86-64 userspace (glibc IFUNC resolvers, OpenSSL, Go, Rust `std_detect`) executes `CPUID` and `XGETBV(0)` directly at Ring 3.

| surface | `SeccompTrapPlatform` (`systrap`) and `PtracePlatform` (`ptrace`) | `KvmPlatform` (`kvm`) |
|---|---|---|
| `CPUID` at Ring 3 | executes directly on the host CPU (Linux does not trap `CPUID` unless `ARCH_SET_CPUID` is disabled) | intercepted by KVM; programmed via `KVM_SET_CPUID2` and capped to `FXSAVE_FP_LAYOUT` (`XFEATURE_MASK_FPSSE = 0x3`, stripping AVX/FMA/F16C/AVX2/AVX-512 and FSGSBASE) |
| `XGETBV(0)` (`XCR0`) | executes directly on the host CPU when `OSXSAVE` is set | returns guest `XCR0`, capped to `XFEATURE_MASK_FPSSE` (`0x3`) |
| `AT_PLATFORM` | `x86_64` (`build_initial_stack`) | `x86_64` |
| `AT_HWCAP` / `AT_HWCAP2` | 0, 0 by default (x86-64 Linux userspace relies on `CPUID`, not `AT_HWCAP`) | 0, 0 by default |
| `/proc/cpuinfo` | kernel swath (`rvisor-kernel-fs`) | kernel swath (`rvisor-kernel-fs`) |

## Where a guest thread's FP/vector state goes on x86-64

`rvisor-kernel-arch::x86_64::FpState` is the 512-byte FXSAVE area (`XFEATURE_MASK_FPSSE = x87 | SSE`), and `build_rt_sigframe` emits the 580-byte FPSSE `_xstate` frame.

| event | GPRs, `rip`, `eflags`, `fs_base`/`gs_base` | FXSAVE (x87 + `xmm0..=xmm15`, `mxcsr`) | Extended XSAVE (`ymm`, `k0..=k7`, `zmm`) |
|---|---|---|---|
| syscall trap | carried in `Regs` | systrap: stays live in the stub thread; ptrace: read/written via `NT_PRFPREG`; kvm: carried in vCPU FPU/XSAVE | systrap: stays live in the stub thread; ptrace: dropped when `NT_PRFPREG` is written; kvm: disabled via CPUID + `XCR0` cap |
| fault, kick, no FP reload | carried | systrap/kvm: stays live; ptrace: rewritten from platform copy | systrap: preserved by host signal frame until an FP reload; ptrace: dropped on resume; kvm: disabled |
| guest signal delivery and `rt_sigreturn` | in guest `rt_sigframe` | 512-byte FXSAVE inside 580-byte `_xstate` | not carried in the 580-byte `_xstate`; `set_fp_state` reloads FXSAVE only |
| stop-the-world park / vCPU move / `set_fp_state` | carried | reloaded via `get_fp_state` / `set_fp_state` | lost (FXSAVE-only `FpState` today; full XSAVE state requires variable-sized XSAVE buffers) |
| snapshot, restore | in the manifest | in the manifest | not captured until XSAVE snapshot support lands; `KvmPlatform` already caps guests to `XFEATURE_MASK_FPSSE` |

## Policy

1. **Host probe (`rvisor_kernel_platform::host_cpu_features`).** On Linux x86-64, probes the raw host `CpuFeatures` using `CPUID` leaves `0`, `1`, `7` (subleaves `0` and `1`), `0x8000_0000`, `0x8000_0001`, and `0x8000_0008`, plus `XGETBV(0)` when `CPUID(1).ECX[27]` (`OSXSAVE`) is set (otherwise `xcr0 = 0`). `XTILE_DATA` (`XCR0` bit 18, Intel AMX) is masked off because Linux omits it from default task state until `arch_prctl(ARCH_REQ_XCOMP_PERM)`.
2. **Guest view allowlist (`rvisor_kernel_arch::x86_64::cpuid_guest` and `CpuFeatures::guest_view`).** Projects a raw `CpuFeatures` to the normalized Ring-3 guest-visible baseline:
   - **Included:** unprivileged Ring-3 ISA feature bits across `LEAF1_ECX`, `LEAF1_EDX`, `LEAF7_EBX`, `LEAF7_ECX`, `LEAF7_EDX`, `LEAF7_1_EAX`, `EXT_LEAF1_ECX`, `EXT_LEAF1_EDX`, and `XCR0` (`FPSSE | YMM | OPMASK | ZMM_HI256 | HI16_ZMM`).
   - **Excluded:** supervisor, privileged, hypervisor, mitigation-control, and unmanaged-state bits (e.g. `VMX`, `SMX`, `X2APIC`, `HYPERVISOR`, `APIC`, `MTRR`, `PAT`, `SGX`, `SMEP`, `SMAP`, `INVPCID`, `MPX`, `UMIP`, `PKU`, `OSPKE`, `PKS`, `LA57`, `AMX_*`, `MD_CLEAR`, `IBRS`/`IBPB`/`STIBP`/`SSBD`, `SVM`, and `XCR0` bits outside `cpuid_guest::XCR0`).
   - **Normalized fields:** `vendor_id` (`[0; 12]`), `_pad` (`0`), and `reserved` (`[0; 2]`) are zeroed so the 72-byte `#[repr(C)]` struct hashes deterministically with zero padding ambiguity across Intel and AMD hosts that expose the same Ring-3 ISA.
   - **Geometry preserved:** `clflush_size`, `phys_addr_bits`, and `virt_addr_bits` are preserved because userspace caches `CLFLUSH` line size and `is_superset_of` enforces exact `clflush_size` matching and `>=` address-width compatibility.
   - **`XCR0` architectural consistency:** if `OSXSAVE` is clear, `xcr0` is zeroed; if `YMM` is clear in `xcr0` or `AVX` is clear in `leaf1_ecx`, `YMM` and AVX-512 bits are cleared; if any of the three AVX-512 `XCR0` bits (`OPMASK`, `ZMM_HI256`, `HI16_ZMM`) is missing, all three are cleared.
   - **Invariants:** `guest_view()` is idempotent (`f.guest_view().guest_view() == f.guest_view()`) and always satisfied by its source (`f.is_superset_of(&f.guest_view())`).
3. **Scheduling fingerprint and snapshot restore.**
   - **`control` (#519):** worker registration computes the host's CPU scheduling fingerprint by hashing `host_cpu_features().guest_view()` (rather than raw `/proc/cpuinfo` flags), so hosts differing only in vendor string, hypervisor bit, or supervisor features land in the same compatibility class.
   - **`kernel` (M11 snapshots):** the warden records `guest_view()` in the snapshot manifest (for KVM, `kvm.host_cpu_features().guest_view()`, which already reflects the `FXSAVE_FP_LAYOUT` cap; for systrap/ptrace, `host_cpu_features().guest_view()`). Restore is permitted when `host_cpu_features().is_superset_of(&recorded)`.
4. **Relationship to `KvmPlatform::host_cpu_features()`.** `KvmPlatform::host_cpu_features()` returns the KVM-supported baseline already constrained to `FXSAVE_FP_LAYOUT` (`XFEATURE_MASK_FPSSE`). Calling `.guest_view()` on it strips privileged/hypervisor bits while preserving the `FXSAVE` cap, and any host with a superset of those features satisfies `is_superset_of`.

## Who does what

- `rvisor-kernel-arch` (`[contract]`): `x86_64::cpuid_guest`, `XFEATURE_MASK_*` vector constants, and `x86_64::CpuFeatures::guest_view`.
- `rvisor-kernel-platform` (`[platform]`): `host_cpu_features()` on Linux x86-64 (mirroring arm64).
- `rvisor-worker` (`control`, #519): compute scheduling CPU fingerprint from `host_cpu_features().guest_view()`.
- `rvisor-warden` / `rvisor-warden-snapshot` (`kernel`, M11): record `guest_view()` in snapshot manifests and check `host_cpu_features().is_superset_of(&recorded)` on restore.
