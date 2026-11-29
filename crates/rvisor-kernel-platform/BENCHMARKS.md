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

---

# Linux Dirty-Page Scanning: `pread64` vs `PAGEMAP_SCAN` vs `UFFD_FEATURE_WP_ASYNC` (`x86_64`)

Recorded per Issue #51 to compare `/proc/self/pagemap` batched `pread64` against the Linux 6.7+ `PAGEMAP_SCAN` ioctl (non-destructive) and `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (write-protect incremental scanning) across backing kinds, dirty densities, and region sizes.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages; `PAGEMAP_SCAN` and `UFFD_FEATURE_WP_ASYNC` supported)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)` (`bench` profile, `--release` optimized)
- **Measured commit:** `14e8e4a` (branch `platform-x86-host`)

> Note: Measured inside a WSL2 virtualized Linux 6.18.58 kernel on a shared workstation, so five back-to-back invocations were collected and reported as median with min–max spread. The Linux `< 6.7` runtime `ENOTTY` fallback path and `host_page_size > 4096` hosts were not executed on this kernel.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench dirty_pages
```

## Five-Run Summary (`14e8e4a`, `--release`, median and min–max spread)

### Non-destructive dirty scan (`pread64` 2,048-entry batches vs `PAGEMAP_SCAN` ioctl)

| Region | Backing | Pattern | Dirty pages | `pread64` µs median (min–max) | `PAGEMAP_SCAN` µs median (min–max) | Speedup median (min–max) |
|---|---|---|---:|---:|---:|---:|
| 16 MiB | `PrivateFile` | `0%_clean` | 0 | 47.2 (46.5–48.6) | 41.3 (40.2–43.6) | 1.14× (1.11–1.16×) |
| 16 MiB | `PrivateFile` | `1%_sparse` | 41 | 47.1 (46.9–49.1) | 42.3 (41.5–44.4) | 1.11× (1.10–1.13×) |
| 16 MiB | `PrivateFile` | `25%_strided` | 1,024 | 48.2 (47.6–49.7) | 55.1 (51.4–70.5) | 0.90× (0.70–0.93×) |
| 16 MiB | `PrivateFile` | `25%_contig` | 1,024 | 48.2 (46.4–63.0) | 49.2 (47.5–67.4) | 0.98× (0.93–0.99×) |
| 16 MiB | `PrivateFile` | `100%_dense` | 4,096 | 48.3 (47.2–57.3) | 70.3 (69.6–126.0) | 0.69× (0.45–0.69×) |
| 16 MiB | `PrivateAnon` | `0%_clean` | 0 | 5.9 (5.7–8.5) | 0.6 (0.6–0.8) | 9.52× (8.67–10.17×) |
| 16 MiB | `PrivateAnon` | `1%_sparse` | 41 | 7.7 (7.7–13.0) | 4.5 (4.2–6.9) | 1.76× (1.71–1.89×) |
| 16 MiB | `PrivateAnon` | `25%_strided` | 1,024 | 17.5 (17.4–26.4) | 17.4 (16.8–23.4) | 1.03× (0.99–1.13×) |
| 16 MiB | `PrivateAnon` | `25%_contig` | 1,024 | 15.9 (15.5–21.1) | 9.8 (9.6–10.2) | 1.65× (1.56–2.06×) |
| 16 MiB | `PrivateAnon` | `100%_dense` | 4,096 | 48.5 (47.7–76.6) | 37.0 (35.8–38.0) | 1.33× (1.29–2.01×) |
| 16 MiB | `SharedMemfd` | `0%_clean` | 0 | 5.4 (5.1–5.7) | 0.6 (0.6–0.7) | 8.67× (8.03–9.01×) |
| 16 MiB | `SharedMemfd` | `1%_sparse` | 41 | 7.2 (7.0–7.4) | 4.4 (4.2–5.1) | 1.62× (1.38–1.74×) |
| 16 MiB | `SharedMemfd` | `25%_strided` | 1,024 | 16.5 (16.3–17.3) | 17.3 (16.9–18.2) | 0.96× (0.91–1.00×) |
| 16 MiB | `SharedMemfd` | `25%_contig` | 1,024 | 15.4 (15.2–16.1) | 9.9 (9.8–10.6) | 1.53× (1.51–1.58×) |
| 16 MiB | `SharedMemfd` | `100%_dense` | 4,096 | 47.9 (46.6–50.3) | 36.9 (36.4–38.7) | 1.29× (1.27–1.31×) |
| 64 MiB | `PrivateFile` | `0%_clean` | 0 | 132.3 (128.1–146.7) | 108.9 (101.6–114.3) | 1.26× (1.22–1.29×) |
| 64 MiB | `PrivateFile` | `1%_sparse` | 164 | 136.6 (132.6–149.6) | 116.5 (111.0–119.1) | 1.19× (1.15–1.28×) |
| 64 MiB | `PrivateFile` | `25%_strided` | 4,096 | 153.5 (150.3–162.9) | 181.4 (177.3–186.3) | 0.85× (0.85–0.87×) |
| 64 MiB | `PrivateFile` | `25%_contig` | 4,096 | 133.8 (131.8–140.0) | 132.0 (130.6–139.4) | 1.01× (1.00–1.01×) |
| 64 MiB | `PrivateFile` | `100%_dense` | 16,384 | 208.9 (206.5–217.0) | 316.6 (311.0–322.0) | 0.67× (0.65–0.69×) |
| 64 MiB | `PrivateAnon` | `0%_clean` | 0 | 23.5 (23.0–23.9) | 1.0 (1.0–1.1) | 22.86× (21.05–23.15×) |
| 64 MiB | `PrivateAnon` | `1%_sparse` | 164 | 31.5 (30.8–31.6) | 15.7 (15.2–16.0) | 1.98× (1.96–2.07×) |
| 64 MiB | `PrivateAnon` | `25%_strided` | 4,096 | 71.5 (68.7–72.0) | 70.2 (67.6–72.3) | 1.02× (0.99–1.03×) |
| 64 MiB | `PrivateAnon` | `25%_contig` | 4,096 | 65.7 (64.4–67.0) | 37.9 (36.8–38.2) | 1.74× (1.69–1.82×) |
| 64 MiB | `PrivateAnon` | `100%_dense` | 16,384 | 210.3 (206.6–323.9) | 146.7 (144.4–197.6) | 1.42× (1.41–1.64×) |
| 64 MiB | `SharedMemfd` | `0%_clean` | 0 | 21.1 (20.6–30.5) | 1.0 (1.0–1.4) | 20.65× (20.22–22.93×) |
| 64 MiB | `SharedMemfd` | `1%_sparse` | 164 | 29.1 (28.8–30.5) | 16.1 (15.1–16.2) | 1.85× (1.79–1.93×) |
| 64 MiB | `SharedMemfd` | `25%_strided` | 4,096 | 67.5 (65.8–103.9) | 68.5 (66.9–92.6) | 0.98× (0.95–1.12×) |
| 64 MiB | `SharedMemfd` | `25%_contig` | 4,096 | 63.9 (61.8–95.7) | 38.2 (37.6–49.0) | 1.67× (1.40–1.95×) |
| 64 MiB | `SharedMemfd` | `100%_dense` | 16,384 | 212.3 (203.0–296.1) | 147.5 (145.8–151.7) | 1.46× (1.34–1.98×) |

### Linux 6.7+ `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` incremental scan

| Region | Backing | 1% dirty pages | Clean scan µs median (min–max) | 1% dirty scan+rearm µs median (min–max) | First-write WP fault ns/page median (min–max) |
|---|---|---:|---:|---:|---:|
| 16 MiB | `PrivateAnon` | 41 | 3.4 (2.7–3.5) | 12.3 (5.2–15.3) | 474.3 (456.8–496.9) |
| 64 MiB | `PrivateAnon` | 164 | 10.5 (9.5–17.5) | 43.9 (19.4–69.6) | 483.2 (473.8–563.6) |
| 16 MiB | `SharedMemfd` | 41 | 3.3 (2.7–4.6) | 11.6 (5.8–18.7) | 544.5 (534.9–667.0) |
| 64 MiB | `SharedMemfd` | 164 | 10.4 (9.5–17.0) | 43.9 (19.5–65.5) | 553.3 (541.5–636.8) |

## Representative Raw Output (Run 1 of 5, `14e8e4a`, `--release`)

```text
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     47.4 us (  86.4 Mp/s) | scan:     42.2 us (  97.0 Mp/s) |  1.12x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     48.1 us (  85.1 Mp/s) | scan:     42.8 us (  95.6 Mp/s) |  1.12x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     48.2 us (  84.9 Mp/s) | scan:     55.1 us (  74.3 Mp/s) |  0.87x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     47.4 us (  86.4 Mp/s) | scan:     49.2 us (  83.2 Mp/s) |  0.96x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     48.3 us (  84.8 Mp/s) | scan:     69.6 us (  58.9 Mp/s) |  0.69x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:      6.0 us ( 681.9 Mp/s) | scan:      0.6 us (6772.4 Mp/s) |  9.93x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:      7.7 us ( 533.3 Mp/s) | scan:      4.5 us ( 910.5 Mp/s) |  1.71x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     17.5 us ( 234.7 Mp/s) | scan:     17.6 us ( 233.3 Mp/s) |  0.99x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     15.9 us ( 257.9 Mp/s) | scan:      9.6 us ( 424.7 Mp/s) |  1.65x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     48.5 us (  84.4 Mp/s) | scan:     35.8 us ( 114.5 Mp/s) |  1.36x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:      5.1 us ( 802.3 Mp/s) | scan:      0.6 us (6831.8 Mp/s) |  8.51x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:      7.2 us ( 569.4 Mp/s) | scan:      4.4 us ( 922.0 Mp/s) |  1.62x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     16.4 us ( 250.1 Mp/s) | scan:     17.3 us ( 236.7 Mp/s) |  0.95x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     15.4 us ( 266.2 Mp/s) | scan:     10.2 us ( 402.5 Mp/s) |  1.51x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     48.0 us (  85.4 Mp/s) | scan:     37.2 us ( 110.0 Mp/s) |  1.29x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:    132.3 us ( 123.8 Mp/s) | scan:    108.9 us ( 150.5 Mp/s) |  1.22x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:    137.5 us ( 119.1 Mp/s) | scan:    119.1 us ( 137.6 Mp/s) |  1.15x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:    162.9 us ( 100.6 Mp/s) | scan:    186.3 us (  88.0 Mp/s) |  0.87x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:    140.0 us ( 117.1 Mp/s) | scan:    139.4 us ( 117.5 Mp/s) |  1.00x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:    217.0 us (  75.5 Mp/s) | scan:    316.6 us (  51.8 Mp/s) |  0.69x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     23.5 us ( 696.6 Mp/s) | scan:      1.0 us (15731.8 Mp/s) | 22.58x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     31.5 us ( 520.4 Mp/s) | scan:     15.2 us (1078.2 Mp/s) |  2.07x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     71.8 us ( 228.3 Mp/s) | scan:     72.3 us ( 226.7 Mp/s) |  0.99x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     67.0 us ( 244.7 Mp/s) | scan:     36.8 us ( 445.3 Mp/s) |  1.82x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:    214.4 us (  76.4 Mp/s) | scan:    144.4 us ( 113.4 Mp/s) |  1.48x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     21.1 us ( 778.3 Mp/s) | scan:      1.0 us (15840.2 Mp/s) | 20.35x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     29.1 us ( 562.6 Mp/s) | scan:     15.1 us (1088.1 Mp/s) |  1.93x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     67.5 us ( 242.7 Mp/s) | scan:     71.0 us ( 230.8 Mp/s) |  0.95x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     63.9 us ( 256.6 Mp/s) | scan:     38.2 us ( 428.4 Mp/s) |  1.67x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:    203.0 us (  80.7 Mp/s) | scan:    151.7 us ( 108.0 Mp/s) |  1.34x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
16 MiB | PrivateAnon | clean_scan:     3.4 us | 1%_dirty( 41p) scan+rearm:     5.2 us | wp_fault:   456.8 ns/page
64 MiB | PrivateAnon | clean_scan:    10.5 us | 1%_dirty(164p) scan+rearm:    19.4 us | wp_fault:   473.8 ns/page
16 MiB | SharedMemfd | clean_scan:     2.7 us | 1%_dirty( 41p) scan+rearm:     5.8 us | wp_fault:   535.3 ns/page
64 MiB | SharedMemfd | clean_scan:     9.5 us | 1%_dirty(164p) scan+rearm:    19.5 us | wp_fault:   541.5 ns/page
```

## Decisions Driven by These Measurements

1. **Enable `PAGEMAP_SCAN` for `SharedMemfd` and `PrivateAnon` on 4 KiB-page Linux 6.7+ hosts:**
   Because the kernel skips unpopulated page-table subtrees in `PAGEMAP_SCAN` without filling 8 bytes per page into userspace, clean 64 MiB anonymous/memfd scans drop from `21.1–23.5 µs` to `1.0 µs` (`20.65×–22.86×` median speedup across all 5 runs), sparse 1% scans improve `1.85×–1.98×`, contiguous 25% runs improve `1.67×–1.74×`, and dense 100% scans still win `1.42×–1.46×` (worst-case single-page strided is at parity `0.96×–1.03×`). A cached runtime probe transparently falls back to `pread64` on kernels `< 6.7` returning `ENOTTY`/`EINVAL`/`ENOSYS`.
2. **Keep `pread64` for `PrivateFile` (and `host_page_size > 4096`):**
   On `PrivateFile` mappings, clean file-backed pages already have present PTEs so `PAGEMAP_SCAN` cannot skip subtrees; at 25% strided (`0.85×–0.90×`) and 100% dense (`0.67×–0.69×`), `PAGEMAP_SCAN` is consistently slower than batched `pread64` across every run. Keeping `PrivateFile` on `pread64` avoids that regression and keeps sub-page expansion trivial on `> 4 KiB` hosts.
3. **Defer `UFFD_FEATURE_WP_ASYNC` to explicit incremental-snapshot checkpoints:**
   `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` provides fast incremental delta scans (`10.4–10.5 µs` clean, `43.9 µs` scan+rearm for 1% dirty on 64 MiB) without a userspace fault thread, at a measured `474–553 ns/page` first-write WP fault cost. Keeping `Host::dirty_pages` non-destructive preserves zero steady-state write-fault overhead while keeping `UFFD_FEATURE_WP_ASYNC` measured and ready for multi-generation incremental snapshots (`rvisor-warden-snapshot`).

---

# x86-64 Platform Trap Cost & MM Operations (`native` vs `PtracePlatform` vs `SeccompTrapPlatform` vs `KvmPlatform`)

Recorded per Issue #51 to compare syscall trap round-trip latency and 4 KiB address-space management (`map` / `protect` / `unmap`) across all three x86-64 `Platform` backends and native Linux in a single optimized run on the same machine.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, **nested AMD-V virtualization**, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, `/dev/kvm` via nested AMD-V)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimized)
- **Measured commit:** `30ab38f` (branch `platform-x86-bench`)

> **Important caveats:**
> 1. **KVM timings are measured under nested virtualization (AMD-V inside Microsoft Hyper-V / WSL2) and are NOT realistic bare-metal KVM timings.** Nested L0 hypervisor VMEXIT overhead inflates `KvmPlatform` syscall trap latency substantially compared to bare-metal `/dev/kvm`; never extrapolate these KVM trap numbers to bare-metal Linux.
> 2. Measured on a shared virtualized host, so five back-to-back unpinned invocations were collected (reported as median and min–max spread), plus one single-core pinned (`taskset -c 0`) invocation to expose single-CPU scheduling/spin behavior.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
```

