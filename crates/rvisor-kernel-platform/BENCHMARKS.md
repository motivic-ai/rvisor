# `rvisor-kernel-platform` Benchmarks

Recorded per Issue #51 and root `AGENTS.md` to document reproducible latency/throughput measurements and the implementation decisions they drove for `LinuxHost`, the arm64 Linux `PtracePlatform` (Package R3), and the arm64 Linux `SeccompTrapPlatform` (Package K3).

---

## Package K3: Head-to-Head Arm64 Native vs. `PtracePlatform` vs. `SeccompTrapPlatform`

### Environment

- **Host hardware:** Apple M3 Pro (arm64)
- **Host OS:** macOS `25.1.0` (`Darwin 25.1.0 RELEASE_ARM64_T6030 arm64`)
- **Container:** Docker Desktop `rvisor-dev:arm64` (default Docker seccomp profile; no `--unconfined` or `--privileged`)
- **Guest Linux kernel:** `6.12.54-linuxkit #1 SMP aarch64 GNU/Linux` (11 vCPUs, 4 KiB host pages)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Measured commit:** `633d566` (branch `platform-arm64-k3`)

> Note: All Linux measurements below were taken inside Docker Desktop's virtualized `6.12.54-linuxkit` arm64 VM on macOS, not bare-metal Linux. Three back-to-back invocations were run at commit `633d566` to report run-to-run spread on the virtualized host. Bare-metal Linux and 64-thread scaling were not measured on this machine.

### Reproducible Command

From the workspace root on macOS (or drop the `docker run ...` prefix on native arm64 Linux):

```sh
docker run --rm --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  cargo test --release -p rvisor-kernel-platform \
    --test acceptance_k3 bench_k3_head_to_head_native_ptrace_vs_systrap \
    -- --ignored --nocapture
```

### Summary Table (3 Back-to-Back Runs at `633d566`, `--release`)

All latencies in microseconds (`µs`), reported as `min–max` range across the 3 runs (`avg` and `p50`):

| Backend / Mode | `svc #0` (avg / p50) | Page Fault (avg / p50) | `map` 4 KiB (avg / p50) | `protect` 4 KiB (avg / p50) | `unmap` 4 KiB (avg / p50) | `kick` cross-thread (avg / p50) |
|---|---:|---:|---:|---:|---:|---:|
| Native Linux `getpid` (`n=50,000`) | 0.197–0.198 / — | — | — | — | — | — |
| `PtracePlatform` (production `x7` workaround) | 94.79–110.51 / 106.79–109.71 | 74.54–75.95 / 73.71–74.92 | 72.27–77.30 / 73.54–75.25 | 70.04–75.51 / 72.00–73.71 | 70.47–76.50 / 72.38–74.08 | 69.53–76.54 / 69.92–71.29 |
| `SeccompTrapPlatform` (`spin_ns = 0`, pure futex) | 37.99–38.86 / 37.62–38.42 | 38.82–40.47 / 38.12–39.38 | 39.23–40.99 / 38.83–40.62 | 37.44–38.58 / 36.92–38.17 | 37.77–39.62 / 37.42–39.25 | 53.32–58.48 / 52.88–55.71 |
| `SeccompTrapPlatform` (`spin_ns = 10_000`, 10 µs) | 1.43–1.54 / 1.38–1.42 | 1.42–1.99 / 1.38–1.42 | 1.85–3.44 / 1.08 | 1.20–2.63 / 0.54 | 1.43–2.76 / 0.71 | 53.67–75.49 / 52.54–60.54 |
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, 50 µs default)** | **1.45–1.53 / 1.38–1.42** | **1.45–1.47 / 1.38** | **1.26–1.34 / 1.04–1.08** | **0.56–0.64 / 0.50–0.54** | **0.78–0.86 / 0.71** | **54.78–76.06 / 54.46–65.58** |
| `SeccompTrapPlatform` (`spin_ns = 200_000`, 200 µs) | 1.42–1.56 / 1.38–1.42 | 1.41–1.46 / 1.38–1.42 | 1.18–1.47 / 1.08 | 0.53–0.59 / 0.54 | 0.74–0.93 / 0.71 | 55.09–60.39 / 50.38–55.71 |

