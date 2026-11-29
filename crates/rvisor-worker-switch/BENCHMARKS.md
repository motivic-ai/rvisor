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

## Layer 2 Wakeup Strategy (`WardenShmNicPump` + local `Switch`, roadmap step 5)

`guest_tcp_3col` put `+131.91 us` of 64 B RTT on Layer 2 while the raw ring round trip is
`0.21 us` (above). Per round trip the old pump crossed five sleeping threads: vCPU -> pump A TX
thread (condvar) -> switch -> pump B RX (`eventfd`) -> pump B TX (condvar) -> switch -> pump A RX
(`eventfd`) -> vCPU. On this host one wakeup of a parked thread costs about 25-35 us of latency and
about the same in CPU (the `eventfd spin=0` ping-pong above is `51.92 us`; one idle RX timeout
wakeup measured `~36 us` of CPU). Layer 1 has two such hops.

What changed in `WardenShmNicPump` (`src/shm_nic.rs`):

- **Inline TX** (`WardenNicPumpConfig::inline_tx`, default `true`): the `tx_waker` caller (the
  guest vCPU) and the RX thread after `process_rx_batch` push queued frames into the ring
  themselves under a `try_lock`, removing both condvar hops from the request path. The TX/timer
  thread is woken only when it has work: the lock was contended, the ring hit backpressure or
  closed, or the driver's next timer is now due before the TX thread's published deadline.
- **Explicit RX stop wake**: the RX thread blocks in `epoll` (`mio`) on the ring `eventfd` plus a
  stop `Waker`, so stop and pause wake it directly and `rx_poll_timeout` went from `25 ms` to `1 s`
  (a safety bound only). The `25 ms` re-wake was the whole idle cost.
- **RX spin window** (`WardenNicPumpConfig::rx_spin`, default `ZERO`): busy-poll for a bounded
  window after the last RX batch before blocking. Measured, kept as a knob, left off.

### Environment & Reproduction

- **Commit**: `d1eb164` (both runs)
- **Command**: `cargo bench -p rvisor-worker-switch --bench l2_wakeup_bench`
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `bench` (`--release` optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (WSL2, nested virtualisation)
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads), 78 GiB RAM
- **Host load**: shared with other agents building; 1-minute load average 36-46 during run 1 and
  21-27 during run 2. Treat absolute microseconds as host-state dependent.
- **What it measures**: a client thread (standing in for the vCPU) queues a 64 B IPv6/UDP frame,
  calls `tx_waker`, and blocks on a condvar until pump A's RX thread delivers the echo bounced by
  pump B through `Switch` local forwarding. The switch thread is the same spin/yield/50 us-sleep
  loop as `guest_tcp_3col`'s `SwitchPumpGuard`. Pump-thread CPU comes from
  `/proc/self/task/*/schedstat`. `idle`: 100 pumps, no traffic, 3 s. `trickle`: 100 pumps, one
  frame per pump every 10 ms, 3 s. The first row reproduces the old pump (`inline_tx = false`,
  `rx_spin = 0`, `rx_poll_timeout = 25 ms`); the RX block is `epoll` instead of `poll(2)` in every
  row. Strategies interleave within each of 5 trials.

### Summary (2 runs x 5 interleaved trials, median `[min–max]` over the 5 trials)

Run 1:

| Strategy | RTT p50 (us) | RTT p99 (us) | pump CPU / RTT (us) | idle CPU, 100 pumps (% core) | trickle CPU, 100 pumps (% core) |
|---|---:|---:|---:|---:|---:|
| blocking, 25ms (old) | 166.55 `[59.12–181.00]` | 756.17 `[257.00–4029.54]` | 111.93 `[52.10–115.48]` | 7.940 `[6.229–9.802]` | 40.98 `[31.82–69.37]` |
| inline TX | 47.86 `[22.41–128.74]` | 451.98 `[174.38–6805.71]` | 32.10 `[14.91–50.07]` | 0.225 `[0.161–0.289]` | 18.48 `[16.43–23.09]` |
| inline TX + 25us spin | 86.22 `[8.59–116.20]` | 1815.19 `[217.74–3792.88]` | 73.30 `[30.22–96.45]` | 0.211 `[0.163–0.257]` | 43.22 `[42.62–45.44]` |
| inline TX + 50us spin | 34.38 `[11.19–124.06]` | 165.72 `[121.55–3683.43]` | 66.99 `[54.89–116.39]` | 0.214 `[0.198–0.227]` | 69.87 `[64.63–74.78]` |

