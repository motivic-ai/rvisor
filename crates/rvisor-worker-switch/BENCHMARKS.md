# `rvisor-worker-switch` Benchmarks

## Environment & Reproduction

- **Commit**: `1379c5ca0fa06c151d8b6042c538b1e848877bf1` (`1379c5c`)
- **Command**:
  ```bash
  cargo test -p rvisor-worker-switch --release --test acceptance_t6 bench_ -- --nocapture
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `--release` (optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **Repetitions**: 3 consecutive runs after `--release` compilation

## Summary (3 Repeated Runs)

| Benchmark | Workload | Median | Min–Max Spread |
|---|---|---:|---:|
| Local 64 KiB GSO forwarding | 512 x 65,536 B IPv6/TCP frames (same-worker ring handoff) | **321.86 Gbps** (`1,629 ns/frame`) | `268.62–337.53 Gbps` (`1,553–1,952 ns/frame`) |
| Cross-switch UDP GSO/GRO (32 KiB) | 64 x 32,768 B TCP frames segmented to 1,440 B MSS over `127.0.0.1:0` UDP (`RVTN` v2 48 B header) + GRO coalesced (`2,097,152 B` verified) | **2,011.5 Mbps** | `1,701.5–2,352.2 Mbps` |
| Inter-region ChaCha20-Poly1305 tunnel | 500 x 1,400 B UDP packets over `127.0.0.1:0` (`RVTN` v2 48 B header + 16 B `AeadEnvelopePrefix` + 16 B Poly1305 tag, 64 B AAD) | **1,102.6 Mbps** | `848.4–1,178.2 Mbps` |
| Split-segment 2 KiB PQ SNI inspection | 500 flows with `> 2 KiB` post-quantum TLS ClientHello split across 2 TCP segments | **3.32 us/flow** | `2.26–3.51 us/flow` |
| Steady-state remembered-verdict check | 50,000 x 1,400 B TCP packets on an already-authorized flow | **93.9 ns/pkt** | `82.8–105.3 ns/pkt` |
| 10,000-sandbox registration latency | 10,000 sandboxes registered in-memory (0 host netns / 0 veth) | **1.81 us/sandbox** (`18.14 ms` total) | `1.77–1.88 us/sandbox` (`17.74–18.76 ms` total) |

## Decisions Guided by These Numbers

1. **Same-worker GSO preservation**: Passing 64 KiB TCP GSO frames directly across local virtual NIC rings without segmentation delivers **321.86 Gbps** median (`1,629 ns/64 KiB frame`), over `150x` faster than segmenting and traversing host loopback UDP sockets. Same-worker traffic must never be segmented on the fast path.
2. **Canonical 48-byte `RVTN` header + 16-byte `AeadEnvelopePrefix`**: Moving the AEAD nonce/sequence prefix out of the base header shrinks unencrypted intra-region headers from 56 B to 48 B while aligning the inter-region AEAD AAD (`48 + 16 = 64 B`) to a single cache line and exact Poly1305 16-byte block boundary. Pure-Rust (`#![forbid(unsafe_code)]`) ChaCha20-Poly1305 sustains **1,102.6 Mbps** median single-thread over real loopback UDP sockets with zero `unsafe` or C crypto dependencies.
3. **First-flight split-SNI + remembered flow verdicts**: Reassembling split 2 KiB post-quantum ClientHellos adds **3.32 us/flow** once during connection establishment, while steady-state packet checks cost **93.9 ns/pkt** via the remembered flow verdict table.
4. **Zero-netns userspace registration**: Registering 10,000 sandboxes with deterministic bijective IPv6 addressing completes in **18.14 ms** (**1.81 us/sandbox** median) with zero host network namespaces or veth pairs, keeping per-sandbox network bring-up negligible relative to micro-VM / sandbox start-up.

## What Was Not Measured Here

- Bare-metal physical NIC throughput, kernel `UDP_SEGMENT` / `UDP_GRO` offload, AF_XDP, or DPDK drivers (cross-switch numbers reflect single-threaded host loopback UDP sockets under WSL2).
- Multi-core contention across 16–64 worker threads and bare-metal Linux NUMA scaling.
- End-to-end guest sandbox networking compared against native Linux and gVisor `runsc` (crate-level microbenchmarks only; the 3-column end-to-end scoreboard belongs in `rvisor-bench`).

## Raw Output (3 Runs)