Single-core reference:

```sh
taskset -c 0 cargo bench -p rvisor-kernel-platform --bench trap_cost
```

## Five-Run Summary (`30ab38f`, `--release`, Unpinned 32-Thread Host)

### Syscall trap round-trip (`SYS_getpid`, 500 warmup + 10,000 measured traps; native: 100,000 raw `syscall`s)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) | Single-core `taskset -c 0` p50 µs |
|---|---:|---:|---:|---:|---:|
| **Native Linux `SYS_getpid` (raw `syscall`)** | **0.085** (0.079–0.090) | — | — | — | 0.081 (mean) |
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **1.58** (1.53–1.93) | **1.44** (1.40–1.82) | **1.62** (1.44–2.17) | **7.25** (2.53–7.42) | 107.94 *(see Decision #2)* |
| **`KvmPlatform` (`LSTAR` + `KVM_SYNC_X86_REGS`, nested AMD-V)** | **8.40** (6.80–9.59) | **8.01** (6.63–8.34) | **10.81** (6.82–11.81) | **18.73** (12.15–25.92) | 6.68 |
| **`PtracePlatform` (`PTRACE_SYSEMU`, unpinned)** | **19.67** (18.90–19.80) | **16.01** (15.44–16.24) | **40.12** (36.65–40.95) | **53.85** (48.48–55.70) | 7.24 |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **58.83** (55.30–59.63) | **56.42** (53.48–58.10) | **74.61** (67.35–82.63) | **97.92** (90.36–104.70) | **5.91** |

### 4 KiB Address-Space MM Operations (50 warmup + 500 measured iterations each)

| Backend | `map` p50 µs median (min–max) | `protect` p50 µs median (min–max) | `unmap` p50 µs median (min–max) | Single-core `taskset -c 0` `map`/`protect`/`unmap` p50 µs |
|---|---:|---:|---:|---:|
| **`KvmPlatform` (in-process 4-level PT write)** | **0.09** (0.08–0.09) | **0.05** (0.05–0.05) | **0.10** (0.10–0.11) | 0.08 / 0.05 / 0.10 |
| **`SeccompTrapPlatform` (`spin_ns = 50_000`)** | **4.97** (4.77–7.53) | **0.83** (0.80–1.31) | **1.37** (1.31–2.10) | 112.21 / 106.97 / 107.76 |
| **`PtracePlatform` (`AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` stub RPC)** | **68.05** (62.70–71.04) | **61.44** (57.10–64.21) | **65.72** (58.78–68.70) | 10.45 / 8.31 / 8.85 |
| **`SeccompTrapPlatform` (`spin_ns = 0`)** | **67.12** (62.70–86.65) | **54.10** (50.37–69.52) | **57.73** (53.70–75.65) | 10.24 / 5.57 / 5.87 |

## Representative Raw Output (Run 1 of 5, `30ab38f`, `--release`)

```text
=== x86-64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.085 us (84.7 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   19.70 us | p50=   16.01 us | p95=   40.95 us | p99=   55.17 us
SeccompTrapPlatform (spin_ns=0)      | mean=   59.49 us | p50=   57.54 us | p95=   75.72 us | p99=   99.07 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    1.53 us | p50=    1.41 us | p95=    1.62 us | p99=    7.27 us
KvmPlatform (LSTAR+SYNC_REGS)        | mean=    7.84 us | p50=    7.64 us | p95=    7.72 us | p99=   14.73 us

=== x86-64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  68.05 us (mean   69.41) | protect p50=  61.32 us (mean   62.90) | unmap p50=  65.72 us (mean   68.16)
SeccompTrapPlatform (spin_ns=0)      | map p50=  67.63 us (mean   69.19) | protect p50=  54.76 us (mean   55.76) | unmap p50=  57.73 us (mean   59.02)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   4.77 us (mean    5.07) | protect p50=   0.80 us (mean    0.82) | unmap p50=   1.31 us (mean    1.43)
KvmPlatform                          | map p50=   0.08 us (mean    0.08) | protect p50=   0.05 us (mean    0.05) | unmap p50=   0.10 us (mean    0.10)
```

## Decisions Driven by These Measurements

1. **`SeccompTrapPlatform` (`spin_ns = 50_000`) is the clear non-KVM default (~11× faster traps and ~14–74× faster MM ops than `PtracePlatform`):**
   Across all 5 unpinned runs, `SeccompTrapPlatform` (`spin_ns = 50_000`) delivers `1.44 µs` median p50 (`1.40–1.82 µs`) syscall traps (11.1× faster than `PtracePlatform`'s `16.01 µs` p50 and 12.4× faster at mean `1.58 µs` vs `19.67 µs`; 39× faster than pure-futex `56.42 µs` p50) and `4.97 / 0.83 / 1.37 µs` `map`/`protect`/`unmap` (vs `68.05 / 61.44 / 65.72 µs` on `PtracePlatform`). Binary syscall-site trampoline rewriting was intentionally omitted from v1 because mutating guest code pages introduces Rule H2, shared-mapping/snapshot corruption, and `SA_RESTART` complexity while pure `SECCOMP_RET_TRAP` + shared-memory spinning already beats `ptrace` by an order of magnitude and maintains 1:1 `SeccompTrapConfig` parity with `platform-arm64`.
2. **Keep `SeccompTrapConfig::pure_futex()` (`spin_ns = 0`) exposed for 1-CPU / oversubscribed environments:**
   Under `taskset -c 0` (single-CPU affinity), `spin_ns = 50_000` degrades to `107.94 µs` p50 (~2 × 50 µs spin window) because warden and stub cannot run concurrently on one core and both exhaust their spin budget before calling `FUTEX_WAIT`, whereas `pure_futex()` drops to `5.91 µs` p50 (faster than `PtracePlatform`'s `7.24 µs` on 1 core). Multi-core workers should use `DEFAULT_SPIN_NS = 50_000`; 1-CPU or heavily oversubscribed hosts should configure `SeccompTrapConfig::pure_futex()`.
3. **`KvmPlatform` eliminates stub-process MM overhead (`50–100 ns` median p50 `map`/`protect`/`unmap`, 14×–1,200× faster than stub IPC):**
   Because `KvmPlatform` updates 4-level guest page tables directly inside warden memory with whole-region memslots (zero `SCM_RIGHTS` IPC and zero host `mmap_lock` acquisition per guest `mmap`/`mprotect`/`munmap`), MM operations cost `0.05–0.11 µs` p50 across all 5 runs (`0.09 / 0.05 / 0.10 µs` medians) even under WSL2 nested virtualization — making KVM especially compelling on bare-metal Linux for fault-heavy, fork/CoW, and demand-paging workloads once bare-metal KVM trap latency is measured.

---

# `KvmPlatform` Bulk MM: 4 KiB PTE vs 2 MiB Huge PDE (`PDE_PS`)

Measures the guest page-table walk and snapshot write-protect (`protect(Prot::READ)`) pause cost for large mappings (**256 MiB** and **4 GiB**) in `KvmPlatform`, comparing 4 KiB leaf PTEs against 2 MiB leaf PDEs (`PDE_PS`) on the same sparse `memfd` backing inside dedicated address spaces in a single invocation.

## Run Context

- **Commit:** `60bb13a` (5 back-to-back runs in one shell loop, no changes between runs)
- **Toolchain & profile:** `rustc 1.100.0`, `--release` (`bench` profile)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, 80 GiB RAM allocated to WSL2), Ubuntu 24.04 x86-64 under WSL 3.0.5 (`Linux 6.18.58.1-microsoft-standard-WSL2`, 4 KiB host pages, 64-byte cache lines)
- **Note on virtualized KVM vs host PT walk:** These bulk MM benchmarks execute pure in-process host-RAM page-table updates and `tlb_gen` increments on an idle address space (zero VM entries); when a vCPU is concurrently active in the space, `protect`/`unmap` additionally pays one cross-thread `shootdown_space` kick.

## Command

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
```

## Five-Run Summary (`60bb13a`, `--release`, Unpinned 32-Thread Host)

*(3 warmup + 15 measured `map` / `protect(RO)` / `unmap` cycles per mode per run; median and min–max spread across 5 runs)*

| Mapping Size & Granularity | `map` p50 µs median (min–max) | `wp-protect` p50 µs median (min–max) | `unmap` p50 µs median (min–max) | Guest PT Memory (`pt_pages`) | Leaf Entries |
|---|---:|---:|---:|---:|---:|
| **256 MiB (4 KiB PTEs)** | 252.97 (251.87–257.17) | 40.98 (40.75–41.04) | 425.15 (421.42–436.65) | 528 KiB (132 pages) | 65,536 PTEs |
| **256 MiB (2 MiB PDEs)** | **0.80** (0.79–0.80) | **0.35** (0.34–0.35) | **1.19** (1.19–1.20) | **12 KiB** (3 pages) | 128 PDEs |
| *256 MiB speedup / reduction* | **316× faster** | **117× faster** | **357× faster** | **44× less PT RAM** | 512× fewer entries |
| **4 GiB (4 KiB PTEs)** | 4,120.31 (4,091.57–4,233.44) | 672.14 (663.93–679.74) | 6,942.13 (6,868.91–7,088.61) | 8,224 KiB (2,056 pages) | 1,048,576 PTEs |
| **4 GiB (2 MiB PDEs)** | **11.80** (11.75–12.09) | **4.90** (4.87–5.02) | **18.05** (17.90–18.48) | **24 KiB** (6 pages) | 2,048 PDEs |
| *4 GiB speedup / reduction* | **349× faster** | **137× faster** | **385× faster** | **343× less PT RAM** | 512× fewer entries |

## Representative Raw Output (Run 1 of 5, `60bb13a`, `--release`)

```text
=== x86-64 KvmPlatform Bulk MM: 4 KiB PTE vs 2 MiB Huge PDE (warmup=3, n=15) ===
256 MiB (4 KiB PTEs)   | map p50=  251.87 us | wp-protect p50=   40.75 us | unmap p50=  425.15 us | pt_pages=132   (528 KiB, huge=0, small=65536)
256 MiB (2 MiB PDEs)   | map p50=    0.80 us | wp-protect p50=    0.35 us | unmap p50=    1.19 us | pt_pages=3     (12 KiB, huge=128, small=0)
4 GiB (4 KiB PTEs)     | map p50= 4120.31 us | wp-protect p50=  669.60 us | unmap p50= 6942.13 us | pt_pages=2056  (8224 KiB, huge=0, small=1048576)
4 GiB (2 MiB PDEs)     | map p50=   11.81 us | wp-protect p50=    4.90 us | unmap p50=   18.05 us | pt_pages=6     (24 KiB, huge=2048, small=0)
```

## Decisions Driven by These Measurements

1. **Install 2 MiB leaf PDEs (`PDE_PS`) automatically whenever `(va, gpa, remaining_len)` is 2 MiB aligned and split transparently on sub-2 MiB operations:**
   Drops the 4 GiB snapshot write-protect walk from `672.14 µs` to **`4.90 µs`** (**137× faster**), 4 GiB `map` from `4.12 ms` to **`11.80 µs`** (**349× faster**), 4 GiB `unmap` from `6.94 ms` to **`18.05 µs`** (**385× faster**), and guest page-table memory from `8.03 MiB` (`2,056` pages) to **`24 KiB`** (`6` pages, **343× reduction**), while keeping `KVM_GET_DIRTY_LOG` at exact 4 KiB dirty granularity and never requiring `hugetlbfs` or `mlock` (all guest backings stay swappable).
2. **Align `MemSlots::alloc_gpa` to 2 MiB for backings `>= 2 MiB`:**
   Prevents earlier 4 KiB backings from shifting subsequent multi-MiB backing GPAs off 2 MiB alignment, returning alignment gaps to `free_gpa_ranges` so small backings reuse them with zero GPA leakage.

---

# x86-64 Page-Fault Round Trip & Post-Hardening Trap Baseline (`trap_cost`)

Recorded per Issue #51 to measure the full end-to-end 4 KiB demand-fault round trip (`guest store -> #PF(WRITE) -> Platform::map(4 KiB) -> Platform::run resume -> next store -> next #PF(WRITE)`) across all three x86-64 `Platform` backends, and to verify zero syscall-trap regression after the `SeccompTrapPlatform` dual-BPF / split-thread hardening (PR #180).

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, **nested AMD-V virtualization**, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, 64-byte cache lines, `/dev/kvm` via nested AMD-V)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimized)
- **Measured commit:** `8aac470` (branch `platform-x86-fault-and-runsc-bench`, 5 back-to-back runs in one shell loop)

