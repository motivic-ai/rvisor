# `rvisor-kernel-platform` Benchmarks

Recorded per Issue #51 and root `AGENTS.md` to document reproducible latency/throughput measurements and the implementation decisions they drove for `LinuxHost`, the arm64 Linux `PtracePlatform` (Package R3), the arm64 Linux `SeccompTrapPlatform` (Package K3), the arm64 three-column guest scoreboard and dirty-page scans, and the arm64 and x86-64 vDSOs (Package K5). The x86-64 sections start at "Linux Dirty-Page Scanning".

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

## Arm64 Three-Column Guest Scoreboard (`runsc_scoreboard`)

The same freestanding static ELF64 (`benches/guests/scoreboard_guest.c`, 4,008 bytes on arm64) runs natively, under `runsc` when installed, and on each rvisor `Platform` backend through the minimal 6-syscall runner in `benches/runsc_scoreboard.rs` (not full `rvisor-warden`). Workloads: `syscall` (500 warmup + 20,000 `getpid`), `writeio` (500 warmup + 20,000 16-byte `write(2, ...)`; native and `runsc` send fd 2 to `/dev/null`, the rvisor runner discards it), `pagefault` (one store to each of 1,024 4 KiB pages of a fresh 4 MiB anonymous `mmap`; rvisor runs it lazily, one platform `#PF` per page, and eagerly, the whole backing mapped at `mmap`). The guest's `noop` start-up workload is not timed here; `cargo xtask bench runtime` in `rvisor-bench` times start-up with the full warden.

### Environment

