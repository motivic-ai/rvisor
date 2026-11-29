# `rvisor-warden-gpu` Benchmarks

This document consolidates the reproducible benchmarks for `rvisor-warden-gpu`
(`#![forbid(unsafe_code)]`):

1. **NVIDIA ABI Dispatch (`DriverAbi`)** — full competing-design study recorded in
   [ABI_BENCHMARKS.md](ABI_BENCHMARKS.md).
2. **End-to-End Live RTX 5090 `/dev/dxg` Passthrough Proxy (`DxgProxy` + `GpuioBrokerTransport`)** —
   measured below against a real `rvisor-warden-gpuio` broker child process and
   live NVIDIA GeForce RTX 5090 hardware.
3. **Guest `/dev/dxg` ioctl through the character-device seam** — a real guest
   on `PtracePlatform` against the host-side `DxgProxy` call, same proxy and broker.
4. **Guest blocking `poll` wake latency on `/dev/nvidiactl`** — a host driver event
   to the guest returning from `poll(fd, -1)`, mock driver against a real broker child.

---

## 1. NVIDIA ABI Dispatch (`rvisor-warden-gpu::abi`)

- **Source & Full Tables:** [ABI_BENCHMARKS.md](ABI_BENCHMARKS.md)
- **Commit Measured:** `1eeb2a4dc3c2947d1e6e6d4bfecc172dbc2ae487`
- **Command:** `cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch`
- **Environment:** AMD Ryzen 9 9950X3D (16C/32T, x86-64, 96 MiB L3), `Linux 6.18.58.1-microsoft-standard-WSL2`, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Decision:** Selected compile-time `.rodata` open-addressed `StaticIndex` (Design D) over generated `match` (Design A), sorted-slice `binary_search` (Design B), and `HashMap` (Design C):
  - `DriverAbi::for_version(620.70.10)`: **1.40 ns**, **0 B heap**, 40 B `Copy` handle (vs. 2.36 µs single-pass / 16.83 µs 6-hop replay and ~25.5 KiB heap for `HashMap`).
  - Mixed CUDA workload lookup: **4.19 ns** (`StaticIndex`) vs. 6.50 ns (`match`), 6.92 ns (`HashMap`), 7.75 ns (`binary_search`).

---

## 2. Live RTX 5090 End-to-End `/dev/dxg` Proxy (`DxgProxy` + `GpuioBrokerTransport`)

Measures the complete `#![forbid(unsafe_code)]` passthrough pipeline end-to-end
for every single guest ioctl:

`AtomicGuestMemory::read_bytes` (single TOCTOU-immune copy-in) -> `DxgProxy`
ABI decode, tracked handle ownership check, and nested buffer bounds check ->
`GpuioBrokerTransport` `ArenaLease` allocation + nested `__u64` broker-VA
relocation -> lock-free SHM futex ring -> live `rvisor-warden-gpuio` child
process -> host `/dev/dxg` kernel driver -> broker-VA restoration ->
`AtomicGuestMemory::write_bytes` (sanitized copy-out).

### Environment & Reproduction

- **Commit Measured:** `899c68f2258f6fc47da4a708533d4dcff364d72c`
- **Command:** `cargo run --release -p rvisor-warden-gpu --example bench_dxg_proxy`
- **Comparator Command (same commit, same machine, back-to-back):**
  `cargo run --release -p rvisor-warden-gpuio --example dxg_bench`
  (full output in [../rvisor-warden-gpuio/BENCHMARKS.md](../rvisor-warden-gpuio/BENCHMARKS.md))
- **CPU / RAM:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 96 MiB L3), 78 GiB available in VM
- **GPU:** NVIDIA GeForce RTX 5090 (WDDM 3.2, 31,419 MiB local VRAM budget; 2 host adapters present, sandbox strictly isolated to the discrete RTX 5090 LUID)
- **OS / Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 #1 SMP PREEMPT_DYNAMIC x86_64`
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Safety:** `#![forbid(unsafe_code)]` across the entire `rvisor-warden-gpu` crate and benchmark binary
- **Workload:** 3 repeated rounds × `n = 2,000` warm calls (after `200` warmup calls) for `LX_DXQUERYADAPTERINFO` (`_KMTQAITYPE_ADAPTERTYPE`, 24 B primary struct + 4 B nested user pointer) and `LX_DXQUERYVIDEOMEMORYINFO` (flat 56 B struct).
- **Not verified on this host:** Native bare-metal Linux `/dev/nvidia*` end-to-end ioctls and CUDA checkpoint/restore execution (WSL2 exposes only `/dev/dxg` and `cuCheckpointProcessLock` returns `CUDA_ERROR_NOT_SUPPORTED`), and `aarch64` runtime latency.

### End-to-End Summary & Overhead Breakdown (Median Across 3 Rounds, `n = 2,000` Warm Calls)

