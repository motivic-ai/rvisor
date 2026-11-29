# `rvisor-kernel-platform` Benchmarks — Arm64 vDSO & `vvar` (Package K5)

Recorded to document the measured head-to-head latency of the Package K5 arm64 Linux vDSO (`linux-vdso.so.1`) and seqlock-protected `vvar` data page against trapping `PtracePlatform` `svc #0` syscalls and native Linux `clock_gettime(CLOCK_MONOTONIC)`.

> Kept in a dedicated `BENCHMARKS_VDSO.md` file to avoid merge conflicts with `BENCHMARKS.md` while Package K3 is in flight; the platform lead may fold this into `BENCHMARKS.md` once both branches merge.

## Environment

- **Host hardware:** Apple M3 Pro (arm64, `CNTFRQ_EL0 = 24,000,000 Hz`)
- **Host OS:** macOS `25.1.0` (`Darwin 25.1.0 arm64`)
- **Container:** Docker Desktop `rvisor-dev:arm64` (default Docker seccomp profile; no `--unconfined` or `--privileged`)
- **Guest Linux kernel:** `Linux 6.12.54-linuxkit aarch64` (11 vCPUs, 4 KiB host pages)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`[optimized]`)
- **Measured commit:** `641e09a` (branch `platform-arm64-k5`)

> Note: All Linux measurements below were taken inside Docker Desktop's virtualized `6.12.54-linuxkit` arm64 VM on macOS, not bare-metal Linux. Absolute trap latencies include hypervisor scheduling jitter and cannot be extrapolated to bare-metal Linux or 64-thread scaling. Both back-to-back runs below are reported to show measurement spread.

## Reproducible Command

From the workspace root on macOS (or drop the `docker run ...` prefix on native arm64 Linux):

```sh
docker run --rm --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  cargo test --release -p rvisor-kernel-platform \
    --test acceptance_k5_vdso bench_k5_arm64_vdso_vs_ptrace_vs_native \
    -- --ignored --nocapture
```

## Raw Output (`641e09a`, `--release`, Two Back-to-Back Runs)

### Run 1

```text
=== K5 arm64 Linux vDSO Head-to-Head Benchmark (CNTFRQ_EL0=24000000 Hz) ===
Guest rvisor arm64 vDSO (100,000 calls x 5, 0 traps): avg=22.60 ns/call (min=22.46, max=22.91)
Guest ptrace svc #0 trap (2,000 calls):                    avg=111.91 us/call (111908 ns, p50=109.92 us, p95=131.21 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5): avg=18.98 ns/call (min=18.94, max=19.03)
Native Linux clock_gettime (raw svc #0, 100,000 x 5): avg=233.17 ns/call (min=233.00, max=233.34)
Speedup (rvisor arm64 vDSO vs ptrace svc #0): 4952.7x
```

### Run 2

```text
=== K5 arm64 Linux vDSO Head-to-Head Benchmark (CNTFRQ_EL0=24000000 Hz) ===
Guest rvisor arm64 vDSO (100,000 calls x 5, 0 traps): avg=22.53 ns/call (min=22.48, max=22.64)
Guest ptrace svc #0 trap (2,000 calls):                    avg=111.30 us/call (111297 ns, p50=110.04 us, p95=119.67 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5): avg=18.96 ns/call (min=18.89, max=19.10)
Native Linux clock_gettime (raw svc #0, 100,000 x 5): avg=233.41 ns/call (min=233.22, max=233.83)
Speedup (rvisor arm64 vDSO vs ptrace svc #0): 4940.2x
```

## Summary Table

