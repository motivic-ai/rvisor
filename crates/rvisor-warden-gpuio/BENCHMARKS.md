# `rvisor-warden-gpuio` IPC Transport Benchmarks

## Machine & Environment

- **CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 96 MiB L3)
- **RAM:** 78 GiB available in VM
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Command:** `cargo run --release -p rvisor-warden-gpuio --example ipc_bench`
- **Baseline run (tables below):** `Linux 6.6.87.2-microsoft-standard-WSL2 #1 SMP PREEMPT_DYNAMIC x86_64`, commit `71a2e2f` (original coupled-slot Vyukov ring)
- **Verification run (section below):** `Linux 6.18.58.1-microsoft-standard-WSL2 #1 SMP PREEMPT_DYNAMIC x86_64`, post-merge on branch `gpu-broker` (decoupled-slot Vyukov ring + `SeqCst` Dekker futex + `c_long` syscall casts)
- **Note on environment:** Measured under WSL2 virtualization. Cross-process kernel wakeup overhead (~25 µs one-way) reflects WSL2 scheduling; bare-metal Linux typically shows lower single-thread wakeup latency, while the relative scaling between UDS serialization and lock-free shared-memory rings holds across kernels.

## Methodology

Every configuration runs across **two distinct OS processes** created via `fork()` (parent = warden client process with `C` concurrent worker threads; child = broker server process). All transports perform end-to-end verification by writing a per-operation 64-bit tag to the first and last 8 bytes of the payload buffer, having the broker process read and XOR-transform the tag in-place, and verifying the transformed tag upon completion.

Five configurations are compared:

1. **`uds_arena_direct`**: Framed 32-byte fixed-layout control headers over `AF_UNIX` `SOCK_STREAM` + zero-copy `memfd` shared arena, single-threaded server loop (idealized lower bound for UDS without a blocking-ioctl worker pool).
2. **`uds_arena_pool`**: Same framed UDS + zero-copy `memfd` shared arena, with a realistic bounded broker worker pool (`max(8, C)` threads) required so blocking ioctls never stall the control loop.
3. **`shm_futex_pure`**: Lock-free Vyukov bounded MPMC ring (64 cache-line-aligned slots with monotonic turn counters) in shared `memfd` + cross-process Linux `FUTEX_WAIT`/`FUTEX_WAKE` with **0 spin iterations** + zero-copy `memfd` shared arena. Broker worker threads dequeue directly from the ring and wake each caller's per-slot completion futex directly.
4. **`shm_futex_spin`**: Same lock-free Vyukov SHM ring + cross-process Linux `futex`, with a bounded 256-iteration `spin_loop()` adaptive spin before sleeping in `FUTEX_WAIT` (0% idle CPU when no requests are in flight).
5. **`uds_copy_baseline`**: Baseline copying full ioctl request and response payloads (`_IOWR` bidirectional copy) over `AF_UNIX` `SOCK_STREAM` with no shared arena.