| Ioctl | Layer | p50 (µs) | p50 Spread (µs) | p95 (µs) | p99 (µs) | Mean (µs) | Throughput (ops/s) |
|---|---|---:|---:|---:|---:|---:|---:|
| `LX_DXQUERYADAPTERINFO` | Direct `/dev/dxg` `ioctl` (`dxg_bench`) | 67.48 | 65.92..69.32 | 87.12 | 129.51 | 71.64 | 13,932 |
| `LX_DXQUERYADAPTERINFO` | Raw `gpuio` SHM ring (`dxg_bench`) | 120.45 | 119.07..124.50 | 155.07 | 194.73 | 120.73 | 8,276 |
| `LX_DXQUERYADAPTERINFO` | **Full `DxgProxy` + `GpuioBrokerTransport`** | **121.27** | **120.62..122.74** | **153.54** | **198.26** | **122.58** | **8,151** |
| `LX_DXQUERYVIDEOMEMORYINFO` | Direct `/dev/dxg` `ioctl` (`dxg_bench`) | 68.73 | 66.94..68.77 | 82.97 | 118.90 | 70.23 | 14,213 |
| `LX_DXQUERYVIDEOMEMORYINFO` | Raw `gpuio` SHM ring (`dxg_bench`) | 119.81 | 119.40..120.57 | 147.17 | 188.86 | 118.69 | 8,418 |
| `LX_DXQUERYVIDEOMEMORYINFO` | **Full `DxgProxy` + `GpuioBrokerTransport`** | **117.91** | **115.98..121.97** | **150.74** | **196.13** | **119.70** | **8,347** |

### Raw Output (`899c68f2258f6fc47da4a708533d4dcff364d72c`)

```text
=== rvisor-warden-gpu End-to-End DxgProxy + GpuioBrokerTransport Benchmark ===
Target adapter: LUID(0x00000000:0x2dd12e50) type=0x91 wddm=Some(3200) local_vram_budget=31419 MiB (host adapters=2)
Config: n=2000 warm calls/round, warmup=200, rounds=3, safe=#![forbid(unsafe_code)]

--- Round 1/3 (n=2000) ---
Ioctl                      |  min (us) |  p50 (us) |  p95 (us) |  p99 (us) |  max (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      |     72.21 |    120.62 |    155.53 |    198.26 |    277.16 |    123.05 |       8119
LX_DXQUERYVIDEOMEMORYINFO  |     78.09 |    117.91 |    150.74 |    195.63 |   1678.27 |    119.70 |       8347

--- Round 2/3 (n=2000) ---
Ioctl                      |  min (us) |  p50 (us) |  p95 (us) |  p99 (us) |  max (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      |     66.26 |    122.74 |    149.45 |    199.71 |    467.15 |    122.58 |       8151
LX_DXQUERYVIDEOMEMORYINFO  |     76.77 |    121.97 |    157.84 |    196.29 |    286.85 |    123.33 |       8101

--- Round 3/3 (n=2000) ---
Ioctl                      |  min (us) |  p50 (us) |  p95 (us) |  p99 (us) |  max (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      |     73.27 |    121.27 |    153.54 |    194.84 |    334.03 |    122.50 |       8156
LX_DXQUERYVIDEOMEMORYINFO  |     60.35 |    115.98 |    145.32 |    196.13 |    635.99 |    116.31 |       8589

=== Summary (Median across 3 rounds, n=2000 warm calls each) ===
Ioctl                      |  p50 (us) | p50 spread (us) |  p95 (us) |  p99 (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      |    121.27 | 120.62..122.74  |    153.54 |    198.26 |    122.58 |       8151
LX_DXQUERYVIDEOMEMORYINFO  |    117.91 | 115.98..121.97  |    150.74 |    196.13 |    119.70 |       8347
```

### Overhead Analysis & Conclusions

1. **Zero measurable overhead from the `#![forbid(unsafe_code)]` proxy layer:**
   Comparing `bench_dxg_proxy` against raw `broker_shm_ring` from `dxg_bench`
   measured back-to-back at the same commit (`899c68f`), the full `DxgProxy` +
   `GpuioBrokerTransport` stack (copy-in from `AtomicGuestMemory`, handle table
   lookup, `ArenaLease` allocation/deallocation, nested `__u64` pointer
   relocation, broker-VA restoration, and copy-out) adds **~0.8 µs** on
   `LX_DXQUERYADAPTERINFO` (`121.27 µs` vs. `120.45 µs`) and sits inside the
   WSL2 scheduling spread on `LX_DXQUERYVIDEOMEMORYINFO` (`117.91 µs` vs.
   `119.81 µs`, spread `115.98..121.97 µs`).
