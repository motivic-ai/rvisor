# `rvisor-kernel-platform` Benchmarks

Recorded per Issue #51 and root `AGENTS.md` to document reproducible latency/throughput measurements and the implementation decisions they drove for `LinuxHost`, the arm64 Linux `PtracePlatform` (Package R3), and the arm64 Linux `SeccompTrapPlatform` (Package K3).

---

## Native arm64 Linux: `trap_cost` and `dirty_pages` incl. `UFFD_FEATURE_WP_ASYNC` (rented VM, not Docker)

Run by the orchestrator on request (issue #14), raw output posted there unedited.

### Environment

- **Machine:** rented arm64 virtual machine, 4 vCPUs (Arm Neoverse-V1, one thread per core), 16 GiB, network block storage. Not bare metal, not in a container; nothing else running.
- **OS / kernel:** Ubuntu 24.04, `Linux 7.0.0-1018-aws aarch64`, 4 KiB pages, THP `madvise`, `vm.unprivileged_userfaultfd=1`, shell with `Seccomp: 0`, `Seccomp_filters: 0` (no outer filter, so the `USER_NOTIF` preemption trap does not apply).
- **Commit / toolchain:** `main` at `7e57eda`, `rustc 1.100.0`, `bench` profile, unprivileged user.

### Command

```sh
cargo bench -p rvisor-kernel-platform --no-run
for i in 1 2 3 4 5; do
  echo "=== RUN $i ==="
  timeout 600 cargo bench -p rvisor-kernel-platform --bench dirty_pages
  timeout 600 cargo bench -p rvisor-kernel-platform --bench trap_cost
done
```

### Five-run summary (median, min–max)

Syscall trap round trip (`SYS_getpid`, 10,000 traps per run; native: 100,000 raw `svc #0`):

| Backend | p50 µs | p99 µs |
|---|---:|---:|
| native Linux `svc #0` | 0.228 (0.227–0.230) mean | — |
| `PtracePlatform` | 35.62 (34.38–36.94) | 41.82 (41.26–43.29) |
| `SeccompTrapPlatform` `spin_ns=0` | 9.93 (9.84–10.14) | 12.72 (12.53–13.47) |
| `SeccompTrapPlatform` `spin_ns=50us` (default) | 2.36 (2.30–2.39) | 2.71 (2.66–2.75) |

Page-fault round trip (`#PF -> Platform::map 4 KiB -> resume`, 2,560 faults per run):

| Backend | p50 µs | p99 µs |
|---|---:|---:|
| `PtracePlatform` (noisy: p50 spread 39–61 µs) | 53.89 (39.29–61.49) | 63.88 (53.22–74.62) |
| `SeccompTrapPlatform` `spin_ns=0` | 24.03 (23.98–24.24) | 30.03 (29.37–30.66) |
| `SeccompTrapPlatform` `spin_ns=50us` | 8.50 (8.28–8.69) | 12.55 (11.99–12.91) |

4 KiB MM operations, p50 µs (`map` / `protect` / `unmap`): `PtracePlatform` 18.66 / 18.01 / 18.48; `SeccompTrapPlatform` `spin_ns=0` 12.79 / 8.27 / 8.71; `spin_ns=50us` 5.08 / 0.99 / 1.40 (each 5-run range within ±4 %).

Non-destructive dirty scan, 64 MiB, µs (`pread64` vs `PAGEMAP_SCAN`): `PrivateAnon` clean 64.5 vs 0.8, 1 % sparse 106.4 vs 26.1, 100 % dense 161.6 vs 106.7; `SharedMemfd` clean 62.0 vs 1.3, 100 % dense 158.2 vs 106.6; `PrivateFile` clean 221.1 (177.7–279.4) vs 138.3 (103.3–187.6), 100 % dense 160.7 vs 153.8.

`UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` incremental scan (first measurement on arm64):

| Region | Backing | 1 % dirty | Clean scan µs | 1 % dirty scan+rearm µs | First-write WP fault ns/page |
|---|---|---:|---:|---:|---:|
| 16 MiB | `PrivateAnon` | 41 | 5.8 (5.8–5.8) | 661.2 (660.1–663.4) | 1077.9 (1013.6–1151.9) |
| 64 MiB | `PrivateAnon` | 164 | 20.9 (20.9–21.0) | 2824.6 (2817.4–2828.3) | 1121.7 (1079.9–1140.5) |
| 16 MiB | `SharedMemfd` | 41 | 5.8 (5.8–5.9) | 665.9 (660.9–666.3) | 1164.3 (1142.7–1308.8) |
| 64 MiB | `SharedMemfd` | 164 | 21.0 (20.9–21.1) | 2843.0 (2822.6–2947.7) | 1190.3 (1137.6–1251.3) |

### Representative raw output (run 1 of 5, cargo warnings removed)

```text
=== RUN 1 ===
     Running benches/dirty_pages.rs (target/release/build/rvisor-kernel-platform/0d03c9e69fa9e0e0/out/dirty_pages-0d03c9e69fa9e0e0)
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     44.1 us (  92.9 Mp/s) | scan:     26.2 us ( 156.2 Mp/s) |  1.68x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     43.3 us (  94.6 Mp/s) | scan:     26.1 us ( 156.7 Mp/s) |  1.66x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     43.8 us (  93.6 Mp/s) | scan:     36.2 us ( 113.2 Mp/s) |  1.21x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     45.7 us (  89.7 Mp/s) | scan:     32.1 us ( 127.6 Mp/s) |  1.42x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     43.0 us (  95.3 Mp/s) | scan:     42.1 us (  97.3 Mp/s) |  1.02x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     16.2 us ( 253.1 Mp/s) | scan:      0.7 us (5816.1 Mp/s) | 22.98x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     26.7 us ( 153.4 Mp/s) | scan:      7.0 us ( 585.8 Mp/s) |  3.82x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     27.9 us ( 147.0 Mp/s) | scan:     17.2 us ( 238.1 Mp/s) |  1.62x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     22.9 us ( 179.0 Mp/s) | scan:      7.4 us ( 554.4 Mp/s) |  3.10x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     43.9 us (  93.4 Mp/s) | scan:     27.2 us ( 150.8 Mp/s) |  1.62x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     15.8 us ( 259.8 Mp/s) | scan:      0.9 us (4413.6 Mp/s) | 16.99x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     26.0 us ( 157.5 Mp/s) | scan:      7.0 us ( 581.3 Mp/s) |  3.69x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     27.1 us ( 150.9 Mp/s) | scan:     17.3 us ( 237.1 Mp/s) |  1.57x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     27.2 us ( 150.4 Mp/s) | scan:      8.1 us ( 504.7 Mp/s) |  3.36x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     42.6 us (  96.2 Mp/s) | scan:     27.3 us ( 150.2 Mp/s) |  1.56x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:    279.4 us (  58.6 Mp/s) | scan:    187.6 us (  87.4 Mp/s) |  1.49x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:    210.5 us (  77.8 Mp/s) | scan:    132.8 us ( 123.4 Mp/s) |  1.59x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:    172.0 us (  95.3 Mp/s) | scan:    148.3 us ( 110.5 Mp/s) |  1.16x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:    167.5 us (  97.8 Mp/s) | scan:    111.0 us ( 147.5 Mp/s) |  1.51x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:    162.6 us ( 100.8 Mp/s) | scan:    153.8 us ( 106.5 Mp/s) |  1.06x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     64.6 us ( 253.6 Mp/s) | scan:      0.8 us (19903.5 Mp/s) | 78.48x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:    106.5 us ( 153.8 Mp/s) | scan:     26.1 us ( 628.6 Mp/s) |  4.09x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:    110.4 us ( 148.4 Mp/s) | scan:     69.6 us ( 235.5 Mp/s) |  1.59x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     88.3 us ( 185.6 Mp/s) | scan:     27.3 us ( 600.1 Mp/s) |  3.23x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:    161.6 us ( 101.4 Mp/s) | scan:    106.7 us ( 153.6 Mp/s) |  1.52x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     61.6 us ( 266.2 Mp/s) | scan:      1.1 us (15565.3 Mp/s) | 58.47x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:    103.8 us ( 157.8 Mp/s) | scan:     26.0 us ( 630.1 Mp/s) |  3.99x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:    107.5 us ( 152.4 Mp/s) | scan:     69.4 us ( 236.1 Mp/s) |  1.55x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     86.8 us ( 188.8 Mp/s) | scan:     28.1 us ( 583.7 Mp/s) |  3.09x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:    158.7 us ( 103.2 Mp/s) | scan:    106.7 us ( 153.5 Mp/s) |  1.49x
=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
16 MiB | PrivateAnon | clean_scan:     5.8 us | 1%_dirty( 41p) scan+rearm:   661.6 us | wp_fault:  1077.9 ns/page
64 MiB | PrivateAnon | clean_scan:    20.9 us | 1%_dirty(164p) scan+rearm:  2826.5 us | wp_fault:  1121.7 ns/page
16 MiB | SharedMemfd | clean_scan:     5.8 us | 1%_dirty( 41p) scan+rearm:   665.2 us | wp_fault:  1142.7 ns/page
64 MiB | SharedMemfd | clean_scan:    21.1 us | 1%_dirty(164p) scan+rearm:  2843.0 us | wp_fault:  1190.3 ns/page
     Running benches/trap_cost.rs (target/release/build/rvisor-kernel-platform/c93fce79987b362e/out/trap_cost-c93fce79987b362e)
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.228 us (227.9 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   32.15 us | p50=   34.38 us | p95=   37.23 us | p99=   41.26 us
SeccompTrapPlatform (spin_ns=0)      | mean=   10.25 us | p50=   10.14 us | p95=   10.51 us | p99=   13.47 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.32 us | p50=    2.30 us | p95=    2.35 us | p99=    2.66 us
=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   54.49 us | p50=   61.49 us | p95=   67.75 us | p99=   74.62 us
SeccompTrapPlatform (spin_ns=0)      | mean=   24.26 us | p50=   24.02 us | p95=   25.10 us | p99=   30.66 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    8.62 us | p50=    8.38 us | p95=    9.20 us | p99=   12.55 us
=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  18.93 us (mean   19.21) | protect p50=  18.26 us (mean   18.52) | unmap p50=  18.76 us (mean   19.03)
SeccompTrapPlatform (spin_ns=0)      | map p50=  12.79 us (mean   12.95) | protect p50=   8.27 us (mean    8.32) | unmap p50=   8.71 us (mean    8.89)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   5.08 us (mean    5.13) | protect p50=   1.02 us (mean    1.04) | unmap p50=   1.40 us (mean    1.51)
```

### Decisions

1. **Spin-then-futex default stands on native arm64:** `spin_ns=50us` is 4.2× faster than `spin_ns=0` on syscalls (2.36 vs 9.93 µs) and 2.8× on page faults (8.50 vs 24.03 µs), and 15× faster than `PtracePlatform` on syscalls. The spin burns a host core while a vCPU waits; this VM had spare cores, so the result says nothing yet about vCPUs outnumbering host cores (open decision in the roadmap).
2. **`LinuxHost::dirty_pages` stays non-destructive `PAGEMAP_SCAN` on arm64:** it wins every `PrivateAnon`/`SharedMemfd` row. Unlike the x86-64 WSL run below, `PrivateFile` leans towards `PAGEMAP_SCAN` here (per-run ratios 1.02×–1.76×), but several rows overlap within the 5-run spread (64 MiB 100 % dense: `pread64` 159.9–168.5 µs vs scan 152.9–160.5 µs), so nothing is decided for `PrivateFile`; `pread64` is kept there on simplicity (one path on both arches).
3. **`UFFD_FEATURE_WP_ASYNC` re-arm is expensive on this arm64 VM:** re-protecting only the written pages (`PM_SCAN_WP_MATCHING`) costs about 16–17 µs per dirty page (661 µs for 41 pages; 2,825 µs for 164), against 43.9 µs (19.4–69.6) for 164 pages on the x86-64 WSL2 VM below (kernel 6.18 vs 7.0 here), a gap of roughly 40–150× that survives both spreads; the first write after re-arm costs about 1.1 µs per page. Both machines are VMs, so virtualization alone does not explain the gap; the cause is not established and bare metal was not measured. Incremental snapshot passes on arm64 should not assume a cheap re-arm.

---

## Package K3: Hardened Arm64 `trap_cost` (`native` vs. `PtracePlatform` vs. `SeccompTrapPlatform`)

Recorded per Issue #51 and root `AGENTS.md` after Package K3 parity & security hardening (Issue #20 object-safe `Platform` API, two-thread MM/vCPU split with dual `SECCOMP_RET_KILL_PROCESS` BPF filters, sealed `code_memfd`, read-only `MmReqPage`, lazy FPSIMD transfer, and hybrid `SECCOMP_RET_TRAP | tag` + `SECCOMP_RET_USER_NOTIF` `-514`/`-516` recovery).

### Environment

- **Host hardware:** Apple M3 Pro (arm64, 128-byte cache lines)
- **Host OS:** macOS `25.1.0` (`Darwin 25.1.0 RELEASE_ARM64_T6030 arm64`)
- **Container:** Docker Desktop `rvisor-dev:arm64` (`--platform linux/arm64`, default Docker seccomp profile; no `--unconfined` or `--privileged`)
- **Guest Linux kernel:** `Linux 6.12.54-linuxkit #1 SMP aarch64 GNU/Linux` (11 vCPUs, 4 KiB host pages)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimized)
- **Measured commit:** `8ff9608` (branch `platform-arm64-k3`, 5 back-to-back runs in one shell loop)

> Note: All Linux arm64 measurements below were taken inside Docker Desktop's virtualized `6.12.54-linuxkit` VM on macOS, not bare-metal Linux. Five back-to-back invocations were run at commit `8ff9608` and reported as median with min–max spread. Bare-metal arm64 Linux, 64-thread scaling, and arm64 `KvmPlatform` (not yet implemented) were not measured on this machine.

### Reproducible Command

On native arm64 Linux:

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
```

From macOS inside `rvisor-dev:arm64`:

```sh
docker run --rm --init --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  timeout 180 cargo bench -p rvisor-kernel-platform --bench trap_cost
```

### Five-Run Summary (`8ff9608`, `--release`, 11-vCPU LinuxKit Arm64 VM)

#### Syscall trap round-trip (`SYS_getpid`, 500 warmup + 10,000 measured traps per run; native: 100,000 raw `svc #0` calls)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) |
|---|---:|---:|---:|---:|
| **Native Linux `SYS_getpid` (raw `svc #0`)** | **0.194** (0.194–0.199) | — | — | — |
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **1.22** (1.21–1.27) | **1.21** (1.17–1.21) | **1.29** (1.25–1.33) | **1.50** (1.46–1.62) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **37.66** (37.20–38.13) | **37.58** (37.04–37.83) | **41.75** (41.58–42.00) | **47.33** (47.12–47.62) |
| **`PtracePlatform` (`PTRACE_SYSEMU` + `x7` workaround)** | **108.76** (104.31–110.37) | **107.92** (106.96–109.00) | **119.17** (117.75–119.79) | **125.83** (124.42–130.12) |

#### Page-fault round trip (`#PF(WRITE) -> Platform::map 4 KiB -> resume -> next #PF`, `1 × 512` warmup + `5 × 512 = 2,560` pure fault samples per run)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) |
|---|---:|---:|---:|---:|
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **4.92** (4.92–5.35) | **4.83** (4.79–4.83) | **5.08** (5.04–6.50) | **6.17** (6.08–17.46) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **81.41** (80.60–87.31) | **80.29** (79.96–86.62) | **88.71** (88.29–96.92) | **95.92** (95.12–103.62) |
| **`PtracePlatform` (`SIGSEGV` + `map` + resume)** | **152.64** (144.04–155.49) | **153.00** (150.79–155.08) | **163.29** (162.75–169.54) | **172.38** (169.92–177.46) |

#### 4 KiB Address-Space MM Operations (50 warmup + 500 measured iterations per run)

| Backend | `map` p50 µs median (min–max) | `protect` p50 µs median (min–max) | `unmap` p50 µs median (min–max) |
|---|---:|---:|---:|
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **2.96** (2.92–2.96) | **0.54** (0.54–0.54) | **0.75** (0.75–0.75) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **41.21** (40.83–43.88) | **36.42** (36.00–38.88) | **37.00** (36.67–40.04) |
| **`PtracePlatform` (raw control thread)** | **77.96** (77.50–78.88) | **76.08** (75.08–77.04) | **77.04** (75.58–77.83) |

Headline speedups of hardened `SeccompTrapPlatform` (`spin_ns = 50_000`) across the 5 runs:
- **Syscall trap (`SYS_getpid`):** **89.2× faster p50** (`1.21 µs` vs. `107.92 µs`) than `PtracePlatform` and **31.1× faster p50** than pure-futex (`37.58 µs`), with strictly non-overlapping spreads.
- **4 KiB demand page-fault round trip (`#PF -> map -> resume -> next #PF`):** **31.7× faster p50** (`4.83 µs` vs. `153.00 µs`) than `PtracePlatform` and **16.6× faster p50** than pure-futex (`80.29 µs`), while reporting exact `ESR_MAGIC` `Access::READ`/`WRITE`/`EXEC` (vs. `Access::UNKNOWN` under `ptrace`).
- **4 KiB `Platform::map` / `protect` / `unmap`:** **26.3×** (`map`), **140.9×** (`protect`), and **102.7×** (`unmap`) faster p50 than `PtracePlatform`.

### Representative Raw Output (Run 1 of 5, `8ff9608`, `--release`)

```text
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.199 us (199.4 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=  107.85 us | p50=  108.04 us | p95=  119.79 us | p99=  130.12 us
SeccompTrapPlatform (spin_ns=0)      | mean=   37.66 us | p50=   37.08 us | p95=   41.58 us | p99=   47.33 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    1.23 us | p50=    1.21 us | p95=    1.25 us | p99=    1.50 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  155.49 us | p50=  155.08 us | p95=  166.21 us | p99=  174.04 us
SeccompTrapPlatform (spin_ns=0)      | mean=   81.45 us | p50=   80.29 us | p95=   88.71 us | p99=   95.33 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    4.92 us | p50=    4.83 us | p95=    5.08 us | p99=    6.17 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  78.62 us (mean   77.66) | protect p50=  76.71 us (mean   75.17) | unmap p50=  77.62 us (mean   76.27)
SeccompTrapPlatform (spin_ns=0)      | map p50=  41.08 us (mean   41.75) | protect p50=  36.42 us (mean   36.96) | unmap p50=  37.00 us (mean   37.43)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.92 us (mean    3.10) | protect p50=   0.54 us (mean    0.55) | unmap p50=   0.75 us (mean    0.95)
```

### Decisions Driven by Post-Hardening K3 Measurements

1. **Lazy FPSIMD transfer (`CMD_GET_FP` / `CMD_SET_FP`) makes hardened traps faster than pre-hardening (`1.21 µs` vs. `1.38–1.42 µs` p50):**
   Leaving live NEON/FPSIMD state untouched inside `ucontext.__reserved` on hot `run()` traps — and transferring the 528-byte `FpState` only on explicit `get_fp_state`/`set_fp_state` or vCPU/space migration — drops steady-state `svc #0` latency to **`1.21 µs` p50** (`1.17–1.21 µs`, `1.50 µs` p99) even with full PR #180/#201 hardening enabled.
2. **Two-thread MM/vCPU isolation, sealed `code_memfd`, and read-only `MmReqPage` preserve sub-microsecond `protect`/`unmap` (`0.54 / 0.75 µs` p50) and `4.83 µs` demand page faults:**
   Splitting Thread 0 (MM-only, all signals blocked, dedicated MM BPF filter) from Thread 1 (vCPU-only, zero MM/fd syscalls allowed) and mapping both sealed `code_memfd` (populated via `sys::write_all`, `F_SEAL_WRITE`) and `MmReqPage` (`O_RDONLY` fd) with `VM_MAYWRITE` cleared keeps `protect` (`0.54 µs` p50) and `unmap` (`0.75 µs` p50) unchanged while paying only `2.96 µs` p50 on `map` (which passes each backing fd over `SCM_RIGHTS` and closes it immediately so zero backing fds linger in the stub). Combining a `#PF` exit, 4 KiB `map`, and guest resume completes in **`4.83 µs` p50**.
3. **Keep `spin_ns = 50_000` (50 µs) as multi-core default and `SeccompTrapConfig::pure_futex()` (`spin_ns = 0`) for 1-CPU / oversubscribed hosts:**
   Bounded `cntvct_el0` spinning with Dekker `warden_sleeping`/`stub_sleeping` suppression eliminates cross-process `FUTEX_WAIT`/`FUTEX_WAKE` on active workloads (**31.1×** faster traps and **16.6×** faster demand faults than `spin_ns = 0`), while `pure_futex()` remains exposed for single-core or heavily oversubscribed machines where spinning cannot overlap.
4. **Hybrid `SECCOMP_RET_TRAP | tag` + `SECCOMP_RET_USER_NOTIF` preserves exact 64-bit `x0` without regressing the hot path or losing to container seccomp profiles:**
   Normal guest `svc #0` traps exit the vCPU BPF filter in 4 instructions (`SECCOMP_RET_TRAP | 0`), keeping hot-path trap latency at `1.21 µs` p50. Sign-extended and zero-extended `-514`/`-516` (`args[0]_hi in {0, 0xFFFF_FFFF}`) stay on `SECCOMP_RET_TRAP | tag` (decoded from `si_errno`), keeping them on the fast path AND beating outer container `SECCOMP_RET_ERRNO` profiles (`0x0003_0000 < 0x0005_0000`) even on negative/unknown syscall numbers. Only non-trivial upper 32 bits (`args[0]_hi != 0 && args[0]_hi != 0xFFFF_FFFF`) with `args[0]_lo in {-514, -516}` take the `SECCOMP_RET_USER_NOTIF` slow path handled by the monotonic-token-keyed `NotifWatcher`.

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

---

