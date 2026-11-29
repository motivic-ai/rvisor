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

---

## Intra-Region `RVTN` v2 Tunnel MAC: Encode + Verify Per Segment (`tunnel_mac_bench`)

What one intra-region tunnel datagram costs to authenticate: the sender builds `TunnelHeader (48 B) || payload || tag`, the receiver recomputes and checks the tag and copies the payload out, one thread, every candidate in the same run. Payloads: one 1,500 B segment, one 65,000 B super-frame (`MAX_TUNNEL_PAYLOAD_LEN`), and the same 65,000 B cut into 44 segments of at most 1,500 B (one MAC per segment). The two `crate path` rows run the real `encode_tunnel_datagram` + `decode_tunnel_datagram`; the others reproduce the same framing around each primitive. `pure-Rust HMAC-SHA256 (old)` is the RFC 2104 construction over the crate's own `Sha256`, i.e. what `hmac_sha256_parts` was before this change. AEAD "MAC only" rows put `header || payload` in the AAD with an empty plaintext; "encrypt" rows encrypt the payload with the header as AAD.

### Environment & Reproduction

- **Commit**: `2623bf4` (branch `net-tunnel-mac`)
- **Command**:
  ```bash
  cargo bench -p rvisor-worker-switch --bench tunnel_mac_bench
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `ring 0.17.14`
- **Build Profile**: `bench` (optimized)
- **OS / Kernel**: Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D (16 cores / 32 threads, `sha_ni` and `aes` CPU flags present), 78 GiB RAM
- **Repetitions**: 5 interleaved rounds per invocation (median `[min-max]` printed), 3 back-to-back invocations. The host was shared with other agents' builds (load average 18-23 on 32 threads during the runs).

### Summary (median ns per encode + verify; the three numbers are invocations 1 / 2 / 3)

| MAC | 1 x 1,500 B | 1 x 65,000 B | 44 x <=1,500 B |
|---|---:|---:|---:|
| crate path, no MAC (Layer 3 baseline) | 79 / 66 / 71 | 1,333 / 1,208 / 1,309 | 3,498 / 2,854 / 3,628 |
| pure-Rust HMAC-SHA256 (old) | **11,488 / 9,149 / 10,874** | 419,672 / 330,475 / 355,163 | 507,362 / 398,591 / 495,535 |
| `ring::hmac`, key built per packet (shipped) | **1,790 / 1,644 / 1,741** | 58,692 / 54,498 / 58,370 | 79,653 / 71,971 / 80,033 |
| crate path, HMAC-SHA256 (shipped, via `ring::hmac`) | 1,871 / 1,831 / 1,900 | 57,595 / 56,532 / 58,518 | 79,766 / 76,953 / 81,378 |
| `ring::hmac`, cached key | 1,700 / 1,602 / 1,720 | 57,626 / 55,136 / 57,877 | 76,266 / 68,216 / 73,348 |
| `ring` AES-128-GCM, MAC only | 1,815 / 1,745 / 1,984 | 70,027 / 69,723 / 82,589 | 78,501 / 75,711 / 87,722 |
| `ring` AES-128-GCM, encrypt | 458 / 439 / 534 | 10,887 / 10,967 / 13,213 | 19,046 / 19,036 / 24,574 |
| `ring` ChaCha20-Poly1305, MAC only | 995 / 975 / 1,134 | 28,697 / 27,698 / 31,558 | 46,002 / 43,015 / 49,975 |
| `ring` ChaCha20-Poly1305, encrypt | 1,344 / 1,288 / 1,445 | 41,507 / 40,932 / 44,314 | 60,839 / 56,155 / 61,891 |

### Decisions Guided by These Numbers

1. **The attribution holds.** The old pure-Rust HMAC costs 9.1-11.5 us per 1,500 B segment against 66-79 ns with no MAC. As a consistency check only (not a measurement of the end-to-end bench): `guest_tcp_3col` Layer 4 moves 2 MiB each way, about 1,450 MSS segments per direction, each one MAC'd once and verified once, so about 2,900 x 9.1 us = 26 ms of MAC work, against the 29.2 ms gap between the median Layer 3 trial (12.36 ms) and the median Layer 4 trial (41.57 ms) of the run at `80a056d` in `crates/rvisor-infra-edge/BENCHMARKS.md` section 6.
2. **Shipped: `ring::hmac` behind the existing `hmac_sha256_parts` / `verify_hmac_sha256_parts` in both `rvisor-worker-switch` and `rvisor-infra-edge`.** It is 5.6-6.4x faster per 1,500 B segment than the old code in every invocation, the gap is far wider than the spread, and the wire format, the tag, the key and the parity test are unchanged, so no version bump and no edge/switch lockstep risk. Policy state tokens and control-stream tokens, which go through the same functions, get the same speed-up.
3. **Cached `hmac::Key` vs building it per packet: not decided.** Cached is 1-5% faster at 1,500 B and the per-round spreads overlap in every invocation. Building the key per packet keeps `TunnelCrypto` and `EdgeRouterConfig` as plain key bytes, so that is what shipped.
4. **AES-128-GCM with the whole datagram as AAD (GMAC) is no faster than `ring::hmac`** (1,745-1,984 ns vs 1,644-1,790 ns): ring authenticates AAD on a slower path than ciphertext. ChaCha20-Poly1305 MAC-only is 1.5-1.8x faster than `ring::hmac`.
5. **AES-128-GCM encrypt is the fastest option by 3.3-3.9x over `ring::hmac`** (439-534 ns per 1,500 B) and would also add confidentiality, but it is not adopted here. It needs a new wire version (a per-datagram nonce or sequence on every intra-region frame and a 16 B tag in place of the 32 B HMAC), and it makes the region-wide `tunnel_key` depend on every switch and edge never repeating a nonce, across restarts too. A repeated GCM nonce exposes the authentication key and allows forgeries; HMAC has no such failure mode. If the end-to-end MAC cost is still significant after this change, this is the next candidate, with per-sender nonce prefixes and a key that is new for every process lifetime.
6. **One MAC per 65,000 B GSO super-frame is not adopted.** With `ring::hmac` it costs 54-59 us against 72-80 us for 44 per-segment MACs (about 25% less). But the tunnel never carries super-frames: `Switch` cuts inner TCP GSO frames into MSS segments (`segment_tcp_gso`) before UDP encapsulation, and each segment is its own datagram that the edge verifies and forwards on its own. A MAC over the super-frame would mean sending datagrams larger than the MTU (IP fragmentation on a real NIC), or the receiver putting the pieces back together before it can verify any of them.

### What Was Not Measured Here

- arm64 (ARMv8 SHA2 / AES instructions), and x86-64 CPUs without SHA-NI.
- More than one thread, and any network I/O: the numbers are CPU cost only.
- `UDP_SEGMENT` / `UDP_GRO` and the end-to-end effect, which is in `crates/rvisor-infra-edge/BENCHMARKS.md`.

### Raw Output (Summary Tables of 3 Invocations at `2623bf4`)

Each invocation also prints one line per round, case and payload; they are left out here.

```text
Invocation 1:
=== Encode + verify, single thread, 5 interleaved rounds: median [min-max] ns/op (payload Gbps at median) ===
| MAC | 1 x 1,500 B | 1 x 65,000 B | 44 x <=1,500 B |
|---|---:|---:|---:|
| crate path, no MAC (L3 baseline) | 79.3 [67.8-91.6] (151.34 Gbps) | 1332.8 [1214.9-1526.7] (390.17 Gbps) | 3498.1 [2746.2-4263.6] (148.65 Gbps) |
| crate path, HMAC-SHA256 (shipped) | 1870.5 [1766.6-2052.6] (6.42 Gbps) | 57595.1 [54962.6-60506.8] (9.03 Gbps) | 79765.5 [78995.3-88076.5] (6.52 Gbps) |
| pure-Rust HMAC-SHA256 (old) | 11487.7 [9570.9-12276.1] (1.04 Gbps) | 419672.4 [375610.5-435240.6] (1.24 Gbps) | 507362.2 [390892.8-548141.0] (1.02 Gbps) |
| ring::hmac, key per packet | 1789.7 [1620.6-1951.7] (6.70 Gbps) | 58692.3 [55805.2-61736.7] (8.86 Gbps) | 79652.8 [71376.6-83643.9] (6.53 Gbps) |
| ring::hmac, cached key | 1700.4 [1575.8-1822.6] (7.06 Gbps) | 57626.2 [54301.9-61195.3] (9.02 Gbps) | 76265.9 [67280.2-79801.2] (6.82 Gbps) |
| ring AES-128-GCM, MAC only | 1815.4 [1712.6-2099.6] (6.61 Gbps) | 70026.5 [68218.0-85129.2] (7.43 Gbps) | 78501.3 [75053.6-91180.5] (6.62 Gbps) |
| ring AES-128-GCM, encrypt | 458.3 [429.1-571.2] (26.18 Gbps) | 10887.1 [10659.6-14129.3] (47.76 Gbps) | 19046.3 [18735.3-25401.9] (27.30 Gbps) |
| ring ChaCha20-Poly1305, MAC only | 995.1 [975.8-1213.6] (12.06 Gbps) | 28696.8 [27211.2-34347.9] (18.12 Gbps) | 46002.4 [42294.9-52585.6] (11.30 Gbps) |
| ring ChaCha20-Poly1305, encrypt | 1344.1 [1273.4-1493.0] (8.93 Gbps) | 41506.7 [40355.2-49089.3] (12.53 Gbps) | 60838.7 [56296.4-66271.1] (8.55 Gbps) |
Invocation 2:
=== Encode + verify, single thread, 5 interleaved rounds: median [min-max] ns/op (payload Gbps at median) ===
| MAC | 1 x 1,500 B | 1 x 65,000 B | 44 x <=1,500 B |
|---|---:|---:|---:|
| crate path, no MAC (L3 baseline) | 66.4 [63.6-78.5] (180.80 Gbps) | 1208.4 [1177.1-1399.2] (430.31 Gbps) | 2854.1 [2566.4-4438.1] (182.19 Gbps) |
| crate path, HMAC-SHA256 (shipped) | 1830.5 [1739.0-1842.8] (6.56 Gbps) | 56531.5 [54997.1-56814.8] (9.20 Gbps) | 76952.7 [75922.7-78407.1] (6.76 Gbps) |
| pure-Rust HMAC-SHA256 (old) | 9149.0 [8966.0-10541.4] (1.31 Gbps) | 330475.1 [323418.8-366122.5] (1.57 Gbps) | 398590.8 [390245.0-407487.0] (1.30 Gbps) |
| ring::hmac, key per packet | 1643.9 [1624.0-1733.6] (7.30 Gbps) | 54497.7 [54332.4-55985.9] (9.54 Gbps) | 71971.0 [70502.4-75218.8] (7.23 Gbps) |
| ring::hmac, cached key | 1602.0 [1546.2-1674.9] (7.49 Gbps) | 55135.5 [54382.8-57206.6] (9.43 Gbps) | 68215.5 [67245.0-71747.9] (7.62 Gbps) |
| ring AES-128-GCM, MAC only | 1744.8 [1723.0-1850.6] (6.88 Gbps) | 69723.4 [68373.0-73169.8] (7.46 Gbps) | 75711.0 [75136.2-84427.6] (6.87 Gbps) |
| ring AES-128-GCM, encrypt | 439.3 [429.0-574.8] (27.31 Gbps) | 10967.2 [10553.3-14697.2] (47.41 Gbps) | 19035.7 [18511.0-26464.9] (27.32 Gbps) |
| ring ChaCha20-Poly1305, MAC only | 975.2 [954.1-1157.0] (12.30 Gbps) | 27697.9 [26757.5-32445.0] (18.77 Gbps) | 43015.0 [42101.6-50840.3] (12.09 Gbps) |
| ring ChaCha20-Poly1305, encrypt | 1288.3 [1264.3-1446.4] (9.31 Gbps) | 40932.4 [40340.6-43199.9] (12.70 Gbps) | 56154.7 [55324.7-61429.9] (9.26 Gbps) |
Invocation 3:
=== Encode + verify, single thread, 5 interleaved rounds: median [min-max] ns/op (payload Gbps at median) ===
| MAC | 1 x 1,500 B | 1 x 65,000 B | 44 x <=1,500 B |
|---|---:|---:|---:|
| crate path, no MAC (L3 baseline) | 70.8 [58.1-119.5] (169.38 Gbps) | 1308.8 [1161.4-1495.8] (397.30 Gbps) | 3628.0 [2538.6-5040.6] (143.33 Gbps) |
| crate path, HMAC-SHA256 (shipped) | 1899.8 [1758.1-2037.2] (6.32 Gbps) | 58518.4 [54807.6-64450.5] (8.89 Gbps) | 81377.9 [76290.3-92898.2] (6.39 Gbps) |
| pure-Rust HMAC-SHA256 (old) | 10873.6 [9023.3-12531.9] (1.10 Gbps) | 355163.1 [324747.3-468269.8] (1.46 Gbps) | 495534.7 [396367.8-570548.0] (1.05 Gbps) |
| ring::hmac, key per packet | 1740.5 [1652.9-1971.3] (6.89 Gbps) | 58369.7 [54810.0-64340.2] (8.91 Gbps) | 80032.5 [73981.1-82559.7] (6.50 Gbps) |
| ring::hmac, cached key | 1720.1 [1625.4-1795.1] (6.98 Gbps) | 57877.2 [54602.1-61037.2] (8.98 Gbps) | 73348.2 [67534.0-80113.4] (7.09 Gbps) |
| ring AES-128-GCM, MAC only | 1984.2 [1738.9-2115.5] (6.05 Gbps) | 82589.4 [70811.9-96497.0] (6.30 Gbps) | 87721.7 [76048.1-100182.1] (5.93 Gbps) |
| ring AES-128-GCM, encrypt | 533.8 [424.3-594.6] (22.48 Gbps) | 13213.1 [10574.3-15357.1] (39.35 Gbps) | 24574.3 [18404.5-26601.4] (21.16 Gbps) |
| ring ChaCha20-Poly1305, MAC only | 1133.8 [951.6-1180.6] (10.58 Gbps) | 31558.1 [26902.7-32772.3] (16.48 Gbps) | 49975.0 [42134.9-51161.1] (10.41 Gbps) |
| ring ChaCha20-Poly1305, encrypt | 1444.5 [1266.1-1558.2] (8.31 Gbps) | 44313.9 [40555.3-49647.1] (11.73 Gbps) | 61890.8 [55087.8-72189.7] (8.40 Gbps) |
```

## Switch Loop: Polling vs Event-Driven `Switch::run`

`Switch::run` replaces `run_until(stop, idle_sleep)`. One epoll set (`mio`) holds every
sandbox's TX ring wake fd (`rvisor-ring` `eventfd`, armed with the same Dekker handshake the
warden pump uses), the tunnel UDP socket, and a waker for registration changes and stop. The loop
blocks with no timeout while idle; it serves only the rings that signalled, one `tx_batch_size`
batch each per pass, and re-arms a ring when it comes up empty. Ports or transports without a wake
fd (`InMemoryNicPort`, `UnixNicPort`) are still polled, every 1 ms while idle. The switch has no
timers: lease fences, TTLs and straggler grace are read from the clock on the packet path.

### Environment & Reproduction

- **Commit**: `80e0ee6`
- **Command**: `cargo bench -p rvisor-worker-switch --bench switch_loop_bench`, run twice back to
  back (`5` trials each, every strategy in every trial, interleaved)
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`,
  `bench` profile