```text
=== RUN 1 ===

running 1 test
=== rvisor-worker-switch Benchmark Results ===
  local 64 KiB GSO forwarding:      268.62 Gbps (1952 ns/64KiB-frame)
  cross-switch UDP GSO/GRO (32KiB): 1701.5 Mbps (2097152 bytes verified)
  inter-region ChaCha20-Poly1305:   848.4 Mbps (500/500 x 1400B UDP)
  PQ 2 KiB split-SNI inspection:    3.32 us/flow
  remembered-verdict steady-state:  105.3 ns/pkt
  sandbox registration (10k):       1.81 us/sandbox (18.14 ms total)
test bench_switch_dataplane_and_policy_numbers ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.06s

=== RUN 2 ===

running 1 test
=== rvisor-worker-switch Benchmark Results ===
  local 64 KiB GSO forwarding:      321.86 Gbps (1629 ns/64KiB-frame)
  cross-switch UDP GSO/GRO (32KiB): 2352.2 Mbps (2097152 bytes verified)
  inter-region ChaCha20-Poly1305:   1178.2 Mbps (500/500 x 1400B UDP)
  PQ 2 KiB split-SNI inspection:    2.26 us/flow
  remembered-verdict steady-state:  82.8 ns/pkt
  sandbox registration (10k):       1.88 us/sandbox (18.76 ms total)
test bench_switch_dataplane_and_policy_numbers ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.05s

=== RUN 3 ===

running 1 test
=== rvisor-worker-switch Benchmark Results ===
  local 64 KiB GSO forwarding:      337.53 Gbps (1553 ns/64KiB-frame)
  cross-switch UDP GSO/GRO (32KiB): 2011.5 Mbps (2097152 bytes verified)
  inter-region ChaCha20-Poly1305:   1102.6 Mbps (500/500 x 1400B UDP)
  PQ 2 KiB split-SNI inspection:    3.51 us/flow
  remembered-verdict steady-state:  93.9 ns/pkt
  sandbox registration (10k):       1.77 us/sandbox (17.74 ms total)
test bench_switch_dataplane_and_policy_numbers ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.05s
```

---

## Wave 3A: Virtual NIC Transport Comparison (`SharedMemNicPort` vs `InMemoryNicPort` vs `UnixNicPort`)

### Environment & Reproduction

