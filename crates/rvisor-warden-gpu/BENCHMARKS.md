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