- **Machine**: x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB, Ubuntu 24.04 under
  WSL2, kernel `6.18.58.1-microsoft-standard-WSL2`, nested KVM
- **Host load**: shared with other agents building and benchmarking; 1-minute load average
  `23.68` and `16.55` at the start of the two runs
- **Topology**: sandboxes are bare `WardenShmNicHandle` endpoints on threads blocking on the ring
  `eventfd` (`spin_iters = 0`), so the rows differ only in the switch loop. Switch CPU comes from
  `/proc/self/task/*/schedstat` of the switch threads.
- **Rows**: `poll + 1 ms sleep` is the old production CLI loop; `poll + spin/yield/50us` is the
  switch pump `guest_tcp_3col` and `l2_wakeup_bench` used; `epoll run, N us spin` is `Switch::run`
  with `SwitchConfig::idle_spin = N us` (keep polling for `N` us after the last frame before
  blocking).

### Summary (median `[min–max]` over 5 trials; run 1 / run 2)

| Loop | local RTT p50 (us) | tunnel RTT p50 (us) | idle CPU, 100 sandboxes (% core) | trickle CPU, 100 x 1 frame / 10 ms (% core) | bulk 1,500 B, 1 pair (Gbps) | bulk, 8 pairs (Gbps) |
|---|---:|---:|---:|---:|---:|---:|
| poll + 1 ms sleep (old CLI) | 2232.42 `[2220.33–2249.72]` / 2223.25 `[17.90–2233.72]` | 3323.36 `[3307.22–3333.86]` / 3334.45 `[3252.23–3349.51]` | 1.804 `[1.596–2.325]` / 2.524 `[1.856–2.875]` | 5.13 `[4.89–5.74]` / 5.31 `[5.09–6.76]` | 8.71 / 6.75 | 7.81 / 5.70 |
| poll + spin/yield/50us (old bench) | 69.45 `[66.69–81.31]` / 71.56 `[16.35–81.56]` | 88.65 `[21.50–109.68]` / 93.52 `[27.11–107.34]` | 13.064 `[12.301–15.470]` / 13.942 `[13.378–14.506]` | 98.68 `[53.66–99.99]` / 99.77 `[98.90–99.97]` | 8.97 / 6.62 | 8.09 / 6.04 |
| **epoll run, no spin (default)** | **128.54** `[20.72–166.02]` / **134.18** `[19.00–171.01]` | **221.79** `[54.75–254.43]` / **247.71** `[43.33–279.40]` | **0.000** `[0.000–0.000]` / **0.000** `[0.000–0.000]` | **20.30** `[17.09–21.43]` / **18.95** `[17.61–20.09]` | 7.27 / 7.57 | 7.42 / 6.77 |
| epoll run, 25 us spin | 77.09 `[23.64–80.77]` / 74.14 `[66.00–86.72]` | 173.35 `[148.59–197.76]` / 195.40 `[184.71–210.41]` | 0.000 / 0.000 | 35.10 `[30.30–41.67]` / 33.94 `[28.85–34.85]` | 7.51 / 8.42 | 7.82 / 6.80 |
| epoll run, 50 us spin | 79.72 `[64.72–85.57]` / 70.78 `[18.23–79.83]` | 170.30 `[153.14–198.19]` / 179.43 `[149.54–198.31]` | 0.000 / 0.000 | 50.14 `[45.18–51.98]` / 47.54 `[45.23–49.45]` | 7.28 / 7.10 | 7.27 / 5.49 |
| epoll run, 100 us spin | 70.11 `[16.08–87.26]` / 72.11 `[19.50–86.62]` | 117.11 `[101.47–173.41]` / 110.50 `[99.46–253.94]` | 0.000 / 0.000 | 85.25 `[72.54–91.05]` / 78.09 `[75.10–87.77]` | 7.79 / 6.77 | 6.94 / 7.81 |