# Package K2: Ring-0 KVM Prototypes (`K1` vs `K2(a)` vs `K2(b)` vs `runsc` vs Native)

Recorded to evaluate the two Package K2 Ring-0 KVM designs in `docs/designs/k2-ring0-kvm.md` using minimal working prototypes of **both** arrangements running the **exact same freestanding static x86-64 ELF64 binary** (`benches/guests/scoreboard_guest.c`, `9,760` bytes) in one run on the same machine:

- **`rvisor K1` (`KvmPlatform`, host warden):** Existing K1 backend — every guest syscall, `#PF`, and host I/O call exits to host userspace.
- **`rvisor K2(a)` (hosted Rust in KVM guest Ring 0, `bluepill`-style):** Maps the hosted Rust benchmark binary's own `/proc/self/exe` `.text`/`.rodata` segments and a 48 MiB RW arena **1:1 (`Guest VA == Host VA`)** into KVM; `MSR_LSTAR` and `IDT[14]` (`#PF`) point directly to hosted Rust functions (`k2a_lstar_trampoline` / `k2a_handle_syscall` / `k2a_handle_pagefault`) with full 16-XMM (`xmm0`–`xmm15`, 256 B) save/restore so compiler-emitted SSE/SSE2 instructions in Ring 0 never corrupt Ring-3 guest SIMD state. Pure syscalls (`getpid`, `clock_gettime`, `mmap`, `munmap`) and demand `#PF` run in guest Ring 0 (**0 VMEXITs**); host-crossing `SYS_write` triggers a `bluepill` VMEXIT (`out 0x81, al`) to the host thread and resumes.
- **`rvisor K2(b)` (freestanding Ring-0 kernel + lock-free shared-memory Host I/O Ring):** Compiles standalone freestanding `benches/guests/k2b_kernel.c` (`-ffreestanding -nostdlib -fno-builtin -mcmodel=kernel -mno-sse -mno-sse2`, `2,815` bytes) linked strictly in the high canonical kernel half (`0xffff_ffff_8020_0000`) with zero host `.text` mapped and zero FPU/SSE instructions in Ring 0. Pure syscalls and demand `#PF` run in Ring 0 (**0 VMEXITs**), AND host-crossing `SYS_write` crosses over a cache-line-padded SPSC shared-memory Host I/O Ring served by a dedicated host I/O poller thread (**0 VMEXITs**).

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, **nested AMD-V virtualization**, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, 64-byte cache lines, `/dev/kvm` via nested AMD-V, `KVM_GET_TSC_KHZ = 4,291,834 kHz`)
- **Comparator:** `/usr/local/bin/runsc` — **`runsc version release-20261123.2; spec: 1.2.1`** (`--rootless --network=none --platform=<kvm|systrap> do`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cc (Ubuntu 13.3.0-6ubuntu2~24.04.1)`, `bench` profile (`--release` optimized)
- **Measured commit:** `e10260e` (branch `platform-x86-k2-ring0`, 5 back-to-back runs in one shell loop)

> **Nested KVM Caveat & Prototype Scope (What This Measurement Can and Cannot Settle):**
> All KVM rows (`runsc --platform=kvm`, `K1`, `K2(a)`, `K2(b)`) ran under **nested AMD-V** (Hyper-V L0 -> WSL2 L1 -> KVM L2). Nested virtualization inflates L1<->L2 VMEXIT cost by ~7–15× (~5.8–8.6 µs nested vs ~0.5–1.2 µs bare metal) and inflates lazy nested NPT faults (~5.6 µs nested vs ~0.4–0.8 µs bare metal). In addition, K2(a) and K2(b) here are **minimal 6-syscall prototypes** without `rvisor-kernel-sys` dispatch, scheduler locking, or full signal/Sentry bookkeeping (`runsc --platform=kvm` runs the full gVisor Go Sentry); therefore these numbers measure the **platform Ring-3 <-> Ring-0 transition and VMEXIT-avoidance floor**, not a full-warden vs full-Sentry comparison.
> - **Settled here:** Ring 3 <-> Ring 0 `syscall`/`sysretq` transition & handler floor in hosted Rust with full 16-XMM save/restore (**26.9 ns**, verified directly against host `Instant::now()` over 500k iterations: `12.79–15.76 ms` wall clock vs `12.55–15.39 ms` guest TSC) vs freestanding `-mno-sse` Ring 0 (**24.2 ns**, 500k wall clock `12.09–15.20 ms` vs `11.84–14.90 ms` guest TSC — showing XMM save/restore adds ~2.7 ns), 0-VMEXIT mechanics of both K2(a) and K2(b) on pure syscalls and demand `#PF`, and 0-VMEXIT shared-memory Host I/O Ring latency (**337.4 ns** cross-core round trip including host `write(/dev/null)`).
> - **NOT settled here (requires bare-metal KVM):** Exact production latency ratio between K2(a)'s host-crossing VMEXIT and K2(b)'s shared-memory Host I/O Ring (on bare metal, K2(a)'s VMEXIT drops from ~6.2 µs toward ~0.6–1.2 µs, narrowing the gap with K2(b)'s ~337 ns ring + polling CPU cost), bare-metal EPT/NPT demand-fault cost, and multi-vCPU LAPIC IPI TLB shootdown cost.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench k2_ring0
```

## Five-Run Summary (`e10260e`, `--release`, Unpinned 32-Thread Host)

Workloads executed by `scoreboard_guest`:
- **`syscall`:** 500 warmup + 20,000 measured `SYS_getpid` calls.
- **`pagefault`:** `mmap(NULL, 4 MiB, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0)` + 1,024 × 4 KiB write touches (demand-faulted 4 KiB pages).
- **`writeio`:** 500 warmup + 20,000 measured `SYS_write(2, payload, 16)` calls to `/dev/null` (host-crossing I/O).

| Runtime / Backend | `getpid` ns/call median (min–max) | Demand `#PF` µs/4KiB median (min–max) | Host `write(2, 16B)` ns/call median (min–max) | VMEXITs (`sys` / `#PF` / `io`) |
|---|---:|---:|---:|---:|
| **native Linux** | **87.6** (86.4–109.5) | **1.27** (1.21–1.31) | **146.8** (143.1–165.3) | — |
| **`runsc --platform=kvm` (nested)** | **770.0** (748.9–871.2) | **9.23** (9.06–12.46) | **9,400.8** (8,230.7–9,918.3) | — |
| **`runsc --platform=systrap`** | **2,390.7** (2,315.2–2,452.3) | **2.28** (2.22–2.35) | **3,133.3** (2,915.7–4,173.2) | — |
| **`rvisor K1` (`KvmPlatform`, host warden, nested)** | **8,638.5** (8,067.6–9,454.0) | **21.25** (19.93–26.80) | **8,638.2** (8,369.2–10,745.7) | 20,504 / 1,031 / 20,504 |
| **`rvisor K2(a)` (hosted Rust Ring-0 + 16-XMM save, nested)** | **26.9** (25.1–27.4) | **6.87** (6.55–7.69)* | **6,218.5** (5,764.1–7,878.2) | 2 / 2 / 20,502 |
| **`rvisor K2(b)` (freestanding Ring-0 `-mno-sse` + shm ring, nested)** | **24.2** (22.2–24.8) | **6.83** (6.38–7.21)* | **337.4** (322.1–719.3) | **1 / 1 / 1** |

\* Even with pre-touched host RAM slabs (warm-slab sub-measurement: K2(a) median `5.66 µs` [`5.25–6.03`], K2(b) median `5.66 µs` [`5.38–13.21`]), KVM lazily populates L1->L2 nested NPT entries on first guest write to each new GPA, so ~5.6 µs of the ~6.8 µs demand `#PF` latency is nested NPT overhead rather than Ring-0 page-table installation.

## Representative Raw Output (Run 5 of 5, `e10260e`, `--release`)

```text
=== Package K2 Same-Run Comparison (K1 vs K2(a) vs K2(b) vs runsc vs native) ===
guest: freestanding scoreboard_guest.c (9760 B) | syscall_iters=20000 | pagefault_pages=1024 | writeio_iters=20000
runsc: runsc version release-20261123.2; spec: 1.2.1
NOTE: All KVM rows (runsc --platform=kvm, K1, K2a, K2b) reflect this host's KVM (nested AMD-V under WSL2/Hyper-V if virtualized).

| Runtime / Backend | `getpid` (ns/call) | Demand `#PF` (us/4KiB) | Host `write(2,16B)` (ns/call) | VMEXITs (sys / #PF / io) | Notes |
|---|---:|---:|---:|---:|---|
| native Linux | 86.8 ns | 1.27 us | 146.8 ns | - / - / - | host kernel directly |
| runsc --platform=kvm | 748.9 ns | 9.23 us | 9400.8 ns | - / - / - | gVisor Ring-0 Sentry (nested KVM); runsc version release-20261123.2; spec: 1.2.1 |
| runsc --platform=systrap | 2377.1 ns | 2.31 us | 3031.2 ns | - / - / - | gVisor systrap (non-KVM comparator); runsc version release-20261123.2; spec: 1.2.1 |
| rvisor K1 (KvmPlatform, host warden) | 8661.1 ns | 22.16 us | 8439.4 ns | 20504 / 1031 / 20504 | nested KVM; 1 VMEXIT per syscall, #PF, and write |
| rvisor K2(a) (hosted Rust Ring-0, bluepill) | 25.4 ns | 6.66 us | 5764.1 ns | 2 / 2 / 20502 | nested KVM; Ring-0 Rust (+XMM save) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=5.25us), 500k-wall=12.79ms/guest=12.55ms |
| rvisor K2(b) (freestanding Ring-0 + shm ring) | 22.2 ns | 6.38 us | 328.4 ns | 1 / 1 / 1 | nested KVM; Ring-0 (-mno-sse) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=5.55us), ring-IOs=20501, k2b=2815B, 500k-wall=12.50ms/guest=12.18ms |
```

## Decisions & Engineering Takeaways Driven by These Measurements

1. **Moving pure syscalls into KVM guest Ring 0 delivers a ~320–357× win over K1 (`24.2–26.9 ns` vs `8,638.5 ns`) and lowers the platform Ring-3 <-> Ring-0 transition floor to ~25 ns:**
   Both K2(a) and K2(b) execute hardware `syscall` -> `MSR_LSTAR` -> `sysretq` with 0 VMEXITs, no KPTI page-table switch, and no Go runtime/scheduler switch overhead (`~100–115` cycles on AMD Zen 5, cross-checked against host `Instant::now()` over 500k iterations: `12.09–15.76 ms` wall clock). Saving and restoring all 16 XMM registers in hosted-Rust K2(a) costs only **~2.7 ns** (`26.9 ns` vs K2(b)'s `-mno-sse` `24.2 ns`), proving hosted Rust in Ring 0 does not need to sacrifice XMM safety for speed. While a full warden dispatch table (`rvisor-kernel-sys`) will sit above this ~25 ns floor (whereas `runsc --platform=kvm` at `770.0 ns` runs the full Go Sentry), this settles the case for K2 over K1 unconditionally.
2. **Demand `#PF` in guest Ring 0 beats K1 by `3.1×` (`6.83–6.87 µs` vs `21.25 µs`) and beats `runsc --platform=kvm` (`9.23 µs`) by `1.34×` even under nested NPT:**
   Both K2(a) and K2(b) resolve all 1,024 demand page faults with **0 VMEXITs**, proving that once `ExtentPool` backs anonymous mappings from pre-registered KVM slabs (instead of 1 memslot per 4 KiB page), Ring-0 demand paging eliminates the entire `#PF` VMEXIT tax.
3. **K2(a) vs K2(b) is nearly identical on pure syscalls (`26.9 ns` vs `24.2 ns`) and `#PF` (`6.87 µs` vs `6.83 µs`), and diverges sharply on host-crossing I/O (`6,218.5 ns` vs `337.4 ns` nested — interim, NOT settled for bare metal):**
   `runsc --platform=kvm` (`9,400.8 ns` on `write(2, 16B)`) confirms Arrangement (a)'s fundamental behavior: every host-crossing syscall pays a VMEXIT round trip. K2(b)'s lock-free shared-memory Host I/O Ring eliminates VMEXITs on steady-state host I/O completely (`1` total VMEXIT for the entire run, `337.4 ns/write`, only `2.30×` native Linux `146.8 ns`). However, because nested AMD-V inflates K2(a)'s VMEXIT cost by ~7–15×, **selecting Arrangement (a) vs Arrangement (b) for production K2 remains interim** until `cargo bench -p rvisor-kernel-platform --bench k2_ring0` is re-run on a bare-metal Linux KVM host and weighed against K2(b)'s `no_std` + green-thread scheduler + polling-CPU cost (`docs/designs/k2-ring0-kvm.md`).

---

# Without KVM: K3 Syscall-Site Patching (`usertrap`) & K4 (In-Process MPK/PKU)

Recorded to evaluate the two non-KVM syscall-acceleration mechanisms in `docs/designs/k3-patching-and-k4-mpk.md` running the **exact same freestanding static x86-64 ELF64 binary** (`benches/guests/scoreboard_guest.c`, `9,728` bytes, 500 warmup + 20,000 measured `SYS_getpid` calls) in one invocation on the same machine:

