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

## Native NVIDIA confirmation probe: what it is and how to run it

This section describes the probe and holds no numbers. Its first run on an NVIDIA Linux host is
recorded at the end of this file ("Native NVIDIA confirmation probe: first run").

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

---

## Native NVIDIA confirmation probe: first run (2026-11-29, driver 580.95.05)

- **Command:** `crates/rvisor-warden-gpu/tools/native_gpu_probe.sh 2>&1 | tee native_gpu_probe.txt`, from a clean clone of `main` at `cd82f28`, with `PATH=/usr/local/cuda/bin:$PATH CUDA_HOME=/usr/local/cuda`. One run (the rounds and repeats are the script's own), exit status 0, every step `exit=0`; 55 s between the start and finish times reported on issue #134. Run by the orchestrator; the output was posted on issue #134.
- **Machine:** a rented KVM virtual machine with the GPU passed through: 15 vCPUs (AMD Ryzen 7 9700X underneath), 47 GiB RAM, one NVIDIA GeForce RTX 5090 (32 GiB), Ubuntu 22.04.5, Linux 6.8.0-59-generic, NVIDIA open kernel module 580.95.05, `/dev/kvm` present, root. Toolchain: rustc 1.100.0, release profile; CUDA toolkit 13.0 (`nvcc` 13.0.88); `cuda-checkpoint` 580.95.05; `runsc release-20261123.2`.
- **ABI profile:** 580.95.05 has no profile of its own; the probe used the R580 profile (`580.196.11`) as a same-branch fallback, labelled unqualified. Every RM and UVM call the probe makes returned `NV_OK` with it.
- **A virtual machine, not bare metal:** the microsecond numbers below are from a KVM guest. The same-run deltas are the result; the absolute values would move on bare metal.

### What it measured

| question | result |
|---|---|
| `q1` unified memory + kernel launch, wall time, 3 runs each | native 1377–1462 ms; `runsc --nvproxy` systrap 1414–1421 ms, ptrace 1419–1426 ms, kvm 1732–1759 ms; every run `exit=0`; the three native runs print `mismatches=0`, and the program exits 1 on a mismatch, which is what the `runsc` runs' `exit=0` rests on |
| `q2` broker hop on a real RM control (`NV0000_CTRL_CMD_SYSTEM_GET_FEATURES`, 4 B), p50, 3 rounds x 2,000 calls | direct 1.09 us (1.09–1.10); broker SHM ring 1.32 us (1.32–1.33), +0.23 us; broker UDS 10.86 us (10.63–11.13), +9.77 us |
| `q2` same, `GET_BUILD_VERSION_V2` (1032 B) | direct 0.44 us; ring 0.68 us, +0.24 us; UDS 9.66 us (5.17–9.67) |
| `q3` `RM_MAP_MEMORY` then `mmap` in a second process that got the descriptor over `SCM_RIGHTS` | works for system memory (`NV01_MEMORY_SYSTEM`, mapping fd `/dev/nvidiactl`) and video memory (`NV01_MEMORY_LOCAL_USER`, mapping fd `/dev/nvidia0`), with the map ioctl issued in-process and through the broker; bytes cross between the issuer and the mapper in the in-process case, and between two mappers in the broker case (the broker's own mapping is not readable from the probe); a third process can map the same descriptor again |
| `q4` UVM, `UVM_INITIALIZE` flags `0` in the issuer | the second process's `mmap(addr == offset)` fails with `EOPNOTSUPP` (95); the issuer's `UVM_VALIDATE_VA_RANGE` on that range is `NV_ERR_INVALID_ADDRESS` |
| `q4` UVM, flags `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE` (`0x2`) | the second process's `mmap(addr == offset)` succeeds and is writable; the issuer validates the range (`NV_OK`); `UVM_MM_INITIALIZE` returns `NV_WARN_NOTHING_TO_DO` from both; the issuer cannot map the same range (`EADDRINUSE`, shown in the direct rows only); after the mapper exits the range is invalid again. The broker rows show the same except the issuer's own `mmap`, which they do not attempt |
| `q5` checkpoint driver API, child holding 256 MiB / 2048 MiB | lock 0.13 / 0.12 ms, checkpoint 170 / 452 ms, restore 97 / 197 ms, unlock 0.8 / 1.0 ms; lock-to-unlock pause 268 / 651 ms; the child verifies its memory afterwards |
| `q5` `cuda-checkpoint` CLI, child holding 1024 MiB | `--toggle` suspend 520 ms, resume 1199 ms; `--action checkpoint` 513 ms, `restore` 1190 ms |
| `q5` child with managed (UVM) memory | `cuCheckpointProcessCheckpoint` returns `CUDA_ERROR_NOT_SUPPORTED` (801); unlock succeeds and the child is healthy |
| `q5` Custom Storage | not measured: not compiled (toolkit 13.0; needs 13.4 headers) and `cuCheckpointOperationComplete` is absent from this driver's `libcuda.so.1` |
| `ipc_bench` on this machine, 64 B, C=1 | `shm_futex_spin` 0.28 us p50; `uds_arena_direct` 4.02 us; `shm_futex_pure` 6.81 us |

### What it decides

- **A broker in its own process can carry the device ioctls.** The ring adds a fixed 0.23–0.24 us to a real RM control in the same run, with no overlap between the direct and ring spreads: 21% on the 1.09 us control and 55% on the 0.44 us one. The hybrid transport (ring for ioctls, UDS for control) stands; the UDS fallback costs 5–10 us per call and stays a fallback. What that hop is as a share of a real CUDA workload's ioctl time is not measured here.
- **The stub maps, the broker issues.** A descriptor on which another process issued `RM_MAP_MEMORY` can be passed and mapped, so `MapSource::Device` with the broker exporting the descriptor is the mechanism for device memory, for system and video memory alike.
- **UVM needs the multi-process sharing flag,** set by whoever issues `UVM_INITIALIZE` (the broker). Without it a second process cannot map the UVM descriptor at all. With it the mapping process's range is valid in the issuer's va_space. The proxy already forces the flag and hides it from the guest. Inferred, not exercised by the probe: that this is enough for `UVM_REGISTER_CHANNEL` and `UVM_MAP_EXTERNAL_ALLOCATION` issued by the broker.
- **The default checkpoint works on R580 and its pause grows with device memory in use** (268 ms at 256 MiB, 651 ms at 2048 MiB on this card); unified memory is refused cleanly before any state is lost, as the snapshot gate assumes.
- **`runsc --nvproxy` runs the unified-memory program correctly on all three of its platforms.** Its cost on systrap and ptrace is not resolved by this run: the six sandboxed runs (1414–1426 ms) sit inside native's spread (1377–1462 ms) only because of one slow first native run, and are 36–49 ms above the two warm native runs (1377, 1378 ms). On its KVM platform it is about 360 ms slower by medians (1737 ms against 1378 ms); the machine is itself a KVM guest, so that is nested virtualisation. The workload is dominated by CUDA start-up: an existence proof, not a throughput comparison.

### Not answered by this run

- Custom Storage (the run shows the symbol absent on 580.95.05 and the toolkit headers too old; that R615 with a 13.4 toolkit has it is from NVIDIA's documentation, not from this output): whether the target's threads can be frozen during the copy, and peak host memory.
- Bare-metal absolute latencies; a second GPU (UUID-remap restore); MIG.
- Anything about rvisor's own proxy path: the probe does not exercise `NvidiaProxy`.

### Raw output

Cargo's `Updating`, `Downloading`, `Downloaded` and per-crate `Compiling` lines and its two unused-workspace-dependency warnings are removed; the two lines the setup script printed before the probe's own output are removed; the `GPU ...` heading line of `nvidia-smi -q` is redacted. The `gpu_id=0x7` lines are left as printed: the driver builds that id from the virtual machine's PCI bus and device numbers, so it is the guest's virtual slot, which is also on issue #134. Nothing else is changed. The complete output is on issue #134.

The command no longer reproduces on that machine as it stood: after this run the image's own upgrade replaced the system NVIDIA userspace (`580.178.04`) under the loaded `580.95.05` module and removed that module's GSP firmware. See `docs/roadmap/gpu.md`, "Traps".

```
mode: probe

######## q6 environment ########
kernel: Linux 6.8.0-59-generic x86_64
PRETTY_NAME="Ubuntu 22.04.5 LTS"
CPU(s):                               15
Model name:                           AMD Ryzen 7 9700X 8-Core Processor
Thread(s) per core:                   1
Core(s) per socket:                   1
Socket(s):                            15
NUMA node(s):                         1
MemTotal:       49524080 kB
/proc/driver/nvidia/version:
NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.95.05  Release Build  (dvs-builder@U22-I3-B17-02-5)  Tue Sep 23 09:55:41 UTC 2025
GCC version:  gcc version 12.3.0 (Ubuntu 12.3.0-1ubuntu1~22.04) 
crw-rw-rw- 1 root root 195, 254 Nov 29 19:08 /dev/nvidia-modeset
crw-rw-rw- 1 root root 236,   0 Nov 29 19:08 /dev/nvidia-uvm
crw-rw-rw- 1 root root 236,   1 Nov 29 19:08 /dev/nvidia-uvm-tools
crw-rw-rw- 1 root root 195,   0 Nov 29 19:08 /dev/nvidia0
crw-rw-rw- 1 root root 195, 255 Nov 29 19:08 /dev/nvidiactl

/dev/nvidia-caps:
total 0
cr-------- 1 root root 239, 1 Nov 29 19:09 nvidia-cap1
cr--r--r-- 1 root root 239, 2 Nov 29 19:09 nvidia-cap2

/dev/nvidia-caps:
total 0
cr-------- 1 root root 239, 1 Nov 29 19:09 nvidia-cap1
cr--r--r-- 1 root root 239, 2 Nov 29 19:09 nvidia-cap2
nvidia_uvm           2158592  0
nvidia_drm            139264  0
nvidia_modeset       1814528  1 nvidia_drm
nvidia              14376960  2 nvidia_uvm,nvidia_modeset
name, driver_version, memory.total [MiB], mig.mode.current, persistence_mode, compute_mode, pci.device_id
NVIDIA GeForce RTX 5090, 580.95.05, 32607 MiB, [N/A], Disabled, Default, 0x2B8510DE

==============NVSMI LOG==============

Timestamp                                 : Sun Nov 29 19:21:32 2026
Driver Version                            : 580.95.05
CUDA Version                              : 13.0

Attached GPUs                             : 1
GPU <redacted>
    Product Name                          : NVIDIA GeForce RTX 5090
    Product Brand                         : GeForce
    Product Architecture                  : Blackwell
    Display Mode                          : Requested functionality has been deprecated
    Display Attached                      : No
    Display Active                        : Disabled
    Persistence Mode                      : Disabled
    Addressing Mode                       : HMM
    MIG Mode
        Current                           : N/A
        Pending                           : N/A
    Accounting Mode                       : Disabled
    Accounting Mode Buffer Size           : 4000
    Driver Model
        Current                           : N/A
        Pending                           : N/A
    Serial Number                         : <redacted>
    GPU UUID                              : <redacted>
    GPU PDI                               : <redacted>
    Minor Number                          : 0
    VBIOS Version                         : 98.02.2E.40.E1
    MultiGPU Board                        : No
    Board ID                              : <redacted>
    Board Part Number                     : <redacted>
    GPU Part Number                       : <redacted>
    FRU Part Number                       : N/A
    Platform Info
        Chassis Serial Number             : <redacted>
        Slot Number                       : 0
        Tray Index                        : 0
        Host ID                           : 1
        Peer Type                         : Direct Connected
        Module Id                         : <redacted>
        GPU Fabric GUID                   : <redacted>
    Inforom Version
        Image Version                     : G005.0000.98.01
        OEM Object                        : 2.1
        ECC Object                        : N/A
        Power Management Object           : N/A
    Inforom BBX Object Flush
        Latest Timestamp                  : N/A
        Latest Duration                   : N/A
    GPU Operation Mode
        Current                           : N/A
        Pending                           : N/A
    GPU C2C Mode                          : Disabled
    GPU Virtualization Mode
        Virtualization Mode               : Pass-Through
        Host VGPU Mode                    : N/A
        vGPU Heterogeneous Mode           : N/A
    GPU Recovery Action                   : None
CUDA_HOME: /usr/local/cuda
Cuda compilation tools, release 13.0, V13.0.88
Build cuda_13.0.r13.0/compiler.36424714_0
cuda-checkpoint: /usr/local/bin/cuda-checkpoint
CUDA checkpoint and restore utility.
Version 580.95.05. Copyright (C) 2025 NVIDIA Corporation. All rights reserved.

Operations:
--get-state --pid <pid>
runsc version release-20261123.2
spec: 1.2.1
runsc nvproxy supported drivers: 535.129.03 535.183.06 535.247.01 535.261.03 535.274.02 535.288.01 535.309.01 550.90.12 570.124.06 570.133.20 570.172.08 570.195.03 580.65.06 580.95.05 580.105.08 580.126.09 580.126.20 580.159.03 580.159.04 580.167.08 580.173.02 580.173.10 580.178.04 580.196.07 590.48.01 595.112.07 610.57.04 615.15.00 615.62.00 615.71.09 615.71.10 615.78.08 620.06.00 620.30.00 620.32.00 620.47.00 620.51.00 620.51.03 620.70.06 
/dev/kvm: present
rustc 1.100.0 (0ef1bc386 2026-11-09)

######## build ########
--- cargo build native_gpu_probe + ipc_bench
$ cargo build --release --manifest-path ./Cargo.toml -p rvisor-warden-gpuio --example native_gpu_probe --example ipc_bench
    Finished `release` profile [optimized] target(s) in 9.06s
--- cargo build native_gpu_probe + ipc_bench: exit=0 wall_ms=9105
--- nvcc cuda_uvm.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=401
--- cc ckpt.c
$ cc -O2 -I/usr/local/cuda/include -L/usr/local/cuda/lib64/stubs -o $WORK/ckpt ./crates/rvisor-warden-gpu/tools/native_gpu_probe/ckpt.c -lcuda -ldl -lpthread
--- cc ckpt.c: exit=0 wall_ms=82

######## q2-q4 + probe environment: native_gpu_probe ########
--- native_gpu_probe --only env
$ ./target/release/examples/native_gpu_probe --only env
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 6.8.0-59-generic
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.95.05  Release Build  (dvs-builder@U22-I3-B17-02-5)  Tue Sep 23 09:55:41 UTC 2025
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 236:0
  /dev/nvidia-uvm-tools 236:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 580.95.05 -> profile R580 (same-branch fallback to 580.196.11 (unqualified))
  RM build version: 580.95.05
  card minor=0 gpu_id=0x7 vendor=0x10de device=0x2b85 fb_size=32768 MiB

native_gpu_probe: done, 0 probe(s) reported errors
--- native_gpu_probe --only env: exit=0 wall_ms=1
--- native_gpu_probe --only q2
$ ./target/release/examples/native_gpu_probe --only q2
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 6.8.0-59-generic
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.95.05  Release Build  (dvs-builder@U22-I3-B17-02-5)  Tue Sep 23 09:55:41 UTC 2025
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 236:0
  /dev/nvidia-uvm-tools 236:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 580.95.05 -> profile R580 (same-branch fallback to 580.196.11 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.07us p95=0.08us p99=0.09us mean=0.07us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.30us p95=0.36us p99=0.39us mean=0.30us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=9.09us p95=10.42us p99=13.79us mean=8.27us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.07us p95=0.07us p99=0.07us mean=0.07us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.32us p95=0.39us p99=0.42us mean=0.32us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=5.26us p95=9.87us p99=11.19us mean=6.68us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.07us p95=0.07us p99=0.07us mean=0.07us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.30us p95=0.37us p99=0.40us mean=0.30us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=5.17us p95=6.40us p99=9.80us mean=5.33us
  hop FIONREAD(pipe) summary direct           median_p50=0.07us p50_spread=0.07..0.07us median_p95=0.07us median_p99=0.07us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.30us p50_spread=0.30..0.32us median_p95=0.37us median_p99=0.40us delta_vs_direct=+0.23us
  hop FIONREAD(pipe) summary broker_uds       median_p50=5.26us p50_spread=5.17..9.09us median_p95=9.87us median_p99=11.19us delta_vs_direct=+5.19us
    root clients: direct=0xc1d00093 broker=0xc1d00094
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=1.09us p95=1.11us p99=1.12us mean=1.11us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=1.32us p95=1.53us p99=1.59us mean=1.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=10.63us p95=11.10us p99=12.28us mean=10.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=1.10us p95=1.11us p99=1.13us mean=1.10us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=1.33us p95=1.55us p99=1.65us mean=1.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=10.86us p95=11.08us p99=12.16us mean=10.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=1.09us p95=1.10us p99=1.11us mean=1.09us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=1.32us p95=1.54us p99=1.59us mean=1.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=11.13us p95=12.23us p99=14.00us mean=11.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=1.09us p50_spread=1.09..1.10us median_p95=1.11us median_p99=1.12us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=1.32us p50_spread=1.32..1.33us median_p95=1.54us median_p99=1.59us delta_vs_direct=+0.23us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=10.86us p50_spread=10.63..11.13us median_p95=11.10us median_p99=12.28us delta_vs_direct=+9.77us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=0.44us p95=0.44us p99=0.45us mean=0.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=0.67us p95=0.78us p99=0.82us mean=0.67us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=5.17us p95=9.98us p99=11.13us mean=5.95us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=0.43us p95=0.44us p99=0.45us mean=0.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=0.68us p95=0.79us p99=0.82us mean=0.69us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=9.66us p95=10.24us p99=12.07us mean=9.28us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=0.44us p95=0.44us p99=0.45us mean=0.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=0.68us p95=0.78us p99=0.81us mean=0.69us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=9.67us p95=10.25us p99=11.80us mean=9.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=0.44us p50_spread=0.43..0.44us median_p95=0.44us median_p99=0.45us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=0.68us p50_spread=0.67..0.68us median_p95=0.78us median_p99=0.82us delta_vs_direct=+0.24us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=9.66us p50_spread=5.17..9.67us median_p95=10.24us median_p99=11.80us delta_vs_direct=+9.22us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
--- native_gpu_probe --only q2: exit=0 wall_ms=204
--- native_gpu_probe --only q3-sysmem
$ ./target/release/examples/native_gpu_probe --only q3-sysmem
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 6.8.0-59-generic
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.95.05  Release Build  (dvs-builder@U22-I3-B17-02-5)  Tue Sep 23 09:55:41 UTC 2025
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 236:0
  /dev/nvidia-uvm-tools 236:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 580.95.05 -> profile R580 (same-branch fallback to 580.196.11 (unqualified))

== q3-sysmem: device-descriptor mmap across processes ==
  -- q3-sysmem sysmem NV01_MEMORY_SYSTEM via /dev/nvidiactl direct
    session: minor=0 gpu_id=0x7 device_instance=0 vendor=0x10de device=0x2b85
    RM_MAP_MEMORY: ok len=2097152 pLinearAddress=0x2b385f000 mapfd=5
    direct issuer mmap: ok
    second process (got fd via SCM_RIGHTS): mmap=ok addr=0x7d738ea00000 read@0=727669736f722d70726f62652d412121 sees_issuer_write=yes own_write_readback=yes
    issuer sees second-process write: yes (read@16=727669736f722d70726f62652d422121)
    second process exit: exit status: 0
  RESULT q3-sysmem sysmem NV01_MEMORY_SYSTEM via /dev/nvidiactl direct: ok
  -- q3-sysmem sysmem NV01_MEMORY_SYSTEM via /dev/nvidiactl broker
    session: minor=0 gpu_id=0x7 device_instance=0 vendor=0x10de device=0x2b85
    RM_MAP_MEMORY: ok len=2097152 pLinearAddress=0x279082000 mapfd=13
    second process (got fd via SCM_RIGHTS): mmap=ok addr=0x72d8db200000 read@0=00000000000000000000000000000000 own_write_readback=yes
    broker map_transient ok: broker_va=0x7b6e3f1fc000 len=2097152
    broker issuer mmap: ok
    third process (same fd, second still mapped): mmap=ok addr=0x771502400000 read@0=00000000000000000000000000000000 sees_first_mapper_write=yes own_write_readback=yes
    third process exit: exit status: 0
    second process exit: exit status: 0
  RESULT q3-sysmem sysmem NV01_MEMORY_SYSTEM via /dev/nvidiactl broker: ok

native_gpu_probe: done, 0 probe(s) reported errors
--- native_gpu_probe --only q3-sysmem: exit=0 wall_ms=2456
--- native_gpu_probe --only q3-vidmem
$ ./target/release/examples/native_gpu_probe --only q3-vidmem
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 6.8.0-59-generic
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.95.05  Release Build  (dvs-builder@U22-I3-B17-02-5)  Tue Sep 23 09:55:41 UTC 2025
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 236:0
  /dev/nvidia-uvm-tools 236:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 580.95.05 -> profile R580 (same-branch fallback to 580.196.11 (unqualified))

== q3-vidmem: device-descriptor mmap across processes ==
  -- q3-vidmem vidmem NV01_MEMORY_LOCAL_USER via /dev/nvidia# direct
    session: minor=0 gpu_id=0x7 device_instance=0 vendor=0x10de device=0x2b85
    RM_MAP_MEMORY: ok len=2097152 pLinearAddress=0x380000200000 mapfd=5
    direct issuer mmap: ok
    second process (got fd via SCM_RIGHTS): mmap=ok addr=0x753406c00000 read@0=727669736f722d70726f62652d412121 sees_issuer_write=yes own_write_readback=yes
    issuer sees second-process write: yes (read@16=727669736f722d70726f62652d422121)
    second process exit: exit status: 0
  RESULT q3-vidmem vidmem NV01_MEMORY_LOCAL_USER via /dev/nvidia# direct: ok
  -- q3-vidmem vidmem NV01_MEMORY_LOCAL_USER via /dev/nvidia# broker
    session: minor=0 gpu_id=0x7 device_instance=0 vendor=0x10de device=0x2b85
    RM_MAP_MEMORY: ok len=2097152 pLinearAddress=0x380000200000 mapfd=13
    second process (got fd via SCM_RIGHTS): mmap=ok addr=0x77ec83800000 read@0=00000000000000000000000000000000 own_write_readback=yes
    broker map_transient ok: broker_va=0x7d8c1e7fc000 len=2097152
    broker issuer mmap: ok
    third process (same fd, second still mapped): mmap=ok addr=0x70f268c00000 read@0=00000000000000000000000000000000 sees_first_mapper_write=yes own_write_readback=yes
    third process exit: exit status: 0
    second process exit: exit status: 0
  RESULT q3-vidmem vidmem NV01_MEMORY_LOCAL_USER via /dev/nvidia# broker: ok

native_gpu_probe: done, 0 probe(s) reported errors
--- native_gpu_probe --only q3-vidmem: exit=0 wall_ms=2435
--- native_gpu_probe --only q4-flags0
$ ./target/release/examples/native_gpu_probe --only q4-flags0
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 6.8.0-59-generic
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.95.05  Release Build  (dvs-builder@U22-I3-B17-02-5)  Tue Sep 23 09:55:41 UTC 2025
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 236:0
  /dev/nvidia-uvm-tools 236:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 580.95.05 -> profile R580 (same-branch fallback to 580.196.11 (unqualified))

== q4-flags0: UVM, issuer initializes, second process maps ==
  -- q4-flags0 direct flags=0x0
    issuer UVM_INITIALIZE flags=0x0: 0x0(NV_OK)
    issuer UVM_MM_INITIALIZE(uvmFd=issuer fd): 0x0(NV_OK)
    second process mmap(addr=offset=0x3b0000000000): mmap=err errno=95 (Operation not supported (os error 95))
    issuer UVM_VALIDATE_VA_RANGE(second-process range): 0x1e(NV_ERR_INVALID_ADDRESS)
    issuer mmap of the same range: ok
    second process exit: exit status: 0
    issuer UVM_VALIDATE_VA_RANGE after second process exit: 0x1e(NV_ERR_INVALID_ADDRESS)
  RESULT q4-flags0 direct flags=0x0: ok
  -- q4-flags0 broker flags=0x0
    issuer UVM_INITIALIZE flags=0x0: 0x0(NV_OK)
    issuer UVM_MM_INITIALIZE(uvmFd=issuer fd): 0x0(NV_OK)
    second process mmap(addr=offset=0x3b0000000000): mmap=err errno=95 (Operation not supported (os error 95))
    issuer UVM_VALIDATE_VA_RANGE(second-process range): 0x1e(NV_ERR_INVALID_ADDRESS)
    second process exit: exit status: 0
    issuer UVM_VALIDATE_VA_RANGE after second process exit: 0x1e(NV_ERR_INVALID_ADDRESS)
  RESULT q4-flags0 broker flags=0x0: ok

native_gpu_probe: done, 0 probe(s) reported errors
--- native_gpu_probe --only q4-flags0: exit=0 wall_ms=23
--- native_gpu_probe --only q4-mps
$ ./target/release/examples/native_gpu_probe --only q4-mps
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 6.8.0-59-generic
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.95.05  Release Build  (dvs-builder@U22-I3-B17-02-5)  Tue Sep 23 09:55:41 UTC 2025
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 236:0
  /dev/nvidia-uvm-tools 236:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 580.95.05 -> profile R580 (same-branch fallback to 580.196.11 (unqualified))

== q4-mps: UVM, issuer initializes, second process maps ==
  -- q4-mps direct flags=0x2
    issuer UVM_INITIALIZE flags=0x2: 0x0(NV_OK)
    issuer UVM_MM_INITIALIZE(uvmFd=issuer fd): 0x10006(NV_WARN_NOTHING_TO_DO)
    second process mmap(addr=offset=0x3b0000000000): mmap=ok addr=0x3b0000000000 read@0=00000000000000000000000000000000 own_write_readback=yes uvm_validate_from_mapper=0x0(NV_OK) uvm_mm_initialize_from_mapper=0x10006(NV_WARN_NOTHING_TO_DO)
    issuer UVM_VALIDATE_VA_RANGE(second-process range): 0x0(NV_OK)
    issuer mmap of the same range: err errno=98 (Address already in use (os error 98))
    second process exit: exit status: 0
    issuer UVM_VALIDATE_VA_RANGE after second process exit: 0x1e(NV_ERR_INVALID_ADDRESS)
  RESULT q4-mps direct flags=0x2: ok
  -- q4-mps broker flags=0x2
    issuer UVM_INITIALIZE flags=0x2: 0x0(NV_OK)
    issuer UVM_MM_INITIALIZE(uvmFd=issuer fd): 0x10006(NV_WARN_NOTHING_TO_DO)
    second process mmap(addr=offset=0x3b0000000000): mmap=ok addr=0x3b0000000000 read@0=00000000000000000000000000000000 own_write_readback=yes uvm_validate_from_mapper=0x0(NV_OK) uvm_mm_initialize_from_mapper=0x10006(NV_WARN_NOTHING_TO_DO)
    issuer UVM_VALIDATE_VA_RANGE(second-process range): 0x0(NV_OK)
    second process exit: exit status: 0
    issuer UVM_VALIDATE_VA_RANGE after second process exit: 0x1e(NV_ERR_INVALID_ADDRESS)
  RESULT q4-mps broker flags=0x2: ok

native_gpu_probe: done, 0 probe(s) reported errors
--- native_gpu_probe --only q4-mps: exit=0 wall_ms=23

######## q1 unified memory + kernel: native vs runsc --nvproxy ########
--- q1 native run 1
$ $WORK/cuda_uvm
cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
--- q1 native run 1: exit=0 wall_ms=1462
--- q1 native run 2
$ $WORK/cuda_uvm
cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
--- q1 native run 2: exit=0 wall_ms=1377
--- q1 native run 3
$ $WORK/cuda_uvm
cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
--- q1 native run 3: exit=0 wall_ms=1378
--- q1 runsc --nvproxy --platform=systrap run 1
$ /usr/bin/runsc --root $WORK/runsc-root-systrap --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/bundle rvisor-probe-systrap-12794-1
--- q1 runsc --nvproxy --platform=systrap run 1: exit=0 wall_ms=1414
--- q1 runsc --nvproxy --platform=systrap run 2
$ /usr/bin/runsc --root $WORK/runsc-root-systrap --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/bundle rvisor-probe-systrap-12794-2
--- q1 runsc --nvproxy --platform=systrap run 2: exit=0 wall_ms=1421
--- q1 runsc --nvproxy --platform=systrap run 3
$ /usr/bin/runsc --root $WORK/runsc-root-systrap --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/bundle rvisor-probe-systrap-12794-3
--- q1 runsc --nvproxy --platform=systrap run 3: exit=0 wall_ms=1416
--- q1 runsc --nvproxy --platform=ptrace run 1
$ /usr/bin/runsc --root $WORK/runsc-root-ptrace --platform=ptrace --network=none --ignore-cgroups --nvproxy run --bundle $WORK/bundle rvisor-probe-ptrace-12794-1
--- q1 runsc --nvproxy --platform=ptrace run 1: exit=0 wall_ms=1426
--- q1 runsc --nvproxy --platform=ptrace run 2
$ /usr/bin/runsc --root $WORK/runsc-root-ptrace --platform=ptrace --network=none --ignore-cgroups --nvproxy run --bundle $WORK/bundle rvisor-probe-ptrace-12794-2
--- q1 runsc --nvproxy --platform=ptrace run 2: exit=0 wall_ms=1422
--- q1 runsc --nvproxy --platform=ptrace run 3
$ /usr/bin/runsc --root $WORK/runsc-root-ptrace --platform=ptrace --network=none --ignore-cgroups --nvproxy run --bundle $WORK/bundle rvisor-probe-ptrace-12794-3
--- q1 runsc --nvproxy --platform=ptrace run 3: exit=0 wall_ms=1419
--- q1 runsc --nvproxy --platform=kvm run 1
$ /usr/bin/runsc --root $WORK/runsc-root-kvm --platform=kvm --network=none --ignore-cgroups --nvproxy run --bundle $WORK/bundle rvisor-probe-kvm-12794-1
--- q1 runsc --nvproxy --platform=kvm run 1: exit=0 wall_ms=1759
--- q1 runsc --nvproxy --platform=kvm run 2
$ /usr/bin/runsc --root $WORK/runsc-root-kvm --platform=kvm --network=none --ignore-cgroups --nvproxy run --bundle $WORK/bundle rvisor-probe-kvm-12794-2
--- q1 runsc --nvproxy --platform=kvm run 2: exit=0 wall_ms=1732
--- q1 runsc --nvproxy --platform=kvm run 3
$ /usr/bin/runsc --root $WORK/runsc-root-kvm --platform=kvm --network=none --ignore-cgroups --nvproxy run --bundle $WORK/bundle rvisor-probe-kvm-12794-3
--- q1 runsc --nvproxy --platform=kvm run 3: exit=0 wall_ms=1737

######## q5 checkpoint ########
--- ckpt symbols
$ $WORK/ckpt symbols
  cuInit                             CUDA_SUCCESS (0) 1049.37 ms
  cuDriverGetVersion: CUDA_SUCCESS -> 0
  compiled against CUDA_VERSION 13000
  dlsym cuCheckpointProcessGetState            present
  dlsym cuCheckpointProcessLock                present
  dlsym cuCheckpointProcessCheckpoint          present
  dlsym cuCheckpointProcessRestore             present
  dlsym cuCheckpointProcessUnlock              present
  dlsym cuCheckpointProcessGetRestoreThreadId  present
  dlsym cuCheckpointOperationComplete          absent
--- ckpt symbols: exit=0 wall_ms=1265
--- cuda-checkpoint CLI on a child holding 1024 MiB
READY pid=14087 mib=1024
--- cuda-checkpoint --get-state
$ cuda-checkpoint --get-state --pid 14087
running
--- cuda-checkpoint --get-state: exit=0 wall_ms=10
--- cuda-checkpoint --toggle (suspend)
$ cuda-checkpoint --toggle --pid 14087
--- cuda-checkpoint --toggle (suspend): exit=0 wall_ms=520
--- cuda-checkpoint --get-state
$ cuda-checkpoint --get-state --pid 14087
checkpointed
--- cuda-checkpoint --get-state: exit=0 wall_ms=1265
--- cuda-checkpoint --toggle (resume)
$ cuda-checkpoint --toggle --pid 14087
--- cuda-checkpoint --toggle (resume): exit=0 wall_ms=1199
--- cuda-checkpoint --get-state
$ cuda-checkpoint --get-state --pid 14087
running
--- cuda-checkpoint --get-state: exit=0 wall_ms=10
--- cuda-checkpoint --action lock
$ cuda-checkpoint --action lock --pid 14087
--- cuda-checkpoint --action lock: exit=0 wall_ms=10
--- cuda-checkpoint --action checkpoint
$ cuda-checkpoint --action checkpoint --pid 14087
--- cuda-checkpoint --action checkpoint: exit=0 wall_ms=513
--- cuda-checkpoint --action restore
$ cuda-checkpoint --action restore --pid 14087
--- cuda-checkpoint --action restore: exit=0 wall_ms=1190
--- cuda-checkpoint --action unlock
$ cuda-checkpoint --action unlock --pid 14087
--- cuda-checkpoint --action unlock: exit=0 wall_ms=12
hold child output:
READY pid=14087 mib=1024
VERIFY ok
--- ckpt api 256 MiB
$ $WORK/ckpt api 256
  child pid=14276 holds 256 MiB device memory
  parent cuInit                      CUDA_SUCCESS (0) 7.17 ms
  state before: 0(RUNNING)
  cuCheckpointProcessLock            CUDA_SUCCESS (0) 0.13 ms
  state: 1(LOCKED)
  cuCheckpointProcessGetRestoreThreadId CUDA_SUCCESS (0) 0.00 ms
  restore thread tid=14277
  cuCheckpointProcessCheckpoint      CUDA_SUCCESS (0) 169.98 ms
  state: 2(CHECKPOINTED)
  cuCheckpointProcessRestore         CUDA_SUCCESS (0) 96.86 ms
  state: 1(LOCKED)
  cuCheckpointProcessUnlock          CUDA_SUCCESS (0) 0.82 ms
  state: 0(RUNNING)
  lock->unlock pause: 268.12 ms
  child verify after the sequence: ok
--- ckpt api 256 MiB: exit=0 wall_ms=1779
--- ckpt api 2048 MiB
$ $WORK/ckpt api 2048
  child pid=14300 holds 2048 MiB device memory
  parent cuInit                      CUDA_SUCCESS (0) 7.93 ms
  state before: 0(RUNNING)
  cuCheckpointProcessLock            CUDA_SUCCESS (0) 0.12 ms
  state: 1(LOCKED)
  cuCheckpointProcessGetRestoreThreadId CUDA_SUCCESS (0) 0.01 ms
  restore thread tid=14301
  cuCheckpointProcessCheckpoint      CUDA_SUCCESS (0) 452.11 ms
  state: 2(CHECKPOINTED)
  cuCheckpointProcessRestore         CUDA_SUCCESS (0) 197.00 ms
  state: 1(LOCKED)
  cuCheckpointProcessUnlock          CUDA_SUCCESS (0) 1.04 ms
  state: 0(RUNNING)
  lock->unlock pause: 650.69 ms
  child verify after the sequence: ok
--- ckpt api 2048 MiB: exit=0 wall_ms=2595
--- ckpt uvm (expect refusal)
$ $WORK/ckpt uvm
  child pid=14324 holds 64 MiB device memory + 64 MiB managed (UVM)
  parent cuInit                      CUDA_SUCCESS (0) 7.37 ms
  state before: 0(RUNNING)
  cuCheckpointProcessLock            CUDA_SUCCESS (0) 0.17 ms
  state: 1(LOCKED)
  cuCheckpointProcessGetRestoreThreadId CUDA_SUCCESS (0) 0.00 ms
  restore thread tid=14325
  cuCheckpointProcessCheckpoint      CUDA_ERROR_NOT_SUPPORTED (801) 76.65 ms
  state: 1(LOCKED)
  cuCheckpointProcessUnlock          CUDA_SUCCESS (0) 0.07 ms
  state: 0(RUNNING)
  lock->unlock pause: 77.04 ms
  child verify after the sequence: ok
--- ckpt uvm (expect refusal): exit=0 wall_ms=1564
--- ckpt custom 256 MiB
$ $WORK/ckpt custom 256
  Custom Storage test not compiled (CUDA_VERSION 13000, needs 13040+ headers); cuCheckpointOperationComplete in libcuda.so.1: absent
--- ckpt custom 256 MiB: exit=0 wall_ms=2
--- ckpt custom 256 MiB, target frozen during copies
$ $WORK/ckpt custom 256 freeze
  Custom Storage test not compiled (CUDA_VERSION 13000, needs 13040+ headers); cuCheckpointOperationComplete in libcuda.so.1: absent
--- ckpt custom 256 MiB, target frozen during copies: exit=0 wall_ms=1

######## broker transport baseline: ipc_bench ########
--- ipc_bench
$ ./target/release/examples/ipc_bench
transport           payload  conc     p50_us     p95_us     p99_us        ops/s        MiB/s
---------------------------------------------------------------------------------------------
uds_arena_direct       64 B     1       4.02       5.97       6.87       241112         29.4
uds_arena_pool         64 B     1      12.21      14.06      15.82        81263          9.9
shm_futex_pure         64 B     1       6.81       7.08       7.77       157515         19.2
shm_futex_spin         64 B     1       0.28       0.39       0.44      3004965        366.8
uds_copy_baseline      64 B     1       5.02       6.17       7.83       191161         23.3

uds_arena_direct       64 B     4       8.28      12.82      14.52       470896         57.5
uds_arena_pool         64 B     4      15.47      23.19      27.32       250217         30.5
shm_futex_pure         64 B     4       1.68       2.87       3.66      2189290        267.2
shm_futex_spin         64 B     4       0.43       0.58       0.67      7981344        974.3
uds_copy_baseline      64 B     4       9.22      16.27      18.50       409804         50.0

uds_arena_direct       64 B     8      15.68      34.11      44.34       446042         54.4
uds_arena_pool         64 B     8      21.40      44.07      56.87       328582         40.1
shm_futex_pure         64 B     8       2.03       4.13       5.41      2255820        275.4
shm_futex_spin         64 B     8       0.90       1.59       2.23    101818737      12429.0
uds_copy_baseline      64 B     8      23.15      46.71      60.51       312124         38.1

uds_arena_direct       64 B    16      45.02      91.53     121.49       325438         39.7
uds_arena_pool         64 B    16      45.95      99.76     132.39       307410         37.5
shm_futex_pure         64 B    16       2.20       3.79      65.45      2624588        320.4
shm_futex_spin         64 B    16       0.52       0.88       1.10     15599133       1904.2
uds_copy_baseline      64 B    16      56.95     112.50     146.62       257120         31.4

uds_arena_direct      4 KiB     1       4.76       5.42       6.65       206223       1611.1
uds_arena_pool        4 KiB     1      11.09      12.01      13.07        90637        708.1
shm_futex_pure        4 KiB     1       6.79       7.62       8.37       151493       1183.5
shm_futex_spin        4 KiB     1       0.33       0.44       0.49      5543197      43306.2
uds_copy_baseline     4 KiB     1       6.72       7.54       8.38       149740       1169.8

uds_arena_direct      4 KiB     4       8.23      13.60      15.20       471251       3681.7
uds_arena_pool        4 KiB     4      14.74      22.25      25.97       259959       2030.9
shm_futex_pure        4 KiB     4       1.66       3.40       5.88      1611152      12587.1
shm_futex_spin        4 KiB     4       0.56       0.76       0.88      6333591      49481.2
uds_copy_baseline     4 KiB     4       7.97      17.21      18.53       432979       3382.7

uds_arena_direct      4 KiB     8      15.20      32.19      41.89       467872       3655.3
uds_arena_pool        4 KiB     8      21.14      43.39      56.90       329946       2577.7
shm_futex_pure        4 KiB     8       2.08       3.83       8.35      2027622      15840.8
shm_futex_spin        4 KiB     8       0.92       1.57       2.14     85304671     666442.7
uds_copy_baseline     4 KiB     8      20.72      45.58      57.23       332301       2596.1

uds_arena_direct      4 KiB    16      43.70      91.04     121.36       333952       2609.0
uds_arena_pool        4 KiB    16      46.48     101.29     135.02       306926       2397.9
shm_futex_pure        4 KiB    16       2.21       3.88      78.41      2388603      18661.0
shm_futex_spin        4 KiB    16       0.52       0.96       1.23      6722997      52523.4
uds_copy_baseline     4 KiB    16      59.25     113.53     149.67       244883       1913.1

uds_arena_direct     64 KiB     1       4.16       5.58       7.44       241332      30166.6
uds_arena_pool       64 KiB     1      11.10      12.24      13.18        91572      11446.5
shm_futex_pure       64 KiB     1       6.67       7.77       8.01       161386      20173.2
shm_futex_spin       64 KiB     1       0.31       0.42       0.46      2847169     355896.1
uds_copy_baseline    64 KiB     1       7.34      10.14      11.99       121346      15168.2

uds_arena_direct     64 KiB     4       8.11      12.61      14.52       480989      60123.7
uds_arena_pool       64 KiB     4      14.36      22.65      27.04       264587      33073.3
shm_futex_pure       64 KiB     4       1.70       2.95       4.17      2105182     263147.8
shm_futex_spin       64 KiB     4       0.40       0.57       0.68      5146657     643332.2
uds_copy_baseline    64 KiB     4      17.98      21.78      26.62       222514      27814.3

uds_arena_direct     64 KiB     8      15.46      34.98      45.86       444288      55536.0
uds_arena_pool       64 KiB     8      21.49      44.42      58.47       318531      39816.3
shm_futex_pure       64 KiB     8       2.11       5.80       7.16      1706684     213335.5
shm_futex_spin       64 KiB     8       0.83       1.51       2.25      5575437     696929.7
uds_copy_baseline    64 KiB     8      65.66      94.98     126.00       117490      14686.2

uds_arena_direct     64 KiB    16      44.66      92.47     121.13       324523      40565.4
uds_arena_pool       64 KiB    16      45.43      98.41     128.59       314471      39308.9
shm_futex_pure       64 KiB    16       2.12       5.07      41.42      2532491     316561.4
shm_futex_spin       64 KiB    16       0.77       1.23       1.76      5547404     693425.5
uds_copy_baseline    64 KiB    16     127.23     310.69     443.23       116137      14517.1

uds_arena_direct      1 MiB     1       5.60       6.05       7.57       173965     347930.1
uds_arena_pool        1 MiB     1       8.07      10.88      12.13       119829     239657.8
shm_futex_pure        1 MiB     1       4.32       6.18       7.57       220183     440365.2
shm_futex_spin        1 MiB     1       0.27       0.37       0.44      3316076    6632151.8
uds_copy_baseline     1 MiB     1      74.84      85.01      88.46        13086      26171.9

uds_arena_direct      1 MiB     4       9.29      17.38      25.47       377347     754693.3
uds_arena_pool        1 MiB     4      12.76      21.27      27.71       288893     577785.7
shm_futex_pure        1 MiB     4       1.32       4.73       7.22      1164929    2329858.4
shm_futex_spin        1 MiB     4       0.32       0.45       0.61      8916977   17833954.7
uds_copy_baseline     1 MiB     4     318.71     377.42     398.60        12247      24494.6

uds_arena_direct      1 MiB     8      23.91      41.69      51.38       317894     635788.9
uds_arena_pool        1 MiB     8      23.53      45.93      60.87       300552     601103.4
shm_futex_pure        1 MiB     8       1.54       2.94      12.95      2352070    4704139.1
shm_futex_spin        1 MiB     8       0.46       1.10       1.97      6123113   12246225.7
uds_copy_baseline     1 MiB     8     682.85     738.25     859.83        11662      23323.8

uds_arena_direct      1 MiB    16      56.93     104.67     137.92       262733     525466.5
uds_arena_pool        1 MiB    16      63.54     120.38     148.22       234888     469775.8
shm_futex_pure        1 MiB    16       2.26       5.77      42.63      2183069    4366139.0
shm_futex_spin        1 MiB    16       0.70       1.02       2.70      4098077    8196154.5
uds_copy_baseline     1 MiB    16    1499.17    1736.98    2810.72        10537      21073.1

--- ipc_bench: exit=0 wall_ms=3400

######## summary ########
cargo build native_gpu_probe + ipc_bench: exit=0
nvcc cuda_uvm.cu: exit=0
cc ckpt.c: exit=0
native_gpu_probe --only env: exit=0
native_gpu_probe --only q2: exit=0
native_gpu_probe --only q3-sysmem: exit=0
native_gpu_probe --only q3-vidmem: exit=0
native_gpu_probe --only q4-flags0: exit=0
native_gpu_probe --only q4-mps: exit=0
q1 native run 1: exit=0
q1 native run 2: exit=0
q1 native run 3: exit=0
q1 runsc --nvproxy --platform=systrap run 1: exit=0
q1 runsc --nvproxy --platform=systrap run 2: exit=0
q1 runsc --nvproxy --platform=systrap run 3: exit=0
q1 runsc --nvproxy --platform=ptrace run 1: exit=0
q1 runsc --nvproxy --platform=ptrace run 2: exit=0
q1 runsc --nvproxy --platform=ptrace run 3: exit=0
q1 runsc --nvproxy --platform=kvm run 1: exit=0
q1 runsc --nvproxy --platform=kvm run 2: exit=0
q1 runsc --nvproxy --platform=kvm run 3: exit=0
ckpt symbols: exit=0
cuda-checkpoint --get-state: exit=0
cuda-checkpoint --toggle (suspend): exit=0
cuda-checkpoint --get-state: exit=0
cuda-checkpoint --toggle (resume): exit=0
cuda-checkpoint --get-state: exit=0
cuda-checkpoint --action lock: exit=0
cuda-checkpoint --action checkpoint: exit=0
cuda-checkpoint --action restore: exit=0
cuda-checkpoint --action unlock: exit=0
ckpt api 256 MiB: exit=0
ckpt api 2048 MiB: exit=0
ckpt uvm (expect refusal): exit=0
ckpt custom 256 MiB: exit=0
ckpt custom 256 MiB, target frozen during copies: exit=0
ipc_bench: exit=0

## Native NVIDIA ioctl trace and offline proxy audit (2026-11-29, driver 580.95.05)

### What it is and how to run it

`crates/rvisor-warden-gpu/tools/native_gpu_trace.sh` is one command from a clean checkout. It
builds an `LD_PRELOAD` recorder (`tools/native_gpu_trace/nvtrace.c`, compiled on the target
with layout tables that `nv_trace_audit --shim-tables` generates from `rvisor-warden-gpu::abi`)
and records `nvidia-smi`, `nvidia-smi -q`, `nvidia-smi --query-gpu=... --format=csv`,
`tools/native_gpu_probe/cuda_plain.cu` (`cudaMalloc`, kernel, `cudaMemcpy`) and
`tools/native_gpu_probe/cuda_uvm.cu` (unified memory). Each runs natively under `strace -f -y`
as a cross-check, then again inside `runsc --nvproxy` (systrap), when `runsc` and root are
present. Then it replays every trace offline through an ABI-wired `NvidiaProxy` (the
`nv_trace_audit` example; no unsafe code, runs anywhere) and measures what the recorder costs.
The report has counts, names, sizes and verdicts only. Raw traces and program output stay on
the host that recorded them (sizes and SHA-256 are printed). `--self-test` needs no GPU and is
kept alive in CI by `tests/native_trace_selftest.rs`.

It needs what the confirmation probe needs: `gcc`, the CUDA toolkit (`nvcc`), rustup, and the
driver. `strace` and `runsc` are optional. `NVIDIA_USERSPACE_ROOT=<dir>` points at
`<version>/` trees unpacked from NVIDIA's `.run` installer. It is used only when the installed
userspace does not match the loaded module, which was the case on this machine; the script
picks the userspace by `/sys/module/nvidia/version` and prints which one it used.

The gVisor column comes from `tools/native_gpu_trace/gvisor_nvproxy_580.95.05.tsv`, gVisor
nvproxy's allow tables for exactly this driver: `version.go` and `frontend.go` at gVisor commit
`bed29d1f9a74`. The audit also applies gVisor's own rule that `rmControl` forwards every legacy
GSS control (`cmd & 0x8000`) and every `NV2081_BINAPI` control before its table lookup. When gVisor
refuses, it answers an RM control with `NV_ERR_NOT_SUPPORTED`, an allocation class with
`NV_ERR_INVALID_CLASS` (both with return 0), and everything else with `EINVAL`. A call the
proxy answers itself with a nonzero status counts as denied. A call whose memory the recorder
did not capture (a pointer inside the control's parameters) is counted apart as "not judged".

### The run

- **Command:** `NVIDIA_USERSPACE_ROOT=<dir> crates/rvisor-warden-gpu/tools/native_gpu_trace.sh`. Exit 0.
- **Commit:** `472777c`. Release profile, rustc 1.100.0, gcc 11.4.0, CUDA 13.0 (`nvcc` 13.0.88), strace 5.16, `runsc release-20261123.2`.
- **Machine:** a KVM virtual machine with one GeForce RTX 5090 (32 GiB) passed through. 15 vCPUs, 47 GiB RAM, Ubuntu 22.04.5, Linux 6.8.0-59. NVIDIA open kernel module 580.95.05 with the matching unpacked 580.95.05 userspace. Layouts come from the R580 profile (`580.196.11`, same-branch fallback).
- **Time:** the timed steps (build with a warm cache, recordings, audit) add up to 17.0 s of wall time. The overhead section adds 15 runs of `cuda_plain` and 15 loop runs. The whole run was not timed end to end.

### Results

- **Nothing missed.** Recorder ioctl count against `strace -f -y` on `/dev/nvidia*`: `nvidia-smi` 95/95, `-q` 178/178, csv 55/55, `cuda_plain` 414/414, `cuda_uvm` 416/416. No ioctl went through `syscall(2)`.
- **Under `runsc --nvproxy` everything passes.** All five workloads exit 0 and both CUDA programs report `mismatches=0`. The recorder works inside the sandbox: 83, 168, 52, 411 and 413 ioctls.
- **What gVisor refuses in practice while the workloads still pass.** These are the "refused natively" counts of the `-runsc` traces, where the same call is not refused natively. `NV_ESC_NUMA_INFO` is refused by errno in all five workloads. `0x0080028e`, `0x00800294`, `NV04_DISPLAY_COMMON` (0x73) and 13 graphics-only `nvidia-smi -q` calls are refused by status. Under runsc, `nvidia-smi` also issues the BINAPI controls `0x20810110` and `0x20810111`, which it never issues natively.
- **Recorder overhead,** 5 interleaved rounds each, with three modes per round: without the shim, statistics only (`NVTRACE_STATS`) and full trace.

  | workload | no shim | statistics only | full trace |
  |---|---|---|---|
  | control-shaped ioctl on `/dev/null`, ns per call (100000 calls) | 37 (37–38) | 294 (293–296) | 3455 (3424–3483) |
  | `cuda_plain` wall time, us | 1377622 (1376946–1387978) | 1377616 (1375986–1383839) | 1385629 (1380814–1388824) |

  Medians, with min–max in brackets. Per call, statistics mode adds about 257 ns and the full trace about 3.4 us. Which part of the hook costs that was not measured. On the whole CUDA program the spread of each mode is wider than the gap between modes, so **no whole-program overhead was resolved**, neither for statistics nor for the full trace.
- **Worklist,** the same 10 traces audited against two proxies:

  | proxy | denied of 180 distinct calls | denied where gVisor allows | gVisor denies too | in neither table | not judged | handled here where gVisor denies |
  |---|---|---|---|---|---|---|
  | `origin/main` as merged into `472777c` | 115 | 91 | 16 | 8 | 0 | 1 |
  | `472777c` merged with `gpu-rm-alloc` `a18f022` | 34 | 11 | 15 | 8 | 5 | 2 |

  The second row's table is below. It comes from the same command run on `472777c` merged with `gpu-rm-alloc` `a18f022`. That merge is clean and was not committed anywhere, so only the `472777c` run has raw output here. It was recorded with that merge's own layout tables.

  These counts predate the review of #472. The `origin/main` row's 91 includes one row the replay could not judge, an `NV_ESC_RM_FREE` of an object the trace never shows created. The next section's run counts such rows as not judged.

### What it decides

- Roadmap step 5 has a measured worklist. Against `gpu-rm-alloc` `a18f022`, the calls CUDA needs that gVisor allows and the proxy still denies are UVM `0x17`, `0x49`, `0x21`, `0x1b`, `0x44` and `0x41` (`0x1f` and `0x2f` with unified memory only) and `RM_ALLOC_MEMORY` class `0x71`. `NV_ESC_NUMA_INFO` and `NV2080_CTRL_CMD_GPU_GET_PIDS` are refused on purpose: gVisor refuses NUMA_INFO in practice while CUDA passes, and GET_PIDS reports host PIDs.
- The 15 "gVisor denies too" rows and the 8 "in neither table" rows are refused by gVisor as well while `nvidia-smi` and CUDA pass under runsc. They need nothing beyond the same refusal by status.
- Two `nvidia-smi -q` calls are handled here that gVisor allows only with the graphics capability: `GF100_SUBDEVICE_INFOROM` and `NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION`. The proxy is looser than gVisor there. Whether that is intended is for the proxy's owners to decide; this record does not decide it.
- The recorder's statistics mode costs about 0.3 us per call and nothing resolvable on a whole CUDA program, so it serves as the common measuring stick for the native, `runsc` and interposed columns.

### Not verified

- 5 calls are not judged: `NV2080_CTRL_CMD_BUS_GET_INFO`, `..._BIOS_GET_INFO`, `..._GR_GET_INFO`, `NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST` and `NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION`. The proxy follows pointers inside their parameters, and the recorder follows one level of nesting only.
- The replay judges each call alone. The broker answers with the recorded driver output, and the proxy's object tree is seeded from native results. No proxied call reached a real driver.
- A native trace names GPUs by host id. The audit replays NV0000 controls with the virtual ids a guest would use, so these rows depend on that rewrite.
- The copy-out differences printed (card-info PCI bytes, the OS-event fd field) are the expected translations. No other difference appeared.
- No driver-API-only program was recorded. PyTorch was not on the machine for this run; it was added afterwards, and its run is recorded in the next section.

### Worklist against `gpu-rm-alloc` `a18f022` (the run of `472777c` merged with it, same machine)

```text
==== worklist over 10 trace(s): 180 distinct calls, first-seen order ====
gVisor column: gvisor_nvproxy_580.95.05.tsv; (a) denied here, gVisor allows; (b) denied by both; (c) denied by both and in neither table
| # | call | n: nvidia-smi / nvidia-smi-q / nvidia-smi-csv / cuda_plain / cuda_uvm / nvidia-smi-runsc / nvidia-smi-q-runsc / nvidia-smi-csv-runsc / cuda_plain-runsc / cuda_uvm-runsc | refused natively: nvidia-smi / nvidia-smi-q / nvidia-smi-csv / cuda_plain / cuda_uvm / nvidia-smi-runsc / nvidia-smi-q-runsc / nvidia-smi-csv-runsc / cuda_plain-runsc / cuda_uvm-runsc | block B | params B | proxy | gVisor |
|---|---|---|---|---|---|---|---|
| 1 | NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 72 |  | handled | allows NV_ESC_CHECK_VERSION_STR |
| 2 | NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] | 1 / 1 / 1 / 2 / 2 / - / - / - / - / - | 0 / 0 / 0 / 0 / 0 / - / - / - / - / - | 8 |  | handled | allows NV_ESC_SYS_PARAMS |
| 3 | NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] | 1 / 1 / 1 / 2 / 2 / 1 / 1 / 1 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 2304 |  | handled | allows NV_ESC_CARD_INFO |
| 4 | RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] | 1 / 1 / 1 / 2 / 2 / 1 / 1 / 1 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows NV01_ROOT |
| 5 | RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] | 2 / 2 / 2 / 1 / 1 / 2 / 2 / 2 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 384 | handled | allows NV0000_CTRL_CMD_GPU_GET_PROBED_IDS |
| 6 | RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 12 | handled | allows NV0000_CTRL_CMD_GPU_GET_PCI_INFO |
| 7 | RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 12 | handled | allows NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE |
| 8 | RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 4 | handled | allows NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID |
| 9 | NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 8 |  | handled | allows NV_ESC_WAIT_OPEN_COMPLETE |
| 10 | RM_ALLOC class 0xc639 [not in ABI table] | 1 / 1 / 1 / - / - / - / - / - / - / - | 0 / 0 / 0 / - / - / - / - / - / - / - | 48 | 0 | DENIED (status 0x22, without the driver) | (c) denies (not in table): status NV_ERR_INVALID_CLASS |
| 11 | RM_ALLOC class 0xc640 [not in ABI table] | 1 / 1 / 1 / - / - / - / - / - / - / - | 0 / 0 / 0 / - / - / - / - / - / - / - | 48 | 0 | DENIED (status 0x22, without the driver) | (c) denies (not in table): status NV_ERR_INVALID_CLASS |
| 12 | UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 16 |  | handled | allows UVM_INITIALIZE |
| 13 | UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 8 |  | handled | allows UVM_MM_INITIALIZE |
| 14 | RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 132 | handled | allows NV0000_CTRL_CMD_GPU_ATTACH_IDS |
| 15 | RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] | 4 / 5 / 4 / 3 / 3 / 4 / 5 / 4 / 3 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 40 | handled | allows NV0000_CTRL_CMD_GPU_GET_ID_INFO |
| 16 | RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] | 2 / 2 / 2 / 2 / 2 / 2 / 2 / 2 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 128 | handled | allows NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS |
| 17 | NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] | 2 / 2 / 2 / 10 / 10 / 2 / 2 / 2 / 10 / 10 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 4 |  | handled | allows NV_ESC_REGISTER_FD |
| 18 | NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 1 / 1 / 1 / 1 / 1 | 560 |  | REJECTED before the driver: ValidationFailed: NV_ESC_NUMA_INFO: host NUMA topology is not shown | (a) allows NV_ESC_NUMA_INFO |
| 19 | RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows NV01_DEVICE_0 |
| 20 | RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 8 | handled | allows NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE |
| 21 | RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows NV20_SUBDEVICE_0 |
| 22 | RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] | 2 / 2 / 2 / - / - / 2 / 2 / 2 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 264 | handled | allows NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO |
| 23 | RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_MC_GET_ARCH_INFO |
| 24 | RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] | 1 / 2 / 1 / 2 / 2 / 1 / 2 / 1 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 268 | handled | allows NV2080_CTRL_CMD_GPU_GET_GID_INFO |
| 25 | RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] | 5 / 9 / 1 / 1 / 1 / 5 / 9 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 564 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFO_V2 |
| 26 | RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 40 | NOT CAPTURED (proxy read memory the recorder did not follow, after the driver) | (not judged) allows NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION |
| 27 | RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] | 1 / 1 / 1 / 2 / 2 / 1 / 1 / 1 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 132 | handled | allows NV2080_CTRL_CMD_GPU_GET_NAME_STRING |
| 28 | RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] | 1 / 3 / - / - / - / 1 / 3 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 16 | NOT CAPTURED (proxy read memory the recorder did not follow, before the driver) | (not judged) allows NV2080_CTRL_CMD_BUS_GET_INFO |
| 29 | RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCI_INFO |
| 30 | RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 4 | handled | allows NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE |
| 31 | RM_CONTROL 0x0080028e [not in ABI table] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 1 / 1 / 1 / - / - | 32 | 1 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 32 | RM_CONTROL 0x00800294 [not in ABI table] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 1 / 1 / 1 / - / - | 32 | 4 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 33 | RM_ALLOC class 0x2081 NV2081_BINAPI [simple, 4 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows NV2081_BINAPI |
| 34 | RM_CONTROL 0x20810108 [not in ABI table] | 1 / 2 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 992 | handled | allows NV2081_BINAPI control (any cmd of class 0x2081) |
| 35 | RM_ALLOC class 0x0073 [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 1 / 1 / - / - / - | 48 | 0 | DENIED (status 0x22, without the driver) | (b) denies NV04_DISPLAY_COMMON (graphics only): status NV_ERR_INVALID_CLASS |
| 36 | RM_CONTROL 0x00730102 [not in ABI table] | 2 / 1 / - / - / - / - / - / - / - / - | 0 / 0 / - / - / - / - / - / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 37 | RM_CONTROL 0x0073010c [not in ABI table] | 8 / 4 / - / - / - / - / - / - / - / - | 0 / 0 / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 38 | RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] | 6 / 6 / - / - / - / 6 / 6 / - / - / - | 4 / 4 / - / - / - / 4 / 4 / - / - / - | 32 | 5 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION |
| 39 | RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 32 | 0 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT |
| 40 | RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 4 | handled | allows NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT_V575 |
| 41 | RM_CONTROL 0x2080852e [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 528 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 42 | RM_CONTROL 0x2080852f [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 776 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 43 | RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows RM_USER_SHARED_DATA |
| 44 | RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] | 1 / 1 / 1 / 26 / 26 / 1 / 1 / 1 / 26 / 26 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 12 | handled | allows NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE |
| 45 | NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] | 1 / 1 / 1 / 26 / 26 / 1 / 1 / 1 / 26 / 26 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 56 |  | handled | allows NV_ESC_RM_MAP_MEMORY |
| 46 | RM_CONTROL 0x00de0001 NV00DE_CTRL_CMD_REQUEST_DATA_POLL [simple, 8 B] | 3 / 6 / 1 / - / - / 3 / 6 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 8 | handled | allows NV00DE_CTRL_CMD_REQUEST_DATA_POLL |
| 47 | RM_CONTROL 0x2080a618 [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 8620 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 48 | RM_CONTROL 0x2080a612 [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 11680 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 49 | RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] | 1 / 3 / 2 / 5 / 5 / 1 / 3 / 2 / 5 / 5 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 1028 | handled | allows NV2080_CTRL_CMD_FB_GET_INFO_V2 |
| 50 | RM_CONTROL 0x20809009 [not in ABI table] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 8 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 51 | RM_CONTROL 0x20809064 [not in ABI table] | 4 / 4 / 4 / - / - / 4 / 4 / 4 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 520 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 52 | RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] | 1 / 1 / - / 1 / 1 / 1 / 1 / - / 1 / 1 | 0 / 0 / - / 0 / 0 / 0 / 0 / - / 0 / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES |
| 53 | RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] | 2 / 2 / - / 1 / 1 / 2 / 2 / - / 1 / 1 | 0 / 0 / - / 0 / 0 / 0 / 0 / - / 0 / 0 | 32 | 804 | handled | allows NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 |
| 54 | RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] | 3 / 3 / - / - / - / 3 / 3 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 3812 | DENIED (status 0x56, without the driver) | (a) allows NV2080_CTRL_CMD_GPU_GET_PIDS |
| 55 | RM_ALLOC class 0x208f NV20_SUBDEVICE_DIAG [simple, 0 B] | 1 / - / - / - / - / 1 / 1 / - / - / - | 0 / - / - / - / - / 0 / 0 / - / - / - | 48 | 0 | handled | allows NV20_SUBDEVICE_DIAG |
| 56 | RM_CONTROL 0x208f1105 NV208F_CTRL_CMD_GPU_VERIFY_INFOROM [simple, 8 B] | 1 / - / - / - / - / 1 / 1 / - / - / - | 0 / - / - / - / - / 0 / 0 / - / - / - | 32 | 8 | handled | allows NV208F_CTRL_CMD_GPU_VERIFY_INFOROM |
| 57 | UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 1024 |  | handled | allows UVM_DEINITIALIZE |
| 58 | NV_ESC_RM_FREE (0x29) [custom RmFree] | 5 / 4 / 3 / 3 / 2 / 4 / 4 / 3 / 3 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 16 |  | handled | allows NV_ESC_RM_FREE |
| 59 | RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 128 | handled | allows NV0000_CTRL_CMD_GPU_DETACH_IDS |
| 60 | RM_CONTROL 0x00730107 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 61 | RM_CONTROL 0x00730108 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 62 | RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 32 | 32 | handled | allows NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 |
| 63 | UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 8 |  | handled | allows UVM_PAGEABLE_MEM_ACCESS |
| 64 | RM_CONTROL 0x00000b02 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (b) denies NV0000_CTRL_CMD_GPUACCT_GET_ACCOUNTING_STATE (graphics only): status NV_ERR_NOT_SUPPORTED |
| 65 | RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] | - / 3 / - / - / - / - / 3 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 136 | handled | allows NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO |
| 66 | RM_CONTROL 0x20800802 NV2080_CTRL_CMD_BIOS_GET_INFO [custom RmControlHasInfoList] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 16 | NOT CAPTURED (proxy read memory the recorder did not follow, before the driver) | (not judged) allows NV2080_CTRL_CMD_BIOS_GET_INFO |
| 67 | RM_CONTROL 0x208001a4 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 16 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_GPU_GET_CHIP_DETAILS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 68 | RM_CONTROL 0x20803083 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 39 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_NVLINK_GET_PLATFORM_INFO (fabric-imex|graphics only): status NV_ERR_NOT_SUPPORTED |
| 69 | RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 16 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION |
| 70 | RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 48 | 0 | handled | HANDLED HERE ONLY: denies GF100_SUBDEVICE_INFOROM (graphics only): status NV_ERR_INVALID_CLASS |
| 71 | RM_CONTROL 0x90e70113 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - | - / 1 / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (status 0x56, without the driver) | (b) denies NV90E7_CTRL_CMD_BBX_GET_LAST_FLUSH_TIME (graphics only): status NV_ERR_NOT_SUPPORTED |
| 72 | RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 32 | 28 | handled | allows NV2080_CTRL_CMD_BUS_GET_C2C_INFO |
| 73 | RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 4 | handled | HANDLED HERE ONLY: denies NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION (graphics only): status NV_ERR_NOT_SUPPORTED |
| 74 | RM_CONTROL 0x20803601 NV2080_CTRL_CMD_GSP_GET_FEATURES [simple, 72 B] | - / 1 / - / 2 / 2 / - / 1 / - / 2 / 2 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 32 | 72 | handled | allows NV2080_CTRL_CMD_GSP_GET_FEATURES |
| 75 | RM_CONTROL 0x20801813 [not in ABI table] | - / 2 / - / - / - / - / 2 / - / - / - | - / 0 / - / - / - / - / 2 / - / - / - | 32 | 76 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 76 | RM_CONTROL 0x20801819 [not in ABI table] | - / 4 / - / - / - / - / 2 / - / - / - | - / 0 / - / - / - / - / 2 / - / - / - | 32 | 32 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_BUS_GET_PEX_UTIL_COUNTERS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 77 | RM_CONTROL 0x20801829 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_BUS_GET_PCIE_REQ_ATOMICS_CAPS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 78 | RM_CONTROL 0x20801830 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 4 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_BUS_GET_PCIE_CPL_ATOMICS_CAPS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 79 | RM_CONTROL 0x2080a080 [not in ABI table] | - / 2 / - / - / - / - / 2 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 52 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 80 | RM_CONTROL 0x20808546 [not in ABI table] | - / 17 / - / - / - / - / 17 / - / - / - | - / 15 / - / - / - / - / 15 / - / - / - | 32 | 24 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 81 | RM_CONTROL 0x20808542 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 504 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 82 | RM_CONTROL 0x20809038 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 4 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 83 | RM_CONTROL 0x2080016d [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_GPU_GET_NVENC_SW_SESSION_STATS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 84 | RM_CONTROL 0x2080017b [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_GPU_GET_NVFBC_SW_SESSION_STATS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 85 | RM_CONTROL 0x20801355 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 4 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_PENDING_CONFIGURATION (graphics only): status NV_ERR_NOT_SUPPORTED |
| 86 | RM_CONTROL 0x20801358 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS [simple, 4 B] | - / 1 / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - | 32 | 4 | handled | allows NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS_V575 |
| 87 | RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 40 | handled | allows NV2080_CTRL_CMD_ECC_GET_ECI_COUNTERS |
| 88 | RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 96 | handled | allows NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS |
| 89 | RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | 32 | 1464 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS |
| 90 | RM_CONTROL 0x20803404 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 2 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_ECC_GET_REPAIR_STATUS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 91 | RM_CONTROL 0x20801322 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 2056 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_FB_GET_OFFLINED_PAGES (graphics only): status NV_ERR_NOT_SUPPORTED |
| 92 | RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 6152 | handled | allows NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS |
| 93 | RM_CONTROL 0x2080852a [not in ABI table] | - / 3 / - / - / - / - / 3 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1784 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 94 | RM_CONTROL 0x2080852b [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 2836 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 95 | RM_CONTROL 0x2080852c [not in ABI table] | - / 2 / - / - / - / - / 2 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1440 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 96 | RM_CONTROL 0x20808536 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1812 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 97 | RM_CONTROL 0x2080853a [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1456 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 98 | RM_CONTROL 0x2080a63c [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 16 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 99 | RM_CONTROL 0x2080a0f2 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 96 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 100 | RM_CONTROL 0x2080a084 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 4 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 101 | RM_CONTROL 0x2080a06e [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 102 | RM_CONTROL 0x2080a0a7 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 14988 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 103 | RM_CONTROL 0x2080a060 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 28 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 104 | RM_CONTROL 0x20809019 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 10800 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 105 | RM_CONTROL 0x2080a0a8 [not in ABI table] | - / 4 / - / - / - / - / 4 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 19724 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 106 | RM_CONTROL 0x2080a0a4 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 67396 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 107 | RM_CONTROL 0x208001a3 NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO [simple, 56 B] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 32 | 56 | handled | allows NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO |
| 108 | RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 12 | handled | allows NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY |
| 109 | RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows NV_CONFIDENTIAL_COMPUTE |
| 110 | RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NV0000_CTRL_CMD_SYSTEM_GET_FEATURES |
| 111 | RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 2244 | handled | allows NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO |
| 112 | RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 6 | handled | allows NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES |
| 113 | RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 3076 | handled | allows NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS |
| 114 | RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 3 | handled | allows NV0080_CTRL_CMD_HOST_GET_CAPS_V2 |
| 115 | RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES |
| 116 | RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 420 | handled | allows NV2080_CTRL_CMD_BUS_GET_INFO_V2 |
| 117 | RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 200 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO |
| 118 | RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 112 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS |
| 119 | RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 340 | handled | allows NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 |
| 120 | RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO |
| 121 | RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE |
| 122 | NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] | - / - / - / 8 / 8 / - / - / - / 8 / 8 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 16 |  | handled | allows NV_ESC_ALLOC_OS_EVENT |
| 123 | RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 32 | NOT CAPTURED (proxy read memory the recorder did not follow, before the driver) | (not judged) allows NV2080_CTRL_CMD_GR_GET_INFO |
| 124 | RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 24 | handled | allows NV2080_CTRL_CMD_GR_GET_GPC_MASK |
| 125 | RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] | - / - / - / 11 / 11 / - / - / - / 11 / 11 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 24 | handled | allows NV2080_CTRL_CMD_GR_GET_TPC_MASK |
| 126 | RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 48 | handled | allows NV2080_CTRL_CMD_GR_GET_CAPS_V2 |
| 127 | RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 136 | handled | allows NV2080_CTRL_CMD_CE_GET_ALL_CAPS |
| 128 | RM_CONTROL 0x20801230 NV2080_CTRL_CMD_GR_GET_SM_ISSUE_RATE_MODIFIER [simple, 32 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 32 | handled | allows NV2080_CTRL_CMD_GR_GET_SM_ISSUE_RATE_MODIFIER |
| 129 | RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 9240 | handled | allows NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER |
| 130 | RM_CONTROL 0x20803801 NV2080_CTRL_CMD_GRMGR_GET_GR_FS_INFO [simple, 1928 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 1928 | handled | allows NV2080_CTRL_CMD_GRMGR_GET_GR_FS_INFO |
| 131 | RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 3 | handled | allows NV0080_CTRL_CMD_FB_GET_CAPS_V2 |
| 132 | RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows HOPPER_USERMODE_A |
| 133 | NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 40 |  | handled | allows NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO |
| 134 | RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows FERMI_VASPACE_A |
| 135 | RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 64 | handled | allows NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING |
| 136 | RM_CONTROL 0x20808159 [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 332 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 137 | RM_CONTROL 0x2080220c NV2080_CTRL_CMD_RC_RELEASE_WATCHDOG_REQUESTS [simple, 0 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 0 | handled | allows NV2080_CTRL_CMD_RC_RELEASE_WATCHDOG_REQUESTS |
| 138 | RM_CONTROL 0x20802210 NV2080_CTRL_CMD_RC_SOFT_DISABLE_WATCHDOG [simple, 0 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 0 | handled | allows NV2080_CTRL_CMD_RC_SOFT_DISABLE_WATCHDOG |
| 139 | RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 1352 | handled | allows NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX |
| 140 | RM_CONTROL 0x20808162 [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 1 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 141 | RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 13344 | handled | allows NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS |
| 142 | UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 40 |  | handled | allows UVM_REGISTER_GPU |
| 143 | UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] | - / - / - / 1 / 1 / - / - / - / - / - | - / - / - / 0 / 0 / - / - / - / - / - | 24 |  | DENIED (capability 0x8 not granted) | (b) denies UVM_PAGEABLE_MEM_ACCESS_ON_GPU (video only): EINVAL |
| 144 | UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] | - / - / - / 8 / 8 / - / - / - / 8 / 8 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 16 |  | DENIED (no handler, id 0x17) | (a) allows UVM_CREATE_RANGE_GROUP |
| 145 | RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows NV50_MEMORY_VIRTUAL |
| 146 | RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 8 | handled | allows NV2080_CTRL_CMD_PERF_BOOST |
| 147 | RM_CONTROL 0x20800145 NV2080_CTRL_CMD_GPU_ACQUIRE_COMPUTE_MODE_RESERVATION [simple, 0 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 0 | handled | allows NV2080_CTRL_CMD_GPU_ACQUIRE_COMPUTE_MODE_RESERVATION |
| 148 | UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 |  | handled | allows UVM_REGISTER_GPU_VASPACE |
| 149 | RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] | - / - / - / 18 / 17 / - / - / - / 18 / 17 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows NV01_MEMORY_LOCAL_USER |
| 150 | UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] | - / - / - / 28 / 27 / - / - / - / 28 / 27 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 24 |  | DENIED (no handler, id 0x49) | (a) allows UVM_CREATE_EXTERNAL_RANGE |
| 151 | UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] | - / - / - / 28 / 27 / - / - / - / 28 / 27 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 9264 |  | DENIED (no handler, id 0x21) | (a) allows UVM_MAP_EXTERNAL_ALLOCATION |
| 152 | RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] | - / - / - / 3 / 3 / - / - / - / 3 / 3 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows KEPLER_CHANNEL_GROUP_A |
| 153 | RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows FERMI_CONTEXT_SHARE_A |
| 154 | RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] | - / - / - / 22 / 22 / - / - / - / 22 / 22 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows NV01_MEMORY_SYSTEM |
| 155 | RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] | - / - / - / 16 / 16 / - / - / - / 16 / 16 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows BLACKWELL_CHANNEL_GPFIFO_A |
| 156 | RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] | - / - / - / 16 / 16 / - / - / - / 16 / 16 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 24 | NOT CAPTURED (proxy read memory the recorder did not follow, before the driver) | (not judged) allows NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST |
| 157 | RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] | - / - / - / 8 / 8 / - / - / - / 8 / 8 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows BLACKWELL_COMPUTE_B |
| 158 | RM_CONTROL 0x906f0101 NV906F_CTRL_GET_CLASS_ENGINEID [simple, 16 B] | - / - / - / 20 / 20 / - / - / - / 20 / 20 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 16 | handled | allows NV906F_CTRL_GET_CLASS_ENGINEID |
| 159 | RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] | - / - / - / 12 / 12 / - / - / - / 12 / 12 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows BLACKWELL_DMA_COPY_B |
| 160 | RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] | - / - / - / 16 / 16 / - / - / - / 16 / 16 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN |
| 161 | RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] | - / - / - / 8 / 8 / - / - / - / 8 / 8 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE |
| 162 | UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] | - / - / - / 16 / 16 / - / - / - / 16 / 16 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 56 |  | DENIED (no handler, id 0x1b) | (a) allows UVM_REGISTER_CHANNEL |
| 163 | RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] | - / - / - / 3 / 3 / - / - / - / 3 / 3 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 3 | handled | allows NVA06C_CTRL_CMD_GPFIFO_SCHEDULE |
| 164 | RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] | - / - / - / 7 / 7 / - / - / - / 7 / 7 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows NV01_EVENT_OS_EVENT |
| 165 | UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 9248 |  | DENIED (no handler, id 0x44) | (a) allows UVM_ALLOC_SEMAPHORE_POOL |
| 166 | UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] | - / - / - / 1 / 2 / - / - / - / 1 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 24 |  | handled | allows UVM_VALIDATE_VA_RANGE |
| 167 | RM_ALLOC_MEMORY class 0x0071 | - / - / - / 4 / 4 / - / - / - / 4 / 4 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 56 |  | DENIED (no handler, id 0x71) | (a) allows NV01_MEMORY_SYSTEM_OS_DESCRIPTOR |
| 168 | UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 40 |  | DENIED (no handler, id 0x41) | (a) allows UVM_MAP_DYNAMIC_PARALLELISM_REGION |
| 169 | RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows GT200_DEBUGGER |
| 170 | RM_CONTROL 0x83de0309 NV83DE_CTRL_CMD_DEBUG_SET_EXCEPTION_MASK [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NV83DE_CTRL_CMD_DEBUG_SET_EXCEPTION_MASK |
| 171 | RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 32 | handled | allows NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE |
| 172 | RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 8 | handled | allows NVA06C_CTRL_CMD_SET_TIMESLICE |
| 173 | RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 1 | handled | allows NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL |
| 174 | UVM 0x22 UVM_FREE [simple, 24 B] | - / - / - / 1 / - / - / - / - / 1 / - | - / - / - / 0 / - / - / - / - / 0 / - | 24 |  | handled | allows UVM_FREE |
| 175 | UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] | - / - / - / - / 2 / - / - / - / - / 2 | - / - / - / - / 0 / - / - / - / - / 0 | 24 |  | handled | allows UVM_DISABLE_READ_DUPLICATION |
| 176 | UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] | - / - / - / - / 1 / - / - / - / - / 1 | - / - / - / - / 0 / - / - / - / - / 0 | 32 |  | DENIED (no handler, id 0x1f) | (a) allows UVM_SET_RANGE_GROUP |
| 177 | UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] | - / - / - / - / 2 / - / - / - / - / 2 | - / - / - / - / 0 / - / - / - / - / 0 | 40 |  | DENIED (no handler, id 0x2f) | (a) allows UVM_UNSET_ACCESSED_BY |
| 178 | UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] | - / - / - / - / 1 / - / - / - / - / 1 | - / - / - / - / 0 / - / - / - / - / 0 | 24 |  | handled | allows UVM_UNSET_PREFERRED_LOCATION |
| 179 | RM_CONTROL 0x20810110 [not in ABI table] | - / - / - / - / - / 2 / 1 / - / - / - | - / - / - / - / - / 2 / 1 / - / - / - | 32 | 1 | handled | allows NV2081_BINAPI control (any cmd of class 0x2081) |
| 180 | RM_CONTROL 0x20810111 [not in ABI table] | - / - / - / - / - / - / 1 / - / - / - | - / - / - / - / - / - / 1 / - / - / - | 32 | 4 | handled | allows NV2081_BINAPI control (any cmd of class 0x2081) |
denied: 34 of 180 distinct calls; not judged (not captured): 5
denied where gVisor allows: 11 of 34; gVisor denies too: 15; in neither table: 8; handled here where gVisor denies: 2
```

### Raw output of the run at `472777c`

```text

######## native_gpu_trace.sh ########
date_utc: 2026-11-29T20:52:07Z
commit: 472777c8868ef0336b58b106bcd61bc05842105d
mode: trace
kernel: Linux 6.8.0-59-generic x86_64
PRETTY_NAME="Ubuntu 22.04.5 LTS"
rustc 1.100.0 (0ef1bc386 2026-11-09)
cc (Ubuntu 11.4.0-1ubuntu1~22.04.3) 11.4.0
strace -- version 5.16

######## driver and userspace ########
loaded module: 580.95.05
/dev/nvidia-uvm
/dev/nvidia-uvm-tools
/dev/nvidia0
/dev/nvidiactl
installed userspace: 580.178.04
userspace used: 580.95.05 (unpacked under $NVIDIA_USERSPACE_ROOT, selected by LD_LIBRARY_PATH)
Cuda compilation tools, release 13.0, V13.0.88
Build cuda_13.0.r13.0/compiler.36424714_0

######## build ########
--- cargo build nv_trace_audit nv_trace_selftest
$ cargo build --quiet --release --manifest-path ./Cargo.toml -p rvisor-warden-gpu --example nv_trace_audit -p rvisor-warden-gpuio --example nv_trace_selftest
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:50:1
   |
50 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
   | ^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
warning: unused workspace dependency `rvisor-warden-guestfs`
  --> Cargo.toml:36:1
   |
36 | rvisor-warden-guestfs = { path = "crates/rvisor-warden-guestfs" }
   | ^^^^^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-guestfs`
--- cargo build nv_trace_audit nv_trace_selftest: exit=0 wall_ms=1159
driver version for layouts: 580.95.05
--- layout tables
$ sh -c "$0" --driver "$1" --shim-tables > "$2" $BIN/nv_trace_audit 580.95.05 $WORK/nvtrace_tables.h
--- layout tables: exit=0 wall_ms=1
--- cc nvtrace.c
$ cc -O2 -Wall -Wextra -fPIC -shared -pthread -DNVT_TABLES="nvtrace_tables.h" -I$WORK -o $WORK/libnvtrace.so ./crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c -ldl
--- cc nvtrace.c: exit=0 wall_ms=207
--- nvcc cuda_plain.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_plain ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_plain.cu
--- nvcc cuda_plain.cu: exit=0 wall_ms=415
--- nvcc cuda_uvm.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=362

######## record ########
--- record nvidia-smi
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/nvidia-smi.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/nvidia-smi.trace LD_PRELOAD=$WORK/libnvtrace.so $NVIDIA_USERSPACE_ROOT/580.95.05/nvidia-smi
--- record nvidia-smi: exit=0 wall_ms=1248
program output: 20 lines (kept in $TRACE_DIR/nvidia-smi.out)
cross-check nvidia-smi: recorder ioctls=95; strace ioctls on the recorded nodes=95 (all ioctls=95); missed by the recorder=0
raw trace: 209548 bytes, sha256 eff3eb380baabb05035ec745235dde1e34859a1bd4ef078a9db9123c455c4e5c
--- record nvidia-smi-q
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-q.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/nvidia-smi-q.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/nvidia-smi-q.trace LD_PRELOAD=$WORK/libnvtrace.so $NVIDIA_USERSPACE_ROOT/580.95.05/nvidia-smi -q
--- record nvidia-smi-q: exit=0 wall_ms=1367
program output: 243 lines (kept in $TRACE_DIR/nvidia-smi-q.out)
cross-check nvidia-smi-q: recorder ioctls=178; strace ioctls on the recorded nodes=178 (all ioctls=178); missed by the recorder=0
raw trace: 1043586 bytes, sha256 357a4a763616f9f04be09387b982e4fc138d939534ec7b675c4f5f1e12774681
--- record nvidia-smi-csv
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-csv.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/nvidia-smi-csv.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/nvidia-smi-csv.trace LD_PRELOAD=$WORK/libnvtrace.so $NVIDIA_USERSPACE_ROOT/580.95.05/nvidia-smi --query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu --format=csv
--- record nvidia-smi-csv: exit=0 wall_ms=1235
program output: 2 lines (kept in $TRACE_DIR/nvidia-smi-csv.out)
cross-check nvidia-smi-csv: recorder ioctls=55; strace ioctls on the recorded nodes=55 (all ioctls=55); missed by the recorder=0
raw trace: 56617 bytes, sha256 62ef42874b41c3af7eb32279edc626bcf3a97486b916c7d733a1c431d98b22aa
--- record cuda_plain
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_plain.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/cuda_plain.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/cuda_plain.trace LD_PRELOAD=$WORK/libnvtrace.so $WORK/cuda_plain
--- record cuda_plain: exit=0 wall_ms=1446
program output: 1 lines (kept in $TRACE_DIR/cuda_plain.out)
cuda_plain: OK n=4194304 mismatches=0
cross-check cuda_plain: recorder ioctls=414; strace ioctls on the recorded nodes=414 (all ioctls=414); missed by the recorder=0
raw trace: 1421431 bytes, sha256 6ff9cfd3562af91fa356c0f7b746f694289a509bd5fed9719781568cd1c7ef31
--- record cuda_uvm
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_uvm.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/cuda_uvm.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/cuda_uvm.trace LD_PRELOAD=$WORK/libnvtrace.so $WORK/cuda_uvm
--- record cuda_uvm: exit=0 wall_ms=1440
program output: 1 lines (kept in $TRACE_DIR/cuda_uvm.out)
cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
cross-check cuda_uvm: recorder ioctls=416; strace ioctls on the recorded nodes=416 (all ioctls=416); missed by the recorder=0
raw trace: 1384489 bytes, sha256 a1bb8321bd18b03be50890792ff0ad792e9a391bfb2808e2afa6caf8332515e4

######## record under runsc --nvproxy ########
runsc version release-20261123.2
runsc flags: --platform=systrap --nvproxy
--- record nvidia-smi-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-runsc.out /usr/bin/runsc --root $WORK/runsc/root --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-272449-nvidia-smi-runsc
--- record nvidia-smi-runsc: exit=0 wall_ms=1268
program output: 20 lines (kept in $TRACE_DIR/nvidia-smi-runsc.out); exit=0
recorder ioctls: 83
raw trace: 204923 bytes, sha256 adc4d3c2fa93a60e564a28d9241d180e51d83a1293f29d40f4872fffbf51d8db
--- record nvidia-smi-q-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-q-runsc.out /usr/bin/runsc --root $WORK/runsc/root --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-272449-nvidia-smi-q-runsc
--- record nvidia-smi-q-runsc: exit=0 wall_ms=1305
program output: 243 lines (kept in $TRACE_DIR/nvidia-smi-q-runsc.out); exit=0
recorder ioctls: 168
raw trace: 1038150 bytes, sha256 526b480000548aa082b56493883fe5aa2ebfa6bfa5136aeaecab9753d50059bd
--- record nvidia-smi-csv-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-csv-runsc.out /usr/bin/runsc --root $WORK/runsc/root --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-272449-nvidia-smi-csv-runsc
--- record nvidia-smi-csv-runsc: exit=0 wall_ms=1253
program output: 2 lines (kept in $TRACE_DIR/nvidia-smi-csv-runsc.out); exit=0
recorder ioctls: 52
raw trace: 54857 bytes, sha256 14416a9cd25f8a65703b5396b3419c3132686f98e2d386763c08ad254ebd4b56
--- record cuda_plain-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_plain-runsc.out /usr/bin/runsc --root $WORK/runsc/root --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-272449-cuda-plain-runsc
--- record cuda_plain-runsc: exit=0 wall_ms=1449
program output: 1 lines (kept in $TRACE_DIR/cuda_plain-runsc.out); exit=0
cuda_plain: OK n=4194304 mismatches=0
recorder ioctls: 411
raw trace: 1414151 bytes, sha256 2be99c2e15d7eda33d79bbe2ef90ea29e45ca9b19784a41b5087aba2c2dac865
--- record cuda_uvm-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_uvm-runsc.out /usr/bin/runsc --root $WORK/runsc/root --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-272449-cuda-uvm-runsc
--- record cuda_uvm-runsc: exit=0 wall_ms=1451
program output: 1 lines (kept in $TRACE_DIR/cuda_uvm-runsc.out); exit=0
cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
recorder ioctls: 413
raw trace: 1377235 bytes, sha256 529e1a572e80e76ba619969dd2a2bca21e1763f43a68a776b90cfd85e3929f72

######## recorder overhead ########
per-call cost: ns per control-shaped ioctl on /dev/null (fails in the kernel at once), 100000 calls
overhead loop (ns per ioctl) round 1: none=37 stats=295 trace=3483
overhead loop (ns per ioctl) round 2: none=37 stats=296 trace=3424
overhead loop (ns per ioctl) round 3: none=37 stats=293 trace=3425
overhead loop (ns per ioctl) round 4: none=37 stats=294 trace=3455
overhead loop (ns per ioctl) round 5: none=38 stats=293 trace=3482
overhead loop (ns per ioctl) none: median=37 min=37 max=38 n=5
overhead loop (ns per ioctl) stats: median=294 min=293 max=296 n=5
overhead loop (ns per ioctl) trace: median=3455 min=3424 max=3483 n=5
whole program: wall time of cuda_plain in microseconds
overhead cuda_plain (wall us) round 1: none=1383844 stats=1377117 trace=1387061
overhead cuda_plain (wall us) round 2: none=1377456 stats=1375986 trace=1380814
overhead cuda_plain (wall us) round 3: none=1387978 stats=1377616 trace=1385629
overhead cuda_plain (wall us) round 4: none=1376946 stats=1378273 trace=1388824
overhead cuda_plain (wall us) round 5: none=1377622 stats=1383839 trace=1384605
overhead cuda_plain (wall us) none: median=1377622 min=1376946 max=1387978 n=5
overhead cuda_plain (wall us) stats: median=1377616 min=1375986 max=1383839 n=5
overhead cuda_plain (wall us) trace: median=1385629 min=1380814 max=1388824 n=5
--- statistics of one cuda_plain run
$ env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_STATS=$WORK/stats LD_PRELOAD=$WORK/libnvtrace.so $WORK/cuda_plain
cuda_plain: OK n=4194304 mismatches=0
--- statistics of one cuda_plain run: exit=0 wall_ms=1384
busiest five by total time (of 102 kinds):
nvstat 1 pid=N mode=native ioctls=414 ioctl_ns=101483693 samples=414 dropped=0
K uvm 0x25 0x0 count=1 total_ns=48110609 p50_ns=48110609 p99_ns=48110609 max_ns=48110609
K uvm 0x1b 0x0 count=16 total_ns=14183914 p50_ns=946197 p99_ns=1507451 max_ns=1507451
K ctl 0x2b 0xc96f count=16 total_ns=10173654 p50_ns=590613 p99_ns=907558 max_ns=907558
K ctl 0x2b 0x3e count=22 total_ns=5491570 p50_ns=5720 p99_ns=4410893 max_ns=4410893
K ctl 0x2b 0xcec0 count=8 total_ns=2752471 p50_ns=287301 p99_ns=726596 max_ns=726596

######## audit ########
--- nv_trace_audit
$ $BIN/nv_trace_audit --driver 580.95.05 --gvisor ./crates/rvisor-warden-gpu/tools/native_gpu_trace/gvisor_nvproxy_580.95.05.tsv --label nvidia-smi $TRACE_DIR/nvidia-smi.trace --label nvidia-smi-q $TRACE_DIR/nvidia-smi-q.trace --label nvidia-smi-csv $TRACE_DIR/nvidia-smi-csv.trace --label cuda_plain $TRACE_DIR/cuda_plain.trace --label cuda_uvm $TRACE_DIR/cuda_uvm.trace --label nvidia-smi-runsc $TRACE_DIR/nvidia-smi-runsc.trace --label nvidia-smi-q-runsc $TRACE_DIR/nvidia-smi-q-runsc.trace --label nvidia-smi-csv-runsc $TRACE_DIR/nvidia-smi-csv-runsc.trace --label cuda_plain-runsc $TRACE_DIR/cuda_plain-runsc.trace --label cuda_uvm-runsc $TRACE_DIR/cuda_uvm-runsc.trace
==== nv_trace_audit: nvidia-smi ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=116 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 9 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED before the driver: DeviceNotAssigned (a native trace carries host ids) x2
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 95 (nvidia-uvm=3 nvidia0=4 nvidiactl=88)
ioctl size source: _IOC_SIZE=92 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=55 handled=40
worklist (59 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=1 size=8 => handled x1
    3. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    4. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    5. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    6. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    7. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    8. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    9. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   10. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   11. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   12. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   13. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   16. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   17. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   18. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   19. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   20. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   21. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   22. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   23. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   24. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   25. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=5 size=32 params=564 => handled x5
   26. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   27. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   28. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=16 => DENIED (no handler, id 0x20801802) x1
   29. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   30. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   31. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x80028e) x1
   32. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x800294) x1
   33. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   34. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   35. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x73) x1
   36. RM_CONTROL 0x00730102 [not in ABI table] n=2 size=32 params=12 => DENIED (no handler, id 0x730102) x2
   37. RM_CONTROL 0x0073010c [not in ABI table] n=8 size=32 params=16 => DENIED (no handler, id 0x73010c) x8
   38. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   39. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   40. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   42. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   43. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   44. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   45. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   46. RM_CONTROL 0x00de0001 [not in ABI table] n=3 size=32 params=8 => DENIED (no handler, id 0xde0001) x3
   47. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   48. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   49. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=1 size=32 params=1028 => handled x1
   50. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   51. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   52. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   53. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   54. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
   55. RM_ALLOC class 0x208f [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x208f) x1
   56. RM_CONTROL 0x208f1105 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x208f1105) x1
   57. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   58. NV_ESC_RM_FREE (0x29) [custom RmFree] n=5 size=16 => handled x5
   59. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-q ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=199 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 9 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED before the driver: DeviceNotAssigned (a native trace carries host ids) x2
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 178 (nvidia-uvm=4 nvidia0=4 nvidiactl=170)
ioctl size source: _IOC_SIZE=174 guessed=1 layout_table=3; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=121 handled=57
worklist (105 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=1 size=8 => handled x1
    3. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    4. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    5. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    6. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    7. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    8. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    9. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   10. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   11. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   12. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   13. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=5 size=32 params=40 => DENIED (no handler, id 0x202) x5
   16. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   17. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   18. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   19. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   20. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   21. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   22. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   23. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   24. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   25. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   26. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=9 size=32 params=564 => handled x9
   27. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x80028e) x1
   28. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x800294) x1
   29. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   30. RM_CONTROL 0x20810108 [not in ABI table] n=2 size=32 params=992 => DENIED (no handler, id 0x20810108) x2
   31. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   32. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=3 size=32 params=16 => DENIED (no handler, id 0x20801802) x3
   33. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   34. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x73) x1
   35. RM_CONTROL 0x00730107 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x730107) x1
   36. RM_CONTROL 0x00730108 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x730108) x1
   37. RM_CONTROL 0x00730102 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x730102) x1
   38. RM_CONTROL 0x0073010c [not in ABI table] n=4 size=32 params=16 => DENIED (no handler, id 0x73010c) x4
   39. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   40. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   41. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   42. RM_CONTROL 0x00000b02 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0xb02) x1
   43. RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] n=3 size=32 params=136 => handled x3
   44. RM_CONTROL 0x20800802 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x20800802) x1
   45. RM_CONTROL 0x208001a4 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x208001a4) x1
   46. RM_CONTROL 0x20803083 [not in ABI table] n=1 size=32 params=39 => DENIED (no handler, id 0x20803083) x1
   47. RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] n=1 size=32 params=16 => handled x1
   48. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   49. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   50. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   51. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   52. RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] n=1 size=48 params=0 => DENIED (no handler, id 0x90e7) x1
   53. RM_CONTROL 0x90e70113 [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x90e70113) x1
   54. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   55. RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] n=1 size=32 params=4 => handled x1
   56. RM_CONTROL 0x20803601 [not in ABI table] n=1 size=32 params=72 => DENIED (no handler, id 0x20803601) x1
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   59. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   60. RM_CONTROL 0x00de0001 [not in ABI table] n=6 size=32 params=8 => DENIED (no handler, id 0xde0001) x6
   61. RM_CONTROL 0x20801813 [not in ABI table] n=2 size=32 params=76 => DENIED (no handler, id 0x20801813) x2
   62. RM_CONTROL 0x20801819 [not in ABI table] n=4 size=32 params=32 => DENIED (no handler, id 0x20801819) x4
   63. RM_CONTROL 0x20801829 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x20801829) x1
   64. RM_CONTROL 0x20801830 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x20801830) x1
   65. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   66. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   67. RM_CONTROL 0x2080a080 [not in ABI table] n=2 size=32 params=52 => DENIED (no handler, id 0x2080a080) x2
   68. RM_CONTROL 0x20808546 [not in ABI table] n=17 size=32 params=24 native_errno=0 native_status_nonzero=15 => DENIED (no handler, id 0x20808546) x17
   69. RM_CONTROL 0x20808542 [not in ABI table] n=1 size=32 params=504 => DENIED (no handler, id 0x20808542) x1
   70. RM_CONTROL 0x20809038 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20809038) x1
   71. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=3 size=32 params=1028 => handled x3
   72. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   73. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   74. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   75. RM_CONTROL 0x2080016d [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x2080016d) x1
   76. RM_CONTROL 0x2080017b [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x2080017b) x1
   77. RM_CONTROL 0x20801355 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x20801355) x1
   78. RM_CONTROL 0x20801358 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS [simple, 4 B] n=1 size=32 params=4 => handled x1
   79. RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] n=1 size=32 params=40 => handled x1
   80. RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => handled x1
   81. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   82. RM_CONTROL 0x20803404 [not in ABI table] n=1 size=32 params=2 => DENIED (no handler, id 0x20803404) x1
   83. RM_CONTROL 0x20801322 [not in ABI table] n=1 size=32 params=2056 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801322) x1
   84. RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] n=1 size=32 params=6152 native_errno=0 native_status_nonzero=1 => handled x1
   85. RM_CONTROL 0x2080852a [not in ABI table] n=3 size=32 params=1784 => DENIED (no handler, id 0x2080852a) x3
   86. RM_CONTROL 0x2080852b [not in ABI table] n=1 size=32 params=2836 => DENIED (no handler, id 0x2080852b) x1
   87. RM_CONTROL 0x2080852c [not in ABI table] n=2 size=32 params=1440 => DENIED (no handler, id 0x2080852c) x2
   88. RM_CONTROL 0x20808536 [not in ABI table] n=1 size=32 params=1812 => DENIED (no handler, id 0x20808536) x1
   89. RM_CONTROL 0x2080853a [not in ABI table] n=1 size=32 params=1456 => DENIED (no handler, id 0x2080853a) x1
   90. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   91. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   92. RM_CONTROL 0x2080a63c [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a63c) x1
   93. RM_CONTROL 0x2080a0f2 [not in ABI table] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a0f2) x1
   94. RM_CONTROL 0x2080a084 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x2080a084) x1
   95. RM_CONTROL 0x2080a06e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x2080a06e) x1
   96. RM_CONTROL 0x2080a0a7 [not in ABI table] n=1 size=32 params=14988 => DENIED (no handler, id 0x2080a0a7) x1
   97. RM_CONTROL 0x2080a060 [not in ABI table] n=1 size=32 params=28 => DENIED (no handler, id 0x2080a060) x1
   98. RM_CONTROL 0x20809019 [not in ABI table] n=1 size=32 params=10800 => DENIED (no handler, id 0x20809019) x1
   99. RM_CONTROL 0x2080a0a8 [not in ABI table] n=4 size=32 params=19724 => DENIED (no handler, id 0x2080a0a8) x4
  100. RM_CONTROL 0x2080a0a4 [not in ABI table] n=1 size=32 params=67396 => DENIED (no handler, id 0x2080a0a4) x1
  101. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
  102. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
  103. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
  104. NV_ESC_RM_FREE (0x29) [custom RmFree] n=4 size=16 => handled x4
  105. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-csv ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=76 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 7 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED before the driver: DeviceNotAssigned (a native trace carries host ids) x2
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 55 (nvidia-uvm=3 nvidia0=4 nvidiactl=48)
ioctl size source: _IOC_SIZE=52 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=32 handled=23
worklist (42 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=1 size=8 => handled x1
    3. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    4. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    5. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    6. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    7. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    8. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    9. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   10. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   11. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   12. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   13. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   16. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   17. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   18. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   19. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   20. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   21. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   22. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   23. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   24. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   25. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   26. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=2 size=32 params=1028 => handled x2
   28. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   29. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x80028e) x1
   30. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x800294) x1
   31. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   32. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   33. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   34. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   35. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   36. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   37. RM_CONTROL 0x00de0001 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0xde0001) x1
   38. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   39. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   40. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   41. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => handled x3
   42. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: cuda_plain ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=526 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 97 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 414 (nvidia-uvm=90 nvidia0=30 nvidiactl=294)
ioctl size source: _IOC_SIZE=324 layout_table=90; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=249 REJECTED=1 handled=164
worklist (102 distinct requests, first-seen order):
    1. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=2 size=8 => handled x2
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    4. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    5. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => REJECTED after the driver: ValidationFailed: unknown RM object (N, N) [object the trace never shows created] x1; handled x2
    6. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    7. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    8. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   12. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   13. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   16. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   17. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   18. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   19. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   20. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   21. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   22. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   23. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   24. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   25. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   26. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   28. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   29. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   30. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   31. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   32. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   33. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   34. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   35. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   36. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   37. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   38. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   39. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   40. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   42. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   43. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   44. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   45. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   46. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   47. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   48. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   49. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   50. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   51. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   52. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   53. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   54. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   55. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   56. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   59. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   60. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   61. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   62. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   63. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   64. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   65. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   66. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   67. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   68. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   69. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   70. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   71. UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] n=1 size=24 => DENIED (capability 0x8 not granted) x1
   72. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   73. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   74. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   75. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   76. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   77. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=18 size=48 params=0 => DENIED (no handler, id 0x40) x18
   78. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=28 size=24 => DENIED (no handler, id 0x49) x28
   79. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=28 size=9264 => DENIED (no handler, id 0x21) x28
   80. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   81. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   82. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   83. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   84. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   85. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   86. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   87. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   88. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   89. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   90. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   91. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   92. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   93. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   94. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=1 size=24 => handled x1
   95. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   96. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   97. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   98. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   99. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
  100. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
  101. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  102. UVM 0x22 UVM_FREE [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x2
  RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent]: nested [16..20) of 24 B x7
mmap on device nodes:
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): other descriptor ready x3
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): timed out x1
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x5
==== nv_trace_audit: cuda_uvm ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=530 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 96 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 416 (nvidia-uvm=94 nvidia0=30 nvidiactl=292)
ioctl size source: _IOC_SIZE=322 layout_table=94; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=249 REJECTED=1 handled=166
worklist (105 distinct requests, first-seen order):
    1. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=2 size=8 => handled x2
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    4. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    5. NV_ESC_RM_FREE (0x29) [custom RmFree] n=2 size=16 => REJECTED after the driver: ValidationFailed: unknown RM object (N, N) [object the trace never shows created] x1; handled x1
    6. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    7. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    8. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   12. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   13. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   16. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   17. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   18. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   19. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   20. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   21. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   22. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   23. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   24. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   25. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   26. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   28. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   29. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   30. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   31. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   32. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   33. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   34. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   35. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   36. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   37. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   38. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   39. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   40. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   42. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   43. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   44. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   45. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   46. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   47. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   48. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   49. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   50. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   51. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   52. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   53. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   54. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   55. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   56. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   59. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   60. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   61. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   62. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   63. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   64. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   65. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   66. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   67. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   68. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   69. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   70. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   71. UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] n=1 size=24 => DENIED (capability 0x8 not granted) x1
   72. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   73. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   74. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   75. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   76. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   77. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=17 size=48 params=0 => DENIED (no handler, id 0x40) x17
   78. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=27 size=24 => DENIED (no handler, id 0x49) x27
   79. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=27 size=9264 => DENIED (no handler, id 0x21) x27
   80. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   81. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   82. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   83. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   84. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   85. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   86. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   87. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   88. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   89. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   90. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   91. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   92. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   93. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   94. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=2 size=24 => handled x2
   95. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   96. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   97. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   98. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   99. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
  100. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
  101. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  102. UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] n=2 size=24 => handled x2
  103. UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] n=1 size=32 => DENIED (no handler, id 0x1f) x1
  104. UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] n=2 size=40 => DENIED (no handler, id 0x2f) x2
  105. UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x2
  RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent]: nested [16..20) of 24 B x7
mmap on device nodes:
  nvidia-uvm len=16777216 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): other descriptor ready x4
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): timed out x1
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x4
==== nv_trace_audit: nvidia-smi-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=100 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 6 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 83 (nvidia-uvm=3 nvidia0=4 nvidiactl=76)
ioctl size source: _IOC_SIZE=80 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=45 handled=38
worklist (55 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    4. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    5. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    6. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    7. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    8. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   12. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   13. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   14. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   15. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   16. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   17. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   18. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   19. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   20. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   21. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   22. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=5 size=32 params=564 => handled x5
   23. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   24. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   25. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=16 => DENIED (no handler, id 0x20801802) x1
   26. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   27. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   28. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x80028e) x1
   29. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x800294) x1
   30. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   31. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   32. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x73) x1
   33. RM_CONTROL 0x20810110 [not in ABI table] n=2 size=32 params=1 native_errno=0 native_status_nonzero=2 => DENIED (no handler, id 0x20810110) x2
   34. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   35. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   36. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   37. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   38. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   39. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   40. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   41. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   42. RM_CONTROL 0x00de0001 [not in ABI table] n=3 size=32 params=8 => DENIED (no handler, id 0xde0001) x3
   43. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   44. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   45. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=1 size=32 params=1028 => handled x1
   46. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   47. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   48. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   49. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   50. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
   51. RM_ALLOC class 0x208f [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x208f) x1
   52. RM_CONTROL 0x208f1105 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x208f1105) x1
   53. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   54. NV_ESC_RM_FREE (0x29) [custom RmFree] n=4 size=16 => handled x4
   55. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-q-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=185 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 6 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 168 (nvidia-uvm=4 nvidia0=4 nvidiactl=160)
ioctl size source: _IOC_SIZE=164 guessed=1 layout_table=3; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=113 handled=55
worklist (100 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    4. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    5. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    6. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    7. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    8. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   12. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=5 size=32 params=40 => DENIED (no handler, id 0x202) x5
   13. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   14. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   15. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   16. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   17. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   18. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   19. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   20. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   21. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   22. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   23. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=9 size=32 params=564 => handled x9
   24. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x80028e) x1
   25. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x800294) x1
   26. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   27. RM_CONTROL 0x20810108 [not in ABI table] n=2 size=32 params=992 => DENIED (no handler, id 0x20810108) x2
   28. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   29. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=3 size=32 params=16 => DENIED (no handler, id 0x20801802) x3
   30. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   31. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x73) x1
   32. RM_CONTROL 0x20810111 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20810111) x1
   33. RM_CONTROL 0x20810110 [not in ABI table] n=1 size=32 params=1 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20810110) x1
   34. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   35. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   36. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   37. RM_CONTROL 0x00000b02 [not in ABI table] n=1 size=32 params=12 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0xb02) x1
   38. RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] n=3 size=32 params=136 => handled x3
   39. RM_CONTROL 0x20800802 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x20800802) x1
   40. RM_CONTROL 0x208001a4 [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x208001a4) x1
   41. RM_CONTROL 0x20803083 [not in ABI table] n=1 size=32 params=39 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20803083) x1
   42. RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] n=1 size=32 params=16 => handled x1
   43. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   44. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   45. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   46. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   47. RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] n=1 size=48 params=0 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x90e7) x1
   48. RM_ALLOC class 0x208f [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x208f) x1
   49. RM_CONTROL 0x208f1105 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x208f1105) x1
   50. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   51. RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => handled x1
   52. RM_CONTROL 0x20803601 [not in ABI table] n=1 size=32 params=72 => DENIED (no handler, id 0x20803601) x1
   53. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   54. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   55. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   56. RM_CONTROL 0x00de0001 [not in ABI table] n=6 size=32 params=8 => DENIED (no handler, id 0xde0001) x6
   57. RM_CONTROL 0x20801813 [not in ABI table] n=2 size=32 params=76 native_errno=0 native_status_nonzero=2 => DENIED (no handler, id 0x20801813) x2
   58. RM_CONTROL 0x20801819 [not in ABI table] n=2 size=32 params=32 native_errno=0 native_status_nonzero=2 => DENIED (no handler, id 0x20801819) x2
   59. RM_CONTROL 0x20801829 [not in ABI table] n=1 size=32 params=12 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801829) x1
   60. RM_CONTROL 0x20801830 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801830) x1
   61. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   62. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   63. RM_CONTROL 0x2080a080 [not in ABI table] n=2 size=32 params=52 => DENIED (no handler, id 0x2080a080) x2
   64. RM_CONTROL 0x20808546 [not in ABI table] n=17 size=32 params=24 native_errno=0 native_status_nonzero=15 => DENIED (no handler, id 0x20808546) x17
   65. RM_CONTROL 0x20808542 [not in ABI table] n=1 size=32 params=504 => DENIED (no handler, id 0x20808542) x1
   66. RM_CONTROL 0x20809038 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20809038) x1
   67. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=3 size=32 params=1028 => handled x3
   68. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   69. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   70. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   71. RM_CONTROL 0x2080016d [not in ABI table] n=1 size=32 params=12 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080016d) x1
   72. RM_CONTROL 0x2080017b [not in ABI table] n=1 size=32 params=12 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080017b) x1
   73. RM_CONTROL 0x20801355 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801355) x1
   74. RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] n=1 size=32 params=40 => handled x1
   75. RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => handled x1
   76. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   77. RM_CONTROL 0x20803404 [not in ABI table] n=1 size=32 params=2 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20803404) x1
   78. RM_CONTROL 0x20801322 [not in ABI table] n=1 size=32 params=2056 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801322) x1
   79. RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] n=1 size=32 params=6152 native_errno=0 native_status_nonzero=1 => handled x1
   80. RM_CONTROL 0x2080852a [not in ABI table] n=3 size=32 params=1784 => DENIED (no handler, id 0x2080852a) x3
   81. RM_CONTROL 0x2080852b [not in ABI table] n=1 size=32 params=2836 => DENIED (no handler, id 0x2080852b) x1
   82. RM_CONTROL 0x2080852c [not in ABI table] n=2 size=32 params=1440 => DENIED (no handler, id 0x2080852c) x2
   83. RM_CONTROL 0x20808536 [not in ABI table] n=1 size=32 params=1812 => DENIED (no handler, id 0x20808536) x1
   84. RM_CONTROL 0x2080853a [not in ABI table] n=1 size=32 params=1456 => DENIED (no handler, id 0x2080853a) x1
   85. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   86. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   87. RM_CONTROL 0x2080a63c [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a63c) x1
   88. RM_CONTROL 0x2080a0f2 [not in ABI table] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a0f2) x1
   89. RM_CONTROL 0x2080a084 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x2080a084) x1
   90. RM_CONTROL 0x2080a06e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x2080a06e) x1
   91. RM_CONTROL 0x2080a0a7 [not in ABI table] n=1 size=32 params=14988 => DENIED (no handler, id 0x2080a0a7) x1
   92. RM_CONTROL 0x2080a060 [not in ABI table] n=1 size=32 params=28 => DENIED (no handler, id 0x2080a060) x1
   93. RM_CONTROL 0x20809019 [not in ABI table] n=1 size=32 params=10800 => DENIED (no handler, id 0x20809019) x1
   94. RM_CONTROL 0x2080a0a8 [not in ABI table] n=4 size=32 params=19724 => DENIED (no handler, id 0x2080a0a8) x4
   95. RM_CONTROL 0x2080a0a4 [not in ABI table] n=1 size=32 params=67396 => DENIED (no handler, id 0x2080a0a4) x1
   96. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   97. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
   98. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   99. NV_ESC_RM_FREE (0x29) [custom RmFree] n=4 size=16 => handled x4
  100. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-csv-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=69 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 5 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 52 (nvidia-uvm=3 nvidia0=4 nvidiactl=45)
ioctl size source: _IOC_SIZE=49 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=30 handled=22
worklist (39 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    4. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    5. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    6. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    7. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    8. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   12. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   13. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   14. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   15. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   16. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   17. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   18. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   19. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   20. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   21. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   22. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   23. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   24. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=2 size=32 params=1028 => handled x2
   25. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   26. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x80028e) x1
   27. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x800294) x1
   28. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   29. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   30. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   31. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   32. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   33. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   34. RM_CONTROL 0x00de0001 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0xde0001) x1
   35. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   36. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   37. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   38. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => handled x3
   39. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: cuda_plain-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=522 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 97 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 411 (nvidia-uvm=89 nvidia0=30 nvidiactl=292)
ioctl size source: _IOC_SIZE=322 layout_table=89; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=248 REJECTED=1 handled=162
worklist (100 distinct requests, first-seen order):
    1. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    2. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    3. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    4. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => REJECTED after the driver: ValidationFailed: unknown RM object (N, N) [object the trace never shows created] x1; handled x2
    5. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    6. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    7. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    8. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
    9. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   10. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   12. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   13. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   14. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   15. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   16. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   17. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   18. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   19. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   20. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   21. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   22. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   23. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   24. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   25. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   26. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   27. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   28. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   29. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   30. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   31. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   32. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   33. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   34. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   35. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   36. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   37. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   38. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   39. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   40. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   42. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   43. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   44. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   45. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   46. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   47. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   48. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   49. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   50. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   51. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   52. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   53. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   54. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   55. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   56. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   57. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   58. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   59. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   60. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   61. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   62. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   63. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   64. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   65. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   66. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   67. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   68. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   69. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   70. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   71. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   72. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   73. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   74. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   75. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=18 size=48 params=0 => DENIED (no handler, id 0x40) x18
   76. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=28 size=24 => DENIED (no handler, id 0x49) x28
   77. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=28 size=9264 => DENIED (no handler, id 0x21) x28
   78. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   79. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   80. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   81. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   82. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   83. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   84. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   85. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   86. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   87. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   88. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   89. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   90. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   91. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   92. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=1 size=24 => handled x1
   93. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   94. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   95. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   96. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   97. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
   98. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
   99. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  100. UVM 0x22 UVM_FREE [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x2
mmap on device nodes:
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x8
==== nv_trace_audit: cuda_uvm-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=527 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 96 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 413 (nvidia-uvm=93 nvidia0=30 nvidiactl=290)
ioctl size source: _IOC_SIZE=320 layout_table=93; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=248 REJECTED=1 handled=164
worklist (103 distinct requests, first-seen order):
    1. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    2. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    3. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    4. NV_ESC_RM_FREE (0x29) [custom RmFree] n=2 size=16 => REJECTED after the driver: ValidationFailed: unknown RM object (N, N) [object the trace never shows created] x1; handled x1
    5. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    6. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    7. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    8. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
    9. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   10. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   12. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   13. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   14. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   15. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   16. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   17. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   18. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   19. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   20. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   21. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   22. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   23. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   24. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   25. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   26. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   27. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   28. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   29. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   30. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   31. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   32. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   33. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   34. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   35. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   36. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   37. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   38. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   39. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   40. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   42. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   43. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   44. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   45. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   46. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   47. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   48. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   49. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   50. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   51. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   52. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   53. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   54. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   55. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   56. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   57. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   58. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   59. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   60. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   61. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   62. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   63. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   64. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   65. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   66. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   67. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   68. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   69. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   70. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   71. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   72. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   73. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   74. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   75. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=17 size=48 params=0 => DENIED (no handler, id 0x40) x17
   76. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=27 size=24 => DENIED (no handler, id 0x49) x27
   77. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=27 size=9264 => DENIED (no handler, id 0x21) x27
   78. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   79. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   80. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   81. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   82. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   83. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   84. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   85. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   86. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   87. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   88. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   89. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   90. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   91. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   92. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=2 size=24 => handled x2
   93. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   94. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   95. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   96. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   97. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
   98. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
   99. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  100. UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] n=2 size=24 => handled x2
  101. UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] n=1 size=32 => DENIED (no handler, id 0x1f) x1
  102. UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] n=2 size=40 => DENIED (no handler, id 0x2f) x2
  103. UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [14..17)[18..19)[20..21)[35..36)[45..46)[52..53) of 2304 B x2
mmap on device nodes:
  nvidia-uvm len=16777216 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x8
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): timed out x1
==== worklist over 10 trace(s): 180 distinct calls, first-seen order ====
gVisor column: gvisor_nvproxy_580.95.05.tsv; (a) denied here, gVisor allows; (b) denied by both; (c) denied by both and in neither table
| # | call | n: nvidia-smi / nvidia-smi-q / nvidia-smi-csv / cuda_plain / cuda_uvm / nvidia-smi-runsc / nvidia-smi-q-runsc / nvidia-smi-csv-runsc / cuda_plain-runsc / cuda_uvm-runsc | refused natively: nvidia-smi / nvidia-smi-q / nvidia-smi-csv / cuda_plain / cuda_uvm / nvidia-smi-runsc / nvidia-smi-q-runsc / nvidia-smi-csv-runsc / cuda_plain-runsc / cuda_uvm-runsc | block B | params B | proxy | gVisor |
|---|---|---|---|---|---|---|---|
| 1 | NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 72 |  | handled | allows NV_ESC_CHECK_VERSION_STR |
| 2 | NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] | 1 / 1 / 1 / 2 / 2 / - / - / - / - / - | 0 / 0 / 0 / 0 / 0 / - / - / - / - / - | 8 |  | handled | allows NV_ESC_SYS_PARAMS |
| 3 | NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] | 1 / 1 / 1 / 2 / 2 / 1 / 1 / 1 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 2304 |  | handled | allows NV_ESC_CARD_INFO |
| 4 | RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] | 1 / 1 / 1 / 2 / 2 / 1 / 1 / 1 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x0) | (a) allows NV01_ROOT |
| 5 | RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] | 2 / 2 / 2 / 1 / 1 / 2 / 2 / 2 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 384 | DENIED (no handler, id 0x214) | (a) allows NV0000_CTRL_CMD_GPU_GET_PROBED_IDS |
| 6 | RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 12 | DENIED (no handler, id 0x21b) | (a) allows NV0000_CTRL_CMD_GPU_GET_PCI_INFO |
| 7 | RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 12 | DENIED (no handler, id 0x279) | (a) allows NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE |
| 8 | RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 4 | DENIED (no handler, id 0x289) | (a) allows NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID |
| 9 | NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 8 |  | handled | allows NV_ESC_WAIT_OPEN_COMPLETE |
| 10 | RM_ALLOC class 0xc639 [not in ABI table] | 1 / 1 / 1 / - / - / - / - / - / - / - | 0 / 0 / 0 / - / - / - / - / - / - / - | 48 | 0 | DENIED (no handler, id 0xc639) | (c) denies (not in table): status NV_ERR_INVALID_CLASS |
| 11 | RM_ALLOC class 0xc640 [not in ABI table] | 1 / 1 / 1 / - / - / - / - / - / - / - | 0 / 0 / 0 / - / - / - / - / - / - / - | 48 | 0 | DENIED (no handler, id 0xc640) | (c) denies (not in table): status NV_ERR_INVALID_CLASS |
| 12 | UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 16 |  | handled | allows UVM_INITIALIZE |
| 13 | UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 8 |  | handled | allows UVM_MM_INITIALIZE |
| 14 | RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 132 | DENIED (no handler, id 0x215) | (a) allows NV0000_CTRL_CMD_GPU_ATTACH_IDS |
| 15 | RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] | 4 / 5 / 4 / 3 / 3 / 4 / 5 / 4 / 3 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 40 | DENIED (no handler, id 0x202) | (a) allows NV0000_CTRL_CMD_GPU_GET_ID_INFO |
| 16 | RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] | 2 / 2 / 2 / 2 / 2 / 2 / 2 / 2 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 128 | DENIED (no handler, id 0x201) | (a) allows NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS |
| 17 | NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] | 2 / 2 / 2 / 10 / 10 / 2 / 2 / 2 / 10 / 10 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 4 |  | handled | allows NV_ESC_REGISTER_FD |
| 18 | NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 1 / 1 / 1 / 1 / 1 | 560 |  | DENIED (no handler, id 0xc23046d7) | (a) allows NV_ESC_NUMA_INFO |
| 19 | RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x80) | (a) allows NV01_DEVICE_0 |
| 20 | RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 8 | handled | allows NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE |
| 21 | RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x2080) | (a) allows NV20_SUBDEVICE_0 |
| 22 | RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] | 2 / 2 / 2 / - / - / 2 / 2 / 2 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 264 | handled | allows NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO |
| 23 | RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_MC_GET_ARCH_INFO |
| 24 | RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] | 1 / 2 / 1 / 2 / 2 / 1 / 2 / 1 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 268 | DENIED (no handler, id 0x2080014a) | (a) allows NV2080_CTRL_CMD_GPU_GET_GID_INFO |
| 25 | RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] | 5 / 9 / 1 / 1 / 1 / 5 / 9 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 564 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFO_V2 |
| 26 | RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 40 | DENIED (no handler, id 0x101) | (a) allows NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION |
| 27 | RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] | 1 / 1 / 1 / 2 / 2 / 1 / 1 / 1 / 2 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 132 | handled | allows NV2080_CTRL_CMD_GPU_GET_NAME_STRING |
| 28 | RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] | 1 / 3 / - / - / - / 1 / 3 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 16 | DENIED (no handler, id 0x20801802) | (a) allows NV2080_CTRL_CMD_BUS_GET_INFO |
| 29 | RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCI_INFO |
| 30 | RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 4 | handled | allows NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE |
| 31 | RM_CONTROL 0x0080028e [not in ABI table] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 1 / 1 / 1 / - / - | 32 | 1 | DENIED (no handler, id 0x80028e) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 32 | RM_CONTROL 0x00800294 [not in ABI table] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 1 / 1 / 1 / - / - | 32 | 4 | DENIED (no handler, id 0x800294) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 33 | RM_ALLOC class 0x2081 [not in ABI table] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x2081) | (a) allows NV2081_BINAPI |
| 34 | RM_CONTROL 0x20810108 [not in ABI table] | 1 / 2 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 992 | DENIED (no handler, id 0x20810108) | (a) allows NV2081_BINAPI control (any cmd of class 0x2081) |
| 35 | RM_ALLOC class 0x0073 [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 1 / 1 / - / - / - | 48 | 0 | DENIED (no handler, id 0x73) | (b) denies NV04_DISPLAY_COMMON (graphics only): status NV_ERR_INVALID_CLASS |
| 36 | RM_CONTROL 0x00730102 [not in ABI table] | 2 / 1 / - / - / - / - / - / - / - / - | 0 / 0 / - / - / - / - / - / - / - / - | 32 | 12 | DENIED (no handler, id 0x730102) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 37 | RM_CONTROL 0x0073010c [not in ABI table] | 8 / 4 / - / - / - / - / - / - / - / - | 0 / 0 / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x73010c) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 38 | RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] | 6 / 6 / - / - / - / 6 / 6 / - / - / - | 4 / 4 / - / - / - / 4 / 4 / - / - / - | 32 | 5 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION |
| 39 | RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 32 | 0 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT |
| 40 | RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 4 | handled | allows NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT_V575 |
| 41 | RM_CONTROL 0x2080852e [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 528 | DENIED (no handler, id 0x2080852e) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 42 | RM_CONTROL 0x2080852f [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 776 | DENIED (no handler, id 0x2080852f) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 43 | RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xde) | (a) allows RM_USER_SHARED_DATA |
| 44 | RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] | 1 / 1 / 1 / 26 / 26 / 1 / 1 / 1 / 26 / 26 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 12 | handled | allows NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE |
| 45 | NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] | 1 / 1 / 1 / 26 / 26 / 1 / 1 / 1 / 26 / 26 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 56 |  | handled | allows NV_ESC_RM_MAP_MEMORY |
| 46 | RM_CONTROL 0x00de0001 [not in ABI table] | 3 / 6 / 1 / - / - / 3 / 6 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 8 | DENIED (no handler, id 0xde0001) | (a) allows NV00DE_CTRL_CMD_REQUEST_DATA_POLL |
| 47 | RM_CONTROL 0x2080a618 [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 8620 | DENIED (no handler, id 0x2080a618) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 48 | RM_CONTROL 0x2080a612 [not in ABI table] | 1 / 1 / - / - / - / 1 / 1 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 11680 | DENIED (no handler, id 0x2080a612) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 49 | RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] | 1 / 3 / 2 / 5 / 5 / 1 / 3 / 2 / 5 / 5 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 1028 | handled | allows NV2080_CTRL_CMD_FB_GET_INFO_V2 |
| 50 | RM_CONTROL 0x20809009 [not in ABI table] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 8 | DENIED (no handler, id 0x20809009) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 51 | RM_CONTROL 0x20809064 [not in ABI table] | 4 / 4 / 4 / - / - / 4 / 4 / 4 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 520 | DENIED (no handler, id 0x20809064) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 52 | RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] | 1 / 1 / - / 1 / 1 / 1 / 1 / - / 1 / 1 | 0 / 0 / - / 0 / 0 / 0 / 0 / - / 0 / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES |
| 53 | RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] | 2 / 2 / - / 1 / 1 / 2 / 2 / - / 1 / 1 | 0 / 0 / - / 0 / 0 / 0 / 0 / - / 0 / 0 | 32 | 804 | handled | allows NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 |
| 54 | RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] | 3 / 3 / - / - / - / 3 / 3 / - / - / - | 0 / 0 / - / - / - / 0 / 0 / - / - / - | 32 | 3812 | DENIED (no handler, id 0x2080018d) | (a) allows NV2080_CTRL_CMD_GPU_GET_PIDS |
| 55 | RM_ALLOC class 0x208f [not in ABI table] | 1 / - / - / - / - / 1 / 1 / - / - / - | 0 / - / - / - / - / 0 / 0 / - / - / - | 48 | 0 | DENIED (no handler, id 0x208f) | (a) allows NV20_SUBDEVICE_DIAG |
| 56 | RM_CONTROL 0x208f1105 [not in ABI table] | 1 / - / - / - / - / 1 / 1 / - / - / - | 0 / - / - / - / - / 0 / 0 / - / - / - | 32 | 8 | DENIED (no handler, id 0x208f1105) | (a) allows NV208F_CTRL_CMD_GPU_VERIFY_INFOROM |
| 57 | UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 1024 |  | handled | allows UVM_DEINITIALIZE |
| 58 | NV_ESC_RM_FREE (0x29) [custom RmFree] | 5 / 4 / 3 / 3 / 2 / 4 / 4 / 3 / 3 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 16 |  | handled; REJECTED after the driver: ValidationFailed: unknown RM object (N, N) [object the trace never shows created] | (a) allows NV_ESC_RM_FREE |
| 59 | RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / - / - | 0 / 0 / 0 / - / - / 0 / 0 / 0 / - / - | 32 | 128 | DENIED (no handler, id 0x216) | (a) allows NV0000_CTRL_CMD_GPU_DETACH_IDS |
| 60 | RM_CONTROL 0x00730107 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - | 32 | 12 | DENIED (no handler, id 0x730107) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 61 | RM_CONTROL 0x00730108 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x730108) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 62 | RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 32 | 32 | DENIED (no handler, id 0x205) | (a) allows NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 |
| 63 | UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 8 |  | handled | allows UVM_PAGEABLE_MEM_ACCESS |
| 64 | RM_CONTROL 0x00000b02 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0xb02) | (b) denies NV0000_CTRL_CMD_GPUACCT_GET_ACCOUNTING_STATE (graphics only): status NV_ERR_NOT_SUPPORTED |
| 65 | RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] | - / 3 / - / - / - / - / 3 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 136 | handled | allows NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO |
| 66 | RM_CONTROL 0x20800802 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 16 | DENIED (no handler, id 0x20800802) | (a) allows NV2080_CTRL_CMD_BIOS_GET_INFO |
| 67 | RM_CONTROL 0x208001a4 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 16 | DENIED (no handler, id 0x208001a4) | (b) denies NV2080_CTRL_CMD_GPU_GET_CHIP_DETAILS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 68 | RM_CONTROL 0x20803083 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 39 | DENIED (no handler, id 0x20803083) | (b) denies NV2080_CTRL_CMD_NVLINK_GET_PLATFORM_INFO (fabric-imex|graphics only): status NV_ERR_NOT_SUPPORTED |
| 69 | RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 16 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION |
| 70 | RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 48 | 0 | DENIED (no handler, id 0x90e7) | (b) denies GF100_SUBDEVICE_INFOROM (graphics only): status NV_ERR_INVALID_CLASS |
| 71 | RM_CONTROL 0x90e70113 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - | - / 1 / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x90e70113) | (b) denies NV90E7_CTRL_CMD_BBX_GET_LAST_FLUSH_TIME (graphics only): status NV_ERR_NOT_SUPPORTED |
| 72 | RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 32 | 28 | handled | allows NV2080_CTRL_CMD_BUS_GET_C2C_INFO |
| 73 | RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 4 | handled | HANDLED HERE ONLY: denies NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION (graphics only): status NV_ERR_NOT_SUPPORTED |
| 74 | RM_CONTROL 0x20803601 [not in ABI table] | - / 1 / - / 2 / 2 / - / 1 / - / 2 / 2 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 32 | 72 | DENIED (no handler, id 0x20803601) | (a) allows NV2080_CTRL_CMD_GSP_GET_FEATURES |
| 75 | RM_CONTROL 0x20801813 [not in ABI table] | - / 2 / - / - / - / - / 2 / - / - / - | - / 0 / - / - / - / - / 2 / - / - / - | 32 | 76 | DENIED (no handler, id 0x20801813) | (b) denies NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 76 | RM_CONTROL 0x20801819 [not in ABI table] | - / 4 / - / - / - / - / 2 / - / - / - | - / 0 / - / - / - / - / 2 / - / - / - | 32 | 32 | DENIED (no handler, id 0x20801819) | (b) denies NV2080_CTRL_CMD_BUS_GET_PEX_UTIL_COUNTERS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 77 | RM_CONTROL 0x20801829 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0x20801829) | (b) denies NV2080_CTRL_CMD_BUS_GET_PCIE_REQ_ATOMICS_CAPS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 78 | RM_CONTROL 0x20801830 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 4 | DENIED (no handler, id 0x20801830) | (b) denies NV2080_CTRL_CMD_BUS_GET_PCIE_CPL_ATOMICS_CAPS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 79 | RM_CONTROL 0x2080a080 [not in ABI table] | - / 2 / - / - / - / - / 2 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 52 | DENIED (no handler, id 0x2080a080) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 80 | RM_CONTROL 0x20808546 [not in ABI table] | - / 17 / - / - / - / - / 17 / - / - / - | - / 15 / - / - / - / - / 15 / - / - / - | 32 | 24 | DENIED (no handler, id 0x20808546) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 81 | RM_CONTROL 0x20808542 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 504 | DENIED (no handler, id 0x20808542) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 82 | RM_CONTROL 0x20809038 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 4 | DENIED (no handler, id 0x20809038) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 83 | RM_CONTROL 0x2080016d [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0x2080016d) | (b) denies NV2080_CTRL_CMD_GPU_GET_NVENC_SW_SESSION_STATS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 84 | RM_CONTROL 0x2080017b [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 12 | DENIED (no handler, id 0x2080017b) | (b) denies NV2080_CTRL_CMD_GPU_GET_NVFBC_SW_SESSION_STATS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 85 | RM_CONTROL 0x20801355 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 4 | DENIED (no handler, id 0x20801355) | (b) denies NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_PENDING_CONFIGURATION (graphics only): status NV_ERR_NOT_SUPPORTED |
| 86 | RM_CONTROL 0x20801358 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS [simple, 4 B] | - / 1 / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - | 32 | 4 | handled | allows NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS_V575 |
| 87 | RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 40 | handled | allows NV2080_CTRL_CMD_ECC_GET_ECI_COUNTERS |
| 88 | RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 96 | handled | allows NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS |
| 89 | RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | 32 | 1464 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS |
| 90 | RM_CONTROL 0x20803404 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 1 / - / - / - | 32 | 2 | DENIED (no handler, id 0x20803404) | (b) denies NV2080_CTRL_CMD_ECC_GET_REPAIR_STATUS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 91 | RM_CONTROL 0x20801322 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 2056 | DENIED (no handler, id 0x20801322) | (b) denies NV2080_CTRL_CMD_FB_GET_OFFLINED_PAGES (graphics only): status NV_ERR_NOT_SUPPORTED |
| 92 | RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 6152 | handled | allows NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS |
| 93 | RM_CONTROL 0x2080852a [not in ABI table] | - / 3 / - / - / - / - / 3 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1784 | DENIED (no handler, id 0x2080852a) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 94 | RM_CONTROL 0x2080852b [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 2836 | DENIED (no handler, id 0x2080852b) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 95 | RM_CONTROL 0x2080852c [not in ABI table] | - / 2 / - / - / - / - / 2 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1440 | DENIED (no handler, id 0x2080852c) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 96 | RM_CONTROL 0x20808536 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1812 | DENIED (no handler, id 0x20808536) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 97 | RM_CONTROL 0x2080853a [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1456 | DENIED (no handler, id 0x2080853a) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 98 | RM_CONTROL 0x2080a63c [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 16 | DENIED (no handler, id 0x2080a63c) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 99 | RM_CONTROL 0x2080a0f2 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 1 / - / - / - / - / 1 / - / - / - | 32 | 96 | DENIED (no handler, id 0x2080a0f2) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 100 | RM_CONTROL 0x2080a084 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 4 | DENIED (no handler, id 0x2080a084) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 101 | RM_CONTROL 0x2080a06e [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 1 | DENIED (no handler, id 0x2080a06e) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 102 | RM_CONTROL 0x2080a0a7 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 14988 | DENIED (no handler, id 0x2080a0a7) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 103 | RM_CONTROL 0x2080a060 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 28 | DENIED (no handler, id 0x2080a060) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 104 | RM_CONTROL 0x20809019 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 10800 | DENIED (no handler, id 0x20809019) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 105 | RM_CONTROL 0x2080a0a8 [not in ABI table] | - / 4 / - / - / - / - / 4 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 19724 | DENIED (no handler, id 0x2080a0a8) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 106 | RM_CONTROL 0x2080a0a4 [not in ABI table] | - / 1 / - / - / - / - / 1 / - / - / - | - / 0 / - / - / - / - / 0 / - / - / - | 32 | 67396 | DENIED (no handler, id 0x2080a0a4) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 107 | RM_CONTROL 0x208001a3 [not in ABI table] | - / 1 / - / 1 / 1 / - / 1 / - / 1 / 1 | - / 0 / - / 0 / 0 / - / 0 / - / 0 / 0 | 32 | 56 | DENIED (no handler, id 0x208001a3) | (a) allows NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO |
| 108 | RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 12 | DENIED (no handler, id 0xd04) | (a) allows NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY |
| 109 | RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xcb33) | (a) allows NV_CONFIDENTIAL_COMPUTE |
| 110 | RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NV0000_CTRL_CMD_SYSTEM_GET_FEATURES |
| 111 | RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 2244 | DENIED (no handler, id 0xa04) | (a) allows NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO |
| 112 | RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 6 | handled | allows NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES |
| 113 | RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 3076 | DENIED (no handler, id 0x288) | (a) allows NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS |
| 114 | RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 3 | handled | allows NV0080_CTRL_CMD_HOST_GET_CAPS_V2 |
| 115 | RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES |
| 116 | RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 420 | handled | allows NV2080_CTRL_CMD_BUS_GET_INFO_V2 |
| 117 | RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 200 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO |
| 118 | RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 112 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS |
| 119 | RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 340 | handled | allows NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 |
| 120 | RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO |
| 121 | RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE |
| 122 | NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] | - / - / - / 8 / 8 / - / - / - / 8 / 8 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 16 |  | handled | allows NV_ESC_ALLOC_OS_EVENT |
| 123 | RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 32 | DENIED (no handler, id 0x20801201) | (a) allows NV2080_CTRL_CMD_GR_GET_INFO |
| 124 | RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 24 | handled | allows NV2080_CTRL_CMD_GR_GET_GPC_MASK |
| 125 | RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] | - / - / - / 11 / 11 / - / - / - / 11 / 11 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 24 | handled | allows NV2080_CTRL_CMD_GR_GET_TPC_MASK |
| 126 | RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 48 | handled | allows NV2080_CTRL_CMD_GR_GET_CAPS_V2 |
| 127 | RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 136 | handled | allows NV2080_CTRL_CMD_CE_GET_ALL_CAPS |
| 128 | RM_CONTROL 0x20801230 [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 32 | DENIED (no handler, id 0x20801230) | (a) allows NV2080_CTRL_CMD_GR_GET_SM_ISSUE_RATE_MODIFIER |
| 129 | RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 9240 | handled | allows NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER |
| 130 | RM_CONTROL 0x20803801 [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 1928 | DENIED (no handler, id 0x20803801) | (a) allows NV2080_CTRL_CMD_GRMGR_GET_GR_FS_INFO |
| 131 | RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 3 | handled | allows NV0080_CTRL_CMD_FB_GET_CAPS_V2 |
| 132 | RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xc661) | (a) allows HOPPER_USERMODE_A |
| 133 | NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 40 |  | DENIED (no handler, id 0xc028465e) | (a) allows NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO |
| 134 | RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] | - / - / - / 2 / 2 / - / - / - / 2 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x90f1) | (a) allows FERMI_VASPACE_A |
| 135 | RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 64 | handled | allows NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING |
| 136 | RM_CONTROL 0x20808159 [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 332 | DENIED (no handler, id 0x20808159) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 137 | RM_CONTROL 0x2080220c [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 0 | DENIED (no handler, id 0x2080220c) | (a) allows NV2080_CTRL_CMD_RC_RELEASE_WATCHDOG_REQUESTS |
| 138 | RM_CONTROL 0x20802210 [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 0 | DENIED (no handler, id 0x20802210) | (a) allows NV2080_CTRL_CMD_RC_SOFT_DISABLE_WATCHDOG |
| 139 | RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 1352 | DENIED (no handler, id 0x13a) | (a) allows NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX |
| 140 | RM_CONTROL 0x20808162 [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 1 | DENIED (no handler, id 0x20808162) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 141 | RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 13344 | DENIED (no handler, id 0x20803002) | (a) allows NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS |
| 142 | UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 40 |  | handled | allows UVM_REGISTER_GPU |
| 143 | UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] | - / - / - / 1 / 1 / - / - / - / - / - | - / - / - / 0 / 0 / - / - / - / - / - | 24 |  | DENIED (capability 0x8 not granted) | (b) denies UVM_PAGEABLE_MEM_ACCESS_ON_GPU (video only): EINVAL |
| 144 | UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] | - / - / - / 8 / 8 / - / - / - / 8 / 8 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 16 |  | DENIED (no handler, id 0x17) | (a) allows UVM_CREATE_RANGE_GROUP |
| 145 | RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x50a0) | (a) allows NV50_MEMORY_VIRTUAL |
| 146 | RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 8 | handled | allows NV2080_CTRL_CMD_PERF_BOOST |
| 147 | RM_CONTROL 0x20800145 [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 0 | DENIED (no handler, id 0x20800145) | (a) allows NV2080_CTRL_CMD_GPU_ACQUIRE_COMPUTE_MODE_RESERVATION |
| 148 | UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 |  | handled | allows UVM_REGISTER_GPU_VASPACE |
| 149 | RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] | - / - / - / 18 / 17 / - / - / - / 18 / 17 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x40) | (a) allows NV01_MEMORY_LOCAL_USER |
| 150 | UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] | - / - / - / 28 / 27 / - / - / - / 28 / 27 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 24 |  | DENIED (no handler, id 0x49) | (a) allows UVM_CREATE_EXTERNAL_RANGE |
| 151 | UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] | - / - / - / 28 / 27 / - / - / - / 28 / 27 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 9264 |  | DENIED (no handler, id 0x21) | (a) allows UVM_MAP_EXTERNAL_ALLOCATION |
| 152 | RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] | - / - / - / 3 / 3 / - / - / - / 3 / 3 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xa06c) | (a) allows KEPLER_CHANNEL_GROUP_A |
| 153 | RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x9067) | (a) allows FERMI_CONTEXT_SHARE_A |
| 154 | RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] | - / - / - / 22 / 22 / - / - / - / 22 / 22 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x3e) | (a) allows NV01_MEMORY_SYSTEM |
| 155 | RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] | - / - / - / 16 / 16 / - / - / - / 16 / 16 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xc96f) | (a) allows BLACKWELL_CHANNEL_GPFIFO_A |
| 156 | RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] | - / - / - / 16 / 16 / - / - / - / 16 / 16 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 24 | DENIED (no handler, id 0x80170d) | (a) allows NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST |
| 157 | RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] | - / - / - / 8 / 8 / - / - / - / 8 / 8 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xcec0) | (a) allows BLACKWELL_COMPUTE_B |
| 158 | RM_CONTROL 0x906f0101 [not in ABI table] | - / - / - / 20 / 20 / - / - / - / 20 / 20 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 16 | DENIED (no handler, id 0x906f0101) | (a) allows NV906F_CTRL_GET_CLASS_ENGINEID |
| 159 | RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] | - / - / - / 12 / 12 / - / - / - / 12 / 12 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xcab5) | (a) allows BLACKWELL_DMA_COPY_B |
| 160 | RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] | - / - / - / 16 / 16 / - / - / - / 16 / 16 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | handled | allows NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN |
| 161 | RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] | - / - / - / 8 / 8 / - / - / - / 8 / 8 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE |
| 162 | UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] | - / - / - / 16 / 16 / - / - / - / 16 / 16 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 56 |  | DENIED (no handler, id 0x1b) | (a) allows UVM_REGISTER_CHANNEL |
| 163 | RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] | - / - / - / 3 / 3 / - / - / - / 3 / 3 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 3 | handled | allows NVA06C_CTRL_CMD_GPFIFO_SCHEDULE |
| 164 | RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] | - / - / - / 7 / 7 / - / - / - / 7 / 7 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | handled | allows NV01_EVENT_OS_EVENT |
| 165 | UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 9248 |  | DENIED (no handler, id 0x44) | (a) allows UVM_ALLOC_SEMAPHORE_POOL |
| 166 | UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] | - / - / - / 1 / 2 / - / - / - / 1 / 2 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 24 |  | handled | allows UVM_VALIDATE_VA_RANGE |
| 167 | RM_ALLOC_MEMORY class 0x0071 | - / - / - / 4 / 4 / - / - / - / 4 / 4 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 56 |  | DENIED (no handler, id 0x71) | (a) allows NV01_MEMORY_SYSTEM_OS_DESCRIPTOR |
| 168 | UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 40 |  | DENIED (no handler, id 0x41) | (a) allows UVM_MAP_DYNAMIC_PARALLELISM_REGION |
| 169 | RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x83de) | (a) allows GT200_DEBUGGER |
| 170 | RM_CONTROL 0x83de0309 [not in ABI table] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 4 | DENIED (no handler, id 0x83de0309) | (a) allows NV83DE_CTRL_CMD_DEBUG_SET_EXCEPTION_MASK |
| 171 | RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 32 | handled | allows NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE |
| 172 | RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 8 | handled | allows NVA06C_CTRL_CMD_SET_TIMESLICE |
| 173 | RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] | - / - / - / 1 / 1 / - / - / - / 1 / 1 | - / - / - / 0 / 0 / - / - / - / 0 / 0 | 32 | 1 | handled | allows NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL |
| 174 | UVM 0x22 UVM_FREE [simple, 24 B] | - / - / - / 1 / - / - / - / - / 1 / - | - / - / - / 0 / - / - / - / - / 0 / - | 24 |  | handled | allows UVM_FREE |
| 175 | UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] | - / - / - / - / 2 / - / - / - / - / 2 | - / - / - / - / 0 / - / - / - / - / 0 | 24 |  | handled | allows UVM_DISABLE_READ_DUPLICATION |
| 176 | UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] | - / - / - / - / 1 / - / - / - / - / 1 | - / - / - / - / 0 / - / - / - / - / 0 | 32 |  | DENIED (no handler, id 0x1f) | (a) allows UVM_SET_RANGE_GROUP |
| 177 | UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] | - / - / - / - / 2 / - / - / - / - / 2 | - / - / - / - / 0 / - / - / - / - / 0 | 40 |  | DENIED (no handler, id 0x2f) | (a) allows UVM_UNSET_ACCESSED_BY |
| 178 | UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] | - / - / - / - / 1 / - / - / - / - / 1 | - / - / - / - / 0 / - / - / - / - / 0 | 24 |  | handled | allows UVM_UNSET_PREFERRED_LOCATION |
| 179 | RM_CONTROL 0x20810110 [not in ABI table] | - / - / - / - / - / 2 / 1 / - / - / - | - / - / - / - / - / 2 / 1 / - / - / - | 32 | 1 | DENIED (no handler, id 0x20810110) | (a) allows NV2081_BINAPI control (any cmd of class 0x2081) |
| 180 | RM_CONTROL 0x20810111 [not in ABI table] | - / - / - / - / - / - / 1 / - / - / - | - / - / - / - / - / - / 1 / - / - / - | 32 | 4 | DENIED (no handler, id 0x20810111) | (a) allows NV2081_BINAPI control (any cmd of class 0x2081) |
denied: 115 of 180 distinct calls; not judged (not captured): 0
denied where gVisor allows: 91 of 115; gVisor denies too: 16; in neither table: 8; handled here where gVisor denies: 1
--- nv_trace_audit: exit=0 wall_ms=19

######## summary ########
raw traces are not posted: they stay in $TRACE_DIR on the host that recorded them
cargo build nv_trace_audit nv_trace_selftest: exit=0
layout tables: exit=0
cc nvtrace.c: exit=0
nvcc cuda_plain.cu: exit=0
nvcc cuda_uvm.cu: exit=0
record nvidia-smi: exit=0
record nvidia-smi-q: exit=0
record nvidia-smi-csv: exit=0
record cuda_plain: exit=0
record cuda_uvm: exit=0
record nvidia-smi-runsc: exit=0
record nvidia-smi-q-runsc: exit=0
record nvidia-smi-csv-runsc: exit=0
record cuda_plain-runsc: exit=0
record cuda_uvm-runsc: exit=0
statistics of one cuda_plain run: exit=0
denied: 115 of 180 distinct calls; not judged (not captured): 0
denied where gVisor allows: 91 of 115; gVisor denies too: 16; in neither table: 8; handled here where gVisor denies: 1
```

## Native NVIDIA ioctl trace with PyTorch added, after the review of #472 (2026-11-29, driver 580.95.05)

### What changed in the tool

- **PyTorch workload.** With `TORCH_PYTHON` set, the same command also records `tools/native_gpu_probe/torch_work.py`, natively and under `runsc --nvproxy`.
  - It runs 300 matmuls, a small conv net forward pass, and the same matmuls issued from a 4-thread pool on per-thread streams.
  - Every result is compared with the CPU's within a relative tolerance of 1e-3, with TF32 off.
  - It runs only when that interpreter imports a CUDA-enabled torch, and the script never installs anything.
  - PyTorch's wheels bring their own CUDA runtime but load the system's `libcuda.so.1` and `libnvidia-ml.so.1`. Here those come from the 580.95.05 userspace, as for the other programs.
  - Under runsc, the venv root is bind-mounted read-only at `/torchenv`.
- **The audit separates what the replay cannot answer from what the proxy refuses.**
  - These are "not judged", never denied: a pointer inside parameters that the one-level recorder did not capture; what the replay broker cannot do (pass descriptors, map guest memory); guest memory with no region backing; and a free of an object the trace never shows created.
  - A row counts as denied only when the proxy refused some call in it.
- **vfork-style children are passed through.** A `vfork` or `CLONE_VM` child shares the traced process's memory, so the recorder no longer lets it touch the recorder's state. A `fork()` child is told apart by the atfork handler.
- **Safer reads and limits in the recorder.** The poll set and the epoll event are read without faulting. The sample count is clamped.
- **Script hygiene.**
  - Output is private: `umask 077`, a fresh `TRACE_DIR` from `mktemp -d`, and runsc's output directory is root's, private, and read without following links.
  - runsc cleanup is in the `EXIT` trap (also on INT and TERM).
  - Every runsc and sudo call has a timeout, and no step's timeout reaches past the budget.
  - The summary prints the time used.

### The run

- **Command:** `NVIDIA_USERSPACE_ROOT=<dir> TORCH_PYTHON=<venv>/bin/python crates/rvisor-warden-gpu/tools/native_gpu_trace.sh`. Exit 0, wall time 47 s against `TRACE_BUDGET_S=900`.
- **Commit:** `c8e1811`. The machine and toolchain are as above, with torch 2.11.0+cu128 (CUDA runtime 12.8) from the PyTorch cu128 wheel index, in a private venv with Python 3.10.12.
- **Proxies audited:** the raw output below audits `origin/main`'s proxy as merged into `c8e1811`. The second worklist row comes from the same command, run the same hour on the same machine, on `gpu-rm-alloc` `9207fc6` with `c8e1811` merged into it. That merge is clean; it is pushed as the scratch branch `gpu-nv-trace-x-rm-alloc` at `87f2422`. It ran with its own layout tables.

### Results

- **All twelve recordings exit 0.** `torch_work` passes natively and under `runsc --nvproxy`, with the same numbers: matmul maxrel 1.21e-06, conv 1.18e-07, thread pool 4.70e-07. The CUDA programs report `mismatches=0` in both.
- **Nothing missed.** Recorder ioctl count against strace on `/dev/nvidia*`: 95, 178, 55, 414, 416, and 905 for `torch_work` (out of the process's 1824 ioctls). Under runsc the recorder saw 83, 168, 52, 411, 413 and 899.
- **What PyTorch adds beyond the five workloads:** 3 distinct calls, all allowed by gVisor.
  - `NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO` (x9), and the legacy GSS controls `0x20809001` and `0x2080a026` (x22 each).
  - Main's proxy denies the two GSS controls; `gpu-rm-alloc` handles all three.
  - PyTorch also makes the NVML calls `nvidia-smi` makes. Under runsc it skips `0xc639`, `0xc640` and `UVM_PAGEABLE_MEM_ACCESS_ON_GPU`.
- **Recorder overhead,** 5 interleaved rounds, medians with min–max:

  | workload | no shim | statistics only | full trace |
  |---|---|---|---|
  | ns per ioctl on `/dev/null` | 37 (37–37) | 331 (329–336) | 3476 (3454–3543) |
  | `cuda_plain` us | 1379747 (1377675–1390374) | 1380325 (1377357–1383432) | 1386448 (1385879–1389209) |

  The vfork guard costs a `getpid` per hook call, which is part of the statistics-mode figure. This run's 331 ns and the 294 ns of the run above come from different runs and are not compared here. On the whole program the spreads overlap, so, as before, no whole-program overhead is resolved.
- **Worklist** over 183 distinct calls from 12 traces:

  | proxy | denied | denied where gVisor allows | gVisor denies too | in neither table | not judged | handled here where gVisor denies |
  |---|---|---|---|---|---|---|
  | `origin/main` as merged into `c8e1811` | 116 | 92 | 16 | 8 | 1 | 1 |
  | `gpu-rm-alloc` `9207fc6` with `c8e1811` merged | 25 | 2 | 15 | 8 | 6 | 2 |

  - Against `gpu-rm-alloc`, the two rows that are denied here but allowed by gVisor are both refused on purpose: `NV_ESC_NUMA_INFO` (gVisor refuses it in practice too, and every workload passes) and `NV2080_CTRL_CMD_GPU_GET_PIDS` (it reports host PIDs).
  - The 6 rows not judged are `RM_ALLOC_MEMORY` class `0x71` (its handler pins guest memory, and the replay memory has no region backing) and the five pointer-bearing controls above.
  - On `origin/main` the one row not judged is the `NV_ESC_RM_FREE` row.
- **Copy-out differences:** card-info bytes, the OS-event fd field and the GPU id bytes of the NV0000 controls, all expected translations. The ATTACH_IDS `failedId` difference of the earlier run is gone.

### Worklist against `gpu-rm-alloc` `9207fc6` with `c8e1811` merged (same machine, same hour)

```text
==== worklist over 12 trace(s): 183 distinct calls, first-seen order ====
gVisor column: gvisor_nvproxy_580.95.05.tsv; (a) denied here, gVisor allows; (b) denied by both; (c) denied by both and in neither table
| # | call | n: nvidia-smi / nvidia-smi-q / nvidia-smi-csv / cuda_plain / cuda_uvm / torch_work / nvidia-smi-runsc / nvidia-smi-q-runsc / nvidia-smi-csv-runsc / cuda_plain-runsc / cuda_uvm-runsc / torch_work-runsc | refused natively: nvidia-smi / nvidia-smi-q / nvidia-smi-csv / cuda_plain / cuda_uvm / torch_work / nvidia-smi-runsc / nvidia-smi-q-runsc / nvidia-smi-csv-runsc / cuda_plain-runsc / cuda_uvm-runsc / torch_work-runsc | block B | params B | proxy | gVisor |
|---|---|---|---|---|---|---|---|
| 1 | NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 72 |  | handled | allows NV_ESC_CHECK_VERSION_STR |
| 2 | NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] | 1 / 1 / 1 / 2 / 2 / 3 / - / - / - / - / - / - | 0 / 0 / 0 / 0 / 0 / 0 / - / - / - / - / - / - | 8 |  | handled | allows NV_ESC_SYS_PARAMS |
| 3 | NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] | 1 / 1 / 1 / 2 / 2 / 3 / 1 / 1 / 1 / 2 / 2 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 2304 |  | handled | allows NV_ESC_CARD_INFO |
| 4 | RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] | 1 / 1 / 1 / 2 / 2 / 3 / 1 / 1 / 1 / 2 / 2 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows NV01_ROOT |
| 5 | RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] | 2 / 2 / 2 / 1 / 1 / 3 / 2 / 2 / 2 / 1 / 1 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 384 | handled | allows NV0000_CTRL_CMD_GPU_GET_PROBED_IDS |
| 6 | RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 12 | handled | allows NV0000_CTRL_CMD_GPU_GET_PCI_INFO |
| 7 | RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 12 | handled | allows NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE |
| 8 | RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 4 | handled | allows NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID |
| 9 | NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 8 |  | handled | allows NV_ESC_WAIT_OPEN_COMPLETE |
| 10 | RM_ALLOC class 0xc639 [not in ABI table] | 1 / 1 / 1 / - / - / 1 / - / - / - / - / - / - | 0 / 0 / 0 / - / - / 0 / - / - / - / - / - / - | 48 | 0 | DENIED (status 0x22, without the driver) | (c) denies (not in table): status NV_ERR_INVALID_CLASS |
| 11 | RM_ALLOC class 0xc640 [not in ABI table] | 1 / 1 / 1 / - / - / 1 / - / - / - / - / - / - | 0 / 0 / 0 / - / - / 0 / - / - / - / - / - / - | 48 | 0 | DENIED (status 0x22, without the driver) | (c) denies (not in table): status NV_ERR_INVALID_CLASS |
| 12 | UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 16 |  | handled | allows UVM_INITIALIZE |
| 13 | UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 8 |  | handled | allows UVM_MM_INITIALIZE |
| 14 | RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 132 | handled | allows NV0000_CTRL_CMD_GPU_ATTACH_IDS |
| 15 | RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] | 4 / 5 / 4 / 3 / 3 / 7 / 4 / 5 / 4 / 3 / 3 / 7 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 40 | handled | allows NV0000_CTRL_CMD_GPU_GET_ID_INFO |
| 16 | RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] | 2 / 2 / 2 / 2 / 2 / 4 / 2 / 2 / 2 / 2 / 2 / 4 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 128 | handled | allows NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS |
| 17 | NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] | 2 / 2 / 2 / 10 / 10 / 12 / 2 / 2 / 2 / 10 / 10 / 12 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 4 |  | handled | allows NV_ESC_REGISTER_FD |
| 18 | NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 1 / 1 / 1 / 1 / 1 / 2 | 560 |  | REJECTED before the driver: ValidationFailed: NV_ESC_NUMA_INFO: host NUMA topology is not shown | (a) allows NV_ESC_NUMA_INFO |
| 19 | RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows NV01_DEVICE_0 |
| 20 | RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 8 | handled | allows NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE |
| 21 | RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows NV20_SUBDEVICE_0 |
| 22 | RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] | 2 / 2 / 2 / - / - / 2 / 2 / 2 / 2 / - / - / 2 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 264 | handled | allows NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO |
| 23 | RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_MC_GET_ARCH_INFO |
| 24 | RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] | 1 / 2 / 1 / 2 / 2 / 3 / 1 / 2 / 1 / 2 / 2 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 268 | handled | allows NV2080_CTRL_CMD_GPU_GET_GID_INFO |
| 25 | RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] | 5 / 9 / 1 / 1 / 1 / 1 / 5 / 9 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 564 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFO_V2 |
| 26 | RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 40 | NOT CAPTURED (proxy read memory the recorder did not follow, after the driver) | (not judged) allows NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION |
| 27 | RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] | 1 / 1 / 1 / 2 / 2 / 7 / 1 / 1 / 1 / 2 / 2 / 7 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 132 | handled | allows NV2080_CTRL_CMD_GPU_GET_NAME_STRING |
| 28 | RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] | 1 / 3 / - / - / - / - / 1 / 3 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 16 | NOT CAPTURED (proxy read memory the recorder did not follow, before the driver) | (not judged) allows NV2080_CTRL_CMD_BUS_GET_INFO |
| 29 | RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCI_INFO |
| 30 | RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 4 | handled | allows NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE |
| 31 | RM_CONTROL 0x0080028e [not in ABI table] | 1 / 1 / 1 / - / - / - / 1 / 1 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 1 / 1 / 1 / - / - / - | 32 | 1 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 32 | RM_CONTROL 0x00800294 [not in ABI table] | 1 / 1 / 1 / - / - / - / 1 / 1 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 1 / 1 / 1 / - / - / - | 32 | 4 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 33 | RM_ALLOC class 0x2081 NV2081_BINAPI [simple, 4 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows NV2081_BINAPI |
| 34 | RM_CONTROL 0x20810108 [not in ABI table] | 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 992 | handled | allows NV2081_BINAPI control (any cmd of class 0x2081) |
| 35 | RM_ALLOC class 0x0073 [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 1 / 1 / - / - / - / - | 48 | 0 | DENIED (status 0x22, without the driver) | (b) denies NV04_DISPLAY_COMMON (graphics only): status NV_ERR_INVALID_CLASS |
| 36 | RM_CONTROL 0x00730102 [not in ABI table] | 2 / 1 / - / - / - / - / - / - / - / - / - / - | 0 / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 37 | RM_CONTROL 0x0073010c [not in ABI table] | 8 / 4 / - / - / - / - / - / - / - / - / - / - | 0 / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 38 | RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] | 6 / 6 / - / - / - / - / 6 / 6 / - / - / - / - | 4 / 4 / - / - / - / - / 4 / 4 / - / - / - / - | 32 | 5 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION |
| 39 | RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 32 | 0 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT |
| 40 | RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 4 | handled | allows NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT_V575 |
| 41 | RM_CONTROL 0x2080852e [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 528 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 42 | RM_CONTROL 0x2080852f [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 776 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 43 | RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | handled | allows RM_USER_SHARED_DATA |
| 44 | RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] | 1 / 1 / 1 / 26 / 26 / 26 / 1 / 1 / 1 / 26 / 26 / 26 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 12 | handled | allows NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE |
| 45 | NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] | 1 / 1 / 1 / 26 / 26 / 26 / 1 / 1 / 1 / 26 / 26 / 26 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 56 |  | handled | allows NV_ESC_RM_MAP_MEMORY |
| 46 | RM_CONTROL 0x00de0001 NV00DE_CTRL_CMD_REQUEST_DATA_POLL [simple, 8 B] | 3 / 6 / 1 / - / - / - / 3 / 6 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 0 / 0 / 0 / - / - / - | 32 | 8 | handled | allows NV00DE_CTRL_CMD_REQUEST_DATA_POLL |
| 47 | RM_CONTROL 0x2080a618 [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 8620 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 48 | RM_CONTROL 0x2080a612 [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 11680 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 49 | RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] | 1 / 3 / 2 / 5 / 5 / 5 / 1 / 3 / 2 / 5 / 5 / 5 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 1028 | handled | allows NV2080_CTRL_CMD_FB_GET_INFO_V2 |
| 50 | RM_CONTROL 0x20809009 [not in ABI table] | 1 / 1 / 1 / - / - / 22 / 1 / 1 / 1 / - / - / 22 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 8 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 51 | RM_CONTROL 0x20809064 [not in ABI table] | 4 / 4 / 4 / - / - / 22 / 4 / 4 / 4 / - / - / 22 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 520 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 52 | RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] | 1 / 1 / - / 1 / 1 / 1 / 1 / 1 / - / 1 / 1 / 1 | 0 / 0 / - / 0 / 0 / 0 / 0 / 0 / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES |
| 53 | RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] | 2 / 2 / - / 1 / 1 / 1 / 2 / 2 / - / 1 / 1 / 1 | 0 / 0 / - / 0 / 0 / 0 / 0 / 0 / - / 0 / 0 / 0 | 32 | 804 | handled | allows NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 |
| 54 | RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] | 3 / 3 / - / - / - / - / 3 / 3 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 3812 | DENIED (status 0x56, without the driver) | (a) allows NV2080_CTRL_CMD_GPU_GET_PIDS |
| 55 | RM_ALLOC class 0x208f NV20_SUBDEVICE_DIAG [simple, 0 B] | 1 / - / - / - / - / - / 1 / 1 / - / - / - / - | 0 / - / - / - / - / - / 0 / 0 / - / - / - / - | 48 | 0 | handled | allows NV20_SUBDEVICE_DIAG |
| 56 | RM_CONTROL 0x208f1105 NV208F_CTRL_CMD_GPU_VERIFY_INFOROM [simple, 8 B] | 1 / - / - / - / - / - / 1 / 1 / - / - / - / - | 0 / - / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 8 | handled | allows NV208F_CTRL_CMD_GPU_VERIFY_INFOROM |
| 57 | UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] | 1 / 1 / 1 / - / - / - / 1 / 1 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 0 / 0 / 0 / - / - / - | 1024 |  | handled | allows UVM_DEINITIALIZE |
| 58 | NV_ESC_RM_FREE (0x29) [custom RmFree] | 5 / 4 / 3 / 3 / 2 / 3 / 4 / 4 / 3 / 3 / 2 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 16 |  | handled | allows NV_ESC_RM_FREE |
| 59 | RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] | 1 / 1 / 1 / - / - / - / 1 / 1 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 0 / 0 / 0 / - / - / - | 32 | 128 | handled | allows NV0000_CTRL_CMD_GPU_DETACH_IDS |
| 60 | RM_CONTROL 0x00730107 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 61 | RM_CONTROL 0x00730108 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (status 0x56, without the driver) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 62 | RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 32 | 32 | handled | allows NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 |
| 63 | UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 8 |  | handled | allows UVM_PAGEABLE_MEM_ACCESS |
| 64 | RM_CONTROL 0x00000b02 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (b) denies NV0000_CTRL_CMD_GPUACCT_GET_ACCOUNTING_STATE (graphics only): status NV_ERR_NOT_SUPPORTED |
| 65 | RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] | - / 3 / - / - / - / - / - / 3 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 136 | handled | allows NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO |
| 66 | RM_CONTROL 0x20800802 NV2080_CTRL_CMD_BIOS_GET_INFO [custom RmControlHasInfoList] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 16 | NOT CAPTURED (proxy read memory the recorder did not follow, before the driver) | (not judged) allows NV2080_CTRL_CMD_BIOS_GET_INFO |
| 67 | RM_CONTROL 0x208001a4 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 16 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_GPU_GET_CHIP_DETAILS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 68 | RM_CONTROL 0x20803083 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 39 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_NVLINK_GET_PLATFORM_INFO (fabric-imex|graphics only): status NV_ERR_NOT_SUPPORTED |
| 69 | RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 16 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION |
| 70 | RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 48 | 0 | handled | HANDLED HERE ONLY: denies GF100_SUBDEVICE_INFOROM (graphics only): status NV_ERR_INVALID_CLASS |
| 71 | RM_CONTROL 0x90e70113 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - / - / - | - / 1 / - / - / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (status 0x56, without the driver) | (b) denies NV90E7_CTRL_CMD_BBX_GET_LAST_FLUSH_TIME (graphics only): status NV_ERR_NOT_SUPPORTED |
| 72 | RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 32 | 28 | handled | allows NV2080_CTRL_CMD_BUS_GET_C2C_INFO |
| 73 | RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | handled | HANDLED HERE ONLY: denies NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION (graphics only): status NV_ERR_NOT_SUPPORTED |
| 74 | RM_CONTROL 0x20803601 NV2080_CTRL_CMD_GSP_GET_FEATURES [simple, 72 B] | - / 1 / - / 2 / 2 / 2 / - / 1 / - / 2 / 2 / 2 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 32 | 72 | handled | allows NV2080_CTRL_CMD_GSP_GET_FEATURES |
| 75 | RM_CONTROL 0x20801813 [not in ABI table] | - / 2 / - / - / - / - / - / 2 / - / - / - / - | - / 0 / - / - / - / - / - / 2 / - / - / - / - | 32 | 76 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 76 | RM_CONTROL 0x20801819 [not in ABI table] | - / 4 / - / - / - / - / - / 2 / - / - / - / - | - / 0 / - / - / - / - / - / 2 / - / - / - / - | 32 | 32 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_BUS_GET_PEX_UTIL_COUNTERS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 77 | RM_CONTROL 0x20801829 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_BUS_GET_PCIE_REQ_ATOMICS_CAPS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 78 | RM_CONTROL 0x20801830 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_BUS_GET_PCIE_CPL_ATOMICS_CAPS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 79 | RM_CONTROL 0x2080a080 [not in ABI table] | - / 2 / - / - / - / - / - / 2 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 52 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 80 | RM_CONTROL 0x20808546 [not in ABI table] | - / 17 / - / - / - / - / - / 17 / - / - / - / - | - / 15 / - / - / - / - / - / 15 / - / - / - / - | 32 | 24 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 81 | RM_CONTROL 0x20808542 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 504 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 82 | RM_CONTROL 0x20809038 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 83 | RM_CONTROL 0x2080016d [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_GPU_GET_NVENC_SW_SESSION_STATS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 84 | RM_CONTROL 0x2080017b [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 12 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_GPU_GET_NVFBC_SW_SESSION_STATS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 85 | RM_CONTROL 0x20801355 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_PENDING_CONFIGURATION (graphics only): status NV_ERR_NOT_SUPPORTED |
| 86 | RM_CONTROL 0x20801358 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS [simple, 4 B] | - / 1 / - / - / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 4 | handled | allows NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS_V575 |
| 87 | RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 40 | handled | allows NV2080_CTRL_CMD_ECC_GET_ECI_COUNTERS |
| 88 | RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 96 | handled | allows NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS |
| 89 | RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | 32 | 1464 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS |
| 90 | RM_CONTROL 0x20803404 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 2 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_ECC_GET_REPAIR_STATUS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 91 | RM_CONTROL 0x20801322 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 2056 | DENIED (status 0x56, without the driver) | (b) denies NV2080_CTRL_CMD_FB_GET_OFFLINED_PAGES (graphics only): status NV_ERR_NOT_SUPPORTED |
| 92 | RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 6152 | handled | allows NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS |
| 93 | RM_CONTROL 0x2080852a [not in ABI table] | - / 3 / - / - / - / - / - / 3 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1784 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 94 | RM_CONTROL 0x2080852b [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 2836 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 95 | RM_CONTROL 0x2080852c [not in ABI table] | - / 2 / - / - / - / - / - / 2 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1440 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 96 | RM_CONTROL 0x20808536 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1812 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 97 | RM_CONTROL 0x2080853a [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1456 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 98 | RM_CONTROL 0x2080a63c [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 16 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 99 | RM_CONTROL 0x2080a0f2 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 96 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 100 | RM_CONTROL 0x2080a084 [not in ABI table] | - / 1 / - / - / - / 22 / - / 1 / - / - / - / 22 | - / 0 / - / - / - / 0 / - / 0 / - / - / - / 0 | 32 | 4 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 101 | RM_CONTROL 0x2080a06e [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 102 | RM_CONTROL 0x2080a0a7 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 14988 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 103 | RM_CONTROL 0x2080a060 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 28 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 104 | RM_CONTROL 0x20809019 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 10800 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 105 | RM_CONTROL 0x2080a0a8 [not in ABI table] | - / 4 / - / - / - / - / - / 4 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 19724 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 106 | RM_CONTROL 0x2080a0a4 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 67396 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 107 | RM_CONTROL 0x208001a3 NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO [simple, 56 B] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 32 | 56 | handled | allows NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO |
| 108 | RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 12 | handled | allows NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY |
| 109 | RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows NV_CONFIDENTIAL_COMPUTE |
| 110 | RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV0000_CTRL_CMD_SYSTEM_GET_FEATURES |
| 111 | RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 2244 | handled | allows NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO |
| 112 | RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 6 | handled | allows NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES |
| 113 | RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 3076 | handled | allows NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS |
| 114 | RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 3 | handled | allows NV0080_CTRL_CMD_HOST_GET_CAPS_V2 |
| 115 | RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES |
| 116 | RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 420 | handled | allows NV2080_CTRL_CMD_BUS_GET_INFO_V2 |
| 117 | RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 200 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO |
| 118 | RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 112 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS |
| 119 | RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 340 | handled | allows NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 |
| 120 | RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO |
| 121 | RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE |
| 122 | NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] | - / - / - / 8 / 8 / 8 / - / - / - / 8 / 8 / 8 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 16 |  | handled | allows NV_ESC_ALLOC_OS_EVENT |
| 123 | RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 32 | NOT CAPTURED (proxy read memory the recorder did not follow, before the driver) | (not judged) allows NV2080_CTRL_CMD_GR_GET_INFO |
| 124 | RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 24 | handled | allows NV2080_CTRL_CMD_GR_GET_GPC_MASK |
| 125 | RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] | - / - / - / 11 / 11 / 11 / - / - / - / 11 / 11 / 11 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 24 | handled | allows NV2080_CTRL_CMD_GR_GET_TPC_MASK |
| 126 | RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 48 | handled | allows NV2080_CTRL_CMD_GR_GET_CAPS_V2 |
| 127 | RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 136 | handled | allows NV2080_CTRL_CMD_CE_GET_ALL_CAPS |
| 128 | RM_CONTROL 0x20801230 NV2080_CTRL_CMD_GR_GET_SM_ISSUE_RATE_MODIFIER [simple, 32 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 32 | handled | allows NV2080_CTRL_CMD_GR_GET_SM_ISSUE_RATE_MODIFIER |
| 129 | RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 9240 | handled | allows NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER |
| 130 | RM_CONTROL 0x20803801 NV2080_CTRL_CMD_GRMGR_GET_GR_FS_INFO [simple, 1928 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 1928 | handled | allows NV2080_CTRL_CMD_GRMGR_GET_GR_FS_INFO |
| 131 | RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 3 | handled | allows NV0080_CTRL_CMD_FB_GET_CAPS_V2 |
| 132 | RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows HOPPER_USERMODE_A |
| 133 | NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 40 |  | handled | allows NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO |
| 134 | RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows FERMI_VASPACE_A |
| 135 | RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 64 | handled | allows NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING |
| 136 | RM_CONTROL 0x20808159 [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 332 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 137 | RM_CONTROL 0x2080220c NV2080_CTRL_CMD_RC_RELEASE_WATCHDOG_REQUESTS [simple, 0 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 0 | handled | allows NV2080_CTRL_CMD_RC_RELEASE_WATCHDOG_REQUESTS |
| 138 | RM_CONTROL 0x20802210 NV2080_CTRL_CMD_RC_SOFT_DISABLE_WATCHDOG [simple, 0 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 0 | handled | allows NV2080_CTRL_CMD_RC_SOFT_DISABLE_WATCHDOG |
| 139 | RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 1352 | handled | allows NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX |
| 140 | RM_CONTROL 0x20808162 [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 1 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 141 | RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 13344 | handled | allows NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS |
| 142 | UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 40 |  | handled | allows UVM_REGISTER_GPU |
| 143 | UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] | - / - / - / 1 / 1 / 1 / - / - / - / - / - / - | - / - / - / 0 / 0 / 0 / - / - / - / - / - / - | 24 |  | DENIED (capability 0x8 not granted) | (b) denies UVM_PAGEABLE_MEM_ACCESS_ON_GPU (video only): EINVAL |
| 144 | UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] | - / - / - / 8 / 8 / 152 / - / - / - / 8 / 8 / 152 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 16 |  | handled | allows UVM_CREATE_RANGE_GROUP |
| 145 | RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows NV50_MEMORY_VIRTUAL |
| 146 | RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 8 | handled | allows NV2080_CTRL_CMD_PERF_BOOST |
| 147 | RM_CONTROL 0x20800145 NV2080_CTRL_CMD_GPU_ACQUIRE_COMPUTE_MODE_RESERVATION [simple, 0 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 0 | handled | allows NV2080_CTRL_CMD_GPU_ACQUIRE_COMPUTE_MODE_RESERVATION |
| 148 | UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 |  | handled | allows UVM_REGISTER_GPU_VASPACE |
| 149 | RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] | - / - / - / 18 / 17 / 79 / - / - / - / 18 / 17 / 79 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows NV01_MEMORY_LOCAL_USER |
| 150 | UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] | - / - / - / 28 / 27 / 92 / - / - / - / 28 / 27 / 92 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 24 |  | handled | allows UVM_CREATE_EXTERNAL_RANGE |
| 151 | UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] | - / - / - / 28 / 27 / 92 / - / - / - / 28 / 27 / 92 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 9264 |  | handled | allows UVM_MAP_EXTERNAL_ALLOCATION |
| 152 | RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] | - / - / - / 3 / 3 / 3 / - / - / - / 3 / 3 / 3 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows KEPLER_CHANNEL_GROUP_A |
| 153 | RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows FERMI_CONTEXT_SHARE_A |
| 154 | RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] | - / - / - / 22 / 22 / 22 / - / - / - / 22 / 22 / 22 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows NV01_MEMORY_SYSTEM |
| 155 | RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] | - / - / - / 16 / 16 / 16 / - / - / - / 16 / 16 / 16 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows BLACKWELL_CHANNEL_GPFIFO_A |
| 156 | RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] | - / - / - / 16 / 16 / 16 / - / - / - / 16 / 16 / 16 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 24 | NOT CAPTURED (proxy read memory the recorder did not follow, before the driver) | (not judged) allows NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST |
| 157 | RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] | - / - / - / 8 / 8 / 8 / - / - / - / 8 / 8 / 8 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows BLACKWELL_COMPUTE_B |
| 158 | RM_CONTROL 0x906f0101 NV906F_CTRL_GET_CLASS_ENGINEID [simple, 16 B] | - / - / - / 20 / 20 / 20 / - / - / - / 20 / 20 / 20 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 16 | handled | allows NV906F_CTRL_GET_CLASS_ENGINEID |
| 159 | RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] | - / - / - / 12 / 12 / 12 / - / - / - / 12 / 12 / 12 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows BLACKWELL_DMA_COPY_B |
| 160 | RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] | - / - / - / 16 / 16 / 16 / - / - / - / 16 / 16 / 16 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN |
| 161 | RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] | - / - / - / 8 / 8 / 8 / - / - / - / 8 / 8 / 8 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE |
| 162 | UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] | - / - / - / 16 / 16 / 16 / - / - / - / 16 / 16 / 16 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 56 |  | handled | allows UVM_REGISTER_CHANNEL |
| 163 | RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] | - / - / - / 3 / 3 / 3 / - / - / - / 3 / 3 / 3 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 3 | handled | allows NVA06C_CTRL_CMD_GPFIFO_SCHEDULE |
| 164 | RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] | - / - / - / 7 / 7 / 7 / - / - / - / 7 / 7 / 7 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows NV01_EVENT_OS_EVENT |
| 165 | UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 9248 |  | handled | allows UVM_ALLOC_SEMAPHORE_POOL |
| 166 | UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] | - / - / - / 1 / 2 / 1 / - / - / - / 1 / 2 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 24 |  | handled | allows UVM_VALIDATE_VA_RANGE |
| 167 | RM_ALLOC_MEMORY class 0x0071 | - / - / - / 4 / 4 / 7 / - / - / - / 4 / 4 / 7 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 56 |  | NOT JUDGED (guest memory has no region backing, before the driver) | (not judged) allows NV01_MEMORY_SYSTEM_OS_DESCRIPTOR |
| 168 | UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 40 |  | handled | allows UVM_MAP_DYNAMIC_PARALLELISM_REGION |
| 169 | RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows GT200_DEBUGGER |
| 170 | RM_CONTROL 0x83de0309 NV83DE_CTRL_CMD_DEBUG_SET_EXCEPTION_MASK [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV83DE_CTRL_CMD_DEBUG_SET_EXCEPTION_MASK |
| 171 | RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 32 | handled | allows NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE |
| 172 | RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 8 | handled | allows NVA06C_CTRL_CMD_SET_TIMESLICE |
| 173 | RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 1 | handled | allows NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL |
| 174 | UVM 0x22 UVM_FREE [simple, 24 B] | - / - / - / 1 / - / 1 / - / - / - / 1 / - / 1 | - / - / - / 0 / - / 0 / - / - / - / 0 / - / 0 | 24 |  | handled | allows UVM_FREE |
| 175 | UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] | - / - / - / - / 2 / - / - / - / - / - / 2 / - | - / - / - / - / 0 / - / - / - / - / - / 0 / - | 24 |  | handled | allows UVM_DISABLE_READ_DUPLICATION |
| 176 | UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] | - / - / - / - / 1 / - / - / - / - / - / 1 / - | - / - / - / - / 0 / - / - / - / - / - / 0 / - | 32 |  | handled | allows UVM_SET_RANGE_GROUP |
| 177 | UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] | - / - / - / - / 2 / - / - / - / - / - / 2 / - | - / - / - / - / 0 / - / - / - / - / - / 0 / - | 40 |  | handled | allows UVM_UNSET_ACCESSED_BY |
| 178 | UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] | - / - / - / - / 1 / - / - / - / - / - / 1 / - | - / - / - / - / 0 / - / - / - / - / - / 0 / - | 24 |  | handled | allows UVM_UNSET_PREFERRED_LOCATION |
| 179 | RM_CONTROL 0x20802209 NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO [simple, 4 B] | - / - / - / - / - / 9 / - / - / - / - / - / 9 | - / - / - / - / - / 0 / - / - / - / - / - / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO |
| 180 | RM_CONTROL 0x20809001 [not in ABI table] | - / - / - / - / - / 22 / - / - / - / - / - / 22 | - / - / - / - / - / 0 / - / - / - / - / - / 0 | 32 | 8 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 181 | RM_CONTROL 0x2080a026 [not in ABI table] | - / - / - / - / - / 22 / - / - / - / - / - / 22 | - / - / - / - / - / 0 / - / - / - / - / - / 0 | 32 | 532 | handled | allows legacy GSS control (any cmd & 0x8000) |
| 182 | RM_CONTROL 0x20810110 [not in ABI table] | - / - / - / - / - / - / 2 / 1 / - / - / - / - | - / - / - / - / - / - / 2 / 1 / - / - / - / - | 32 | 1 | handled | allows NV2081_BINAPI control (any cmd of class 0x2081) |
| 183 | RM_CONTROL 0x20810111 [not in ABI table] | - / - / - / - / - / - / - / 1 / - / - / - / - | - / - / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | handled | allows NV2081_BINAPI control (any cmd of class 0x2081) |
denied: 25 of 183 distinct calls; not judged (not captured): 6
denied where gVisor allows: 2 of 25; gVisor denies too: 15; in neither table: 8; handled here where gVisor denies: 2
```

### Raw output of the run at `c8e1811`

```text

######## native_gpu_trace.sh ########
date_utc: 2026-11-29T22:10:22Z
commit: c8e181185946d7b10b897b7204248893bc49bcfb
mode: trace
kernel: Linux 6.8.0-59-generic x86_64
PRETTY_NAME="Ubuntu 22.04.5 LTS"
rustc 1.100.0 (0ef1bc386 2026-11-09)
cc (Ubuntu 11.4.0-1ubuntu1~22.04.3) 11.4.0
strace -- version 5.16

######## driver and userspace ########
loaded module: 580.95.05
/dev/nvidia-uvm
/dev/nvidia-uvm-tools
/dev/nvidia0
/dev/nvidiactl
installed userspace: 580.178.04
userspace used: 580.95.05 (unpacked under $NVIDIA_USERSPACE_ROOT, selected by LD_LIBRARY_PATH)
Cuda compilation tools, release 13.0, V13.0.88
Build cuda_13.0.r13.0/compiler.36424714_0

######## build ########
--- cargo build nv_trace_audit nv_trace_selftest
$ cargo build --quiet --release --manifest-path ./Cargo.toml -p rvisor-warden-gpu --example nv_trace_audit -p rvisor-warden-gpuio --example nv_trace_selftest
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:50:1
   |
50 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
   | ^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
--- cargo build nv_trace_audit nv_trace_selftest: exit=0 wall_ms=36
driver version for layouts: 580.95.05
--- layout tables
$ sh -c "$0" --driver "$1" --shim-tables > "$2" $BIN/nv_trace_audit 580.95.05 $WORK/nvtrace_tables.h
--- layout tables: exit=0 wall_ms=2
--- cc nvtrace.c
$ cc -O2 -Wall -Wextra -fPIC -shared -pthread -DNVT_TABLES="nvtrace_tables.h" -I$WORK -o $WORK/libnvtrace.so ./crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c -ldl
--- cc nvtrace.c: exit=0 wall_ms=206
--- nvcc cuda_plain.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_plain ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_plain.cu
--- nvcc cuda_plain.cu: exit=0 wall_ms=425
--- nvcc cuda_uvm.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=370
--- torch check
$ env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: $TORCH_PYTHON -W ignore -c import torch, sys; print("torch", torch.__version__, "cuda runtime", torch.version.cuda); sys.exit(not torch.cuda.is_available())
torch 2.11.0+cu128 cuda runtime 12.8
--- torch check: exit=0 wall_ms=1885

######## record ########
--- record nvidia-smi
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/nvidia-smi.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/nvidia-smi.trace LD_PRELOAD=$WORK/libnvtrace.so $NVIDIA_USERSPACE_ROOT/580.95.05/nvidia-smi
--- record nvidia-smi: exit=0 wall_ms=1249
program output: 20 lines (kept in $TRACE_DIR/nvidia-smi.out)
cross-check nvidia-smi: recorder ioctls=95; strace ioctls on the recorded nodes=95 (all ioctls=95); missed by the recorder=0
raw trace: 209664 bytes, sha256 29e7f8b09adbddabc16a08cb5fdf2895d4914ffbb3ebb2c9a51d2a65278a551b
--- record nvidia-smi-q
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-q.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/nvidia-smi-q.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/nvidia-smi-q.trace LD_PRELOAD=$WORK/libnvtrace.so $NVIDIA_USERSPACE_ROOT/580.95.05/nvidia-smi -q
--- record nvidia-smi-q: exit=0 wall_ms=1369
program output: 243 lines (kept in $TRACE_DIR/nvidia-smi-q.out)
cross-check nvidia-smi-q: recorder ioctls=178; strace ioctls on the recorded nodes=178 (all ioctls=178); missed by the recorder=0
raw trace: 1043785 bytes, sha256 b486d39334f90247d07d4195dcec287be1193ad0ca0decfca4cc956bc5c9ca3b
--- record nvidia-smi-csv
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-csv.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/nvidia-smi-csv.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/nvidia-smi-csv.trace LD_PRELOAD=$WORK/libnvtrace.so $NVIDIA_USERSPACE_ROOT/580.95.05/nvidia-smi --query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu --format=csv
--- record nvidia-smi-csv: exit=0 wall_ms=1233
program output: 2 lines (kept in $TRACE_DIR/nvidia-smi-csv.out)
cross-check nvidia-smi-csv: recorder ioctls=55; strace ioctls on the recorded nodes=55 (all ioctls=55); missed by the recorder=0
raw trace: 56693 bytes, sha256 bee4c1ac33b3eae62fc573c6d482584893a98eaa85e5ee78b2cccac447a0da06
--- record cuda_plain
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_plain.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/cuda_plain.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/cuda_plain.trace LD_PRELOAD=$WORK/libnvtrace.so $WORK/cuda_plain
--- record cuda_plain: exit=0 wall_ms=1453
program output: 1 lines (kept in $TRACE_DIR/cuda_plain.out)
cuda_plain: OK n=4194304 mismatches=0
cross-check cuda_plain: recorder ioctls=414; strace ioctls on the recorded nodes=414 (all ioctls=414); missed by the recorder=0
raw trace: 1421958 bytes, sha256 b63ddd38afceb070929cce1f427523a4a6f2ccd2e666d313394dafcea2043eee
--- record cuda_uvm
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_uvm.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/cuda_uvm.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/cuda_uvm.trace LD_PRELOAD=$WORK/libnvtrace.so $WORK/cuda_uvm
--- record cuda_uvm: exit=0 wall_ms=1446
program output: 1 lines (kept in $TRACE_DIR/cuda_uvm.out)
cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
cross-check cuda_uvm: recorder ioctls=416; strace ioctls on the recorded nodes=416 (all ioctls=416); missed by the recorder=0
raw trace: 1385014 bytes, sha256 df261ebe42b681dd1ccbf27e507e88fa3f600badb18839a658df7cddcf5e7d0d
--- record torch_work
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/torch_work.out strace -f -y -qq -e trace=ioctl -o $TRACE_DIR/torch_work.strace env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_OUT=$TRACE_DIR/torch_work.trace LD_PRELOAD=$WORK/libnvtrace.so $TORCH_PYTHON $WORK/torch_work.py
--- record torch_work: exit=0 wall_ms=2813
program output: 3 lines (kept in $TRACE_DIR/torch_work.out)
torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.21e-06 conv_maxrel=1.18e-07 threads_maxrel=4.70e-07 torch=2.11.0+cu128 cuda_runtime=12.8 device="NVIDIA GeForce RTX 5090"
cross-check torch_work: recorder ioctls=905; strace ioctls on the recorded nodes=905 (all ioctls=1824); missed by the recorder=0
raw trace: 4027258 bytes, sha256 278ba0f04aa2b34f5b667c821909dc5f7a2d2b90439bbc8f9ae43f7bf7e575ea

######## record under runsc --nvproxy ########
runsc version release-20261123.2
runsc flags: --platform=systrap --nvproxy
--- record nvidia-smi-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-runsc.out /usr/bin/runsc --root $WORK/runsc$HOME --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-325477-nvidia-smi-runsc
--- record nvidia-smi-runsc: exit=0 wall_ms=1266
program output: 20 lines (kept in $TRACE_DIR/nvidia-smi-runsc.out); exit=0
recorder ioctls: 83
raw trace: 204923 bytes, sha256 62560b3ccea1a5c4a3b2b2f6b256590c5dc95d3bcfb984a3c4e16db4411bd038
--- record nvidia-smi-q-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-q-runsc.out /usr/bin/runsc --root $WORK/runsc$HOME --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-325477-nvidia-smi-q-runsc
--- record nvidia-smi-q-runsc: exit=0 wall_ms=1290
program output: 243 lines (kept in $TRACE_DIR/nvidia-smi-q-runsc.out); exit=0
recorder ioctls: 168
raw trace: 1038150 bytes, sha256 c326614d5b43a9f0b60a276f5aeb72c47544aa782285d68fc86c64051fa84531
--- record nvidia-smi-csv-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/nvidia-smi-csv-runsc.out /usr/bin/runsc --root $WORK/runsc$HOME --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-325477-nvidia-smi-csv-runsc
--- record nvidia-smi-csv-runsc: exit=0 wall_ms=1253
program output: 2 lines (kept in $TRACE_DIR/nvidia-smi-csv-runsc.out); exit=0
recorder ioctls: 52
raw trace: 54857 bytes, sha256 64f5c611e5196806c37b4ea3ad45b1ecc6ddeb44547ccac65f24868c53f34786
--- record cuda_plain-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_plain-runsc.out /usr/bin/runsc --root $WORK/runsc$HOME --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-325477-cuda-plain-runsc
--- record cuda_plain-runsc: exit=0 wall_ms=1454
program output: 1 lines (kept in $TRACE_DIR/cuda_plain-runsc.out); exit=0
cuda_plain: OK n=4194304 mismatches=0
recorder ioctls: 411
raw trace: 1414229 bytes, sha256 b83d9388b1ad23b2b1812cf1839a57e6ea7f983e338f21337be6f416fe1c5de1
--- record cuda_uvm-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/cuda_uvm-runsc.out /usr/bin/runsc --root $WORK/runsc$HOME --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-325477-cuda-uvm-runsc
--- record cuda_uvm-runsc: exit=0 wall_ms=1444
program output: 1 lines (kept in $TRACE_DIR/cuda_uvm-runsc.out); exit=0
cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
recorder ioctls: 413
raw trace: 1377235 bytes, sha256 3c33ebc00d8ae930b323446714bb3add81f0f2d53a5d49ece8f83481eea6c3c6
--- record torch_work-runsc
$ sh -c out=$0; exec "$@" > "$out" 2>&1 $TRACE_DIR/torch_work-runsc.out /usr/bin/runsc --root $WORK/runsc$HOME --platform=systrap --network=none --ignore-cgroups --nvproxy run --bundle $WORK/runsc/bundle rvisor-trace-325477-torch-work-runsc
--- record torch_work-runsc: exit=0 wall_ms=2802
program output: 3 lines (kept in $TRACE_DIR/torch_work-runsc.out); exit=0
torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.21e-06 conv_maxrel=1.18e-07 threads_maxrel=4.70e-07 torch=2.11.0+cu128 cuda_runtime=12.8 device="NVIDIA GeForce RTX 5090"
recorder ioctls: 899
raw trace: 4011982 bytes, sha256 15a07542a8862987bd4fa630066fd4aa541d90ca399d06cfa8488c3fb57124b6

######## recorder overhead ########
per-call cost: ns per control-shaped ioctl on /dev/null (fails in the kernel at once), 100000 calls
overhead loop (ns per ioctl) round 1: none=37 stats=331 trace=3543
overhead loop (ns per ioctl) round 2: none=37 stats=329 trace=3504
overhead loop (ns per ioctl) round 3: none=37 stats=331 trace=3466
overhead loop (ns per ioctl) round 4: none=37 stats=330 trace=3454
overhead loop (ns per ioctl) round 5: none=37 stats=336 trace=3476
overhead loop (ns per ioctl) none: median=37 min=37 max=37 n=5
overhead loop (ns per ioctl) stats: median=331 min=329 max=336 n=5
overhead loop (ns per ioctl) trace: median=3476 min=3454 max=3543 n=5
whole program: wall time of cuda_plain in microseconds
overhead cuda_plain (wall us) round 1: none=1379747 stats=1377357 trace=1386448
overhead cuda_plain (wall us) round 2: none=1390374 stats=1378986 trace=1389209
overhead cuda_plain (wall us) round 3: none=1377675 stats=1383432 trace=1386178
overhead cuda_plain (wall us) round 4: none=1385831 stats=1380325 trace=1385879
overhead cuda_plain (wall us) round 5: none=1379020 stats=1382389 trace=1386881
overhead cuda_plain (wall us) none: median=1379747 min=1377675 max=1390374 n=5
overhead cuda_plain (wall us) stats: median=1380325 min=1377357 max=1383432 n=5
overhead cuda_plain (wall us) trace: median=1386448 min=1385879 max=1389209 n=5
--- statistics of one cuda_plain run
$ env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64: NVTRACE_STATS=$WORK/stats LD_PRELOAD=$WORK/libnvtrace.so $WORK/cuda_plain
cuda_plain: OK n=4194304 mismatches=0
--- statistics of one cuda_plain run: exit=0 wall_ms=1377
busiest five by total time (of 102 kinds):
nvstat 1 pid=N mode=native ioctls=414 ioctl_ns=101794300 samples=414 dropped=0
K uvm 0x25 0x0 count=1 total_ns=48415573 p50_ns=48415573 p99_ns=48415573 max_ns=48415573
K uvm 0x1b 0x0 count=16 total_ns=14068721 p50_ns=944938 p99_ns=1509578 max_ns=1509578
K ctl 0x2b 0xc96f count=16 total_ns=10128427 p50_ns=592249 p99_ns=885319 max_ns=885319
K ctl 0x2b 0x3e count=22 total_ns=5479193 p50_ns=6340 p99_ns=4387864 max_ns=4387864
K ctl 0x2b 0xcec0 count=8 total_ns=2760735 p50_ns=284220 p99_ns=719689 max_ns=719689

######## audit ########
--- nv_trace_audit
$ $BIN/nv_trace_audit --driver 580.95.05 --gvisor ./crates/rvisor-warden-gpu/tools/native_gpu_trace/gvisor_nvproxy_580.95.05.tsv --label nvidia-smi $TRACE_DIR/nvidia-smi.trace --label nvidia-smi-q $TRACE_DIR/nvidia-smi-q.trace --label nvidia-smi-csv $TRACE_DIR/nvidia-smi-csv.trace --label cuda_plain $TRACE_DIR/cuda_plain.trace --label cuda_uvm $TRACE_DIR/cuda_uvm.trace --label torch_work $TRACE_DIR/torch_work.trace --label nvidia-smi-runsc $TRACE_DIR/nvidia-smi-runsc.trace --label nvidia-smi-q-runsc $TRACE_DIR/nvidia-smi-q-runsc.trace --label nvidia-smi-csv-runsc $TRACE_DIR/nvidia-smi-csv-runsc.trace --label cuda_plain-runsc $TRACE_DIR/cuda_plain-runsc.trace --label cuda_uvm-runsc $TRACE_DIR/cuda_uvm-runsc.trace --label torch_work-runsc $TRACE_DIR/torch_work-runsc.trace
==== nv_trace_audit: nvidia-smi ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=116 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 9 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED: no MIG slice assigned x2
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 95 (nvidia-uvm=3 nvidia0=4 nvidiactl=88)
ioctl size source: _IOC_SIZE=92 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=55 handled=40
worklist (59 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=1 size=8 => handled x1
    3. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    4. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    5. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    6. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    7. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    8. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    9. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   10. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   11. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   12. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   13. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   16. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   17. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   18. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   19. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   20. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   21. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   22. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   23. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   24. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   25. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=5 size=32 params=564 => handled x5
   26. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   27. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   28. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=16 => DENIED (no handler, id 0x20801802) x1
   29. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   30. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   31. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x80028e) x1
   32. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x800294) x1
   33. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   34. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   35. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x73) x1
   36. RM_CONTROL 0x00730102 [not in ABI table] n=2 size=32 params=12 => DENIED (no handler, id 0x730102) x2
   37. RM_CONTROL 0x0073010c [not in ABI table] n=8 size=32 params=16 => DENIED (no handler, id 0x73010c) x8
   38. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   39. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   40. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   42. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   43. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   44. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   45. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   46. RM_CONTROL 0x00de0001 [not in ABI table] n=3 size=32 params=8 => DENIED (no handler, id 0xde0001) x3
   47. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   48. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   49. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=1 size=32 params=1028 => handled x1
   50. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   51. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   52. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   53. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   54. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
   55. RM_ALLOC class 0x208f [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x208f) x1
   56. RM_CONTROL 0x208f1105 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x208f1105) x1
   57. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   58. NV_ESC_RM_FREE (0x29) [custom RmFree] n=5 size=16 => handled x5
   59. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-q ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=199 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 9 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED: no MIG slice assigned x2
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 178 (nvidia-uvm=4 nvidia0=4 nvidiactl=170)
ioctl size source: _IOC_SIZE=174 guessed=1 layout_table=3; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=121 handled=57
worklist (105 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=1 size=8 => handled x1
    3. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    4. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    5. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    6. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    7. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    8. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    9. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   10. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   11. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   12. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   13. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=5 size=32 params=40 => DENIED (no handler, id 0x202) x5
   16. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   17. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   18. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   19. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   20. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   21. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   22. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   23. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   24. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   25. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   26. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=9 size=32 params=564 => handled x9
   27. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x80028e) x1
   28. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x800294) x1
   29. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   30. RM_CONTROL 0x20810108 [not in ABI table] n=2 size=32 params=992 => DENIED (no handler, id 0x20810108) x2
   31. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   32. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=3 size=32 params=16 => DENIED (no handler, id 0x20801802) x3
   33. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   34. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x73) x1
   35. RM_CONTROL 0x00730107 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x730107) x1
   36. RM_CONTROL 0x00730108 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x730108) x1
   37. RM_CONTROL 0x00730102 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x730102) x1
   38. RM_CONTROL 0x0073010c [not in ABI table] n=4 size=32 params=16 => DENIED (no handler, id 0x73010c) x4
   39. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   40. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   41. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   42. RM_CONTROL 0x00000b02 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0xb02) x1
   43. RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] n=3 size=32 params=136 => handled x3
   44. RM_CONTROL 0x20800802 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x20800802) x1
   45. RM_CONTROL 0x208001a4 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x208001a4) x1
   46. RM_CONTROL 0x20803083 [not in ABI table] n=1 size=32 params=39 => DENIED (no handler, id 0x20803083) x1
   47. RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] n=1 size=32 params=16 => handled x1
   48. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   49. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   50. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   51. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   52. RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] n=1 size=48 params=0 => DENIED (no handler, id 0x90e7) x1
   53. RM_CONTROL 0x90e70113 [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x90e70113) x1
   54. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   55. RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] n=1 size=32 params=4 => handled x1
   56. RM_CONTROL 0x20803601 [not in ABI table] n=1 size=32 params=72 => DENIED (no handler, id 0x20803601) x1
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   59. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   60. RM_CONTROL 0x00de0001 [not in ABI table] n=6 size=32 params=8 => DENIED (no handler, id 0xde0001) x6
   61. RM_CONTROL 0x20801813 [not in ABI table] n=2 size=32 params=76 => DENIED (no handler, id 0x20801813) x2
   62. RM_CONTROL 0x20801819 [not in ABI table] n=4 size=32 params=32 => DENIED (no handler, id 0x20801819) x4
   63. RM_CONTROL 0x20801829 [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x20801829) x1
   64. RM_CONTROL 0x20801830 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x20801830) x1
   65. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   66. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   67. RM_CONTROL 0x2080a080 [not in ABI table] n=2 size=32 params=52 => DENIED (no handler, id 0x2080a080) x2
   68. RM_CONTROL 0x20808546 [not in ABI table] n=17 size=32 params=24 native_errno=0 native_status_nonzero=15 => DENIED (no handler, id 0x20808546) x17
   69. RM_CONTROL 0x20808542 [not in ABI table] n=1 size=32 params=504 => DENIED (no handler, id 0x20808542) x1
   70. RM_CONTROL 0x20809038 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20809038) x1
   71. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=3 size=32 params=1028 => handled x3
   72. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   73. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   74. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   75. RM_CONTROL 0x2080016d [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x2080016d) x1
   76. RM_CONTROL 0x2080017b [not in ABI table] n=1 size=32 params=12 => DENIED (no handler, id 0x2080017b) x1
   77. RM_CONTROL 0x20801355 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x20801355) x1
   78. RM_CONTROL 0x20801358 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS [simple, 4 B] n=1 size=32 params=4 => handled x1
   79. RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] n=1 size=32 params=40 => handled x1
   80. RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => handled x1
   81. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   82. RM_CONTROL 0x20803404 [not in ABI table] n=1 size=32 params=2 => DENIED (no handler, id 0x20803404) x1
   83. RM_CONTROL 0x20801322 [not in ABI table] n=1 size=32 params=2056 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801322) x1
   84. RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] n=1 size=32 params=6152 native_errno=0 native_status_nonzero=1 => handled x1
   85. RM_CONTROL 0x2080852a [not in ABI table] n=3 size=32 params=1784 => DENIED (no handler, id 0x2080852a) x3
   86. RM_CONTROL 0x2080852b [not in ABI table] n=1 size=32 params=2836 => DENIED (no handler, id 0x2080852b) x1
   87. RM_CONTROL 0x2080852c [not in ABI table] n=2 size=32 params=1440 => DENIED (no handler, id 0x2080852c) x2
   88. RM_CONTROL 0x20808536 [not in ABI table] n=1 size=32 params=1812 => DENIED (no handler, id 0x20808536) x1
   89. RM_CONTROL 0x2080853a [not in ABI table] n=1 size=32 params=1456 => DENIED (no handler, id 0x2080853a) x1
   90. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   91. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   92. RM_CONTROL 0x2080a63c [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a63c) x1
   93. RM_CONTROL 0x2080a0f2 [not in ABI table] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a0f2) x1
   94. RM_CONTROL 0x2080a084 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x2080a084) x1
   95. RM_CONTROL 0x2080a06e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x2080a06e) x1
   96. RM_CONTROL 0x2080a0a7 [not in ABI table] n=1 size=32 params=14988 => DENIED (no handler, id 0x2080a0a7) x1
   97. RM_CONTROL 0x2080a060 [not in ABI table] n=1 size=32 params=28 => DENIED (no handler, id 0x2080a060) x1
   98. RM_CONTROL 0x20809019 [not in ABI table] n=1 size=32 params=10800 => DENIED (no handler, id 0x20809019) x1
   99. RM_CONTROL 0x2080a0a8 [not in ABI table] n=4 size=32 params=19724 => DENIED (no handler, id 0x2080a0a8) x4
  100. RM_CONTROL 0x2080a0a4 [not in ABI table] n=1 size=32 params=67396 => DENIED (no handler, id 0x2080a0a4) x1
  101. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
  102. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
  103. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
  104. NV_ESC_RM_FREE (0x29) [custom RmFree] n=4 size=16 => handled x4
  105. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-csv ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=76 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 7 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED: no MIG slice assigned x2
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 55 (nvidia-uvm=3 nvidia0=4 nvidiactl=48)
ioctl size source: _IOC_SIZE=52 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=32 handled=23
worklist (42 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=1 size=8 => handled x1
    3. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    4. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    5. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    6. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    7. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    8. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    9. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   10. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   11. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   12. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   13. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   16. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   17. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   18. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   19. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   20. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   21. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   22. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   23. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   24. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   25. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   26. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=2 size=32 params=1028 => handled x2
   28. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   29. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x80028e) x1
   30. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x800294) x1
   31. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   32. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   33. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   34. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   35. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   36. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   37. RM_CONTROL 0x00de0001 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0xde0001) x1
   38. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   39. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   40. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   41. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => handled x3
   42. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: cuda_plain ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=526 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 97 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 414 (nvidia-uvm=90 nvidia0=30 nvidiactl=294)
ioctl size source: _IOC_SIZE=324 layout_table=90; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=249 NOT=1 handled=164
worklist (102 distinct requests, first-seen order):
    1. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=2 size=8 => handled x2
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    4. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    5. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => NOT JUDGED (frees an object the trace never shows created) x1; handled x2
    6. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    7. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    8. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   12. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   13. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   16. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   17. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   18. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   19. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   20. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   21. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   22. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   23. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   24. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   25. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   26. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   28. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   29. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   30. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   31. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   32. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   33. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   34. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   35. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   36. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   37. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   38. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   39. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   40. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   42. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   43. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   44. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   45. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   46. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   47. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   48. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   49. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   50. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   51. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   52. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   53. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   54. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   55. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   56. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   59. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   60. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   61. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   62. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   63. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   64. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   65. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   66. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   67. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   68. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   69. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   70. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   71. UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] n=1 size=24 => DENIED (capability 0x8 not granted) x1
   72. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   73. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   74. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   75. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   76. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   77. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=18 size=48 params=0 => DENIED (no handler, id 0x40) x18
   78. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=28 size=24 => DENIED (no handler, id 0x49) x28
   79. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=28 size=9264 => DENIED (no handler, id 0x21) x28
   80. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   81. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   82. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   83. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   84. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   85. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   86. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   87. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   88. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   89. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   90. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   91. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   92. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   93. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   94. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=1 size=24 => handled x1
   95. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   96. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   97. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   98. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   99. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
  100. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
  101. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  102. UVM 0x22 UVM_FREE [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x2
  RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent]: nested [16..20) of 24 B x7
mmap on device nodes:
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): other descriptor ready x3
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): timed out x1
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x5
==== nv_trace_audit: cuda_uvm ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=530 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 96 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 416 (nvidia-uvm=94 nvidia0=30 nvidiactl=292)
ioctl size source: _IOC_SIZE=322 layout_table=94; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=249 NOT=1 handled=166
worklist (105 distinct requests, first-seen order):
    1. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=2 size=8 => handled x2
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    4. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    5. NV_ESC_RM_FREE (0x29) [custom RmFree] n=2 size=16 => NOT JUDGED (frees an object the trace never shows created) x1; handled x1
    6. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    7. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    8. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   12. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   13. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   15. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   16. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   17. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   18. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   19. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   20. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   21. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 => DENIED (no handler, id 0xc23046d7) x1
   22. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   23. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   24. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   25. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   26. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   28. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   29. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   30. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   31. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   32. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   33. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   34. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   35. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   36. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   37. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   38. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   39. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   40. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   42. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   43. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   44. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   45. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   46. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   47. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   48. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   49. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   50. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   51. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   52. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   53. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   54. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   55. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   56. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   59. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   60. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   61. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   62. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   63. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   64. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   65. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   66. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   67. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   68. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   69. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   70. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   71. UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] n=1 size=24 => DENIED (capability 0x8 not granted) x1
   72. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   73. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   74. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   75. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   76. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   77. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=17 size=48 params=0 => DENIED (no handler, id 0x40) x17
   78. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=27 size=24 => DENIED (no handler, id 0x49) x27
   79. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=27 size=9264 => DENIED (no handler, id 0x21) x27
   80. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   81. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   82. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   83. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   84. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   85. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   86. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   87. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   88. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   89. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   90. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   91. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   92. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   93. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   94. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=2 size=24 => handled x2
   95. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   96. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   97. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   98. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   99. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
  100. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
  101. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  102. UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] n=2 size=24 => handled x2
  103. UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] n=1 size=32 => DENIED (no handler, id 0x1f) x1
  104. UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] n=2 size=40 => DENIED (no handler, id 0x2f) x2
  105. UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x2
  RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent]: nested [16..20) of 24 B x7
mmap on device nodes:
  nvidia-uvm len=16777216 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): other descriptor ready x2
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x6
  poll nvidia0 with other descriptors events=0x1 non-blocking (timeout 0): timed out x1
==== nv_trace_audit: torch_work ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=1033 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 166 native results
device nodes:
  nvidia-caps/*: native open ok=2 failed=0 adopted=0; proxy open: REJECTED: no MIG slice assigned x2
  nvidia-uvm: native open ok=4 failed=0 adopted=0; proxy open: ok x4
  nvidia0: native open ok=17 failed=0 adopted=0; proxy open: ok x17
  nvidiactl: native open ok=26 failed=0 adopted=0; proxy open: ok x26
ioctls: 905 (nvidia-uvm=364 nvidia0=37 nvidiactl=504)
ioctl size source: _IOC_SIZE=541 layout_table=364; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=714 NOT=1 handled=190
worklist (116 distinct requests, first-seen order):
    1. NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] n=3 size=8 => handled x3
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=3 size=2304 => handled x3
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=3 size=48 params=0 => DENIED (no handler, id 0x0) x3
    4. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    5. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => NOT JUDGED (frees an object the trace never shows created) x1; handled x2
    6. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    7. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    8. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=2 size=16 => handled x2
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=2 size=8 => handled x2
   11. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   12. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=3 size=32 params=384 => DENIED (no handler, id 0x214) x3
   13. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   14. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=2 size=32 params=132 => DENIED (no handler, id 0x215) x2
   15. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   16. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   17. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   18. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=4 size=32 params=128 => DENIED (no handler, id 0x201) x4
   19. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=7 size=32 params=40 => DENIED (no handler, id 0x202) x7
   20. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=12 size=4 => handled x12
   21. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=2 size=560 => DENIED (no handler, id 0xc23046d7) x2
   22. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=2 size=48 params=0 => DENIED (no handler, id 0x80) x2
   23. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   24. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   25. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   26. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=2 size=48 params=0 => DENIED (no handler, id 0x2080) x2
   27. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   28. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   29. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=3 size=32 params=268 => DENIED (no handler, id 0x2080014a) x3
   30. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=2 size=32 params=8 => handled x2
   31. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   32. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   33. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=2 size=32 params=16 => handled x2
   34. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   35. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   36. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   37. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   38. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   39. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   40. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   42. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   43. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   44. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   45. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   46. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   47. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   48. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   49. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   50. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   51. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   52. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   53. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   54. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   55. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   56. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   57. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   58. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   59. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   60. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   61. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=7 size=32 params=132 => handled x7
   62. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   63. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   64. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   65. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   66. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   67. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   68. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   69. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   70. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   71. UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] n=1 size=24 => DENIED (capability 0x8 not granted) x1
   72. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=152 size=16 => DENIED (no handler, id 0x17) x152
   73. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   74. RM_CONTROL 0x20802209 NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO [simple, 4 B] n=9 size=32 params=4 => handled x9
   75. RM_CONTROL 0x20809009 [not in ABI table] n=22 size=32 params=8 => DENIED (no handler, id 0x20809009) x22
   76. RM_CONTROL 0x20809064 [not in ABI table] n=22 size=32 params=520 => DENIED (no handler, id 0x20809064) x22
   77. RM_CONTROL 0x20809001 [not in ABI table] n=22 size=32 params=8 => DENIED (no handler, id 0x20809001) x22
   78. RM_CONTROL 0x2080a084 [not in ABI table] n=22 size=32 params=4 => DENIED (no handler, id 0x2080a084) x22
   79. RM_CONTROL 0x2080a026 [not in ABI table] n=22 size=32 params=532 => DENIED (no handler, id 0x2080a026) x22
   80. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
   81. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
   82. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
   83. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
   84. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   85. RM_ALLOC class 0xc639 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc639) x1
   86. RM_ALLOC class 0xc640 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0xc640) x1
   87. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   88. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   89. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   90. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   91. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=79 size=48 params=0 => DENIED (no handler, id 0x40) x79
   92. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=92 size=24 => DENIED (no handler, id 0x49) x92
   93. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=92 size=9264 => DENIED (no handler, id 0x21) x92
   94. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   95. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   96. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   97. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   98. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   99. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
  100. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
  101. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
  102. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
  103. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
  104. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
  105. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
  106. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
  107. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
  108. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=1 size=24 => handled x1
  109. RM_ALLOC_MEMORY class 0x0071 n=7 size=56 => DENIED (no handler, id 0x71) x7
  110. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
  111. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
  112. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
  113. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
  114. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
  115. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  116. UVM 0x22 UVM_FREE [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x3
  RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent]: nested [16..20) of 24 B x7
mmap on device nodes:
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): other descriptor ready x3
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 1..10 ms): timed out x1
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x6
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): timed out x5
==== nv_trace_audit: nvidia-smi-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=100 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 6 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 83 (nvidia-uvm=3 nvidia0=4 nvidiactl=76)
ioctl size source: _IOC_SIZE=80 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=45 handled=38
worklist (55 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    4. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    5. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    6. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    7. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    8. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   12. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   13. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   14. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   15. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   16. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   17. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   18. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   19. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   20. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   21. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   22. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=5 size=32 params=564 => handled x5
   23. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   24. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   25. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=16 => DENIED (no handler, id 0x20801802) x1
   26. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   27. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   28. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x80028e) x1
   29. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x800294) x1
   30. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   31. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   32. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x73) x1
   33. RM_CONTROL 0x20810110 [not in ABI table] n=2 size=32 params=1 native_errno=0 native_status_nonzero=2 => DENIED (no handler, id 0x20810110) x2
   34. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   35. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   36. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   37. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   38. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   39. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   40. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   41. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   42. RM_CONTROL 0x00de0001 [not in ABI table] n=3 size=32 params=8 => DENIED (no handler, id 0xde0001) x3
   43. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   44. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   45. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=1 size=32 params=1028 => handled x1
   46. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   47. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   48. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   49. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   50. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
   51. RM_ALLOC class 0x208f [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x208f) x1
   52. RM_CONTROL 0x208f1105 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x208f1105) x1
   53. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   54. NV_ESC_RM_FREE (0x29) [custom RmFree] n=4 size=16 => handled x4
   55. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-q-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=185 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 6 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 168 (nvidia-uvm=4 nvidia0=4 nvidiactl=160)
ioctl size source: _IOC_SIZE=164 guessed=1 layout_table=3; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=113 handled=55
worklist (100 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    4. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    5. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    6. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    7. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    8. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   12. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=5 size=32 params=40 => DENIED (no handler, id 0x202) x5
   13. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   14. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   15. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   16. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   17. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   18. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   19. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   20. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   21. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   22. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   23. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=9 size=32 params=564 => handled x9
   24. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x80028e) x1
   25. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x800294) x1
   26. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   27. RM_CONTROL 0x20810108 [not in ABI table] n=2 size=32 params=992 => DENIED (no handler, id 0x20810108) x2
   28. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   29. RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] n=3 size=32 params=16 => DENIED (no handler, id 0x20801802) x3
   30. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   31. RM_ALLOC class 0x0073 [not in ABI table] n=1 size=48 params=0 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x73) x1
   32. RM_CONTROL 0x20810111 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20810111) x1
   33. RM_CONTROL 0x20810110 [not in ABI table] n=1 size=32 params=1 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20810110) x1
   34. RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] n=1 size=32 params=4 => handled x1
   35. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   36. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   37. RM_CONTROL 0x00000b02 [not in ABI table] n=1 size=32 params=12 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0xb02) x1
   38. RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] n=3 size=32 params=136 => handled x3
   39. RM_CONTROL 0x20800802 [not in ABI table] n=1 size=32 params=16 => DENIED (no handler, id 0x20800802) x1
   40. RM_CONTROL 0x208001a4 [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x208001a4) x1
   41. RM_CONTROL 0x20803083 [not in ABI table] n=1 size=32 params=39 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20803083) x1
   42. RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] n=1 size=32 params=16 => handled x1
   43. RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] n=6 size=32 params=5 native_errno=0 native_status_nonzero=4 => handled x6
   44. RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] n=1 size=32 params=0 native_errno=0 native_status_nonzero=1 => handled x1
   45. RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] n=1 size=32 params=4 => handled x1
   46. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=2 size=32 params=804 => handled x2
   47. RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] n=1 size=48 params=0 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x90e7) x1
   48. RM_ALLOC class 0x208f [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x208f) x1
   49. RM_CONTROL 0x208f1105 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x208f1105) x1
   50. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   51. RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => handled x1
   52. RM_CONTROL 0x20803601 [not in ABI table] n=1 size=32 params=72 => DENIED (no handler, id 0x20803601) x1
   53. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   54. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   55. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   56. RM_CONTROL 0x00de0001 [not in ABI table] n=6 size=32 params=8 => DENIED (no handler, id 0xde0001) x6
   57. RM_CONTROL 0x20801813 [not in ABI table] n=2 size=32 params=76 native_errno=0 native_status_nonzero=2 => DENIED (no handler, id 0x20801813) x2
   58. RM_CONTROL 0x20801819 [not in ABI table] n=2 size=32 params=32 native_errno=0 native_status_nonzero=2 => DENIED (no handler, id 0x20801819) x2
   59. RM_CONTROL 0x20801829 [not in ABI table] n=1 size=32 params=12 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801829) x1
   60. RM_CONTROL 0x20801830 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801830) x1
   61. RM_CONTROL 0x2080852e [not in ABI table] n=1 size=32 params=528 => DENIED (no handler, id 0x2080852e) x1
   62. RM_CONTROL 0x2080852f [not in ABI table] n=1 size=32 params=776 => DENIED (no handler, id 0x2080852f) x1
   63. RM_CONTROL 0x2080a080 [not in ABI table] n=2 size=32 params=52 => DENIED (no handler, id 0x2080a080) x2
   64. RM_CONTROL 0x20808546 [not in ABI table] n=17 size=32 params=24 native_errno=0 native_status_nonzero=15 => DENIED (no handler, id 0x20808546) x17
   65. RM_CONTROL 0x20808542 [not in ABI table] n=1 size=32 params=504 => DENIED (no handler, id 0x20808542) x1
   66. RM_CONTROL 0x20809038 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20809038) x1
   67. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=3 size=32 params=1028 => handled x3
   68. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   69. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   70. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   71. RM_CONTROL 0x2080016d [not in ABI table] n=1 size=32 params=12 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080016d) x1
   72. RM_CONTROL 0x2080017b [not in ABI table] n=1 size=32 params=12 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080017b) x1
   73. RM_CONTROL 0x20801355 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801355) x1
   74. RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] n=1 size=32 params=40 => handled x1
   75. RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => handled x1
   76. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   77. RM_CONTROL 0x20803404 [not in ABI table] n=1 size=32 params=2 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20803404) x1
   78. RM_CONTROL 0x20801322 [not in ABI table] n=1 size=32 params=2056 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x20801322) x1
   79. RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] n=1 size=32 params=6152 native_errno=0 native_status_nonzero=1 => handled x1
   80. RM_CONTROL 0x2080852a [not in ABI table] n=3 size=32 params=1784 => DENIED (no handler, id 0x2080852a) x3
   81. RM_CONTROL 0x2080852b [not in ABI table] n=1 size=32 params=2836 => DENIED (no handler, id 0x2080852b) x1
   82. RM_CONTROL 0x2080852c [not in ABI table] n=2 size=32 params=1440 => DENIED (no handler, id 0x2080852c) x2
   83. RM_CONTROL 0x20808536 [not in ABI table] n=1 size=32 params=1812 => DENIED (no handler, id 0x20808536) x1
   84. RM_CONTROL 0x2080853a [not in ABI table] n=1 size=32 params=1456 => DENIED (no handler, id 0x2080853a) x1
   85. RM_CONTROL 0x2080a618 [not in ABI table] n=1 size=32 params=8620 => DENIED (no handler, id 0x2080a618) x1
   86. RM_CONTROL 0x2080a612 [not in ABI table] n=1 size=32 params=11680 => DENIED (no handler, id 0x2080a612) x1
   87. RM_CONTROL 0x2080a63c [not in ABI table] n=1 size=32 params=16 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a63c) x1
   88. RM_CONTROL 0x2080a0f2 [not in ABI table] n=1 size=32 params=96 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x2080a0f2) x1
   89. RM_CONTROL 0x2080a084 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x2080a084) x1
   90. RM_CONTROL 0x2080a06e [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x2080a06e) x1
   91. RM_CONTROL 0x2080a0a7 [not in ABI table] n=1 size=32 params=14988 => DENIED (no handler, id 0x2080a0a7) x1
   92. RM_CONTROL 0x2080a060 [not in ABI table] n=1 size=32 params=28 => DENIED (no handler, id 0x2080a060) x1
   93. RM_CONTROL 0x20809019 [not in ABI table] n=1 size=32 params=10800 => DENIED (no handler, id 0x20809019) x1
   94. RM_CONTROL 0x2080a0a8 [not in ABI table] n=4 size=32 params=19724 => DENIED (no handler, id 0x2080a0a8) x4
   95. RM_CONTROL 0x2080a0a4 [not in ABI table] n=1 size=32 params=67396 => DENIED (no handler, id 0x2080a0a4) x1
   96. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   97. RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] n=3 size=32 params=3812 => DENIED (no handler, id 0x2080018d) x3
   98. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   99. NV_ESC_RM_FREE (0x29) [custom RmFree] n=4 size=16 => handled x4
  100. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: nvidia-smi-csv-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=69 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 5 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=3 failed=0 adopted=0; proxy open: ok x3
  nvidiactl: native open ok=2 failed=0 adopted=0; proxy open: ok x2
ioctls: 52 (nvidia-uvm=3 nvidia0=4 nvidiactl=45)
ioctl size source: _IOC_SIZE=49 guessed=1 layout_table=2; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=30 handled=22
worklist (39 distinct requests, first-seen order):
    1. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
    2. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=1 size=2304 => handled x1
    3. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=1 size=48 params=0 => DENIED (no handler, id 0x0) x1
    4. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=2 size=32 params=384 => DENIED (no handler, id 0x214) x2
    5. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
    6. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
    7. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
    8. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
    9. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
   10. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   12. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=4 size=32 params=40 => DENIED (no handler, id 0x202) x4
   13. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   14. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=2 size=4 => handled x2
   15. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   16. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   17. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   18. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   19. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   20. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   21. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=1 size=32 params=268 => DENIED (no handler, id 0x2080014a) x1
   22. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=1 size=32 params=132 => handled x1
   23. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
   24. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=2 size=32 params=1028 => handled x2
   25. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   26. RM_CONTROL 0x0080028e [not in ABI table] n=1 size=32 params=1 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x80028e) x1
   27. RM_CONTROL 0x00800294 [not in ABI table] n=1 size=32 params=4 native_errno=0 native_status_nonzero=1 => DENIED (no handler, id 0x800294) x1
   28. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   29. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   30. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   31. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   32. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=1 size=32 params=12 => handled x1
   33. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=1 size=56 => handled x1
   34. RM_CONTROL 0x00de0001 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0xde0001) x1
   35. RM_CONTROL 0x20809009 [not in ABI table] n=1 size=32 params=8 => DENIED (no handler, id 0x20809009) x1
   36. RM_CONTROL 0x20809064 [not in ABI table] n=4 size=32 params=520 => DENIED (no handler, id 0x20809064) x4
   37. UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] n=1 size=1024 => handled x1
   38. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => handled x3
   39. RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] n=1 size=32 params=128 => DENIED (no handler, id 0x216) x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x1
mmap on device nodes:
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  none
==== nv_trace_audit: cuda_plain-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=523 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 97 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 411 (nvidia-uvm=89 nvidia0=30 nvidiactl=292)
ioctl size source: _IOC_SIZE=322 layout_table=89; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=248 NOT=1 handled=162
worklist (100 distinct requests, first-seen order):
    1. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    2. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    3. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    4. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => NOT JUDGED (frees an object the trace never shows created) x1; handled x2
    5. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    6. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    7. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    8. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
    9. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   10. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   12. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   13. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   14. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   15. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   16. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   17. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   18. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   19. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   20. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   21. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   22. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   23. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   24. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   25. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   26. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   27. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   28. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   29. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   30. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   31. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   32. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   33. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   34. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   35. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   36. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   37. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   38. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   39. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   40. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   42. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   43. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   44. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   45. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   46. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   47. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   48. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   49. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   50. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   51. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   52. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   53. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   54. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   55. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   56. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   57. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   58. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   59. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   60. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   61. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   62. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   63. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   64. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   65. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   66. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   67. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   68. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   69. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   70. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   71. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   72. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   73. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   74. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   75. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=18 size=48 params=0 => DENIED (no handler, id 0x40) x18
   76. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=28 size=24 => DENIED (no handler, id 0x49) x28
   77. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=28 size=9264 => DENIED (no handler, id 0x21) x28
   78. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   79. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   80. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   81. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   82. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   83. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   84. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   85. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   86. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   87. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   88. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   89. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   90. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   91. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   92. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=1 size=24 => handled x1
   93. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   94. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   95. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   96. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   97. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
   98. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
   99. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  100. UVM 0x22 UVM_FREE [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x2
mmap on device nodes:
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x8
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): timed out x1
==== nv_trace_audit: cuda_uvm-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=527 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 96 native results
device nodes:
  nvidia-uvm: native open ok=2 failed=0 adopted=0; proxy open: ok x2
  nvidia0: native open ok=14 failed=0 adopted=0; proxy open: ok x14
  nvidiactl: native open ok=25 failed=0 adopted=0; proxy open: ok x25
ioctls: 413 (nvidia-uvm=93 nvidia0=30 nvidiactl=290)
ioctl size source: _IOC_SIZE=320 layout_table=93; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=248 NOT=1 handled=164
worklist (103 distinct requests, first-seen order):
    1. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=2 size=2304 => handled x2
    2. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=2 size=48 params=0 => DENIED (no handler, id 0x0) x2
    3. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    4. NV_ESC_RM_FREE (0x29) [custom RmFree] n=2 size=16 => NOT JUDGED (frees an object the trace never shows created) x1; handled x1
    5. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    6. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    7. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    8. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=1 size=16 => handled x1
    9. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=1 size=8 => handled x1
   10. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=1 size=32 params=384 => DENIED (no handler, id 0x214) x1
   12. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   13. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=1 size=32 params=132 => DENIED (no handler, id 0x215) x1
   14. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   15. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   16. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   17. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=2 size=32 params=128 => DENIED (no handler, id 0x201) x2
   18. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=3 size=32 params=40 => DENIED (no handler, id 0x202) x3
   19. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=10 size=4 => handled x10
   20. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=1 size=560 native_errno=1 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x1
   21. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=1 size=48 params=0 => DENIED (no handler, id 0x80) x1
   22. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   23. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   24. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   25. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=1 size=48 params=0 => DENIED (no handler, id 0x2080) x1
   26. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   27. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   28. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=2 size=32 params=268 => DENIED (no handler, id 0x2080014a) x2
   29. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=1 size=32 params=8 => handled x1
   30. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   31. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   32. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   33. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   34. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   35. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   36. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   37. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   38. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   39. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   40. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   42. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   43. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   44. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   45. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   46. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   47. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   48. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   49. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   50. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   51. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   52. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   53. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   54. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   55. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   56. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   57. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   58. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   59. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   60. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=2 size=32 params=132 => handled x2
   61. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   62. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   63. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   64. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   65. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   66. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   67. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   68. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   69. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   70. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=8 size=16 => DENIED (no handler, id 0x17) x8
   71. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   72. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   73. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   74. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   75. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=17 size=48 params=0 => DENIED (no handler, id 0x40) x17
   76. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=27 size=24 => DENIED (no handler, id 0x49) x27
   77. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=27 size=9264 => DENIED (no handler, id 0x21) x27
   78. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   79. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   80. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   81. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   82. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   83. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   84. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   85. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   86. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   87. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
   88. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
   89. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
   90. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
   91. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
   92. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=2 size=24 => handled x2
   93. RM_ALLOC_MEMORY class 0x0071 n=4 size=56 => DENIED (no handler, id 0x71) x4
   94. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
   95. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
   96. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
   97. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
   98. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
   99. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  100. UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] n=2 size=24 => handled x2
  101. UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] n=1 size=32 => DENIED (no handler, id 0x1f) x1
  102. UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] n=2 size=40 => DENIED (no handler, id 0x2f) x2
  103. UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x2
mmap on device nodes:
  nvidia-uvm len=16777216 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x8
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): timed out x1
==== nv_trace_audit: torch_work-runsc ====
driver 580.95.05 -> ABI profile R580 (same-branch fallback to 580.196.11 (unqualified))
recorder layout tables: 580.196.11
records=1023 unparsed_lines=0 processes=1 ioctls_on_unknown_fd=0
proxy: capabilities COMPUTE|UTILITY, 1 assigned GPU(s), object tree seeded from 164 native results
device nodes:
  nvidia-uvm: native open ok=4 failed=0 adopted=0; proxy open: ok x4
  nvidia0: native open ok=17 failed=0 adopted=0; proxy open: ok x17
  nvidiactl: native open ok=26 failed=0 adopted=0; proxy open: ok x26
ioctls: 899 (nvidia-uvm=363 nvidia0=37 nvidiactl=499)
ioctl size source: _IOC_SIZE=536 layout_table=363; through the syscall(2) wrapper: 0; return value differs from native: 0
verdicts: DENIED=711 NOT=1 handled=187
worklist (112 distinct requests, first-seen order):
    1. NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] n=3 size=2304 => handled x3
    2. RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] n=3 size=48 params=0 => DENIED (no handler, id 0x0) x3
    3. RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] n=1 size=32 params=40 => DENIED (no handler, id 0x101) x1
    4. NV_ESC_RM_FREE (0x29) [custom RmFree] n=3 size=16 => NOT JUDGED (frees an object the trace never shows created) x1; handled x2
    5. RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] n=2 size=32 params=12 => DENIED (no handler, id 0xd04) x2
    6. RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] n=1 size=48 params=0 => DENIED (no handler, id 0xcb33) x1
    7. RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] n=1 size=32 params=4 => handled x1
    8. UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] n=2 size=16 => handled x2
    9. UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] n=2 size=8 => handled x2
   10. UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] n=1 size=8 => handled x1
   11. RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] n=3 size=32 params=384 => DENIED (no handler, id 0x214) x3
   12. RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] n=1 size=32 params=2244 => DENIED (no handler, id 0xa04) x1
   13. RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] n=2 size=32 params=132 => DENIED (no handler, id 0x215) x2
   14. RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] n=1 size=32 params=6 => handled x1
   15. RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] n=1 size=32 params=3076 => DENIED (no handler, id 0x288) x1
   16. RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] n=1 size=32 params=32 => DENIED (no handler, id 0x205) x1
   17. RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] n=4 size=32 params=128 => DENIED (no handler, id 0x201) x4
   18. RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] n=7 size=32 params=40 => DENIED (no handler, id 0x202) x7
   19. NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] n=12 size=4 => handled x12
   20. NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] n=2 size=560 native_errno=2 native_status_nonzero=0 => DENIED (no handler, id 0xc23046d7) x2
   21. RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] n=2 size=48 params=0 => DENIED (no handler, id 0x80) x2
   22. RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   23. RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] n=1 size=32 params=804 => handled x1
   24. RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] n=1 size=32 params=4 => handled x1
   25. RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] n=2 size=48 params=0 => DENIED (no handler, id 0x2080) x2
   26. RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] n=5 size=32 params=1028 => handled x5
   27. RM_ALLOC class 0x2081 [not in ABI table] n=1 size=48 params=0 => DENIED (no handler, id 0x2081) x1
   28. RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] n=3 size=32 params=268 => DENIED (no handler, id 0x2080014a) x3
   29. RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] n=2 size=32 params=8 => handled x2
   30. RM_CONTROL 0x20810108 [not in ABI table] n=1 size=32 params=992 => DENIED (no handler, id 0x20810108) x1
   31. RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] n=1 size=32 params=564 => handled x1
   32. RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] n=2 size=32 params=16 => handled x2
   33. RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] n=2 size=32 params=420 => handled x2
   34. RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] n=1 size=32 params=16 => handled x1
   35. RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] n=1 size=32 params=200 => handled x1
   36. RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] n=1 size=32 params=112 => handled x1
   37. RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] n=1 size=32 params=1464 native_errno=0 native_status_nonzero=1 => handled x1
   38. RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] n=1 size=32 params=340 => handled x1
   39. RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] n=1 size=32 params=4 => handled x1
   40. RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] n=1 size=32 params=4 => handled x1
   41. RM_CONTROL 0x208001a3 [not in ABI table] n=1 size=32 params=56 => DENIED (no handler, id 0x208001a3) x1
   42. NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] n=8 size=16 => handled x8
   43. RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] n=1 size=32 params=32 => DENIED (no handler, id 0x20801201) x1
   44. RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] n=1 size=32 params=24 => handled x1
   45. RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] n=11 size=32 params=24 => handled x11
   46. RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] n=1 size=32 params=48 => handled x1
   47. RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] n=1 size=32 params=136 => handled x1
   48. RM_CONTROL 0x20801230 [not in ABI table] n=1 size=32 params=32 => DENIED (no handler, id 0x20801230) x1
   49. RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] n=1 size=32 params=9240 => handled x1
   50. RM_CONTROL 0x20803801 [not in ABI table] n=1 size=32 params=1928 => DENIED (no handler, id 0x20803801) x1
   51. RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] n=1 size=32 params=3 => handled x1
   52. RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] n=2 size=48 params=0 => DENIED (no handler, id 0xc661) x2
   53. RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] n=26 size=32 params=12 => handled x26
   54. NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] n=26 size=56 => handled x26
   55. NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] n=2 size=40 => DENIED (no handler, id 0xc028465e) x2
   56. RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] n=1 size=48 params=0 => DENIED (no handler, id 0xde) x1
   57. RM_CONTROL 0x20803601 [not in ABI table] n=2 size=32 params=72 => DENIED (no handler, id 0x20803601) x2
   58. RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] n=2 size=48 params=0 => DENIED (no handler, id 0x90f1) x2
   59. RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] n=1 size=32 params=64 => handled x1
   60. RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] n=7 size=32 params=132 => handled x7
   61. RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] n=1 size=32 params=4 => handled x1
   62. RM_CONTROL 0x20808159 [not in ABI table] n=1 size=32 params=332 => DENIED (no handler, id 0x20808159) x1
   63. RM_CONTROL 0x2080220c [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x2080220c) x1
   64. RM_CONTROL 0x20802210 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20802210) x1
   65. RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] n=1 size=32 params=1352 => DENIED (no handler, id 0x13a) x1
   66. RM_CONTROL 0x20808162 [not in ABI table] n=1 size=32 params=1 => DENIED (no handler, id 0x20808162) x1
   67. RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] n=1 size=32 params=28 => handled x1
   68. RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] n=1 size=32 params=13344 => DENIED (no handler, id 0x20803002) x1
   69. UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] n=1 size=40 => handled x1
   70. UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] n=152 size=16 => DENIED (no handler, id 0x17) x152
   71. RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] n=1 size=48 params=0 => DENIED (no handler, id 0x50a0) x1
   72. RM_CONTROL 0x20802209 NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO [simple, 4 B] n=9 size=32 params=4 => handled x9
   73. RM_CONTROL 0x20809009 [not in ABI table] n=22 size=32 params=8 => DENIED (no handler, id 0x20809009) x22
   74. RM_CONTROL 0x20809064 [not in ABI table] n=22 size=32 params=520 => DENIED (no handler, id 0x20809064) x22
   75. RM_CONTROL 0x20809001 [not in ABI table] n=22 size=32 params=8 => DENIED (no handler, id 0x20809001) x22
   76. RM_CONTROL 0x2080a084 [not in ABI table] n=22 size=32 params=4 => DENIED (no handler, id 0x2080a084) x22
   77. RM_CONTROL 0x2080a026 [not in ABI table] n=22 size=32 params=532 => DENIED (no handler, id 0x2080a026) x22
   78. NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] n=1 size=72 => handled x1
   79. RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x21b) x1
   80. RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] n=1 size=32 params=12 => DENIED (no handler, id 0x279) x1
   81. RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] n=1 size=32 params=4 => DENIED (no handler, id 0x289) x1
   82. NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] n=1 size=8 => handled x1
   83. RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] n=2 size=32 params=264 => handled x2
   84. RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] n=1 size=32 params=8 => handled x1
   85. RM_CONTROL 0x20800145 [not in ABI table] n=1 size=32 params=0 => DENIED (no handler, id 0x20800145) x1
   86. UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] n=1 size=32 => handled x1
   87. RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] n=79 size=48 params=0 => DENIED (no handler, id 0x40) x79
   88. UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] n=92 size=24 => DENIED (no handler, id 0x49) x92
   89. UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] n=92 size=9264 => DENIED (no handler, id 0x21) x92
   90. RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] n=3 size=48 params=0 => DENIED (no handler, id 0xa06c) x3
   91. RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] n=1 size=48 params=0 => DENIED (no handler, id 0x9067) x1
   92. RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] n=22 size=48 params=0 => DENIED (no handler, id 0x3e) x22
   93. RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] n=16 size=48 params=0 => DENIED (no handler, id 0xc96f) x16
   94. RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] n=16 size=32 params=24 => DENIED (no handler, id 0x80170d) x16
   95. RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] n=8 size=48 params=0 => DENIED (no handler, id 0xcec0) x8
   96. RM_CONTROL 0x906f0101 [not in ABI table] n=20 size=32 params=16 => DENIED (no handler, id 0x906f0101) x20
   97. RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] n=12 size=48 params=0 => DENIED (no handler, id 0xcab5) x12
   98. RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] n=16 size=32 params=4 => handled x16
   99. RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] n=8 size=32 params=16 => handled x8
  100. UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] n=16 size=56 => DENIED (no handler, id 0x1b) x16
  101. RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] n=3 size=32 params=3 => handled x3
  102. RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] n=7 size=48 params=0 => handled x7
  103. UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] n=1 size=9248 => DENIED (no handler, id 0x44) x1
  104. UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] n=1 size=24 => handled x1
  105. RM_ALLOC_MEMORY class 0x0071 n=7 size=56 => DENIED (no handler, id 0x71) x7
  106. UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] n=1 size=40 => DENIED (no handler, id 0x41) x1
  107. RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] n=1 size=48 params=0 => DENIED (no handler, id 0x83de) x1
  108. RM_CONTROL 0x83de0309 [not in ABI table] n=1 size=32 params=4 => DENIED (no handler, id 0x83de0309) x1
  109. RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] n=1 size=32 params=32 => handled x1
  110. RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] n=1 size=32 params=8 => handled x1
  111. RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] n=1 size=32 params=1 => handled x1
  112. UVM 0x22 UVM_FREE [simple, 24 B] n=1 size=24 => handled x1
copy-out differences (proxy output vs driver output, handled calls):
  NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes]: block [16..17)[18..19)[20..21) of 2304 B x3
mmap on device nodes:
  nvidia-uvm len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED offset == address; no RM_MAP_MEMORY pending on this fd; ok x1
  nvidia0 len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidia0 len=65536 prot=W flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (same length); ok x2
  nvidiactl len=2097152 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x4
  nvidiactl len=4096 prot=R flags=MAP_SHARED no address hint, offset 0; after RM_MAP_MEMORY on this fd (length differs); ok x1
  nvidiactl len=4096 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x16
  nvidiactl len=41943040 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (same length); ok x1
  nvidiactl len=6209536 prot=RW flags=MAP_SHARED|MAP_FIXED address hint, offset != address; after RM_MAP_MEMORY on this fd (length differs); ok x1
poll on device nodes:
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): other descriptor ready x9
  poll nvidia0 with other descriptors events=0x1 blocking (timeout 11..100 ms): timed out x6
==== worklist over 12 trace(s): 183 distinct calls, first-seen order ====
gVisor column: gvisor_nvproxy_580.95.05.tsv; (a) denied here, gVisor allows; (b) denied by both; (c) denied by both and in neither table
| # | call | n: nvidia-smi / nvidia-smi-q / nvidia-smi-csv / cuda_plain / cuda_uvm / torch_work / nvidia-smi-runsc / nvidia-smi-q-runsc / nvidia-smi-csv-runsc / cuda_plain-runsc / cuda_uvm-runsc / torch_work-runsc | refused natively: nvidia-smi / nvidia-smi-q / nvidia-smi-csv / cuda_plain / cuda_uvm / torch_work / nvidia-smi-runsc / nvidia-smi-q-runsc / nvidia-smi-csv-runsc / cuda_plain-runsc / cuda_uvm-runsc / torch_work-runsc | block B | params B | proxy | gVisor |
|---|---|---|---|---|---|---|---|
| 1 | NV_ESC_CHECK_VERSION_STR (0xd2) [simple, 72 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 72 |  | handled | allows NV_ESC_CHECK_VERSION_STR |
| 2 | NV_ESC_SYS_PARAMS (0xd6) [simple, 8 B] | 1 / 1 / 1 / 2 / 2 / 3 / - / - / - / - / - / - | 0 / 0 / 0 / 0 / 0 / 0 / - / - / - / - / - / - | 8 |  | handled | allows NV_ESC_SYS_PARAMS |
| 3 | NV_ESC_CARD_INFO (0xc8) [custom FrontendBytes] | 1 / 1 / 1 / 2 / 2 / 3 / 1 / 1 / 1 / 2 / 2 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 2304 |  | handled | allows NV_ESC_CARD_INFO |
| 4 | RM_ALLOC class 0x0000 NV01_ROOT [custom RmAllocRootClient] | 1 / 1 / 1 / 2 / 2 / 3 / 1 / 1 / 1 / 2 / 2 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x0) | (a) allows NV01_ROOT |
| 5 | RM_CONTROL 0x00000214 NV0000_CTRL_CMD_GPU_GET_PROBED_IDS [simple, 384 B] | 2 / 2 / 2 / 1 / 1 / 3 / 2 / 2 / 2 / 1 / 1 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 384 | DENIED (no handler, id 0x214) | (a) allows NV0000_CTRL_CMD_GPU_GET_PROBED_IDS |
| 6 | RM_CONTROL 0x0000021b NV0000_CTRL_CMD_GPU_GET_PCI_INFO [simple, 12 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 12 | DENIED (no handler, id 0x21b) | (a) allows NV0000_CTRL_CMD_GPU_GET_PCI_INFO |
| 7 | RM_CONTROL 0x00000279 NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE [simple, 12 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 12 | DENIED (no handler, id 0x279) | (a) allows NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE |
| 8 | RM_CONTROL 0x00000289 NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID [simple, 4 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 4 | DENIED (no handler, id 0x289) | (a) allows NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID |
| 9 | NV_ESC_WAIT_OPEN_COMPLETE (0xda) [simple, 8 B] | 1 / 1 / 1 / - / - / 1 / 1 / 1 / 1 / - / - / 1 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 8 |  | handled | allows NV_ESC_WAIT_OPEN_COMPLETE |
| 10 | RM_ALLOC class 0xc639 [not in ABI table] | 1 / 1 / 1 / - / - / 1 / - / - / - / - / - / - | 0 / 0 / 0 / - / - / 0 / - / - / - / - / - / - | 48 | 0 | DENIED (no handler, id 0xc639) | (c) denies (not in table): status NV_ERR_INVALID_CLASS |
| 11 | RM_ALLOC class 0xc640 [not in ABI table] | 1 / 1 / 1 / - / - / 1 / - / - / - / - / - / - | 0 / 0 / 0 / - / - / 0 / - / - / - / - / - / - | 48 | 0 | DENIED (no handler, id 0xc640) | (c) denies (not in table): status NV_ERR_INVALID_CLASS |
| 12 | UVM 0x30000001 UVM_INITIALIZE [custom UvmInitialize] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 16 |  | handled | allows UVM_INITIALIZE |
| 13 | UVM 0x4b UVM_MM_INITIALIZE [custom UvmMmInitialize] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 8 |  | handled | allows UVM_MM_INITIALIZE |
| 14 | RM_CONTROL 0x00000215 NV0000_CTRL_CMD_GPU_ATTACH_IDS [simple, 132 B] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 132 | DENIED (no handler, id 0x215) | (a) allows NV0000_CTRL_CMD_GPU_ATTACH_IDS |
| 15 | RM_CONTROL 0x00000202 NV0000_CTRL_CMD_GPU_GET_ID_INFO [custom RmControlHasEmbeddedPtr] | 4 / 5 / 4 / 3 / 3 / 7 / 4 / 5 / 4 / 3 / 3 / 7 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 40 | DENIED (no handler, id 0x202) | (a) allows NV0000_CTRL_CMD_GPU_GET_ID_INFO |
| 16 | RM_CONTROL 0x00000201 NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS [simple, 128 B] | 2 / 2 / 2 / 2 / 2 / 4 / 2 / 2 / 2 / 2 / 2 / 4 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 128 | DENIED (no handler, id 0x201) | (a) allows NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS |
| 17 | NV_ESC_REGISTER_FD (0xc9) [custom FrontendRegisterFd] | 2 / 2 / 2 / 10 / 10 / 12 / 2 / 2 / 2 / 10 / 10 / 12 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 4 |  | handled | allows NV_ESC_REGISTER_FD |
| 18 | NV_ESC_NUMA_INFO (0xd7) [custom FrontendNumaInfo] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 1 / 1 / 1 / 1 / 1 / 2 | 560 |  | DENIED (no handler, id 0xc23046d7) | (a) allows NV_ESC_NUMA_INFO |
| 19 | RM_ALLOC class 0x0080 NV01_DEVICE_0 [custom RmAllocDevice] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x80) | (a) allows NV01_DEVICE_0 |
| 20 | RM_CONTROL 0x00800289 NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE [simple, 8 B] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 8 | handled | allows NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE |
| 21 | RM_ALLOC class 0x2080 NV20_SUBDEVICE_0 [custom RmAllocSubdevice] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x2080) | (a) allows NV20_SUBDEVICE_0 |
| 22 | RM_CONTROL 0x20800406 NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO [simple, 264 B] | 2 / 2 / 2 / - / - / 2 / 2 / 2 / 2 / - / - / 2 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 264 | handled | allows NV2080_CTRL_CMD_TIMER_GET_GPU_CPU_TIME_CORRELATION_INFO |
| 23 | RM_CONTROL 0x20801701 NV2080_CTRL_CMD_MC_GET_ARCH_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_MC_GET_ARCH_INFO |
| 24 | RM_CONTROL 0x2080014a NV2080_CTRL_CMD_GPU_GET_GID_INFO [simple, 268 B] | 1 / 2 / 1 / 2 / 2 / 3 / 1 / 2 / 1 / 2 / 2 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 268 | DENIED (no handler, id 0x2080014a) | (a) allows NV2080_CTRL_CMD_GPU_GET_GID_INFO |
| 25 | RM_CONTROL 0x20800102 NV2080_CTRL_CMD_GPU_GET_INFO_V2 [simple, 564 B] | 5 / 9 / 1 / 1 / 1 / 1 / 5 / 9 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 564 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFO_V2 |
| 26 | RM_CONTROL 0x00000101 NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION [custom RmControlGetBuildVersion] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 40 | DENIED (no handler, id 0x101) | (a) allows NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION |
| 27 | RM_CONTROL 0x20800110 NV2080_CTRL_CMD_GPU_GET_NAME_STRING [simple, 132 B] | 1 / 1 / 1 / 2 / 2 / 7 / 1 / 1 / 1 / 2 / 2 / 7 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 132 | handled | allows NV2080_CTRL_CMD_GPU_GET_NAME_STRING |
| 28 | RM_CONTROL 0x20801802 NV2080_CTRL_CMD_BUS_GET_INFO [custom RmControlHasInfoList] | 1 / 3 / - / - / - / - / 1 / 3 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x20801802) | (a) allows NV2080_CTRL_CMD_BUS_GET_INFO |
| 29 | RM_CONTROL 0x20801801 NV2080_CTRL_CMD_BUS_GET_PCI_INFO [simple, 16 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCI_INFO |
| 30 | RM_CONTROL 0x00800288 NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE [simple, 4 B] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 4 | handled | allows NV0080_CTRL_CMD_GPU_QUERY_SW_STATE_PERSISTENCE |
| 31 | RM_CONTROL 0x0080028e [not in ABI table] | 1 / 1 / 1 / - / - / - / 1 / 1 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 1 / 1 / 1 / - / - / - | 32 | 1 | DENIED (no handler, id 0x80028e) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 32 | RM_CONTROL 0x00800294 [not in ABI table] | 1 / 1 / 1 / - / - / - / 1 / 1 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 1 / 1 / 1 / - / - / - | 32 | 4 | DENIED (no handler, id 0x800294) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 33 | RM_ALLOC class 0x2081 [not in ABI table] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x2081) | (a) allows NV2081_BINAPI |
| 34 | RM_CONTROL 0x20810108 [not in ABI table] | 1 / 2 / 1 / 1 / 1 / 1 / 1 / 2 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 992 | DENIED (no handler, id 0x20810108) | (a) allows NV2081_BINAPI control (any cmd of class 0x2081) |
| 35 | RM_ALLOC class 0x0073 [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 1 / 1 / - / - / - / - | 48 | 0 | DENIED (no handler, id 0x73) | (b) denies NV04_DISPLAY_COMMON (graphics only): status NV_ERR_INVALID_CLASS |
| 36 | RM_CONTROL 0x00730102 [not in ABI table] | 2 / 1 / - / - / - / - / - / - / - / - / - / - | 0 / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 12 | DENIED (no handler, id 0x730102) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 37 | RM_CONTROL 0x0073010c [not in ABI table] | 8 / 4 / - / - / - / - / - / - / - / - / - / - | 0 / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x73010c) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 38 | RM_CONTROL 0x2080014b NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION [simple, 5 B] | 6 / 6 / - / - / - / - / 6 / 6 / - / - / - / - | 4 / 4 / - / - / - / - / 4 / 4 / - / - / - / - | 32 | 5 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFOROM_OBJECT_VERSION |
| 39 | RM_CONTROL 0x20800157 NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT [simple, 0 B] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 32 | 0 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_INFOROM_ECC_SUPPORT |
| 40 | RM_CONTROL 0x20801357 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT [simple, 4 B] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 4 | handled | allows NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_INFOROM_SUPPORT_V575 |
| 41 | RM_CONTROL 0x2080852e [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 528 | DENIED (no handler, id 0x2080852e) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 42 | RM_CONTROL 0x2080852f [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 776 | DENIED (no handler, id 0x2080852f) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 43 | RM_ALLOC class 0x00de RM_USER_SHARED_DATA [simple, 8 B] | 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 / 1 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xde) | (a) allows RM_USER_SHARED_DATA |
| 44 | RM_CONTROL 0x00000d01 NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE [simple, 12 B] | 1 / 1 / 1 / 26 / 26 / 26 / 1 / 1 / 1 / 26 / 26 / 26 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 12 | handled | allows NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE |
| 45 | NV_ESC_RM_MAP_MEMORY (0x4e) [custom RmMapMemory] | 1 / 1 / 1 / 26 / 26 / 26 / 1 / 1 / 1 / 26 / 26 / 26 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 56 |  | handled | allows NV_ESC_RM_MAP_MEMORY |
| 46 | RM_CONTROL 0x00de0001 [not in ABI table] | 3 / 6 / 1 / - / - / - / 3 / 6 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 0 / 0 / 0 / - / - / - | 32 | 8 | DENIED (no handler, id 0xde0001) | (a) allows NV00DE_CTRL_CMD_REQUEST_DATA_POLL |
| 47 | RM_CONTROL 0x2080a618 [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 8620 | DENIED (no handler, id 0x2080a618) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 48 | RM_CONTROL 0x2080a612 [not in ABI table] | 1 / 1 / - / - / - / - / 1 / 1 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 11680 | DENIED (no handler, id 0x2080a612) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 49 | RM_CONTROL 0x20801303 NV2080_CTRL_CMD_FB_GET_INFO_V2 [simple, 1028 B] | 1 / 3 / 2 / 5 / 5 / 5 / 1 / 3 / 2 / 5 / 5 / 5 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 32 | 1028 | handled | allows NV2080_CTRL_CMD_FB_GET_INFO_V2 |
| 50 | RM_CONTROL 0x20809009 [not in ABI table] | 1 / 1 / 1 / - / - / 22 / 1 / 1 / 1 / - / - / 22 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 8 | DENIED (no handler, id 0x20809009) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 51 | RM_CONTROL 0x20809064 [not in ABI table] | 4 / 4 / 4 / - / - / 22 / 4 / 4 / 4 / - / - / 22 | 0 / 0 / 0 / - / - / 0 / 0 / 0 / 0 / - / - / 0 | 32 | 520 | DENIED (no handler, id 0x20809064) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 52 | RM_CONTROL 0x20800131 NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES [simple, 4 B] | 1 / 1 / - / 1 / 1 / 1 / 1 / 1 / - / 1 / 1 / 1 | 0 / 0 / - / 0 / 0 / 0 / 0 / 0 / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_COMPUTE_MODE_RULES |
| 53 | RM_CONTROL 0x00800292 NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 [simple, 804 B] | 2 / 2 / - / 1 / 1 / 1 / 2 / 2 / - / 1 / 1 / 1 | 0 / 0 / - / 0 / 0 / 0 / 0 / 0 / - / 0 / 0 / 0 | 32 | 804 | handled | allows NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2 |
| 54 | RM_CONTROL 0x2080018d NV2080_CTRL_CMD_GPU_GET_PIDS [simple, 3812 B] | 3 / 3 / - / - / - / - / 3 / 3 / - / - / - / - | 0 / 0 / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 3812 | DENIED (no handler, id 0x2080018d) | (a) allows NV2080_CTRL_CMD_GPU_GET_PIDS |
| 55 | RM_ALLOC class 0x208f [not in ABI table] | 1 / - / - / - / - / - / 1 / 1 / - / - / - / - | 0 / - / - / - / - / - / 0 / 0 / - / - / - / - | 48 | 0 | DENIED (no handler, id 0x208f) | (a) allows NV20_SUBDEVICE_DIAG |
| 56 | RM_CONTROL 0x208f1105 [not in ABI table] | 1 / - / - / - / - / - / 1 / 1 / - / - / - / - | 0 / - / - / - / - / - / 0 / 0 / - / - / - / - | 32 | 8 | DENIED (no handler, id 0x208f1105) | (a) allows NV208F_CTRL_CMD_GPU_VERIFY_INFOROM |
| 57 | UVM 0x30000002 UVM_DEINITIALIZE [custom UvmNoParams] | 1 / 1 / 1 / - / - / - / 1 / 1 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 0 / 0 / 0 / - / - / - | 1024 |  | handled | allows UVM_DEINITIALIZE |
| 58 | NV_ESC_RM_FREE (0x29) [custom RmFree] | 5 / 4 / 3 / 3 / 2 / 3 / 4 / 4 / 3 / 3 / 2 / 3 | 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 / 0 | 16 |  | handled; NOT JUDGED (frees an object the trace never shows created) | (not judged) allows NV_ESC_RM_FREE |
| 59 | RM_CONTROL 0x00000216 NV0000_CTRL_CMD_GPU_DETACH_IDS [simple, 128 B] | 1 / 1 / 1 / - / - / - / 1 / 1 / 1 / - / - / - | 0 / 0 / 0 / - / - / - / 0 / 0 / 0 / - / - / - | 32 | 128 | DENIED (no handler, id 0x216) | (a) allows NV0000_CTRL_CMD_GPU_DETACH_IDS |
| 60 | RM_CONTROL 0x00730107 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 12 | DENIED (no handler, id 0x730107) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 61 | RM_CONTROL 0x00730108 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x730108) | (c) denies (not in table): status NV_ERR_NOT_SUPPORTED |
| 62 | RM_CONTROL 0x00000205 NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 [simple, 32 B] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 32 | 32 | DENIED (no handler, id 0x205) | (a) allows NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 |
| 63 | UVM 0x27 UVM_PAGEABLE_MEM_ACCESS [simple, 8 B] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 8 |  | handled | allows UVM_PAGEABLE_MEM_ACCESS |
| 64 | RM_CONTROL 0x00000b02 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 12 | DENIED (no handler, id 0xb02) | (b) denies NV0000_CTRL_CMD_GPUACCT_GET_ACCOUNTING_STATE (graphics only): status NV_ERR_NOT_SUPPORTED |
| 65 | RM_CONTROL 0x2080013f NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO [simple, 136 B] | - / 3 / - / - / - / - / - / 3 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 136 | handled | allows NV2080_CTRL_CMD_GPU_GET_OEM_BOARD_INFO |
| 66 | RM_CONTROL 0x20800802 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x20800802) | (a) allows NV2080_CTRL_CMD_BIOS_GET_INFO |
| 67 | RM_CONTROL 0x208001a4 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x208001a4) | (b) denies NV2080_CTRL_CMD_GPU_GET_CHIP_DETAILS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 68 | RM_CONTROL 0x20803083 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 39 | DENIED (no handler, id 0x20803083) | (b) denies NV2080_CTRL_CMD_NVLINK_GET_PLATFORM_INFO (fabric-imex|graphics only): status NV_ERR_NOT_SUPPORTED |
| 69 | RM_CONTROL 0x20800156 NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION [simple, 16 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 16 | handled | allows NV2080_CTRL_CMD_GPU_GET_INFOROM_IMAGE_VERSION |
| 70 | RM_ALLOC class 0x90e7 GF100_SUBDEVICE_INFOROM [simple, 0 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 48 | 0 | DENIED (no handler, id 0x90e7) | (b) denies GF100_SUBDEVICE_INFOROM (graphics only): status NV_ERR_INVALID_CLASS |
| 71 | RM_CONTROL 0x90e70113 [not in ABI table] | - / 1 / - / - / - / - / - / - / - / - / - / - | - / 1 / - / - / - / - / - / - / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x90e70113) | (b) denies NV90E7_CTRL_CMD_BBX_GET_LAST_FLUSH_TIME (graphics only): status NV_ERR_NOT_SUPPORTED |
| 72 | RM_CONTROL 0x2080182b NV2080_CTRL_CMD_BUS_GET_C2C_INFO [simple, 28 B] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 32 | 28 | handled | allows NV2080_CTRL_CMD_BUS_GET_C2C_INFO |
| 73 | RM_CONTROL 0x208001b2 NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION [simple, 4 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | handled | HANDLED HERE ONLY: denies NV2080_CTRL_CMD_GPU_GET_RECOVERY_ACTION (graphics only): status NV_ERR_NOT_SUPPORTED |
| 74 | RM_CONTROL 0x20803601 [not in ABI table] | - / 1 / - / 2 / 2 / 2 / - / 1 / - / 2 / 2 / 2 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 32 | 72 | DENIED (no handler, id 0x20803601) | (a) allows NV2080_CTRL_CMD_GSP_GET_FEATURES |
| 75 | RM_CONTROL 0x20801813 [not in ABI table] | - / 2 / - / - / - / - / - / 2 / - / - / - / - | - / 0 / - / - / - / - / - / 2 / - / - / - / - | 32 | 76 | DENIED (no handler, id 0x20801813) | (b) denies NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 76 | RM_CONTROL 0x20801819 [not in ABI table] | - / 4 / - / - / - / - / - / 2 / - / - / - / - | - / 0 / - / - / - / - / - / 2 / - / - / - / - | 32 | 32 | DENIED (no handler, id 0x20801819) | (b) denies NV2080_CTRL_CMD_BUS_GET_PEX_UTIL_COUNTERS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 77 | RM_CONTROL 0x20801829 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 12 | DENIED (no handler, id 0x20801829) | (b) denies NV2080_CTRL_CMD_BUS_GET_PCIE_REQ_ATOMICS_CAPS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 78 | RM_CONTROL 0x20801830 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | DENIED (no handler, id 0x20801830) | (b) denies NV2080_CTRL_CMD_BUS_GET_PCIE_CPL_ATOMICS_CAPS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 79 | RM_CONTROL 0x2080a080 [not in ABI table] | - / 2 / - / - / - / - / - / 2 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 52 | DENIED (no handler, id 0x2080a080) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 80 | RM_CONTROL 0x20808546 [not in ABI table] | - / 17 / - / - / - / - / - / 17 / - / - / - / - | - / 15 / - / - / - / - / - / 15 / - / - / - / - | 32 | 24 | DENIED (no handler, id 0x20808546) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 81 | RM_CONTROL 0x20808542 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 504 | DENIED (no handler, id 0x20808542) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 82 | RM_CONTROL 0x20809038 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | DENIED (no handler, id 0x20809038) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 83 | RM_CONTROL 0x2080016d [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 12 | DENIED (no handler, id 0x2080016d) | (b) denies NV2080_CTRL_CMD_GPU_GET_NVENC_SW_SESSION_STATS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 84 | RM_CONTROL 0x2080017b [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 12 | DENIED (no handler, id 0x2080017b) | (b) denies NV2080_CTRL_CMD_GPU_GET_NVFBC_SW_SESSION_STATS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 85 | RM_CONTROL 0x20801355 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | DENIED (no handler, id 0x20801355) | (b) denies NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_PENDING_CONFIGURATION (graphics only): status NV_ERR_NOT_SUPPORTED |
| 86 | RM_CONTROL 0x20801358 NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS [simple, 4 B] | - / 1 / - / - / - / - / - / - / - / - / - / - | - / 0 / - / - / - / - / - / - / - / - / - / - | 32 | 4 | handled | allows NV2080_CTRL_CMD_FB_QUERY_DRAM_ENCRYPTION_STATUS_V575 |
| 87 | RM_CONTROL 0x20803401 NV2080_CTRL_CMD_ECC_GET_VOLATILE_COUNTS [simple, 40 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 40 | handled | allows NV2080_CTRL_CMD_ECC_GET_ECI_COUNTERS |
| 88 | RM_CONTROL 0x20803400 NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS [simple, 96 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 96 | handled | allows NV2080_CTRL_CMD_ECC_GET_CLIENT_EXPOSED_COUNTERS |
| 89 | RM_CONTROL 0x2080012f NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS [simple, 1464 B] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | 32 | 1464 | handled | allows NV2080_CTRL_CMD_GPU_QUERY_ECC_STATUS |
| 90 | RM_CONTROL 0x20803404 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 1 / - / - / - / - | 32 | 2 | DENIED (no handler, id 0x20803404) | (b) denies NV2080_CTRL_CMD_ECC_GET_REPAIR_STATUS (graphics only): status NV_ERR_NOT_SUPPORTED |
| 91 | RM_CONTROL 0x20801322 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 2056 | DENIED (no handler, id 0x20801322) | (b) denies NV2080_CTRL_CMD_FB_GET_OFFLINED_PAGES (graphics only): status NV_ERR_NOT_SUPPORTED |
| 92 | RM_CONTROL 0x20801344 NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS [simple, 6152 B] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 6152 | handled | allows NV2080_CTRL_CMD_FB_GET_REMAPPED_ROWS |
| 93 | RM_CONTROL 0x2080852a [not in ABI table] | - / 3 / - / - / - / - / - / 3 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1784 | DENIED (no handler, id 0x2080852a) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 94 | RM_CONTROL 0x2080852b [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 2836 | DENIED (no handler, id 0x2080852b) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 95 | RM_CONTROL 0x2080852c [not in ABI table] | - / 2 / - / - / - / - / - / 2 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1440 | DENIED (no handler, id 0x2080852c) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 96 | RM_CONTROL 0x20808536 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1812 | DENIED (no handler, id 0x20808536) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 97 | RM_CONTROL 0x2080853a [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1456 | DENIED (no handler, id 0x2080853a) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 98 | RM_CONTROL 0x2080a63c [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 16 | DENIED (no handler, id 0x2080a63c) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 99 | RM_CONTROL 0x2080a0f2 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 1 / - / - / - / - / - / 1 / - / - / - / - | 32 | 96 | DENIED (no handler, id 0x2080a0f2) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 100 | RM_CONTROL 0x2080a084 [not in ABI table] | - / 1 / - / - / - / 22 / - / 1 / - / - / - / 22 | - / 0 / - / - / - / 0 / - / 0 / - / - / - / 0 | 32 | 4 | DENIED (no handler, id 0x2080a084) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 101 | RM_CONTROL 0x2080a06e [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 1 | DENIED (no handler, id 0x2080a06e) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 102 | RM_CONTROL 0x2080a0a7 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 14988 | DENIED (no handler, id 0x2080a0a7) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 103 | RM_CONTROL 0x2080a060 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 28 | DENIED (no handler, id 0x2080a060) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 104 | RM_CONTROL 0x20809019 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 10800 | DENIED (no handler, id 0x20809019) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 105 | RM_CONTROL 0x2080a0a8 [not in ABI table] | - / 4 / - / - / - / - / - / 4 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 19724 | DENIED (no handler, id 0x2080a0a8) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 106 | RM_CONTROL 0x2080a0a4 [not in ABI table] | - / 1 / - / - / - / - / - / 1 / - / - / - / - | - / 0 / - / - / - / - / - / 0 / - / - / - / - | 32 | 67396 | DENIED (no handler, id 0x2080a0a4) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 107 | RM_CONTROL 0x208001a3 [not in ABI table] | - / 1 / - / 1 / 1 / 1 / - / 1 / - / 1 / 1 / 1 | - / 0 / - / 0 / 0 / 0 / - / 0 / - / 0 / 0 / 0 | 32 | 56 | DENIED (no handler, id 0x208001a3) | (a) allows NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO |
| 108 | RM_CONTROL 0x00000d04 NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY [simple, 12 B] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 12 | DENIED (no handler, id 0xd04) | (a) allows NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY |
| 109 | RM_ALLOC class 0xcb33 NV_CONFIDENTIAL_COMPUTE [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xcb33) | (a) allows NV_CONFIDENTIAL_COMPUTE |
| 110 | RM_CONTROL 0x000001f0 NV0000_CTRL_CMD_SYSTEM_GET_FEATURES [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV0000_CTRL_CMD_SYSTEM_GET_FEATURES |
| 111 | RM_CONTROL 0x00000a04 NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO [simple, 2244 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 2244 | DENIED (no handler, id 0xa04) | (a) allows NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO |
| 112 | RM_CONTROL 0xcb330101 NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES [simple, 6 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 6 | handled | allows NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_CAPABILITIES |
| 113 | RM_CONTROL 0x00000288 NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS [simple, 3076 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 3076 | DENIED (no handler, id 0x288) | (a) allows NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS |
| 114 | RM_CONTROL 0x00801402 NV0080_CTRL_CMD_HOST_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 3 | handled | allows NV0080_CTRL_CMD_HOST_GET_CAPS_V2 |
| 115 | RM_CONTROL 0x00800280 NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES |
| 116 | RM_CONTROL 0x20801823 NV2080_CTRL_CMD_BUS_GET_INFO_V2 [simple, 420 B] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 420 | handled | allows NV2080_CTRL_CMD_BUS_GET_INFO_V2 |
| 117 | RM_CONTROL 0x20801803 NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO [simple, 200 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 200 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO |
| 118 | RM_CONTROL 0x2080182a NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS [simple, 112 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 112 | handled | allows NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS |
| 119 | RM_CONTROL 0x20800170 NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 [simple, 340 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 340 | handled | allows NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 |
| 120 | RM_CONTROL 0x20800119 NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_GPU_GET_SIMULATION_INFO |
| 121 | RM_CONTROL 0x0000027b NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE [simple, 4 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE |
| 122 | NV_ESC_ALLOC_OS_EVENT (0xce) [custom FrontendHasFd] | - / - / - / 8 / 8 / 8 / - / - / - / 8 / 8 / 8 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 16 |  | handled | allows NV_ESC_ALLOC_OS_EVENT |
| 123 | RM_CONTROL 0x20801201 NV2080_CTRL_CMD_GR_GET_INFO [custom RmControlHasInfoList] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 32 | DENIED (no handler, id 0x20801201) | (a) allows NV2080_CTRL_CMD_GR_GET_INFO |
| 124 | RM_CONTROL 0x2080122a NV2080_CTRL_CMD_GR_GET_GPC_MASK [simple, 24 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 24 | handled | allows NV2080_CTRL_CMD_GR_GET_GPC_MASK |
| 125 | RM_CONTROL 0x2080122b NV2080_CTRL_CMD_GR_GET_TPC_MASK [simple, 24 B] | - / - / - / 11 / 11 / 11 / - / - / - / 11 / 11 / 11 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 24 | handled | allows NV2080_CTRL_CMD_GR_GET_TPC_MASK |
| 126 | RM_CONTROL 0x20801227 NV2080_CTRL_CMD_GR_GET_CAPS_V2 [simple, 48 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 48 | handled | allows NV2080_CTRL_CMD_GR_GET_CAPS_V2 |
| 127 | RM_CONTROL 0x20802a0a NV2080_CTRL_CMD_CE_GET_ALL_CAPS [simple, 136 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 136 | handled | allows NV2080_CTRL_CMD_CE_GET_ALL_CAPS |
| 128 | RM_CONTROL 0x20801230 [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 32 | DENIED (no handler, id 0x20801230) | (a) allows NV2080_CTRL_CMD_GR_GET_SM_ISSUE_RATE_MODIFIER |
| 129 | RM_CONTROL 0x2080121b NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER [simple, 9240 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 9240 | handled | allows NV2080_CTRL_CMD_GR_GET_GLOBAL_SM_ORDER |
| 130 | RM_CONTROL 0x20803801 [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 1928 | DENIED (no handler, id 0x20803801) | (a) allows NV2080_CTRL_CMD_GRMGR_GET_GR_FS_INFO |
| 131 | RM_CONTROL 0x00801307 NV0080_CTRL_CMD_FB_GET_CAPS_V2 [simple, 3 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 3 | handled | allows NV0080_CTRL_CMD_FB_GET_CAPS_V2 |
| 132 | RM_ALLOC class 0xc661 HOPPER_USERMODE_A [simple, 2 B] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xc661) | (a) allows HOPPER_USERMODE_A |
| 133 | NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO (0x5e) [custom RmUpdateDeviceMappingInfo] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 40 |  | DENIED (no handler, id 0xc028465e) | (a) allows NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO |
| 134 | RM_ALLOC class 0x90f1 FERMI_VASPACE_A [custom RmAllocVaspace] | - / - / - / 2 / 2 / 2 / - / - / - / 2 / 2 / 2 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x90f1) | (a) allows FERMI_VASPACE_A |
| 135 | RM_CONTROL 0x20800111 NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING [simple, 64 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 64 | handled | allows NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING |
| 136 | RM_CONTROL 0x20808159 [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 332 | DENIED (no handler, id 0x20808159) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 137 | RM_CONTROL 0x2080220c [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 0 | DENIED (no handler, id 0x2080220c) | (a) allows NV2080_CTRL_CMD_RC_RELEASE_WATCHDOG_REQUESTS |
| 138 | RM_CONTROL 0x20802210 [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 0 | DENIED (no handler, id 0x20802210) | (a) allows NV2080_CTRL_CMD_RC_SOFT_DISABLE_WATCHDOG |
| 139 | RM_CONTROL 0x0000013a NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX [simple, 1352 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 1352 | DENIED (no handler, id 0x13a) | (a) allows NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX |
| 140 | RM_CONTROL 0x20808162 [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 1 | DENIED (no handler, id 0x20808162) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 141 | RM_CONTROL 0x20803002 NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS [simple, 13344 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 13344 | DENIED (no handler, id 0x20803002) | (a) allows NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS |
| 142 | UVM 0x25 UVM_REGISTER_GPU [custom UvmHasFrontendFd] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 40 |  | handled | allows UVM_REGISTER_GPU |
| 143 | UVM 0x46 UVM_PAGEABLE_MEM_ACCESS_ON_GPU [simple, 24 B] | - / - / - / 1 / 1 / 1 / - / - / - / - / - / - | - / - / - / 0 / 0 / 0 / - / - / - / - / - / - | 24 |  | DENIED (capability 0x8 not granted) | (b) denies UVM_PAGEABLE_MEM_ACCESS_ON_GPU (video only): EINVAL |
| 144 | UVM 0x17 UVM_CREATE_RANGE_GROUP [simple, 16 B] | - / - / - / 8 / 8 / 152 / - / - / - / 8 / 8 / 152 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 16 |  | DENIED (no handler, id 0x17) | (a) allows UVM_CREATE_RANGE_GROUP |
| 145 | RM_ALLOC class 0x50a0 NV50_MEMORY_VIRTUAL [custom RmAllocMemoryParams] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x50a0) | (a) allows NV50_MEMORY_VIRTUAL |
| 146 | RM_CONTROL 0x2080200a NV2080_CTRL_CMD_PERF_BOOST [simple, 8 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 8 | handled | allows NV2080_CTRL_CMD_PERF_BOOST |
| 147 | RM_CONTROL 0x20800145 [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 0 | DENIED (no handler, id 0x20800145) | (a) allows NV2080_CTRL_CMD_GPU_ACQUIRE_COMPUTE_MODE_RESERVATION |
| 148 | UVM 0x19 UVM_REGISTER_GPU_VASPACE [custom UvmHasFrontendFd] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 |  | handled | allows UVM_REGISTER_GPU_VASPACE |
| 149 | RM_ALLOC class 0x0040 NV01_MEMORY_LOCAL_USER [custom RmAllocMemoryParams] | - / - / - / 18 / 17 / 79 / - / - / - / 18 / 17 / 79 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x40) | (a) allows NV01_MEMORY_LOCAL_USER |
| 150 | UVM 0x49 UVM_CREATE_EXTERNAL_RANGE [simple, 24 B] | - / - / - / 28 / 27 / 92 / - / - / - / 28 / 27 / 92 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 24 |  | DENIED (no handler, id 0x49) | (a) allows UVM_CREATE_EXTERNAL_RANGE |
| 151 | UVM 0x21 UVM_MAP_EXTERNAL_ALLOCATION [custom UvmHasFrontendFd] | - / - / - / 28 / 27 / 92 / - / - / - / 28 / 27 / 92 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 9264 |  | DENIED (no handler, id 0x21) | (a) allows UVM_MAP_EXTERNAL_ALLOCATION |
| 152 | RM_ALLOC class 0xa06c KEPLER_CHANNEL_GROUP_A [custom RmAllocChannelGroup] | - / - / - / 3 / 3 / 3 / - / - / - / 3 / 3 / 3 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xa06c) | (a) allows KEPLER_CHANNEL_GROUP_A |
| 153 | RM_ALLOC class 0x9067 FERMI_CONTEXT_SHARE_A [custom RmAllocContextShare] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x9067) | (a) allows FERMI_CONTEXT_SHARE_A |
| 154 | RM_ALLOC class 0x003e NV01_MEMORY_SYSTEM [custom RmAllocMemoryParams] | - / - / - / 22 / 22 / 22 / - / - / - / 22 / 22 / 22 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x3e) | (a) allows NV01_MEMORY_SYSTEM |
| 155 | RM_ALLOC class 0xc96f BLACKWELL_CHANNEL_GPFIFO_A [custom RmAllocChannelGpfifo] | - / - / - / 16 / 16 / 16 / - / - / - / 16 / 16 / 16 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xc96f) | (a) allows BLACKWELL_CHANNEL_GPFIFO_A |
| 156 | RM_CONTROL 0x0080170d NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST [custom RmControlHasEmbeddedPtr] | - / - / - / 16 / 16 / 16 / - / - / - / 16 / 16 / 16 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 24 | DENIED (no handler, id 0x80170d) | (a) allows NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST |
| 157 | RM_ALLOC class 0xcec0 BLACKWELL_COMPUTE_B [simple, 16 B] | - / - / - / 8 / 8 / 8 / - / - / - / 8 / 8 / 8 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xcec0) | (a) allows BLACKWELL_COMPUTE_B |
| 158 | RM_CONTROL 0x906f0101 [not in ABI table] | - / - / - / 20 / 20 / 20 / - / - / - / 20 / 20 / 20 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 16 | DENIED (no handler, id 0x906f0101) | (a) allows NV906F_CTRL_GET_CLASS_ENGINEID |
| 159 | RM_ALLOC class 0xcab5 BLACKWELL_DMA_COPY_B [simple, 8 B] | - / - / - / 12 / 12 / 12 / - / - / - / 12 / 12 / 12 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0xcab5) | (a) allows BLACKWELL_DMA_COPY_B |
| 160 | RM_CONTROL 0xc36f0108 NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN [simple, 4 B] | - / - / - / 16 / 16 / 16 / - / - / - / 16 / 16 / 16 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | handled | allows NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN |
| 161 | RM_CONTROL 0x20801218 NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE [simple, 16 B] | - / - / - / 8 / 8 / 8 / - / - / - / 8 / 8 / 8 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 16 | handled | allows NV2080_CTRL_CMD_GR_GET_CTX_BUFFER_SIZE |
| 162 | UVM 0x1b UVM_REGISTER_CHANNEL [custom UvmHasFrontendFd] | - / - / - / 16 / 16 / 16 / - / - / - / 16 / 16 / 16 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 56 |  | DENIED (no handler, id 0x1b) | (a) allows UVM_REGISTER_CHANNEL |
| 163 | RM_CONTROL 0xa06c0101 NVA06C_CTRL_CMD_GPFIFO_SCHEDULE [simple, 3 B] | - / - / - / 3 / 3 / 3 / - / - / - / 3 / 3 / 3 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 3 | handled | allows NVA06C_CTRL_CMD_GPFIFO_SCHEDULE |
| 164 | RM_ALLOC class 0x0079 NV01_EVENT_OS_EVENT [custom RmAllocEventOsEvent] | - / - / - / 7 / 7 / 7 / - / - / - / 7 / 7 / 7 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | handled | allows NV01_EVENT_OS_EVENT |
| 165 | UVM 0x44 UVM_ALLOC_SEMAPHORE_POOL [simple, 9248 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 9248 |  | DENIED (no handler, id 0x44) | (a) allows UVM_ALLOC_SEMAPHORE_POOL |
| 166 | UVM 0x48 UVM_VALIDATE_VA_RANGE [simple, 24 B] | - / - / - / 1 / 2 / 1 / - / - / - / 1 / 2 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 24 |  | handled | allows UVM_VALIDATE_VA_RANGE |
| 167 | RM_ALLOC_MEMORY class 0x0071 | - / - / - / 4 / 4 / 7 / - / - / - / 4 / 4 / 7 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 56 |  | DENIED (no handler, id 0x71) | (a) allows NV01_MEMORY_SYSTEM_OS_DESCRIPTOR |
| 168 | UVM 0x41 UVM_MAP_DYNAMIC_PARALLELISM_REGION [simple, 40 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 40 |  | DENIED (no handler, id 0x41) | (a) allows UVM_MAP_DYNAMIC_PARALLELISM_REGION |
| 169 | RM_ALLOC class 0x83de GT200_DEBUGGER [simple, 12 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 48 | 0 | DENIED (no handler, id 0x83de) | (a) allows GT200_DEBUGGER |
| 170 | RM_CONTROL 0x83de0309 [not in ABI table] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 4 | DENIED (no handler, id 0x83de0309) | (a) allows NV83DE_CTRL_CMD_DEBUG_SET_EXCEPTION_MASK |
| 171 | RM_CONTROL 0x20801210 NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE [simple, 32 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 32 | handled | allows NV2080_CTRL_CMD_GR_SET_CTXSW_PREEMPTION_MODE |
| 172 | RM_CONTROL 0xa06c0103 NVA06C_CTRL_CMD_SET_TIMESLICE [simple, 8 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 8 | handled | allows NVA06C_CTRL_CMD_SET_TIMESLICE |
| 173 | RM_CONTROL 0x00801909 NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL [simple, 1 B] | - / - / - / 1 / 1 / 1 / - / - / - / 1 / 1 / 1 | - / - / - / 0 / 0 / 0 / - / - / - / 0 / 0 / 0 | 32 | 1 | handled | allows NV0080_CTRL_CMD_PERF_CUDA_LIMIT_SET_CONTROL |
| 174 | UVM 0x22 UVM_FREE [simple, 24 B] | - / - / - / 1 / - / 1 / - / - / - / 1 / - / 1 | - / - / - / 0 / - / 0 / - / - / - / 0 / - / 0 | 24 |  | handled | allows UVM_FREE |
| 175 | UVM 0x2d UVM_DISABLE_READ_DUPLICATION [simple, 24 B] | - / - / - / - / 2 / - / - / - / - / - / 2 / - | - / - / - / - / 0 / - / - / - / - / - / 0 / - | 24 |  | handled | allows UVM_DISABLE_READ_DUPLICATION |
| 176 | UVM 0x1f UVM_SET_RANGE_GROUP [simple, 32 B] | - / - / - / - / 1 / - / - / - / - / - / 1 / - | - / - / - / - / 0 / - / - / - / - / - / 0 / - | 32 |  | DENIED (no handler, id 0x1f) | (a) allows UVM_SET_RANGE_GROUP |
| 177 | UVM 0x2f UVM_UNSET_ACCESSED_BY [simple, 40 B] | - / - / - / - / 2 / - / - / - / - / - / 2 / - | - / - / - / - / 0 / - / - / - / - / - / 0 / - | 40 |  | DENIED (no handler, id 0x2f) | (a) allows UVM_UNSET_ACCESSED_BY |
| 178 | UVM 0x2b UVM_UNSET_PREFERRED_LOCATION [simple, 24 B] | - / - / - / - / 1 / - / - / - / - / - / 1 / - | - / - / - / - / 0 / - / - / - / - / - / 0 / - | 24 |  | handled | allows UVM_UNSET_PREFERRED_LOCATION |
| 179 | RM_CONTROL 0x20802209 NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO [simple, 4 B] | - / - / - / - / - / 9 / - / - / - / - / - / 9 | - / - / - / - / - / 0 / - / - / - / - / - / 0 | 32 | 4 | handled | allows NV2080_CTRL_CMD_RC_GET_WATCHDOG_INFO |
| 180 | RM_CONTROL 0x20809001 [not in ABI table] | - / - / - / - / - / 22 / - / - / - / - / - / 22 | - / - / - / - / - / 0 / - / - / - / - / - / 0 | 32 | 8 | DENIED (no handler, id 0x20809001) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 181 | RM_CONTROL 0x2080a026 [not in ABI table] | - / - / - / - / - / 22 / - / - / - / - / - / 22 | - / - / - / - / - / 0 / - / - / - / - / - / 0 | 32 | 532 | DENIED (no handler, id 0x2080a026) | (a) allows legacy GSS control (any cmd & 0x8000) |
| 182 | RM_CONTROL 0x20810110 [not in ABI table] | - / - / - / - / - / - / 2 / 1 / - / - / - / - | - / - / - / - / - / - / 2 / 1 / - / - / - / - | 32 | 1 | DENIED (no handler, id 0x20810110) | (a) allows NV2081_BINAPI control (any cmd of class 0x2081) |
| 183 | RM_CONTROL 0x20810111 [not in ABI table] | - / - / - / - / - / - / - / 1 / - / - / - / - | - / - / - / - / - / - / - / 1 / - / - / - / - | 32 | 4 | DENIED (no handler, id 0x20810111) | (a) allows NV2081_BINAPI control (any cmd of class 0x2081) |
denied: 116 of 183 distinct calls; not judged (not captured): 1
denied where gVisor allows: 92 of 116; gVisor denies too: 16; in neither table: 8; handled here where gVisor denies: 1
--- nv_trace_audit: exit=0 wall_ms=33

######## summary ########
raw traces are not posted: they stay in $TRACE_DIR on the host that recorded them
cargo build nv_trace_audit nv_trace_selftest: exit=0
layout tables: exit=0
cc nvtrace.c: exit=0
nvcc cuda_plain.cu: exit=0
nvcc cuda_uvm.cu: exit=0
torch check: exit=0
record nvidia-smi: exit=0
record nvidia-smi-q: exit=0
record nvidia-smi-csv: exit=0
record cuda_plain: exit=0
record cuda_uvm: exit=0
record torch_work: exit=0
record nvidia-smi-runsc: exit=0
record nvidia-smi-q-runsc: exit=0
record nvidia-smi-csv-runsc: exit=0
record cuda_plain-runsc: exit=0
record cuda_uvm-runsc: exit=0
record torch_work-runsc: exit=0
statistics of one cuda_plain run: exit=0
denied: 116 of 183 distinct calls; not judged (not captured): 1
denied where gVisor allows: 92 of 116; gVisor denies too: 16; in neither table: 8; handled here where gVisor denies: 1
wall time: 47 s of TRACE_BUDGET_S=900
```

---

## Direct `libcuda.so.1` FFI vs. `cuda-checkpoint` CLI (`bench_cuda_checkpoint`)

- **Command:** `cargo run --release -p rvisor-warden-gpu --example bench_cuda_checkpoint -- --pid <cuda_pid> --cycles 5 --timeout-ms 5000 --cli-path /usr/local/bin/cuda-checkpoint` (5 alternating rounds per process, targeting a live CUDA process holding 64 MiB or 512 MiB of device memory with post-run bit-exact verification `bad=0`, GPU adapter held open).
- **Commit:** `3190b0ae` (branch `gpu-cuda-checkpoint`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Machine:** Rented x86-64 KVM virtual machine, 15 vCPUs, 47 GiB RAM, Ubuntu 22.04.5, Linux `6.8.0-59`, passed-through NVIDIA GeForce RTX 5090 (32 GiB), NVIDIA open kernel module + matching userspace `580.95.05`, CUDA 13.0, `/usr/local/bin/cuda-checkpoint` `580.178.04`.

### Summary (median [min–max], ms)

| VRAM | Driver | `lock` | `checkpoint` | `restore` | `unlock` | `total` |
|---:|---|---:|---:|---:|---:|---:|
| 64 MiB | `LibcudaCheckpointDriver` (`libcuda.so.1` FFI) | **0.32** [0.10–0.39] | **145.13** [143.20–145.48] | **91.34** [90.72–95.04] | **1.50** [1.04–1.54] | **238.32** [237.05–241.51] |
| 64 MiB | `CudaCheckpointCliDriver` (`cuda-checkpoint` CLI) | 8.71 [7.67–8.78] | 151.81 [151.29–154.81] | 100.72 [100.17–103.86] | 9.48 [9.32–9.57] | 270.77 [270.21–273.61] |
| 512 MiB | `LibcudaCheckpointDriver` (`libcuda.so.1` FFI) | **0.12** [0.10–0.35] | **211.17** [209.67–353.29]* | **113.84** [113.24–115.76] | **1.02** [0.98–1.32] | **328.22** [324.60–467.87]* |
| 512 MiB | `CudaCheckpointCliDriver` (`cuda-checkpoint` CLI) | 8.78 [7.43–8.81] | 218.40 [217.43–221.66] | 124.55 [122.30–125.59] | 9.22 [9.09–10.56] | 361.36 [358.49–363.30] |

*\* Round 1 at 512 MiB ran `libcuda` first and paid initial host anonymous-RAM first-touch page faults (`353.29 ms`); steady rounds 2–5 were `209.67–212.63 ms` (`total 324.60–328.70 ms`), completely disjoint from the CLI (`358.49–363.30 ms`).*

### Decision

`LibcudaCheckpointDriver` (process-global `dlopen("libcuda.so.1", RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE)` + direct `cuCheckpointProcess*` FFI in `rvisor-warden-gpuio`, wrapped safely in `#![forbid(unsafe_code)]` `rvisor-warden-gpu`) is selected as the default production `CudaCheckpointDriver`: every phase has disjoint spreads in steady rounds 2–5 (all 5 rounds at 64 MiB, and rounds 2–5 at 512 MiB after round 1's first-touch host RAM faults), cutting median total cycle latency by `32–33 ms` (~12%; `lock` `27x–73x` faster, `unlock` `6x–9x` faster, `restore` `9–11 ms` faster) because `cuda-checkpoint` CLI spawns four subprocesses and re-initializes `libcuda.so.1` on every step. `CudaCheckpointCliDriver` stays in the crate as a zero-`unsafe` fallback and benchmark comparator.

*(Note: `bench_cuda_checkpoint` is committed and reproducible against any CUDA PID. The `--- VRAM ... ---` headers and trailing `VERIFY mb=... bad=0` lines in the raw output below were emitted by the ad-hoc CUDA target harness process used during the hardware run, which is not committed to the repository.)*

### Raw Output

```text
--- VRAM 64 MiB ---
bench_cuda_checkpoint: pid=385864 cycles=5 timeout_ms=5000 restore_tid=Some(385868) cli=/usr/local/bin/cuda-checkpoint
round  1 libcuda  lock=  0.39 ms  ckpt=145.48 ms  restore= 91.23 ms  unlock=  1.37 ms  total=238.47 ms
round  1 cli      lock=  8.71 ms  ckpt=151.29 ms  restore=101.28 ms  unlock=  9.48 ms  total=270.77 ms
round  2 cli      lock=  8.12 ms  ckpt=154.81 ms  restore=100.17 ms  unlock=  9.57 ms  total=272.68 ms
round  2 libcuda  lock=  0.32 ms  ckpt=143.20 ms  restore= 92.34 ms  unlock=  1.54 ms  total=237.40 ms
round  3 libcuda  lock=  0.32 ms  ckpt=144.51 ms  restore= 90.72 ms  unlock=  1.50 ms  total=237.05 ms
round  3 cli      lock=  8.73 ms  ckpt=151.43 ms  restore=100.60 ms  unlock=  9.46 ms  total=270.21 ms
round  4 cli      lock=  7.67 ms  ckpt=152.60 ms  restore=103.86 ms  unlock=  9.48 ms  total=273.61 ms
round  4 libcuda  lock=  0.10 ms  ckpt=145.33 ms  restore= 95.04 ms  unlock=  1.04 ms  total=241.51 ms
round  5 libcuda  lock=  0.34 ms  ckpt=145.13 ms  restore= 91.34 ms  unlock=  1.52 ms  total=238.32 ms
round  5 cli      lock=  8.78 ms  ckpt=151.81 ms  restore=100.72 ms  unlock=  9.32 ms  total=270.62 ms

Summary (median [min–max]):
libcuda FFI      lock=  0.32 [0.10–0.39] ms  ckpt=145.13 [143.20–145.48] ms  restore= 91.34 [90.72–95.04] ms  unlock=  1.50 [1.04–1.54] ms  total=238.32 [237.05–241.51] ms
cuda-checkpoint  lock=  8.71 [7.67–8.78] ms  ckpt=151.81 [151.29–154.81] ms  restore=100.72 [100.17–103.86] ms  unlock=  9.48 [9.32–9.57] ms  total=270.77 [270.21–273.61] ms
VERIFY mb=64 bad=0
--- VRAM 512 MiB ---
bench_cuda_checkpoint: pid=386425 cycles=5 timeout_ms=5000 restore_tid=Some(386429) cli=/usr/local/bin/cuda-checkpoint
round  1 libcuda  lock=  0.25 ms  ckpt=353.29 ms  restore=113.32 ms  unlock=  1.02 ms  total=467.87 ms
round  1 cli      lock=  8.81 ms  ckpt=217.43 ms  restore=123.14 ms  unlock=  9.11 ms  total=358.49 ms
round  2 cli      lock=  7.64 ms  ckpt=218.38 ms  restore=124.55 ms  unlock=  9.22 ms  total=359.79 ms
round  2 libcuda  lock=  0.11 ms  ckpt=209.67 ms  restore=113.84 ms  unlock=  0.98 ms  total=324.60 ms
round  3 libcuda  lock=  0.35 ms  ckpt=210.28 ms  restore=113.24 ms  unlock=  1.32 ms  total=325.19 ms
round  3 cli      lock=  8.81 ms  ckpt=218.40 ms  restore=124.76 ms  unlock=  9.39 ms  total=361.36 ms
round  4 cli      lock=  7.43 ms  ckpt=219.78 ms  restore=125.59 ms  unlock=  9.09 ms  total=361.88 ms
round  4 libcuda  lock=  0.12 ms  ckpt=211.17 ms  restore=115.76 ms  unlock=  1.18 ms  total=328.22 ms
round  5 libcuda  lock=  0.10 ms  ckpt=212.63 ms  restore=114.97 ms  unlock=  1.01 ms  total=328.70 ms
round  5 cli      lock=  8.78 ms  ckpt=221.66 ms  restore=122.30 ms  unlock= 10.56 ms  total=363.30 ms

Summary (median [min–max]):
libcuda FFI      lock=  0.12 [0.10–0.35] ms  ckpt=211.17 [209.67–353.29] ms  restore=113.84 [113.24–115.76] ms  unlock=  1.02 [0.98–1.32] ms  total=328.22 [324.60–467.87] ms
cuda-checkpoint  lock=  8.78 [7.43–8.81] ms  ckpt=218.40 [217.43–221.66] ms  restore=124.55 [122.30–125.59] ms  unlock=  9.22 [9.09–10.56] ms  total=361.36 [358.49–363.30] ms
VERIFY mb=512 bad=0
```

## Three-column scoreboard: native, `runsc --nvproxy`, interposed proxy + broker

Command, one from a clean checkout on the NVIDIA host (`NVIDIA_USERSPACE_ROOT` only because
this machine's installed userspace does not match its loaded module):
`SCOREBOARD_RUNS=5 NVIDIA_USERSPACE_ROOT=<dir> crates/rvisor-warden-gpu/tools/native_gpu_scoreboard.sh`.
Commit `ad66308` (recorded before PR #408's review fixes for pin tracking, handle/UUID checks,
FINN refusal and mmap contexts, and before PR #476's review fixes), release profile, rustc
1.100.0, `runsc release-20261123.2`. Machine: KVM virtual machine, 15 vCPUs, 47 GiB RAM, one
GeForce RTX 5090 (32 GiB) passed through, Ubuntu 22.04.5, kernel 6.8.0-59, NVIDIA open kernel
module 580.95.05 with the matching 580.95.05 userspace (R580 ABI profile as same-branch
fallback), CUDA toolkit 13.0. Exit status 0: every cell correct. 5 runs per cell, columns
interleaved within a round. The script ran as root and held `/dev/nvidia0` open for the whole
run, so every cell started with the adapter initialised (as under persistence mode); as root,
`/proc/*/fd` sees every process and `gpu_holders_before=1` on every cell shows no other
process held the GPU before any run.

What the columns are:

- `native`: the program on the host kernel with the statistics shim of
  `native_gpu_trace.sh` preloaded (`NVTRACE_STATS`; that script measures it at about 0.26 us
  per device ioctl).
- `runsc-systrap`, `runsc-kvm`: `runsc --nvproxy --network=none` on that platform, the same
  shim preloaded inside the sandbox, so its times include gVisor's trap and nvproxy cost.
- `interposed`: the program on the host kernel with `nv_interpose` preloaded: every
  `/dev/nvidia*` open, ioctl, mmap and poll goes through `NvidiaProxy` and a
  `rvisor-warden-gpuio` broker process that issues the ioctls; the process ends and waits for
  its broker at exit, so the driver's teardown is in its wall time as it is natively. It is
  the gpu swath's proxy and broker under a native process: no sandbox, no rvisor kernel, no
  trap cost, and not an isolation boundary (the process could bypass it). OS-descriptor
  memory goes through a stand-in that copies each range into a memory file once (`X standin`:
  about 3.5 ms in run 1 of `cuda_plain`, 3.1 ms by per-kind median difference on `gpu 0x27`);
  in rvisor guest memory is region-backed and that cost does not exist.

Wall time, median [min-max] ms over 5 runs:

| workload | native | runsc systrap | runsc kvm | interposed |
|---|---|---|---|---|
| `nvidia-smi --query-gpu` | 12 [12-13] | 37 [36-37] | 130 [124-131] | 14 [14-15] |
| `cuda_plain` | 180 [178-182] | 229 [229-230] | 516 [509-521] | 195 [193-195] |
| `cuda_uvm` | 180 [179-182] | 225 [223-228] | 544 [538-554] | 196 [193-197] |

Device ioctls of `cuda_plain`: native 414 calls, 100.2 ms (100177 [99016-101373] us);
`runsc-systrap` 411 calls, 109.8 ms (109803 [109434-110289] us); `runsc-kvm` 411 calls,
114.6 ms (114617 [113302-116777] us); interposed 413 calls, 114.7 ms (114675 [113802-115273]
us). Summed over the kinds both issue, the interposed column spends 14.0 ms more than native,
of which 3.1 ms is the per-kind median difference on `NV_ESC_RM_ALLOC_MEMORY` (`gpu 0x27`,
the stand-in) and the rest is spread over every kind at roughly 10-30 us per call (for
example `RM_ALLOC` class 0x3e in `cuda_plain`: p50 5.7 us native, 29.7 us interposed).
Guest-memory copies are 0.5 ms of it (`X copy`, which at `ad66308` also included the
statistics helper's `sub_of` reads). The confirmation probe measured the ring hop at 0.23 us
in a tight loop; the difference here is per call with the workload's own gaps between calls,
and what in the hop costs it is not isolated by this run.

What it decides:

- All three workloads run correctly through `NvidiaProxy` and the broker on real hardware
  (exit status, the workload's own check, `nvidia-smi` listing exactly one GPU).
- In wall time, the interposed path adds 15-16 ms over native on the CUDA programs (8-9 %,
  ranges disjoint) against `runsc --nvproxy` on systrap (45-49 ms) and kvm (336-364 ms), and
  2 ms on `nvidia-smi` against 25 ms (systrap) and 118 ms (kvm). Note that `runsc`'s wall
  time includes sandbox creation, teardown and `sudo -n`, which the interposed column does
  not pay. In device-ioctl time alone on `cuda_plain`, the interposed column is slower than
  `runsc-systrap` with disjoint ranges (114.7 [113.8-115.3] ms vs. 109.8 [109.4-110.3] ms)
  and level with `runsc-kvm` (114.6 [113.3-116.8] ms), before any rvisor trap cost (roughly
  3.1 ms of that 114.7 ms is the interposer's OS-descriptor stand-in).
- The safe-copy split trigger in `docs/roadmap/gpu.md` ("the proxy's own work, without the
  broker hop, costing more than about a tenth of device-ioctl time") is **not** met: the
  copy layer is ~0.5 ms (~0.5 %), and the split run below attributes ~1.5 ms (~1.5 %) to the
  proxy's own work; the ~11 % difference over native (per-run totals minus the 3.1 ms
  stand-in: 9.3-13.2 %) is the whole interposed path including the broker hop, not the safe
  proxy layer alone.
- Known gaps, not hidden by this run: through the interposer the UUID and PCI bus id
  `nvidia-smi` shows are the host's (`uuid=as-native, bus=as-native`; `runsc` hides the bus
  id); `NV_ESC_NUMA_INFO` is refused (as gVisor does) and the workloads survive it.
- Time in device ioctls of `nvidia-smi` is not comparable across columns when the adapter
  is cold: natively `NV_ESC_WAIT_OPEN_COMPLETE` (`gpu 0xda`) holds the 1 s initialisation,
  under `runsc` and the broker the open does. With the adapter held open (this run) the
  columns compare.

Raw output (the cargo build's unused-workspace-dependency warnings removed):

```text

######## native_gpu_scoreboard.sh ########
date_utc: 2026-11-29T21:28:39Z
commit: ad66308a8e279b1786c4411c1f776ffb191229fd
kernel: Linux 6.8.0-59-generic x86_64
PRETTY_NAME="Ubuntu 22.04.5 LTS"
CPU(s):                               15
Model name:                           AMD Ryzen 7 9700X 8-Core Processor
MemTotal:       49524080 kB
rustc 1.100.0 (0ef1bc386 2026-11-09)
runs per cell: 5

######## driver and userspace ########
loaded module: 580.95.05
installed userspace: 580.178.04
userspace used: 580.95.05 (unpacked under $NVIDIA_USERSPACE_ROOT, selected by LD_LIBRARY_PATH)
Cuda compilation tools, release 13.0, V13.0.88
Build cuda_13.0.r13.0/compiler.36424714_0
runsc version release-20261123.2
spec: 1.2.1
/dev/kvm: present

######## build ########
--- cargo build nv_interpose + broker + nv_trace_audit
$ cargo build --quiet --release --manifest-path ./Cargo.toml -p rvisor-warden-gpuio --example nv_interpose --bin rvisor-warden-gpuio -p rvisor-warden-gpu --example nv_trace_audit
--- cargo build nv_interpose + broker + nv_trace_audit: exit=0 wall_ms=35
--- layout tables
$ sh -c "$0" --driver "$1" --shim-tables > "$2" $TARGET/release/examples/nv_trace_audit 580.95.05 $WORK/nvtrace_tables.h
--- layout tables: exit=0 wall_ms=1
--- cc nvtrace.c
$ cc -O2 -fPIC -shared -pthread -DNVT_TABLES="nvtrace_tables.h" -I$WORK -o $WORK/libnvtrace.so ./crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c -ldl
--- cc nvtrace.c: exit=0 wall_ms=201
--- nvcc cuda_plain.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_plain ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_plain.cu
--- nvcc cuda_plain.cu: exit=0 wall_ms=420
--- nvcc cuda_uvm.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=363

######## cells ########
columns: native = the program on the host kernel (with the statistics shim preloaded);
  runsc-<platform> = runsc --nvproxy on that platform (shim preloaded inside the sandbox);
  interposed = the program on the host kernel with nv_interpose preloaded: every /dev/nvidia*
  call through NvidiaProxy and a broker child. Not a sandbox; no rvisor kernel, no trap cost.
adapter: held open by the script for the whole run (gpu_holders_before counts that descriptor)
C column=native workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=13 ioctls=40 ioctl_us=1324 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=native ioctls=40 ioctl_ns=1324248 samples=40 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=483886 p50_ns=201802 p99_ns=271303 max_ns=271303
    stat: K ctl 0x2b 0x80 count=1 total_ns=404226 p50_ns=404226 p99_ns=404226 max_ns=404226
    stat: K ctl 0x2b 0x2080 count=1 total_ns=214943 p50_ns=214943 p99_ns=214943 max_ns=214943
    stat: K uvm 0x30000001 0x0 count=1 total_ns=115362 p50_ns=115362 p99_ns=115362 max_ns=115362
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=24880 p50_ns=12460 p99_ns=12460 max_ns=12460
    stat: K ctl 0x2b 0x0 count=1 total_ns=17100 p50_ns=17100 p99_ns=17100 max_ns=17100
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=7151 p50_ns=3861 p99_ns=3861 max_ns=3861
    stat: K ctl 0x2a 0x202 count=4 total_ns=6940 p50_ns=1890 p99_ns=2380 max_ns=2380
C column=runsc-systrap workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=37 ioctls=37 ioctl_us=1718 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=differs
    stat: nvstat 1 pid=N mode=native ioctls=37 ioctl_ns=1718743 samples=37 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=602767 p50_ns=221982 p99_ns=366775 max_ns=366775
    stat: K ctl 0x2b 0x80 count=1 total_ns=411065 p50_ns=411065 p99_ns=411065 max_ns=411065
    stat: K ctl 0x2b 0x2080 count=1 total_ns=235884 p50_ns=235884 p99_ns=235884 max_ns=235884
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=70361 p50_ns=38811 p99_ns=38811 max_ns=38811
    stat: K uvm 0x30000001 0x0 count=1 total_ns=51981 p50_ns=51981 p99_ns=51981 max_ns=51981
    stat: K ctl 0x2b 0x0 count=1 total_ns=44890 p50_ns=44890 p99_ns=44890 max_ns=44890
    stat: K ctl 0x2a 0x214 count=2 total_ns=40011 p50_ns=20310 p99_ns=20310 max_ns=20310
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=38551 p50_ns=19381 p99_ns=19381 max_ns=19381
C column=runsc-kvm workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=128 ioctls=37 ioctl_us=2277 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=differs
    stat: nvstat 1 pid=N mode=native ioctls=37 ioctl_ns=2277365 samples=37 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=625291 p50_ns=225974 p99_ns=375095 max_ns=375095
    stat: K ctl 0x2b 0x80 count=1 total_ns=493565 p50_ns=493565 p99_ns=493565 max_ns=493565
    stat: K ctl 0x2b 0x2080 count=1 total_ns=258313 p50_ns=258313 p99_ns=258313 max_ns=258313
    stat: K ctl 0x2b 0x0 count=1 total_ns=107551 p50_ns=107551 p99_ns=107551 max_ns=107551
    stat: K ctl 0x2a 0x214 count=2 total_ns=106301 p50_ns=93211 p99_ns=93211 max_ns=93211
    stat: K ctl 0xd2 0x0 count=1 total_ns=83032 p50_ns=83032 p99_ns=83032 max_ns=83032
    stat: K ctl 0x2a 0x202 count=4 total_ns=72353 p50_ns=13399 p99_ns=33772 max_ns=33772
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=61365 p50_ns=36333 p99_ns=36333 max_ns=36333
C column=interposed workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=15 ioctls=38 ioctl_us=1691 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=38 ioctl_ns=1691480
    stat: X copy count=145 total_ns=44530
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=77402
    stat: X broker_start count=1 total_ns=1358477
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=622329 p50_ns=215293 p99_ns=387146 max_ns=387146
    stat: K ctl 0x2b 0x80 count=1 total_ns=396334 p50_ns=396334 p99_ns=396334 max_ns=396334
    stat: K ctl 0x2b 0x2080 count=1 total_ns=236213 p50_ns=236213 p99_ns=236213 max_ns=236213
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=61111 p50_ns=35290 p99_ns=35290 max_ns=35290
    stat: K gpu 0xc9 0x0 count=2 total_ns=36820 p50_ns=20620 p99_ns=20620 max_ns=20620
    stat: K ctl 0x2a 0x214 count=2 total_ns=36240 p50_ns=23470 p99_ns=23470 max_ns=23470
    stat: K ctl 0x2b 0x0 count=1 total_ns=35740 p50_ns=35740 p99_ns=35740 max_ns=35740
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=35190 p50_ns=20480 p99_ns=20480 max_ns=20480
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1206 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=37 ioctls=37 ioctl_us=1749 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=131 ioctls=37 ioctl_us=2347 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=15 ioctls=38 ioctl_us=1905 gpu_holders_before=1
C column=native workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1201 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=36 ioctls=37 ioctl_us=1668 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=124 ioctls=37 ioctl_us=2423 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1756 gpu_holders_before=1
C column=native workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1185 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=36 ioctls=37 ioctl_us=1674 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=130 ioctls=37 ioctl_us=2454 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1799 gpu_holders_before=1
C column=native workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1226 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=37 ioctls=37 ioctl_us=1733 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=131 ioctls=37 ioctl_us=2675 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1833 gpu_holders_before=1
C column=native workload=cuda_plain run=1 exit=0 correct=yes wall_ms=182 ioctls=414 ioctl_us=101373 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=414 ioctl_ns=101373456 samples=414 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=48109015 p50_ns=48109015 p99_ns=48109015 max_ns=48109015
    stat: K uvm 0x1b 0x0 count=16 total_ns=14157084 p50_ns=979382 p99_ns=1377907 max_ns=1377907
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10121397 p50_ns=586086 p99_ns=913152 max_ns=913152
    stat: K ctl 0x2b 0x3e count=22 total_ns=5704631 p50_ns=5670 p99_ns=4721468 max_ns=4721468
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=2760672 p50_ns=288223 p99_ns=720309 max_ns=720309
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2511070 p50_ns=2511070 p99_ns=2511070 max_ns=2511070
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2097937 p50_ns=663669 p99_ns=771070 max_ns=771070
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=1875625 p50_ns=155772 p99_ns=191523 max_ns=191523
C column=runsc-systrap workload=cuda_plain run=1 exit=0 correct=yes wall_ms=229 ioctls=411 ioctl_us=109803 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=411 ioctl_ns=109803186 samples=411 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47531498 p50_ns=47531498 p99_ns=47531498 max_ns=47531498
    stat: K uvm 0x1b 0x0 count=16 total_ns=15585454 p50_ns=970703 p99_ns=1745342 max_ns=1745342
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10740049 p50_ns=623508 p99_ns=957231 max_ns=957231
    stat: K ctl 0x2b 0x3e count=22 total_ns=6050763 p50_ns=14470 p99_ns=4484445 max_ns=4484445
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3612697 p50_ns=408035 p99_ns=734419 max_ns=734419
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3323680 p50_ns=276523 p99_ns=320564 max_ns=320564
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2543292 p50_ns=2543292 p99_ns=2543292 max_ns=2543292
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2254667 p50_ns=729738 p99_ns=815440 max_ns=815440
C column=runsc-kvm workload=cuda_plain run=1 exit=0 correct=yes wall_ms=509 ioctls=411 ioctl_us=114617 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=411 ioctl_ns=114617229 samples=411 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47597939 p50_ns=47597939 p99_ns=47597939 max_ns=47597939
    stat: K uvm 0x1b 0x0 count=16 total_ns=15933107 p50_ns=1131844 p99_ns=1610070 max_ns=1610070
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10592880 p50_ns=619537 p99_ns=923012 max_ns=923012
    stat: K ctl 0x2b 0x3e count=22 total_ns=6128400 p50_ns=27740 p99_ns=4505286 max_ns=4505286
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3595864 p50_ns=396824 p99_ns=800061 max_ns=800061
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3321464 p50_ns=271283 p99_ns=343994 max_ns=343994
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2685062 p50_ns=877661 p99_ns=979600 max_ns=979600
    stat: K uvm 0x21 0x0 count=28 total_ns=2638740 p50_ns=73061 p99_ns=446185 max_ns=446185
C column=interposed workload=cuda_plain run=1 exit=0 correct=yes wall_ms=195 ioctls=413 ioctl_us=115273 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=413 ioctl_ns=115273173
    stat: X copy count=1670 total_ns=479834
    stat: X mmap count=27 total_ns=1033592
    stat: X open count=41 total_ns=732082
    stat: X broker_start count=1 total_ns=1080493
    stat: X standin count=4 total_ns=3569585
    stat: K uvm 0x25 0x0 count=1 total_ns=47578938 p50_ns=47578938 p99_ns=47578938 max_ns=47578938
    stat: K uvm 0x1b 0x0 count=16 total_ns=14517309 p50_ns=958693 p99_ns=1952104 max_ns=1952104
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10767981 p50_ns=628397 p99_ns=934421 max_ns=934421
    stat: K ctl 0x2b 0x3e count=22 total_ns=6430126 p50_ns=28280 p99_ns=4823940 max_ns=4823940
    stat: K gpu 0x27 0x0 count=4 total_ns=4270435 p50_ns=1005832 p99_ns=1283097 max_ns=1283097
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3597576 p50_ns=406805 p99_ns=737260 max_ns=737260
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3288103 p50_ns=274983 p99_ns=322774 max_ns=322774
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=2806985 p50_ns=2806985 p99_ns=2806985 max_ns=2806985
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_plain run=2 exit=0 correct=yes wall_ms=181 ioctls=414 ioctl_us=100562 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=2 exit=0 correct=yes wall_ms=229 ioctls=411 ioctl_us=109434 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=2 exit=0 correct=yes wall_ms=517 ioctls=411 ioctl_us=114658 gpu_holders_before=1
C column=interposed workload=cuda_plain run=2 exit=0 correct=yes wall_ms=195 ioctls=413 ioctl_us=114675 gpu_holders_before=1
C column=native workload=cuda_plain run=3 exit=0 correct=yes wall_ms=180 ioctls=414 ioctl_us=100177 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=3 exit=0 correct=yes wall_ms=230 ioctls=411 ioctl_us=110289 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=3 exit=0 correct=yes wall_ms=521 ioctls=411 ioctl_us=113302 gpu_holders_before=1
C column=interposed workload=cuda_plain run=3 exit=0 correct=yes wall_ms=195 ioctls=413 ioctl_us=114714 gpu_holders_before=1
C column=native workload=cuda_plain run=4 exit=0 correct=yes wall_ms=178 ioctls=414 ioctl_us=99016 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=4 exit=0 correct=yes wall_ms=230 ioctls=411 ioctl_us=109867 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=4 exit=0 correct=yes wall_ms=511 ioctls=411 ioctl_us=114131 gpu_holders_before=1
C column=interposed workload=cuda_plain run=4 exit=0 correct=yes wall_ms=195 ioctls=413 ioctl_us=114035 gpu_holders_before=1
C column=native workload=cuda_plain run=5 exit=0 correct=yes wall_ms=180 ioctls=414 ioctl_us=99352 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=5 exit=0 correct=yes wall_ms=229 ioctls=411 ioctl_us=109750 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=5 exit=0 correct=yes wall_ms=516 ioctls=411 ioctl_us=116777 gpu_holders_before=1
C column=interposed workload=cuda_plain run=5 exit=0 correct=yes wall_ms=193 ioctls=413 ioctl_us=113802 gpu_holders_before=1
C column=native workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=180 ioctls=416 ioctl_us=99760 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=native ioctls=416 ioctl_ns=99760468 samples=416 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47372542 p50_ns=47372542 p99_ns=47372542 max_ns=47372542
    stat: K uvm 0x1b 0x0 count=16 total_ns=14303346 p50_ns=955852 p99_ns=1619379 max_ns=1619379
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10257828 p50_ns=595577 p99_ns=923072 max_ns=923072
    stat: K ctl 0x2b 0x3e count=22 total_ns=5344407 p50_ns=5750 p99_ns=4379184 max_ns=4379184
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=2861946 p50_ns=300553 p99_ns=773090 max_ns=773090
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2445060 p50_ns=2445060 p99_ns=2445060 max_ns=2445060
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2013975 p50_ns=671858 p99_ns=703589 max_ns=703589
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=1905601 p50_ns=163992 p99_ns=200692 max_ns=200692
C column=runsc-systrap workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=225 ioctls=413 ioctl_us=110273 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=native ioctls=413 ioctl_ns=110273689 samples=413 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=48043480 p50_ns=48043480 p99_ns=48043480 max_ns=48043480
    stat: K uvm 0x1b 0x0 count=16 total_ns=14878021 p50_ns=945362 p99_ns=1707751 max_ns=1707751
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10629220 p50_ns=624987 p99_ns=903881 max_ns=903881
    stat: K ctl 0x2b 0x3e count=22 total_ns=5363265 p50_ns=15440 p99_ns=3977488 max_ns=3977488
    stat: K ctl 0x2a 0x801909 count=1 total_ns=4020679 p50_ns=4020679 p99_ns=4020679 max_ns=4020679
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3618398 p50_ns=401004 p99_ns=836911 max_ns=836911
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3264947 p50_ns=264492 p99_ns=342684 max_ns=342684
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2530310 p50_ns=835670 p99_ns=894621 max_ns=894621
C column=runsc-kvm workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=538 ioctls=413 ioctl_us=114054 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=native ioctls=413 ioctl_ns=114054736 samples=413 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47220088 p50_ns=47220088 p99_ns=47220088 max_ns=47220088
    stat: K uvm 0x1b 0x0 count=16 total_ns=15392168 p50_ns=1132375 p99_ns=1614181 max_ns=1614181
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10598991 p50_ns=612198 p99_ns=943643 max_ns=943643
    stat: K ctl 0x2b 0x3e count=22 total_ns=5164774 p50_ns=24881 p99_ns=3918949 max_ns=3918949
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3634872 p50_ns=412286 p99_ns=776491 max_ns=776491
    stat: K ctl 0x2a 0x801909 count=1 total_ns=3472933 p50_ns=3472933 p99_ns=3472933 max_ns=3472933
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3168355 p50_ns=256405 p99_ns=337674 max_ns=337674
    stat: K uvm 0x21 0x0 count=27 total_ns=2619242 p50_ns=71201 p99_ns=448296 max_ns=448296
C column=interposed workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=196 ioctls=415 ioctl_us=115882 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=interposed ioctls=415 ioctl_ns=115882725
    stat: X copy count=1671 total_ns=509507
    stat: X mmap count=28 total_ns=1031974
    stat: X open count=41 total_ns=850752
    stat: X broker_start count=1 total_ns=965082
    stat: X standin count=4 total_ns=3282540
    stat: K uvm 0x25 0x0 count=1 total_ns=46859065 p50_ns=46859065 p99_ns=46859065 max_ns=46859065
    stat: K uvm 0x1b 0x0 count=16 total_ns=14993355 p50_ns=965052 p99_ns=1768261 max_ns=1768261
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10617039 p50_ns=621198 p99_ns=911961 max_ns=911961
    stat: K ctl 0x2b 0x3e count=22 total_ns=6504218 p50_ns=24570 p99_ns=4952791 max_ns=4952791
    stat: K gpu 0x27 0x0 count=4 total_ns=4200323 p50_ns=1014463 p99_ns=1218985 max_ns=1218985
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3613967 p50_ns=409705 p99_ns=770070 max_ns=770070
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3204728 p50_ns=264653 p99_ns=315284 max_ns=315284
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=2869596 p50_ns=2869596 p99_ns=2869596 max_ns=2869596
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=179 ioctls=416 ioctl_us=99906 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=225 ioctls=413 ioctl_us=109885 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=544 ioctls=413 ioctl_us=114602 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=193 ioctls=415 ioctl_us=113957 gpu_holders_before=1
C column=native workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=180 ioctls=416 ioctl_us=99911 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=226 ioctls=413 ioctl_us=109237 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=554 ioctls=413 ioctl_us=114168 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=197 ioctls=415 ioctl_us=114533 gpu_holders_before=1
C column=native workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=182 ioctls=416 ioctl_us=99939 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=223 ioctls=413 ioctl_us=109492 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=548 ioctls=413 ioctl_us=112996 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=195 ioctls=415 ioctl_us=116198 gpu_holders_before=1
C column=native workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=180 ioctls=416 ioctl_us=100271 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=228 ioctls=413 ioctl_us=111863 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=542 ioctls=413 ioctl_us=115175 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=196 ioctls=415 ioctl_us=115738 gpu_holders_before=1

######## scoreboard ########
wall_ms and ioctl_us: median [min-max] over the runs; ok: correct runs / runs
workload    column         ok     wall_ms                ioctls     ioctl_us
nvidia-smi  native         5/5    12 [12-13]             40         1206 [1185-1324]
nvidia-smi  runsc-systrap  5/5    37 [36-37]             37         1718 [1668-1749]
nvidia-smi  runsc-kvm      5/5    130 [124-131]          37         2423 [2277-2675]
nvidia-smi  interposed     5/5    14 [14-15]             38         1799 [1691-1905]
cuda_plain  native         5/5    180 [178-182]          414        100177 [99016-101373]
cuda_plain  runsc-systrap  5/5    229 [229-230]          411        109803 [109434-110289]
cuda_plain  runsc-kvm      5/5    516 [509-521]          411        114617 [113302-116777]
cuda_plain  interposed     5/5    195 [193-195]          413        114675 [113802-115273]
cuda_uvm    native         5/5    180 [179-182]          416        99911 [99760-100271]
cuda_uvm    runsc-systrap  5/5    225 [223-228]          413        109885 [109237-111863]
cuda_uvm    runsc-kvm      5/5    544 [538-554]          413        114168 [112996-115175]
cuda_uvm    interposed     5/5    196 [193-197]          415        115738 [113957-116198]

######## hot ioctl kinds ########
per workload the five kinds with the most native time; p50/p99 in us, median [min-max] over correct and failed runs alike
nvidia-smi:
  ctl 0x29 0x0               native         count=3 3 3 3 3 p50_us=204.7 [201.8-209.5] p99_us=271.4 [264.5-284.3]
  ctl 0x29 0x0               runsc-systrap  count=3 3 3 3 3 p50_us=222.0 [218.5-228.4] p99_us=375.6 [366.8-386.7]
  ctl 0x29 0x0               runsc-kvm      count=3 3 3 3 3 p50_us=225.7 [222.2-229.9] p99_us=379.0 [367.6-400.5]
  ctl 0x29 0x0               interposed     count=3 3 3 3 3 p50_us=219.7 [215.3-233.7] p99_us=384.8 [372.5-387.1]
  ctl 0x2b 0x80              native         count=1 1 1 1 1 p50_us=373.8 [362.5-404.2] p99_us=373.8 [362.5-404.2]
  ctl 0x2b 0x80              runsc-systrap  count=1 1 1 1 1 p50_us=411.1 [404.1-422.3] p99_us=411.1 [404.1-422.3]
  ctl 0x2b 0x80              runsc-kvm      count=1 1 1 1 1 p50_us=483.5 [469.5-503.6] p99_us=483.5 [469.5-503.6]
  ctl 0x2b 0x80              interposed     count=1 1 1 1 1 p50_us=395.9 [389.7-409.9] p99_us=395.9 [389.7-409.9]
  ctl 0x2b 0x2080            native         count=1 1 1 1 1 p50_us=203.1 [185.2-214.9] p99_us=203.1 [185.2-214.9]
  ctl 0x2b 0x2080            runsc-systrap  count=1 1 1 1 1 p50_us=225.5 [221.8-248.4] p99_us=225.5 [221.8-248.4]
  ctl 0x2b 0x2080            runsc-kvm      count=1 1 1 1 1 p50_us=258.3 [251.6-279.1] p99_us=258.3 [251.6-279.1]
  ctl 0x2b 0x2080            interposed     count=1 1 1 1 1 p50_us=236.2 [215.0-249.5] p99_us=236.2 [215.0-249.5]
  uvm 0x30000001 0x0         native         count=1 1 1 1 1 p50_us=32.2 [28.4-115.4] p99_us=32.2 [28.4-115.4]
  uvm 0x30000001 0x0         runsc-systrap  count=1 1 1 1 1 p50_us=53.3 [45.5-78.4] p99_us=53.3 [45.5-78.4]
  uvm 0x30000001 0x0         runsc-kvm      count=1 1 1 1 1 p50_us=65.4 [53.5-82.5] p99_us=65.4 [53.5-82.5]
  uvm 0x30000001 0x0         interposed     count=1 1 1 1 1 p50_us=42.7 [32.3-44.6] p99_us=42.7 [32.3-44.6]
  ctl 0x2a 0x20800406        native         count=2 2 2 2 2 p50_us=12.9 [12.3-13.3] p99_us=12.9 [12.3-13.3]
  ctl 0x2a 0x20800406        runsc-systrap  count=2 2 2 2 2 p50_us=38.0 [36.2-38.8] p99_us=38.0 [36.2-38.8]
  ctl 0x2a 0x20800406        runsc-kvm      count=2 2 2 2 2 p50_us=62.6 [36.3-246.7] p99_us=62.6 [36.3-246.7]
  ctl 0x2a 0x20800406        interposed     count=2 2 2 2 2 p50_us=31.4 [25.1-35.3] p99_us=31.4 [25.1-35.3]
cuda_plain:
  uvm 0x25 0x0               native         count=1 1 1 1 1 p50_us=47868.5 [47596.6-48109.0] p99_us=47868.5 [47596.6-48109.0]
  uvm 0x25 0x0               runsc-systrap  count=1 1 1 1 1 p50_us=47897.1 [47437.2-48325.0] p99_us=47897.1 [47437.2-48325.0]
  uvm 0x25 0x0               runsc-kvm      count=1 1 1 1 1 p50_us=47496.2 [47210.0-47597.9] p99_us=47496.2 [47210.0-47597.9]
  uvm 0x25 0x0               interposed     count=1 1 1 1 1 p50_us=47722.0 [47578.9-47988.3] p99_us=47722.0 [47578.9-47988.3]
  uvm 0x1b 0x0               native         count=16 16 16 16 16 p50_us=953.6 [919.5-979.4] p99_us=1587.7 [1377.9-1601.6]
  uvm 0x1b 0x0               runsc-systrap  count=16 16 16 16 16 p50_us=977.5 [954.2-998.7] p99_us=1642.8 [1587.8-1745.3]
  uvm 0x1b 0x0               runsc-kvm      count=16 16 16 16 16 p50_us=981.8 [965.0-1134.2] p99_us=1625.7 [1605.3-1776.5]
  uvm 0x1b 0x0               interposed     count=16 16 16 16 16 p50_us=958.4 [948.2-965.8] p99_us=1723.6 [1619.0-1952.1]
  ctl 0x2b 0xc96f            native         count=16 16 16 16 16 p50_us=602.0 [586.1-614.9] p99_us=913.2 [896.0-931.0]
  ctl 0x2b 0xc96f            runsc-systrap  count=16 16 16 16 16 p50_us=623.5 [610.8-624.3] p99_us=934.3 [910.3-957.2]
  ctl 0x2b 0xc96f            runsc-kvm      count=16 16 16 16 16 p50_us=622.0 [614.5-632.1] p99_us=932.3 [923.0-954.2]
  ctl 0x2b 0xc96f            interposed     count=16 16 16 16 16 p50_us=619.9 [613.4-637.1] p99_us=921.8 [908.1-964.4]
  ctl 0x2b 0x3e              native         count=22 22 22 22 22 p50_us=5.7 [5.6-5.8] p99_us=4235.2 [3847.0-4721.5]
  ctl 0x2b 0x3e              runsc-systrap  count=22 22 22 22 22 p50_us=14.7 [14.5-16.7] p99_us=4243.5 [3619.3-4514.5]
  ctl 0x2b 0x3e              runsc-kvm      count=22 22 22 22 22 p50_us=24.9 [23.8-27.7] p99_us=4460.6 [3706.4-5178.4]
  ctl 0x2b 0x3e              interposed     count=22 22 22 22 22 p50_us=29.7 [27.2-32.3] p99_us=4778.4 [4104.9-4913.0]
  ctl 0x2b 0xcec0            native         count=8 8 8 8 8 p50_us=299.3 [278.6-311.0] p99_us=745.6 [720.3-762.7]
  ctl 0x2b 0xcec0            runsc-systrap  count=8 8 8 8 8 p50_us=404.8 [399.7-408.8] p99_us=740.3 [732.7-760.5]
  ctl 0x2b 0xcec0            runsc-kvm      count=8 8 8 8 8 p50_us=403.4 [396.8-419.2] p99_us=767.3 [748.7-800.1]
  ctl 0x2b 0xcec0            interposed     count=8 8 8 8 8 p50_us=410.5 [401.3-414.0] p99_us=741.2 [735.0-767.2]
cuda_uvm:
  uvm 0x25 0x0               native         count=1 1 1 1 1 p50_us=47363.5 [47035.8-47634.6] p99_us=47363.5 [47035.8-47634.6]
  uvm 0x25 0x0               runsc-systrap  count=1 1 1 1 1 p50_us=47729.7 [47407.1-48405.4] p99_us=47729.7 [47407.1-48405.4]
  uvm 0x25 0x0               runsc-kvm      count=1 1 1 1 1 p50_us=47463.1 [47220.1-47868.7] p99_us=47463.1 [47220.1-47868.7]
  uvm 0x25 0x0               interposed     count=1 1 1 1 1 p50_us=47443.5 [46859.1-47851.3] p99_us=47443.5 [46859.1-47851.3]
  uvm 0x1b 0x0               native         count=16 16 16 16 16 p50_us=960.3 [951.4-972.1] p99_us=1606.3 [1562.7-1619.8]
  uvm 0x1b 0x0               runsc-systrap  count=16 16 16 16 16 p50_us=974.0 [945.4-1107.1] p99_us=1610.1 [1584.5-1739.0]
  uvm 0x1b 0x0               runsc-kvm      count=16 16 16 16 16 p50_us=1134.6 [1114.9-1153.3] p99_us=1635.1 [1604.0-1663.0]
  uvm 0x1b 0x0               interposed     count=16 16 16 16 16 p50_us=963.4 [943.8-975.8] p99_us=1601.1 [1589.6-1816.5]
  ctl 0x2b 0xc96f            native         count=16 16 16 16 16 p50_us=596.4 [589.1-626.8] p99_us=923.1 [906.0-943.2]
  ctl 0x2b 0xc96f            runsc-systrap  count=16 16 16 16 16 p50_us=607.5 [601.5-625.0] p99_us=934.4 [901.0-982.0]
  ctl 0x2b 0xc96f            runsc-kvm      count=16 16 16 16 16 p50_us=613.3 [610.0-625.8] p99_us=946.6 [939.9-988.5]
  ctl 0x2b 0xc96f            interposed     count=16 16 16 16 16 p50_us=621.2 [609.8-637.3] p99_us=921.6 [912.0-945.0]
  ctl 0x2b 0x3e              native         count=22 22 22 22 22 p50_us=6.0 [5.8-6.3] p99_us=4445.1 [4165.8-4841.6]
  ctl 0x2b 0x3e              runsc-systrap  count=22 22 22 22 22 p50_us=14.2 [12.4-15.4] p99_us=4375.2 [3977.5-4459.2]
  ctl 0x2b 0x3e              runsc-kvm      count=22 22 22 22 22 p50_us=24.9 [24.1-25.6] p99_us=4444.0 [3918.9-4652.5]
  ctl 0x2b 0x3e              interposed     count=22 22 22 22 22 p50_us=27.9 [24.6-39.0] p99_us=4766.1 [4503.1-5001.9]
  ctl 0x2b 0xcec0            native         count=8 8 8 8 8 p50_us=302.5 [287.2-305.8] p99_us=767.1 [741.6-779.5]
  ctl 0x2b 0xcec0            runsc-systrap  count=8 8 8 8 8 p50_us=404.9 [394.1-423.5] p99_us=745.8 [733.8-836.9]
  ctl 0x2b 0xcec0            runsc-kvm      count=8 8 8 8 8 p50_us=412.3 [397.6-421.1] p99_us=773.3 [750.5-787.9]
  ctl 0x2b 0xcec0            interposed     count=8 8 8 8 8 p50_us=405.4 [394.7-409.7] p99_us=761.3 [740.9-770.1]

######## where the interposed column spends more ########
per workload: per ioctl kind, median over runs of its total time, interposed minus native;
the ten largest differences, then the sum over every kind both columns issued
nvidia-smi:        135.7 us  ctl 0x29 0x0               count=3
nvidia-smi:         38.5 us  gpu 0xc9 0x0               count=2
nvidia-smi:         35.0 us  ctl 0x2a 0x20800406        count=2
nvidia-smi:         33.2 us  ctl 0x2b 0x2080            count=1
nvidia-smi:         31.5 us  ctl 0x2a 0x214             count=2
nvidia-smi:         27.8 us  ctl 0x2a 0x2080014a        count=2
nvidia-smi:         24.0 us  ctl 0x2a 0x202             count=4
nvidia-smi:         23.3 us  ctl 0x2b 0x0               count=1
nvidia-smi:         22.1 us  ctl 0x2b 0x80              count=1
nvidia-smi:         21.0 us  uvm 0x4b 0x0               count=1
nvidia-smi:        548.6 us  over 38 calls of the kinds both columns issued
cuda_plain:       3103.6 us  gpu 0x27 0x0               count=4
cuda_plain:       1412.5 us  ctl 0x2b 0xcab5            count=12
cuda_plain:       1215.4 us  ctl 0x2b 0x3e              count=22
cuda_plain:        876.4 us  uvm 0x21 0x0               count=28
cuda_plain:        822.6 us  ctl 0x2b 0xcec0            count=8
cuda_plain:        495.3 us  ctl 0x4e 0x0               count=26
cuda_plain:        464.2 us  ctl 0x2b 0xc96f            count=16
cuda_plain:        411.2 us  ctl 0x2b 0x40              count=18
cuda_plain:        388.4 us  uvm 0x1b 0x0               count=16
cuda_plain:        340.8 us  gpu 0x2b 0x79              count=7
cuda_plain:      14023.1 us  over 413 calls of the kinds both columns issued
cuda_uvm:       3061.9 us  gpu 0x27 0x0               count=4
cuda_uvm:       1358.3 us  ctl 0x2b 0xcab5            count=12
cuda_uvm:       1087.9 us  ctl 0x2b 0x3e              count=22
cuda_uvm:       1015.7 us  uvm 0x21 0x0               count=27
cuda_uvm:        752.0 us  ctl 0x2b 0xcec0            count=8
cuda_uvm:        720.1 us  uvm 0x1b 0x0               count=16
cuda_uvm:        522.8 us  ctl 0x4e 0x0               count=26
cuda_uvm:        469.4 us  ctl 0x2b 0xa06c            count=3
cuda_uvm:        444.4 us  ctl 0x2b 0xc96f            count=16
cuda_uvm:        433.5 us  ctl 0x2b 0x40              count=17
cuda_uvm:      14604.4 us  over 415 calls of the kinds both columns issued

######## summary ########
cargo build nv_interpose + broker + nv_trace_audit: exit=0
layout tables: exit=0
cc nvtrace.c: exit=0
nvcc cuda_plain.cu: exit=0
nvcc cuda_uvm.cu: exit=0
native_gpu_scoreboard.sh: every cell correct
```

## Where the interposed overhead goes: proxy, ring hop, driver; spin, pinning, pass-through

Command, one from a clean checkout on the NVIDIA host:
`SCOREBOARD_SPLIT=1 SCOREBOARD_RUNS=5 NVIDIA_USERSPACE_ROOT=<dir> crates/rvisor-warden-gpu/tools/native_gpu_scoreboard.sh`.
Commit `95acc77` (recorded before PR #408's review fixes and PR #476's review fixes), release
profile, rustc 1.100.0, `runsc release-20261123.2`; the machine of the section above (KVM
virtual machine, 15 vCPUs, one RTX 5090, kernel 6.8.0-59, module and userspace 580.95.05,
CUDA 13.0). Exit status 0, every cell correct, 5 runs per cell, columns interleaved, run as
root with the adapter held open (`gpu_holders_before=1` on all 105 cells).

The variants, all in the same run as the default columns:

- `passthrough`: `nv_interpose` with `RVISOR_NV_PASSTHROUGH=1`: the same hooks, no proxy, no
  broker; device calls go to the driver and are timed (interposition alone).
- `interposed-spin`: `RVISOR_GPUIO_SPIN=262144`: the client and the broker worker spin that
  many iterations before sleeping on the ring's futex (default 256). The knob is an
  environment variable read once per process, added for this experiment.
- `interposed-pinned`: `RVISOR_NV_BROKER_CPU=14` (the broker on the last CPU) and the program
  under `taskset -c 0-13`.

The split (section "split of the interposed time" below; per kind the median over runs of
its total, summed over the kinds the column shares with native): `call` is the time in the
interposer's ioctl hook, `ring` the part of it from ring submission to completion, `driver`
the native column's time for the same kinds, `proxy = call - ring` (the proxy's copy-in,
validation, translation and copy-out, and the OS-descriptor stand-in, which runs before the
ring: 3.3 ms in run 1 of `cuda_plain`, `X standin`), `hop = ring - driver` (computed across
processes from medians of `ring` minus medians of `native`, so it has no spread of its own
and includes any difference in driver time inside the broker's process/CPU alongside the
futex wake, broker staging/patching and cache traffic; native's own per-run spread is
100.3-103.0 ms, ~2.6 ms).

`cuda_plain`, ms (413 calls):

| column | wall (median [min-max]) | call | ring | driver | proxy | hop |
|---|---|---|---|---|---|---|
| native | 182 [180-183] | | | 100.5 | | |
| passthrough | 182 [179-183] | 100.6 | | 100.4 | | |
| interposed | 195 [192-197] | 114.0 | 109.2 | 100.5 | 4.8 | 8.8 |
| interposed-spin | 196 [194-210] | 110.1 | 105.5 | 100.5 | 4.6 | 5.1 |
| interposed-pinned | 192 [189-192] | 110.8 | 106.3 | 100.5 | 4.5 | 5.8 |

Per-run totals of time in device ioctls, us:
- `cuda_plain`: `runsc-systrap` 110234 [108819-111232], interposed 115103 [112856-115869],
  spin 111459 [110071-118255], pinned 111549 [110310-112366].
- `cuda_uvm`: interposed 113340 [112765-115382], spin 109867 [108532-111835] (disjoint),
  pinned 110998 [110573-112805] (overlaps default); split medians: interposed hop 9.2 ms,
  spin 5.1, pinned 6.6; proxy 4.6-4.8.
- `nvidia-smi`: spin regresses wall time with disjoint ranges (20 [18-21] ms vs. interposed
  14 [14-15] ms).

What it shows:

- Interposition alone costs nothing measurable: `passthrough` equals native in wall time
  (182 [179-183] against 182 [180-183]) and in ioctl time (100.6 against 100.5 ms).
- The proxy's own work (`proxy` minus the 3.3 ms `X standin`) is about 1.5 ms over 413 calls
  (about 4 us per call), **including** ~0.5 ms of guest-memory copies (`X copy`, which at
  `95acc77` also included the statistics-only `sub_of` head reads before `t0`, so true copy
  cost is slightly lower); the remaining ~3.3 ms of `proxy` is the OS-descriptor stand-in,
  which rvisor does not have.
- The broker hop median is 8.8 ms (about 21 us per call) with a real program's gaps between
  calls, against the 0.23 us the confirmation probe measured in a tight loop on the same
  machine. This is consistent with the broker worker sleeping on its futex between calls,
  though the run does not directly time the wake apart from cross-process driver/cache
  effects.
- The two wake knobs do not agree across workloads: on `cuda_plain`, pinning lowers the
  device-ioctl total by ~3.5 ms with disjoint ranges (111549 [110310-112366] vs. 115103
  [112856-115869] us; wall time 192 [189-192] touches default 195 [192-197]) while spin is
  not resolved (110071-118255 overlaps default; wall 196 [194-210]); on `cuda_uvm`, spin is
  disjoint (108532-111835 vs. 112765-115382) while pinning overlaps default (110573-112805);
  and on `nvidia-smi`, spin regresses wall time (20 [18-21] vs. 14 [14-15] ms). Nothing
  about tuning the wake is settled by this run.
- It is a virtual machine: futex wake-up and cross-CPU latency there are not bare metal's.

What it decides: the recorded decision that the broker is its own process stands (it rests on
isolation and live upgrade); its cost on these initialisation-heavy workloads is about 9 % of
device-ioctl time and 5 % of wall time on this machine (putting interposed device-ioctl time ~5 ms slower than `runsc-systrap` on `cuda_plain` in this run: 115.1 vs. 110.2 ms, ranges disjoint, before rvisor trap cost). What would move it is a bare-metal measurement of the
wake and a cheaper wake (pinning, or a short adaptive spin). The knobs used here
(`RVISOR_GPUIO_SPIN`, `RVISOR_NV_BROKER_CPU`, `RVISOR_NV_PASSTHROUGH`) are for experiments
only; no default changes.

Raw output (the cargo build's unused-workspace-dependency warnings removed):

```text

######## native_gpu_scoreboard.sh ########
date_utc: 2026-11-29T21:47:10Z
commit: 95acc771073b1d3502e6f7c41b20d2e9450afa91
kernel: Linux 6.8.0-59-generic x86_64
PRETTY_NAME="Ubuntu 22.04.5 LTS"
CPU(s):                               15
Model name:                           AMD Ryzen 7 9700X 8-Core Processor
MemTotal:       49524080 kB
rustc 1.100.0 (0ef1bc386 2026-11-09)
runs per cell: 5

######## driver and userspace ########
loaded module: 580.95.05
installed userspace: 580.178.04
userspace used: 580.95.05 (unpacked under $NVIDIA_USERSPACE_ROOT, selected by LD_LIBRARY_PATH)
Cuda compilation tools, release 13.0, V13.0.88
Build cuda_13.0.r13.0/compiler.36424714_0
runsc version release-20261123.2
spec: 1.2.1
/dev/kvm: present

######## build ########
--- cargo build nv_interpose + broker + nv_trace_audit
$ cargo build --quiet --release --manifest-path ./Cargo.toml -p rvisor-warden-gpuio --example nv_interpose --bin rvisor-warden-gpuio -p rvisor-warden-gpu --example nv_trace_audit
--- cargo build nv_interpose + broker + nv_trace_audit: exit=0 wall_ms=9182
--- layout tables
$ sh -c "$0" --driver "$1" --shim-tables > "$2" $TARGET/release/examples/nv_trace_audit 580.95.05 $WORK/nvtrace_tables.h
--- layout tables: exit=0 wall_ms=1
--- cc nvtrace.c
$ cc -O2 -fPIC -shared -pthread -DNVT_TABLES="nvtrace_tables.h" -I$WORK -o $WORK/libnvtrace.so ./crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c -ldl
--- cc nvtrace.c: exit=0 wall_ms=202
--- nvcc cuda_plain.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_plain ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_plain.cu
--- nvcc cuda_plain.cu: exit=0 wall_ms=421
--- nvcc cuda_uvm.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=367

######## cells ########
columns: native = the program on the host kernel (with the statistics shim preloaded);
  runsc-<platform> = runsc --nvproxy on that platform (shim preloaded inside the sandbox);
  interposed = the program on the host kernel with nv_interpose preloaded: every /dev/nvidia*
  call through NvidiaProxy and a broker child. Not a sandbox; no rvisor kernel, no trap cost.
adapter: held open by the script for the whole run (gpu_holders_before counts that descriptor)
C column=native workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=13 ioctls=40 ioctl_us=1246 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=native ioctls=40 ioctl_ns=1246350 samples=40 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=483788 p50_ns=204975 p99_ns=267863 max_ns=267863
    stat: K ctl 0x2b 0x80 count=1 total_ns=405521 p50_ns=405521 p99_ns=405521 max_ns=405521
    stat: K ctl 0x2b 0x2080 count=1 total_ns=203015 p50_ns=203015 p99_ns=203015 max_ns=203015
    stat: K uvm 0x30000001 0x0 count=1 total_ns=42998 p50_ns=42998 p99_ns=42998 max_ns=42998
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=25779 p50_ns=12969 p99_ns=12969 max_ns=12969
    stat: K ctl 0x2b 0x0 count=1 total_ns=17490 p50_ns=17490 p99_ns=17490 max_ns=17490
    stat: K ctl 0x2a 0x214 count=2 total_ns=7370 p50_ns=6030 p99_ns=6030 max_ns=6030
    stat: K ctl 0x2a 0x202 count=4 total_ns=7270 p50_ns=1810 p99_ns=2810 max_ns=2810
C column=runsc-systrap workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=36 ioctls=37 ioctl_us=1702 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=differs
    stat: nvstat 1 pid=N mode=native ioctls=37 ioctl_ns=1702082 samples=37 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=622437 p50_ns=224035 p99_ns=385942 max_ns=385942
    stat: K ctl 0x2b 0x80 count=1 total_ns=403401 p50_ns=403401 p99_ns=403401 max_ns=403401
    stat: K ctl 0x2b 0x2080 count=1 total_ns=260614 p50_ns=260614 p99_ns=260614 max_ns=260614
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=63559 p50_ns=46989 p99_ns=46989 max_ns=46989
    stat: K uvm 0x30000001 0x0 count=1 total_ns=54140 p50_ns=54140 p99_ns=54140 max_ns=54140
    stat: K ctl 0x2b 0x0 count=1 total_ns=43890 p50_ns=43890 p99_ns=43890 max_ns=43890
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=38919 p50_ns=20509 p99_ns=20509 max_ns=20509
    stat: K ctl 0x2a 0x202 count=4 total_ns=23719 p50_ns=6340 p99_ns=9410 max_ns=9410
C column=runsc-kvm workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=129 ioctls=37 ioctl_us=2459 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=differs
    stat: nvstat 1 pid=N mode=native ioctls=37 ioctl_ns=2459237 samples=37 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=638905 p50_ns=231944 p99_ns=385311 max_ns=385311
    stat: K ctl 0x2b 0x80 count=1 total_ns=491758 p50_ns=491758 p99_ns=491758 max_ns=491758
    stat: K ctl 0x2b 0x2080 count=1 total_ns=275364 p50_ns=275364 p99_ns=275364 max_ns=275364
    stat: K ctl 0x2b 0x0 count=1 total_ns=121057 p50_ns=121057 p99_ns=121057 max_ns=121057
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=117677 p50_ns=92188 p99_ns=92188 max_ns=92188
    stat: K ctl 0x2a 0x214 count=2 total_ns=104048 p50_ns=90338 p99_ns=90338 max_ns=90338
    stat: K ctl 0x2a 0x202 count=4 total_ns=82499 p50_ns=22189 p99_ns=34719 max_ns=34719
    stat: K ctl 0xd2 0x0 count=1 total_ns=74389 p50_ns=74389 p99_ns=74389 max_ns=74389
C column=interposed workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=15 ioctls=38 ioctl_us=1761 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=38 ioctl_ns=1761130
    stat: X copy count=145 total_ns=49697
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=87737
    stat: X broker_start count=1 total_ns=1364867
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=627343 p50_ns=218534 p99_ns=384610 max_ns=384610 ring_total_ns=618883 ring_p50_ns=213604
    stat: K ctl 0x2b 0x80 count=1 total_ns=404201 p50_ns=404201 p99_ns=404201 max_ns=404201 ring_total_ns=395470 ring_p50_ns=395470
    stat: K ctl 0x2b 0x2080 count=1 total_ns=220705 p50_ns=220705 p99_ns=220705 max_ns=220705 ring_total_ns=217055 ring_p50_ns=217055
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=57710 p50_ns=30761 p99_ns=30761 max_ns=30761 ring_total_ns=53509 ring_p50_ns=28530
    stat: K ctl 0x2a 0x214 count=2 total_ns=41389 p50_ns=23680 p99_ns=23680 max_ns=23680 ring_total_ns=30169 ring_p50_ns=18560
    stat: K ctl 0x2a 0x202 count=4 total_ns=38359 p50_ns=6950 p99_ns=22159 max_ns=22159 ring_total_ns=27419 ring_p50_ns=3930
    stat: K uvm 0x30000001 0x0 count=1 total_ns=36299 p50_ns=36299 p99_ns=36299 max_ns=36299 ring_total_ns=33269 ring_p50_ns=33269
    stat: K ctl 0x2b 0x0 count=1 total_ns=36278 p50_ns=36278 p99_ns=36278 max_ns=36278 ring_total_ns=31300 ring_p50_ns=31300
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1187 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=passthrough ioctls=40 ioctl_ns=1187190
    stat: X copy count=27 total_ns=11800
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=491518 p50_ns=204005 p99_ns=275463 max_ns=275463 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x80 count=1 total_ns=358091 p50_ns=358091 p99_ns=358091 max_ns=358091 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x2080 count=1 total_ns=186575 p50_ns=186575 p99_ns=186575 max_ns=186575 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x30000001 0x0 count=1 total_ns=33720 p50_ns=33720 p99_ns=33720 max_ns=33720 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=26621 p50_ns=13490 p99_ns=13490 max_ns=13490 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x41 count=1 total_ns=21469 p50_ns=21469 p99_ns=21469 max_ns=21469 ring_total_ns=0 ring_p50_ns=0
    stat: K gpu 0xd7 0x0 count=1 total_ns=7660 p50_ns=7660 p99_ns=7660 max_ns=7660 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x214 count=2 total_ns=7660 p50_ns=5960 p99_ns=5960 max_ns=5960 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=21 ioctls=38 ioctl_us=1518 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=38 ioctl_ns=1518983
    stat: X copy count=145 total_ns=56546
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=2089019
    stat: X broker_start count=1 total_ns=4042812
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=597826 p50_ns=210265 p99_ns=371581 max_ns=371581 ring_total_ns=588866 ring_p50_ns=204765
    stat: K ctl 0x2b 0x80 count=1 total_ns=386540 p50_ns=386540 p99_ns=386540 max_ns=386540 ring_total_ns=382430 ring_p50_ns=382430
    stat: K ctl 0x2b 0x2080 count=1 total_ns=212295 p50_ns=212295 p99_ns=212295 max_ns=212295 ring_total_ns=206055 ring_p50_ns=206055
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=43000 p50_ns=26230 p99_ns=26230 max_ns=26230 ring_total_ns=37980 ring_p50_ns=23030
    stat: K ctl 0x2b 0x0 count=1 total_ns=29810 p50_ns=29810 p99_ns=29810 max_ns=29810 ring_total_ns=25210 ring_p50_ns=25210
    stat: K uvm 0x30000001 0x0 count=1 total_ns=27779 p50_ns=27779 p99_ns=27779 max_ns=27779 ring_total_ns=24799 ring_p50_ns=24799
    stat: K ctl 0x2a 0x214 count=2 total_ns=25129 p50_ns=13839 p99_ns=13839 max_ns=13839 ring_total_ns=17270 ring_p50_ns=8860
    stat: K ctl 0x2a 0x202 count=4 total_ns=22418 p50_ns=5320 p99_ns=8219 max_ns=8219 ring_total_ns=13368 ring_p50_ns=3300
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=15 ioctls=38 ioctl_us=1523 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=38 ioctl_ns=1523993
    stat: X copy count=145 total_ns=40978
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=87659
    stat: X broker_start count=1 total_ns=1008606
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=590306 p50_ns=202015 p99_ns=374281 max_ns=374281 ring_total_ns=582946 ring_p50_ns=197595
    stat: K ctl 0x2b 0x80 count=1 total_ns=371901 p50_ns=371901 p99_ns=371901 max_ns=371901 ring_total_ns=368081 ring_p50_ns=368081
    stat: K ctl 0x2b 0x2080 count=1 total_ns=207805 p50_ns=207805 p99_ns=207805 max_ns=207805 ring_total_ns=205275 ring_p50_ns=205275
    stat: K uvm 0x30000001 0x0 count=1 total_ns=45548 p50_ns=45548 p99_ns=45548 max_ns=45548 ring_total_ns=42219 ring_p50_ns=42219
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=42059 p50_ns=22250 p99_ns=22250 max_ns=22250 ring_total_ns=38479 ring_p50_ns=20520
    stat: K ctl 0x2b 0x0 count=1 total_ns=31429 p50_ns=31429 p99_ns=31429 max_ns=31429 ring_total_ns=27279 ring_p50_ns=27279
    stat: K ctl 0x2a 0x202 count=4 total_ns=29539 p50_ns=4800 p99_ns=15569 max_ns=15569 ring_total_ns=21739 ring_p50_ns=3120
    stat: K ctl 0x2a 0x214 count=2 total_ns=27310 p50_ns=14300 p99_ns=14300 max_ns=14300 ring_total_ns=20199 ring_p50_ns=10829
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1214 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=38 ioctls=37 ioctl_us=1699 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=127 ioctls=37 ioctl_us=2492 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1726 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1192 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=21 ioctls=38 ioctl_us=1451 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1473 gpu_holders_before=1
C column=native workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1199 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=38 ioctls=37 ioctl_us=1684 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=137 ioctls=37 ioctl_us=2455 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1752 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1200 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=19 ioctls=38 ioctl_us=1458 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1558 gpu_holders_before=1
C column=native workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1251 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=36 ioctls=37 ioctl_us=1731 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=132 ioctls=37 ioctl_us=2609 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1696 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1165 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=18 ioctls=38 ioctl_us=1472 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1510 gpu_holders_before=1
C column=native workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1197 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=39 ioctls=37 ioctl_us=1598 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=127 ioctls=37 ioctl_us=2460 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1711 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=13 ioctls=40 ioctl_us=2018 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=20 ioctls=38 ioctl_us=1474 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1531 gpu_holders_before=1
C column=native workload=cuda_plain run=1 exit=0 correct=yes wall_ms=182 ioctls=414 ioctl_us=101568 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=414 ioctl_ns=101568963 samples=414 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=48103292 p50_ns=48103292 p99_ns=48103292 max_ns=48103292
    stat: K uvm 0x1b 0x0 count=16 total_ns=14441835 p50_ns=967837 p99_ns=1526674 max_ns=1526674
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10360703 p50_ns=607545 p99_ns=918178 max_ns=918178
    stat: K ctl 0x2b 0x3e count=22 total_ns=5414853 p50_ns=5710 p99_ns=4521382 max_ns=4521382
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=2757023 p50_ns=285733 p99_ns=732012 max_ns=732012
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2597788 p50_ns=2597788 p99_ns=2597788 max_ns=2597788
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2026991 p50_ns=663204 p99_ns=724442 max_ns=724442
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=1921443 p50_ns=157107 p99_ns=198955 max_ns=198955
C column=runsc-systrap workload=cuda_plain run=1 exit=0 correct=yes wall_ms=229 ioctls=411 ioctl_us=108819 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=411 ioctl_ns=108819566 samples=411 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=46853953 p50_ns=46853953 p99_ns=46853953 max_ns=46853953
    stat: K uvm 0x1b 0x0 count=16 total_ns=15390453 p50_ns=970647 p99_ns=1718819 max_ns=1718819
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10406390 p50_ns=608836 p99_ns=905138 max_ns=905138
    stat: K ctl 0x2b 0x3e count=22 total_ns=6179355 p50_ns=14030 p99_ns=4850834 max_ns=4850834
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3553775 p50_ns=408481 p99_ns=740272 max_ns=740272
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3207706 p50_ns=260183 p99_ns=330152 max_ns=330152
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2696976 p50_ns=2696976 p99_ns=2696976 max_ns=2696976
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2213306 p50_ns=734152 p99_ns=790501 max_ns=790501
C column=runsc-kvm workload=cuda_plain run=1 exit=0 correct=yes wall_ms=509 ioctls=411 ioctl_us=115969 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=411 ioctl_ns=115969740 samples=411 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47587825 p50_ns=47587825 p99_ns=47587825 max_ns=47587825
    stat: K uvm 0x1b 0x0 count=16 total_ns=15109180 p50_ns=969707 p99_ns=1609342 max_ns=1609342
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10747005 p50_ns=618294 p99_ns=950868 max_ns=950868
    stat: K ctl 0x2b 0x3e count=22 total_ns=5176761 p50_ns=24450 p99_ns=3811269 max_ns=3811269
    stat: K ctl 0x2a 0x801909 count=1 total_ns=3774630 p50_ns=3774630 p99_ns=3774630 max_ns=3774630
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3591796 p50_ns=401890 p99_ns=770622 max_ns=770622
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3268685 p50_ns=271284 p99_ns=320523 max_ns=320523
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=2779274 p50_ns=2779274 p99_ns=2779274 max_ns=2779274
C column=interposed workload=cuda_plain run=1 exit=0 correct=yes wall_ms=192 ioctls=413 ioctl_us=112856 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=413 ioctl_ns=112856550
    stat: X copy count=1670 total_ns=510433
    stat: X mmap count=27 total_ns=1070157
    stat: X open count=41 total_ns=689167
    stat: X broker_start count=1 total_ns=1031246
    stat: X standin count=4 total_ns=3487856
    stat: K uvm 0x25 0x0 count=1 total_ns=47554148 p50_ns=47554148 p99_ns=47554148 max_ns=47554148 ring_total_ns=47542468 ring_p50_ns=47542468
    stat: K uvm 0x1b 0x0 count=16 total_ns=14662171 p50_ns=947938 p99_ns=1745069 max_ns=1745069 ring_total_ns=14639522 ring_p50_ns=946778
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10795873 p50_ns=627446 p99_ns=910629 max_ns=910629 ring_total_ns=10743735 ring_p50_ns=623016
    stat: K ctl 0x2b 0x3e count=22 total_ns=5747302 p50_ns=28210 p99_ns=4228669 max_ns=4228669 ring_total_ns=5678824 ring_p50_ns=23789
    stat: K gpu 0x27 0x0 count=4 total_ns=4105322 p50_ns=1016526 p99_ns=1206131 max_ns=1206131 ring_total_ns=498499 ring_p50_ns=126078
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3545523 p50_ns=397281 p99_ns=736952 max_ns=736952 ring_total_ns=3524334 ring_p50_ns=395151
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3250282 p50_ns=268823 p99_ns=319392 max_ns=319392 ring_total_ns=3222512 ring_p50_ns=266513
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2514401 p50_ns=838661 p99_ns=901938 max_ns=901938 ring_total_ns=2503652 ring_p50_ns=835081
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=cuda_plain run=1 exit=0 correct=yes wall_ms=179 ioctls=414 ioctl_us=98775 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=passthrough ioctls=414 ioctl_ns=98775496
    stat: X copy count=266 total_ns=95548
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47039510 p50_ns=47039510 p99_ns=47039510 max_ns=47039510 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x1b 0x0 count=16 total_ns=14052195 p50_ns=940408 p99_ns=1597632 max_ns=1597632 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10344301 p50_ns=599845 p99_ns=902848 max_ns=902848 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x3e count=22 total_ns=4739515 p50_ns=5660 p99_ns=3919467 max_ns=3919467 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=2813304 p50_ns=289413 p99_ns=765512 max_ns=765512 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2483461 p50_ns=2483461 p99_ns=2483461 max_ns=2483461 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=2014781 p50_ns=148306 p99_ns=332772 max_ns=332772 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xa06c count=3 total_ns=1988133 p50_ns=669065 p99_ns=692474 max_ns=692474 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=cuda_plain run=1 exit=0 correct=yes wall_ms=196 ioctls=413 ioctl_us=113772 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=413 ioctl_ns=113772035
    stat: X copy count=1670 total_ns=519039
    stat: X mmap count=27 total_ns=841222
    stat: X open count=41 total_ns=1364147
    stat: X broker_start count=1 total_ns=1005446
    stat: X standin count=4 total_ns=3421978
    stat: K uvm 0x25 0x0 count=1 total_ns=50983936 p50_ns=50983936 p99_ns=50983936 max_ns=50983936 ring_total_ns=50972286 ring_p50_ns=50972286
    stat: K uvm 0x1b 0x0 count=16 total_ns=15419044 p50_ns=964918 p99_ns=1715589 max_ns=1715589 ring_total_ns=15399656 ring_p50_ns=963938
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10469141 p50_ns=606726 p99_ns=908528 max_ns=908528 ring_total_ns=10418150 ring_p50_ns=603856
    stat: K ctl 0x2b 0x3e count=22 total_ns=6275370 p50_ns=14259 p99_ns=5125368 max_ns=5125368 ring_total_ns=6216541 ring_p50_ns=12049
    stat: K gpu 0x27 0x0 count=4 total_ns=4042493 p50_ns=1035455 p99_ns=1097394 max_ns=1097394 ring_total_ns=493307 ring_p50_ns=115876
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3656030 p50_ns=414960 p99_ns=745422 max_ns=745422 ring_total_ns=3639351 ring_p50_ns=412880
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3319391 p50_ns=267624 p99_ns=328042 max_ns=328042 ring_total_ns=3295002 ring_p50_ns=265464
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2445791 p50_ns=2445791 p99_ns=2445791 max_ns=2445791 ring_total_ns=2442611 ring_p50_ns=2442611
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=cuda_plain run=1 exit=0 correct=yes wall_ms=190 ioctls=413 ioctl_us=110530 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=413 ioctl_ns=110530272
    stat: X copy count=1670 total_ns=512270
    stat: X mmap count=27 total_ns=1005678
    stat: X open count=41 total_ns=924911
    stat: X broker_start count=1 total_ns=1033216
    stat: X standin count=4 total_ns=3211466
    stat: K uvm 0x25 0x0 count=1 total_ns=47561607 p50_ns=47561607 p99_ns=47561607 max_ns=47561607 ring_total_ns=47552298 ring_p50_ns=47552298
    stat: K uvm 0x1b 0x0 count=16 total_ns=15536422 p50_ns=970378 p99_ns=1627021 max_ns=1627021 ring_total_ns=15515922 ring_p50_ns=969238
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10386592 p50_ns=603086 p99_ns=897540 max_ns=897540 ring_total_ns=10329744 ring_p50_ns=600746
    stat: K ctl 0x2b 0x3e count=22 total_ns=5765743 p50_ns=20660 p99_ns=4675270 max_ns=4675270 ring_total_ns=5687985 ring_p50_ns=15400
    stat: K gpu 0x27 0x0 count=4 total_ns=3747812 p50_ns=960988 p99_ns=1052275 max_ns=1052275 ring_total_ns=430879 ring_p50_ns=109588
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3629394 p50_ns=411381 p99_ns=728863 max_ns=728863 ring_total_ns=3599074 ring_p50_ns=409251
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3344271 p50_ns=263304 p99_ns=333432 max_ns=333432 ring_total_ns=3306901 ring_p50_ns=261164
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2557830 p50_ns=2557830 p99_ns=2557830 max_ns=2557830 ring_total_ns=2555310 ring_p50_ns=2555310
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_plain run=2 exit=0 correct=yes wall_ms=180 ioctls=414 ioctl_us=100591 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=2 exit=0 correct=yes wall_ms=230 ioctls=411 ioctl_us=111232 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=2 exit=0 correct=yes wall_ms=513 ioctls=411 ioctl_us=114963 gpu_holders_before=1
C column=interposed workload=cuda_plain run=2 exit=0 correct=yes wall_ms=197 ioctls=413 ioctl_us=115869 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=2 exit=0 correct=yes wall_ms=181 ioctls=414 ioctl_us=100199 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=2 exit=0 correct=yes wall_ms=194 ioctls=413 ioctl_us=111459 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=2 exit=0 correct=yes wall_ms=192 ioctls=413 ioctl_us=111549 gpu_holders_before=1
C column=native workload=cuda_plain run=3 exit=0 correct=yes wall_ms=183 ioctls=414 ioctl_us=102954 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=3 exit=0 correct=yes wall_ms=229 ioctls=411 ioctl_us=109567 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=3 exit=0 correct=yes wall_ms=512 ioctls=411 ioctl_us=114760 gpu_holders_before=1
C column=interposed workload=cuda_plain run=3 exit=0 correct=yes wall_ms=195 ioctls=413 ioctl_us=114863 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=3 exit=0 correct=yes wall_ms=183 ioctls=414 ioctl_us=102803 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=3 exit=0 correct=yes wall_ms=201 ioctls=413 ioctl_us=110071 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=3 exit=0 correct=yes wall_ms=192 ioctls=413 ioctl_us=112366 gpu_holders_before=1
C column=native workload=cuda_plain run=4 exit=0 correct=yes wall_ms=180 ioctls=414 ioctl_us=100341 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=4 exit=0 correct=yes wall_ms=228 ioctls=411 ioctl_us=110234 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=4 exit=0 correct=yes wall_ms=514 ioctls=411 ioctl_us=115339 gpu_holders_before=1
C column=interposed workload=cuda_plain run=4 exit=0 correct=yes wall_ms=197 ioctls=413 ioctl_us=115103 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=4 exit=0 correct=yes wall_ms=182 ioctls=414 ioctl_us=100367 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=4 exit=0 correct=yes wall_ms=196 ioctls=413 ioctl_us=110378 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=4 exit=0 correct=yes wall_ms=192 ioctls=413 ioctl_us=111918 gpu_holders_before=1
C column=native workload=cuda_plain run=5 exit=0 correct=yes wall_ms=182 ioctls=414 ioctl_us=101277 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=5 exit=0 correct=yes wall_ms=229 ioctls=411 ioctl_us=111002 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=5 exit=0 correct=yes wall_ms=516 ioctls=411 ioctl_us=115598 gpu_holders_before=1
C column=interposed workload=cuda_plain run=5 exit=0 correct=yes wall_ms=195 ioctls=413 ioctl_us=115411 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=5 exit=0 correct=yes wall_ms=182 ioctls=414 ioctl_us=101382 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=5 exit=0 correct=yes wall_ms=210 ioctls=413 ioctl_us=118255 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=5 exit=0 correct=yes wall_ms=189 ioctls=413 ioctl_us=110310 gpu_holders_before=1
C column=native workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=181 ioctls=416 ioctl_us=100693 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=native ioctls=416 ioctl_ns=100693480 samples=416 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47699271 p50_ns=47699271 p99_ns=47699271 max_ns=47699271
    stat: K uvm 0x1b 0x0 count=16 total_ns=14123849 p50_ns=960428 p99_ns=1560404 max_ns=1560404
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10341909 p50_ns=605276 p99_ns=925149 max_ns=925149
    stat: K ctl 0x2b 0x3e count=22 total_ns=5063939 p50_ns=5590 p99_ns=4212561 max_ns=4212561
    stat: K ctl 0x2a 0x801909 count=1 total_ns=3765842 p50_ns=3765842 p99_ns=3765842 max_ns=3765842
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=2852812 p50_ns=297362 p99_ns=745093 max_ns=745093
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2016992 p50_ns=671814 p99_ns=705923 max_ns=705923
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=1836006 p50_ns=149866 p99_ns=187055 max_ns=187055
C column=runsc-systrap workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=226 ioctls=413 ioctl_us=109167 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=native ioctls=413 ioctl_ns=109167027 samples=413 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47768621 p50_ns=47768621 p99_ns=47768621 max_ns=47768621
    stat: K uvm 0x1b 0x0 count=16 total_ns=14647645 p50_ns=967498 p99_ns=1598872 max_ns=1598872
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10609211 p50_ns=615685 p99_ns=915048 max_ns=915048
    stat: K ctl 0x2b 0x3e count=22 total_ns=6644325 p50_ns=17459 p99_ns=5195358 max_ns=5195358
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3618626 p50_ns=415771 p99_ns=739523 max_ns=739523
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3238646 p50_ns=267044 p99_ns=337012 max_ns=337012
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2462491 p50_ns=2462491 p99_ns=2462491 max_ns=2462491
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2384294 p50_ns=842230 p99_ns=886149 max_ns=886149
C column=runsc-kvm workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=549 ioctls=413 ioctl_us=115023 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=native ioctls=413 ioctl_ns=115023238 samples=413 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=46934940 p50_ns=46934940 p99_ns=46934940 max_ns=46934940
    stat: K uvm 0x1b 0x0 count=16 total_ns=15493495 p50_ns=943997 p99_ns=1633510 max_ns=1633510
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10656919 p50_ns=617916 p99_ns=964517 max_ns=964517
    stat: K ctl 0x2b 0x3e count=22 total_ns=5878268 p50_ns=25950 p99_ns=4450025 max_ns=4450025
    stat: K uvm 0x21 0x0 count=27 total_ns=4669734 p50_ns=72909 p99_ns=2123978 max_ns=2123978
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3626034 p50_ns=410860 p99_ns=770342 max_ns=770342
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3268014 p50_ns=269134 p99_ns=343511 max_ns=343511
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2504062 p50_ns=2504062 p99_ns=2504062 max_ns=2504062
C column=interposed workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=195 ioctls=415 ioctl_us=115382 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=interposed ioctls=415 ioctl_ns=115382240
    stat: X copy count=1671 total_ns=491122
    stat: X mmap count=28 total_ns=1150473
    stat: X open count=41 total_ns=720531
    stat: X broker_start count=1 total_ns=921138
    stat: X standin count=4 total_ns=3485808
    stat: K uvm 0x25 0x0 count=1 total_ns=47631755 p50_ns=47631755 p99_ns=47631755 max_ns=47631755 ring_total_ns=47618087 ring_p50_ns=47618087
    stat: K uvm 0x1b 0x0 count=16 total_ns=14788284 p50_ns=962557 p99_ns=1639211 max_ns=1639211 ring_total_ns=14767175 ring_p50_ns=961397
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10682550 p50_ns=623456 p99_ns=986707 max_ns=986707 ring_total_ns=10633953 ring_p50_ns=620426
    stat: K ctl 0x2b 0x3e count=22 total_ns=6564105 p50_ns=32249 p99_ns=4723929 max_ns=4723929 ring_total_ns=6488328 ring_p50_ns=28179
    stat: K gpu 0x27 0x0 count=4 total_ns=4075885 p50_ns=1012416 p99_ns=1239741 max_ns=1239741 ring_total_ns=478631 ring_p50_ns=123217
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3610495 p50_ns=411720 p99_ns=742702 max_ns=742702 ring_total_ns=3589195 ring_p50_ns=409401
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3285151 p50_ns=268514 p99_ns=323981 max_ns=323981 ring_total_ns=3259415 ring_p50_ns=266274
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2574990 p50_ns=849230 p99_ns=906139 max_ns=906139 ring_total_ns=2566550 ring_p50_ns=846270
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=182 ioctls=416 ioctl_us=100897 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=passthrough ioctls=416 ioctl_ns=100897180
    stat: X copy count=265 total_ns=93907
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47482190 p50_ns=47482190 p99_ns=47482190 max_ns=47482190 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x1b 0x0 count=16 total_ns=14428771 p50_ns=950887 p99_ns=1618622 max_ns=1618622 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10368915 p50_ns=603866 p99_ns=957907 max_ns=957907 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x3e count=22 total_ns=5646843 p50_ns=5850 p99_ns=4705550 max_ns=4705550 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=2880856 p50_ns=326673 p99_ns=751133 max_ns=751133 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2540841 p50_ns=2540841 p99_ns=2540841 max_ns=2540841 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2072992 p50_ns=657065 p99_ns=775292 max_ns=775292 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=1985726 p50_ns=158387 p99_ns=276674 max_ns=276674 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=204 ioctls=415 ioctl_us=110424 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=interposed ioctls=415 ioctl_ns=110424950
    stat: X copy count=1671 total_ns=581401
    stat: X mmap count=28 total_ns=1116024
    stat: X open count=41 total_ns=729822
    stat: X broker_start count=1 total_ns=8476042
    stat: X standin count=4 total_ns=4264019
    stat: K uvm 0x25 0x0 count=1 total_ns=47594356 p50_ns=47594356 p99_ns=47594356 max_ns=47594356 ring_total_ns=47585027 ring_p50_ns=47585027
    stat: K uvm 0x1b 0x0 count=16 total_ns=15478229 p50_ns=984367 p99_ns=1617753 max_ns=1617753 ring_total_ns=15455290 ring_p50_ns=983057
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10408850 p50_ns=605856 p99_ns=889779 max_ns=889779 ring_total_ns=10356782 ring_p50_ns=602996
    stat: K ctl 0x2b 0x3e count=22 total_ns=5948684 p50_ns=12830 p99_ns=4878907 max_ns=4878907 ring_total_ns=5883367 ring_p50_ns=9710
    stat: K gpu 0x27 0x0 count=4 total_ns=4860075 p50_ns=1299130 p99_ns=1331719 max_ns=1331719 ring_total_ns=462570 ring_p50_ns=118478
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3648524 p50_ns=418330 p99_ns=726032 max_ns=726032 ring_total_ns=3628474 ring_p50_ns=415980
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3267835 p50_ns=269414 p99_ns=327553 max_ns=327553 ring_total_ns=3238386 ring_p50_ns=266915
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2406384 p50_ns=2406384 p99_ns=2406384 max_ns=2406384 ring_total_ns=2403354 ring_p50_ns=2403354
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=191 ioctls=415 ioctl_us=110998 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=interposed ioctls=415 ioctl_ns=110998840
    stat: X copy count=1671 total_ns=490068
    stat: X mmap count=28 total_ns=952821
    stat: X open count=41 total_ns=807053
    stat: X broker_start count=1 total_ns=968967
    stat: X standin count=4 total_ns=3460840
    stat: K uvm 0x25 0x0 count=1 total_ns=47493999 p50_ns=47493999 p99_ns=47493999 max_ns=47493999 ring_total_ns=47487179 ring_p50_ns=47487179
    stat: K uvm 0x1b 0x0 count=16 total_ns=16014234 p50_ns=1138683 p99_ns=1565654 max_ns=1565654 ring_total_ns=15994045 ring_p50_ns=1137573
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10502575 p50_ns=611966 p99_ns=941828 max_ns=941828 ring_total_ns=10459167 ring_p50_ns=609226
    stat: K ctl 0x2b 0x3e count=22 total_ns=5587327 p50_ns=15690 p99_ns=4422587 max_ns=4422587 ring_total_ns=5523919 ring_p50_ns=12079
    stat: K gpu 0x27 0x0 count=4 total_ns=4005247 p50_ns=985397 p99_ns=1209252 max_ns=1209252 ring_total_ns=430370 ring_p50_ns=111658
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3609586 p50_ns=416611 p99_ns=730573 max_ns=730573 ring_total_ns=3592296 ring_p50_ns=414391
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3401546 p50_ns=287403 p99_ns=328261 max_ns=328261 ring_total_ns=3375497 ring_p50_ns=284774
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2432933 p50_ns=2432933 p99_ns=2432933 max_ns=2432933 ring_total_ns=2429443 ring_p50_ns=2429443
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=181 ioctls=416 ioctl_us=100640 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=229 ioctls=413 ioctl_us=112729 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=545 ioctls=413 ioctl_us=114640 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=195 ioctls=415 ioctl_us=112765 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=180 ioctls=416 ioctl_us=100215 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=199 ioctls=415 ioctl_us=111835 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=190 ioctls=415 ioctl_us=110573 gpu_holders_before=1
C column=native workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=179 ioctls=416 ioctl_us=99602 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=228 ioctls=413 ioctl_us=109232 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=552 ioctls=413 ioctl_us=114103 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=193 ioctls=415 ioctl_us=113955 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=180 ioctls=416 ioctl_us=100553 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=198 ioctls=415 ioctl_us=109214 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=193 ioctls=415 ioctl_us=112805 gpu_holders_before=1
C column=native workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=179 ioctls=416 ioctl_us=98764 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=225 ioctls=413 ioctl_us=110059 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=542 ioctls=413 ioctl_us=116031 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=193 ioctls=415 ioctl_us=113061 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=183 ioctls=416 ioctl_us=103016 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=193 ioctls=415 ioctl_us=109867 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=189 ioctls=415 ioctl_us=110643 gpu_holders_before=1
C column=native workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=180 ioctls=416 ioctl_us=100386 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=222 ioctls=413 ioctl_us=107683 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=550 ioctls=413 ioctl_us=114343 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=194 ioctls=415 ioctl_us=113340 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=178 ioctls=416 ioctl_us=99224 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=195 ioctls=415 ioctl_us=108532 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=192 ioctls=415 ioctl_us=112258 gpu_holders_before=1

######## scoreboard ########
wall_ms and ioctl_us: median [min-max] over the runs; ok: correct runs / runs
workload    column         ok     wall_ms                ioctls     ioctl_us
nvidia-smi  native         5/5    12 [12-13]             40         1214 [1197-1251]
nvidia-smi  runsc-systrap  5/5    38 [36-39]             37         1699 [1598-1731]
nvidia-smi  runsc-kvm      5/5    129 [127-137]          37         2460 [2455-2609]
nvidia-smi  interposed     5/5    14 [14-15]             38         1726 [1696-1761]
nvidia-smi  passthrough    5/5    12 [12-13]             40         1192 [1165-2018]
nvidia-smi  interposed-spin 5/5    20 [18-21]             38         1472 [1451-1518]
nvidia-smi  interposed-pinned 5/5    14 [14-15]             38         1523 [1473-1558]
cuda_plain  native         5/5    182 [180-183]          414        101277 [100341-102954]
cuda_plain  runsc-systrap  5/5    229 [228-230]          411        110234 [108819-111232]
cuda_plain  runsc-kvm      5/5    513 [509-516]          411        115339 [114760-115969]
cuda_plain  interposed     5/5    195 [192-197]          413        115103 [112856-115869]
cuda_plain  passthrough    5/5    182 [179-183]          414        100367 [98775-102803]
cuda_plain  interposed-spin 5/5    196 [194-210]          413        111459 [110071-118255]
cuda_plain  interposed-pinned 5/5    192 [189-192]          413        111549 [110310-112366]
cuda_uvm    native         5/5    180 [179-181]          416        100386 [98764-100693]
cuda_uvm    runsc-systrap  5/5    226 [222-229]          413        109232 [107683-112729]
cuda_uvm    runsc-kvm      5/5    549 [542-552]          413        114640 [114103-116031]
cuda_uvm    interposed     5/5    194 [193-195]          415        113340 [112765-115382]
cuda_uvm    passthrough    5/5    180 [178-183]          416        100553 [99224-103016]
cuda_uvm    interposed-spin 5/5    198 [193-204]          415        109867 [108532-111835]
cuda_uvm    interposed-pinned 5/5    191 [189-193]          415        110998 [110573-112805]

######## hot ioctl kinds ########
per workload the five kinds with the most native time; p50/p99 in us, median [min-max] over correct and failed runs alike
nvidia-smi:
  ctl 0x29 0x0               native         count=3 3 3 3 3 p50_us=208.0 [205.0-212.1] p99_us=270.8 [267.9-273.8]
  ctl 0x29 0x0               runsc-systrap  count=3 3 3 3 3 p50_us=224.0 [215.2-249.5] p99_us=373.7 [367.3-395.5]
  ctl 0x29 0x0               runsc-kvm      count=3 3 3 3 3 p50_us=231.9 [226.7-254.6] p99_us=379.4 [371.4-388.2]
  ctl 0x29 0x0               interposed     count=3 3 3 3 3 p50_us=218.5 [216.1-222.6] p99_us=384.6 [373.5-407.7]
  ctl 0x29 0x0               passthrough    count=3 3 3 3 3 p50_us=205.5 [204.0-217.3] p99_us=273.5 [264.2-402.1]
  ctl 0x29 0x0               interposed-spin count=3 3 3 3 3 p50_us=201.7 [198.5-210.3] p99_us=374.6 [370.8-386.1]
  ctl 0x29 0x0               interposed-pinned count=3 3 3 3 3 p50_us=204.3 [200.7-206.3] p99_us=378.1 [374.3-386.6]
  ctl 0x2b 0x80              native         count=1 1 1 1 1 p50_us=368.2 [358.7-405.5] p99_us=368.2 [358.7-405.5]
  ctl 0x2b 0x80              runsc-systrap  count=1 1 1 1 1 p50_us=403.4 [388.3-425.1] p99_us=403.4 [388.3-425.1]
  ctl 0x2b 0x80              runsc-kvm      count=1 1 1 1 1 p50_us=475.3 [469.8-491.8] p99_us=475.3 [469.8-491.8]
  ctl 0x2b 0x80              interposed     count=1 1 1 1 1 p50_us=390.8 [379.7-404.2] p99_us=390.8 [379.7-404.2]
  ctl 0x2b 0x80              passthrough    count=1 1 1 1 1 p50_us=358.1 [353.6-368.2] p99_us=358.1 [353.6-368.2]
  ctl 0x2b 0x80              interposed-spin count=1 1 1 1 1 p50_us=374.1 [366.4-386.5] p99_us=374.1 [366.4-386.5]
  ctl 0x2b 0x80              interposed-pinned count=1 1 1 1 1 p50_us=374.1 [371.1-385.6] p99_us=374.1 [371.1-385.6]
  ctl 0x2b 0x2080            native         count=1 1 1 1 1 p50_us=199.6 [186.9-211.5] p99_us=199.6 [186.9-211.5]
  ctl 0x2b 0x2080            runsc-systrap  count=1 1 1 1 1 p50_us=235.7 [225.6-278.3] p99_us=235.7 [225.6-278.3]
  ctl 0x2b 0x2080            runsc-kvm      count=1 1 1 1 1 p50_us=258.6 [248.0-303.2] p99_us=258.6 [248.0-303.2]
  ctl 0x2b 0x2080            interposed     count=1 1 1 1 1 p50_us=224.2 [219.3-232.7] p99_us=224.2 [219.3-232.7]
  ctl 0x2b 0x2080            passthrough    count=1 1 1 1 1 p50_us=186.6 [178.5-884.9] p99_us=186.6 [178.5-884.9]
  ctl 0x2b 0x2080            interposed-spin count=1 1 1 1 1 p50_us=190.2 [180.2-212.3] p99_us=190.2 [180.2-212.3]
  ctl 0x2b 0x2080            interposed-pinned count=1 1 1 1 1 p50_us=194.1 [181.0-207.8] p99_us=194.1 [181.0-207.8]
  uvm 0x30000001 0x0         native         count=1 1 1 1 1 p50_us=43.0 [35.9-69.7] p99_us=43.0 [35.9-69.7]
  uvm 0x30000001 0x0         runsc-systrap  count=1 1 1 1 1 p50_us=49.0 [39.6-61.1] p99_us=49.0 [39.6-61.1]
  uvm 0x30000001 0x0         runsc-kvm      count=1 1 1 1 1 p50_us=62.4 [52.9-75.5] p99_us=62.4 [52.9-75.5]
  uvm 0x30000001 0x0         interposed     count=1 1 1 1 1 p50_us=41.8 [34.8-59.3] p99_us=41.8 [34.8-59.3]
  uvm 0x30000001 0x0         passthrough    count=1 1 1 1 1 p50_us=38.4 [24.6-47.5] p99_us=38.4 [24.6-47.5]
  uvm 0x30000001 0x0         interposed-spin count=1 1 1 1 1 p50_us=27.8 [25.3-39.6] p99_us=27.8 [25.3-39.6]
  uvm 0x30000001 0x0         interposed-pinned count=1 1 1 1 1 p50_us=37.7 [34.2-46.0] p99_us=37.7 [34.2-46.0]
  ctl 0x2a 0x20800406        native         count=2 2 2 2 2 p50_us=13.2 [13.0-14.2] p99_us=13.2 [13.0-14.2]
  ctl 0x2a 0x20800406        runsc-systrap  count=2 2 2 2 2 p50_us=44.2 [28.6-49.3] p99_us=44.2 [28.6-49.3]
  ctl 0x2a 0x20800406        runsc-kvm      count=2 2 2 2 2 p50_us=92.2 [70.3-132.0] p99_us=92.2 [70.3-132.0]
  ctl 0x2a 0x20800406        interposed     count=2 2 2 2 2 p50_us=30.8 [29.4-36.1] p99_us=30.8 [29.4-36.1]
  ctl 0x2a 0x20800406        passthrough    count=2 2 2 2 2 p50_us=13.5 [13.4-15.8] p99_us=13.5 [13.4-15.8]
  ctl 0x2a 0x20800406        interposed-spin count=2 2 2 2 2 p50_us=19.8 [18.1-26.2] p99_us=19.8 [18.1-26.2]
  ctl 0x2a 0x20800406        interposed-pinned count=2 2 2 2 2 p50_us=24.0 [22.2-49.7] p99_us=24.0 [22.2-49.7]
cuda_plain:
  uvm 0x25 0x0               native         count=1 1 1 1 1 p50_us=47961.1 [47073.9-48212.9] p99_us=47961.1 [47073.9-48212.9]
  uvm 0x25 0x0               runsc-systrap  count=1 1 1 1 1 p50_us=47555.0 [46854.0-47819.0] p99_us=47555.0 [46854.0-47819.0]
  uvm 0x25 0x0               runsc-kvm      count=1 1 1 1 1 p50_us=47640.4 [47361.5-48153.7] p99_us=47640.4 [47361.5-48153.7]
  uvm 0x25 0x0               interposed     count=1 1 1 1 1 p50_us=47876.8 [47220.6-48447.1] p99_us=47876.8 [47220.6-48447.1]
  uvm 0x25 0x0               passthrough    count=1 1 1 1 1 p50_us=47487.4 [47039.5-47697.8] p99_us=47487.4 [47039.5-47697.8]
  uvm 0x25 0x0               interposed-spin count=1 1 1 1 1 p50_us=47745.3 [47269.0-50983.9] p99_us=47745.3 [47269.0-50983.9]
  uvm 0x25 0x0               interposed-pinned count=1 1 1 1 1 p50_us=47799.8 [47301.8-47966.5] p99_us=47799.8 [47301.8-47966.5]
  uvm 0x1b 0x0               native         count=16 16 16 16 16 p50_us=967.8 [943.0-975.7] p99_us=1576.4 [1526.7-1611.7]
  uvm 0x1b 0x0               runsc-systrap  count=16 16 16 16 16 p50_us=970.6 [938.3-1124.1] p99_us=1715.8 [1623.5-1739.7]
  uvm 0x1b 0x0               runsc-kvm      count=16 16 16 16 16 p50_us=1130.2 [969.7-1166.7] p99_us=1609.3 [1584.0-1704.8]
  uvm 0x1b 0x0               interposed     count=16 16 16 16 16 p50_us=951.4 [943.1-982.4] p99_us=1721.7 [1611.5-1768.8]
  uvm 0x1b 0x0               passthrough    count=16 16 16 16 16 p50_us=951.2 [940.4-974.0] p99_us=1597.6 [1577.3-1611.7]
  uvm 0x1b 0x0               interposed-spin count=16 16 16 16 16 p50_us=968.8 [951.5-1137.9] p99_us=1708.8 [1665.1-1736.4]
  uvm 0x1b 0x0               interposed-pinned count=16 16 16 16 16 p50_us=970.4 [962.1-978.5] p99_us=1627.0 [1582.5-1645.6]
  ctl 0x2b 0xc96f            native         count=16 16 16 16 16 p50_us=603.5 [594.5-608.2] p99_us=918.2 [905.8-926.0]
  ctl 0x2b 0xc96f            runsc-systrap  count=16 16 16 16 16 p50_us=618.1 [608.8-625.1] p99_us=911.4 [905.1-938.4]
  ctl 0x2b 0xc96f            runsc-kvm      count=16 16 16 16 16 p50_us=618.9 [614.1-657.2] p99_us=930.4 [907.0-975.3]
  ctl 0x2b 0xc96f            interposed     count=16 16 16 16 16 p50_us=627.4 [618.4-643.6] p99_us=910.6 [905.9-930.8]
  ctl 0x2b 0xc96f            passthrough    count=16 16 16 16 16 p50_us=599.8 [596.2-617.8] p99_us=928.2 [902.8-939.5]
  ctl 0x2b 0xc96f            interposed-spin count=16 16 16 16 16 p50_us=604.1 [597.2-610.5] p99_us=908.5 [879.6-967.3]
  ctl 0x2b 0xc96f            interposed-pinned count=16 16 16 16 16 p50_us=609.0 [603.1-614.5] p99_us=923.7 [896.7-939.6]
  ctl 0x2b 0x3e              native         count=22 22 22 22 22 p50_us=5.7 [5.5-6.4] p99_us=4521.4 [4276.7-5304.3]
  ctl 0x2b 0x3e              runsc-systrap  count=22 22 22 22 22 p50_us=14.5 [13.3-16.5] p99_us=4576.1 [4481.9-4850.8]
  ctl 0x2b 0x3e              runsc-kvm      count=22 22 22 22 22 p50_us=24.4 [23.9-30.1] p99_us=4404.0 [3811.3-4815.1]
  ctl 0x2b 0x3e              interposed     count=22 22 22 22 22 p50_us=28.6 [27.5-32.2] p99_us=4822.4 [4228.7-5215.2]
  ctl 0x2b 0x3e              passthrough    count=22 22 22 22 22 p50_us=5.8 [5.6-6.0] p99_us=4591.7 [3919.5-4654.6]
  ctl 0x2b 0x3e              interposed-spin count=22 22 22 22 22 p50_us=13.1 [12.2-14.3] p99_us=5125.4 [4549.7-6261.7]
  ctl 0x2b 0x3e              interposed-pinned count=22 22 22 22 22 p50_us=16.1 [15.4-21.1] p99_us=4529.4 [4456.3-4901.8]
  ctl 0x2a 0x801909          native         count=1 1 1 1 1 p50_us=2507.1 [2459.0-5532.8] p99_us=2507.1 [2459.0-5532.8]
  ctl 0x2a 0x801909          runsc-systrap  count=1 1 1 1 1 p50_us=2697.0 [2529.1-3661.9] p99_us=2697.0 [2529.1-3661.9]
  ctl 0x2a 0x801909          runsc-kvm      count=1 1 1 1 1 p50_us=2583.1 [2443.7-4092.2] p99_us=2583.1 [2443.7-4092.2]
  ctl 0x2a 0x801909          interposed     count=1 1 1 1 1 p50_us=2480.5 [2446.5-3822.8] p99_us=2480.5 [2446.5-3822.8]
  ctl 0x2a 0x801909          passthrough    count=1 1 1 1 1 p50_us=2483.5 [2469.8-3656.2] p99_us=2483.5 [2469.8-3656.2]
  ctl 0x2a 0x801909          interposed-spin count=1 1 1 1 1 p50_us=2466.9 [2421.4-4049.8] p99_us=2466.9 [2421.4-4049.8]
  ctl 0x2a 0x801909          interposed-pinned count=1 1 1 1 1 p50_us=2557.8 [2453.4-3821.3] p99_us=2557.8 [2453.4-3821.3]
cuda_uvm:
  uvm 0x25 0x0               native         count=1 1 1 1 1 p50_us=47357.8 [46739.1-47699.3] p99_us=47357.8 [46739.1-47699.3]
  uvm 0x25 0x0               runsc-systrap  count=1 1 1 1 1 p50_us=47768.6 [47117.9-48020.4] p99_us=47768.6 [47117.9-48020.4]
  uvm 0x25 0x0               runsc-kvm      count=1 1 1 1 1 p50_us=47324.4 [46732.1-47671.2] p99_us=47324.4 [46732.1-47671.2]
  uvm 0x25 0x0               interposed     count=1 1 1 1 1 p50_us=47631.8 [46773.1-47796.2] p99_us=47631.8 [46773.1-47796.2]
  uvm 0x25 0x0               passthrough    count=1 1 1 1 1 p50_us=47482.2 [46763.0-47607.0] p99_us=47482.2 [46763.0-47607.0]
  uvm 0x25 0x0               interposed-spin count=1 1 1 1 1 p50_us=47594.4 [47371.2-49630.2] p99_us=47594.4 [47371.2-49630.2]
  uvm 0x25 0x0               interposed-pinned count=1 1 1 1 1 p50_us=47437.6 [47256.8-47719.7] p99_us=47437.6 [47256.8-47719.7]
  uvm 0x1b 0x0               native         count=16 16 16 16 16 p50_us=956.8 [935.5-972.4] p99_us=1577.6 [1560.4-1586.4]
  uvm 0x1b 0x0               runsc-systrap  count=16 16 16 16 16 p50_us=964.1 [943.4-1101.2] p99_us=1623.6 [1590.1-1636.6]
  uvm 0x1b 0x0               runsc-kvm      count=16 16 16 16 16 p50_us=1133.6 [944.0-1166.5] p99_us=1623.4 [1618.0-1633.5]
  uvm 0x1b 0x0               interposed     count=16 16 16 16 16 p50_us=961.7 [944.5-964.7] p99_us=1655.2 [1589.4-1786.2]
  uvm 0x1b 0x0               passthrough    count=16 16 16 16 16 p50_us=950.9 [931.7-968.8] p99_us=1615.6 [1468.6-1620.0]
  uvm 0x1b 0x0               interposed-spin count=16 16 16 16 16 p50_us=978.8 [942.6-1134.8] p99_us=1607.2 [1547.9-1731.8]
  uvm 0x1b 0x0               interposed-pinned count=16 16 16 16 16 p50_us=985.5 [963.0-1145.4] p99_us=1613.7 [1565.7-1628.1]
  ctl 0x2b 0xc96f            native         count=16 16 16 16 16 p50_us=597.0 [588.6-615.8] p99_us=928.9 [898.1-983.1]
  ctl 0x2b 0xc96f            runsc-systrap  count=16 16 16 16 16 p50_us=611.3 [602.1-619.0] p99_us=926.9 [915.0-958.2]
  ctl 0x2b 0xc96f            runsc-kvm      count=16 16 16 16 16 p50_us=625.2 [617.9-627.8] p99_us=939.8 [910.4-964.5]
  ctl 0x2b 0xc96f            interposed     count=16 16 16 16 16 p50_us=626.7 [608.7-630.0] p99_us=953.1 [906.8-986.7]
  ctl 0x2b 0xc96f            passthrough    count=16 16 16 16 16 p50_us=603.9 [602.7-628.7] p99_us=914.2 [893.5-957.9]
  ctl 0x2b 0xc96f            interposed-spin count=16 16 16 16 16 p50_us=605.9 [601.7-636.5] p99_us=892.9 [889.2-925.6]
  ctl 0x2b 0xc96f            interposed-pinned count=16 16 16 16 16 p50_us=615.1 [612.0-623.9] p99_us=898.7 [886.5-941.8]
  ctl 0x2b 0x3e              native         count=22 22 22 22 22 p50_us=5.7 [5.6-5.8] p99_us=4258.0 [3921.5-4670.3]
  ctl 0x2b 0x3e              runsc-systrap  count=22 22 22 22 22 p50_us=17.5 [14.8-19.3] p99_us=4356.5 [4131.0-5195.4]
  ctl 0x2b 0x3e              runsc-kvm      count=22 22 22 22 22 p50_us=25.9 [24.9-30.6] p99_us=4334.0 [4018.2-5251.9]
  ctl 0x2b 0x3e              interposed     count=22 22 22 22 22 p50_us=30.4 [25.6-32.2] p99_us=4709.6 [4060.9-5247.7]
  ctl 0x2b 0x3e              passthrough    count=22 22 22 22 22 p50_us=5.8 [5.8-5.9] p99_us=4562.9 [4363.0-4745.4]
  ctl 0x2b 0x3e              interposed-spin count=22 22 22 22 22 p50_us=12.8 [12.4-13.1] p99_us=4296.7 [3757.4-4878.9]
  ctl 0x2b 0x3e              interposed-pinned count=22 22 22 22 22 p50_us=15.7 [14.7-17.6] p99_us=4422.6 [4117.6-4817.5]
  ctl 0x2b 0xcec0            native         count=8 8 8 8 8 p50_us=297.4 [295.1-305.4] p99_us=745.7 [737.1-763.2]
  ctl 0x2b 0xcec0            runsc-systrap  count=8 8 8 8 8 p50_us=414.2 [404.1-423.1] p99_us=741.2 [731.0-763.7]
  ctl 0x2b 0xcec0            runsc-kvm      count=8 8 8 8 8 p50_us=412.5 [406.1-420.4] p99_us=779.1 [756.1-788.9]
  ctl 0x2b 0xcec0            interposed     count=8 8 8 8 8 p50_us=403.8 [396.4-433.3] p99_us=744.4 [741.4-753.3]
  ctl 0x2b 0xcec0            passthrough    count=8 8 8 8 8 p50_us=304.0 [279.5-326.7] p99_us=751.1 [740.0-764.5]
  ctl 0x2b 0xcec0            interposed-spin count=8 8 8 8 8 p50_us=418.3 [404.3-424.0] p99_us=731.2 [726.0-753.1]
  ctl 0x2b 0xcec0            interposed-pinned count=8 8 8 8 8 p50_us=416.6 [413.3-427.5] p99_us=737.1 [730.6-782.4]

######## where the interposed column spends more ########
per workload: per ioctl kind, median over runs of its total time, interposed minus native;
the ten largest differences, then the sum over every kind both columns issued
nvidia-smi:        133.5 us  ctl 0x29 0x0               count=3
nvidia-smi:         33.9 us  ctl 0x2a 0x214             count=2
nvidia-smi:         31.7 us  ctl 0x2a 0x20800406        count=2
nvidia-smi:         31.2 us  gpu 0xc9 0x0               count=2
nvidia-smi:         31.2 us  ctl 0x2a 0x202             count=4
nvidia-smi:         24.6 us  ctl 0x2b 0x2080            count=1
nvidia-smi:         22.6 us  ctl 0x2b 0x80              count=1
nvidia-smi:         22.0 us  ctl 0x2b 0x0               count=1
nvidia-smi:         21.1 us  ctl 0x2a 0x2080014a        count=2
nvidia-smi:         19.4 us  uvm 0x4b 0x0               count=1
nvidia-smi:        506.9 us  over 38 calls of the kinds both columns issued
cuda_plain:       3071.9 us  gpu 0x27 0x0               count=4
cuda_plain:       1389.4 us  ctl 0x2b 0xcab5            count=12
cuda_plain:        972.8 us  ctl 0x2b 0x3e              count=22
cuda_plain:        851.4 us  uvm 0x21 0x0               count=28
cuda_plain:        771.0 us  ctl 0x2b 0xcec0            count=8
cuda_plain:        614.4 us  uvm 0x1b 0x0               count=16
cuda_plain:        512.7 us  ctl 0x4e 0x0               count=26
cuda_plain:        469.1 us  ctl 0x2b 0x40              count=18
cuda_plain:        424.9 us  ctl 0x2b 0xc96f            count=16
cuda_plain:        374.7 us  gpu 0x2b 0x79              count=7
cuda_plain:      13546.1 us  over 413 calls of the kinds both columns issued
cuda_uvm:       3158.8 us  gpu 0x27 0x0               count=4
cuda_uvm:       1421.6 us  ctl 0x2b 0xcab5            count=12
cuda_uvm:       1213.6 us  ctl 0x2b 0x3e              count=22
cuda_uvm:        880.6 us  uvm 0x21 0x0               count=27
cuda_uvm:        724.3 us  ctl 0x2b 0xcec0            count=8
cuda_uvm:        561.6 us  uvm 0x1b 0x0               count=16
cuda_uvm:        489.5 us  ctl 0x4e 0x0               count=26
cuda_uvm:        430.7 us  ctl 0x2b 0x40              count=17
cuda_uvm:        390.0 us  gpu 0x2b 0x79              count=7
cuda_uvm:        312.6 us  ctl 0x2b 0xc96f            count=16
cuda_uvm:      13895.3 us  over 415 calls of the kinds both columns issued

######## split of the interposed time ########
per workload and interposed column, summed over the kinds it shares with native (median
over runs per kind), ms: call = in the interposer's hook; ring = of it, ring submission
to completion; driver = the native column's time for the same kinds; proxy = call - ring;
hop = ring - driver (the broker's hop, its staging and the driver call there)
nvidia-smi  interposed         calls=38 call=1.7 ring=1.6 driver=1.2 proxy=0.1 hop=0.4
nvidia-smi  interposed-spin    calls=38 call=1.5 ring=1.4 driver=1.2 proxy=0.1 hop=0.1
nvidia-smi  interposed-pinned  calls=38 call=1.5 ring=1.4 driver=1.2 proxy=0.1 hop=0.2
nvidia-smi  passthrough        calls=39 call=1.2 ring=0.0 driver=1.2 proxy=1.2 hop=-1.2
cuda_plain  interposed         calls=413 call=114.0 ring=109.2 driver=100.5 proxy=4.8 hop=8.8
cuda_plain  interposed-spin    calls=413 call=110.1 ring=105.5 driver=100.5 proxy=4.6 hop=5.1
cuda_plain  interposed-pinned  calls=413 call=110.8 ring=106.3 driver=100.5 proxy=4.5 hop=5.8
cuda_plain  passthrough        calls=412 call=100.6 ring=0.0 driver=100.4 proxy=100.6 hop=-100.4
cuda_uvm    interposed         calls=415 call=113.3 ring=108.6 driver=99.4 proxy=4.7 hop=9.2
cuda_uvm    interposed-spin    calls=415 call=109.2 ring=104.5 driver=99.4 proxy=4.8 hop=5.1
cuda_uvm    interposed-pinned  calls=415 call=110.6 ring=106.0 driver=99.4 proxy=4.6 hop=6.6
cuda_uvm    passthrough        calls=414 call=100.5 ring=0.0 driver=99.4 proxy=100.5 hop=-99.4

######## summary ########
cargo build nv_interpose + broker + nv_trace_audit: exit=0
layout tables: exit=0
cc nvtrace.c: exit=0
nvcc cuda_plain.cu: exit=0
nvcc cuda_uvm.cu: exit=0
native_gpu_scoreboard.sh: every cell correct
```

## Scoreboard with a PyTorch row

Command, one from a clean checkout on the NVIDIA host:
`SCOREBOARD_RUNS=5 TORCH_PYTHON=<venv>/bin/python NVIDIA_USERSPACE_ROOT=<dir> crates/rvisor-warden-gpu/tools/native_gpu_scoreboard.sh`.
Commit `8d6ff9c`, release profile, rustc 1.100.0, `runsc release-20261123.2`; the machine of
the sections above; the venv holds torch 2.11.0+cu128 (CUDA runtime 12.8), nothing installed
system-wide. Exit status 0, every cell correct, 5 runs per cell, adapter held open,
`gpu_holders_before=1` on every cell. The workload is `tools/native_gpu_probe/torch_work.py`
(300 matmuls, a convolution net's forward pass, a 4-thread pool on per-thread streams, each
checked against the CPU), the first multi-threaded Python program through the interposer.

`torch_work`, median [min-max] over 5 runs: wall ms native 1004 [999-1009], `runsc-systrap`
1563 [1539-1585], `runsc-kvm` 4229 [4210-4249], interposed 1043 [1039-1057]. As in the
sections above, the `runsc` wall times include `sudo -n` and sandbox creation/teardown while
interposed measures only the GPU proxy/broker path on the host kernel. Device ioctls:
native 899 calls, 115.8 ms; `runsc-systrap` 899 calls, 137.4 ms; interposed 902 calls,
152.4 ms. Per kind (section "where the interposed column spends more"), +36.0 ms over native,
of which 8.2 ms is `NV_ESC_RM_ALLOC_MEMORY`: the OS-descriptor stand-in copies seven ranges
here (`X standin ... total_ns=9216123`), a cost rvisor does not have; the rest is spread over
the calls as in the CUDA programs.

What it decides: PyTorch runs correctly through `NvidiaProxy` and the broker with no denial
beyond `NV_ESC_NUMA_INFO` (refused on purpose); its wall-time cost over native is 39 ms (4 %,
ranges disjoint), against 559 ms under `runsc --nvproxy` on systrap and 3225 ms on kvm. The
split of the per-call cost is in the section above; this run does not repeat it.

Raw output (the cargo build's unused-workspace-dependency warnings removed):

```text
######## native_gpu_scoreboard.sh ########
date_utc: 2026-11-29T22:44:35Z
commit: 8d6ff9c864705662e3b9335d6ce54d2db65f2fc2
kernel: Linux 6.8.0-59-generic x86_64
PRETTY_NAME="Ubuntu 22.04.5 LTS"
CPU(s):                               15
Model name:                           AMD Ryzen 7 9700X 8-Core Processor
MemTotal:       49524080 kB
rustc 1.100.0 (0ef1bc386 2026-11-09)
runs per cell: 5

######## driver and userspace ########
loaded module: 580.95.05
installed userspace: 580.178.04
userspace used: 580.95.05 (unpacked under $NVIDIA_USERSPACE_ROOT, selected by LD_LIBRARY_PATH)
Cuda compilation tools, release 13.0, V13.0.88
Build cuda_13.0.r13.0/compiler.36424714_0
runsc version release-20261123.2
spec: 1.2.1
/dev/kvm: present

######## build ########
--- cargo build nv_interpose + broker + nv_trace_audit
$ cargo build --quiet --release --manifest-path ./Cargo.toml -p rvisor-warden-gpuio --example nv_interpose --bin rvisor-warden-gpuio -p rvisor-warden-gpu --example nv_trace_audit
--- cargo build nv_interpose + broker + nv_trace_audit: exit=0 wall_ms=1636
--- layout tables
$ sh -c "$0" --driver "$1" --shim-tables > "$2" $TARGET/release/examples/nv_trace_audit 580.95.05 $WORK/nvtrace_tables.h
--- layout tables: exit=0 wall_ms=1
--- cc nvtrace.c
$ cc -O2 -fPIC -shared -pthread -DNVT_TABLES="nvtrace_tables.h" -I$WORK -o $WORK/libnvtrace.so ./crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c -ldl
--- cc nvtrace.c: exit=0 wall_ms=203
--- nvcc cuda_plain.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_plain ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_plain.cu
--- nvcc cuda_plain.cu: exit=0 wall_ms=419
--- nvcc cuda_uvm.cu
$ /usr/local/cuda/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=364
--- torch check
$ env LD_LIBRARY_PATH=$WORK/nvlib:/usr/local/cuda/lib64 $TORCH_PYTHON -B -W ignore -c import torch, sys; print("torch", torch.__version__, "cuda runtime", torch.version.cuda); sys.exit(not torch.cuda.is_available())
torch 2.11.0+cu128 cuda runtime 12.8
--- torch check: exit=0 wall_ms=1878

######## cells ########
columns: native = the program on the host kernel (with the statistics shim preloaded);
  runsc-<platform> = runsc --nvproxy on that platform (shim preloaded inside the sandbox);
  interposed = the program on the host kernel with nv_interpose preloaded: every /dev/nvidia*
  call through NvidiaProxy and a broker child. Not a sandbox; no rvisor kernel, no trap cost.
adapter: held open by the script for the whole run (gpu_holders_before counts that descriptor)
C column=native workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1260 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=native ioctls=40 ioctl_ns=1260099 samples=40 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=473489 p50_ns=199079 p99_ns=263740 max_ns=263740
    stat: K ctl 0x2b 0x80 count=1 total_ns=402990 p50_ns=402990 p99_ns=402990 max_ns=402990
    stat: K ctl 0x2b 0x2080 count=1 total_ns=187380 p50_ns=187380 p99_ns=187380 max_ns=187380
    stat: K uvm 0x30000001 0x0 count=1 total_ns=89449 p50_ns=89449 p99_ns=89449 max_ns=89449
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=25380 p50_ns=13570 p99_ns=13570 max_ns=13570
    stat: K ctl 0x2b 0x0 count=1 total_ns=17060 p50_ns=17060 p99_ns=17060 max_ns=17060
    stat: K ctl 0x2a 0x202 count=4 total_ns=7400 p50_ns=1760 p99_ns=3030 max_ns=3030
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=7320 p50_ns=4080 p99_ns=4080 max_ns=4080
C column=runsc-systrap workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=37 ioctls=37 ioctl_us=1637 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=differs
    stat: nvstat 1 pid=N mode=native ioctls=37 ioctl_ns=1637806 samples=37 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=604879 p50_ns=219120 p99_ns=372909 max_ns=372909
    stat: K ctl 0x2b 0x80 count=1 total_ns=401949 p50_ns=401949 p99_ns=401949 max_ns=401949
    stat: K ctl 0x2b 0x2080 count=1 total_ns=236989 p50_ns=236989 p99_ns=236989 max_ns=236989
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=56360 p50_ns=39230 p99_ns=39230 max_ns=39230
    stat: K uvm 0x30000001 0x0 count=1 total_ns=50839 p50_ns=50839 p99_ns=50839 max_ns=50839
    stat: K ctl 0x2b 0x0 count=1 total_ns=47120 p50_ns=47120 p99_ns=47120 max_ns=47120
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=32569 p50_ns=16619 p99_ns=16619 max_ns=16619
    stat: K ctl 0x2a 0x202 count=4 total_ns=22180 p50_ns=4350 p99_ns=9600 max_ns=9600
C column=runsc-kvm workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=124 ioctls=37 ioctl_us=2280 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=differs
    stat: nvstat 1 pid=N mode=native ioctls=37 ioctl_ns=2280910 samples=37 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=621927 p50_ns=225218 p99_ns=374800 max_ns=374800
    stat: K ctl 0x2b 0x80 count=1 total_ns=468169 p50_ns=468169 p99_ns=468169 max_ns=468169
    stat: K ctl 0x2b 0x2080 count=1 total_ns=272620 p50_ns=272620 p99_ns=272620 max_ns=272620
    stat: K ctl 0x2b 0x0 count=1 total_ns=115940 p50_ns=115940 p99_ns=115940 max_ns=115940
    stat: K ctl 0x2a 0x214 count=2 total_ns=100660 p50_ns=87790 p99_ns=87790 max_ns=87790
    stat: K ctl 0x2a 0x202 count=4 total_ns=82702 p50_ns=13011 p99_ns=45101 max_ns=45101
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=79449 p50_ns=54000 p99_ns=54000 max_ns=54000
    stat: K ctl 0xd2 0x0 count=1 total_ns=74750 p50_ns=74750 p99_ns=74750 max_ns=74750
C column=interposed workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1729 gpu_holders_before=1
    out: 0, NVIDIA GeForce RTX 5090, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=38 ioctl_ns=1729766
    stat: X copy count=145 total_ns=46580
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=76260
    stat: X broker_start count=1 total_ns=1321807
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=618338 p50_ns=221459 p99_ns=372399 max_ns=372399 ring_total_ns=608938 ring_p50_ns=215759
    stat: K ctl 0x2b 0x80 count=1 total_ns=405299 p50_ns=405299 p99_ns=405299 max_ns=405299 ring_total_ns=400259 ring_p50_ns=400259
    stat: K ctl 0x2b 0x2080 count=1 total_ns=225809 p50_ns=225809 p99_ns=225809 max_ns=225809 ring_total_ns=223229 ring_p50_ns=223229
    stat: K ctl 0x2b 0x0 count=1 total_ns=46290 p50_ns=46290 p99_ns=46290 max_ns=46290 ring_total_ns=39550 ring_p50_ns=39550
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=45850 p50_ns=25680 p99_ns=25680 max_ns=25680 ring_total_ns=42190 ring_p50_ns=23950
    stat: K ctl 0x2a 0x214 count=2 total_ns=43460 p50_ns=28020 p99_ns=28020 max_ns=28020 ring_total_ns=30950 ring_p50_ns=18950
    stat: K uvm 0x30000001 0x0 count=1 total_ns=38720 p50_ns=38720 p99_ns=38720 max_ns=38720 ring_total_ns=35410 ring_p50_ns=35410
    stat: K uvm 0x4b 0x0 count=1 total_ns=30330 p50_ns=30330 p99_ns=30330 max_ns=30330 ring_total_ns=23780 ring_p50_ns=23780
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=13 ioctls=40 ioctl_us=1240 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=37 ioctls=37 ioctl_us=1632 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=130 ioctls=37 ioctl_us=2386 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1732 gpu_holders_before=1
C column=native workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1289 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=37 ioctls=37 ioctl_us=1681 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=138 ioctls=37 ioctl_us=2287 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=15 ioctls=38 ioctl_us=1751 gpu_holders_before=1
C column=native workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1164 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=38 ioctls=37 ioctl_us=1636 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=134 ioctls=37 ioctl_us=2387 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1741 gpu_holders_before=1
C column=native workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=12 ioctls=40 ioctl_us=1311 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=36 ioctls=37 ioctl_us=1644 gpu_holders_before=1
C column=runsc-kvm workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=128 ioctls=37 ioctl_us=2412 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=14 ioctls=38 ioctl_us=1738 gpu_holders_before=1
C column=native workload=cuda_plain run=1 exit=0 correct=yes wall_ms=182 ioctls=414 ioctl_us=101087 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=414 ioctl_ns=101087762 samples=414 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47836768 p50_ns=47836768 p99_ns=47836768 max_ns=47836768
    stat: K uvm 0x1b 0x0 count=16 total_ns=14125004 p50_ns=945338 p99_ns=1510498 max_ns=1510498
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10227639 p50_ns=594389 p99_ns=903828 max_ns=903828
    stat: K ctl 0x2b 0x3e count=22 total_ns=5572931 p50_ns=5570 p99_ns=4592222 max_ns=4592222
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=2814556 p50_ns=298820 p99_ns=727988 max_ns=727988
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2552354 p50_ns=2552354 p99_ns=2552354 max_ns=2552354
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2043295 p50_ns=657678 p99_ns=745239 max_ns=745239
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=1943706 p50_ns=1943706 p99_ns=1943706 max_ns=1943706
C column=runsc-systrap workload=cuda_plain run=1 exit=0 correct=yes wall_ms=229 ioctls=411 ioctl_us=110726 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=411 ioctl_ns=110726450 samples=411 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47627209 p50_ns=47627209 p99_ns=47627209 max_ns=47627209
    stat: K uvm 0x1b 0x0 count=16 total_ns=15407362 p50_ns=946098 p99_ns=1621557 max_ns=1621557
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10368207 p50_ns=601519 p99_ns=897979 max_ns=897979
    stat: K ctl 0x2b 0x3e count=22 total_ns=5862709 p50_ns=12680 p99_ns=4607122 max_ns=4607122
    stat: K ctl 0x2a 0x801909 count=1 total_ns=4163942 p50_ns=4163942 p99_ns=4163942 max_ns=4163942
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3557871 p50_ns=402379 p99_ns=757878 max_ns=757878
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3201536 p50_ns=263090 p99_ns=311169 max_ns=311169
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2373795 p50_ns=816928 p99_ns=850258 max_ns=850258
C column=runsc-kvm workload=cuda_plain run=1 exit=0 correct=yes wall_ms=511 ioctls=411 ioctl_us=114000 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=411 ioctl_ns=114000656 samples=411 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=46912511 p50_ns=46912511 p99_ns=46912511 max_ns=46912511
    stat: K uvm 0x1b 0x0 count=16 total_ns=15733903 p50_ns=1145727 p99_ns=1772667 max_ns=1772667
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10787697 p50_ns=624439 p99_ns=929309 max_ns=929309
    stat: K ctl 0x2b 0x3e count=22 total_ns=5727210 p50_ns=23310 p99_ns=4255792 max_ns=4255792
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3610359 p50_ns=417088 p99_ns=755458 max_ns=755458
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3205114 p50_ns=274790 p99_ns=342969 max_ns=342969
    stat: K uvm 0x21 0x0 count=28 total_ns=2757783 p50_ns=76551 p99_ns=405038 max_ns=405038
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2549925 p50_ns=2549925 p99_ns=2549925 max_ns=2549925
C column=interposed workload=cuda_plain run=1 exit=0 correct=yes wall_ms=196 ioctls=413 ioctl_us=113771 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=413 ioctl_ns=113771248
    stat: X copy count=1670 total_ns=500495
    stat: X mmap count=27 total_ns=990410
    stat: X open count=41 total_ns=696731
    stat: X broker_start count=1 total_ns=1010688
    stat: X standin count=4 total_ns=3211982
    stat: K uvm 0x25 0x0 count=1 total_ns=47922617 p50_ns=47922617 p99_ns=47922617 max_ns=47922617 ring_total_ns=47908427 ring_p50_ns=47908427
    stat: K uvm 0x1b 0x0 count=16 total_ns=14444064 p50_ns=973779 p99_ns=1626137 max_ns=1626137 ring_total_ns=14418444 ring_p50_ns=972579
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10824611 p50_ns=627009 p99_ns=947367 max_ns=947367 ring_total_ns=10772951 ring_p50_ns=624679
    stat: K ctl 0x2b 0x3e count=22 total_ns=6327058 p50_ns=30950 p99_ns=4506582 max_ns=4506582 ring_total_ns=6255950 ring_p50_ns=28550
    stat: K gpu 0x27 0x0 count=4 total_ns=4100882 p50_ns=1040908 p99_ns=1096938 max_ns=1096938 ring_total_ns=756429 ring_p50_ns=248700
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3609553 p50_ns=414789 p99_ns=736048 max_ns=736048 ring_total_ns=3590493 ring_p50_ns=412429
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3356309 p50_ns=273359 p99_ns=363090 max_ns=363090 ring_total_ns=3327431 ring_p50_ns=269119
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2506765 p50_ns=2506765 p99_ns=2506765 max_ns=2506765 ring_total_ns=2503035 ring_p50_ns=2503035
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_plain run=2 exit=0 correct=yes wall_ms=183 ioctls=414 ioctl_us=102265 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=2 exit=0 correct=yes wall_ms=233 ioctls=411 ioctl_us=111906 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=2 exit=0 correct=yes wall_ms=517 ioctls=411 ioctl_us=117922 gpu_holders_before=1
C column=interposed workload=cuda_plain run=2 exit=0 correct=yes wall_ms=199 ioctls=413 ioctl_us=115363 gpu_holders_before=1
C column=native workload=cuda_plain run=3 exit=0 correct=yes wall_ms=183 ioctls=414 ioctl_us=102845 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=3 exit=0 correct=yes wall_ms=230 ioctls=411 ioctl_us=110132 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=3 exit=0 correct=yes wall_ms=512 ioctls=411 ioctl_us=114939 gpu_holders_before=1
C column=interposed workload=cuda_plain run=3 exit=0 correct=yes wall_ms=193 ioctls=413 ioctl_us=113496 gpu_holders_before=1
C column=native workload=cuda_plain run=4 exit=0 correct=yes wall_ms=180 ioctls=414 ioctl_us=100340 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=4 exit=0 correct=yes wall_ms=229 ioctls=411 ioctl_us=108885 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=4 exit=0 correct=yes wall_ms=512 ioctls=411 ioctl_us=113708 gpu_holders_before=1
C column=interposed workload=cuda_plain run=4 exit=0 correct=yes wall_ms=194 ioctls=413 ioctl_us=113647 gpu_holders_before=1
C column=native workload=cuda_plain run=5 exit=0 correct=yes wall_ms=180 ioctls=414 ioctl_us=99970 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=5 exit=0 correct=yes wall_ms=228 ioctls=411 ioctl_us=108840 gpu_holders_before=1
C column=runsc-kvm workload=cuda_plain run=5 exit=0 correct=yes wall_ms=516 ioctls=411 ioctl_us=114472 gpu_holders_before=1
C column=interposed workload=cuda_plain run=5 exit=0 correct=yes wall_ms=195 ioctls=413 ioctl_us=114118 gpu_holders_before=1
C column=native workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=181 ioctls=416 ioctl_us=101031 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=native ioctls=416 ioctl_ns=101031323 samples=416 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47380599 p50_ns=47380599 p99_ns=47380599 max_ns=47380599
    stat: K uvm 0x1b 0x0 count=16 total_ns=14137583 p50_ns=948558 p99_ns=1593477 max_ns=1593477
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10161990 p50_ns=592779 p99_ns=895668 max_ns=895668
    stat: K ctl 0x2b 0x3e count=22 total_ns=5440440 p50_ns=6110 p99_ns=4569682 max_ns=4569682
    stat: K ctl 0x2a 0x801909 count=1 total_ns=3883892 p50_ns=3883892 p99_ns=3883892 max_ns=3883892
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=2840393 p50_ns=300178 p99_ns=759369 max_ns=759369
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2011597 p50_ns=659079 p99_ns=718649 max_ns=718649
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=1934338 p50_ns=156840 p99_ns=206770 max_ns=206770
C column=runsc-systrap workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=228 ioctls=413 ioctl_us=109320 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=native ioctls=413 ioctl_ns=109320948 samples=413 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47881739 p50_ns=47881739 p99_ns=47881739 max_ns=47881739
    stat: K uvm 0x1b 0x0 count=16 total_ns=15184939 p50_ns=1006168 p99_ns=1620337 max_ns=1620337
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10500478 p50_ns=609160 p99_ns=915118 max_ns=915118
    stat: K ctl 0x2b 0x3e count=22 total_ns=5744973 p50_ns=12450 p99_ns=4398992 max_ns=4398992
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3491992 p50_ns=396129 p99_ns=730408 max_ns=730408
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3219954 p50_ns=258560 p99_ns=322779 max_ns=322779
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2518444 p50_ns=2518444 p99_ns=2518444 max_ns=2518444
    stat: K ctl 0x2b 0xa06c count=3 total_ns=2432364 p50_ns=835288 p99_ns=919398 max_ns=919398
C column=runsc-kvm workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=554 ioctls=413 ioctl_us=115734 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=native ioctls=413 ioctl_ns=115734124 samples=413 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47682459 p50_ns=47682459 p99_ns=47682459 max_ns=47682459
    stat: K uvm 0x1b 0x0 count=16 total_ns=15795048 p50_ns=1137788 p99_ns=1631647 max_ns=1631647
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10795731 p50_ns=611410 p99_ns=949289 max_ns=949289
    stat: K ctl 0x2b 0x3e count=22 total_ns=5567919 p50_ns=25300 p99_ns=4183892 max_ns=4183892
    stat: K ctl 0x2a 0x801909 count=1 total_ns=4079043 p50_ns=4079043 p99_ns=4079043 max_ns=4079043
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3606591 p50_ns=408599 p99_ns=782468 max_ns=782468
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3180476 p50_ns=259780 p99_ns=322079 max_ns=322079
    stat: K uvm 0x21 0x0 count=27 total_ns=2611033 p50_ns=72181 p99_ns=410320 max_ns=410320
C column=interposed workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=191 ioctls=415 ioctl_us=112587 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA GeForce RTX 5090" sm_120
    stat: nvstat 1 pid=N mode=interposed ioctls=415 ioctl_ns=112587561
    stat: X copy count=1671 total_ns=475852
    stat: X mmap count=28 total_ns=1088937
    stat: X open count=41 total_ns=774472
    stat: X broker_start count=1 total_ns=905909
    stat: X standin count=4 total_ns=3462753
    stat: K uvm 0x25 0x0 count=1 total_ns=47594408 p50_ns=47594408 p99_ns=47594408 max_ns=47594408 ring_total_ns=47585108 ring_p50_ns=47585108
    stat: K uvm 0x1b 0x0 count=16 total_ns=14011354 p50_ns=963887 p99_ns=1610756 max_ns=1610756 ring_total_ns=13990664 ring_p50_ns=962697
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10662316 p50_ns=625488 p99_ns=924808 max_ns=924808 ring_total_ns=10607325 ring_p50_ns=621079
    stat: K ctl 0x2b 0x3e count=22 total_ns=6737438 p50_ns=27929 p99_ns=4847041 max_ns=4847041 ring_total_ns=6664958 ring_p50_ns=25539
    stat: K gpu 0x27 0x0 count=4 total_ns=4253362 p50_ns=1009408 p99_ns=1290988 max_ns=1290988 ring_total_ns=668398 ring_p50_ns=191469
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=3617203 p50_ns=411980 p99_ns=769438 max_ns=769438 ring_total_ns=3599383 ring_p50_ns=409770
    stat: K ctl 0x2b 0xcab5 count=12 total_ns=3316113 p50_ns=278739 p99_ns=326399 max_ns=326399 ring_total_ns=3286033 ring_p50_ns=276279
    stat: K ctl 0x2a 0x801909 count=1 total_ns=2428255 p50_ns=2428255 p99_ns=2428255 max_ns=2428255 ring_total_ns=2425425 ring_p50_ns=2425425
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=182 ioctls=416 ioctl_us=101816 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=226 ioctls=413 ioctl_us=111055 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=550 ioctls=413 ioctl_us=113709 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=195 ioctls=415 ioctl_us=114692 gpu_holders_before=1
C column=native workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=180 ioctls=416 ioctl_us=100396 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=224 ioctls=413 ioctl_us=108556 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=551 ioctls=413 ioctl_us=116087 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=191 ioctls=415 ioctl_us=113306 gpu_holders_before=1
C column=native workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=180 ioctls=416 ioctl_us=99874 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=225 ioctls=413 ioctl_us=108932 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=542 ioctls=413 ioctl_us=113180 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=192 ioctls=415 ioctl_us=114727 gpu_holders_before=1
C column=native workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=181 ioctls=416 ioctl_us=101682 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=227 ioctls=413 ioctl_us=110904 gpu_holders_before=1
C column=runsc-kvm workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=546 ioctls=413 ioctl_us=116796 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=194 ioctls=415 ioctl_us=114491 gpu_holders_before=1
C column=native workload=torch_work run=1 exit=0 correct=yes wall_ms=1009 ioctls=899 ioctl_us=117019 gpu_holders_before=1
    out: torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.21e-06 conv_maxrel=1.18e-07 threads_maxrel=4.70e-07 torch=2.11.0+cu128 cuda_runtime=12.8 device="NVIDIA GeForce RTX 5090"
    stat: nvstat 1 pid=N mode=native ioctls=899 ioctl_ns=117019226 samples=899 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=47942439 p50_ns=47942439 p99_ns=47942439 max_ns=47942439
    stat: K uvm 0x1b 0x0 count=16 total_ns=14328715 p50_ns=973418 p99_ns=1563738 max_ns=1563738
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10302764 p50_ns=602139 p99_ns=898509 max_ns=898509
    stat: K ctl 0x2b 0x3e count=22 total_ns=5524940 p50_ns=5600 p99_ns=4662822 max_ns=4662822
    stat: K ctl 0x2a 0x801909 count=1 total_ns=4081892 p50_ns=4081892 p99_ns=4081892 max_ns=4081892
    stat: K uvm 0x21 0x0 count=90 total_ns=2911221 p50_ns=13771 p99_ns=666799 max_ns=666799
    stat: K ctl 0x2b 0xcec0 count=8 total_ns=2762072 p50_ns=289028 p99_ns=735118 max_ns=735118
    stat: K ctl 0x2a 0x20809064 count=22 total_ns=2660091 p50_ns=82751 p99_ns=298100 max_ns=298100
C column=runsc-systrap workload=torch_work run=1 exit=0 correct=yes wall_ms=1565 ioctls=899 ioctl_us=137351 gpu_holders_before=1
    out: torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.21e-06 conv_maxrel=1.18e-07 threads_maxrel=4.70e-07 torch=2.11.0+cu128 cuda_runtime=12.8 device="NVIDIA GeForce RTX 5090"
    stat: nvstat 1 pid=N mode=native ioctls=899 ioctl_ns=137351746 samples=899 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=48011789 p50_ns=48011789 p99_ns=48011789 max_ns=48011789
    stat: K uvm 0x1b 0x0 count=16 total_ns=15797199 p50_ns=1087517 p99_ns=1630428 max_ns=1630428
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10689368 p50_ns=620840 p99_ns=938188 max_ns=938188
    stat: K ctl 0x2b 0x3e count=22 total_ns=5413582 p50_ns=14650 p99_ns=4098203 max_ns=4098203
    stat: K uvm 0x21 0x0 count=92 total_ns=5026258 p50_ns=29760 p99_ns=829928 max_ns=829928
    stat: K ctl 0x2a 0x2080a026 count=22 total_ns=4855831 p50_ns=219899 p99_ns=260280 max_ns=260280
    stat: K ctl 0x2a 0x20809064 count=22 total_ns=4356042 p50_ns=189009 p99_ns=319469 max_ns=319469
    stat: K ctl 0x2a 0x20809001 count=22 total_ns=4193253 p50_ns=190299 p99_ns=212300 max_ns=212300
C column=runsc-kvm workload=torch_work run=1 exit=0 correct=yes wall_ms=4249 ioctls=899 ioctl_us=230656 gpu_holders_before=1
    out: torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.21e-06 conv_maxrel=1.18e-07 threads_maxrel=4.70e-07 torch=2.11.0+cu128 cuda_runtime=12.8 device="NVIDIA GeForce RTX 5090"
    stat: nvstat 1 pid=N mode=native ioctls=899 ioctl_ns=230656397 samples=899 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=106039314 p50_ns=106039314 p99_ns=106039314 max_ns=106039314
    stat: K uvm 0x1b 0x0 count=16 total_ns=14999240 p50_ns=967859 p99_ns=1630807 max_ns=1630807
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10684621 p50_ns=611680 p99_ns=920578 max_ns=920578
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=7508095 p50_ns=7508095 p99_ns=7508095 max_ns=7508095
    stat: K uvm 0x21 0x0 count=92 total_ns=7125973 p50_ns=52939 p99_ns=628929 max_ns=628929
    stat: K ctl 0x2a 0x2080a026 count=22 total_ns=6955751 p50_ns=231290 p99_ns=1120529 max_ns=1120529
    stat: K ctl 0x2a 0x20809064 count=22 total_ns=6649665 p50_ns=198459 p99_ns=1172538 max_ns=1172538
    stat: K ctl 0x2b 0x40 count=79 total_ns=6370387 p50_ns=23901 p99_ns=3307523 max_ns=3307523
C column=interposed workload=torch_work run=1 exit=0 correct=yes wall_ms=1056 ioctls=902 ioctl_us=152707 gpu_holders_before=1
    out: torch_work: OK matmuls=300 threads=4 matmul_maxrel=1.21e-06 conv_maxrel=1.18e-07 threads_maxrel=4.70e-07 torch=2.11.0+cu128 cuda_runtime=12.8 device="NVIDIA GeForce RTX 5090"
    stat: nvstat 1 pid=N mode=interposed ioctls=902 ioctl_ns=152707024
    stat: X copy count=3257 total_ns=1126640
    stat: X mmap count=27 total_ns=1108217
    stat: X open count=47 total_ns=899247
    stat: X broker_start count=1 total_ns=1738437
    stat: X standin count=7 total_ns=9216123
    stat: K uvm 0x25 0x0 count=1 total_ns=48493629 p50_ns=48493629 p99_ns=48493629 max_ns=48493629 ring_total_ns=48482368 ring_p50_ns=48482368
    stat: K uvm 0x1b 0x0 count=16 total_ns=14349843 p50_ns=958878 p99_ns=1597127 max_ns=1597127 ring_total_ns=14325453 ring_p50_ns=957758
    stat: K gpu 0x27 0x0 count=7 total_ns=11117928 p50_ns=1183968 p99_ns=4122942 max_ns=4122942 ring_total_ns=1619297 ring_p50_ns=126719
    stat: K ctl 0x2b 0xc96f count=16 total_ns=10733388 p50_ns=641619 p99_ns=929747 max_ns=929747 ring_total_ns=10684489 ring_p50_ns=637149
    stat: K ctl 0x2b 0x3e count=22 total_ns=6385419 p50_ns=30179 p99_ns=4817221 max_ns=4817221 ring_total_ns=6313289 ring_p50_ns=27020
    stat: K uvm 0x21 0x0 count=92 total_ns=5607942 p50_ns=40670 p99_ns=621090 max_ns=621090 ring_total_ns=4772504 ring_p50_ns=32429
    stat: K ctl 0x2a 0x20809064 count=22 total_ns=4009341 p50_ns=187430 p99_ns=308000 max_ns=308000 ring_total_ns=3959741 ring_p50_ns=185439
    stat: K ctl 0x2a 0x2080a026 count=22 total_ns=3709468 p50_ns=157479 p99_ns=292320 max_ns=292320 ring_total_ns=3657580 ring_p50_ns=155279
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap1: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=torch_work run=2 exit=0 correct=yes wall_ms=1004 ioctls=902 ioctl_us=118364 gpu_holders_before=1
C column=runsc-systrap workload=torch_work run=2 exit=0 correct=yes wall_ms=1563 ioctls=899 ioctl_us=136891 gpu_holders_before=1
C column=runsc-kvm workload=torch_work run=2 exit=0 correct=yes wall_ms=4235 ioctls=899 ioctl_us=224900 gpu_holders_before=1
C column=interposed workload=torch_work run=2 exit=0 correct=yes wall_ms=1039 ioctls=902 ioctl_us=151354 gpu_holders_before=1
C column=native workload=torch_work run=3 exit=0 correct=yes wall_ms=999 ioctls=899 ioctl_us=115447 gpu_holders_before=1
C column=runsc-systrap workload=torch_work run=3 exit=0 correct=yes wall_ms=1585 ioctls=899 ioctl_us=138271 gpu_holders_before=1
C column=runsc-kvm workload=torch_work run=3 exit=0 correct=yes wall_ms=4223 ioctls=899 ioctl_us=223151 gpu_holders_before=1
C column=interposed workload=torch_work run=3 exit=0 correct=yes wall_ms=1043 ioctls=902 ioctl_us=152443 gpu_holders_before=1
C column=native workload=torch_work run=4 exit=0 correct=yes wall_ms=999 ioctls=902 ioctl_us=115760 gpu_holders_before=1
C column=runsc-systrap workload=torch_work run=4 exit=0 correct=yes wall_ms=1549 ioctls=899 ioctl_us=137738 gpu_holders_before=1
C column=runsc-kvm workload=torch_work run=4 exit=0 correct=yes wall_ms=4210 ioctls=899 ioctl_us=221459 gpu_holders_before=1
C column=interposed workload=torch_work run=4 exit=0 correct=yes wall_ms=1039 ioctls=902 ioctl_us=152915 gpu_holders_before=1
C column=native workload=torch_work run=5 exit=0 correct=yes wall_ms=1005 ioctls=899 ioctl_us=115501 gpu_holders_before=1
C column=runsc-systrap workload=torch_work run=5 exit=0 correct=yes wall_ms=1539 ioctls=899 ioctl_us=136960 gpu_holders_before=1
C column=runsc-kvm workload=torch_work run=5 exit=0 correct=yes wall_ms=4229 ioctls=899 ioctl_us=220810 gpu_holders_before=1
C column=interposed workload=torch_work run=5 exit=0 correct=yes wall_ms=1057 ioctls=902 ioctl_us=151899 gpu_holders_before=1

######## scoreboard ########
wall_ms and ioctl_us: median [min-max] over the runs; ok: correct runs / runs
workload    column         ok     wall_ms                ioctls     ioctl_us
nvidia-smi  native         5/5    12 [12-13]             40         1260 [1164-1311]
nvidia-smi  runsc-systrap  5/5    37 [36-38]             37         1637 [1632-1681]
nvidia-smi  runsc-kvm      5/5    130 [124-138]          37         2386 [2280-2412]
nvidia-smi  interposed     5/5    14 [14-15]             38         1738 [1729-1751]
cuda_plain  native         5/5    182 [180-183]          414        101087 [99970-102845]
cuda_plain  runsc-systrap  5/5    229 [228-233]          411        110132 [108840-111906]
cuda_plain  runsc-kvm      5/5    512 [511-517]          411        114472 [113708-117922]
cuda_plain  interposed     5/5    195 [193-199]          413        113771 [113496-115363]
cuda_uvm    native         5/5    181 [180-182]          416        101031 [99874-101816]
cuda_uvm    runsc-systrap  5/5    226 [224-228]          413        109320 [108556-111055]
cuda_uvm    runsc-kvm      5/5    550 [542-554]          413        115734 [113180-116796]
cuda_uvm    interposed     5/5    192 [191-195]          415        114491 [112587-114727]
torch_work  native         5/5    1004 [999-1009]        899        115760 [115447-118364]
torch_work  runsc-systrap  5/5    1563 [1539-1585]       899        137351 [136891-138271]
torch_work  runsc-kvm      5/5    4229 [4210-4249]       899        223151 [220810-230656]
torch_work  interposed     5/5    1043 [1039-1057]       902        152443 [151354-152915]

######## hot ioctl kinds ########
per workload the five kinds with the most native time; p50/p99 in us, median [min-max] over correct and failed runs alike
nvidia-smi:
  ctl 0x29 0x0               native         count=3 3 3 3 3 p50_us=204.8 [199.1-209.0] p99_us=269.7 [263.7-377.5]
  ctl 0x29 0x0               runsc-systrap  count=3 3 3 3 3 p50_us=223.0 [218.7-225.0] p99_us=372.4 [365.9-372.9]
  ctl 0x29 0x0               runsc-kvm      count=3 3 3 3 3 p50_us=225.2 [219.1-255.7] p99_us=371.1 [370.3-381.3]
  ctl 0x29 0x0               interposed     count=3 3 3 3 3 p50_us=221.5 [215.3-224.8] p99_us=380.6 [372.4-387.7]
  ctl 0x2b 0x80              native         count=1 1 1 1 1 p50_us=360.8 [359.7-403.0] p99_us=360.8 [359.7-403.0]
  ctl 0x2b 0x80              runsc-systrap  count=1 1 1 1 1 p50_us=411.0 [399.3-417.0] p99_us=411.0 [399.3-417.0]
  ctl 0x2b 0x80              runsc-kvm      count=1 1 1 1 1 p50_us=490.0 [468.2-494.6] p99_us=490.0 [468.2-494.6]
  ctl 0x2b 0x80              interposed     count=1 1 1 1 1 p50_us=399.5 [390.3-414.0] p99_us=399.5 [390.3-414.0]
  ctl 0x2b 0x2080            native         count=1 1 1 1 1 p50_us=187.4 [180.0-211.0] p99_us=187.4 [180.0-211.0]
  ctl 0x2b 0x2080            runsc-systrap  count=1 1 1 1 1 p50_us=237.0 [209.0-245.6] p99_us=237.0 [209.0-245.6]
  ctl 0x2b 0x2080            runsc-kvm      count=1 1 1 1 1 p50_us=261.3 [250.0-275.5] p99_us=261.3 [250.0-275.5]
  ctl 0x2b 0x2080            interposed     count=1 1 1 1 1 p50_us=225.1 [209.6-233.2] p99_us=225.1 [209.6-233.2]
  uvm 0x30000001 0x0         native         count=1 1 1 1 1 p50_us=41.6 [25.9-89.4] p99_us=41.6 [25.9-89.4]
  uvm 0x30000001 0x0         runsc-systrap  count=1 1 1 1 1 p50_us=44.5 [42.0-51.0] p99_us=44.5 [42.0-51.0]
  uvm 0x30000001 0x0         runsc-kvm      count=1 1 1 1 1 p50_us=55.1 [46.1-66.0] p99_us=55.1 [46.1-66.0]
  uvm 0x30000001 0x0         interposed     count=1 1 1 1 1 p50_us=38.7 [32.8-49.4] p99_us=38.7 [32.8-49.4]
  ctl 0x2a 0x20800406        native         count=2 2 2 2 2 p50_us=13.6 [12.8-14.3] p99_us=13.6 [12.8-14.3]
  ctl 0x2a 0x20800406        runsc-systrap  count=2 2 2 2 2 p50_us=39.2 [33.6-44.0] p99_us=39.2 [33.6-44.0]
  ctl 0x2a 0x20800406        runsc-kvm      count=2 2 2 2 2 p50_us=56.9 [38.8-110.6] p99_us=56.9 [38.8-110.6]
  ctl 0x2a 0x20800406        interposed     count=2 2 2 2 2 p50_us=31.4 [25.7-34.2] p99_us=31.4 [25.7-34.2]
cuda_plain:
  uvm 0x25 0x0               native         count=1 1 1 1 1 p50_us=47718.7 [47578.6-48166.9] p99_us=47718.7 [47578.6-48166.9]
  uvm 0x25 0x0               runsc-systrap  count=1 1 1 1 1 p50_us=47627.2 [47469.0-48139.0] p99_us=47627.2 [47469.0-48139.0]
  uvm 0x25 0x0               runsc-kvm      count=1 1 1 1 1 p50_us=47676.6 [46912.5-48291.0] p99_us=47676.6 [46912.5-48291.0]
  uvm 0x25 0x0               interposed     count=1 1 1 1 1 p50_us=47866.0 [47590.1-48027.7] p99_us=47866.0 [47590.1-48027.7]
  uvm 0x1b 0x0               native         count=16 16 16 16 16 p50_us=945.3 [937.6-977.3] p99_us=1582.1 [1510.5-1662.3]
  uvm 0x1b 0x0               runsc-systrap  count=16 16 16 16 16 p50_us=977.5 [946.1-1159.1] p99_us=1734.5 [1621.6-1771.0]
  uvm 0x1b 0x0               runsc-kvm      count=16 16 16 16 16 p50_us=1140.9 [1122.5-1155.7] p99_us=1650.6 [1604.0-1772.7]
  uvm 0x1b 0x0               interposed     count=16 16 16 16 16 p50_us=964.0 [935.0-973.8] p99_us=1645.7 [1626.1-1756.4]
  ctl 0x2b 0xc96f            native         count=16 16 16 16 16 p50_us=601.5 [594.4-628.9] p99_us=922.6 [903.8-938.4]
  ctl 0x2b 0xc96f            runsc-systrap  count=16 16 16 16 16 p50_us=616.6 [601.5-626.4] p99_us=898.0 [890.4-935.2]
  ctl 0x2b 0xc96f            runsc-kvm      count=16 16 16 16 16 p50_us=628.8 [617.4-633.3] p99_us=937.6 [927.8-1032.0]
  ctl 0x2b 0xc96f            interposed     count=16 16 16 16 16 p50_us=614.9 [610.8-628.7] p99_us=933.6 [927.0-947.4]
  ctl 0x2b 0x3e              native         count=22 22 22 22 22 p50_us=5.8 [5.6-6.1] p99_us=4592.2 [4290.5-4740.3]
  ctl 0x2b 0x3e              runsc-systrap  count=22 22 22 22 22 p50_us=13.8 [12.6-15.2] p99_us=4427.9 [3981.0-4741.7]
  ctl 0x2b 0x3e              runsc-kvm      count=22 22 22 22 22 p50_us=24.8 [23.3-28.9] p99_us=4174.1 [3934.1-4294.7]
  ctl 0x2b 0x3e              interposed     count=22 22 22 22 22 p50_us=30.9 [24.3-50.5] p99_us=4506.6 [4221.6-4825.9]
  ctl 0x2a 0x801909          native         count=1 1 1 1 1 p50_us=2552.4 [2445.0-4038.9] p99_us=2552.4 [2445.0-4038.9]
  ctl 0x2a 0x801909          runsc-systrap  count=1 1 1 1 1 p50_us=2692.4 [2576.1-4163.9] p99_us=2692.4 [2576.1-4163.9]
  ctl 0x2a 0x801909          runsc-kvm      count=1 1 1 1 1 p50_us=2599.8 [2490.6-3524.4] p99_us=2599.8 [2490.6-3524.4]
  ctl 0x2a 0x801909          interposed     count=1 1 1 1 1 p50_us=2506.8 [2466.0-4095.0] p99_us=2506.8 [2466.0-4095.0]
cuda_uvm:
  uvm 0x25 0x0               native         count=1 1 1 1 1 p50_us=47217.1 [47128.3-47394.6] p99_us=47217.1 [47128.3-47394.6]
  uvm 0x25 0x0               runsc-systrap  count=1 1 1 1 1 p50_us=47557.9 [47170.4-47881.7] p99_us=47557.9 [47170.4-47881.7]
  uvm 0x25 0x0               runsc-kvm      count=1 1 1 1 1 p50_us=47682.5 [47524.8-47989.1] p99_us=47682.5 [47524.8-47989.1]
  uvm 0x25 0x0               interposed     count=1 1 1 1 1 p50_us=47836.7 [47594.4-48527.5] p99_us=47836.7 [47594.4-48527.5]
  uvm 0x1b 0x0               native         count=16 16 16 16 16 p50_us=948.6 [939.4-971.7] p99_us=1621.4 [1574.4-1758.6]
  uvm 0x1b 0x0               runsc-systrap  count=16 16 16 16 16 p50_us=1091.8 [959.6-1140.5] p99_us=1635.6 [1620.3-1799.3]
  uvm 0x1b 0x0               runsc-kvm      count=16 16 16 16 16 p50_us=1137.8 [1023.6-1184.2] p99_us=1628.4 [1583.5-1637.4]
  uvm 0x1b 0x0               interposed     count=16 16 16 16 16 p50_us=953.2 [942.1-963.9] p99_us=1610.8 [1593.4-1730.0]
  ctl 0x2b 0xc96f            native         count=16 16 16 16 16 p50_us=596.5 [592.4-624.5] p99_us=907.6 [887.5-932.7]
  ctl 0x2b 0xc96f            runsc-systrap  count=16 16 16 16 16 p50_us=609.8 [603.5-678.8] p99_us=915.1 [902.1-967.8]
  ctl 0x2b 0xc96f            runsc-kvm      count=16 16 16 16 16 p50_us=616.5 [611.4-623.6] p99_us=949.3 [923.8-956.0]
  ctl 0x2b 0xc96f            interposed     count=16 16 16 16 16 p50_us=623.6 [618.8-625.5] p99_us=917.0 [907.2-932.3]
  ctl 0x2b 0x3e              native         count=22 22 22 22 22 p50_us=5.9 [5.7-6.1] p99_us=4506.3 [4179.3-4772.3]
  ctl 0x2b 0x3e              runsc-systrap  count=22 22 22 22 22 p50_us=13.1 [12.4-18.6] p99_us=4399.0 [4096.6-4865.5]
  ctl 0x2b 0x3e              runsc-kvm      count=22 22 22 22 22 p50_us=25.1 [24.4-25.3] p99_us=4183.9 [4127.2-4569.9]
  ctl 0x2b 0x3e              interposed     count=22 22 22 22 22 p50_us=27.9 [24.5-29.8] p99_us=4847.0 [4136.5-4985.7]
  ctl 0x2a 0x801909          native         count=1 1 1 1 1 p50_us=4017.9 [2488.3-4395.2] p99_us=4017.9 [2488.3-4395.2]
  ctl 0x2a 0x801909          runsc-systrap  count=1 1 1 1 1 p50_us=2495.0 [2473.1-2520.3] p99_us=2495.0 [2473.1-2520.3]
  ctl 0x2a 0x801909          runsc-kvm      count=1 1 1 1 1 p50_us=3614.1 [2463.9-4079.0] p99_us=3614.1 [2463.9-4079.0]
  ctl 0x2a 0x801909          interposed     count=1 1 1 1 1 p50_us=2456.3 [2428.3-2497.0] p99_us=2456.3 [2428.3-2497.0]
torch_work:
  uvm 0x25 0x0               native         count=1 1 1 1 1 p50_us=47865.0 [47329.9-48083.5] p99_us=47865.0 [47329.9-48083.5]
  uvm 0x25 0x0               runsc-systrap  count=1 1 1 1 1 p50_us=47718.8 [47148.0-48011.8] p99_us=47718.8 [47148.0-48011.8]
  uvm 0x25 0x0               runsc-kvm      count=1 1 1 1 1 p50_us=106685.6 [104928.7-109297.7] p99_us=106685.6 [104928.7-109297.7]
  uvm 0x25 0x0               interposed     count=1 1 1 1 1 p50_us=47812.9 [47555.3-48493.6] p99_us=47812.9 [47555.3-48493.6]
  uvm 0x1b 0x0               native         count=16 16 16 16 16 p50_us=970.9 [956.4-988.9] p99_us=1589.7 [1563.7-1606.6]
  uvm 0x1b 0x0               runsc-systrap  count=16 16 16 16 16 p50_us=1115.6 [1087.5-1119.3] p99_us=1660.2 [1626.2-1790.9]
  uvm 0x1b 0x0               runsc-kvm      count=16 16 16 16 16 p50_us=950.2 [926.8-967.9] p99_us=1630.8 [1610.1-1663.0]
  uvm 0x1b 0x0               interposed     count=16 16 16 16 16 p50_us=971.0 [949.7-1146.9] p99_us=1647.5 [1597.1-1797.1]
  ctl 0x2b 0xc96f            native         count=16 16 16 16 16 p50_us=607.9 [597.4-624.9] p99_us=898.5 [884.9-915.9]
  ctl 0x2b 0xc96f            runsc-systrap  count=16 16 16 16 16 p50_us=620.8 [614.8-625.3] p99_us=921.1 [910.9-938.2]
  ctl 0x2b 0xc96f            runsc-kvm      count=16 16 16 16 16 p50_us=617.4 [611.7-623.2] p99_us=928.9 [906.8-951.0]
  ctl 0x2b 0xc96f            interposed     count=16 16 16 16 16 p50_us=633.1 [626.7-655.7] p99_us=941.6 [925.9-947.1]
  ctl 0x2b 0x3e              native         count=22 22 22 22 22 p50_us=5.9 [5.6-6.0] p99_us=4735.4 [4624.9-4912.2]
  ctl 0x2b 0x3e              runsc-systrap  count=22 22 22 22 22 p50_us=14.7 [13.6-19.0] p99_us=4364.0 [4098.2-4413.8]
  ctl 0x2b 0x3e              runsc-kvm      count=22 22 22 22 22 p50_us=23.5 [22.6-25.2] p99_us=4306.8 [4228.2-4634.8]
  ctl 0x2b 0x3e              interposed     count=22 22 22 22 22 p50_us=27.2 [25.4-37.1] p99_us=4817.2 [4662.2-5141.5]
  ctl 0x2a 0x801909          native         count=1 1 1 1 1 p50_us=2503.7 [2433.8-4081.9] p99_us=2503.7 [2433.8-4081.9]
  ctl 0x2a 0x801909          runsc-systrap  count=1 1 1 1 1 p50_us=2643.9 [2592.9-2711.3] p99_us=2643.9 [2592.9-2711.3]
  ctl 0x2a 0x801909          runsc-kvm      count=1 1 1 1 1 p50_us=2597.3 [2553.3-2637.3] p99_us=2597.3 [2553.3-2637.3]
  ctl 0x2a 0x801909          interposed     count=1 1 1 1 1 p50_us=2636.2 [2451.1-3768.1] p99_us=2636.2 [2451.1-3768.1]

######## where the interposed column spends more ########
per workload: per ioctl kind, median over runs of its total time, interposed minus native;
the ten largest differences, then the sum over every kind both columns issued
nvidia-smi:        139.0 us  ctl 0x29 0x0               count=3
nvidia-smi:         38.7 us  ctl 0x2b 0x80              count=1
nvidia-smi:         37.7 us  ctl 0x2b 0x2080            count=1
nvidia-smi:         37.1 us  ctl 0x2a 0x214             count=2
nvidia-smi:         32.7 us  ctl 0x2a 0x202             count=4
nvidia-smi:         29.5 us  ctl 0x2b 0x0               count=1
nvidia-smi:         29.4 us  ctl 0x2a 0x20800406        count=2
nvidia-smi:         28.4 us  gpu 0xc9 0x0               count=2
nvidia-smi:         25.1 us  ctl 0x2a 0x2080014a        count=2
nvidia-smi:         19.4 us  uvm 0x4b 0x0               count=1
nvidia-smi:        548.5 us  over 38 calls of the kinds both columns issued
cuda_plain:       3194.1 us  gpu 0x27 0x0               count=4
cuda_plain:       1371.0 us  ctl 0x2b 0xcab5            count=12
cuda_plain:        997.7 us  uvm 0x21 0x0               count=28
cuda_plain:        777.3 us  ctl 0x2b 0xcec0            count=8
cuda_plain:        639.6 us  ctl 0x2b 0x3e              count=22
cuda_plain:        522.4 us  ctl 0x4e 0x0               count=26
cuda_plain:        521.4 us  uvm 0x1b 0x0               count=16
cuda_plain:        458.2 us  ctl 0x2b 0x40              count=18
cuda_plain:        420.6 us  gpu 0x2b 0x79              count=7
cuda_plain:        294.0 us  ctl 0x2b 0xc96f            count=16
cuda_plain:      13437.3 us  over 413 calls of the kinds both columns issued
cuda_uvm:       3122.3 us  gpu 0x27 0x0               count=4
cuda_uvm:       1358.5 us  ctl 0x2b 0xcab5            count=12
cuda_uvm:       1312.7 us  ctl 0x2b 0x3e              count=22
cuda_uvm:        895.6 us  uvm 0x21 0x0               count=27
cuda_uvm:        807.0 us  ctl 0x2b 0xcec0            count=8
cuda_uvm:        619.6 us  uvm 0x25 0x0               count=1
cuda_uvm:        488.9 us  ctl 0x2b 0xc96f            count=16
cuda_uvm:        479.6 us  ctl 0x4e 0x0               count=26
cuda_uvm:        398.8 us  uvm 0x1b 0x0               count=16
cuda_uvm:        390.9 us  ctl 0x2b 0x40              count=17
cuda_uvm:      12645.8 us  over 415 calls of the kinds both columns issued
torch_work:       8243.0 us  gpu 0x27 0x0               count=7
torch_work:       3383.7 us  ctl 0x2a 0x20802209        count=9
torch_work:       2892.2 us  ctl 0x2a 0x20809009        count=22
torch_work:       2667.6 us  uvm 0x21 0x0               count=92
torch_work:       2231.5 us  uvm 0x17 0x0               count=152
torch_work:       1682.4 us  ctl 0x2b 0x40              count=79
torch_work:       1371.8 us  ctl 0x2b 0xcab5            count=12
torch_work:       1367.2 us  ctl 0x2a 0x20809001        count=22
torch_work:       1340.5 us  ctl 0x2a 0x20809064        count=22
torch_work:       1267.7 us  ctl 0x2a 0x2080a026        count=22
torch_work:      36040.0 us  over 902 calls of the kinds both columns issued

######## summary ########
cargo build nv_interpose + broker + nv_trace_audit: exit=0
layout tables: exit=0
cc nvtrace.c: exit=0
nvcc cuda_plain.cu: exit=0
nvcc cuda_uvm.cu: exit=0
torch check: exit=0
native_gpu_scoreboard.sh: every cell correct
```