| Path (`CLOCK_MONOTONIC`) | Sample Size | Run 1 Avg (Spread) | Run 2 Avg (Spread) | Relative to Native vDSO | Notes |
|---|---:|---:|---:|---:|---|
| **Native Linux `clock_gettime` (glibc + Linux kernel vDSO)** | 100,000 × 5 | 18.98 ns (18.94–19.03 ns) | 18.96 ns (18.89–19.10 ns) | 1.00× | Linux 6.12 kernel vDSO via `AT_SYSINFO_EHDR` |
| **Guest rvisor arm64 vDSO (`PtracePlatform`, 0 traps)** | 100,000 × 5 | **22.60 ns** (22.46–22.91 ns) | **22.53 ns** (22.48–22.64 ns) | **1.19×** (+3.6 ns) | Zero traps; `ldar` + `isb; mrs cntvct_el0` + 128-bit `mul`/`umulh` + `udiv`/`msub` |
| **Native Linux `clock_gettime` (raw `svc #0` syscall)** | 100,000 × 5 | 233.17 ns (233.00–233.34 ns) | 233.41 ns (233.22–233.83 ns) | 12.30× | Direct EL0 -> EL1 Linux kernel trap |
| **Guest `PtracePlatform` trapping `svc #0` `SYS_CLOCK_GETTIME`** | 2,000 | 111.91 µs (p50 109.92 µs, p95 131.21 µs) | 111.30 µs (p50 110.04 µs, p95 119.67 µs) | ~5,880× | Full `PTRACE_SYSEMU` + `x7` workaround + warden `LinuxHost::monotonic_nanos()` |

## Decisions Driven by These Measurements

1. **Zero-trap arm64 vDSO delivers a ~4,940–4,953× speedup over `PtracePlatform` `svc #0` traps (22.5 ns vs 111.3–111.9 µs) and runs 10.3× faster than a raw native Linux `svc #0` syscall (233 ns):**
   The rvisor arm64 vDSO sits within ~3.6 ns of native Linux's own kernel vDSO (22.5 ns vs 19.0 ns) while executing inside an untrusted guest address space with zero traps and zero warden wakeups.
2. **Single-cache-line `VvarData` (64 bytes) with `udiv`/`msub` instead of split `(sec, nsec)` subtraction loops:**
   Storing unified 64-bit `mono_base_ns` and `real_base_ns` and using one 128-bit `mul` + `umulh` + shift followed by `udiv` + `msub` by `1_000_000_000` costs only ~3.6 ns vs Linux's multi-word `(sec, nsec)` representation, keeps the entire `VvarData` structure inside one 64-byte cache line, guarantees O(1) execution time even after years of uptime without recalibration, and keeps the complete ELF64 `.text` for all four `__kernel_*` routines to 476 bytes inside a single 4 KiB page.
3. **Fake address dependency (`eor x17, x11, x11; add x17, x9, x17`) + `dmb ishld` instead of a second `isb`:**
   Threading an architectural address dependency from `mrs x11, cntvct_el0` through the `vvar` loads before `dmb ishld` and the closing `ldr w17, [x9]` preserves strict ARMv8 seqlock ordering without touching `sp` (supporting stack-free callers) and avoids a second ~20-cycle `isb`, keeping per-call latency at 22.5 ns with zero torn reads across 200,000-iteration concurrent recalibration stress tests.
4. **Rule H2 layout with Page 1 unmapped guard page (`vvar` at Page 2 = `0x7eff_ffff_2000`, `vdso` at Page 3 = `0x7eff_ffff_3000`):**
   Leaving Page 0 (`0x7eff_ffff_0000`) untouched as `sigreturn_trampoline_page` and Page 1 (`0x7eff_ffff_1000`) as an unmapped guard page separates signal return execution from `vvar` data, keeps `vdso - vvar == 4096` (`adrp x9, -4096`), and preserves every existing R3 Rule H2 contract test verbatim.

---

# x86-64 Linux vDSO & `vvar` (Package K5)

Peer measurement for `crates/rvisor-kernel-platform/src/vdso/x86_64.rs` sharing the exact 64-byte `VvarData` seqlock layout and Rule H2 page layout (`X86_64_VVAR_PAGE = 0x7eff_ffff_2000`, `X86_64_VDSO_PAGE = 0x7eff_ffff_3000`).

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM (invariant TSC calibrated at ~`4.293 GHz`; CPUID leaf `0x15` = 0 on this CPU, using cached 3 × 5 ms tight-sandwich median calibration)
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`[optimized]`)
- **Measured commit:** `fff6bb6` (branch `platform-x86-vdso`)

> Note: Measured inside a virtualized WSL2 Linux 6.18.58 kernel on a shared host; two back-to-back runs are reported to show spread. The CPUID leaf `0x15` hardware frequency path was not exercised on this AMD CPU.

## Reproducible Command