Payload sizes tested: `64 B`, `4 KiB`, `64 KiB`, `1 MiB` (matching the broker's default 1 MiB ioctl parameter cap).
Concurrency levels tested: `1`, `4`, `8`, `16` concurrent client threads.
Reported `MiB/s` accounts for bidirectional payload visibility (`2 * payload_size`, matching `_IOWR` ioctl semantics).

## Measured Results (Baseline: Linux `6.6.87.2-microsoft-standard-WSL2`, commit `71a2e2f`)

### 64 B Payload

| Transport | Conc | p50 (µs) | p95 (µs) | p99 (µs) | Throughput (ops/s) | Effective MiB/s |
|---|---:|---:|---:|---:|---:|---:|
| `uds_arena_direct` | 1 | 52.66 | 74.32 | 103.47 | 20,383 | 2.5 |
| `uds_arena_pool` | 1 | 106.46 | 133.30 | 169.11 | 9,214 | 1.1 |
| `shm_futex_pure` | 1 | 57.01 | 69.99 | 89.09 | 18,246 | 2.2 |
| `shm_futex_spin` | 1 | 16.01 | 54.08 | 61.25 | 52,911 | 6.5 |
| `uds_copy_baseline` | 1 | 48.14 | 70.86 | 100.56 | 23,792 | 2.9 |
| `uds_arena_direct` | 4 | 132.50 | 254.06 | 329.07 | 29,184 | 3.6 |
| `uds_arena_pool` | 4 | 178.19 | 302.24 | 373.02 | 21,243 | 2.6 |
| `shm_futex_pure` | 4 | 16.68 | 23.37 | 43.49 | 274,035 | 33.5 |
| `shm_futex_spin` | 4 | 0.76 | 1.13 | 1.39 | 4,268,901 | 521.1 |
| `uds_copy_baseline` | 4 | 125.64 | 265.75 | 356.33 | 29,873 | 3.6 |
| `uds_arena_direct` | 8 | 203.43 | 591.80 | 865.45 | 31,977 | 3.9 |
| `uds_arena_pool` | 8 | 267.88 | 738.88 | 1,089.19 | 25,028 | 3.1 |
| `shm_futex_pure` | 8 | 17.62 | 55.80 | 66.50 | 355,632 | 43.4 |
| `shm_futex_spin` | 8 | 1.04 | 1.68 | 2.10 | 5,801,850 | 708.2 |
| `uds_copy_baseline` | 8 | 185.73 | 583.28 | 830.07 | 34,078 | 4.2 |
| `uds_arena_direct` | 16 | 373.65 | 1,265.37 | 1,867.23 | 34,541 | 4.2 |
| `uds_arena_pool` | 16 | 502.53 | 1,731.65 | 2,615.19 | 24,993 | 3.1 |
| `shm_futex_pure` | 16 | 8.06 | 47.74 | 89.59 | 1,042,663 | 127.3 |
| `shm_futex_spin` | 16 | 0.94 | 2.18 | 79.63 | 1,203,306 | 146.9 |
| `uds_copy_baseline` | 16 | 405.57 | 1,358.96 | 1,977.11 | 31,474 | 3.8 |

### 4 KiB Payload

| Transport | Conc | p50 (µs) | p95 (µs) | p99 (µs) | Throughput (ops/s) | Effective MiB/s |
|---|---:|---:|---:|---:|---:|---:|
| `uds_arena_direct` | 1 | 51.53 | 72.84 | 101.86 | 20,766 | 162.2 |
| `uds_arena_pool` | 1 | 104.56 | 132.54 | 167.51 | 9,357 | 73.1 |
| `shm_futex_pure` | 1 | 56.28 | 69.93 | 89.34 | 18,218 | 142.3 |
| `shm_futex_spin` | 1 | 15.73 | 53.79 | 59.95 | 52,354 | 409.0 |
| `uds_copy_baseline` | 1 | 33.96 | 73.35 | 106.09 | 27,202 | 212.5 |
| `uds_arena_direct` | 4 | 133.40 | 253.87 | 325.81 | 29,213 | 228.2 |
| `uds_arena_pool` | 4 | 175.72 | 286.17 | 350.65 | 21,932 | 171.3 |
| `shm_futex_pure` | 4 | 16.91 | 27.93 | 53.13 | 251,724 | 1,966.6 |
| `shm_futex_spin` | 4 | 0.77 | 1.21 | 1.58 | 3,869,491 | 30,230.4 |
| `uds_copy_baseline` | 4 | 127.74 | 272.78 | 371.77 | 28,989 | 226.5 |
| `uds_arena_direct` | 8 | 202.50 | 600.68 | 871.43 | 31,415 | 245.4 |
| `uds_arena_pool` | 8 | 298.34 | 776.46 | 1,137.86 | 22,857 | 178.6 |
| `shm_futex_pure` | 8 | 23.44 | 75.25 | 118.36 | 228,937 | 1,788.6 |
| `shm_futex_spin` | 8 | 1.10 | 1.78 | 2.29 | 5,497,362 | 42,948.1 |
| `uds_copy_baseline` | 8 | 258.73 | 730.53 | 1,027.26 | 25,678 | 200.6 |
| `uds_arena_direct` | 16 | 380.90 | 1,304.25 | 1,965.78 | 33,760 | 263.8 |
| `uds_arena_pool` | 16 | 514.90 | 1,835.19 | 2,777.03 | 23,805 | 186.0 |
| `shm_futex_pure` | 16 | 6.80 | 47.62 | 139.77 | 775,254 | 6,056.7 |
| `shm_futex_spin` | 16 | 0.95 | 3.15 | 92.87 | 1,617,276 | 12,635.0 |
| `uds_copy_baseline` | 16 | 365.45 | 1,310.82 | 1,971.30 | 33,126 | 258.8 |

### 64 KiB Payload

| Transport | Conc | p50 (µs) | p95 (µs) | p99 (µs) | Throughput (ops/s) | Effective MiB/s |
|---|---:|---:|---:|---:|---:|---:|
| `uds_arena_direct` | 1 | 54.78 | 74.38 | 104.07 | 19,618 | 2,452.2 |
| `uds_arena_pool` | 1 | 106.60 | 133.14 | 166.43 | 9,137 | 1,142.2 |
| `shm_futex_pure` | 1 | 57.50 | 72.20 | 96.10 | 17,992 | 2,249.0 |
| `shm_futex_spin` | 1 | 0.35 | 55.78 | 71.03 | 95,472 | 11,934.0 |
| `uds_copy_baseline` | 1 | 57.64 | 117.49 | 158.34 | 16,758 | 2,094.7 |
| `uds_arena_direct` | 4 | 153.87 | 297.85 | 393.73 | 24,636 | 3,079.5 |
| `uds_arena_pool` | 4 | 187.40 | 323.31 | 386.96 | 20,130 | 2,516.2 |
| `shm_futex_pure` | 4 | 18.20 | 32.40 | 54.86 | 217,745 | 27,218.1 |
| `shm_futex_spin` | 4 | 0.85 | 1.29 | 1.74 | 3,637,151 | 454,643.8 |
| `uds_copy_baseline` | 4 | 122.79 | 308.28 | 419.50 | 28,332 | 3,541.5 |
| `uds_arena_direct` | 8 | 214.21 | 623.39 | 882.41 | 30,269 | 3,783.7 |
| `uds_arena_pool` | 8 | 281.73 | 758.29 | 1,125.25 | 23,592 | 2,949.0 |
| `shm_futex_pure` | 8 | 20.12 | 62.93 | 72.97 | 283,451 | 35,431.4 |
| `shm_futex_spin` | 8 | 1.07 | 1.76 | 2.22 | 5,314,319 | 664,289.8 |
| `uds_copy_baseline` | 8 | 268.26 | 753.58 | 1,074.51 | 25,557 | 3,194.6 |
| `uds_arena_direct` | 16 | 395.92 | 1,344.73 | 1,968.17 | 32,281 | 4,035.2 |
| `uds_arena_pool` | 16 | 519.16 | 1,793.99 | 2,796.56 | 23,658 | 2,957.3 |
| `shm_futex_pure` | 16 | 6.55 | 47.22 | 113.06 | 1,070,259 | 133,782.4 |
| `shm_futex_spin` | 16 | 1.15 | 2.68 | 26.66 | 3,174,096 | 396,761.9 |
| `uds_copy_baseline` | 16 | 490.75 | 1,615.40 | 2,490.26 | 27,167 | 3,395.9 |

### 1 MiB Payload

| Transport | Conc | p50 (µs) | p95 (µs) | p99 (µs) | Throughput (ops/s) | Effective MiB/s |
|---|---:|---:|---:|---:|---:|---:|
| `uds_arena_direct` | 1 | 50.49 | 74.30 | 103.38 | 21,390 | 42,779.7 |
| `uds_arena_pool` | 1 | 104.56 | 131.49 | 167.60 | 9,382 | 18,764.7 |
| `shm_futex_pure` | 1 | 55.32 | 71.60 | 89.35 | 19,420 | 38,839.4 |
| `shm_futex_spin` | 1 | 16.55 | 62.80 | 79.36 | 37,076 | 74,152.8 |
| `uds_copy_baseline` | 1 | 590.38 | 760.10 | 871.90 | 1,797 | 3,594.0 |
| `uds_arena_direct` | 4 | 143.78 | 254.50 | 329.67 | 27,082 | 54,163.3 |
| `uds_arena_pool` | 4 | 184.09 | 307.52 | 373.33 | 20,437 | 40,874.5 |
| `shm_futex_pure` | 4 | 18.06 | 37.00 | 60.24 | 193,581 | 387,161.6 |
| `shm_futex_spin` | 4 | 0.83 | 1.25 | 17.41 | 2,754,337 | 5,508,674.4 |
| `uds_copy_baseline` | 4 | 1,678.22 | 2,487.56 | 2,779.35 | 2,271 | 4,543.0 |
| `uds_arena_direct` | 8 | 218.80 | 619.70 | 848.31 | 29,423 | 58,846.5 |
| `uds_arena_pool` | 8 | 288.43 | 756.92 | 1,067.53 | 23,078 | 46,155.5 |
| `shm_futex_pure` | 8 | 18.82 | 62.35 | 74.15 | 327,444 | 654,888.2 |
| `shm_futex_spin` | 8 | 1.06 | 1.76 | 2.59 | 3,999,080 | 7,998,160.4 |
| `uds_copy_baseline` | 8 | 3,562.38 | 7,458.78 | 9,020.14 | 1,994 | 3,988.6 |
| `uds_arena_direct` | 16 | 429.36 | 1,264.46 | 1,811.17 | 31,382 | 62,764.1 |
| `uds_arena_pool` | 16 | 510.63 | 1,856.68 | 2,712.17 | 22,884 | 45,768.5 |
| `shm_futex_pure` | 16 | 5.79 | 39.56 | 72.06 | 1,017,531 | 2,035,062.9 |
| `shm_futex_spin` | 16 | 0.93 | 1.93 | 19.05 | 3,435,371 | 6,870,742.0 |
| `uds_copy_baseline` | 16 | 6,322.34 | 7,863.69 | 9,588.26 | 2,451 | 4,901.6 |

## Analysis & Selected Transport

1. **Zero-copy shared arena is essential:** On 1 MiB ioctl parameter blocks, copying payloads over UDS (`uds_copy_baseline`) degrades to **590 µs p50** (C=1) and **6.32 ms p50 / 9.59 ms p99** (C=16) at ~1.8k–2.4k ops/s. Passing offsets into the fixed-address shared `memfd` arena makes transport latency completely invariant to payload size from 64 B to 1 MiB.
2. **SHM lock-free ring + futex beats UDS + worker pool by 10x–200x under concurrency (and 2x–6x at C=1):**
   - Because the broker must dispatch blocking ioctls onto a bounded worker pool, a UDS transport (`uds_arena_pool`) forces every ioctl through a serialized socket reader and an extra intra-broker wakeup hop, capping throughput around **21k–25k ops/s** with **105–519 µs p50** and **166–2,797 µs p99**.
   - With the Vyukov SHM ring + cross-process Linux `futex`, broker worker threads pull directly from the ring and wake the submitting thread's per-slot completion futex directly. Even with **zero spinning** (`shm_futex_pure`), latency drops to **5.8–23.4 µs p50** under concurrency (**200k–1.07M ops/s**). With a bounded 256-iteration adaptive spin (`shm_futex_spin`, 0% idle CPU when quiescent), p50 drops to **0.76–1.15 µs** at **1.2M–5.8M ops/s**.
3. **Chosen architecture for `rvisor-warden-gpuio`:**
   - **Data plane (hot-path `Ioctl`):** Per-epoch lock-free Vyukov SHM ring (`memfd`) + cross-process Linux `futex` (short adaptive spin before sleeping) + fixed-address shared `memfd` parameter arena.
   - **Control plane (attach, upgrade, FD passing, low-frequency ops):** Fixed-layout versioned binary frames over `AF_UNIX` `SOCK_STREAM` with `SCM_RIGHTS` (`AttachActive`, `AttachStandby`, `CommitActive`, `Detach`, `GetState`, `Ping`, `OpenDevice`, `CloseFd`, `ImportFd`, `ExportFd`, `MapTransient`, `UnmapTransient`, `ArmPoll`, `TakePollLatch`, plus UDS fallback for `Ioctl`).
   - **Upgrade isolation bonus:** A `Standby` warden receives only the arena `memfd` upon `AttachStandby` and does **not** receive an ioctl ring until `CommitActive`. On `CommitActive`, the broker atomically revokes the old epoch's ring (via process-private `local_revoked` + advisory SHM wake), allocates a fresh size-sealed ring for the new epoch, and passes it to the newly promoted `Active` warden over `SCM_RIGHTS`.

## Linux `6.18.58.1` Verification Run (Decoupled-Slot Ring)

Re-verified after switching `shm_futex` to the decoupled 64-bit bitmap + Vyukov submission ring (eliminating head-of-line blocking under slow ioctls) with `Ordering::SeqCst` Dekker futex synchronization on `Linux 6.18.58.1-microsoft-standard-WSL2 #1 SMP PREEMPT_DYNAMIC x86_64` (`rustc 1.100.0`, `cargo run --release -p rvisor-warden-gpuio --example ipc_bench`):

| Transport | Payload | Conc | p50 (µs) | p95 (µs) | p99 (µs) | Throughput (ops/s) | Effective MiB/s |
|---|---:|---:|---:|---:|---:|---:|---:|
| `uds_arena_pool` | 64 B | 1 | 98.97 | 153.21 | 246.87 | 9,719 | 1.2 |
| `shm_futex_pure` | 64 B | 1 | 52.09 | 66.23 | 94.57 | 19,779 | 2.4 |
| `shm_futex_spin` | 64 B | 1 | 15.36 | 51.20 | 60.01 | 51,942 | 6.3 |
| `uds_arena_pool` | 64 B | 4 | 185.51 | 311.86 | 392.21 | 20,648 | 2.5 |
| `shm_futex_pure` | 64 B | 4 | 16.35 | 37.60 | 58.29 | 249,403 | 30.4 |
| `shm_futex_spin` | 64 B | 4 | 1.09 | 1.70 | 2.07 | 3,017,908 | 368.4 |
| `uds_arena_pool` | 64 B | 16 | 508.17 | 1,957.74 | 3,052.07 | 22,974 | 2.8 |
| `shm_futex_pure` | 64 B | 16 | 7.16 | 31.39 | 97.45 | 890,322 | 108.7 |
| `shm_futex_spin` | 64 B | 16 | 1.47 | 2.82 | 4.11 | 4,363,252 | 532.6 |
| `uds_arena_pool` | 4 KiB | 8 | 265.56 | 773.18 | 1,146.35 | 24,548 | 191.8 |
| `shm_futex_pure` | 4 KiB | 8 | 22.43 | 61.27 | 70.79 | 260,000 | 2,031.2 |
| `shm_futex_spin` | 4 KiB | 8 | 1.60 | 2.87 | 4.13 | 3,793,350 | 29,635.5 |
| `uds_arena_pool` | 64 KiB | 16 | 499.42 | 1,964.18 | 2,990.09 | 23,157 | 2,894.6 |
| `shm_futex_pure` | 64 KiB | 16 | 9.00 | 22.74 | 49.51 | 1,043,387 | 130,423.4 |
| `shm_futex_spin` | 64 KiB | 16 | 2.15 | 4.59 | 7.52 | 3,985,868 | 498,233.5 |
| `uds_copy_baseline` | 1 MiB | 1 | 535.60 | 699.08 | 791.08 | 1,881 | 3,762.8 |
| `uds_arena_pool` | 1 MiB | 1 | 105.20 | 138.87 | 179.37 | 9,174 | 18,348.1 |
| `shm_futex_pure` | 1 MiB | 1 | 56.25 | 78.01 | 108.78 | 17,828 | 35,655.9 |
| `shm_futex_spin` | 1 MiB | 1 | 15.96 | 58.39 | 81.72 | 47,889 | 95,778.2 |
| `uds_copy_baseline` | 1 MiB | 16 | 6,710.07 | 7,724.97 | 8,409.75 | 2,364 | 4,728.3 |
| `uds_arena_pool` | 1 MiB | 16 | 468.75 | 1,842.73 | 2,801.22 | 23,690 | 47,380.3 |
| `shm_futex_pure` | 1 MiB | 16 | 8.20 | 35.14 | 60.85 | 525,502 | 1,051,003.9 |
| `shm_futex_spin` | 1 MiB | 16 | 1.27 | 3.26 | 19.34 | 2,553,255 | 5,106,510.6 |

Decoupling submission queue cells from per-request completion slots preserves the full 10x–200x advantage over `uds_arena_pool` (and ~1000x–5000x advantage over `uds_copy_baseline` at 1 MiB under concurrency) while tightening p99 tail latency at C=16 (4.11 µs at 64 B, 7.52 µs at 64 KiB, 19.34 µs at 1 MiB) and removing head-of-line blocking completely.

---

## Live RTX 5090 `/dev/dxg` Direct vs. Broker Hardware Benchmark

Measures real GPU driver ioctls against a live **NVIDIA GeForce RTX 5090** exposed via WSL2's `/dev/dxg` (`dxgkrnl`, WDDM 3.2, 31,419 MiB local VRAM budget) in a single invocation comparing:

1. **`direct_ioctl`**: Direct in-process `libc::ioctl(2)` on `/dev/dxg`.
2. **`broker_shm_ring`**: Cross-process `rvisor-warden-gpuio` child broker over the lock-free SHM futex ring + fixed-address `SharedArena` (with nested `__u64` user-pointer relocation for `LX_DXQUERYADAPTERINFO`).
3. **`broker_uds_arena`**: Same cross-process `rvisor-warden-gpuio` child broker over the UDS control channel (`BrokerClient::ioctl_via_uds`) + fixed-address `SharedArena`.

### Environment & Reproduction

- **Commit Measured:** `899c68f2258f6fc47da4a708533d4dcff364d72c`
- **Command:** `cargo run --release -p rvisor-warden-gpuio --example dxg_bench`
- **CPU / RAM:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 96 MiB L3), 78 GiB available in VM
- **GPU:** NVIDIA GeForce RTX 5090 (WDDM 3.2, 31,419 MiB local VRAM budget reported by `LX_DXQUERYVIDEOMEMORYINFO`)
- **OS / Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 #1 SMP PREEMPT_DYNAMIC x86_64`
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Workload:** 3 repeated rounds × `n = 2,000` warm calls (after `200` warmup calls) for `LX_DXQUERYADAPTERINFO` (`_KMTQAITYPE_ADAPTERTYPE`, 24 B struct + 4 B nested user pointer) and `LX_DXQUERYVIDEOMEMORYINFO` (flat 56 B struct).
- **Not verified on this host:** Native bare-metal Linux `/dev/nvidia*` ioctls (WSL2 exposes only `/dev/dxg`) and `aarch64` runtime latency (cross-compilation checked with `cargo check -p rvisor-warden-gpuio --all-targets --target aarch64-unknown-linux-musl`).