> **Important caveat:** `KvmPlatform` timings are measured under **nested virtualization** (AMD-V inside Microsoft Hyper-V / WSL2) and are **NOT** realistic bare-metal KVM timings.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
```

## Five-Run Summary (`8aac470`, `--release`, Unpinned 32-Thread Host)

### Page-fault round trip (`#PF -> Platform::map 4 KiB -> resume -> next #PF`, `1 × 512` warmup + `5 × 512 = 2,560` pure fault samples per run)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) |
|---|---:|---:|---:|---:|
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **7.44** (7.08–7.65) | **6.92** (6.82–6.97) | **8.42** (7.18–8.88) | **20.10** (17.68–23.71) |
| **`KvmPlatform` (nested AMD-V)** | **9.46** (9.38–9.53) | **9.18** (9.15–9.29) | **9.33** (9.27–11.37) | **17.76** (16.34–21.35) |
| **`PtracePlatform` (`SIGSEGV` + `SCM_RIGHTS` map RPC)** | **101.97** (100.76–102.32) | **102.89** (101.31–103.19) | **128.01** (123.14–130.10) | **163.05** (162.41–167.81) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **123.83** (123.41–128.77) | **120.10** (119.34–124.65) | **151.41** (148.52–154.68) | **200.79** (196.32–203.66) |