- **Commit**: `c2d92a7093131fac8771b239cb83a51f6ed04cd2` (`c2d92a7`)
- **Command**:
  ```bash
  cargo bench -p rvisor-worker-switch --bench nic_ring_bench
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `bench` (`--release` optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **Repetitions**: 3 consecutive back-to-back runs after compilation

### Summary (3 Repeated Runs)

#### 1. 64 KiB GSO Throughput (`8,192 x 65,596 B` IPv6/TCP frames = `537,362,432 B`, 2-thread TX -> Switch)

| Transport | Median | Min–Max Spread |
|---|---:|---:|
| `InMemoryNicPort` (same-process mutex `VecDeque`, 1,024-slot baseline) | **629.39 Gbps** (`833.8 ns/frame`) | `619.71–634.50 Gbps` (`827.1–846.8 ns/frame`) |
| `SharedMemNicPort` (`rvisor-ring`, `0-alloc` `recv_blocking_into`) | **219.12 Gbps** (`2,394.9 ns/frame`) | `208.29–228.97 Gbps` (`2,291.9–2,519.4 ns/frame`) |
| `SharedMemNicPort` (`rvisor-ring`, `NicPort::tx_dequeue_batch`) | **23.26 Gbps** (`22,563.1 ns/frame`) | `23.08–24.57 Gbps` (`21,360.9–22,732.7 ns/frame`) |
| `UnixNicPort` (framed Unix stream socket) | **19.57 Gbps** (`26,810.5 ns/frame`) | `18.60–19.70 Gbps` (`26,631.5–28,214.5 ns/frame`) |

#### 2. 1,500 B MTU Batch Throughput (`100,000 x 1,500 B` frames, batch=32, 2-thread TX -> Switch)

| Transport | Median | Min–Max Spread |
|---|---:|---:|
| `SharedMemNicPort` (`rvisor-ring`) | **8.644 Mpps** (`103.73 Gbps`) | `8.358–8.660 Mpps` (`100.30–103.92 Gbps`) |
| `InMemoryNicPort` (mutex `VecDeque` baseline) | **3.513 Mpps** (`42.16 Gbps`) | `3.471–3.854 Mpps` (`41.65–46.24 Gbps`) |
| `UnixNicPort` (framed Unix stream socket) | **0.753 Mpps** (`9.04 Gbps`) | `0.741–0.773 Mpps` (`8.89–9.27 Gbps`) |

#### 3. 64 B Ping-Pong Round-Trip Latency (`p50 / p99 us`)

| Transport / Mode | Samples | Median p50 / p99 | Min–Max Spread (p50; p99) |
|---|---:|---:|---:|
| `SharedMemNicPort` (adaptive spin, `spin=4096`) | 10,000 | **0.21 us / 4.10 us** | `0.21–0.21 us`; `3.94–4.12 us` |
| `InMemoryNicPort` (spin baseline) | 10,000 | **0.35 us / 0.56 us** | `0.31–0.36 us`; `0.46–0.58 us` |
| `UnixNicPort` (framed Unix stream, 1 blocking + 1 spinning side) | 5,000 | **30.54 us / 54.17 us** | `29.64–32.00 us`; `44.35–54.43 us` |
| `SharedMemNicPort` (`eventfd`, `spin=0`, 2 kernel wakeups/RTT) | 5,000 | **51.72 us / 99.26 us** | `49.82–51.92 us`; `92.90–108.73 us` |
| `SharedMemNicPort` (`eventfd` idle `50 us` gap, `spin=0`) | 1,000 | **51.80 us / 117.03 us** | `51.71–54.20 us`; `112.73–120.81 us` |

#### 4. Live-Move Cutover Drain Latency (`64 queued x 1,500 B` unconsumed RX frames = `96 KiB`)

| Transport | Samples | Median p50 / p99 | Min–Max Spread (p50; p99) |
|---|---:|---:|---:|
| `InMemoryNicPort` (`VecDeque` pointer drain) | 500 | **0.22 us** (`3.5 ns/frame`) / **0.28 us** | `0.20–0.22 us`; `0.28–0.50 us` |
| `UnixNicPort` (socket pump + retained `VecDeque`) | 200 | **1.66 us** (`26.0 ns/frame`) / **3.30 us** | `1.66–1.67 us`; `2.53–3.50 us` |
| `SharedMemNicPort` (`RingProducer::drain_unconsumed_from` + decode) | 500 | **5.77 us** (`90.2 ns/frame`) / **8.59 us** | `5.76–5.79 us`; `7.72–10.23 us` |

### Decisions Guided by These Numbers

1. **`SharedMemNicPort` (`rvisor-ring`) is the clear production cross-process NIC transport**:
   - On 1,500 B MTU batches, `SharedMemNicPort` sustains **8.644 Mpps (103.73 Gbps)** — **11.5x faster than `UnixNicPort`** (`0.753 Mpps / 9.04 Gbps`) and **2.46x faster than in-process mutex-backed `InMemoryNicPort`** (`3.513 Mpps / 42.16 Gbps`) because lock-free Acquire/Release SPSC rings avoid cross-thread mutex contention.
   - On 64 B active ping-pong RTT, adaptive-spin `SharedMemNicPort` achieves **0.21 us p50** (210 ns round-trip), **145x faster than `UnixNicPort`** (`30.54 us`) and **1.67x faster than `InMemoryNicPort`** (`0.35 us`), while still falling back to zero-CPU kernel `eventfd` sleep (`~51.8 us` for two cross-thread wakeups under WSL2) when idle.
2. **Keep `recv_blocking_into` / `try_recv_into` and consider pooled 64 KiB `NicFrame` buffers in future switch waves**:
   - On 64 KiB GSO frames, `SharedMemNicPort` reaches **219.12 Gbps** (`2,394.9 ns/frame`) via its zero-allocation `recv_blocking_into` path (**11.2x faster than `UnixNicPort`** at `19.57 Gbps`).
   - Through the allocating `NicPort::tx_dequeue_batch` trait API (`Vec<u8>` allocated per frame and dropped per batch), 7 x 65,596 B frames (~460 KiB) exceed glibc's default 128 KiB `M_TRIM_THRESHOLD`, causing repeated `brk()` trims and page faults that cap `NicPort::tx_dequeue_batch` at **23.26 Gbps** (vs **219.12 Gbps** zero-alloc). Keeping `try_recv_into` / `recv_blocking_into` on both `SharedMemNicPort` and `WardenShmNicHandle` exposes the full **219 Gbps** ceiling today without breaking the `NicPort` trait, and guides future buffer-pooling work for `Switch::poll_sandbox_tx`.
3. **Exact byte-cursor live-migration cutover is sub-10 us**:
   - Extracting, validating, and decoding 64 queued 1,500 B frames (96 KiB) directly out of untrusted cross-process shared memory via `RingProducer::drain_unconsumed_from` takes **5.77 us p50 / 8.59 us p99** (`90.2 ns/frame`), adding negligible latency to live migration while guaranteeing zero drops and zero double delivery.
4. **Default 512 KiB NIC ring with `SHM_NIC_MAX_MSG_LEN = 65_824` bytes**:
   - Sizing `default_shm_nic_ring_config()` from `RingConfig::nic_default()` with `max_msg_len = 32 + 65_536 + 256` guarantees full 64 KiB TCP GSO payloads plus IPv6/TCP/options headers traverse without truncation while staying interoperable with `rvisor_ring::NicFrameMeta`.

### What Was Not Measured Here

- Multi-process NUMA / cross-socket scaling across 64+ sandboxes on bare-metal Linux (measured across threads on a single WSL2 Linux 6.18.58 host).
- Bare-metal `eventfd` wakeup latency (WSL2 virtualization adds overhead to kernel `poll(2)` cross-CPU wakeups compared to bare-metal Linux).
- End-to-end guest workload networking compared against native Linux and gVisor `runsc` (belongs in `rvisor-bench`).

### Raw Output (3 Runs)

```text
=== RUN 1 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/nic_ring_bench.rs (target/release/build/rvisor-worker-switch/2d0407d8084eb40a/out/nic_ring_bench-2d0407d8084eb40a)
=== rvisor-worker-switch NIC Transport Benchmark (InMemory vs SharedMem vs Unix) ===