p99, switch CPU per round trip, bulk spreads and delivered fractions are in the raw output. Single
low trials (`16-25 us` local p50 in most rows) recur in every row and both runs; they look like
moments when the host kept the endpoint vCPUs awake, and they do not change any median.

### What this decides

- **`Switch::run` with no spin is the default** (`SwitchConfig::idle_spin = 0`). Against the old
  production loop it cuts local RTT p50 `~2,230 -> ~130 us` and tunnel RTT p50 `~3,330 ->
  ~220-250 us`, and idle CPU with 100 registered sandboxes from `1.8-2.5%` of a core (`1,000`
  wakeups/s) to `0.000%` in all 10 trials. Bulk is within spread of every other row.
- **What the old loop bought cheaply, and the new one does not**: under trickle traffic
  (10,000 frames/s spread over 100 sandboxes) the 1 ms sleep batched ~10 frames per wakeup
  (`5-7%` of a core); `Switch::run` wakes per frame (`17-21%`). That is the price of not adding up
  to 1 ms per hop.
- **Spin windows trade CPU for RTT, monotonically**: each step (`25`, `50`, `100` us) costs
  `~15-35` points of a core under trickle; `100 us` brings tunnel RTT down to the spinning pump's
  (`~110` vs `~90 us`), and any spin brings local RTT to the spinning pump's (`~70-80 us`; spread
  overlaps across the three spin settings). Idle stays at `0%` with any spin, since spinning only
  follows traffic. `idle_spin` stays a knob, off by default as in the warden pump
  (`WardenNicPumpConfig::rx_spin`, PR `#310`); turning it on is a latency/CPU policy call.