### Post-PR #180 Hardening Syscall Trap Check (`SYS_getpid`, 500 warmup + 10,000 measured traps per run)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) |
|---|---:|---:|---:|---:|
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, hardened)** | **1.52** (1.43–1.58) | **1.40** (1.34–1.42) | **1.43** (1.39–1.46) | **7.24** (1.64–7.28) |
| **`KvmPlatform` (`LSTAR` + `KVM_SYNC_X86_REGS`, nested AMD-V)** | **7.91** (7.81–7.93) | **7.72** (7.44–7.75) | **7.82** (7.70–8.13) | **13.91** (12.79–19.74) |
| **`PtracePlatform` (`PTRACE_SYSEMU`)** | **17.27** (16.87–18.10) | **14.82** (14.75–15.22) | **32.34** (31.80–34.36) | **48.77** (47.70–50.43) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **50.97** (50.26–52.66) | **49.54** (48.97–51.13) | **58.88** (55.88–59.67) | **81.09** (80.29–86.19) |

## Representative Raw Output (Run 1 of 5, `8aac470`, `--release`)

```text
=== x86-64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.082 us (82.3 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   18.10 us | p50=   15.22 us | p95=   33.37 us | p99=   50.08 us
SeccompTrapPlatform (spin_ns=0)      | mean=   52.66 us | p50=   51.13 us | p95=   59.67 us | p99=   84.61 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    1.53 us | p50=    1.40 us | p95=    1.45 us | p99=    7.24 us
KvmPlatform (LSTAR+SYNC_REGS)        | mean=    7.91 us | p50=    7.75 us | p95=    7.82 us | p99=   12.79 us

=== x86-64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  101.97 us | p50=  103.19 us | p95=  130.10 us | p99=  167.81 us
SeccompTrapPlatform (spin_ns=0)      | mean=  123.78 us | p50=  120.10 us | p95=  151.41 us | p99=  196.32 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    7.08 us | p50=    6.82 us | p95=    7.18 us | p99=   17.68 us
KvmPlatform (nested virt)            | mean=    9.38 us | p50=    9.15 us | p95=    9.27 us | p99=   16.34 us
```

