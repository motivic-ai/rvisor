# `rvisor-kernel-platform` Benchmarks

Recorded per Issue #51 and root `AGENTS.md` to document reproducible latency/throughput measurements and the implementation decisions they drove for `LinuxHost`, the arm64 Linux `PtracePlatform` (Package R3), and the arm64 Linux `SeccompTrapPlatform` (Package K3).

---

## Arm64 `SeccompTrapPlatform` SMP: concurrent vCPUs in one space (`systrap_smp`)

Several vCPUs of one `SpaceId` now run concurrently, each on its own stub vCPU thread. This section records the trap cost with 1, 2, 4 and 8 concurrent vCPUs in **one** address space against the same number in **separate** address spaces, and the A/B experiment that picked how the vCPU threads are cloned.

### Environment

- **Host hardware:** Apple M3 Pro (arm64)
- **Host OS:** macOS `25.1.0`
- **Container:** Docker Desktop `rvisor-dev:arm64` (`--platform linux/arm64`, default Docker seccomp profile)
- **Linux kernel:** `6.12.54-linuxkit` aarch64, 11 vCPUs, 7.7 GiB, shared with other agents (no other container was running during the recorded runs; other host activity unknown)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised)
- **Commits:** A = `1b9e8dd` (vCPU threads cloned with `CLONE_THREAD | CLONE_SIGHAND`), B = `9813aff` (vCPU threads cloned as their own thread group: `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SETTLS`, exit signal 0). Both carry the same `benches/systrap_smp.rs`.

Not measured: bare-metal arm64 Linux, more than 11 host CPUs, or any host without the outer Docker seccomp filter.

### Command

```sh
cargo bench -p rvisor-kernel-platform --bench systrap_smp
```

From macOS:

```sh
docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 \
  timeout 600 cargo bench -p rvisor-kernel-platform --bench systrap_smp
```