- **Host hardware:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS `25.1.0`
- **Container:** Docker Desktop `rvisor-dev:arm64` (`--platform linux/arm64`, default Docker seccomp profile; no `--unconfined` or `--privileged`)
- **Guest Linux kernel:** `Linux 6.12.54-linuxkit #1 SMP aarch64` (11 vCPUs, 7.7 GiB RAM, 4 KiB pages, `transparent_hugepage/enabled = [always]`, no `/dev/kvm`, no `CONFIG_USERFAULTFD`, no `runsc`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (optimised)
- **Measured commit:** `6473f15` (branch `platform-arm64-scoreboard`); `runsc_scoreboard` x5 then `dirty_pages` x5, back to back in one container
- **Load:** VM `loadavg` (1 min) rose from 0.74 before run 1 to 3.58 by the `dirty_pages` runs: other agents share this Docker VM and were building. No core pinning.

### Reproducible Command

```sh
docker run --rm --init --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  timeout 600 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
```

On native arm64 Linux drop the `docker run ...` prefix.

### Five-Run Summary (`6473f15`, median and min–max)

| Row | `getpid` ns | `writeio` ns | lazy `#PF` µs/page | eager `mmap` µs/page |
|---|---:|---:|---:|---:|
| **native Linux** | **197.5** (196.2–203.3) | **222.0** (219.2–223.8) | **0.110** (0.080–0.435) native touch | — |
| **`runsc`** | empty: `runsc` not installed in this VM | empty | empty | empty |
| **rvisor `SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **1,203.8** (1,192.3–1,344.5) | **1,202.8** (1,174.2–1,309.2) | **6.311** (6.065–16.809) | **1.039** (0.860–2.664) |
| **rvisor `SeccompTrapPlatform` (`spin_ns = 0`)** | **37,705** (26,664–50,355) | **35,320** (15,675–38,179) | **82.89** (65.16–180.65) | **1.559** (0.937–24.071) |
| **rvisor `KvmPlatform`** | empty: no arm64 `KvmPlatform` yet (and no `/dev/kvm` here) | empty | empty | empty |
| **rvisor `PtracePlatform`** | **102,273** (49,976–118,865) | **118,443** (101,679–145,680) | **197.73** (155.03–316.39) | **1.067** (0.909–19.586) |

Every run exited 0 and reported `faults=1024` lazy and `faults=0` eager for every backend.

### Decisions and Readings

1. **Default `spin_ns = 50_000` stands.** Spin beats pure futex on `getpid` by about 31x at the medians (1.20 µs vs 37.7 µs) and on lazy faults by about 13x (6.3 µs vs 82.9 µs); the spreads do not overlap. This agrees with the K3 `trap_cost` decision above.
2. **`writeio` is indistinguishable from `getpid` within the spread on every rvisor backend** (spin: 1,202.8 vs 1,203.8 ns medians). The runner discards fd 2, so this row measures the trap plus a guest-buffer bounds check, not a host write; native `writeio` is 222 ns vs 198 ns `getpid`.
3. **Eager anonymous `mmap` beats lazy 4 KiB demand faults on every arm64 backend, with non-overlapping spreads** (spin 1.04 vs 6.31 µs/page, futex 1.56 vs 82.9, ptrace 1.07 vs 198 at the medians). Run 5 had eager outliers (24.1 µs futex, 19.6 µs ptrace) under rising VM load, still below every lazy sample of the same backend. This repeats the x86-64 reading below for `rvisor-kernel-mm`'s anonymous mapping policy on non-KVM platforms; nothing here decides that policy for the kernel swath.
4. **Native page-fault touch (0.08–0.44 µs/page) benefits from `THP = always`** on this VM: 2 MiB of the 4 MiB mapping can fault as one huge page, so the native column is not a 4 KiB-fault baseline. The rvisor rows fault on `memfd` backings (`LinuxHost::alloc_backing`), which `transparent_hugepage/enabled` does not govern (shmem THP follows `shmem_enabled`, not recorded here).
5. **`spin_ns = 0` and `PtracePlatform` spreads are wide** (`getpid` 26.7–50.4 µs and 50.0–118.9 µs): both sleep in the host scheduler on every trap, so VM load moves them. Only medians with spreads are reported; no `runsc` comparison is possible on this host. The `runsc` and native-hardware arm64 columns wait on a rented arm64 Linux host (roadmap step 4).

<details><summary>Raw output, all five runs (`6473f15`)</summary>

Each run also prints the header lines below; they were identical across runs.

```text
=== 3-Column arm64 Guest Scoreboard (native Linux | runsc | rvisor) ===
host: Linux 6.12.54-linuxkit | 11 CPUs | THP [always] madvise never
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 4008 bytes)
runsc comparator: NOT FOUND (`runsc --version` failed for /usr/local/bin/runsc and PATH; cells left empty)
workload args: syscall 20000 getpid (500 warmup) | writeio 20000 x 16 B write(2) to /dev/null (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)
noop (start-up): not timed here; the shim skips process set-up, see `cargo xtask bench runtime`
```

```text
##### runsc_scoreboard run 1 loadavg 0.74 0.31 0.22 1/321 71
--- Column 1: Native Linux ---
native Linux                         | syscall=   197.14 ns ( 0.197 us) | writeio=   221.99 ns | page_fault=  0.138 us (mmap+fault=  0.141 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1192.33 ns ( 1.192 us) | writeio=  1174.21 ns | lazy_pf=  6.065 us (mmap+pf=  6.074 us, faults=1024) | eager_mmap= 1.448 us (mmap+pf= 1.459 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 26663.92 ns (26.664 us) | writeio= 35319.92 ns | lazy_pf= 82.894 us (mmap+pf= 82.979 us, faults=1024) | eager_mmap= 1.559 us (mmap+pf= 1.683 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 87253.12 ns (87.253 us) | writeio=101678.82 ns | lazy_pf=155.028 us (mmap+pf=155.251 us, faults=1024) | eager_mmap= 3.594 us (mmap+pf= 3.868 us, faults=0)
##### rc=0
##### runsc_scoreboard run 2 loadavg 0.92 0.35 0.23 1/321 137
--- Column 1: Native Linux ---
native Linux                         | syscall=   197.54 ns ( 0.198 us) | writeio=   221.96 ns | page_fault=  0.435 us (mmap+fault=  0.438 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1201.99 ns ( 1.202 us) | writeio=  1191.81 ns | lazy_pf= 10.680 us (mmap+pf= 10.720 us, faults=1024) | eager_mmap= 2.664 us (mmap+pf= 2.678 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 37705.23 ns (37.705 us) | writeio= 38179.45 ns | lazy_pf= 86.509 us (mmap+pf= 86.593 us, faults=1024) | eager_mmap= 0.981 us (mmap+pf= 1.063 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall=111249.98 ns (111.250 us) | writeio=145182.12 ns | lazy_pf=183.417 us (mmap+pf=183.750 us, faults=1024) | eager_mmap= 1.067 us (mmap+pf= 1.480 us, faults=0)
##### rc=0
##### runsc_scoreboard run 3 loadavg 2.05 0.61 0.32 8/353 203
--- Column 1: Native Linux ---
native Linux                         | syscall=   199.65 ns ( 0.200 us) | writeio=   219.73 ns | page_fault=  0.080 us (mmap+fault=  0.083 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1223.26 ns ( 1.223 us) | writeio=  1227.16 ns | lazy_pf=  6.311 us (mmap+pf=  6.319 us, faults=1024) | eager_mmap= 1.039 us (mmap+pf= 1.087 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 39555.52 ns (39.556 us) | writeio= 37149.38 ns | lazy_pf= 78.227 us (mmap+pf= 78.318 us, faults=1024) | eager_mmap= 0.937 us (mmap+pf= 1.061 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall=118864.79 ns (118.865 us) | writeio=110184.82 ns | lazy_pf=205.275 us (mmap+pf=205.477 us, faults=1024) | eager_mmap= 0.983 us (mmap+pf= 1.210 us, faults=0)
##### rc=0
##### runsc_scoreboard run 4 loadavg 2.29 0.68 0.34 1/359 269
--- Column 1: Native Linux ---
native Linux                         | syscall=   196.18 ns ( 0.196 us) | writeio=   219.23 ns | page_fault=  0.084 us (mmap+fault=  0.087 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1203.82 ns ( 1.204 us) | writeio=  1202.80 ns | lazy_pf=  6.155 us (mmap+pf=  6.165 us, faults=1024) | eager_mmap= 0.926 us (mmap+pf= 0.939 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 35628.80 ns (35.629 us) | writeio= 15675.34 ns | lazy_pf=180.646 us (mmap+pf=180.905 us, faults=1024) | eager_mmap= 2.106 us (mmap+pf= 2.355 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall=102272.57 ns (102.273 us) | writeio=145680.05 ns | lazy_pf=197.729 us (mmap+pf=197.968 us, faults=1024) | eager_mmap= 0.909 us (mmap+pf= 1.177 us, faults=0)
##### rc=0
##### runsc_scoreboard run 5 loadavg 2.98 0.85 0.40 1/407 335
--- Column 1: Native Linux ---
native Linux                         | syscall=   203.33 ns ( 0.203 us) | writeio=   223.76 ns | page_fault=  0.110 us (mmap+fault=  0.114 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1344.49 ns ( 1.344 us) | writeio=  1309.18 ns | lazy_pf= 16.809 us (mmap+pf= 16.816 us, faults=1024) | eager_mmap= 0.860 us (mmap+pf= 0.871 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 50355.21 ns (50.355 us) | writeio= 18195.58 ns | lazy_pf= 65.156 us (mmap+pf= 65.186 us, faults=1024) | eager_mmap=24.071 us (mmap+pf=24.111 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 49976.33 ns (49.976 us) | writeio=118442.90 ns | lazy_pf=316.390 us (mmap+pf=316.754 us, faults=1024) | eager_mmap=19.586 us (mmap+pf=20.053 us, faults=0)
##### rc=0
```

</details>

---

## Arm64 Dirty-Page Scanning (`dirty_pages`)

Same scans as the x86-64 section further down (`/proc/self/pagemap` `pread64` in 2,048-entry batches vs the `PAGEMAP_SCAN` ioctl, non-destructive), on the arm64 VM after PR #208's `MADV_NOHUGEPAGE` fix.

### Environment

Same container, commit and runs as the scoreboard above (`6473f15`, runs 6–10 of the same container session).

### Reproducible Command

```sh
docker run --rm --init --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  timeout 600 cargo bench -p rvisor-kernel-platform --bench dirty_pages
```

On native arm64 Linux drop the `docker run ...` prefix.

### Five-Run Summary (`6473f15`, median and min–max, µs per scan)

| Size | Backing | Pattern | `pread64` | `PAGEMAP_SCAN` | speed-up |
|---|---|---|---:|---:|---:|
| 64 MiB | `PrivateAnon` | 0% clean | 66.3 (64.2–68.5) | **0.7** (0.6–0.7) | **101.0x** (92.8–104.1) |
| 64 MiB | `PrivateAnon` | 1% sparse | 69.6 (66.7–78.1) | **31.1** (30.7–34.9) | **2.20x** (2.16–2.25) |
| 64 MiB | `PrivateAnon` | 25% contiguous | 75.2 (68.9–100.6) | **16.0** (15.7–17.1) | **4.67x** (4.35–5.88) |
| 64 MiB | `PrivateAnon` | 100% dense | 93.7 (85.7–127.8) | **67.3** (63.7–71.8) | **1.43x** (1.27–1.78) |
| 64 MiB | `SharedMemfd` | 0% clean | 60.4 (59.8–71.4) | **1.1** (0.7–1.4) | **55.8x** (52.2–82.1) |
| 64 MiB | `SharedMemfd` | 1% sparse | 67.6 (62.8–77.5) | **33.1** (30.5–37.8) | **2.05x** (1.94–2.21) |
| 64 MiB | `SharedMemfd` | 25% contiguous | 75.4 (64.9–117.9) | **17.8** (16.7–23.6) | **4.22x** (3.70–4.99) |
| 64 MiB | `SharedMemfd` | 100% dense | 102.9 (80.4–133.5) | **64.2** (60.9–87.4) | **1.53x** (1.32–1.64) |
| 64 MiB | `PrivateFile` | 0% clean | 107.1 (86.1–166.7) | 81.6 (80.8–305.7) | 1.19x (0.55–1.41) |
| 64 MiB | `PrivateFile` | 25% strided | 119.9 (87.8–190.3) | 123.9 (104.2–175.6) | 0.97x (0.75–1.45) |
| 64 MiB | `PrivateFile` | 100% dense | **102.7** (89.7–120.9) | 127.2 (98.7–149.9) | **0.90x** (0.69–0.95) |
| 16 MiB | `PrivateFile` | 100% dense | **21.9** (19.4–31.0) | 25.9 (24.1–29.7) | **0.85x** (0.80–1.06) |

All 30 rows of every run are in the raw output below. `UFFD_FEATURE_WP_ASYNC` was unavailable in all five runs (`errno 1`; this kernel has no `CONFIG_USERFAULTFD`), so the incremental write-protect rows stay empty here.

### Decisions

1. **Keep `PAGEMAP_SCAN` for `PrivateAnon` and `SharedMemfd`.** It wins every density on arm64 with non-overlapping spreads at 0%, 1% and 25% contiguous, and its 100%-dense minimum (1.27x / 1.32x) still beats `pread64`.
2. **Keep batched `pread64` for `PrivateFile`.** `PAGEMAP_SCAN` is never clearly better there (the 0% and 25% spreads straddle 1.0x) and loses on dense rows (0.90x median at 64 MiB, maximum 0.95x). Same outcome as x86-64.
3. **`UFFD_FEATURE_WP_ASYNC` on arm64 is still unmeasured**; it needs a native arm64 Linux >= 6.10 host with userfaultfd (roadmap step 4).

<details><summary>Raw output, all five runs (`6473f15`)</summary>

```text
##### dirty_pages run 1 loadavg 3.58 1.05 0.47 7/407 401
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     35.4 us ( 115.7 Mp/s) | scan:     22.5 us ( 181.8 Mp/s) |  1.57x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     22.9 us ( 178.7 Mp/s) | scan:     17.1 us ( 240.1 Mp/s) |  1.34x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     23.5 us ( 174.0 Mp/s) | scan:     31.8 us ( 129.0 Mp/s) |  0.74x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     19.6 us ( 208.8 Mp/s) | scan:     19.1 us ( 214.6 Mp/s) |  1.03x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     20.2 us ( 202.4 Mp/s) | scan:     24.3 us ( 168.9 Mp/s) |  0.83x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     16.2 us ( 252.8 Mp/s) | scan:      0.6 us (6350.4 Mp/s) | 25.12x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     19.2 us ( 213.9 Mp/s) | scan:     11.0 us ( 372.1 Mp/s) |  1.74x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     17.2 us ( 238.2 Mp/s) | scan:     14.5 us ( 281.6 Mp/s) |  1.18x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     16.6 us ( 246.2 Mp/s) | scan:      4.4 us ( 933.4 Mp/s) |  3.79x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     30.2 us ( 135.5 Mp/s) | scan:     15.6 us ( 262.4 Mp/s) |  1.94x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     15.1 us ( 271.0 Mp/s) | scan:      0.7 us (6140.2 Mp/s) | 22.66x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     16.0 us ( 256.8 Mp/s) | scan:      8.1 us ( 508.3 Mp/s) |  1.98x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     16.0 us ( 256.4 Mp/s) | scan:     14.6 us ( 280.9 Mp/s) |  1.10x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     16.6 us ( 246.3 Mp/s) | scan:      5.3 us ( 771.7 Mp/s) |  3.13x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     20.1 us ( 203.3 Mp/s) | scan:     15.4 us ( 265.7 Mp/s) |  1.31x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:    107.1 us ( 152.9 Mp/s) | scan:     81.1 us ( 202.0 Mp/s) |  1.32x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:    127.0 us ( 129.0 Mp/s) | scan:     84.8 us ( 193.3 Mp/s) |  1.50x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:    119.9 us ( 136.6 Mp/s) | scan:    123.9 us ( 132.3 Mp/s) |  0.97x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:     83.3 us ( 196.7 Mp/s) | scan:    110.7 us ( 147.9 Mp/s) |  0.75x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:    114.7 us ( 142.9 Mp/s) | scan:    127.2 us ( 128.8 Mp/s) |  0.90x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     64.2 us ( 255.1 Mp/s) | scan:      0.7 us (24183.0 Mp/s) | 94.81x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     66.7 us ( 245.5 Mp/s) | scan:     30.7 us ( 533.2 Mp/s) |  2.17x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     69.7 us ( 235.2 Mp/s) | scan:     66.0 us ( 248.2 Mp/s) |  1.06x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     78.7 us ( 208.3 Mp/s) | scan:     16.0 us (1027.1 Mp/s) |  4.93x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:     93.7 us ( 174.9 Mp/s) | scan:     65.7 us ( 249.2 Mp/s) |  1.43x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     60.4 us ( 271.3 Mp/s) | scan:      0.7 us (22278.7 Mp/s) | 82.12x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     65.2 us ( 251.3 Mp/s) | scan:     30.5 us ( 536.9 Mp/s) |  2.14x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     69.1 us ( 237.2 Mp/s) | scan:     62.8 us ( 260.8 Mp/s) |  1.10x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     75.4 us ( 217.2 Mp/s) | scan:     18.1 us ( 904.6 Mp/s) |  4.16x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:    102.9 us ( 159.2 Mp/s) | scan:     64.2 us ( 255.1 Mp/s) |  1.60x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
##### dirty_pages run 2 loadavg 3.58 1.05 0.47 4/407 415
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     42.6 us (  96.2 Mp/s) | scan:     24.8 us ( 164.9 Mp/s) |  1.71x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     37.7 us ( 108.7 Mp/s) | scan:     28.8 us ( 142.2 Mp/s) |  1.31x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     42.6 us (  96.1 Mp/s) | scan:     49.6 us (  82.5 Mp/s) |  0.86x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     33.9 us ( 120.9 Mp/s) | scan:     23.3 us ( 176.1 Mp/s) |  1.46x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     25.9 us ( 158.0 Mp/s) | scan:     29.7 us ( 138.1 Mp/s) |  0.87x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     16.2 us ( 252.6 Mp/s) | scan:      0.6 us (7385.7 Mp/s) | 29.24x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     20.2 us ( 202.7 Mp/s) | scan:      8.0 us ( 511.2 Mp/s) |  2.52x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     17.6 us ( 232.5 Mp/s) | scan:     14.4 us ( 285.3 Mp/s) |  1.23x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     21.1 us ( 193.8 Mp/s) | scan:      6.0 us ( 688.4 Mp/s) |  3.55x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     23.0 us ( 178.5 Mp/s) | scan:     18.8 us ( 217.9 Mp/s) |  1.22x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     16.7 us ( 244.6 Mp/s) | scan:      1.0 us (3957.5 Mp/s) | 16.18x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     20.8 us ( 196.9 Mp/s) | scan:      8.4 us ( 486.9 Mp/s) |  2.47x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     22.8 us ( 179.3 Mp/s) | scan:     19.7 us ( 208.0 Mp/s) |  1.16x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     18.5 us ( 221.4 Mp/s) | scan:      5.4 us ( 760.0 Mp/s) |  3.43x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     23.2 us ( 176.8 Mp/s) | scan:     16.0 us ( 256.5 Mp/s) |  1.45x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     97.3 us ( 168.4 Mp/s) | scan:     81.9 us ( 200.1 Mp/s) |  1.19x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:     93.7 us ( 174.9 Mp/s) | scan:     68.6 us ( 238.9 Mp/s) |  1.37x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:     87.8 us ( 186.5 Mp/s) | scan:    108.5 us ( 150.9 Mp/s) |  0.81x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:     84.8 us ( 193.1 Mp/s) | scan:     72.5 us ( 225.9 Mp/s) |  1.17x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:     89.7 us ( 182.7 Mp/s) | scan:    111.0 us ( 147.6 Mp/s) |  0.81x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     68.5 us ( 239.3 Mp/s) | scan:      0.7 us (24183.0 Mp/s) | 101.04x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     68.3 us ( 239.8 Mp/s) | scan:     31.1 us ( 527.7 Mp/s) |  2.20x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     87.8 us ( 186.5 Mp/s) | scan:     75.1 us ( 218.2 Mp/s) |  1.17x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     75.2 us ( 217.9 Mp/s) | scan:     16.1 us (1018.4 Mp/s) |  4.67x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:    100.8 us ( 162.5 Mp/s) | scan:     67.6 us ( 242.4 Mp/s) |  1.49x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     60.7 us ( 270.1 Mp/s) | scan:      1.0 us (15984.4 Mp/s) | 59.19x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     77.5 us ( 211.5 Mp/s) | scan:     37.8 us ( 433.2 Mp/s) |  2.05x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     73.1 us ( 224.2 Mp/s) | scan:     61.3 us ( 267.2 Mp/s) |  1.19x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     79.0 us ( 207.4 Mp/s) | scan:     17.8 us ( 918.0 Mp/s) |  4.43x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:    105.1 us ( 155.8 Mp/s) | scan:     64.0 us ( 256.1 Mp/s) |  1.64x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
##### dirty_pages run 3 loadavg 3.58 1.05 0.47 5/407 429
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     42.7 us (  95.9 Mp/s) | scan:     24.5 us ( 167.0 Mp/s) |  1.74x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     25.6 us ( 160.0 Mp/s) | scan:     25.2 us ( 162.3 Mp/s) |  1.01x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     25.2 us ( 162.3 Mp/s) | scan:     38.5 us ( 106.4 Mp/s) |  0.66x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     20.9 us ( 195.9 Mp/s) | scan:     18.4 us ( 222.6 Mp/s) |  1.14x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     19.4 us ( 211.3 Mp/s) | scan:     24.1 us ( 170.1 Mp/s) |  0.80x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     15.4 us ( 266.1 Mp/s) | scan:      0.5 us (7795.7 Mp/s) | 29.29x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     15.7 us ( 261.1 Mp/s) | scan:      7.6 us ( 540.3 Mp/s) |  2.07x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     15.7 us ( 260.5 Mp/s) | scan:     14.0 us ( 292.9 Mp/s) |  1.12x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     17.8 us ( 230.6 Mp/s) | scan:      5.4 us ( 753.1 Mp/s) |  3.27x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     20.0 us ( 205.2 Mp/s) | scan:     15.1 us ( 270.4 Mp/s) |  1.32x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     14.6 us ( 279.6 Mp/s) | scan:      1.2 us (3521.5 Mp/s) | 12.60x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     15.7 us ( 260.3 Mp/s) | scan:      8.6 us ( 473.8 Mp/s) |  1.82x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     16.2 us ( 252.7 Mp/s) | scan:     15.1 us ( 271.6 Mp/s) |  1.07x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     19.5 us ( 210.2 Mp/s) | scan:      8.1 us ( 505.4 Mp/s) |  2.40x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     23.6 us ( 173.7 Mp/s) | scan:     16.4 us ( 249.3 Mp/s) |  1.44x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     86.1 us ( 190.2 Mp/s) | scan:     81.6 us ( 200.8 Mp/s) |  1.06x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:     97.3 us ( 168.4 Mp/s) | scan:     79.4 us ( 206.4 Mp/s) |  1.23x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:    113.3 us ( 144.6 Mp/s) | scan:    104.2 us ( 157.3 Mp/s) |  1.09x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:     90.1 us ( 181.9 Mp/s) | scan:     84.3 us ( 194.3 Mp/s) |  1.07x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:    120.9 us ( 135.5 Mp/s) | scan:    133.7 us ( 122.5 Mp/s) |  0.90x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     66.9 us ( 245.0 Mp/s) | scan:      0.7 us (24918.6 Mp/s) | 101.72x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     69.6 us ( 235.4 Mp/s) | scan:     30.9 us ( 529.6 Mp/s) |  2.25x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     76.2 us ( 215.0 Mp/s) | scan:     76.2 us ( 215.1 Mp/s) |  1.00x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:    100.6 us ( 162.8 Mp/s) | scan:     17.1 us ( 956.7 Mp/s) |  5.88x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:    127.8 us ( 128.3 Mp/s) | scan:     71.8 us ( 228.3 Mp/s) |  1.78x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     71.4 us ( 229.4 Mp/s) | scan:      1.4 us (11984.7 Mp/s) | 52.23x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     73.4 us ( 223.3 Mp/s) | scan:     33.1 us ( 494.5 Mp/s) |  2.21x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     67.9 us ( 241.2 Mp/s) | scan:     57.8 us ( 283.4 Mp/s) |  1.18x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     70.4 us ( 232.8 Mp/s) | scan:     16.7 us ( 982.5 Mp/s) |  4.22x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:    133.5 us ( 122.8 Mp/s) | scan:     87.4 us ( 187.4 Mp/s) |  1.53x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
##### dirty_pages run 4 loadavg 3.58 1.05 0.47 7/400 443
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     32.3 us ( 126.9 Mp/s) | scan:     26.1 us ( 156.8 Mp/s) |  1.24x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     30.5 us ( 134.1 Mp/s) | scan:     22.4 us ( 183.0 Mp/s) |  1.36x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     26.4 us ( 155.4 Mp/s) | scan:     30.2 us ( 135.8 Mp/s) |  0.87x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     23.8 us ( 171.8 Mp/s) | scan:     23.6 us ( 173.3 Mp/s) |  1.01x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     31.0 us ( 132.0 Mp/s) | scan:     29.1 us ( 140.6 Mp/s) |  1.06x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     16.5 us ( 248.1 Mp/s) | scan:      0.5 us (7547.3 Mp/s) | 30.42x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     20.1 us ( 204.0 Mp/s) | scan:      9.3 us ( 440.3 Mp/s) |  2.16x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     20.4 us ( 200.4 Mp/s) | scan:     15.5 us ( 264.5 Mp/s) |  1.32x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     21.2 us ( 193.6 Mp/s) | scan:      4.5 us ( 909.1 Mp/s) |  4.70x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     41.1 us (  99.6 Mp/s) | scan:     19.4 us ( 210.8 Mp/s) |  2.12x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     15.6 us ( 261.9 Mp/s) | scan:      1.1 us (3720.8 Mp/s) | 14.20x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     17.2 us ( 238.7 Mp/s) | scan:      8.3 us ( 493.1 Mp/s) |  2.07x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     19.0 us ( 216.1 Mp/s) | scan:     14.3 us ( 286.3 Mp/s) |  1.33x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     17.1 us ( 239.3 Mp/s) | scan:      5.3 us ( 778.1 Mp/s) |  3.25x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     23.4 us ( 174.9 Mp/s) | scan:     15.7 us ( 261.2 Mp/s) |  1.49x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:    113.9 us ( 143.9 Mp/s) | scan:     80.8 us ( 202.9 Mp/s) |  1.41x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:    109.6 us ( 149.5 Mp/s) | scan:     95.3 us ( 172.0 Mp/s) |  1.15x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:    131.2 us ( 124.9 Mp/s) | scan:    175.6 us (  93.3 Mp/s) |  0.75x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:     97.5 us ( 168.1 Mp/s) | scan:     94.5 us ( 173.4 Mp/s) |  1.03x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:    102.7 us ( 159.5 Mp/s) | scan:    149.9 us ( 109.3 Mp/s) |  0.69x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     66.3 us ( 247.1 Mp/s) | scan:      0.7 us (22914.7 Mp/s) | 92.75x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     78.1 us ( 209.8 Mp/s) | scan:     34.9 us ( 470.0 Mp/s) |  2.24x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     89.8 us ( 182.5 Mp/s) | scan:     65.6 us ( 249.8 Mp/s) |  1.37x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     71.1 us ( 230.3 Mp/s) | scan:     15.7 us (1043.1 Mp/s) |  4.53x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:     86.4 us ( 189.6 Mp/s) | scan:     63.7 us ( 257.2 Mp/s) |  1.36x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     59.8 us ( 273.9 Mp/s) | scan:      1.1 us (14743.8 Mp/s) | 53.83x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     62.8 us ( 260.7 Mp/s) | scan:     30.8 us ( 531.7 Mp/s) |  2.04x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     60.7 us ( 269.7 Mp/s) | scan:     58.0 us ( 282.6 Mp/s) |  1.05x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     64.9 us ( 252.6 Mp/s) | scan:     17.5 us ( 933.6 Mp/s) |  3.70x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:     80.4 us ( 203.7 Mp/s) | scan:     60.9 us ( 268.8 Mp/s) |  1.32x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
##### dirty_pages run 5 loadavg 3.45 1.07 0.48 6/400 457
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     22.9 us ( 178.6 Mp/s) | scan:     22.0 us ( 186.3 Mp/s) |  1.04x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     21.4 us ( 191.8 Mp/s) | scan:     17.6 us ( 232.1 Mp/s) |  1.21x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     23.9 us ( 171.5 Mp/s) | scan:     26.9 us ( 152.1 Mp/s) |  0.89x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     23.6 us ( 173.3 Mp/s) | scan:     21.9 us ( 187.4 Mp/s) |  1.08x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     21.9 us ( 187.3 Mp/s) | scan:     25.9 us ( 158.4 Mp/s) |  0.85x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     16.4 us ( 250.0 Mp/s) | scan:      0.5 us (7481.3 Mp/s) | 29.92x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     16.3 us ( 251.9 Mp/s) | scan:      7.9 us ( 515.3 Mp/s) |  2.05x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     19.2 us ( 212.8 Mp/s) | scan:     21.9 us ( 186.7 Mp/s) |  0.88x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     23.7 us ( 172.9 Mp/s) | scan:      6.5 us ( 629.9 Mp/s) |  3.64x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     39.3 us ( 104.2 Mp/s) | scan:     24.6 us ( 166.6 Mp/s) |  1.60x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     21.3 us ( 192.0 Mp/s) | scan:      1.2 us (3328.9 Mp/s) | 17.34x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     18.7 us ( 218.6 Mp/s) | scan:     11.1 us ( 369.0 Mp/s) |  1.69x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     27.0 us ( 151.8 Mp/s) | scan:     24.5 us ( 167.1 Mp/s) |  1.10x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     21.6 us ( 189.6 Mp/s) | scan:      6.0 us ( 677.7 Mp/s) |  3.57x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     23.2 us ( 176.3 Mp/s) | scan:     17.0 us ( 240.5 Mp/s) |  1.36x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:    166.7 us (  98.3 Mp/s) | scan:    305.7 us (  53.6 Mp/s) |  0.55x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:    250.6 us (  65.4 Mp/s) | scan:    148.3 us ( 110.5 Mp/s) |  1.69x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:    190.3 us (  86.1 Mp/s) | scan:    131.0 us ( 125.1 Mp/s) |  1.45x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:    158.9 us ( 103.1 Mp/s) | scan:     83.4 us ( 196.4 Mp/s) |  1.90x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:     93.8 us ( 174.7 Mp/s) | scan:     98.7 us ( 166.0 Mp/s) |  0.95x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     65.1 us ( 251.5 Mp/s) | scan:      0.6 us (26179.6 Mp/s) | 104.10x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     70.5 us ( 232.4 Mp/s) | scan:     32.7 us ( 501.3 Mp/s) |  2.16x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     73.5 us ( 222.8 Mp/s) | scan:     58.2 us ( 281.5 Mp/s) |  1.26x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     68.9 us ( 237.8 Mp/s) | scan:     15.8 us (1034.8 Mp/s) |  4.35x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:     85.7 us ( 191.1 Mp/s) | scan:     67.3 us ( 243.6 Mp/s) |  1.27x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     60.3 us ( 271.6 Mp/s) | scan:      1.1 us (15141.2 Mp/s) | 55.75x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     67.6 us ( 242.3 Mp/s) | scan:     34.8 us ( 470.2 Mp/s) |  1.94x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     76.2 us ( 215.1 Mp/s) | scan:     66.6 us ( 246.1 Mp/s) |  1.14x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:    117.9 us ( 139.0 Mp/s) | scan:     23.6 us ( 694.0 Mp/s) |  4.99x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:     94.5 us ( 173.4 Mp/s) | scan:     69.7 us ( 235.0 Mp/s) |  1.36x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
```

</details>

---

## Package K5: Arm64 vDSO & `vvar`

Recorded to document the measured head-to-head latency of the Package K5 arm64 Linux vDSO (`linux-vdso.so.1`) and seqlock-protected `vvar` data page against trapping `PtracePlatform` `svc #0` syscalls and native Linux `clock_gettime(CLOCK_MONOTONIC)`.


### Environment

- **Host hardware:** Apple M3 Pro (arm64, `CNTFRQ_EL0 = 24,000,000 Hz`)
- **Host OS:** macOS `25.1.0` (`Darwin 25.1.0 arm64`)
- **Container:** Docker Desktop `rvisor-dev:arm64` (default Docker seccomp profile; no `--unconfined` or `--privileged`)
- **Guest Linux kernel:** `Linux 6.12.54-linuxkit aarch64` (11 vCPUs, 4 KiB host pages)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`[optimized]`)
- **Measured commit:** `641e09a` (branch `platform-arm64-k5`)

> Note: All Linux measurements below were taken inside Docker Desktop's virtualized `6.12.54-linuxkit` arm64 VM on macOS, not bare-metal Linux. Absolute trap latencies include hypervisor scheduling jitter and cannot be extrapolated to bare-metal Linux or 64-thread scaling. Both back-to-back runs below are reported to show measurement spread.

### Reproducible Command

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

### Raw Output (`641e09a`, `--release`, Two Back-to-Back Runs)

#### Run 1

```text
=== K5 arm64 Linux vDSO Head-to-Head Benchmark (CNTFRQ_EL0=24000000 Hz) ===
Guest rvisor arm64 vDSO (100,000 calls x 5, 0 traps): avg=22.60 ns/call (min=22.46, max=22.91)
Guest ptrace svc #0 trap (2,000 calls):                    avg=111.91 us/call (111908 ns, p50=109.92 us, p95=131.21 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5): avg=18.98 ns/call (min=18.94, max=19.03)
Native Linux clock_gettime (raw svc #0, 100,000 x 5): avg=233.17 ns/call (min=233.00, max=233.34)
Speedup (rvisor arm64 vDSO vs ptrace svc #0): 4952.7x
```

#### Run 2

```text
=== K5 arm64 Linux vDSO Head-to-Head Benchmark (CNTFRQ_EL0=24000000 Hz) ===
Guest rvisor arm64 vDSO (100,000 calls x 5, 0 traps): avg=22.53 ns/call (min=22.48, max=22.64)
Guest ptrace svc #0 trap (2,000 calls):                    avg=111.30 us/call (111297 ns, p50=110.04 us, p95=119.67 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5): avg=18.96 ns/call (min=18.89, max=19.10)
Native Linux clock_gettime (raw svc #0, 100,000 x 5): avg=233.41 ns/call (min=233.22, max=233.83)
Speedup (rvisor arm64 vDSO vs ptrace svc #0): 4940.2x
```

### Summary Table

| Path (`CLOCK_MONOTONIC`) | Sample Size | Run 1 Avg (Spread) | Run 2 Avg (Spread) | Relative to Native vDSO | Notes |
|---|---:|---:|---:|---:|---|
| **Native Linux `clock_gettime` (glibc + Linux kernel vDSO)** | 100,000 × 5 | 18.98 ns (18.94–19.03 ns) | 18.96 ns (18.89–19.10 ns) | 1.00× | Linux 6.12 kernel vDSO via `AT_SYSINFO_EHDR` |
| **Guest rvisor arm64 vDSO (`PtracePlatform`, 0 traps)** | 100,000 × 5 | **22.60 ns** (22.46–22.91 ns) | **22.53 ns** (22.48–22.64 ns) | **1.19×** (+3.6 ns) | Zero traps; `ldar` + `isb; mrs cntvct_el0` + 128-bit `mul`/`umulh` + `udiv`/`msub` |
| **Native Linux `clock_gettime` (raw `svc #0` syscall)** | 100,000 × 5 | 233.17 ns (233.00–233.34 ns) | 233.41 ns (233.22–233.83 ns) | 12.30× | Direct EL0 -> EL1 Linux kernel trap |
| **Guest `PtracePlatform` trapping `svc #0` `SYS_CLOCK_GETTIME`** | 2,000 | 111.91 µs (p50 109.92 µs, p95 131.21 µs) | 111.30 µs (p50 110.04 µs, p95 119.67 µs) | ~5,880× | Full `PTRACE_SYSEMU` + `x7` workaround + warden `LinuxHost::monotonic_nanos()` |

### Decisions Driven by These Measurements

1. **Zero-trap arm64 vDSO delivers a ~4,940–4,953× speedup over `PtracePlatform` `svc #0` traps (22.5 ns vs 111.3–111.9 µs) and runs 10.3× faster than a raw native Linux `svc #0` syscall (233 ns):**
   The rvisor arm64 vDSO sits within ~3.6 ns of native Linux's own kernel vDSO (22.5 ns vs 19.0 ns) while executing inside an untrusted guest address space with zero traps and zero warden wakeups.
2. **Single-cache-line `VvarData` (64 bytes) with `udiv`/`msub` instead of split `(sec, nsec)` subtraction loops:**
   Storing unified 64-bit `mono_base_ns` and `real_base_ns` and using one 128-bit `mul` + `umulh` + shift followed by `udiv` + `msub` by `1_000_000_000` costs only ~3.6 ns vs Linux's multi-word `(sec, nsec)` representation, keeps the entire `VvarData` structure inside one 64-byte cache line, guarantees O(1) execution time even after years of uptime without recalibration, and keeps the complete ELF64 `.text` for all four `__kernel_*` routines to 476 bytes inside a single 4 KiB page.
3. **Fake address dependency (`eor x17, x11, x11; add x17, x9, x17`) + `dmb ishld` instead of a second `isb`:**
   Threading an architectural address dependency from `mrs x11, cntvct_el0` through the `vvar` loads before `dmb ishld` and the closing `ldr w17, [x9]` preserves strict ARMv8 seqlock ordering without touching `sp` (supporting stack-free callers) and avoids a second ~20-cycle `isb`, keeping per-call latency at 22.5 ns with zero torn reads across 200,000-iteration concurrent recalibration stress tests.
4. **Rule H2 layout with Page 1 unmapped guard page (`vvar` at Page 2 = `0x7eff_ffff_2000`, `vdso` at Page 3 = `0x7eff_ffff_3000`):**
   Leaving Page 0 (`0x7eff_ffff_0000`) untouched as `sigreturn_trampoline_page` and Page 1 (`0x7eff_ffff_1000`) as an unmapped guard page separates signal return execution from `vvar` data, keeps `vdso - vvar == 4096` (`adrp x9, -4096`), and preserves every existing R3 Rule H2 contract test verbatim.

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