---

# Three-Column x86-64 Guest Scoreboard (`native Linux` | `gVisor runsc` | `rvisor`)

Recorded per `AGENTS.md` ("gVisor is the comparison point") and Issue #51 to compare the **exact same freestanding static x86-64 ELF64 binary** (`benches/guests/scoreboard_guest.c`, compiled with `cc -O2 -static -nostdlib -no-pie -fno-stack-protector -fno-builtin`, `9,728` bytes, using only 6 Gate-G1 syscalls: `write`, `mmap`, `munmap`, `getpid`, `clock_gettime`, `exit_group`) across **native Linux**, **gVisor `runsc`**, and **rvisor `Platform` backends** in one invocation on the same machine.

> **Scope note:** Column 3 runs `scoreboard_guest` directly on `rvisor-kernel-platform` (`SeccompTrapPlatform`, `KvmPlatform`, `PtracePlatform`) through a minimal 6-syscall ELF64 runner inside `benches/runsc_scoreboard.rs` — not full `rvisor-warden` — so it isolates platform trap and MM mechanics (and reports both lazy 4 KiB demand-faulting and eager anonymous `mmap` installation). Full end-to-end `rvisor-warden` numbers (including startup, memory per sandbox, and snapshot/restore) belong in `rvisor-bench` once x86-64 `rvisor-warden` lands.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, **nested AMD-V virtualization**, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, 64-byte cache lines, `/dev/kvm` via nested AMD-V)
- **Comparator:** `/usr/local/bin/runsc` — **`runsc version release-20261123.2; spec: 1.2.1`** (`--rootless --network=none --platform=<systrap|kvm|ptrace> do`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimized)
- **Measured commit:** `8aac470` (branch `platform-x86-fault-and-runsc-bench`, 5 back-to-back runs in one shell loop)