Headline speedups of default `SeccompTrapPlatform` (`spin_ns = 50_000`) over `PtracePlatform` across the 3 runs:
- **`svc #0` round-trip:** **65.5×–75.5×** faster avg (**76.7×–79.8×** p50), and **25.4×–26.3×** faster than pure-futex (`spin_ns = 0`).
- **Page-fault round-trip:** **51.4×–51.7×** faster avg (while additionally reporting exact `ESR_MAGIC` `Access::READ`/`WRITE`/`EXEC` instead of `Access::UNKNOWN`).
- **`Platform::map` / `protect` / `unmap` (4 KiB):** **57×–60×** (`map`), **117×–135×** (`protect`), **89×–91×** (`unmap`) faster avg.
- **`Platform::kick`:** The benchmark sleeps 1 ms before sending `kick()`, intentionally letting the warden's 50 µs spin window expire into `FUTEX_WAIT` so long-running guests consume zero host polling CPU.

### Raw Output (`633d566`, `--release`, 3 Back-to-Back Runs)

```text
================ RUN 1 (commit 633d566) ================
=== K3 Head-to-Head arm64 Linux Platform Benchmarks ===
[Native Linux getpid] (n=50000): avg=0.198 us (198.3 ns/call)
[PtracePlatform (production)]
  svc #0 round-trip (n=2000): avg=109.24 us, p50=108.67 us, p95=117.00 us
  page-fault trap   (n=1000):   avg=74.54 us, p50=73.71 us, p95=80.42 us
  Platform::map     (n=500):    avg=76.79 us, p50=75.25 us, p95=88.38 us
  Platform::protect (n=500):    avg=74.70 us, p50=73.71 us, p95=83.83 us
  Platform::unmap   (n=500):    avg=75.16 us, p50=74.08 us, p95=84.67 us
  Platform::kick    (n=50):     avg=71.66 us, p50=71.29 us, p95=78.25 us
[SeccompTrapPlatform (pure futex, spin_ns=0)]
  svc #0 round-trip (n=5000): avg=38.86 us, p50=38.21 us, p95=46.29 us
  page-fault trap   (n=2000):   avg=40.47 us, p50=38.83 us, p95=47.88 us
  Platform::map     (n=500):    avg=40.45 us, p50=39.58 us, p95=48.62 us
  Platform::protect (n=500):    avg=38.33 us, p50=37.54 us, p95=43.54 us
  Platform::unmap   (n=500):    avg=38.98 us, p50=38.21 us, p95=44.25 us
  Platform::kick    (n=50):     avg=55.73 us, p50=54.42 us, p95=67.25 us
[SeccompTrapPlatform (spin_ns=10000)]
  svc #0 round-trip (n=5000): avg=1.54 us, p50=1.38 us, p95=1.46 us
  page-fault trap   (n=2000):   avg=1.42 us, p50=1.38 us, p95=1.46 us
  Platform::map     (n=500):    avg=3.44 us, p50=1.08 us, p95=39.58 us
  Platform::protect (n=500):    avg=2.63 us, p50=0.54 us, p95=38.50 us
  Platform::unmap   (n=500):    avg=2.76 us, p50=0.71 us, p95=38.38 us
  Platform::kick    (n=50):     avg=54.86 us, p50=53.54 us, p95=61.25 us
  => speedup vs PtracePlatform: 70.92x avg (79.03x p50); vs pure-futex: 25.22x avg (27.79x p50)
[SeccompTrapPlatform (spin_ns=50000)]
  svc #0 round-trip (n=5000): avg=1.53 us, p50=1.42 us, p95=1.71 us
  page-fault trap   (n=2000):   avg=1.45 us, p50=1.38 us, p95=1.46 us
  Platform::map     (n=500):    avg=1.34 us, p50=1.08 us, p95=2.12 us
  Platform::protect (n=500):    avg=0.64 us, p50=0.50 us, p95=0.54 us
  Platform::unmap   (n=500):    avg=0.83 us, p50=0.71 us, p95=0.92 us
  Platform::kick    (n=50):     avg=58.92 us, p50=57.75 us, p95=65.29 us
  => speedup vs PtracePlatform: 71.30x avg (76.74x p50); vs pure-futex: 25.36x avg (26.98x p50)
[SeccompTrapPlatform (spin_ns=200000)]
  svc #0 round-trip (n=5000): avg=1.42 us, p50=1.42 us, p95=1.46 us
  page-fault trap   (n=2000):   avg=1.46 us, p50=1.38 us, p95=1.46 us
  Platform::map     (n=500):    avg=1.25 us, p50=1.08 us, p95=1.54 us
  Platform::protect (n=500):    avg=0.57 us, p50=0.54 us, p95=0.67 us
  Platform::unmap   (n=500):    avg=0.93 us, p50=0.71 us, p95=1.04 us
  Platform::kick    (n=50):     avg=59.75 us, p50=55.71 us, p95=102.58 us
  => speedup vs PtracePlatform: 76.70x avg (76.74x p50); vs pure-futex: 27.28x avg (26.98x p50)

================ RUN 2 (commit 633d566) ================
=== K3 Head-to-Head arm64 Linux Platform Benchmarks ===
[Native Linux getpid] (n=50000): avg=0.197 us (196.9 ns/call)
[PtracePlatform (production)]
  svc #0 round-trip (n=2000): avg=110.51 us, p50=109.71 us, p95=118.46 us
  page-fault trap   (n=1000):   avg=75.20 us, p50=74.83 us, p95=80.58 us
  Platform::map     (n=500):    avg=77.30 us, p50=75.21 us, p95=89.58 us
  Platform::protect (n=500):    avg=75.51 us, p50=73.42 us, p95=87.42 us
  Platform::unmap   (n=500):    avg=76.50 us, p50=73.79 us, p95=88.33 us
  Platform::kick    (n=50):     avg=69.53 us, p50=69.92 us, p95=79.71 us
[SeccompTrapPlatform (pure futex, spin_ns=0)]
  svc #0 round-trip (n=5000): avg=38.38 us, p50=38.42 us, p95=43.00 us
  page-fault trap   (n=2000):   avg=40.11 us, p50=39.38 us, p95=45.33 us
  Platform::map     (n=500):    avg=40.99 us, p50=40.62 us, p95=45.46 us
  Platform::protect (n=500):    avg=38.58 us, p50=38.17 us, p95=43.29 us
  Platform::unmap   (n=500):    avg=39.62 us, p50=39.25 us, p95=44.42 us
  Platform::kick    (n=50):     avg=58.48 us, p50=55.71 us, p95=68.38 us
[SeccompTrapPlatform (spin_ns=10000)]
  svc #0 round-trip (n=5000): avg=1.45 us, p50=1.42 us, p95=1.46 us
  page-fault trap   (n=2000):   avg=1.45 us, p50=1.42 us, p95=1.50 us
  Platform::map     (n=500):    avg=2.11 us, p50=1.08 us, p95=2.12 us
  Platform::protect (n=500):    avg=1.29 us, p50=0.54 us, p95=0.58 us
  Platform::unmap   (n=500):    avg=1.55 us, p50=0.71 us, p95=0.96 us
  Platform::kick    (n=50):     avg=75.49 us, p50=60.54 us, p95=155.25 us
  => speedup vs PtracePlatform: 76.29x avg (77.42x p50); vs pure-futex: 26.49x avg (27.11x p50)
[SeccompTrapPlatform (spin_ns=50000)]
  svc #0 round-trip (n=5000): avg=1.46 us, p50=1.38 us, p95=1.46 us
  page-fault trap   (n=2000):   avg=1.46 us, p50=1.38 us, p95=1.46 us
  Platform::map     (n=500):    avg=1.31 us, p50=1.08 us, p95=1.62 us
  Platform::protect (n=500):    avg=0.56 us, p50=0.50 us, p95=0.67 us
  Platform::unmap   (n=500):    avg=0.86 us, p50=0.71 us, p95=0.96 us
  Platform::kick    (n=50):     avg=76.06 us, p50=65.58 us, p95=127.79 us
  => speedup vs PtracePlatform: 75.51x avg (79.79x p50); vs pure-futex: 26.22x avg (27.94x p50)
[SeccompTrapPlatform (spin_ns=200000)]
  svc #0 round-trip (n=5000): avg=1.56 us, p50=1.42 us, p95=2.33 us
  page-fault trap   (n=2000):   avg=1.46 us, p50=1.42 us, p95=1.46 us
  Platform::map     (n=500):    avg=1.47 us, p50=1.08 us, p95=2.00 us
  Platform::protect (n=500):    avg=0.59 us, p50=0.54 us, p95=0.67 us
  Platform::unmap   (n=500):    avg=0.91 us, p50=0.71 us, p95=0.96 us
  Platform::kick    (n=50):     avg=60.39 us, p50=50.38 us, p95=114.29 us
  => speedup vs PtracePlatform: 70.69x avg (77.48x p50); vs pure-futex: 24.55x avg (27.13x p50)

================ RUN 3 (commit 633d566) ================
=== K3 Head-to-Head arm64 Linux Platform Benchmarks ===
[Native Linux getpid] (n=50000): avg=0.197 us (196.8 ns/call)
[PtracePlatform (production)]
  svc #0 round-trip (n=2000): avg=94.79 us, p50=106.79 us, p95=119.88 us
  page-fault trap   (n=1000):   avg=75.95 us, p50=74.92 us, p95=84.38 us
  Platform::map     (n=500):    avg=72.27 us, p50=73.54 us, p95=88.33 us
  Platform::protect (n=500):    avg=70.04 us, p50=72.00 us, p95=87.08 us
  Platform::unmap   (n=500):    avg=70.47 us, p50=72.38 us, p95=85.54 us
  Platform::kick    (n=50):     avg=76.54 us, p50=71.00 us, p95=100.83 us
[SeccompTrapPlatform (pure futex, spin_ns=0)]
  svc #0 round-trip (n=5000): avg=37.99 us, p50=37.62 us, p95=41.67 us
  page-fault trap   (n=2000):   avg=38.82 us, p50=38.12 us, p95=43.33 us
  Platform::map     (n=500):    avg=39.23 us, p50=38.83 us, p95=44.00 us
  Platform::protect (n=500):    avg=37.44 us, p50=36.92 us, p95=41.58 us
  Platform::unmap   (n=500):    avg=37.77 us, p50=37.42 us, p95=42.25 us
  Platform::kick    (n=50):     avg=53.32 us, p50=52.88 us, p95=58.12 us
[SeccompTrapPlatform (spin_ns=10000)]
  svc #0 round-trip (n=5000): avg=1.43 us, p50=1.38 us, p95=1.46 us
  page-fault trap   (n=2000):   avg=1.99 us, p50=1.42 us, p95=1.62 us
  Platform::map     (n=500):    avg=1.85 us, p50=1.08 us, p95=1.71 us
  Platform::protect (n=500):    avg=1.20 us, p50=0.54 us, p95=0.58 us
  Platform::unmap   (n=500):    avg=1.43 us, p50=0.71 us, p95=1.71 us
  Platform::kick    (n=50):     avg=53.67 us, p50=52.54 us, p95=60.83 us
  => speedup vs PtracePlatform: 66.46x avg (77.67x p50); vs pure-futex: 26.64x avg (27.36x p50)
[SeccompTrapPlatform (spin_ns=50000)]
  svc #0 round-trip (n=5000): avg=1.45 us, p50=1.38 us, p95=1.50 us
  page-fault trap   (n=2000):   avg=1.47 us, p50=1.38 us, p95=1.46 us
  Platform::map     (n=500):    avg=1.26 us, p50=1.04 us, p95=1.88 us
  Platform::protect (n=500):    avg=0.56 us, p50=0.54 us, p95=0.58 us
  Platform::unmap   (n=500):    avg=0.78 us, p50=0.71 us, p95=0.83 us
  Platform::kick    (n=50):     avg=54.78 us, p50=54.46 us, p95=59.42 us
  => speedup vs PtracePlatform: 65.49x avg (77.67x p50); vs pure-futex: 26.25x avg (27.36x p50)
[SeccompTrapPlatform (spin_ns=200000)]
  svc #0 round-trip (n=5000): avg=1.42 us, p50=1.38 us, p95=1.46 us
  page-fault trap   (n=2000):   avg=1.41 us, p50=1.38 us, p95=1.42 us
  Platform::map     (n=500):    avg=1.18 us, p50=1.08 us, p95=1.46 us
  Platform::protect (n=500):    avg=0.53 us, p50=0.54 us, p95=0.58 us
  Platform::unmap   (n=500):    avg=0.74 us, p50=0.71 us, p95=0.75 us
  Platform::kick    (n=50):     avg=55.09 us, p50=52.71 us, p95=63.62 us
  => speedup vs PtracePlatform: 66.88x avg (77.67x p50); vs pure-futex: 26.80x avg (27.36x p50)
```