2. **Latency budget is dominated by kernel driver + cross-process wakeup, not safe Rust validation:**
   On this WSL2 RTX 5090 host, total end-to-end p50 latency (~118–121 µs) splits
   into ~67–69 µs for the underlying `/dev/dxg` VMBus ioctl, ~51–53 µs for the
   two-way cross-process `FUTEX_WAIT`/`FUTEX_WAKE` broker hop under WSL2
   virtualization, and `< 2 µs` for the entire `#![forbid(unsafe_code)]` proxy,
   arena lease, and nested-pointer translation layer.
3. **Architecture validated on real GPU hardware:** Keeping `rvisor-warden-gpu`
   100% safe (`#![forbid(unsafe_code)]`) while delegating raw OS descriptors,
   fixed-address `SharedArena`, and SHM futex ring I/O to `rvisor-warden-gpuio`
   imposes negligible runtime cost while enabling live zero-downtime warden
   upgrades without dropping active GPU handles.

---

## 3. Guest `/dev/dxg` Ioctl Through the Character-Device Seam (`bench_gpu_chardev`)

Measures one `LX_DXQUERYADAPTERINFO` (`KMTQAITYPE_ADAPTERTYPE`, 24 B primary + 4 B
nested pointer) issued by a real static musl x86-64 guest:

guest `ioctl` -> ptrace syscall trap -> `rvisor-kernel-sys` `ioctl` ->
`Vfs::ioctl_with_memory` -> `DxgDeviceFile` (`rvisor-warden-gpu::chardev`) ->
`DxgProxy` (copy-in through guest memory, handle check, nested-pointer relocation) ->
`GpuioBrokerTransport` SHM ring -> `rvisor-warden-gpuio` child -> host `/dev/dxg`.

Same invocation, same proxy and broker, rounds alternating: the host-side
`DxgProxy` call over `AtomicGuestMemory` (the section 2 path) and a `getppid`
guest trap baseline. Guest per-call samples are bracketed by two
`clock_gettime` traps (no vDSO in the guest yet), so they include about one extra
trap; the guest batch mean (one timestamp pair around all `n` calls) does not.

- **Command:** `cargo run --release -p rvisor-warden-gpu --example bench_gpu_chardev`
  (defaults `n = 2000` per round + 200 warmup, 3 rounds), run as 3 back-to-back invocations.
- **Comparator (same commit, same machine, right after):** `cargo run --release -p rvisor-warden-gpuio --example dxg_bench` (direct `/dev/dxg` and raw broker ring).
- **Commit measured:** `d65a6a6` (branch `gpu-chardev-seam`, merged with `main`).
- **Machine:** the section 2 host (x86-64, 16C/32T), Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2`, nested virtualisation; host shared with other agents' builds and tests during the run.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`; guest built by the bench with `rustc -O --target x86_64-unknown-linux-musl`.
- **Not measured here:** NVIDIA `/dev/nvidia*` (no driver on this host; the NVIDIA path is covered functionally by `tests/gpu_chardev.rs` against `MockNvidiaBroker`), seccomp-trap and KVM platforms, arm64.

### Result (batch-mean medians across 3 rounds, us)

| Invocation | host `DxgProxy` | guest `getppid` trap | guest ioctl via seam | guest - host |
|---|---:|---:|---:|---:|
| 1 | 144.28 (129.11..183.59) | 14.67 (13.50..15.33) | 124.50 (122.35..222.02) | -19.77 |
| 2 | 118.39 (64.25..174.29) | 12.19 (11.54..13.21) | 122.75 (110.12..208.63) | +4.36 |
| 3 | 73.01 (68.92..78.87) | 13.54 (13.32..13.56) | 129.29 (114.49..151.23) | +56.28 |

Direct `/dev/dxg` `LX_DXQUERYADAPTERINFO` p50 in the comparator run: 66.66 us
(34.12..70.12); raw broker SHM ring: 126.63 us (65.32..132.62).

### Decision

No budget is set from these numbers. The measured gap between the guest path and
the host proxy (batch-mean medians) was -19.77 us, +4.36 us and +56.28 us in the
three invocations. In invocation 3 the guest path was slower than the host proxy
and the round spreads did not overlap (host 68.92..78.87 us, guest 114.49..151.23 us).
In invocations 1 and 2 the spreads overlapped. Across invocations the host-proxy
number itself moved by about 2x (73.01 to 144.28 us), which is wider than any of
these gaps. The guest syscall trap on `PtracePlatform` cost 12-15 us (batch mean)
in every round. WSL2 nested-virtualisation timings are not representative of bare
metal; re-run on a quiet native Linux host before using these as a budget.

### Raw output (`d65a6a6`)

