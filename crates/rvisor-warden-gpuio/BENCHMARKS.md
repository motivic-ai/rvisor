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

... (verbose intermediate per-invocation raw output trimmed for readability; full raw transcript preserved in git history at the recorded commit) ...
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

... (verbose intermediate per-invocation raw output trimmed for readability; full raw transcript preserved in git history at the recorded commit) ...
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
<summary>Representative tail from post-default `native_gpu_probe --only q2` (all 8 raw transcripts: `--clock-cost`, `--spin-sweep`, `--idle-cost`, `q2 --spin-ns`, 3x split scoreboard, and post-default `q2`, trimmed for readability; full raw transcripts preserved in git history at the recorded commit)</summary>

```text
... (verbose intermediate per-invocation raw output trimmed for readability; full raw transcript preserved in git history at the recorded commit) ...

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
... (verbose intermediate per-invocation raw output trimmed for readability; full raw transcript preserved in git history at the recorded commit) ...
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
... (verbose intermediate per-invocation raw output trimmed for readability; full raw transcript preserved in git history at the recorded commit) ...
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
... (verbose intermediate per-invocation raw output trimmed for readability; full raw transcript preserved in git history at the recorded commit) ...
executor_remaining d_ms=1000 count=8 min_us=1000077.119 p50_us=1000088.729 p95_us=1000101.659 p99_us=1000101.659 max_us=1000101.659
last_old_return raw_us 1000165.991 1000142.561 1000166.921 1000153.391 1000150.560 1000149.591 1000163.051 1000161.941
last_old_return d_ms=1000 count=8 min_us=1000142.561 p50_us=1000161.941 p95_us=1000166.921 p99_us=1000166.921 max_us=1000166.921
```

</details>

<details>
<summary>Raw output, invocation 2 (3 December 2026, 04:47:27 UTC, exit 0)</summary>

```text
... (verbose intermediate per-invocation raw output trimmed for readability; full raw transcript preserved in git history at the recorded commit) ...
commit_CommitDrainTimeout d_ms=1000 count=8 min_us=200154.037 p50_us=200163.067 p95_us=200214.848 p99_us=200214.848 max_us=200214.848
retry_ok raw_us 376.050 220.756 328.328 327.908 349.838 318.338 215.335 369.959
retry_ok d_ms=0 count=8 min_us=215.335 p50_us=328.328 p95_us=376.050 p99_us=376.050 max_us=376.050
executor_remaining raw_us 1000062.044 1000087.005 1000106.325 1000102.725 1000101.305 1000093.935 1000081.075 1000087.414
executor_remaining d_ms=1000 count=8 min_us=1000062.044 p50_us=1000093.935 p95_us=1000106.325 p99_us=1000106.325 max_us=1000106.325
last_old_return raw_us 1000126.825 1000153.706 1000222.408 1000180.477 1000188.827 1000186.787 1000135.496 1000174.896
last_old_return d_ms=1000 count=8 min_us=1000126.825 p50_us=1000180.477 p95_us=1000222.408 p99_us=1000222.408 max_us=1000222.408
```

</details>