> **Important caveats:**
> 1. **Both `runsc --platform=kvm` and `rvisor KvmPlatform` run under nested AMD-V virtualization (WSL2/Hyper-V), NOT bare-metal Linux.** Do not extrapolate KVM numbers to bare-metal `/dev/kvm`.
> 2. **Architecture difference on KVM:** `runsc --platform=kvm` runs the Go Sentry *inside* the guest VM in Ring 0 (`bluepill`), so guest `syscall` stays inside guest Ring 3 <-> Ring 0 with **zero VMEXIT**; `rvisor KvmPlatform` keeps the warden on the host, so every guest `syscall` triggers a VMEXIT+VMENTER (`out dx, al` PIO exit), which is heavily magnified under nested virtualization.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
```

## Five-Run Summary (`8aac470`, `--release`, Unpinned 32-Thread Host)

Workloads executed by `scoreboard_guest`:
- **`syscall`:** 500 warmup + 20,000 measured `SYS_getpid` calls timed with `clock_gettime(CLOCK_MONOTONIC)`.
- **`pagefault`:** `mmap(NULL, 4 MiB, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0)` followed by one store to each of `1,024 × 4 KiB` pages, reporting both touch-only `page_fault` (µs/page) and total `mmap + touch` (`mmap+fault`, µs/page).

### Syscall & Page-Fault Comparison (Median and Min–Max Spread across 5 Runs)

| Runtime / Platform | `SYS_getpid` ns median (min–max) | `SYS_getpid` µs median | Page-fault touch µs/page median (min–max) | `mmap` + fault µs/page median (min–max) | Platform `#PF` traps |
|---|---:|---:|---:|---:|---:|
| **Column 1 — Native Linux** | **81.20** (77.01–100.14) | **0.081** | **1.226** (1.020–1.302) | **1.229** (1.023–1.304) | — (host kernel) |
| **Column 2 — `runsc --platform=systrap`** | **2,107.71** (2,095.40–2,169.63) | **2.108** | **2.229** (2.098–2.496) | **2.340** (2.211–2.620) | — (not exposed by `runsc`) |
| **Column 2 — `runsc --platform=kvm` (nested)** | **694.16** (689.43–716.78) | **0.694** | **8.206** (8.016–8.902) | **8.417** (8.191–9.093) | — (not exposed by `runsc`) |
| **Column 2 — `runsc --platform=ptrace`** | **60,855.62** (59,322.09–61,295.67) | **60.856** | **2.523** (2.283–2.794) | **2.696** (2.440–2.921) | — (not exposed by `runsc`) |
| **Column 3 — `rvisor SeccompTrap` (`spin_ns=50us`, eager anon `mmap`)** | **1,511.81** (1,473.73–1,656.63) | **1.512** | **1.925** (1.849–2.199) | **1.979** (1.901–2.291) | 0 (1 `mmap` RPC) |
| **Column 3 — `rvisor SeccompTrap` (`spin_ns=50us`, lazy 4 KiB `#PF`)** | *(same)* | *(same)* | **8.735** (8.528–9.440) | **8.751** (8.544–9.469) | 1,024 |
| **Column 3 — `rvisor SeccompTrap` (`spin_ns=0`, eager anon `mmap`)** | **53,490.09** (51,968.91–54,395.30) | **53.490** | **2.047** (1.935–2.306) | **2.246** (2.131–2.483) | 0 (1 `mmap` RPC) |
| **Column 3 — `rvisor SeccompTrap` (`spin_ns=0`, lazy 4 KiB `#PF`)** | *(same)* | *(same)* | **128.999** (124.902–130.719) | **129.114** (125.020–130.843) | 1,024 |
| **Column 3 — `rvisor KvmPlatform` (nested, eager 2 MiB `PDE_PS`)** | **7,965.16** (7,664.44–8,134.74) | **7.965** | **9.210** (8.835–10.279) | **9.318** (8.932–10.387) | 0 (eager 2 MiB) |
| **Column 3 — `rvisor KvmPlatform` (nested, lazy 4 KiB `#PF`)** | *(same)* | *(same)* | **19.825** (18.693–20.225) | **19.855** (18.718–20.271) | 1,024 |
| **Column 3 — `rvisor PtracePlatform` (eager anon `mmap`)** | **17,734.81** (17,573.94–17,931.29) | **17.735** | **1.817** (1.704–1.911) | **1.950** (1.847–2.046) | 0 (1 `mmap` RPC) |
| **Column 3 — `rvisor PtracePlatform` (lazy 4 KiB `#PF`)** | *(same)* | *(same)* | **106.406** (102.422–107.611) | **106.542** (102.488–107.685) | 1,024 |