### Decisions Driven by K3 Measurements

1. **Spin-then-futex with Dekker wakeup suppression (`DEFAULT_SPIN_NS = 50_000` / 50 µs):**
   - Pure futex (`spin_ns = 0`) eliminates ptrace stop/regset overhead (~38 µs vs. ~106 µs, ~2.8× faster), but still pays cross-process `FUTEX_WAIT`/`FUTEX_WAKE` sleep/wake latency (~38 µs) on every single trap.
   - Adding a bounded `cntvct_el0` spin loop plus Dekker `warden_sleeping`/`stub_sleeping` flags skips `FUTEX_WAKE` completely on active workloads — dropping steady-state `svc #0` and page-fault round-trips to **~1.38–1.42 µs p50** (~26× faster than pure futex, ~75× faster than `PtracePlatform`).
   - Across 3 runs, `spin_ns = 10_000` (10 µs) suffered occasional futex-fallback cliffs during `map`/`protect`/`unmap` bursts (p95 spiking to 38–40 µs in Run 1, avg 1.2–3.4 µs), whereas `spin_ns = 50_000` (50 µs) eliminated the cliff completely (`protect` p95 0.54–0.67 µs, `map` p95 1.62–2.12 µs). Raising the window further to `200_000` (200 µs) stayed within run-to-run jitter while holding cores 4× longer before parking on `FUTEX_WAIT`. We therefore ship **`SeccompTrapConfig::DEFAULT_SPIN_NS = 50_000`**.