```sh
cargo test --release -p rvisor-kernel-platform \
  --test acceptance_k5_vdso_x86_64 bench_k5_x86_64_vdso_vs_ptrace_vs_native \
  -- --ignored --nocapture
```

## Raw Output (`fff6bb6`, `--release`, Two Back-to-Back Runs)

### Run 1

```text
=== K5 x86-64 Linux vDSO Head-to-Head Benchmark (TSC=4293268407 Hz) ===
Guest rvisor x86-64 vDSO (100,000 calls x 5, 0 traps): avg=18.63 ns/call (min=18.25, max=19.00)
Guest ptrace syscall trap (2,000 calls):                      avg=19.18 us/call (19180 ns, p50=15.57 us, p95=36.87 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5):   avg=15.54 ns/call (min=15.44, max=15.75)
Native Linux clock_gettime (raw syscall, 100,000 x 5): avg=131.26 ns/call (min=130.90, max=131.67)
Speedup (rvisor x86-64 vDSO vs ptrace syscall): 1029.4x
```

### Run 2

```text
=== K5 x86-64 Linux vDSO Head-to-Head Benchmark (TSC=4293271841 Hz) ===
Guest rvisor x86-64 vDSO (100,000 calls x 5, 0 traps): avg=18.53 ns/call (min=18.35, max=18.84)
Guest ptrace syscall trap (2,000 calls):                      avg=19.28 us/call (19279 ns, p50=15.53 us, p95=37.99 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5):   avg=15.73 ns/call (min=15.66, max=15.87)
Native Linux clock_gettime (raw syscall, 100,000 x 5): avg=127.86 ns/call (min=127.54, max=128.21)
Speedup (rvisor x86-64 vDSO vs ptrace syscall): 1040.6x
```

## Summary Table

| Path (`CLOCK_MONOTONIC`) | Sample Size | Run 1 Avg (Spread) | Run 2 Avg (Spread) | Relative to Native vDSO | Notes |
|---|---:|---:|---:|---:|---|
| **Native Linux `clock_gettime` (glibc + Linux kernel vDSO)** | 100,000 × 5 | 15.54 ns (15.44–15.75 ns) | 15.73 ns (15.66–15.87 ns) | 1.00× | Linux 6.18 kernel vDSO |
| **Guest rvisor x86-64 vDSO (`PtracePlatform`, 0 traps)** | 100,000 × 5 | **18.63 ns** (18.25–19.00 ns) | **18.53 ns** (18.35–18.84 ns) | **1.18×–1.20×** (+2.8–3.1 ns) | Zero traps; `lfence; rdtsc` + branchless `cmovb` + 128-bit `mul`/`shrd` + `div` |
| **Native Linux `clock_gettime` (raw `syscall`)** | 100,000 × 5 | 131.26 ns (130.90–131.67 ns) | 127.86 ns (127.54–128.21 ns) | 8.13×–8.45× | Direct Ring-3 -> Ring-0 Linux kernel trap |
| **Guest `PtracePlatform` trapping `syscall` `SYS_CLOCK_GETTIME`** | 2,000 | 19.18 µs (p50 15.57 µs, p95 36.87 µs) | 19.28 µs (p50 15.53 µs, p95 37.99 µs) | ~1,230× | Full `PTRACE_SYSEMU` + warden `LinuxHost::monotonic_nanos()` |

## Decisions Driven by These Measurements

1. **Zero-trap x86-64 vDSO delivers ~1,029×–1,041× speedup over `PtracePlatform` traps (`18.5–18.6 ns` vs `19.2–19.3 µs`) and beats native raw `syscall` by ~7× (`128–131 ns`):**
   Matches native Linux kernel vDSO within ~3 ns while running strictly inside a single 4 KiB ELF64 page (521 bytes of position-independent, stack-free `.text`), sharing the exact 64-byte `VvarData` ABI with arm64.
2. **Check `mult == 0` / invalid `shift` BEFORE `lfence; rdtsc`:**
   Checking calibration validity prior to `rdtsc` guarantees that guests under non-invariant TSC or `PR_TSC_SIGSEGV` (`CR4.TSD = 1`), as well as snapshots restored via `VvarUpdater::from_restored_raw()` or explicitly cleared with `set_fallback_required()`, fall back cleanly to raw `syscall` without ever executing `rdtsc`.