=== 1. 64 KiB GSO Throughput (8192 x 65596 B frames, 2-thread TX -> Switch) ===
  InMemoryNicPort            |   634.50 Gbps |    827.1 ns/frame | bytes=537362432
  SharedMemNicPort (NicPort) |    24.57 Gbps |  21360.9 ns/frame | bytes=537362432
  SharedMemNicPort (0-alloc) |   228.97 Gbps |   2291.9 ns/frame | bytes=537362432
  UnixNicPort                |    19.57 Gbps |  26810.5 ns/frame | bytes=537362432

=== 2. 1,500 B MTU Batch Throughput (100000 x 1500 B frames, batch=32) ===
  InMemoryNicPort  |   3.854 Mpps |   46.24 Gbps | elapsed=0.026s
  SharedMemNicPort |   8.660 Mpps |  103.92 Gbps | elapsed=0.012s
  UnixNicPort      |   0.773 Mpps |    9.27 Gbps | elapsed=0.129s

=== 3. 64 B Ping-Pong Round-Trip Latency (p50 / p99 us) ===
  InMemoryNicPort (spin)                 | n=10000 | mean=   0.36 us | p50=   0.31 us | p99=   0.56 us
  SharedMemNicPort (spin=4096)           | n=10000 | mean=   0.27 us | p50=   0.21 us | p99=   3.94 us
  SharedMemNicPort (eventfd spin=0)      | n= 5000 | mean=  52.52 us | p50=  49.82 us | p99=  92.90 us
  SharedMemNicPort (eventfd-idle 50us)   | n= 1000 | mean=  56.60 us | p50=  51.71 us | p99= 117.03 us
  UnixNicPort (framed unix stream)       | n= 5000 | mean=  25.35 us | p50=  32.00 us | p99=  54.43 us

=== 4. Live-Move Cutover Drain Latency (64 queued x 1,500 B RX frames) ===
  InMemoryNicPort  | n= 500 | p50=   0.20 us (   3.2 ns/frame) | p99=   0.28 us
  SharedMemNicPort | n= 500 | p50=   5.76 us (  90.0 ns/frame) | p99=   7.72 us
  UnixNicPort      | n= 200 | p50=   1.66 us (  26.0 ns/frame) | p99=   3.30 us

=== RUN 2 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/nic_ring_bench.rs (target/release/build/rvisor-worker-switch/2d0407d8084eb40a/out/nic_ring_bench-2d0407d8084eb40a)
=== rvisor-worker-switch NIC Transport Benchmark (InMemory vs SharedMem vs Unix) ===