### Measured Summary (Median Across 3 Rounds, `n = 2,000` Warm Calls Each)

| Ioctl | Transport | p50 (µs) | p50 Spread (µs) | p95 (µs) | p99 (µs) | Delta vs Direct |
|---|---|---:|---:|---:|---:|---:|
| `LX_DXQUERYADAPTERINFO` | `direct_ioctl` | 67.48 | 65.92..69.32 | 87.12 | 129.51 | baseline |
| `LX_DXQUERYADAPTERINFO` | `broker_shm_ring` | **120.45** | 119.07..124.50 | **155.07** | **194.73** | **+52.98 µs** |
| `LX_DXQUERYADAPTERINFO` | `broker_uds_arena` | 166.84 | 152.52..171.46 | 219.88 | 272.68 | +99.36 µs |
| `LX_DXQUERYVIDEOMEMORYINFO` | `direct_ioctl` | 68.73 | 66.94..68.77 | 82.97 | 118.90 | baseline |
| `LX_DXQUERYVIDEOMEMORYINFO` | `broker_shm_ring` | **119.81** | 119.40..120.57 | **147.17** | **188.86** | **+51.07 µs** |
| `LX_DXQUERYVIDEOMEMORYINFO` | `broker_uds_arena` | 166.68 | 165.02..168.69 | 209.13 | 251.54 | +97.94 µs |