Run 2:

| Strategy | RTT p50 (us) | RTT p99 (us) | pump CPU / RTT (us) | idle CPU, 100 pumps (% core) | trickle CPU, 100 pumps (% core) |
|---|---:|---:|---:|---:|---:|
| blocking, 25ms (old) | 160.03 `[40.65–164.69]` | 298.98 `[227.62–2880.62]` | 107.26 `[50.46–112.66]` | 6.950 `[5.376–7.462]` | 43.62 `[33.10–49.48]` |
| inline TX | 32.77 `[24.82–116.84]` | 183.89 `[160.09–641.83]` | 25.00 `[20.29–46.90]` | 0.196 `[0.182–0.209]` | 14.86 `[12.76–18.58]` |
| inline TX + 25us spin | 96.76 `[7.03–115.38]` | 182.23 `[151.83–3161.28]` | 87.69 `[27.89–96.84]` | 0.196 `[0.190–0.210]` | 41.76 `[39.01–44.77]` |
| inline TX + 50us spin | 33.21 `[26.76–77.56]` | 147.10 `[120.84–3491.05]` | 71.23 `[44.99–86.78]` | 0.204 `[0.190–0.216]` | 67.02 `[65.60–70.41]` |

### Decisions Guided by These Numbers

1. **Inline TX on by default.** Pump CPU per round trip drops `107-112 -> 25-32 us` and trickle CPU
   `41-44% -> 15-18%` of a core, with no overlap between the old and new spreads in either run.
   RTT p50 medians drop `160-167 -> 33-48 us`, but per-trial spreads overlap (the old row's best
   trials reach `41-59 us` on a quiet moment), so this bench alone does not settle latency; the
   `guest_tcp_3col` pairs in `crates/rvisor-infra-edge/BENCHMARKS.md` section 6 do.
2. **RX stop is an explicit wake, `rx_poll_timeout` 25 ms -> 1 s.** 100 idle pumps go from
   `6.95-7.94%` to `0.20-0.23%` of a core (spreads disjoint). An uncommitted `rx_poll_timeout` sweep made while
   diagnosing (a claim, not a settled number) read `25 ms: 14.6%`, `250 ms: 1.2-1.4%`, `1 s: 0.22%`
   with the old `poll(2)` wait, which is what pointed at the timeout.
3. **RX spin stays off (`rx_spin = 0`).** Neither window beat inline TX on RTT beyond spread, and
   both cost 2-4x its trickle CPU (`25 us`: `42-43%`, `50 us`: `67-70%`) and 2-3x its CPU per round
   trip. A 200 us window tried earlier (uncommitted run) burned `~250%` of a core under trickle
   traffic. Reopen on a quiet bare-metal host if spin shows an RTT win beyond spread there.

### What Was Not Measured Here

- Bare-metal or non-virtualised Linux, arm64: wakeup cost under WSL2 nested virtualisation is
  likely much higher than bare metal, which inflates every hop this change removes.
- A quiet host: other agents were compiling throughout (load figures above).
- Cross-process warden/switch (`SCM_RIGHTS`); both pumps and the switch run in one process.
- A production switch loop: `Switch` has no blocking wait yet (`run_until` sleeps, the bench loop
  spins), so the switch hop here is a spinning thread.

### Raw Output

Run 1:

```text
=== L2 wakeup strategy: WardenShmNicPump + Switch local forwarding ===
trials=5 rtt=200+2000 x 64 B echo | idle/trickle: 100 pumps, 3 s window, trickle 1 frame/pump/10 ms
  trial 1 | blocking, 25ms (old)     | rtt p50= 167.73 us p99= 265.82 us cpu/rtt=111.93 us | idle= 6.653% | trickle= 49.68%
  trial 1 | inline TX                | rtt p50= 128.74 us p99= 390.09 us cpu/rtt= 50.07 us | idle= 0.225% | trickle= 20.21%
  trial 1 | inline TX + 25us spin    | rtt p50=  72.18 us p99=3792.88 us cpu/rtt= 64.30 us | idle= 0.163% | trickle= 45.44%
  trial 1 | inline TX + 50us spin    | rtt p50= 124.06 us p99=3683.43 us cpu/rtt=116.39 us | idle= 0.208% | trickle= 64.63%
  trial 2 | blocking, 25ms (old)     | rtt p50=  59.12 us p99=4029.54 us cpu/rtt= 53.83 us | idle= 6.229% | trickle= 34.88%
  trial 2 | inline TX                | rtt p50=  47.86 us p99=1647.74 us cpu/rtt= 32.10 us | idle= 0.165% | trickle= 18.48%
  trial 2 | inline TX + 25us spin    | rtt p50= 116.20 us p99= 217.74 us cpu/rtt= 96.45 us | idle= 0.211% | trickle= 43.63%
  trial 2 | inline TX + 50us spin    | rtt p50=  11.19 us p99=2135.13 us cpu/rtt= 54.89 us | idle= 0.225% | trickle= 68.60%
  trial 3 | blocking, 25ms (old)     | rtt p50=  62.56 us p99=3533.42 us cpu/rtt= 52.10 us | idle= 7.940% | trickle= 31.82%
  trial 3 | inline TX                | rtt p50=  22.41 us p99=6805.71 us cpu/rtt= 14.91 us | idle= 0.161% | trickle= 18.20%
  trial 3 | inline TX + 25us spin    | rtt p50=  89.90 us p99=3491.23 us cpu/rtt= 73.30 us | idle= 0.208% | trickle= 43.22%
  trial 3 | inline TX + 50us spin    | rtt p50=  31.90 us p99= 165.72 us cpu/rtt= 66.62 us | idle= 0.214% | trickle= 69.91%
  trial 4 | blocking, 25ms (old)     | rtt p50= 166.55 us p99= 257.00 us cpu/rtt=115.18 us | idle= 8.998% | trickle= 69.37%
  trial 4 | inline TX                | rtt p50= 105.47 us p99= 174.38 us cpu/rtt= 41.14 us | idle= 0.249% | trickle= 23.09%
  trial 4 | inline TX + 25us spin    | rtt p50=  86.22 us p99=1815.19 us cpu/rtt= 95.53 us | idle= 0.233% | trickle= 42.62%
  trial 4 | inline TX + 50us spin    | rtt p50=  35.58 us p99= 142.12 us cpu/rtt= 71.11 us | idle= 0.198% | trickle= 69.87%
  trial 5 | blocking, 25ms (old)     | rtt p50= 181.00 us p99= 756.17 us cpu/rtt=115.48 us | idle= 9.802% | trickle= 40.98%
  trial 5 | inline TX                | rtt p50=  31.48 us p99= 451.98 us cpu/rtt= 23.51 us | idle= 0.289% | trickle= 16.43%
  trial 5 | inline TX + 25us spin    | rtt p50=   8.59 us p99=1238.49 us cpu/rtt= 30.22 us | idle= 0.257% | trickle= 42.65%
  trial 5 | inline TX + 50us spin    | rtt p50=  34.38 us p99= 121.55 us cpu/rtt= 66.99 us | idle= 0.227% | trickle= 74.78%

| Strategy | RTT p50 (us) | RTT p99 (us) | pump CPU / RTT (us) | idle CPU, 100 pumps (% core) | trickle CPU, 100 pumps (% core) |
|---|---:|---:|---:|---:|---:|
| blocking, 25ms (old) | 166.55 `[59.12–181.00]` | 756.17 `[257.00–4029.54]` | 111.93 `[52.10–115.48]` | 7.940 `[6.229–9.802]` | 40.98 `[31.82–69.37]` |
| inline TX | 47.86 `[22.41–128.74]` | 451.98 `[174.38–6805.71]` | 32.10 `[14.91–50.07]` | 0.225 `[0.161–0.289]` | 18.48 `[16.43–23.09]` |
| inline TX + 25us spin | 86.22 `[8.59–116.20]` | 1815.19 `[217.74–3792.88]` | 73.30 `[30.22–96.45]` | 0.211 `[0.163–0.257]` | 43.22 `[42.62–45.44]` |
| inline TX + 50us spin | 34.38 `[11.19–124.06]` | 165.72 `[121.55–3683.43]` | 66.99 `[54.89–116.39]` | 0.214 `[0.198–0.227]` | 69.87 `[64.63–74.78]` |
```

Run 2:

```text
=== L2 wakeup strategy: WardenShmNicPump + Switch local forwarding ===
trials=5 rtt=200+2000 x 64 B echo | idle/trickle: 100 pumps, 3 s window, trickle 1 frame/pump/10 ms
  trial 1 | blocking, 25ms (old)     | rtt p50= 164.66 us p99= 298.98 us cpu/rtt=112.66 us | idle= 6.950% | trickle= 43.62%
  trial 1 | inline TX                | rtt p50= 107.63 us p99= 160.09 us cpu/rtt= 39.98 us | idle= 0.196% | trickle= 12.76%
  trial 1 | inline TX + 25us spin    | rtt p50=  96.76 us p99= 151.83 us cpu/rtt= 87.69 us | idle= 0.210% | trickle= 39.01%
  trial 1 | inline TX + 50us spin    | rtt p50=  31.01 us p99= 120.84 us cpu/rtt= 57.35 us | idle= 0.216% | trickle= 67.02%
  trial 2 | blocking, 25ms (old)     | rtt p50= 164.69 us p99= 227.62 us cpu/rtt=110.42 us | idle= 6.913% | trickle= 49.48%
  trial 2 | inline TX                | rtt p50= 116.84 us p99= 174.99 us cpu/rtt= 46.90 us | idle= 0.209% | trickle= 14.86%
  trial 2 | inline TX + 25us spin    | rtt p50= 115.38 us p99= 182.23 us cpu/rtt= 96.84 us | idle= 0.195% | trickle= 44.73%
  trial 2 | inline TX + 50us spin    | rtt p50=  77.56 us p99=3491.05 us cpu/rtt= 86.78 us | idle= 0.210% | trickle= 65.60%
  trial 3 | blocking, 25ms (old)     | rtt p50= 160.03 us p99= 239.07 us cpu/rtt=107.26 us | idle= 5.376% | trickle= 41.00%
  trial 3 | inline TX                | rtt p50=  24.82 us p99= 412.59 us cpu/rtt= 25.00 us | idle= 0.182% | trickle= 18.58%
  trial 3 | inline TX + 25us spin    | rtt p50=  70.20 us p99=3161.28 us cpu/rtt= 70.11 us | idle= 0.190% | trickle= 41.76%
  trial 3 | inline TX + 50us spin    | rtt p50=  33.21 us p99= 147.10 us cpu/rtt= 71.23 us | idle= 0.204% | trickle= 70.41%
  trial 4 | blocking, 25ms (old)     | rtt p50=  73.70 us p99=2880.62 us cpu/rtt= 59.70 us | idle= 7.462% | trickle= 33.10%
  trial 4 | inline TX                | rtt p50=  26.81 us p99= 183.89 us cpu/rtt= 20.29 us | idle= 0.197% | trickle= 18.32%
  trial 4 | inline TX + 25us spin    | rtt p50=   7.03 us p99= 245.69 us cpu/rtt= 27.89 us | idle= 0.203% | trickle= 44.77%
  trial 4 | inline TX + 50us spin    | rtt p50=  37.73 us p99= 209.44 us cpu/rtt= 82.67 us | idle= 0.196% | trickle= 69.32%
  trial 5 | blocking, 25ms (old)     | rtt p50=  40.65 us p99= 683.72 us cpu/rtt= 50.46 us | idle= 7.452% | trickle= 48.93%
  trial 5 | inline TX                | rtt p50=  32.77 us p99= 641.83 us cpu/rtt= 24.49 us | idle= 0.187% | trickle= 13.66%
  trial 5 | inline TX + 25us spin    | rtt p50= 107.94 us p99= 165.61 us cpu/rtt= 92.37 us | idle= 0.196% | trickle= 39.32%
  trial 5 | inline TX + 50us spin    | rtt p50=  26.76 us p99= 125.19 us cpu/rtt= 44.99 us | idle= 0.190% | trickle= 65.87%

| Strategy | RTT p50 (us) | RTT p99 (us) | pump CPU / RTT (us) | idle CPU, 100 pumps (% core) | trickle CPU, 100 pumps (% core) |
|---|---:|---:|---:|---:|---:|
| blocking, 25ms (old) | 160.03 `[40.65–164.69]` | 298.98 `[227.62–2880.62]` | 107.26 `[50.46–112.66]` | 6.950 `[5.376–7.462]` | 43.62 `[33.10–49.48]` |
| inline TX | 32.77 `[24.82–116.84]` | 183.89 `[160.09–641.83]` | 25.00 `[20.29–46.90]` | 0.196 `[0.182–0.209]` | 14.86 `[12.76–18.58]` |
| inline TX + 25us spin | 96.76 `[7.03–115.38]` | 182.23 `[151.83–3161.28]` | 87.69 `[27.89–96.84]` | 0.196 `[0.190–0.210]` | 41.76 `[39.01–44.77]` |
| inline TX + 50us spin | 33.21 `[26.76–77.56]` | 147.10 `[120.84–3491.05]` | 71.23 `[44.99–86.78]` | 0.204 `[0.190–0.216]` | 67.02 `[65.60–70.41]` |
```