2. **In-stub `SIGSYS` + `SA_RESTORER` + 1-cycle `mrs`/`msr tpidr_el0`:**
   - Reading/writing `tpidr_el0` directly inside the stub handler and exchanging all GPRs + 32×128-bit NEON state over a cache-line-isolated 4 KiB `VcpuSlot` avoids all 6 `PTRACE_GETREGSET`/`SETREGSET` syscalls and the arm64 `PTRACE_SYSEMU` `x7` signal-stop workaround.
   - Using `SA_RESTART` on `SIGSYS` + `si_call_addr` + 4-value `SECCOMP_RET_DATA` tagging (`-514`/`-516` sign/zero-extended) preserves exact `x0`, `x7`, `x8`, and `pc` across all Linux arm64 `do_signal()` restart-errno edge cases at a hot-path cost of only 2 BPF instructions (`args[0]_lo < 0xFFFF_FDFC`).
3. **Zero-`ptrace` stub leader shared-memory MM path:**
   - Executing `map`/`protect`/`unmap` via the stub leader over shared memory (`CMD_MAP`/`CMD_PROTECT`/`CMD_UNMAP`) cuts 4 KiB `mprotect` latency from ~73 µs (`PtracePlatform`) to **~0.50–0.54 µs p50** while preserving synchronous kernel TLB shootdown across all vCPU threads in the stub `mm_struct`.