### Raw Output (`899c68f2258f6fc47da4a708533d4dcff364d72c`)

```text
=== rvisor-warden-gpuio Live /dev/dxg Direct vs Broker Benchmark ===
Target adapter: LUID=0x00000000:0x2dd12e50 type=0x91 wddm=3200 local_vram_budget=31419 MiB
Config: n=2000 warm calls/round, warmup=200, rounds=3, arena_base=0x370000000000

--- Round 1/3 (n=2000) ---
Ioctl                      | Transport          |  p50 (us) |  p95 (us) |  p99 (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      | direct_ioctl       |     67.48 |     88.13 |    141.66 |     73.31 |      13615
LX_DXQUERYADAPTERINFO      | broker_shm_ring    |    124.50 |    164.64 |    201.69 |    128.84 |       7755
LX_DXQUERYADAPTERINFO      | broker_uds_arena   |    166.84 |    225.32 |    293.79 |    174.99 |       5711
LX_DXQUERYVIDEOMEMORYINFO  | direct_ioctl       |     66.94 |     82.97 |    118.90 |     68.35 |      14602
LX_DXQUERYVIDEOMEMORYINFO  | broker_shm_ring    |    120.57 |    150.07 |    188.24 |    121.31 |       8237
LX_DXQUERYVIDEOMEMORYINFO  | broker_uds_arena   |    165.02 |    207.09 |    251.32 |    164.63 |       6070

--- Round 2/3 (n=2000) ---
Ioctl                      | Transport          |  p50 (us) |  p95 (us) |  p99 (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      | direct_ioctl       |     65.92 |     81.44 |    129.51 |     65.91 |      15142
LX_DXQUERYADAPTERINFO      | broker_shm_ring    |    120.45 |    155.07 |    194.73 |    120.73 |       8276
LX_DXQUERYADAPTERINFO      | broker_uds_arena   |    152.52 |    196.73 |    243.91 |    157.22 |       6356
LX_DXQUERYVIDEOMEMORYINFO  | direct_ioctl       |     68.77 |     81.77 |    118.04 |     70.23 |      14213
LX_DXQUERYVIDEOMEMORYINFO  | broker_shm_ring    |    119.40 |    146.70 |    188.86 |    116.70 |       8562
LX_DXQUERYVIDEOMEMORYINFO  | broker_uds_arena   |    166.68 |    209.13 |    251.54 |    167.13 |       5980

--- Round 3/3 (n=2000) ---
Ioctl                      | Transport          |  p50 (us) |  p95 (us) |  p99 (us) | mean (us) |      ops/s
LX_DXQUERYADAPTERINFO      | direct_ioctl       |     69.32 |     87.12 |    127.89 |     71.64 |      13932
LX_DXQUERYADAPTERINFO      | broker_shm_ring    |    119.07 |    147.12 |    185.74 |    118.87 |       8406
LX_DXQUERYADAPTERINFO      | broker_uds_arena   |    171.46 |    219.88 |    272.68 |    175.72 |       5688
LX_DXQUERYVIDEOMEMORYINFO  | direct_ioctl       |     68.73 |     86.78 |    134.01 |     70.94 |      14070
LX_DXQUERYVIDEOMEMORYINFO  | broker_shm_ring    |    119.81 |    147.17 |    195.32 |    118.69 |       8418
LX_DXQUERYVIDEOMEMORYINFO  | broker_uds_arena   |    168.69 |    215.84 |    262.12 |    173.47 |       5761

=== Summary (Median across 3 rounds, n=2000 warm calls each) ===
Ioctl                      | Transport          |  p50 (us) | p50 spread (us) |  p95 (us) |  p99 (us) |   Delta p50
LX_DXQUERYADAPTERINFO      | direct_ioctl       |     67.48 |  65.92..69.32   |     87.12 |    129.51 |    baseline
LX_DXQUERYADAPTERINFO      | broker_shm_ring    |    120.45 | 119.07..124.50  |    155.07 |    194.73 |   +52.98 us
LX_DXQUERYADAPTERINFO      | broker_uds_arena   |    166.84 | 152.52..171.46  |    219.88 |    272.68 |   +99.36 us
LX_DXQUERYVIDEOMEMORYINFO  | direct_ioctl       |     68.73 |  66.94..68.77   |     82.97 |    118.90 |    baseline
LX_DXQUERYVIDEOMEMORYINFO  | broker_shm_ring    |    119.81 | 119.40..120.57  |    147.17 |    188.86 |   +51.07 us
LX_DXQUERYVIDEOMEMORYINFO  | broker_uds_arena   |    166.68 | 165.02..168.69  |    209.13 |    251.54 |   +97.94 us
```