## Representative Raw Output (Run 1 of 5, `8aac470`, `--release`)

```text
=== 3-Column x86-64 Guest Scoreboard (native Linux | runsc | rvisor) ===
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 9728 bytes)
runsc comparator: /usr/local/bin/runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 iters (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)

--- Column 1: Native Linux ---
native Linux                         | syscall=   100.14 ns ( 0.100 us) | page_fault=  1.020 us (mmap+fault=  1.023 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  2140.05 ns ( 2.140 us) | page_fault=  2.098 us (mmap+fault=  2.236 us)
runsc --platform=kvm (nested)        | syscall=   694.16 ns ( 0.694 us) | page_fault=  8.136 us (mmap+fault=  8.323 us)
runsc --platform=ptrace              | syscall= 59501.82 ns (59.502 us) | page_fault=  2.283 us (mmap+fault=  2.440 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1656.63 ns ( 1.657 us) | lazy_pf=  9.005 us (mmap+pf=  9.021 us, faults=1024) | eager_mmap= 2.079 us (mmap+pf= 2.124 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 53490.09 ns (53.490 us) | lazy_pf=124.902 us (mmap+pf=125.020 us, faults=1024) | eager_mmap= 1.935 us (mmap+pf= 2.131 us, faults=0)
rvisor KvmPlatform (nested)          | syscall=  8084.72 ns ( 8.085 us) | lazy_pf= 20.198 us (mmap+pf= 20.227 us, faults=1024) | eager_mmap= 9.494 us (mmap+pf= 9.592 us, faults=0)
rvisor PtracePlatform                | syscall= 17860.20 ns (17.860 us) | lazy_pf=102.422 us (mmap+pf=102.488 us, faults=1024) | eager_mmap= 1.760 us (mmap+pf= 1.884 us, faults=0)
```