---

## Package R3: Arm64 `PtracePlatform` & `LinuxHost` Baselines

Recorded at commit `74bf2d4` (branch `platform-arm64-r3`) on the same Apple M3 Pro / Docker Desktop `6.12.54-linuxkit` environment (`rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`).

### Reproducible Command

```sh
docker run --rm --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  cargo test --release -p rvisor-kernel-platform \
    --test r3_edge_cases bench_arm64_ptrace_and_linux_host_metrics \
    -- --ignored --nocapture
```

### Raw Output (`74bf2d4`, `--release`)

```text
=== R3 arm64 Linux PtracePlatform & LinuxHost Benchmarks ===
svc #0 round-trip (WITH x7 + uncond NT_ARM_SYSTEM_CALL=-1, n=2000): avg=105.89 us, p50=108.50 us, p95=120.71 us
svc #0 round-trip (WITH x7 + cond   NT_ARM_SYSTEM_CALL=-1, n=2000): avg=110.83 us, p50=108.67 us, p95=123.46 us
svc #0 round-trip (WITHOUT x7 workaround, n=2000):                  avg=75.33 us, p50=74.29 us, p95=82.71 us
x7 + NT_ARM_SYSTEM_CALL workaround delta:                                avg=30.56 us, p50=34.21 us
unconditional vs conditional NT_ARM_SYSTEM_CALL delta (uncond - cond):   avg=-4.94 us, p50=-0.17 us
Platform::map     (4 KiB, n=500):                     avg=84.30 us, p50=80.42 us, p95=111.38 us
Platform::protect (4 KiB, n=500):                     avg=81.46 us, p50=77.88 us, p95=102.08 us
Platform::unmap   (4 KiB, n=500):                     avg=82.65 us, p50=78.88 us, p95=103.58 us
Platform::kick    (cross-thread, n=50):              avg=78.17 us, p50=72.46 us, p95=112.08 us
LinuxHost::dirty_pages (16 MiB / 4096 pages, 256 dirty, n=100): avg=17.12 us/scan (934647.7 MiB/s)
```