```text
### invocation 1
=== rvisor-warden-gpu bench_gpu_chardev: LX_DXQUERYADAPTERINFO per call ===
adapter LUID(0x00000000:0x2dd12e50) (2 host adapters), iters=2000/round (+200 warmup), rounds=3
guest per-call samples bracket each call with clock_gettime traps; batch mean does not

layer                              | round | p50 (us) | p95 (us) | p99 (us) | mean (us) | batch mean (us)
host DxgProxy (AtomicGuestMemory)  |     1 |   148.97 |   221.07 |   484.11 |   143.31 |     144.28
host DxgProxy (AtomicGuestMemory)  |     2 |   167.15 |   217.87 |   289.30 |   171.02 |     183.59
host DxgProxy (AtomicGuestMemory)  |     3 |    64.29 |   144.05 |   437.41 |    86.95 |     129.11
guest getppid (trap baseline)      |     1 |    26.71 |    92.59 |   126.74 |    42.43 |      14.67
guest getppid (trap baseline)      |     2 |    25.35 |    81.01 |   132.71 |    38.96 |      13.50
guest getppid (trap baseline)      |     3 |    24.50 |    72.17 |    88.45 |    32.33 |      15.33
guest ioctl via chardev seam       |     1 |   240.72 |   396.52 |   959.94 |   264.08 |     222.02
guest ioctl via chardev seam       |     2 |   125.89 |   445.44 |  2621.81 |   212.44 |     124.50
guest ioctl via chardev seam       |     3 |   102.94 |   233.34 |  1015.16 |   151.02 |     122.35

=== median across 3 rounds ===
layer                              | p50 (us) | p50 spread (us) | batch (us) | batch spread (us)
host DxgProxy (AtomicGuestMemory)  |   148.97 |   64.29..167.15 |     144.28 |  129.11..183.59
guest getppid (trap baseline)      |    25.35 |    24.50..26.71 |      14.67 |    13.50..15.33
guest ioctl via chardev seam       |   125.89 |  102.94..240.72 |     124.50 |  122.35..222.02

guest path - host proxy (batch medians): -19.77 us; minus trap baseline: -34.44 us
### invocation 2
=== rvisor-warden-gpu bench_gpu_chardev: LX_DXQUERYADAPTERINFO per call ===
adapter LUID(0x00000000:0x2dd12e50) (2 host adapters), iters=2000/round (+200 warmup), rounds=3
guest per-call samples bracket each call with clock_gettime traps; batch mean does not

layer                              | round | p50 (us) | p95 (us) | p99 (us) | mean (us) | batch mean (us)
host DxgProxy (AtomicGuestMemory)  |     1 |    69.75 |   121.65 |   450.32 |    99.24 |     174.29
host DxgProxy (AtomicGuestMemory)  |     2 |   165.26 |   235.67 |   554.42 |   175.43 |     118.39
host DxgProxy (AtomicGuestMemory)  |     3 |    50.97 |    89.77 |   181.95 |    63.72 |      64.25
guest getppid (trap baseline)      |     1 |    27.91 |    89.92 |   124.98 |    43.93 |      11.54
guest getppid (trap baseline)      |     2 |    24.82 |    35.36 |    59.03 |    26.72 |      12.19
guest getppid (trap baseline)      |     3 |    24.52 |    37.02 |    69.19 |    26.39 |      13.21
guest ioctl via chardev seam       |     1 |   197.54 |   610.38 |  1605.55 |   261.65 |     208.63
guest ioctl via chardev seam       |     2 |   110.46 |   265.50 |   719.95 |   157.99 |     110.12
guest ioctl via chardev seam       |     3 |   108.15 |   190.23 |   631.35 |   139.82 |     122.75

=== median across 3 rounds ===
layer                              | p50 (us) | p50 spread (us) | batch (us) | batch spread (us)
host DxgProxy (AtomicGuestMemory)  |    69.75 |   50.97..165.26 |     118.39 |   64.25..174.29
guest getppid (trap baseline)      |    24.82 |    24.52..27.91 |      12.19 |    11.54..13.21
guest ioctl via chardev seam       |   110.46 |  108.15..197.54 |     122.75 |  110.12..208.63

guest path - host proxy (batch medians): 4.36 us; minus trap baseline: -7.83 us
### invocation 3
=== rvisor-warden-gpu bench_gpu_chardev: LX_DXQUERYADAPTERINFO per call ===
adapter LUID(0x00000000:0x2dd12e50) (2 host adapters), iters=2000/round (+200 warmup), rounds=3
guest per-call samples bracket each call with clock_gettime traps; batch mean does not

layer                              | round | p50 (us) | p95 (us) | p99 (us) | mean (us) | batch mean (us)
host DxgProxy (AtomicGuestMemory)  |     1 |    66.11 |   197.73 |  1341.71 |   115.78 |      78.87
host DxgProxy (AtomicGuestMemory)  |     2 |    68.94 |    90.82 |   188.16 |    74.86 |      68.92
host DxgProxy (AtomicGuestMemory)  |     3 |    55.02 |   136.62 |   213.70 |    78.13 |      73.01
guest getppid (trap baseline)      |     1 |    25.28 |    36.30 |    56.05 |    28.14 |      13.54
guest getppid (trap baseline)      |     2 |    24.25 |    35.18 |    55.52 |    26.00 |      13.56
guest getppid (trap baseline)      |     3 |    25.24 |    36.39 |    55.91 |    27.02 |      13.32
guest ioctl via chardev seam       |     1 |   100.28 |   174.47 |   588.87 |   134.34 |     114.49
guest ioctl via chardev seam       |     2 |   120.64 |   272.78 |  3370.90 |   200.97 |     151.23
guest ioctl via chardev seam       |     3 |   103.75 |   210.01 |   587.61 |   136.76 |     129.29

=== median across 3 rounds ===
layer                              | p50 (us) | p50 spread (us) | batch (us) | batch spread (us)
host DxgProxy (AtomicGuestMemory)  |    66.11 |    55.02..68.94 |      73.01 |    68.92..78.87
guest getppid (trap baseline)      |    25.24 |    24.25..25.28 |      13.54 |    13.32..13.56
guest ioctl via chardev seam       |   103.75 |  100.28..120.64 |     129.29 |  114.49..151.23

guest path - host proxy (batch medians): 56.28 us; minus trap baseline: 42.73 us

### dxg_bench (comparator, run right after)
=== rvisor-warden-gpuio Live /dev/dxg Direct vs Broker Benchmark ===
Target adapter: LUID=0x00000000:0x2dd12e50 type=0x91 wddm=3200 local_vram_budget=31419 MiB
Config: n=2000 warm calls/round, warmup=200, rounds=3, arena_base=0x370000000000

--- Round 1/3 (n=2000) ---
Ioctl                      | Transport          |  p50 (us) |  p95 (us) |  p99 (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      | direct_ioctl       |     34.12 |     59.23 |    167.44 |     45.25 |      22052
LX_DXQUERYADAPTERINFO      | broker_shm_ring    |     65.32 |    131.87 |    369.66 |     88.63 |      11271
LX_DXQUERYADAPTERINFO      | broker_uds_arena   |    118.24 |    312.34 |    623.47 |    164.32 |       6081
LX_DXQUERYVIDEOMEMORYINFO  | direct_ioctl       |     72.57 |    106.83 |    138.90 |     75.44 |      13223
LX_DXQUERYVIDEOMEMORYINFO  | broker_shm_ring    |    154.33 |    199.24 |    281.11 |    158.98 |       6285
LX_DXQUERYVIDEOMEMORYINFO  | broker_uds_arena   |    188.72 |    254.34 |    307.46 |    196.52 |       5085

--- Round 2/3 (n=2000) ---
Ioctl                      | Transport          |  p50 (us) |  p95 (us) |  p99 (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      | direct_ioctl       |     70.12 |     90.40 |    123.42 |     63.02 |      15831
LX_DXQUERYADAPTERINFO      | broker_shm_ring    |    132.62 |    169.04 |    202.59 |    136.37 |       7327
LX_DXQUERYADAPTERINFO      | broker_uds_arena   |    182.06 |    240.57 |    289.32 |    187.64 |       5326
LX_DXQUERYVIDEOMEMORYINFO  | direct_ioctl       |     72.51 |     93.79 |    131.91 |     74.87 |      13329
LX_DXQUERYVIDEOMEMORYINFO  | broker_shm_ring    |    130.83 |    163.56 |    212.88 |    132.68 |       7531
LX_DXQUERYVIDEOMEMORYINFO  | broker_uds_arena   |    183.69 |    230.54 |    286.03 |    186.44 |       5360

--- Round 3/3 (n=2000) ---
Ioctl                      | Transport          |  p50 (us) |  p95 (us) |  p99 (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      | direct_ioctl       |     66.66 |     84.29 |    132.20 |     64.94 |      15366
LX_DXQUERYADAPTERINFO      | broker_shm_ring    |    126.63 |    164.50 |    211.58 |    130.33 |       7666
LX_DXQUERYADAPTERINFO      | broker_uds_arena   |    173.85 |    225.81 |    275.94 |    180.89 |       5525
LX_DXQUERYVIDEOMEMORYINFO  | direct_ioctl       |     69.86 |     86.25 |    122.12 |     71.42 |      13974
LX_DXQUERYVIDEOMEMORYINFO  | broker_shm_ring    |    126.70 |    161.09 |    211.04 |    129.82 |       7697
LX_DXQUERYVIDEOMEMORYINFO  | broker_uds_arena   |    174.14 |    224.47 |    277.14 |    178.90 |       5586

=== Summary (Median across 3 rounds, n=2000 warm calls each) ===
Ioctl                      | Transport          |  p50 (us) | p50 spread (us) |  p95 (us) |  p99 (us) |   Delta p50
LX_DXQUERYADAPTERINFO      | direct_ioctl       |     66.66 |  34.12..70.12   |     84.29 |    132.20 |    baseline
LX_DXQUERYADAPTERINFO      | broker_shm_ring    |    126.63 |  65.32..132.62  |    164.50 |    211.58 |   +59.97 us
LX_DXQUERYADAPTERINFO      | broker_uds_arena   |    173.85 | 118.24..182.06  |    240.57 |    289.32 |  +107.19 us
LX_DXQUERYVIDEOMEMORYINFO  | direct_ioctl       |     72.51 |  69.86..72.57   |     93.79 |    131.91 |    baseline
LX_DXQUERYVIDEOMEMORYINFO  | broker_shm_ring    |    130.83 | 126.70..154.33  |    163.56 |    212.88 |   +58.32 us
LX_DXQUERYVIDEOMEMORYINFO  | broker_uds_arena   |    183.69 | 174.14..188.72  |    230.54 |    286.03 |  +111.18 us
```