=== 1. 64 KiB GSO Throughput (8192 x 65596 B frames, 2-thread TX -> Switch) ===
  InMemoryNicPort            |   629.39 Gbps |    833.8 ns/frame | bytes=537362432
  SharedMemNicPort (NicPort) |    23.08 Gbps |  22732.7 ns/frame | bytes=537362432
  SharedMemNicPort (0-alloc) |   208.29 Gbps |   2519.4 ns/frame | bytes=537362432
  UnixNicPort                |    19.70 Gbps |  26631.5 ns/frame | bytes=537362432

=== 2. 1,500 B MTU Batch Throughput (100000 x 1500 B frames, batch=32) ===
  InMemoryNicPort  |   3.513 Mpps |   42.16 Gbps | elapsed=0.028s
  SharedMemNicPort |   8.644 Mpps |  103.73 Gbps | elapsed=0.012s
  UnixNicPort      |   0.753 Mpps |    9.04 Gbps | elapsed=0.133s

=== 3. 64 B Ping-Pong Round-Trip Latency (p50 / p99 us) ===
  InMemoryNicPort (spin)                 | n=10000 | mean=   0.37 us | p50=   0.36 us | p99=   0.58 us
  SharedMemNicPort (spin=4096)           | n=10000 | mean=   0.29 us | p50=   0.21 us | p99=   4.12 us
  SharedMemNicPort (eventfd spin=0)      | n= 5000 | mean=  55.39 us | p50=  51.92 us | p99= 108.73 us
  SharedMemNicPort (eventfd-idle 50us)   | n= 1000 | mean=  55.70 us | p50=  51.80 us | p99= 112.73 us
  UnixNicPort (framed unix stream)       | n= 5000 | mean=  23.89 us | p50=  30.54 us | p99=  54.17 us

=== 4. Live-Move Cutover Drain Latency (64 queued x 1,500 B RX frames) ===
  InMemoryNicPort  | n= 500 | p50=   0.22 us (   3.5 ns/frame) | p99=   0.28 us
  SharedMemNicPort | n= 500 | p50=   5.77 us (  90.2 ns/frame) | p99=   8.59 us
  UnixNicPort      | n= 200 | p50=   1.66 us (  26.0 ns/frame) | p99=   3.50 us

=== RUN 3 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/nic_ring_bench.rs (target/release/build/rvisor-worker-switch/2d0407d8084eb40a/out/nic_ring_bench-2d0407d8084eb40a)
=== rvisor-worker-switch NIC Transport Benchmark (InMemory vs SharedMem vs Unix) ===

=== 1. 64 KiB GSO Throughput (8192 x 65596 B frames, 2-thread TX -> Switch) ===
  InMemoryNicPort            |   619.71 Gbps |    846.8 ns/frame | bytes=537362432
  SharedMemNicPort (NicPort) |    23.26 Gbps |  22563.1 ns/frame | bytes=537362432
  SharedMemNicPort (0-alloc) |   219.12 Gbps |   2394.9 ns/frame | bytes=537362432
  UnixNicPort                |    18.60 Gbps |  28214.5 ns/frame | bytes=537362432

=== 2. 1,500 B MTU Batch Throughput (100000 x 1500 B frames, batch=32) ===
  InMemoryNicPort  |   3.471 Mpps |   41.65 Gbps | elapsed=0.029s
  SharedMemNicPort |   8.358 Mpps |  100.30 Gbps | elapsed=0.012s
  UnixNicPort      |   0.741 Mpps |    8.89 Gbps | elapsed=0.135s

=== 3. 64 B Ping-Pong Round-Trip Latency (p50 / p99 us) ===
  InMemoryNicPort (spin)                 | n=10000 | mean=   0.36 us | p50=   0.35 us | p99=   0.46 us
  SharedMemNicPort (spin=4096)           | n=10000 | mean=   0.29 us | p50=   0.21 us | p99=   4.10 us
  SharedMemNicPort (eventfd spin=0)      | n= 5000 | mean=  54.38 us | p50=  51.72 us | p99=  99.26 us
  SharedMemNicPort (eventfd-idle 50us)   | n= 1000 | mean=  57.67 us | p50=  54.20 us | p99= 120.81 us
  UnixNicPort (framed unix stream)       | n= 5000 | mean=  22.42 us | p50=  29.64 us | p99=  44.35 us