- **One thread is enough for now**: 8 sender/receiver pairs through one switch deliver the same
  aggregate as 1 pair (`~6-8 Gbps` of 1,500 B frames, `~0.5-0.65 Mpps`) in every row, so that is
  the single-thread ceiling. The guest path tops out at `~2.4 Gbps` at Layer 2
  (`guest_tcp_3col`), well below it. Per-core shards wait until a workload gets near it.

### Not measured here

- No arm64 run, no bare-metal run; the per-wake cost (`~30-60 us` of switch CPU per local round
  trip with two wakes) is this nested-virtualised host's and will differ on bare metal.
- Endpoints are bare ring handles, not `WardenShmNicPump` + `NetStack`; the guest-level effect is
  in `crates/rvisor-infra-edge/BENCHMARKS.md` (section 10).

### Raw Output

```text
# run 1 commit 80e0ee6 start=2026-11-29T18:06:47Z load=23.68 23.02 20.72
=== Switch loop: polling vs epoll, same run ===
trials=5 rtt=100+1000 x 64 B | bulk 100000 x 1,500 B over 1 and 8 pairs | idle 100 sandboxes, 3 s
  trial 1 | poll + 1 ms sleep (old CLI)        | local p50= 2249.72 p99= 2709.82 cpu/rtt=  91.62 us | tunnel p50= 3331.79 p99= 4450.05 cpu/rtt= 199.69 us | bulk 1p=  7.40 Gbps (100.0%) 8p=  7.48 Gbps (100.0%) | idle=  2.233% trickle=  5.74%
  trial 1 | poll + spin/yield/50us (old bench) | local p50=   81.31 p99=  155.27 cpu/rtt=  87.82 us | tunnel p50=  109.68 p99=  171.24 cpu/rtt= 223.82 us | bulk 1p=  7.69 Gbps (99.9%) 8p=  6.04 Gbps (100.0%) | idle= 15.470% trickle= 53.66%
  trial 1 | epoll run, no spin                 | local p50=  166.02 p99=  283.77 cpu/rtt=  53.77 us | tunnel p50=   54.75 p99=  465.16 cpu/rtt=  85.44 us | bulk 1p=  6.79 Gbps (83.6%) 8p=  2.02 Gbps (99.8%) | idle=  0.000% trickle= 20.43%
  trial 1 | epoll run, 25 us spin              | local p50=   77.09 p99=  200.18 cpu/rtt=  80.75 us | tunnel p50=  173.35 p99=  309.06 cpu/rtt= 219.10 us | bulk 1p=  7.51 Gbps (100.0%) 8p=  7.65 Gbps (100.0%) | idle=  0.000% trickle= 30.30%
  trial 1 | epoll run, 50 us spin              | local p50=   85.57 p99=  191.82 cpu/rtt=  88.72 us | tunnel p50=  198.19 p99=  331.29 cpu/rtt= 289.70 us | bulk 1p=  7.37 Gbps (100.0%) 8p=  5.39 Gbps (100.0%) | idle=  0.000% trickle= 47.38%
  trial 1 | epoll run, 100 us spin             | local p50=   16.08 p99=  209.80 cpu/rtt=  19.76 us | tunnel p50=  173.41 p99=  812.26 cpu/rtt= 196.40 us | bulk 1p=  6.29 Gbps (93.0%) 8p=  5.67 Gbps (100.0%) | idle=  0.000% trickle= 86.01%
  trial 2 | poll + 1 ms sleep (old CLI)        | local p50= 2244.91 p99= 2432.45 cpu/rtt=  89.80 us | tunnel p50= 3333.86 p99= 4456.77 cpu/rtt= 204.33 us | bulk 1p=  8.38 Gbps (100.0%) 8p=  7.81 Gbps (100.0%) | idle=  2.325% trickle=  5.13%
  trial 2 | poll + spin/yield/50us (old bench) | local p50=   66.69 p99=  128.61 cpu/rtt=  71.81 us | tunnel p50=   88.65 p99=  152.98 cpu/rtt= 191.93 us | bulk 1p=  8.98 Gbps (100.0%) 8p=  9.20 Gbps (100.0%) | idle= 13.064% trickle= 99.92%
  trial 2 | epoll run, no spin                 | local p50=  128.54 p99=  218.40 cpu/rtt=  57.91 us | tunnel p50=  227.95 p99=  359.48 cpu/rtt= 150.11 us | bulk 1p= 10.24 Gbps (100.0%) 8p=  7.23 Gbps (100.0%) | idle=  0.000% trickle= 20.30%
  trial 2 | epoll run, 25 us spin              | local p50=   79.34 p99=  187.44 cpu/rtt=  80.52 us | tunnel p50=  197.76 p99=  368.92 cpu/rtt= 236.36 us | bulk 1p=  9.52 Gbps (100.0%) 8p=  8.46 Gbps (100.0%) | idle=  0.000% trickle= 31.04%
  trial 2 | epoll run, 50 us spin              | local p50=   79.72 p99=  170.32 cpu/rtt=  81.73 us | tunnel p50=  168.91 p99=  470.76 cpu/rtt= 184.84 us | bulk 1p=  5.97 Gbps (77.5%) 8p=  7.50 Gbps (100.0%) | idle=  0.000% trickle= 45.18%
  trial 2 | epoll run, 100 us spin             | local p50=   87.26 p99=  416.23 cpu/rtt=  90.92 us | tunnel p50=  117.11 p99=  232.00 cpu/rtt= 242.07 us | bulk 1p=  8.08 Gbps (99.8%) 8p=  6.94 Gbps (99.9%) | idle=  0.000% trickle= 72.54%
  trial 3 | poll + 1 ms sleep (old CLI)        | local p50= 2229.40 p99= 2432.61 cpu/rtt=  78.04 us | tunnel p50= 3318.24 p99= 4426.80 cpu/rtt= 180.55 us | bulk 1p=  8.71 Gbps (100.0%) 8p=  7.25 Gbps (100.0%) | idle=  1.596% trickle=  4.89%
  trial 3 | poll + spin/yield/50us (old bench) | local p50=   69.45 p99=  107.20 cpu/rtt=  71.98 us | tunnel p50=   21.50 p99=   58.83 cpu/rtt=  40.27 us | bulk 1p=  6.29 Gbps (99.4%) 8p=  5.58 Gbps (100.0%) | idle= 12.777% trickle= 99.99%
  trial 3 | epoll run, no spin                 | local p50=  115.18 p99=  203.58 cpu/rtt=  51.06 us | tunnel p50=  209.14 p99=  355.05 cpu/rtt= 138.52 us | bulk 1p= 10.92 Gbps (100.0%) 8p=  8.03 Gbps (100.0%) | idle=  0.000% trickle= 21.43%
  trial 3 | epoll run, 25 us spin              | local p50=   70.60 p99=  177.38 cpu/rtt=  71.93 us | tunnel p50=  153.12 p99=  315.41 cpu/rtt= 202.52 us | bulk 1p= 10.57 Gbps (100.0%) 8p= 10.23 Gbps (100.0%) | idle=  0.000% trickle= 41.67%
  trial 3 | epoll run, 50 us spin              | local p50=   64.72 p99=  135.65 cpu/rtt=  69.30 us | tunnel p50=  153.14 p99=  278.27 cpu/rtt= 243.69 us | bulk 1p= 10.21 Gbps (100.0%) 8p=  8.43 Gbps (100.0%) | idle=  0.000% trickle= 51.98%
  trial 3 | epoll run, 100 us spin             | local p50=   21.48 p99=  980.88 cpu/rtt=  42.93 us | tunnel p50=  122.39 p99= 2348.42 cpu/rtt= 220.87 us | bulk 1p=  7.79 Gbps (92.2%) 8p=  8.88 Gbps (100.0%) | idle=  0.000% trickle= 91.05%
  trial 4 | poll + 1 ms sleep (old CLI)        | local p50= 2220.33 p99= 2330.97 cpu/rtt=  74.25 us | tunnel p50= 3307.22 p99= 4422.21 cpu/rtt= 172.83 us | bulk 1p= 10.27 Gbps (100.0%) 8p=  8.19 Gbps (100.0%) | idle=  1.804% trickle=  5.17%
  trial 4 | poll + spin/yield/50us (old bench) | local p50=   75.55 p99=  137.27 cpu/rtt=  79.94 us | tunnel p50=  100.09 p99=  177.84 cpu/rtt= 215.74 us | bulk 1p=  8.97 Gbps (100.0%) 8p=  8.09 Gbps (100.0%) | idle= 14.425% trickle= 97.36%
  trial 4 | epoll run, no spin                 | local p50=   20.72 p99=  262.39 cpu/rtt=  27.62 us | tunnel p50=  254.43 p99=  741.67 cpu/rtt= 151.10 us | bulk 1p=  6.74 Gbps (100.0%) 8p=  7.42 Gbps (100.0%) | idle=  0.000% trickle= 17.09%
  trial 4 | epoll run, 25 us spin              | local p50=   23.64 p99=  111.97 cpu/rtt=  23.41 us | tunnel p50=  148.59 p99= 1397.29 cpu/rtt= 132.66 us | bulk 1p=  2.53 Gbps (88.0%) 8p=  2.44 Gbps (97.7%) | idle=  0.000% trickle= 35.13%
  trial 4 | epoll run, 50 us spin              | local p50=   82.06 p99=  136.34 cpu/rtt=  83.69 us | tunnel p50=  192.69 p99=  311.16 cpu/rtt= 284.16 us | bulk 1p=  7.28 Gbps (96.3%) 8p=  6.48 Gbps (100.0%) | idle=  0.000% trickle= 50.14%
  trial 4 | epoll run, 100 us spin             | local p50=   70.11 p99=  123.32 cpu/rtt=  76.01 us | tunnel p50=  101.47 p99=  172.70 cpu/rtt= 207.84 us | bulk 1p=  7.50 Gbps (100.0%) 8p=  6.86 Gbps (99.4%) | idle=  0.000% trickle= 79.54%
  trial 5 | poll + 1 ms sleep (old CLI)        | local p50= 2232.42 p99= 2340.77 cpu/rtt=  80.26 us | tunnel p50= 3323.36 p99= 4441.63 cpu/rtt= 185.51 us | bulk 1p=  9.28 Gbps (100.0%) 8p=  8.48 Gbps (100.0%) | idle=  1.788% trickle=  5.11%
  trial 5 | poll + spin/yield/50us (old bench) | local p50=   68.41 p99=  124.17 cpu/rtt=  67.98 us | tunnel p50=   82.76 p99=  141.05 cpu/rtt= 176.00 us | bulk 1p= 10.35 Gbps (100.0%) 8p=  9.85 Gbps (100.0%) | idle= 12.301% trickle= 98.68%
  trial 5 | epoll run, no spin                 | local p50=  129.40 p99=  218.50 cpu/rtt=  56.93 us | tunnel p50=  221.79 p99=  378.61 cpu/rtt= 147.01 us | bulk 1p=  7.27 Gbps (99.1%) 8p=  7.56 Gbps (100.0%) | idle=  0.000% trickle= 18.76%
  trial 5 | epoll run, 25 us spin              | local p50=   80.77 p99=  189.19 cpu/rtt=  83.86 us | tunnel p50=  193.25 p99=  337.23 cpu/rtt= 233.51 us | bulk 1p=  7.29 Gbps (96.4%) 8p=  7.82 Gbps (100.0%) | idle=  0.000% trickle= 35.10%
  trial 5 | epoll run, 50 us spin              | local p50=   73.03 p99=  144.62 cpu/rtt=  76.15 us | tunnel p50=  170.30 p99=  259.22 cpu/rtt= 263.86 us | bulk 1p=  6.47 Gbps (86.3%) 8p=  7.27 Gbps (100.0%) | idle=  0.000% trickle= 51.83%
  trial 5 | epoll run, 100 us spin             | local p50=   83.97 p99=  125.31 cpu/rtt=  84.00 us | tunnel p50=  105.98 p99=  164.41 cpu/rtt= 215.92 us | bulk 1p=  8.06 Gbps (100.0%) 8p=  7.51 Gbps (100.0%) | idle=  0.000% trickle= 85.25%

| Loop | local RTT p50 (us) | local RTT p99 (us) | switch CPU / local RTT (us) | tunnel RTT p50 (us) | tunnel RTT p99 (us) | switch CPU / tunnel RTT (us) | bulk 1 pair (Gbps) | bulk 8 pairs (Gbps) | idle CPU, 100 sandboxes (% core) | trickle CPU, 100 x 1 frame / 10 ms (% core) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| poll + 1 ms sleep (old CLI) | 2232.42 `[2220.33–2249.72]` | 2432.45 `[2330.97–2709.82]` | 80.26 `[74.25–91.62]` | 3323.36 `[3307.22–3333.86]` | 4441.63 `[4422.21–4456.77]` | 185.51 `[172.83–204.33]` | 8.71 `[7.40–10.27]` | 7.81 `[7.25–8.48]` | 1.804 `[1.596–2.325]` | 5.13 `[4.89–5.74]` |
| poll + spin/yield/50us (old bench) | 69.45 `[66.69–81.31]` | 128.61 `[107.20–155.27]` | 71.98 `[67.98–87.82]` | 88.65 `[21.50–109.68]` | 152.98 `[58.83–177.84]` | 191.93 `[40.27–223.82]` | 8.97 `[6.29–10.35]` | 8.09 `[5.58–9.85]` | 13.064 `[12.301–15.470]` | 98.68 `[53.66–99.99]` |
| epoll run, no spin | 128.54 `[20.72–166.02]` | 218.50 `[203.58–283.77]` | 53.77 `[27.62–57.91]` | 221.79 `[54.75–254.43]` | 378.61 `[355.05–741.67]` | 147.01 `[85.44–151.10]` | 7.27 `[6.74–10.92]` | 7.42 `[2.02–8.03]` | 0.000 `[0.000–0.000]` | 20.30 `[17.09–21.43]` |
| epoll run, 25 us spin | 77.09 `[23.64–80.77]` | 187.44 `[111.97–200.18]` | 80.52 `[23.41–83.86]` | 173.35 `[148.59–197.76]` | 337.23 `[309.06–1397.29]` | 219.10 `[132.66–236.36]` | 7.51 `[2.53–10.57]` | 7.82 `[2.44–10.23]` | 0.000 `[0.000–0.000]` | 35.10 `[30.30–41.67]` |
| epoll run, 50 us spin | 79.72 `[64.72–85.57]` | 144.62 `[135.65–191.82]` | 81.73 `[69.30–88.72]` | 170.30 `[153.14–198.19]` | 311.16 `[259.22–470.76]` | 263.86 `[184.84–289.70]` | 7.28 `[5.97–10.21]` | 7.27 `[5.39–8.43]` | 0.000 `[0.000–0.000]` | 50.14 `[45.18–51.98]` |
| epoll run, 100 us spin | 70.11 `[16.08–87.26]` | 209.80 `[123.32–980.88]` | 76.01 `[19.76–90.92]` | 117.11 `[101.47–173.41]` | 232.00 `[164.41–2348.42]` | 215.92 `[196.40–242.07]` | 7.79 `[6.29–8.08]` | 6.94 `[5.67–8.88]` | 0.000 `[0.000–0.000]` | 85.25 `[72.54–91.05]` |

bulk delivered % (median [min–max]):
  poll + 1 ms sleep (old CLI)        1 pair 100.0 `[100.0–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  poll + spin/yield/50us (old bench) 1 pair 100.0 `[99.4–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  epoll run, no spin                 1 pair 100.0 `[83.6–100.0]` | 8 pairs 100.0 `[99.8–100.0]`
  epoll run, 25 us spin              1 pair 100.0 `[88.0–100.0]` | 8 pairs 100.0 `[97.7–100.0]`
  epoll run, 50 us spin              1 pair 96.3 `[77.5–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  epoll run, 100 us spin             1 pair 99.8 `[92.2–100.0]` | 8 pairs 100.0 `[99.4–100.0]`
exit 0
```

```text
# run 2 commit 80e0ee6 start=2026-11-29T18:11:25Z load=16.55 18.82 19.56
=== Switch loop: polling vs epoll, same run ===
trials=5 rtt=100+1000 x 64 B | bulk 100000 x 1,500 B over 1 and 8 pairs | idle 100 sandboxes, 3 s
  trial 1 | poll + 1 ms sleep (old CLI)        | local p50= 2233.72 p99= 2477.06 cpu/rtt=  82.35 us | tunnel p50= 3334.45 p99= 4504.36 cpu/rtt= 201.64 us | bulk 1p=  1.73 Gbps (37.1%) 8p=  4.21 Gbps (99.8%) | idle=  2.644% trickle=  6.76%
  trial 1 | poll + spin/yield/50us (old bench) | local p50=   77.82 p99=  128.11 cpu/rtt=  80.51 us | tunnel p50=  107.34 p99=  159.47 cpu/rtt= 215.99 us | bulk 1p=  6.62 Gbps (94.2%) 8p=  6.04 Gbps (98.0%) | idle= 14.506% trickle= 99.75%
  trial 1 | epoll run, no spin                 | local p50=  162.13 p99=  233.61 cpu/rtt=  68.73 us | tunnel p50=  279.40 p99=  437.17 cpu/rtt= 177.47 us | bulk 1p=  6.91 Gbps (93.3%) 8p=  3.50 Gbps (100.0%) | idle=  0.000% trickle= 19.18%
  trial 1 | epoll run, 25 us spin              | local p50=   86.72 p99=  199.99 cpu/rtt=  87.57 us | tunnel p50=  210.41 p99=  577.86 cpu/rtt= 239.49 us | bulk 1p=  7.00 Gbps (100.0%) 8p=  6.47 Gbps (100.0%) | idle=  0.000% trickle= 28.85%
  trial 1 | epoll run, 50 us spin              | local p50=   22.97 p99=  142.46 cpu/rtt=  21.05 us | tunnel p50=  162.38 p99= 3813.42 cpu/rtt= 157.52 us | bulk 1p=  2.77 Gbps (65.6%) 8p=  3.42 Gbps (98.8%) | idle=  0.000% trickle= 45.23%
  trial 1 | epoll run, 100 us spin             | local p50=   19.50 p99=  215.44 cpu/rtt=  36.53 us | tunnel p50=  110.50 p99=  247.93 cpu/rtt= 230.22 us | bulk 1p=  6.77 Gbps (98.4%) 8p=  7.87 Gbps (100.0%) | idle=  0.000% trickle= 75.10%
  trial 2 | poll + 1 ms sleep (old CLI)        | local p50= 2214.40 p99= 3644.55 cpu/rtt=  56.37 us | tunnel p50= 3330.19 p99= 6512.32 cpu/rtt= 200.93 us | bulk 1p=  6.75 Gbps (93.6%) 8p=  2.70 Gbps (99.9%) | idle=  2.267% trickle=  5.87%
  trial 2 | poll + spin/yield/50us (old bench) | local p50=   81.56 p99=  133.82 cpu/rtt=  83.96 us | tunnel p50=   27.11 p99=  157.36 cpu/rtt=  65.17 us | bulk 1p=  2.98 Gbps (68.0%) 8p=  4.25 Gbps (100.0%) | idle= 13.942% trickle= 98.90%
  trial 2 | epoll run, no spin                 | local p50=   19.00 p99=  188.40 cpu/rtt=  10.38 us | tunnel p50=   43.33 p99=  331.23 cpu/rtt=  38.69 us | bulk 1p=  4.60 Gbps (77.9%) 8p=  6.43 Gbps (100.0%) | idle=  0.000% trickle= 17.61%
  trial 2 | epoll run, 25 us spin              | local p50=   66.00 p99=  247.19 cpu/rtt=  53.23 us | tunnel p50=  195.40 p99=  393.20 cpu/rtt= 235.20 us | bulk 1p=  7.42 Gbps (99.4%) 8p=  6.80 Gbps (100.0%) | idle=  0.000% trickle= 33.94%
  trial 2 | epoll run, 50 us spin              | local p50=   70.78 p99=  155.24 cpu/rtt=  74.32 us | tunnel p50=  179.43 p99=  269.98 cpu/rtt= 262.44 us | bulk 1p=  8.11 Gbps (100.0%) 8p=  6.43 Gbps (100.0%) | idle=  0.000% trickle= 47.08%
  trial 2 | epoll run, 100 us spin             | local p50=   25.76 p99=  163.05 cpu/rtt=  47.31 us | tunnel p50=  253.94 p99= 1015.49 cpu/rtt= 237.12 us | bulk 1p=  3.21 Gbps (78.5%) 8p=  2.96 Gbps (98.1%) | idle=  0.000% trickle= 84.97%
  trial 3 | poll + 1 ms sleep (old CLI)        | local p50= 2232.39 p99= 2456.12 cpu/rtt=  80.82 us | tunnel p50= 3252.23 p99= 7299.51 cpu/rtt= 198.85 us | bulk 1p=  2.85 Gbps (85.8%) 8p=  6.10 Gbps (100.0%) | idle=  2.875% trickle=  5.28%
  trial 3 | poll + spin/yield/50us (old bench) | local p50=   16.35 p99=   70.02 cpu/rtt=  21.02 us | tunnel p50=   30.59 p99=  180.44 cpu/rtt=  93.75 us | bulk 1p=  2.23 Gbps (97.6%) 8p=  2.45 Gbps (99.7%) | idle= 14.166% trickle= 99.97%
  trial 3 | epoll run, no spin                 | local p50=  134.18 p99=  234.96 cpu/rtt=  58.94 us | tunnel p50=  247.71 p99=  347.89 cpu/rtt= 158.00 us | bulk 1p=  8.47 Gbps (99.8%) 8p=  6.77 Gbps (100.0%) | idle=  0.000% trickle= 18.95%
  trial 3 | epoll run, 25 us spin              | local p50=   70.18 p99=  158.28 cpu/rtt=  73.43 us | tunnel p50=  184.71 p99=  310.49 cpu/rtt= 224.46 us | bulk 1p=  9.61 Gbps (100.0%) 8p=  6.43 Gbps (100.0%) | idle=  0.000% trickle= 34.85%
  trial 3 | epoll run, 50 us spin              | local p50=   18.23 p99=  137.32 cpu/rtt=  22.84 us | tunnel p50=  149.54 p99=  344.18 cpu/rtt= 152.14 us | bulk 1p=  2.87 Gbps (54.8%) 8p=  4.77 Gbps (99.4%) | idle=  0.000% trickle= 49.45%
  trial 3 | epoll run, 100 us spin             | local p50=   86.62 p99=  237.31 cpu/rtt=  81.82 us | tunnel p50=  127.24 p99=  296.63 cpu/rtt= 264.99 us | bulk 1p=  6.59 Gbps (92.7%) 8p=  7.81 Gbps (100.0%) | idle=  0.000% trickle= 78.09%
  trial 4 | poll + 1 ms sleep (old CLI)        | local p50=   17.90 p99= 3369.97 cpu/rtt=  14.63 us | tunnel p50= 3349.51 p99= 4519.44 cpu/rtt= 221.85 us | bulk 1p=  7.63 Gbps (99.8%) 8p=  7.15 Gbps (100.0%) | idle=  2.524% trickle=  5.31%
  trial 4 | poll + spin/yield/50us (old bench) | local p50=   65.86 p99=  131.19 cpu/rtt=  68.48 us | tunnel p50=   93.52 p99=  159.20 cpu/rtt= 191.86 us | bulk 1p= 10.35 Gbps (100.0%) 8p=  8.33 Gbps (100.0%) | idle= 13.378% trickle= 99.77%
  trial 4 | epoll run, no spin                 | local p50=  171.01 p99=  353.43 cpu/rtt=  71.45 us | tunnel p50=  262.76 p99=  391.19 cpu/rtt= 164.69 us | bulk 1p=  7.57 Gbps (100.0%) 8p=  7.98 Gbps (100.0%) | idle=  0.000% trickle= 18.18%
  trial 4 | epoll run, 25 us spin              | local p50=   74.14 p99=  184.69 cpu/rtt=  76.04 us | tunnel p50=  195.93 p99=  327.32 cpu/rtt= 232.54 us | bulk 1p=  8.42 Gbps (100.0%) 8p=  8.79 Gbps (100.0%) | idle=  0.000% trickle= 34.08%
  trial 4 | epoll run, 50 us spin              | local p50=   75.76 p99=  161.43 cpu/rtt=  79.13 us | tunnel p50=  186.95 p99=  295.52 cpu/rtt= 272.94 us | bulk 1p=  8.24 Gbps (100.0%) 8p=  5.49 Gbps (99.8%) | idle=  0.000% trickle= 48.26%
  trial 4 | epoll run, 100 us spin             | local p50=   75.63 p99=  133.70 cpu/rtt=  77.46 us | tunnel p50=  104.98 p99=  191.54 cpu/rtt= 218.02 us | bulk 1p=  7.65 Gbps (99.9%) 8p=  8.23 Gbps (100.0%) | idle=  0.000% trickle= 87.77%
  trial 5 | poll + 1 ms sleep (old CLI)        | local p50= 2223.25 p99= 2347.02 cpu/rtt=  79.08 us | tunnel p50= 3348.35 p99= 6751.04 cpu/rtt= 226.43 us | bulk 1p= 10.27 Gbps (100.0%) 8p=  5.70 Gbps (98.9%) | idle=  1.856% trickle=  5.09%
  trial 5 | poll + spin/yield/50us (old bench) | local p50=   71.56 p99=  119.70 cpu/rtt=  75.97 us | tunnel p50=   97.75 p99=  146.25 cpu/rtt= 200.00 us | bulk 1p=  9.22 Gbps (100.0%) 8p=  7.84 Gbps (100.0%) | idle= 13.676% trickle= 99.96%
  trial 5 | epoll run, no spin                 | local p50=  132.06 p99=  219.03 cpu/rtt=  57.32 us | tunnel p50=  240.38 p99=  356.93 cpu/rtt= 153.32 us | bulk 1p=  9.54 Gbps (100.0%) 8p=  9.27 Gbps (100.0%) | idle=  0.000% trickle= 20.09%
  trial 5 | epoll run, 25 us spin              | local p50=   80.74 p99=  212.60 cpu/rtt=  82.03 us | tunnel p50=  187.03 p99=  300.98 cpu/rtt= 225.04 us | bulk 1p=  8.81 Gbps (100.0%) 8p=  6.85 Gbps (100.0%) | idle=  0.000% trickle= 30.30%
  trial 5 | epoll run, 50 us spin              | local p50=   79.83 p99=  158.38 cpu/rtt=  82.91 us | tunnel p50=  198.31 p99=  369.40 cpu/rtt= 289.17 us | bulk 1p=  7.10 Gbps (100.0%) 8p=  6.34 Gbps (100.0%) | idle=  0.000% trickle= 47.54%
  trial 5 | epoll run, 100 us spin             | local p50=   72.11 p99=  132.48 cpu/rtt=  75.72 us | tunnel p50=   99.46 p99=  163.61 cpu/rtt= 209.33 us | bulk 1p=  9.90 Gbps (100.0%) 8p=  5.93 Gbps (100.0%) | idle=  0.000% trickle= 78.05%

| Loop | local RTT p50 (us) | local RTT p99 (us) | switch CPU / local RTT (us) | tunnel RTT p50 (us) | tunnel RTT p99 (us) | switch CPU / tunnel RTT (us) | bulk 1 pair (Gbps) | bulk 8 pairs (Gbps) | idle CPU, 100 sandboxes (% core) | trickle CPU, 100 x 1 frame / 10 ms (% core) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| poll + 1 ms sleep (old CLI) | 2223.25 `[17.90–2233.72]` | 2477.06 `[2347.02–3644.55]` | 79.08 `[14.63–82.35]` | 3334.45 `[3252.23–3349.51]` | 6512.32 `[4504.36–7299.51]` | 201.64 `[198.85–226.43]` | 6.75 `[1.73–10.27]` | 5.70 `[2.70–7.15]` | 2.524 `[1.856–2.875]` | 5.31 `[5.09–6.76]` |
| poll + spin/yield/50us (old bench) | 71.56 `[16.35–81.56]` | 128.11 `[70.02–133.82]` | 75.97 `[21.02–83.96]` | 93.52 `[27.11–107.34]` | 159.20 `[146.25–180.44]` | 191.86 `[65.17–215.99]` | 6.62 `[2.23–10.35]` | 6.04 `[2.45–8.33]` | 13.942 `[13.378–14.506]` | 99.77 `[98.90–99.97]` |
| epoll run, no spin | 134.18 `[19.00–171.01]` | 233.61 `[188.40–353.43]` | 58.94 `[10.38–71.45]` | 247.71 `[43.33–279.40]` | 356.93 `[331.23–437.17]` | 158.00 `[38.69–177.47]` | 7.57 `[4.60–9.54]` | 6.77 `[3.50–9.27]` | 0.000 `[0.000–0.000]` | 18.95 `[17.61–20.09]` |
| epoll run, 25 us spin | 74.14 `[66.00–86.72]` | 199.99 `[158.28–247.19]` | 76.04 `[53.23–87.57]` | 195.40 `[184.71–210.41]` | 327.32 `[300.98–577.86]` | 232.54 `[224.46–239.49]` | 8.42 `[7.00–9.61]` | 6.80 `[6.43–8.79]` | 0.000 `[0.000–0.000]` | 33.94 `[28.85–34.85]` |
| epoll run, 50 us spin | 70.78 `[18.23–79.83]` | 155.24 `[137.32–161.43]` | 74.32 `[21.05–82.91]` | 179.43 `[149.54–198.31]` | 344.18 `[269.98–3813.42]` | 262.44 `[152.14–289.17]` | 7.10 `[2.77–8.24]` | 5.49 `[3.42–6.43]` | 0.000 `[0.000–0.000]` | 47.54 `[45.23–49.45]` |
| epoll run, 100 us spin | 72.11 `[19.50–86.62]` | 163.05 `[132.48–237.31]` | 75.72 `[36.53–81.82]` | 110.50 `[99.46–253.94]` | 247.93 `[163.61–1015.49]` | 230.22 `[209.33–264.99]` | 6.77 `[3.21–9.90]` | 7.81 `[2.96–8.23]` | 0.000 `[0.000–0.000]` | 78.09 `[75.10–87.77]` |

bulk delivered % (median [min–max]):
  poll + 1 ms sleep (old CLI)        1 pair 93.6 `[37.1–100.0]` | 8 pairs 99.9 `[98.9–100.0]`
  poll + spin/yield/50us (old bench) 1 pair 97.6 `[68.0–100.0]` | 8 pairs 100.0 `[98.0–100.0]`
  epoll run, no spin                 1 pair 99.8 `[77.9–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  epoll run, 25 us spin              1 pair 100.0 `[99.4–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  epoll run, 50 us spin              1 pair 100.0 `[54.8–100.0]` | 8 pairs 99.8 `[98.8–100.0]`
  epoll run, 100 us spin             1 pair 98.4 `[78.5–100.0]` | 8 pairs 100.0 `[98.1–100.0]`
exit 0
```