---

## 4. Guest Blocking `poll` Wake Latency on `/dev/nvidiactl` (`bench_gpu_poll_wake`)

A real static musl x86-64 guest on `PtracePlatform` sits in `poll(nvidiactl, -1)`.
The host stamps `host().monotonic_nanos()` and raises one driver event; the guest
stamps `clock_gettime(CLOCK_MONOTONIC)` (the same host clock) as soon as `poll`
returns, acks with one ioctl, prints the stamp, and polls again. The host waits 2 ms
after each ack before the next event so the guest is asleep in `poll` again. Two
notification paths alternate per round in one invocation:

- **mock driver (in-process):** `MockNvidiaBroker::inject_poll_event` -> mock
  `PollNotifier` (condvar) -> `gpu-poll-wake` thread -> `TaskWakeBridge` -> guest
  re-check (`take_poll_latch`, in-process) -> `poll` returns.
- **gpuio broker (pipe):** a byte written to one end of a socket pair whose other end
  is imported into a real `rvisor-warden-gpuio` child and armed (`tests/support/socket_nvidia.rs`;
  no NVIDIA driver on this host) -> broker `epoll` thread latches -> 1 byte on the
  `PollNotifier` pipe -> `gpu-poll-wake` thread -> guest re-check (`TakePollLatch`
  over the UDS) -> `poll` returns.