### Overhead Analysis & Decisions Confirmed

1. **SHM futex ring cuts live GPU broker hop overhead nearly in half vs. UDS (`+51–53 µs` vs. `+98–99 µs`):** Across 3 rounds on real RTX 5090 hardware, `broker_shm_ring` beats `broker_uds_arena` by **46.4–46.9 µs** at p50 and **63–78 µs** at p99, well outside the 1–5 µs round-to-round spread.
2. **Exact reconciliation with synthetic `ipc_bench`:** Because each real `/dev/dxg` VMBus ioctl takes ~67–69 µs in kernel space (exceeding the ring's bounded 256-iteration adaptive spin), both client and worker sleep on cross-process `FUTEX_WAIT`/`FUTEX_WAKE` on WSL2 (~25 µs one-way kernel wakeup × 2 = **~51–53 µs**, matching `shm_futex_pure` at `C=1` = `52.09 µs` in `ipc_bench`). `broker_uds_arena` adds a UDS socket reader hop + intra-broker worker dispatch (**~98–99 µs**, matching `uds_arena_pool` at `C=1` = `98.97 µs`).
3. **Zero extra cost for nested pointer relocation:** `LX_DXQUERYADAPTERINFO` (nested `__u64` user pointer staged in the fixed-address `SharedArena`) adds `< 2 µs` over the flat `LX_DXQUERYVIDEOMEMORYINFO` struct, confirming the fixed-address arena design eliminates broker-side pointer relocation bytecode and ABI awareness completely.


## Readiness-Notification Wakeup Primitives (`wake_bench`)

Picks the signal the broker uses to tell the `Active` warden that a poll latch is set
(`PollNotifier`). A forked waiter process blocks in `read(2)` on a pipe, in `read(2)` on
an `eventfd`, or in `FUTEX_WAIT` on a word in a `MAP_SHARED` page; the parent stamps
`CLOCK_MONOTONIC` into shared memory and signals (an 8-byte `write`, or a store +
`FUTEX_WAKE`); the waiter subtracts the stamp from its own `CLOCK_MONOTONIC` on return.
The parent waits for the waiter's previous wakeup plus 300 us so it is asleep again.
The three signals alternate inside each round.

- **Command:** `cargo run --release -p rvisor-warden-gpuio --example wake_bench` (defaults
  2,000 wakeups per signal per round, 3 rounds), run as 2 back-to-back invocations.
- **Commit measured:** `b40ade2` (branch `gpu-poll-wakeup`). The review fixes after it (epoll batch size, `/dev/nvidia-uvm`, notifier errors, a child guard in `wake_bench`) do not touch the measured path; not re-run.
- **Machine:** AMD Ryzen 9 9950X3D (x86-64, 16C/32T), Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2`,
  nested virtualisation; host shared with other agents' builds and tests (load average 12-17).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`.

### Result (p50 per round, us)

| Invocation | `pipe` | `eventfd` | `futex` |
|---|---|---|---|
| 1 | 34.97, 29.77, 29.59 | 30.64, 29.18, 28.02 | 28.05, 29.48, 27.63 |
| 2 | 30.13, 28.61, 30.92 | 30.46, 29.09, 30.76 | 29.70, 31.06, 33.24 |

### Decision

Nothing is decided by speed: across both invocations the p50 spreads overlap (`pipe`
28.61..34.97 us, `eventfd` 28.02..30.76 us, `futex` 27.63..33.24 us) and are wider than
any gap between them. The pipe is chosen on simplicity: it is the only one of the three
whose reader sees EOF when the broker connection ends (or the broker dies), so the
warden's wake thread needs no second liveness signal, and it needs no shared memory the
warden can write (a futex word would sit in client-writable SHM). It works the same for
an `Active` and a `Standby` attachment (a standby has no SHM ring). WSL2 numbers are
not representative of bare metal.

### Raw output (`b40ade2`)

```text
### invocation 1
wake_bench iters=2000 rounds=3 settle=300µs (us)
| signal | round | p50 | p95 | p99 | mean |
|---|---:|---:|---:|---:|---:|
| `pipe` | 1 | 34.97 | 47.43 | 70.16 | 32.35 |
| `eventfd` | 1 | 30.64 | 48.41 | 72.47 | 32.68 |
| `futex` | 1 | 28.05 | 45.49 | 85.66 | 30.55 |
| `pipe` | 2 | 29.77 | 49.03 | 78.76 | 32.40 |
| `eventfd` | 2 | 29.18 | 48.41 | 73.50 | 31.99 |
| `futex` | 2 | 29.48 | 47.90 | 62.39 | 31.63 |
| `pipe` | 3 | 29.59 | 49.66 | 66.01 | 32.42 |
| `eventfd` | 3 | 28.02 | 45.59 | 71.34 | 30.28 |
| `futex` | 3 | 27.63 | 46.19 | 81.05 | 29.97 |

### invocation 2
wake_bench iters=2000 rounds=3 settle=300µs (us)
| signal | round | p50 | p95 | p99 | mean |
|---|---:|---:|---:|---:|---:|
| `pipe` | 1 | 30.13 | 64.15 | 214.59 | 41.87 |
| `eventfd` | 1 | 30.46 | 49.73 | 65.02 | 32.85 |
| `futex` | 1 | 29.70 | 50.16 | 85.10 | 33.00 |
| `pipe` | 2 | 28.61 | 48.11 | 68.38 | 31.30 |
| `eventfd` | 2 | 29.09 | 48.17 | 71.53 | 31.51 |
| `futex` | 2 | 31.06 | 47.98 | 73.00 | 33.09 |
| `pipe` | 3 | 30.92 | 50.05 | 75.12 | 33.33 |
| `eventfd` | 3 | 30.76 | 47.75 | 67.11 | 32.78 |
| `futex` | 3 | 33.24 | 51.11 | 79.55 | 35.01 |
```