## Decisions & Engineering Takeaways Driven by These Measurements

1. **Hardened `rvisor SeccompTrapPlatform` beats `runsc --platform=systrap` decisively on syscall traps (`1.39×` faster, non-overlapping spreads) and matches/edges ahead on eager anonymous page faults (`1.18×` median):**
   Across all 5 runs, `rvisor SeccompTrapPlatform (spin_ns=50us)` delivers `1.512 µs` (`1.474–1.657 µs`) guest syscalls vs `runsc --platform=systrap`'s `2.108 µs` (`2.095–2.170 µs`, strictly non-overlapping). On `mmap`+touch, `rvisor SeccompTrapPlatform (spin_ns=50us)` eager sparse `mmap` measures `1.979 µs/page` (`1.901–2.291 µs`) vs `runsc --platform=systrap`'s `2.340 µs/page` (`2.211–2.620 µs`, slight tail overlap on 1 of 5 runs). `rvisor PtracePlatform` is strictly faster than `runsc --platform=ptrace` on both syscalls (`17.735 µs` vs `60.856 µs`, **`3.43×`**) and eager anonymous `mmap`+touch (`1.950 µs/page` vs `2.696 µs/page`, **`1.38×`**).
2. **PR #180 security hardening added zero measurable syscall-trap regression:**
   Splitting vCPU and MM stub threads with dual `SECCOMP_RET_KILL_PROCESS` BPF filters, read-only `MmReqPage`, exact `[start+2..end)` IP bounds, and `KICK_SIG = 64` kept `SeccompTrapPlatform (spin_ns=50us)` at `1.40 µs` median p50 (`1.34–1.42 µs`, vs `1.44 µs` pre-hardening).
3. **Eagerly installing sparse anonymous `mmap` extents into the platform wins `4.4×` on `SeccompTrapPlatform` and `55×` on `PtracePlatform`:**
   On demand-paged 4 KiB traps (`lazy_pf`), `SeccompTrapPlatform` pays `6.92 µs` p50 per pure `#PF -> map -> resume -> next #PF` round trip (`8.751 µs/page` end-to-end including host zero-fill), whereas installing a sparse `memfd` backing eagerly at `SYS_mmap` time drops `mmap`+fault to **`1.979 µs/page`** (`4.4×` faster, strictly non-overlapping `1.901–2.291` vs `8.544–9.469`) because host Linux zero-fills touched pages inside the stub without trapping back to the warden — while untouched pages remain uncommitted in the sparse `memfd`. On `PtracePlatform`, the same optimization drops `mmap`+fault from `106.542 µs/page` to **`1.950 µs/page`** (`55×` faster). This directly informs `rvisor-kernel-mm`'s anonymous mapping policy for non-KVM platforms (similar in effect to how `runsc` avoids per-4 KiB platform traps on sequential anonymous touches).
4. **Why `runsc --platform=kvm` beats host-warden `KvmPlatform` on nested syscalls (`0.694 µs` vs `7.965 µs`):**
   gVisor's KVM Sentry runs inside guest Ring 0 (`bluepill`), avoiding VMEXIT on guest syscalls even under nested virtualization; rvisor's host-warden `KvmPlatform` pays one nested AMD-V VMEXIT per syscall (`~7.7 µs`) and one nested `#PF` VMEXIT per lazy fault (`~9.2 µs`). On eager anonymous `mmap`+touch under nested virtualization, `rvisor KvmPlatform` (`9.318 µs/page`, `8.932–10.387`) and `runsc --platform=kvm` (`8.417 µs/page`, `8.191–9.093`) have overlapping 5-run spreads. Bare-metal KVM numbers remain to be measured on non-nested Linux hardware.