The guest stamp includes the entry half of its `clock_gettime` trap (no vDSO in the
guest yet; a whole `getppid` trap costs 12-15 us on this host, section 3).

- **Command:** `cargo run --release -p rvisor-warden-gpu --example bench_gpu_poll_wake`
  (defaults 500 events per round, 3 rounds), run as 2 back-to-back invocations.
- **Commit measured:** `b40ade2` (branch `gpu-poll-wakeup`, stacked on `gpu-chardev-seam`, merged with `main`). The review fixes after it (epoll batch size, `/dev/nvidia-uvm`, notifier errors, a child guard in `wake_bench`) do not touch the measured path; not re-run.
- **Machine:** the section 2 host (AMD Ryzen 9 9950X3D, x86-64, 16C/32T), Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2`, nested virtualisation; host shared with other agents' builds and tests (load average 12-17 during the runs).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`; guest built by the bench with `rustc -O --target x86_64-unknown-linux-musl`.
- **Not measured here:** a real `nvidia.ko` event (no `/dev/nvidia*` on this host), seccomp-trap and KVM platforms, arm64, `epoll_wait` (same wake path; covered functionally by `tests/gpu_chardev.rs`).

### Result (p50 per round, us)

| Invocation | mock driver | gpuio broker | broker - mock (median rounds) |
|---|---|---|---:|
| 1 | 91.47, 106.54, 122.28 | 203.06, 204.18, 206.99 | +97.64 |
| 2 | 98.98, 106.44, 123.58 | 215.66, 218.63, 215.98 | +109.54 |

### Decision

The broker path costs about 100 us more than the in-process mock at p50 on this host,
and the round spreads do not overlap (mock 91.47..123.58 us, broker 203.06..218.63 us
across both invocations). That gap is the cross-process part: the broker's `epoll`
thread wakeup, the pipe wakeup of the warden thread (each about 30 us here, see
`crates/rvisor-warden-gpuio/BENCHMARKS.md`, `wake_bench`) and the `TakePollLatch` UDS
round trip. No budget is set from these numbers: WSL2 nested-virtualisation timings
are not representative of bare metal; re-run on a quiet native Linux host with a real
NVIDIA driver before using them as one.

### Raw output (`b40ade2`)