- **`rvisor K3 unpatched` (`SeccompTrapPlatform`):** Existing hardened `SECCOMP_RET_TRAP` backend (`SIGSYS` + `rt_sigreturn` + cross-process shared-memory spin loop).
- **`rvisor K3 + syscall-site patching` (`usertrap`), prototype:** a hand-built stand-in, not the production design: forked stub, forward-relocation `jmp rel32` patching, trampoline at `0x80_0000`, unbounded spin on both sides. Limits are listed in `docs/designs/k3-patching-and-k4-mpk.md` section 2.
- **`rvisor K4 (in-process + hardware WRPKRU)`:** Hardware probe of `CPUID(7,0).ECX` (`PKU` bit 3, `OSPKE` bit 4) and Linux `SYS_pkey_alloc(0, 0)` (syscall 330). Auto-enables real `WRPKRU` domain switching on bare-metal hosts with `OSPKE=1`; left explicitly empty with reason on hosts where the hypervisor masks PKU.
- **`rvisor K4 lower bound (in-process, NO WRPKRU)`:** Executes the exact same guest binary in-process with every `syscall` site patched (12 at `931ae5a`, 16 at the current guest) to a direct Rust handler (saving all 16 guest XMM registers + `cld` + private trampoline stack, **without** `WRPKRU` and **without** memory isolation) to establish the hard lower bound for K4.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, dual-CCD Zen 5), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, 64-byte cache lines)
- **Hardware PKU/MPK probe:** `CPUID(7,0).ECX PKU=0 OSPKE=0 | SYS_pkey_alloc(0,0)=-1 (errno=28 ENOSPC) | usable=false` (Hyper-V masks PKU/OSPKE off)
- **Comparator:** `/usr/local/bin/runsc` — **`runsc version release-20261123.2; spec: 1.2.1`** (`--rootless --network=none --platform=systrap do`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cc (Ubuntu 13.3.0-6ubuntu2~24.04.1)`, `bench` profile (`--release` optimized)
- **Measured commit:** `931ae5a` (branch `platform-x86-k3-patch-and-k4`, 5 quiet back-to-back runs in one shell loop)

> **Scope & Caveats (Read Alongside the Table):**
> 1. **Not like-for-like.** The unpatched row runs the full `SeccompTrapPlatform::run` path; the patched and K4 rows dispatch six handlers that return constants, and there is no control run of the prototype with patching off. `runsc --platform=systrap` runs the full gVisor Sentry, unpatched (the guest's hot site shape is one gVisor does not patch). The ratios below are an upper bound on what patching buys, not a measured gain.
> 2. **Spinning hides cost.** Both sides of the patched prototype spin without limit, so each vCPU occupies two cores. In review runs under heavy host load (load average 31 on 32 threads) the patched row measured 213, 636 and 1,036 ns. Thread placement across CCDs was not recorded, so the 48.6-89.5 ns spread is not attributed to anything.
> 3. **Hardware `WRPKRU` not measurable on this host** (Hyper-V masks PKU); the cell stays empty until a bare-metal `OSPKE=1` run.
> 4. **Stale guest.** `scoreboard_guest.c` changed on `main` after `931ae5a` (now 9,760 B); these figures are at the old guest.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4
```

## Five-Run Summary (`931ae5a`, `--release`, Quiet Unpinned 32-Thread Host)

| Runtime / Mechanism | `getpid` ns/call median (min–max) | Trust Boundary | Notes |
|---|---:|---|---|
| **native Linux** | **78.8** (78.2–79.8) | host kernel | host kernel directly |
| **`runsc --platform=systrap`** | **2,246.7** (2,140.3–2,285.6) | separate stub process | `runsc version release-20261123.2; spec: 1.2.1` |
| **`rvisor K3 unpatched`** (`SeccompTrapPlatform`) | **1,513.8** (1,456.0–1,539.7) | separate stub process | `SECCOMP_RET_TRAP` (`SIGSYS` + `rt_sigreturn` + shm spin) |
| **`rvisor K3 + syscall-site patching`** (`usertrap`) | **78.6** (48.6–89.5) | prototype stub (forked, weaker than production) | `patched_sites=2`, `sigsys_traps=12`, `patched_calls=20,492`, `MAP_PRIVATE` CoW backing unmutated (`verified=true`), 100k wall `5.00–10.53 ms` / guest `4.80–10.33 ms` |
| **`rvisor K4` (in-process + hardware `WRPKRU`)** | *(empty — unavailable)* | **SINGLE process (guest+warden shared)** | `CPUID(7,0).ECX PKU=0 OSPKE=0`, `SYS_pkey_alloc(0,0)=-1` (`ENOSPC`, errno 28); Hyper-V masks PKU |
| **`rvisor K4` lower bound (in-process, NO `WRPKRU`)** | **3.6** (3.6–3.6) | **SINGLE process (NO memory isolation)** | 16-XMM save/restore + direct call WITHOUT `WRPKRU` (`patched_sites=12`, `calls=20,504`, `used_wrpkru=false`), 500k wall `1.90–2.04 ms` / guest `1.79–1.85 ms` |

> **Plain Security Trade-Off of K4 (`B:F7.1`, `B:F7.3`):**
> - `WRPKRU` (`0f 01 ef`) is an **unprivileged Ring-3 instruction**: any guest JIT compiler (V8, PyPy, JVM, Wasm/Cranelift), native C/Python extension, or ROP gadget can execute `wrpkru` with `EAX = 0` and immediately gain full read/write access to warden memory.
> - Guest and warden share **one OS process and one virtual address space**: a single compromised guest thread compromises the entire sandbox kernel (`rvisor-kernel-table`, open host fds, control credentials), and M8 live warden upgrades must replace code inside every running guest process.
> - **K4 is NOT suitable for multi-tenant hosts without an outer VM boundary.**

## Representative Raw Output (Run 1 of 5, `931ae5a`, `--release`)

```text
=== Without-KVM Syscall Comparison: K3 Patching vs K4 (MPK/PKU) vs runsc ===
guest: freestanding scoreboard_guest.c (9728 B) | workload: SYS_getpid (20000 iters, 500 warmup)
runsc: runsc version release-20261123.2; spec: 1.2.1
PKU/MPK hardware probe: CPUID(7,0).ECX PKU=0 OSPKE=0 | SYS_pkey_alloc(0,0)=-1 (errno=28) | usable=false

| Runtime / Mechanism | `getpid` latency | Trust Boundary | Notes |
|---|---:|---|---|
| native Linux | 79.8 ns (0.080 us) | host kernel | host kernel directly |
| runsc --platform=systrap | 2246.7 ns (2.247 us) | separate stub process | runsc version release-20261123.2; spec: 1.2.1 |
| rvisor K3 unpatched (`SeccompTrapPlatform`) | 1456.0 ns (1.456 us) | separate stub process | SECCOMP_RET_TRAP (SIGSYS + rt_sigreturn + shm spin) |
| rvisor K3 + syscall-site patching (`usertrap`) | 78.6 ns (0.079 us) | **separate stub process (preserved)** | isolated seccomp stub; patched_sites=2, sigsys_traps=12, patched_calls=20492, MAP_PRIVATE CoW verified=true, 100k-wall=10.53ms/guest=10.33ms |
| rvisor K4 (in-process + hardware WRPKRU) | *(empty — unavailable)* | **SINGLE process (guest+warden shared)** | CPUID PKU=0 OSPKE=0, SYS_pkey_alloc=-1 (errno=28 ENOSPC); hypervisor masks PKU |
| rvisor K4 lower bound (in-process, NO WRPKRU) | 3.6 ns (0.004 us) | **SINGLE process (NO memory isolation)** | lower bound WITHOUT WRPKRU (hardware PKU unavailable); patched_sites=12, calls=20504, used_wrpkru=false, 500k-wall=1.95ms/guest=1.84ms |

K4 Security Trade-Off (B:F7.1, B:F7.3):
  - WRPKRU (0f 01 ef) is an unprivileged Ring-3 instruction; any guest JIT, native extension,
    or ROP gadget can execute WRPKRU(0) and gain full R/W access to warden memory.
  - Guest and warden share one OS process/address space: one compromised thread compromises
    the whole sandbox kernel, and M8 live upgrades must replace warden code inside every guest.
  - Not suitable for multi-tenant hosts without an outer VM boundary.
```

## Decisions & Engineering Takeaways Driven by These Measurements

1. **Interim: build production K3 syscall-site patching for non-KVM hosts.** Removing `SIGSYS` + `rt_sigreturn` takes the platform floor from microseconds to tens or hundreds of nanoseconds on this host, but the prototype is not a like-for-like comparison (caveat 1), so the size of the win in the warden is unsettled. The production design (gVisor-style `mov $nr, %eax; syscall` -> `jmp *abs32` via `USERTRAP_TABLE`, staged `0x06` patching, stub-private text copies, bounded spin) is in `docs/designs/k3-patching-and-k4-mpk.md` section 3. Settled when it lands and `cargo xtask bench runtime` measures it against `runsc` in one run.
2. **Do not build K4 for multi-tenant hosts.** Its no-`WRPKRU`, no-isolation lower bound (3.6 ns) leaves little to gain over patched K3, and it gives up the process boundary (`WRPKRU` is unprivileged; one process holds guest and warden). Real `WRPKRU` cost is pending a bare-metal `OSPKE=1` host.

---

# x86-64 `SeccompTrapPlatform` multi-vCPU (`systrap_mt`): one stub thread per vCPU

Before: every space had one vCPU stub thread; `run` held the stub's `rpc_lock` while guest code ran, so vCPUs of one space took turns and `map`/`protect`/`unmap` waited until the running vCPU trapped. After: one stub thread per running vCPU (cloned by the MM thread), MM RPCs behind their own lock and completed by a reply byte only Thread 0 can write (`pwrite64` into a memfd the stub never maps), and `map` sending each backing fd to the stub once.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL2 (Hyper-V guest VM), `Linux 6.18.58.1-microsoft-standard-WSL2`, `FSGSBASE` on
- **Load:** shared with other agents' builds; 1-minute load average 14.8–18.5 during these runs (first line of each raw output)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release`)
- **Commits:** before = `c0b4717` (branch `platform-x86-systrap-mt-baseline`: `origin/main` `1479fa0` plus this exact `benches/systrap_mt.rs`); after = `b97a151` (branch `platform-x86-systrap-mt`). The two binaries cannot be shared, so each was built once and they ran as 5 interleaved pairs (before, after, before, after, ...), unpinned.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench systrap_mt          # at c0b4717, then at b97a151
```

## Five-Pair Summary (median, min–max across 5 runs)

| Row | Before (`c0b4717`) | After (`b97a151`) |
|---|---|---|
| single-vCPU `getpid` trap p50 (µs) | 1.53 (1.51–1.87) | 1.52 (1.47–1.89) |
| 4 KiB `map` p50, idle space (µs) | 4.83 (4.77–6.39) | 2.19 (2.13–2.69) |
| 4 KiB `protect` p50, idle space (µs) | 0.81 (0.80–1.10) | 1.33 (1.29–1.61) |
| 4 KiB `unmap` p50, idle space (µs) | 1.26 (1.25–1.58) | 1.86 (1.82–2.29) |
| 4 KiB `map` p50, another vCPU spinning (µs) | 12.31 (8.84–25.61) | 2.19 (2.09–2.60) |
| 4 KiB `protect` p50, another vCPU spinning (µs) | 1.19 (1.12–1.99) | 1.29 (1.25–1.59) |
| 4 KiB `unmap` p50, another vCPU spinning (µs) | 1.94 (1.77–2.77) | 1.87 (1.80–2.19) |
| 1 vCPU, one space (M traps/s) | 0.55 (0.45–0.62) | 0.54 (0.46–0.61) |
| 2 vCPUs, one space (M traps/s) | 0.28 (0.23–0.35) | 0.91 (0.70–0.99) |
| 4 vCPUs, one space (M traps/s) | 0.27 (0.25–0.30) | 0.82 (0.74–0.97) |
| 8 vCPUs, one space (M traps/s) | 0.27 (0.24–0.28) | 0.67 (0.65–0.74) |
| 1 vCPU, one space each (M traps/s) | 0.52 (0.44–0.63) | 0.53 (0.46–0.56) |
| 2 vCPUs, one space each (M traps/s) | 1.02 (0.68–1.10) | 0.98 (0.94–1.19) |
| 4 vCPUs, one space each (M traps/s) | 1.97 (1.59–2.04) | 2.00 (1.78–2.16) |
| 8 vCPUs, one space each (M traps/s) | 3.68 (2.36–3.79) | 3.52 (3.37–3.79) |

## Decisions Driven by These Measurements

1. **Adopt the per-vCPU-thread model.** `map` beside a spinning vCPU drops from waiting on the spinner (before: median 12.3 µs, 8.8–25.6 µs, and unbounded if the spinner never traps; this spinner traps every ~2M loop iterations) to the idle-space cost (2.2 µs). 2 / 4 / 8 vCPUs in one space run 3.3× / 3.0× / 2.5× more traps per second, with ranges far apart.
2. **Adopt the stub-side backing-fd cache.** Idle `map` drops 4.83 → 2.19 µs (ranges far apart): the old cost was `sendmsg` + `recvmsg` + `close` per map.
3. **Accept +0.5 µs on idle `protect` / `unmap` (0.81 → 1.33 µs, 1.26 → 1.86 µs) for a completion guest code cannot forge.** That cost is Thread 0's `pwrite64` of the reply byte. A first fix that replied over the stub socket instead cost about +2 µs per MM op (Thread 0's `write` plus the warden's `recvfrom`, measured in a 5-pair set at `f10c969` whose raw output is not reproduced here). The pre-review design (`2627570`: protect 0.82 µs) read its completion from guest-writable memory and was unsound (PR #323 review), so it is not a valid comparison point.
4. **Single-vCPU trap latency: unchanged within this host's spread** (1.53 vs 1.52 µs median; both versions land on ~1.5 µs or ~1.85 µs per run).
5. **One space does not scale like N spaces (not settled).** N spaces scale to 3.5–3.7 M traps/s at 8 vCPUs in both versions; the after column is not slower there (ranges overlap; an earlier, busier set showed after 1.90 against before 3.41 at the median, which this quieter set does not reproduce). Within one space, after peaks at 2 vCPUs. Lock-free warden leases did not change that, so the limit is most likely kernel state shared by one process's threads (`sighand->siglock` on every SIGSYS delivery and `rt_sigreturn`). Not profiled here; syscall-site patching (no signal per syscall) is the expected fix.

<details><summary>Raw output, all 10 runs</summary>

```text
# pair 1, before (c0b4717)
load: 16.15 19.19 19.72
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.87 us | p99=    3.22 us | mean=    1.98 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    6.39 us p99=   17.24 | protect p50=    1.10 us p99=    2.44 | unmap p50=    1.58 us p99=    3.47 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    9.88 us p99=203927.83 | protect p50=    1.12 us p99=144934.09 | unmap p50=    1.78 us p99=364710.09 | n=200
                                             | spinner traps during window = 7643
1-vCPU getpid throughput (one space)         | aggregate=   0.551 Mtraps/s | per-vCPU=   0.551 Mtraps/s | traps=275276
2-vCPU getpid throughput (one space)         | aggregate=   0.330 Mtraps/s | per-vCPU=   0.165 Mtraps/s | traps=164814
4-vCPU getpid throughput (one space)         | aggregate=   0.294 Mtraps/s | per-vCPU=   0.074 Mtraps/s | traps=147223
8-vCPU getpid throughput (one space)         | aggregate=   0.273 Mtraps/s | per-vCPU=   0.034 Mtraps/s | traps=136711
1-vCPU getpid throughput (one space each)    | aggregate=   0.516 Mtraps/s | per-vCPU=   0.516 Mtraps/s | traps=258249
2-vCPU getpid throughput (one space each)    | aggregate=   1.087 Mtraps/s | per-vCPU=   0.544 Mtraps/s | traps=543745
4-vCPU getpid throughput (one space each)    | aggregate=   2.028 Mtraps/s | per-vCPU=   0.507 Mtraps/s | traps=1014033
8-vCPU getpid throughput (one space each)    | aggregate=   3.792 Mtraps/s | per-vCPU=   0.474 Mtraps/s | traps=1895981

# pair 1, after (b97a151)
load: 15.13 18.88 19.61
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.47 us | p99=    7.75 us | mean=    1.60 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.13 us p99=    8.29 | protect p50=    1.29 us p99=    3.16 | unmap p50=    1.82 us p99=   11.34 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.09 us p99=    8.60 | protect p50=    1.25 us p99=    7.25 | unmap p50=    1.80 us p99=    7.32 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.592 Mtraps/s | per-vCPU=   0.592 Mtraps/s | traps=295953
2-vCPU getpid throughput (one space)         | aggregate=   0.909 Mtraps/s | per-vCPU=   0.454 Mtraps/s | traps=454432
4-vCPU getpid throughput (one space)         | aggregate=   0.969 Mtraps/s | per-vCPU=   0.242 Mtraps/s | traps=484496
8-vCPU getpid throughput (one space)         | aggregate=   0.740 Mtraps/s | per-vCPU=   0.093 Mtraps/s | traps=370022
1-vCPU getpid throughput (one space each)    | aggregate=   0.527 Mtraps/s | per-vCPU=   0.527 Mtraps/s | traps=263394
2-vCPU getpid throughput (one space each)    | aggregate=   1.188 Mtraps/s | per-vCPU=   0.594 Mtraps/s | traps=594145
4-vCPU getpid throughput (one space each)    | aggregate=   2.079 Mtraps/s | per-vCPU=   0.520 Mtraps/s | traps=1039332
8-vCPU getpid throughput (one space each)    | aggregate=   3.787 Mtraps/s | per-vCPU=   0.473 Mtraps/s | traps=1893338

# pair 2, before (c0b4717)
load: 15.36 18.86 19.60
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.51 us | p99=    5.66 us | mean=    1.65 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    4.77 us p99=   20.60 | protect p50=    0.80 us p99=    1.92 | unmap p50=    1.25 us p99=    2.98 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    8.84 us p99=14187.86 | protect p50=    1.17 us p99=210558.55 | unmap p50=    1.77 us p99=68561.44 | n=200
                                             | spinner traps during window = 4807
1-vCPU getpid throughput (one space)         | aggregate=   0.619 Mtraps/s | per-vCPU=   0.619 Mtraps/s | traps=309622
2-vCPU getpid throughput (one space)         | aggregate=   0.348 Mtraps/s | per-vCPU=   0.174 Mtraps/s | traps=174159
4-vCPU getpid throughput (one space)         | aggregate=   0.296 Mtraps/s | per-vCPU=   0.074 Mtraps/s | traps=147934
8-vCPU getpid throughput (one space)         | aggregate=   0.279 Mtraps/s | per-vCPU=   0.035 Mtraps/s | traps=139615
1-vCPU getpid throughput (one space each)    | aggregate=   0.626 Mtraps/s | per-vCPU=   0.626 Mtraps/s | traps=313218
2-vCPU getpid throughput (one space each)    | aggregate=   1.099 Mtraps/s | per-vCPU=   0.549 Mtraps/s | traps=549332
4-vCPU getpid throughput (one space each)    | aggregate=   2.044 Mtraps/s | per-vCPU=   0.511 Mtraps/s | traps=1021948
8-vCPU getpid throughput (one space each)    | aggregate=   3.683 Mtraps/s | per-vCPU=   0.460 Mtraps/s | traps=1841486

# pair 2, after (b97a151)
load: 14.77 18.68 19.54
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.82 us | p99=    3.62 us | mean=    1.96 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.67 us p99=    8.14 | protect p50=    1.61 us p99=    2.81 | unmap p50=    2.25 us p99=    4.54 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.33 us p99=    7.12 | protect p50=    1.33 us p99=    7.84 | unmap p50=    1.99 us p99=    8.91 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.607 Mtraps/s | per-vCPU=   0.607 Mtraps/s | traps=303414
2-vCPU getpid throughput (one space)         | aggregate=   0.987 Mtraps/s | per-vCPU=   0.493 Mtraps/s | traps=493264
4-vCPU getpid throughput (one space)         | aggregate=   0.819 Mtraps/s | per-vCPU=   0.205 Mtraps/s | traps=409737
8-vCPU getpid throughput (one space)         | aggregate=   0.667 Mtraps/s | per-vCPU=   0.083 Mtraps/s | traps=334282
1-vCPU getpid throughput (one space each)    | aggregate=   0.472 Mtraps/s | per-vCPU=   0.472 Mtraps/s | traps=235966
2-vCPU getpid throughput (one space each)    | aggregate=   1.080 Mtraps/s | per-vCPU=   0.540 Mtraps/s | traps=539904
4-vCPU getpid throughput (one space each)    | aggregate=   1.814 Mtraps/s | per-vCPU=   0.454 Mtraps/s | traps=907049
8-vCPU getpid throughput (one space each)    | aggregate=   3.465 Mtraps/s | per-vCPU=   0.433 Mtraps/s | traps=1732606

# pair 3, before (c0b4717)
load: 16.07 18.88 19.60
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.56 us | p99=    4.84 us | mean=    1.82 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    5.72 us p99=   10.77 | protect p50=    1.09 us p99=    1.41 | unmap p50=    1.56 us p99=    2.10 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=   25.61 us p99=111479.96 | protect p50=    1.36 us p99=114190.33 | unmap p50=    2.17 us p99=96600.98 | n=200
                                             | spinner traps during window = 2986
1-vCPU getpid throughput (one space)         | aggregate=   0.452 Mtraps/s | per-vCPU=   0.452 Mtraps/s | traps=226180
2-vCPU getpid throughput (one space)         | aggregate=   0.233 Mtraps/s | per-vCPU=   0.116 Mtraps/s | traps=116261
4-vCPU getpid throughput (one space)         | aggregate=   0.259 Mtraps/s | per-vCPU=   0.065 Mtraps/s | traps=129502
8-vCPU getpid throughput (one space)         | aggregate=   0.266 Mtraps/s | per-vCPU=   0.033 Mtraps/s | traps=133092
1-vCPU getpid throughput (one space each)    | aggregate=   0.478 Mtraps/s | per-vCPU=   0.478 Mtraps/s | traps=238961
2-vCPU getpid throughput (one space each)    | aggregate=   0.681 Mtraps/s | per-vCPU=   0.340 Mtraps/s | traps=340401
4-vCPU getpid throughput (one space each)    | aggregate=   1.588 Mtraps/s | per-vCPU=   0.397 Mtraps/s | traps=794065
8-vCPU getpid throughput (one space each)    | aggregate=   3.714 Mtraps/s | per-vCPU=   0.464 Mtraps/s | traps=1857248

# pair 3, after (b97a151)
load: 18.15 19.27 19.72
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.52 us | p99=    7.82 us | mean=    1.66 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.15 us p99=    8.42 | protect p50=    1.30 us p99=    7.92 | unmap p50=    1.84 us p99=    7.31 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.15 us p99=    7.75 | protect p50=    1.29 us p99=    7.63 | unmap p50=    1.84 us p99=    8.60 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.526 Mtraps/s | per-vCPU=   0.526 Mtraps/s | traps=263111
2-vCPU getpid throughput (one space)         | aggregate=   0.855 Mtraps/s | per-vCPU=   0.428 Mtraps/s | traps=427740
4-vCPU getpid throughput (one space)         | aggregate=   0.772 Mtraps/s | per-vCPU=   0.193 Mtraps/s | traps=386104
8-vCPU getpid throughput (one space)         | aggregate=   0.649 Mtraps/s | per-vCPU=   0.081 Mtraps/s | traps=324729
1-vCPU getpid throughput (one space each)    | aggregate=   0.459 Mtraps/s | per-vCPU=   0.459 Mtraps/s | traps=229736
2-vCPU getpid throughput (one space each)    | aggregate=   0.972 Mtraps/s | per-vCPU=   0.486 Mtraps/s | traps=486185
4-vCPU getpid throughput (one space each)    | aggregate=   2.160 Mtraps/s | per-vCPU=   0.540 Mtraps/s | traps=1080052
8-vCPU getpid throughput (one space each)    | aggregate=   3.369 Mtraps/s | per-vCPU=   0.421 Mtraps/s | traps=1684326

# pair 4, before (c0b4717)
load: 18.54 19.33 19.74
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.53 us | p99=    7.77 us | mean=    1.66 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    4.81 us p99=   17.26 | protect p50=    0.80 us p99=    1.77 | unmap p50=    1.25 us p99=    1.96 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=   25.40 us p99=172118.67 | protect p50=    1.99 us p99=336715.68 | unmap p50=    2.77 us p99=171385.21 | n=200
                                             | spinner traps during window = 12308
1-vCPU getpid throughput (one space)         | aggregate=   0.470 Mtraps/s | per-vCPU=   0.470 Mtraps/s | traps=235246
2-vCPU getpid throughput (one space)         | aggregate=   0.276 Mtraps/s | per-vCPU=   0.138 Mtraps/s | traps=138071
4-vCPU getpid throughput (one space)         | aggregate=   0.271 Mtraps/s | per-vCPU=   0.068 Mtraps/s | traps=135673
8-vCPU getpid throughput (one space)         | aggregate=   0.245 Mtraps/s | per-vCPU=   0.031 Mtraps/s | traps=122785
1-vCPU getpid throughput (one space each)    | aggregate=   0.439 Mtraps/s | per-vCPU=   0.439 Mtraps/s | traps=219497
2-vCPU getpid throughput (one space each)    | aggregate=   0.681 Mtraps/s | per-vCPU=   0.340 Mtraps/s | traps=340538
4-vCPU getpid throughput (one space each)    | aggregate=   1.640 Mtraps/s | per-vCPU=   0.410 Mtraps/s | traps=820042
8-vCPU getpid throughput (one space each)    | aggregate=   2.363 Mtraps/s | per-vCPU=   0.295 Mtraps/s | traps=1181967

# pair 4, after (b97a151)
load: 17.77 19.16 19.68
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.89 us | p99=    3.51 us | mean=    2.15 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.69 us p99=    7.54 | protect p50=    1.58 us p99=    3.43 | unmap p50=    2.29 us p99=    6.18 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.60 us p99=    6.63 | protect p50=    1.59 us p99=    2.11 | unmap p50=    2.19 us p99=    2.92 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.456 Mtraps/s | per-vCPU=   0.456 Mtraps/s | traps=228139
2-vCPU getpid throughput (one space)         | aggregate=   0.703 Mtraps/s | per-vCPU=   0.351 Mtraps/s | traps=351390
4-vCPU getpid throughput (one space)         | aggregate=   0.744 Mtraps/s | per-vCPU=   0.186 Mtraps/s | traps=372158
8-vCPU getpid throughput (one space)         | aggregate=   0.659 Mtraps/s | per-vCPU=   0.082 Mtraps/s | traps=329693
1-vCPU getpid throughput (one space each)    | aggregate=   0.533 Mtraps/s | per-vCPU=   0.533 Mtraps/s | traps=266587
2-vCPU getpid throughput (one space each)    | aggregate=   0.939 Mtraps/s | per-vCPU=   0.469 Mtraps/s | traps=469326
4-vCPU getpid throughput (one space each)    | aggregate=   2.001 Mtraps/s | per-vCPU=   0.500 Mtraps/s | traps=1000419
8-vCPU getpid throughput (one space each)    | aggregate=   3.643 Mtraps/s | per-vCPU=   0.455 Mtraps/s | traps=1821464

# pair 5, before (c0b4717)
load: 17.87 19.16 19.68
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.53 us | p99=    7.61 us | mean=    1.65 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    4.83 us p99=   11.57 | protect p50=    0.81 us p99=    1.85 | unmap p50=    1.26 us p99=    3.38 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=   12.31 us p99=128143.95 | protect p50=    1.19 us p99=159475.31 | unmap p50=    1.94 us p99=238018.67 | n=200
                                             | spinner traps during window = 8735
1-vCPU getpid throughput (one space)         | aggregate=   0.578 Mtraps/s | per-vCPU=   0.578 Mtraps/s | traps=288984
2-vCPU getpid throughput (one space)         | aggregate=   0.273 Mtraps/s | per-vCPU=   0.136 Mtraps/s | traps=136482
4-vCPU getpid throughput (one space)         | aggregate=   0.250 Mtraps/s | per-vCPU=   0.062 Mtraps/s | traps=124959
8-vCPU getpid throughput (one space)         | aggregate=   0.239 Mtraps/s | per-vCPU=   0.030 Mtraps/s | traps=119290
1-vCPU getpid throughput (one space each)    | aggregate=   0.529 Mtraps/s | per-vCPU=   0.529 Mtraps/s | traps=264332
2-vCPU getpid throughput (one space each)    | aggregate=   1.021 Mtraps/s | per-vCPU=   0.511 Mtraps/s | traps=510703
4-vCPU getpid throughput (one space each)    | aggregate=   1.973 Mtraps/s | per-vCPU=   0.493 Mtraps/s | traps=986595
8-vCPU getpid throughput (one space each)    | aggregate=   3.522 Mtraps/s | per-vCPU=   0.440 Mtraps/s | traps=1760830

# pair 5, after (b97a151)
load: 16.55 18.82 19.56
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.51 us | p99=    8.04 us | mean=    1.70 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.19 us p99=    8.37 | protect p50=    1.33 us p99=    3.88 | unmap p50=    1.86 us p99=    7.79 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.19 us p99=    8.87 | protect p50=    1.29 us p99=    7.15 | unmap p50=    1.87 us p99=   21.54 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.540 Mtraps/s | per-vCPU=   0.540 Mtraps/s | traps=269921
2-vCPU getpid throughput (one space)         | aggregate=   0.906 Mtraps/s | per-vCPU=   0.453 Mtraps/s | traps=453086
4-vCPU getpid throughput (one space)         | aggregate=   0.829 Mtraps/s | per-vCPU=   0.207 Mtraps/s | traps=414445
8-vCPU getpid throughput (one space)         | aggregate=   0.679 Mtraps/s | per-vCPU=   0.085 Mtraps/s | traps=339357
1-vCPU getpid throughput (one space each)    | aggregate=   0.560 Mtraps/s | per-vCPU=   0.560 Mtraps/s | traps=279902
2-vCPU getpid throughput (one space each)    | aggregate=   0.978 Mtraps/s | per-vCPU=   0.489 Mtraps/s | traps=489218
4-vCPU getpid throughput (one space each)    | aggregate=   1.781 Mtraps/s | per-vCPU=   0.445 Mtraps/s | traps=890688
8-vCPU getpid throughput (one space each)    | aggregate=   3.522 Mtraps/s | per-vCPU=   0.440 Mtraps/s | traps=1760949

```

</details>

# Warden Runtime Scoreboard on x86-64 After Multi-vCPU `SeccompTrapPlatform` (`c708cbd`)

Context for platform decisions; the harness is devex's (`crates/rvisor-bench`, records in its `BENCHMARKS.md`). Measured after PR #323 (multi-vCPU stub, cheaper `map`) and kernel PR #280 (anonymous fault cost) merged. No syscall-site patching yet.

- **Command** (3 back-to-back invocations at `c708cbd`, `--release`):
  `cargo build --release --bin rvisor-warden && cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 --rvisor-platforms systrap,kvm,ptrace`
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T), Ubuntu 24.04 under WSL2, Linux 6.18.58, nested AMD-V `/dev/kvm` (KVM column is not bare-metal), `rustc 1.100.0`, `runsc release-20261123.2` (`--platform=systrap`). Shared host, load average 9-16 at start.

| Metric (min-max over 3 runs) | native | runsc systrap | rvisor systrap | rvisor kvm (nested) | rvisor ptrace |
|---|---|---|---|---|---|
| `getpid` ns/call | 86-91 | 2,494-3,301 | 1,761-2,149 | 8,870-10,652 | 15,030-20,803 |
| 4 KiB anon fault us | 1.27-1.35 | 2.30-2.88 | 2.57-2.95 | 11.46-17.66 | 2.72-4.59 |

Decision: on systrap, `getpid` is ahead of `runsc` in every run; the fault row is at parity (ranges overlap), down from 14.86 us at `1479fa0`. Next lever for `getpid` is syscall-site patching (PR #350). KVM faults are dominated by nested VM exits here and decide nothing until a bare-metal run (issue 261).

Raw output:

```text
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.26 ms (min=0.23, max=0.32) | 43.90 ms (min=41.14, max=50.98) | 4.92 ms (min=4.55, max=5.64) | 45.05 ms (min=35.34, max=59.36) | 5.05 ms (min=4.72, max=5.95) |
| Syscall (`getpid`) | 86.18 ns/call | 2966.54 ns/call | 2006.41 ns/call | 10147.87 ns/call | 15030.22 ns/call |
| Page fault (4 KiB anon) | 1.27 us/4KiB (mmap+fault=1.27 us/4KiB) | 2.88 us/4KiB (mmap+fault=3.05 us/4KiB) | 2.57 us/4KiB (mmap+fault=2.58 us/4KiB) | 15.84 us/4KiB (mmap+fault=15.88 us/4KiB) | 2.72 us/4KiB (mmap+fault=2.76 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50291.00 KiB (procs=8, anon=14372 KiB, rss=68744 KiB, guest_rss=1928 KiB) | 4899.00 KiB (procs=2, anon=1764 KiB, rss=6688 KiB) | 4925.00 KiB (procs=1, anon=1784 KiB, rss=6712 KiB) | 4875.00 KiB (procs=2, anon=1736 KiB, rss=6664 KiB) |
| Snapshot | (no meaning for native host process) | 18.05 ms (min=17.92, max=43.94, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.52 ms (min=10.06, max=12.91, pages=1024, stw=0.32 ms, data=4116 KiB) | 14.02 ms (min=13.03, max=19.05, pages=1024, stw=0.13 ms, data=4116 KiB) | 19.79 ms (min=17.37, max=22.80, pages=1024, stw=0.83 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 40.21 ms (min=39.85, max=65.17, background=true, unshare -Urm) | 2.22 ms (min=2.08, max=2.43, lazy) | 2.87 ms (min=2.73, max=4.99, lazy) | 7.07 ms (min=6.61, max=8.77, lazy) |
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.26 ms (min=0.25, max=0.32) | 62.61 ms (min=42.93, max=248.92) | 5.00 ms (min=4.30, max=5.36) | 44.60 ms (min=43.31, max=67.72) | 4.58 ms (min=4.30, max=4.93) |
| Syscall (`getpid`) | 87.19 ns/call | 3301.12 ns/call | 2148.75 ns/call | 10651.59 ns/call | 20802.59 ns/call |
| Page fault (4 KiB anon) | 1.31 us/4KiB (mmap+fault=1.31 us/4KiB) | 2.75 us/4KiB (mmap+fault=2.93 us/4KiB) | 2.95 us/4KiB (mmap+fault=2.96 us/4KiB) | 17.66 us/4KiB (mmap+fault=17.69 us/4KiB) | 3.04 us/4KiB (mmap+fault=3.10 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50340.00 KiB (procs=8, anon=13972 KiB, rss=68600 KiB, guest_rss=1612 KiB) | 4955.00 KiB (procs=2, anon=1764 KiB, rss=6752 KiB) | 4873.00 KiB (procs=1, anon=1788 KiB, rss=6668 KiB) | 4888.00 KiB (procs=2, anon=1736 KiB, rss=6668 KiB) |
| Snapshot | (no meaning for native host process) | 15.33 ms (min=15.31, max=16.69, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.95 ms (min=10.63, max=11.70, pages=1024, stw=0.29 ms, data=4116 KiB) | 12.21 ms (min=10.88, max=14.31, pages=1024, stw=0.09 ms, data=4116 KiB) | 12.80 ms (min=11.34, max=15.86, pages=1024, stw=0.83 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 41.22 ms (min=41.20, max=43.25, background=true, unshare -Urm) | 2.04 ms (min=2.02, max=2.09, lazy) | 2.80 ms (min=2.71, max=2.90, lazy) | 1.74 ms (min=1.70, max=1.82, lazy) |
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.25 ms (min=0.23, max=0.31) | 44.28 ms (min=40.51, max=46.29) | 4.27 ms (min=3.97, max=4.35) | 44.35 ms (min=36.41, max=63.48) | 5.06 ms (min=4.50, max=5.25) |
| Syscall (`getpid`) | 91.30 ns/call | 2494.16 ns/call | 1761.44 ns/call | 8870.21 ns/call | 19466.68 ns/call |
| Page fault (4 KiB anon) | 1.35 us/4KiB (mmap+fault=1.36 us/4KiB) | 2.30 us/4KiB (mmap+fault=2.45 us/4KiB) | 2.72 us/4KiB (mmap+fault=2.73 us/4KiB) | 11.46 us/4KiB (mmap+fault=11.49 us/4KiB) | 4.59 us/4KiB (mmap+fault=4.71 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50675.00 KiB (procs=8, anon=14308 KiB, rss=68936 KiB, guest_rss=1876 KiB) | 4833.00 KiB (procs=2, anon=1764 KiB, rss=6624 KiB) | 4954.00 KiB (procs=1, anon=1784 KiB, rss=6740 KiB) | 4794.00 KiB (procs=2, anon=1740 KiB, rss=6584 KiB) |
| Snapshot | (no meaning for native host process) | 15.53 ms (min=13.73, max=18.42, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.24 ms (min=9.65, max=11.57, pages=1024, stw=0.24 ms, data=4116 KiB) | 12.56 ms (min=12.32, max=13.51, pages=1024, stw=0.10 ms, data=4116 KiB) | 14.79 ms (min=14.47, max=19.45, pages=1024, stw=1.08 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 37.60 ms (min=36.38, max=38.40, background=true, unshare -Urm) | 2.06 ms (min=1.95, max=2.11, lazy) | 2.80 ms (min=2.65, max=2.90, lazy) | 2.15 ms (min=2.04, max=2.38, lazy) |
```


# x86-64 `SeccompTrapPlatform` hand-off wait policy (`systrap_wait`): adaptive spin

Every guest trap and MM RPC is a hand-off between a stub thread and a warden thread, and each side waits for the other: before, with a fixed spin of `spin_ns` = 50 µs, then `FUTEX_WAIT`. When the two cannot run at once (one CPU, a CPU quota, an oversubscribed host), the spinner holds the CPU the other one needs, so a fixed spin costs the whole window per hand-off: about 2 × 50 µs per syscall on one CPU. It also has two stable states on a busy host with several CPUs. Either both sides spin on their own CPUs and a trap costs about 2 µs, or every spin times out and the woken side queues behind the spinner. Repeated runs land in either state (`spin 50us` p50 2.2 µs or 113 µs in the same cell below).

The adopted policy (`SeccompTrapConfig::adaptive`, now the default, same 50 µs window): each warden waiter keeps, in warden memory, a count `n` of its consecutive timed-out spins. It then sleeps without spinning for its next `2^n - 1` waits (`n` capped at 10) and spins again after a spin that succeeds. The warden tells the stub per request whether to spin on its next wait (`spin_hint` / `mm_spin_hint` in stub-RW memory): yes only while the warden itself is spinning and its last turnaround (wait end to next request) fitted in the window. The stub's spin is therefore also bounded by the stub-read-only `spin_tsc`. A guest that rewrites a hint changes only whether its own stub thread spins. A first version that kept a separate back-off in the stub (no hint) never got back to spinning on a busy host with several CPUs: once both sides slept, the futex wake-ups put them on one CPU, where every probe misses. That version was measured with uncommitted code and is not reproduced here.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, two CCDs), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL2 (Hyper-V guest VM), `Linux 6.18.58.1-microsoft-standard-WSL2`
- **Load:** shared with other agents' builds; 1-minute load average 79–134 during the runs (printed in the raw output). The host was never idle, which is why the benchmark makes its own contention and why the `split` cells stand in for an idle host.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release`)
- **Commit:** `52b94aa` (branch `platform-x86-spin`, on `origin/main` `c468eec`)
- **`runsc`:** `release-20261123.2`, `--rootless --network=none --platform=systrap do`

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench systrap_wait       # 3 back-to-back runs
cargo build --release --bin rvisor-warden -p rvisor-bench        # end-to-end check, then per CPU set:
taskset -c <0|0-1|0-31> target/release/rvisor-bench runtime --warden-bin <warden> --rvisor-platforms systrap --startup-iters 3
```

The bench pins itself to the first k allowed CPUs (k = 1, 2, 4, all) and, for each k, runs every policy in one process against one guest shape. The cells are: `idle` (one sandbox), `split` (warden thread pinned to the first CPU, stub process to the last, so each always has a CPU), `burn` (2 busy threads per CPU beside one sandbox) and `pack` (2 sandboxes per CPU at once). `mean` is per event (trap, fault + `map`, or MM RPC). `CPU/event` is warden thread plus stub process CPU time. The `runsc` column runs `benches/guests/scoreboard_guest.c`'s `syscall` loop under the same pinning and load, and reports the mean only. Its `pack` rows start N `runsc do` processes at once, whose loops overlap only partly (start-up is about 100 ms each), so `runsc` `pack` rows understate its contention.

## Three-run summary (`52b94aa`; mean µs per event: median (min–max) of 3 runs; CPU µs per event: median)

| CPUs | load | workload | `spin 50us` mean | `spin 5us` mean | `futex` mean | `adapt 50us` mean | `adapt 20us` mean | `adapt 10us` mean | `runsc` mean | CPU/event `spin 50us` / `futex` / `adapt 50us` |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | idle | tight | 111.5 (111.5–112.1) | 19.6 (19.2–21.0) | 10.3 (9.7–10.5) | 10.9 (9.9–13.5) | 9.7 (9.5–11.7) | 10.2 (9.5–10.5) | 12.8 (10.7–13.4) | 110.2 / 10.1 / 10.4 |
| 1 | idle | compute | 348.9 (325.4–425.7) | 367.0 (272.3–369.4) | 360.0 (245.2–1055.3) | 317.4 (248.9–433.9) | 367.8 (269.2–369.7) | 321.0 (241.3–374.1) |  | 345.3 / 306.4 / 301.8 |
| 1 | idle | burst | 141.7 (128.9–175.9) | 69.9 (58.1–82.8) | 66.6 (50.0–73.3) | 58.2 (45.6–76.0) | 64.2 (46.1–69.1) | 68.9 (44.6–71.5) |  | 140.1 / 54.2 / 53.1 |
| 1 | idle | wblock | 178.8 (115.5–185.3) | 44.2 (29.4–97.8) | 21.1 (14.5–30.4) | 16.4 (11.7–41.2) | 23.9 (12.7–26.3) | 19.4 (18.4–28.4) |  | 106.9 / 12.2 / 10.9 |
| 1 | idle | fault | 276.3 (250.8–341.9) | 55.2 (52.9–98.2) | 33.5 (31.9–61.0) | 32.5 (32.2–70.0) | 34.8 (30.0–59.8) | 31.7 (30.6–56.6) |  | 244.3 / 30.3 / 30.0 |
| 1 | idle | mm | 119.0 (115.0–124.1) | 22.7 (22.5–44.5) | 12.8 (11.8–20.9) | 11.8 (9.5–30.5) | 14.5 (13.3–21.6) | 12.3 (11.6–16.9) |  | 112.8 / 11.8 / 11.6 |
| 1 | burn | tight | 307.9 (307.2–317.8) | 74.6 (67.0–75.9) | 42.6 (41.7–47.1) | 46.5 (40.8–47.0) | 41.8 (41.3–47.5) | 44.2 (42.4–47.6) | 65.3 (56.7–70.4) | 118.1 / 15.2 / 16.2 |
| 1 | pack | tight | 239.4 (239.2–243.8) | 47.5 (43.4–50.0) | 24.9 (22.0–26.2) | 26.6 (20.9–29.0) | 26.9 (20.6–36.5) | 25.5 (21.8–26.1) | 28.6 (26.5–30.6) | 119.4 / 12.2 / 12.8 |
| 2 | idle | tight | 37.6 (2.4–41.8) | 19.9 (19.6–31.4) | 11.9 (10.9–48.2) | 10.6 (3.4–12.8) | 10.2 (9.6–10.8) | 11.0 (10.2–11.2) | 14.9 (6.1–15.2) | 35.1 / 10.3 / 10.2 |
| 2 | idle | compute | 366.1 (356.8–789.2) | 340.5 (317.4–361.4) | 341.6 (320.8–395.0) | 300.8 (292.6–411.2) | 325.6 (300.1–353.7) | 336.4 (300.0–436.6) |  | 350.1 / 296.3 / 288.9 |
| 2 | idle | burst | 82.3 (50.2–174.6) | 62.7 (62.3–81.1) | 75.9 (54.9–96.2) | 58.6 (42.4–72.1) | 60.2 (51.6–111.4) | 56.9 (54.0–84.1) |  | 80.7 / 54.5 / 54.6 |
| 2 | idle | wblock | 110.3 (55.0–122.4) | 21.9 (20.5–46.9) | 11.8 (11.0–16.0) | 15.7 (10.3–27.6) | 20.4 (12.4–36.5) | 16.1 (12.3–47.8) |  | 100.9 / 11.2 / 11.5 |
| 2 | idle | fault | 250.5 (128.1–274.6) | 70.2 (54.3–132.6) | 33.4 (32.7–106.8) | 33.6 (33.5–41.6) | 37.8 (34.1–156.1) | 39.2 (35.7–56.4) |  | 241.0 / 34.3 / 33.0 |
| 2 | idle | mm | 37.5 (4.8–87.4) | 23.6 (19.9–26.6) | 13.6 (13.2–69.5) | 13.0 (2.3–15.1) | 12.3 (4.7–14.3) | 18.7 (13.6–72.9) |  | 37.8 / 12.7 / 11.6 |
| 2 | split | tight | 6.3 (1.9–7.8) | 7.5 (3.7–10.2) | 69.8 (20.6–101.8) | 3.5 (2.4–10.4) | 5.5 (3.3–17.2) | 8.2 (4.5–123.3) |  | 5.8 / 32.1 / 5.6 |
| 2 | split | burst | 49.7 (47.5–55.9) | 63.8 (48.0–104.1) | 121.0 (76.3–229.4) | 57.9 (39.8–67.2) | 58.4 (43.2–58.6) | 108.0 (83.3–148.9) |  | 52.0 / 90.0 / 50.2 |
| 2 | split | mm | 3.6 (2.6–6.0) | 20.5 (13.4–22.5) | 81.2 (46.9–236.1) | 3.5 (2.7–5.9) | 38.5 (4.8–122.9) | 70.1 (5.8–112.7) |  | 6.6 / 70.0 / 6.8 |
| 2 | burn | tight | 346.5 (333.5–399.7) | 84.4 (66.4–89.2) | 50.3 (34.0–59.7) | 59.2 (51.7–59.6) | 49.7 (19.7–55.7) | 38.2 (33.9–53.3) | 58.3 (35.2–60.3) | 113.2 / 15.6 / 15.6 |
| 2 | pack | tight | 104.1 (68.9–117.5) | 48.1 (37.1–56.0) | 24.1 (24.0–25.3) | 24.6 (23.6–32.2) | 24.9 (24.2–29.9) | 25.3 (24.3–32.2) | 37.4 (31.6–46.8) | 51.1 / 11.8 / 12.2 |
| 4 | idle | tight | 14.0 (4.4–128.2) | 18.8 (16.1–20.7) | 15.2 (10.1–67.4) | 10.5 (2.2–13.2) | 11.6 (2.2–16.0) | 16.0 (11.0–77.4) | 13.7 (3.1–33.7) | 15.4 / 10.3 / 10.2 |
| 4 | idle | compute | 352.1 (258.8–453.6) | 341.8 (288.7–386.6) | 350.8 (317.9–392.2) | 349.4 (307.1–353.9) | 365.0 (307.5–371.1) | 302.1 (301.3–416.8) |  | 343.1 / 297.5 / 294.9 |
| 4 | idle | burst | 143.7 (45.6–145.8) | 76.7 (64.7–94.2) | 68.1 (65.8–108.9) | 66.2 (57.9–91.2) | 78.5 (57.9–85.3) | 67.2 (66.9–170.6) |  | 131.6 / 56.3 / 56.0 |
| 4 | idle | wblock | 164.3 (14.6–170.6) | 28.6 (26.0–28.8) | 19.0 (18.6–23.3) | 13.4 (12.7–21.9) | 14.4 (14.2–57.2) | 19.8 (14.5–55.4) |  | 106.6 / 12.3 / 11.7 |
| 4 | idle | fault | 308.1 (137.4–441.5) | 122.5 (72.1–190.6) | 71.0 (63.4–74.6) | 44.8 (30.7–46.4) | 52.2 (30.4–82.9) | 45.8 (43.4–81.4) |  | 244.5 / 35.5 / 31.2 |
| 4 | idle | mm | 24.6 (3.6–58.4) | 25.7 (23.1–38.2) | 23.6 (12.6–48.8) | 12.4 (2.9–17.9) | 14.9 (13.0–44.6) | 13.7 (13.0–50.5) |  | 24.2 / 12.8 / 11.8 |
| 4 | split | tight | 3.2 (2.5–6.8) | 9.9 (6.0–14.7) | 94.1 (84.7–112.4) | 6.6 (2.1–8.8) | 8.7 (3.4–11.2) | 25.9 (8.0–69.6) |  | 5.0 / 34.0 / 5.4 |
| 4 | split | burst | 73.6 (41.1–95.2) | 74.4 (65.4–179.1) | 151.2 (100.9–412.4) | 101.6 (35.5–166.1) | 72.6 (65.5–149.8) | 112.9 (76.3–156.3) |  | 50.5 / 87.2 / 51.0 |
| 4 | split | mm | 10.1 (3.7–10.8) | 12.2 (10.0–17.8) | 71.1 (66.7–80.1) | 6.8 (3.2–11.2) | 12.2 (9.9–27.8) | 21.5 (14.9–24.6) |  | 6.9 / 37.2 / 6.8 |
| 4 | burn | tight | 568.4 (445.8–999.6) | 47.5 (25.1–183.4) | 16.7 (11.8–55.1) | 39.8 (11.4–61.6) | 72.3 (41.1–95.8) | 28.5 (13.6–29.4) | 39.5 (24.7–67.7) | 124.8 / 11.2 / 13.9 |
| 4 | pack | tight | 244.8 (51.6–445.0) | 60.4 (40.0–97.1) | 58.3 (27.1–66.0) | 50.4 (38.4–74.0) | 36.3 (23.4–37.6) | 37.7 (25.2–75.8) | 43.7 (29.8–79.2) | 57.6 / 12.1 / 12.7 |
| 32 | idle | tight | 73.9 (6.2–174.6) | 23.9 (20.6–24.7) | 26.6 (24.0–32.2) | 47.6 (2.8–48.0) | 13.7 (13.3–16.8) | 17.9 (15.6–27.1) | 17.5 (16.9–70.7) | 29.6 / 10.8 / 11.4 |
| 32 | idle | compute | 389.7 (379.1–439.7) | 381.6 (368.4–824.6) | 693.4 (329.0–1093.2) | 529.7 (350.9–696.9) | 365.3 (336.4–520.9) | 363.0 (296.1–505.7) |  | 345.6 / 303.0 / 295.1 |
| 32 | idle | burst | 140.8 (37.7–177.3) | 86.7 (83.8–98.6) | 120.0 (69.6–142.4) | 97.4 (44.7–202.4) | 120.0 (85.3–134.2) | 70.1 (63.8–73.6) |  | 124.1 / 58.1 / 54.2 |
| 32 | idle | wblock | 138.8 (5.3–407.6) | 29.9 (24.3–35.8) | 38.9 (27.0–43.3) | 26.9 (4.2–29.2) | 30.9 (18.1–46.9) | 49.8 (14.7–94.6) |  | 94.0 / 13.2 / 11.2 |
| 32 | idle | fault | 327.0 (31.4–894.7) | 73.2 (68.7–100.1) | 51.4 (45.7–119.4) | 41.7 (39.9–82.6) | 38.2 (32.8–58.5) | 52.5 (31.9–62.2) |  | 236.0 / 30.9 / 31.7 |
| 32 | idle | mm | 105.4 (26.9–136.0) | 23.2 (22.4–117.5) | 50.4 (18.7–101.5) | 13.9 (12.8–46.1) | 19.0 (12.3–93.0) | 15.6 (11.8–59.0) |  | 71.7 / 14.1 / 11.8 |
| 32 | split | tight | 17.2 (13.0–33.1) | 17.3 (10.6–51.7) | 148.8 (65.3–232.3) | 12.8 (6.4–14.3) | 11.3 (6.7–15.1) | 11.6 (9.3–13.7) |  | 5.6 / 31.4 / 6.0 |
| 32 | split | burst | 105.6 (61.7–115.7) | 96.2 (80.5–194.1) | 192.4 (112.0–261.9) | 89.0 (76.6–169.1) | 156.2 (125.6–240.5) | 160.6 (125.8–284.9) |  | 53.5 / 82.2 / 52.6 |
| 32 | split | mm | 19.8 (6.5–23.1) | 18.8 (9.6–47.0) | 125.0 (92.3–176.7) | 7.0 (6.9–18.0) | 16.5 (6.3–21.4) | 11.9 (8.4–31.1) |  | 6.7 / 40.3 / 6.5 |
| 32 | burn | tight | 1215.3 (917.4–2895.4) | 345.8 (203.1–446.3) | 19.2 (14.2–234.7) | 130.6 (11.2–278.3) | 173.5 (94.4–191.8) | 65.8 (23.1–280.7) | 347.5 (122.0–479.0) | 115.0 / 11.0 / 13.4 |
| 32 | pack | tight | 963.9 (474.6–1628.6) | 291.9 (285.0–306.2) | 166.4 (129.6–170.7) | 115.4 (109.7–242.8) | 126.5 (125.6–198.1) | 128.6 (92.8–145.7) | 165.6 (106.1–322.9) | 80.0 / 14.0 / 13.5 |

`split` p50 (µs, median of 3; the idle-host fast path): tight 2.3 / 2.1 / 2.3 for `spin 50us` against 2.4 / 2.1 / 2.3 for `adapt 50us` at k = 2 / 4 / 32. MM RPC: 2.8 / 2.9 / 2.9 against 2.8 / 2.8 / 2.8. Pure futex: 16.0 / 21.8 / 17.4 (tight) and 80.0 / 22.9 / 28.8 (mm).

## End-to-end through `rvisor-warden` (`rvisor-bench runtime`, `getpid` loop of the devex probe, one run per cell, back-to-back)

The two warden binaries are `52b94aa` (new default) and the same tree with `crates/rvisor-kernel-platform/src/systrap/` from `c468eec` (old fixed 50 µs). They cannot share a binary because the old default has no switch. Each `rvisor-bench` invocation ran its own `runsc` column.

| CPUs (`taskset -c`) | old warden `getpid` | its `runsc` | new warden `getpid` | its `runsc` | page fault old / new / `runsc` (new run) |
|---|---|---|---|---|---|
| 0 | 121,227 ns | 15,431 ns | **14,577 ns** | 17,903 ns | 5.44 / 4.14 / 5.68 µs |
| 0-1 | 50,497 ns | 17,733 ns | **14,355 ns** | 19,620 ns | 5.35 / 3.81 / 3.26 µs |
| 0-31 (host load ≈ 100–137) | 16,843 ns | 17,729 ns | **10,714 ns** | 16,889 ns | 4.36 / 4.32 / 3.52 µs |

An 8 s `nanosleep` guest under the new warden (`/usr/bin/time rvisor-warden --run`): 8.01 s wall, 0.00 s user, 0.01 s sys.

## Decisions Driven by These Measurements

1. **Adopt `adapt 50us` as the x86-64 default (`SeccompTrapConfig::default()`).** With one or two CPUs it behaves like pure futex (1 CPU tight 10.9 against 111.5 µs; `burn` and `pack` within the futex spread). It is ahead of `runsc` in the k = 1 `idle` / `burn` / `pack` and k = 2 `idle` / `pack` cells and ties it at k = 2 `burn` (59.2 against 58.3 µs, ranges overlapping). Where each side has a CPU (`split`), it keeps the fixed spin's fast path: p50 equal to `spin 50us`, means within each other's range, and CPU per event the same. End to end through the warden it beats `runsc` at 1, 2 and all 32 CPUs, where the old default was 7.9× / 2.8× slower than `runsc` at 1 / 2 CPUs.
2. **Reject pure futex.** It is the best or tied policy whenever CPUs are scarce, but it gives up the fast path. In `split` it is 7–10× slower than spinning (p50 16–22 µs against 2.1–2.4 µs), because each hand-off is then a cross-CPU wake-up.
3. **Reject a shorter fixed spin.** Any fixed spin that times out costs about twice its window per syscall on one CPU (`spin 5us`: 19.6 µs against futex 10.3 µs). The two stable states on a busy host remain at 10 µs and 5 µs (k = 2 / 4 `idle tight` p50 1.9–30.1 and 1.9–18.4 µs across runs). At 2 µs the spin is mostly shorter than one warden round trip, so it rarely catches the peer (`split` p50 medians 17–26 µs).
4. **Keep the 50 µs window rather than 20 or 10 µs.** On scarce CPUs the three adaptive windows are within each other's spread. In `split`, `adapt 10us` and `adapt 20us` lose the fast path in some runs (k = 2 `mm` mean 70.1 and 38.5 µs against 3.5 µs; k = 2 `burst` p50 71.8 µs for `adapt 10us`).
5. **Not settled:** `k = 4` / `k = 32` `pack` and `k = 32` `idle tight` swing with the host's own load for every policy. `adapt 50us` k = 32 idle tight was 2.8, 47.6 and 48.0 µs in the three runs, against 17.5 µs (16.9–70.7) for `runsc`, so its tail there loses to `runsc`. A variant that lowers `n` by one after a success instead of resetting it was compared back-to-back (2 runs each, uncommitted switch): every cell's ranges overlap, so the simpler reset stays. arm64 still uses the fixed spin: `systrap/arm64.rs` ignores `adaptive`.

<details><summary>Raw output, run 1 of 3 (<code>52b94aa</code>; cargo lines removed)</summary>

```text
allowed CPUs: 32 | loadavg 79.35 125.36 117.68 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: runsc version release-20261123.2; spec: 1.2.1
--- 1 CPU(s); SMT siblings of the first: cpu0:[0-1] ---
cpus=1  idle  tight   | spin 50us    | p50=   112.93 us | p99=   159.74 us | mean=   111.50 us | cpu/trap=  110.75 us (warden   55.36 + stub   55.39) | traps/s=     8962
cpus=1  idle  tight   | spin 10us    | p50=    30.35 us | p99=    71.08 us | mean=    29.47 us | cpu/trap=   29.25 us (warden   14.48 + stub   14.78) | traps/s=    33865
cpus=1  idle  tight   | spin 5us     | p50=    18.30 us | p99=    58.28 us | mean=    19.56 us | cpu/trap=   19.27 us (warden    9.39 + stub    9.89) | traps/s=    50972
cpus=1  idle  tight   | spin 2us     | p50=    12.53 us | p99=    41.04 us | mean=    13.73 us | cpu/trap=   13.65 us (warden    6.59 + stub    7.06) | traps/s=    72532
cpus=1  idle  tight   | futex        | p50=     8.90 us | p99=    35.92 us | mean=    10.29 us | cpu/trap=   10.10 us (warden    4.55 + stub    5.55) | traps/s=    96675
cpus=1  idle  tight   | adapt 50us   | p50=     8.97 us | p99=    32.83 us | mean=     9.95 us | cpu/trap=    9.89 us (warden    4.45 + stub    5.44) | traps/s=   100005
cpus=1  idle  tight   | adapt 20us   | p50=     8.79 us | p99=    29.59 us | mean=     9.53 us | cpu/trap=    9.39 us (warden    4.23 + stub    5.16) | traps/s=   104412
cpus=1  idle  tight   | adapt 10us   | p50=     8.55 us | p99=    30.72 us | mean=     9.54 us | cpu/trap=    9.49 us (warden    4.28 + stub    5.21) | traps/s=   104300
cpus=1  idle  tight   | adapt 5us    | p50=     8.90 us | p99=    51.19 us | mean=    11.09 us | cpu/trap=    9.85 us (warden    4.44 + stub    5.42) | traps/s=    89762
cpus=1  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    12.85 us | cpu/trap=   12.63 us (children rusage minus a noop run)
cpus=1  idle  compute | spin 50us    | p50=   331.65 us | p99=   529.33 us | mean=   348.86 us | cpu/trap=  345.30 us (warden   60.87 + stub  284.43) | traps/s=     2868
cpus=1  idle  compute | spin 10us    | p50=   294.90 us | p99=   928.50 us | mean=   323.94 us | cpu/trap=  298.49 us (warden   20.29 + stub  278.20) | traps/s=     3088
cpus=1  idle  compute | spin 5us     | p50=   292.08 us | p99=  2695.07 us | mean=   367.03 us | cpu/trap=  305.09 us (warden   16.03 + stub  289.06) | traps/s=     2725
cpus=1  idle  compute | spin 2us     | p50=   303.73 us | p99=  5634.92 us | mean=   475.19 us | cpu/trap=  323.87 us (warden   13.65 + stub  310.22) | traps/s=     2125
cpus=1  idle  compute | futex        | p50=   401.28 us | p99=  7077.41 us | mean=  1055.30 us | cpu/trap=  345.77 us (warden   13.86 + stub  331.91) | traps/s=      948
cpus=1  idle  compute | adapt 50us   | p50=   283.05 us | p99=   670.77 us | mean=   317.37 us | cpu/trap=  301.83 us (warden   10.41 + stub  291.42) | traps/s=     3150
cpus=1  idle  compute | adapt 20us   | p50=   284.40 us | p99=  2467.05 us | mean=   367.75 us | cpu/trap=  294.67 us (warden   10.52 + stub  284.15) | traps/s=     2720
cpus=1  idle  compute | adapt 10us   | p50=   280.10 us | p99=  3225.38 us | mean=   374.15 us | cpu/trap=  289.30 us (warden   10.39 + stub  278.92) | traps/s=     2672
cpus=1  idle  compute | adapt 5us    | p50=   282.64 us | p99=  1498.67 us | mean=   339.14 us | cpu/trap=  294.55 us (warden    9.22 + stub  285.34) | traps/s=     2952
cpus=1  idle  burst   | spin 50us    | p50=   112.03 us | p99=  3155.74 us | mean=   175.92 us | cpu/trap=  141.90 us (warden   52.72 + stub   89.18) | traps/s=     5682
cpus=1  idle  burst   | spin 10us    | p50=    21.08 us | p99=  2743.92 us | mean=    74.07 us | cpu/trap=   69.90 us (warden   15.72 + stub   54.18) | traps/s=    13490
cpus=1  idle  burst   | spin 5us     | p50=    15.44 us | p99=  2701.91 us | mean=    69.90 us | cpu/trap=   61.22 us (warden   10.38 + stub   50.84) | traps/s=    14300
cpus=1  idle  burst   | spin 2us     | p50=    12.38 us | p99=  2907.31 us | mean=    76.71 us | cpu/trap=   59.25 us (warden    7.85 + stub   51.40) | traps/s=    13055
cpus=1  idle  burst   | futex        | p50=     9.99 us | p99=  2731.03 us | mean=    66.56 us | cpu/trap=   54.25 us (warden    5.39 + stub   48.86) | traps/s=    15040
cpus=1  idle  burst   | adapt 50us   | p50=     9.64 us | p99=  2666.62 us | mean=    58.16 us | cpu/trap=   53.11 us (warden    5.26 + stub   47.85) | traps/s=    17270
cpus=1  idle  burst   | adapt 20us   | p50=    10.18 us | p99=  2856.85 us | mean=    64.18 us | cpu/trap=   57.03 us (warden    5.59 + stub   51.44) | traps/s=    15680
cpus=1  idle  burst   | adapt 10us   | p50=     9.99 us | p99=  2859.06 us | mean=    68.92 us | cpu/trap=   56.15 us (warden    5.44 + stub   50.71) | traps/s=    14500
cpus=1  idle  burst   | adapt 5us    | p50=     9.91 us | p99=  2903.79 us | mean=    73.71 us | cpu/trap=   54.77 us (warden    5.27 + stub   49.49) | traps/s=    13600
cpus=1  idle  wblock  | spin 50us    | p50=   113.69 us | p99=  2640.10 us | mean=   185.30 us | cpu/trap=  112.01 us (warden   55.47 + stub   56.54) | traps/s=     4552
cpus=1  idle  wblock  | spin 10us    | p50=    31.09 us | p99=   243.69 us | mean=    57.12 us | cpu/trap=   31.19 us (warden   15.16 + stub   16.03) | traps/s=    10355
cpus=1  idle  wblock  | spin 5us     | p50=    18.52 us | p99=    68.39 us | mean=    29.43 us | cpu/trap=   19.76 us (warden    9.81 + stub    9.95) | traps/s=    15972
cpus=1  idle  wblock  | spin 2us     | p50=    13.78 us | p99=   118.34 us | mean=    27.82 us | cpu/trap=   15.76 us (warden    7.69 + stub    8.07) | traps/s=    16372
cpus=1  idle  wblock  | futex        | p50=     9.40 us | p99=    46.55 us | mean=    14.53 us | cpu/trap=   12.20 us (warden    5.67 + stub    6.53) | traps/s=    20162
cpus=1  idle  wblock  | adapt 50us   | p50=     9.25 us | p99=    32.52 us | mean=    11.68 us | cpu/trap=   10.88 us (warden    5.08 + stub    5.79) | traps/s=    21760
cpus=1  idle  wblock  | adapt 20us   | p50=     9.02 us | p99=    41.88 us | mean=    12.70 us | cpu/trap=   10.94 us (warden    5.12 + stub    5.81) | traps/s=    21280
cpus=1  idle  wblock  | adapt 10us   | p50=     9.13 us | p99=   119.36 us | mean=    19.43 us | cpu/trap=   11.63 us (warden    5.42 + stub    6.21) | traps/s=    18758
cpus=1  idle  wblock  | adapt 5us    | p50=     9.10 us | p99=    35.65 us | mean=    11.95 us | cpu/trap=   10.82 us (warden    4.97 + stub    5.85) | traps/s=    21920
cpus=1  idle  fault   | spin 50us    | p50=   248.04 us | p99=   390.16 us | mean=   250.85 us | cpu/trap=  244.34 us (warden  113.32 + stub  131.02) | traps/s=     3985
cpus=1  idle  fault   | spin 10us    | p50=    73.97 us | p99=   270.94 us | mean=    86.98 us | cpu/trap=   81.37 us (warden   34.79 + stub   46.57) | traps/s=    11488
cpus=1  idle  fault   | spin 5us     | p50=    47.74 us | p99=   167.32 us | mean=    52.92 us | cpu/trap=   50.18 us (warden   19.51 + stub   30.66) | traps/s=    18875
cpus=1  idle  fault   | spin 2us     | p50=    35.00 us | p99=   123.89 us | mean=    40.78 us | cpu/trap=   38.18 us (warden   14.74 + stub   23.44) | traps/s=    24490
cpus=1  idle  fault   | futex        | p50=    28.10 us | p99=    94.20 us | mean=    31.94 us | cpu/trap=   30.31 us (warden   11.46 + stub   18.85) | traps/s=    31260
cpus=1  idle  fault   | adapt 50us   | p50=    26.62 us | p99=   111.48 us | mean=    32.47 us | cpu/trap=   30.03 us (warden   11.00 + stub   19.03) | traps/s=    30752
cpus=1  idle  fault   | adapt 20us   | p50=    28.56 us | p99=    97.16 us | mean=    34.81 us | cpu/trap=   30.84 us (warden   11.69 + stub   19.16) | traps/s=    28670
cpus=1  idle  fault   | adapt 10us   | p50=    26.68 us | p99=    86.84 us | mean=    31.66 us | cpu/trap=   30.32 us (warden   11.07 + stub   19.24) | traps/s=    31525
cpus=1  idle  fault   | adapt 5us    | p50=    24.11 us | p99=    65.83 us | mean=    26.16 us | cpu/trap=   26.04 us (warden    9.70 + stub   16.34) | traps/s=    38160
cpus=1  idle  mm      | spin 50us    | p50=   116.68 us | p99=   161.10 us | mean=   115.00 us | cpu/trap=  112.84 us (warden   56.39 + stub   56.45) | traps/s=     8690
cpus=1  idle  mm      | spin 10us    | p50=    30.52 us | p99=    85.94 us | mean=    32.24 us | cpu/trap=   31.13 us (warden   15.25 + stub   15.88) | traps/s=    30962
cpus=1  idle  mm      | spin 5us     | p50=    19.73 us | p99=    67.92 us | mean=    22.72 us | cpu/trap=   22.45 us (warden   10.71 + stub   11.74) | traps/s=    43888
cpus=1  idle  mm      | spin 2us     | p50=    13.30 us | p99=   100.30 us | mean=    17.24 us | cpu/trap=   15.28 us (warden    7.05 + stub    8.23) | traps/s=    57810
cpus=1  idle  mm      | futex        | p50=     9.88 us | p99=    47.81 us | mean=    12.78 us | cpu/trap=   10.96 us (warden    4.76 + stub    6.20) | traps/s=    77952
cpus=1  idle  mm      | adapt 50us   | p50=     8.29 us | p99=    27.93 us | mean=     9.50 us | cpu/trap=    9.38 us (warden    4.02 + stub    5.35) | traps/s=   104835
cpus=1  idle  mm      | adapt 20us   | p50=     9.68 us | p99=    33.41 us | mean=    14.52 us | cpu/trap=   10.86 us (warden    4.68 + stub    6.18) | traps/s=    68658
cpus=1  idle  mm      | adapt 10us   | p50=    10.07 us | p99=    42.66 us | mean=    12.26 us | cpu/trap=   11.81 us (warden    4.98 + stub    6.83) | traps/s=    81195
cpus=1  idle  mm      | adapt 5us    | p50=    10.11 us | p99=    40.51 us | mean=    12.65 us | cpu/trap=   11.56 us (warden    4.91 + stub    6.65) | traps/s=    78735
cpus=1  burn  tight   | spin 50us    | p50=   117.10 us | p99=  6501.72 us | mean=   317.78 us | cpu/trap=  118.13 us (warden   56.26 + stub   61.87) | traps/s=     3152
cpus=1  burn  tight   | spin 10us    | p50=    33.66 us | p99=  2076.76 us | mean=    90.23 us | cpu/trap=   32.29 us (warden   15.86 + stub   16.42) | traps/s=    11185
cpus=1  burn  tight   | spin 5us     | p50=    24.16 us | p99=  1790.93 us | mean=    75.87 us | cpu/trap=   25.40 us (warden   12.14 + stub   13.26) | traps/s=    13170
cpus=1  burn  tight   | spin 2us     | p50=    18.09 us | p99=   317.54 us | mean=    55.40 us | cpu/trap=   18.61 us (warden    8.43 + stub   10.18) | traps/s=    18028
cpus=1  burn  tight   | futex        | p50=    13.36 us | p99=    86.37 us | mean=    41.73 us | cpu/trap=   14.47 us (warden    6.43 + stub    8.03) | traps/s=    23932
cpus=1  burn  tight   | adapt 50us   | p50=    13.30 us | p99=   209.92 us | mean=    46.54 us | cpu/trap=   16.16 us (warden    7.77 + stub    8.39) | traps/s=    21462
cpus=1  burn  tight   | adapt 20us   | p50=    13.58 us | p99=   114.48 us | mean=    41.76 us | cpu/trap=   14.48 us (warden    6.38 + stub    8.10) | traps/s=    23912
cpus=1  burn  tight   | adapt 10us   | p50=    13.18 us | p99=   117.53 us | mean=    42.38 us | cpu/trap=   14.57 us (warden    6.57 + stub    8.01) | traps/s=    23795
cpus=1  burn  tight   | adapt 5us    | p50=    13.05 us | p99=   113.87 us | mean=    40.65 us | cpu/trap=   14.00 us (warden    6.19 + stub    7.81) | traps/s=    24650
cpus=1  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    56.73 us | cpu/trap=   18.12 us (children rusage minus a noop run)
cpus=1  pack  tight   | spin 50us    | p50=   230.77 us | p99=   553.93 us | mean=   243.75 us | cpu/trap=  119.56 us (warden   59.19 + stub   60.37) | traps/s=     8205
cpus=1  pack  tight   | spin 10us    | p50=    64.30 us | p99=   186.87 us | mean=    71.20 us | cpu/trap=   34.27 us (warden   16.43 + stub   17.84) | traps/s=    28068
cpus=1  pack  tight   | spin 5us     | p50=    43.19 us | p99=   155.25 us | mean=    50.01 us | cpu/trap=   23.81 us (warden   11.12 + stub   12.69) | traps/s=    39962
cpus=1  pack  tight   | spin 2us     | p50=    30.61 us | p99=   103.64 us | mean=    35.05 us | cpu/trap=   16.96 us (warden    7.62 + stub    9.33) | traps/s=    56988
cpus=1  pack  tight   | futex        | p50=    22.35 us | p99=    71.47 us | mean=    24.91 us | cpu/trap=   12.23 us (warden    5.14 + stub    7.08) | traps/s=    80130
cpus=1  pack  tight   | adapt 50us   | p50=    22.45 us | p99=    99.66 us | mean=    26.57 us | cpu/trap=   12.77 us (warden    5.37 + stub    7.39) | traps/s=    75215
cpus=1  pack  tight   | adapt 20us   | p50=    22.28 us | p99=    79.40 us | mean=    26.89 us | cpu/trap=   12.65 us (warden    5.32 + stub    7.33) | traps/s=    74355
cpus=1  pack  tight   | adapt 10us   | p50=    22.67 us | p99=    71.00 us | mean=    25.49 us | cpu/trap=   12.38 us (warden    5.19 + stub    7.20) | traps/s=    78320
cpus=1  pack  tight   | adapt 5us    | p50=    22.18 us | p99=    83.12 us | mean=    25.51 us | cpu/trap=   12.30 us (warden    5.17 + stub    7.13) | traps/s=    78150
cpus=1  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    30.62 us | cpu/trap=   10.94 us (children rusage minus a noop run)
cpus=1  done | loadavg 89.65 121.70 116.74
--- 2 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] ---
cpus=2  idle  tight   | spin 50us    | p50=     2.77 us | p99=   159.80 us | mean=    41.82 us | cpu/trap=   39.24 us (warden   19.56 + stub   19.68) | traps/s=    23875
cpus=2  idle  tight   | spin 10us    | p50=    30.10 us | p99=    61.16 us | mean=    26.85 us | cpu/trap=   25.11 us (warden   12.41 + stub   12.70) | traps/s=    37160
cpus=2  idle  tight   | spin 5us     | p50=    18.20 us | p99=    54.67 us | mean=    19.86 us | cpu/trap=   19.16 us (warden    9.36 + stub    9.80) | traps/s=    50208
cpus=2  idle  tight   | spin 2us     | p50=    12.10 us | p99=    39.75 us | mean=    14.49 us | cpu/trap=   13.20 us (warden    6.38 + stub    6.82) | traps/s=    68742
cpus=2  idle  tight   | futex        | p50=     8.97 us | p99=    36.72 us | mean=    10.93 us | cpu/trap=   10.05 us (warden    4.53 + stub    5.52) | traps/s=    91045
cpus=2  idle  tight   | adapt 50us   | p50=     8.95 us | p99=    38.69 us | mean=    10.56 us | cpu/trap=   10.20 us (warden    4.55 + stub    5.65) | traps/s=    94208
cpus=2  idle  tight   | adapt 20us   | p50=     8.77 us | p99=    50.32 us | mean=    10.83 us | cpu/trap=   10.17 us (warden    4.58 + stub    5.59) | traps/s=    91858
cpus=2  idle  tight   | adapt 10us   | p50=     8.83 us | p99=    48.76 us | mean=    11.16 us | cpu/trap=   10.15 us (warden    4.56 + stub    5.60) | traps/s=    89168
cpus=2  idle  tight   | adapt 5us    | p50=     8.95 us | p99=    37.81 us | mean=    10.65 us | cpu/trap=   10.08 us (warden    4.53 + stub    5.55) | traps/s=    93445
cpus=2  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    15.15 us | cpu/trap=   14.99 us (children rusage minus a noop run)
cpus=2  idle  compute | spin 50us    | p50=   332.24 us | p99=   820.33 us | mean=   366.06 us | cpu/trap=  350.12 us (warden   62.32 + stub  287.80) | traps/s=     2732
cpus=2  idle  compute | spin 10us    | p50=   299.44 us | p99=   644.27 us | mean=   327.26 us | cpu/trap=  316.39 us (warden   21.53 + stub  294.86) | traps/s=     3055
cpus=2  idle  compute | spin 5us     | p50=   283.74 us | p99=  1375.08 us | mean=   340.46 us | cpu/trap=  293.80 us (warden   15.13 + stub  278.67) | traps/s=     2938
cpus=2  idle  compute | spin 2us     | p50=   281.83 us | p99=  1931.92 us | mean=   339.05 us | cpu/trap=  300.66 us (warden   12.70 + stub  287.96) | traps/s=     2950
cpus=2  idle  compute | futex        | p50=   287.95 us | p99=  1657.17 us | mean=   341.64 us | cpu/trap=  296.33 us (warden   10.21 + stub  286.12) | traps/s=     2928
cpus=2  idle  compute | adapt 50us   | p50=   281.39 us | p99=   537.84 us | mean=   300.82 us | cpu/trap=  293.94 us (warden    9.93 + stub  284.01) | traps/s=     3325
cpus=2  idle  compute | adapt 20us   | p50=   270.97 us | p99=  1735.34 us | mean=   325.55 us | cpu/trap=  284.07 us (warden    9.72 + stub  274.35) | traps/s=     3075
cpus=2  idle  compute | adapt 10us   | p50=   269.08 us | p99=  1578.36 us | mean=   336.36 us | cpu/trap=  282.89 us (warden    9.55 + stub  273.34) | traps/s=     2972
cpus=2  idle  compute | adapt 5us    | p50=   270.36 us | p99=   925.06 us | mean=   312.15 us | cpu/trap=  285.33 us (warden   10.23 + stub  275.10) | traps/s=     3212
cpus=2  idle  burst   | spin 50us    | p50=     2.48 us | p99=  2682.59 us | mean=    82.26 us | cpu/trap=   80.71 us (warden   20.61 + stub   60.10) | traps/s=    12150
cpus=2  idle  burst   | spin 10us    | p50=    20.73 us | p99=  2705.08 us | mean=    76.24 us | cpu/trap=   68.04 us (warden   15.03 + stub   53.01) | traps/s=    13120
cpus=2  idle  burst   | spin 5us     | p50=    15.31 us | p99=  2641.87 us | mean=    62.68 us | cpu/trap=   58.25 us (warden    9.23 + stub   49.01) | traps/s=    16000
cpus=2  idle  burst   | spin 2us     | p50=    12.39 us | p99=  2780.58 us | mean=    78.08 us | cpu/trap=   59.29 us (warden    7.91 + stub   51.38) | traps/s=    12825
cpus=2  idle  burst   | futex        | p50=     9.87 us | p99=  2639.89 us | mean=    54.90 us | cpu/trap=   53.20 us (warden    5.24 + stub   47.96) | traps/s=    18240
cpus=2  idle  burst   | adapt 50us   | p50=     9.95 us | p99=  2704.01 us | mean=    58.56 us | cpu/trap=   55.55 us (warden    5.74 + stub   49.81) | traps/s=    17058
cpus=2  idle  burst   | adapt 20us   | p50=    10.01 us | p99=  2712.32 us | mean=    60.21 us | cpu/trap=   54.51 us (warden    5.20 + stub   49.31) | traps/s=    16640
cpus=2  idle  burst   | adapt 10us   | p50=     9.79 us | p99=  2661.20 us | mean=    56.86 us | cpu/trap=   53.47 us (warden    5.02 + stub   48.45) | traps/s=    17600
cpus=2  idle  burst   | adapt 5us    | p50=     9.90 us | p99=  2730.50 us | mean=    58.93 us | cpu/trap=   55.13 us (warden    5.16 + stub   49.98) | traps/s=    17000
cpus=2  idle  wblock  | spin 50us    | p50=   113.89 us | p99=   264.85 us | mean=   122.38 us | cpu/trap=  112.15 us (warden   56.07 + stub   56.08) | traps/s=     6242
cpus=2  idle  wblock  | spin 10us    | p50=    31.01 us | p99=    78.30 us | mean=    32.46 us | cpu/trap=   30.14 us (warden   15.02 + stub   15.12) | traps/s=    14945
cpus=2  idle  wblock  | spin 5us     | p50=    19.25 us | p99=    56.61 us | mean=    21.94 us | cpu/trap=   20.15 us (warden    9.97 + stub   10.18) | traps/s=    18202
cpus=2  idle  wblock  | spin 2us     | p50=    12.44 us | p99=    60.25 us | mean=    16.34 us | cpu/trap=   14.89 us (warden    7.19 + stub    7.70) | traps/s=    19620
cpus=2  idle  wblock  | futex        | p50=     9.13 us | p99=    49.95 us | mean=    11.76 us | cpu/trap=   11.24 us (warden    5.21 + stub    6.03) | traps/s=    21808
cpus=2  idle  wblock  | adapt 50us   | p50=     9.17 us | p99=    46.44 us | mean=    15.66 us | cpu/trap=   11.50 us (warden    5.39 + stub    6.11) | traps/s=    20085
cpus=2  idle  wblock  | adapt 20us   | p50=     9.05 us | p99=    43.44 us | mean=    12.45 us | cpu/trap=   10.73 us (warden    4.94 + stub    5.79) | traps/s=    22080
cpus=2  idle  wblock  | adapt 10us   | p50=     9.23 us | p99=    36.99 us | mean=    12.26 us | cpu/trap=   11.40 us (warden    5.36 + stub    6.04) | traps/s=    21192
cpus=2  idle  wblock  | adapt 5us    | p50=     9.13 us | p99=    35.69 us | mean=    11.06 us | cpu/trap=   10.94 us (warden    5.01 + stub    5.93) | traps/s=    22560
cpus=2  idle  fault   | spin 50us    | p50=   244.91 us | p99=   498.49 us | mean=   250.53 us | cpu/trap=  253.26 us (warden  118.54 + stub  134.71) | traps/s=     3990
cpus=2  idle  fault   | spin 10us    | p50=    71.92 us | p99=   163.61 us | mean=    76.72 us | cpu/trap=   76.10 us (warden   32.90 + stub   43.21) | traps/s=    13025
cpus=2  idle  fault   | spin 5us     | p50=    48.47 us | p99=   381.65 us | mean=    70.20 us | cpu/trap=   61.74 us (warden   23.92 + stub   37.83) | traps/s=    14265
cpus=2  idle  fault   | spin 2us     | p50=    37.21 us | p99=   419.33 us | mean=    58.68 us | cpu/trap=   44.34 us (warden   17.10 + stub   27.24) | traps/s=    17018
cpus=2  idle  fault   | futex        | p50=    28.44 us | p99=    97.31 us | mean=    32.74 us | cpu/trap=   31.53 us (warden   11.81 + stub   19.72) | traps/s=    30495
cpus=2  idle  fault   | adapt 50us   | p50=    29.20 us | p99=   107.76 us | mean=    33.58 us | cpu/trap=   33.00 us (warden   12.49 + stub   20.51) | traps/s=    29745
cpus=2  idle  fault   | adapt 20us   | p50=    26.69 us | p99=    90.15 us | mean=    34.11 us | cpu/trap=   30.76 us (warden   11.50 + stub   19.26) | traps/s=    29268
cpus=2  idle  fault   | adapt 10us   | p50=    29.33 us | p99=   129.97 us | mean=    39.18 us | cpu/trap=   36.95 us (warden   13.83 + stub   23.12) | traps/s=    25482
cpus=2  idle  fault   | adapt 5us    | p50=    28.89 us | p99=   159.34 us | mean=    36.18 us | cpu/trap=   34.16 us (warden   12.84 + stub   21.32) | traps/s=    27592
cpus=2  idle  mm      | spin 50us    | p50=     3.07 us | p99=   176.40 us | mean=    37.55 us | cpu/trap=   37.78 us (warden   18.86 + stub   18.92) | traps/s=    26605
cpus=2  idle  mm      | spin 10us    | p50=    32.17 us | p99=    84.99 us | mean=    31.94 us | cpu/trap=   31.32 us (warden   15.34 + stub   15.99) | traps/s=    31255
cpus=2  idle  mm      | spin 5us     | p50=    19.83 us | p99=    69.45 us | mean=    19.89 us | cpu/trap=   19.79 us (warden    9.52 + stub   10.27) | traps/s=    50132
cpus=2  idle  mm      | spin 2us     | p50=    14.04 us | p99=    56.63 us | mean=    16.81 us | cpu/trap=   15.67 us (warden    7.31 + stub    8.37) | traps/s=    59298
cpus=2  idle  mm      | futex        | p50=    10.19 us | p99=    50.77 us | mean=    13.23 us | cpu/trap=   11.81 us (warden    5.01 + stub    6.80) | traps/s=    75330
cpus=2  idle  mm      | adapt 50us   | p50=    10.14 us | p99=    46.24 us | mean=    13.00 us | cpu/trap=   11.61 us (warden    4.90 + stub    6.72) | traps/s=    76610
cpus=2  idle  mm      | adapt 20us   | p50=    10.66 us | p99=    50.40 us | mean=    14.28 us | cpu/trap=   12.46 us (warden    5.23 + stub    7.24) | traps/s=    69785
cpus=2  idle  mm      | adapt 10us   | p50=    10.42 us | p99=    63.01 us | mean=    13.64 us | cpu/trap=   12.94 us (warden    5.60 + stub    7.34) | traps/s=    73025
cpus=2  idle  mm      | adapt 5us    | p50=    10.55 us | p99=    39.66 us | mean=    13.22 us | cpu/trap=   12.10 us (warden    5.10 + stub    6.99) | traps/s=    75362
cpus=2  split tight   | spin 50us    | p50=     2.34 us | p99=    15.98 us | mean=     6.31 us | cpu/trap=    5.83 us (warden    2.86 + stub    2.97) | traps/s=   157408
cpus=2  split tight   | spin 10us    | p50=     2.21 us | p99=    16.15 us | mean=     5.20 us | cpu/trap=    5.31 us (warden    2.64 + stub    2.67) | traps/s=   190892
cpus=2  split tight   | spin 5us     | p50=     2.19 us | p99=    29.20 us | mean=     3.66 us | cpu/trap=    5.59 us (warden    2.76 + stub    2.83) | traps/s=   272030
cpus=2  split tight   | spin 2us     | p50=    16.91 us | p99=    97.88 us | mean=    21.33 us | cpu/trap=   26.84 us (warden   12.76 + stub   14.08) | traps/s=    46760
cpus=2  split tight   | futex        | p50=    15.62 us | p99=    67.50 us | mean=    20.55 us | cpu/trap=   26.24 us (warden   12.28 + stub   13.96) | traps/s=    48555
cpus=2  split tight   | adapt 50us   | p50=     2.54 us | p99=     5.96 us | mean=     3.52 us | cpu/trap=    5.63 us (warden    2.80 + stub    2.83) | traps/s=   280372
cpus=2  split tight   | adapt 20us   | p50=     2.11 us | p99=    13.68 us | mean=     3.29 us | cpu/trap=    4.99 us (warden    2.44 + stub    2.55) | traps/s=   300855
cpus=2  split tight   | adapt 10us   | p50=     2.25 us | p99=    23.17 us | mean=     4.53 us | cpu/trap=    5.64 us (warden    2.80 + stub    2.84) | traps/s=   218985
cpus=2  split tight   | adapt 5us    | p50=     2.13 us | p99=    50.98 us | mean=     7.19 us | cpu/trap=    9.35 us (warden    4.58 + stub    4.77) | traps/s=   138438
cpus=2  split burst   | spin 50us    | p50=     2.18 us | p99=  2656.43 us | mean=    47.55 us | cpu/trap=   49.14 us (warden    3.72 + stub   45.42) | traps/s=    21120
cpus=2  split burst   | spin 10us    | p50=     2.10 us | p99=  2664.03 us | mean=    48.88 us | cpu/trap=   48.18 us (warden    3.11 + stub   45.08) | traps/s=    20480
cpus=2  split burst   | spin 5us     | p50=     2.18 us | p99=  2625.20 us | mean=    48.04 us | cpu/trap=   49.37 us (warden    3.91 + stub   45.46) | traps/s=    20800
cpus=2  split burst   | spin 2us     | p50=    17.18 us | p99=  2735.45 us | mean=    80.57 us | cpu/trap=   72.80 us (warden   16.09 + stub   56.72) | traps/s=    12402
cpus=2  split burst   | futex        | p50=    16.11 us | p99=  2721.23 us | mean=    76.28 us | cpu/trap=   69.58 us (warden   13.06 + stub   56.53) | traps/s=    13120
cpus=2  split burst   | adapt 50us   | p50=     2.19 us | p99=  2775.54 us | mean=    57.86 us | cpu/trap=   51.49 us (warden    4.44 + stub   47.05) | traps/s=    17280
cpus=2  split burst   | adapt 20us   | p50=     2.42 us | p99=  2714.24 us | mean=    58.63 us | cpu/trap=   52.70 us (warden    5.06 + stub   47.64) | traps/s=    17120
cpus=2  split burst   | adapt 10us   | p50=    16.04 us | p99=  2781.22 us | mean=    83.26 us | cpu/trap=   74.45 us (warden   15.21 + stub   59.24) | traps/s=    12002
cpus=2  split burst   | adapt 5us    | p50=    22.97 us | p99=  3735.30 us | mean=   144.42 us | cpu/trap=   82.27 us (warden   18.10 + stub   64.16) | traps/s=     6978
cpus=2  split mm      | spin 50us    | p50=     2.83 us | p99=    11.42 us | mean=     6.04 us | cpu/trap=    6.57 us (warden    3.28 + stub    3.29) | traps/s=   160452
cpus=2  split mm      | spin 10us    | p50=     2.98 us | p99=    44.15 us | mean=    10.12 us | cpu/trap=    7.56 us (warden    3.71 + stub    3.85) | traps/s=    98215
cpus=2  split mm      | spin 5us     | p50=     2.69 us | p99=    72.37 us | mean=    13.42 us | cpu/trap=    7.40 us (warden    3.62 + stub    3.79) | traps/s=    74325
cpus=2  split mm      | spin 2us     | p50=    18.62 us | p99=   591.46 us | mean=    44.66 us | cpu/trap=   31.20 us (warden   15.02 + stub   16.17) | traps/s=    22435
cpus=2  split mm      | futex        | p50=    20.02 us | p99=   455.55 us | mean=    46.89 us | cpu/trap=   34.13 us (warden   15.69 + stub   18.44) | traps/s=    21395
cpus=2  split mm      | adapt 50us   | p50=     2.83 us | p99=    19.98 us | mean=     5.89 us | cpu/trap=    6.84 us (warden    3.42 + stub    3.42) | traps/s=   168462
cpus=2  split mm      | adapt 20us   | p50=     2.69 us | p99=    48.77 us | mean=     4.83 us | cpu/trap=    7.02 us (warden    3.57 + stub    3.45) | traps/s=   202895
cpus=2  split mm      | adapt 10us   | p50=     2.67 us | p99=    59.17 us | mean=     5.83 us | cpu/trap=    7.89 us (warden    3.99 + stub    3.91) | traps/s=   170592
cpus=2  split mm      | adapt 5us    | p50=    24.95 us | p99=   116.32 us | mean=    32.86 us | cpu/trap=   38.86 us (warden   18.07 + stub   20.79) | traps/s=    30380
cpus=2  burn  tight   | spin 50us    | p50=   117.50 us | p99=  4779.11 us | mean=   399.70 us | cpu/trap=  111.89 us (warden   58.60 + stub   53.29) | traps/s=     2502
cpus=2  burn  tight   | spin 10us    | p50=    34.83 us | p99=  3082.80 us | mean=   105.46 us | cpu/trap=   35.82 us (warden   17.74 + stub   18.08) | traps/s=     9478
cpus=2  burn  tight   | spin 5us     | p50=    24.78 us | p99=  2840.25 us | mean=    89.25 us | cpu/trap=   26.78 us (warden   12.46 + stub   14.33) | traps/s=    11360
cpus=2  burn  tight   | spin 2us     | p50=    17.90 us | p99=  1366.16 us | mean=    64.20 us | cpu/trap=   18.84 us (warden    8.63 + stub   10.21) | traps/s=    15562
cpus=2  burn  tight   | futex        | p50=    14.02 us | p99=  1087.94 us | mean=    50.29 us | cpu/trap=   15.61 us (warden    6.87 + stub    8.75) | traps/s=    19862
cpus=2  burn  tight   | adapt 50us   | p50=    13.86 us | p99=   483.02 us | mean=    59.61 us | cpu/trap=   15.57 us (warden    7.04 + stub    8.53) | traps/s=    16760
cpus=2  burn  tight   | adapt 20us   | p50=    10.15 us | p99=    35.23 us | mean=    19.72 us | cpu/trap=   11.46 us (warden    5.00 + stub    6.46) | traps/s=    50572
cpus=2  burn  tight   | adapt 10us   | p50=    12.53 us | p99=    58.12 us | mean=    33.86 us | cpu/trap=   13.10 us (warden    5.66 + stub    7.44) | traps/s=    29488
cpus=2  burn  tight   | adapt 5us    | p50=     9.57 us | p99=    37.96 us | mean=    17.84 us | cpu/trap=   10.87 us (warden    4.81 + stub    6.06) | traps/s=    55895
cpus=2  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    58.34 us | cpu/trap=   20.27 us (children rusage minus a noop run)
cpus=2  pack  tight   | spin 50us    | p50=     3.10 us | p99=   628.82 us | mean=   117.54 us | cpu/trap=   58.60 us (warden   28.99 + stub   29.62) | traps/s=    34020
cpus=2  pack  tight   | spin 10us    | p50=    64.58 us | p99=   276.74 us | mean=    78.62 us | cpu/trap=   33.94 us (warden   16.41 + stub   17.53) | traps/s=    50858
cpus=2  pack  tight   | spin 5us     | p50=    36.03 us | p99=   198.97 us | mean=    56.03 us | cpu/trap=   21.83 us (warden   10.37 + stub   11.46) | traps/s=    71308
cpus=2  pack  tight   | spin 2us     | p50=    30.47 us | p99=   150.88 us | mean=    42.19 us | cpu/trap=   16.42 us (warden    7.64 + stub    8.78) | traps/s=    94745
cpus=2  pack  tight   | futex        | p50=    11.02 us | p99=    92.56 us | mean=    25.33 us | cpu/trap=   12.06 us (warden    5.28 + stub    6.78) | traps/s=   157570
cpus=2  pack  tight   | adapt 50us   | p50=    23.93 us | p99=   135.56 us | mean=    32.23 us | cpu/trap=   13.26 us (warden    5.68 + stub    7.58) | traps/s=   123902
cpus=2  pack  tight   | adapt 20us   | p50=    22.26 us | p99=    88.68 us | mean=    24.86 us | cpu/trap=   12.15 us (warden    5.15 + stub    7.00) | traps/s=   160582
cpus=2  pack  tight   | adapt 10us   | p50=    10.49 us | p99=    96.07 us | mean=    25.29 us | cpu/trap=   12.00 us (warden    5.14 + stub    6.86) | traps/s=   157832
cpus=2  pack  tight   | adapt 5us    | p50=    10.68 us | p99=    94.54 us | mean=    23.64 us | cpu/trap=   11.67 us (warden    5.08 + stub    6.59) | traps/s=   168868
cpus=2  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    46.78 us | cpu/trap=   20.66 us (children rusage minus a noop run)
cpus=2  done | loadavg 106.97 121.83 117.06
--- 4 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=4  idle  tight   | spin 50us    | p50=     2.05 us | p99=   123.06 us | mean=    14.02 us | cpu/trap=   15.38 us (warden    7.72 + stub    7.66) | traps/s=    71135
cpus=4  idle  tight   | spin 10us    | p50=    30.44 us | p99=    66.69 us | mean=    29.78 us | cpu/trap=   29.07 us (warden   14.45 + stub   14.62) | traps/s=    33510
cpus=4  idle  tight   | spin 5us     | p50=    16.83 us | p99=    49.41 us | mean=    18.76 us | cpu/trap=   17.97 us (warden    8.79 + stub    9.18) | traps/s=    53138
cpus=4  idle  tight   | spin 2us     | p50=    12.18 us | p99=    59.67 us | mean=    15.08 us | cpu/trap=   14.14 us (warden    6.88 + stub    7.26) | traps/s=    66068
cpus=4  idle  tight   | futex        | p50=     8.91 us | p99=    31.05 us | mean=    10.06 us | cpu/trap=    9.81 us (warden    4.40 + stub    5.42) | traps/s=    98915
cpus=4  idle  tight   | adapt 50us   | p50=     8.94 us | p99=    28.02 us | mean=    10.51 us | cpu/trap=   10.21 us (warden    4.66 + stub    5.56) | traps/s=    94668
cpus=4  idle  tight   | adapt 20us   | p50=     9.10 us | p99=    37.37 us | mean=    11.58 us | cpu/trap=   10.40 us (warden    4.66 + stub    5.75) | traps/s=    85940
cpus=4  idle  tight   | adapt 10us   | p50=     9.08 us | p99=    31.72 us | mean=    11.04 us | cpu/trap=   10.08 us (warden    4.53 + stub    5.55) | traps/s=    90180
cpus=4  idle  tight   | adapt 5us    | p50=     8.90 us | p99=    31.86 us | mean=    10.74 us | cpu/trap=   10.00 us (warden    4.45 + stub    5.55) | traps/s=    92690
cpus=4  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    33.66 us | cpu/trap=   34.04 us (children rusage minus a noop run)
cpus=4  idle  compute | spin 50us    | p50=   321.30 us | p99=   733.77 us | mean=   352.14 us | cpu/trap=  349.04 us (warden   64.55 + stub  284.49) | traps/s=     2840
cpus=4  idle  compute | spin 10us    | p50=   291.39 us | p99=  1069.05 us | mean=   334.68 us | cpu/trap=  314.77 us (warden   21.69 + stub  293.08) | traps/s=     2988
cpus=4  idle  compute | spin 5us     | p50=   285.29 us | p99=  2031.08 us | mean=   341.81 us | cpu/trap=  300.18 us (warden   15.44 + stub  284.74) | traps/s=     2925
cpus=4  idle  compute | spin 2us     | p50=   288.97 us | p99=   743.04 us | mean=   330.85 us | cpu/trap=  301.80 us (warden   12.40 + stub  289.40) | traps/s=     3022
cpus=4  idle  compute | futex        | p50=   281.65 us | p99=  2484.02 us | mean=   350.77 us | cpu/trap=  297.50 us (warden   11.33 + stub  286.17) | traps/s=     2852
cpus=4  idle  compute | adapt 50us   | p50=   280.91 us | p99=  2688.45 us | mean=   349.41 us | cpu/trap=  294.89 us (warden   10.91 + stub  283.98) | traps/s=     2862
cpus=4  idle  compute | adapt 20us   | p50=   283.07 us | p99=  3775.23 us | mean=   364.98 us | cpu/trap=  301.08 us (warden   14.51 + stub  286.57) | traps/s=     2740
cpus=4  idle  compute | adapt 10us   | p50=   275.20 us | p99=   606.54 us | mean=   302.13 us | cpu/trap=  285.94 us (warden    9.94 + stub  276.01) | traps/s=     3310
cpus=4  idle  compute | adapt 5us    | p50=   273.33 us | p99=  1077.80 us | mean=   315.94 us | cpu/trap=  290.38 us (warden   11.27 + stub  279.11) | traps/s=     3178
cpus=4  idle  burst   | spin 50us    | p50=   112.44 us | p99=  2822.24 us | mean=   145.80 us | cpu/trap=  134.23 us (warden   49.42 + stub   84.80) | traps/s=     6858
cpus=4  idle  burst   | spin 10us    | p50=    25.34 us | p99=  2783.41 us | mean=    81.00 us | cpu/trap=   72.18 us (warden   15.33 + stub   56.85) | traps/s=    12340
cpus=4  idle  burst   | spin 5us     | p50=    15.95 us | p99=  2783.27 us | mean=    64.65 us | cpu/trap=   62.61 us (warden   10.16 + stub   52.46) | traps/s=    15520
cpus=4  idle  burst   | spin 2us     | p50=    12.66 us | p99=  2705.40 us | mean=    60.49 us | cpu/trap=   56.87 us (warden    7.68 + stub   49.19) | traps/s=    16640
cpus=4  idle  burst   | futex        | p50=    10.17 us | p99=  2791.45 us | mean=    65.78 us | cpu/trap=   56.34 us (warden    5.23 + stub   51.11) | traps/s=    15200
cpus=4  idle  burst   | adapt 50us   | p50=    10.20 us | p99=  2851.83 us | mean=    66.20 us | cpu/trap=   56.41 us (warden    5.30 + stub   51.11) | traps/s=    15200
cpus=4  idle  burst   | adapt 20us   | p50=    10.06 us | p99=  2944.90 us | mean=    78.50 us | cpu/trap=   55.76 us (warden    5.27 + stub   50.49) | traps/s=    12800
cpus=4  idle  burst   | adapt 10us   | p50=    10.14 us | p99=  2825.84 us | mean=    66.86 us | cpu/trap=   55.15 us (warden    5.52 + stub   49.62) | traps/s=    15040
cpus=4  idle  burst   | adapt 5us    | p50=    10.10 us | p99=  2805.87 us | mean=    67.89 us | cpu/trap=   56.57 us (warden    5.48 + stub   51.09) | traps/s=    14722
cpus=4  idle  wblock  | spin 50us    | p50=   114.32 us | p99=  1857.95 us | mean=   170.64 us | cpu/trap=  107.98 us (warden   52.71 + stub   55.27) | traps/s=     4935
cpus=4  idle  wblock  | spin 10us    | p50=    31.22 us | p99=   165.10 us | mean=    41.12 us | cpu/trap=   29.95 us (warden   14.21 + stub   15.74) | traps/s=    13538
cpus=4  idle  wblock  | spin 5us     | p50=    18.36 us | p99=    87.63 us | mean=    28.77 us | cpu/trap=   20.94 us (warden    9.60 + stub   11.34) | traps/s=    15360
cpus=4  idle  wblock  | spin 2us     | p50=    12.79 us | p99=   149.52 us | mean=    25.69 us | cpu/trap=   15.04 us (warden    7.16 + stub    7.88) | traps/s=    16958
cpus=4  idle  wblock  | futex        | p50=     9.63 us | p99=    89.90 us | mean=    18.59 us | cpu/trap=   12.71 us (warden    5.67 + stub    7.04) | traps/s=    19108
cpus=4  idle  wblock  | adapt 50us   | p50=     9.35 us | p99=    39.16 us | mean=    13.36 us | cpu/trap=   11.65 us (warden    5.51 + stub    6.14) | traps/s=    20960
cpus=4  idle  wblock  | adapt 20us   | p50=     9.20 us | p99=    55.72 us | mean=    14.38 us | cpu/trap=   11.40 us (warden    5.21 + stub    6.19) | traps/s=    20160
cpus=4  idle  wblock  | adapt 10us   | p50=     9.43 us | p99=    71.16 us | mean=    19.80 us | cpu/trap=   12.70 us (warden    6.18 + stub    6.52) | traps/s=    18205
cpus=4  idle  wblock  | adapt 5us    | p50=     9.63 us | p99=   766.17 us | mean=    48.47 us | cpu/trap=   12.07 us (warden    5.49 + stub    6.58) | traps/s=    11165
cpus=4  idle  fault   | spin 50us    | p50=   245.21 us | p99=  1133.26 us | mean=   308.08 us | cpu/trap=  244.53 us (warden  114.52 + stub  130.00) | traps/s=     3245
cpus=4  idle  fault   | spin 10us    | p50=    71.84 us | p99=   260.07 us | mean=    87.48 us | cpu/trap=   75.52 us (warden   32.72 + stub   42.80) | traps/s=    11438
cpus=4  idle  fault   | spin 5us     | p50=    45.77 us | p99=   684.16 us | mean=    72.12 us | cpu/trap=   51.80 us (warden   20.70 + stub   31.09) | traps/s=    13855
cpus=4  idle  fault   | spin 2us     | p50=    36.41 us | p99=  1240.57 us | mean=    75.88 us | cpu/trap=   42.59 us (warden   17.22 + stub   25.36) | traps/s=    13188
cpus=4  idle  fault   | futex        | p50=    28.35 us | p99=   576.06 us | mean=    63.35 us | cpu/trap=   35.54 us (warden   13.79 + stub   21.76) | traps/s=    15890
cpus=4  idle  fault   | adapt 50us   | p50=    27.44 us | p99=   108.73 us | mean=    44.80 us | cpu/trap=   31.20 us (warden   11.90 + stub   19.29) | traps/s=    22298
cpus=4  idle  fault   | adapt 20us   | p50=    28.04 us | p99=    73.48 us | mean=    30.40 us | cpu/trap=   29.65 us (warden   11.36 + stub   18.29) | traps/s=    33168
cpus=4  idle  fault   | adapt 10us   | p50=    27.45 us | p99=   120.39 us | mean=    43.40 us | cpu/trap=   30.90 us (warden   11.96 + stub   18.94) | traps/s=    23030
cpus=4  idle  fault   | adapt 5us    | p50=    26.90 us | p99=   129.50 us | mean=    32.59 us | cpu/trap=   30.30 us (warden   11.39 + stub   18.91) | traps/s=    30632
cpus=4  idle  mm      | spin 50us    | p50=     2.92 us | p99=   158.34 us | mean=    24.63 us | cpu/trap=   24.17 us (warden   12.01 + stub   12.16) | traps/s=    40535
cpus=4  idle  mm      | spin 10us    | p50=    31.65 us | p99=    95.74 us | mean=    33.47 us | cpu/trap=   30.59 us (warden   15.03 + stub   15.56) | traps/s=    29828
cpus=4  idle  mm      | spin 5us     | p50=    20.11 us | p99=    88.50 us | mean=    25.69 us | cpu/trap=   20.86 us (warden   10.09 + stub   10.76) | traps/s=    38845
cpus=4  idle  mm      | spin 2us     | p50=    13.80 us | p99=    57.26 us | mean=    24.81 us | cpu/trap=   15.66 us (warden    6.66 + stub    8.99) | traps/s=    40218
cpus=4  idle  mm      | futex        | p50=    11.04 us | p99=   170.46 us | mean=    23.63 us | cpu/trap=   12.85 us (warden    5.34 + stub    7.51) | traps/s=    42225
cpus=4  idle  mm      | adapt 50us   | p50=    10.35 us | p99=    55.85 us | mean=    17.90 us | cpu/trap=   12.07 us (warden    5.05 + stub    7.02) | traps/s=    55728
cpus=4  idle  mm      | adapt 20us   | p50=    10.41 us | p99=    59.19 us | mean=    14.88 us | cpu/trap=   11.47 us (warden    4.87 + stub    6.61) | traps/s=    67005
cpus=4  idle  mm      | adapt 10us   | p50=    10.04 us | p99=    51.22 us | mean=    13.71 us | cpu/trap=   11.57 us (warden    4.92 + stub    6.65) | traps/s=    72672
cpus=4  idle  mm      | adapt 5us    | p50=    10.85 us | p99=    72.52 us | mean=    16.82 us | cpu/trap=   12.10 us (warden    5.04 + stub    7.06) | traps/s=    59272
cpus=4  split tight   | spin 50us    | p50=     2.19 us | p99=    18.52 us | mean=     6.78 us | cpu/trap=    5.70 us (warden    2.86 + stub    2.84) | traps/s=   145250
cpus=4  split tight   | spin 10us    | p50=     2.06 us | p99=    27.38 us | mean=     8.56 us | cpu/trap=    5.48 us (warden    2.74 + stub    2.74) | traps/s=   116982
cpus=4  split tight   | spin 5us     | p50=     1.99 us | p99=    26.99 us | mean=    14.68 us | cpu/trap=    5.11 us (warden    2.56 + stub    2.55) | traps/s=    68652
cpus=4  split tight   | spin 2us     | p50=     2.27 us | p99=  2843.89 us | mean=    70.28 us | cpu/trap=   21.13 us (warden   10.45 + stub   10.67) | traps/s=    14328
cpus=4  split tight   | futex        | p50=    16.64 us | p99=  2537.10 us | mean=    94.06 us | cpu/trap=   32.45 us (warden   15.27 + stub   17.18) | traps/s=    10730
cpus=4  split tight   | adapt 50us   | p50=     2.62 us | p99=    18.50 us | mean=     8.76 us | cpu/trap=    6.15 us (warden    3.06 + stub    3.09) | traps/s=   113638
cpus=4  split tight   | adapt 20us   | p50=     2.10 us | p99=    17.25 us | mean=     8.73 us | cpu/trap=    5.16 us (warden    2.57 + stub    2.59) | traps/s=   114728
cpus=4  split tight   | adapt 10us   | p50=     2.50 us | p99=    28.58 us | mean=     8.02 us | cpu/trap=    6.37 us (warden    3.16 + stub    3.21) | traps/s=   125128
cpus=4  split tight   | adapt 5us    | p50=    24.03 us | p99=  3908.49 us | mean=   133.18 us | cpu/trap=   39.44 us (warden   19.58 + stub   19.86) | traps/s=     7522
cpus=4  split burst   | spin 50us    | p50=     2.13 us | p99=  2846.23 us | mean=    73.63 us | cpu/trap=   50.50 us (warden    4.30 + stub   46.20) | traps/s=    13600
cpus=4  split burst   | spin 10us    | p50=     2.58 us | p99=  3028.54 us | mean=    83.25 us | cpu/trap=   51.71 us (warden    4.58 + stub   47.13) | traps/s=    12128
cpus=4  split burst   | spin 5us     | p50=     2.13 us | p99=  2782.08 us | mean=    65.39 us | cpu/trap=   52.24 us (warden    3.72 + stub   48.51) | traps/s=    15315
cpus=4  split burst   | spin 2us     | p50=    19.34 us | p99=  3461.94 us | mean=   130.55 us | cpu/trap=   79.51 us (warden   18.07 + stub   61.44) | traps/s=     7665
cpus=4  split burst   | futex        | p50=    23.67 us | p99=  3791.36 us | mean=   151.19 us | cpu/trap=   80.58 us (warden   19.17 + stub   61.41) | traps/s=     6648
cpus=4  split burst   | adapt 50us   | p50=     2.08 us | p99=  3076.42 us | mean=   101.59 us | cpu/trap=   50.96 us (warden    4.69 + stub   46.27) | traps/s=     9925
cpus=4  split burst   | adapt 20us   | p50=     2.48 us | p99=  2817.12 us | mean=    72.56 us | cpu/trap=   53.00 us (warden    5.43 + stub   47.58) | traps/s=    13910
cpus=4  split burst   | adapt 10us   | p50=     2.15 us | p99=  4010.64 us | mean=   112.91 us | cpu/trap=   57.32 us (warden    8.01 + stub   49.31) | traps/s=     8852
cpus=4  split burst   | adapt 5us    | p50=    24.46 us | p99=  4497.83 us | mean=   171.01 us | cpu/trap=   80.46 us (warden   17.15 + stub   63.31) | traps/s=     5850
cpus=4  split mm      | spin 50us    | p50=     2.98 us | p99=    14.51 us | mean=    10.14 us | cpu/trap=    6.88 us (warden    3.42 + stub    3.46) | traps/s=    98278
cpus=4  split mm      | spin 10us    | p50=     2.92 us | p99=    33.64 us | mean=    15.22 us | cpu/trap=    7.10 us (warden    3.54 + stub    3.56) | traps/s=    65528
cpus=4  split mm      | spin 5us     | p50=     2.83 us | p99=    41.08 us | mean=    12.17 us | cpu/trap=    7.61 us (warden    3.80 + stub    3.82) | traps/s=    81940
cpus=4  split mm      | spin 2us     | p50=    19.70 us | p99=  3050.58 us | mean=    93.75 us | cpu/trap=   37.26 us (warden   17.81 + stub   19.45) | traps/s=    10660
cpus=4  split mm      | futex        | p50=    22.87 us | p99=  1385.19 us | mean=    66.70 us | cpu/trap=   37.21 us (warden   17.10 + stub   20.11) | traps/s=    14988
cpus=4  split mm      | adapt 50us   | p50=     2.98 us | p99=    22.83 us | mean=    11.25 us | cpu/trap=    7.16 us (warden    3.60 + stub    3.56) | traps/s=    88748
cpus=4  split mm      | adapt 20us   | p50=     2.92 us | p99=    66.99 us | mean=    27.81 us | cpu/trap=    7.79 us (warden    3.86 + stub    3.93) | traps/s=    35892
cpus=4  split mm      | adapt 10us   | p50=     2.77 us | p99=    39.59 us | mean=    21.51 us | cpu/trap=    7.26 us (warden    3.60 + stub    3.66) | traps/s=    46722
cpus=4  split mm      | adapt 5us    | p50=    25.11 us | p99=  6852.14 us | mean=   217.46 us | cpu/trap=   42.21 us (warden   20.46 + stub   21.74) | traps/s=     4598
cpus=4  burn  tight   | spin 50us    | p50=   120.81 us | p99= 14155.20 us | mean=   999.60 us | cpu/trap=  126.91 us (warden   61.95 + stub   64.96) | traps/s=     1005
cpus=4  burn  tight   | spin 10us    | p50=    34.73 us | p99=  6891.20 us | mean=   287.19 us | cpu/trap=   39.91 us (warden   19.18 + stub   20.73) | traps/s=     3515
cpus=4  burn  tight   | spin 5us     | p50=    18.91 us | p99=    57.15 us | mean=    25.09 us | cpu/trap=   19.05 us (warden    9.32 + stub    9.74) | traps/s=    39765
cpus=4  burn  tight   | spin 2us     | p50=    12.07 us | p99=    40.94 us | mean=    16.18 us | cpu/trap=   13.32 us (warden    6.43 + stub    6.89) | traps/s=    61605
cpus=4  burn  tight   | futex        | p50=     9.69 us | p99=    41.57 us | mean=    16.69 us | cpu/trap=   11.19 us (warden    4.90 + stub    6.29) | traps/s=    59722
cpus=4  burn  tight   | adapt 50us   | p50=    13.00 us | p99=   316.64 us | mean=    61.61 us | cpu/trap=   13.89 us (warden    6.09 + stub    7.80) | traps/s=    16215
cpus=4  burn  tight   | adapt 20us   | p50=    13.07 us | p99=   900.99 us | mean=    72.26 us | cpu/trap=   13.47 us (warden    6.23 + stub    7.24) | traps/s=    13828
cpus=4  burn  tight   | adapt 10us   | p50=     9.94 us | p99=    66.14 us | mean=    28.49 us | cpu/trap=   12.42 us (warden    5.24 + stub    7.18) | traps/s=    35035
cpus=4  burn  tight   | adapt 5us    | p50=     9.61 us | p99=    39.19 us | mean=    30.25 us | cpu/trap=   11.62 us (warden    5.17 + stub    6.45) | traps/s=    33408
cpus=4  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    24.72 us | cpu/trap=    6.57 us (children rusage minus a noop run)
cpus=4  pack  tight   | spin 50us    | p50=     2.29 us | p99=  1443.21 us | mean=   244.84 us | cpu/trap=   57.61 us (warden   28.36 + stub   29.25) | traps/s=    32698
cpus=4  pack  tight   | spin 10us    | p50=   126.86 us | p99=  1291.85 us | mean=   161.27 us | cpu/trap=   33.71 us (warden   16.07 + stub   17.63) | traps/s=    49625
cpus=4  pack  tight   | spin 5us     | p50=    62.20 us | p99=   348.67 us | mean=    97.12 us | cpu/trap=   23.58 us (warden   10.96 + stub   12.62) | traps/s=    82342
cpus=4  pack  tight   | spin 2us     | p50=    13.72 us | p99=   180.00 us | mean=    37.72 us | cpu/trap=   14.76 us (warden    6.94 + stub    7.83) | traps/s=   212002
cpus=4  pack  tight   | futex        | p50=    12.68 us | p99=   318.00 us | mean=    66.02 us | cpu/trap=   12.08 us (warden    5.24 + stub    6.84) | traps/s=   121162
cpus=4  pack  tight   | adapt 50us   | p50=    32.31 us | p99=   152.47 us | mean=    38.41 us | cpu/trap=   12.69 us (warden    5.43 + stub    7.26) | traps/s=   208015
cpus=4  pack  tight   | adapt 20us   | p50=    18.39 us | p99=   131.58 us | mean=    36.34 us | cpu/trap=   11.95 us (warden    5.20 + stub    6.75) | traps/s=   219845
cpus=4  pack  tight   | adapt 10us   | p50=    66.55 us | p99=   266.52 us | mean=    75.78 us | cpu/trap=   13.47 us (warden    5.70 + stub    7.77) | traps/s=   105595
cpus=4  pack  tight   | adapt 5us    | p50=    12.20 us | p99=   142.00 us | mean=    31.29 us | cpu/trap=   11.82 us (warden    5.15 + stub    6.66) | traps/s=   255305
cpus=4  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    79.24 us | cpu/trap=   25.07 us (children rusage minus a noop run)
cpus=4  done | loadavg 120.27 122.86 117.65
--- 32 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=32 idle  tight   | spin 50us    | p50=     2.12 us | p99=  1959.22 us | mean=    73.90 us | cpu/trap=   29.61 us (warden   14.39 + stub   15.22) | traps/s=    13522
cpus=32 idle  tight   | spin 10us    | p50=    30.58 us | p99=   174.48 us | mean=    42.89 us | cpu/trap=   27.80 us (warden   13.57 + stub   14.23) | traps/s=    23285
cpus=32 idle  tight   | spin 5us     | p50=    16.13 us | p99=    49.50 us | mean=    20.60 us | cpu/trap=   17.35 us (warden    8.25 + stub    9.10) | traps/s=    48425
cpus=32 idle  tight   | spin 2us     | p50=    12.51 us | p99=    45.65 us | mean=    14.64 us | cpu/trap=   14.01 us (warden    6.78 + stub    7.23) | traps/s=    68055
cpus=32 idle  tight   | futex        | p50=     9.11 us | p99=    58.67 us | mean=    26.62 us | cpu/trap=   10.32 us (warden    4.52 + stub    5.80) | traps/s=    37818
cpus=32 idle  tight   | adapt 50us   | p50=    10.65 us | p99=   114.83 us | mean=    47.59 us | cpu/trap=   13.37 us (warden    5.94 + stub    7.43) | traps/s=    21198
cpus=32 idle  tight   | adapt 20us   | p50=     9.00 us | p99=    38.63 us | mean=    16.78 us | cpu/trap=   10.33 us (warden    4.65 + stub    5.68) | traps/s=    59490
cpus=32 idle  tight   | adapt 10us   | p50=     9.15 us | p99=    49.54 us | mean=    15.57 us | cpu/trap=   10.52 us (warden    4.72 + stub    5.80) | traps/s=    63992
cpus=32 idle  tight   | adapt 5us    | p50=    10.04 us | p99=   132.10 us | mean=    69.29 us | cpu/trap=   12.03 us (warden    5.40 + stub    6.63) | traps/s=    14850
cpus=32 idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    70.67 us | cpu/trap=   23.05 us (children rusage minus a noop run)
cpus=32 idle  compute | spin 50us    | p50=   323.29 us | p99=  2271.73 us | mean=   389.69 us | cpu/trap=  339.12 us (warden   61.00 + stub  278.12) | traps/s=     2568
cpus=32 idle  compute | spin 10us    | p50=   329.59 us | p99= 13916.53 us | mean=  1465.30 us | cpu/trap=  333.73 us (warden   26.43 + stub  307.30) | traps/s=      682
cpus=32 idle  compute | spin 5us     | p50=   292.56 us | p99=  9994.29 us | mean=   824.61 us | cpu/trap=  313.44 us (warden   19.30 + stub  294.13) | traps/s=     1218
cpus=32 idle  compute | spin 2us     | p50=   281.59 us | p99=  8422.61 us | mean=   800.12 us | cpu/trap=  292.77 us (warden   14.96 + stub  277.81) | traps/s=     1262
cpus=32 idle  compute | futex        | p50=   280.82 us | p99=  6491.52 us | mean=   693.40 us | cpu/trap=  302.96 us (warden   11.27 + stub  291.69) | traps/s=     1448
cpus=32 idle  compute | adapt 50us   | p50=   295.80 us | p99=  4563.58 us | mean=   529.70 us | cpu/trap=  308.70 us (warden   11.30 + stub  297.40) | traps/s=     1898
cpus=32 idle  compute | adapt 20us   | p50=   286.82 us | p99=  4072.06 us | mean=   365.27 us | cpu/trap=  297.24 us (warden   10.81 + stub  286.44) | traps/s=     2738
cpus=32 idle  compute | adapt 10us   | p50=   283.81 us | p99=  1574.05 us | mean=   363.04 us | cpu/trap=  300.36 us (warden   10.63 + stub  289.73) | traps/s=     2755
cpus=32 idle  compute | adapt 5us    | p50=   291.57 us | p99=  1584.66 us | mean=   354.98 us | cpu/trap=  301.65 us (warden   11.12 + stub  290.53) | traps/s=     2830
cpus=32 idle  burst   | spin 50us    | p50=   111.93 us | p99=  2820.82 us | mean=   140.79 us | cpu/trap=  124.11 us (warden   43.34 + stub   80.77) | traps/s=     7100
cpus=32 idle  burst   | spin 10us    | p50=    21.15 us | p99=  2852.44 us | mean=    75.45 us | cpu/trap=   69.51 us (warden   15.05 + stub   54.47) | traps/s=    13280
cpus=32 idle  burst   | spin 5us     | p50=    15.82 us | p99=  3047.74 us | mean=    98.60 us | cpu/trap=   62.77 us (warden   11.09 + stub   51.68) | traps/s=    10365
cpus=32 idle  burst   | spin 2us     | p50=    12.67 us | p99=  2837.64 us | mean=    62.09 us | cpu/trap=   59.08 us (warden    7.36 + stub   51.72) | traps/s=    16160
cpus=32 idle  burst   | futex        | p50=    10.27 us | p99=  2933.39 us | mean=    69.63 us | cpu/trap=   58.09 us (warden    5.35 + stub   52.74) | traps/s=    14350
cpus=32 idle  burst   | adapt 50us   | p50=    10.73 us | p99=  3317.72 us | mean=    97.44 us | cpu/trap=   58.01 us (warden    6.12 + stub   51.89) | traps/s=    10462
cpus=32 idle  burst   | adapt 20us   | p50=    10.24 us | p99=  6586.44 us | mean=   134.15 us | cpu/trap=   57.29 us (warden    5.90 + stub   51.39) | traps/s=     7520
cpus=32 idle  burst   | adapt 10us   | p50=    10.06 us | p99=  2819.31 us | mean=    63.81 us | cpu/trap=   56.70 us (warden    5.44 + stub   51.26) | traps/s=    15680
cpus=32 idle  burst   | adapt 5us    | p50=    10.29 us | p99=  2707.96 us | mean=    67.51 us | cpu/trap=   55.22 us (warden    5.42 + stub   49.79) | traps/s=    14880
cpus=32 idle  wblock  | spin 50us    | p50=   113.35 us | p99=  1176.89 us | mean=   138.79 us | cpu/trap=   94.05 us (warden   46.78 + stub   47.27) | traps/s=     5775
cpus=32 idle  wblock  | spin 10us    | p50=    30.77 us | p99=   122.32 us | mean=    37.25 us | cpu/trap=   29.66 us (warden   14.79 + stub   14.87) | traps/s=    13720
cpus=32 idle  wblock  | spin 5us     | p50=    19.35 us | p99=   203.03 us | mean=    29.88 us | cpu/trap=   21.94 us (warden   10.98 + stub   10.96) | traps/s=    15248
cpus=32 idle  wblock  | spin 2us     | p50=    14.12 us | p99=   283.50 us | mean=    33.70 us | cpu/trap=   17.37 us (warden    7.62 + stub    9.75) | traps/s=    14262
cpus=32 idle  wblock  | futex        | p50=    10.52 us | p99=   829.40 us | mean=    38.92 us | cpu/trap=   13.23 us (warden    6.04 + stub    7.20) | traps/s=    12510
cpus=32 idle  wblock  | adapt 50us   | p50=    10.24 us | p99=    82.08 us | mean=    29.21 us | cpu/trap=   12.74 us (warden    5.69 + stub    7.06) | traps/s=    14765
cpus=32 idle  wblock  | adapt 20us   | p50=    10.61 us | p99=   178.87 us | mean=    30.93 us | cpu/trap=   14.17 us (warden    6.37 + stub    7.80) | traps/s=    14720
cpus=32 idle  wblock  | adapt 10us   | p50=    11.68 us | p99=   132.50 us | mean=    49.82 us | cpu/trap=   14.24 us (warden    6.33 + stub    7.91) | traps/s=     8310
cpus=32 idle  wblock  | adapt 5us    | p50=    14.64 us | p99=   858.78 us | mean=    69.52 us | cpu/trap=   17.08 us (warden    7.92 + stub    9.16) | traps/s=     7980
cpus=32 idle  fault   | spin 50us    | p50=   246.47 us | p99=  3147.58 us | mean=   326.98 us | cpu/trap=  236.00 us (warden  104.36 + stub  131.64) | traps/s=     3075
cpus=32 idle  fault   | spin 10us    | p50=    73.37 us | p99=  4976.23 us | mean=   288.35 us | cpu/trap=   84.15 us (warden   37.42 + stub   46.73) | traps/s=     3468
cpus=32 idle  fault   | spin 5us     | p50=    47.61 us | p99=   406.03 us | mean=    73.15 us | cpu/trap=   50.69 us (warden   19.82 + stub   30.87) | traps/s=    13660
cpus=32 idle  fault   | spin 2us     | p50=    38.30 us | p99=  3982.20 us | mean=   146.01 us | cpu/trap=   41.65 us (warden   16.33 + stub   25.33) | traps/s=     6938
cpus=32 idle  fault   | futex        | p50=    29.39 us | p99=  2180.85 us | mean=   119.40 us | cpu/trap=   33.31 us (warden   12.39 + stub   20.91) | traps/s=     8452
cpus=32 idle  fault   | adapt 50us   | p50=    29.50 us | p99=  2354.48 us | mean=    82.56 us | cpu/trap=   32.79 us (warden   12.14 + stub   20.65) | traps/s=    12105
cpus=32 idle  fault   | adapt 20us   | p50=    27.81 us | p99=    84.93 us | mean=    32.84 us | cpu/trap=   30.26 us (warden   11.32 + stub   18.94) | traps/s=    30402
cpus=32 idle  fault   | adapt 10us   | p50=    27.23 us | p99=   165.43 us | mean=    52.46 us | cpu/trap=   30.14 us (warden   11.09 + stub   19.05) | traps/s=    19885
cpus=32 idle  fault   | adapt 5us    | p50=    27.78 us | p99=   487.82 us | mean=    56.19 us | cpu/trap=   31.08 us (warden   11.80 + stub   19.28) | traps/s=    17762
cpus=32 idle  mm      | spin 50us    | p50=   112.08 us | p99=  2352.51 us | mean=   136.04 us | cpu/trap=   71.74 us (warden   35.86 + stub   35.88) | traps/s=     7348
cpus=32 idle  mm      | spin 10us    | p50=    38.26 us | p99=  8725.76 us | mean=   321.32 us | cpu/trap=   41.84 us (warden   19.38 + stub   22.46) | traps/s=     3122
cpus=32 idle  mm      | spin 5us     | p50=    27.02 us | p99=  2722.39 us | mean=   117.55 us | cpu/trap=   28.37 us (warden   12.39 + stub   15.98) | traps/s=     8530
cpus=32 idle  mm      | spin 2us     | p50=    18.17 us | p99=   672.00 us | mean=    61.85 us | cpu/trap=   18.62 us (warden    8.17 + stub   10.45) | traps/s=    16225
cpus=32 idle  mm      | futex        | p50=    11.89 us | p99=    57.93 us | mean=    50.36 us | cpu/trap=   14.09 us (warden    5.95 + stub    8.14) | traps/s=    20425
cpus=32 idle  mm      | adapt 50us   | p50=    14.31 us | p99=   117.33 us | mean=    46.09 us | cpu/trap=   15.21 us (warden    6.23 + stub    8.98) | traps/s=    21735
cpus=32 idle  mm      | adapt 20us   | p50=    10.90 us | p99=    51.18 us | mean=    19.00 us | cpu/trap=   12.62 us (warden    5.28 + stub    7.34) | traps/s=    52482
cpus=32 idle  mm      | adapt 10us   | p50=    10.52 us | p99=    45.20 us | mean=    15.57 us | cpu/trap=   12.09 us (warden    5.15 + stub    6.94) | traps/s=    64005
cpus=32 idle  mm      | adapt 5us    | p50=    10.97 us | p99=   106.92 us | mean=    21.67 us | cpu/trap=   13.19 us (warden    5.47 + stub    7.72) | traps/s=    46010
cpus=32 split tight   | spin 50us    | p50=     2.29 us | p99=    20.20 us | mean=    12.97 us | cpu/trap=    5.79 us (warden    2.90 + stub    2.89) | traps/s=    77178
cpus=32 split tight   | spin 10us    | p50=     2.46 us | p99=    58.54 us | mean=    34.42 us | cpu/trap=    6.50 us (warden    3.29 + stub    3.21) | traps/s=    29130
cpus=32 split tight   | spin 5us     | p50=     2.50 us | p99=   205.53 us | mean=    51.66 us | cpu/trap=    7.77 us (warden    3.76 + stub    4.01) | traps/s=    20525
cpus=32 split tight   | spin 2us     | p50=    17.79 us | p99=  5803.19 us | mean=   194.87 us | cpu/trap=   28.84 us (warden   14.45 + stub   14.39) | traps/s=     5165
cpus=32 split tight   | futex        | p50=    55.22 us | p99=  3667.55 us | mean=   232.29 us | cpu/trap=   47.43 us (warden   22.62 + stub   24.81) | traps/s=     4342
cpus=32 split tight   | adapt 50us   | p50=     2.30 us | p99=    30.08 us | mean=    14.29 us | cpu/trap=    6.20 us (warden    3.13 + stub    3.07) | traps/s=    70482
cpus=32 split tight   | adapt 20us   | p50=     2.23 us | p99=    30.15 us | mean=    11.26 us | cpu/trap=    5.82 us (warden    2.95 + stub    2.87) | traps/s=    88495
cpus=32 split tight   | adapt 10us   | p50=     2.69 us | p99=    37.72 us | mean=    11.59 us | cpu/trap=    6.95 us (warden    3.49 + stub    3.45) | traps/s=    86010
cpus=32 split tight   | adapt 5us    | p50=    50.05 us | p99=   671.23 us | mean=    80.31 us | cpu/trap=   52.35 us (warden   20.85 + stub   31.49) | traps/s=    12438
cpus=32 split burst   | spin 50us    | p50=     2.41 us | p99=  2913.62 us | mean=    61.67 us | cpu/trap=   53.47 us (warden    4.25 + stub   49.22) | traps/s=    16320
cpus=32 split burst   | spin 10us    | p50=     2.44 us | p99=  2913.33 us | mean=    65.96 us | cpu/trap=   53.93 us (warden    4.72 + stub   49.21) | traps/s=    15232
cpus=32 split burst   | spin 5us     | p50=     2.54 us | p99=  3072.23 us | mean=    96.23 us | cpu/trap=   70.95 us (warden   13.36 + stub   57.59) | traps/s=    10385
cpus=32 split burst   | spin 2us     | p50=    24.82 us | p99=  3201.23 us | mean=   125.72 us | cpu/trap=   92.29 us (warden   22.65 + stub   69.64) | traps/s=     7950
cpus=32 split burst   | futex        | p50=    22.35 us | p99=  5136.57 us | mean=   192.45 us | cpu/trap=   82.22 us (warden   17.57 + stub   64.65) | traps/s=     5208
cpus=32 split burst   | adapt 50us   | p50=     2.48 us | p99=  3165.45 us | mean=    89.02 us | cpu/trap=   57.16 us (warden    5.92 + stub   51.24) | traps/s=    11362
cpus=32 split burst   | adapt 20us   | p50=     2.71 us | p99=  3241.43 us | mean=   125.56 us | cpu/trap=   63.62 us (warden   10.14 + stub   53.48) | traps/s=     7960
cpus=32 split burst   | adapt 10us   | p50=    26.13 us | p99=  6252.50 us | mean=   284.85 us | cpu/trap=   85.63 us (warden   20.00 + stub   65.63) | traps/s=     3522
cpus=32 split burst   | adapt 5us    | p50=    25.30 us | p99=  7620.67 us | mean=   272.45 us | cpu/trap=   76.59 us (warden   15.14 + stub   61.44) | traps/s=     3680
cpus=32 split mm      | spin 50us    | p50=     2.85 us | p99=    20.41 us | mean=    23.12 us | cpu/trap=    7.02 us (warden    3.48 + stub    3.54) | traps/s=    45102
cpus=32 split mm      | spin 10us    | p50=     2.87 us | p99=    64.83 us | mean=    14.34 us | cpu/trap=    7.95 us (warden    3.87 + stub    4.08) | traps/s=    69560
cpus=32 split mm      | spin 5us     | p50=     2.87 us | p99=   130.37 us | mean=    18.76 us | cpu/trap=   12.31 us (warden    5.66 + stub    6.65) | traps/s=    53162
cpus=32 split mm      | spin 2us     | p50=    19.80 us | p99=  2256.39 us | mean=    73.39 us | cpu/trap=   36.64 us (warden   17.52 + stub   19.12) | traps/s=    13642
cpus=32 split mm      | futex        | p50=    29.39 us | p99=  3587.38 us | mean=   124.98 us | cpu/trap=   40.34 us (warden   19.34 + stub   20.99) | traps/s=     7998
cpus=32 split mm      | adapt 50us   | p50=     2.79 us | p99=    16.15 us | mean=     6.93 us | cpu/trap=    6.54 us (warden    3.26 + stub    3.28) | traps/s=   143878
cpus=32 split mm      | adapt 20us   | p50=     3.02 us | p99=    25.28 us | mean=     6.27 us | cpu/trap=    7.31 us (warden    3.56 + stub    3.75) | traps/s=   158550
cpus=32 split mm      | adapt 10us   | p50=     2.77 us | p99=    56.97 us | mean=     8.40 us | cpu/trap=    8.00 us (warden    3.79 + stub    4.21) | traps/s=   118720
cpus=32 split mm      | adapt 5us    | p50=    25.21 us | p99=  3000.59 us | mean=    98.02 us | cpu/trap=   40.61 us (warden   19.25 + stub   21.36) | traps/s=    10298
cpus=32 burn  tight   | spin 50us    | p50=   116.56 us | p99= 23227.63 us | mean=   917.40 us | cpu/trap=  106.70 us (warden   52.16 + stub   54.54) | traps/s=     1115
cpus=32 burn  tight   | spin 10us    | p50=    31.09 us | p99=   200.24 us | mean=    99.04 us | cpu/trap=   30.90 us (warden   15.06 + stub   15.84) | traps/s=    10128
cpus=32 burn  tight   | spin 5us     | p50=    24.02 us | p99=  6794.98 us | mean=   203.10 us | cpu/trap=   26.58 us (warden   12.49 + stub   14.08) | traps/s=     4922
cpus=32 burn  tight   | spin 2us     | p50=    17.38 us | p99=  2291.66 us | mean=   120.27 us | cpu/trap=   17.72 us (warden    8.26 + stub    9.46) | traps/s=     8575
cpus=32 burn  tight   | futex        | p50=     8.53 us | p99=    27.75 us | mean=    14.19 us | cpu/trap=    9.43 us (warden    4.25 + stub    5.18) | traps/s=    70125
cpus=32 burn  tight   | adapt 50us   | p50=    12.66 us | p99=  1880.61 us | mean=   130.58 us | cpu/trap=   13.36 us (warden    6.14 + stub    7.22) | traps/s=     7655
cpus=32 burn  tight   | adapt 20us   | p50=    13.30 us | p99=  4024.19 us | mean=   173.49 us | cpu/trap=   14.77 us (warden    6.64 + stub    8.13) | traps/s=     6002
cpus=32 burn  tight   | adapt 10us   | p50=     9.19 us | p99=    48.70 us | mean=    23.08 us | cpu/trap=   10.61 us (warden    4.70 + stub    5.91) | traps/s=    43395
cpus=32 burn  tight   | adapt 5us    | p50=    12.37 us | p99=  3066.99 us | mean=   122.55 us | cpu/trap=   13.28 us (warden    5.91 + stub    7.37) | traps/s=     8272
cpus=32 burn  tight   | runsc        | p50=        - us | p99=        - us | mean=   122.03 us | cpu/trap=   19.95 us (children rusage minus a noop run)
cpus=32 pack  tight   | spin 50us    | p50=     3.13 us | p99=  7042.90 us | mean=   474.64 us | cpu/trap=   58.29 us (warden   28.90 + stub   29.39) | traps/s=   135978
cpus=32 pack  tight   | spin 10us    | p50=    63.61 us | p99=  4471.04 us | mean=   282.74 us | cpu/trap=   33.90 us (warden   16.37 + stub   17.54) | traps/s=   227462
cpus=32 pack  tight   | spin 5us     | p50=   137.09 us | p99=  4414.70 us | mean=   285.02 us | cpu/trap=   26.19 us (warden   12.18 + stub   14.01) | traps/s=   225242
cpus=32 pack  tight   | spin 2us     | p50=    53.23 us | p99=  3682.22 us | mean=   196.13 us | cpu/trap=   18.20 us (warden    8.24 + stub    9.96) | traps/s=   327630
cpus=32 pack  tight   | futex        | p50=    39.03 us | p99=  2859.87 us | mean=   129.59 us | cpu/trap=   13.39 us (warden    5.74 + stub    7.64) | traps/s=   496488
cpus=32 pack  tight   | adapt 50us   | p50=    22.91 us | p99=  1737.02 us | mean=   115.40 us | cpu/trap=   13.06 us (warden    5.69 + stub    7.36) | traps/s=   556328
cpus=32 pack  tight   | adapt 20us   | p50=    42.12 us | p99=  3061.89 us | mean=   126.45 us | cpu/trap=   13.20 us (warden    5.69 + stub    7.51) | traps/s=   508342
cpus=32 pack  tight   | adapt 10us   | p50=    26.01 us | p99=  1560.68 us | mean=    92.84 us | cpu/trap=   12.87 us (warden    5.58 + stub    7.29) | traps/s=   690848
cpus=32 pack  tight   | adapt 5us    | p50=    46.85 us | p99=  2487.50 us | mean=   116.27 us | cpu/trap=   13.66 us (warden    5.85 + stub    7.82) | traps/s=   552045
cpus=32 pack  tight   | runsc        | p50=        - us | p99=        - us | mean=   165.60 us | cpu/trap=   28.47 us (children rusage minus a noop run)
cpus=32 done | loadavg 133.54 125.28 118.78
```

</details>