=== 4. Live-Move Cutover Drain Latency (64 queued x 1,500 B RX frames) ===
  InMemoryNicPort  | n= 500 | p50=   0.22 us (   3.5 ns/frame) | p99=   0.50 us
  SharedMemNicPort | n= 500 | p50=   5.79 us (  90.5 ns/frame) | p99=  10.23 us
  UnixNicPort      | n= 200 | p50=   1.67 us (  26.1 ns/frame) | p99=   2.53 us
```

---

## Wave 3B: Full 3-Crate M6 End-to-End Dataplane (`NetStack` <-> `SharedMemNicPort` <-> `Switch` <-> `EdgeRouter`)

### Environment & Reproduction

- **Commit**: `127c74dd5031f07329497a4849ac8c3b5863a311` (`127c74d`)
- **Command**:
  ```bash
  cargo bench -p rvisor-worker-switch --bench m6_e2e_bench
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `bench` (`--release` optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **Repetitions**: 3 consecutive back-to-back runs after compilation

### Summary (3 Repeated Runs)

#### 1. End-to-End Sandbox-to-Sandbox TCP Bulk (`NetStack` <-> `SharedMemNicPort` (`rvisor-ring`) <-> `Switch`)

| Path / Mode | Transfer | Median | Min–Max Spread | Frames / Segments |
|---|---:|---:|---:|---|
| Same-worker 64 KiB GSO (Offloaded csum) | 32 MiB | **36.82 Gbps** (`7.29 ms`) | `34.29–37.38 Gbps` (`7.18–7.83 ms`) | 780 GSO frames, 0 segs |
| Same-worker 64 KiB GSO (Software csum) | 32 MiB | **33.49 Gbps** (`8.01 ms`) | `30.10–34.13 Gbps` (`7.87–8.92 ms`) | 780 GSO frames, 0 segs |
| Cross-worker UDP `RVTN` v2 plain | 8 MiB | **2.48 Gbps** (`27.01 ms`) | `2.33–2.59 Gbps` (`25.89–28.80 ms`) | 205 GSO -> 5,915 segs -> 195 GRO |
| Cross-worker UDP `RVTN` v2 HMAC-SHA256 | 8 MiB | **0.87 Gbps** (`77.39 ms`) | `0.84–0.90 Gbps` (`74.89–80.31 ms`) | 205 GSO -> 5,915 segs -> 195 GRO |

#### 2. End-to-End 64 B TCP + Egress NAT + `Switch` + `EdgeRouter` Round-Trip Latency

| Mode | Samples | Median p50 / p99 | Min–Max Spread (p50; p99) |
|---|---:|---:|---:|
| In-proc 3-crate (`NetStack` NAT + `SharedMemNicPort` + `Switch` + `EdgeRouter::route_internet_packet_fast`) | 2,000 | **2.70 us / 8.09 us** | `2.68–2.78 us`; `7.61–8.33 us` |
| Live UDP `RVTN` v2 HMAC-SHA256 (`Switch` <-> `EdgeUdpNode` loopback) | 500 | **2,221.65 us / 2,311.16 us** | `2,217.81–2,222.42 us`; `2,300.59–2,311.44 us` |

#### 3. End-to-End Live Migration Cutover Pause (`NetStack` + TLS 1.3 + `SharedMemNicPort::drain_rx_from_checked` + Standby Restore)

| Scale | Samples | Total Median p50 / p99 | Min–Max Spread (p50; p99) | Median Phase Breakdown (snap / drain / restore) |
|---|---:|---:|---:|---:|
| 1 TCP + 1 TLS 1.3 conn, 16 queued x 1,500 B RX | 200 | **7.50 us / 22.21 us** | `6.97–14.80 us`; `17.50–35.42 us` | `1.40 / 1.71 / 4.32 us` |
| 64 TCP + 64 TLS 1.3 conns, 64 queued x 1,500 B RX | 100 | **37.68 us / 74.83 us** | `36.74–38.31 us`; `57.47–95.38 us` | `8.00 / 7.09 / 22.26 us` |

### Decisions Guided by These Numbers

1. **Full-stack same-worker GSO sustains 33.5–36.8 Gbps end-to-end**: Even across two full RFC 9293 `NetStack` instances, two `rvisor-ring` shared-memory SPSC NIC rings, and `Switch`, preserving 64 KiB GSO frames yields **36.82 Gbps** (offloaded) / **33.49 Gbps** (software checksum) — **14.8x faster** than cross-worker UDP segmentation (`2.48 Gbps`) and **42.3x faster** than cross-worker pure-Rust HMAC-SHA256 (`0.87 Gbps`).
2. **3-crate userspace dataplane RTT is 2.70 us p50; `EdgeUdpNode` event-loop sleep dominates live loopback RTT**: The full `NetStack` (TCP + RFC 1624 NAT) + `SharedMemNicPort` + `Switch` + `EdgeRouter` round trip takes **2.70 us p50** (`8.09 us p99`). Adding live `EdgeUdpNode` loopback sockets adds `~2.2 ms` because `EdgeUdpNode`'s current background polling loop sleeps `1 ms` per idle poll on both outbound and return legs — replacing that 1 ms sleep with `epoll` / blocking `recv_from` is the highest-leverage latency optimization for future edge dataplane waves.
3. **End-to-end live migration cutover pause stays under 40 us at 64 TCP + 64 TLS 1.3 connections**: Snapshotting `NetStack` + `TlsConnTable` (compact 120 B rows), draining 64 queued 1,500 B frames from `SharedMemNicPort` via exact byte cursor, and lazily restoring + committing standby takes **37.68 us p50** (**7.50 us p50** for 1 connection + 16 queued RX frames), confirming live cutover adds negligible pause time compared to WAN RTT.

### What Was Not Measured Here

- Multi-process warden/worker isolation across separate address spaces and bare-metal Linux NUMA scaling (measured in-process across threads on WSL2 Linux 6.18.58).
- Kernel `UDP_SEGMENT` / `UDP_GRO` / `epoll` / `io_uring` NIC offload and hardware SHA-NI HMAC acceleration on physical NICs.
- 3-column end-to-end guest comparison (`native Linux` vs `runsc` vs `rvisor`), which belongs in `rvisor-bench`.

### Raw Output (3 Runs at `127c74d`)

```text
=== RUN 1 ===
    Finished `bench` profile [optimized] target(s) in 0.03s
     Running benches/m6_e2e_bench.rs (target/release/build/rvisor-worker-switch/9c06e4e4f7cbc992/out/m6_e2e_bench-9c06e4e4f7cbc992)
=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===

=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   37.38 Gbps |    7.18 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   34.13 Gbps |    7.87 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.59 Gbps |   25.89 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.90 Gbps |   74.89 ms | gso=  205 segs=  5915 gro=  195

=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.70 us | p99=   7.61 us | mean=   3.01 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50=2222.42 us | p99=2300.59 us | mean=2217.37 us

=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50= 14.80 us p99= 35.42 us | snap= 3.43 drain= 3.09 restore= 8.30 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 38.31 us p99= 95.38 us | snap= 8.24 drain= 7.28 restore=22.77 us

=== RUN 2 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/m6_e2e_bench.rs (target/release/build/rvisor-worker-switch/9c06e4e4f7cbc992/out/m6_e2e_bench-9c06e4e4f7cbc992)
=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===

=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   34.29 Gbps |    7.83 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   30.10 Gbps |    8.92 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.33 Gbps |   28.80 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.84 Gbps |   80.31 ms | gso=  205 segs=  5915 gro=  195

=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.78 us | p99=   8.33 us | mean=   3.15 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50=2221.65 us | p99=2311.44 us | mean=2218.78 us

=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  6.97 us p99= 22.21 us | snap= 1.10 drain= 1.66 restore= 4.23 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 36.74 us p99= 74.83 us | snap= 7.86 drain= 7.08 restore=21.91 us

=== RUN 3 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/m6_e2e_bench.rs (target/release/build/rvisor-worker-switch/9c06e4e4f7cbc992/out/m6_e2e_bench-9c06e4e4f7cbc992)
=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===

=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   36.82 Gbps |    7.29 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   33.49 Gbps |    8.01 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.48 Gbps |   27.01 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.87 Gbps |   77.39 ms | gso=  205 segs=  5915 gro=  195

=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.68 us | p99=   8.09 us | mean=   3.10 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50=2217.81 us | p99=2311.16 us | mean=2216.29 us

=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  7.50 us p99= 17.50 us | snap= 1.40 drain= 1.71 restore= 4.32 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 37.68 us p99= 57.47 us | snap= 8.00 drain= 7.09 restore=22.26 us
```