```text
### invocation 1
=== rvisor-warden-gpu bench_gpu_poll_wake: event raised -> guest poll(-1) returns ===
iters=500/round, rounds=3, settle=2ms between events
the wake stamp is the guest's clock_gettime, so it includes that trap's entry half

notification path          | round | p50 (us) | p95 (us) | p99 (us) | mean (us)
mock driver (in-process)   |     1 |    91.47 |   156.78 |   189.89 |    100.78
gpuio broker (pipe)        |     1 |   203.06 |   338.86 |   409.79 |    224.43
mock driver (in-process)   |     2 |   106.54 |   173.34 |   221.01 |    115.80
gpuio broker (pipe)        |     2 |   204.18 |   326.88 |   385.42 |    220.40
mock driver (in-process)   |     3 |   122.28 |   185.34 |   226.34 |    130.64
gpuio broker (pipe)        |     3 |   206.99 |   310.36 |   371.21 |    220.21

p50 spread across rounds: mock 91.47..122.28 us, gpuio broker 203.06..206.99 us

### invocation 2
=== rvisor-warden-gpu bench_gpu_poll_wake: event raised -> guest poll(-1) returns ===
iters=500/round, rounds=3, settle=2ms between events
the wake stamp is the guest's clock_gettime, so it includes that trap's entry half

notification path          | round | p50 (us) | p95 (us) | p99 (us) | mean (us)
mock driver (in-process)   |     1 |    98.98 |   154.65 |   195.60 |    105.51
gpuio broker (pipe)        |     1 |   215.66 |   312.92 |   355.69 |    225.44
mock driver (in-process)   |     2 |   106.44 |   164.20 |   252.82 |    116.05
gpuio broker (pipe)        |     2 |   218.63 |   323.02 |   395.42 |    231.30
mock driver (in-process)   |     3 |   123.58 |   188.43 |   263.60 |    133.73
gpuio broker (pipe)        |     3 |   215.98 |   319.14 |   418.79 |    229.65

p50 spread across rounds: mock 98.98..123.58 us, gpuio broker 215.66..218.63 us
```

---

## Pending: native NVIDIA confirmation probe

Nothing in this section has run on an NVIDIA Linux host yet; no number below comes from one.
The probe is committed so one short rental answers the questions the GPU design rests on.

### What it answers

One command, `crates/rvisor-warden-gpu/tools/native_gpu_probe.sh`, builds and runs every
step with a timeout and prints one raw report. Steps are independent: each prints its exit
status, `errno`, NV status or `CUresult`, and a failing or hanging step never stops the next.
The Rust probes run as separate processes (`native_gpu_probe --only env|q2|q3-sysmem|
q3-vidmem|q4-flags0|q4-mps`), each under its own timeout, so a hang or a fault in one
loses only that one.

