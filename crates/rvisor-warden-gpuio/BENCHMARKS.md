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

---

## Struct-Embedded FD Translation Wire Design (`IoctlPatch`)

Decides the open question "broker-side struct-embedded FD translation wire design": (a) a compact
patch list carried on the ioctl request itself (ring slot and UDS frame) vs. (b) a dedicated UDS
control RPC for FD-bearing ioctls. Both apply the same patches in the broker (validate, copy the
block into a per-worker guard-paged scratch buffer, patch there, ioctl, restore patched bytes, copy
back); they differ only in whether FD-bearing ioctls may ride the SHM ring.

### Environment & Reproduction

- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16 cores, 32 hardware threads), WSL2 Linux `6.18.58.1-microsoft-standard-WSL2` (nested
  virtualisation), shared with other agents' builds and tests (load average 33–51 during the run).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`.
- **Benchmark:** `examples/patch_bench` (real `BrokerServer` child process with a no-op executor that
  only touches the staged bytes and checks the patched fd, driven by `BrokerClient`; 16,000 timed
  ioctls per cell after 500 warm-up calls per thread).
- **Commands (alternated base/new three times, one round each):**
  - base, commit `cd6e0ea` (bench only, ring/UDS without patch support):
    `cargo run --release -p rvisor-warden-gpuio --example patch_bench -- --rounds 1`
  - new, commit `c7b08db` (`IoctlPatch` in ring slot + UDS; `rvisor-warden-gpuio` unchanged after it
    on this branch): same command.
- `examples/ipc_bench` was not re-run: it benchmarks its own prototype ring (`RingSlot` in
  `examples/ipc_bench/linux.rs`), not the crate's `IoctlRing`, so it cannot observe this change.

### Ring Slot Size

`IoctlSlot` stays **64 B** (one cache line, `const _: () = assert!(size_of::<IoctlSlot>() == 64)`):
the two patches are four `u32` words in what was `_pad: [u32; 4]`. The ring layout version is
unchanged, so N - 1 wardens and brokers map each other's rings; patch support is negotiated through
protocol version 3 (`PATCHES_PROTOCOL_VERSION`), and an old broker rejects `IOCTL_FLAG_PATCHED`
(non-zero flags) instead of ignoring the patches.

### Measured Summary (p50 µs; min–max across the 3 invocations)

| Cell | base `ring_plain` | new `ring_plain` | new `ring_fd` | new `ring_fd_ptr` | base `uds_plain` | new `uds_plain` | new `uds_fd` |
|---|---:|---:|---:|---:|---:|---:|---:|
| 64 B, C=1 | 17.25–20.91 | 0.46–18.44 | 0.52–18.88 | 0.55–18.91 | 108.05–134.10 | 43.45–133.15 | 127.73–141.63 |
| 64 B, C=8 | 0.83–2.02 | 1.21–2.15 | 1.09–2.60 | 0.93–2.46 | 191.16–334.83 | 265.21–338.76 | 268.61–359.96 |
| 16 KiB, C=1 | 0.53–18.33 | 0.63–18.86 | 0.65–18.74 | 0.76–19.03 | 137.23–139.20 | 54.84–136.82 | 114.12–140.08 |
| 16 KiB, C=8 | 1.63–2.15 | 0.59–2.29 | 0.68–3.04 | 0.91–3.17 | 346.21–361.41 | 272.05–334.95 | 325.25–354.64 |

`C=1` ring latency is bimodal on this host: ~0.5 µs when a broker worker is still inside its
256-iteration spin window, ~18 µs when it has parked in `FUTEX_WAIT` (WSL2 wake-up cost).

### Decision

**(a) patches on the request, ring slot included.**

1. **Hot path (no patches):** base and new `ring_plain` overlap completely in every cell (the spread
   is far wider than any gap), so no effect is measurable here; structurally the no-patch path adds
   one predictable branch on each side and no extra stores or loads.
2. **FD-bearing ioctls:** on the ring they cost the same as plain ring ioctls within spread
   (`ring_fd` / `ring_fd_ptr` vs `ring_plain`); over UDS (design (b)) they cost 114–142 µs at C=1 and
   269–360 µs at C=8, i.e. at least 5x slower with no overlap with the ring cells.
3. **Simplicity:** the UDS `Ioctl` frame must carry patches anyway (wardens without a ring fall back
   to UDS), so (b) is (a) minus about twenty lines in `ring.rs`.

*Reopen if:* an ioctl needs more than two struct-embedded values (today at most one pointer plus one
fd), or a bare-metal run shows the private copy (up to `max_ioctl_param_len`) costing measurably on
large patched blocks such as `UVM_MAP_EXTERNAL_ALLOCATION` (9,264 B).

### Raw Output

```text
=== base invocation 1
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     20.91     89.64    113.34       31547
uds_plain         64    1    134.10    178.78    215.58        7275
ring_plain        64    8      2.02      3.55      5.67     1915008
uds_plain         64    8    323.91    766.73   1086.97       21889
ring_plain     16384    1     18.33     74.21     89.54       36129
uds_plain      16384    1    139.20    191.17    270.90        6672
ring_plain     16384    8      2.15      3.70      4.89     2887434
uds_plain      16384    8    346.21    834.57   1226.10       20240
=== new invocation 1
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.46     20.52     79.27      195204
ring_fd           64    1      0.52     23.59     27.87      282048
ring_fd_ptr       64    1      0.55     22.20     46.93      224258
uds_plain         64    1     72.62    198.09    563.50        9391
uds_fd            64    1    127.73    235.96    740.74        6673
ring_plain        64    8      1.21      2.11     22.98     2120823
ring_fd           64    8      1.09      2.46     23.34      802211
ring_fd_ptr       64    8      0.93      2.75     78.17      395190
uds_plain         64    8    332.34    798.05   1193.84       20678
uds_fd            64    8    268.61    731.86   1425.66       23290
ring_plain     16384    1     18.86     76.45     89.13       36392
ring_fd        16384    1     18.32     74.39     86.73       40452
ring_fd_ptr    16384    1     18.91     79.81     95.89       34526
uds_plain      16384    1    136.82    190.73    250.57        7004
uds_fd         16384    1    133.63    187.28    232.62        7205
ring_plain     16384    8      2.18      3.64      4.68     3025402
ring_fd        16384    8      3.04      5.43     19.41     1509956
ring_fd_ptr    16384    8      3.08      5.18      6.68     2149885
uds_plain      16384    8    310.41    740.23   1094.07       22094
uds_fd         16384    8    325.25    780.22   1139.84       21371
=== base invocation 2
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     18.41     80.63     99.54       36521
uds_plain         64    1    130.50    226.89    665.87        6609
ring_plain        64    8      1.15      2.22      3.37     2587154
uds_plain         64    8    334.83    804.01   1199.98       20706
ring_plain     16384    1     16.99     82.40    104.33       42349
uds_plain      16384    1    138.46    204.05    308.95        6775
ring_plain     16384    8      2.13      3.68      4.85     2698645
uds_plain      16384    8    348.86    835.06   1173.16       20122
=== new invocation 2
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     18.44     81.64    105.48       44977
ring_fd           64    1     18.88     77.81     96.05       34497
ring_fd_ptr       64    1     18.91     78.81     97.37       38947
uds_plain         64    1    133.15    180.02    218.77        7327
uds_fd            64    1    138.49    189.54    245.10        6936
ring_plain        64    8      2.15      4.12      5.37     3031493
ring_fd           64    8      2.50      4.69     17.77     1329925
ring_fd_ptr       64    8      2.46      4.44      5.59     2675307
uds_plain         64    8    338.76    814.37   1161.53       20834
uds_fd            64    8    336.05    793.43   1119.91       21185
ring_plain     16384    1     18.68     71.92     90.63       32642
ring_fd        16384    1     18.74     73.94     90.06       33597
ring_fd_ptr    16384    1     19.03     78.04     96.00       30818
uds_plain      16384    1    113.43    154.48    192.13        8522
uds_fd         16384    1    114.12    198.77   1661.74        6251
ring_plain     16384    8      0.59      2.52     24.58      992465
ring_fd        16384    8      0.68      1.63      3.18     1659980
ring_fd_ptr    16384    8      0.91      2.52      6.31     1801256
uds_plain      16384    8    272.05    815.19   1865.53       22246
uds_fd         16384    8    354.64    865.61   1265.38       19731
=== base invocation 3
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     17.25     71.10     87.85       40762
uds_plain         64    1    108.05    172.15    268.63        8239
ring_plain        64    8      0.83      1.47      3.63     1746762
uds_plain         64    8    191.16    664.36   2035.16       27861
ring_plain     16384    1      0.53     25.12     76.78      139997
uds_plain      16384    1    137.23    187.81    238.62        7281
ring_plain     16384    8      1.63      3.36     23.29     1047306
uds_plain      16384    8    361.41    843.62   1347.25       18966
=== new invocation 3
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.72     76.55     95.23       63719
ring_fd           64    1      0.53     25.55     86.45      184568
ring_fd_ptr       64    1      0.59      0.96     19.34      628232
uds_plain         64    1     43.45    173.43   2782.84        8092
uds_fd            64    1    141.63    251.36   1866.00        5194
ring_plain        64    8      2.03      3.96     25.90      718247
ring_fd           64    8      2.60      4.33      5.70     2389407
ring_fd_ptr       64    8      2.23      4.05      5.72     2357329
uds_plain         64    8    265.21    751.40   1658.30       23094
uds_fd            64    8    359.96    834.77   1173.50       19780
ring_plain     16384    1      0.63     78.71     95.69       76594
ring_fd        16384    1      0.65     22.22     93.36      204784
ring_fd_ptr    16384    1      0.76     27.28     81.30      129754
uds_plain      16384    1     54.84    186.00    507.18        9789
uds_fd         16384    1    140.08    201.03    372.93        6464
ring_plain     16384    8      2.29      4.03      5.72     2037950
ring_fd        16384    8      2.71      5.00     29.02     1031096
ring_fd_ptr    16384    8      3.17      5.51      7.40     1776009
uds_plain      16384    8    334.95    843.24   1402.34       19876
uds_fd         16384    8    348.16    831.44   1212.21       20049
```

## Ring Waiters and a Dead Broker (`PEER_CHECK_INTERVAL`)

A warden thread asleep on a ring slot used to wait for ever when the broker process died (nothing
writes `hdr.revoked` or the slot once the broker is gone). The slot wait is now a `FUTEX_WAIT` with
a 100 ms timeout; on a timeout the client polls its control socket for hang-up, and from then on the
waiter and every later ring call fail with `BrokerError::Closed`
(`tests/broker_acceptance.rs::ring_ioctl_fails_when_broker_process_is_killed_mid_call`). The
question for a benchmark is whether the ring's ioctl path got slower.

### Environment & Reproduction

- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16 cores, 32 hardware threads), WSL2 Linux
  `6.18.58.1-microsoft-standard-WSL2` (nested virtualisation), shared with other agents' builds and
  tests: 1-minute load average 133 at the start and 129 at the end of invocations 1–3, 134 and 111
  for invocations 4–6.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`.
- **Benchmark:** `examples/patch_bench` (real `BrokerServer` child, `BrokerClient`, no-op executor;
  16,000 timed ioctls per cell after 500 warm-up calls per thread). `examples/ipc_bench` was not
  used: it benchmarks its own prototype ring, not the crate's `IoctlRing`, so it cannot observe this
  change.
- **Commands (base and new alternated, one round each; three alternations, then three more a
  minute later):**
  - base, commit `fd058b8` (the failing test only; `src/` as on `main` at `d4f58dd`):
    `cargo run --release -p rvisor-warden-gpuio --example patch_bench -- --rounds 1`
  - new, commit `bef4b70` (the timed wait and the socket check): same command.

  Both binaries were built first and then run alternately, so no build of this piece ran between
  invocations. How the two were kept apart was not recorded. To re-run it as recorded: at each
  commit run `cargo build --release -p rvisor-warden-gpuio --example patch_bench` and copy
  `target/release/examples/patch_bench` aside (`patch_bench.base`, `patch_bench.new`), then run
  `<copy> --rounds 1` alternately, base first.

### Measured Summary (p50 µs; min–max across the 6 invocations)

| Cell | base `ring_plain` | new `ring_plain` | base `ring_fd` | new `ring_fd` | base `ring_fd_ptr` | new `ring_fd_ptr` |
|---|---:|---:|---:|---:|---:|---:|
| 64 B, C=1 | 0.82–22.88 | 0.49–23.35 | 0.38–22.53 | 0.43–23.63 | 0.37–2.77 | 0.42–15.66 |
| 64 B, C=8 | 0.67–1.02 | 0.51–0.79 | 0.37–1.43 | 0.62–1.13 | 0.78–0.92 | 0.50–1.10 |
| 16 KiB, C=1 | 0.54–23.30 | 0.38–23.12 | 0.69–23.15 | 0.60–22.64 | 0.77–24.05 | 0.54–23.66 |
| 16 KiB, C=8 | 0.37–0.93 | 0.46–0.81 | 0.82–1.39 | 0.65–1.81 | 0.84–1.52 | 0.72–1.25 |

### Decision

**Nothing is decided by these numbers.** In every cell the base and new ranges overlap and the
spread across invocations is wider than any gap. `C=1` is bimodal on this host, as recorded above
for `IoctlPatch`: about 0.5 µs when the broker worker is still spinning and 11–24 µs when it has
parked, and which of the two an invocation lands in is not controlled (after the first three
invocations three `C=1` cells did not overlap, two with new lower and one with new higher; the next
three removed all of them).

The change is kept on its structure. A call that completes inside the 256-iteration spin runs the
same instructions as before, since the closure is only called after a sleep timed out (or, since
the review, was interrupted by a signal). A call that
parks makes the same one `futex` syscall, now with a relative timeout, so the kernel arms and
cancels one timer per sleep. A call asleep for longer than 100 ms pays one wake-up and one `poll`
per 100 ms. The UDS rows of the raw output do not touch the changed code.

*Reopen if:* a quiet bare-metal run shows the timed `FUTEX_WAIT` costing measurably against the
untimed one on the parked path. The alternative is a thread per connection blocked in `poll` on the
control socket that wakes the slots on hang-up.

### Raw Output

```text
## invocation 1 base
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.82     26.83     40.83       80431
ring_fd           64    1      0.44     25.60     40.31      104391
ring_fd_ptr       64    1      0.40     24.95     39.00      148972
uds_plain         64    1     35.82     65.43    123.23       20814
uds_fd            64    1     35.53     68.24    266.17       13816
ring_plain        64    8      0.70      1.44      2.20     1701818
ring_fd           64    8      0.69      1.74     22.82      835155
ring_fd_ptr       64    8      0.91      1.93      3.02     1788573
uds_plain         64    8    205.45    755.47   4251.70       22470
uds_fd            64    8    288.40   4556.36  16025.84        8008
ring_plain     16384    1     21.72     32.39     76.30       29291
ring_fd        16384    1     15.81     29.76     52.27       61077
ring_fd_ptr    16384    1     19.07     33.88     67.78       40777
uds_plain      16384    1     39.23    140.22   2918.64        8416
uds_fd         16384    1     36.89     84.41   1249.70       11981
ring_plain     16384    8      0.55     15.22     31.79      514841
ring_fd        16384    8      1.39     16.17     42.30      592218
ring_fd_ptr    16384    8      1.21      2.67     16.32      908534
uds_plain      16384    8    284.28    702.35   2291.14       22093
uds_fd         16384    8    236.68    684.32   4146.66       21447
## invocation 1 new
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.49     26.39     38.32      108354
ring_fd           64    1      0.50     25.88     39.02      143669
ring_fd_ptr       64    1      0.66      1.09     16.84      573541
uds_plain         64    1     40.01     82.44    268.09       17480
uds_fd            64    1     42.83     89.73    947.93       12060
ring_plain        64    8      0.51      1.90     24.39      808501
ring_fd           64    8      0.72      1.30     22.38      764902
ring_fd_ptr       64    8      0.50      1.81     24.00      623414
uds_plain         64    8    217.59    841.12   5054.02       19365
uds_fd            64    8    246.67    661.80   4385.85       22588
ring_plain     16384    1     13.97     28.86     43.30       74788
ring_fd        16384    1      1.18      1.98      4.43      611499
ring_fd_ptr    16384    1     15.22     31.24     49.76       67278
uds_plain      16384    1     43.22    107.73   1033.22       11200
uds_fd         16384    1     41.28    102.85   1542.80       10597
ring_plain     16384    8      0.76      2.37     22.44      873448
ring_fd        16384    8      1.29      2.52      4.37     1700549
ring_fd_ptr    16384    8      1.05      1.79     11.63     1065757
uds_plain      16384    8    175.89    461.29   2683.13       31226
uds_fd         16384    8    268.55    598.34   1084.66       24019
## invocation 2 base
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     15.83     28.34     50.59       64529
ring_fd           64    1      0.61     26.29     41.69      119919
ring_fd_ptr       64    1      0.40     25.95     46.71      107108
uds_plain         64    1     36.96    158.30   1614.16       10104
uds_fd            64    1     40.07    124.56   1331.26       10883
ring_plain        64    8      0.86      2.27     43.53      737957
ring_fd           64    8      0.86     19.07     29.16      449979
ring_fd_ptr       64    8      0.83      2.11     23.10      919116
uds_plain         64    8    148.81    450.11   3636.93       32436
uds_fd            64    8    162.46    480.23   3396.93       30060
ring_plain     16384    1     22.11     28.43     47.15       52365
ring_fd        16384    1     23.15     36.46     60.62       45257
ring_fd_ptr    16384    1     24.05     33.93     49.16       40801
uds_plain      16384    1     36.34     68.41    150.62       18574
uds_fd         16384    1     35.91     66.06    120.44       21029
ring_plain     16384    8      0.93     19.82     24.57      467849
ring_fd        16384    8      1.26      3.25     12.36     1752357
ring_fd_ptr    16384    8      1.52      3.04     27.34      828783
uds_plain      16384    8    195.20    551.97   3474.60       27835
uds_fd         16384    8    147.66    477.70   1802.22       35439
## invocation 2 new
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.50     25.49     43.14       91803
ring_fd           64    1      0.43      0.55      0.68     1215024
ring_fd_ptr       64    1      0.54     27.71     48.01       79561
uds_plain         64    1     39.56     80.64    298.67       15947
uds_fd            64    1     33.51     66.30    411.41       16197
ring_plain        64    8      0.72      1.63     21.05      967391
ring_fd           64    8      0.77      1.72     18.48     1125552
ring_fd_ptr       64    8      0.88      1.65     17.59      753842
uds_plain         64    8    138.92    399.42    796.61       40553
uds_fd            64    8    164.94    585.37   1586.39       31826
ring_plain     16384    1      0.38     23.40     32.03      190236
ring_fd        16384    1      0.65     24.45     37.65      148775
ring_fd_ptr    16384    1      0.67     29.43     50.42       76929
uds_plain      16384    1     35.18     65.04    141.87       21678
uds_fd         16384    1     37.15     69.88    179.26       18676
ring_plain     16384    8      0.81      2.65     26.43      945565
ring_fd        16384    8      1.81      5.05     20.82      989666
ring_fd_ptr    16384    8      1.25      2.98     26.72      584002
uds_plain      16384    8    214.09    649.47   2789.60       26221
uds_fd         16384    8    180.52    492.31    842.46       34229
## invocation 3 base
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     21.83     28.73     46.61       49409
ring_fd           64    1     22.53     32.51     53.87       42551
ring_fd_ptr       64    1      0.37      0.50      5.16      667144
uds_plain         64    1     36.29     67.71    153.81       19882
uds_fd            64    1     38.65     73.11    128.91       19346
ring_plain        64    8      0.84      1.76      6.68     1780082
ring_fd           64    8      0.43      1.81     15.77     1500047
ring_fd_ptr       64    8      0.78      1.60      8.22     1180645
uds_plain         64    8    132.14    372.77   2793.80       36555
uds_fd            64    8    173.16    481.73   2364.62       31293
ring_plain     16384    1     22.25     31.55     58.25       48704
ring_fd        16384    1      1.16     27.55     46.47       90567
ring_fd_ptr    16384    1      0.77     24.70     36.65      152201
uds_plain      16384    1     36.66     77.73    188.83       18326
uds_fd         16384    1     41.14     87.91    299.24       13927
ring_plain     16384    8      0.54      2.77     31.08      735165
ring_fd        16384    8      1.03      2.55     25.89     1104576
ring_fd_ptr    16384    8      1.19      4.15     29.52      541408
uds_plain      16384    8    172.92    542.37   1283.62       32054
uds_fd         16384    8    182.72    607.17   3266.54       26959
## invocation 3 new
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.53     14.34     32.19      327821
ring_fd           64    1     14.93     28.01     44.84       71155
ring_fd_ptr       64    1      0.81      1.06      6.04      643596
uds_plain         64    1     39.29     89.75    258.82       18111
uds_fd            64    1     40.36     83.09    230.41       17270
ring_plain        64    8      0.78      2.00     24.00      688174
ring_fd           64    8      0.62      1.69     17.38     1336810
ring_fd_ptr       64    8      0.97      2.13     31.80     1059860
uds_plain         64    8    147.79    406.80   2636.89       35425
uds_fd            64    8    200.14    568.65   2986.88       26143
ring_plain     16384    1      0.58      0.77      1.46     1428575
ring_fd        16384    1     15.77     30.00     46.65       66424
ring_fd_ptr    16384    1      1.01     25.93     38.25      146680
uds_plain      16384    1     36.54     89.95    180.98       19362
uds_fd         16384    1     32.31     71.21    160.82       20648
ring_plain     16384    8      0.78      1.61      4.59     1694864
ring_fd        16384    8      1.06      4.74     50.73      527798
ring_fd_ptr    16384    8      0.72      2.07     20.06     1084731
uds_plain      16384    8    134.35    399.82   2822.70       36522
uds_fd         16384    8    261.87    680.28   2632.47       23241
## invocation 4 base
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     11.49     70.51     96.12       51635
ring_fd           64    1      0.38     54.54     97.68       78914
ring_fd_ptr       64    1      2.77     28.13     47.02       73038
uds_plain         64    1     37.54     74.84    460.95       14116
uds_fd            64    1     38.53     99.31    542.52       14269
ring_plain        64    8      0.71      2.06      3.73     1855079
ring_fd           64    8      0.37     12.60     32.32      565276
ring_fd_ptr       64    8      0.85      1.83     14.50      898493
uds_plain         64    8    227.24    639.48   2810.30       25148
uds_fd            64    8    167.60    564.98   3889.47       27743
ring_plain     16384    1     23.30     30.28     54.76       43492
ring_fd        16384    1      1.37     26.40     41.93       98015
ring_fd_ptr    16384    1     14.86     30.41     49.22       73026
uds_plain      16384    1     34.16     68.81    185.03       20352
uds_fd         16384    1     37.37     66.47    125.30       20067
ring_plain     16384    8      0.37     29.74     97.00      499512
ring_fd        16384    8      1.08      3.93     48.47      681105
ring_fd_ptr    16384    8      0.84      1.14     14.32      985818
uds_plain      16384    8    229.07    510.04    776.81       30896
uds_fd         16384    8    140.96    415.55   2311.27       37550
## invocation 4 new
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     17.86     30.23     50.45       59100
ring_fd           64    1      0.96     27.62     45.54       88060
ring_fd_ptr       64    1      0.43     26.67     45.84      100928
uds_plain         64    1     37.31     78.93    188.52       20943
uds_fd            64    1     42.45     80.62    185.69       18338
ring_plain        64    8      0.74      1.84     25.23      702106
ring_fd           64    8      1.13      2.63     24.72      858075
ring_fd_ptr       64    8      0.75     13.64     31.10      370484
uds_plain         64    8    214.87    642.20   2804.52       25543
uds_fd            64    8    164.94    448.75   1041.05       34389
ring_plain     16384    1      0.56     15.25     33.74      253657
ring_fd        16384    1      1.09     26.23     43.82      116333
ring_fd_ptr    16384    1      1.16     29.32     61.26       97036
uds_plain      16384    1     37.73     67.67    104.35       20621
uds_fd         16384    1     29.66     58.67    108.61       23344
ring_plain     16384    8      0.46      0.88     15.58     1647429
ring_fd        16384    8      0.65     13.05     27.38      401375
ring_fd_ptr    16384    8      1.12     14.63     27.31      462242
uds_plain      16384    8    199.02    568.19   2524.87       27454
uds_fd         16384    8    189.89    458.60   1094.63       33102
## invocation 5 base
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     22.88     33.31     62.16       42873
ring_fd           64    1      0.40     26.39     46.97      109484
ring_fd_ptr       64    1      0.95     29.12     58.71       79377
uds_plain         64    1     38.11    101.46    492.73       15673
uds_fd            64    1     45.18     99.97    300.69       14360
ring_plain        64    8      1.02      1.90      3.19     1925786
ring_fd           64    8      1.43      2.45     17.87      813496
ring_fd_ptr       64    8      0.92      2.23     21.65      817442
uds_plain         64    8    161.35    378.62    554.47       42700
uds_fd            64    8    168.93    480.95   2851.97       30635
ring_plain     16384    1      0.54     67.97     94.54      127550
ring_fd        16384    1      0.69     24.19     82.36      189203
ring_fd_ptr    16384    1     21.35     89.77    107.14       25990
uds_plain      16384    1    124.97    167.46    218.66        9125
uds_fd         16384    1     63.70    228.33   1081.88        8078
ring_plain     16384    8      0.61     35.97     62.02      470841
ring_fd        16384    8      0.97      1.89     22.22      794774
ring_fd_ptr    16384    8      1.07      2.05     13.82      964627
uds_plain      16384    8    143.58    430.25   2405.13       36098
uds_fd         16384    8    221.62    657.17   3209.03       24900
## invocation 5 new
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.53     23.56     29.79      175620
ring_fd           64    1      0.80     26.46     44.95      111849
ring_fd_ptr       64    1      0.42      3.74     15.56      795030
uds_plain         64    1     36.50     63.60     99.03       21700
uds_fd            64    1     37.09     65.63    109.51       20316
ring_plain        64    8      0.62      1.43     25.47     1433105
ring_fd           64    8      0.83      1.44     16.01      962559
ring_fd_ptr       64    8      0.89      2.17     15.66     1032208
uds_plain         64    8    169.62    506.56   3818.28       27825
uds_fd            64    8    168.42    471.02    986.11       33351
ring_plain     16384    1     23.12     31.78     62.90       41459
ring_fd        16384    1      0.60      1.57     22.13      415795
ring_fd_ptr    16384    1      0.54     25.86     40.38      125969
uds_plain      16384    1     39.00     92.83    443.67       14390
uds_fd         16384    1     37.35     73.31    152.00       19380
ring_plain     16384    8      0.60      1.32     15.84      645027
ring_fd        16384    8      1.10      2.44     25.90      829011
ring_fd_ptr    16384    8      1.07      3.82     49.11      690821
uds_plain      16384    8    150.63    529.17   3451.26       30318
uds_fd         16384    8    190.19    907.25   5525.82       19622
## invocation 6 base
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     14.38     27.88     51.21       60026
ring_fd           64    1     16.15     29.86     51.12       62574
ring_fd_ptr       64    1      0.81     28.10     56.04       96974
uds_plain         64    1     38.10     91.43    434.93       15282
uds_fd            64    1     38.91    108.58    281.03       16445
ring_plain        64    8      0.67      1.34     22.96      688657
ring_fd           64    8      0.91      2.65     22.79     1107526
ring_fd_ptr       64    8      0.82      1.92     24.50      460925
uds_plain         64    8    167.53    512.98   3499.72       29564
uds_fd            64    8    192.26    585.39   4213.67       25124
ring_plain     16384    1     21.35     28.34     47.27       60857
ring_fd        16384    1     21.03     30.54     50.80       58401
ring_fd_ptr    16384    1     17.02     30.46     54.16       55091
uds_plain      16384    1     39.08     76.62    183.73       17690
uds_fd         16384    1     37.84    106.67    394.20       14928
ring_plain     16384    8      0.53      2.54     24.75      620841
ring_fd        16384    8      0.82      2.26     21.69      448815
ring_fd_ptr    16384    8      1.32      2.80      4.45     1524724
uds_plain      16384    8    192.21    611.65   5021.60       23141
uds_fd         16384    8    288.28    678.76   4552.28       20103
## invocation 6 new
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1     23.35     34.13     64.96       34073
ring_fd           64    1     23.63     34.71     65.34       30939
ring_fd_ptr       64    1     15.66     31.27     69.61       45245
uds_plain         64    1     39.73     90.40    327.80       12521
uds_fd            64    1     35.57     60.55     91.91       22700
ring_plain        64    8      0.79     21.82     44.90      312206
ring_fd           64    8      0.94      2.44     23.28      858966
ring_fd_ptr       64    8      1.10     17.81     33.98      409364
uds_plain         64    8    212.49    505.46   1029.98       31021
uds_fd            64    8    221.35    552.48   1020.42       29248
ring_plain     16384    1      0.53     25.62     98.66      191721
ring_fd        16384    1     22.64     36.59     92.12       45473
ring_fd_ptr    16384    1     23.66     38.38     76.91       40480
uds_plain      16384    1     34.34     60.84    109.66       20371
uds_fd         16384    1     29.28     60.69    118.76       23711
ring_plain     16384    8      0.51      1.50     12.53     1783563
ring_fd        16384    8      0.88      2.17      3.52      994159
ring_fd_ptr    16384    8      0.87      2.30     24.11      876019
uds_plain      16384    8    154.16    467.23   3943.86       30060
uds_fd         16384    8    142.27    404.56   2844.63       34422
```

## Ring pre-sleep spin: a time bound against the count of 256 (gpu roadmap Step 18)

Both sides of the broker ring spin before they sleep on a futex: the client waiting for its completion, and a broker
worker waiting for work. The spin was 256 iterations of the pause instruction. This record compares that count with
time budgets from 2 us to 200 us, in one binary, and decides the default.

- **Commands** (each three times back to back, one release build, no `nice`):
  1. `target/release/examples/ipc_bench --clock-cost`
  2. `target/release/examples/ipc_bench --spin-sweep --budgets-us 2,5,10,20,50,100,200`
  3. `target/release/examples/ipc_bench --idle-cost --budgets-us 2,5,10,20,50,100,200 --waits 200 --idle-ms 1000`
  4. `target/release/examples/native_gpu_probe --only q2 --spin-ns 2000,5000,10000,20000,50000,100000,200000`
  5. `SCOREBOARD_SPLIT=1 SCOREBOARD_RUNS=5 SPLIT_SPIN_NS=20000,50000 crates/rvisor-warden-gpu/tools/native_gpu_scoreboard.sh`
  6. after the default changed: `target/release/examples/native_gpu_probe --only q2` with no knob set, then with
     `RVISOR_GPUIO_SPIN=256`, alternating, three times.
  The examples are built with `cargo build --release -p rvisor-warden-gpuio --example ipc_bench --example native_gpu_probe`.
- **Commit:** 1 to 5 at `081a154a2b0a2e86d25decb40cf1dc14c5bafd58` (the default was still 256 iterations there); 6 at `ed2b977e820933db74328944a551270a926231a9` (the default is 20 us).
  The runs were made in a copy of the tree without `.git`, so the scripts print `commit: unknown`.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`; CUDA toolkit 13.4 (`nvcc` 13.4.92) and
  `runsc release-20261123.2` for the scoreboard's workloads and its `runsc` column.
- **Machine:** a shared x86-64 cloud virtual machine: 32 vCPUs (AMD EPYC 7R13), 248 GiB RAM, one NVIDIA L40S, Ubuntu
  24.04.5, Linux 7.0.0, NVIDIA open kernel module and userspace 615.71.09, no `/dev/kvm`. Other builds ran on it
  throughout. One-minute load average before and after: clock cost 6.19 and 6.19; spin sweep 6.19 and 6.74; idle cost 6.74 and 5.78; `q2` 9.53 and 10.89; the three scoreboards 11.46 and 22.17, 22.17 and 16.04, 16.04 and 16.17; the run after the change 6.87 and 6.64. Not bare metal: differences within a run and their spread
  across repeats are the result.

### What a clock read costs, and the stride

`Instant::now()` costs 25.56 to 25.70 ns and one spin iteration (a load and a pause) 18.55 to 18.87 ns, over 15 rounds
of a million. So 256 iterations are about 4.75 us on this CPU. A timed spin that reads the clock every `stride`
iterations costs, per iteration and per stride (lowest to highest of three repeats):

| stride | ns per iteration | ns per stride |
|---:|---|---|
| 1 | 40.00 to 40.35 | 40.0 to 40.3 |
| 4 | 24.05 to 24.11 | 96.2 to 96.4 |
| 8 | 21.42 to 21.49 | 171.4 to 171.9 |
| 16 | 20.14 to 20.20 | 322.3 to 323.2 |
| 32 | 19.47 to 19.57 | 623.1 to 626.3 |
| 64 | 19.16 to 19.17 | 1226.1 to 1227.1 |
| 128 | 19.04 to 19.08 | 2437.3 to 2442.0 |

The ring reads the clock every 16 iterations (`SPIN_CLOCK_STRIDE`): the completion and revocation checks still run on
every iteration, and the deadline is overshot by at most one stride.

### Two processes, a broker and a client, with a simulated ioctl of 0, 8 and 25 us (`--spin-sweep`)

p50 in us (p95 in brackets), repeats 1 / 2 / 3:

| budget | 0 us of work | 8 us of work | 25 us of work |
|---|---|---|---|
| `iters=256` | 0.46 [0.60] / 0.48 [0.61] / 0.47 [0.61] | 18.13 [29.09] / 18.08 [29.26] / 18.03 [27.45] | 33.77 [48.07] / 33.72 [48.94] / 33.64 [46.88] |
| `2us` | 0.47 [0.62] / 18.71 [29.65] / 0.50 [18.87] | 26.99 [33.10] / 27.93 [41.86] / 26.49 [35.67] | 44.50 [52.43] / 46.22 [57.61] / 43.94 [56.91] |
| `5us` | 0.50 [0.65] / 0.46 [0.60] / 0.81 [1.21] | 18.45 [30.57] / 18.85 [29.77] / 9.30 [34.42] | 34.26 [49.12] / 34.41 [49.21] / 34.77 [54.24] |
| `10us` | 0.45 [0.61] / 0.46 [0.59] / 0.46 [0.58] | 8.48 [8.64] / 8.53 [8.68] / 8.52 [8.66] | 33.27 [34.15] / 33.45 [36.09] / 33.58 [36.26] |
| `20us` | 0.46 [0.62] / 0.47 [0.62] / 0.46 [0.59] | 8.52 [8.66] / 8.52 [8.67] / 8.48 [8.63] | 31.87 [36.04] / 34.57 [36.93] / 31.38 [35.99] |
| `50us` | 0.42 [0.59] / 0.48 [0.60] / 0.45 [0.58] | 8.48 [8.65] / 8.51 [8.65] / 8.50 [8.65] | 25.49 [25.70] / 25.52 [25.68] / 25.51 [25.69] |
| `100us` | 0.46 [0.57] / 0.48 [0.59] / 0.48 [0.60] | 8.51 [8.64] / 8.53 [8.66] / 8.53 [8.68] | 25.52 [25.67] / 25.53 [25.67] / 25.54 [26.19] |
| `200us` | 0.48 [0.60] / 0.46 [0.58] / 0.46 [0.59] | 8.53 [8.66] / 8.50 [8.65] / 8.51 [8.65] | 25.54 [25.69] / 25.50 [25.67] / 25.51 [25.66] |

### CPU per wait that ends in a sleep, and an idle broker (`--idle-cost`)

CPU time in us per wait, repeats 1 / 2 / 3, for a worker and a client whose wait outlasts the budget and sleeps; and the
CPU time of an idle broker with 8 workers over 1000 ms:

| budget | worker, us per wait | client, us per wait | idle broker, us in 1000 ms |
|---|---|---|---|
| `iters=256` | 19.10 / 24.21 / 22.22 | 19.06 / 19.03 / 22.85 | 0.0 / 0.0 / 0.0 |
| `2us` | 14.71 / 14.59 / 15.65 | 15.09 / 21.45 / 29.58 | 0.0 / 0.0 / 0.0 |
| `5us` | 18.15 / 18.25 / 19.87 | 24.35 / 24.24 / 22.74 | 0.0 / 0.0 / 0.0 |
| `10us` | 22.57 / 23.13 / 23.63 | 23.09 / 24.23 / 23.67 | 0.0 / 0.0 / 0.0 |
| `20us` | 29.68 / 31.95 / 29.91 | 32.55 / 35.59 / 30.45 | 0.0 / 0.0 / 0.0 |
| `50us` | 58.99 / 59.98 / 59.80 | 61.38 / 59.58 / 61.66 | 0.0 / 0.0 / 0.0 |
| `100us` | 109.74 / 112.08 / 109.53 | 113.14 / 110.63 / 111.80 | 0.0 / 0.0 / 0.0 |
| `200us` | 209.57 / 210.81 / 209.92 | 212.82 / 216.70 / 210.61 | 0.0 / 0.0 / 0.0 |

### Real controls on the L40S through the broker (`q2`)

Ring p50 minus direct p50 in us (direct p50 / ring p50; ring p95), repeats 1 | 2 | 3. Each figure is the median of three
rounds of 2000 calls.

`NV0000_CTRL_CMD_SYSTEM_GET_FEATURES`, about 8.2 us in the driver:

| budget | repeat 1 | repeat 2 | repeat 3 |
|---|---|---|---|
| `iters=256` | +12.58 (8.27 / 20.85; p95 37.32) | +13.14 (8.21 / 21.35; p95 39.99) | +12.84 (8.17 / 21.01; p95 28.16) |
| `2us` | +18.39 (8.13 / 26.52; p95 32.80) | +19.31 (8.21 / 27.52; p95 37.30) | +26.56 (10.88 / 37.44; p95 48.20) |
| `5us` | +9.51 (8.22 / 17.73; p95 27.92) | +12.79 (8.17 / 20.96; p95 28.39) | +12.15 (8.14 / 20.29; p95 28.82) |
| `10us` | +0.43 (8.25 / 8.68; p95 9.99) | +0.56 (8.17 / 8.73; p95 26.68) | +0.42 (8.13 / 8.55; p95 8.99) |
| `20us` | +0.39 (8.15 / 8.54; p95 8.72) | +0.68 (11.02 / 11.70; p95 15.45) | -0.56 (10.54 / 9.98; p95 13.68) |
| `50us` | +0.34 (8.19 / 8.53; p95 8.77) | +0.33 (8.23 / 8.56; p95 8.80) | -0.97 (11.01 / 10.04; p95 12.66) |
| `100us` | +0.35 (8.16 / 8.51; p95 8.76) | +0.37 (8.22 / 8.59; p95 8.83) | -1.79 (10.50 / 8.71; p95 9.07) |
| `200us` | +0.39 (8.15 / 8.54; p95 8.91) | +0.39 (8.21 / 8.60; p95 8.85) | +0.43 (8.24 / 8.67; p95 8.98) |

`NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2`, about 2.3 us in the driver:

| budget | repeat 1 | repeat 2 | repeat 3 |
|---|---|---|---|
| `iters=256` | +0.42 (2.30 / 2.72; p95 4.18) | +0.36 (2.30 / 2.66; p95 3.62) | -0.62 (3.36 / 2.74; p95 2.97) |
| `2us` | +17.29 (2.42 / 19.71; p95 24.03) | +21.92 (2.29 / 24.21; p95 31.51) | +31.71 (3.43 / 35.14; p95 44.79) |
| `5us` | +0.39 (2.30 / 2.69; p95 3.37) | +0.36 (2.30 / 2.66; p95 3.08) | +0.78 (2.28 / 3.06; p95 3.23) |
| `10us` | +0.39 (2.29 / 2.68; p95 2.89) | +0.64 (2.41 / 3.05; p95 3.36) | +0.37 (2.30 / 2.67; p95 3.25) |
| `20us` | +0.37 (2.41 / 2.78; p95 2.89) | -0.61 (3.35 / 2.74; p95 3.36) | +0.31 (2.41 / 2.72; p95 3.30) |
| `50us` | +0.39 (2.29 / 2.68; p95 2.85) | +0.56 (3.17 / 3.73; p95 4.43) | +0.41 (2.31 / 2.72; p95 3.90) |
| `100us` | +0.28 (2.40 / 2.68; p95 2.83) | +0.39 (2.30 / 2.69; p95 2.87) | +0.49 (2.30 / 2.79; p95 3.33) |
| `200us` | +0.39 (2.30 / 2.69; p95 2.91) | +0.29 (2.41 / 2.70; p95 2.87) | +0.45 (2.30 / 2.75; p95 3.38) |

### Split scoreboard: `nvidia-smi` and two CUDA programs through the interposer, proxy and broker

Wall ms, median [min-max] of 5 runs, invocations 1 / 2 / 3. Every cell was correct in all three invocations.

| workload | column | invocation 1 | invocation 2 | invocation 3 |
|---|---|---|---|---|
| `nvidia-smi` | native | 40 [30-66] | 29 [28-29] | 28 [27-29] |
| `nvidia-smi` | interposed, 256 iterations | 69 [45-87] | 44 [43-46] | 42 [41-45] |
| `nvidia-smi` | interposed, 20 us | 72 [46-113] | 43 [41-46] | 41 [39-42] |
| `nvidia-smi` | interposed, 50 us | 85 [45-190] | 42 [40-43] | 42 [39-44] |
| `nvidia-smi` | interposed, 262144 iterations | 75 [43-106] | 44 [41-44] | 44 [39-45] |
| `cuda_plain` | native | 349 [316-512] | 364 [340-398] | 306 [290-398] |
| `cuda_plain` | interposed, 256 iterations | 393 [335-438] | 408 [341-458] | 380 [341-396] |
| `cuda_plain` | interposed, 20 us | 359 [339-417] | 409 [370-453] | 394 [355-412] |
| `cuda_plain` | interposed, 50 us | 381 [350-602] | 382 [363-435] | 390 [371-422] |
| `cuda_plain` | interposed, 262144 iterations | 373 [343-374] | 394 [369-420] | 379 [314-420] |
| `cuda_uvm` | native | 388 [376-443] | 349 [312-391] | 348 [344-370] |
| `cuda_uvm` | interposed, 256 iterations | 481 [352-514] | 372 [330-407] | 387 [343-436] |
| `cuda_uvm` | interposed, 20 us | 479 [335-569] | 390 [325-418] | 397 [344-407] |
| `cuda_uvm` | interposed, 50 us | 460 [375-528] | 364 [323-404] | 367 [345-418] |
| `cuda_uvm` | interposed, 262144 iterations | 504 [343-588] | 379 [305-383] | 371 [328-427] |

The broker's hop (time from ring submission to completion, minus the native time of the same calls), ms summed over the
workload's calls, invocations 1 / 2 / 3:

| workload | 256 iterations | 20 us | 50 us | 262144 iterations |
|---|---|---|---|---|
| `nvidia-smi` | 1.9 / 1.3 / 1.5 | 3.2 / 0.8 / 0.8 | 2.3 / 0.4 / 0.5 | 0.2 / 0.1 / 0.0 |
| `cuda_plain` | 9.8 / 14.1 / 17.8 | 6.2 / 12.0 / 9.2 | 3.6 / 4.4 / 10.3 | -3.5 / 2.7 / 0.8 |
| `cuda_uvm` | 29.1 / 10.2 / 15.6 | 35.6 / 6.9 / 11.1 | 20.9 / 6.9 / 4.9 | 20.3 / -3.6 / -0.8 |

### After the default changed

Ring p50 minus direct p50 in us (direct p50 / ring p50; ring p95), repeats 1 | 2 | 3, alternating in one run:

| control | setting | repeat 1 | repeat 2 | repeat 3 |
|---|---|---|---|---|
| `GET_FEATURES` | default, 20 us | +0.31 (8.23 / 8.54; p95 8.76) | +0.32 (8.23 / 8.55; p95 8.81) | +0.38 (8.20 / 8.58; p95 8.79) |
| `GET_FEATURES` | `RVISOR_GPUIO_SPIN=256` | +23.36 (8.14 / 31.50; p95 35.06) | +17.92 (8.16 / 26.08; p95 28.33) | +10.11 (8.16 / 18.27; p95 28.06) |
| `GET_BUILD_VERSION_V2` | default, 20 us | +0.39 (2.29 / 2.68; p95 2.80) | +0.45 (2.31 / 2.76; p95 3.30) | +0.43 (2.30 / 2.73; p95 3.24) |
| `GET_BUILD_VERSION_V2` | `RVISOR_GPUIO_SPIN=256` | +0.36 (2.30 / 2.66; p95 3.24) | +0.35 (2.30 / 2.65; p95 2.94) | +0.37 (2.30 / 2.67; p95 2.81) |

### What Is Decided vs Open

- **Decided: the spin is bounded by time, not by a count.** 256 iterations are about 4.75 us on this CPU. A control
  that takes 8.2 us in the driver outlasts that, so both sides slept and each call paid a futex wake: +12.58 to +13.14 us
  over a direct call in the three repeats (+10.11 to +23.36 us in the later run). At every budget from 10 us up the same
  control pays between -1.79 and +0.68 us. The ranges are disjoint. The two-process benchmark agrees: with 8 us of work,
  18.03 to 18.13 us at 256 iterations against 8.48 to 8.53 us from 10 us up. The 2.3 us control and the 0 us case do not
  move. A count of pause instructions is also a different length of time on every CPU, which a time bound is not.
- **Interim: the default is 20 us (`DEFAULT_SPIN_BUDGET_NS`).** It is a choice with margin over the longest real control
  measured, not a measured optimum, and stands until the 20 us or 50 us question below is answered: called directly, that control's p50 is 8.13 to 11.02 us and its p99 12.47 to
  34.80 us over the 30 measurements here (under 17.4 us in 25 of them), so 20 us covers its median with room and most
  of its tail. 10 us is not separated from 20 us by anything here. The run after the change confirms the default behaves as the 20 us rows do: +0.31 to
  +0.38 us on the 8.2 us control.
- **What it costs.** A wait that outlasts the budget and sleeps uses more CPU than before: a worker 29.68 to 31.95 us
  per wait at 20 us against 19.10 to 24.21 us at 256 iterations, a client 30.45 to 35.59 us against 19.03 to 22.85 us.
  An idle broker uses none at any budget (0.0 us in 1000 ms, every repeat). A 2 us budget is not a candidate: it is
  slower than the count with 8 and 25 us of work and on both real controls, in every repeat. It does use less worker
  CPU per wait that sleeps (14.59 to 15.65 us).
- **Not decided: anything about wall time.** In the split scoreboard the spreads within an invocation and across the
  three invocations are wider than the gaps between 256 iterations, 20 us, 50 us and 262144 iterations on all three
  workloads (the load average was 11.5 to 22.2 during them).
- **Not decided: the broker's hop summed over a real workload.** 20 us is below 256 iterations in 7 of the 9
  invocation cells and above it in 2, and the repeats overlap. Spinning 262144 iterations (about 4.9 ms) leaves a hop
  between -3.6 and 2.7 ms in 8 of the 9 cells (20.3 ms in the other), against 0.4 to 20.9 ms at 50 us, so part of the
  hop comes from calls longer than 50 us, where both sides sleep at either budget the scoreboard ran.
- **Open: 20 us or 50 us.** With 25 us of simulated work, 50 us gives 25.49 to 25.52 us against 31.38 to 34.57 us at
  20 us, disjoint, and costs 58.99 to 59.98 us of worker CPU per wait that sleeps. Choosing needs the distribution of
  real call durations between 20 and 50 us in CUDA workloads, which the scoreboard does not print (it lists the five
  most expensive kinds per workload). Until then the smaller budget stands.
- **Open: the same question for the workspace's other rings**, which also spin a count of iterations
  (`rvisor-ring`, and the data and pager clients built on it). Not measured here; not this crate's to change.

### Not Measured Here

- arm64 (the pause instruction and the clock read both differ there) and Intel x86-64.
- Bare metal, or a host without other load.
- The rvisor sandbox end to end: the scoreboard's interposed columns run a native process through the proxy and broker,
  without the rvisor kernel.
- What the longer spin does to other sandboxes on a host whose CPUs are all busy.
- `torch_work` and the scoreboard's `runsc` on KVM column (no CUDA-enabled PyTorch and no `/dev/kvm` on this host).

### Raw output

Verbatim, except that absolute paths under the invoking user's private toolchain directory are replaced by `$CUDA_HOME`,
`$RUNSC` and `$TOOLS`. `nvidia-smi` identity fields are redacted by the scoreboard script itself.

<details>
<summary>`ipc_bench --clock-cost`, three repeats (click to expand)</summary>

```text
load_before: 6.19
=== repeat 1 ===
clock_cost iters=1000000 rounds=5
round=1 instant_now_ns=25.70 spin_iter_ns=18.57
round=2 instant_now_ns=25.60 spin_iter_ns=18.56
round=3 instant_now_ns=25.60 spin_iter_ns=18.57
round=4 instant_now_ns=25.62 spin_iter_ns=18.87
round=5 instant_now_ns=25.59 spin_iter_ns=18.55

stride_sweep iters=1000000
stride        ns/iter      ns/stride
1               40.35           40.3
4               24.05           96.2
8               21.49          171.9
16              20.14          322.3
32              19.50          624.1
64              19.16         1226.1
128             19.04         2437.3
=== repeat 2 ===
clock_cost iters=1000000 rounds=5
round=1 instant_now_ns=25.63 spin_iter_ns=18.57
round=2 instant_now_ns=25.64 spin_iter_ns=18.55
round=3 instant_now_ns=25.59 spin_iter_ns=18.55
round=4 instant_now_ns=25.59 spin_iter_ns=18.83
round=5 instant_now_ns=25.56 spin_iter_ns=18.55

stride_sweep iters=1000000
stride        ns/iter      ns/stride
1               40.18           40.2
4               24.11           96.4
8               21.42          171.4
16              20.20          323.2
32              19.57          626.3
64              19.17         1227.1
128             19.08         2442.0
=== repeat 3 ===
clock_cost iters=1000000 rounds=5
round=1 instant_now_ns=25.57 spin_iter_ns=18.57
round=2 instant_now_ns=25.62 spin_iter_ns=18.55
round=3 instant_now_ns=25.64 spin_iter_ns=18.57
round=4 instant_now_ns=25.60 spin_iter_ns=18.85
round=5 instant_now_ns=25.61 spin_iter_ns=18.55

stride_sweep iters=1000000
stride        ns/iter      ns/stride
1               40.00           40.0
4               24.05           96.2
8               21.48          171.9
16              20.15          322.4
32              19.47          623.1
64              19.17         1227.0
128             19.05         2437.9
load_after: 6.19
```

</details>

<details>
<summary>`ipc_bench --spin-sweep`, three repeats (click to expand)</summary>

```text
load_before: 6.19
=== repeat 1 ===
spin_sweep_shm_futex payload=64B stride=16
budget        conc     p50_us     p95_us     p99_us        ops/s
iters=256        1       0.78       1.32      12.13       879325
2us              1       1.07      24.84      33.43       116726
5us              1       0.75       1.29       3.03      1055705
10us             1       0.76       1.23       1.48      1103624
20us             1       0.72       1.12       1.43      1188158
50us             1       0.76       1.32       1.54       974417
100us            1       0.78       1.29       1.58       950034
200us            1       0.72       1.25       1.48      1150587
iters=256        4       1.28       1.95       2.38      2654306
2us              4       1.34       2.05       2.71      2509103
5us              4       1.18       1.73       2.04      2857357
10us             4       1.31       1.95       2.61      2478395
20us             4       1.32       1.98       2.49      2545097
50us             4       1.14       1.86       2.41      1903679
100us            4       1.29       1.97       2.68      2470614
200us            4       1.32       2.03       2.73      2513289

spin_sweep_ioctl_ring two_process_broker stride=16
budget          work     p50_us     p95_us     p99_us      ops/s
iters=256        0us       0.46       0.60       0.71    1961592
iters=256        8us      18.13      29.09      39.54      55139
iters=256       25us      33.77      48.07      58.12      28189
2us              0us       0.47       0.62       2.81    1672052
2us              8us      26.99      33.10      41.70      35898
2us             25us      44.50      52.43      59.39      21883
5us              0us       0.50       0.65       0.80    1781280
5us              8us      18.45      30.57      37.07      54715
5us             25us      34.26      49.12      52.69      27492
10us             0us       0.45       0.61       0.67    1998242
10us             8us       8.48       8.64      14.96     115163
10us            25us      33.27      34.15      43.64      29765
20us             0us       0.46       0.62       0.69    1901076
20us             8us       8.52       8.66      11.69     115302
20us            25us      31.87      36.04      46.09      30302
50us             0us       0.42       0.59       0.66    2117380
50us             8us       8.48       8.65      11.92     116277
50us            25us      25.49      25.70      30.57      38996
100us            0us       0.46       0.57       0.66    1966848
100us            8us       8.51       8.64      15.59     115463
100us           25us      25.52      25.67      29.57      38955
200us            0us       0.48       0.60       0.67    1867193
200us            8us       8.53       8.66      11.72     115696
200us           25us      25.54      25.69      28.36      38999
=== repeat 2 ===
spin_sweep_shm_futex payload=64B stride=16
budget        conc     p50_us     p95_us     p99_us        ops/s
iters=256        1       0.76       1.26       3.48      1020283
2us              1       3.05      28.73      36.59        88297
5us              1       0.77       1.34       2.96      1024376
10us             1       0.71       1.23       1.51      1147651
20us             1       0.74       1.25       1.50      1101956
50us             1       0.76       1.24       1.48      1108803
100us            1       0.79       1.24       1.51      1076410
200us            1       0.76       1.25       1.49      1103975
iters=256        4       1.08       1.74       2.11      2994268
2us              4       1.32       2.07      22.82      1317913
5us              4       1.29       2.04       2.77      2360670
10us             4       1.14       1.80       2.14      2948067
20us             4       1.25       1.94       2.66      2520428
50us             4       1.30       1.99       2.51      2615284
100us            4       1.31       2.01       2.58      2533928
200us            4       1.28       1.97       2.64      2563891

spin_sweep_ioctl_ring two_process_broker stride=16
budget          work     p50_us     p95_us     p99_us      ops/s
iters=256        0us       0.48       0.61       0.72    1854011
iters=256        8us      18.08      29.26      40.10      57218
iters=256       25us      33.72      48.94      58.23      28053
2us              0us      18.71      29.65      40.85      62347
2us              8us      27.93      41.86      50.88      33417
2us             25us      46.22      57.61      66.29      20990
5us              0us       0.46       0.60       0.71    1892656
5us              8us      18.85      29.77      39.32      49121
5us             25us      34.41      49.21      55.38      26446
10us             0us       0.46       0.59       0.74    1909753
10us             8us       8.53       8.68      10.95     114885
10us            25us      33.45      36.09      48.60      29279
20us             0us       0.47       0.62       0.70    1929113
20us             8us       8.52       8.67      13.85     115272
20us            25us      34.57      36.93      47.28      29654
50us             0us       0.48       0.60       0.67    1872026
50us             8us       8.51       8.65      15.24     115312
50us            25us      25.52      25.68      31.31      38916
100us            0us       0.48       0.59       0.67    1827591
100us            8us       8.53       8.66      13.74     115322
100us           25us      25.53      25.67      29.23      38993
200us            0us       0.46       0.58       0.65    2007780
200us            8us       8.50       8.65       9.69     114834
200us           25us      25.50      25.67      30.28      39004
=== repeat 3 ===
spin_sweep_shm_futex payload=64B stride=16
budget        conc     p50_us     p95_us     p99_us        ops/s
iters=256        1       0.76       1.31       3.98       938766
2us              1       0.83      22.67      29.33       173015
5us              1       0.76       1.27       1.56      1061973
10us             1       0.77       1.33       1.63      1031111
20us             1       0.76       1.24       1.48      1112648
50us             1       0.74       1.22       1.48      1112526
100us            1       0.76       1.28       1.53      1104543
200us            1       0.76       1.23       1.50      1024003
iters=256        4       1.31       2.01       2.56      2457760
2us              4       1.34       2.04       2.78      2446153
5us              4       1.32       1.98       2.52      2569771
10us             4       1.25       1.95       2.57      3380086
20us             4       1.03       1.67       2.06      3113708
50us             4       1.14       1.75       2.10      2913171
100us            4       1.28       1.95       2.56      2469715
200us            4       1.30       1.96       2.69      2513542

spin_sweep_ioctl_ring two_process_broker stride=16
budget          work     p50_us     p95_us     p99_us      ops/s
iters=256        0us       0.47       0.61       0.68    1937317
iters=256        8us      18.03      27.45      33.73      51698
iters=256       25us      33.64      46.88      52.27      28554
2us              0us       0.50      18.87      21.80     276539
2us              8us      26.49      35.67      47.21      36241
2us             25us      43.94      56.91      66.09      21927
5us              0us       0.81       1.21       1.50    1078949
5us              8us       9.30      34.42      46.91      62226
5us             25us      34.77      54.24      60.73      25025
10us             0us       0.46       0.58       0.67    1927133
10us             8us       8.52       8.66      12.90     114994
10us            25us      33.58      36.26      49.47      29209
20us             0us       0.46       0.59       0.64    2003586
20us             8us       8.48       8.63      12.49     115502
20us            25us      31.38      35.99      44.13      31061
50us             0us       0.45       0.58       0.65    2014597
50us             8us       8.50       8.65       8.78     116026
50us            25us      25.51      25.69      29.51      38995
100us            0us       0.48       0.60       0.66    1752298
100us            8us       8.53       8.68      22.29     111282
100us           25us      25.54      26.19      39.09      38431
200us            0us       0.46       0.59       0.67    1930845
200us            8us       8.51       8.65      14.22     115763
200us           25us      25.51      25.66      29.22      39003
load_after: 6.74
```

</details>

<details>
<summary>`ipc_bench --idle-cost`, three repeats (click to expand)</summary>

```text
load_before: 6.74
=== repeat 1 ===
idle_cost waits=200 idle_ms=1000 workers=8 stride=16
budget          worker_cpu_us    client_cpu_us     idle_cpu_us  idle_cpu%
iters=256               19.10            19.06             0.0    0.0000%
2us                     14.71            15.09             0.0    0.0000%
5us                     18.15            24.35             0.0    0.0000%
10us                    22.57            23.09             0.0    0.0000%
20us                    29.68            32.55             0.0    0.0000%
50us                    58.99            61.38             0.0    0.0000%
100us                  109.74           113.14             0.0    0.0000%
200us                  209.57           212.82             0.0    0.0000%
=== repeat 2 ===
idle_cost waits=200 idle_ms=1000 workers=8 stride=16
budget          worker_cpu_us    client_cpu_us     idle_cpu_us  idle_cpu%
iters=256               24.21            19.03             0.0    0.0000%
2us                     14.59            21.45             0.0    0.0000%
5us                     18.25            24.24             0.0    0.0000%
10us                    23.13            24.23             0.0    0.0000%
20us                    31.95            35.59             0.0    0.0000%
50us                    59.98            59.58             0.0    0.0000%
100us                  112.08           110.63             0.0    0.0000%
200us                  210.81           216.70             0.0    0.0000%
=== repeat 3 ===
idle_cost waits=200 idle_ms=1000 workers=8 stride=16
budget          worker_cpu_us    client_cpu_us     idle_cpu_us  idle_cpu%
iters=256               22.22            22.85             0.0    0.0000%
2us                     15.65            29.58             0.0    0.0000%
5us                     19.87            22.74             0.0    0.0000%
10us                    23.63            23.67             0.0    0.0000%
20us                    29.91            30.45             0.0    0.0000%
50us                    59.80            61.66             0.0    0.0000%
100us                  109.53           111.80             0.0    0.0000%
200us                  209.92           210.61             0.0    0.0000%
load_after: 5.78
```

</details>

<details>
<summary>`native_gpu_probe --only q2 --spin-ns ...`, three repeats (click to expand)</summary>

```text
load_before: 9.53
=== repeat 1 ===
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop spin compare

  -- q2 RVISOR_GPUIO_SPIN=256
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.53us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.84us p95=1.00us p99=1.25us mean=0.90us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=29.79us p95=47.55us p99=57.27us mean=34.00us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.53us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.85us p95=0.97us p99=1.09us mean=0.88us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=29.96us p95=46.39us p99=56.62us mean=33.46us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.93us p95=1.11us p99=1.41us mean=1.03us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=29.95us p95=41.64us p99=50.84us mean=32.17us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.51us median_p99=0.52us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.85us p50_spread=0.84..0.93us median_p95=1.00us median_p99=1.25us delta_vs_direct=+0.34us
  hop FIONREAD(pipe) summary broker_uds       median_p50=29.95us p50_spread=29.79..29.96us median_p95=46.39us median_p99=56.62us delta_vs_direct=+29.44us
    root clients: direct=0xc1d02967 broker=0xc1d02968
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.26us p95=9.05us p99=17.32us mean=8.51us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=19.52us p95=31.50us p99=40.70us mean=20.88us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=48.62us p95=65.02us p99=79.55us mean=49.14us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.27us p95=8.56us p99=16.43us mean=8.48us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=20.85us p95=39.05us p99=48.17us mean=23.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=50.40us p95=68.16us p99=81.47us mean=52.99us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.49us p95=11.38us p99=27.02us mean=9.77us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=26.17us p95=37.32us p99=46.65us mean=25.40us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=47.63us p95=68.12us p99=78.91us mean=49.86us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.27us p50_spread=8.26..8.49us median_p95=9.05us median_p99=17.32us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=20.85us p50_spread=19.52..26.17us median_p95=37.32us median_p99=46.65us delta_vs_direct=+12.58us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=48.62us p50_spread=47.63..50.40us median_p95=68.12us median_p99=79.55us delta_vs_direct=+40.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=3.29us p95=3.51us p99=3.66us mean=3.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.72us p95=4.18us p99=20.89us mean=3.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=37.82us p95=58.52us p99=72.58us mean=40.71us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.30us p95=3.44us p99=3.59us mean=2.70us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.70us p95=4.06us p99=24.23us mean=3.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=35.88us p95=55.40us p99=65.73us mean=38.47us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.30us p95=3.37us p99=3.59us mean=2.47us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.76us p95=4.33us p99=33.18us mean=3.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=36.92us p95=50.74us p99=61.59us mean=38.89us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.30..3.29us median_p95=3.44us median_p99=3.59us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.72us p50_spread=2.70..2.76us median_p95=4.18us median_p99=24.23us delta_vs_direct=+0.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=36.92us p50_spread=35.88..37.82us median_p95=55.40us median_p99=65.73us delta_vs_direct=+34.62us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=2000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.84us p95=1.01us p99=17.33us mean=1.21us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=28.94us p95=36.91us p99=47.34us mean=29.98us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.86us p95=16.83us p99=17.78us mean=2.96us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=28.94us p95=36.26us p99=45.80us mean=29.94us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.85us p95=17.38us p99=18.95us mean=4.43us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=29.04us p95=36.54us p99=45.16us mean=29.98us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.51us median_p99=0.52us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.85us p50_spread=0.84..0.86us median_p95=16.83us median_p99=17.78us delta_vs_direct=+0.34us
  hop FIONREAD(pipe) summary broker_uds       median_p50=28.94us p50_spread=28.94..29.04us median_p95=36.54us median_p99=45.80us delta_vs_direct=+28.43us
    root clients: direct=0xc1d02969 broker=0xc1d0296a
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.13us p95=8.23us p99=13.18us mean=8.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=26.51us p95=32.80us p99=43.07us mean=27.56us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=39.16us p95=49.17us p99=57.32us mean=40.55us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.13us p95=8.19us p99=12.23us mean=8.23us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=26.52us p95=31.95us p99=40.91us mean=27.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=39.26us p95=49.33us p99=57.74us mean=40.64us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.13us p95=8.30us p99=13.03us mean=8.29us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=26.63us p95=34.40us p99=46.13us mean=27.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=39.47us p95=50.33us p99=62.41us mean=40.88us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.13us p50_spread=8.13..8.13us median_p95=8.23us median_p99=13.03us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=26.52us p50_spread=26.51..26.63us median_p95=32.80us median_p99=43.07us delta_vs_direct=+18.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=39.26us p50_spread=39.16..39.47us median_p95=49.33us median_p99=57.74us delta_vs_direct=+31.13us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.42us p95=2.44us p99=2.45us mean=2.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=19.71us p95=24.07us p99=36.61us mean=20.08us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=31.90us p95=41.96us p99=55.05us mean=33.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.40us p95=2.43us p99=3.09us mean=2.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=19.48us p95=24.03us p99=32.88us mean=18.68us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=32.07us p95=42.40us p99=55.20us mean=33.53us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.42us p95=2.45us p99=2.46us mean=2.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=19.91us p95=23.84us p99=37.97us mean=20.60us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=32.28us p95=53.77us p99=65.58us mean=36.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.42us p50_spread=2.40..2.42us median_p95=2.44us median_p99=2.46us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=19.71us p50_spread=19.48..19.91us median_p95=24.03us median_p99=36.61us delta_vs_direct=+17.29us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=32.07us p50_spread=31.90..32.28us median_p95=42.40us median_p99=55.20us delta_vs_direct=+29.65us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=5000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.73us p95=0.82us p99=0.88us mean=0.74us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.92us p95=1.11us p99=1.26us mean=0.96us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=29.51us p95=45.19us p99=54.35us mean=33.00us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.86us p95=1.05us p99=1.16us mean=0.90us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=29.23us p95=37.97us p99=49.34us mean=30.31us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.82us p95=0.97us p99=1.15us mean=0.88us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=35.96us p95=45.95us p99=64.13us mean=36.05us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.73us median_p95=0.51us median_p99=0.52us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.86us p50_spread=0.82..0.92us median_p95=1.05us median_p99=1.16us delta_vs_direct=+0.35us
  hop FIONREAD(pipe) summary broker_uds       median_p50=29.51us p50_spread=29.23..35.96us median_p95=45.19us median_p99=54.35us delta_vs_direct=+29.00us
    root clients: direct=0xc1d0296b broker=0xc1d0296c
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.23us p95=8.45us p99=16.85us mean=8.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=17.73us p95=27.90us p99=37.32us mean=18.97us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=39.15us p95=48.72us p99=56.69us mean=40.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.22us p95=8.30us p99=14.90us mean=8.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=20.27us p95=37.23us p99=47.85us mean=22.50us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=44.57us p95=66.16us p99=83.98us mean=47.71us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.21us p95=8.29us p99=14.15us mean=8.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=16.78us p95=27.92us p99=35.23us mean=17.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=43.78us p95=62.43us p99=67.83us mean=47.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.22us p50_spread=8.21..8.23us median_p95=8.30us median_p99=14.90us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=17.73us p50_spread=16.78..20.27us median_p95=27.92us median_p99=37.32us delta_vs_direct=+9.51us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=43.78us p50_spread=39.15..44.57us median_p95=62.43us median_p99=67.83us delta_vs_direct=+35.56us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.30us p95=2.35us p99=3.18us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.75us p95=3.85us p99=4.52us mean=2.92us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=36.87us p95=57.57us p99=79.29us mean=40.14us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.32us p95=2.44us p99=2.58us mean=2.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.69us p95=3.22us p99=4.46us mean=2.87us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=39.66us p95=49.36us p99=59.47us mean=40.29us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.29us p95=2.43us p99=2.44us mean=2.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.69us p95=3.37us p99=20.07us mean=3.06us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=35.12us p95=50.23us p99=69.41us mean=38.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.29..2.32us median_p95=2.43us median_p99=2.58us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.69us p50_spread=2.69..2.75us median_p95=3.37us median_p99=4.52us delta_vs_direct=+0.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=36.87us p50_spread=35.12..39.66us median_p95=50.23us median_p99=69.41us delta_vs_direct=+34.57us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=10000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.68us p95=0.76us p99=0.84us mean=0.73us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.87us p95=1.23us p99=1.46us mean=0.95us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=38.31us p95=48.50us p99=62.24us mean=38.91us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.85us p95=1.19us p99=1.62us mean=0.94us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=46.07us p95=65.14us p99=77.64us mean=47.41us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.74us p95=0.76us p99=0.78us mean=0.77us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=1.11us p95=1.35us p99=1.67us mean=1.25us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=55.42us p95=72.99us p99=85.21us mean=55.32us
  hop FIONREAD(pipe) summary direct           median_p50=0.68us p50_spread=0.51..0.74us median_p95=0.76us median_p99=0.78us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.87us p50_spread=0.85..1.11us median_p95=1.23us median_p99=1.62us delta_vs_direct=+0.19us
  hop FIONREAD(pipe) summary broker_uds       median_p50=46.07us p50_spread=38.31..55.42us median_p95=65.14us median_p99=77.64us delta_vs_direct=+45.39us
    root clients: direct=0xc1d02970 broker=0xc1d02971
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=11.11us p95=11.86us p99=33.93us mean=11.45us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.68us p95=9.99us p99=37.63us mean=9.56us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=50.97us p95=79.04us p99=101.58us mean=54.22us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.22us p95=8.30us p99=14.86us mean=8.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.53us p95=9.46us p99=25.53us mean=8.91us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=39.53us p95=56.40us p99=63.31us mean=41.77us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.25us p95=8.31us p99=12.59us mean=8.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=9.92us p95=11.40us p99=30.00us mean=10.07us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=38.79us p95=49.15us p99=57.53us mean=40.11us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.25us p50_spread=8.22..11.11us median_p95=8.31us median_p99=14.86us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.68us p50_spread=8.53..9.92us median_p95=9.99us median_p99=30.00us delta_vs_direct=+0.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=39.53us p50_spread=38.79..50.97us median_p95=56.40us median_p99=63.31us delta_vs_direct=+31.28us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.29us p95=2.40us p99=3.33us mean=2.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.67us p95=2.82us p99=3.00us mean=2.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=31.52us p95=40.44us p99=48.75us mean=32.83us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.29us p95=3.47us p99=3.68us mean=2.45us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.68us p95=2.89us p99=3.44us mean=2.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=32.04us p95=41.05us p99=50.19us mean=33.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.31us p95=2.44us p99=2.46us mean=2.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=3.02us p95=3.69us p99=4.10us mean=3.14us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=32.08us p95=41.01us p99=52.42us mean=33.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.29us p50_spread=2.29..2.31us median_p95=2.44us median_p99=3.33us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.68us p50_spread=2.67..3.02us median_p95=2.89us median_p99=3.44us delta_vs_direct=+0.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=32.04us p50_spread=31.52..32.08us median_p95=41.01us median_p99=50.19us delta_vs_direct=+29.75us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=20000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.53us mean=0.52us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.85us p95=1.04us p99=1.19us mean=0.90us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=22.95us p95=34.52us p99=42.81us mean=22.71us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.67us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.88us p95=1.08us p99=1.16us mean=0.92us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=23.00us p95=33.20us p99=39.85us mean=22.72us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.84us p95=1.01us p99=1.11us mean=0.87us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=22.84us p95=34.55us p99=39.34us mean=22.34us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.52us median_p99=0.53us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.85us p50_spread=0.84..0.88us median_p95=1.04us median_p99=1.16us delta_vs_direct=+0.34us
  hop FIONREAD(pipe) summary broker_uds       median_p50=22.95us p50_spread=22.84..23.00us median_p95=34.52us median_p99=39.85us delta_vs_direct=+22.44us
    root clients: direct=0xc1d02972 broker=0xc1d02973
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.15us p95=8.22us p99=13.04us mean=8.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.53us p95=8.72us p99=15.66us mean=8.72us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=39.59us p95=46.85us p99=57.30us mean=40.51us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.16us p95=8.22us p99=13.91us mean=8.27us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.55us p95=8.72us p99=14.68us mean=8.70us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=39.44us p95=47.27us p99=56.28us mean=40.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.15us p95=8.20us p99=13.47us mean=8.24us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.54us p95=8.83us p99=15.31us mean=8.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=39.78us p95=48.94us p99=59.67us mean=40.84us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.15us p50_spread=8.15..8.16us median_p95=8.22us median_p99=13.47us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.54us p50_spread=8.53..8.55us median_p95=8.72us median_p99=15.31us delta_vs_direct=+0.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=39.59us p50_spread=39.44..39.78us median_p95=47.27us median_p99=57.30us delta_vs_direct=+31.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.36us p95=2.44us p99=3.22us mean=2.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.79us p95=3.35us p99=3.50us mean=2.85us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=30.85us p95=38.45us p99=48.74us mean=29.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.41us p95=2.44us p99=3.47us mean=2.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.78us p95=2.89us p99=3.14us mean=2.81us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=30.67us p95=37.78us p99=47.36us mean=29.65us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.41us p95=2.44us p99=3.23us mean=2.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.76us p95=2.89us p99=3.13us mean=2.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=31.16us p95=37.88us p99=46.31us mean=30.07us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.41us p50_spread=2.36..2.41us median_p95=2.44us median_p99=3.23us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.78us p50_spread=2.76..2.79us median_p95=2.89us median_p99=3.14us delta_vs_direct=+0.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=30.85us p50_spread=30.67..31.16us median_p95=37.88us median_p99=47.36us delta_vs_direct=+28.44us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=50000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.53us mean=0.53us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.94us p95=1.08us p99=1.17us mean=0.94us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=17.58us p95=24.11us p99=33.10us mean=18.97us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.51us mean=0.51us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.85us p95=1.04us p99=1.15us mean=0.90us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=16.34us p95=23.50us p99=28.33us mean=18.27us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.51us mean=0.51us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.94us p95=1.09us p99=1.20us mean=0.94us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=16.29us p95=23.55us p99=29.92us mean=18.25us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.51us median_p99=0.51us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.94us p50_spread=0.85..0.94us median_p95=1.08us median_p99=1.17us delta_vs_direct=+0.43us
  hop FIONREAD(pipe) summary broker_uds       median_p50=16.34us p50_spread=16.29..17.58us median_p95=23.55us median_p99=29.92us delta_vs_direct=+15.83us
    root clients: direct=0xc1d02974 broker=0xc1d02975
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.19us p95=8.25us p99=14.62us mean=8.51us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.53us p95=8.76us p99=15.59us mean=8.87us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=29.32us p95=35.63us p99=45.00us mean=30.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.20us p95=8.26us p99=15.85us mean=8.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.53us p95=8.77us p99=14.54us mean=8.66us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=29.13us p95=36.15us p99=46.57us mean=30.07us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.18us p95=8.25us p99=14.24us mean=8.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.53us p95=8.80us p99=14.85us mean=8.67us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=29.21us p95=35.62us p99=42.73us mean=30.11us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.19us p50_spread=8.18..8.20us median_p95=8.25us median_p99=14.62us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.53us p50_spread=8.53..8.53us median_p95=8.77us median_p99=14.85us delta_vs_direct=+0.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=29.21us p50_spread=29.13..29.32us median_p95=35.63us median_p99=45.00us delta_vs_direct=+21.02us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.30us p95=2.32us p99=2.37us mean=2.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.68us p95=2.82us p99=3.07us mean=2.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=20.65us p95=26.65us p99=34.21us mean=20.98us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.29us p95=2.35us p99=3.33us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.68us p95=2.85us p99=3.33us mean=2.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=20.63us p95=26.27us p99=33.87us mean=20.99us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.29us p95=2.40us p99=3.30us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.67us p95=2.90us p99=3.39us mean=2.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=20.65us p95=26.34us p99=34.40us mean=20.98us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.29us p50_spread=2.29..2.30us median_p95=2.35us median_p99=3.30us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.68us p50_spread=2.67..2.68us median_p95=2.85us median_p99=3.33us delta_vs_direct=+0.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=20.65us p50_spread=20.63..20.65us median_p95=26.34us median_p99=34.21us delta_vs_direct=+18.36us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=100000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.54us mean=0.53us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.86us p95=1.06us p99=1.15us mean=0.90us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=22.54us p95=24.50us p99=37.04us mean=21.59us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.83us p95=1.04us p99=1.18us mean=0.89us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=22.60us p95=23.76us p99=34.81us mean=21.26us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.53us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.85us p95=1.04us p99=1.18us mean=0.89us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=22.55us p95=23.61us p99=34.35us mean=21.16us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.52us median_p99=0.53us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.85us p50_spread=0.83..0.86us median_p95=1.04us median_p99=1.18us delta_vs_direct=+0.34us
  hop FIONREAD(pipe) summary broker_uds       median_p50=22.55us p50_spread=22.54..22.60us median_p95=23.76us median_p99=34.81us delta_vs_direct=+22.04us
    root clients: direct=0xc1d02976 broker=0xc1d02977
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.16us p95=8.27us p99=13.04us mean=8.27us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.51us p95=8.76us p99=15.36us mean=8.66us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=29.10us p95=34.67us p99=43.90us mean=29.89us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.17us p95=8.26us p99=13.77us mean=8.27us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.54us p95=8.76us p99=13.93us mean=8.68us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=29.09us p95=34.60us p99=42.75us mean=29.84us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.16us p95=8.26us p99=16.36us mean=8.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.51us p95=8.75us p99=15.09us mean=8.66us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=29.05us p95=34.51us p99=42.34us mean=29.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.16us p50_spread=8.16..8.17us median_p95=8.26us median_p99=13.77us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.51us p50_spread=8.51..8.54us median_p95=8.76us median_p99=15.09us delta_vs_direct=+0.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=29.09us p50_spread=29.05..29.10us median_p95=34.60us median_p99=42.75us delta_vs_direct=+20.93us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.41us p95=2.43us p99=2.45us mean=2.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.68us p95=2.80us p99=2.94us mean=2.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=21.64us p95=27.59us p99=34.76us mean=22.03us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.29us p95=2.34us p99=2.43us mean=2.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.68us p95=2.83us p99=3.13us mean=2.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=22.35us p95=27.24us p99=36.45us mean=23.02us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.40us p95=2.42us p99=2.45us mean=2.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.69us p95=3.38us p99=3.49us mean=2.78us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=22.54us p95=26.73us p99=34.75us mean=22.54us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.40us p50_spread=2.29..2.41us median_p95=2.42us median_p99=2.45us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.68us p50_spread=2.68..2.69us median_p95=2.83us median_p99=3.13us delta_vs_direct=+0.28us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=22.35us p50_spread=21.64..22.54us median_p95=27.24us median_p99=34.76us delta_vs_direct=+19.95us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=200000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.70us mean=0.53us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.85us p95=1.02us p99=1.12us mean=0.88us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=22.68us p95=24.70us p99=34.38us mean=21.64us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.84us p95=1.00us p99=1.06us mean=0.87us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=22.72us p95=23.59us p99=33.37us mean=21.15us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.84us p95=1.01us p99=1.24us mean=0.87us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=20.07us p95=23.19us p99=32.54us mean=20.48us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.51us median_p99=0.52us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.84us p50_spread=0.84..0.85us median_p95=1.01us median_p99=1.12us delta_vs_direct=+0.33us
  hop FIONREAD(pipe) summary broker_uds       median_p50=22.68us p50_spread=20.07..22.72us median_p95=23.59us median_p99=33.37us delta_vs_direct=+22.17us
    root clients: direct=0xc1d02978 broker=0xc1d02979
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.15us p95=8.22us p99=12.70us mean=8.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.53us p95=8.91us p99=17.08us mean=8.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=32.98us p95=39.19us p99=48.98us mean=33.12us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.15us p95=8.20us p99=13.22us mean=8.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.55us p95=8.74us p99=15.76us mean=8.71us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=33.31us p95=40.25us p99=49.36us mean=33.98us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.16us p95=8.32us p99=13.74us mean=8.27us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.54us p95=11.49us p99=21.36us mean=8.98us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=29.35us p95=36.29us p99=48.07us mean=30.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.15us p50_spread=8.15..8.16us median_p95=8.22us median_p99=13.22us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.54us p50_spread=8.53..8.55us median_p95=8.91us median_p99=17.08us delta_vs_direct=+0.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=32.98us p50_spread=29.35..33.31us median_p95=39.19us median_p99=48.98us delta_vs_direct=+24.83us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.30us p95=2.44us p99=2.46us mean=2.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.68us p95=2.80us p99=2.97us mean=2.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=23.67us p95=30.25us p99=40.10us mean=23.62us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.29us p95=2.34us p99=3.32us mean=2.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.69us p95=2.91us p99=3.40us mean=2.75us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=24.08us p95=31.92us p99=44.44us mean=24.77us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.30us p95=2.35us p99=3.16us mean=2.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.69us p95=3.27us p99=3.46us mean=2.77us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=20.87us p95=33.36us p99=39.15us mean=23.52us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.29..2.30us median_p95=2.35us median_p99=3.16us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.69us p50_spread=2.68..2.69us median_p95=2.91us median_p99=3.40us delta_vs_direct=+0.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=23.67us p50_spread=20.87..24.08us median_p95=31.92us median_p99=40.10us delta_vs_direct=+21.37us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
  RESULT q2 rm hop spin compare: ok

native_gpu_probe: done, 0 probe(s) reported errors
=== repeat 2 ===
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop spin compare

  -- q2 RVISOR_GPUIO_SPIN=256
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.64us p99=0.64us mean=0.53us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.89us p95=1.07us p99=1.19us mean=0.94us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=29.41us p95=50.65us p99=64.49us mean=34.73us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.53us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.84us p95=1.10us p99=1.28us mean=0.90us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=32.18us p95=50.38us p99=64.02us mean=35.65us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.91us p95=1.05us p99=1.28us mean=0.99us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=34.47us p95=43.09us p99=59.34us mean=35.29us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.52us median_p99=0.53us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.89us p50_spread=0.84..0.91us median_p95=1.07us median_p99=1.28us delta_vs_direct=+0.38us
  hop FIONREAD(pipe) summary broker_uds       median_p50=32.18us p50_spread=29.41..34.47us median_p95=50.38us median_p99=64.02us delta_vs_direct=+31.67us
    root clients: direct=0xc1d0297a broker=0xc1d0297b
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.14us p95=8.20us p99=13.71us mean=8.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=25.90us p95=39.99us p99=56.70us mean=26.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=39.20us p95=50.01us p99=63.41us mean=40.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.21us p95=8.31us p99=13.92us mean=8.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=19.99us p95=27.39us p99=34.79us mean=20.52us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=44.37us p95=68.82us p99=85.44us mean=48.52us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=10.94us p95=11.62us p99=32.25us mean=11.20us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=21.35us p95=46.16us p99=56.36us mean=25.27us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=59.93us p95=83.57us p99=100.17us mean=61.93us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.21us p50_spread=8.14..10.94us median_p95=8.31us median_p99=13.92us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=21.35us p50_spread=19.99..25.90us median_p95=39.99us median_p99=56.36us delta_vs_direct=+13.14us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=44.37us p50_spread=39.20..59.93us median_p95=68.82us median_p99=85.44us delta_vs_direct=+36.16us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.31us p95=2.45us p99=2.47us mean=2.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.94us p95=3.62us p99=3.80us mean=3.06us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=40.90us p95=51.62us p99=64.65us mean=39.64us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.30us p95=2.41us p99=2.44us mean=2.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.66us p95=4.14us p99=16.08us mean=3.08us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=37.03us p95=49.96us p99=63.85us mean=38.17us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.30us p95=2.44us p99=3.27us mean=2.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.66us p95=3.61us p99=17.13us mean=2.98us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=47.50us p95=60.89us p99=74.17us mean=46.72us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.30..2.31us median_p95=2.44us median_p99=2.47us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.66us p50_spread=2.66..2.94us median_p95=3.62us median_p99=16.08us delta_vs_direct=+0.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=40.90us p50_spread=37.03..47.50us median_p95=51.62us median_p99=64.65us delta_vs_direct=+38.60us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=2000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.53us mean=0.53us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.96us p95=18.41us p99=26.79us mean=9.02us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=43.36us p95=59.90us p99=72.00us mean=46.07us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.64us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.88us p95=1.25us p99=23.55us mean=1.40us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=37.04us p95=47.91us p99=62.46us mean=36.07us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.84us p95=24.24us p99=26.56us mean=4.57us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=43.59us p95=52.35us p99=65.84us mean=43.38us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.52us median_p99=0.53us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.88us p50_spread=0.84..0.96us median_p95=18.41us median_p99=26.56us delta_vs_direct=+0.37us
  hop FIONREAD(pipe) summary broker_uds       median_p50=43.36us p50_spread=37.04..43.59us median_p95=52.35us median_p99=65.84us delta_vs_direct=+42.85us
    root clients: direct=0xc1d0297c broker=0xc1d0297d
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.21us p95=8.33us p99=13.89us mean=8.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=33.11us p95=37.30us p99=52.02us mean=32.89us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=53.01us p95=68.13us p99=80.23us mean=51.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.21us p95=10.61us p99=17.03us mean=8.52us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=27.49us p95=42.65us p99=51.77us mean=30.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=44.46us p95=56.02us p99=66.08us mean=45.59us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.15us p95=8.22us p99=14.14us mean=8.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=27.52us p95=34.52us p99=48.79us mean=29.75us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=42.60us p95=52.26us p99=64.31us mean=43.05us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.21us p50_spread=8.15..8.21us median_p95=8.33us median_p99=14.14us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=27.52us p50_spread=27.49..33.11us median_p95=37.30us median_p99=51.77us delta_vs_direct=+19.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=44.46us p50_spread=42.60..53.01us median_p95=56.02us median_p99=66.08us delta_vs_direct=+36.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.29us p95=2.43us p99=2.44us mean=2.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=24.21us p95=30.81us p99=40.11us mean=23.90us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=43.42us p95=55.72us p99=67.77us mean=43.83us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.28us p95=2.39us p99=2.42us mean=2.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=24.45us p95=31.96us p99=46.33us mean=24.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=42.73us p95=55.31us p99=66.82us mean=43.17us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.29us p95=2.43us p99=2.44us mean=2.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=19.55us p95=31.51us p99=38.85us mean=21.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=46.96us p95=63.79us p99=77.25us mean=47.41us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.29us p50_spread=2.28..2.29us median_p95=2.43us median_p99=2.44us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=24.21us p50_spread=19.55..24.45us median_p95=31.51us median_p99=40.11us delta_vs_direct=+21.92us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=43.42us p50_spread=42.73..46.96us median_p95=55.72us median_p99=67.77us delta_vs_direct=+41.13us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=5000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.70us p95=0.77us p99=0.79us mean=0.71us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=1.11us p95=30.25us p99=34.59us mean=3.92us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=50.85us p95=66.29us p99=79.31us mean=51.03us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.75us p95=0.80us p99=0.82us mean=0.77us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=1.12us p95=1.34us p99=4.10us mean=1.42us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=46.73us p95=65.52us p99=75.80us mean=50.00us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.70us p95=0.77us p99=0.79us mean=0.71us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=1.10us p95=1.29us p99=1.52us mean=1.23us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=49.97us p95=66.46us p99=77.90us mean=49.32us
  hop FIONREAD(pipe) summary direct           median_p50=0.70us p50_spread=0.70..0.75us median_p95=0.77us median_p99=0.79us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=1.11us p50_spread=1.10..1.12us median_p95=1.34us median_p99=4.10us delta_vs_direct=+0.41us
  hop FIONREAD(pipe) summary broker_uds       median_p50=49.97us p50_spread=46.73..50.85us median_p95=66.29us median_p99=77.90us delta_vs_direct=+49.27us
    root clients: direct=0xc1d0297e broker=0xc1d0297f
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=10.91us p95=11.54us p99=36.71us mean=11.24us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=34.98us p95=52.35us p99=66.43us mean=36.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=43.53us p95=63.28us p99=72.09us mean=46.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.17us p95=8.25us p99=13.49us mean=8.28us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=18.87us p95=28.06us p99=36.57us mean=20.61us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=42.85us p95=59.96us p99=72.99us mean=44.95us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.17us p95=8.26us p99=14.44us mean=8.28us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=20.96us p95=28.39us p99=42.08us mean=21.75us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=39.20us p95=54.85us p99=61.47us mean=41.11us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.17us p50_spread=8.17..10.91us median_p95=8.26us median_p99=14.44us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=20.96us p50_spread=18.87..34.98us median_p95=28.39us median_p99=42.08us delta_vs_direct=+12.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=42.85us p50_spread=39.20..43.53us median_p95=59.96us median_p99=72.09us delta_vs_direct=+34.68us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.35us p95=2.45us p99=2.47us mean=2.41us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.66us p95=2.80us p99=3.55us mean=2.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=31.67us p95=39.81us p99=48.31us mean=32.64us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.29us p95=2.42us p99=2.96us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.65us p95=3.26us p99=4.06us mean=2.81us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=37.98us p95=47.00us p99=58.52us mean=38.17us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.30us p95=2.42us p99=2.45us mean=2.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=3.00us p95=3.08us p99=4.36us mean=3.14us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=32.32us p95=40.21us p99=53.32us mean=33.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.29..2.35us median_p95=2.42us median_p99=2.47us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.66us p50_spread=2.65..3.00us median_p95=3.08us median_p99=4.06us delta_vs_direct=+0.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=32.32us p50_spread=31.67..37.98us median_p95=40.21us median_p99=53.32us delta_vs_direct=+30.02us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=10000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.63us p95=0.64us p99=0.64us mean=0.60us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.85us p95=1.02us p99=1.16us mean=0.89us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=29.11us p95=36.58us p99=45.02us mean=30.07us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.51us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.84us p95=0.98us p99=1.05us mean=0.88us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=29.10us p95=33.94us p99=44.74us mean=29.89us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.84us p95=1.02us p99=1.15us mean=0.87us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=29.05us p95=35.31us p99=45.61us mean=29.94us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.63us median_p95=0.52us median_p99=0.52us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.84us p50_spread=0.84..0.85us median_p95=1.02us median_p99=1.15us delta_vs_direct=+0.33us
  hop FIONREAD(pipe) summary broker_uds       median_p50=29.10us p50_spread=29.05..29.11us median_p95=35.31us median_p99=45.02us delta_vs_direct=+28.59us
    root clients: direct=0xc1d02980 broker=0xc1d02981
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.17us p95=8.40us p99=14.34us mean=8.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=10.17us p95=29.45us p99=42.14us mean=13.93us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=51.98us p95=73.91us p99=85.54us mean=50.97us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.15us p95=8.22us p99=12.44us mean=8.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.73us p95=26.68us p99=34.80us mean=12.20us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=72.33us p95=90.34us p99=103.93us mean=72.09us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.17us p95=8.25us p99=14.66us mean=8.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.51us p95=8.79us p99=21.67us mean=8.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=43.83us p95=59.39us p99=70.44us mean=45.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.17us p50_spread=8.15..8.17us median_p95=8.25us median_p99=14.34us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.73us p50_spread=8.51..10.17us median_p95=26.68us median_p99=34.80us delta_vs_direct=+0.56us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=51.98us p50_spread=43.83..72.33us median_p95=73.91us median_p99=85.54us delta_vs_direct=+43.81us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.41us p95=2.44us p99=3.26us mean=2.46us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=3.05us p95=3.14us p99=3.87us mean=3.17us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=42.04us p95=65.67us p99=75.92us mean=46.22us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=3.46us p95=3.69us p99=3.81us mean=3.52us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=4.05us p95=5.03us p99=8.28us mean=4.40us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=51.54us p95=72.17us p99=85.99us mean=51.72us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.30us p95=2.35us p99=2.42us mean=2.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.67us p95=3.36us p99=6.48us mean=2.89us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=46.82us p95=61.98us p99=74.08us mean=47.97us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.41us p50_spread=2.30..3.46us median_p95=2.44us median_p99=3.26us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=3.05us p50_spread=2.67..4.05us median_p95=3.36us median_p99=6.48us delta_vs_direct=+0.64us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=46.82us p50_spread=42.04..51.54us median_p95=65.67us median_p99=75.92us delta_vs_direct=+44.41us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=20000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.73us p95=0.79us p99=0.83us mean=0.75us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.86us p95=1.03us p99=1.16us mean=0.92us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=47.33us p95=64.51us p99=75.72us mean=47.93us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.75us p95=0.80us p99=0.82us mean=0.77us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.92us p95=1.26us p99=1.49us mean=1.01us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=45.99us p95=230.98us p99=958.94us mean=86.85us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.73us p95=0.78us p99=0.83us mean=0.76us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=1.11us p95=1.28us p99=33.79us mean=2.41us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=57.38us p95=78.75us p99=94.33us mean=59.18us
  hop FIONREAD(pipe) summary direct           median_p50=0.73us p50_spread=0.73..0.75us median_p95=0.79us median_p99=0.83us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.92us p50_spread=0.86..1.11us median_p95=1.26us median_p99=1.49us delta_vs_direct=+0.19us
  hop FIONREAD(pipe) summary broker_uds       median_p50=47.33us p50_spread=45.99..57.38us median_p95=78.75us median_p99=94.33us delta_vs_direct=+46.60us
    root clients: direct=0xc1d02982 broker=0xc1d02983
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=11.12us p95=11.93us p99=36.03us mean=11.48us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=11.84us p95=15.80us p99=46.53us mean=12.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=84.52us p95=105.60us p99=116.23us mean=84.64us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=10.86us p95=11.73us p99=32.43us mean=11.16us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=11.70us p95=15.45us p99=53.39us mean=12.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=65.18us p95=89.99us p99=101.60us mean=65.70us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=11.02us p95=11.71us p99=34.80us mean=11.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.69us p95=9.06us p99=20.71us mean=8.99us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=67.50us p95=87.16us p99=100.90us mean=68.89us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=11.02us p50_spread=10.86..11.12us median_p95=11.73us median_p99=34.80us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=11.70us p50_spread=8.69..11.84us median_p95=15.45us median_p99=46.53us delta_vs_direct=+0.68us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=67.50us p50_spread=65.18..84.52us median_p95=89.99us median_p99=101.60us delta_vs_direct=+56.48us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=3.35us p95=3.65us p99=3.83us mean=3.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.74us p95=3.53us p99=3.82us mean=2.90us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=56.94us p95=72.42us p99=85.69us mean=57.61us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=3.38us p95=3.67us p99=3.88us mean=3.47us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.76us p95=3.36us p99=3.64us mean=2.91us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=41.15us p95=54.74us p99=64.91us mean=43.20us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.40us p95=2.44us p99=2.48us mean=2.40us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.73us p95=2.90us p99=3.09us mean=2.78us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=41.12us p95=53.96us p99=63.82us mean=42.71us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=3.35us p50_spread=2.40..3.38us median_p95=3.65us median_p99=3.83us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.74us p50_spread=2.73..2.76us median_p95=3.36us median_p99=3.64us delta_vs_direct=-0.61us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=41.15us p50_spread=41.12..56.94us median_p95=54.74us median_p99=64.91us delta_vs_direct=+37.80us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=50000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.74us p95=0.79us p99=0.81us mean=0.76us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.93us p95=1.11us p99=1.25us mean=0.97us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=22.29us p95=34.53us p99=42.83us mean=23.01us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.73us p95=0.79us p99=0.80us mean=0.76us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.87us p95=1.05us p99=1.19us mean=1.10us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=20.14us p95=31.62us p99=39.95us mean=22.08us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.70us mean=0.53us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.88us p95=1.06us p99=1.21us mean=0.92us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=19.72us p95=24.78us p99=34.72us mean=20.28us
  hop FIONREAD(pipe) summary direct           median_p50=0.73us p50_spread=0.51..0.74us median_p95=0.79us median_p99=0.80us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.88us p50_spread=0.87..0.93us median_p95=1.06us median_p99=1.21us delta_vs_direct=+0.15us
  hop FIONREAD(pipe) summary broker_uds       median_p50=20.14us p50_spread=19.72..22.29us median_p95=31.62us median_p99=39.95us delta_vs_direct=+19.41us
    root clients: direct=0xc1d02984 broker=0xc1d02985
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.23us p95=8.48us p99=15.81us mean=8.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.56us p95=8.80us p99=14.08us mean=8.68us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=29.97us p95=38.25us p99=47.18us mean=30.90us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.22us p95=8.41us p99=15.57us mean=8.40us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.56us p95=8.81us p99=15.46us mean=8.70us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=30.13us p95=38.72us p99=47.92us mean=31.08us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.23us p95=8.41us p99=15.32us mean=8.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.55us p95=8.76us p99=13.21us mean=8.67us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=30.10us p95=36.17us p99=45.19us mean=30.83us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.23us p50_spread=8.22..8.23us median_p95=8.41us median_p99=15.57us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.56us p50_spread=8.55..8.56us median_p95=8.80us median_p99=14.08us delta_vs_direct=+0.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=30.10us p50_spread=29.97..30.13us median_p95=38.25us median_p99=47.18us delta_vs_direct=+21.87us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.43us p95=2.45us p99=2.47us mean=2.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.68us p95=3.24us p99=3.41us mean=2.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=24.53us p95=34.76us p99=45.31us mean=24.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=3.26us p95=3.54us p99=3.67us mean=3.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=3.87us p95=4.75us p99=6.70us mean=4.11us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=40.47us p95=65.00us p99=76.42us mean=41.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=3.17us p95=3.42us p99=3.53us mean=3.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=3.73us p95=4.43us p99=6.38us mean=3.84us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=35.75us p95=52.25us p99=66.08us mean=36.22us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=3.17us p50_spread=2.43..3.26us median_p95=3.42us median_p99=3.53us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=3.73us p50_spread=2.68..3.87us median_p95=4.43us median_p99=6.38us delta_vs_direct=+0.56us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=35.75us p50_spread=24.53..40.47us median_p95=52.25us median_p99=66.08us delta_vs_direct=+32.58us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=100000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.68us p95=0.75us p99=0.80us mean=0.70us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.90us p95=1.17us p99=1.36us mean=0.97us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=25.72us p95=40.60us p99=55.00us mean=27.32us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.75us p95=0.81us p99=0.86us mean=0.76us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.99us p95=1.14us p99=1.23us mean=1.01us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=29.24us p95=39.46us p99=49.20us mean=28.79us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.86us p95=1.08us p99=1.18us mean=0.90us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=23.13us p95=31.35us p99=42.42us mean=24.27us
  hop FIONREAD(pipe) summary direct           median_p50=0.68us p50_spread=0.51..0.75us median_p95=0.75us median_p99=0.80us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.90us p50_spread=0.86..0.99us median_p95=1.14us median_p99=1.23us delta_vs_direct=+0.22us
  hop FIONREAD(pipe) summary broker_uds       median_p50=25.72us p50_spread=23.13..29.24us median_p95=39.46us median_p99=49.20us delta_vs_direct=+25.04us
    root clients: direct=0xc1d02986 broker=0xc1d02987
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.22us p95=8.32us p99=15.60us mean=8.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.61us p95=8.90us p99=18.25us mean=8.84us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=29.34us p95=36.88us p99=51.78us mean=30.48us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.22us p95=8.35us p99=14.90us mean=8.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.59us p95=8.83us p99=19.41us mean=8.80us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=29.40us p95=38.44us p99=50.12us mean=30.66us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.23us p95=8.33us p99=14.88us mean=8.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.58us p95=8.81us p99=15.60us mean=8.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=29.25us p95=36.09us p99=45.87us mean=30.22us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.22us p50_spread=8.22..8.23us median_p95=8.33us median_p99=14.90us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.59us p50_spread=8.58..8.61us median_p95=8.83us median_p99=18.25us delta_vs_direct=+0.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=29.34us p50_spread=29.25..29.40us median_p95=36.88us median_p99=50.12us delta_vs_direct=+21.12us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.30us p95=2.43us p99=2.44us mean=2.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.70us p95=2.89us p99=3.07us mean=2.77us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=21.84us p95=26.86us p99=38.07us mean=22.29us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.29us p95=2.43us p99=2.44us mean=2.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.68us p95=2.83us p99=3.08us mean=2.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=20.81us p95=27.22us p99=37.14us mean=21.40us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.30us p95=2.45us p99=2.46us mean=2.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.69us p95=2.87us p99=3.10us mean=2.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=20.80us p95=27.21us p99=37.51us mean=21.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.29..2.30us median_p95=2.43us median_p99=2.44us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.69us p50_spread=2.68..2.70us median_p95=2.87us median_p99=3.08us delta_vs_direct=+0.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=20.81us p50_spread=20.80..21.84us median_p95=27.21us median_p99=37.51us delta_vs_direct=+18.51us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=200000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.63us p95=0.64us p99=0.85us mean=0.60us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.85us p95=1.00us p99=1.13us mean=0.88us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=22.80us p95=24.90us p99=37.65us mean=21.63us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.84us p95=1.04us p99=1.15us mean=0.89us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=19.94us p95=23.99us p99=37.20us mean=20.55us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.92us p95=1.13us p99=1.27us mean=0.95us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=19.64us p95=26.86us p99=38.22us mean=20.60us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.63us median_p95=0.52us median_p99=0.52us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.85us p50_spread=0.84..0.92us median_p95=1.04us median_p99=1.15us delta_vs_direct=+0.34us
  hop FIONREAD(pipe) summary broker_uds       median_p50=19.94us p50_spread=19.64..22.80us median_p95=24.90us median_p99=37.65us delta_vs_direct=+19.43us
    root clients: direct=0xc1d02988 broker=0xc1d02989
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.21us p95=8.35us p99=17.38us mean=8.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.60us p95=8.89us p99=14.97us mean=8.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=29.82us p95=37.41us p99=49.32us mean=30.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.22us p95=8.35us p99=15.92us mean=8.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.60us p95=8.85us p99=17.67us mean=8.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=29.88us p95=36.84us p99=47.86us mean=30.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.21us p95=8.37us p99=17.60us mean=8.41us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.58us p95=8.84us p99=17.99us mean=8.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=29.83us p95=37.15us p99=48.23us mean=30.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.21us p50_spread=8.21..8.22us median_p95=8.35us median_p99=17.38us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.60us p50_spread=8.58..8.60us median_p95=8.85us median_p99=17.67us delta_vs_direct=+0.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=29.83us p50_spread=29.82..29.88us median_p95=37.15us median_p99=48.23us delta_vs_direct=+21.62us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.41us p95=2.44us p99=3.40us mean=2.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.69us p95=2.92us p99=3.44us mean=2.77us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=23.95us p95=26.90us p99=38.71us mean=23.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.42us p95=2.45us p99=2.46us mean=2.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.71us p95=2.87us p99=3.54us mean=2.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=24.05us p95=26.48us p99=36.17us mean=23.09us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.40us p95=2.43us p99=2.53us mean=2.41us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.70us p95=2.83us p99=3.00us mean=3.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=23.63us p95=26.53us p99=37.27us mean=23.07us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.41us p50_spread=2.40..2.42us median_p95=2.44us median_p99=2.53us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.70us p50_spread=2.69..2.71us median_p95=2.87us median_p99=3.44us delta_vs_direct=+0.29us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=23.95us p50_spread=23.63..24.05us median_p95=26.53us median_p99=37.27us delta_vs_direct=+21.54us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
  RESULT q2 rm hop spin compare: ok

native_gpu_probe: done, 0 probe(s) reported errors
=== repeat 3 ===
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop spin compare

  -- q2 RVISOR_GPUIO_SPIN=256
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.53us mean=0.53us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.83us p95=0.96us p99=1.07us mean=0.86us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=29.24us p95=37.75us p99=48.87us mean=30.33us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.84us p95=0.87us p99=0.90us mean=0.85us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=37.16us p95=53.84us p99=68.11us mean=38.82us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.53us p99=0.69us mean=0.53us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.85us p95=1.16us p99=1.45us mean=0.91us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=47.63us p95=69.62us p99=82.05us mean=49.04us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.52us median_p99=0.53us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.84us p50_spread=0.83..0.85us median_p95=0.96us median_p99=1.07us delta_vs_direct=+0.33us
  hop FIONREAD(pipe) summary broker_uds       median_p50=37.16us p50_spread=29.24..47.63us median_p95=53.84us median_p99=68.11us delta_vs_direct=+36.65us
    root clients: direct=0xc1d0298a broker=0xc1d0298b
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.23us p95=11.47us p99=22.50us mean=9.70us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=21.01us p95=41.51us p99=51.34us mean=25.46us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=50.28us p95=61.69us p99=77.81us mean=48.48us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.17us p95=8.30us p99=15.16us mean=8.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=18.26us p95=28.11us p99=36.03us mean=20.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=39.36us p95=50.59us p99=63.49us mean=40.85us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.17us p95=8.28us p99=13.00us mean=8.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=25.70us p95=28.16us p99=37.52us mean=22.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=39.96us p95=62.00us p99=73.06us mean=45.14us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.17us p50_spread=8.17..8.23us median_p95=8.30us median_p99=15.16us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=21.01us p50_spread=18.26..25.70us median_p95=28.16us median_p99=37.52us delta_vs_direct=+12.84us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=39.96us p50_spread=39.36..50.28us median_p95=61.69us median_p99=73.06us delta_vs_direct=+31.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=3.33us p95=3.74us p99=3.87us mean=3.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.75us p95=2.94us p99=22.54us mean=3.12us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=47.77us p95=61.03us p99=74.86us mean=47.89us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=3.44us p95=3.71us p99=3.90us mean=4.03us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.74us p95=3.29us p99=24.02us mean=3.22us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=48.00us p95=58.48us p99=73.34us mean=47.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=3.36us p95=3.58us p99=3.73us mean=3.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.70us p95=2.97us p99=23.87us mean=3.23us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=52.06us p95=65.22us p99=77.09us mean=51.29us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=3.36us p50_spread=3.33..3.44us median_p95=3.71us median_p99=3.87us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.74us p50_spread=2.70..2.75us median_p95=2.97us median_p99=23.87us delta_vs_direct=-0.62us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=48.00us p50_spread=47.77..52.06us median_p95=61.03us median_p99=74.86us delta_vs_direct=+44.64us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=2000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.68us p95=0.77us p99=0.80us mean=0.70us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.95us p95=30.84us p99=39.08us mean=9.90us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=54.66us p95=68.31us p99=79.32us mean=55.11us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.69us p95=0.76us p99=0.83us mean=0.70us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=31.22us p95=37.69us p99=51.64us mean=31.85us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=57.20us p95=75.53us p99=86.12us mean=58.55us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.71us p95=0.77us p99=0.80us mean=0.71us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=1.09us p95=27.61us p99=33.12us mean=3.31us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=55.08us p95=71.99us p99=85.20us mean=56.79us
  hop FIONREAD(pipe) summary direct           median_p50=0.69us p50_spread=0.68..0.71us median_p95=0.77us median_p99=0.80us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=1.09us p50_spread=0.95..31.22us median_p95=30.84us median_p99=39.08us delta_vs_direct=+0.40us
  hop FIONREAD(pipe) summary broker_uds       median_p50=55.08us p50_spread=54.66..57.20us median_p95=71.99us median_p99=85.20us delta_vs_direct=+54.39us
    root clients: direct=0xc1d0298c broker=0xc1d0298d
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=11.06us p95=11.73us p99=32.43us mean=11.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=37.44us p95=48.20us p99=60.78us mean=37.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=77.05us p95=95.53us p99=106.51us mean=76.49us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=10.88us p95=11.74us p99=30.83us mean=11.13us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=43.79us p95=56.34us p99=70.12us mean=43.48us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=44.72us p95=67.35us p99=80.23us mean=47.96us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.14us p95=8.24us p99=12.69us mean=8.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=26.41us p95=32.15us p99=43.18us mean=27.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=65.46us p95=86.20us p99=99.46us mean=68.64us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=10.88us p50_spread=8.14..11.06us median_p95=11.73us median_p99=30.83us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=37.44us p50_spread=26.41..43.79us median_p95=48.20us median_p99=60.78us delta_vs_direct=+26.56us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=65.46us p50_spread=44.72..77.05us median_p95=86.20us median_p99=99.46us delta_vs_direct=+54.58us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=3.43us p95=3.79us p99=3.96us mean=3.53us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=35.92us p95=47.15us p99=62.33us mean=37.08us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=61.99us p95=78.65us p99=88.68us mean=63.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=3.41us p95=3.77us p99=3.97us mean=3.51us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=32.82us p95=42.39us p99=56.41us mean=34.01us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=61.39us p95=77.33us p99=86.60us mean=62.08us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=3.46us p95=3.79us p99=4.04us mean=3.55us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=35.14us p95=44.79us p99=59.22us mean=35.69us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=60.26us p95=78.56us p99=92.77us mean=61.96us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=3.43us p50_spread=3.41..3.46us median_p95=3.79us median_p99=3.97us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=35.14us p50_spread=32.82..35.92us median_p95=44.79us median_p99=59.22us delta_vs_direct=+31.71us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=61.39us p50_spread=60.26..61.99us median_p95=78.56us median_p99=88.68us delta_vs_direct=+57.96us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=5000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.73us p95=0.78us p99=0.83us mean=0.75us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=1.07us p95=1.20us p99=25.21us mean=1.37us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=55.71us p95=72.70us p99=85.01us mean=56.79us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.73us p95=0.78us p99=0.84us mean=0.73us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=1.11us p95=1.35us p99=1.80us mean=1.38us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=55.50us p95=72.76us p99=84.30us mean=56.78us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.74us p95=0.79us p99=0.83us mean=0.76us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=1.11us p95=1.36us p99=1.53us mean=1.15us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=51.20us p95=65.12us p99=77.17us mean=50.37us
  hop FIONREAD(pipe) summary direct           median_p50=0.73us p50_spread=0.73..0.74us median_p95=0.78us median_p99=0.83us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=1.11us p50_spread=1.07..1.11us median_p95=1.35us median_p99=1.80us delta_vs_direct=+0.38us
  hop FIONREAD(pipe) summary broker_uds       median_p50=55.50us p50_spread=51.20..55.71us median_p95=72.70us median_p99=84.30us delta_vs_direct=+54.77us
    root clients: direct=0xc1d0298e broker=0xc1d0298f
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.14us p95=10.61us p99=16.68us mean=8.50us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=20.94us p95=33.83us p99=50.01us mean=24.13us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=50.69us p95=63.04us p99=76.81us mean=48.90us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.13us p95=8.21us p99=13.15us mean=8.24us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=20.24us p95=27.95us p99=35.91us mean=20.91us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=39.28us p95=49.83us p99=65.36us mean=40.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.14us p95=8.23us p99=13.36us mean=8.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=20.29us p95=28.82us p99=35.24us mean=20.94us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=39.96us p95=61.76us p99=73.61us mean=45.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.14us p50_spread=8.13..8.14us median_p95=8.23us median_p99=13.36us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=20.29us p50_spread=20.24..20.94us median_p95=28.82us median_p99=35.91us delta_vs_direct=+12.15us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=39.96us p50_spread=39.28..50.69us median_p95=61.76us median_p99=73.61us delta_vs_direct=+31.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=3.35us p95=3.67us p99=3.81us mean=3.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=3.13us p95=4.15us p99=7.53us mean=3.45us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=32.37us p95=48.35us p99=56.76us mean=34.48us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.28us p95=2.32us p99=2.37us mean=2.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=3.06us p95=3.23us p99=5.38us mean=3.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=31.77us p95=40.24us p99=53.16us mean=32.83us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.28us p95=2.42us p99=2.44us mean=2.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=3.06us p95=3.16us p99=4.28us mean=3.21us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=31.86us p95=43.37us p99=52.46us mean=34.08us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.28us p50_spread=2.28..3.35us median_p95=2.42us median_p99=2.44us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=3.06us p50_spread=3.06..3.13us median_p95=3.23us median_p99=5.38us delta_vs_direct=+0.78us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=31.86us p50_spread=31.77..32.37us median_p95=43.37us median_p99=53.16us delta_vs_direct=+29.58us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=10000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.63us p95=0.68us p99=0.72us mean=0.65us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.84us p95=1.02us p99=1.15us mean=0.88us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=28.90us p95=36.35us p99=44.63us mean=29.71us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.51us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.82us p95=0.96us p99=1.02us mean=0.85us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=37.59us p95=48.02us p99=59.29us mean=36.69us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.71us p95=0.76us p99=0.79us mean=0.72us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.85us p95=0.99us p99=1.05us mean=0.88us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=29.03us p95=44.14us p99=51.30us mean=31.37us
  hop FIONREAD(pipe) summary direct           median_p50=0.63us p50_spread=0.51..0.71us median_p95=0.68us median_p99=0.72us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.84us p50_spread=0.82..0.85us median_p95=0.99us median_p99=1.05us delta_vs_direct=+0.21us
  hop FIONREAD(pipe) summary broker_uds       median_p50=29.03us p50_spread=28.90..37.59us median_p95=44.14us median_p99=51.30us delta_vs_direct=+28.40us
    root clients: direct=0xc1d02990 broker=0xc1d02991
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=10.70us p95=11.46us p99=29.69us mean=11.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.62us p95=9.32us p99=26.26us mean=9.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=39.26us p95=57.00us p99=70.32us mean=43.54us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.13us p95=8.18us p99=14.78us mean=8.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.55us p95=8.95us p99=22.35us mean=8.87us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=39.04us p95=50.38us p99=59.54us mean=40.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.12us p95=8.25us p99=15.26us mean=8.27us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.54us p95=8.99us p99=24.52us mean=8.88us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=38.96us p95=50.21us p99=60.06us mean=40.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.13us p50_spread=8.12..10.70us median_p95=8.25us median_p99=15.26us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.55us p50_spread=8.54..8.62us median_p95=8.99us median_p99=24.52us delta_vs_direct=+0.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=39.04us p50_spread=38.96..39.26us median_p95=50.38us median_p99=60.06us delta_vs_direct=+30.91us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.30us p95=2.43us p99=2.45us mean=2.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.67us p95=3.25us p99=3.62us mean=2.78us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=31.73us p95=40.70us p99=50.81us mean=32.84us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.29us p95=2.41us p99=2.43us mean=2.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.67us p95=2.80us p99=3.46us mean=2.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=38.28us p95=49.48us p99=61.69us mean=39.64us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.41us p95=2.43us p99=2.44us mean=2.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.77us p95=3.34us p99=3.53us mean=2.97us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=42.79us p95=52.01us p99=64.89us mean=42.02us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.29..2.41us median_p95=2.43us median_p99=2.44us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.67us p50_spread=2.67..2.77us median_p95=3.25us median_p99=3.53us delta_vs_direct=+0.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=38.28us p50_spread=31.73..42.79us median_p95=49.48us median_p99=61.69us delta_vs_direct=+35.98us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=20000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.70us p95=0.76us p99=0.78us mean=0.72us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.84us p95=1.02us p99=1.26us mean=0.90us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=42.07us p95=53.26us p99=64.56us mean=42.30us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.72us p95=0.78us p99=0.83us mean=0.73us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.91us p95=0.97us p99=1.06us mean=0.94us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=42.12us p95=52.99us p99=65.81us mean=42.15us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.68us p95=0.76us p99=0.81us mean=0.71us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.84us p95=1.00us p99=1.07us mean=0.89us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=51.58us p95=66.49us p99=79.99us mean=50.48us
  hop FIONREAD(pipe) summary direct           median_p50=0.70us p50_spread=0.68..0.72us median_p95=0.76us median_p99=0.81us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.84us p50_spread=0.84..0.91us median_p95=1.00us median_p99=1.07us delta_vs_direct=+0.14us
  hop FIONREAD(pipe) summary broker_uds       median_p50=42.12us p50_spread=42.07..51.58us median_p95=53.26us median_p99=65.81us delta_vs_direct=+41.42us
    root clients: direct=0xc1d02992 broker=0xc1d02993
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.19us p95=8.61us p99=18.51us mean=8.47us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=9.98us p95=13.68us p99=36.22us mean=10.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=70.90us p95=90.62us p99=102.31us mean=69.84us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=10.94us p95=11.54us p99=34.16us mean=11.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=11.91us p95=16.54us p99=48.05us mean=13.08us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=75.39us p95=93.68us p99=106.70us mean=75.06us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=10.54us p95=11.40us p99=20.72us mean=10.16us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.48us p95=11.84us p99=29.78us mean=9.11us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=66.41us p95=83.70us p99=97.47us mean=65.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=10.54us p50_spread=8.19..10.94us median_p95=11.40us median_p99=20.72us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=9.98us p50_spread=8.48..11.91us median_p95=13.68us median_p99=36.22us delta_vs_direct=-0.56us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=70.90us p50_spread=66.41..75.39us median_p95=90.62us median_p99=102.31us delta_vs_direct=+60.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.41us p95=2.46us p99=3.37us mean=2.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.68us p95=2.86us p99=5.87us mean=2.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=40.11us p95=49.09us p99=62.67us mean=39.19us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.30us p95=2.40us p99=2.45us mean=2.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.72us p95=3.30us p99=3.80us mean=2.89us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=33.07us p95=59.23us p99=74.67us mean=37.61us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=3.22us p95=3.52us p99=3.68us mean=3.24us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=3.73us p95=4.25us p99=5.68us mean=3.99us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=53.25us p95=70.26us p99=80.13us mean=55.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.41us p50_spread=2.30..3.22us median_p95=2.46us median_p99=3.37us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.72us p50_spread=2.68..3.73us median_p95=3.30us median_p99=5.68us delta_vs_direct=+0.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=40.11us p50_spread=33.07..53.25us median_p95=59.23us median_p99=74.67us delta_vs_direct=+37.70us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=50000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.69us p95=0.76us p99=0.81us mean=0.70us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=1.12us p95=1.38us p99=1.55us mean=1.18us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=22.15us p95=39.81us p99=62.00us mean=25.66us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.66us p95=0.73us p99=0.76us mean=0.67us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=1.03us p95=1.13us p99=1.19us mean=1.07us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=23.69us p95=57.35us p99=99.80us mean=28.10us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.70us p95=0.76us p99=0.79us mean=0.72us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=1.13us p95=1.61us p99=1.80us mean=1.21us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=66.95us p95=135.09us p99=396.75us mean=81.67us
  hop FIONREAD(pipe) summary direct           median_p50=0.69us p50_spread=0.66..0.70us median_p95=0.76us median_p99=0.79us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=1.12us p50_spread=1.03..1.13us median_p95=1.38us median_p99=1.55us delta_vs_direct=+0.43us
  hop FIONREAD(pipe) summary broker_uds       median_p50=23.69us p50_spread=22.15..66.95us median_p95=57.35us median_p99=99.80us delta_vs_direct=+23.00us
    root clients: direct=0xc1d02994 broker=0xc1d02995
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=11.22us p95=12.07us p99=35.57us mean=11.99us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=10.04us p95=12.31us p99=44.47us mean=12.45us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=52.10us p95=107.97us p99=161.78us mean=62.88us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=10.61us p95=11.23us p99=31.45us mean=11.01us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=11.45us p95=60.34us p99=144.02us mean=20.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=52.18us p95=110.05us p99=175.56us mean=63.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=11.01us p95=11.44us p99=30.92us mean=11.55us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.72us p95=12.66us p99=30.34us mean=9.80us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=42.35us p95=67.52us p99=94.97us mean=45.69us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=11.01us p50_spread=10.61..11.22us median_p95=11.44us median_p99=31.45us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=10.04us p50_spread=8.72..11.45us median_p95=12.66us median_p99=44.47us delta_vs_direct=-0.97us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=52.10us p50_spread=42.35..52.18us median_p95=107.97us median_p99=161.78us delta_vs_direct=+41.09us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.30us p95=2.43us p99=2.44us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=3.09us p95=4.31us p99=5.37us mean=3.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=24.17us p95=43.08us p99=57.00us mean=27.08us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.31us p95=2.46us p99=3.24us mean=2.40us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.69us p95=3.03us p99=4.01us mean=2.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=26.37us p95=43.96us p99=55.95us mean=28.84us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.31us p95=2.45us p99=3.52us mean=2.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.72us p95=3.90us p99=4.58us mean=2.90us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=39.08us p95=61.75us p99=79.67us mean=40.77us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.31us p50_spread=2.30..2.31us median_p95=2.45us median_p99=3.24us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.72us p50_spread=2.69..3.09us median_p95=3.90us median_p99=4.58us delta_vs_direct=+0.41us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=26.37us p50_spread=24.17..39.08us median_p95=43.96us median_p99=57.00us delta_vs_direct=+24.06us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=100000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.73us p95=0.76us p99=0.79us mean=0.74us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=1.03us p95=1.13us p99=14.80us mean=1.74us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=26.58us p95=37.50us p99=50.76us mean=28.75us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.54us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.84us p95=1.14us p99=1.52us mean=0.90us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=21.10us p95=31.95us p99=40.22us mean=22.63us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.90us p95=1.09us p99=1.21us mean=0.94us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=19.63us p95=22.26us p99=34.24us mean=19.97us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.73us median_p95=0.52us median_p99=0.54us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.90us p50_spread=0.84..1.03us median_p95=1.13us median_p99=1.52us delta_vs_direct=+0.39us
  hop FIONREAD(pipe) summary broker_uds       median_p50=21.10us p50_spread=19.63..26.58us median_p95=31.95us median_p99=40.22us delta_vs_direct=+20.59us
    root clients: direct=0xc1d02996 broker=0xc1d02997
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.15us p95=8.27us p99=13.80us mean=8.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.60us p95=9.07us p99=18.29us mean=8.83us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=42.47us p95=57.95us p99=72.97us mean=44.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=11.08us p95=11.79us p99=31.50us mean=11.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.71us p95=9.05us p99=17.85us mean=8.98us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=44.48us p95=57.43us p99=69.00us mean=45.45us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=10.50us p95=11.44us p99=28.62us mean=10.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=9.98us p95=10.22us p99=22.65us mean=10.19us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=39.11us p95=50.51us p99=61.64us mean=40.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=10.50us p50_spread=8.15..11.08us median_p95=11.44us median_p99=28.62us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.71us p50_spread=8.60..9.98us median_p95=9.07us median_p99=18.29us delta_vs_direct=-1.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=42.47us p50_spread=39.11..44.48us median_p95=57.43us median_p99=69.00us delta_vs_direct=+31.97us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.30us p95=2.43us p99=2.44us mean=2.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.73us p95=3.33us p99=3.49us mean=2.89us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=26.43us p95=33.65us p99=46.17us mean=26.70us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.29us p95=2.43us p99=2.45us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.79us p95=3.32us p99=3.53us mean=2.94us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=27.15us p95=47.20us p99=96.59us mean=33.50us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=3.22us p95=3.47us p99=3.62us mean=3.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=4.03us p95=4.52us p99=4.77us mean=4.17us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=33.81us p95=57.21us p99=159.87us mean=37.81us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.29..3.22us median_p95=2.43us median_p99=2.45us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.79us p50_spread=2.73..4.03us median_p95=3.33us median_p99=3.53us delta_vs_direct=+0.49us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=27.15us p50_spread=26.43..33.81us median_p95=47.20us median_p99=96.59us delta_vs_direct=+24.85us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors

  -- q2 RVISOR_GPUIO_SPIN_NS=200000
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.63us p95=0.73us p99=0.77us mean=0.64us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.85us p95=1.14us p99=1.44us mean=0.92us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=18.63us p95=28.59us p99=45.54us mean=20.71us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.68us mean=0.53us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.86us p95=1.05us p99=1.17us mean=0.90us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=24.50us p95=37.92us p99=51.22us mean=25.20us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.71us p95=0.76us p99=0.79us mean=0.72us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.86us p95=1.00us p99=1.12us mean=0.90us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=23.95us p95=39.12us p99=52.93us mean=26.58us
  hop FIONREAD(pipe) summary direct           median_p50=0.63us p50_spread=0.51..0.71us median_p95=0.73us median_p99=0.77us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.86us p50_spread=0.85..0.86us median_p95=1.05us median_p99=1.17us delta_vs_direct=+0.23us
  hop FIONREAD(pipe) summary broker_uds       median_p50=23.95us p50_spread=18.63..24.50us median_p95=37.92us median_p99=51.22us delta_vs_direct=+23.32us
    root clients: direct=0xc1d02998 broker=0xc1d02999
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.27us p95=8.43us p99=13.69us mean=8.40us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.67us p95=8.98us p99=17.63us mean=8.85us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=32.48us p95=45.04us p99=55.82us mean=34.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.22us p95=10.40us p99=17.61us mean=8.56us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.70us p95=9.09us p99=17.18us mean=8.91us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=32.36us p95=41.20us p99=50.69us mean=33.49us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.24us p95=8.37us p99=14.55us mean=8.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.66us p95=8.90us p99=14.34us mean=8.78us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=32.34us p95=39.72us p99=50.10us mean=33.58us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.24us p50_spread=8.22..8.27us median_p95=8.43us median_p99=14.55us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.67us p50_spread=8.66..8.70us median_p95=8.98us median_p99=17.18us delta_vs_direct=+0.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=32.36us p50_spread=32.34..32.48us median_p95=41.20us median_p99=50.69us delta_vs_direct=+24.12us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.30us p95=2.43us p99=3.10us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.73us p95=3.33us p99=3.46us mean=2.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=28.33us p95=39.40us p99=49.71us mean=29.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=3.25us p95=3.55us p99=3.72us mean=3.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.76us p95=3.38us p99=4.29us mean=2.91us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=24.79us p95=32.56us p99=43.44us mean=26.06us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.29us p95=3.08us p99=3.54us mean=2.44us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.75us p95=3.74us p99=4.77us mean=2.94us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=29.21us p95=43.00us p99=53.79us mean=30.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.29..3.25us median_p95=3.08us median_p99=3.54us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.75us p50_spread=2.73..2.76us median_p95=3.38us median_p99=4.29us delta_vs_direct=+0.45us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=28.33us p50_spread=24.79..29.21us median_p95=39.40us median_p99=49.71us delta_vs_direct=+26.03us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
  RESULT q2 rm hop spin compare: ok

native_gpu_probe: done, 0 probe(s) reported errors
load_after: 10.89
```

</details>

<details>
<summary>split scoreboard, invocation 1 (click to expand)</summary>

```text
load_before: 11.46

######## native_gpu_scoreboard.sh ########
date_utc: 2026-12-01T13:41:05Z
commit: unknown
kernel: Linux 7.0.0-1017-aws x86_64
PRETTY_NAME="Ubuntu 24.04.5 LTS"
CPU(s):                                  32
Model name:                              AMD EPYC 7R13 Processor
MemTotal:       260437784 kB
rustc 1.100.0 (0ef1bc386 2026-11-09)
runs per cell: 5

######## driver and userspace ########
loaded module: 615.71.09
installed userspace: 615.71.09
userspace used: 615.71.09 (installed)
Cuda compilation tools, release 13.4, V13.4.92
Build cuda_13.4.r13.4/compiler.38855100_0
runsc version release-20261123.2
spec: 1.2.1
/dev/kvm: absent

######## build ########
--- cargo build nv_interpose + broker + nv_trace_audit
$ cargo build --quiet --release --manifest-path ./Cargo.toml -p rvisor-warden-gpuio --example nv_interpose --bin rvisor-warden-gpuio -p rvisor-warden-gpu --example nv_trace_audit
--- cargo build nv_interpose + broker + nv_trace_audit: exit=0 wall_ms=104
--- layout tables
$ sh -c "$0" --driver "$1" --shim-tables > "$2" $TARGET/release/examples/nv_trace_audit 615.71.09 $WORK/nvtrace_tables.h
--- layout tables: exit=0 wall_ms=5
--- cc nvtrace.c
$ cc -O2 -fPIC -shared -pthread -DNVT_TABLES="nvtrace_tables.h" -I$WORK -o $WORK/libnvtrace.so ./crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c -ldl
--- cc nvtrace.c: exit=0 wall_ms=457
--- nvcc cuda_plain.cu
$ $CUDA_HOME/bin/nvcc -O2 -o $WORK/cuda_plain ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_plain.cu
--- nvcc cuda_plain.cu: exit=0 wall_ms=1307
--- nvcc cuda_uvm.cu
$ $CUDA_HOME/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=1008
TORCH_PYTHON not set: no torch_work row

######## cells ########
columns: native = the program on the host kernel (with the statistics shim preloaded);
  runsc-<platform> = runsc --nvproxy on that platform (shim preloaded inside the sandbox);
  interposed = the program on the host kernel with nv_interpose preloaded: every /dev/nvidia*
  call through NvidiaProxy and a broker child. Not a sandbox; no rvisor kernel, no trap cost.
adapter: held open by the script for the whole run (gpu_holders_before counts that descriptor)
C column=native workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=30 ioctls=41 ioctl_us=2316 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=native ioctls=41 ioctl_ns=2316687 samples=41 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=854272 p50_ns=312198 p99_ns=511913 max_ns=511913
    stat: K ctl 0x2b 0x80 count=1 total_ns=692277 p50_ns=692277 p99_ns=692277 max_ns=692277
    stat: K ctl 0x2b 0x2080 count=1 total_ns=316038 p50_ns=316038 p99_ns=316038 max_ns=316038
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=92453 p50_ns=49062 p99_ns=49062 max_ns=49062
    stat: K uvm 0x30000001 0x0 count=1 total_ns=74961 p50_ns=74961 p99_ns=74961 max_ns=74961
    stat: K ctl 0x2b 0x0 count=1 total_ns=44031 p50_ns=44031 p99_ns=44031 max_ns=44031
    stat: K ctl 0x2a 0x202 count=4 total_ns=30681 p50_ns=7020 p99_ns=11730 max_ns=11730
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=24650 p50_ns=12440 p99_ns=12440 max_ns=12440
C column=runsc-systrap workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=129 ioctls=39 ioctl_us=3319 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=native ioctls=39 ioctl_ns=3319984 samples=39 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1054257 p50_ns=360589 p99_ns=654927 max_ns=654927
    stat: K ctl 0x2b 0x80 count=1 total_ns=815531 p50_ns=815531 p99_ns=815531 max_ns=815531
    stat: K ctl 0x2b 0x2080 count=1 total_ns=379329 p50_ns=379329 p99_ns=379329 max_ns=379329
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=198405 p50_ns=108523 p99_ns=108523 max_ns=108523
    stat: K uvm 0x30000001 0x0 count=1 total_ns=102782 p50_ns=102782 p99_ns=102782 max_ns=102782
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=83081 p50_ns=43711 p99_ns=43711 max_ns=43711
    stat: K ctl 0x2a 0x202 count=4 total_ns=75723 p50_ns=18121 p99_ns=29201 max_ns=29201
    stat: K ctl 0x2b 0x0 count=1 total_ns=72832 p50_ns=72832 p99_ns=72832 max_ns=72832
C column=runsc-kvm workload=nvidia-smi skipped="/dev/kvm absent"
C column=interposed workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=45 ioctls=40 ioctl_us=4269 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=4269268
    stat: X copy count=126 total_ns=197947
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=348168
    stat: X broker_start count=1 total_ns=6478192
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1141570 p50_ns=368910 p99_ns=700438 max_ns=700438 ring_total_ns=1116338 ring_p50_ns=358518
    stat: K ctl 0x2b 0x80 count=1 total_ns=796550 p50_ns=796550 p99_ns=796550 max_ns=796550 ring_total_ns=784710 ring_p50_ns=784710
    stat: K ctl 0x2b 0x2080 count=1 total_ns=425400 p50_ns=425400 p99_ns=425400 max_ns=425400 ring_total_ns=414940 ring_p50_ns=414940
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=198805 p50_ns=110723 p99_ns=110723 max_ns=110723 ring_total_ns=175025 ring_p50_ns=95163
    stat: K ctl 0x2a 0x202 count=4 total_ns=168325 p50_ns=44912 p99_ns=46101 max_ns=46101 ring_total_ns=136164 ring_p50_ns=36692
    stat: K ctl 0x2a 0x214 count=2 total_ns=129224 p50_ns=86693 p99_ns=86693 max_ns=86693 ring_total_ns=96183 ring_p50_ns=68882
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=123733 p50_ns=71882 p99_ns=71882 max_ns=71882 ring_total_ns=102362 ring_p50_ns=60521
    stat: K gpu 0xc9 0x0 count=2 total_ns=118822 p50_ns=62721 p99_ns=62721 max_ns=62721 ring_total_ns=108342 ring_p50_ns=57331
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2519 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=passthrough ioctls=41 ioctl_ns=2519284
    stat: X copy count=0 total_ns=0
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=999345 p50_ns=329298 p99_ns=633006 max_ns=633006 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x80 count=1 total_ns=722558 p50_ns=722558 p99_ns=722558 max_ns=722558 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x2080 count=1 total_ns=333938 p50_ns=333938 p99_ns=333938 max_ns=333938 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=102183 p50_ns=58582 p99_ns=58582 max_ns=58582 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x30000001 0x0 count=1 total_ns=74242 p50_ns=74242 p99_ns=74242 max_ns=74242 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x41 count=1 total_ns=42741 p50_ns=42741 p99_ns=42741 max_ns=42741 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x202 count=4 total_ns=32101 p50_ns=7180 p99_ns=12820 max_ns=12820 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=27092 p50_ns=14141 p99_ns=14141 max_ns=14141 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=2933 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=2933246
    stat: X copy count=126 total_ns=182256
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=368718
    stat: X broker_start count=1 total_ns=5307053
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1002395 p50_ns=322438 p99_ns=641036 max_ns=641036 ring_total_ns=980714 ring_p50_ns=314328
    stat: K ctl 0x2b 0x80 count=1 total_ns=762839 p50_ns=762839 p99_ns=762839 max_ns=762839 ring_total_ns=751449 ring_p50_ns=751449
    stat: K ctl 0x2b 0x2080 count=1 total_ns=351839 p50_ns=351839 p99_ns=351839 max_ns=351839 ring_total_ns=342248 ring_p50_ns=342248
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=111263 p50_ns=59972 p99_ns=59972 max_ns=59972 ring_total_ns=92922 ring_p50_ns=48461
    stat: K ctl 0x2a 0x202 count=4 total_ns=79163 p50_ns=19821 p99_ns=28051 max_ns=28051 ring_total_ns=49792 ring_p50_ns=13301
    stat: K ctl 0x2b 0x0 count=1 total_ns=58852 p50_ns=58852 p99_ns=58852 max_ns=58852 ring_total_ns=48722 ring_p50_ns=48722
    stat: K ctl 0x2a 0x214 count=2 total_ns=56961 p50_ns=35211 p99_ns=35211 max_ns=35211 ring_total_ns=29951 ring_p50_ns=21921
    stat: K uvm 0x30000001 0x0 count=1 total_ns=53511 p50_ns=53511 p99_ns=53511 max_ns=53511 ring_total_ns=42971 ring_p50_ns=42971
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-20000 workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=46 ioctls=40 ioctl_us=3916 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=3916679
    stat: X copy count=126 total_ns=200041
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=337180
    stat: X broker_start count=1 total_ns=5972569
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1136599 p50_ns=384090 p99_ns=682147 max_ns=682147 ring_total_ns=1109348 ring_p50_ns=373849
    stat: K ctl 0x2b 0x80 count=1 total_ns=775539 p50_ns=775539 p99_ns=775539 max_ns=775539 ring_total_ns=764289 ring_p50_ns=764289
    stat: K ctl 0x2b 0x2080 count=1 total_ns=413120 p50_ns=413120 p99_ns=413120 max_ns=413120 ring_total_ns=402650 ring_p50_ns=402650
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=202206 p50_ns=108263 p99_ns=108263 max_ns=108263 ring_total_ns=172325 ring_p50_ns=86842
    stat: K gpu 0xc9 0x0 count=2 total_ns=142574 p50_ns=73492 p99_ns=73492 max_ns=73492 ring_total_ns=131524 ring_p50_ns=67532
    stat: K ctl 0x2a 0x202 count=4 total_ns=122534 p50_ns=31941 p99_ns=59881 max_ns=59881 ring_total_ns=92503 ring_p50_ns=24481
    stat: K ctl 0x2a 0x214 count=2 total_ns=111263 p50_ns=72912 p99_ns=72912 max_ns=72912 ring_total_ns=76452 ring_p50_ns=54242
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=90262 p50_ns=57381 p99_ns=57381 max_ns=57381 ring_total_ns=69221 ring_p50_ns=47261
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-50000 workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=45 ioctls=40 ioctl_us=3504 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=3504028
    stat: X copy count=126 total_ns=195816
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=381998
    stat: X broker_start count=1 total_ns=6313288
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1106278 p50_ns=379200 p99_ns=689677 max_ns=689677 ring_total_ns=1081317 ring_p50_ns=369059
    stat: K ctl 0x2b 0x80 count=1 total_ns=804350 p50_ns=804350 p99_ns=804350 max_ns=804350 ring_total_ns=792300 ring_p50_ns=792300
    stat: K ctl 0x2b 0x2080 count=1 total_ns=385649 p50_ns=385649 p99_ns=385649 max_ns=385649 ring_total_ns=375229 ring_p50_ns=375229
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=172175 p50_ns=113013 p99_ns=113013 max_ns=113013 ring_total_ns=152075 ring_p50_ns=102113
    stat: K gpu 0xc9 0x0 count=2 total_ns=114382 p50_ns=59771 p99_ns=59771 max_ns=59771 ring_total_ns=103742 ring_p50_ns=54481
    stat: K ctl 0x2a 0x202 count=4 total_ns=98943 p50_ns=25051 p99_ns=32511 max_ns=32511 ring_total_ns=68691 ring_p50_ns=18551
    stat: K uvm 0x30000001 0x0 count=1 total_ns=98583 p50_ns=98583 p99_ns=98583 max_ns=98583 ring_total_ns=89452 ring_p50_ns=89452
    stat: K ctl 0x2a 0x214 count=2 total_ns=86331 p50_ns=46081 p99_ns=46081 max_ns=46081 ring_total_ns=49281 ring_p50_ns=30861
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=48 ioctls=40 ioctl_us=4042 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=4042477
    stat: X copy count=126 total_ns=213787
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=383950
    stat: X broker_start count=1 total_ns=8506492
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1077895 p50_ns=357778 p99_ns=661746 max_ns=661746 ring_total_ns=1054335 ring_p50_ns=348358
    stat: K ctl 0x2b 0x80 count=1 total_ns=794110 p50_ns=794110 p99_ns=794110 max_ns=794110 ring_total_ns=783489 ring_p50_ns=783489
    stat: K ctl 0x2b 0x2080 count=1 total_ns=373629 p50_ns=373629 p99_ns=373629 max_ns=373629 ring_total_ns=363579 ring_p50_ns=363579
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=178834 p50_ns=97102 p99_ns=97102 max_ns=97102 ring_total_ns=160934 ring_p50_ns=86812
    stat: K ctl 0x2a 0x202 count=4 total_ns=166554 p50_ns=41031 p99_ns=47521 max_ns=47521 ring_total_ns=135653 ring_p50_ns=33090
    stat: K ctl 0x2a 0x214 count=2 total_ns=114342 p50_ns=64811 p99_ns=64811 max_ns=64811 ring_total_ns=79742 ring_p50_ns=46361
    stat: K gpu 0xc9 0x0 count=2 total_ns=111843 p50_ns=57281 p99_ns=57281 max_ns=57281 ring_total_ns=101643 ring_p50_ns=51962
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=103692 p50_ns=53921 p99_ns=53921 max_ns=53921 ring_total_ns=83182 ring_p50_ns=43051
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=30 ioctls=41 ioctl_us=2483 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=126 ioctls=39 ioctl_us=3736 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=45 ioctls=40 ioctl_us=4544 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=31 ioctls=41 ioctl_us=2397 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=83 ioctls=40 ioctl_us=15448 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=67 ioctls=40 ioctl_us=6714 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=58 ioctls=40 ioctl_us=5092 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=81 ioctls=40 ioctl_us=11455 gpu_holders_before=1
C column=native workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=40 ioctls=41 ioctl_us=2959 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=214 ioctls=39 ioctl_us=4448 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=72 ioctls=40 ioctl_us=8099 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=51 ioctls=41 ioctl_us=4987 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=75 ioctls=40 ioctl_us=3300 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=74 ioctls=40 ioctl_us=17898 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=190 ioctls=40 ioctl_us=8849 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=179 ioctls=40 ioctl_us=20620 gpu_holders_before=1
C column=native workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=66 ioctls=41 ioctl_us=2960 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=317 ioctls=39 ioctl_us=16845 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=69 ioctls=40 ioctl_us=9767 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=39 ioctls=41 ioctl_us=2911 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=73 ioctls=40 ioctl_us=6622 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=72 ioctls=40 ioctl_us=11810 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=163 ioctls=40 ioctl_us=10078 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=320 ioctls=40 ioctl_us=31036 gpu_holders_before=1
C column=native workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=44 ioctls=41 ioctl_us=2769 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=230 ioctls=39 ioctl_us=5267 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=87 ioctls=40 ioctl_us=6797 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=47 ioctls=41 ioctl_us=2957 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=106 ioctls=40 ioctl_us=3456 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=113 ioctls=40 ioctl_us=11881 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=85 ioctls=40 ioctl_us=14771 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=84 ioctls=40 ioctl_us=18021 gpu_holders_before=1
C column=native workload=cuda_plain run=1 exit=0 correct=yes wall_ms=512 ioctls=419 ioctl_us=235249 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=419 ioctl_ns=235249053 samples=419 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=81766770 p50_ns=81766770 p99_ns=81766770 max_ns=81766770
    stat: K uvm 0x30000001 0x0 count=1 total_ns=33344642 p50_ns=33344642 p99_ns=33344642 max_ns=33344642
    stat: K ctl 0x2b 0x3e count=22 total_ns=25763234 p50_ns=44401 p99_ns=21206769 max_ns=21206769
    stat: K uvm 0x1b 0x0 count=16 total_ns=19014972 p50_ns=1448066 p99_ns=2061911 max_ns=2061911
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10743257 p50_ns=626655 p99_ns=887292 max_ns=887292
    stat: K ctl 0x2b 0x2081 count=1 total_ns=10205104 p50_ns=10205104 p99_ns=10205104 max_ns=10205104
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=9553749 p50_ns=9553749 p99_ns=9553749 max_ns=9553749
    stat: K gpu 0x27 0x0 count=4 total_ns=7797276 p50_ns=1964689 p99_ns=2073092 max_ns=2073092
C column=runsc-systrap workload=cuda_plain run=1 exit=0 correct=yes wall_ms=715 ioctls=416 ioctl_us=198245 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=416 ioctl_ns=198245683 samples=416 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=59320770 p50_ns=59320770 p99_ns=59320770 max_ns=59320770
    stat: K uvm 0x1b 0x0 count=16 total_ns=23450884 p50_ns=1424226 p99_ns=3720423 max_ns=3720423
    stat: K gpu 0x27 0x0 count=4 total_ns=20780298 p50_ns=2291647 p99_ns=16999294 max_ns=16999294
    stat: K ctl 0x2b 0x3e count=22 total_ns=18645825 p50_ns=115463 p99_ns=13287781 max_ns=13287781
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11641600 p50_ns=687017 p99_ns=925993 max_ns=925993
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=7678841 p50_ns=7678841 p99_ns=7678841 max_ns=7678841
    stat: K uvm 0x21 0x0 count=26 total_ns=7114387 p50_ns=179975 p99_ns=1107518 max_ns=1107518
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5332803 p50_ns=320548 p99_ns=445601 max_ns=445601
C column=runsc-kvm workload=cuda_plain skipped="/dev/kvm absent"
C column=interposed workload=cuda_plain run=1 exit=0 correct=yes wall_ms=438 ioctls=418 ioctl_us=182479 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=182479697
    stat: X copy count=1449 total_ns=2448177
    stat: X mmap count=26 total_ns=6379161
    stat: X open count=40 total_ns=2812932
    stat: X broker_start count=1 total_ns=5373705
    stat: X standin count=4 total_ns=16573433
    stat: K uvm 0x25 0x0 count=1 total_ns=57959436 p50_ns=57959436 p99_ns=57959436 max_ns=57959436 ring_total_ns=57947556 ring_p50_ns=57947556
    stat: K gpu 0x27 0x0 count=4 total_ns=20966273 p50_ns=5604460 p99_ns=5967739 max_ns=5967739 ring_total_ns=3917088 ring_p50_ns=1083097
    stat: K uvm 0x1b 0x0 count=16 total_ns=19646331 p50_ns=1470586 p99_ns=2042702 max_ns=2042702 ring_total_ns=19504285 ring_p50_ns=1462366
    stat: K ctl 0x2b 0x3e count=22 total_ns=15435353 p50_ns=86592 p99_ns=11332453 max_ns=11332453 ring_total_ns=15123677 ring_p50_ns=73862
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11401034 p50_ns=681627 p99_ns=921983 max_ns=921983 ring_total_ns=11130349 ring_p50_ns=665507
    stat: K uvm 0x21 0x0 count=26 total_ns=5647809 p50_ns=166474 p99_ns=894152 max_ns=894152 ring_total_ns=4860951 ring_p50_ns=130713
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5622809 p50_ns=344688 p99_ns=466132 max_ns=466132 ring_total_ns=5447536 ring_p50_ns=332248
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=4249815 p50_ns=438141 p99_ns=941034 max_ns=941034 ring_total_ns=4170513 ring_p50_ns=425990
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=cuda_plain run=1 exit=0 correct=yes wall_ms=352 ioctls=419 ioctl_us=139228 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=passthrough ioctls=419 ioctl_ns=139228308
    stat: X copy count=0 total_ns=0
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K uvm 0x25 0x0 count=1 total_ns=57646067 p50_ns=57646067 p99_ns=57646067 max_ns=57646067 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x1b 0x0 count=16 total_ns=18371350 p50_ns=1383614 p99_ns=1903398 max_ns=1903398 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x3e count=22 total_ns=13213498 p50_ns=25200 p99_ns=11237680 max_ns=11237680 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc56f count=16 total_ns=9869377 p50_ns=582055 p99_ns=847031 max_ns=847031 ring_total_ns=0 ring_p50_ns=0
    stat: K gpu 0x27 0x0 count=4 total_ns=5470497 p50_ns=1376624 p99_ns=1391905 max_ns=1391905 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4367196 p50_ns=272976 p99_ns=331388 max_ns=331388 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=4279067 p50_ns=4279067 p99_ns=4279067 max_ns=4279067 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3528829 p50_ns=370749 p99_ns=941483 max_ns=941483 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=cuda_plain run=1 exit=0 correct=yes wall_ms=373 ioctls=418 ioctl_us=161451 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=161451787
    stat: X copy count=1449 total_ns=2309647
    stat: X mmap count=26 total_ns=5725773
    stat: X open count=40 total_ns=2797131
    stat: X broker_start count=1 total_ns=5502487
    stat: X standin count=4 total_ns=15738882
    stat: K uvm 0x25 0x0 count=1 total_ns=58280485 p50_ns=58280485 p99_ns=58280485 max_ns=58280485 ring_total_ns=58262423 ring_p50_ns=58262423
    stat: K gpu 0x27 0x0 count=4 total_ns=23061504 p50_ns=5954138 p99_ns=6035860 max_ns=6035860 ring_total_ns=6944603 ring_p50_ns=1815805
    stat: K uvm 0x1b 0x0 count=16 total_ns=18452232 p50_ns=1406325 p99_ns=1946099 max_ns=1946099 ring_total_ns=18353568 ring_p50_ns=1400725
    stat: K ctl 0x2b 0x3e count=22 total_ns=13066223 p50_ns=42261 p99_ns=10820550 max_ns=10820550 ring_total_ns=12780846 ring_p50_ns=30101
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10157905 p50_ns=602725 p99_ns=861772 max_ns=861772 ring_total_ns=9947391 ring_p50_ns=590425
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4528651 p50_ns=287997 p99_ns=344929 max_ns=344929 ring_total_ns=4365190 ring_p50_ns=279667
    stat: K uvm 0x21 0x0 count=26 total_ns=3887275 p50_ns=101072 p99_ns=1001735 max_ns=1001735 ring_total_ns=3241891 ring_p50_ns=73252
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3623509 p50_ns=392599 p99_ns=899822 max_ns=899822 ring_total_ns=3550077 ring_p50_ns=383629
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-20000 workload=cuda_plain run=1 exit=0 correct=yes wall_ms=342 ioctls=418 ioctl_us=126641 gpu_holders_before=5
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=126641503
    stat: X copy count=1449 total_ns=2407574
    stat: X mmap count=26 total_ns=6192487
    stat: X open count=40 total_ns=2712709
    stat: X broker_start count=1 total_ns=5129458
    stat: X standin count=4 total_ns=13779583
    stat: K gpu 0x27 0x0 count=4 total_ns=19109986 p50_ns=4888282 p99_ns=5067546 max_ns=5067546 ring_total_ns=4982063 ring_p50_ns=1333683
    stat: K uvm 0x1b 0x0 count=16 total_ns=18831649 p50_ns=1448606 p99_ns=1939388 max_ns=1939388 ring_total_ns=18693584 ring_p50_ns=1441396
    stat: K ctl 0x2b 0x3e count=22 total_ns=13803956 p50_ns=75782 p99_ns=10813969 max_ns=10813969 ring_total_ns=13515188 ring_p50_ns=63941
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10752031 p50_ns=648166 p99_ns=880352 max_ns=880352 ring_total_ns=10519892 ring_p50_ns=635516
    stat: K ctl 0x2b 0x0 count=2 total_ns=6355128 p50_ns=6299297 p99_ns=6299297 max_ns=6299297 ring_total_ns=6332598 ring_p50_ns=6285717
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5327313 p50_ns=309088 p99_ns=657917 max_ns=657917 ring_total_ns=5149707 ring_p50_ns=299828
    stat: K uvm 0x21 0x0 count=26 total_ns=4753248 p50_ns=134473 p99_ns=979305 max_ns=979305 ring_total_ns=4103691 ring_p50_ns=103143
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=4112350 p50_ns=455692 p99_ns=947523 max_ns=947523 ring_total_ns=4026977 ring_p50_ns=439070
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-50000 workload=cuda_plain run=1 exit=0 correct=yes wall_ms=350 ioctls=418 ioctl_us=163346 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=163346651
    stat: X copy count=1449 total_ns=2353208
    stat: X mmap count=26 total_ns=5615550
    stat: X open count=40 total_ns=2845688
    stat: X broker_start count=1 total_ns=4719768
    stat: X standin count=4 total_ns=14119252
    stat: K uvm 0x25 0x0 count=1 total_ns=58049438 p50_ns=58049438 p99_ns=58049438 max_ns=58049438 ring_total_ns=58039748 ring_p50_ns=58039748
    stat: K gpu 0x27 0x0 count=4 total_ns=19495037 p50_ns=4971544 p99_ns=5941659 max_ns=5941659 ring_total_ns=3341283 ring_p50_ns=669137
    stat: K uvm 0x1b 0x0 count=16 total_ns=18607624 p50_ns=1417985 p99_ns=1971620 max_ns=1971620 ring_total_ns=18482984 ring_p50_ns=1411156
    stat: K ctl 0x2b 0x3e count=22 total_ns=12771796 p50_ns=58402 p99_ns=10094252 max_ns=10094252 ring_total_ns=12499385 ring_p50_ns=47601
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10667380 p50_ns=646506 p99_ns=845532 max_ns=845532 ring_total_ns=10440091 ring_p50_ns=632075
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=5465557 p50_ns=5465557 p99_ns=5465557 max_ns=5465557 ring_total_ns=5456646 ring_p50_ns=5456646
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4918141 p50_ns=308947 p99_ns=368569 max_ns=368569 ring_total_ns=4751077 ring_p50_ns=298297
    stat: K uvm 0x21 0x0 count=26 total_ns=4420459 p50_ns=119603 p99_ns=1018956 max_ns=1018956 ring_total_ns=3793752 ring_p50_ns=94013
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=cuda_plain run=1 exit=0 correct=yes wall_ms=405 ioctls=418 ioctl_us=167763 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=167763029
    stat: X copy count=1449 total_ns=2284100
    stat: X mmap count=26 total_ns=5949937
    stat: X open count=40 total_ns=2361249
    stat: X broker_start count=1 total_ns=5198850
    stat: X standin count=4 total_ns=14135223
    stat: K uvm 0x25 0x0 count=1 total_ns=58590536 p50_ns=58590536 p99_ns=58590536 max_ns=58590536 ring_total_ns=58580756 ring_p50_ns=58580756
    stat: K uvm 0x1b 0x0 count=16 total_ns=18756190 p50_ns=1447686 p99_ns=1916128 max_ns=1916128 ring_total_ns=18642399 ring_p50_ns=1438596
    stat: K gpu 0x27 0x0 count=4 total_ns=16991055 p50_ns=4296378 p99_ns=4317798 max_ns=4317798 ring_total_ns=2518763 ring_p50_ns=656937
    stat: K ctl 0x2b 0x3e count=22 total_ns=16901464 p50_ns=70002 p99_ns=14138494 max_ns=14138494 ring_total_ns=16621855 ring_p50_ns=56531
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10624578 p50_ns=637216 p99_ns=852371 max_ns=852371 ring_total_ns=10411009 ring_p50_ns=624806
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4971384 p50_ns=308277 p99_ns=369869 max_ns=369869 ring_total_ns=4798861 ring_p50_ns=298498
    stat: K uvm 0x21 0x0 count=26 total_ns=4613435 p50_ns=115753 p99_ns=968944 max_ns=968944 ring_total_ns=3998373 ring_p50_ns=93312
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3761596 p50_ns=415361 p99_ns=919373 max_ns=919373 ring_total_ns=3683804 ring_p50_ns=406501
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_plain run=2 exit=0 correct=yes wall_ms=316 ioctls=419 ioctl_us=142379 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=2 exit=0 correct=yes wall_ms=491 ioctls=416 ioctl_us=146159 gpu_holders_before=1
C column=interposed workload=cuda_plain run=2 exit=0 correct=yes wall_ms=393 ioctls=418 ioctl_us=166339 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=2 exit=0 correct=yes wall_ms=348 ioctls=419 ioctl_us=135330 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=2 exit=0 correct=yes wall_ms=374 ioctls=418 ioctl_us=160690 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=2 exit=0 correct=yes wall_ms=339 ioctls=418 ioctl_us=169366 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=2 exit=0 correct=yes wall_ms=361 ioctls=418 ioctl_us=161007 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=2 exit=0 correct=yes wall_ms=358 ioctls=418 ioctl_us=165721 gpu_holders_before=1
C column=native workload=cuda_plain run=3 exit=0 correct=yes wall_ms=331 ioctls=419 ioctl_us=136501 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=3 exit=0 correct=yes wall_ms=515 ioctls=416 ioctl_us=156558 gpu_holders_before=1
C column=interposed workload=cuda_plain run=3 exit=0 correct=yes wall_ms=390 ioctls=418 ioctl_us=170017 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=3 exit=0 correct=yes wall_ms=341 ioctls=419 ioctl_us=135252 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=3 exit=0 correct=yes wall_ms=373 ioctls=418 ioctl_us=156686 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=3 exit=0 correct=yes wall_ms=359 ioctls=418 ioctl_us=163004 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=3 exit=0 correct=yes wall_ms=381 ioctls=418 ioctl_us=163367 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=3 exit=0 correct=yes wall_ms=389 ioctls=418 ioctl_us=172277 gpu_holders_before=1
C column=native workload=cuda_plain run=4 exit=0 correct=yes wall_ms=349 ioctls=419 ioctl_us=138826 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=4 exit=0 correct=yes wall_ms=522 ioctls=416 ioctl_us=142895 gpu_holders_before=1
C column=interposed workload=cuda_plain run=4 exit=0 correct=yes wall_ms=394 ioctls=418 ioctl_us=171375 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=4 exit=0 correct=yes wall_ms=362 ioctls=419 ioctl_us=135651 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=4 exit=0 correct=yes wall_ms=365 ioctls=418 ioctl_us=155087 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=4 exit=0 correct=yes wall_ms=401 ioctls=418 ioctl_us=170282 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=4 exit=0 correct=yes wall_ms=395 ioctls=418 ioctl_us=161432 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=4 exit=0 correct=yes wall_ms=350 ioctls=418 ioctl_us=168199 gpu_holders_before=1
C column=native workload=cuda_plain run=5 exit=0 correct=yes wall_ms=349 ioctls=419 ioctl_us=135647 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=5 exit=0 correct=yes wall_ms=449 ioctls=416 ioctl_us=142186 gpu_holders_before=1
C column=interposed workload=cuda_plain run=5 exit=0 correct=yes wall_ms=335 ioctls=418 ioctl_us=167671 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=5 exit=0 correct=yes wall_ms=354 ioctls=419 ioctl_us=141508 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=5 exit=0 correct=yes wall_ms=343 ioctls=418 ioctl_us=151760 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=5 exit=0 correct=yes wall_ms=417 ioctls=418 ioctl_us=176200 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=5 exit=0 correct=yes wall_ms=602 ioctls=418 ioctl_us=326770 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=5 exit=0 correct=yes wall_ms=612 ioctls=418 ioctl_us=277277 gpu_holders_before=1
C column=native workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=383 ioctls=418 ioctl_us=146689 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=native ioctls=418 ioctl_ns=146689251 samples=418 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=58321899 p50_ns=58321899 p99_ns=58321899 max_ns=58321899
    stat: K uvm 0x1b 0x0 count=16 total_ns=19132826 p50_ns=1439817 p99_ns=2114423 max_ns=2114423
    stat: K ctl 0x2b 0x3e count=22 total_ns=17045524 p50_ns=40721 p99_ns=14445411 max_ns=14445411
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10603905 p50_ns=619935 p99_ns=870082 max_ns=870082
    stat: K gpu 0x27 0x0 count=4 total_ns=6018860 p50_ns=1522708 p99_ns=1577260 max_ns=1577260
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4594256 p50_ns=290367 p99_ns=372900 max_ns=372900
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3639869 p50_ns=389610 p99_ns=931693 max_ns=931693
    stat: K uvm 0x21 0x0 count=25 total_ns=3599110 p50_ns=76342 p99_ns=971375 max_ns=971375
C column=runsc-systrap workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=599 ioctls=415 ioctl_us=159480 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=native ioctls=415 ioctl_ns=159480381 samples=415 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=59389876 p50_ns=59389876 p99_ns=59389876 max_ns=59389876
    stat: K uvm 0x1b 0x0 count=16 total_ns=20142119 p50_ns=1527259 p99_ns=2139714 max_ns=2139714
    stat: K ctl 0x2b 0x3e count=22 total_ns=17730685 p50_ns=118153 p99_ns=13573940 max_ns=13573940
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11865856 p50_ns=715887 p99_ns=978594 max_ns=978594
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5598501 p50_ns=358129 p99_ns=404010 max_ns=404010
    stat: K uvm 0x21 0x0 count=25 total_ns=5113801 p50_ns=140094 p99_ns=1076957 max_ns=1076957
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=4163114 p50_ns=454181 p99_ns=1020906 max_ns=1020906
    stat: K ctl 0x2b 0xa06c count=3 total_ns=3505447 p50_ns=1034426 p99_ns=1503107 max_ns=1503107
C column=runsc-kvm workload=cuda_uvm skipped="/dev/kvm absent"
C column=interposed workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=481 ioctls=417 ioctl_us=200143 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=200143695
    stat: X copy count=1441 total_ns=3259897
    stat: X mmap count=27 total_ns=8657978
    stat: X open count=40 total_ns=4029297
    stat: X broker_start count=1 total_ns=4582234
    stat: X standin count=4 total_ns=19154428
    stat: K uvm 0x25 0x0 count=1 total_ns=60230074 p50_ns=60230074 p99_ns=60230074 max_ns=60230074 ring_total_ns=60204694 ring_p50_ns=60204694
    stat: K gpu 0x27 0x0 count=4 total_ns=24961812 p50_ns=6370809 p99_ns=6505982 max_ns=6505982 ring_total_ns=5310363 ring_p50_ns=1449146
    stat: K uvm 0x1b 0x0 count=16 total_ns=20888305 p50_ns=1562850 p99_ns=2144813 max_ns=2144813 ring_total_ns=20674589 ring_p50_ns=1549199
    stat: K ctl 0x2b 0x3e count=22 total_ns=19776410 p50_ns=124083 p99_ns=15303062 max_ns=15303062 ring_total_ns=19335942 ring_p50_ns=101433
    stat: K ctl 0x2b 0xc56f count=16 total_ns=12018630 p50_ns=701067 p99_ns=968834 max_ns=968834 ring_total_ns=11677972 ring_p50_ns=680137
    stat: K uvm 0x21 0x0 count=25 total_ns=6476652 p50_ns=210315 p99_ns=922313 max_ns=922313 ring_total_ns=5549728 ring_p50_ns=171474
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5939818 p50_ns=370669 p99_ns=429080 max_ns=429080 ring_total_ns=5663741 ring_p50_ns=353109
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=4303036 p50_ns=476021 p99_ns=1009155 max_ns=1009155 ring_total_ns=4178373 ring_p50_ns=458111
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=442 ioctls=418 ioctl_us=155435 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=passthrough ioctls=418 ioctl_ns=155435808
    stat: X copy count=0 total_ns=0
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K uvm 0x25 0x0 count=1 total_ns=59844245 p50_ns=59844245 p99_ns=59844245 max_ns=59844245 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x1b 0x0 count=16 total_ns=19771694 p50_ns=1473267 p99_ns=2092902 max_ns=2092902 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x3e count=22 total_ns=19345285 p50_ns=42421 p99_ns=16292768 max_ns=16292768 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11007082 p50_ns=643916 p99_ns=914063 max_ns=914063 ring_total_ns=0 ring_p50_ns=0
    stat: K gpu 0x27 0x0 count=4 total_ns=8021041 p50_ns=2067452 p99_ns=2081882 max_ns=2081882 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4669706 p50_ns=292847 p99_ns=348028 max_ns=348028 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x21 0x0 count=25 total_ns=3955779 p50_ns=95332 p99_ns=979455 max_ns=979455 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3839955 p50_ns=403830 p99_ns=938393 max_ns=938393 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=426 ioctls=417 ioctl_us=198751 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=198751557
    stat: X copy count=1441 total_ns=2496921
    stat: X mmap count=27 total_ns=7609520
    stat: X open count=40 total_ns=4462027
    stat: X broker_start count=1 total_ns=4083742
    stat: X standin count=4 total_ns=18194685
    stat: K uvm 0x25 0x0 count=1 total_ns=59367263 p50_ns=59367263 p99_ns=59367263 max_ns=59367263 ring_total_ns=59343623 ring_p50_ns=59343623
    stat: K gpu 0x27 0x0 count=4 total_ns=27491876 p50_ns=6517123 p99_ns=10577494 max_ns=10577494 ring_total_ns=3490138 ring_p50_ns=801330
    stat: K ctl 0x2b 0x3e count=22 total_ns=23549479 p50_ns=63841 p99_ns=19375564 max_ns=19375564 ring_total_ns=23205639 ring_p50_ns=47161
    stat: K uvm 0x1b 0x0 count=16 total_ns=18994004 p50_ns=1429816 p99_ns=1982899 max_ns=1982899 ring_total_ns=18869861 ring_p50_ns=1422866
    stat: K ctl 0x2b 0xc56f count=16 total_ns=15763205 p50_ns=659057 p99_ns=4138773 max_ns=4138773 ring_total_ns=15514527 ring_p50_ns=643856
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=7153329 p50_ns=7153329 p99_ns=7153329 max_ns=7153329 ring_total_ns=7132229 ring_p50_ns=7132229
    stat: K uvm 0x21 0x0 count=25 total_ns=6678158 p50_ns=133973 p99_ns=1875787 max_ns=1875787 ring_total_ns=5912597 ring_p50_ns=110723
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5922698 p50_ns=312458 p99_ns=960803 max_ns=960803 ring_total_ns=5742343 ring_p50_ns=298257
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-20000 workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=441 ioctls=417 ioctl_us=194676 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=194676909
    stat: X copy count=1441 total_ns=3021478
    stat: X mmap count=27 total_ns=8346330
    stat: X open count=40 total_ns=3471094
    stat: X broker_start count=1 total_ns=3905167
    stat: X standin count=4 total_ns=16793450
    stat: K uvm 0x25 0x0 count=1 total_ns=58130652 p50_ns=58130652 p99_ns=58130652 max_ns=58130652 ring_total_ns=58102142 ring_p50_ns=58102142
    stat: K gpu 0x27 0x0 count=4 total_ns=24826221 p50_ns=6734889 p99_ns=7797195 max_ns=7797195 ring_total_ns=7552138 ring_p50_ns=2182834
    stat: K uvm 0x1b 0x0 count=16 total_ns=20068871 p50_ns=1545578 p99_ns=2094522 max_ns=2094522 ring_total_ns=19865525 ring_p50_ns=1532538
    stat: K ctl 0x2b 0x3e count=22 total_ns=19974372 p50_ns=100243 p99_ns=15935929 max_ns=15935929 ring_total_ns=19575931 ring_p50_ns=84902
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11648882 p50_ns=690678 p99_ns=926053 max_ns=926053 ring_total_ns=11341405 ring_p50_ns=672397
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8560994 p50_ns=8560994 p99_ns=8560994 max_ns=8560994 ring_total_ns=8539224 ring_p50_ns=8539224
    stat: K uvm 0x21 0x0 count=25 total_ns=6299204 p50_ns=185815 p99_ns=1212840 max_ns=1212840 ring_total_ns=5390203 ring_p50_ns=145663
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5412395 p50_ns=345088 p99_ns=389710 max_ns=389710 ring_total_ns=5175000 ring_p50_ns=327048
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-50000 workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=460 ioctls=417 ioctl_us=188939 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=188939479
    stat: X copy count=1441 total_ns=3127516
    stat: X mmap count=27 total_ns=8435558
    stat: X open count=40 total_ns=3823232
    stat: X broker_start count=1 total_ns=3776944
    stat: X standin count=4 total_ns=19284161
    stat: K uvm 0x25 0x0 count=1 total_ns=59041275 p50_ns=59041275 p99_ns=59041275 max_ns=59041275 ring_total_ns=59015484 ring_p50_ns=59015484
    stat: K gpu 0x27 0x0 count=4 total_ns=31053995 p50_ns=6013200 p99_ns=13157568 max_ns=13157568 ring_total_ns=3861938 ring_p50_ns=995305
    stat: K uvm 0x1b 0x0 count=16 total_ns=20538514 p50_ns=1517638 p99_ns=2221296 max_ns=2221296 ring_total_ns=20333777 ring_p50_ns=1502907
    stat: K ctl 0x2b 0x3e count=22 total_ns=16500514 p50_ns=106832 p99_ns=12270147 max_ns=12270147 ring_total_ns=16082869 ring_p50_ns=90313
    stat: K ctl 0x2b 0xc56f count=16 total_ns=12121162 p50_ns=725338 p99_ns=981994 max_ns=981994 ring_total_ns=11803256 ring_p50_ns=705398
    stat: K uvm 0x21 0x0 count=25 total_ns=6115012 p50_ns=191964 p99_ns=947234 max_ns=947234 ring_total_ns=5192344 ring_p50_ns=149713
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5415174 p50_ns=336338 p99_ns=381669 max_ns=381669 ring_total_ns=5119981 ring_p50_ns=319988
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=4129643 p50_ns=457441 p99_ns=983455 max_ns=983455 ring_total_ns=3977420 ring_p50_ns=439542
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=492 ioctls=417 ioctl_us=240561 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=240561097
    stat: X copy count=1441 total_ns=3305476
    stat: X mmap count=27 total_ns=9086000
    stat: X open count=40 total_ns=9166846
    stat: X broker_start count=1 total_ns=8763249
    stat: X standin count=4 total_ns=14902863
    stat: K uvm 0x25 0x0 count=1 total_ns=61472815 p50_ns=61472815 p99_ns=61472815 max_ns=61472815 ring_total_ns=61446455 ring_p50_ns=61446455
    stat: K uvm 0x1b 0x0 count=16 total_ns=25111769 p50_ns=1573630 p99_ns=5507988 max_ns=5507988 ring_total_ns=24860911 ring_p50_ns=1558819
    stat: K ctl 0x2b 0x3e count=22 total_ns=20554574 p50_ns=122324 p99_ns=16082812 max_ns=16082812 ring_total_ns=20104076 ring_p50_ns=96493
    stat: K gpu 0x27 0x0 count=4 total_ns=19032544 p50_ns=4800419 p99_ns=4843961 max_ns=4843961 ring_total_ns=3565069 ring_p50_ns=894902
    stat: K ctl 0x2b 0xc56f count=16 total_ns=12150612 p50_ns=727808 p99_ns=997585 max_ns=997585 ring_total_ns=11814534 ring_p50_ns=700997
    stat: K uvm 0x21 0x0 count=25 total_ns=6448987 p50_ns=205416 p99_ns=980185 max_ns=980185 ring_total_ns=5634940 ring_p50_ns=166514
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5878220 p50_ns=366109 p99_ns=426071 max_ns=426071 ring_total_ns=5610461 ring_p50_ns=351698
    stat: K ctl 0x2b 0xa06c count=3 total_ns=5790484 p50_ns=1100807 p99_ns=3674492 max_ns=3674492 ring_total_ns=5705063 ring_p50_ns=1069057
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=388 ioctls=418 ioctl_us=138202 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=649 ioctls=415 ioctl_us=171049 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=451 ioctls=417 ioctl_us=197785 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=438 ioctls=418 ioctl_us=190199 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=527 ioctls=417 ioctl_us=218608 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=533 ioctls=417 ioctl_us=224322 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=525 ioctls=417 ioctl_us=233588 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=660 ioctls=417 ioctl_us=322450 gpu_holders_before=1
C column=native workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=443 ioctls=418 ioctl_us=161514 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=875 ioctls=415 ioctl_us=210222 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=483 ioctls=417 ioctl_us=224655 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=436 ioctls=418 ioctl_us=159981 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=588 ioctls=417 ioctl_us=238058 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=569 ioctls=417 ioctl_us=270292 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=433 ioctls=417 ioctl_us=195285 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=432 ioctls=417 ioctl_us=175611 gpu_holders_before=1
C column=native workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=391 ioctls=418 ioctl_us=140121 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=635 ioctls=415 ioctl_us=173814 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=514 ioctls=417 ioctl_us=202438 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=436 ioctls=418 ioctl_us=152132 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=504 ioctls=417 ioctl_us=207543 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=479 ioctls=417 ioctl_us=215732 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=528 ioctls=417 ioctl_us=228598 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=411 ioctls=417 ioctl_us=177930 gpu_holders_before=1
C column=native workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=376 ioctls=418 ioctl_us=143032 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=522 ioctls=415 ioctl_us=147996 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=352 ioctls=417 ioctl_us=174447 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=355 ioctls=418 ioctl_us=136087 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=343 ioctls=417 ioctl_us=154750 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=335 ioctls=417 ioctl_us=165739 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=375 ioctls=417 ioctl_us=155253 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=391 ioctls=417 ioctl_us=160072 gpu_holders_before=1

######## scoreboard ########
wall_ms and ioctl_us: median [min-max] over the runs; ok: correct runs / runs
workload    column               ok     wall_ms                ioctls     ioctl_us
nvidia-smi  native               5/5    40 [30-66]             41         2769 [2316-2960]
nvidia-smi  runsc-systrap        5/5    214 [126-317]          39         4448 [3319-16845]
nvidia-smi  interposed           5/5    69 [45-87]             40         6797 [4269-9767]
nvidia-smi  passthrough          5/5    39 [29-51]             41         2911 [2397-4987]
nvidia-smi  interposed-spin      5/5    75 [43-106]            40         3456 [2933-15448]
nvidia-smi  interposed-ns-20000  5/5    72 [46-113]            40         11810 [3916-17898]
nvidia-smi  interposed-ns-50000  5/5    85 [45-190]            40         8849 [3504-14771]
nvidia-smi  interposed-pinned    5/5    84 [48-320]            40         18021 [4042-31036]
cuda_plain  native               5/5    349 [316-512]          419        138826 [135647-235249]
cuda_plain  runsc-systrap        5/5    515 [449-715]          416        146159 [142186-198245]
cuda_plain  interposed           5/5    393 [335-438]          418        170017 [166339-182479]
cuda_plain  passthrough          5/5    352 [341-362]          419        135651 [135252-141508]
cuda_plain  interposed-spin      5/5    373 [343-374]          418        156686 [151760-161451]
cuda_plain  interposed-ns-20000  5/5    359 [339-417]          418        169366 [126641-176200]
cuda_plain  interposed-ns-50000  5/5    381 [350-602]          418        163346 [161007-326770]
cuda_plain  interposed-pinned    5/5    389 [350-612]          418        168199 [165721-277277]
cuda_uvm    native               5/5    388 [376-443]          418        143032 [138202-161514]
cuda_uvm    runsc-systrap        5/5    635 [522-875]          415        171049 [147996-210222]
cuda_uvm    interposed           5/5    481 [352-514]          417        200143 [174447-224655]
cuda_uvm    passthrough          5/5    436 [355-442]          418        155435 [136087-190199]
cuda_uvm    interposed-spin      5/5    504 [343-588]          417        207543 [154750-238058]
cuda_uvm    interposed-ns-20000  5/5    479 [335-569]          417        215732 [165739-270292]
cuda_uvm    interposed-ns-50000  5/5    460 [375-528]          417        195285 [155253-233588]
cuda_uvm    interposed-pinned    5/5    432 [391-660]          417        177930 [160072-322450]

######## hot ioctl kinds ########
per workload the five kinds with the most native time; p50/p99 in us, median [min-max] over correct and failed runs alike
nvidia-smi:
  ctl 0x29 0x0               native               count=3 3 3 3 3 p50_us=366.7 [306.1-432.4] p99_us=632.6 [487.1-649.6]
  ctl 0x29 0x0               runsc-systrap        count=3 3 3 3 3 p50_us=450.4 [360.6-477.8] p99_us=686.1 [652.7-741.5]
  ctl 0x29 0x0               interposed           count=3 3 3 3 3 p50_us=411.7 [368.9-993.4] p99_us=708.8 [696.4-1854.0]
  ctl 0x29 0x0               passthrough          count=3 3 3 3 3 p50_us=360.5 [317.6-401.7] p99_us=633.0 [522.9-678.4]
  ctl 0x29 0x0               interposed-spin      count=3 3 3 3 3 p50_us=384.0 [322.4-404.4] p99_us=686.2 [641.0-3874.4]
  ctl 0x29 0x0               interposed-ns-20000  count=3 3 3 3 3 p50_us=497.9 [384.1-1833.2] p99_us=750.7 [682.1-3371.5]
  ctl 0x29 0x0               interposed-ns-50000  count=3 3 3 3 3 p50_us=503.9 [379.2-967.4] p99_us=727.7 [686.4-1067.1]
  ctl 0x29 0x0               interposed-pinned    count=3 3 3 3 3 p50_us=440.8 [357.8-883.9] p99_us=802.3 [660.4-1131.8]
  ctl 0x2b 0x80              native               count=1 1 1 1 1 p50_us=751.1 [692.3-771.9] p99_us=751.1 [692.3-771.9]
  ctl 0x2b 0x80              runsc-systrap        count=1 1 1 1 1 p50_us=850.2 [802.6-1366.6] p99_us=850.2 [802.6-1366.6]
  ctl 0x2b 0x80              interposed           count=1 1 1 1 1 p50_us=819.4 [782.0-1075.6] p99_us=819.4 [782.0-1075.6]
  ctl 0x2b 0x80              passthrough          count=1 1 1 1 1 p50_us=756.0 [722.6-778.9] p99_us=756.0 [722.6-778.9]
  ctl 0x2b 0x80              interposed-spin      count=1 1 1 1 1 p50_us=788.8 [762.8-2351.3] p99_us=788.8 [762.8-2351.3]
  ctl 0x2b 0x80              interposed-ns-20000  count=1 1 1 1 1 p50_us=840.7 [775.5-1494.9] p99_us=840.7 [775.5-1494.9]
  ctl 0x2b 0x80              interposed-ns-50000  count=1 1 1 1 1 p50_us=880.3 [804.4-927.2] p99_us=880.3 [804.4-927.2]
  ctl 0x2b 0x80              interposed-pinned    count=1 1 1 1 1 p50_us=927.6 [794.1-3598.4] p99_us=927.6 [794.1-3598.4]
  ctl 0x2b 0x2080            native               count=1 1 1 1 1 p50_us=351.1 [316.0-494.2] p99_us=351.1 [316.0-494.2]
  ctl 0x2b 0x2080            runsc-systrap        count=1 1 1 1 1 p50_us=415.5 [379.3-547.6] p99_us=415.5 [379.3-547.6]
  ctl 0x2b 0x2080            interposed           count=1 1 1 1 1 p50_us=434.7 [393.3-1160.5] p99_us=434.7 [393.3-1160.5]
  ctl 0x2b 0x2080            passthrough          count=1 1 1 1 1 p50_us=343.5 [333.9-350.4] p99_us=343.5 [333.9-350.4]
  ctl 0x2b 0x2080            interposed-spin      count=1 1 1 1 1 p50_us=376.1 [351.8-390.9] p99_us=376.1 [351.8-390.9]
  ctl 0x2b 0x2080            interposed-ns-20000  count=1 1 1 1 1 p50_us=436.7 [413.1-1026.4] p99_us=436.7 [413.1-1026.4]
  ctl 0x2b 0x2080            interposed-ns-50000  count=1 1 1 1 1 p50_us=496.9 [385.6-966.7] p99_us=496.9 [385.6-966.7]
  ctl 0x2b 0x2080            interposed-pinned    count=1 1 1 1 1 p50_us=489.1 [373.6-906.9] p99_us=489.1 [373.6-906.9]
  ctl 0x2a 0x20800406        native               count=2 2 2 2 2 p50_us=87.4 [49.1-110.3] p99_us=87.4 [49.1-110.3]
  ctl 0x2a 0x20800406        runsc-systrap        count=2 2 2 2 2 p50_us=169.4 [108.5-711.1] p99_us=169.4 [108.5-711.1]
  ctl 0x2a 0x20800406        interposed           count=2 2 2 2 2 p50_us=170.9 [97.6-176.6] p99_us=170.9 [97.6-176.6]
  ctl 0x2a 0x20800406        passthrough          count=2 2 2 2 2 p50_us=75.3 [48.4-98.6] p99_us=75.3 [48.4-98.6]
  ctl 0x2a 0x20800406        interposed-spin      count=2 2 2 2 2 p50_us=102.6 [60.0-5426.4] p99_us=102.6 [60.0-5426.4]
  ctl 0x2a 0x20800406        interposed-ns-20000  count=2 2 2 2 2 p50_us=372.8 [108.3-1135.4] p99_us=372.8 [108.3-1135.4]
  ctl 0x2a 0x20800406        interposed-ns-50000  count=2 2 2 2 2 p50_us=893.1 [113.0-1071.9] p99_us=893.1 [113.0-1071.9]
  ctl 0x2a 0x20800406        interposed-pinned    count=2 2 2 2 2 p50_us=486.2 [97.1-830.2] p99_us=486.2 [97.1-830.2]
  uvm 0x30000001 0x0         native               count=1 1 1 1 1 p50_us=107.4 [73.6-187.1] p99_us=107.4 [73.6-187.1]
  uvm 0x30000001 0x0         runsc-systrap        count=1 1 1 1 1 p50_us=121.7 [96.8-1375.1] p99_us=121.7 [96.8-1375.1]
  uvm 0x30000001 0x0         interposed           count=1 1 1 1 1 p50_us=151.6 [81.2-303.0] p99_us=151.6 [81.2-303.0]
  uvm 0x30000001 0x0         passthrough          count=1 1 1 1 1 p50_us=122.2 [74.2-1410.9] p99_us=122.2 [74.2-1410.9]
  uvm 0x30000001 0x0         interposed-spin      count=1 1 1 1 1 p50_us=74.2 [53.5-75.9] p99_us=74.2 [53.5-75.9]
  uvm 0x30000001 0x0         interposed-ns-20000  count=1 1 1 1 1 p50_us=139.4 [89.6-186.8] p99_us=139.4 [89.6-186.8]
  uvm 0x30000001 0x0         interposed-ns-50000  count=1 1 1 1 1 p50_us=150.0 [98.6-1999.8] p99_us=150.0 [98.6-1999.8]
  uvm 0x30000001 0x0         interposed-pinned    count=1 1 1 1 1 p50_us=601.1 [89.1-4643.9] p99_us=601.1 [89.1-4643.9]
cuda_plain:
  uvm 0x25 0x0               native               count=1 1 1 1 1 p50_us=57611.4 [57468.4-81766.8] p99_us=57611.4 [57468.4-81766.8]
  uvm 0x25 0x0               runsc-systrap        count=1 1 1 1 1 p50_us=58256.8 [57977.4-59320.8] p99_us=58256.8 [57977.4-59320.8]
  uvm 0x25 0x0               interposed           count=1 1 1 1 1 p50_us=57858.3 [57558.5-58761.1] p99_us=57858.3 [57558.5-58761.1]
  uvm 0x25 0x0               passthrough          count=1 1 1 1 1 p50_us=57608.0 [57393.6-58070.1] p99_us=57608.0 [57393.6-58070.1]
  uvm 0x25 0x0               interposed-spin      count=1 1 1 1 1 p50_us=58325.8 [57872.1-58731.1] p99_us=58325.8 [57872.1-58731.1]
  uvm 0x25 0x0               interposed-ns-20000  count=1 1 1 1 1 p50_us=58054.3 [1640.9-58320.8] p99_us=58054.3 [1640.9-58320.8]
  uvm 0x25 0x0               interposed-ns-50000  count=1 1 1 1 1 p50_us=58049.4 [57771.7-59665.4] p99_us=58049.4 [57771.7-59665.4]
  uvm 0x25 0x0               interposed-pinned    count=1 1 1 1 1 p50_us=58864.5 [58590.5-62728.0] p99_us=58864.5 [58590.5-62728.0]
  uvm 0x1b 0x0               native               count=16 16 16 16 16 p50_us=1408.2 [1388.8-1448.1] p99_us=1862.9 [1844.7-2061.9]
  uvm 0x1b 0x0               runsc-systrap        count=16 16 16 16 16 p50_us=1449.9 [1424.2-1480.7] p99_us=1942.2 [1934.4-3720.4]
  uvm 0x1b 0x0               interposed           count=16 16 16 16 16 p50_us=1456.4 [1451.3-1470.6] p99_us=1923.6 [1911.8-2042.7]
  uvm 0x1b 0x0               passthrough          count=16 16 16 16 16 p50_us=1399.1 [1383.6-1407.0] p99_us=1867.2 [1858.5-1903.4]
  uvm 0x1b 0x0               interposed-spin      count=16 16 16 16 16 p50_us=1406.3 [1405.4-1424.2] p99_us=1927.7 [1896.2-1946.1]
  uvm 0x1b 0x0               interposed-ns-20000  count=16 16 16 16 16 p50_us=1462.0 [1419.4-1476.1] p99_us=1942.0 [1932.0-1961.1]
  uvm 0x1b 0x0               interposed-ns-50000  count=16 16 16 16 16 p50_us=1420.8 [1387.2-1429.4] p99_us=1962.3 [1918.3-1986.1]
  uvm 0x1b 0x0               interposed-pinned    count=16 16 16 16 16 p50_us=1429.5 [1421.3-1770.5] p99_us=1903.8 [1888.2-3333.6]
  ctl 0x2b 0x3e              native               count=22 22 22 22 22 p50_us=25.4 [24.4-44.4] p99_us=10772.4 [10738.3-21206.8]
  ctl 0x2b 0x3e              runsc-systrap        count=22 22 22 22 22 p50_us=76.5 [62.9-115.5] p99_us=10732.8 [9803.6-15687.2]
  ctl 0x2b 0x3e              interposed           count=22 22 22 22 22 p50_us=75.8 [74.8-86.6] p99_us=10320.7 [9771.1-11332.5]
  ctl 0x2b 0x3e              passthrough          count=22 22 22 22 22 p50_us=24.8 [24.5-26.8] p99_us=10603.3 [10435.7-11237.7]
  ctl 0x2b 0x3e              interposed-spin      count=22 22 22 22 22 p50_us=40.0 [35.1-42.3] p99_us=10848.5 [9817.3-11503.4]
  ctl 0x2b 0x3e              interposed-ns-20000  count=22 22 22 22 22 p50_us=75.8 [74.0-87.9] p99_us=10847.9 [10808.0-11059.7]
  ctl 0x2b 0x3e              interposed-ns-50000  count=22 22 22 22 22 p50_us=64.4 [58.4-100.4] p99_us=10724.2 [10094.3-11929.0]
  ctl 0x2b 0x3e              interposed-pinned    count=22 22 22 22 22 p50_us=64.6 [62.7-133.0] p99_us=11242.3 [10760.3-16051.6]
  ctl 0x2b 0xc56f            native               count=16 16 16 16 16 p50_us=584.6 [581.9-626.7] p99_us=841.7 [803.9-887.3]
  ctl 0x2b 0xc56f            runsc-systrap        count=16 16 16 16 16 p50_us=645.5 [629.1-687.0] p99_us=913.1 [841.0-928.0]
  ctl 0x2b 0xc56f            interposed           count=16 16 16 16 16 p50_us=643.4 [629.8-681.6] p99_us=899.7 [851.8-922.0]
  ctl 0x2b 0xc56f            passthrough          count=16 16 16 16 16 p50_us=584.0 [582.1-589.7] p99_us=835.8 [809.1-847.0]
  ctl 0x2b 0xc56f            interposed-spin      count=16 16 16 16 16 p50_us=602.7 [597.9-606.5] p99_us=850.5 [820.9-861.8]
  ctl 0x2b 0xc56f            interposed-ns-20000  count=16 16 16 16 16 p50_us=648.2 [643.6-660.6] p99_us=880.4 [857.4-910.9]
  ctl 0x2b 0xc56f            interposed-ns-50000  count=16 16 16 16 16 p50_us=655.7 [646.5-703.7] p99_us=890.0 [845.5-975.8]
  ctl 0x2b 0xc56f            interposed-pinned    count=16 16 16 16 16 p50_us=631.3 [618.0-763.6] p99_us=878.4 [841.5-2513.8]
  uvm 0x30000001 0x0         native               count=1 1 1 1 1 p50_us=62.9 [60.2-33344.6] p99_us=62.9 [60.2-33344.6]
  uvm 0x30000001 0x0         runsc-systrap        count=1 1 1 1 1 p50_us=81.5 [79.3-126.3] p99_us=81.5 [79.3-126.3]
  uvm 0x30000001 0x0         interposed           count=1 1 1 1 1 p50_us=86.8 [81.7-106.2] p99_us=86.8 [81.7-106.2]
  uvm 0x30000001 0x0         passthrough          count=1 1 1 1 1 p50_us=66.7 [65.0-72.7] p99_us=66.7 [65.0-72.7]
  uvm 0x30000001 0x0         interposed-spin      count=1 1 1 1 1 p50_us=56.9 [50.3-61.1] p99_us=56.9 [50.3-61.1]
  uvm 0x30000001 0x0         interposed-ns-20000  count=1 1 1 1 1 p50_us=77.9 [75.1-90.0] p99_us=77.9 [75.1-90.0]
  uvm 0x30000001 0x0         interposed-ns-50000  count=1 1 1 1 1 p50_us=79.3 [61.6-90.9] p99_us=79.3 [61.6-90.9]
  uvm 0x30000001 0x0         interposed-pinned    count=1 1 1 1 1 p50_us=71.0 [69.1-91.3] p99_us=71.0 [69.1-91.3]
cuda_uvm:
  uvm 0x25 0x0               native               count=1 1 1 1 1 p50_us=58321.9 [58076.7-60160.2] p99_us=58321.9 [58076.7-60160.2]
  uvm 0x25 0x0               runsc-systrap        count=1 1 1 1 1 p50_us=59389.9 [58340.8-62780.3] p99_us=59389.9 [58340.8-62780.3]
  uvm 0x25 0x0               interposed           count=1 1 1 1 1 p50_us=60230.1 [58293.6-61559.6] p99_us=60230.1 [58293.6-61559.6]
  uvm 0x25 0x0               passthrough          count=1 1 1 1 1 p50_us=59844.2 [57477.8-60532.8] p99_us=59844.2 [57477.8-60532.8]
  uvm 0x25 0x0               interposed-spin      count=1 1 1 1 1 p50_us=60760.8 [58227.5-67562.7] p99_us=60760.8 [58227.5-67562.7]
  uvm 0x25 0x0               interposed-ns-20000  count=1 1 1 1 1 p50_us=58130.7 [57986.6-66477.1] p99_us=58130.7 [57986.6-66477.1]
  uvm 0x25 0x0               interposed-ns-50000  count=1 1 1 1 1 p50_us=60838.6 [57640.5-65817.6] p99_us=60838.6 [57640.5-65817.6]
  uvm 0x25 0x0               interposed-pinned    count=1 1 1 1 1 p50_us=59048.5 [57986.8-64756.2] p99_us=59048.5 [57986.8-64756.2]
  uvm 0x1b 0x0               native               count=16 16 16 16 16 p50_us=1405.4 [1381.4-1439.8] p99_us=1923.6 [1869.3-2114.4]
  uvm 0x1b 0x0               runsc-systrap        count=16 16 16 16 16 p50_us=1527.3 [1450.2-1598.9] p99_us=2139.7 [1968.0-2344.5]
  uvm 0x1b 0x0               interposed           count=16 16 16 16 16 p50_us=1525.7 [1465.8-1562.8] p99_us=2121.0 [1919.2-2212.0]
  uvm 0x1b 0x0               passthrough          count=16 16 16 16 16 p50_us=1445.3 [1390.1-1474.9] p99_us=2043.4 [1875.2-2108.0]
  uvm 0x1b 0x0               interposed-spin      count=16 16 16 16 16 p50_us=1429.8 [1419.9-1609.7] p99_us=3270.1 [1915.7-6815.6]
  uvm 0x1b 0x0               interposed-ns-20000  count=16 16 16 16 16 p50_us=1545.6 [1445.3-1604.3] p99_us=2094.5 [1912.7-5096.8]
  uvm 0x1b 0x0               interposed-ns-50000  count=16 16 16 16 16 p50_us=1517.6 [1419.5-1555.9] p99_us=2169.0 [1897.6-2735.7]
  uvm 0x1b 0x0               interposed-pinned    count=16 16 16 16 16 p50_us=1468.4 [1428.2-1573.6] p99_us=1951.0 [1907.4-5508.0]
  ctl 0x2b 0x3e              native               count=22 22 22 22 22 p50_us=34.3 [24.6-42.7] p99_us=11557.2 [10394.3-15713.4]
  ctl 0x2b 0x3e              runsc-systrap        count=22 22 22 22 22 p50_us=118.2 [86.3-164.3] p99_us=13573.9 [10764.9-16115.4]
  ctl 0x2b 0x3e              interposed           count=22 22 22 22 22 p50_us=106.1 [75.2-124.1] p99_us=15303.1 [10246.9-16058.4]
  ctl 0x2b 0x3e              passthrough          count=22 22 22 22 22 p50_us=37.7 [23.3-42.4] p99_us=14618.8 [9671.1-16292.8]
  ctl 0x2b 0x3e              interposed-spin      count=22 22 22 22 22 p50_us=63.8 [41.5-78.6] p99_us=15283.9 [10603.4-19375.6]
  ctl 0x2b 0x3e              interposed-ns-20000  count=22 22 22 22 22 p50_us=122.9 [80.7-238.5] p99_us=15794.8 [10122.3-16104.0]
  ctl 0x2b 0x3e              interposed-ns-50000  count=22 22 22 22 22 p50_us=115.0 [62.6-241.8] p99_us=15635.5 [8628.2-16786.5]
  ctl 0x2b 0x3e              interposed-pinned    count=22 22 22 22 22 p50_us=87.8 [64.0-395.0] p99_us=11069.7 [8926.3-16082.8]
  ctl 0x2b 0xc56f            native               count=16 16 16 16 16 p50_us=606.5 [597.1-633.2] p99_us=870.1 [827.5-934.6]
  ctl 0x2b 0xc56f            runsc-systrap        count=16 16 16 16 16 p50_us=715.9 [659.4-824.0] p99_us=1001.4 [906.9-1481.8]
  ctl 0x2b 0xc56f            interposed           count=16 16 16 16 16 p50_us=701.1 [642.5-703.5] p99_us=968.8 [892.3-1170.8]
  ctl 0x2b 0xc56f            passthrough          count=16 16 16 16 16 p50_us=620.6 [586.9-643.9] p99_us=894.5 [835.2-916.6]
  ctl 0x2b 0xc56f            interposed-spin      count=16 16 16 16 16 p50_us=674.3 [598.6-705.6] p99_us=2687.9 [815.6-4138.8]
  ctl 0x2b 0xc56f            interposed-ns-20000  count=16 16 16 16 16 p50_us=709.4 [640.1-849.2] p99_us=1497.0 [908.1-3843.0]
  ctl 0x2b 0xc56f            interposed-ns-50000  count=16 16 16 16 16 p50_us=725.3 [641.6-806.2] p99_us=982.0 [894.3-2024.2]
  ctl 0x2b 0xc56f            interposed-pinned    count=16 16 16 16 16 p50_us=659.5 [623.9-1074.3] p99_us=900.9 [839.1-1647.8]
  gpu 0x27 0x0               native               count=4 4 4 4 4 p50_us=1522.7 [1395.7-2034.6] p99_us=1577.3 [1444.0-2067.8]
  gpu 0x27 0x0               runsc-systrap        count=4 4 4 4 4 p50_us=643.2 [307.3-929.7] p99_us=851.3 [366.7-1062.9]
  gpu 0x27 0x0               interposed           count=4 4 4 4 4 p50_us=6147.7 [4392.0-6370.8] p99_us=6359.8 [4502.0-6758.3]
  gpu 0x27 0x0               passthrough          count=4 4 4 4 4 p50_us=1944.0 [1319.6-2067.5] p99_us=2065.1 [1353.9-2088.3]
  gpu 0x27 0x0               interposed-spin      count=4 4 4 4 4 p50_us=6517.1 [4783.3-7870.4] p99_us=9771.0 [4900.1-10577.5]
  gpu 0x27 0x0               interposed-ns-20000  count=4 4 4 4 4 p50_us=6720.0 [4282.7-7854.4] p99_us=7218.6 [4423.2-14682.5]
  gpu 0x27 0x0               interposed-ns-50000  count=4 4 4 4 4 p50_us=6037.1 [4342.4-6659.7] p99_us=6505.7 [4360.5-13157.6]
  gpu 0x27 0x0               interposed-pinned    count=4 4 4 4 4 p50_us=4955.0 [4176.0-6934.0] p99_us=5021.3 [4231.9-7431.6]

######## where the interposed column spends more ########
per workload: per ioctl kind, median over runs of its total time, interposed minus native;
the ten largest differences, then the sum over every kind both columns issued
nvidia-smi:        241.7 us  ctl 0x29 0x0               count=3
nvidia-smi:        196.4 us  ctl 0x2a 0x202             count=4
nvidia-smi:        188.0 us  gpu 0xda 0x0               count=1
nvidia-smi:        164.9 us  gpu 0xc9 0x0               count=2
nvidia-smi:        139.0 us  ctl 0x2a 0x2080014a        count=2
nvidia-smi:        125.5 us  ctl 0x2a 0x20800406        count=2
nvidia-smi:        105.3 us  ctl 0x2a 0x214             count=2
nvidia-smi:         89.5 us  ctl 0x2a 0x201             count=2
nvidia-smi:         83.6 us  ctl 0x2b 0x2080            count=1
nvidia-smi:         76.1 us  ctl 0x2a 0x20801802        count=1
nvidia-smi:       2406.7 us  over 40 calls of the kinds both columns issued
cuda_plain:      11879.3 us  gpu 0x27 0x0               count=4
cuda_plain:       1896.9 us  uvm 0x21 0x0               count=26
cuda_plain:       1115.1 us  ctl 0x4e 0x0               count=25
cuda_plain:       1079.1 us  ctl 0x2a 0xd01             count=25
cuda_plain:       1037.3 us  uvm 0x1b 0x0               count=16
cuda_plain:       1009.0 us  ctl 0x2a 0x906f0101        count=24
cuda_plain:       1002.9 us  uvm 0x49 0x0               count=26
cuda_plain:        901.5 us  ctl 0x2b 0x40              count=16
cuda_plain:        824.7 us  ctl 0x2b 0xc56f            count=16
cuda_plain:        773.2 us  ctl 0x2b 0x3e              count=22
cuda_plain:      28421.6 us  over 418 calls of the kinds both columns issued
cuda_uvm:      17570.4 us  gpu 0x27 0x0               count=4
cuda_uvm:       6043.5 us  ctl 0x2b 0x3e              count=22
cuda_uvm:       3331.9 us  uvm 0x21 0x0               count=25
cuda_uvm:       2168.6 us  ctl 0x4e 0x0               count=25
cuda_uvm:       2007.5 us  uvm 0x1b 0x0               count=16
cuda_uvm:       1908.2 us  uvm 0x25 0x0               count=1
cuda_uvm:       1669.0 us  ctl 0x2b 0xc56f            count=16
cuda_uvm:       1649.4 us  ctl 0x2a 0x906f0101        count=24
cuda_uvm:       1449.1 us  ctl 0x2a 0xd01             count=25
cuda_uvm:       1292.3 us  ctl 0x2b 0x40              count=15
cuda_uvm:      55334.8 us  over 417 calls of the kinds both columns issued

######## split of the interposed time ########
SPLIT_SPIN=262144 (interposed-spin) SPLIT_SPIN_NS=20000,50000 (interposed-ns-*)
per workload and interposed column, summed over the kinds it shares with native (median
over runs per kind), ms: call = in the interposer's hook; ring = of it, ring submission
to completion; driver = the native column's time for the same kinds; proxy = call - ring;
hop = ring - driver (the broker's hop, its staging and the driver call there)
nvidia-smi  interposed           calls=40 call=5.1 ring=4.5 driver=2.7 proxy=0.5 hop=1.9
nvidia-smi  passthrough          calls=40 call=2.7 ring=0.0 driver=2.6 proxy=2.7 hop=-2.6
nvidia-smi  interposed-spin      calls=40 call=3.3 ring=2.9 driver=2.7 proxy=0.5 hop=0.2
nvidia-smi  interposed-ns-20000  calls=40 call=6.6 ring=5.9 driver=2.7 proxy=0.7 hop=3.2
nvidia-smi  interposed-ns-50000  calls=40 call=5.5 ring=5.0 driver=2.7 proxy=0.6 hop=2.3
nvidia-smi  interposed-pinned    calls=40 call=8.4 ring=7.5 driver=2.7 proxy=1.0 hop=4.8
cuda_plain  interposed           calls=418 call=168.0 ring=149.3 driver=139.5 proxy=18.7 hop=9.8
cuda_plain  passthrough          calls=417 call=135.6 ring=0.0 driver=139.5 proxy=135.6 hop=-139.5
cuda_plain  interposed-spin      calls=418 call=154.7 ring=136.1 driver=139.5 proxy=18.6 hop=-3.5
cuda_plain  interposed-ns-20000  calls=418 call=166.6 ring=145.8 driver=139.5 proxy=20.9 hop=6.2
cuda_plain  interposed-ns-50000  calls=418 call=164.2 ring=143.1 driver=139.5 proxy=21.0 hop=3.6
cuda_plain  interposed-pinned    calls=418 call=165.0 ring=145.9 driver=139.5 proxy=19.1 hop=6.4
cuda_uvm    interposed           calls=417 call=195.8 ring=169.5 driver=140.5 proxy=26.3 hop=29.1
cuda_uvm    passthrough          calls=416 call=152.5 ring=0.0 driver=140.4 proxy=152.5 hop=-140.4
cuda_uvm    interposed-spin      calls=417 call=190.5 ring=160.7 driver=140.5 proxy=29.8 hop=20.3
cuda_uvm    interposed-ns-20000  calls=417 call=203.9 ring=176.1 driver=140.5 proxy=27.8 hop=35.6
cuda_uvm    interposed-ns-50000  calls=417 call=189.6 ring=161.4 driver=140.5 proxy=28.3 hop=20.9
cuda_uvm    interposed-pinned    calls=417 call=176.1 ring=154.0 driver=140.5 proxy=22.1 hop=13.5

######## summary ########
cargo build nv_interpose + broker + nv_trace_audit: exit=0
layout tables: exit=0
cc nvtrace.c: exit=0
nvcc cuda_plain.cu: exit=0
nvcc cuda_uvm.cu: exit=0
native_gpu_scoreboard.sh: every cell correct
script_exit: 0
load_after: 22.17
```

</details>

<details>
<summary>split scoreboard, invocation 2 (click to expand)</summary>

```text
load_before: 22.17

######## native_gpu_scoreboard.sh ########
date_utc: 2026-12-01T13:41:57Z
commit: unknown
kernel: Linux 7.0.0-1017-aws x86_64
PRETTY_NAME="Ubuntu 24.04.5 LTS"
CPU(s):                                  32
Model name:                              AMD EPYC 7R13 Processor
MemTotal:       260437784 kB
rustc 1.100.0 (0ef1bc386 2026-11-09)
runs per cell: 5

######## driver and userspace ########
loaded module: 615.71.09
installed userspace: 615.71.09
userspace used: 615.71.09 (installed)
Cuda compilation tools, release 13.4, V13.4.92
Build cuda_13.4.r13.4/compiler.38855100_0
runsc version release-20261123.2
spec: 1.2.1
/dev/kvm: absent

######## build ########
--- cargo build nv_interpose + broker + nv_trace_audit
$ cargo build --quiet --release --manifest-path ./Cargo.toml -p rvisor-warden-gpuio --example nv_interpose --bin rvisor-warden-gpuio -p rvisor-warden-gpu --example nv_trace_audit
--- cargo build nv_interpose + broker + nv_trace_audit: exit=0 wall_ms=187
--- layout tables
$ sh -c "$0" --driver "$1" --shim-tables > "$2" $TARGET/release/examples/nv_trace_audit 615.71.09 $WORK/nvtrace_tables.h
--- layout tables: exit=0 wall_ms=5
--- cc nvtrace.c
$ cc -O2 -fPIC -shared -pthread -DNVT_TABLES="nvtrace_tables.h" -I$WORK -o $WORK/libnvtrace.so ./crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c -ldl
--- cc nvtrace.c: exit=0 wall_ms=433
--- nvcc cuda_plain.cu
$ $CUDA_HOME/bin/nvcc -O2 -o $WORK/cuda_plain ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_plain.cu
--- nvcc cuda_plain.cu: exit=0 wall_ms=1237
--- nvcc cuda_uvm.cu
$ $CUDA_HOME/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=977
TORCH_PYTHON not set: no torch_work row

######## cells ########
columns: native = the program on the host kernel (with the statistics shim preloaded);
  runsc-<platform> = runsc --nvproxy on that platform (shim preloaded inside the sandbox);
  interposed = the program on the host kernel with nv_interpose preloaded: every /dev/nvidia*
  call through NvidiaProxy and a broker child. Not a sandbox; no rvisor kernel, no trap cost.
adapter: held open by the script for the whole run (gpu_holders_before counts that descriptor)
C column=native workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=28 ioctls=41 ioctl_us=2489 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=native ioctls=41 ioctl_ns=2489321 samples=41 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1010545 p50_ns=334648 p99_ns=644926 max_ns=644926
    stat: K ctl 0x2b 0x80 count=1 total_ns=700818 p50_ns=700818 p99_ns=700818 max_ns=700818
    stat: K ctl 0x2b 0x2080 count=1 total_ns=332848 p50_ns=332848 p99_ns=332848 max_ns=332848
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=100853 p50_ns=51091 p99_ns=51091 max_ns=51091
    stat: K uvm 0x30000001 0x0 count=1 total_ns=62592 p50_ns=62592 p99_ns=62592 max_ns=62592
    stat: K ctl 0x2b 0x0 count=1 total_ns=31781 p50_ns=31781 p99_ns=31781 max_ns=31781
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=31200 p50_ns=15720 p99_ns=15720 max_ns=15720
    stat: K ctl 0x2a 0x202 count=4 total_ns=30000 p50_ns=7280 p99_ns=10240 max_ns=10240
C column=runsc-systrap workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=118 ioctls=39 ioctl_us=3036 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=native ioctls=39 ioctl_ns=3036480 samples=39 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=945593 p50_ns=350729 p99_ns=562864 max_ns=562864
    stat: K ctl 0x2b 0x80 count=1 total_ns=808060 p50_ns=808060 p99_ns=808060 max_ns=808060
    stat: K ctl 0x2b 0x2080 count=1 total_ns=378130 p50_ns=378130 p99_ns=378130 max_ns=378130
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=198286 p50_ns=131874 p99_ns=131874 max_ns=131874
    stat: K ctl 0x2b 0x0 count=1 total_ns=75522 p50_ns=75522 p99_ns=75522 max_ns=75522
    stat: K uvm 0x30000001 0x0 count=1 total_ns=74032 p50_ns=74032 p99_ns=74032 max_ns=74032
    stat: K ctl 0x2a 0x202 count=4 total_ns=66682 p50_ns=14320 p99_ns=26721 max_ns=26721
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=60522 p50_ns=32391 p99_ns=32391 max_ns=32391
C column=runsc-kvm workload=nvidia-smi skipped="/dev/kvm absent"
C column=interposed workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=4193 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=4193979
    stat: X copy count=126 total_ns=192515
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=350448
    stat: X broker_start count=1 total_ns=6286126
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1101928 p50_ns=353379 p99_ns=681387 max_ns=681387 ring_total_ns=1078118 ring_p50_ns=345219
    stat: K ctl 0x2b 0x80 count=1 total_ns=825961 p50_ns=825961 p99_ns=825961 max_ns=825961 ring_total_ns=811730 ring_p50_ns=811730
    stat: K ctl 0x2b 0x2080 count=1 total_ns=387240 p50_ns=387240 p99_ns=387240 max_ns=387240 ring_total_ns=377320 ring_p50_ns=377320
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=199076 p50_ns=128064 p99_ns=128064 max_ns=128064 ring_total_ns=177704 ring_p50_ns=114492
    stat: K ctl 0x2a 0x202 count=4 total_ns=177634 p50_ns=47071 p99_ns=47761 max_ns=47761 ring_total_ns=145854 ring_p50_ns=37901
    stat: K ctl 0x2a 0x214 count=2 total_ns=139854 p50_ns=82472 p99_ns=82472 max_ns=82472 ring_total_ns=99551 ring_p50_ns=58261
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=124164 p50_ns=62982 p99_ns=62982 max_ns=62982 ring_total_ns=105363 ring_p50_ns=53302
    stat: K gpu 0xc9 0x0 count=2 total_ns=107103 p50_ns=56232 p99_ns=56232 max_ns=56232 ring_total_ns=95772 ring_p50_ns=49991
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2474 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=passthrough ioctls=41 ioctl_ns=2474959
    stat: X copy count=0 total_ns=0
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=983894 p50_ns=313297 p99_ns=642806 max_ns=642806 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x80 count=1 total_ns=708228 p50_ns=708228 p99_ns=708228 max_ns=708228 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x2080 count=1 total_ns=342509 p50_ns=342509 p99_ns=342509 max_ns=342509 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=89162 p50_ns=45991 p99_ns=45991 max_ns=45991 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x30000001 0x0 count=1 total_ns=62051 p50_ns=62051 p99_ns=62051 max_ns=62051 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x41 count=1 total_ns=41571 p50_ns=41571 p99_ns=41571 max_ns=41571 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x202 count=4 total_ns=31490 p50_ns=6969 p99_ns=11770 max_ns=11770 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=24262 p50_ns=12651 p99_ns=12651 max_ns=12651 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=3046 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=3046474
    stat: X copy count=126 total_ns=207208
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=418952
    stat: X broker_start count=1 total_ns=6301297
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1001905 p50_ns=329628 p99_ns=633166 max_ns=633166 ring_total_ns=977085 ring_p50_ns=320438
    stat: K ctl 0x2b 0x80 count=1 total_ns=765209 p50_ns=765209 p99_ns=765209 max_ns=765209 ring_total_ns=752439 ring_p50_ns=752439
    stat: K ctl 0x2b 0x2080 count=1 total_ns=359769 p50_ns=359769 p99_ns=359769 max_ns=359769 ring_total_ns=347229 ring_p50_ns=347229
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=113072 p50_ns=59081 p99_ns=59081 max_ns=59081 ring_total_ns=93932 ring_p50_ns=48521
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=86652 p50_ns=56791 p99_ns=56791 max_ns=56791 ring_total_ns=69072 ring_p50_ns=48741
    stat: K ctl 0x2a 0x202 count=4 total_ns=85281 p50_ns=23340 p99_ns=27461 max_ns=27461 ring_total_ns=50881 ring_p50_ns=13740
    stat: K ctl 0x2a 0x214 count=2 total_ns=70782 p50_ns=42211 p99_ns=42211 max_ns=42211 ring_total_ns=33532 ring_p50_ns=25301
    stat: K uvm 0x30000001 0x0 count=1 total_ns=58311 p50_ns=58311 p99_ns=58311 max_ns=58311 ring_total_ns=49011 ring_p50_ns=49011
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-20000 workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=3790 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=3790402
    stat: X copy count=126 total_ns=204327
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=378619
    stat: X broker_start count=1 total_ns=5243721
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1117978 p50_ns=372269 p99_ns=676667 max_ns=676667 ring_total_ns=1093737 ring_p50_ns=362269
    stat: K ctl 0x2b 0x80 count=1 total_ns=775379 p50_ns=775379 p99_ns=775379 max_ns=775379 ring_total_ns=764169 ring_p50_ns=764169
    stat: K ctl 0x2b 0x2080 count=1 total_ns=378309 p50_ns=378309 p99_ns=378309 max_ns=378309 ring_total_ns=365489 ring_p50_ns=365489
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=192964 p50_ns=99152 p99_ns=99152 max_ns=99152 ring_total_ns=170684 ring_p50_ns=86642
    stat: K ctl 0x2a 0x214 count=2 total_ns=187524 p50_ns=123513 p99_ns=123513 max_ns=123513 ring_total_ns=150483 ring_p50_ns=101832
    stat: K ctl 0x2a 0x202 count=4 total_ns=132034 p50_ns=28850 p99_ns=63782 max_ns=63782 ring_total_ns=101833 ring_p50_ns=21921
    stat: K gpu 0xc9 0x0 count=2 total_ns=117233 p50_ns=60052 p99_ns=60052 max_ns=60052 ring_total_ns=105982 ring_p50_ns=54851
    stat: K uvm 0x30000001 0x0 count=1 total_ns=88972 p50_ns=88972 p99_ns=88972 max_ns=88972 ring_total_ns=77402 ring_p50_ns=77402
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-50000 workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=41 ioctls=40 ioctl_us=3269 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=3269171
    stat: X copy count=126 total_ns=192231
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=348058
    stat: X broker_start count=1 total_ns=5393785
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1080537 p50_ns=377009 p99_ns=669427 max_ns=669427 ring_total_ns=1054006 ring_p50_ns=366959
    stat: K ctl 0x2b 0x80 count=1 total_ns=769699 p50_ns=769699 p99_ns=769699 max_ns=769699 ring_total_ns=757039 ring_p50_ns=757039
    stat: K ctl 0x2b 0x2080 count=1 total_ns=381689 p50_ns=381689 p99_ns=381689 max_ns=381689 ring_total_ns=370539 ring_p50_ns=370539
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=156265 p50_ns=99923 p99_ns=99923 max_ns=99923 ring_total_ns=136793 ring_p50_ns=89572
    stat: K gpu 0xc9 0x0 count=2 total_ns=125024 p50_ns=75172 p99_ns=75172 max_ns=75172 ring_total_ns=114343 ring_p50_ns=69802
    stat: K uvm 0x30000001 0x0 count=1 total_ns=83432 p50_ns=83432 p99_ns=83432 max_ns=83432 ring_total_ns=74212 ring_p50_ns=74212
    stat: K ctl 0x2a 0x214 count=2 total_ns=69602 p50_ns=36051 p99_ns=36051 max_ns=36051 ring_total_ns=39431 ring_p50_ns=20400
    stat: K ctl 0x2a 0x202 count=4 total_ns=65042 p50_ns=15711 p99_ns=22141 max_ns=22141 ring_total_ns=35961 ring_p50_ns=8351
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=3723 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=3723181
    stat: X copy count=126 total_ns=185351
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=346068
    stat: X broker_start count=1 total_ns=5852506
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1038766 p50_ns=343529 p99_ns=642646 max_ns=642646 ring_total_ns=1015905 ring_p50_ns=334628
    stat: K ctl 0x2b 0x80 count=1 total_ns=792180 p50_ns=792180 p99_ns=792180 max_ns=792180 ring_total_ns=781320 ring_p50_ns=781320
    stat: K ctl 0x2b 0x2080 count=1 total_ns=371209 p50_ns=371209 p99_ns=371209 max_ns=371209 ring_total_ns=358979 ring_p50_ns=358979
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=165744 p50_ns=87132 p99_ns=87132 max_ns=87132 ring_total_ns=145264 ring_p50_ns=76682
    stat: K ctl 0x2a 0x202 count=4 total_ns=163314 p50_ns=45661 p99_ns=49801 max_ns=49801 ring_total_ns=116183 ring_p50_ns=27380
    stat: K ctl 0x2a 0x214 count=2 total_ns=99302 p50_ns=55601 p99_ns=55601 max_ns=55601 ring_total_ns=64232 ring_p50_ns=36061
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=99082 p50_ns=51741 p99_ns=51741 max_ns=51741 ring_total_ns=77792 ring_p50_ns=40371
    stat: K gpu 0xc9 0x0 count=2 total_ns=94883 p50_ns=49921 p99_ns=49921 max_ns=49921 ring_total_ns=82681 ring_p50_ns=43191
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=28 ioctls=41 ioctl_us=2460 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=119 ioctls=39 ioctl_us=3560 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=45 ioctls=40 ioctl_us=4354 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=31 ioctls=41 ioctl_us=2491 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=3004 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=42 ioctls=40 ioctl_us=3739 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=3333 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=47 ioctls=40 ioctl_us=3757 gpu_holders_before=1
C column=native workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2643 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=120 ioctls=39 ioctl_us=3188 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=46 ioctls=40 ioctl_us=4192 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2528 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=41 ioctls=40 ioctl_us=2877 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=3618 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=3326 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=3705 gpu_holders_before=1
C column=native workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2386 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=118 ioctls=39 ioctl_us=3379 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=4179 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=28 ioctls=41 ioctl_us=2483 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=2932 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=46 ioctls=40 ioctl_us=4287 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=42 ioctls=40 ioctl_us=3212 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=46 ioctls=40 ioctl_us=3706 gpu_holders_before=1
C column=native workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2496 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=113 ioctls=39 ioctl_us=3203 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=4166 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2434 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=42 ioctls=40 ioctl_us=2946 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=41 ioctls=40 ioctl_us=3484 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=40 ioctls=40 ioctl_us=3276 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=3756 gpu_holders_before=1
C column=native workload=cuda_plain run=1 exit=0 correct=yes wall_ms=355 ioctls=419 ioctl_us=170672 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=419 ioctl_ns=170672747 samples=419 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=81164737 p50_ns=81164737 p99_ns=81164737 max_ns=81164737
    stat: K uvm 0x1b 0x0 count=16 total_ns=18047813 p50_ns=1398495 p99_ns=1840106 max_ns=1840106
    stat: K ctl 0x2b 0x3e count=22 total_ns=12979281 p50_ns=24801 p99_ns=10620155 max_ns=10620155
    stat: K ctl 0x2b 0xc56f count=16 total_ns=9873008 p50_ns=577215 p99_ns=834831 max_ns=834831
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=9473377 p50_ns=9473377 p99_ns=9473377 max_ns=9473377
    stat: K gpu 0x27 0x0 count=4 total_ns=5042207 p50_ns=1265792 p99_ns=1294003 max_ns=1294003
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4383329 p50_ns=273627 p99_ns=335859 max_ns=335859
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3489218 p50_ns=373169 p99_ns=901573 max_ns=901573
C column=runsc-systrap workload=cuda_plain run=1 exit=0 correct=yes wall_ms=549 ioctls=416 ioctl_us=163939 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=416 ioctl_ns=163939635 samples=416 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=58404959 p50_ns=58404959 p99_ns=58404959 max_ns=58404959
    stat: K uvm 0x1b 0x0 count=16 total_ns=20247616 p50_ns=1570359 p99_ns=2116163 max_ns=2116163
    stat: K ctl 0x2b 0x3e count=22 total_ns=18771595 p50_ns=113433 p99_ns=14924013 max_ns=14924013
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11445665 p50_ns=689897 p99_ns=943924 max_ns=943924
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8445980 p50_ns=8445980 p99_ns=8445980 max_ns=8445980
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5603090 p50_ns=356539 p99_ns=443172 max_ns=443172
    stat: K uvm 0x21 0x0 count=26 total_ns=5162559 p50_ns=129233 p99_ns=970434 max_ns=970434
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=4250557 p50_ns=474672 p99_ns=1016365 max_ns=1016365
C column=runsc-kvm workload=cuda_plain skipped="/dev/kvm absent"
C column=interposed workload=cuda_plain run=1 exit=0 correct=yes wall_ms=380 ioctls=418 ioctl_us=168737 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=168737704
    stat: X copy count=1449 total_ns=2187915
    stat: X mmap count=26 total_ns=5589253
    stat: X open count=40 total_ns=2582914
    stat: X broker_start count=1 total_ns=5136198
    stat: X standin count=4 total_ns=13872197
    stat: K uvm 0x25 0x0 count=1 total_ns=58269916 p50_ns=58269916 p99_ns=58269916 max_ns=58269916 ring_total_ns=58251265 ring_p50_ns=58251265
    stat: K uvm 0x1b 0x0 count=16 total_ns=18990937 p50_ns=1442166 p99_ns=1992540 max_ns=1992540 ring_total_ns=18889232 ring_p50_ns=1435376
    stat: K gpu 0x27 0x0 count=4 total_ns=18826362 p50_ns=4286768 p99_ns=6188485 max_ns=6188485 ring_total_ns=2650346 ring_p50_ns=664857
    stat: K ctl 0x2b 0x3e count=22 total_ns=13228228 p50_ns=73392 p99_ns=10289357 max_ns=10289357 ring_total_ns=12964260 ring_p50_ns=61802
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10731587 p50_ns=635867 p99_ns=881072 max_ns=881072 ring_total_ns=10520690 ring_p50_ns=624225
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5440934 p50_ns=323918 p99_ns=642146 max_ns=642146 ring_total_ns=5286353 ring_p50_ns=314288
    stat: K uvm 0x21 0x0 count=26 total_ns=4692227 p50_ns=129733 p99_ns=945524 max_ns=945524 ring_total_ns=4103332 ring_p50_ns=107803
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=4006961 p50_ns=423091 p99_ns=935874 max_ns=935874 ring_total_ns=3933089 ring_p50_ns=414460
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=cuda_plain run=1 exit=0 correct=yes wall_ms=389 ioctls=419 ioctl_us=143470 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=passthrough ioctls=419 ioctl_ns=143470545
    stat: X copy count=0 total_ns=0
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K uvm 0x25 0x0 count=1 total_ns=57416595 p50_ns=57416595 p99_ns=57416595 max_ns=57416595 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x1b 0x0 count=16 total_ns=18418769 p50_ns=1415275 p99_ns=1922838 max_ns=1922838 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x3e count=22 total_ns=12604654 p50_ns=28140 p99_ns=10222876 max_ns=10222876 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10058451 p50_ns=597565 p99_ns=868291 max_ns=868291 ring_total_ns=0 ring_p50_ns=0
    stat: K gpu 0x27 0x0 count=4 total_ns=7059786 p50_ns=1821976 p99_ns=1915048 max_ns=1915048 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=6484802 p50_ns=6484802 p99_ns=6484802 max_ns=6484802 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4438025 p50_ns=276937 p99_ns=345859 max_ns=345859 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3541547 p50_ns=368099 p99_ns=965844 max_ns=965844 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=cuda_plain run=1 exit=0 correct=yes wall_ms=374 ioctls=418 ioctl_us=162811 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=162811099
    stat: X copy count=1449 total_ns=1957200
    stat: X mmap count=26 total_ns=6366959
    stat: X open count=40 total_ns=2869416
    stat: X broker_start count=1 total_ns=5465517
    stat: X standin count=4 total_ns=14588373
    stat: K uvm 0x25 0x0 count=1 total_ns=59644420 p50_ns=59644420 p99_ns=59644420 max_ns=59644420 ring_total_ns=59627140 ring_p50_ns=59627140
    stat: K uvm 0x1b 0x0 count=16 total_ns=18709380 p50_ns=1429745 p99_ns=2011711 max_ns=2011711 ring_total_ns=18615825 ring_p50_ns=1422565
    stat: K gpu 0x27 0x0 count=4 total_ns=17466817 p50_ns=4437421 p99_ns=4606604 max_ns=4606604 ring_total_ns=2520273 ring_p50_ns=640556
    stat: K ctl 0x2b 0x3e count=22 total_ns=14170171 p50_ns=44701 p99_ns=11631350 max_ns=11631350 ring_total_ns=13939387 ring_p50_ns=35181
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10338739 p50_ns=615186 p99_ns=878362 max_ns=878362 ring_total_ns=10131574 ring_p50_ns=604515
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=6992604 p50_ns=6992604 p99_ns=6992604 max_ns=6992604 ring_total_ns=6982674 ring_p50_ns=6982674
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4631058 p50_ns=288687 p99_ns=352799 max_ns=352799 ring_total_ns=4499902 ring_p50_ns=281217
    stat: K uvm 0x21 0x0 count=26 total_ns=3998580 p50_ns=102603 p99_ns=1011455 max_ns=1011455 ring_total_ns=3393842 ring_p50_ns=73702
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-20000 workload=cuda_plain run=1 exit=0 correct=yes wall_ms=409 ioctls=418 ioctl_us=169528 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=169528390
    stat: X copy count=1449 total_ns=2250962
    stat: X mmap count=26 total_ns=5616259
    stat: X open count=40 total_ns=2655327
    stat: X broker_start count=1 total_ns=5175359
    stat: X standin count=4 total_ns=13956690
    stat: K uvm 0x25 0x0 count=1 total_ns=58089141 p50_ns=58089141 p99_ns=58089141 max_ns=58089141 ring_total_ns=58072481 ring_p50_ns=58072481
    stat: K uvm 0x1b 0x0 count=16 total_ns=19353243 p50_ns=1461026 p99_ns=1929328 max_ns=1929328 ring_total_ns=19237211 ring_p50_ns=1454217
    stat: K gpu 0x27 0x0 count=4 total_ns=17210531 p50_ns=4308698 p99_ns=4490752 max_ns=4490752 ring_total_ns=2903074 ring_p50_ns=736669
    stat: K ctl 0x2b 0x3e count=22 total_ns=12897810 p50_ns=79322 p99_ns=9930288 max_ns=9930288 ring_total_ns=12624965 ring_p50_ns=66402
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10746961 p50_ns=641526 p99_ns=872882 max_ns=872882 ring_total_ns=10533483 ring_p50_ns=628356
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8488352 p50_ns=8488352 p99_ns=8488352 max_ns=8488352 ring_total_ns=8478232 ring_p50_ns=8478232
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5049156 p50_ns=316708 p99_ns=359029 max_ns=359029 ring_total_ns=4879994 ring_p50_ns=307588
    stat: K uvm 0x21 0x0 count=26 total_ns=4933930 p50_ns=133624 p99_ns=979674 max_ns=979674 ring_total_ns=4302669 ring_p50_ns=111763
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-50000 workload=cuda_plain run=1 exit=0 correct=yes wall_ms=363 ioctls=418 ioctl_us=159079 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=159079481
    stat: X copy count=1449 total_ns=2284678
    stat: X mmap count=26 total_ns=6034000
    stat: X open count=40 total_ns=3378812
    stat: X broker_start count=1 total_ns=5999799
    stat: X standin count=4 total_ns=13912637
    stat: K uvm 0x25 0x0 count=1 total_ns=57598749 p50_ns=57598749 p99_ns=57598749 max_ns=57598749 ring_total_ns=57580379 ring_p50_ns=57580379
    stat: K uvm 0x1b 0x0 count=16 total_ns=18741999 p50_ns=1424276 p99_ns=2050321 max_ns=2050321 ring_total_ns=18629486 ring_p50_ns=1416556
    stat: K gpu 0x27 0x0 count=4 total_ns=17290002 p50_ns=4319488 p99_ns=4452231 max_ns=4452231 ring_total_ns=2946162 ring_p50_ns=814330
    stat: K ctl 0x2b 0x3e count=22 total_ns=12935214 p50_ns=62572 p99_ns=10228926 max_ns=10228926 ring_total_ns=12668713 ring_p50_ns=49161
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11023558 p50_ns=651486 p99_ns=933833 max_ns=933833 ring_total_ns=10766648 ring_p50_ns=638356
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4832180 p50_ns=296798 p99_ns=353519 max_ns=353519 ring_total_ns=4652205 ring_p50_ns=288418
    stat: K uvm 0x21 0x0 count=26 total_ns=4540012 p50_ns=120813 p99_ns=1006755 max_ns=1006755 ring_total_ns=3905559 ring_p50_ns=88372
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3722762 p50_ns=414811 p99_ns=886431 max_ns=886431 ring_total_ns=3648643 ring_p50_ns=406050
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=cuda_plain run=1 exit=0 correct=yes wall_ms=362 ioctls=418 ioctl_us=165195 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=165195445
    stat: X copy count=1449 total_ns=2155616
    stat: X mmap count=26 total_ns=5917328
    stat: X open count=40 total_ns=2558807
    stat: X broker_start count=1 total_ns=10726890
    stat: X standin count=4 total_ns=14124836
    stat: K uvm 0x25 0x0 count=1 total_ns=58060063 p50_ns=58060063 p99_ns=58060063 max_ns=58060063 ring_total_ns=58026362 ring_p50_ns=58026362
    stat: K uvm 0x1b 0x0 count=16 total_ns=18642997 p50_ns=1430246 p99_ns=1930018 max_ns=1930018 ring_total_ns=18535448 ring_p50_ns=1423306
    stat: K gpu 0x27 0x0 count=4 total_ns=17076259 p50_ns=4296018 p99_ns=4301288 max_ns=4301288 ring_total_ns=2585495 ring_p50_ns=674347
    stat: K ctl 0x2b 0x3e count=22 total_ns=13334567 p50_ns=63172 p99_ns=10582107 max_ns=10582107 ring_total_ns=13069116 ring_p50_ns=50641
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10394502 p50_ns=618795 p99_ns=833581 max_ns=833581 ring_total_ns=10188330 ring_p50_ns=607385
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4860824 p50_ns=303568 p99_ns=348309 max_ns=348309 ring_total_ns=4714599 ring_p50_ns=295277
    stat: K uvm 0x21 0x0 count=26 total_ns=4430874 p50_ns=116143 p99_ns=967525 max_ns=967525 ring_total_ns=3793148 ring_p50_ns=95232
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3737964 p50_ns=405260 p99_ns=919693 max_ns=919693 ring_total_ns=3667851 ring_p50_ns=397080
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_plain run=2 exit=0 correct=yes wall_ms=398 ioctls=419 ioctl_us=141395 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=2 exit=0 correct=yes wall_ms=471 ioctls=416 ioctl_us=141414 gpu_holders_before=1
C column=interposed workload=cuda_plain run=2 exit=0 correct=yes wall_ms=408 ioctls=418 ioctl_us=175256 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=2 exit=0 correct=yes wall_ms=361 ioctls=419 ioctl_us=138747 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=2 exit=0 correct=yes wall_ms=411 ioctls=418 ioctl_us=164390 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=2 exit=0 correct=yes wall_ms=453 ioctls=418 ioctl_us=187595 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=2 exit=0 correct=yes wall_ms=404 ioctls=418 ioctl_us=170282 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=2 exit=0 correct=yes wall_ms=407 ioctls=418 ioctl_us=176756 gpu_holders_before=1
C column=native workload=cuda_plain run=3 exit=0 correct=yes wall_ms=340 ioctls=419 ioctl_us=139665 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=3 exit=0 correct=yes wall_ms=533 ioctls=416 ioctl_us=154135 gpu_holders_before=1
C column=interposed workload=cuda_plain run=3 exit=0 correct=yes wall_ms=341 ioctls=418 ioctl_us=170045 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=3 exit=0 correct=yes wall_ms=357 ioctls=419 ioctl_us=136493 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=3 exit=0 correct=yes wall_ms=394 ioctls=418 ioctl_us=161851 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=3 exit=0 correct=yes wall_ms=370 ioctls=418 ioctl_us=167795 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=3 exit=0 correct=yes wall_ms=377 ioctls=418 ioctl_us=161638 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=3 exit=0 correct=yes wall_ms=397 ioctls=418 ioctl_us=174074 gpu_holders_before=1
C column=native workload=cuda_plain run=4 exit=0 correct=yes wall_ms=364 ioctls=419 ioctl_us=138033 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=4 exit=0 correct=yes wall_ms=559 ioctls=416 ioctl_us=164294 gpu_holders_before=1
C column=interposed workload=cuda_plain run=4 exit=0 correct=yes wall_ms=431 ioctls=418 ioctl_us=193144 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=4 exit=0 correct=yes wall_ms=384 ioctls=419 ioctl_us=149358 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=4 exit=0 correct=yes wall_ms=420 ioctls=418 ioctl_us=170800 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=4 exit=0 correct=yes wall_ms=433 ioctls=418 ioctl_us=185039 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=4 exit=0 correct=yes wall_ms=435 ioctls=418 ioctl_us=184113 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=4 exit=0 correct=yes wall_ms=449 ioctls=418 ioctl_us=176014 gpu_holders_before=1
C column=native workload=cuda_plain run=5 exit=0 correct=yes wall_ms=366 ioctls=419 ioctl_us=144070 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=5 exit=0 correct=yes wall_ms=558 ioctls=416 ioctl_us=159621 gpu_holders_before=1
C column=interposed workload=cuda_plain run=5 exit=0 correct=yes wall_ms=458 ioctls=418 ioctl_us=183846 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=5 exit=0 correct=yes wall_ms=384 ioctls=419 ioctl_us=140689 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=5 exit=0 correct=yes wall_ms=369 ioctls=418 ioctl_us=159495 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=5 exit=0 correct=yes wall_ms=404 ioctls=418 ioctl_us=170827 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=5 exit=0 correct=yes wall_ms=382 ioctls=418 ioctl_us=161305 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=5 exit=0 correct=yes wall_ms=391 ioctls=418 ioctl_us=169725 gpu_holders_before=1
C column=native workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=312 ioctls=418 ioctl_us=140940 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=native ioctls=418 ioctl_ns=140940683 samples=418 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=58375200 p50_ns=58375200 p99_ns=58375200 max_ns=58375200
    stat: K uvm 0x1b 0x0 count=16 total_ns=18091594 p50_ns=1398806 p99_ns=1883697 max_ns=1883697
    stat: K ctl 0x2b 0x3e count=22 total_ns=13033263 p50_ns=25540 p99_ns=11036337 max_ns=11036337
    stat: K ctl 0x2b 0xc56f count=16 total_ns=9915278 p50_ns=589485 p99_ns=833781 max_ns=833781
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=6605006 p50_ns=6605006 p99_ns=6605006 max_ns=6605006
    stat: K gpu 0x27 0x0 count=4 total_ns=5481307 p50_ns=1395415 p99_ns=1426065 max_ns=1426065
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4400840 p50_ns=276087 p99_ns=338218 max_ns=338218
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3505740 p50_ns=370430 p99_ns=929553 max_ns=929553
C column=runsc-systrap workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=512 ioctls=415 ioctl_us=155004 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=native ioctls=415 ioctl_ns=155004963 samples=415 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=58269499 p50_ns=58269499 p99_ns=58269499 max_ns=58269499
    stat: K uvm 0x1b 0x0 count=16 total_ns=19654853 p50_ns=1488217 p99_ns=1985069 max_ns=1985069
    stat: K ctl 0x2b 0x3e count=22 total_ns=19114016 p50_ns=89392 p99_ns=15570039 max_ns=15570039
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11320480 p50_ns=659797 p99_ns=935663 max_ns=935663
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5114484 p50_ns=324888 p99_ns=345908 max_ns=345908
    stat: K uvm 0x21 0x0 count=25 total_ns=4842558 p50_ns=129604 p99_ns=975584 max_ns=975584
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3991370 p50_ns=433501 p99_ns=973594 max_ns=973594
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=3056667 p50_ns=3056667 p99_ns=3056667 max_ns=3056667
C column=runsc-kvm workload=cuda_uvm skipped="/dev/kvm absent"
C column=interposed workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=388 ioctls=417 ioctl_us=179630 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=179630448
    stat: X copy count=1441 total_ns=2201437
    stat: X mmap count=27 total_ns=6260492
    stat: X open count=40 total_ns=3125447
    stat: X broker_start count=1 total_ns=4102953
    stat: X standin count=4 total_ns=13957599
    stat: K uvm 0x25 0x0 count=1 total_ns=59508078 p50_ns=59508078 p99_ns=59508078 max_ns=59508078 ring_total_ns=59486117 ring_p50_ns=59486117
    stat: K uvm 0x1b 0x0 count=16 total_ns=19351715 p50_ns=1458816 p99_ns=1987740 max_ns=1987740 ring_total_ns=19227881 ring_p50_ns=1451846
    stat: K gpu 0x27 0x0 count=4 total_ns=17435057 p50_ns=4413211 p99_ns=4457982 max_ns=4457982 ring_total_ns=3132498 ring_p50_ns=822121
    stat: K ctl 0x2b 0x3e count=22 total_ns=14095548 p50_ns=82912 p99_ns=10786979 max_ns=10786979 ring_total_ns=13816672 ring_p50_ns=72852
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11243614 p50_ns=674917 p99_ns=923134 max_ns=923134 ring_total_ns=11036869 ring_p50_ns=663547
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8304018 p50_ns=8304018 p99_ns=8304018 max_ns=8304018 ring_total_ns=8293388 ring_p50_ns=8293388
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5372032 p50_ns=339038 p99_ns=372839 max_ns=372839 ring_total_ns=5192690 ring_p50_ns=328588
    stat: K uvm 0x21 0x0 count=25 total_ns=5267653 p50_ns=156734 p99_ns=938694 max_ns=938694 ring_total_ns=4640326 ring_p50_ns=129013
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=337 ioctls=418 ioctl_us=142820 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=passthrough ioctls=418 ioctl_ns=142820475
    stat: X copy count=0 total_ns=0
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K uvm 0x25 0x0 count=1 total_ns=57948028 p50_ns=57948028 p99_ns=57948028 max_ns=57948028 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x1b 0x0 count=16 total_ns=18230094 p50_ns=1395225 p99_ns=1845016 max_ns=1845016 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x3e count=22 total_ns=12735260 p50_ns=26501 p99_ns=10863392 max_ns=10863392 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc56f count=16 total_ns=9900197 p50_ns=589455 p99_ns=857591 max_ns=857591 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8614556 p50_ns=8614556 p99_ns=8614556 max_ns=8614556 ring_total_ns=0 ring_p50_ns=0
    stat: K gpu 0x27 0x0 count=4 total_ns=5529198 p50_ns=1394505 p99_ns=1465316 max_ns=1465316 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4335608 p50_ns=275147 p99_ns=337858 max_ns=337858 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3515377 p50_ns=372210 p99_ns=929513 max_ns=929513 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=379 ioctls=417 ioctl_us=163396 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=163396815
    stat: X copy count=1441 total_ns=2191762
    stat: X mmap count=27 total_ns=5927494
    stat: X open count=40 total_ns=2778496
    stat: X broker_start count=1 total_ns=4139843
    stat: X standin count=4 total_ns=14005471
    stat: K uvm 0x25 0x0 count=1 total_ns=58062612 p50_ns=58062612 p99_ns=58062612 max_ns=58062612 ring_total_ns=58043941 ring_p50_ns=58043941
    stat: K uvm 0x1b 0x0 count=16 total_ns=18375600 p50_ns=1387895 p99_ns=1860736 max_ns=1860736 ring_total_ns=18281397 ring_p50_ns=1382195
    stat: K ctl 0x2b 0x3e count=22 total_ns=16946703 p50_ns=44111 p99_ns=14602975 max_ns=14602975 ring_total_ns=16694088 ring_p50_ns=34171
    stat: K gpu 0x27 0x0 count=4 total_ns=16816401 p50_ns=4136463 p99_ns=4552884 max_ns=4552884 ring_total_ns=2446390 ring_p50_ns=535103
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10324316 p50_ns=620055 p99_ns=867572 max_ns=867572 ring_total_ns=10091622 ring_p50_ns=603465
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=7432136 p50_ns=7432136 p99_ns=7432136 max_ns=7432136 ring_total_ns=7422215 ring_p50_ns=7422215
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4534067 p50_ns=281527 p99_ns=330279 max_ns=330279 ring_total_ns=4383874 ring_p50_ns=273067
    stat: K uvm 0x21 0x0 count=25 total_ns=4154236 p50_ns=104123 p99_ns=1010345 max_ns=1010345 ring_total_ns=3519338 ring_p50_ns=70142
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-20000 workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=385 ioctls=417 ioctl_us=167241 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=167241056
    stat: X copy count=1441 total_ns=2420279
    stat: X mmap count=27 total_ns=6323969
    stat: X open count=40 total_ns=2736681
    stat: X broker_start count=1 total_ns=3641830
    stat: X standin count=4 total_ns=14012032
    stat: K uvm 0x25 0x0 count=1 total_ns=59789174 p50_ns=59789174 p99_ns=59789174 max_ns=59789174 ring_total_ns=59767114 ring_p50_ns=59767114
    stat: K uvm 0x1b 0x0 count=16 total_ns=19035836 p50_ns=1439196 p99_ns=1904667 max_ns=1904667 ring_total_ns=18905814 ring_p50_ns=1433886
    stat: K gpu 0x27 0x0 count=4 total_ns=16985325 p50_ns=4316378 p99_ns=4420691 max_ns=4420691 ring_total_ns=2605045 ring_p50_ns=674007
    stat: K ctl 0x2b 0x3e count=22 total_ns=14050323 p50_ns=80462 p99_ns=10759499 max_ns=10759499 ring_total_ns=13738277 ring_p50_ns=67452
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10909991 p50_ns=647836 p99_ns=906382 max_ns=906382 ring_total_ns=10665777 ring_p50_ns=635936
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5083287 p50_ns=318468 p99_ns=360689 max_ns=360689 ring_total_ns=4874150 ring_p50_ns=304248
    stat: K uvm 0x21 0x0 count=25 total_ns=4912399 p50_ns=135043 p99_ns=940024 max_ns=940024 ring_total_ns=4216308 ring_p50_ns=109363
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3835715 p50_ns=422150 p99_ns=959444 max_ns=959444 ring_total_ns=3754503 ring_p50_ns=412340
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-50000 workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=404 ioctls=417 ioctl_us=165485 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=165485115
    stat: X copy count=1441 total_ns=2384162
    stat: X mmap count=27 total_ns=6192950
    stat: X open count=40 total_ns=2970777
    stat: X broker_start count=1 total_ns=10752829
    stat: X standin count=4 total_ns=14437081
    stat: K uvm 0x25 0x0 count=1 total_ns=57643331 p50_ns=57643331 p99_ns=57643331 max_ns=57643331 ring_total_ns=57628110 ring_p50_ns=57628110
    stat: K uvm 0x1b 0x0 count=16 total_ns=18392170 p50_ns=1417855 p99_ns=1909338 max_ns=1909338 ring_total_ns=18261119 ring_p50_ns=1406455
    stat: K gpu 0x27 0x0 count=4 total_ns=17457506 p50_ns=4397190 p99_ns=4473712 max_ns=4473712 ring_total_ns=2596635 ring_p50_ns=663437
    stat: K ctl 0x2b 0x3e count=22 total_ns=13431025 p50_ns=63491 p99_ns=10675547 max_ns=10675547 ring_total_ns=13136351 ring_p50_ns=47951
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11037247 p50_ns=659697 p99_ns=914073 max_ns=914073 ring_total_ns=10809980 ring_p50_ns=645446
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8449801 p50_ns=8449801 p99_ns=8449801 max_ns=8449801 ring_total_ns=8438701 ring_p50_ns=8438701
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4884702 p50_ns=303848 p99_ns=393109 max_ns=393109 ring_total_ns=4701688 ring_p50_ns=294117
    stat: K uvm 0x21 0x0 count=25 total_ns=4695167 p50_ns=128163 p99_ns=1015145 max_ns=1015145 ring_total_ns=4072709 ring_p50_ns=100273
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=447 ioctls=417 ioctl_us=183369 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=183369356
    stat: X copy count=1441 total_ns=2834409
    stat: X mmap count=27 total_ns=7909224
    stat: X open count=40 total_ns=4578851
    stat: X broker_start count=1 total_ns=3777705
    stat: X standin count=4 total_ns=22526223
    stat: K uvm 0x25 0x0 count=1 total_ns=58213965 p50_ns=58213965 p99_ns=58213965 max_ns=58213965 ring_total_ns=58194245 ring_p50_ns=58194245
    stat: K gpu 0x27 0x0 count=4 total_ns=26363019 p50_ns=5986009 p99_ns=8447651 max_ns=8447651 ring_total_ns=3154199 ring_p50_ns=828071
    stat: K uvm 0x1b 0x0 count=16 total_ns=19241580 p50_ns=1453827 p99_ns=1949778 max_ns=1949778 ring_total_ns=19083858 ring_p50_ns=1443485
    stat: K ctl 0x2b 0x3e count=22 total_ns=14939400 p50_ns=86352 p99_ns=11516878 max_ns=11516878 ring_total_ns=14538451 ring_p50_ns=66041
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11237989 p50_ns=667347 p99_ns=923043 max_ns=923043 ring_total_ns=10958362 ring_p50_ns=650457
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=7142849 p50_ns=7142849 p99_ns=7142849 max_ns=7142849 ring_total_ns=7127348 ring_p50_ns=7127348
    stat: K uvm 0x21 0x0 count=25 total_ns=5373246 p50_ns=168184 p99_ns=945893 max_ns=945893 ring_total_ns=4529600 ring_p50_ns=126812
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5236954 p50_ns=326718 p99_ns=404140 max_ns=404140 ring_total_ns=4993088 ring_p50_ns=311027
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=391 ioctls=418 ioctl_us=142057 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=502 ioctls=415 ioctl_us=148808 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=368 ioctls=417 ioctl_us=166864 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=343 ioctls=418 ioctl_us=135741 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=338 ioctls=417 ioctl_us=155045 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=325 ioctls=417 ioctl_us=170117 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=323 ioctls=417 ioctl_us=158199 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=393 ioctls=417 ioctl_us=161166 gpu_holders_before=1
C column=native workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=351 ioctls=418 ioctl_us=140835 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=488 ioctls=415 ioctl_us=144668 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=372 ioctls=417 ioctl_us=174490 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=350 ioctls=418 ioctl_us=135771 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=383 ioctls=417 ioctl_us=154837 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=403 ioctls=417 ioctl_us=165332 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=329 ioctls=417 ioctl_us=167191 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=390 ioctls=417 ioctl_us=162792 gpu_holders_before=1
C column=native workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=349 ioctls=418 ioctl_us=134771 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=454 ioctls=415 ioctl_us=149930 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=330 ioctls=417 ioctl_us=168045 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=302 ioctls=418 ioctl_us=134496 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=305 ioctls=417 ioctl_us=153393 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=418 ioctls=417 ioctl_us=165435 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=364 ioctls=417 ioctl_us=158694 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=391 ioctls=417 ioctl_us=166999 gpu_holders_before=1
C column=native workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=325 ioctls=418 ioctl_us=135501 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=513 ioctls=415 ioctl_us=143211 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=407 ioctls=417 ioctl_us=166898 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=303 ioctls=418 ioctl_us=136056 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=383 ioctls=417 ioctl_us=155047 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=390 ioctls=417 ioctl_us=167393 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=389 ioctls=417 ioctl_us=171433 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=386 ioctls=417 ioctl_us=166913 gpu_holders_before=1

######## scoreboard ########
wall_ms and ioctl_us: median [min-max] over the runs; ok: correct runs / runs
workload    column               ok     wall_ms                ioctls     ioctl_us
nvidia-smi  native               5/5    29 [28-29]             41         2489 [2386-2643]
nvidia-smi  runsc-systrap        5/5    118 [113-120]          39         3203 [3036-3560]
nvidia-smi  interposed           5/5    44 [43-46]             40         4192 [4166-4354]
nvidia-smi  passthrough          5/5    29 [28-31]             41         2483 [2434-2528]
nvidia-smi  interposed-spin      5/5    44 [41-44]             40         2946 [2877-3046]
nvidia-smi  interposed-ns-20000  5/5    43 [41-46]             40         3739 [3484-4287]
nvidia-smi  interposed-ns-50000  5/5    42 [40-43]             40         3276 [3212-3333]
nvidia-smi  interposed-pinned    5/5    44 [43-47]             40         3723 [3705-3757]
cuda_plain  native               5/5    364 [340-398]          419        141395 [138033-170672]
cuda_plain  runsc-systrap        5/5    549 [471-559]          416        159621 [141414-164294]
cuda_plain  interposed           5/5    408 [341-458]          418        175256 [168737-193144]
cuda_plain  passthrough          5/5    384 [357-389]          419        140689 [136493-149358]
cuda_plain  interposed-spin      5/5    394 [369-420]          418        162811 [159495-170800]
cuda_plain  interposed-ns-20000  5/5    409 [370-453]          418        170827 [167795-187595]
cuda_plain  interposed-ns-50000  5/5    382 [363-435]          418        161638 [159079-184113]
cuda_plain  interposed-pinned    5/5    397 [362-449]          418        174074 [165195-176756]
cuda_uvm    native               5/5    349 [312-391]          418        140835 [134771-142057]
cuda_uvm    runsc-systrap        5/5    502 [454-513]          415        148808 [143211-155004]
cuda_uvm    interposed           5/5    372 [330-407]          417        168045 [166864-179630]
cuda_uvm    passthrough          5/5    337 [302-350]          418        135771 [134496-142820]
cuda_uvm    interposed-spin      5/5    379 [305-383]          417        155045 [153393-163396]
cuda_uvm    interposed-ns-20000  5/5    390 [325-418]          417        167241 [165332-170117]
cuda_uvm    interposed-ns-50000  5/5    364 [323-404]          417        165485 [158199-171433]
cuda_uvm    interposed-pinned    5/5    391 [386-447]          417        166913 [161166-183369]

######## hot ioctl kinds ########
per workload the five kinds with the most native time; p50/p99 in us, median [min-max] over correct and failed runs alike
nvidia-smi:
  ctl 0x29 0x0               native               count=3 3 3 3 3 p50_us=317.1 [310.4-334.6] p99_us=644.9 [533.4-651.0]
  ctl 0x29 0x0               runsc-systrap        count=3 3 3 3 3 p50_us=350.7 [338.8-469.5] p99_us=658.0 [549.6-681.1]
  ctl 0x29 0x0               interposed           count=3 3 3 3 3 p50_us=367.9 [353.4-409.4] p99_us=671.3 [570.4-684.7]
  ctl 0x29 0x0               passthrough          count=3 3 3 3 3 p50_us=313.3 [311.2-320.7] p99_us=639.5 [633.7-646.1]
  ctl 0x29 0x0               interposed-spin      count=3 3 3 3 3 p50_us=329.6 [324.6-339.9] p99_us=633.2 [529.8-638.8]
  ctl 0x29 0x0               interposed-ns-20000  count=3 3 3 3 3 p50_us=362.2 [357.4-380.1] p99_us=676.7 [663.4-695.8]
  ctl 0x29 0x0               interposed-ns-50000  count=3 3 3 3 3 p50_us=360.2 [350.4-377.0] p99_us=673.5 [669.4-684.1]
  ctl 0x29 0x0               interposed-pinned    count=3 3 3 3 3 p50_us=351.4 [343.5-368.0] p99_us=669.2 [642.6-672.3]
  ctl 0x2b 0x80              native               count=1 1 1 1 1 p50_us=753.8 [700.8-899.3] p99_us=753.8 [700.8-899.3]
  ctl 0x2b 0x80              runsc-systrap        count=1 1 1 1 1 p50_us=808.1 [792.8-816.7] p99_us=808.1 [792.8-816.7]
  ctl 0x2b 0x80              interposed           count=1 1 1 1 1 p50_us=789.9 [783.7-826.0] p99_us=789.9 [783.7-826.0]
  ctl 0x2b 0x80              passthrough          count=1 1 1 1 1 p50_us=731.9 [703.7-775.4] p99_us=731.9 [703.7-775.4]
  ctl 0x2b 0x80              interposed-spin      count=1 1 1 1 1 p50_us=765.2 [747.7-777.0] p99_us=765.2 [747.7-777.0]
  ctl 0x2b 0x80              interposed-ns-20000  count=1 1 1 1 1 p50_us=775.4 [770.9-817.5] p99_us=775.4 [770.9-817.5]
  ctl 0x2b 0x80              interposed-ns-50000  count=1 1 1 1 1 p50_us=771.0 [757.3-788.0] p99_us=771.0 [757.3-788.0]
  ctl 0x2b 0x80              interposed-pinned    count=1 1 1 1 1 p50_us=785.8 [769.8-792.2] p99_us=785.8 [769.8-792.2]
  ctl 0x2b 0x2080            native               count=1 1 1 1 1 p50_us=332.8 [323.5-379.4] p99_us=332.8 [323.5-379.4]
  ctl 0x2b 0x2080            runsc-systrap        count=1 1 1 1 1 p50_us=378.1 [363.6-399.4] p99_us=378.1 [363.6-399.4]
  ctl 0x2b 0x2080            interposed           count=1 1 1 1 1 p50_us=387.2 [372.4-448.6] p99_us=387.2 [372.4-448.6]
  ctl 0x2b 0x2080            passthrough          count=1 1 1 1 1 p50_us=331.7 [322.5-342.5] p99_us=331.7 [322.5-342.5]
  ctl 0x2b 0x2080            interposed-spin      count=1 1 1 1 1 p50_us=359.8 [345.1-373.9] p99_us=359.8 [345.1-373.9]
  ctl 0x2b 0x2080            interposed-ns-20000  count=1 1 1 1 1 p50_us=375.1 [360.2-409.8] p99_us=375.1 [360.2-409.8]
  ctl 0x2b 0x2080            interposed-ns-50000  count=1 1 1 1 1 p50_us=378.7 [368.0-386.0] p99_us=378.7 [368.0-386.0]
  ctl 0x2b 0x2080            interposed-pinned    count=1 1 1 1 1 p50_us=368.2 [362.9-371.2] p99_us=368.2 [362.9-371.2]
  ctl 0x2a 0x20800406        native               count=2 2 2 2 2 p50_us=46.8 [45.6-51.1] p99_us=46.8 [45.6-51.1]
  ctl 0x2a 0x20800406        runsc-systrap        count=2 2 2 2 2 p50_us=131.9 [116.8-142.3] p99_us=131.9 [116.8-142.3]
  ctl 0x2a 0x20800406        interposed           count=2 2 2 2 2 p50_us=110.8 [93.1-128.1] p99_us=110.8 [93.1-128.1]
  ctl 0x2a 0x20800406        passthrough          count=2 2 2 2 2 p50_us=47.0 [46.0-58.1] p99_us=47.0 [46.0-58.1]
  ctl 0x2a 0x20800406        interposed-spin      count=2 2 2 2 2 p50_us=57.5 [55.5-60.8] p99_us=57.5 [55.5-60.8]
  ctl 0x2a 0x20800406        interposed-ns-20000  count=2 2 2 2 2 p50_us=93.6 [87.9-130.7] p99_us=93.6 [87.9-130.7]
  ctl 0x2a 0x20800406        interposed-ns-50000  count=2 2 2 2 2 p50_us=92.7 [87.3-99.9] p99_us=92.7 [87.3-99.9]
  ctl 0x2a 0x20800406        interposed-pinned    count=2 2 2 2 2 p50_us=85.5 [81.2-87.1] p99_us=85.5 [81.2-87.1]
  uvm 0x30000001 0x0         native               count=1 1 1 1 1 p50_us=63.7 [62.3-66.1] p99_us=63.7 [62.3-66.1]
  uvm 0x30000001 0x0         runsc-systrap        count=1 1 1 1 1 p50_us=86.8 [74.0-107.5] p99_us=86.8 [74.0-107.5]
  uvm 0x30000001 0x0         interposed           count=1 1 1 1 1 p50_us=88.6 [79.1-117.8] p99_us=88.6 [79.1-117.8]
  uvm 0x30000001 0x0         passthrough          count=1 1 1 1 1 p50_us=65.3 [62.1-71.8] p99_us=65.3 [62.1-71.8]
  uvm 0x30000001 0x0         interposed-spin      count=1 1 1 1 1 p50_us=53.7 [51.0-58.3] p99_us=53.7 [51.0-58.3]
  uvm 0x30000001 0x0         interposed-ns-20000  count=1 1 1 1 1 p50_us=87.9 [79.7-89.4] p99_us=87.9 [79.7-89.4]
  uvm 0x30000001 0x0         interposed-ns-50000  count=1 1 1 1 1 p50_us=84.4 [79.3-95.9] p99_us=84.4 [79.3-95.9]
  uvm 0x30000001 0x0         interposed-pinned    count=1 1 1 1 1 p50_us=71.3 [69.6-72.6] p99_us=71.3 [69.6-72.6]
cuda_plain:
  uvm 0x25 0x0               native               count=1 1 1 1 1 p50_us=58802.1 [58089.1-81164.7] p99_us=58802.1 [58089.1-81164.7]
  uvm 0x25 0x0               runsc-systrap        count=1 1 1 1 1 p50_us=58364.7 [57834.6-59230.8] p99_us=58364.7 [57834.6-59230.8]
  uvm 0x25 0x0               interposed           count=1 1 1 1 1 p50_us=58269.9 [57967.9-59412.7] p99_us=58269.9 [57967.9-59412.7]
  uvm 0x25 0x0               passthrough          count=1 1 1 1 1 p50_us=58007.6 [57416.6-59105.9] p99_us=58007.6 [57416.6-59105.9]
  uvm 0x25 0x0               interposed-spin      count=1 1 1 1 1 p50_us=59326.8 [58073.4-59938.5] p99_us=59326.8 [58073.4-59938.5]
  uvm 0x25 0x0               interposed-ns-20000  count=1 1 1 1 1 p50_us=58089.1 [57861.6-58825.7] p99_us=58089.1 [57861.6-58825.7]
  uvm 0x25 0x0               interposed-ns-50000  count=1 1 1 1 1 p50_us=57598.7 [57281.6-59067.4] p99_us=57598.7 [57281.6-59067.4]
  uvm 0x25 0x0               interposed-pinned    count=1 1 1 1 1 p50_us=58618.1 [57840.1-58955.8] p99_us=58618.1 [57840.1-58955.8]
  uvm 0x1b 0x0               native               count=16 16 16 16 16 p50_us=1396.3 [1390.0-1410.8] p99_us=1890.5 [1840.1-1909.6]
  uvm 0x1b 0x0               runsc-systrap        count=16 16 16 16 16 p50_us=1528.2 [1432.9-1570.4] p99_us=2066.7 [1898.7-2162.8]
  uvm 0x1b 0x0               interposed           count=16 16 16 16 16 p50_us=1446.8 [1435.1-1583.8] p99_us=1992.5 [1916.3-2083.4]
  uvm 0x1b 0x0               passthrough          count=16 16 16 16 16 p50_us=1415.3 [1391.6-1453.0] p99_us=1902.3 [1853.4-2021.7]
  uvm 0x1b 0x0               interposed-spin      count=16 16 16 16 16 p50_us=1409.4 [1395.8-1429.7] p99_us=1961.4 [1913.7-2149.8]
  uvm 0x1b 0x0               interposed-ns-20000  count=16 16 16 16 16 p50_us=1460.1 [1409.2-1517.7] p99_us=1935.2 [1929.3-2168.5]
  uvm 0x1b 0x0               interposed-ns-50000  count=16 16 16 16 16 p50_us=1424.3 [1405.1-1442.7] p99_us=1976.6 [1920.8-2050.3]
  uvm 0x1b 0x0               interposed-pinned    count=16 16 16 16 16 p50_us=1441.2 [1430.2-1444.8] p99_us=1951.2 [1921.7-1994.5]
  ctl 0x2b 0x3e              native               count=22 22 22 22 22 p50_us=27.2 [24.8-28.3] p99_us=11120.2 [10620.2-13071.4]
  ctl 0x2b 0x3e              runsc-systrap        count=22 22 22 22 22 p50_us=101.2 [58.8-116.5] p99_us=11544.5 [9843.6-14924.0]
  ctl 0x2b 0x3e              interposed           count=22 22 22 22 22 p50_us=80.6 [73.4-112.3] p99_us=10767.9 [10289.4-12368.2]
  ctl 0x2b 0x3e              passthrough          count=22 22 22 22 22 p50_us=28.1 [24.7-41.6] p99_us=10712.1 [9849.1-13734.1]
  ctl 0x2b 0x3e              interposed-spin      count=22 22 22 22 22 p50_us=44.7 [40.9-59.9] p99_us=11469.3 [11235.7-12202.7]
  ctl 0x2b 0x3e              interposed-ns-20000  count=22 22 22 22 22 p50_us=84.6 [79.3-111.9] p99_us=10780.4 [9930.3-12892.7]
  ctl 0x2b 0x3e              interposed-ns-50000  count=22 22 22 22 22 p50_us=84.4 [62.0-122.9] p99_us=10845.0 [10228.9-15314.9]
  ctl 0x2b 0x3e              interposed-pinned    count=22 22 22 22 22 p50_us=75.2 [62.2-82.7] p99_us=11029.3 [10552.1-11296.4]
  ctl 0x2b 0xc56f            native               count=16 16 16 16 16 p50_us=585.7 [577.2-607.4] p99_us=837.3 [828.1-854.3]
  ctl 0x2b 0xc56f            runsc-systrap        count=16 16 16 16 16 p50_us=687.5 [630.9-707.1] p99_us=949.5 [908.1-1017.2]
  ctl 0x2b 0xc56f            interposed           count=16 16 16 16 16 p50_us=649.1 [635.9-716.9] p99_us=898.0 [881.1-1127.7]
  ctl 0x2b 0xc56f            passthrough          count=16 16 16 16 16 p50_us=596.0 [581.9-613.7] p99_us=843.1 [825.3-884.6]
  ctl 0x2b 0xc56f            interposed-spin      count=16 16 16 16 16 p50_us=615.2 [614.3-628.0] p99_us=878.4 [862.6-1063.4]
  ctl 0x2b 0xc56f            interposed-ns-20000  count=16 16 16 16 16 p50_us=653.0 [641.5-702.1] p99_us=907.9 [872.9-1013.1]
  ctl 0x2b 0xc56f            interposed-ns-50000  count=16 16 16 16 16 p50_us=655.7 [651.5-710.2] p99_us=933.8 [897.3-988.4]
  ctl 0x2b 0xc56f            interposed-pinned    count=16 16 16 16 16 p50_us=642.0 [618.8-648.0] p99_us=882.1 [833.6-924.2]
  gpu 0x27 0x0               native               count=4 4 4 4 4 p50_us=1355.8 [1265.8-1426.6] p99_us=1415.1 [1294.0-1912.2]
  gpu 0x27 0x0               runsc-systrap        count=4 4 4 4 4 p50_us=360.5 [291.6-425.5] p99_us=401.6 [339.6-779.6]
  gpu 0x27 0x0               interposed           count=4 4 4 4 4 p50_us=4390.2 [4269.4-5960.4] p99_us=5607.8 [4505.1-6188.5]
  gpu 0x27 0x0               passthrough          count=4 4 4 4 4 p50_us=1403.3 [1344.2-2061.2] p99_us=1420.7 [1396.0-2064.7]
  gpu 0x27 0x0               interposed-spin      count=4 4 4 4 4 p50_us=5302.8 [4437.4-6047.7] p99_us=5850.6 [4606.6-6319.5]
  gpu 0x27 0x0               interposed-ns-20000  count=4 4 4 4 4 p50_us=4378.7 [4259.6-5999.0] p99_us=4490.8 [4313.7-6246.5]
  gpu 0x27 0x0               interposed-ns-50000  count=4 4 4 4 4 p50_us=4478.2 [4319.5-5997.3] p99_us=4588.3 [4401.8-6008.9]
  gpu 0x27 0x0               interposed-pinned    count=4 4 4 4 4 p50_us=4416.2 [4222.0-5788.1] p99_us=4499.2 [4285.8-5838.5]
cuda_uvm:
  uvm 0x25 0x0               native               count=1 1 1 1 1 p50_us=57600.4 [57260.7-58375.2] p99_us=57600.4 [57260.7-58375.2]
  uvm 0x25 0x0               runsc-systrap        count=1 1 1 1 1 p50_us=58269.5 [57361.0-59152.5] p99_us=58269.5 [57361.0-59152.5]
  uvm 0x25 0x0               interposed           count=1 1 1 1 1 p50_us=57622.4 [57510.7-59508.1] p99_us=57622.4 [57510.7-59508.1]
  uvm 0x25 0x0               passthrough          count=1 1 1 1 1 p50_us=57949.0 [57392.1-58109.9] p99_us=57949.0 [57392.1-58109.9]
  uvm 0x25 0x0               interposed-spin      count=1 1 1 1 1 p50_us=57840.0 [57701.6-58208.2] p99_us=57840.0 [57701.6-58208.2]
  uvm 0x25 0x0               interposed-ns-20000  count=1 1 1 1 1 p50_us=57788.1 [57290.0-59789.2] p99_us=57788.1 [57290.0-59789.2]
  uvm 0x25 0x0               interposed-ns-50000  count=1 1 1 1 1 p50_us=57697.8 [57610.1-57824.3] p99_us=57697.8 [57610.1-57824.3]
  uvm 0x25 0x0               interposed-pinned    count=1 1 1 1 1 p50_us=57630.1 [57403.9-58214.0] p99_us=57630.1 [57403.9-58214.0]
  uvm 0x1b 0x0               native               count=16 16 16 16 16 p50_us=1398.8 [1391.2-1404.9] p99_us=1866.3 [1840.9-1883.7]
  uvm 0x1b 0x0               runsc-systrap        count=16 16 16 16 16 p50_us=1462.3 [1444.6-1488.2] p99_us=1985.1 [1928.2-2058.4]
  uvm 0x1b 0x0               interposed           count=16 16 16 16 16 p50_us=1454.9 [1377.7-1469.7] p99_us=1944.2 [1920.3-1987.7]
  uvm 0x1b 0x0               passthrough          count=16 16 16 16 16 p50_us=1395.6 [1394.0-1405.1] p99_us=1863.8 [1845.0-1880.2]
  uvm 0x1b 0x0               interposed-spin      count=16 16 16 16 16 p50_us=1418.3 [1334.3-1422.6] p99_us=1905.4 [1860.7-1923.6]
  uvm 0x1b 0x0               interposed-ns-20000  count=16 16 16 16 16 p50_us=1427.7 [1410.8-1463.6] p99_us=1914.6 [1872.3-1969.9]
  uvm 0x1b 0x0               interposed-ns-50000  count=16 16 16 16 16 p50_us=1417.9 [1358.5-1430.1] p99_us=1909.3 [1884.2-1967.2]
  uvm 0x1b 0x0               interposed-pinned    count=16 16 16 16 16 p50_us=1436.5 [1418.4-1453.8] p99_us=1921.8 [1810.8-1949.8]
  ctl 0x2b 0x3e              native               count=22 22 22 22 22 p50_us=25.5 [23.3-27.5] p99_us=10625.4 [10340.3-11189.5]
  ctl 0x2b 0x3e              runsc-systrap        count=22 22 22 22 22 p50_us=83.1 [71.4-99.6] p99_us=10914.1 [9575.9-15570.0]
  ctl 0x2b 0x3e              interposed           count=22 22 22 22 22 p50_us=79.3 [76.1-82.9] p99_us=10696.5 [9959.0-10818.8]
  ctl 0x2b 0x3e              passthrough          count=22 22 22 22 22 p50_us=24.4 [24.0-26.5] p99_us=10635.0 [10134.0-10863.4]
  ctl 0x2b 0x3e              interposed-spin      count=22 22 22 22 22 p50_us=40.4 [38.1-44.8] p99_us=11283.2 [10339.8-14603.0]
  ctl 0x2b 0x3e              interposed-ns-20000  count=22 22 22 22 22 p50_us=83.2 [77.5-92.4] p99_us=10759.5 [9748.5-11516.7]
  ctl 0x2b 0x3e              interposed-ns-50000  count=22 22 22 22 22 p50_us=66.6 [60.9-87.1] p99_us=10604.5 [9762.1-10977.1]
  ctl 0x2b 0x3e              interposed-pinned    count=22 22 22 22 22 p50_us=66.6 [60.0-86.4] p99_us=10737.0 [10612.8-11516.9]
  ctl 0x2b 0xc56f            native               count=16 16 16 16 16 p50_us=587.9 [577.1-589.5] p99_us=833.8 [821.3-846.4]
  ctl 0x2b 0xc56f            runsc-systrap        count=16 16 16 16 16 p50_us=659.8 [629.9-666.6] p99_us=928.8 [913.6-953.4]
  ctl 0x2b 0xc56f            interposed           count=16 16 16 16 16 p50_us=644.7 [638.9-674.9] p99_us=899.5 [863.0-923.1]
  ctl 0x2b 0xc56f            passthrough          count=16 16 16 16 16 p50_us=586.8 [584.2-592.7] p99_us=831.6 [810.0-857.6]
  ctl 0x2b 0xc56f            interposed-spin      count=16 16 16 16 16 p50_us=605.4 [599.4-620.1] p99_us=842.8 [826.8-869.2]
  ctl 0x2b 0xc56f            interposed-ns-20000  count=16 16 16 16 16 p50_us=649.6 [630.5-667.5] p99_us=906.4 [862.5-927.7]
  ctl 0x2b 0xc56f            interposed-ns-50000  count=16 16 16 16 16 p50_us=659.7 [644.6-664.7] p99_us=901.6 [886.9-916.8]
  ctl 0x2b 0xc56f            interposed-pinned    count=16 16 16 16 16 p50_us=631.3 [627.9-667.3] p99_us=886.2 [858.3-923.0]
  ctl 0x2a 0x2080200a        native               count=1 1 1 1 1 p50_us=6605.0 [2695.1-9041.2] p99_us=6605.0 [2695.1-9041.2]
  ctl 0x2a 0x2080200a        runsc-systrap        count=1 1 1 1 1 p50_us=3100.9 [3044.0-8218.6] p99_us=3100.9 [3044.0-8218.6]
  ctl 0x2a 0x2080200a        interposed           count=1 1 1 1 1 p50_us=3017.0 [2865.3-8547.3] p99_us=3017.0 [2865.3-8547.3]
  ctl 0x2a 0x2080200a        passthrough          count=1 1 1 1 1 p50_us=2962.6 [2751.0-8614.6] p99_us=2962.6 [2751.0-8614.6]
  ctl 0x2a 0x2080200a        interposed-spin      count=1 1 1 1 1 p50_us=2843.2 [2749.3-7432.1] p99_us=2843.2 [2749.3-7432.1]
  ctl 0x2a 0x2080200a        interposed-ns-20000  count=1 1 1 1 1 p50_us=3103.9 [2889.6-8870.8] p99_us=3103.9 [2889.6-8870.8]
  ctl 0x2a 0x2080200a        interposed-ns-50000  count=1 1 1 1 1 p50_us=8449.8 [2743.9-13422.6] p99_us=8449.8 [2743.9-13422.6]
  ctl 0x2a 0x2080200a        interposed-pinned    count=1 1 1 1 1 p50_us=4423.3 [2989.6-8851.2] p99_us=4423.3 [2989.6-8851.2]

######## where the interposed column spends more ########
per workload: per ioctl kind, median over runs of its total time, interposed minus native;
the ten largest differences, then the sum over every kind both columns issued
nvidia-smi:        153.6 us  ctl 0x2a 0x202             count=4
nvidia-smi:        115.7 us  ctl 0x29 0x0               count=3
nvidia-smi:        109.9 us  gpu 0xc9 0x0               count=2
nvidia-smi:        106.3 us  ctl 0x2a 0x20800406        count=2
nvidia-smi:        104.8 us  ctl 0x2a 0x214             count=2
nvidia-smi:         99.9 us  ctl 0x2a 0x2080014a        count=2
nvidia-smi:         80.9 us  ctl 0x2a 0x201             count=2
nvidia-smi:         70.5 us  uvm 0x4b 0x0               count=1
nvidia-smi:         54.4 us  ctl 0x2b 0x2080            count=1
nvidia-smi:         53.1 us  ctl 0x2a 0x20801802        count=1
nvidia-smi:       1693.3 us  over 40 calls of the kinds both columns issued
cuda_plain:      13456.5 us  gpu 0x27 0x0               count=4
cuda_plain:       2389.2 us  ctl 0x2a 0x2080200a        count=1
cuda_plain:       1847.1 us  uvm 0x21 0x0               count=26
cuda_plain:       1078.1 us  ctl 0x4e 0x0               count=25
cuda_plain:       1018.4 us  ctl 0x2b 0xc56f            count=16
cuda_plain:       1017.4 us  ctl 0x2a 0x906f0101        count=24
cuda_plain:       1003.4 us  uvm 0x49 0x0               count=26
cuda_plain:        991.3 us  ctl 0x2b 0xc7b5            count=16
cuda_plain:        966.5 us  ctl 0x2a 0xd01             count=25
cuda_plain:        767.8 us  ctl 0x2b 0x40              count=16
cuda_plain:      35068.2 us  over 418 calls of the kinds both columns issued
cuda_uvm:      11960.4 us  gpu 0x27 0x0               count=4
cuda_uvm:       2023.1 us  uvm 0x21 0x0               count=25
cuda_uvm:       1332.9 us  ctl 0x2b 0x3e              count=22
cuda_uvm:       1146.1 us  ctl 0x4e 0x0               count=25
cuda_uvm:       1083.6 us  uvm 0x1b 0x0               count=16
cuda_uvm:       1049.3 us  ctl 0x2a 0x906f0101        count=24
cuda_uvm:       1032.1 us  ctl 0x2a 0xd01             count=25
cuda_uvm:        998.1 us  uvm 0x49 0x0               count=25
cuda_uvm:        878.1 us  ctl 0x2a 0x80170d          count=16
cuda_uvm:        869.2 us  ctl 0x2b 0xc56f            count=16
cuda_uvm:      29118.4 us  over 417 calls of the kinds both columns issued

######## split of the interposed time ########
SPLIT_SPIN=262144 (interposed-spin) SPLIT_SPIN_NS=20000,50000 (interposed-ns-*)
per workload and interposed column, summed over the kinds it shares with native (median
over runs per kind), ms: call = in the interposer's hook; ring = of it, ring submission
to completion; driver = the native column's time for the same kinds; proxy = call - ring;
hop = ring - driver (the broker's hop, its staging and the driver call there)
nvidia-smi  interposed           calls=40 call=4.2 ring=3.8 driver=2.5 proxy=0.4 hop=1.3
nvidia-smi  passthrough          calls=40 call=2.4 ring=0.0 driver=2.4 proxy=2.4 hop=-2.4
nvidia-smi  interposed-spin      calls=40 call=3.0 ring=2.6 driver=2.5 proxy=0.4 hop=0.1
nvidia-smi  interposed-ns-20000  calls=40 call=3.7 ring=3.3 driver=2.5 proxy=0.4 hop=0.8
nvidia-smi  interposed-ns-50000  calls=40 call=3.3 ring=2.9 driver=2.5 proxy=0.4 hop=0.4
nvidia-smi  interposed-pinned    calls=40 call=3.7 ring=3.3 driver=2.5 proxy=0.4 hop=0.9
cuda_plain  interposed           calls=418 call=174.1 ring=153.1 driver=139.0 proxy=20.9 hop=14.1
cuda_plain  passthrough          calls=417 call=137.9 ring=0.0 driver=138.9 proxy=137.9 hop=-138.9
cuda_plain  interposed-spin      calls=418 call=163.8 ring=141.6 driver=139.0 proxy=22.2 hop=2.7
cuda_plain  interposed-ns-20000  calls=418 call=170.2 ring=151.0 driver=139.0 proxy=19.2 hop=12.0
cuda_plain  interposed-ns-50000  calls=418 call=163.1 ring=143.3 driver=139.0 proxy=19.7 hop=4.4
cuda_plain  interposed-pinned    calls=418 call=168.1 ring=148.7 driver=139.0 proxy=19.4 hop=9.7
cuda_uvm    interposed           calls=417 call=168.2 ring=149.3 driver=139.1 proxy=18.9 hop=10.2
cuda_uvm    passthrough          calls=416 call=135.9 ring=0.0 driver=139.0 proxy=135.9 hop=-139.0
cuda_uvm    interposed-spin      calls=417 call=154.3 ring=135.5 driver=139.1 proxy=18.8 hop=-3.6
cuda_uvm    interposed-ns-20000  calls=417 call=165.2 ring=146.0 driver=139.1 proxy=19.2 hop=6.9
cuda_uvm    interposed-ns-50000  calls=417 call=165.2 ring=146.0 driver=139.1 proxy=19.1 hop=6.9
cuda_uvm    interposed-pinned    calls=417 call=163.5 ring=144.7 driver=139.1 proxy=18.8 hop=5.6

######## summary ########
cargo build nv_interpose + broker + nv_trace_audit: exit=0
layout tables: exit=0
cc nvtrace.c: exit=0
nvcc cuda_plain.cu: exit=0
nvcc cuda_uvm.cu: exit=0
native_gpu_scoreboard.sh: every cell correct
script_exit: 0
load_after: 16.04
```

</details>

<details>
<summary>split scoreboard, invocation 3 (click to expand)</summary>

```text
load_before: 16.04

######## native_gpu_scoreboard.sh ########
date_utc: 2026-12-01T13:42:42Z
commit: unknown
kernel: Linux 7.0.0-1017-aws x86_64
PRETTY_NAME="Ubuntu 24.04.5 LTS"
CPU(s):                                  32
Model name:                              AMD EPYC 7R13 Processor
MemTotal:       260437784 kB
rustc 1.100.0 (0ef1bc386 2026-11-09)
runs per cell: 5

######## driver and userspace ########
loaded module: 615.71.09
installed userspace: 615.71.09
userspace used: 615.71.09 (installed)
Cuda compilation tools, release 13.4, V13.4.92
Build cuda_13.4.r13.4/compiler.38855100_0
runsc version release-20261123.2
spec: 1.2.1
/dev/kvm: absent

######## build ########
--- cargo build nv_interpose + broker + nv_trace_audit
$ cargo build --quiet --release --manifest-path ./Cargo.toml -p rvisor-warden-gpuio --example nv_interpose --bin rvisor-warden-gpuio -p rvisor-warden-gpu --example nv_trace_audit
--- cargo build nv_interpose + broker + nv_trace_audit: exit=0 wall_ms=107
--- layout tables
$ sh -c "$0" --driver "$1" --shim-tables > "$2" $TARGET/release/examples/nv_trace_audit 615.71.09 $WORK/nvtrace_tables.h
--- layout tables: exit=0 wall_ms=5
--- cc nvtrace.c
$ cc -O2 -fPIC -shared -pthread -DNVT_TABLES="nvtrace_tables.h" -I$WORK -o $WORK/libnvtrace.so ./crates/rvisor-warden-gpu/tools/native_gpu_trace/nvtrace.c -ldl
--- cc nvtrace.c: exit=0 wall_ms=430
--- nvcc cuda_plain.cu
$ $CUDA_HOME/bin/nvcc -O2 -o $WORK/cuda_plain ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_plain.cu
--- nvcc cuda_plain.cu: exit=0 wall_ms=1213
--- nvcc cuda_uvm.cu
$ $CUDA_HOME/bin/nvcc -O2 -o $WORK/cuda_uvm ./crates/rvisor-warden-gpu/tools/native_gpu_probe/cuda_uvm.cu
--- nvcc cuda_uvm.cu: exit=0 wall_ms=950
TORCH_PYTHON not set: no torch_work row

######## cells ########
columns: native = the program on the host kernel (with the statistics shim preloaded);
  runsc-<platform> = runsc --nvproxy on that platform (shim preloaded inside the sandbox);
  interposed = the program on the host kernel with nv_interpose preloaded: every /dev/nvidia*
  call through NvidiaProxy and a broker child. Not a sandbox; no rvisor kernel, no trap cost.
adapter: held open by the script for the whole run (gpu_holders_before counts that descriptor)
C column=native workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2506 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=native ioctls=41 ioctl_ns=2506500 samples=41 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1012265 p50_ns=347659 p99_ns=639866 max_ns=639866
    stat: K ctl 0x2b 0x80 count=1 total_ns=731978 p50_ns=731978 p99_ns=731978 max_ns=731978
    stat: K ctl 0x2b 0x2080 count=1 total_ns=329819 p50_ns=329819 p99_ns=329819 max_ns=329819
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=103282 p50_ns=61611 p99_ns=61611 max_ns=61611
    stat: K uvm 0x30000001 0x0 count=1 total_ns=58591 p50_ns=58591 p99_ns=58591 max_ns=58591
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=43120 p50_ns=21570 p99_ns=21570 max_ns=21570
    stat: K ctl 0x2a 0x202 count=4 total_ns=28720 p50_ns=7440 p99_ns=9190 max_ns=9190
    stat: K ctl 0x2b 0x0 count=1 total_ns=26961 p50_ns=26961 p99_ns=26961 max_ns=26961
C column=runsc-systrap workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=111 ioctls=39 ioctl_us=3352 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=native ioctls=39 ioctl_ns=3352685 samples=39 dropped=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1065937 p50_ns=373169 p99_ns=662667 max_ns=662667
    stat: K ctl 0x2b 0x80 count=1 total_ns=803970 p50_ns=803970 p99_ns=803970 max_ns=803970
    stat: K ctl 0x2b 0x2080 count=1 total_ns=361329 p50_ns=361329 p99_ns=361329 max_ns=361329
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=278297 p50_ns=192665 p99_ns=192665 max_ns=192665
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=104532 p50_ns=62841 p99_ns=62841 max_ns=62841
    stat: K ctl 0x2b 0x0 count=1 total_ns=78302 p50_ns=78302 p99_ns=78302 max_ns=78302
    stat: K uvm 0x30000001 0x0 count=1 total_ns=73011 p50_ns=73011 p99_ns=73011 max_ns=73011
    stat: K ctl 0x2a 0x202 count=4 total_ns=66842 p50_ns=13611 p99_ns=28660 max_ns=28660
C column=runsc-kvm workload=nvidia-smi skipped="/dev/kvm absent"
C column=interposed workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=41 ioctls=40 ioctl_us=4375 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=4375608
    stat: X copy count=126 total_ns=225472
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=412952
    stat: X broker_start count=1 total_ns=4920863
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1114318 p50_ns=363489 p99_ns=682448 max_ns=682448 ring_total_ns=1088717 ring_p50_ns=355369
    stat: K ctl 0x2b 0x80 count=1 total_ns=753119 p50_ns=753119 p99_ns=753119 max_ns=753119 ring_total_ns=739708 ring_p50_ns=739708
    stat: K ctl 0x2b 0x2080 count=1 total_ns=329399 p50_ns=329399 p99_ns=329399 max_ns=329399 ring_total_ns=319038 ring_p50_ns=319038
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=262535 p50_ns=182664 p99_ns=182664 max_ns=182664 ring_total_ns=225456 ring_p50_ns=153764
    stat: K ctl 0x2a 0x202 count=4 total_ns=186196 p50_ns=47771 p99_ns=52882 max_ns=52882 ring_total_ns=153994 ring_p50_ns=39261
    stat: K gpu 0xc9 0x0 count=2 total_ns=138893 p50_ns=79922 p99_ns=79922 max_ns=79922 ring_total_ns=127843 ring_p50_ns=74072
    stat: K ctl 0x2a 0x214 count=2 total_ns=127933 p50_ns=73182 p99_ns=73182 max_ns=73182 ring_total_ns=93662 ring_p50_ns=54421
    stat: K ctl 0xd2 0x0 count=1 total_ns=107133 p50_ns=107133 p99_ns=107133 max_ns=107133 ring_total_ns=64662 ring_p50_ns=64662
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=27 ioctls=41 ioctl_us=2562 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=passthrough ioctls=41 ioctl_ns=2562445
    stat: X copy count=0 total_ns=0
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1100698 p50_ns=432891 p99_ns=640316 max_ns=640316 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x80 count=1 total_ns=689007 p50_ns=689007 p99_ns=689007 max_ns=689007 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x2080 count=1 total_ns=326908 p50_ns=326908 p99_ns=326908 max_ns=326908 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=103572 p50_ns=61451 p99_ns=61451 max_ns=61451 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x30000001 0x0 count=1 total_ns=58981 p50_ns=58981 p99_ns=58981 max_ns=58981 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=43761 p50_ns=21980 p99_ns=21980 max_ns=21980 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x41 count=1 total_ns=30800 p50_ns=30800 p99_ns=30800 max_ns=30800 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x202 count=4 total_ns=27832 p50_ns=6561 p99_ns=9210 max_ns=9210 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=45 ioctls=40 ioctl_us=2883 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=2883914
    stat: X copy count=126 total_ns=208086
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=364359
    stat: X broker_start count=1 total_ns=7636000
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=993295 p50_ns=307048 p99_ns=645026 max_ns=645026 ring_total_ns=969514 ring_p50_ns=298348
    stat: K ctl 0x2b 0x80 count=1 total_ns=744949 p50_ns=744949 p99_ns=744949 max_ns=744949 ring_total_ns=733458 ring_p50_ns=733458
    stat: K ctl 0x2b 0x2080 count=1 total_ns=357369 p50_ns=357369 p99_ns=357369 max_ns=357369 ring_total_ns=346409 ring_p50_ns=346409
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=105634 p50_ns=52892 p99_ns=52892 max_ns=52892 ring_total_ns=88483 ring_p50_ns=44531
    stat: K ctl 0x2a 0x202 count=4 total_ns=90362 p50_ns=20921 p99_ns=32551 max_ns=32551 ring_total_ns=39141 ring_p50_ns=11150
    stat: K ctl 0x2a 0x214 count=2 total_ns=58641 p50_ns=36020 p99_ns=36020 max_ns=36020 ring_total_ns=24060 ring_p50_ns=17880
    stat: K uvm 0x30000001 0x0 count=1 total_ns=50911 p50_ns=50911 p99_ns=50911 max_ns=50911 ring_total_ns=42141 ring_p50_ns=42141
    stat: K gpu 0xc9 0x0 count=2 total_ns=49242 p50_ns=24831 p99_ns=24831 max_ns=24831 ring_total_ns=37511 ring_p50_ns=19230
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-20000 workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=39 ioctls=40 ioctl_us=3721 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=3721102
    stat: X copy count=126 total_ns=223601
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=342690
    stat: X broker_start count=1 total_ns=4561264
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=994726 p50_ns=358459 p99_ns=572985 max_ns=572985 ring_total_ns=965475 ring_p50_ns=347159
    stat: K ctl 0x2b 0x80 count=1 total_ns=777950 p50_ns=777950 p99_ns=777950 max_ns=777950 ring_total_ns=765099 ring_p50_ns=765099
    stat: K ctl 0x2b 0x2080 count=1 total_ns=372549 p50_ns=372549 p99_ns=372549 max_ns=372549 ring_total_ns=361380 ring_p50_ns=361380
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=261067 p50_ns=179975 p99_ns=179975 max_ns=179975 ring_total_ns=226396 ring_p50_ns=154064
    stat: K ctl 0x2a 0x214 count=2 total_ns=138104 p50_ns=79532 p99_ns=79532 max_ns=79532 ring_total_ns=96432 ring_p50_ns=57471
    stat: K gpu 0xc9 0x0 count=2 total_ns=111462 p50_ns=60551 p99_ns=60551 max_ns=60551 ring_total_ns=100072 ring_p50_ns=55061
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=101802 p50_ns=70182 p99_ns=70182 max_ns=70182 ring_total_ns=78091 ring_p50_ns=58561
    stat: K uvm 0x30000001 0x0 count=1 total_ns=76602 p50_ns=76602 p99_ns=76602 max_ns=76602 ring_total_ns=68552 ring_p50_ns=68552
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-50000 workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=3794 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=3794137
    stat: X copy count=126 total_ns=264262
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=399891
    stat: X broker_start count=1 total_ns=6838201
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1112467 p50_ns=396489 p99_ns=679127 max_ns=679127 ring_total_ns=1084426 ring_p50_ns=384629
    stat: K ctl 0x2b 0x80 count=1 total_ns=764020 p50_ns=764020 p99_ns=764020 max_ns=764020 ring_total_ns=749259 ring_p50_ns=749259
    stat: K ctl 0x2b 0x2080 count=1 total_ns=372259 p50_ns=372259 p99_ns=372259 max_ns=372259 ring_total_ns=362249 ring_p50_ns=362249
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=267476 p50_ns=212885 p99_ns=212885 max_ns=212885 ring_total_ns=235407 ring_p50_ns=188505
    stat: K ctl 0x2b 0x0 count=1 total_ns=119213 p50_ns=119213 p99_ns=119213 max_ns=119213 ring_total_ns=96882 ring_p50_ns=96882
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=107953 p50_ns=55062 p99_ns=55062 max_ns=55062 ring_total_ns=70280 ring_p50_ns=35460
    stat: K gpu 0xc9 0x0 count=2 total_ns=95143 p50_ns=52172 p99_ns=52172 max_ns=52172 ring_total_ns=85003 ring_p50_ns=46962
    stat: K ctl 0x2a 0x214 count=2 total_ns=92653 p50_ns=62692 p99_ns=62692 max_ns=62692 ring_total_ns=56782 ring_p50_ns=41601
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=nvidia-smi run=1 exit=0 correct=yes wall_ms=47 ioctls=40 ioctl_us=3881 gpu_holders_before=1
    out: 0, NVIDIA L40S, uuid=as-native, bus=as-native
    stat: nvstat 1 pid=N mode=interposed ioctls=40 ioctl_ns=3881548
    stat: X copy count=126 total_ns=230738
    stat: X mmap count=0 total_ns=0
    stat: X open count=6 total_ns=314776
    stat: X broker_start count=1 total_ns=5463216
    stat: X standin count=0 total_ns=0
    stat: K ctl 0x29 0x0 count=3 total_ns=1055837 p50_ns=342429 p99_ns=657197 max_ns=657197 ring_total_ns=1027756 ring_p50_ns=332489
    stat: K ctl 0x2b 0x80 count=1 total_ns=770379 p50_ns=770379 p99_ns=770379 max_ns=770379 ring_total_ns=759399 ring_p50_ns=759399
    stat: K ctl 0x2b 0x2080 count=1 total_ns=366329 p50_ns=366329 p99_ns=366329 max_ns=366329 ring_total_ns=355718 ring_p50_ns=355718
    stat: K ctl 0x2a 0x20800406 count=2 total_ns=208465 p50_ns=133683 p99_ns=133683 max_ns=133683 ring_total_ns=180304 ring_p50_ns=114493
    stat: K ctl 0x2a 0x2080014a count=2 total_ns=180805 p50_ns=90873 p99_ns=90873 max_ns=90873 ring_total_ns=140243 ring_p50_ns=71121
    stat: K ctl 0x2a 0x202 count=4 total_ns=140374 p50_ns=35061 p99_ns=38631 max_ns=38631 ring_total_ns=108514 ring_p50_ns=26951
    stat: K ctl 0x2a 0x214 count=2 total_ns=90932 p50_ns=48081 p99_ns=48081 max_ns=48081 ring_total_ns=60711 ring_p50_ns=32880
    stat: K gpu 0xc9 0x0 count=2 total_ns=88212 p50_ns=44391 p99_ns=44391 max_ns=44391 ring_total_ns=77351 ring_p50_ns=39330
    log: refused open /dev/nvidia-caps/nvidia-cap2: errno 2
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2551 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=116 ioctls=39 ioctl_us=3273 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=41 ioctls=40 ioctl_us=4697 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=30 ioctls=41 ioctl_us=2486 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=39 ioctls=40 ioctl_us=2865 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=39 ioctls=40 ioctl_us=3426 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=39 ioctls=40 ioctl_us=3536 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=2 exit=0 correct=yes wall_ms=42 ioctls=40 ioctl_us=4093 gpu_holders_before=1
C column=native workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=27 ioctls=41 ioctl_us=2414 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=110 ioctls=39 ioctl_us=3431 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=4416 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2424 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=45 ioctls=40 ioctl_us=2918 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=41 ioctls=40 ioctl_us=3736 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=41 ioctls=40 ioctl_us=3307 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=3 exit=0 correct=yes wall_ms=42 ioctls=40 ioctl_us=3922 gpu_holders_before=1
C column=native workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=27 ioctls=41 ioctl_us=2388 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=115 ioctls=39 ioctl_us=3363 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=45 ioctls=40 ioctl_us=4410 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=28 ioctls=41 ioctl_us=2423 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=2991 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=42 ioctls=40 ioctl_us=3565 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=42 ioctls=40 ioctl_us=3464 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=4 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=3882 gpu_holders_before=1
C column=native workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=28 ioctls=41 ioctl_us=2448 gpu_holders_before=1
C column=runsc-systrap workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=115 ioctls=39 ioctl_us=3512 gpu_holders_before=1
C column=interposed workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=42 ioctls=40 ioctl_us=4351 gpu_holders_before=1
C column=passthrough workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=29 ioctls=41 ioctl_us=2522 gpu_holders_before=1
C column=interposed-spin workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=44 ioctls=40 ioctl_us=2941 gpu_holders_before=1
C column=interposed-ns-20000 workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=41 ioctls=40 ioctl_us=4406 gpu_holders_before=1
C column=interposed-ns-50000 workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=42 ioctls=40 ioctl_us=3377 gpu_holders_before=1
C column=interposed-pinned workload=nvidia-smi run=5 exit=0 correct=yes wall_ms=43 ioctls=40 ioctl_us=3881 gpu_holders_before=1
C column=native workload=cuda_plain run=1 exit=0 correct=yes wall_ms=398 ioctls=419 ioctl_us=182643 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=419 ioctl_ns=182643582 samples=419 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=83749004 p50_ns=83749004 p99_ns=83749004 max_ns=83749004
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=20162784 p50_ns=20162784 p99_ns=20162784 max_ns=20162784
    stat: K uvm 0x1b 0x0 count=16 total_ns=18152752 p50_ns=1405655 p99_ns=1837166 max_ns=1837166
    stat: K ctl 0x2b 0x3e count=22 total_ns=11760476 p50_ns=25160 p99_ns=9886297 max_ns=9886297
    stat: K ctl 0x2b 0xc56f count=16 total_ns=9682491 p50_ns=575924 p99_ns=778140 max_ns=778140
    stat: K gpu 0x27 0x0 count=4 total_ns=5288582 p50_ns=1358584 p99_ns=1364414 max_ns=1364414
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4363168 p50_ns=272647 p99_ns=320308 max_ns=320308
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3466534 p50_ns=368309 p99_ns=923713 max_ns=923713
C column=runsc-systrap workload=cuda_plain run=1 exit=0 correct=yes wall_ms=434 ioctls=416 ioctl_us=150071 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=native ioctls=416 ioctl_ns=150071696 samples=416 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=58125833 p50_ns=58125833 p99_ns=58125833 max_ns=58125833
    stat: K uvm 0x1b 0x0 count=16 total_ns=18821759 p50_ns=1447796 p99_ns=1968969 max_ns=1968969
    stat: K ctl 0x2b 0x3e count=22 total_ns=12500290 p50_ns=60931 p99_ns=9876367 max_ns=9876367
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=12478282 p50_ns=12478282 p99_ns=12478282 max_ns=12478282
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10315396 p50_ns=612145 p99_ns=851811 max_ns=851811
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4949234 p50_ns=302238 p99_ns=370639 max_ns=370639
    stat: K uvm 0x21 0x0 count=26 total_ns=3758183 p50_ns=93562 p99_ns=992885 max_ns=992885
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3748183 p50_ns=407070 p99_ns=928913 max_ns=928913
C column=runsc-kvm workload=cuda_plain skipped="/dev/kvm absent"
C column=interposed workload=cuda_plain run=1 exit=0 correct=yes wall_ms=341 ioctls=418 ioctl_us=171117 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=171117029
    stat: X copy count=1449 total_ns=2283936
    stat: X mmap count=26 total_ns=5973728
    stat: X open count=40 total_ns=2390353
    stat: X broker_start count=1 total_ns=4675627
    stat: X standin count=4 total_ns=14142294
    stat: K uvm 0x25 0x0 count=1 total_ns=57294632 p50_ns=57294632 p99_ns=57294632 max_ns=57294632 ring_total_ns=57284031 ring_p50_ns=57284031
    stat: K uvm 0x1b 0x0 count=16 total_ns=19152199 p50_ns=1447896 p99_ns=1908828 max_ns=1908828 ring_total_ns=19041616 ring_p50_ns=1440166
    stat: K gpu 0x27 0x0 count=4 total_ns=17066017 p50_ns=4324118 p99_ns=4358179 max_ns=4358179 ring_total_ns=2601295 ring_p50_ns=657426
    stat: K ctl 0x2b 0x3e count=22 total_ns=12478081 p50_ns=73561 p99_ns=9580260 max_ns=9580260 ring_total_ns=12210335 ring_p50_ns=63121
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10629744 p50_ns=635186 p99_ns=889302 max_ns=889302 ring_total_ns=10419241 ring_p50_ns=623856
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8247176 p50_ns=8247176 p99_ns=8247176 max_ns=8247176 ring_total_ns=8236186 ring_p50_ns=8236186
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5224851 p50_ns=329998 p99_ns=366239 max_ns=366239 ring_total_ns=5052037 ring_p50_ns=319868
    stat: K uvm 0x21 0x0 count=26 total_ns=4678269 p50_ns=119554 p99_ns=934654 max_ns=934654 ring_total_ns=4072772 ring_p50_ns=102832
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=cuda_plain run=1 exit=0 correct=yes wall_ms=299 ioctls=419 ioctl_us=133151 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=passthrough ioctls=419 ioctl_ns=133151819
    stat: X copy count=0 total_ns=0
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K uvm 0x25 0x0 count=1 total_ns=57426855 p50_ns=57426855 p99_ns=57426855 max_ns=57426855 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x1b 0x0 count=16 total_ns=18113812 p50_ns=1411525 p99_ns=1894867 max_ns=1894867 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x3e count=22 total_ns=10587864 p50_ns=24851 p99_ns=8997055 max_ns=8997055 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc56f count=16 total_ns=9806721 p50_ns=579574 p99_ns=821891 max_ns=821891 ring_total_ns=0 ring_p50_ns=0
    stat: K gpu 0x27 0x0 count=4 total_ns=5276942 p50_ns=1363644 p99_ns=1368334 max_ns=1368334 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4384548 p50_ns=274017 p99_ns=343068 max_ns=343068 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3568630 p50_ns=375930 p99_ns=921723 max_ns=921723 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=2909093 p50_ns=2909093 p99_ns=2909093 max_ns=2909093 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=cuda_plain run=1 exit=0 correct=yes wall_ms=314 ioctls=418 ioctl_us=153584 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=153584767
    stat: X copy count=1449 total_ns=2224815
    stat: X mmap count=26 total_ns=5256215
    stat: X open count=40 total_ns=2677989
    stat: X broker_start count=1 total_ns=6927553
    stat: X standin count=4 total_ns=15055586
    stat: K uvm 0x25 0x0 count=1 total_ns=57559649 p50_ns=57559649 p99_ns=57559649 max_ns=57559649 ring_total_ns=57549618 ring_p50_ns=57549618
    stat: K uvm 0x1b 0x0 count=16 total_ns=18307295 p50_ns=1400365 p99_ns=1914208 max_ns=1914208 ring_total_ns=18204877 ring_p50_ns=1394745
    stat: K gpu 0x27 0x0 count=4 total_ns=17570578 p50_ns=4529403 p99_ns=4543733 max_ns=4543733 ring_total_ns=2177995 ring_p50_ns=515753
    stat: K ctl 0x2b 0x3e count=22 total_ns=10990764 p50_ns=39861 p99_ns=9057907 max_ns=9057907 ring_total_ns=10740640 ring_p50_ns=28051
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10338649 p50_ns=595265 p99_ns=936954 max_ns=936954 ring_total_ns=10119331 ring_p50_ns=582365
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=4754478 p50_ns=4754478 p99_ns=4754478 max_ns=4754478 ring_total_ns=4745798 ring_p50_ns=4745798
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4484603 p50_ns=281347 p99_ns=361809 max_ns=361809 ring_total_ns=4325059 ring_p50_ns=272477
    stat: K uvm 0x21 0x0 count=26 total_ns=3641250 p50_ns=87272 p99_ns=999145 max_ns=999145 ring_total_ns=3053795 ring_p50_ns=66122
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-20000 workload=cuda_plain run=1 exit=0 correct=yes wall_ms=392 ioctls=418 ioctl_us=164664 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=164664738
    stat: X copy count=1449 total_ns=2232259
    stat: X mmap count=26 total_ns=5552444
    stat: X open count=40 total_ns=2688824
    stat: X broker_start count=1 total_ns=4619295
    stat: X standin count=4 total_ns=13707582
    stat: K uvm 0x25 0x0 count=1 total_ns=57425476 p50_ns=57425476 p99_ns=57425476 max_ns=57425476 ring_total_ns=57412795 ring_p50_ns=57412795
    stat: K uvm 0x1b 0x0 count=16 total_ns=18952462 p50_ns=1452146 p99_ns=1908248 max_ns=1908248 ring_total_ns=18818693 ring_p50_ns=1443756
    stat: K gpu 0x27 0x0 count=4 total_ns=17846436 p50_ns=4452191 p99_ns=4685687 max_ns=4685687 ring_total_ns=3765065 ring_p50_ns=982245
    stat: K ctl 0x2b 0x3e count=22 total_ns=12383908 p50_ns=78142 p99_ns=9476017 max_ns=9476017 ring_total_ns=12115312 ring_p50_ns=63962
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10709548 p50_ns=633096 p99_ns=880112 max_ns=880112 ring_total_ns=10500474 ring_p50_ns=619396
    stat: K uvm 0x21 0x0 count=26 total_ns=5174870 p50_ns=148163 p99_ns=953383 max_ns=953383 ring_total_ns=4467457 ring_p50_ns=122352
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=4710008 p50_ns=4710008 p99_ns=4710008 max_ns=4710008 ring_total_ns=4701988 ring_p50_ns=4701988
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4693930 p50_ns=294398 p99_ns=325548 max_ns=325548 ring_total_ns=4543910 ring_p50_ns=284378
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-50000 workload=cuda_plain run=1 exit=0 correct=yes wall_ms=378 ioctls=418 ioctl_us=155972 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=155972905
    stat: X copy count=1449 total_ns=2335263
    stat: X mmap count=26 total_ns=5552828
    stat: X open count=40 total_ns=2576269
    stat: X broker_start count=1 total_ns=4530553
    stat: X standin count=4 total_ns=13680273
    stat: K uvm 0x25 0x0 count=1 total_ns=57534357 p50_ns=57534357 p99_ns=57534357 max_ns=57534357 ring_total_ns=57523748 ring_p50_ns=57523748
    stat: K uvm 0x1b 0x0 count=16 total_ns=18386540 p50_ns=1418475 p99_ns=1886847 max_ns=1886847 ring_total_ns=18276048 ring_p50_ns=1410745
    stat: K gpu 0x27 0x0 count=4 total_ns=16531223 p50_ns=4244176 p99_ns=4342458 max_ns=4342458 ring_total_ns=2488493 ring_p50_ns=654437
    stat: K ctl 0x2b 0x3e count=22 total_ns=11924188 p50_ns=63502 p99_ns=9425126 max_ns=9425126 ring_total_ns=11644640 ring_p50_ns=49051
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10778249 p50_ns=655056 p99_ns=854071 max_ns=854071 ring_total_ns=10560176 ring_p50_ns=640426
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4861209 p50_ns=293148 p99_ns=453541 max_ns=453541 ring_total_ns=4706679 ring_p50_ns=283707
    stat: K uvm 0x21 0x0 count=26 total_ns=4526514 p50_ns=121493 p99_ns=1038616 max_ns=1038616 ring_total_ns=3862441 ring_p50_ns=94013
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3659073 p50_ns=399030 p99_ns=905913 max_ns=905913 ring_total_ns=3580459 ring_p50_ns=390730
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=cuda_plain run=1 exit=0 correct=yes wall_ms=386 ioctls=418 ioctl_us=164940 gpu_holders_before=1
    out: cuda_plain: OK n=4194304 mismatches=0
    stat: nvstat 1 pid=N mode=interposed ioctls=418 ioctl_ns=164940264
    stat: X copy count=1449 total_ns=2126204
    stat: X mmap count=26 total_ns=5268502
    stat: X open count=40 total_ns=2211056
    stat: X broker_start count=1 total_ns=4901083
    stat: X standin count=4 total_ns=13321253
    stat: K uvm 0x25 0x0 count=1 total_ns=57779194 p50_ns=57779194 p99_ns=57779194 max_ns=57779194 ring_total_ns=57769444 ring_p50_ns=57769444
    stat: K uvm 0x1b 0x0 count=16 total_ns=18745408 p50_ns=1419216 p99_ns=1917678 max_ns=1917678 ring_total_ns=18648266 ring_p50_ns=1413285
    stat: K gpu 0x27 0x0 count=4 total_ns=16117105 p50_ns=4017251 p99_ns=4188205 max_ns=4188205 ring_total_ns=2471791 ring_p50_ns=630146
    stat: K ctl 0x2b 0x3e count=22 total_ns=11795045 p50_ns=60172 p99_ns=9433546 max_ns=9433546 ring_total_ns=11534248 ring_p50_ns=47881
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10443031 p50_ns=626426 p99_ns=854271 max_ns=854271 ring_total_ns=10243255 ring_p50_ns=615436
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8590445 p50_ns=8590445 p99_ns=8590445 max_ns=8590445 ring_total_ns=8580995 ring_p50_ns=8580995
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4822349 p50_ns=299927 p99_ns=333818 max_ns=333818 ring_total_ns=4680697 ring_p50_ns=291597
    stat: K uvm 0x21 0x0 count=26 total_ns=4218547 p50_ns=108073 p99_ns=980955 max_ns=980955 ring_total_ns=3641121 ring_p50_ns=86252
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_plain run=2 exit=0 correct=yes wall_ms=306 ioctls=419 ioctl_us=132890 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=2 exit=0 correct=yes wall_ms=501 ioctls=416 ioctl_us=143689 gpu_holders_before=1
C column=interposed workload=cuda_plain run=2 exit=0 correct=yes wall_ms=396 ioctls=418 ioctl_us=177991 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=2 exit=0 correct=yes wall_ms=291 ioctls=419 ioctl_us=134256 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=2 exit=0 correct=yes wall_ms=356 ioctls=418 ioctl_us=160870 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=2 exit=0 correct=yes wall_ms=394 ioctls=418 ioctl_us=163779 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=2 exit=0 correct=yes wall_ms=422 ioctls=418 ioctl_us=173558 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=2 exit=0 correct=yes wall_ms=400 ioctls=418 ioctl_us=172849 gpu_holders_before=1
C column=native workload=cuda_plain run=3 exit=0 correct=yes wall_ms=349 ioctls=419 ioctl_us=134456 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=3 exit=0 correct=yes wall_ms=445 ioctls=416 ioctl_us=147934 gpu_holders_before=1
C column=interposed workload=cuda_plain run=3 exit=0 correct=yes wall_ms=349 ioctls=418 ioctl_us=169459 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=3 exit=0 correct=yes wall_ms=356 ioctls=419 ioctl_us=134331 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=3 exit=0 correct=yes wall_ms=420 ioctls=418 ioctl_us=178273 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=3 exit=0 correct=yes wall_ms=394 ioctls=418 ioctl_us=218199 gpu_holders_before=5
C column=interposed-ns-50000 workload=cuda_plain run=3 exit=0 correct=yes wall_ms=390 ioctls=418 ioctl_us=173039 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=3 exit=0 correct=yes wall_ms=346 ioctls=418 ioctl_us=164266 gpu_holders_before=1
C column=native workload=cuda_plain run=4 exit=0 correct=yes wall_ms=302 ioctls=419 ioctl_us=134513 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=4 exit=0 correct=yes wall_ms=533 ioctls=416 ioctl_us=153539 gpu_holders_before=1
C column=interposed workload=cuda_plain run=4 exit=0 correct=yes wall_ms=391 ioctls=418 ioctl_us=176901 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=4 exit=0 correct=yes wall_ms=377 ioctls=419 ioctl_us=139465 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=4 exit=0 correct=yes wall_ms=379 ioctls=418 ioctl_us=153034 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=4 exit=0 correct=yes wall_ms=412 ioctls=418 ioctl_us=161425 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=4 exit=0 correct=yes wall_ms=405 ioctls=418 ioctl_us=167517 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=4 exit=0 correct=yes wall_ms=432 ioctls=418 ioctl_us=193487 gpu_holders_before=1
C column=native workload=cuda_plain run=5 exit=0 correct=yes wall_ms=290 ioctls=419 ioctl_us=114958 gpu_holders_before=1
C column=runsc-systrap workload=cuda_plain run=5 exit=0 correct=yes wall_ms=508 ioctls=416 ioctl_us=146095 gpu_holders_before=1
C column=interposed workload=cuda_plain run=5 exit=0 correct=yes wall_ms=380 ioctls=418 ioctl_us=167737 gpu_holders_before=1
C column=passthrough workload=cuda_plain run=5 exit=0 correct=yes wall_ms=340 ioctls=419 ioctl_us=133070 gpu_holders_before=1
C column=interposed-spin workload=cuda_plain run=5 exit=0 correct=yes wall_ms=387 ioctls=418 ioctl_us=153579 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_plain run=5 exit=0 correct=yes wall_ms=355 ioctls=418 ioctl_us=162594 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_plain run=5 exit=0 correct=yes wall_ms=371 ioctls=418 ioctl_us=160700 gpu_holders_before=1
C column=interposed-pinned workload=cuda_plain run=5 exit=0 correct=yes wall_ms=374 ioctls=418 ioctl_us=164666 gpu_holders_before=1
C column=native workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=357 ioctls=418 ioctl_us=132969 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=native ioctls=418 ioctl_ns=132969422 samples=418 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=58247017 p50_ns=58247017 p99_ns=58247017 max_ns=58247017
    stat: K uvm 0x1b 0x0 count=16 total_ns=18076655 p50_ns=1401425 p99_ns=1866806 max_ns=1866806
    stat: K ctl 0x2b 0xc56f count=16 total_ns=9770116 p50_ns=586334 p99_ns=802471 max_ns=802471
    stat: K ctl 0x2b 0x3e count=22 total_ns=9391864 p50_ns=23591 p99_ns=7853246 max_ns=7853246
    stat: K gpu 0x27 0x0 count=4 total_ns=5290642 p50_ns=1340944 p99_ns=1369844 max_ns=1369844
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4425020 p50_ns=276756 p99_ns=337938 max_ns=337938
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3480977 p50_ns=376309 p99_ns=868332 max_ns=868332
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=3386595 p50_ns=3386595 p99_ns=3386595 max_ns=3386595
C column=runsc-systrap workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=523 ioctls=415 ioctl_us=154745 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=native ioctls=415 ioctl_ns=154745465 samples=415 dropped=0
    stat: K uvm 0x25 0x0 count=1 total_ns=57813786 p50_ns=57813786 p99_ns=57813786 max_ns=57813786
    stat: K uvm 0x1b 0x0 count=16 total_ns=19274239 p50_ns=1454066 p99_ns=1991149 max_ns=1991149
    stat: K ctl 0x2b 0x3e count=22 total_ns=16887542 p50_ns=71332 p99_ns=13850636 max_ns=13850636
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11306333 p50_ns=662977 p99_ns=913423 max_ns=913423
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8605945 p50_ns=8605945 p99_ns=8605945 max_ns=8605945
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4996273 p50_ns=316888 p99_ns=338788 max_ns=338788
    stat: K uvm 0x21 0x0 count=25 total_ns=3992657 p50_ns=107252 p99_ns=961234 max_ns=961234
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3894925 p50_ns=425480 p99_ns=952394 max_ns=952394
C column=runsc-kvm workload=cuda_uvm skipped="/dev/kvm absent"
C column=interposed workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=357 ioctls=417 ioctl_us=168871 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=168871957
    stat: X copy count=1441 total_ns=2226792
    stat: X mmap count=27 total_ns=5274351
    stat: X open count=40 total_ns=2647075
    stat: X broker_start count=1 total_ns=3370504
    stat: X standin count=4 total_ns=14074073
    stat: K uvm 0x25 0x0 count=1 total_ns=57558220 p50_ns=57558220 p99_ns=57558220 max_ns=57558220 ring_total_ns=57547360 ring_p50_ns=57547360
    stat: K uvm 0x1b 0x0 count=16 total_ns=18991704 p50_ns=1448896 p99_ns=2089382 max_ns=2089382 ring_total_ns=18886354 ring_p50_ns=1442406
    stat: K gpu 0x27 0x0 count=4 total_ns=17005496 p50_ns=4307288 p99_ns=4389320 max_ns=4389320 ring_total_ns=2585616 ring_p50_ns=666467
    stat: K ctl 0x2b 0x3e count=22 total_ns=12371237 p50_ns=74882 p99_ns=9512068 max_ns=9512068 ring_total_ns=12087664 ring_p50_ns=63791
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10607855 p50_ns=640056 p99_ns=858012 max_ns=858012 ring_total_ns=10400498 ring_p50_ns=627355
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=6617745 p50_ns=6617745 p99_ns=6617745 max_ns=6617745 ring_total_ns=6608145 ring_p50_ns=6608145
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=5077048 p50_ns=315218 p99_ns=388920 max_ns=388920 ring_total_ns=4932034 ring_p50_ns=304908
    stat: K uvm 0x21 0x0 count=25 total_ns=4564888 p50_ns=125333 p99_ns=955904 max_ns=955904 ring_total_ns=3979919 ring_p50_ns=104813
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=passthrough workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=334 ioctls=418 ioctl_us=132510 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=passthrough ioctls=418 ioctl_ns=132510511
    stat: X copy count=0 total_ns=0
    stat: X mmap count=0 total_ns=0
    stat: X open count=0 total_ns=0
    stat: X broker_start count=0 total_ns=0
    stat: X standin count=0 total_ns=0
    stat: K uvm 0x25 0x0 count=1 total_ns=57057847 p50_ns=57057847 p99_ns=57057847 max_ns=57057847 ring_total_ns=0 ring_p50_ns=0
    stat: K uvm 0x1b 0x0 count=16 total_ns=18081241 p50_ns=1397784 p99_ns=1849746 max_ns=1849746 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0x3e count=22 total_ns=10111321 p50_ns=21991 p99_ns=8509363 max_ns=8509363 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc56f count=16 total_ns=9906955 p50_ns=588015 p99_ns=837601 max_ns=837601 ring_total_ns=0 ring_p50_ns=0
    stat: K gpu 0x27 0x0 count=4 total_ns=5233310 p50_ns=1342813 p99_ns=1355464 max_ns=1355464 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4370538 p50_ns=274327 p99_ns=346499 max_ns=346499 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=3362594 p50_ns=3362594 p99_ns=3362594 max_ns=3362594 ring_total_ns=0 ring_p50_ns=0
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3357215 p50_ns=380140 p99_ns=853822 max_ns=853822 ring_total_ns=0 ring_p50_ns=0
C column=interposed-spin workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=328 ioctls=417 ioctl_us=153782 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=153782132
    stat: X copy count=1441 total_ns=1999628
    stat: X mmap count=27 total_ns=5572177
    stat: X open count=40 total_ns=2533478
    stat: X broker_start count=1 total_ns=3426395
    stat: X standin count=4 total_ns=16076715
    stat: K uvm 0x25 0x0 count=1 total_ns=58256697 p50_ns=58256697 p99_ns=58256697 max_ns=58256697 ring_total_ns=58247807 ring_p50_ns=58247807
    stat: K gpu 0x27 0x0 count=4 total_ns=18943676 p50_ns=5247342 p99_ns=5431386 max_ns=5431386 ring_total_ns=2470581 ring_p50_ns=560744
    stat: K uvm 0x1b 0x0 count=16 total_ns=18220195 p50_ns=1410935 p99_ns=1867936 max_ns=1867936 ring_total_ns=18145453 ring_p50_ns=1406745
    stat: K ctl 0x2b 0x3e count=22 total_ns=11660132 p50_ns=36971 p99_ns=9643591 max_ns=9643591 ring_total_ns=11435148 ring_p50_ns=26451
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10137162 p50_ns=603715 p99_ns=833411 max_ns=833411 ring_total_ns=9942937 ring_p50_ns=592894
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4509530 p50_ns=278777 p99_ns=343518 max_ns=343518 ring_total_ns=4382928 ring_p50_ns=271527
    stat: K uvm 0x21 0x0 count=25 total_ns=3717044 p50_ns=92472 p99_ns=1007726 max_ns=1007726 ring_total_ns=3101223 ring_p50_ns=66562
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3624750 p50_ns=383730 p99_ns=887062 max_ns=887062 ring_total_ns=3563509 ring_p50_ns=376120
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-20000 workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=392 ioctls=417 ioctl_us=167245 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=167245214
    stat: X copy count=1441 total_ns=2281969
    stat: X mmap count=27 total_ns=5833387
    stat: X open count=40 total_ns=2476549
    stat: X broker_start count=1 total_ns=3397975
    stat: X standin count=4 total_ns=14077333
    stat: K uvm 0x25 0x0 count=1 total_ns=57688863 p50_ns=57688863 p99_ns=57688863 max_ns=57688863 ring_total_ns=57677633 ring_p50_ns=57677633
    stat: K uvm 0x1b 0x0 count=16 total_ns=18814931 p50_ns=1413425 p99_ns=1948549 max_ns=1948549 ring_total_ns=18692011 ring_p50_ns=1405515
    stat: K gpu 0x27 0x0 count=4 total_ns=17161879 p50_ns=4385310 p99_ns=4410610 max_ns=4410610 ring_total_ns=2707998 ring_p50_ns=679177
    stat: K ctl 0x2b 0x3e count=22 total_ns=12372088 p50_ns=77702 p99_ns=9431176 max_ns=9431176 ring_total_ns=12083470 ring_p50_ns=64942
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10837512 p50_ns=644227 p99_ns=900413 max_ns=900413 ring_total_ns=10582315 ring_p50_ns=628476
    stat: K ctl 0x2a 0x2080200a count=1 total_ns=8859642 p50_ns=8859642 p99_ns=8859642 max_ns=8859642 ring_total_ns=8849842 ring_p50_ns=8849842
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4924264 p50_ns=304107 p99_ns=375710 max_ns=375710 ring_total_ns=4750758 ring_p50_ns=293727
    stat: K uvm 0x21 0x0 count=25 total_ns=4573911 p50_ns=126613 p99_ns=975415 max_ns=975415 ring_total_ns=3965312 ring_p50_ns=102242
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-ns-50000 workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=345 ioctls=417 ioctl_us=160220 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=160220192
    stat: X copy count=1441 total_ns=2305673
    stat: X mmap count=27 total_ns=7262804
    stat: X open count=40 total_ns=2710819
    stat: X broker_start count=1 total_ns=3992770
    stat: X standin count=4 total_ns=13772765
    stat: K uvm 0x25 0x0 count=1 total_ns=57750055 p50_ns=57750055 p99_ns=57750055 max_ns=57750055 ring_total_ns=57737044 ring_p50_ns=57737044
    stat: K uvm 0x1b 0x0 count=16 total_ns=18809948 p50_ns=1411136 p99_ns=2222895 max_ns=2222895 ring_total_ns=18701207 ring_p50_ns=1404355
    stat: K gpu 0x27 0x0 count=4 total_ns=16980575 p50_ns=4277427 p99_ns=4350499 max_ns=4350499 ring_total_ns=2806430 ring_p50_ns=684727
    stat: K ctl 0x2b 0x3e count=22 total_ns=13060107 p50_ns=98122 p99_ns=9985540 max_ns=9985540 ring_total_ns=12786394 ring_p50_ns=83432
    stat: K ctl 0x2b 0xc56f count=16 total_ns=11219592 p50_ns=673217 p99_ns=903983 max_ns=903983 ring_total_ns=10980615 ring_p50_ns=660596
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4885703 p50_ns=303917 p99_ns=346969 max_ns=346969 ring_total_ns=4716218 ring_p50_ns=291038
    stat: K uvm 0x21 0x0 count=25 total_ns=4649745 p50_ns=126043 p99_ns=1014715 max_ns=1014715 ring_total_ns=3989280 ring_p50_ns=91153
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3812057 p50_ns=417451 p99_ns=916333 max_ns=916333 ring_total_ns=3728265 ring_p50_ns=405921
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=interposed-pinned workload=cuda_uvm run=1 exit=0 correct=yes wall_ms=384 ioctls=417 ioctl_us=160574 gpu_holders_before=1
    out: cuda_uvm: OK n=4194304 mismatches=0 device="NVIDIA L40S" sm_89
    stat: nvstat 1 pid=N mode=interposed ioctls=417 ioctl_ns=160574802
    stat: X copy count=1441 total_ns=2179665
    stat: X mmap count=27 total_ns=5720622
    stat: X open count=40 total_ns=2294305
    stat: X broker_start count=1 total_ns=3691632
    stat: X standin count=4 total_ns=13960410
    stat: K uvm 0x25 0x0 count=1 total_ns=57458187 p50_ns=57458187 p99_ns=57458187 max_ns=57458187 ring_total_ns=57448547 ring_p50_ns=57448547
    stat: K uvm 0x1b 0x0 count=16 total_ns=18766929 p50_ns=1424155 p99_ns=1926909 max_ns=1926909 ring_total_ns=18655919 ring_p50_ns=1417545
    stat: K gpu 0x27 0x0 count=4 total_ns=16809132 p50_ns=4253727 p99_ns=4267676 max_ns=4267676 ring_total_ns=2448090 ring_p50_ns=668576
    stat: K ctl 0x2b 0x3e count=22 total_ns=12710145 p50_ns=62291 p99_ns=10222815 max_ns=10222815 ring_total_ns=12426920 ring_p50_ns=45721
    stat: K ctl 0x2b 0xc56f count=16 total_ns=10479101 p50_ns=615346 p99_ns=850071 max_ns=850071 ring_total_ns=10261155 ring_p50_ns=602115
    stat: K ctl 0x2b 0xc7b5 count=16 total_ns=4996524 p50_ns=304958 p99_ns=485982 max_ns=485982 ring_total_ns=4833320 ring_p50_ns=293287
    stat: K uvm 0x21 0x0 count=25 total_ns=4289291 p50_ns=118053 p99_ns=979795 max_ns=979795 ring_total_ns=3708048 ring_p50_ns=89883
    stat: K ctl 0x2b 0xc9c0 count=8 total_ns=3725082 p50_ns=404900 p99_ns=903062 max_ns=903062 ring_total_ns=3651031 ring_p50_ns=395470
    log: refused gpu 0xc23046d7 sub=0x0 nested=0: ioctl parameter validation failed: NV_ESC_NUMA_INFO: host NUMA topology is not shown
C column=native workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=344 ioctls=418 ioctl_us=137277 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=464 ioctls=415 ioctl_us=144324 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=387 ioctls=417 ioctl_us=172546 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=375 ioctls=418 ioctl_us=133775 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=371 ioctls=417 ioctl_us=154334 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=397 ioctls=417 ioctl_us=165227 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=388 ioctls=417 ioctl_us=160343 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=2 exit=0 correct=yes wall_ms=330 ioctls=417 ioctl_us=161846 gpu_holders_before=1
C column=native workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=348 ioctls=418 ioctl_us=135590 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=491 ioctls=415 ioctl_us=144029 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=343 ioctls=417 ioctl_us=170408 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=342 ioctls=418 ioctl_us=134976 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=335 ioctls=417 ioctl_us=153909 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=344 ioctls=417 ioctl_us=168111 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=362 ioctls=417 ioctl_us=160575 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=3 exit=0 correct=yes wall_ms=381 ioctls=417 ioctl_us=162888 gpu_holders_before=1
C column=native workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=348 ioctls=418 ioctl_us=135907 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=452 ioctls=415 ioctl_us=146806 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=410 ioctls=417 ioctl_us=175170 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=402 ioctls=418 ioctl_us=149751 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=402 ioctls=417 ioctl_us=157395 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=397 ioctls=417 ioctl_us=166664 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=418 ioctls=417 ioctl_us=163813 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=4 exit=0 correct=yes wall_ms=366 ioctls=417 ioctl_us=167105 gpu_holders_before=1
C column=native workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=370 ioctls=418 ioctl_us=135614 gpu_holders_before=1
C column=runsc-systrap workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=483 ioctls=415 ioctl_us=148682 gpu_holders_before=1
C column=interposed workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=436 ioctls=417 ioctl_us=177189 gpu_holders_before=1
C column=passthrough workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=286 ioctls=418 ioctl_us=148817 gpu_holders_before=1
C column=interposed-spin workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=427 ioctls=417 ioctl_us=164480 gpu_holders_before=1
C column=interposed-ns-20000 workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=407 ioctls=417 ioctl_us=168083 gpu_holders_before=1
C column=interposed-ns-50000 workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=367 ioctls=417 ioctl_us=161611 gpu_holders_before=1
C column=interposed-pinned workload=cuda_uvm run=5 exit=0 correct=yes wall_ms=391 ioctls=417 ioctl_us=179908 gpu_holders_before=1

######## scoreboard ########
wall_ms and ioctl_us: median [min-max] over the runs; ok: correct runs / runs
workload    column               ok     wall_ms                ioctls     ioctl_us
nvidia-smi  native               5/5    28 [27-29]             41         2448 [2388-2551]
nvidia-smi  runsc-systrap        5/5    115 [110-116]          39         3363 [3273-3512]
nvidia-smi  interposed           5/5    42 [41-45]             40         4410 [4351-4697]
nvidia-smi  passthrough          5/5    29 [27-30]             41         2486 [2423-2562]
nvidia-smi  interposed-spin      5/5    44 [39-45]             40         2918 [2865-2991]
nvidia-smi  interposed-ns-20000  5/5    41 [39-42]             40         3721 [3426-4406]
nvidia-smi  interposed-ns-50000  5/5    42 [39-44]             40         3464 [3307-3794]
nvidia-smi  interposed-pinned    5/5    43 [42-47]             40         3882 [3881-4093]
cuda_plain  native               5/5    306 [290-398]          419        134456 [114958-182643]
cuda_plain  runsc-systrap        5/5    501 [434-533]          416        147934 [143689-153539]
cuda_plain  interposed           5/5    380 [341-396]          418        171117 [167737-177991]
cuda_plain  passthrough          5/5    340 [291-377]          419        134256 [133070-139465]
cuda_plain  interposed-spin      5/5    379 [314-420]          418        153584 [153034-178273]
cuda_plain  interposed-ns-20000  5/5    394 [355-412]          418        163779 [161425-218199]
cuda_plain  interposed-ns-50000  5/5    390 [371-422]          418        167517 [155972-173558]
cuda_plain  interposed-pinned    5/5    386 [346-432]          418        164940 [164266-193487]
cuda_uvm    native               5/5    348 [344-370]          418        135614 [132969-137277]
cuda_uvm    runsc-systrap        5/5    483 [452-523]          415        146806 [144029-154745]
cuda_uvm    interposed           5/5    387 [343-436]          417        172546 [168871-177189]
cuda_uvm    passthrough          5/5    342 [286-402]          418        134976 [132510-149751]
cuda_uvm    interposed-spin      5/5    371 [328-427]          417        154334 [153782-164480]
cuda_uvm    interposed-ns-20000  5/5    397 [344-407]          417        167245 [165227-168111]
cuda_uvm    interposed-ns-50000  5/5    367 [345-418]          417        160575 [160220-163813]
cuda_uvm    interposed-pinned    5/5    381 [330-391]          417        162888 [160574-179908]

######## hot ioctl kinds ########
per workload the five kinds with the most native time; p50/p99 in us, median [min-max] over correct and failed runs alike
nvidia-smi:
  ctl 0x29 0x0               native               count=3 3 3 3 3 p50_us=331.8 [314.0-351.7] p99_us=635.5 [522.8-648.3]
  ctl 0x29 0x0               runsc-systrap        count=3 3 3 3 3 p50_us=354.4 [347.0-384.6] p99_us=662.7 [557.0-677.5]
  ctl 0x29 0x0               interposed           count=3 3 3 3 3 p50_us=370.4 [357.9-392.0] p99_us=682.4 [658.9-696.6]
  ctl 0x29 0x0               passthrough          count=3 3 3 3 3 p50_us=324.9 [311.0-432.9] p99_us=639.1 [636.0-647.7]
  ctl 0x29 0x0               interposed-spin      count=3 3 3 3 3 p50_us=319.8 [307.0-322.9] p99_us=645.0 [632.4-651.4]
  ctl 0x29 0x0               interposed-ns-20000  count=3 3 3 3 3 p50_us=360.7 [345.8-369.8] p99_us=678.1 [573.0-679.9]
  ctl 0x29 0x0               interposed-ns-50000  count=3 3 3 3 3 p50_us=396.5 [366.9-432.8] p99_us=683.6 [667.8-731.7]
  ctl 0x29 0x0               interposed-pinned    count=3 3 3 3 3 p50_us=349.7 [337.6-392.5] p99_us=657.2 [548.0-660.6]
  ctl 0x2b 0x80              native               count=1 1 1 1 1 p50_us=732.0 [718.9-749.0] p99_us=732.0 [718.9-749.0]
  ctl 0x2b 0x80              runsc-systrap        count=1 1 1 1 1 p50_us=807.6 [796.9-846.3] p99_us=807.6 [796.9-846.3]
  ctl 0x2b 0x80              interposed           count=1 1 1 1 1 p50_us=782.3 [753.1-794.7] p99_us=782.3 [753.1-794.7]
  ctl 0x2b 0x80              passthrough          count=1 1 1 1 1 p50_us=698.4 [689.0-744.6] p99_us=698.4 [689.0-744.6]
  ctl 0x2b 0x80              interposed-spin      count=1 1 1 1 1 p50_us=746.9 [740.7-755.7] p99_us=746.9 [740.7-755.7]
  ctl 0x2b 0x80              interposed-ns-20000  count=1 1 1 1 1 p50_us=763.3 [701.7-804.0] p99_us=763.3 [701.7-804.0]
  ctl 0x2b 0x80              interposed-ns-50000  count=1 1 1 1 1 p50_us=765.3 [748.5-786.6] p99_us=765.3 [748.5-786.6]
  ctl 0x2b 0x80              interposed-pinned    count=1 1 1 1 1 p50_us=770.4 [753.2-893.9] p99_us=770.4 [753.2-893.9]
  ctl 0x2b 0x2080            native               count=1 1 1 1 1 p50_us=334.4 [329.7-337.6] p99_us=334.4 [329.7-337.6]
  ctl 0x2b 0x2080            runsc-systrap        count=1 1 1 1 1 p50_us=383.6 [361.3-400.8] p99_us=383.6 [361.3-400.8]
  ctl 0x2b 0x2080            interposed           count=1 1 1 1 1 p50_us=385.1 [329.4-452.8] p99_us=385.1 [329.4-452.8]
  ctl 0x2b 0x2080            passthrough          count=1 1 1 1 1 p50_us=333.2 [324.6-335.5] p99_us=333.2 [324.6-335.5]
  ctl 0x2b 0x2080            interposed-spin      count=1 1 1 1 1 p50_us=354.4 [344.4-363.9] p99_us=354.4 [344.4-363.9]
  ctl 0x2b 0x2080            interposed-ns-20000  count=1 1 1 1 1 p50_us=374.8 [369.9-392.1] p99_us=374.8 [369.9-392.1]
  ctl 0x2b 0x2080            interposed-ns-50000  count=1 1 1 1 1 p50_us=369.0 [363.2-388.8] p99_us=369.0 [363.2-388.8]
  ctl 0x2b 0x2080            interposed-pinned    count=1 1 1 1 1 p50_us=365.8 [358.7-366.3] p99_us=365.8 [358.7-366.3]
  ctl 0x2a 0x20800406        native               count=2 2 2 2 2 p50_us=62.2 [46.1-63.9] p99_us=62.2 [46.1-63.9]
  ctl 0x2a 0x20800406        runsc-systrap        count=2 2 2 2 2 p50_us=192.7 [145.5-208.8] p99_us=192.7 [145.5-208.8]
  ctl 0x2a 0x20800406        interposed           count=2 2 2 2 2 p50_us=154.3 [141.3-187.0] p99_us=154.3 [141.3-187.0]
  ctl 0x2a 0x20800406        passthrough          count=2 2 2 2 2 p50_us=48.5 [47.0-62.7] p99_us=48.5 [47.0-62.7]
  ctl 0x2a 0x20800406        interposed-spin      count=2 2 2 2 2 p50_us=55.0 [52.9-75.5] p99_us=55.0 [52.9-75.5]
  ctl 0x2a 0x20800406        interposed-ns-20000  count=2 2 2 2 2 p50_us=101.4 [91.9-180.0] p99_us=101.4 [91.9-180.0]
  ctl 0x2a 0x20800406        interposed-ns-50000  count=2 2 2 2 2 p50_us=150.7 [92.2-212.9] p99_us=150.7 [92.2-212.9]
  ctl 0x2a 0x20800406        interposed-pinned    count=2 2 2 2 2 p50_us=136.7 [132.7-165.3] p99_us=136.7 [132.7-165.3]
  uvm 0x30000001 0x0         native               count=1 1 1 1 1 p50_us=58.3 [57.0-58.6] p99_us=58.3 [57.0-58.6]
  uvm 0x30000001 0x0         runsc-systrap        count=1 1 1 1 1 p50_us=77.8 [73.0-93.3] p99_us=77.8 [73.0-93.3]
  uvm 0x30000001 0x0         interposed           count=1 1 1 1 1 p50_us=91.6 [77.7-104.4] p99_us=91.6 [77.7-104.4]
  uvm 0x30000001 0x0         passthrough          count=1 1 1 1 1 p50_us=61.4 [59.0-64.6] p99_us=61.4 [59.0-64.6]
  uvm 0x30000001 0x0         interposed-spin      count=1 1 1 1 1 p50_us=50.9 [47.2-73.1] p99_us=50.9 [47.2-73.1]
  uvm 0x30000001 0x0         interposed-ns-20000  count=1 1 1 1 1 p50_us=76.6 [73.1-86.7] p99_us=76.6 [73.1-86.7]
  uvm 0x30000001 0x0         interposed-ns-50000  count=1 1 1 1 1 p50_us=83.1 [74.5-104.2] p99_us=83.1 [74.5-104.2]
  uvm 0x30000001 0x0         interposed-pinned    count=1 1 1 1 1 p50_us=69.3 [67.1-73.7] p99_us=69.3 [67.1-73.7]
cuda_plain:
  uvm 0x25 0x0               native               count=1 1 1 1 1 p50_us=57416.8 [6286.8-83749.0] p99_us=57416.8 [6286.8-83749.0]
  uvm 0x25 0x0               runsc-systrap        count=1 1 1 1 1 p50_us=57863.6 [57383.8-58125.8] p99_us=57863.6 [57383.8-58125.8]
  uvm 0x25 0x0               interposed           count=1 1 1 1 1 p50_us=57593.9 [57294.6-59768.9] p99_us=57593.9 [57294.6-59768.9]
  uvm 0x25 0x0               passthrough          count=1 1 1 1 1 p50_us=57223.0 [57078.0-57426.9] p99_us=57223.0 [57078.0-57426.9]
  uvm 0x25 0x0               interposed-spin      count=1 1 1 1 1 p50_us=58029.6 [57559.6-62271.9] p99_us=58029.6 [57559.6-62271.9]
  uvm 0x25 0x0               interposed-ns-20000  count=1 1 1 1 1 p50_us=57946.6 [57425.5-97064.2] p99_us=57946.6 [57425.5-97064.2]
  uvm 0x25 0x0               interposed-ns-50000  count=1 1 1 1 1 p50_us=57534.4 [57386.1-58539.7] p99_us=57534.4 [57386.1-58539.7]
  uvm 0x25 0x0               interposed-pinned    count=1 1 1 1 1 p50_us=57779.2 [9772.4-59891.9] p99_us=57779.2 [9772.4-59891.9]
  uvm 0x1b 0x0               native               count=16 16 16 16 16 p50_us=1405.7 [1387.7-1420.6] p99_us=1872.8 [1837.2-1890.5]
  uvm 0x1b 0x0               runsc-systrap        count=16 16 16 16 16 p50_us=1446.3 [1424.8-1451.2] p99_us=1960.7 [1917.5-2012.1]
  uvm 0x1b 0x0               interposed           count=16 16 16 16 16 p50_us=1447.9 [1427.8-1497.1] p99_us=1914.0 [1892.0-1984.8]
  uvm 0x1b 0x0               passthrough          count=16 16 16 16 16 p50_us=1397.9 [1396.2-1414.7] p99_us=1867.0 [1855.2-1894.9]
  uvm 0x1b 0x0               interposed-spin      count=16 16 16 16 16 p50_us=1412.5 [1400.4-1425.8] p99_us=1914.2 [1881.8-1998.2]
  uvm 0x1b 0x0               interposed-ns-20000  count=16 16 16 16 16 p50_us=1441.3 [1400.1-1459.7] p99_us=1908.2 [1899.2-1919.1]
  uvm 0x1b 0x0               interposed-ns-50000  count=16 16 16 16 16 p50_us=1411.0 [1402.2-1472.5] p99_us=1914.6 [1886.8-2195.0]
  uvm 0x1b 0x0               interposed-pinned    count=16 16 16 16 16 p50_us=1419.2 [1374.8-1502.1] p99_us=1917.0 [1891.3-2744.4]
  ctl 0x2b 0x3e              native               count=22 22 22 22 22 p50_us=23.5 [23.2-25.2] p99_us=9886.3 [9217.1-10157.0]
  ctl 0x2b 0x3e              runsc-systrap        count=22 22 22 22 22 p50_us=69.7 [60.9-82.6] p99_us=10524.6 [9471.3-11401.7]
  ctl 0x2b 0x3e              interposed           count=22 22 22 22 22 p50_us=79.6 [73.3-96.8] p99_us=10595.8 [9372.2-11230.9]
  ctl 0x2b 0x3e              passthrough          count=22 22 22 22 22 p50_us=25.1 [24.3-25.5] p99_us=9515.5 [8931.7-9983.3]
  ctl 0x2b 0x3e              interposed-spin      count=22 22 22 22 22 p50_us=39.9 [37.1-53.2] p99_us=10173.6 [9057.9-13851.6]
  ctl 0x2b 0x3e              interposed-ns-20000  count=22 22 22 22 22 p50_us=82.4 [78.1-87.1] p99_us=10001.7 [9447.9-10691.9]
  ctl 0x2b 0x3e              interposed-ns-50000  count=22 22 22 22 22 p50_us=64.0 [61.4-84.3] p99_us=10215.0 [8781.1-13426.7]
  ctl 0x2b 0x3e              interposed-pinned    count=22 22 22 22 22 p50_us=63.9 [60.2-84.9] p99_us=10085.2 [8841.6-14773.5]
  ctl 0x2b 0xc56f            native               count=16 16 16 16 16 p50_us=580.2 [575.9-585.1] p99_us=819.7 [778.1-835.2]
  ctl 0x2b 0xc56f            runsc-systrap        count=16 16 16 16 16 p50_us=641.7 [612.1-657.5] p99_us=879.5 [851.8-900.0]
  ctl 0x2b 0xc56f            interposed           count=16 16 16 16 16 p50_us=652.6 [635.2-660.7] p99_us=900.9 [855.7-955.0]
  ctl 0x2b 0xc56f            passthrough          count=16 16 16 16 16 p50_us=579.6 [574.8-591.6] p99_us=825.5 [772.6-845.8]
  ctl 0x2b 0xc56f            interposed-spin      count=16 16 16 16 16 p50_us=595.5 [589.4-627.8] p99_us=849.8 [833.6-959.7]
  ctl 0x2b 0xc56f            interposed-ns-20000  count=16 16 16 16 16 p50_us=645.7 [631.5-648.2] p99_us=880.1 [848.6-982.2]
  ctl 0x2b 0xc56f            interposed-ns-50000  count=16 16 16 16 16 p50_us=655.1 [640.5-707.8] p99_us=904.3 [854.1-941.7]
  ctl 0x2b 0xc56f            interposed-pinned    count=16 16 16 16 16 p50_us=632.2 [610.6-675.4] p99_us=875.2 [853.9-1112.3]
  ctl 0x2a 0x2080200a        native               count=1 1 1 1 1 p50_us=2904.8 [2737.8-20162.8] p99_us=2904.8 [2737.8-20162.8]
  ctl 0x2a 0x2080200a        runsc-systrap        count=1 1 1 1 1 p50_us=8378.6 [2806.0-12478.3] p99_us=8378.6 [2806.0-12478.3]
  ctl 0x2a 0x2080200a        interposed           count=1 1 1 1 1 p50_us=6071.4 [2800.6-9048.1] p99_us=6071.4 [2800.6-9048.1]
  ctl 0x2a 0x2080200a        passthrough          count=1 1 1 1 1 p50_us=2909.1 [2711.0-7921.0] p99_us=2909.1 [2711.0-7921.0]
  ctl 0x2a 0x2080200a        interposed-spin      count=1 1 1 1 1 p50_us=3354.9 [2782.6-8492.3] p99_us=3354.9 [2782.6-8492.3]
  ctl 0x2a 0x2080200a        interposed-ns-20000  count=1 1 1 1 1 p50_us=3081.9 [2892.1-4710.0] p99_us=3081.9 [2892.1-4710.0]
  ctl 0x2a 0x2080200a        interposed-ns-50000  count=1 1 1 1 1 p50_us=7377.6 [2929.1-8552.3] p99_us=7377.6 [2929.1-8552.3]
  ctl 0x2a 0x2080200a        interposed-pinned    count=1 1 1 1 1 p50_us=8590.4 [2786.5-9860.1] p99_us=8590.4 [2786.5-9860.1]
cuda_uvm:
  uvm 0x25 0x0               native               count=1 1 1 1 1 p50_us=57955.6 [57458.7-58247.0] p99_us=57955.6 [57458.7-58247.0]
  uvm 0x25 0x0               runsc-systrap        count=1 1 1 1 1 p50_us=57950.6 [57682.6-58029.7] p99_us=57950.6 [57682.6-58029.7]
  uvm 0x25 0x0               interposed           count=1 1 1 1 1 p50_us=57635.7 [57558.2-58050.8] p99_us=57635.7 [57558.2-58050.8]
  uvm 0x25 0x0               passthrough          count=1 1 1 1 1 p50_us=57409.6 [57057.8-60266.2] p99_us=57409.6 [57057.8-60266.2]
  uvm 0x25 0x0               interposed-spin      count=1 1 1 1 1 p50_us=57845.5 [57752.6-66427.5] p99_us=57845.5 [57752.6-66427.5]
  uvm 0x25 0x0               interposed-ns-20000  count=1 1 1 1 1 p50_us=57698.1 [57642.0-58816.8] p99_us=57698.1 [57642.0-58816.8]
  uvm 0x25 0x0               interposed-ns-50000  count=1 1 1 1 1 p50_us=57680.0 [57377.5-57993.3] p99_us=57680.0 [57377.5-57993.3]
  uvm 0x25 0x0               interposed-pinned    count=1 1 1 1 1 p50_us=57871.1 [57458.2-59552.3] p99_us=57871.1 [57458.2-59552.3]
  uvm 0x1b 0x0               native               count=16 16 16 16 16 p50_us=1402.5 [1401.4-1416.4] p99_us=1866.8 [1857.9-2219.6]
  uvm 0x1b 0x0               runsc-systrap        count=16 16 16 16 16 p50_us=1461.4 [1454.1-1470.9] p99_us=1956.0 [1901.7-2176.5]
  uvm 0x1b 0x0               interposed           count=16 16 16 16 16 p50_us=1458.6 [1446.9-1473.4] p99_us=1936.9 [1921.8-2089.4]
  uvm 0x1b 0x0               passthrough          count=16 16 16 16 16 p50_us=1399.2 [1379.9-1430.9] p99_us=1854.8 [1848.7-2080.6]
  uvm 0x1b 0x0               interposed-spin      count=16 16 16 16 16 p50_us=1410.9 [1402.1-1423.2] p99_us=1890.7 [1867.9-1908.4]
  uvm 0x1b 0x0               interposed-ns-20000  count=16 16 16 16 16 p50_us=1439.2 [1411.4-1464.5] p99_us=1918.9 [1896.0-1948.5]
  uvm 0x1b 0x0               interposed-ns-50000  count=16 16 16 16 16 p50_us=1411.1 [1371.0-1432.2] p99_us=1935.5 [1902.0-2222.9]
  uvm 0x1b 0x0               interposed-pinned    count=16 16 16 16 16 p50_us=1453.1 [1424.2-1477.5] p99_us=1926.9 [1877.1-1948.7]
  ctl 0x2b 0x3e              native               count=22 22 22 22 22 p50_us=24.7 [23.6-25.8] p99_us=10552.6 [7853.2-10989.1]
  ctl 0x2b 0x3e              runsc-systrap        count=22 22 22 22 22 p50_us=80.3 [71.3-88.8] p99_us=9943.5 [9604.6-13850.6]
  ctl 0x2b 0x3e              interposed           count=22 22 22 22 22 p50_us=83.5 [74.9-86.0] p99_us=10106.5 [9512.1-10765.5]
  ctl 0x2b 0x3e              passthrough          count=22 22 22 22 22 p50_us=28.1 [22.0-34.6] p99_us=10491.6 [8509.4-14893.9]
  ctl 0x2b 0x3e              interposed-spin      count=22 22 22 22 22 p50_us=39.6 [37.0-44.4] p99_us=10603.2 [9643.6-11540.2]
  ctl 0x2b 0x3e              interposed-ns-20000  count=22 22 22 22 22 p50_us=78.8 [77.7-88.1] p99_us=10878.4 [9431.2-10981.3]
  ctl 0x2b 0x3e              interposed-ns-50000  count=22 22 22 22 22 p50_us=88.4 [60.9-98.1] p99_us=9985.5 [9614.7-11166.4]
  ctl 0x2b 0x3e              interposed-pinned    count=22 22 22 22 22 p50_us=65.6 [61.3-80.1] p99_us=10612.3 [10222.8-10968.8]
  ctl 0x2b 0xc56f            native               count=16 16 16 16 16 p50_us=584.1 [579.3-587.7] p99_us=827.6 [799.6-835.5]
  ctl 0x2b 0xc56f            runsc-systrap        count=16 16 16 16 16 p50_us=646.4 [633.2-682.0] p99_us=913.4 [894.6-938.3]
  ctl 0x2b 0xc56f            interposed           count=16 16 16 16 16 p50_us=651.9 [639.3-669.1] p99_us=899.3 [858.0-961.0]
  ctl 0x2b 0xc56f            passthrough          count=16 16 16 16 16 p50_us=592.5 [580.9-613.5] p99_us=837.6 [802.5-884.4]
  ctl 0x2b 0xc56f            interposed-spin      count=16 16 16 16 16 p50_us=604.0 [598.3-617.9] p99_us=832.5 [817.2-838.3]
  ctl 0x2b 0xc56f            interposed-ns-20000  count=16 16 16 16 16 p50_us=649.1 [644.2-662.8] p99_us=900.4 [888.0-924.2]
  ctl 0x2b 0xc56f            interposed-ns-50000  count=16 16 16 16 16 p50_us=657.7 [641.1-673.2] p99_us=904.0 [878.8-921.2]
  ctl 0x2b 0xc56f            interposed-pinned    count=16 16 16 16 16 p50_us=633.3 [615.3-642.4] p99_us=888.5 [850.1-925.4]
  gpu 0x27 0x0               native               count=4 4 4 4 4 p50_us=1340.9 [1275.6-1377.1] p99_us=1369.8 [1320.1-1401.1]
  gpu 0x27 0x0               runsc-systrap        count=4 4 4 4 4 p50_us=304.2 [262.6-354.5] p99_us=356.8 [293.4-769.2]
  gpu 0x27 0x0               interposed           count=4 4 4 4 4 p50_us=4445.8 [4307.3-5826.7] p99_us=4546.6 [4389.3-5887.8]
  gpu 0x27 0x0               passthrough          count=4 4 4 4 4 p50_us=1342.8 [1188.4-1972.7] p99_us=1390.1 [1196.1-2044.2]
  gpu 0x27 0x0               interposed-spin      count=4 4 4 4 4 p50_us=4509.3 [4273.0-5247.3] p99_us=4725.6 [4527.4-5615.7]
  gpu 0x27 0x0               interposed-ns-20000  count=4 4 4 4 4 p50_us=4290.8 [4186.0-4454.3] p99_us=4410.6 [4258.0-6086.8]
  gpu 0x27 0x0               interposed-ns-50000  count=4 4 4 4 4 p50_us=4372.2 [4277.4-4467.1] p99_us=4373.7 [4350.5-4608.5]
  gpu 0x27 0x0               interposed-pinned    count=4 4 4 4 4 p50_us=4253.7 [4174.4-6259.3] p99_us=4305.2 [4267.7-10715.3]

######## where the interposed column spends more ########
per workload: per ioctl kind, median over runs of its total time, interposed minus native;
the ten largest differences, then the sum over every kind both columns issued
nvidia-smi:        160.3 us  ctl 0x2a 0x202             count=4
nvidia-smi:        158.7 us  ctl 0x2a 0x2080014a        count=2
nvidia-smi:        131.5 us  ctl 0x2a 0x20800406        count=2
nvidia-smi:        124.8 us  ctl 0x29 0x0               count=3
nvidia-smi:        118.8 us  gpu 0xc9 0x0               count=2
nvidia-smi:        110.0 us  ctl 0x2a 0x214             count=2
nvidia-smi:         83.0 us  ctl 0x2a 0x20801701        count=1
nvidia-smi:         81.1 us  ctl 0x2a 0x201             count=2
nvidia-smi:         77.2 us  ctl 0x2a 0x20800110        count=1
nvidia-smi:         63.7 us  uvm 0x4b 0x0               count=1
nvidia-smi:       1940.1 us  over 40 calls of the kinds both columns issued
cuda_plain:      11775.8 us  gpu 0x27 0x0               count=4
cuda_plain:       3166.5 us  ctl 0x2a 0x2080200a        count=1
cuda_plain:       2300.6 us  ctl 0x2b 0x3e              count=22
cuda_plain:       2000.0 us  uvm 0x21 0x0               count=26
cuda_plain:       1131.3 us  ctl 0x4e 0x0               count=25
cuda_plain:       1094.6 us  ctl 0x2b 0xc56f            count=16
cuda_plain:       1012.9 us  uvm 0x49 0x0               count=26
cuda_plain:        993.8 us  ctl 0x2a 0xd01             count=25
cuda_plain:        992.9 us  ctl 0x2a 0x906f0101        count=24
cuda_plain:        931.4 us  ctl 0x2b 0x40              count=16
cuda_plain:      36659.4 us  over 418 calls of the kinds both columns issued
cuda_uvm:      12406.7 us  gpu 0x27 0x0               count=4
cuda_uvm:       2286.1 us  uvm 0x21 0x0               count=25
cuda_uvm:       1438.4 us  uvm 0x1b 0x0               count=16
cuda_uvm:       1428.8 us  ctl 0x2b 0x3e              count=22
cuda_uvm:       1242.1 us  ctl 0x4e 0x0               count=25
cuda_uvm:       1144.8 us  ctl 0x2a 0xd01             count=25
cuda_uvm:       1111.5 us  ctl 0x2b 0xc56f            count=16
cuda_uvm:       1106.7 us  ctl 0x2a 0x906f0101        count=24
cuda_uvm:       1053.0 us  uvm 0x49 0x0               count=25
cuda_uvm:       1046.8 us  ctl 0x2b 0x40              count=15
cuda_uvm:      35109.7 us  over 417 calls of the kinds both columns issued

######## split of the interposed time ########
SPLIT_SPIN=262144 (interposed-spin) SPLIT_SPIN_NS=20000,50000 (interposed-ns-*)
per workload and interposed column, summed over the kinds it shares with native (median
over runs per kind), ms: call = in the interposer's hook; ring = of it, ring submission
to completion; driver = the native column's time for the same kinds; proxy = call - ring;
hop = ring - driver (the broker's hop, its staging and the driver call there)
nvidia-smi  interposed           calls=40 call=4.4 ring=4.0 driver=2.5 proxy=0.4 hop=1.5
nvidia-smi  passthrough          calls=40 call=2.4 ring=0.0 driver=2.5 proxy=2.4 hop=-2.5
nvidia-smi  interposed-spin      calls=40 call=2.9 ring=2.5 driver=2.5 proxy=0.4 hop=0.0
nvidia-smi  interposed-ns-20000  calls=40 call=3.6 ring=3.2 driver=2.5 proxy=0.4 hop=0.8
nvidia-smi  interposed-ns-50000  calls=40 call=3.4 ring=3.0 driver=2.5 proxy=0.4 hop=0.5
nvidia-smi  interposed-pinned    calls=40 call=3.9 ring=3.5 driver=2.5 proxy=0.4 hop=1.0
cuda_plain  interposed           calls=418 call=171.2 ring=152.3 driver=134.5 proxy=18.8 hop=17.8
cuda_plain  passthrough          calls=417 call=133.8 ring=0.0 driver=134.4 proxy=133.8 hop=-134.4
cuda_plain  interposed-spin      calls=418 call=155.1 ring=135.3 driver=134.5 proxy=19.8 hop=0.8
cuda_plain  interposed-ns-20000  calls=418 call=162.5 ring=143.7 driver=134.5 proxy=18.7 hop=9.2
cuda_plain  interposed-ns-50000  calls=418 call=165.5 ring=144.8 driver=134.5 proxy=20.7 hop=10.3
cuda_plain  interposed-pinned    calls=418 call=167.9 ring=149.0 driver=134.5 proxy=18.8 hop=14.5
cuda_uvm    interposed           calls=417 call=170.6 ring=151.1 driver=135.5 proxy=19.5 hop=15.6
cuda_uvm    passthrough          calls=416 call=135.3 ring=0.0 driver=135.4 proxy=135.3 hop=-135.4
cuda_uvm    interposed-spin      calls=417 call=154.5 ring=134.6 driver=135.5 proxy=19.9 hop=-0.8
cuda_uvm    interposed-ns-20000  calls=417 call=165.1 ring=146.6 driver=135.5 proxy=18.6 hop=11.1
cuda_uvm    interposed-ns-50000  calls=417 call=159.2 ring=140.3 driver=135.5 proxy=18.9 hop=4.9
cuda_uvm    interposed-pinned    calls=417 call=162.9 ring=144.1 driver=135.5 proxy=18.9 hop=8.6

######## summary ########
cargo build nv_interpose + broker + nv_trace_audit: exit=0
layout tables: exit=0
cc nvtrace.c: exit=0
nvcc cuda_plain.cu: exit=0
nvcc cuda_uvm.cu: exit=0
native_gpu_scoreboard.sh: every cell correct
script_exit: 0
load_after: 16.17
```

</details>

<details>
<summary>`native_gpu_probe --only q2` after the default changed, three repeats (click to expand)</summary>

```text
load_before: 6.87
=== repeat 1: default (no knob) ===
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.63us p95=0.64us p99=0.64us mean=0.59us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.92us p95=1.36us p99=1.57us mean=1.07us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=20.31us p95=33.59us p99=43.62us mean=22.33us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.70us mean=0.53us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.87us p95=1.06us p99=1.14us mean=0.92us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=23.08us p95=32.66us p99=43.74us mean=22.70us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.71us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.84us p95=0.96us p99=1.03us mean=0.87us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=22.99us p95=32.05us p99=41.82us mean=22.37us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.63us median_p95=0.52us median_p99=0.70us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.87us p50_spread=0.84..0.92us median_p95=1.06us median_p99=1.14us delta_vs_direct=+0.36us
  hop FIONREAD(pipe) summary broker_uds       median_p50=22.99us p50_spread=20.31..23.08us median_p95=32.66us median_p99=43.62us delta_vs_direct=+22.48us
    root clients: direct=0xc1d02edd broker=0xc1d02ede
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.23us p95=8.29us p99=13.63us mean=8.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.55us p95=8.76us p99=16.77us mean=8.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=39.23us p95=50.06us p99=58.32us mean=40.61us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.23us p95=8.30us p99=12.56us mean=8.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.54us p95=8.73us p99=14.89us mean=8.70us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=39.20us p95=47.45us p99=57.21us mean=40.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.22us p95=8.29us p99=12.43us mean=8.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.54us p95=8.76us p99=13.27us mean=8.67us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=38.91us p95=46.81us p99=56.16us mean=39.47us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.23us p50_spread=8.22..8.23us median_p95=8.29us median_p99=12.56us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.54us p50_spread=8.54..8.55us median_p95=8.76us median_p99=14.89us delta_vs_direct=+0.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=39.20us p50_spread=38.91..39.23us median_p95=47.45us median_p99=57.21us delta_vs_direct=+30.97us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.29us p95=2.43us p99=2.51us mean=2.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.68us p95=2.77us p99=2.93us mean=2.72us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=29.05us p95=35.88us p99=45.70us mean=28.23us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.30us p95=2.42us p99=2.44us mean=2.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.68us p95=2.80us p99=3.01us mean=2.75us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=29.02us p95=35.85us p99=46.14us mean=28.49us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.29us p95=2.44us p99=3.41us mean=2.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.68us p95=3.30us p99=3.42us mean=2.78us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=29.49us p95=37.27us p99=47.01us mean=28.13us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.29us p50_spread=2.29..2.30us median_p95=2.43us median_p99=2.51us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.68us p50_spread=2.68..2.68us median_p95=2.80us median_p99=3.01us delta_vs_direct=+0.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=29.05us p50_spread=29.02..29.49us median_p95=35.88us median_p99=46.14us delta_vs_direct=+26.76us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
exit=0
=== repeat 1: RVISOR_GPUIO_SPIN=256 ===
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.64us p99=0.64us mean=0.55us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=1.09us p95=1.56us p99=1.90us mean=1.28us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=29.22us p95=37.31us p99=47.62us mean=30.24us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.55us p99=0.70us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.82us p95=0.93us p99=1.01us mean=0.85us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=29.03us p95=36.25us p99=47.43us mean=30.11us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.55us p99=0.69us mean=0.53us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.83us p95=0.96us p99=1.03us mean=0.85us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=29.00us p95=35.32us p99=45.44us mean=29.79us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.55us median_p99=0.69us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.83us p50_spread=0.82..1.09us median_p95=0.96us median_p99=1.03us delta_vs_direct=+0.32us
  hop FIONREAD(pipe) summary broker_uds       median_p50=29.03us p50_spread=29.00..29.22us median_p95=36.25us median_p99=47.43us delta_vs_direct=+28.52us
    root clients: direct=0xc1d02edf broker=0xc1d02ee0
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.23us p95=8.33us p99=15.56us mean=8.41us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=26.13us p95=28.92us p99=40.90us mean=22.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=46.32us p95=59.41us p99=70.02us mean=47.24us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.14us p95=8.21us p99=13.01us mean=8.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=31.50us p95=35.17us p99=46.43us mean=29.96us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=47.54us p95=59.75us p99=68.12us mean=48.17us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.13us p95=8.20us p99=12.42us mean=8.24us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=31.57us p95=35.06us p99=46.99us mean=30.15us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=47.69us p95=59.58us p99=68.91us mean=47.81us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.14us p50_spread=8.13..8.23us median_p95=8.21us median_p99=13.01us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=31.50us p50_spread=26.13..31.57us median_p95=35.06us median_p99=46.43us delta_vs_direct=+23.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=47.54us p50_spread=46.32..47.69us median_p95=59.58us median_p99=68.91us delta_vs_direct=+39.40us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.36us p95=2.45us p99=2.50us mean=2.40us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.66us p95=3.24us p99=3.58us mean=2.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=34.91us p95=43.33us p99=54.64us mean=35.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.30us p95=2.42us p99=2.43us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.65us p95=3.13us p99=3.69us mean=2.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=39.41us p95=47.29us p99=58.25us mean=39.94us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.28us p95=2.33us p99=2.36us mean=2.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.66us p95=3.26us p99=8.33us mean=2.94us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=39.59us p95=47.92us p99=60.30us mean=40.30us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.28..2.36us median_p95=2.42us median_p99=2.43us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.66us p50_spread=2.65..2.66us median_p95=3.24us median_p99=3.69us delta_vs_direct=+0.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=39.41us p50_spread=34.91..39.59us median_p95=47.29us median_p99=58.25us delta_vs_direct=+37.11us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
exit=0
=== repeat 2: default (no knob) ===
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.53us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.88us p95=1.05us p99=1.14us mean=0.92us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=22.69us p95=33.39us p99=45.06us mean=22.39us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.66us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.84us p95=0.97us p99=1.02us mean=0.86us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=22.84us p95=31.78us p99=39.58us mean=22.02us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.86us p95=1.09us p99=1.17us mean=0.92us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=19.68us p95=30.39us p99=38.74us mean=20.57us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.51us median_p99=0.52us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.86us p50_spread=0.84..0.88us median_p95=1.05us median_p99=1.14us delta_vs_direct=+0.35us
  hop FIONREAD(pipe) summary broker_uds       median_p50=22.69us p50_spread=19.68..22.84us median_p95=31.78us median_p99=39.58us delta_vs_direct=+22.18us
    root clients: direct=0xc1d02ee1 broker=0xc1d02ee2
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.21us p95=8.31us p99=13.65us mean=8.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.55us p95=8.81us p99=16.73us mean=8.70us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=38.37us p95=48.55us p99=60.90us mean=39.29us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.23us p95=8.34us p99=14.51us mean=8.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.56us p95=10.42us p99=16.38us mean=8.86us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=39.19us p95=46.59us p99=55.96us mean=39.89us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.23us p95=8.30us p99=13.53us mean=8.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.55us p95=8.75us p99=14.38us mean=8.68us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=39.15us p95=46.85us p99=55.84us mean=40.01us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.23us p50_spread=8.21..8.23us median_p95=8.31us median_p99=13.65us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.55us p50_spread=8.55..8.56us median_p95=8.81us median_p99=16.38us delta_vs_direct=+0.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=39.15us p50_spread=38.37..39.19us median_p95=46.85us median_p99=55.96us delta_vs_direct=+30.92us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.31us p95=2.45us p99=2.46us mean=2.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.76us p95=2.92us p99=3.47us mean=2.80us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=29.44us p95=36.14us p99=44.01us mean=28.86us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.31us p95=2.45us p99=2.46us mean=2.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.77us p95=3.38us p99=3.59us mean=2.85us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=29.27us p95=35.67us p99=45.73us mean=28.16us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.31us p95=2.45us p99=2.46us mean=2.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.76us p95=3.30us p99=3.63us mean=2.82us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=29.08us p95=35.78us p99=43.79us mean=28.27us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.31us p50_spread=2.31..2.31us median_p95=2.45us median_p99=2.46us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.76us p50_spread=2.76..2.77us median_p95=3.30us median_p99=3.59us delta_vs_direct=+0.45us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=29.27us p50_spread=29.08..29.44us median_p95=35.78us median_p99=44.01us delta_vs_direct=+26.96us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
exit=0
=== repeat 2: RVISOR_GPUIO_SPIN=256 ===
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.56us mean=0.52us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.85us p95=1.03us p99=1.17us mean=0.90us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=29.17us p95=37.02us p99=45.77us mean=30.56us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.82us p95=0.93us p99=1.04us mean=0.85us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=33.73us p95=40.95us p99=52.53us mean=34.30us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.53us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.83us p95=0.94us p99=0.99us mean=0.85us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=33.50us p95=39.70us p99=50.43us mean=33.79us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.51us median_p99=0.53us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.83us p50_spread=0.82..0.85us median_p95=0.94us median_p99=1.04us delta_vs_direct=+0.32us
  hop FIONREAD(pipe) summary broker_uds       median_p50=33.50us p50_spread=29.17..33.73us median_p95=39.70us median_p99=50.43us delta_vs_direct=+32.99us
    root clients: direct=0xc1d02ee3 broker=0xc1d02ee4
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.16us p95=8.24us p99=14.56us mean=8.28us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=26.08us p95=28.33us p99=38.77us mean=22.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=41.06us p95=51.57us p99=60.62us mean=41.91us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.15us p95=8.23us p99=14.43us mean=8.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=26.17us p95=28.53us p99=38.05us mean=23.41us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=39.04us p95=51.83us p99=61.17us mean=40.85us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.17us p95=8.26us p99=13.40us mean=8.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=16.27us p95=28.22us p99=34.76us mean=20.03us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=38.75us p95=49.09us p99=57.27us mean=39.98us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.16us p50_spread=8.15..8.17us median_p95=8.24us median_p99=14.43us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=26.08us p50_spread=16.27..26.17us median_p95=28.33us median_p99=38.05us delta_vs_direct=+17.92us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=39.04us p50_spread=38.75..41.06us median_p95=51.57us median_p99=60.62us delta_vs_direct=+30.88us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.40us p95=2.43us p99=2.45us mean=2.39us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.65us p95=2.83us p99=3.51us mean=2.76us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=31.35us p95=39.46us p99=47.86us mean=32.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.29us p95=2.42us p99=2.45us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.65us p95=2.94us p99=3.50us mean=2.72us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=31.50us p95=40.21us p99=48.16us mean=32.50us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.30us p95=2.43us p99=2.44us mean=2.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.95us p95=3.04us p99=16.13us mean=3.18us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=32.10us p95=41.07us p99=51.43us mean=33.08us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.29..2.40us median_p95=2.43us median_p99=2.45us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.65us p50_spread=2.65..2.95us median_p95=2.94us median_p99=3.51us delta_vs_direct=+0.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=31.50us p50_spread=31.35..32.10us median_p95=40.21us median_p99=48.16us delta_vs_direct=+29.20us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
exit=0
=== repeat 3: default (no knob) ===
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.63us mean=0.52us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.82us p95=0.98us p99=1.04us mean=0.86us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=22.50us p95=36.76us p99=44.98us mean=23.50us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.84us p95=1.03us p99=1.15us mean=0.88us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=22.40us p95=32.62us p99=41.33us mean=22.30us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.84us p95=0.97us p99=1.04us mean=0.86us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=21.44us p95=36.15us p99=44.36us mean=24.38us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.51us median_p99=0.52us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.84us p50_spread=0.82..0.84us median_p95=0.98us median_p99=1.04us delta_vs_direct=+0.33us
  hop FIONREAD(pipe) summary broker_uds       median_p50=22.40us p50_spread=21.44..22.50us median_p95=36.15us median_p99=44.36us delta_vs_direct=+21.89us
    root clients: direct=0xc1d02ee5 broker=0xc1d02ee6
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.20us p95=8.35us p99=12.47us mean=8.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=8.58us p95=8.78us p99=14.64us mean=8.72us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=44.55us p95=53.16us p99=62.05us mean=45.26us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.20us p95=8.34us p99=12.47us mean=8.32us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=8.58us p95=8.79us p99=14.81us mean=8.78us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=44.74us p95=54.73us p99=63.81us mean=45.52us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.21us p95=8.31us p99=14.21us mean=8.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=8.59us p95=8.84us p99=15.72us mean=8.80us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=43.91us p95=54.19us p99=63.20us mean=44.60us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.20us p50_spread=8.20..8.21us median_p95=8.34us median_p99=12.47us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=8.58us p50_spread=8.58..8.59us median_p95=8.79us median_p99=14.81us delta_vs_direct=+0.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=44.55us p50_spread=43.91..44.74us median_p95=54.19us median_p99=63.20us delta_vs_direct=+36.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.31us p95=2.44us p99=2.75us mean=2.38us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.73us p95=2.98us p99=3.77us mean=2.80us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=29.48us p95=37.06us p99=46.91us mean=29.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.30us p95=2.35us p99=3.28us mean=2.35us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.73us p95=3.37us p99=3.48us mean=2.80us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=29.58us p95=37.17us p99=46.70us mean=28.29us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.29us p95=2.34us p99=2.37us mean=2.33us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.70us p95=3.24us p99=3.98us mean=2.79us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=29.43us p95=36.04us p99=45.04us mean=27.94us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.29..2.31us median_p95=2.35us median_p99=2.75us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.73us p50_spread=2.70..2.73us median_p95=3.24us median_p99=3.77us delta_vs_direct=+0.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=29.48us p50_spread=29.43..29.58us median_p95=37.06us median_p99=46.70us delta_vs_direct=+27.18us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
exit=0
=== repeat 3: RVISOR_GPUIO_SPIN=256 ===
== native_gpu_probe (rvisor-warden-gpuio example) ==

== env (probe view) ==
  kernel: 7.0.0-1017-aws
  /proc/driver/nvidia/version: NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  615.71.09  Release Build  (dvs-builder@U22-I3-F05-2-4)  Fri Sep  4 22:33:33 UTC 2026
  /dev/nvidia-caps 0:0
  /dev/nvidia-modeset 195:254
  /dev/nvidia-uvm 509:0
  /dev/nvidia-uvm-tools 509:1
  /dev/nvidia0 195:0
  /dev/nvidiactl 195:255
  abi: driver 615.71.09 -> profile R615 (same-branch fallback to 615.78.08 (unqualified))

== q2 broker hop: direct vs rvisor-warden-gpuio broker ==
  -- q2 rm hop
  hop FIONREAD(pipe) round=1/3 n=2000 direct           p50=0.51us p95=0.60us p99=0.70us mean=0.53us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_shm_ring  p50=0.88us p95=1.03us p99=1.16us mean=0.92us
  hop FIONREAD(pipe) round=1/3 n=2000 broker_uds       p50=29.03us p95=38.66us p99=47.27us mean=30.56us
  hop FIONREAD(pipe) round=2/3 n=2000 direct           p50=0.51us p95=0.52us p99=0.71us mean=0.53us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_shm_ring  p50=0.84us p95=1.00us p99=1.09us mean=0.86us
  hop FIONREAD(pipe) round=2/3 n=2000 broker_uds       p50=28.76us p95=35.20us p99=44.10us mean=29.21us
  hop FIONREAD(pipe) round=3/3 n=2000 direct           p50=0.51us p95=0.51us p99=0.52us mean=0.52us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_shm_ring  p50=0.83us p95=0.97us p99=1.08us mean=0.86us
  hop FIONREAD(pipe) round=3/3 n=2000 broker_uds       p50=29.19us p95=38.46us p99=49.73us mean=31.19us
  hop FIONREAD(pipe) summary direct           median_p50=0.51us p50_spread=0.51..0.51us median_p95=0.52us median_p99=0.70us delta_vs_direct=+0.00us
  hop FIONREAD(pipe) summary broker_shm_ring  median_p50=0.84us p50_spread=0.83..0.88us median_p95=1.00us median_p99=1.09us delta_vs_direct=+0.33us
  hop FIONREAD(pipe) summary broker_uds       median_p50=29.03us p50_spread=28.76..29.19us median_p95=38.46us median_p99=47.27us delta_vs_direct=+28.52us
    root clients: direct=0xc1d02ee7 broker=0xc1d02ee8
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 direct           p50=8.16us p95=8.30us p99=14.70us mean=8.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_shm_ring  p50=25.83us p95=28.52us p99=38.73us mean=22.52us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=1/3 n=2000 broker_uds       p50=38.89us p95=49.12us p99=58.24us mean=40.09us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 direct           p50=8.16us p95=8.25us p99=14.86us mean=8.31us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_shm_ring  p50=18.27us p95=28.06us p99=36.33us mean=21.25us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=2/3 n=2000 broker_uds       p50=38.79us p95=46.32us p99=57.44us mean=39.65us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 direct           p50=8.15us p95=8.23us p99=14.54us mean=8.29us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_shm_ring  p50=16.10us p95=27.96us p99=35.98us mean=19.52us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) round=3/3 n=2000 broker_uds       p50=39.16us p95=49.17us p99=57.30us mean=40.43us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary direct           median_p50=8.16us p50_spread=8.15..8.16us median_p95=8.25us median_p99=14.70us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_shm_ring  median_p50=18.27us p50_spread=16.10..25.83us median_p95=28.06us median_p99=36.33us delta_vs_direct=+10.11us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,4B) summary broker_uds       median_p50=38.89us p50_spread=38.79..39.16us median_p95=49.12us median_p99=57.44us delta_vs_direct=+30.73us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 direct           p50=2.30us p95=2.44us p99=2.45us mean=2.36us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_shm_ring  p50=2.67us p95=2.88us p99=3.38us mean=2.74us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=1/3 n=2000 broker_uds       p50=31.85us p95=39.98us p99=50.83us mean=32.94us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 direct           p50=2.30us p95=2.91us p99=3.48us mean=2.42us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_shm_ring  p50=2.66us p95=2.81us p99=3.75us mean=2.77us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=2/3 n=2000 broker_uds       p50=31.95us p95=42.62us p99=52.03us mean=34.10us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 direct           p50=2.30us p95=2.36us p99=2.43us mean=2.34us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_shm_ring  p50=2.67us p95=2.77us p99=2.96us mean=2.71us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) round=3/3 n=2000 broker_uds       p50=31.57us p95=39.83us p99=48.97us mean=32.56us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary direct           median_p50=2.30us p50_spread=2.30..2.30us median_p95=2.44us median_p99=2.45us delta_vs_direct=+0.00us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_shm_ring  median_p50=2.67us p50_spread=2.66..2.67us median_p95=2.81us median_p99=3.38us delta_vs_direct=+0.37us
  hop RM_CONTROL(NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,1032B) summary broker_uds       median_p50=31.85us p50_spread=31.57..31.95us median_p95=39.98us median_p99=50.83us delta_vs_direct=+29.55us
  RESULT q2 rm hop: ok

native_gpu_probe: done, 0 probe(s) reported errors
exit=0
load_after: 6.64
```

</details>

## A count of running ioctls on the ring's path (`CommitActive` waits for the old epoch, issue 2332)

`CommitActive` now waits for the ioctls of the epoch it fences before it grants the new ring, so a worker counts
every ioctl it executes in `WorkerHub::gate`: for an ioctl from the ring one compare-and-swap before the call,
retried when it races; for one from the socket one addition under the worker-state mutex; and one subtraction
after either. The questions for a benchmark are what that costs on the ring's ioctl path and where the counter
has to sit.

### Environment & Reproduction

- **Machine:** x86-64 AMD EPYC 7R13, a KVM guest with 32 virtual CPUs (2 threads per core) and 248 GiB of memory,
  Linux `7.0.0-1017-aws`, shared with other work: the 1-minute load average read before each invocation and at
  the end was 6.6 to 8.0 in run 1 and 5.3 to 10.9 in run 2.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`.
- **Benchmark:** `examples/patch_bench` (real `BrokerServer` child, `BrokerClient`, and an executor that makes no
  driver call: it checks the patched fd, follows the relocated pointer in the fd-and-pointer mode and changes one
  word of the payload; 16,000 timed ioctls per cell after 500 warm-up calls per thread). `C` is the number of
  submitting threads; they share one attached client.
- **Sides**, commits of the branch `gpu/broker-commit-waits-for-old-epoch`. They are three commits because the
  alternatives are changes to the broker's source; the benchmark's own source is the same in all three:
  - base, `8198b680`: the failing test only; `src/` as on `main` at `2bab6dd0`, with no count.
  - unpadded, `4e92d132` (`new` in the raw output): the gate is an `AtomicUsize` field of `WorkerHub`, next to
    `has_uds_jobs`, which every worker reads while it spins.
  - padded, `872936b4`: the same gate in a struct aligned to 128 bytes.
- **Commands:** at each commit `cargo build --release -p rvisor-warden-gpuio --example patch_bench`, with
  `target/release/examples/patch_bench` copied aside; then `<copy> --rounds 1` for each side in turn, base first.
  Run 1: base and unpadded, 6 turns. Run 2, with the same two binaries and the third, its first turn 2 minutes
  23 seconds after run 1's first: base, unpadded and padded, 8 turns. No build ran between the invocations of a run. Every invocation exited 0.

### Measured Summary (p50 µs: median, and min–max, across the 8 invocations of run 2)

| Cell | base | unpadded | padded |
|---|---:|---:|---:|
| `ring_fd`, 64 B, C=1 | 0.52 (0.51–1.01) | 0.93 (0.61–1.30) | 0.52 (0.51–0.53) |
| `ring_fd_ptr`, 64 B, C=1 | 0.52 (0.49–0.97) | 0.95 (0.61–1.32) | 0.53 (0.51–0.98) |
| `ring_plain`, 64 B, C=1 | 0.47 (0.45–0.87) | 0.92 (0.59–1.29) | 0.48 (0.45–0.88) |
| `ring_fd`, 64 B, C=8 | 2.16 (1.79–2.72) | 2.46 (2.18–3.13) | 2.17 (1.79–2.28) |
| `ring_fd_ptr`, 64 B, C=8 | 2.09 (1.26–2.73) | 2.50 (2.17–3.18) | 2.17 (2.08–2.27) |
| `ring_plain`, 64 B, C=8 | 1.96 (1.88–2.38) | 2.29 (1.97–2.72) | 1.96 (1.63–2.14) |
| `ring_fd`, 16 KiB, C=1 | 1.06 (1.04–1.59) | 1.17 (1.13–1.69) | 1.07 (1.05–1.59) |
| `ring_fd_ptr`, 16 KiB, C=1 | 1.05 (1.04–1.07) | 1.17 (1.14–1.68) | 1.06 (1.06–1.49) |
| `ring_plain`, 16 KiB, C=1 | 0.45 (0.45–0.92) | 0.62 (0.54–1.20) | 0.48 (0.39–0.99) |
| `ring_fd`, 16 KiB, C=8 | 2.62 (2.59–3.46) | 2.71 (2.62–3.35) | 2.71 (2.65–3.59) |
| `ring_fd_ptr`, 16 KiB, C=8 | 2.59 (1.82–3.46) | 2.76 (2.61–3.30) | 2.70 (2.62–3.66) |
| `ring_plain`, 16 KiB, C=8 | 1.96 (1.91–2.37) | 2.10 (1.20–2.63) | 2.01 (1.92–2.53) |

Run 1 (p50 µs: median, and min–max, across its 6 invocations):

| Cell | base | unpadded |
|---|---:|---:|
| `ring_fd`, 64 B, C=1 | 0.52 (0.52–0.59) | 0.61 (0.58–0.66) |
| `ring_fd_ptr`, 64 B, C=1 | 0.52 (0.50–0.95) | 0.62 (0.59–0.66) |
| `ring_plain`, 64 B, C=1 | 0.48 (0.46–0.80) | 0.60 (0.59–0.65) |
| `ring_fd`, 64 B, C=8 | 2.13 (1.96–2.69) | 2.17 (1.42–2.30) |
| `ring_fd_ptr`, 64 B, C=8 | 2.17 (1.97–2.90) | 2.20 (2.15–2.31) |
| `ring_plain`, 64 B, C=8 | 1.95 (1.87–2.35) | 2.04 (1.96–2.13) |
| `ring_fd`, 16 KiB, C=1 | 1.23 (1.05–1.42) | 1.12 (1.12–1.76) |
| `ring_fd_ptr`, 16 KiB, C=1 | 1.21 (1.04–1.42) | 1.13 (1.12–1.62) |
| `ring_plain`, 16 KiB, C=1 | 0.75 (0.47–0.94) | 0.59 (0.54–1.29) |
| `ring_fd`, 16 KiB, C=8 | 2.84 (2.53–3.55) | 2.71 (2.67–3.75) |
| `ring_fd_ptr`, 16 KiB, C=8 | 2.71 (2.57–3.71) | 2.71 (2.52–3.78) |
| `ring_plain`, 16 KiB, C=8 | 1.92 (1.80–2.39) | 2.08 (1.79–2.61) |

### Decision

**Interim choice: the gate sits on cache lines of its own (padded).** It is interim because, by this
repository's rule for a shared host, a spread wider than the gap decides nothing, and in each of the three 64 B
cells with one submitting thread, where the gap is largest, the unpadded spread is wider than the gap (figures in
the first bullet).

- **At 64 B with one submitting thread** the padded p50 is below the unpadded one in each of the 8 turns of
  run 2, in all three cells. The run-2 medians are 0.52, 0.53 and 0.48 µs padded against 0.93, 0.95 and 0.92 µs
  unpadded (displayed to two places), and the padded medians are within 0.01 µs of base. The ranges of padded
  and unpadded are disjoint for `ring_fd` (0.51–0.53 against 0.61–1.30) and overlap for the other two, where one
  padded invocation read 0.98 and 0.88 µs. The unpadded spread within run 2 (0.69 to 0.71 µs) is wider than the
  gap between the medians as displayed (0.41 to 0.44 µs).
- **Against base**, in both runs the lowest unpadded p50 of each of these cells (0.58 to 0.61 µs) is above the
  base median of that cell (0.47 to 0.52 µs); the unpadded medians are 0.60 to 0.62 µs in run 1. Each side has
  invocations where such a cell reads 0.7 to 1.32 µs (in run 2 two or three of eight for base, none or one of
  eight for padded, four of eight for unpadded), so the ranges of base and unpadded overlap: for `ring_fd` in
  run 2 between 0.61 and 1.01 µs.
- **At 16 KiB with one submitting thread** run 2 has the same order (padded medians 0.01 to 0.03 µs above base,
  unpadded 0.11 to 0.17 µs above base); in run 1 the two `ring_fd` cells of base read about 1.05 µs in three
  invocations and about 1.40 µs in the other three, and the base medians of all three cells are above the
  unpadded ones.
- **With eight submitting threads** the three ranges overlap in every cell of run 2. Taken from the medians as
  displayed, padded is 0.00 to 0.11 µs above base and unpadded 0.09 to 0.41 µs above base. No difference between
  any two sides is shown there.

Between base and padded these numbers decide nothing, and they do not need to: base has the overwrite. The
choice is between padded and unpadded, and padded costs a wrapper struct around the counter. Why the unpadded
gate is slower was not measured; that it shares a cache line with fields the spinning workers read is the
reading of the source that led to the padded variant, not something these runs show.

**Not measured:** a commit. With no ioctl running, its wait takes the worker-state mutex once and does not
sleep, and the commit as a whole takes that mutex three times (fence, wait, activation) and creates the new
ring; with ioctls running it waits for them, for at most `commit_drain_timeout`. Neither was timed, so the
issue's question about the ordinary commit path stays open. Also not measured: arm64, a quiet or bare-metal
host, more than 8 submitting threads, a real driver ioctl, and the two alternatives in one binary. The UDS rows
of the raw output go through the same count; their ranges overlap for all three sides.

*Reopen if:* a quiet host does not show the gap between padded and unpadded, or a host with other cache-line
sizes or a different worker count shows the padded gate costing against base.

<details>
<summary>Raw output of run 1; the lines `files=` are the comparison of the build tree against the commit of the last side, and the hexadecimal lines the first 16 digits of each binary's SHA-256 (click to expand)</summary>

```text
2026-12-02T21:54:42Z
rustc 1.100.0 (0ef1bc386 2026-11-09)
build base exit=0
dcbe188620cfffcd
build new exit=0
0fb801504f2959ed
files=2286 different=0 extra=0
## invocation 1 base 21:55:17Z load 6.56 5.98 5.99
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.48      0.59      0.67     1885460
ring_fd           64    1      0.53      0.67      0.74     1724768
ring_fd_ptr       64    1      0.95      1.19      1.33      972956
uds_plain         64    1     32.26     39.46     49.52       30887
uds_fd            64    1     33.78     42.07     51.32       29255
ring_plain        64    8      1.88      3.78      5.26     3075841
ring_fd           64    8      2.00      3.82      4.93     2975413
ring_fd_ptr       64    8      1.97      3.62      5.16     3113429
uds_plain         64    8     71.75    144.26    196.62      100421
uds_fd            64    8     71.41    140.91    191.91      101191
ring_plain     16384    1      0.85      1.14      1.30     1112365
ring_fd        16384    1      1.40      1.71      1.90      694829
ring_fd_ptr    16384    1      1.38      1.71      1.91      701285
uds_plain      16384    1     34.13     46.63     55.27       28221
uds_fd         16384    1     34.49     45.36     54.11       28025
ring_plain     16384    8      1.80      3.43      4.76     2240213
ring_fd        16384    8      3.00      4.98      6.29     2211252
ring_fd_ptr    16384    8      2.73      4.32      5.02     2702690
uds_plain      16384    8     75.04    155.23    209.56       95903
uds_fd         16384    8     78.08    157.57    211.31       92055
exit=0
## invocation 1 new 21:55:20Z load 6.75 6.03 6.01
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.60      0.76      0.84     1506628
ring_fd           64    1      0.61      0.77      0.84     1495804
ring_fd_ptr       64    1      0.62      0.77      0.83     1484951
uds_plain         64    1     34.28     41.71     50.94       29122
uds_fd            64    1     31.25     39.62     48.11       31466
ring_plain        64    8      2.01      3.99      5.80     2840078
ring_fd           64    8      2.13      4.16      5.73     2776032
ring_fd_ptr       64    8      2.15      4.13      5.63     2732509
uds_plain         64    8     70.12    137.25    190.16      104536
uds_fd            64    8     70.32    138.20    185.04      103598
ring_plain     16384    1      0.60      0.74      0.81     1537253
ring_fd        16384    1      1.12      1.38      1.48      843162
ring_fd_ptr    16384    1      1.13      1.38      1.47      841480
uds_plain      16384    1     36.55     44.44     53.52       26698
uds_fd         16384    1     31.72     41.33     48.65       30635
ring_plain     16384    8      2.11      4.38      6.13     3051973
ring_fd        16384    8      2.67      4.15      5.37     2587748
ring_fd_ptr    16384    8      2.71      4.27      5.48     2592351
uds_plain      16384    8     81.49    165.35    227.42       88540
uds_fd         16384    8     80.04    157.40    213.29       91112
exit=0
## invocation 2 base 21:55:24Z load 6.75 6.03 6.01
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.46      0.58      0.64     1966358
ring_fd           64    1      0.52      0.65      0.71     1763296
ring_fd_ptr       64    1      0.50      0.64      0.70     1811006
uds_plain         64    1     33.55     47.33     56.91       28330
uds_fd            64    1     29.45     38.68     46.31       32623
ring_plain        64    8      1.91      3.81      5.35     3263115
ring_fd           64    8      2.32      4.28      5.59     2759518
ring_fd_ptr       64    8      2.57      4.58      5.83     2490812
uds_plain         64    8     80.23    159.96    218.12       90666
uds_fd            64    8     83.13    165.28    227.80       87598
ring_plain     16384    1      0.87      1.18      1.35     1089367
ring_fd        16384    1      1.42      1.73      1.91      690205
ring_fd_ptr    16384    1      1.39      1.63      2.81      707210
uds_plain      16384    1     32.99     44.92     58.55       29343
uds_fd         16384    1     39.33     68.34     80.25       23156
ring_plain     16384    8      2.32      4.34      5.64     2896637
ring_fd        16384    8      3.41      5.49      6.90     2065184
ring_fd_ptr    16384    8      3.48      5.47      6.70     2065577
uds_plain      16384    8     75.42    153.60    208.71       95854
uds_fd         16384    8     77.12    154.86    213.16       93792
exit=0
## invocation 2 new 21:55:27Z load 7.98 6.30 6.10
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.63      0.79      0.87     1441198
ring_fd           64    1      0.65      0.81      0.90     1413621
ring_fd_ptr       64    1      0.66      0.81      0.88     1409358
uds_plain         64    1     29.22     39.16     46.11       33045
uds_fd            64    1     32.30     41.08     50.02       30542
ring_plain        64    8      2.04      3.63      4.66     3316317
ring_fd           64    8      2.21      3.84      5.05     2899709
ring_fd_ptr       64    8      2.20      4.25      5.58     2758177
uds_plain         64    8     70.79    139.04    188.40      103113
uds_fd            64    8     74.58    153.41    212.07       96038
ring_plain     16384    1      0.54      0.69      0.74     1700747
ring_fd        16384    1      1.12      1.36      1.44      858557
ring_fd_ptr    16384    1      1.12      1.35      1.43      861708
uds_plain      16384    1     33.29     40.98     50.02       30067
uds_fd         16384    1     31.10     42.97     51.87       30663
ring_plain     16384    8      2.12      4.27      5.83     3023088
ring_fd        16384    8      2.76      4.35      5.48     2557216
ring_fd_ptr    16384    8      2.52      4.01      5.05     2576621
uds_plain      16384    8     79.55    159.71    217.39       91801
uds_fd         16384    8     88.31    174.49    234.63       82524
exit=0
## invocation 3 base 21:55:30Z load 7.98 6.30 6.10
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.80      1.06      1.25     1155233
ring_fd           64    1      0.59      0.96      1.14     1471777
ring_fd_ptr       64    1      0.53      0.88      1.06     1550961
uds_plain         64    1     40.62     51.67     60.67       24031
uds_fd            64    1     39.12     50.49     59.84       25617
ring_plain        64    8      2.35      4.06      5.26     2942288
ring_fd           64    8      2.69      4.77      5.86     2561461
ring_fd_ptr       64    8      2.90      5.09      6.25     2461879
uds_plain         64    8     81.87    164.87    225.25       88299
uds_fd            64    8     79.71    158.82    215.83       91109
ring_plain     16384    1      0.65      0.96      1.15     1441397
ring_fd        16384    1      1.42      1.78      1.97      685337
ring_fd_ptr    16384    1      1.42      1.77      1.98      683508
uds_plain      16384    1     34.96     48.98     59.50       27520
uds_fd         16384    1     38.09     50.95     62.53       25573
ring_plain     16384    8      2.39      4.29      5.77     2838878
ring_fd        16384    8      3.55      5.81      7.26     1775513
ring_fd_ptr    16384    8      3.71      5.97      7.21     1954325
uds_plain      16384    8     78.15    160.42    216.29       91884
uds_fd         16384    8     80.14    161.08    221.69       90023
exit=0
## invocation 3 new 21:55:34Z load 7.66 6.26 6.09
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.65      0.80      0.88     1421663
ring_fd           64    1      0.66      0.81      0.89     1406863
ring_fd_ptr       64    1      0.66      0.82      0.91     1390727
uds_plain         64    1     29.87     40.83     48.75       31900
uds_fd            64    1     30.19     39.25     47.37       32331
ring_plain        64    8      2.10      4.17      5.59     3124233
ring_fd           64    8      2.26      4.42      5.96     2875000
ring_fd_ptr       64    8      2.25      4.45      5.96     2904736
uds_plain         64    8     70.82    138.46    189.09      102685
uds_fd            64    8     70.63    138.71    185.92      103461
ring_plain     16384    1      0.59      0.73      0.81     1574992
ring_fd        16384    1      1.12      1.38      1.49      835419
ring_fd_ptr    16384    1      1.13      1.38      1.48      832947
uds_plain      16384    1     34.23     41.59     50.70       29247
uds_fd         16384    1     34.38     42.84     52.47       28559
ring_plain     16384    8      2.06      4.23      5.97     3104146
ring_fd        16384    8      2.71      4.32      5.41     2604166
ring_fd_ptr    16384    8      2.58      4.09      5.19     2142964
uds_plain      16384    8     80.46    164.49    217.33       90023
uds_fd         16384    8     77.59    156.33    212.03       93733
exit=0
## invocation 4 base 21:55:37Z load 7.85 6.32 6.11
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.52      0.60      0.68     1746739
ring_fd           64    1      0.52      0.64      0.70     1765378
ring_fd_ptr       64    1      0.52      0.64      0.70     1763545
uds_plain         64    1     29.98     38.67     46.86       32518
uds_fd            64    1     35.80     43.78     51.82       27445
ring_plain        64    8      2.03      4.32      5.93     3106158
ring_fd           64    8      2.10      4.17      5.43     3100476
ring_fd_ptr       64    8      2.14      4.34      5.86     2995742
uds_plain         64    8     69.90    139.75    194.12      103796
uds_fd            64    8     70.22    138.59    190.63      103837
ring_plain     16384    1      0.94      1.08      1.25     1040446
ring_fd        16384    1      1.07      1.32      1.42      885559
ring_fd_ptr    16384    1      1.05      1.31      1.40      898273
uds_plain      16384    1     32.59     40.37     50.17       30831
uds_fd         16384    1     33.22     41.30     51.23       29882
ring_plain     16384    8      1.93      3.83      5.18     3268186
ring_fd        16384    8      2.68      4.38      5.60     2574986
ring_fd_ptr    16384    8      2.57      3.95      4.96     2744691
uds_plain      16384    8     84.65    169.20    228.44       85885
uds_fd         16384    8     85.26    171.34    228.93       84915
exit=0
## invocation 4 new 21:55:40Z load 7.85 6.32 6.11
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.59      0.73      0.82     1532674
ring_fd           64    1      0.58      0.75      0.84     1547413
ring_fd_ptr       64    1      0.59      0.74      0.81     1546097
uds_plain         64    1     36.31     44.31     53.22       27255
uds_fd            64    1     28.81     36.49     44.64       33953
ring_plain        64    8      2.05      4.04      5.59     2991917
ring_fd           64    8      2.30      4.41      5.84     2911168
ring_fd_ptr       64    8      2.31      4.38      5.79     2735321
uds_plain         64    8     70.87    140.14    188.97      102189
uds_fd            64    8     69.90    136.81    186.22      103610
ring_plain     16384    1      0.60      0.75      0.82     1536901
ring_fd        16384    1      1.13      1.38      1.47      839604
ring_fd_ptr    16384    1      1.14      1.38      1.47      836637
uds_plain      16384    1     34.05     41.59     50.71       29174
uds_fd         16384    1     29.50     37.32     45.33       33014
ring_plain     16384    8      1.79      3.25      4.47     3034049
ring_fd        16384    8      2.70      4.29      5.50     2600517
ring_fd_ptr    16384    8      2.70      4.30      5.33     2613336
uds_plain      16384    8     82.38    163.30    217.48       88195
uds_fd         16384    8     72.75    147.84    207.34       98920
exit=0
## invocation 5 base 21:55:43Z load 7.62 6.30 6.10
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.48      0.59      0.67     1822230
ring_fd           64    1      0.52      0.65      0.71     1756856
ring_fd_ptr       64    1      0.52      0.64      0.70     1770951
uds_plain         64    1     32.37     38.72     48.34       30912
uds_fd            64    1     32.60     40.71     49.79       30623
ring_plain        64    8      1.87      3.33      4.48     3600725
ring_fd           64    8      1.96      3.88      5.55     2654553
ring_fd_ptr       64    8      2.12      4.16      5.51     2874266
uds_plain         64    8     70.79    138.75    187.39      103448
uds_fd            64    8     69.81    136.95    187.51      104204
ring_plain     16384    1      0.48      0.57      0.63     1879606
ring_fd        16384    1      1.05      1.26      1.36      906203
ring_fd_ptr    16384    1      1.04      1.24      1.32      925377
uds_plain      16384    1     32.25     40.66     49.73       30658
uds_fd         16384    1     34.69     43.43     52.61       28300
ring_plain     16384    8      1.92      3.76      5.13     3331571
ring_fd        16384    8      2.60      4.23      5.57     2430989
ring_fd_ptr    16384    8      2.63      4.34      5.47     2630981
uds_plain      16384    8     79.95    161.39    217.35       90732
uds_fd         16384    8     73.39    146.23    199.75       98864
exit=0
## invocation 5 new 21:55:46Z load 7.81 6.36 6.12
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.60      0.76      0.83     1508915
ring_fd           64    1      0.61      0.76      0.83     1512860
ring_fd_ptr       64    1      0.62      0.77      0.84     1489279
uds_plain         64    1     29.88     40.66     47.92       31908
uds_fd            64    1     39.68     51.57     59.75       24140
ring_plain        64    8      2.13      4.10      5.43     3108995
ring_fd           64    8      1.42      2.38      2.97     4712002
ring_fd_ptr       64    8      2.20      4.04      5.36     3031853
uds_plain         64    8     72.62    144.42    199.32       99573
uds_fd            64    8     71.95    144.27    193.51      101125
ring_plain     16384    1      0.54      0.69      0.76     1675832
ring_fd        16384    1      1.16      1.37      1.46      833477
ring_fd_ptr    16384    1      1.16      1.39      1.48      827108
uds_plain      16384    1     33.19     40.58     49.99       29754
uds_fd         16384    1     33.85     42.54     52.24       29057
ring_plain     16384    8      1.95      3.42      4.50     3463889
ring_fd        16384    8      2.67      4.09      5.01     2682854
ring_fd_ptr    16384    8      3.34      5.21      6.48     2148783
uds_plain      16384    8     78.93    158.29    212.16       92091
uds_fd         16384    8     84.78    170.19    224.29       85250
exit=0
## invocation 6 base 21:55:50Z load 7.81 6.36 6.12
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.48      0.60      0.66     1861811
ring_fd           64    1      0.52      0.66      0.73     1729070
ring_fd_ptr       64    1      0.52      0.65      0.72     1764334
uds_plain         64    1     33.86     42.24     51.42       29077
uds_fd            64    1     33.07     41.08     50.17       29844
ring_plain        64    8      1.99      4.12      5.58     2993686
ring_fd           64    8      2.17      4.26      5.94     2796816
ring_fd_ptr       64    8      2.19      4.40      5.89     3009815
uds_plain         64    8     69.91    136.78    187.35      104307
uds_fd            64    8     69.78    139.35    190.47      103573
ring_plain     16384    1      0.47      0.57      0.63     1949932
ring_fd        16384    1      1.05      1.26      1.35      907323
ring_fd_ptr    16384    1      1.04      1.24      1.32      919423
uds_plain      16384    1     33.66     43.68     53.74       28841
uds_fd         16384    1     32.06     41.04     49.33       30436
ring_plain     16384    8      1.90      3.61      5.04     3453788
ring_fd        16384    8      2.53      3.96      4.95     2514356
ring_fd_ptr    16384    8      2.68      4.35      5.52     2594213
uds_plain      16384    8     70.02    137.85    186.07      104379
uds_fd         16384    8     75.18    150.91    206.49       96341
exit=0
## invocation 6 new 21:55:53Z load 7.82 6.39 6.13
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.59      0.75      0.83     1531955
ring_fd           64    1      0.60      0.77      0.85     1515481
ring_fd_ptr       64    1      0.60      0.76      0.82     1519705
uds_plain         64    1     28.89     37.45     45.70       33402
uds_fd            64    1     28.78     37.31     44.62       33804
ring_plain        64    8      1.96      3.77      4.99     3034901
ring_fd           64    8      2.14      3.97      5.27     3117148
ring_fd_ptr       64    8      2.16      3.96      5.28     3099797
uds_plain         64    8     79.68    158.86    213.91       91158
uds_fd            64    8     76.52    155.28    206.54       94503
ring_plain     16384    1      1.29      1.65      1.87      754563
ring_fd        16384    1      1.76      2.35      3.40      540139
ring_fd_ptr    16384    1      1.62      2.12      3.32      592671
uds_plain      16384    1     32.55     45.24     56.70       29649
uds_fd         16384    1     50.16     77.05     89.20       19391
ring_plain     16384    8      2.61      4.16      5.28     2763316
ring_fd        16384    8      3.75      5.79      7.10     1919838
ring_fd_ptr    16384    8      3.78      5.78      7.05     1913268
uds_plain      16384    8     82.86    167.31    226.31       87579
uds_fd         16384    8     77.74    160.00    216.13       92537
exit=0
end 2026-12-02T21:55:56Z load 7.44 6.33 6.11
```

</details>

<details>
<summary>Raw output of run 2 (click to expand)</summary>

```text
2026-12-02T21:57:05Z
rustc 1.100.0 (0ef1bc386 2026-11-09)
build base exit=0
dcbe188620cfffcd
build new exit=0
0fb801504f2959ed
build padded exit=0
8c7900b2d3ce42b1
files=2286 different=0 extra=0
## invocation 1 base 21:57:40Z load 5.31 5.79 5.93
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.45      0.57      0.64     1985663
ring_fd           64    1      0.51      0.64      0.70     1786120
ring_fd_ptr       64    1      0.49      0.62      0.68     1821788
uds_plain         64    1     30.57     39.60     48.32       31854
uds_fd            64    1     35.69     45.31     54.67       27706
ring_plain        64    8      2.17      3.68      4.65     3129928
ring_fd           64    8      2.62      4.57      5.69     2692723
ring_fd_ptr       64    8      2.03      3.70      4.71     1827216
uds_plain         64    8     73.65    147.54    201.01       98490
uds_fd            64    8     74.56    149.58    199.49       97858
ring_plain     16384    1      0.47      0.59      0.66     1933477
ring_fd        16384    1      1.06      1.35      1.52      881079
ring_fd_ptr    16384    1      1.06      1.36      1.52      884861
uds_plain      16384    1     29.41     38.56     46.94       33162
uds_fd         16384    1     30.83     39.55     48.36       31321
ring_plain     16384    8      1.95      3.99      5.59     3293501
ring_fd        16384    8      2.65      4.38      5.64     2591330
ring_fd_ptr    16384    8      1.82      2.74      3.27     3512288
uds_plain      16384    8     69.65    141.31    194.76      103791
uds_fd         16384    8     72.27    143.51    194.25      100686
exit=0
## invocation 1 new 21:57:43Z load 6.32 6.00 6.00
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      1.18      1.55      1.78      801140
ring_fd           64    1      1.19      1.47      1.62      810782
ring_fd_ptr       64    1      1.23      1.56      1.86      775053
uds_plain         64    1     40.05     54.10     63.05       24486
uds_fd            64    1     43.09     59.97     68.23       22387
ring_plain        64    8      2.44      4.18      5.27     2844489
ring_fd           64    8      2.66      4.48      5.83     2567618
ring_fd_ptr       64    8      2.68      4.44      5.45     2496886
uds_plain         64    8     78.57    158.63    213.87       92643
uds_fd            64    8     74.57    150.96    205.82       96967
ring_plain     16384    1      1.11      1.39      1.55      860644
ring_fd        16384    1      1.66      2.13      3.00      571067
ring_fd_ptr    16384    1      1.68      2.15      3.04      565915
uds_plain      16384    1     33.54     42.78     50.76       28869
uds_fd         16384    1     33.81     43.63     52.14       29117
ring_plain     16384    8      2.49      4.24      5.55     2644094
ring_fd        16384    8      3.35      5.25      6.42     2160175
ring_fd_ptr    16384    8      3.30      5.21      6.31     2155086
uds_plain      16384    8     69.90    138.09    191.40      103786
uds_fd         16384    8     72.57    143.57    193.72      100296
exit=0
## invocation 1 padded 21:57:47Z load 7.42 6.23 6.08
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.49      0.61      0.67     1830058
ring_fd           64    1      0.52      0.66      0.72     1727796
ring_fd_ptr       64    1      0.53      0.66      0.73     1719300
uds_plain         64    1     31.82     39.61     48.64       31449
uds_fd            64    1     29.25     37.20     45.73       33430
ring_plain        64    8      2.02      3.79      5.38     3218626
ring_fd           64    8      2.28      4.54      6.21     2884905
ring_fd_ptr       64    8      2.27      4.10      5.28     3006505
uds_plain         64    8     69.75    138.41    189.97      104145
uds_fd            64    8     72.49    143.55    194.24      100796
ring_plain     16384    1      0.41      0.55      0.63     2142245
ring_fd        16384    1      1.08      1.30      1.38      898774
ring_fd_ptr    16384    1      1.07      1.27      1.36      906734
uds_plain      16384    1     29.34     38.73     47.09       33006
uds_fd         16384    1     34.46     43.36     53.19       28400
ring_plain     16384    8      2.01      4.18      5.76     3183328
ring_fd        16384    8      2.72      4.45      5.62     2564284
ring_fd_ptr    16384    8      2.71      4.43      5.59     2513514
uds_plain      16384    8     73.43    147.29    201.94       99441
uds_fd         16384    8     76.55    152.37    206.96       94663
exit=0
## invocation 2 base 21:57:50Z load 7.42 6.23 6.08
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.45      0.56      0.63     2000852
ring_fd           64    1      1.01      1.20      1.34      938602
ring_fd_ptr       64    1      0.97      1.17      1.30      975241
uds_plain         64    1     33.87     41.57     51.00       29307
uds_fd            64    1     32.50     40.30     50.37       30564
ring_plain        64    8      1.88      3.72      5.11     3445300
ring_fd           64    8      2.10      4.14      5.61     3108516
ring_fd_ptr       64    8      2.04      3.86      5.12     3279580
uds_plain         64    8     70.55    139.30    190.65      103341
uds_fd            64    8     71.25    142.11    194.88      101982
ring_plain     16384    1      0.46      0.57      0.62     2000407
ring_fd        16384    1      1.06      1.28      1.35      894182
ring_fd_ptr    16384    1      1.06      1.27      1.35      902369
uds_plain      16384    1     31.93     39.66     48.53       31356
uds_fd         16384    1     31.33     40.39     49.22       31052
ring_plain     16384    8      1.96      4.19      6.47     2926234
ring_fd        16384    8      2.59      4.25      5.31     2680642
ring_fd_ptr    16384    8      2.60      4.28      5.63     2448177
uds_plain      16384    8     70.09    141.67    196.74      102407
uds_fd         16384    8     71.68    140.67    191.76      101149
exit=0
## invocation 2 new 21:57:53Z load 8.43 6.46 6.15
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.65      0.79      0.86     1415237
ring_fd           64    1      0.66      0.81      0.88     1402179
ring_fd_ptr       64    1      0.65      0.80      0.87     1412134
uds_plain         64    1     30.56     39.51     47.57       31914
uds_fd            64    1     30.23     39.79     47.25       32062
ring_plain        64    8      2.19      4.45      6.15     3023818
ring_fd           64    8      2.24      4.22      5.62     2874812
ring_fd_ptr       64    8      2.17      3.93      5.13     2833226
uds_plain         64    8     70.73    139.13    188.77      102778
uds_fd            64    8     71.15    139.26    190.42      102846
ring_plain     16384    1      0.59      0.74      0.82     1554801
ring_fd        16384    1      1.13      1.40      1.50      833025
ring_fd_ptr    16384    1      1.14      1.40      1.49      830421
uds_plain      16384    1     32.49     39.60     48.24       30709
uds_fd         16384    1     35.52     43.10     52.06       28423
ring_plain     16384    8      1.94      3.64      4.80     3357309
ring_fd        16384    8      2.62      4.27      5.45     2568809
ring_fd_ptr    16384    8      2.70      4.21      5.20     2637416
uds_plain      16384    8     70.17    141.52    194.06      103306
uds_fd         16384    8     71.82    141.19    192.97      101192
exit=0
## invocation 2 padded 21:57:56Z load 8.55 6.52 6.17
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.48      0.61      0.68     1900993
ring_fd           64    1      0.52      0.66      0.73     1717231
ring_fd_ptr       64    1      0.53      0.66      0.72     1708147
uds_plain         64    1     31.57     39.22     47.90       31747
uds_fd            64    1     29.14     37.79     45.94       33441
ring_plain        64    8      1.97      4.10      5.86     3207610
ring_fd           64    8      1.79      3.55      4.96     2272470
ring_fd_ptr       64    8      2.17      4.26      5.71     3038721
uds_plain         64    8     70.43    139.48    186.03      103055
uds_fd            64    8     69.75    138.60    185.38      104479
ring_plain     16384    1      0.48      0.60      0.66     1905903
ring_fd        16384    1      1.05      1.27      1.37      912702
ring_fd_ptr    16384    1      1.06      1.27      1.36      906891
uds_plain      16384    1     33.32     41.20     50.05       29772
uds_fd         16384    1     32.22     41.42     50.30       30339
ring_plain     16384    8      2.07      4.29      6.05     2626648
ring_fd        16384    8      2.74      4.73      6.68     2485470
ring_fd_ptr    16384    8      2.64      4.39      5.63     2626092
uds_plain      16384    8     70.95    137.23    183.81      103446
uds_fd         16384    8     71.64    140.65    192.56      102337
exit=0
## invocation 3 base 21:57:59Z load 8.55 6.52 6.17
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.47      0.57      0.63     1938976
ring_fd           64    1      0.52      0.64      0.69     1744485
ring_fd_ptr       64    1      0.52      0.63      0.69     1763299
uds_plain         64    1     33.82     41.09     49.81       29038
uds_fd            64    1     29.85     37.69     46.30       32520
ring_plain        64    8      1.99      4.14      5.69     3251865
ring_fd           64    8      1.79      3.66      5.15     2724291
ring_fd_ptr       64    8      1.26      2.11      2.68     5416176
uds_plain         64    8     74.43    153.62    206.46       97085
uds_fd            64    8     74.61    150.37    198.57       97226
ring_plain     16384    1      0.45      0.56      0.63     2018257
ring_fd        16384    1      1.05      1.24      1.33      913155
ring_fd_ptr    16384    1      1.05      1.24      1.32      916471
uds_plain      16384    1     33.04     41.31     50.78       29777
uds_fd         16384    1     32.76     42.75     51.40       29872
ring_plain     16384    8      1.91      4.17      6.15     3257406
ring_fd        16384    8      2.60      4.15      5.29     2663390
ring_fd_ptr    16384    8      2.61      4.16      5.25     2675750
uds_plain      16384    8     81.53    162.54    216.19       89259
uds_fd         16384    8     76.96    153.35    204.43       94247
exit=0
## invocation 3 new 21:58:02Z load 8.83 6.61 6.20
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.60      0.74      0.82     1514755
ring_fd           64    1      0.61      0.77      0.85     1508383
ring_fd_ptr       64    1      0.61      0.76      0.84     1513617
uds_plain         64    1     32.48     40.71     49.47       30552
uds_fd            64    1     33.50     44.42     52.46       29310
ring_plain        64    8      1.97      3.85      5.39     2046908
ring_fd           64    8      2.20      4.28      5.73     3026678
ring_fd_ptr       64    8      2.27      4.39      5.87     2920135
uds_plain         64    8     70.53    139.63    188.96      103246
uds_fd            64    8     70.60    140.24    191.69      103282
ring_plain     16384    1      0.63      0.77      0.85     1453996
ring_fd        16384    1      1.14      1.38      1.50      832217
ring_fd_ptr    16384    1      1.14      1.38      1.50      831560
uds_plain      16384    1     29.25     36.86     45.54       33351
uds_fd         16384    1     33.27     41.62     50.44       29743
ring_plain     16384    8      1.20      1.86      2.43     5649215
ring_fd        16384    8      2.71      4.36      5.46     2545388
ring_fd_ptr    16384    8      2.72      4.41      5.72     2432422
uds_plain      16384    8     70.06    136.93    186.85      104706
uds_fd         16384    8     74.02    149.25    207.45       96887
exit=0
## invocation 3 padded 21:58:05Z load 9.40 6.77 6.26
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.45      0.58      0.64     1974630
ring_fd           64    1      0.52      0.65      0.71     1772620
ring_fd_ptr       64    1      0.51      0.65      0.71     1781609
uds_plain         64    1     32.11     38.59     48.18       31323
uds_fd            64    1     35.07     42.27     51.83       28695
ring_plain        64    8      1.96      3.90      5.43     3200060
ring_fd           64    8      2.10      4.09      5.60     2977356
ring_fd_ptr       64    8      2.08      4.01      5.30     2767258
uds_plain         64    8     69.40    136.64    186.16      104821
uds_fd            64    8     75.78    153.59    209.32       95826
ring_plain     16384    1      0.39      0.52      0.59     2247794
ring_fd        16384    1      1.10      1.28      1.35      899924
ring_fd_ptr    16384    1      1.09      1.27      1.34      907288
uds_plain      16384    1     29.24     37.74     46.28       33338
uds_fd         16384    1     29.69     37.04     44.99       32784
ring_plain     16384    8      1.94      4.04      6.17     3239086
ring_fd        16384    8      2.65      4.09      5.06     2657735
ring_fd_ptr    16384    8      2.62      4.05      4.99     2682862
uds_plain      16384    8     73.56    148.49    202.15       98066
uds_fd         16384    8     77.73    153.58    207.34       93717
exit=0
## invocation 4 base 21:58:09Z load 9.40 6.77 6.26
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.48      0.59      0.66     1900244
ring_fd           64    1      0.52      0.66      0.73     1712538
ring_fd_ptr       64    1      0.52      0.65      0.71     1769655
uds_plain         64    1     30.04     39.14     47.33       32166
uds_fd            64    1     29.93     37.64     45.91       32740
ring_plain        64    8      1.91      4.17      6.01     3062569
ring_fd           64    8      2.18      4.39      5.90     2971052
ring_fd_ptr       64    8      2.07      4.17      5.75     3088504
uds_plain         64    8     70.52    141.23    189.97      102894
uds_fd            64    8     71.07    140.61    192.16      102178
ring_plain     16384    1      0.45      0.56      0.61     2010845
ring_fd        16384    1      1.04      1.27      1.35      910258
ring_fd_ptr    16384    1      1.05      1.27      1.37      904199
uds_plain      16384    1     29.65     38.69     46.49       32785
uds_fd         16384    1     30.82     40.47     49.05       31296
ring_plain     16384    8      1.91      4.32      6.24     3159090
ring_fd        16384    8      2.62      4.23      5.44     2640968
ring_fd_ptr    16384    8      2.55      4.10      5.25     2586504
uds_plain      16384    8     82.00    163.38    217.78       88869
uds_fd         16384    8     77.10    146.64    198.62       95556
exit=0
## invocation 4 new 21:58:12Z load 9.21 6.77 6.26
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.59      0.74      0.82     1533116
ring_fd           64    1      0.63      0.82      0.91     1450454
ring_fd_ptr       64    1      0.62      0.77      0.85     1487071
uds_plain         64    1     28.72     36.68     45.23       33823
uds_fd            64    1     30.26     39.68     48.53       32062
ring_plain        64    8      2.05      3.72      5.08     3284245
ring_fd           64    8      2.18      3.82      4.96     3030835
ring_fd_ptr       64    8      2.23      4.37      6.01     2904555
uds_plain         64    8     69.87    140.05    188.59      103594
uds_fd            64    8     70.59    142.35    193.24      102857
ring_plain     16384    1      0.54      0.69      0.76     1670774
ring_fd        16384    1      1.17      1.38      1.46      830965
ring_fd_ptr    16384    1      1.17      1.38      1.46      832667
uds_plain      16384    1     31.08     40.26     48.68       31564
uds_fd         16384    1     33.34     41.11     49.58       29814
ring_plain     16384    8      1.96      4.01      6.00     2704247
ring_fd        16384    8      2.71      4.39      5.60     1508451
ring_fd_ptr    16384    8      2.83      4.56      5.83     2453131
uds_plain      16384    8     76.87    156.54    208.54       94094
uds_fd         16384    8     82.33    163.94    221.34       88175
exit=0
## invocation 4 padded 21:58:15Z load 9.21 6.77 6.26
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.45      0.59      0.66     1955747
ring_fd           64    1      0.52      0.65      0.71     1750361
ring_fd_ptr       64    1      0.52      0.65      0.72     1749018
uds_plain         64    1     32.05     40.35     49.09       30982
uds_fd            64    1     32.48     39.51     48.64       30713
ring_plain        64    8      1.94      3.50      4.56     3358543
ring_fd           64    8      2.17      4.13      5.58     3038859
ring_fd_ptr       64    8      2.10      3.88      5.02     3207514
uds_plain         64    8     70.30    135.82    185.72      104318
uds_fd            64    8     69.66    136.72    184.10      104449
ring_plain     16384    1      0.49      0.62      0.69     1888682
ring_fd        16384    1      1.05      1.28      1.40      898580
ring_fd_ptr    16384    1      1.06      1.28      1.38      902242
uds_plain      16384    1     32.11     39.81     48.20       31028
uds_fd         16384    1     33.90     42.10     51.52       28962
ring_plain     16384    8      1.92      3.98      6.27     3086634
ring_fd        16384    8      2.69      4.42      5.61     2587729
ring_fd_ptr    16384    8      2.72      4.51      5.72     2556642
uds_plain      16384    8     69.72    138.74    189.64      104394
uds_fd         16384    8     71.04    139.03    190.10      102688
exit=0
## invocation 5 base 21:58:18Z load 9.19 6.81 6.28
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.47      0.59      0.65     1936305
ring_fd           64    1      0.52      0.65      0.71     1750648
ring_fd_ptr       64    1      0.52      0.64      0.70     1761478
uds_plain         64    1     28.47     36.44     43.96       34399
uds_fd            64    1     31.90     38.25     48.40       31516
ring_plain        64    8      1.91      3.64      5.07     3378657
ring_fd           64    8      2.13      4.13      5.57     3131551
ring_fd_ptr       64    8      2.11      4.15      5.53     3095244
uds_plain         64    8     71.77    143.76    200.24      101314
uds_fd            64    8     70.96    140.85    192.66      102633
ring_plain     16384    1      0.45      0.56      0.63     2007344
ring_fd        16384    1      1.06      1.28      1.36      890502
ring_fd_ptr    16384    1      1.04      1.26      1.34      908468
uds_plain      16384    1     33.44     41.80     51.14       29721
uds_fd         16384    1     34.52     41.89     51.53       28773
ring_plain     16384    8      1.91      4.08      6.19     2835818
ring_fd        16384    8      2.60      4.31      5.47     2663962
ring_fd_ptr    16384    8      2.59      4.13      5.25     2715160
uds_plain      16384    8     80.41    154.53    204.03       91908
uds_fd         16384    8     74.39    144.22    193.12       98712
exit=0
## invocation 5 new 21:58:21Z load 10.06 7.03 6.35
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      1.29      1.74      2.01      736240
ring_fd           64    1      1.24      1.56      1.87      771054
ring_fd_ptr       64    1      1.25      1.55      1.86      770924
uds_plain         64    1     40.26     59.23     70.09       23973
uds_fd            64    1     33.46     44.31     52.28       29119
ring_plain        64    8      2.47      3.99      5.08     2778345
ring_fd           64    8      2.89      4.89      6.16     2479497
ring_fd_ptr       64    8      2.99      4.87      6.04     2397985
uds_plain         64    8     69.98    137.74    189.00      104147
uds_fd            64    8     70.66    136.86    183.63      103845
ring_plain     16384    1      0.61      0.75      0.83     1516884
ring_fd        16384    1      1.17      1.39      1.48      813866
ring_fd_ptr    16384    1      1.17      1.39      1.50      817020
uds_plain      16384    1     28.98     37.10     45.75       33695
uds_fd         16384    1     33.27     39.53     49.51       30117
ring_plain     16384    8      2.09      4.37      6.32     2960728
ring_fd        16384    8      2.65      4.16      5.37     2240777
ring_fd_ptr    16384    8      2.61      4.09      5.22     2086195
uds_plain      16384    8     73.16    148.81    203.23       98820
uds_fd         16384    8     75.95    153.48    212.36       94891
exit=0
## invocation 5 padded 21:58:24Z load 10.06 7.03 6.35
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.48      0.60      0.67     1890705
ring_fd           64    1      0.52      0.65      0.72     1773201
ring_fd_ptr       64    1      0.52      0.65      0.71     1769583
uds_plain         64    1     32.18     40.84     50.20       30808
uds_fd            64    1     30.68     39.52     47.53       31926
ring_plain        64    8      1.97      3.95      5.29     3253941
ring_fd           64    8      2.18      4.27      5.51     3072166
ring_fd_ptr       64    8      2.17      4.34      5.65     2822371
uds_plain         64    8     71.15    140.75    190.40      102985
uds_fd            64    8     69.73    136.38    187.34      104308
ring_plain     16384    1      0.48      0.60      0.66     1902212
ring_fd        16384    1      1.06      1.27      1.37      900405
ring_fd_ptr    16384    1      1.06      1.25      1.36      907274
uds_plain      16384    1     29.98     37.37     47.03       33103
uds_fd         16384    1     34.30     43.05     52.05       28615
ring_plain     16384    8      2.19      4.40      6.18     3040113
ring_fd        16384    8      2.71      4.46      5.66     2588358
ring_fd_ptr    16384    8      2.69      4.40      5.49     2564248
uds_plain      16384    8     73.48    144.44    193.74       99582
uds_fd         16384    8     78.83    157.43    214.84       91480
exit=0
## invocation 6 base 21:58:27Z load 10.54 7.18 6.40
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.46      0.57      0.63     1959606
ring_fd           64    1      0.51      0.63      0.69     1789198
ring_fd_ptr       64    1      0.49      0.62      0.68     1829736
uds_plain         64    1     32.16     39.36     48.27       31009
uds_fd            64    1     31.85     39.96     49.11       31190
ring_plain        64    8      1.92      3.92      5.39     3325048
ring_fd           64    8      2.14      4.25      5.73     3074764
ring_fd_ptr       64    8      2.11      4.12      5.50     2998987
uds_plain         64    8     71.40    141.39    192.84      101989
uds_fd            64    8     70.69    138.94    188.85      103174
ring_plain     16384    1      0.45      0.58      0.63     2001676
ring_fd        16384    1      1.06      1.27      1.35      900607
ring_fd_ptr    16384    1      1.05      1.26      1.35      912023
uds_plain      16384    1     28.95     37.78     45.85       33695
uds_fd         16384    1     36.40     44.21     53.14       27838
ring_plain     16384    8      1.99      4.22      5.97     3164652
ring_fd        16384    8      2.62      4.19      5.25     2678595
ring_fd_ptr    16384    8      2.59      4.19      5.33     2686046
uds_plain      16384    8     79.68    159.01    215.19       91509
uds_fd         16384    8     75.21    153.61    212.36       95802
exit=0
## invocation 6 new 21:58:30Z load 10.54 7.18 6.40
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.63      0.78      0.86     1442025
ring_fd           64    1      0.66      0.80      0.87     1402036
ring_fd_ptr       64    1      0.66      0.80      0.88     1400842
uds_plain         64    1     28.24     35.25     43.18       35256
uds_fd            64    1     32.87     40.75     49.50       29972
ring_plain        64    8      2.10      4.38      6.20     3038150
ring_fd           64    8      2.27      4.36      5.80     2927723
ring_fd_ptr       64    8      2.33      4.63      6.22     2827503
uds_plain         64    8     73.17    146.91    202.16       99378
uds_fd            64    8     70.29    138.42    189.07      103584
ring_plain     16384    1      0.64      0.79      0.88     1440082
ring_fd        16384    1      1.15      1.40      1.51      824626
ring_fd_ptr    16384    1      1.15      1.40      1.50      823307
uds_plain      16384    1     30.84     40.25     48.59       31510
uds_fd         16384    1     37.57     46.19     55.09       25945
ring_plain     16384    8      2.11      4.28      6.01     3018980
ring_fd        16384    8      2.66      4.06      5.06     2556663
ring_fd_ptr    16384    8      2.74      4.47      5.66     2546409
uds_plain      16384    8     77.44    155.61    205.75       93477
uds_fd         16384    8     80.49    159.36    212.35       90433
exit=0
## invocation 6 padded 21:58:33Z load 10.81 7.29 6.44
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.48      0.60      0.68     1878281
ring_fd           64    1      0.53      0.67      0.74     1699221
ring_fd_ptr       64    1      0.53      0.67      0.73     1714976
uds_plain         64    1     29.51     39.02     47.27       32861
uds_fd            64    1     29.17     38.41     46.81       33128
ring_plain        64    8      2.14      4.63      6.64     2987318
ring_fd           64    8      2.10      3.81      5.07     3124781
ring_fd_ptr       64    8      2.17      3.89      5.00     3160938
uds_plain         64    8     70.07    138.97    187.93      103929
uds_fd            64    8     70.47    140.16    191.37      103352
ring_plain     16384    1      0.45      0.58      0.64     1999225
ring_fd        16384    1      1.06      1.28      1.37      897920
ring_fd_ptr    16384    1      1.06      1.28      1.37      896346
uds_plain      16384    1     32.64     41.02     50.16       30273
uds_fd         16384    1     38.75     57.08     71.11       24877
ring_plain     16384    8      2.53      4.33      5.58     2737065
ring_fd        16384    8      3.59      5.73      7.04     1969632
ring_fd_ptr    16384    8      3.66      5.78      7.15     1972899
uds_plain      16384    8     76.79    156.98    212.96       92835
uds_fd         16384    8     86.00    168.67    227.42       84814
exit=0
## invocation 7 base 21:58:37Z load 10.83 7.35 6.47
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.87      1.21      1.43     1068425
ring_fd           64    1      0.75      1.10      1.28     1267875
ring_fd_ptr       64    1      0.76      1.13      1.42     1266758
uds_plain         64    1     41.14     56.54     66.14       23673
uds_fd            64    1     42.77     58.10     65.71       22614
ring_plain        64    8      2.38      4.09      5.46     2773735
ring_fd           64    8      2.72      4.89      6.19     2239278
ring_fd_ptr       64    8      2.73      4.84      6.11     2513522
uds_plain         64    8     80.69    161.97    220.46       90092
uds_fd            64    8     82.00    165.18    221.75       88615
ring_plain     16384    1      0.92      1.11      1.30     1002756
ring_fd        16384    1      1.59      1.85      2.01      601443
ring_fd_ptr    16384    1      1.07      1.30      1.38      886121
uds_plain      16384    1     35.01     43.13     52.26       28250
uds_fd         16384    1     35.09     47.22     55.76       27698
ring_plain     16384    8      2.01      4.33      6.10     3193723
ring_fd        16384    8      2.61      4.28      5.52     2357062
ring_fd_ptr    16384    8      2.63      4.29      5.52     2617971
uds_plain      16384    8     79.10    159.37    218.59       91040
uds_fd         16384    8     87.43    173.00    226.31       83603
exit=0
## invocation 7 new 21:58:40Z load 10.83 7.35 6.47
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      1.18      1.57      1.80      800642
ring_fd           64    1      1.22      1.57      1.77      792426
ring_fd_ptr       64    1      1.24      1.61      1.80      778571
uds_plain         64    1     43.08     61.16     71.14       22353
uds_fd            64    1     42.96     57.31     66.04       22678
ring_plain        64    8      2.72      4.43      5.63     2603762
ring_fd           64    8      3.13      5.09      6.41     2337066
ring_fd_ptr       64    8      3.18      5.07      6.23     2312980
uds_plain         64    8     81.77    167.05    225.41       88096
uds_fd            64    8     82.02    162.08    220.00       88892
ring_plain     16384    1      1.20      1.55      1.77      798213
ring_fd        16384    1      1.67      2.17      2.39      567033
ring_fd_ptr    16384    1      1.68      2.19      2.44      563383
uds_plain      16384    1     33.40     44.11     52.26       29237
uds_fd         16384    1     42.67     54.45     64.17       22980
ring_plain     16384    8      2.63      4.40      5.62     2638956
ring_fd        16384    8      3.29      5.14      6.34     2205715
ring_fd_ptr    16384    8      3.16      5.12      6.31     1831760
uds_plain      16384    8     75.34    154.45    207.67       95659
uds_fd         16384    8     86.85    171.76    232.48       83682
exit=0
## invocation 7 padded 21:58:44Z load 10.52 7.35 6.47
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.88      1.20      1.40     1062052
ring_fd           64    1      0.51      0.65      0.71     1781684
ring_fd_ptr       64    1      0.98      1.22      1.36      950481
uds_plain         64    1     33.09     46.29     53.70       29365
uds_fd            64    1     32.70     42.72     51.95       29996
ring_plain        64    8      1.63      2.56      3.16     3718622
ring_fd           64    8      2.19      4.06      5.40     3019265
ring_fd_ptr       64    8      2.25      4.04      5.32     2989428
uds_plain         64    8     75.26    147.18    198.63       97502
uds_fd            64    8     74.32    144.16    196.88       98665
ring_plain     16384    1      0.99      1.19      1.29      986628
ring_fd        16384    1      1.59      1.97      2.28      534902
ring_fd_ptr    16384    1      1.09      1.36      1.50      877106
uds_plain      16384    1     33.09     40.93     50.61       29896
uds_fd         16384    1     33.69     42.15     52.72       29179
ring_plain     16384    8      1.94      4.23      5.95     3041090
ring_fd        16384    8      2.77      4.56      5.77     2485081
ring_fd_ptr    16384    8      2.80      4.66      5.96     2441758
uds_plain      16384    8     78.64    158.50    213.55       92529
uds_fd         16384    8     82.33    166.14    223.39       87825
exit=0
## invocation 8 base 21:58:47Z load 10.80 7.46 6.51
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.73      1.04      1.32     1234451
ring_fd           64    1      0.91      1.21      1.43     1026915
ring_fd_ptr       64    1      0.91      1.22      1.40     1046210
uds_plain         64    1     38.67     51.27     60.49       25765
uds_fd            64    1     33.84     43.35     52.55       28590
ring_plain        64    8      2.24      4.28      5.65     2970231
ring_fd           64    8      2.67      4.61      5.77     2622627
ring_fd_ptr       64    8      2.50      4.52      5.71     2691668
uds_plain         64    8     79.59    162.18    217.78       90865
uds_fd            64    8     77.39    156.44    209.06       93682
ring_plain     16384    1      0.45      0.56      0.62     1997016
ring_fd        16384    1      1.05      1.27      1.35      898974
ring_fd_ptr    16384    1      1.05      1.25      1.32      907659
uds_plain      16384    1     33.18     47.99     59.83       28786
uds_fd         16384    1     39.23     57.72     68.33       24316
ring_plain     16384    8      2.37      4.34      5.83     2915240
ring_fd        16384    8      3.46      5.49      6.74     2065240
ring_fd_ptr    16384    8      3.46      5.63      6.88     2053220
uds_plain      16384    8     80.33    160.67    214.97       90920
uds_fd         16384    8     80.75    163.30    217.88       89234
exit=0
## invocation 8 new 21:58:51Z load 10.90 7.53 6.54
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      1.24      1.63      1.87      767320
ring_fd           64    1      1.30      1.66      1.89      744242
ring_fd_ptr       64    1      1.32      1.68      1.91      736939
uds_plain         64    1     43.80     58.97     69.04       21951
uds_fd            64    1     44.05     58.16     68.77       22023
ring_plain        64    8      2.39      3.70      4.59     2985424
ring_fd           64    8      2.93      4.54      5.46     2493778
ring_fd_ptr       64    8      2.94      4.52      5.45     2496910
uds_plain         64    8     75.03    152.15    208.03       96315
uds_fd            64    8     74.39    151.57    207.75       97701
ring_plain     16384    1      0.59      0.74      0.81     1549726
ring_fd        16384    1      1.69      2.15      3.95      500620
ring_fd_ptr    16384    1      1.18      1.56      1.72      803399
uds_plain      16384    1     33.08     41.52     51.32       29769
uds_fd         16384    1     34.13     43.79     53.02       28542
ring_plain     16384    8      2.11      4.48      6.38     3020526
ring_fd        16384    8      2.70      4.13      5.24     2500298
ring_fd_ptr    16384    8      2.78      4.55      5.79     2510872
uds_plain      16384    8     69.90    138.36    187.15      104601
uds_fd         16384    8     78.12    150.38    201.34       93931
exit=0
## invocation 8 padded 21:58:54Z load 10.90 7.53 6.54
# round 1
mode           bytes conc    p50_us    p95_us    p99_us   ops_per_s
ring_plain        64    1      0.48      0.60      0.67     1909885
ring_fd           64    1      0.52      0.66      0.72     1722963
ring_fd_ptr       64    1      0.53      0.67      0.72     1707267
uds_plain         64    1     28.67     38.63     45.94       33711
uds_fd            64    1     33.06     40.69     49.93       29914
ring_plain        64    8      1.89      3.80      5.06     3428829
ring_fd           64    8      2.16      4.20      5.49     3083244
ring_fd_ptr       64    8      2.10      4.08      5.41     2802533
uds_plain         64    8     73.41    147.12    201.94       98989
uds_fd            64    8     79.28    162.02    216.75       90171
ring_plain     16384    1      0.82      1.03      1.36     1136865
ring_fd        16384    1      1.45      1.96      3.28      645399
ring_fd_ptr    16384    1      1.49      2.73      3.38      627439
uds_plain      16384    1     32.50     42.43     51.47       30245
uds_fd         16384    1     37.19     50.52     58.71       26084
ring_plain     16384    8      2.01      4.14      5.66     3174373
ring_fd        16384    8      2.68      4.21      5.09     2668936
ring_fd_ptr    16384    8      2.67      4.23      5.21     2640692
uds_plain      16384    8     79.88    158.05    208.88       91373
uds_fd         16384    8     73.25    143.57    191.59      100032
exit=0
end 2026-12-02T21:58:58Z load 10.50 7.51 6.54
```

</details>

## `CommitActive` latency while the old epoch's ioctls finish (`commit_bench`, issue 2332)

`CommitActive` waits for the running ioctls of the epoch it fences, up to `commit_drain_timeout`, and rejects the
queued ones. This record says how long the standby's call takes on that path. It measures one mechanism; no
alternative ran beside it, and nothing is chosen from it.

### Environment & Reproduction

- **Machine:** x86-64 AMD EPYC 7R13, a KVM guest with 32 virtual CPUs (2 threads per core) and 248 GiB of memory,
  Linux `7.0.0-1017-aws`, shared with other work: the 1-minute load average was 8.46 before invocation 1 and
  7.75 before invocation 2. No build or test of the author's ran during either.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`. The ring's spin settings were
  the defaults (`RVISOR_GPUIO_SPIN_NS` and `RVISOR_GPUIO_SPIN` unset).
- **Commit:** `f5253c406` (its tree, copied to the machine and compared file by file).
- **Benchmark:** `examples/commit_bench`: a `BrokerServer` in the benchmark's process with 8 workers and an
  executor that makes no driver call, an active and a standby `BrokerClient`, ioctls submitted through the ring.
  No GPU is involved. Per round: the old active submits K ioctls; `min(K, 8)` of them are in the executor, each
  seen there before the round goes on, and the rest are queued in the ring; the executors are released and each
  sleeps D; the standby calls `commit_active`. The timed interval is that call, from just before it to just
  after it returns: the control socket round trip and, when the commit succeeds, the transfer and mapping of
  the new ring. A commit that times out returns before there is a new ring.
  `executor_remaining` is the time from the same start to the last executor's clock reading, taken after its
  sleep and before it returns to the broker. 8 rounds per case. The drain timeout is the 2 s default except in
  the timeout case, which runs on a second broker with 200 ms.
- **Command**, twice, one after the other (04:47:16 and 04:47:27 UTC, 3 December 2026). Both exited 0.

```sh
cargo run --release -p rvisor-warden-gpuio --example commit_bench -- --raw
```

### Measured Summary (µs, rounded once from the raw value, half up)

`p50` columns are the benchmark's own lines, one per invocation. The ranges are over the 16 rounds of both
invocations, the last column per round (that round's commit latency less that round's `executor_remaining`).

| case | running | queued, rejected | commit p50, run 1 | run 2 | commit min–max | `executor_remaining` p50, run 1 | run 2 | commit less remaining, min–max |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| idle | 0 | 0 | 106 | 147 | 92–186 | | | |
| K=1, D=1 ms | 1 | 0 | 1,196 | 1,213 | 1,171–1,274 | 1,073 | 1,076 | 100–202 |
| K=1, D=10 ms | 1 | 0 | 10,253 | 10,257 | 10,209–10,387 | 10,079 | 10,082 | 119–303 |
| K=1, D=100 ms | 1 | 0 | 100,257 | 100,295 | 100,239–100,355 | 100,081 | 100,085 | 165–259 |
| K=8, D=1 ms | 8 | 0 | 1,506 | 1,508 | 1,202–1,581 | 1,085 | 1,081 | 121–505 |
| K=8, D=10 ms | 8 | 0 | 10,613 | 10,554 | 10,212–10,800 | 10,093 | 10,086 | 120–680 |
| K=8, D=100 ms | 8 | 0 | 100,593 | 100,689 | 100,277–101,020 | 100,101 | 100,112 | 155–910 |
| K=16, D=1 ms | 8 | 8 | 1,420 | 1,507 | 1,210–1,849 | 1,082 | 1,085 | 132–760 |
| K=16, D=10 ms | 8 | 8 | 10,739 | 10,459 | 10,243–10,961 | 10,113 | 10,095 | 142–870 |
| K=16, D=100 ms | 8 | 8 | 100,524 | 100,630 | 100,273–101,028 | 100,114 | 100,106 | 172–922 |

- **Drain timeout** (`commit_drain_timeout` 200 ms, one running ioctl that sleeps 1 s): `CommitActive` returned
  `CommitDrainTimeout` after 200,154 to 200,236 µs over the 16 rounds (p50 200,208 and 200,163). The same
  standby's retry, made after the old ioctl had returned, took 169 to 376 µs (p50 207 and 328).
- **Queued ioctls** (K=16): in every round the 8 queued ones returned `NotActive` and the 8 running ones
  completed.

### What it shows, and what it does not

- An idle commit took 92 to 186 µs.
- In the rounds of the loaded cases, each a successful commit, the commit returned 100 to 922 µs after the last
  executor's clock reading at the end of its sleep: 100 to 303 µs in the rounds with 1 running ioctl, 120 to
  922 µs in the rounds with 8. That interval also holds the executor's return to the broker and the
  broker's release of its count of running ioctls, which the benchmark does not time separately. The ranges overlap and 16 rounds
  per case on a shared machine do not separate them, so no cost per running ioctl and no dependence of this
  difference on D is claimed. The commit's whole latency follows D, as the table shows.
- The 16 calls that timed out returned 154 to 236 µs after the 200 ms configured for them. That is what
  these calls took, not a tolerance the broker guarantees. Every other case ran under the 2 s default without
  reaching it; an expiry at 2 s was not run.
- The benchmark does not observe the broker's own count at the fence. What it checks is that every executor's
  clock reading is at or after the standby's start and that every ioctl returned what its place predicts. A
  round whose ioctls ended after that start and before the request reached the broker can therefore pass as
  a loaded round; a round with any executor's reading before that start stops the run.
- An earlier sitting, two invocations at 04:26 UTC the same day (load 15.27 and 12.47) on the benchmark as it
  was before review, which differs from this commit in the default K above 32 workers and in the self-test
  only, gave: idle 104 to 173 µs; commit less remaining 98 to 837 µs (100 to 385 with 1 running ioctl, 98 to
  837 with 8); timed-out calls 169 to 243 µs after the 200 ms. Its raw output is not in this file.
- Not measured: a real driver call in the executor, ioctls submitted over the socket instead of the ring,
  more than 8 rounds per case (the `p95` and `p99` the benchmark prints are its
  maximum), another machine, arm64. Not reported: any worker count but 8 (one round per case ran once with
  33 workers, and the self-test runs 2). Two invocations one after the other describe one short window on
  one loaded machine.

<details>
<summary>Raw output, invocation 1 (3 December 2026, 04:47:16 UTC, exit 0)</summary>

```text
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/examples/commit_bench --raw`
# idle workers=8 k=0 d_ms=0 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=2 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=3 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=4 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=5 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=6 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=7 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=8 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
commit_ok raw_us 139.763 145.964 105.313 91.632 106.363 106.032 101.423 106.732
commit_ok d_ms=0 count=8 min_us=91.632 p50_us=106.363 p95_us=145.964 p99_us=145.964 max_us=145.964
executor_remaining count=0
last_old_return count=0
# loaded workers=8 k=1 d_ms=1 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1109.618
round=2 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1114.737
round=3 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1105.038
round=4 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1105.758
round=5 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1108.408
round=6 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1107.048
round=7 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1102.958
round=8 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1111.588
commit_ok raw_us 1197.510 1206.370 1172.659 1196.170 1184.380 1183.510 1170.729 1202.750
commit_ok d_ms=1 count=8 min_us=1170.729 p50_us=1196.170 p95_us=1206.370 p99_us=1206.370 max_us=1206.370
executor_remaining raw_us 1074.107 1076.836 1071.717 1072.157 1071.997 1072.757 1070.877 1075.317
executor_remaining d_ms=1 count=8 min_us=1070.877 p50_us=1072.757 p95_us=1076.836 p99_us=1076.836 max_us=1076.836
last_old_return raw_us 1109.618 1114.737 1105.038 1105.758 1108.408 1107.048 1102.958 1111.588
last_old_return d_ms=1 count=8 min_us=1102.958 p50_us=1108.408 p95_us=1114.737 p99_us=1114.737 max_us=1114.737
# loaded workers=8 k=1 d_ms=10 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10118.364
round=2 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10128.444
round=3 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10122.603
round=4 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10128.844
round=5 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10137.174
round=6 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10142.644
round=7 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10117.193
round=8 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10125.754
commit_ok raw_us 10254.867 10208.636 10222.646 10256.077 10242.956 10253.427 10225.506 10256.677
commit_ok d_ms=10 count=8 min_us=10208.636 p50_us=10253.427 p95_us=10256.677 p99_us=10256.677 max_us=10256.677
executor_remaining raw_us 10076.153 10089.783 10079.202 10083.393 10077.732 10089.043 10077.532 10074.043
executor_remaining d_ms=10 count=8 min_us=10074.043 p50_us=10079.202 p95_us=10089.783 p99_us=10089.783 max_us=10089.783
last_old_return raw_us 10118.364 10128.444 10122.603 10128.844 10137.174 10142.644 10117.193 10125.754
last_old_return d_ms=10 count=8 min_us=10117.193 p50_us=10128.444 p95_us=10142.644 p99_us=10142.644 max_us=10142.644
# loaded workers=8 k=1 d_ms=100 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100118.810
round=2 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100138.900
round=3 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100124.680
round=4 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100127.450
round=5 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100120.449
round=6 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100127.849
round=7 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100139.230
round=8 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100119.259
commit_ok raw_us 100238.853 100246.662 100276.454 100284.514 100245.812 100253.693 100288.324 100256.703
commit_ok d_ms=100 count=8 min_us=100238.853 p50_us=100256.703 p95_us=100288.324 p99_us=100288.324 max_us=100288.324
executor_remaining raw_us 100074.299 100081.458 100086.269 100083.799 100073.978 100079.718 100080.029 100081.178
executor_remaining d_ms=100 count=8 min_us=100073.978 p50_us=100081.178 p95_us=100086.269 p99_us=100086.269 max_us=100086.269
last_old_return raw_us 100118.810 100138.900 100124.680 100127.450 100120.449 100127.849 100139.230 100119.259
last_old_return d_ms=100 count=8 min_us=100118.810 p50_us=100127.450 p95_us=100139.230 p99_us=100139.230 max_us=100139.230
# loaded workers=8 k=8 d_ms=1 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1117.888
round=2 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1129.818
round=3 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1131.248
round=4 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1137.058
round=5 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1116.227
round=6 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1122.328
round=7 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1144.569
round=8 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1132.769
commit_ok raw_us 1284.722 1536.828 1540.618 1506.338 1222.680 1250.111 1482.838 1512.689
commit_ok d_ms=1 count=8 min_us=1222.680 p50_us=1506.338 p95_us=1540.618 p99_us=1540.618 max_us=1540.618
executor_remaining raw_us 1078.957 1082.577 1084.757 1083.367 1087.697 1086.357 1083.628 1085.838
executor_remaining d_ms=1 count=8 min_us=1078.957 p50_us=1084.757 p95_us=1087.697 p99_us=1087.697 max_us=1087.697
last_old_return raw_us 1117.888 1129.818 1131.248 1137.058 1116.227 1122.328 1144.569 1132.769
last_old_return d_ms=1 count=8 min_us=1116.227 p50_us=1131.248 p95_us=1144.569 p99_us=1144.569 max_us=1144.569
# loaded workers=8 k=8 d_ms=10 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10150.604
round=2 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10135.014
round=3 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10162.745
round=4 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10176.735
round=5 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10145.954
round=6 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10148.834
round=7 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10145.274
round=8 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10136.744
commit_ok raw_us 10235.616 10612.556 10616.477 10539.115 10538.964 10613.515 10577.225 10631.687
commit_ok d_ms=10 count=8 min_us=10235.616 p50_us=10612.556 p95_us=10631.687 p99_us=10631.687 max_us=10631.687
executor_remaining raw_us 10088.422 10086.833 10090.064 10097.913 10096.223 10080.362 10092.923 10101.864
executor_remaining d_ms=10 count=8 min_us=10080.362 p50_us=10092.923 p95_us=10101.864 p99_us=10101.864 max_us=10101.864
last_old_return raw_us 10150.604 10135.014 10162.745 10176.735 10145.954 10148.834 10145.274 10136.744
last_old_return d_ms=10 count=8 min_us=10135.014 p50_us=10148.834 p95_us=10176.735 p99_us=10176.735 max_us=10176.735
# loaded workers=8 k=8 d_ms=100 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100133.350
round=2 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100145.460
round=3 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100136.650
round=4 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100137.250
round=5 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100151.630
round=6 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100183.501
round=7 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100214.052
round=8 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100221.982
commit_ok raw_us 100624.483 100593.282 100286.354 100438.628 100276.633 100783.826 100865.328 100440.298
commit_ok d_ms=100 count=8 min_us=100276.633 p50_us=100593.282 p95_us=100865.328 p99_us=100865.328 max_us=100865.328
executor_remaining raw_us 100090.529 100100.969 100089.109 100088.729 100100.949 100117.769 100105.800 100089.459
executor_remaining d_ms=100 count=8 min_us=100088.729 p50_us=100100.949 p95_us=100117.769 p99_us=100117.769 max_us=100117.769
last_old_return raw_us 100133.350 100145.460 100136.650 100137.250 100151.630 100183.501 100214.052 100221.982
last_old_return d_ms=100 count=8 min_us=100133.350 p50_us=100151.630 p95_us=100221.982 p99_us=100221.982 max_us=100221.982
# loaded workers=8 k=16 d_ms=1 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1108.477
round=2 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1137.329
round=3 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1114.258
round=4 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1123.908
round=5 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1119.758
round=6 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1141.968
round=7 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1114.948
round=8 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1119.137
commit_ok raw_us 1525.588 1443.957 1210.190 1333.183 1420.016 1347.533 1492.928 1317.622
commit_ok d_ms=1 count=8 min_us=1210.190 p50_us=1420.016 p95_us=1525.588 p99_us=1525.588 max_us=1525.588
executor_remaining raw_us 1075.376 1096.938 1077.787 1083.967 1071.967 1099.577 1077.427 1082.087
executor_remaining d_ms=1 count=8 min_us=1071.967 p50_us=1082.087 p95_us=1099.577 p99_us=1099.577 max_us=1099.577
last_old_return raw_us 1108.477 1137.329 1114.258 1123.908 1119.758 1141.968 1114.948 1119.137
last_old_return d_ms=1 count=8 min_us=1108.477 p50_us=1119.758 p95_us=1141.968 p99_us=1141.968 max_us=1141.968
# loaded workers=8 k=16 d_ms=10 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10193.245
round=2 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10185.755
round=3 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10187.755
round=4 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10224.486
round=5 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10163.425
round=6 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10259.598
round=7 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10213.596
round=8 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10193.576
commit_ok raw_us 10833.951 10841.032 10382.070 10640.327 10537.534 10728.459 10738.949 10895.893
commit_ok d_ms=10 count=8 min_us=10382.070 p50_us=10738.949 p95_us=10895.893 p99_us=10895.893 max_us=10895.893
executor_remaining raw_us 10096.313 10086.803 10101.413 10123.364 10112.733 10140.595 10101.573 10113.804
executor_remaining d_ms=10 count=8 min_us=10086.803 p50_us=10112.733 p95_us=10140.595 p99_us=10140.595 max_us=10140.595
last_old_return raw_us 10193.245 10185.755 10187.755 10224.486 10163.425 10259.598 10213.596 10193.576
last_old_return d_ms=10 count=8 min_us=10163.425 p50_us=10193.576 p95_us=10259.598 p99_us=10259.598 max_us=10259.598
# loaded workers=8 k=16 d_ms=100 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100162.181
round=2 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100194.872
round=3 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100125.760
round=4 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100244.843
round=5 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100226.522
round=6 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100204.591
round=7 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100155.850
round=8 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100147.201
commit_ok raw_us 100527.670 100426.997 100273.394 101027.852 100440.808 100792.816 100311.564 100524.470
commit_ok d_ms=100 count=8 min_us=100273.394 p50_us=100524.470 p95_us=101027.852 p99_us=101027.852 max_us=101027.852
executor_remaining raw_us 100106.599 100120.770 100087.099 100123.190 100132.090 100114.309 100110.719 100088.729
executor_remaining d_ms=100 count=8 min_us=100087.099 p50_us=100114.309 p95_us=100132.090 p99_us=100132.090 max_us=100132.090
last_old_return raw_us 100162.181 100194.872 100125.760 100244.843 100226.522 100204.591 100155.850 100147.201
last_old_return d_ms=100 count=8 min_us=100125.760 p50_us=100194.872 p95_us=100244.843 p99_us=100244.843 max_us=100244.843
# timeout workers=8 k=1 d_ms=1000 drain_timeout_ms=200 ioctl_path=ring
round=1 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000165.991
round=2 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000142.561
round=3 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000166.921
round=4 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000153.391
round=5 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000150.560
round=6 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000149.591
round=7 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000163.051
round=8 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000161.941
commit_CommitDrainTimeout raw_us 200236.460 200203.169 200201.408 200200.569 200223.359 200176.338 200223.619 200207.659
commit_CommitDrainTimeout d_ms=1000 count=8 min_us=200176.338 p50_us=200207.659 p95_us=200236.460 p99_us=200236.460 max_us=200236.460
retry_ok raw_us 227.955 168.815 241.956 207.496 189.445 223.386 187.135 189.845
retry_ok d_ms=0 count=8 min_us=168.815 p50_us=207.496 p95_us=241.956 p99_us=241.956 max_us=241.956
executor_remaining raw_us 1000083.889 1000077.119 1000101.659 1000086.949 1000087.599 1000089.229 1000100.940 1000088.729
executor_remaining d_ms=1000 count=8 min_us=1000077.119 p50_us=1000088.729 p95_us=1000101.659 p99_us=1000101.659 max_us=1000101.659
last_old_return raw_us 1000165.991 1000142.561 1000166.921 1000153.391 1000150.560 1000149.591 1000163.051 1000161.941
last_old_return d_ms=1000 count=8 min_us=1000142.561 p50_us=1000161.941 p95_us=1000166.921 p99_us=1000166.921 max_us=1000166.921
```

</details>

<details>
<summary>Raw output, invocation 2 (3 December 2026, 04:47:27 UTC, exit 0)</summary>

```text
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/examples/commit_bench --raw`
# idle workers=8 k=0 d_ms=0 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=2 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=3 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=4 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=5 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=6 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=7 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
round=8 running=0 queued_rejected=0 old_by_id=[] last_old_us=n/a
commit_ok raw_us 157.404 146.584 129.983 132.023 185.765 136.504 136.184 166.734
commit_ok d_ms=0 count=8 min_us=129.983 p50_us=146.584 p95_us=185.765 p99_us=185.765 max_us=185.765
executor_remaining count=0
last_old_return count=0
# loaded workers=8 k=1 d_ms=1 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1104.618
round=2 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1119.668
round=3 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1113.118
round=4 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1117.778
round=5 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1110.498
round=6 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1118.938
round=7 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1117.448
round=8 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1113.288
commit_ok raw_us 1206.290 1196.300 1204.841 1213.281 1273.662 1205.690 1213.860 1222.581
commit_ok d_ms=1 count=8 min_us=1196.300 p50_us=1213.281 p95_us=1273.662 p99_us=1273.662 max_us=1273.662
executor_remaining raw_us 1069.887 1070.557 1076.047 1076.427 1071.357 1077.217 1079.257 1076.077
executor_remaining d_ms=1 count=8 min_us=1069.887 p50_us=1076.077 p95_us=1079.257 p99_us=1079.257 max_us=1079.257
last_old_return raw_us 1104.618 1119.668 1113.118 1117.778 1110.498 1118.938 1117.448 1113.288
last_old_return d_ms=1 count=8 min_us=1104.618 p50_us=1117.448 p95_us=1119.668 p99_us=1119.668 max_us=1119.668
# loaded workers=8 k=1 d_ms=10 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10152.914
round=2 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10131.524
round=3 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10125.784
round=4 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10130.264
round=5 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10136.074
round=6 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10133.124
round=7 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10125.174
round=8 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=10121.264
commit_ok raw_us 10386.740 10231.256 10214.966 10287.558 10225.336 10295.079 10256.847 10230.907
commit_ok d_ms=10 count=8 min_us=10214.966 p50_us=10256.847 p95_us=10386.740 p99_us=10386.740 max_us=10386.740
executor_remaining raw_us 10083.973 10083.493 10076.473 10083.733 10082.263 10081.393 10077.843 10077.973
executor_remaining d_ms=10 count=8 min_us=10076.473 p50_us=10082.263 p95_us=10083.973 p99_us=10083.973 max_us=10083.973
last_old_return raw_us 10152.914 10131.524 10125.784 10130.264 10136.074 10133.124 10125.174 10121.264
last_old_return d_ms=10 count=8 min_us=10121.264 p50_us=10131.524 p95_us=10152.914 p99_us=10152.914 max_us=10152.914
# loaded workers=8 k=1 d_ms=100 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100130.860
round=2 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100142.941
round=3 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100121.959
round=4 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100135.060
round=5 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100133.460
round=6 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100136.980
round=7 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100178.891
round=8 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=100132.879
commit_ok raw_us 100295.254 100254.543 100245.582 100320.544 100338.695 100263.873 100355.466 100262.563
commit_ok d_ms=100 count=8 min_us=100245.582 p50_us=100295.254 p95_us=100355.466 p99_us=100355.466 max_us=100355.466
executor_remaining raw_us 100087.279 100082.599 100078.258 100088.179 100081.649 100084.508 100096.509 100084.248
executor_remaining d_ms=100 count=8 min_us=100078.258 p50_us=100084.508 p95_us=100096.509 p99_us=100096.509 max_us=100096.509
last_old_return raw_us 100130.860 100142.941 100121.959 100135.060 100133.460 100136.980 100178.891 100132.879
last_old_return d_ms=100 count=8 min_us=100121.959 p50_us=100135.060 p95_us=100178.891 p99_us=100178.891 max_us=100178.891
# loaded workers=8 k=8 d_ms=1 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1149.419
round=2 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1111.138
round=3 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1125.699
round=4 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1124.869
round=5 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1125.658
round=6 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1149.839
round=7 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1113.498
round=8 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=1128.368
commit_ok raw_us 1470.896 1507.928 1433.036 1516.409 1580.510 1503.198 1201.600 1572.079
commit_ok d_ms=1 count=8 min_us=1201.600 p50_us=1507.928 p95_us=1580.510 p99_us=1580.510 max_us=1580.510
executor_remaining raw_us 1088.037 1078.127 1079.378 1079.578 1075.997 1088.797 1080.987 1093.747
executor_remaining d_ms=1 count=8 min_us=1075.997 p50_us=1080.987 p95_us=1093.747 p99_us=1093.747 max_us=1093.747
last_old_return raw_us 1149.419 1111.138 1125.699 1124.869 1125.658 1149.839 1113.498 1128.368
last_old_return d_ms=1 count=8 min_us=1111.138 p50_us=1125.699 p95_us=1149.839 p99_us=1149.839 max_us=1149.839
# loaded workers=8 k=8 d_ms=10 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10145.295
round=2 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10137.294
round=3 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10119.673
round=4 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10215.646
round=5 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10128.214
round=6 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10128.724
round=7 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10124.273
round=8 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=10128.534
commit_ok raw_us 10554.095 10211.956 10239.726 10800.451 10553.855 10557.624 10480.042 10359.829
commit_ok d_ms=10 count=8 min_us=10211.956 p50_us=10553.855 p95_us=10800.451 p99_us=10800.451 max_us=10800.451
executor_remaining raw_us 10092.764 10092.303 10078.712 10120.944 10082.983 10086.473 10075.602 10081.152
executor_remaining d_ms=10 count=8 min_us=10075.602 p50_us=10086.473 p95_us=10120.944 p99_us=10120.944 max_us=10120.944
last_old_return raw_us 10145.295 10137.294 10119.673 10215.646 10128.214 10128.724 10124.273 10128.534
last_old_return d_ms=10 count=8 min_us=10119.673 p50_us=10128.724 p95_us=10215.646 p99_us=10215.646 max_us=10215.646
# loaded workers=8 k=8 d_ms=100 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100211.372
round=2 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100245.463
round=3 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100203.552
round=4 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100210.652
round=5 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100178.131
round=6 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100173.272
round=7 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100254.702
round=8 running=8 queued_rejected=0 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed] last_old_us=100190.731
commit_ok raw_us 100462.048 100695.324 100303.504 101020.292 100366.125 100655.444 100869.928 100688.864
commit_ok d_ms=100 count=8 min_us=100303.504 p50_us=100688.864 p95_us=101020.292 p99_us=101020.292 max_us=101020.292
executor_remaining raw_us 100122.769 100106.870 100148.061 100110.259 100112.389 100128.590 100104.459 100108.979
executor_remaining d_ms=100 count=8 min_us=100104.459 p50_us=100112.389 p95_us=100148.061 p99_us=100148.061 max_us=100148.061
last_old_return raw_us 100211.372 100245.463 100203.552 100210.652 100178.131 100173.272 100254.702 100190.731
last_old_return d_ms=100 count=8 min_us=100173.272 p50_us=100210.652 p95_us=100254.702 p99_us=100254.702 max_us=100254.702
# loaded workers=8 k=16 d_ms=1 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1117.648
round=2 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1152.089
round=3 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1138.149
round=4 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1119.018
round=5 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1163.849
round=6 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1117.958
round=7 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1123.208
round=8 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=1131.078
commit_ok raw_us 1452.986 1528.418 1506.828 1351.513 1848.716 1549.489 1471.366 1493.557
commit_ok d_ms=1 count=8 min_us=1351.513 p50_us=1506.828 p95_us=1848.716 p99_us=1848.716 max_us=1848.716
executor_remaining raw_us 1082.857 1097.847 1088.728 1078.747 1088.537 1081.667 1085.467 1071.206
executor_remaining d_ms=1 count=8 min_us=1071.206 p50_us=1085.467 p95_us=1097.847 p99_us=1097.847 max_us=1097.847
last_old_return raw_us 1117.648 1152.089 1138.149 1119.018 1163.849 1117.958 1123.208 1131.078
last_old_return d_ms=1 count=8 min_us=1117.648 p50_us=1131.078 p95_us=1163.849 p99_us=1163.849 max_us=1163.849
# loaded workers=8 k=16 d_ms=10 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10161.275
round=2 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10139.354
round=3 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10136.184
round=4 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10144.654
round=5 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10157.574
round=6 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10143.104
round=7 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10129.274
round=8 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=10131.114
commit_ok raw_us 10961.475 10648.757 10572.185 10413.011 10458.672 10242.737 10256.897 10245.977
commit_ok d_ms=10 count=8 min_us=10242.737 p50_us=10458.672 p95_us=10961.475 p99_us=10961.475 max_us=10961.475
executor_remaining raw_us 10091.083 10093.353 10095.013 10097.163 10109.293 10100.803 10094.153 10093.873
executor_remaining d_ms=10 count=8 min_us=10091.083 p50_us=10095.013 p95_us=10109.293 p99_us=10109.293 max_us=10109.293
last_old_return raw_us 10161.275 10139.354 10136.184 10144.654 10157.574 10143.104 10129.274 10131.114
last_old_return d_ms=10 count=8 min_us=10129.274 p50_us=10143.104 p95_us=10161.275 p99_us=10161.275 max_us=10161.275
# loaded workers=8 k=16 d_ms=100 drain_timeout_ms=2000 ioctl_path=ring
round=1 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100147.700
round=2 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100184.101
round=3 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100185.071
round=4 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100168.540
round=5 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100205.202
round=6 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100184.361
round=7 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100180.631
round=8 running=8 queued_rejected=8 old_by_id=[completed,completed,completed,completed,completed,completed,completed,completed,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive,NotActive] last_old_us=100213.272
commit_ok raw_us 100651.093 101028.162 100629.942 100599.671 100918.680 100291.194 100312.515 100591.321
commit_ok d_ms=100 count=8 min_us=100291.194 p50_us=100629.942 p95_us=101028.162 p99_us=101028.162 max_us=101028.162
executor_remaining raw_us 100105.759 100106.059 100101.209 100101.618 100111.229 100118.800 100096.659 100113.520
executor_remaining d_ms=100 count=8 min_us=100096.659 p50_us=100106.059 p95_us=100118.800 p99_us=100118.800 max_us=100118.800
last_old_return raw_us 100147.700 100184.101 100185.071 100168.540 100205.202 100184.361 100180.631 100213.272
last_old_return d_ms=100 count=8 min_us=100147.700 p50_us=100184.361 p95_us=100213.272 p99_us=100213.272 max_us=100213.272
# timeout workers=8 k=1 d_ms=1000 drain_timeout_ms=200 ioctl_path=ring
round=1 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000126.825
round=2 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000153.706
round=3 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000222.408
round=4 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000180.477
round=5 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000188.827
round=6 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000186.787
round=7 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000135.496
round=8 running=1 queued_rejected=0 old_by_id=[completed] last_old_us=1000174.896
commit_CommitDrainTimeout raw_us 200179.607 200163.067 200214.848 200159.827 200159.097 200164.447 200154.037 200159.546
commit_CommitDrainTimeout d_ms=1000 count=8 min_us=200154.037 p50_us=200163.067 p95_us=200214.848 p99_us=200214.848 max_us=200214.848
retry_ok raw_us 376.050 220.756 328.328 327.908 349.838 318.338 215.335 369.959
retry_ok d_ms=0 count=8 min_us=215.335 p50_us=328.328 p95_us=376.050 p99_us=376.050 max_us=376.050
executor_remaining raw_us 1000062.044 1000087.005 1000106.325 1000102.725 1000101.305 1000093.935 1000081.075 1000087.414
executor_remaining d_ms=1000 count=8 min_us=1000062.044 p50_us=1000093.935 p95_us=1000106.325 p99_us=1000106.325 max_us=1000106.325
last_old_return raw_us 1000126.825 1000153.706 1000222.408 1000180.477 1000188.827 1000186.787 1000135.496 1000174.896
last_old_return d_ms=1000 count=8 min_us=1000126.825 p50_us=1000180.477 p95_us=1000222.408 p99_us=1000222.408 max_us=1000222.408
```

</details>
