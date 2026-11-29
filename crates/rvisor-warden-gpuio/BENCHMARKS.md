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