| Report section | Question | Code |
|---|---|---|
| `q1` | `cudaMallocManaged` + kernel launch natively and under `runsc --nvproxy` on `systrap`, `ptrace`, `kvm` (if `/dev/kvm`): exit status and wall time, 3 runs each (timed without runsc debug logging; after a failure the platform's remaining runs are skipped and one `--debug` rerun prints a log excerpt) | `tools/native_gpu_probe/cuda_uvm.cu`; `runsc` gets an OCI bundle over the read-only host root with the `/dev/nvidia*` nodes listed as devices |
| `q2` | p50/p95/p99 of a real RM control (`NV0000_CTRL_CMD_SYSTEM_GET_FEATURES`, 4 B, and `..._GET_BUILD_VERSION_V2`) issued directly vs. through the `rvisor-warden-gpuio` broker (SHM ring and UDS), same run, 3 rounds x 2,000 calls, plus `FIONREAD` on a pipe as the transport-only baseline | `rvisor-warden-gpuio` example `native_gpu_probe` |
| `q3` | `NV_ESC_RM_MAP_MEMORY` on a 2 MiB `NV01_MEMORY_SYSTEM` (mapping fd `/dev/nvidiactl`) and `NV01_MEMORY_LOCAL_USER` (mapping fd `/dev/nvidia#`) object, then `mmap` in the issuing process and in a second process that got the fd over `SCM_RIGHTS`; bytes written on each side checked on the other. Run with the ioctls issued in-process and through the broker (`map_transient` in the broker, `export_fd` to the mapper; as the broker's own mapping is not readable from the probe, a third process maps the same fd and checks the second's bytes). A failed mmap or bytes that do not cross make the `RESULT` line an error | same example |
| `q4` | `UVM_INITIALIZE` (flags `0` and `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE`) and `UVM_MM_INITIALIZE` in the issuer, `mmap(addr == offset)` of the UVM fd in a second process, `UVM_VALIDATE_VA_RANGE` from both sides; in-process and through the broker | same example |
| `q5` | `cuda-checkpoint --toggle` and `--action lock/checkpoint/restore/unlock` timings on a child holding 1 GiB; driver API (`cuCheckpointProcessLock/Checkpoint/Restore/Unlock`, `GetRestoreThreadId`) result codes and timings at 256 MiB and 2 GiB; refusal with managed memory present; `cuCheckpointOperationComplete` presence (dlsym); Custom Storage checkpoint+restore with and without the target frozen (`SIGSTOP`) during the copies, each copy under a 30 s watchdog | `tools/native_gpu_probe/ckpt.c` |
| `q6` | kernel, CPU, driver (`/proc/driver/nvidia/version`), GPU model, MIG mode, `nvidia-smi -q` head (serial, UUID, PDI, board id and PCI bus/device/domain lines redacted; the probe prints PCI vendor/device ids, never the bus address), toolkit, `runsc` and its supported drivers, the ABI profile selected | script + example |

The example selects struct layouts from `rvisor-warden-gpu::abi` by the running driver
version: an exact version-tree match; else the newest profile of the same driver branch
("same-branch fallback"); else, for R570 and newer, the nearest older profile
("unqualified, nearest-lower fallback": every layout and control size the probe uses is
identical from 570.133.07 through 620.70.10); else it fails closed with the reason and
skips the RM/UVM probes. `--abi-profile <tree version>` overrides the choice.
The RM sequences follow what gVisor's nvproxy forwards and tinygrad's NV backend issues.
The Custom Storage test is compiled only against CUDA 13.4+ headers; with older headers the
script rebuilds without it and the report says so.

### Rental request

- **Shape:** 1x x86-64 Linux host with 1x NVIDIA GPU (Turing or newer) on the native
  driver: bare metal, or a VM with full GPU passthrough (not vGPU, not WSL). MIG off. Bare
  metal preferred so `/dev/kvm` exists for the `runsc --platform=kvm` row. 8+ GiB host RAM
  above the GPU's VRAM size is plenty.
- **Driver:** NVIDIA open kernel module (`/proc/driver/nvidia/version` says "Open Kernel
  Module"), `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm` present. Preferred
  `615.78.08` (an exact qualified profile here, on `runsc`'s supported list, and R615 has
  Custom Storage); acceptable: any R570-or-newer driver on `runsc nvproxy
  list-supported-drivers` (for example `580.105.08` or `590.48.01`; below R615 the Custom
  Storage rows report "absent").
- **Install:** CUDA toolkit matching the driver (`nvcc`, `cuda.h`; 13.4+ for Custom
  Storage), `cuda-checkpoint` on `PATH` (NVIDIA/cuda-checkpoint `bin/x86_64_Linux`), a
  recent gVisor `runsc` release on `PATH`, `rustup` (the repo pins the toolchain), `gcc`,
  `git`; root or passwordless `sudo` (only `runsc` needs it). Docker and
  nvidia-container-toolkit are not needed.
- **Command, from a clean checkout:**
  `crates/rvisor-warden-gpu/tools/native_gpu_probe.sh 2>&1 | tee native_gpu_probe.txt`
- **Duration:** expected about 10 minutes for the script (release build of the gpuio
  examples, the probes, 9 `runsc` runs, the checkpoint steps, `ipc_bench`); this is an
  estimate, not measured on such a host. Worst case is bounded: `PROBE_BUDGET_S` (default
  1800 s) caps the whole run, each step's timeout is cut to what is left, and steps past it
  are reported as skipped, so the script ends within about 30 minutes plus a 10 s kill grace.
  The steps run most-important first (environment, Rust probes q2-q4, q1, q5, `ipc_bench`).
  With installs, ask for a 45-minute rental.

Commit `native_gpu_probe.txt` here as raw output with the commit it ran at, after checking
it for anything host-identifying.

### Verified without a GPU

Here (x86-64, WSL2 Linux 6.18, no `/dev/nvidia*`):
`crates/rvisor-warden-gpu/tools/native_gpu_probe.sh --self-test` exits `0`. It runs the
example's `--self-test` (argument parsing, ABI version policy, ioctl encodings, latency
statistics, the broker hop against a pipe, the issuer ioctl path with a nested pointer via
`SIOCGIFCONF`, `SCM_RIGHTS` + `mmap` of a `memfd` in-process and through the broker), the
no-GPU path ("no NVIDIA device nodes", exit `0`), `cuda_uvm` natively over `/dev/dxg`,
`ckpt` (where `cuCheckpointProcessLock` returns `801`), and a `runsc` bundle smoke run of
a copy of `true` placed in the script's work directory on `systrap`, `ptrace` and `kvm`
without `--nvproxy` (this fails with `permission denied` if the work directory is not
world-readable, which is how the q1 runs would fail). None of that exercises
`/dev/nvidia*`, so the RM, UVM, `runsc --nvproxy` and checkpoint rows remain unverified.