### Summary Table

| Operation | Sample Size | Avg | p50 | p95 | Notes |
|---|---:|---:|---:|---:|---|
| `svc #0` round-trip (production: `x7` workaround + unconditional `NT_ARM_SYSTEM_CALL = -1`) | 2,000 | 105.89 µs | 108.50 µs | 120.71 µs | Recovers `x7` and prevents `do_signal()` PC rewind / `x8` clobber |
| `svc #0` round-trip (comparison: `x7` workaround + conditional `NT_ARM_SYSTEM_CALL = -1`) | 2,000 | 110.83 µs | 108.67 µs | 123.46 µs | Extra `PTRACE_GETREGSET(NT_PRSTATUS)` pre-check at syscall stop |
| `svc #0` round-trip (baseline without `x7` workaround) | 2,000 | 75.33 µs | 74.29 µs | 82.71 µs | Raw `PTRACE_SYSEMU`; leaves `x7` clobbered to `0` |
| `Platform::map` (4 KiB) | 500 | 84.30 µs | 80.42 µs | 111.38 µs | Single `PTRACE_CONT` -> `svc #0; brk #0` stop via raw control thread |
| `Platform::protect` (4 KiB) | 500 | 81.46 µs | 77.88 µs | 102.08 µs | Synchronous kernel TLB shootdown inside stub `mm_struct` |
| `Platform::unmap` (4 KiB) | 500 | 82.65 µs | 78.88 µs | 103.58 µs | Synchronous kernel TLB shootdown inside stub `mm_struct` |
| `Platform::kick` (cross-thread wake) | 50 | 78.17 µs | 72.46 µs | 112.08 µs | `tgkill(SIGCHLD)` interrupting spinning guest `b .` |
| `LinuxHost::dirty_pages` (16 MiB / 4,096 pages, 256 dirty) | 100 | 17.12 µs/scan | — | — | 934,647.7 MiB/s (~912.7 GiB/s) via 1024-entry (8 KiB) `pread64` batches |

### Decisions Driven by R3 Measurements

1. **Unconditional vs. conditional `NT_ARM_SYSTEM_CALL = -1` (keep unconditional):**
   To inspect `x0`/`x8` before triggering the `x7` signal-delivery-stop, the conditional path must issue an extra 272-byte `PTRACE_GETREGSET(NT_PRSTATUS)` at the `SIGTRAP | 0x80` stop (before the post-workaround `GETREGSET`), whereas the unconditional path issues a single 4-byte `PTRACE_SETREGSET(NT_ARM_SYSTEM_CALL, &-1)` and reads `NT_PRSTATUS` only once afterward. Measured latency favors the unconditional path (`avg = -4.94 us`, `p50 = -0.17 us`), and unconditional clearing is strictly simpler with zero restart-errno branching or kernel-version edge cases (covering both `w8 < -1` and `-ERESTART_RESTARTBLOCK`).
2. **Arm64 `x7` workaround cost documented (~30.6 µs avg / ~34.2 µs p50):**
   Recovering the kernel-clobbered `x7` register requires one additional `tgkill` + `PTRACE_SYSEMU` + `wait4` stop/resume cycle (~34 µs on LinuxKit VM). Reading `NT_PRSTATUS`/`NT_PRFPREG`/`NT_ARM_TLS` once after the workaround stop (rather than twice, before and after) avoids redundant regset reads on every guest syscall. This baseline motivated Package K3 (`SeccompTrapPlatform`).
3. **Single-stop syscall injection (`PTRACE_CONT` into `svc #0; brk #0`):**
   `map`, `protect`, and `unmap` complete in a single ptrace stop (~78–84 µs avg, ~73–80 µs p50) instead of two stops (`PTRACE_SYSCALL` enter + exit), over a raw `clone` + `SYS_FUTEX` control thread with zero heap allocations per call.
4. **Batched `/proc/self/pagemap` scanning (1,024 entries / 8 KiB stack buffer):**
   Reading 4 MiB of guest virtual address space per `pread64` syscall scans a 16 MiB private file mapping in 4 syscalls (~17.1 µs/scan, >930 GiB/s), making pagemap dirty-page discovery negligible on snapshot/restore paths.