Each vCPU runs on its own host thread executing `mov x8, #172; svc #0; b .-8`, so every `Platform::run` is one full trap round trip: 1,000 warmup and 20,000 measured traps per vCPU, all vCPUs released together by a barrier. One invocation runs 5 rounds that interleave every case; the table reports the median and min–max over the rounds of the mean ns per trap per vCPU and of the aggregate traps per second (total traps / slowest vCPU's wall time).

### A/B: thread group per vCPU vs `CLONE_THREAD` (back-to-back, A1 B1 A2 B2)

`spin_ns = 50 µs` (default config), median aggregate Mtraps/s:

| vCPUs | A1 same | A1 separate | B1 same | B1 separate | A2 same | A2 separate | B2 same | B2 separate |
|---|---|---|---|---|---|---|---|---|
| 1 | 0.876 | 0.870 | 0.806 | 0.800 | 0.790 | 0.818 | 0.875 | 0.868 |
| 2 | 1.360 | 1.587 | 1.373 | 1.402 | 1.359 | 1.485 | 1.527 | 1.593 |
| 4 | 0.967 | 2.174 | 1.611 | 1.761 | 0.896 | 1.882 | 1.872 | 2.146 |
| 8 | 0.941 | 2.148 | 1.541 | 1.426 | 0.923 | 1.423 | 1.938 | 1.913 |

B1 and A2 have wide spreads (some rounds 10x slower: see the min–max in the raw tables), so something else ran on the host then. In every run, A's same-space throughput stops at about 0.9–1.0 Mtraps/s from 4 vCPUs on while separate spaces reach 1.4–2.2. B's same-space throughput tracks separate spaces. An earlier A/B pair at `1b9e8dd`, B then an uncommitted patch equal to `9813aff`'s clone flags, run while other agents were building, showed the same: A same space 0.71–0.89 Mtraps/s at 4 and 0.29–0.80 at 8, B 1.65–1.79 at 4 and 1.41–1.81 at 8.

With `CLONE_THREAD | CLONE_SIGHAND` all vCPU threads of a space share one `sighand`, and Linux takes its `siglock` on every SIGSYS delivery, `get_signal`, handler setup and `rt_sigreturn`, so trap delivery for one space is serialized in the kernel. Thread groups of their own (what gVisor's systrap sysmsg threads use: no `CLONE_THREAD`) remove that lock from the shared path.

`spin_ns = 0` (`pure_futex`): 37–65 µs per trap is dominated by futex wake-up latency, and same space equals separate spaces within the spread for both variants. Nothing was decided from it.

### B (`9813aff`), three more invocations

`spin_ns = 50 µs`, ns per trap per vCPU / aggregate Mtraps/s, median (min–max) over 5 rounds:

| vCPUs | mode | run 1 | run 2 | run 3 |
|---|---|---|---|---|
| 1 | same space | 1135 (1129–1162) / 0.881 | 1138 (1130–1285) / 0.878 | 1159 (1139–1207) / 0.863 |
| 1 | separate spaces | 1144 (1134–1164) / 0.874 | 1142 (1134–1348) / 0.876 | 1147 (1131–1231) / 0.872 |
| 2 | same space | 1312 (1297–1359) / 1.508 | 1319 (1307–1356) / 1.491 | 1319 (1299–1544) / 1.506 |
| 2 | separate spaces | 1231 (1222–1290) / 1.622 | 1246 (1237–1271) / 1.603 | 1253 (1226–1410) / 1.590 |
| 4 | same space | 2123 (2048–2388) / 1.827 | 2163 (2068–2291) / 1.791 | 2207 (2095–2537) / 1.778 |
| 4 | separate spaces | 1789 (1766–1970) / 2.105 | 1880 (1824–1965) / 2.068 | 1882 (1762–2054) / 2.003 |
| 8 | same space | 3359 (3114–3506) / 1.747 | 3382 (3249–3769) / 1.875 | 3415 (3276–3686) / 1.825 |
| 8 | separate spaces | 3142 (2849–3236) / 1.996 | 3232 (3086–3378) / 1.986 | 3176 (3099–3367) / 2.024 |

(These three tables were rebuilt from the per-round lines of each invocation; the bench's own summary table was cut from that log by an output filter. The per-round lines and the computation are the same as the bench's.)

Same space costs 5–7 % more per trap than separate spaces at 2 vCPUs, 15–19 % at 4 and 5–8 % at 8. Neither mode scales past about 2 Mtraps/s here: with `spin_ns = 50 µs` every running vCPU keeps a warden thread and a stub thread busy, so 8 vCPUs need 16 busy threads on an 11-CPU VM.

### Single-vCPU path: `trap_cost` at `1479fa0` (main) vs `9813aff`, back-to-back

`cargo bench -p rvisor-kernel-platform --bench trap_cost`, three alternating invocations each, `SeccompTrapPlatform (spin_ns=50us)` p50:

| | main run 1 | branch run 1 | main run 2 | branch run 2 | main run 3 | branch run 3 |
|---|---|---|---|---|---|---|
| syscall trap | 1.21 µs | 1.21 µs | 1.21 µs | 1.17 µs | 1.21 µs | 1.17 µs |
| fault + map + resume | 4.75 µs | 4.71 µs | 4.67 µs | 4.79 µs | 4.71 µs | 4.71 µs |
| map / protect / unmap | 2.92 / 0.54 / 0.75 µs | 2.96 / 0.58 / 0.75 µs | 2.92 / 0.54 / 0.75 µs | 2.92 / 0.54 / 0.75 µs | 2.96 / 0.58 / 0.75 µs | 2.96 / 0.54 / 0.75 µs |

The single-vCPU path did not regress.

### After the security fixes from the #322 review (`4cc2e7a2` vs `64646f8b`, back-to-back)

The review showed that a guest vCPU can forge every RW reply channel while the warden waits on a sibling. The fixes that cost cycles:

- MM RPCs now complete only on a datagram the MM thread sends from registers on the stub socket. The warden's `recvfrom` and the stub's `sendto` sit on every `map`/`protect`/`unmap`.
- A per-trap `gettid` check of the slot derived from `sp` was measured (`3d6c2bd2`) and dropped (`4cc2e7a2`).

Same machine and container as above. During these runs, the host load average was 9 to 20 from other agents. The VM was also faster than in this morning's runs (native `getpid` 136 ns vs 196 ns), so compare only within this subsection.

`cargo bench -p rvisor-kernel-platform --bench trap_cost`, three alternating invocations per side, `SeccompTrapPlatform (spin_ns=50us)` p50:

| | A `64646f8b` runs 1 / 2 / 3 | B `4cc2e7a2` runs 1 / 2 / 3 |
|---|---|---|
| syscall trap | 0.79 / 0.83 / 0.83 µs | 0.83 / 0.83 / 0.83 µs |
| fault + map + resume | 4.96 / 3.38 / 3.42 µs | 4.46 / 4.46 / 4.38 µs |
| map | 2.08 / 2.08 / 2.08 µs | 2.92 / 3.04 / 3.04 µs |
| protect | 0.38 / 0.38 / 0.38 µs | 1.21 / 1.25 / 1.25 µs |
| unmap | 0.54 / 0.54 / 0.54 µs | 1.33 / 1.42 / 1.42 µs |

- **MM reply datagram:** costs about 0.85 µs per MM RPC and about 1.0 µs per demand fault. A's first fault run (4.96 µs, p99 38.7 µs) was disturbed.
- **Syscall trap:** unchanged.
- **`gettid` check:** in the earlier pair (`3d6c2bd2`, which had it), the syscall trap was 1.00 / 1.00 / 1.00 µs against A's 0.83 / 0.83 / 0.83 µs. That is 0.17 µs, or about 20 % per trap.

`systrap_smp`, two alternating invocations per side (A1 B1 A2 B2), `spin_ns = 50 µs`. The first figure is ns per trap per vCPU, the second is aggregate Mtraps/s; both are medians of 5 rounds:

| vCPUs | mode | A1 | B1 | A2 | B2 |
|---|---|---|---|---|---|
| 1 | same space | 869 / 1.151 | 805 / 1.243 | 880 / 1.136 | 812 / 1.231 |
| 2 | same space | 1043 / 1.900 | 941 / 2.117 | 1323 / 1.494 | 947 / 2.110 |
| 2 | separate spaces | 984 / 2.031 | 895 / 2.234 | 1115 / 1.786 | 899 / 2.220 |
| 4 | same space | 1962 / 1.987 | 1706 / 2.082 | 1898 / 1.832 | 1622 / 2.173 |
| 4 | separate spaces | 1683 / 2.268 | 1420 / 2.437 | 1514 / 2.310 | 1599 / 2.269 |
| 8 | same space | 3782 / 1.933 | 3131 / 2.109 | 3677 / 1.829 | 3229 / 2.030 |
| 8 | separate spaces | 3160 / 2.077 | 2936 / 2.097 | 3693 / 1.810 | 2834 / 2.142 |

The min–max spreads (raw output below) are wider than the A/B gap, especially in A2, so nothing is decided from this table beyond "the fixes do not slow the SMP trap path". Same space stays within the spread of separate spaces.

### At the merge head (`a745b3d`, #322 after merging `main` at `c468eec`)

The same machine, container and toolchain. Three invocations of `trap_cost` followed by `systrap_smp`, run back to back. No other container ran during runs 1 and 2. Another agent's containers started during run 3's `systrap_smp`, so its numbers (spreads up to 190 µs per trap) are left out. The macOS host load average was 11 to 21 from other agents throughout.

`trap_cost`, `SeccompTrapPlatform (spin_ns=50us)` p50:

| | run 1 | run 2 | run 3 |
|---|---|---|---|
| syscall trap | 0.88 µs | 0.83 µs | 0.88 µs |
| fault + map + resume | 4.54 µs | 4.38 µs | 4.46 µs |
| map / protect / unmap | 3.17 / 1.29 / 1.46 µs | 3.08 / 1.25 / 1.46 µs | 3.17 / 1.29 / 1.46 µs |

`systrap_smp`, `spin_ns = 50 µs`, ns per trap per vCPU / aggregate Mtraps/s, median of 5 rounds:

| vCPUs | mode | run 1 | run 2 |
|---|---|---|---|
| 1 | same space | 853 / 1.173 | 813 / 1.230 |
| 2 | same space | 1025 / 1.922 | 953 / 2.085 |
| 2 | separate spaces | 919 / 2.169 | 905 / 2.208 |
| 4 | same space | 1837 / 1.925 | 1658 / 2.126 |
| 4 | separate spaces | 1689 / 2.182 | 1452 / 2.421 |
| 8 | same space | 3522 / 1.937 | 3117 / 1.996 |
| 8 | separate spaces | 3171 / 1.955 | 2859 / 2.368 |

These match the `4cc2e7a2` numbers above. In this pair of runs, same space costs 5–12 % more per trap than separate spaces at 2 and 8 vCPUs, and 9–14 % at 4.

<details><summary>Run 2 raw output</summary>

```text
=== a745b3d-r2 trap_cost run 1 loadavg 3.48 4.86 3.51 1/323 489
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.141 us (140.5 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   80.58 us | p50=   78.88 us | p95=   93.71 us | p99=  102.38 us
SeccompTrapPlatform (spin_ns=0)      | mean=   28.72 us | p50=   27.88 us | p95=   35.21 us | p99=   38.75 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.84 us | p50=    0.83 us | p95=    1.00 us | p99=    1.08 us
=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  106.02 us | p50=  103.12 us | p95=  125.17 us | p99=  135.33 us
SeccompTrapPlatform (spin_ns=0)      | mean=   72.69 us | p50=   73.08 us | p95=   78.12 us | p99=   83.42 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    4.54 us | p50=    4.38 us | p95=    4.62 us | p99=    6.08 us
=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  48.12 us (mean   49.41) | protect p50=  45.71 us (mean   47.49) | unmap p50=  46.54 us (mean   48.26)
SeccompTrapPlatform (spin_ns=0)      | map p50=  38.54 us (mean   38.89) | protect p50=  34.83 us (mean   34.79) | unmap p50=  35.62 us (mean   36.08)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   3.08 us (mean    3.46) | protect p50=   1.25 us (mean    1.31) | unmap p50=   1.46 us (mean    1.51)
=== a745b3d-r2 systrap_smp run 1 loadavg 3.48 4.86 3.51 1/323 533
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 813 (807-849) | 1.230 (1.178-1.239) |
| spin_ns=50us | 1 | separate spaces | 814 (809-834) | 1.228 (1.199-1.236) |
| spin_ns=50us | 2 | same space | 953 (948-1005) | 2.085 (1.953-2.103) |
| spin_ns=50us | 2 | separate spaces | 905 (900-952) | 2.208 (2.097-2.220) |
| spin_ns=50us | 4 | same space | 1658 (1589-1807) | 2.126 (2.068-2.163) |
| spin_ns=50us | 4 | separate spaces | 1452 (1393-1790) | 2.421 (2.173-2.539) |
| spin_ns=50us | 8 | same space | 3117 (2625-5029) | 1.996 (1.456-2.245) |
| spin_ns=50us | 8 | separate spaces | 2859 (2424-4998) | 2.368 (1.459-2.503) |
| spin_ns=0 | 1 | same space | 27982 (25417-28201) | 0.036 (0.035-0.039) |
| spin_ns=0 | 1 | separate spaces | 27277 (26188-28837) | 0.037 (0.035-0.038) |
| spin_ns=0 | 2 | same space | 31706 (31077-51489) | 0.063 (0.039-0.064) |
| spin_ns=0 | 2 | separate spaces | 30331 (27455-31601) | 0.066 (0.063-0.073) |
| spin_ns=0 | 4 | same space | 38084 (36579-41044) | 0.104 (0.097-0.109) |
| spin_ns=0 | 4 | separate spaces | 36061 (35746-38010) | 0.111 (0.105-0.112) |
| spin_ns=0 | 8 | same space | 51499 (48131-56149) | 0.154 (0.141-0.165) |
| spin_ns=0 | 8 | separate spaces | 51612 (46768-53555) | 0.153 (0.147-0.168) |
```

</details>

<details><summary><code>trap_cost</code> raw output, A run 2 and B run 2</summary>

```text
=== trap_cost A (64646f8) run 2
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.136 us (135.7 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   79.02 us | p50=   77.67 us | p95=   89.17 us | p99=   96.75 us
SeccompTrapPlatform (spin_ns=0)      | mean=   27.37 us | p50=   27.25 us | p95=   32.00 us | p99=   39.21 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.85 us | p50=    0.83 us | p95=    1.00 us | p99=    1.08 us
=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  112.12 us | p50=  111.92 us | p95=  122.67 us | p99=  129.46 us
SeccompTrapPlatform (spin_ns=0)      | mean=   66.34 us | p50=   66.04 us | p95=   73.54 us | p99=   77.17 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.45 us | p50=    3.38 us | p95=    3.58 us | p99=    4.62 us
=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  47.25 us (mean   49.00) | protect p50=  45.67 us (mean   46.96) | unmap p50=  46.42 us (mean   48.05)
SeccompTrapPlatform (spin_ns=0)      | map p50=  35.04 us (mean   34.95) | protect p50=  30.33 us (mean   30.50) | unmap p50=  30.79 us (mean   31.21)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.08 us (mean    2.24) | protect p50=   0.38 us (mean    0.41) | unmap p50=   0.54 us (mean    0.54)
=== trap_cost B (fixes, HEAD) run 2
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.135 us (135.4 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   78.30 us | p50=   77.33 us | p95=   90.79 us | p99=  100.75 us
SeccompTrapPlatform (spin_ns=0)      | mean=   28.22 us | p50=   27.46 us | p95=   32.75 us | p99=   40.00 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.83 us | p50=    0.83 us | p95=    0.96 us | p99=    1.08 us
=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  103.41 us | p50=   99.38 us | p95=  119.25 us | p99=  133.08 us
SeccompTrapPlatform (spin_ns=0)      | mean=   66.32 us | p50=   66.04 us | p95=   72.96 us | p99=   77.21 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    4.53 us | p50=    4.46 us | p95=    4.62 us | p99=    6.08 us
=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  55.58 us (mean   54.26) | protect p50=  54.29 us (mean   52.63) | unmap p50=  54.88 us (mean   53.49)
SeccompTrapPlatform (spin_ns=0)      | map p50=  35.08 us (mean   35.24) | protect p50=  32.38 us (mean   32.28) | unmap p50=  32.92 us (mean   32.80)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   3.04 us (mean    3.14) | protect p50=   1.25 us (mean    1.27) | unmap p50=   1.42 us (mean    1.45)
```

</details>

<details><summary><code>systrap_smp</code> summary tables, A2 and B2</summary>

```text
=== systrap_smp A (64646f8) run 2
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 880 (807-3153) | 1.136 (0.317-1.240) |
| spin_ns=50us | 1 | separate spaces | 1385 (805-1780) | 0.722 (0.562-1.243) |
| spin_ns=50us | 2 | same space | 1323 (948-2802) | 1.494 (0.560-2.085) |
| spin_ns=50us | 2 | separate spaces | 1115 (901-7434) | 1.786 (0.265-2.216) |
| spin_ns=50us | 4 | same space | 1898 (1616-6547) | 1.832 (0.466-2.229) |
| spin_ns=50us | 4 | separate spaces | 1514 (1493-4887) | 2.310 (0.772-2.483) |
| spin_ns=50us | 8 | same space | 3677 (2587-5746) | 1.829 (1.081-2.122) |
| spin_ns=50us | 8 | separate spaces | 3693 (2629-9089) | 1.810 (0.599-2.209) |
| spin_ns=0 | 1 | same space | 29001 (27160-54386) | 0.034 (0.018-0.037) |
| spin_ns=0 | 1 | separate spaces | 28879 (25256-34434) | 0.035 (0.029-0.040) |
| spin_ns=0 | 2 | same space | 45354 (29350-58539) | 0.044 (0.034-0.068) |
| spin_ns=0 | 2 | separate spaces | 41047 (30642-104590) | 0.049 (0.019-0.065) |
| spin_ns=0 | 4 | same space | 54378 (37415-117355) | 0.073 (0.034-0.107) |
| spin_ns=0 | 4 | separate spaces | 46240 (37388-52599) | 0.086 (0.076-0.107) |
| spin_ns=0 | 8 | same space | 79802 (54506-142579) | 0.097 (0.054-0.144) |
| spin_ns=0 | 8 | separate spaces | 72717 (47149-147331) | 0.109 (0.052-0.155) |
=== systrap_smp B (fixes, HEAD) run 2
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 812 (808-872) | 1.231 (1.147-1.237) |
| spin_ns=50us | 1 | separate spaces | 811 (805-888) | 1.234 (1.126-1.243) |
| spin_ns=50us | 2 | same space | 947 (940-1150) | 2.110 (1.721-2.119) |
| spin_ns=50us | 2 | separate spaces | 899 (893-1012) | 2.220 (1.966-2.236) |
| spin_ns=50us | 4 | same space | 1622 (1592-2005) | 2.173 (1.907-2.216) |
| spin_ns=50us | 4 | separate spaces | 1599 (1382-1721) | 2.269 (2.101-2.563) |
| spin_ns=50us | 8 | same space | 3229 (2885-4333) | 2.030 (1.495-2.249) |
| spin_ns=50us | 8 | separate spaces | 2834 (2431-3299) | 2.142 (2.094-2.321) |
| spin_ns=0 | 1 | same space | 27434 (26938-29675) | 0.036 (0.034-0.037) |
| spin_ns=0 | 1 | separate spaces | 27415 (24593-28535) | 0.036 (0.035-0.041) |
| spin_ns=0 | 2 | same space | 31727 (30794-32962) | 0.063 (0.061-0.065) |
| spin_ns=0 | 2 | separate spaces | 31678 (30863-32314) | 0.063 (0.062-0.065) |
| spin_ns=0 | 4 | same space | 45473 (38013-47724) | 0.088 (0.084-0.105) |
| spin_ns=0 | 4 | separate spaces | 41187 (39451-47278) | 0.097 (0.085-0.101) |
| spin_ns=0 | 8 | same space | 55395 (50192-65535) | 0.143 (0.121-0.151) |
| spin_ns=0 | 8 | separate spaces | 59989 (47236-66257) | 0.132 (0.120-0.155) |
```

</details>

### Decisions

1. **One stub vCPU thread per (vCPU, space) slot, each its own thread group.** Same-space throughput at 4 and 8 vCPUs is about 2x what `CLONE_THREAD` threads reach, and close to separate spaces. The price is a pidfd per slot (kicks and teardown go through it), `PR_SET_PDEATHSIG` plus a `getppid` check in each new vCPU process, and the reaper of the warden's pid namespace collecting vCPU processes after their stub dies.
2. **`map`/`protect`/`unmap` take only the per-space MM lock and never wait for running vCPUs.** The stub's `mmap`/`mprotect`/`munmap` return after the kernel's TLB shootdown, so no vCPU sees the old mapping once the call returns (covered by `systrap_arm64_smp_map_protect_unmap_while_vcpus_run_never_expose_stale_mapping`).
3. **The warden accepts an MM RPC's completion only from the MM thread's reply datagram.** The reply's length is 1 + errno. This costs about 0.85 µs per MM RPC. It is the cheapest kernel-mediated channel found that a guest cannot forge, because guest vCPUs cannot send on the stub socket. A `SECCOMP_RET_USER_NOTIF` round trip, as gVisor's syscall thread uses, was not measured. The alternative of excluding guest execution during MM RPCs is not possible: a vCPU can forge its own exit report and keep running, so the warden cannot know that no guest code is running.
4. **No per-trap identity check of the `sp`-derived slot.** It costs 0.17 µs, about 20 %, per trap. A steered slot can only cross-wire vCPUs of the same space, which are the guest's own threads.

### Raw output

<details><summary>B, <code>9813aff</code>, A/B invocation B2</summary>

```text
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
round=1 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1164.4 aggregate_mtraps_s=0.859
round=1 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1155.5 aggregate_mtraps_s=0.865
round=1 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1305.2 aggregate_mtraps_s=1.524
round=1 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1241.4 aggregate_mtraps_s=1.609
round=1 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2090.0 aggregate_mtraps_s=1.816
round=1 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1711.8 aggregate_mtraps_s=2.265
round=1 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=3085.2 aggregate_mtraps_s=1.938
round=1 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2756.8 aggregate_mtraps_s=2.139
round=1 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37222.7 aggregate_mtraps_s=0.027
round=1 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37576.0 aggregate_mtraps_s=0.027
round=1 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37590.4 aggregate_mtraps_s=0.053
round=1 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=37399.6 aggregate_mtraps_s=0.053
round=1 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=46242.9 aggregate_mtraps_s=0.086
round=1 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=46439.0 aggregate_mtraps_s=0.086
round=1 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=63005.9 aggregate_mtraps_s=0.124
round=1 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=64196.5 aggregate_mtraps_s=0.123
round=2 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1142.8 aggregate_mtraps_s=0.875
round=2 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1146.1 aggregate_mtraps_s=0.873
round=2 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1303.5 aggregate_mtraps_s=1.527
round=2 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1253.6 aggregate_mtraps_s=1.592
round=2 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2048.4 aggregate_mtraps_s=1.923
round=2 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1811.2 aggregate_mtraps_s=2.088
round=2 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=3288.1 aggregate_mtraps_s=1.968
round=2 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=3234.1 aggregate_mtraps_s=1.895
round=2 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37235.2 aggregate_mtraps_s=0.027
round=2 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=34745.9 aggregate_mtraps_s=0.029
round=2 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=39413.1 aggregate_mtraps_s=0.051
round=2 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=40249.7 aggregate_mtraps_s=0.050
round=2 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=57699.9 aggregate_mtraps_s=0.069
round=2 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=53854.5 aggregate_mtraps_s=0.074
round=2 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=69765.0 aggregate_mtraps_s=0.113
round=2 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=73695.5 aggregate_mtraps_s=0.107
round=3 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1152.7 aggregate_mtraps_s=0.868
round=3 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1152.4 aggregate_mtraps_s=0.868
round=3 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1303.9 aggregate_mtraps_s=1.524
round=3 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1264.1 aggregate_mtraps_s=1.578
round=3 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2160.2 aggregate_mtraps_s=1.731
round=3 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1937.9 aggregate_mtraps_s=1.988
round=3 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=3880.8 aggregate_mtraps_s=1.650
round=3 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=4738.3 aggregate_mtraps_s=1.333
round=3 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=38656.8 aggregate_mtraps_s=0.026
round=3 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=38084.9 aggregate_mtraps_s=0.026
round=3 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37405.5 aggregate_mtraps_s=0.053
round=3 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=37391.7 aggregate_mtraps_s=0.053
round=3 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=46600.9 aggregate_mtraps_s=0.086
round=3 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=46107.6 aggregate_mtraps_s=0.086
round=3 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=60351.7 aggregate_mtraps_s=0.132
round=3 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=61433.6 aggregate_mtraps_s=0.130
round=4 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1138.9 aggregate_mtraps_s=0.878
round=4 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1144.0 aggregate_mtraps_s=0.874
round=4 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1298.2 aggregate_mtraps_s=1.528
round=4 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1241.1 aggregate_mtraps_s=1.611
round=4 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2029.8 aggregate_mtraps_s=1.872
round=4 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1832.0 aggregate_mtraps_s=2.146
round=4 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=3383.0 aggregate_mtraps_s=1.797
round=4 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2801.3 aggregate_mtraps_s=2.004
round=4 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37090.2 aggregate_mtraps_s=0.027
round=4 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=35067.2 aggregate_mtraps_s=0.029
round=4 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=40206.1 aggregate_mtraps_s=0.050
round=4 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=38792.5 aggregate_mtraps_s=0.052
round=4 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=46256.2 aggregate_mtraps_s=0.086
round=4 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=45990.3 aggregate_mtraps_s=0.087
round=4 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=54532.6 aggregate_mtraps_s=0.135
round=4 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=61879.5 aggregate_mtraps_s=0.128
round=5 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1133.5 aggregate_mtraps_s=0.882
round=5 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1181.8 aggregate_mtraps_s=0.846
round=5 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1297.4 aggregate_mtraps_s=1.536
round=5 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1247.3 aggregate_mtraps_s=1.593
round=5 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2001.0 aggregate_mtraps_s=1.948
round=5 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1700.6 aggregate_mtraps_s=2.212
round=5 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=2970.0 aggregate_mtraps_s=2.073
round=5 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2976.0 aggregate_mtraps_s=1.913
round=5 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=36958.3 aggregate_mtraps_s=0.027
round=5 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37187.8 aggregate_mtraps_s=0.027
round=5 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37597.2 aggregate_mtraps_s=0.053
round=5 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=38939.2 aggregate_mtraps_s=0.051
round=5 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=50636.2 aggregate_mtraps_s=0.079
round=5 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=47584.9 aggregate_mtraps_s=0.084
round=5 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=60457.7 aggregate_mtraps_s=0.131
round=5 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=57786.2 aggregate_mtraps_s=0.136
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 1143 (1133-1164) | 0.875 (0.859-0.882) |
| spin_ns=50us | 1 | separate spaces | 1152 (1144-1182) | 0.868 (0.846-0.874) |
| spin_ns=50us | 2 | same space | 1304 (1297-1305) | 1.527 (1.524-1.536) |
| spin_ns=50us | 2 | separate spaces | 1247 (1241-1264) | 1.593 (1.578-1.611) |
| spin_ns=50us | 4 | same space | 2048 (2001-2160) | 1.872 (1.731-1.948) |
| spin_ns=50us | 4 | separate spaces | 1811 (1701-1938) | 2.146 (1.988-2.265) |
| spin_ns=50us | 8 | same space | 3288 (2970-3881) | 1.938 (1.650-2.073) |
| spin_ns=50us | 8 | separate spaces | 2976 (2757-4738) | 1.913 (1.333-2.139) |
| spin_ns=0 | 1 | same space | 37223 (36958-38657) | 0.027 (0.026-0.027) |
| spin_ns=0 | 1 | separate spaces | 37188 (34746-38085) | 0.027 (0.026-0.029) |
| spin_ns=0 | 2 | same space | 37597 (37405-40206) | 0.053 (0.050-0.053) |
| spin_ns=0 | 2 | separate spaces | 38792 (37392-40250) | 0.052 (0.050-0.053) |
| spin_ns=0 | 4 | same space | 46601 (46243-57700) | 0.086 (0.069-0.086) |
| spin_ns=0 | 4 | separate spaces | 46439 (45990-53854) | 0.086 (0.074-0.087) |
| spin_ns=0 | 8 | same space | 60458 (54533-69765) | 0.131 (0.113-0.135) |
| spin_ns=0 | 8 | separate spaces | 61880 (57786-73696) | 0.128 (0.107-0.136) |
```

</details>

<details><summary>A, <code>1b9e8dd</code>, A/B invocation A1</summary>

```text
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
round=1 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1132.9 aggregate_mtraps_s=0.883
round=1 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1150.6 aggregate_mtraps_s=0.869
round=1 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1547.4 aggregate_mtraps_s=1.289
round=1 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1258.0 aggregate_mtraps_s=1.587
round=1 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4115.7 aggregate_mtraps_s=0.968
round=1 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1772.9 aggregate_mtraps_s=2.195
round=1 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=6866.2 aggregate_mtraps_s=0.941
round=1 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2766.1 aggregate_mtraps_s=2.216
round=1 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=36801.6 aggregate_mtraps_s=0.027
round=1 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=39053.9 aggregate_mtraps_s=0.026
round=1 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=38551.2 aggregate_mtraps_s=0.052
round=1 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=41168.7 aggregate_mtraps_s=0.048
round=1 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=61880.9 aggregate_mtraps_s=0.065
round=1 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=46620.4 aggregate_mtraps_s=0.086
round=1 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=67190.2 aggregate_mtraps_s=0.118
round=1 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=67407.2 aggregate_mtraps_s=0.116
round=2 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1146.0 aggregate_mtraps_s=0.873
round=2 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1150.1 aggregate_mtraps_s=0.870
round=2 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1430.4 aggregate_mtraps_s=1.386
round=2 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1273.3 aggregate_mtraps_s=1.557
round=2 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4047.8 aggregate_mtraps_s=0.985
round=2 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1912.8 aggregate_mtraps_s=1.950
round=2 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=7731.8 aggregate_mtraps_s=0.896
round=2 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=3284.4 aggregate_mtraps_s=1.768
round=2 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37096.0 aggregate_mtraps_s=0.027
round=2 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37607.4 aggregate_mtraps_s=0.027
round=2 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37773.5 aggregate_mtraps_s=0.053
round=2 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=37784.4 aggregate_mtraps_s=0.053
round=2 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=46240.7 aggregate_mtraps_s=0.086
round=2 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=45935.3 aggregate_mtraps_s=0.087
round=2 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=66443.4 aggregate_mtraps_s=0.119
round=2 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=66290.5 aggregate_mtraps_s=0.120
round=3 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1141.5 aggregate_mtraps_s=0.876
round=3 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1142.8 aggregate_mtraps_s=0.875
round=3 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1465.6 aggregate_mtraps_s=1.360
round=3 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1245.3 aggregate_mtraps_s=1.603
round=3 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4115.8 aggregate_mtraps_s=0.967
round=3 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1757.3 aggregate_mtraps_s=2.203
round=3 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=7089.7 aggregate_mtraps_s=0.937
round=3 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=3020.9 aggregate_mtraps_s=2.136
round=3 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=34876.0 aggregate_mtraps_s=0.029
round=3 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37546.8 aggregate_mtraps_s=0.027
round=3 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=38152.3 aggregate_mtraps_s=0.052
round=3 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=38135.6 aggregate_mtraps_s=0.052
round=3 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=45434.3 aggregate_mtraps_s=0.088
round=3 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=46077.6 aggregate_mtraps_s=0.087
round=3 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=65197.9 aggregate_mtraps_s=0.122
round=3 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=67068.5 aggregate_mtraps_s=0.119
round=4 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1186.1 aggregate_mtraps_s=0.843
round=4 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1171.5 aggregate_mtraps_s=0.854
round=4 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1521.9 aggregate_mtraps_s=1.311
round=4 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1270.6 aggregate_mtraps_s=1.560
round=4 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4169.2 aggregate_mtraps_s=0.955
round=4 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1767.9 aggregate_mtraps_s=2.174
round=4 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=6088.2 aggregate_mtraps_s=0.991
round=4 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2867.5 aggregate_mtraps_s=2.182
round=4 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37533.1 aggregate_mtraps_s=0.027
round=4 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37455.3 aggregate_mtraps_s=0.027
round=4 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=38267.3 aggregate_mtraps_s=0.052
round=4 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=37818.4 aggregate_mtraps_s=0.053
round=4 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=45077.1 aggregate_mtraps_s=0.089
round=4 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=44414.0 aggregate_mtraps_s=0.090
round=4 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=63763.6 aggregate_mtraps_s=0.125
round=4 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=64350.8 aggregate_mtraps_s=0.124
round=5 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1132.5 aggregate_mtraps_s=0.883
round=5 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1139.6 aggregate_mtraps_s=0.877
round=5 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1417.2 aggregate_mtraps_s=1.409
round=5 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1246.7 aggregate_mtraps_s=1.604
round=5 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4462.0 aggregate_mtraps_s=0.893
round=5 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1792.0 aggregate_mtraps_s=2.146
round=5 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=6513.3 aggregate_mtraps_s=0.961
round=5 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2954.7 aggregate_mtraps_s=2.148
round=5 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=35487.4 aggregate_mtraps_s=0.028
round=5 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=32562.0 aggregate_mtraps_s=0.031
round=5 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37662.9 aggregate_mtraps_s=0.053
round=5 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=38096.8 aggregate_mtraps_s=0.052
round=5 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=45988.0 aggregate_mtraps_s=0.087
round=5 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=45918.8 aggregate_mtraps_s=0.087
round=5 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=55025.3 aggregate_mtraps_s=0.136
round=5 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=62800.9 aggregate_mtraps_s=0.127
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 1142 (1132-1186) | 0.876 (0.843-0.883) |
| spin_ns=50us | 1 | separate spaces | 1150 (1140-1172) | 0.870 (0.854-0.877) |
| spin_ns=50us | 2 | same space | 1466 (1417-1547) | 1.360 (1.289-1.409) |
| spin_ns=50us | 2 | separate spaces | 1258 (1245-1273) | 1.587 (1.557-1.604) |
| spin_ns=50us | 4 | same space | 4116 (4048-4462) | 0.967 (0.893-0.985) |
| spin_ns=50us | 4 | separate spaces | 1773 (1757-1913) | 2.174 (1.950-2.203) |
| spin_ns=50us | 8 | same space | 6866 (6088-7732) | 0.941 (0.896-0.991) |
| spin_ns=50us | 8 | separate spaces | 2955 (2766-3284) | 2.148 (1.768-2.216) |
| spin_ns=0 | 1 | same space | 36802 (34876-37533) | 0.027 (0.027-0.029) |
| spin_ns=0 | 1 | separate spaces | 37547 (32562-39054) | 0.027 (0.026-0.031) |
| spin_ns=0 | 2 | same space | 38152 (37663-38551) | 0.052 (0.052-0.053) |
| spin_ns=0 | 2 | separate spaces | 38097 (37784-41169) | 0.052 (0.048-0.053) |
| spin_ns=0 | 4 | same space | 45988 (45077-61881) | 0.087 (0.065-0.089) |
| spin_ns=0 | 4 | separate spaces | 45935 (44414-46620) | 0.087 (0.086-0.090) |
| spin_ns=0 | 8 | same space | 65198 (55025-67190) | 0.122 (0.118-0.136) |
| spin_ns=0 | 8 | separate spaces | 66290 (62801-67407) | 0.120 (0.116-0.127) |
```

</details>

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
