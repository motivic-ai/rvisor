# `rvisor-worker-switch` Benchmarks

## Environment & Reproduction

- **Commit**: `1379c5ca0fa06c151d8b6042c538b1e848877bf1` (`1379c5c`)
- **Command**:
  ```bash
  cargo bench -p rvisor-worker-switch --bench switch_dataplane_bench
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

### Native arm64 Run (Issue `#373`)

One invocation, run by the orchestrator on a rented machine and posted on issue `#373`. The
x86-64 column repeats the medians above so both can be read in one place. It is a different
host, kernel and commit: not a comparison, and a gap between the columns decides nothing.

- **Command**: `cargo bench -q -p rvisor-worker-switch --bench nic_ring_bench` under
  `timeout 1500`, from a clean clone of `main`. Exit `0`.
- **Commit**: `3cd2f55`
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- **Machine**: rented native arm64, Neoverse-V1 (Graviton3), 8 vCPUs, 30 GiB, 4 KiB pages, Linux
  `7.0.0-1018-aws`, Ubuntu 24.04.5. Nothing else ran on it.
- **Repetitions**: one, so there is no spread.

| Case | arm64, this run | x86-64 median above (`c2d92a7`; different host, not a comparison) |
|---|---:|---:|
| 64 KiB GSO, `InMemoryNicPort`, Gbps | 237.41 | 629.39 |
| 64 KiB GSO, `SharedMemNicPort` 0-alloc, Gbps | 145.93 | 219.12 |
| 64 KiB GSO, `SharedMemNicPort` via `NicPort::tx_dequeue_batch`, Gbps | 18.61 | 23.26 |
| 64 KiB GSO, `UnixNicPort`, Gbps | 19.29 | 19.57 |
| 1,500 B batches, `SharedMemNicPort`, Mpps | 3.232 | 8.644 |
| 1,500 B batches, `InMemoryNicPort`, Mpps | 1.638 | 3.513 |
| 1,500 B batches, `UnixNicPort`, Mpps | 0.497 | 0.753 |
| 64 B round trip, `SharedMemNicPort` spin, p50 / p99 us | 0.68 / 4.06 | 0.21 / 4.10 |
| 64 B round trip, `InMemoryNicPort` spin, p50 / p99 us | 1.04 / 6.42 | 0.35 / 0.56 |
| 64 B round trip, `SharedMemNicPort` `eventfd` `spin=0`, p50 / p99 us | 8.75 / 12.87 | 51.72 / 99.26 |
| 64 B round trip, `SharedMemNicPort` `eventfd` idle 50 us, p50 / p99 us | 9.12 / 13.71 | 51.80 / 117.03 |
| 64 B round trip, `UnixNicPort`, p50 / p99 us | 10.51 / 14.27 | 30.54 / 54.17 |
| Cutover drain of 64 frames, `SharedMemNicPort`, p50 / p99 us | 13.28 / 19.38 | 5.77 / 8.59 |
| Cutover drain of 64 frames, `UnixNicPort`, p50 / p99 us | 1.43 / 1.85 | 1.66 / 3.30 |
| Cutover drain of 64 frames, `InMemoryNicPort`, p50 / p99 us | 0.55 / 0.60 | 0.22 / 0.28 |

What it decides, comparing rows of this one invocation:

1. **Decision 1 holds on arm64.** `SharedMemNicPort` moves 1,500 B batches at 6.5x `UnixNicPort`
   and 2.0x `InMemoryNicPort`, and its spinning 64 B round trip is 0.68 us against
   `UnixNicPort`'s 10.51 us.
2. **Decision 2 holds.** The 0-alloc receive path carries 64 KiB frames at 145.93 Gbps against
   18.61 Gbps through the allocating `NicPort::tx_dequeue_batch`, which is level with
   `UnixNicPort` (19.29 Gbps).
3. **Decision 3 holds in substance, not in its figure.** Draining 64 queued frames out of shared
   memory took 13.28 us p50 / 19.38 us p99 here, not under 10 us. It is still microseconds.
4. **Nothing closer is settled.** A blocking `eventfd` round trip (8.75 us) and a Unix stream
   round trip (10.51 us) are near each other, and one run has no spread to judge that by.

Not run: a second invocation; warden and switch in separate processes (threads of one process
here, as above); 64 KiB pages (the machine has 4 KiB pages).

<details>
<summary>Machine facts printed by the setup step (verbatim from issue 373)</summary>

```text
net.core.rmem_max = 4194304
net.core.wmem_max = 4194304
step=sysctl exit=0
7.0.0-1018-aws
4096
CPU(s):                                  8
Model name:                              Neoverse-V1
Flags:                                   fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp cpuid asimdrdm jscvt fcma lrcpc dcpop sha3 sm3 sm4 asimddp sha512 sve asimdfhm dit uscat ilrcpc flagm paca pacg dcpodp svei8mm svebf16 i8mm bf16 dgh rng
               total        used        free      shared  buff/cache   available
Mem:              30           1          26           0           3          29
PRETTY_NAME="Ubuntu 24.04.5 LTS"
rustc 1.100.0 (0ef1bc386 2026-11-09)
```

</details>

<details>
<summary>Raw output: <code>nic_ring_bench</code> on native arm64 at <code>3cd2f55</code> (verbatim from issue 373)</summary>

```text
=== rvisor-worker-switch nic_ring_bench ===
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:49:1
   |
49 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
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
=== rvisor-worker-switch NIC Transport Benchmark (InMemory vs SharedMem vs Unix) ===

=== 1. 64 KiB GSO Throughput (8192 x 65596 B frames, 2-thread TX -> Switch) ===
  InMemoryNicPort            |   237.41 Gbps |   2210.4 ns/frame | bytes=537362432
  SharedMemNicPort (NicPort) |    18.61 Gbps |  28198.4 ns/frame | bytes=537362432
  SharedMemNicPort (0-alloc) |   145.93 Gbps |   3596.1 ns/frame | bytes=537362432
  UnixNicPort                |    19.29 Gbps |  27206.6 ns/frame | bytes=537362432

=== 2. 1,500 B MTU Batch Throughput (100000 x 1500 B frames, batch=32) ===
  InMemoryNicPort  |   1.638 Mpps |   19.65 Gbps | elapsed=0.061s
  SharedMemNicPort |   3.232 Mpps |   38.78 Gbps | elapsed=0.031s
  UnixNicPort      |   0.497 Mpps |    5.97 Gbps | elapsed=0.201s

=== 3. 64 B Ping-Pong Round-Trip Latency (p50 / p99 us) ===
  InMemoryNicPort (spin)                 | n=10000 | mean=   1.52 us | p50=   1.04 us | p99=   6.42 us
  SharedMemNicPort (spin=4096)           | n=10000 | mean=   0.75 us | p50=   0.68 us | p99=   4.06 us
  SharedMemNicPort (eventfd spin=0)      | n= 5000 | mean=   8.90 us | p50=   8.75 us | p99=  12.87 us
  SharedMemNicPort (eventfd-idle 50us)   | n= 1000 | mean=   9.34 us | p50=   9.12 us | p99=  13.71 us
  UnixNicPort (framed unix stream)       | n= 5000 | mean=   9.93 us | p50=  10.51 us | p99=  14.27 us

=== 4. Live-Move Cutover Drain Latency (64 queued x 1,500 B RX frames) ===
  InMemoryNicPort  | n= 500 | p50=   0.55 us (   8.6 ns/frame) | p99=   0.60 us
  SharedMemNicPort | n= 500 | p50=  13.28 us ( 207.6 ns/frame) | p99=  19.38 us
  UnixNicPort      | n= 200 | p50=   1.43 us (  22.4 ns/frame) | p99=   1.85 us
step=nic_ring_bench exit=0
```

</details>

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

### Native arm64 Run (Issue `#373`)

One invocation of 5 interleaved trials, run by the orchestrator on a rented machine and posted
on issue `#373`. The x86-64 columns repeat the medians above so both can be read in one place.
They come from a different, loaded host and another commit: not a comparison, and a gap between
the columns decides nothing.

- **Command**: `ulimit -n 65536`, then
  `cargo bench -q -p rvisor-worker-switch --bench l2_wakeup_bench` under `timeout 1500`, from a
  clean clone of `main`. Exit `0`.
- **Commit**: `c41fb73`. The other five benchmarks of issue `#373` ran at `3cd2f55` on a first
  machine of the same shape. There this one exited `101`: the session's soft open-file limit was
  1024 and the idle window panicked with "Too many open files" (output below). It ran again alone
  on a second machine after `main` had moved. No commit between `3cd2f55` and `c41fb73` touches
  `crates/rvisor-worker-switch` or `crates/rvisor-ring`; `c41fb73` changes `rvisor-protocol`, but
  only by adding warden control messages the switch does not use.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- **Machine**: rented native arm64, Neoverse-V1, 8 vCPUs, 30 GiB, 4 KiB pages, Linux
  `7.0.0-1018-aws`, Ubuntu 24.04.5. Nothing else ran on it.
- **Open files**: 100 idle pumps hold 14 descriptors each (counted on x86-64 Linux 6.18). The
  benchmark now reads its soft limit from `/proc/self/limits` before measuring and exits `1`
  with the limit it needs (1,436 as counted there) when the limit is lower.

| Strategy | RTT p50 (us) | RTT p99 (us) | pump CPU / RTT (us) | idle CPU, 100 pumps (% core) | trickle CPU, 100 pumps (% core) |
|---|---:|---:|---:|---:|---:|
| blocking, 25ms (old) | 21.84 `[21.50–22.06]` | 29.16 `[28.10–29.78]` | 18.13 `[17.61–18.82]` | 1.167 `[1.159–1.223]` | 8.52 `[8.42–8.77]` |
| inline TX | 15.56 `[15.48–15.73]` | 22.67 `[21.72–23.03]` | 8.95 `[8.61–9.24]` | 0.061 `[0.058–0.061]` | 3.93 `[3.87–3.98]` |
| inline TX + 25us spin | 7.07 `[7.00–7.10]` | 13.40 `[12.59–13.97]` | 14.83 `[14.63–14.85]` | 0.059 `[0.059–0.061]` | 29.05 `[28.97–29.06]` |
| inline TX + 50us spin | 7.07 `[6.89–7.25]` | 13.59 `[12.28–14.52]` | 14.65 `[14.36–14.72]` | 0.060 `[0.058–0.065]` | 54.06 `[54.04–54.07]` |

The x86-64 medians above (`d1eb164`, run 1 / run 2; different host, not a comparison):

| Strategy | RTT p50 (us) | pump CPU / RTT (us) | idle CPU (% core) | trickle CPU (% core) |
|---|---:|---:|---:|---:|
| blocking, 25ms (old) | 166.55 / 160.03 | 111.93 / 107.26 | 7.940 / 6.950 | 40.98 / 43.62 |
| inline TX | 47.86 / 32.77 | 32.10 / 25.00 | 0.225 / 0.196 | 18.48 / 14.86 |
| inline TX + 25us spin | 86.22 / 96.76 | 73.30 / 87.69 | 0.211 / 0.196 | 43.22 / 41.76 |
| inline TX + 50us spin | 34.38 / 33.21 | 66.99 / 71.23 | 0.214 / 0.204 | 69.87 / 67.02 |

What it decides, comparing rows of this one invocation (spreads are over its 5 trials):

1. **Decisions 1 and 2 hold on a quiet arm64 machine.** Inline TX against the old pump: RTT p50
   15.56 against 21.84 us, pump CPU per round trip 8.95 against 18.13 us, 100 idle pumps 0.061%
   against 1.167% of a core, trickle 3.93% against 8.52%. No spread overlaps in any column. The
   RTT gain is beyond spread here, which the loaded x86-64 host could not show.
2. **Decision 3 (RX spin off) does not meet the condition it set for being reopened** (a quiet
   bare-metal host; this rented 8-vCPU machine is not known to be bare metal), but on a quiet host
   a 25 us spin window halves RTT p50, 7.07
   `[7.00–7.10]` against 15.56 `[15.48–15.73]` us. The price in the same run is 14.83 against
   8.95 us of pump CPU per round trip and 29.05% against 3.93% of a core for 100 trickling pumps
   (7.4x). A 50 us window gives the same RTT for 54.06% of a core, so it has no case. The default
   (`rx_spin = 0`) is not changed by this record: it is one invocation on one machine, and the
   trade is 8.5 us per round trip against CPU spent spinning in every sandbox that receives
   traffic.

Not run: a second invocation; this benchmark on the same machine and commit as the other five;
warden and switch in separate processes; the production switch loop (the bench's switch thread
spins); 64 KiB pages.

<details>
<summary>Raw output: <code>l2_wakeup_bench</code> on native arm64 at <code>c41fb73</code>, open-file limit raised (verbatim from issue 373)</summary>

```text
open files before: soft 1024 hard 1048576
open files now: soft 65536
=== rvisor-worker-switch l2_wakeup_bench ===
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
=== L2 wakeup strategy: WardenShmNicPump + Switch local forwarding ===
trials=5 rtt=200+2000 x 64 B echo | idle/trickle: 100 pumps, 3 s window, trickle 1 frame/pump/10 ms
  trial 1 | blocking, 25ms (old)     | rtt p50=  21.84 us p99=  28.10 us cpu/rtt= 18.13 us | idle= 1.223% | trickle=  8.77%
  trial 1 | inline TX                | rtt p50=  15.48 us p99=  22.74 us cpu/rtt=  9.24 us | idle= 0.058% | trickle=  3.97%
  trial 1 | inline TX + 25us spin    | rtt p50=   7.00 us p99=  13.40 us cpu/rtt= 14.63 us | idle= 0.059% | trickle= 29.05%
  trial 1 | inline TX + 50us spin    | rtt p50=   7.25 us p99=  13.03 us cpu/rtt= 14.72 us | idle= 0.059% | trickle= 54.06%
  trial 2 | blocking, 25ms (old)     | rtt p50=  21.50 us p99=  29.42 us cpu/rtt= 17.61 us | idle= 1.167% | trickle=  8.48%
  trial 2 | inline TX                | rtt p50=  15.57 us p99=  22.45 us cpu/rtt=  8.95 us | idle= 0.061% | trickle=  3.87%
  trial 2 | inline TX + 25us spin    | rtt p50=   7.10 us p99=  12.59 us cpu/rtt= 14.83 us | idle= 0.059% | trickle= 28.97%
  trial 2 | inline TX + 50us spin    | rtt p50=   7.07 us p99=  12.28 us cpu/rtt= 14.70 us | idle= 0.058% | trickle= 54.07%
  trial 3 | blocking, 25ms (old)     | rtt p50=  22.06 us p99=  29.16 us cpu/rtt= 18.82 us | idle= 1.163% | trickle=  8.42%
  trial 3 | inline TX                | rtt p50=  15.56 us p99=  21.72 us cpu/rtt=  8.61 us | idle= 0.061% | trickle=  3.98%
  trial 3 | inline TX + 25us spin    | rtt p50=   7.07 us p99=  13.97 us cpu/rtt= 14.85 us | idle= 0.059% | trickle= 29.05%
  trial 3 | inline TX + 50us spin    | rtt p50=   7.11 us p99=  13.59 us cpu/rtt= 14.65 us | idle= 0.061% | trickle= 54.07%
  trial 4 | blocking, 25ms (old)     | rtt p50=  22.00 us p99=  29.78 us cpu/rtt= 18.72 us | idle= 1.159% | trickle=  8.77%
  trial 4 | inline TX                | rtt p50=  15.73 us p99=  23.03 us cpu/rtt=  9.21 us | idle= 0.059% | trickle=  3.89%
  trial 4 | inline TX + 25us spin    | rtt p50=   7.04 us p99=  12.72 us cpu/rtt= 14.67 us | idle= 0.059% | trickle= 29.06%
  trial 4 | inline TX + 50us spin    | rtt p50=   6.89 us p99=  14.52 us cpu/rtt= 14.36 us | idle= 0.060% | trickle= 54.04%
  trial 5 | blocking, 25ms (old)     | rtt p50=  21.52 us p99=  28.55 us cpu/rtt= 17.77 us | idle= 1.168% | trickle=  8.52%
  trial 5 | inline TX                | rtt p50=  15.51 us p99=  22.67 us cpu/rtt=  8.64 us | idle= 0.061% | trickle=  3.93%
  trial 5 | inline TX + 25us spin    | rtt p50=   7.09 us p99=  13.47 us cpu/rtt= 14.83 us | idle= 0.061% | trickle= 29.01%
  trial 5 | inline TX + 50us spin    | rtt p50=   7.07 us p99=  14.23 us cpu/rtt= 14.63 us | idle= 0.065% | trickle= 54.06%

| Strategy | RTT p50 (us) | RTT p99 (us) | pump CPU / RTT (us) | idle CPU, 100 pumps (% core) | trickle CPU, 100 pumps (% core) |
|---|---:|---:|---:|---:|---:|
| blocking, 25ms (old) | 21.84 `[21.50–22.06]` | 29.16 `[28.10–29.78]` | 18.13 `[17.61–18.82]` | 1.167 `[1.159–1.223]` | 8.52 `[8.42–8.77]` |
| inline TX | 15.56 `[15.48–15.73]` | 22.67 `[21.72–23.03]` | 8.95 `[8.61–9.24]` | 0.061 `[0.058–0.061]` | 3.93 `[3.87–3.98]` |
| inline TX + 25us spin | 7.07 `[7.00–7.10]` | 13.40 `[12.59–13.97]` | 14.83 `[14.63–14.85]` | 0.059 `[0.059–0.061]` | 29.05 `[28.97–29.06]` |
| inline TX + 50us spin | 7.07 `[6.89–7.25]` | 13.59 `[12.28–14.52]` | 14.65 `[14.36–14.72]` | 0.060 `[0.058–0.065]` | 54.06 `[54.04–54.07]` |
step=l2_wakeup_bench exit=0
```

</details>

<details>
<summary>Raw output: the first attempt at <code>3cd2f55</code>, soft open-file limit 1024, exit 101 (verbatim from issue 373)</summary>

```text
=== rvisor-worker-switch l2_wakeup_bench ===
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:49:1
   |
49 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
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
=== L2 wakeup strategy: WardenShmNicPump + Switch local forwarding ===
trials=5 rtt=200+2000 x 64 B echo | idle/trickle: 100 pumps, 3 s window, trickle 1 frame/pump/10 ms

thread 'main' (4107) panicked at crates/rvisor-worker-switch/benches/l2_wakeup_bench.rs:390:10:
idle pump: Ring(Io(Os { code: 24, kind: TooManyOpenFiles, message: "Too many open files" }))
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
error: bench failed, to rerun pass `-p rvisor-worker-switch --bench l2_wakeup_bench`
step=l2_wakeup_bench exit=101
```

</details>

### What Was Not Measured Here

- Bare-metal Linux: wakeup cost under WSL2 nested virtualisation is likely much higher than
  bare metal, which inflates every hop this change removes. One native arm64 run on a rented
  machine is recorded above.
- A quiet host: other agents were compiling throughout (load figures above).
- Cross-process warden/switch (`SCM_RIGHTS`); both pumps and the switch run in one process.
- The production switch loop: when this was measured `Switch` had no blocking wait (`run_until`
  slept 1 ms, the bench loop spins), so the switch hop here is a spinning thread. `Switch::run`
  (PR `#342`, `## Switch Loop` below) now blocks in epoll.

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

### Native arm64 Run (Issue `#373`)

One invocation of 5 interleaved rounds, run by the orchestrator on a rented machine and posted
on issue `#373`. The x86-64 column repeats the three invocations above so both can be read in
one place. It is a different host, kernel and commit: not a comparison, and a gap between the
columns decides nothing.

- **Command**: `cargo bench -q -p rvisor-worker-switch --bench tunnel_mac_bench` under
  `timeout 1500`, from a clean clone of `main`. Exit `0`.
- **Commit**: `3cd2f55`
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- **Machine**: rented native arm64, Neoverse-V1 (Graviton3), 8 vCPUs, 30 GiB, 4 KiB pages, Linux
  `7.0.0-1018-aws`, Ubuntu 24.04.5. CPU flags include `aes pmull sha1 sha2 sha3 sha512`. Nothing
  else ran on it.
- **Repetitions**: one invocation; median `[min-max]` over its 5 rounds, ns per encode + verify.

| MAC | arm64, 1 x 1,500 B | arm64, 1 x 65,000 B | arm64, 44 x <=1,500 B | x86-64 above, 1 x 1,500 B (`2623bf4`, invocations 1 / 2 / 3; different host, not a comparison) |
|---|---:|---:|---:|---:|
| crate path, no MAC (Layer 3 baseline) | 135.4 `[135.1-135.6]` | 2,479.3 `[2,478.8-2,490.0]` | 6,128.1 `[6,123.1-6,135.9]` | 79 / 66 / 71 |
| pure-Rust HMAC-SHA256 (old) | 15,853.4 `[15,851.6-15,854.2]` | 567,617.1 `[567,507.1-567,857.3]` | 689,393.6 `[689,262.1-690,277.8]` | 11,488 / 9,149 / 10,874 |
| `ring::hmac`, key built per packet | 2,489.1 `[2,480.2-2,489.9]` | 81,680.6 `[81,668.2-81,694.8]` | 108,821.3 `[108,447.3-108,889.7]` | 1,790 / 1,644 / 1,741 |
| crate path, HMAC-SHA256 (shipped, via `ring::hmac`) | 2,616.5 `[2,611.9-2,618.4]` | 81,450.0 `[81,443.4-81,464.5]` | 113,967.2 `[113,883.7-114,128.2]` | 1,871 / 1,831 / 1,900 |
| `ring::hmac`, cached key | 2,376.1 `[2,366.9-2,379.0]` | 81,565.9 `[81,559.7-81,583.6]` | 103,828.6 `[103,639.3-103,983.5]` | 1,700 / 1,602 / 1,720 |
| `ring` AES-128-GCM, MAC only | 3,339.8 `[3,338.0-3,342.3]` | 134,250.2 `[134,112.1-134,424.4]` | 145,542.0 `[145,425.6-145,581.1]` | 1,815 / 1,745 / 1,984 |
| `ring` AES-128-GCM, encrypt | 1,067.2 `[1,066.4-1,067.8]` | 30,202.3 `[30,187.3-30,233.0]` | 47,109.1 `[46,922.0-47,113.8]` | 458 / 439 / 534 |
| `ring` ChaCha20-Poly1305, MAC only | 1,953.6 `[1,949.9-1,958.9]` | 55,687.4 `[55,670.8-55,715.6]` | 85,344.1 `[85,232.7-85,446.4]` | 995 / 975 / 1,134 |
| `ring` ChaCha20-Poly1305, encrypt | 3,220.2 `[3,217.8-3,221.8]` | 110,100.9 `[110,088.8-110,251.2]` | 140,176.0 `[140,158.4-140,207.4]` | 1,344 / 1,288 / 1,445 |

What it decides, comparing rows of this one invocation against the numbered decisions above:

1. **Decision 2 (`ring::hmac` shipped) holds on arm64.** The crate path costs 2,616.5 ns per
   1,500 B segment against 15,853.4 ns for the old pure-Rust HMAC, 6.1x, with round spreads
   under 0.3% of either. The MAC is 95% of the crate path's per-segment cost (135.4 ns without).
2. **Decision 3 (cached key or key per packet) reads differently here, and stays undecided.** The
   cached key is 4.5% faster at 1,500 B (2,376.1 against 2,489.1 ns) and 4.6% at 44 segments,
   and the round spreads do not overlap, where on x86-64 they did. One invocation on one
   machine; what shipped is unchanged.
3. **Decision 4 holds.** AES-128-GCM over AAD only costs 34% more than `ring::hmac`
   here (3,339.8 against 2,489.1 ns). ChaCha20-Poly1305 MAC-only is 1.27x faster than `ring::hmac`.
4. **Decision 5 is unchanged.** AES-128-GCM encrypt is still the fastest row, 2.3x faster than
   `ring::hmac` (1,067.2 ns). The reasons it is not adopted are about nonces, not speed.
5. **Decision 6 is unchanged.** One MAC over a 65,000 B super-frame costs 25% less than 44
   per-segment MACs (81,680.6 against 108,821.3 ns), as on x86-64, and the tunnel still never
   carries a super-frame.

Not run: a second invocation, so there is no spread between invocations; more than one thread;
any network I/O; an arm64 CPU without the SHA2 and AES instructions.

<details>
<summary>Raw output: <code>tunnel_mac_bench</code> on native arm64 at <code>3cd2f55</code> (verbatim from issue 373)</summary>

```text
=== rvisor-worker-switch tunnel_mac_bench ===
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:49:1
   |
49 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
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
round 1 | crate path, no MAC (L3 baseline)   | 1 x 1,500 B  |      135.1 ns/op |   88.80 Gbps
round 1 | crate path, no MAC (L3 baseline)   | 1 x 65,000 B |     2490.0 ns/op |  208.84 Gbps
round 1 | crate path, no MAC (L3 baseline)   | 44 x <=1,500 B |     6134.2 ns/op |   84.77 Gbps
round 1 | crate path, HMAC-SHA256 (shipped)  | 1 x 1,500 B  |     2611.9 ns/op |    4.59 Gbps
round 1 | crate path, HMAC-SHA256 (shipped)  | 1 x 65,000 B |    81446.7 ns/op |    6.38 Gbps
round 1 | crate path, HMAC-SHA256 (shipped)  | 44 x <=1,500 B |   113883.7 ns/op |    4.57 Gbps
round 1 | pure-Rust HMAC-SHA256 (old)        | 1 x 1,500 B  |    15852.2 ns/op |    0.76 Gbps
round 1 | pure-Rust HMAC-SHA256 (old)        | 1 x 65,000 B |   567621.5 ns/op |    0.92 Gbps
round 1 | pure-Rust HMAC-SHA256 (old)        | 44 x <=1,500 B |   689264.9 ns/op |    0.75 Gbps
round 1 | ring::hmac, key per packet         | 1 x 1,500 B  |     2480.2 ns/op |    4.84 Gbps
round 1 | ring::hmac, key per packet         | 1 x 65,000 B |    81693.4 ns/op |    6.37 Gbps
round 1 | ring::hmac, key per packet         | 44 x <=1,500 B |   108447.3 ns/op |    4.79 Gbps
round 1 | ring::hmac, cached key             | 1 x 1,500 B  |     2366.9 ns/op |    5.07 Gbps
round 1 | ring::hmac, cached key             | 1 x 65,000 B |    81569.1 ns/op |    6.37 Gbps
round 1 | ring::hmac, cached key             | 44 x <=1,500 B |   103737.7 ns/op |    5.01 Gbps
round 1 | ring AES-128-GCM, MAC only         | 1 x 1,500 B  |     3338.0 ns/op |    3.59 Gbps
round 1 | ring AES-128-GCM, MAC only         | 1 x 65,000 B |   134112.1 ns/op |    3.88 Gbps
round 1 | ring AES-128-GCM, MAC only         | 44 x <=1,500 B |   145425.6 ns/op |    3.58 Gbps
round 1 | ring AES-128-GCM, encrypt          | 1 x 1,500 B  |     1066.4 ns/op |   11.25 Gbps
round 1 | ring AES-128-GCM, encrypt          | 1 x 65,000 B |    30187.3 ns/op |   17.23 Gbps
round 1 | ring AES-128-GCM, encrypt          | 44 x <=1,500 B |    46922.0 ns/op |   11.08 Gbps
round 1 | ring ChaCha20-Poly1305, MAC only   | 1 x 1,500 B  |     1949.9 ns/op |    6.15 Gbps
round 1 | ring ChaCha20-Poly1305, MAC only   | 1 x 65,000 B |    55670.8 ns/op |    9.34 Gbps
round 1 | ring ChaCha20-Poly1305, MAC only   | 44 x <=1,500 B |    85232.7 ns/op |    6.10 Gbps
round 1 | ring ChaCha20-Poly1305, encrypt    | 1 x 1,500 B  |     3217.8 ns/op |    3.73 Gbps
round 1 | ring ChaCha20-Poly1305, encrypt    | 1 x 65,000 B |   110185.0 ns/op |    4.72 Gbps
round 1 | ring ChaCha20-Poly1305, encrypt    | 44 x <=1,500 B |   140177.4 ns/op |    3.71 Gbps
round 2 | crate path, no MAC (L3 baseline)   | 1 x 1,500 B  |      135.6 ns/op |   88.51 Gbps
round 2 | crate path, no MAC (L3 baseline)   | 1 x 65,000 B |     2479.3 ns/op |  209.74 Gbps
round 2 | crate path, no MAC (L3 baseline)   | 44 x <=1,500 B |     6128.1 ns/op |   84.86 Gbps
round 2 | crate path, HMAC-SHA256 (shipped)  | 1 x 1,500 B  |     2616.7 ns/op |    4.59 Gbps
round 2 | crate path, HMAC-SHA256 (shipped)  | 1 x 65,000 B |    81450.0 ns/op |    6.38 Gbps
round 2 | crate path, HMAC-SHA256 (shipped)  | 44 x <=1,500 B |   113967.2 ns/op |    4.56 Gbps
round 2 | pure-Rust HMAC-SHA256 (old)        | 1 x 1,500 B  |    15854.2 ns/op |    0.76 Gbps
round 2 | pure-Rust HMAC-SHA256 (old)        | 1 x 65,000 B |   567507.1 ns/op |    0.92 Gbps
round 2 | pure-Rust HMAC-SHA256 (old)        | 44 x <=1,500 B |   690277.8 ns/op |    0.75 Gbps
round 2 | ring::hmac, key per packet         | 1 x 1,500 B  |     2489.9 ns/op |    4.82 Gbps
round 2 | ring::hmac, key per packet         | 1 x 65,000 B |    81668.2 ns/op |    6.37 Gbps
round 2 | ring::hmac, key per packet         | 44 x <=1,500 B |   108791.7 ns/op |    4.78 Gbps
round 2 | ring::hmac, cached key             | 1 x 1,500 B  |     2376.5 ns/op |    5.05 Gbps
round 2 | ring::hmac, cached key             | 1 x 65,000 B |    81565.1 ns/op |    6.38 Gbps
round 2 | ring::hmac, cached key             | 44 x <=1,500 B |   103828.6 ns/op |    5.01 Gbps
round 2 | ring AES-128-GCM, MAC only         | 1 x 1,500 B  |     3341.4 ns/op |    3.59 Gbps
round 2 | ring AES-128-GCM, MAC only         | 1 x 65,000 B |   134182.0 ns/op |    3.88 Gbps
round 2 | ring AES-128-GCM, MAC only         | 44 x <=1,500 B |   145581.1 ns/op |    3.57 Gbps
round 2 | ring AES-128-GCM, encrypt          | 1 x 1,500 B  |     1067.8 ns/op |   11.24 Gbps
round 2 | ring AES-128-GCM, encrypt          | 1 x 65,000 B |    30212.7 ns/op |   17.21 Gbps
round 2 | ring AES-128-GCM, encrypt          | 44 x <=1,500 B |    47112.1 ns/op |   11.04 Gbps
round 2 | ring ChaCha20-Poly1305, MAC only   | 1 x 1,500 B  |     1953.6 ns/op |    6.14 Gbps
round 2 | ring ChaCha20-Poly1305, MAC only   | 1 x 65,000 B |    55687.4 ns/op |    9.34 Gbps
round 2 | ring ChaCha20-Poly1305, MAC only   | 44 x <=1,500 B |    85344.1 ns/op |    6.09 Gbps
round 2 | ring ChaCha20-Poly1305, encrypt    | 1 x 1,500 B  |     3220.2 ns/op |    3.73 Gbps
round 2 | ring ChaCha20-Poly1305, encrypt    | 1 x 65,000 B |   110251.2 ns/op |    4.72 Gbps
round 2 | ring ChaCha20-Poly1305, encrypt    | 44 x <=1,500 B |   140176.0 ns/op |    3.71 Gbps
round 3 | crate path, no MAC (L3 baseline)   | 1 x 1,500 B  |      135.4 ns/op |   88.64 Gbps
round 3 | crate path, no MAC (L3 baseline)   | 1 x 65,000 B |     2478.8 ns/op |  209.78 Gbps
round 3 | crate path, no MAC (L3 baseline)   | 44 x <=1,500 B |     6123.1 ns/op |   84.92 Gbps
round 3 | crate path, HMAC-SHA256 (shipped)  | 1 x 1,500 B  |     2618.4 ns/op |    4.58 Gbps
round 3 | crate path, HMAC-SHA256 (shipped)  | 1 x 65,000 B |    81464.5 ns/op |    6.38 Gbps
round 3 | crate path, HMAC-SHA256 (shipped)  | 44 x <=1,500 B |   114018.9 ns/op |    4.56 Gbps
round 3 | pure-Rust HMAC-SHA256 (old)        | 1 x 1,500 B  |    15851.6 ns/op |    0.76 Gbps
round 3 | pure-Rust HMAC-SHA256 (old)        | 1 x 65,000 B |   567857.3 ns/op |    0.92 Gbps
round 3 | pure-Rust HMAC-SHA256 (old)        | 44 x <=1,500 B |   689469.7 ns/op |    0.75 Gbps
round 3 | ring::hmac, key per packet         | 1 x 1,500 B  |     2489.1 ns/op |    4.82 Gbps
round 3 | ring::hmac, key per packet         | 1 x 65,000 B |    81694.8 ns/op |    6.37 Gbps
round 3 | ring::hmac, key per packet         | 44 x <=1,500 B |   108821.3 ns/op |    4.78 Gbps
round 3 | ring::hmac, cached key             | 1 x 1,500 B  |     2379.0 ns/op |    5.04 Gbps
round 3 | ring::hmac, cached key             | 1 x 65,000 B |    81565.9 ns/op |    6.38 Gbps
round 3 | ring::hmac, cached key             | 44 x <=1,500 B |   103983.5 ns/op |    5.00 Gbps
round 3 | ring AES-128-GCM, MAC only         | 1 x 1,500 B  |     3342.3 ns/op |    3.59 Gbps
round 3 | ring AES-128-GCM, MAC only         | 1 x 65,000 B |   134424.4 ns/op |    3.87 Gbps
round 3 | ring AES-128-GCM, MAC only         | 44 x <=1,500 B |   145542.0 ns/op |    3.57 Gbps
round 3 | ring AES-128-GCM, encrypt          | 1 x 1,500 B  |     1067.7 ns/op |   11.24 Gbps
round 3 | ring AES-128-GCM, encrypt          | 1 x 65,000 B |    30202.3 ns/op |   17.22 Gbps
round 3 | ring AES-128-GCM, encrypt          | 44 x <=1,500 B |    47113.8 ns/op |   11.04 Gbps
round 3 | ring ChaCha20-Poly1305, MAC only   | 1 x 1,500 B  |     1953.5 ns/op |    6.14 Gbps
round 3 | ring ChaCha20-Poly1305, MAC only   | 1 x 65,000 B |    55680.5 ns/op |    9.34 Gbps
round 3 | ring ChaCha20-Poly1305, MAC only   | 44 x <=1,500 B |    85338.5 ns/op |    6.09 Gbps
round 3 | ring ChaCha20-Poly1305, encrypt    | 1 x 1,500 B  |     3221.8 ns/op |    3.72 Gbps
round 3 | ring ChaCha20-Poly1305, encrypt    | 1 x 65,000 B |   110098.9 ns/op |    4.72 Gbps
round 3 | ring ChaCha20-Poly1305, encrypt    | 44 x <=1,500 B |   140207.4 ns/op |    3.71 Gbps
round 4 | crate path, no MAC (L3 baseline)   | 1 x 1,500 B  |      135.4 ns/op |   88.64 Gbps
round 4 | crate path, no MAC (L3 baseline)   | 1 x 65,000 B |     2478.9 ns/op |  209.77 Gbps
round 4 | crate path, no MAC (L3 baseline)   | 44 x <=1,500 B |     6135.9 ns/op |   84.75 Gbps
round 4 | crate path, HMAC-SHA256 (shipped)  | 1 x 1,500 B  |     2616.5 ns/op |    4.59 Gbps
round 4 | crate path, HMAC-SHA256 (shipped)  | 1 x 65,000 B |    81443.4 ns/op |    6.38 Gbps
round 4 | crate path, HMAC-SHA256 (shipped)  | 44 x <=1,500 B |   114128.2 ns/op |    4.56 Gbps
round 4 | pure-Rust HMAC-SHA256 (old)        | 1 x 1,500 B  |    15853.5 ns/op |    0.76 Gbps
round 4 | pure-Rust HMAC-SHA256 (old)        | 1 x 65,000 B |   567544.9 ns/op |    0.92 Gbps
round 4 | pure-Rust HMAC-SHA256 (old)        | 44 x <=1,500 B |   689262.1 ns/op |    0.75 Gbps
round 4 | ring::hmac, key per packet         | 1 x 1,500 B  |     2489.2 ns/op |    4.82 Gbps
round 4 | ring::hmac, key per packet         | 1 x 65,000 B |    81680.6 ns/op |    6.37 Gbps
round 4 | ring::hmac, key per packet         | 44 x <=1,500 B |   108848.8 ns/op |    4.78 Gbps
round 4 | ring::hmac, cached key             | 1 x 1,500 B  |     2376.1 ns/op |    5.05 Gbps
round 4 | ring::hmac, cached key             | 1 x 65,000 B |    81583.6 ns/op |    6.37 Gbps
round 4 | ring::hmac, cached key             | 44 x <=1,500 B |   103849.6 ns/op |    5.01 Gbps
round 4 | ring AES-128-GCM, MAC only         | 1 x 1,500 B  |     3339.8 ns/op |    3.59 Gbps
round 4 | ring AES-128-GCM, MAC only         | 1 x 65,000 B |   134250.2 ns/op |    3.87 Gbps
round 4 | ring AES-128-GCM, MAC only         | 44 x <=1,500 B |   145519.9 ns/op |    3.57 Gbps
round 4 | ring AES-128-GCM, encrypt          | 1 x 1,500 B  |     1067.1 ns/op |   11.25 Gbps
round 4 | ring AES-128-GCM, encrypt          | 1 x 65,000 B |    30195.1 ns/op |   17.22 Gbps
round 4 | ring AES-128-GCM, encrypt          | 44 x <=1,500 B |    47109.1 ns/op |   11.04 Gbps
round 4 | ring ChaCha20-Poly1305, MAC only   | 1 x 1,500 B  |     1958.9 ns/op |    6.13 Gbps
round 4 | ring ChaCha20-Poly1305, MAC only   | 1 x 65,000 B |    55705.4 ns/op |    9.33 Gbps
round 4 | ring ChaCha20-Poly1305, MAC only   | 44 x <=1,500 B |    85446.4 ns/op |    6.09 Gbps
round 4 | ring ChaCha20-Poly1305, encrypt    | 1 x 1,500 B  |     3220.8 ns/op |    3.73 Gbps
round 4 | ring ChaCha20-Poly1305, encrypt    | 1 x 65,000 B |   110088.8 ns/op |    4.72 Gbps
round 4 | ring ChaCha20-Poly1305, encrypt    | 44 x <=1,500 B |   140158.4 ns/op |    3.71 Gbps
round 5 | crate path, no MAC (L3 baseline)   | 1 x 1,500 B  |      135.3 ns/op |   88.66 Gbps
round 5 | crate path, no MAC (L3 baseline)   | 1 x 65,000 B |     2481.1 ns/op |  209.59 Gbps
round 5 | crate path, no MAC (L3 baseline)   | 44 x <=1,500 B |     6127.9 ns/op |   84.86 Gbps
round 5 | crate path, HMAC-SHA256 (shipped)  | 1 x 1,500 B  |     2616.0 ns/op |    4.59 Gbps
round 5 | crate path, HMAC-SHA256 (shipped)  | 1 x 65,000 B |    81459.8 ns/op |    6.38 Gbps
round 5 | crate path, HMAC-SHA256 (shipped)  | 44 x <=1,500 B |   113935.4 ns/op |    4.56 Gbps
round 5 | pure-Rust HMAC-SHA256 (old)        | 1 x 1,500 B  |    15853.4 ns/op |    0.76 Gbps
round 5 | pure-Rust HMAC-SHA256 (old)        | 1 x 65,000 B |   567617.1 ns/op |    0.92 Gbps
round 5 | pure-Rust HMAC-SHA256 (old)        | 44 x <=1,500 B |   689393.6 ns/op |    0.75 Gbps
round 5 | ring::hmac, key per packet         | 1 x 1,500 B  |     2483.3 ns/op |    4.83 Gbps
round 5 | ring::hmac, key per packet         | 1 x 65,000 B |    81679.4 ns/op |    6.37 Gbps
round 5 | ring::hmac, key per packet         | 44 x <=1,500 B |   108889.7 ns/op |    4.78 Gbps
round 5 | ring::hmac, cached key             | 1 x 1,500 B  |     2373.1 ns/op |    5.06 Gbps
round 5 | ring::hmac, cached key             | 1 x 65,000 B |    81559.7 ns/op |    6.38 Gbps
round 5 | ring::hmac, cached key             | 44 x <=1,500 B |   103639.3 ns/op |    5.02 Gbps
round 5 | ring AES-128-GCM, MAC only         | 1 x 1,500 B  |     3339.7 ns/op |    3.59 Gbps
round 5 | ring AES-128-GCM, MAC only         | 1 x 65,000 B |   134291.9 ns/op |    3.87 Gbps
round 5 | ring AES-128-GCM, MAC only         | 44 x <=1,500 B |   145545.0 ns/op |    3.57 Gbps
round 5 | ring AES-128-GCM, encrypt          | 1 x 1,500 B  |     1067.2 ns/op |   11.24 Gbps
round 5 | ring AES-128-GCM, encrypt          | 1 x 65,000 B |    30233.0 ns/op |   17.20 Gbps
round 5 | ring AES-128-GCM, encrypt          | 44 x <=1,500 B |    47073.8 ns/op |   11.05 Gbps
round 5 | ring ChaCha20-Poly1305, MAC only   | 1 x 1,500 B  |     1955.4 ns/op |    6.14 Gbps
round 5 | ring ChaCha20-Poly1305, MAC only   | 1 x 65,000 B |    55715.6 ns/op |    9.33 Gbps
round 5 | ring ChaCha20-Poly1305, MAC only   | 44 x <=1,500 B |    85417.0 ns/op |    6.09 Gbps
round 5 | ring ChaCha20-Poly1305, encrypt    | 1 x 1,500 B  |     3219.7 ns/op |    3.73 Gbps
round 5 | ring ChaCha20-Poly1305, encrypt    | 1 x 65,000 B |   110100.9 ns/op |    4.72 Gbps
round 5 | ring ChaCha20-Poly1305, encrypt    | 44 x <=1,500 B |   140175.4 ns/op |    3.71 Gbps

=== Encode + verify, single thread, 5 interleaved rounds: median [min-max] ns/op (payload Gbps at median) ===
| MAC | 1 x 1,500 B | 1 x 65,000 B | 44 x <=1,500 B |
|---|---:|---:|---:|
| crate path, no MAC (L3 baseline) | 135.4 [135.1-135.6] (88.64 Gbps) | 2479.3 [2478.8-2490.0] (209.74 Gbps) | 6128.1 [6123.1-6135.9] (84.86 Gbps) |
| crate path, HMAC-SHA256 (shipped) | 2616.5 [2611.9-2618.4] (4.59 Gbps) | 81450.0 [81443.4-81464.5] (6.38 Gbps) | 113967.2 [113883.7-114128.2] (4.56 Gbps) |
| pure-Rust HMAC-SHA256 (old) | 15853.4 [15851.6-15854.2] (0.76 Gbps) | 567617.1 [567507.1-567857.3] (0.92 Gbps) | 689393.6 [689262.1-690277.8] (0.75 Gbps) |
| ring::hmac, key per packet | 2489.1 [2480.2-2489.9] (4.82 Gbps) | 81680.6 [81668.2-81694.8] (6.37 Gbps) | 108821.3 [108447.3-108889.7] (4.78 Gbps) |
| ring::hmac, cached key | 2376.1 [2366.9-2379.0] (5.05 Gbps) | 81565.9 [81559.7-81583.6] (6.38 Gbps) | 103828.6 [103639.3-103983.5] (5.01 Gbps) |
| ring AES-128-GCM, MAC only | 3339.8 [3338.0-3342.3] (3.59 Gbps) | 134250.2 [134112.1-134424.4] (3.87 Gbps) | 145542.0 [145425.6-145581.1] (3.57 Gbps) |
| ring AES-128-GCM, encrypt | 1067.2 [1066.4-1067.8] (11.24 Gbps) | 30202.3 [30187.3-30233.0] (17.22 Gbps) | 47109.1 [46922.0-47113.8] (11.04 Gbps) |
| ring ChaCha20-Poly1305, MAC only | 1953.6 [1949.9-1958.9] (6.14 Gbps) | 55687.4 [55670.8-55715.6] (9.34 Gbps) | 85344.1 [85232.7-85446.4] (6.09 Gbps) |
| ring ChaCha20-Poly1305, encrypt | 3220.2 [3217.8-3221.8] (3.73 Gbps) | 110100.9 [110088.8-110251.2] (4.72 Gbps) | 140176.0 [140158.4-140207.4] (3.71 Gbps) |
step=tunnel_mac_bench exit=0
```

</details>

### What Was Not Measured Here

- x86-64 CPUs without SHA-NI, and arm64 beyond the one run above (a CPU with the ARMv8 SHA2 / AES instructions).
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

## Internet egress through the host-socket uplink (`egress_uplink_3col`)

TCP connection set-up time and bulk goodput, both directions, from a client to a host-kernel TCP
server on the same machine; the uplink's CPU time per GB, and where the rvisor column's time goes.

### Environment & reproduction

- **Command**: `cargo bench -p rvisor-worker-switch --bench egress_uplink_3col` (one invocation,
  5 trials, the four columns interleaved within each trial). `-- rvisor-only` runs only the last
  column; `uplink-send-buffer=<bytes>` sets `HostUplinkConfig::stack_send_buffer` (called `send_buffer`
  at the recorded commit).
- **Commit**: `a793791` (branch `net-egress-uplink`, after PR 342's event-driven `Switch::run`
  and the PR 411 review fixes). An earlier record at `587eed4`, under the polling switch loop
  and before the review fixes, is in git history.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- **Machine**: x86-64 AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under
  WSL2, Linux 6.18.58. Shared with other agents: 1-minute load average 26 before and 25 after the
  full run, 23 after the send-buffer runs.
- **`runsc`**: `release-20261123.2`, `--platform=systrap --network=sandbox`, inside
  `unshare -Urn` with a veth pair (mtu 1500) to a peer namespace that holds the server.
- **Workload per trial and column**: 200 connects (`connect()` to established, then close), one
  64 MiB upload answered with one byte, one 64 MiB download ended by the server's FIN.

Columns:

1. native Linux, loopback: the benchmark binary's client against the server on `127.0.0.1`.
2. native Linux, veth: the same client in the peer namespace, server on `10.200.0.1`.
3. `runsc --network=sandbox`: the same client binary inside gVisor in the peer namespace, over the
   same veth (gVisor's netstack on `AF_PACKET`).
4. rvisor: a guest-side `NetStack` behind its shared-memory NIC and `WardenShmNicPump`, the
   `Switch` driven by `Switch::run` (one epoll set), the `HostSocketUplink`, and the server on
   `127.0.0.1` (an uplink redirect maps the dialled `198.51.100.10` to it). The guest stack is
   driven in-process and its reader polls with `yield`; no warden, no syscall platform. Uplink CPU
   is the gateway thread's on-CPU time (`/proc/self/task/<tid>/schedstat`); "busy" is that over
   the transfer's wall time.

### Summary (median [min-max] over 5 trials)

| metric | native Linux (loopback) | native Linux (veth mtu 1500) | runsc systrap --network=sandbox (veth mtu 1500) | rvisor guest stack -> switch -> uplink (host leg loopback) |
|---|---:|---:|---:|---:|
| connect p50 (us) | 26.0 [20.2-30.1] | 22.7 [18.1-23.1] | 350.6 [333.2-418.0] | 245.1 [236.3-255.2] |
| connect p90 (us) | 34.5 [22.9-55.7] | 39.0 [21.1-43.0] | 541.8 [494.0-614.0] | 303.6 [293.1-330.2] |
| upload goodput (Mbit/s) | 18411.1 [8811.6-30830.6] | 20941.0 [17110.3-27162.1] | 16040.6 [12702.4-16333.5] | 4237.9 [3219.5-4276.0] |
| download goodput (Mbit/s) | 25687.1 [19853.0-31116.8] | 33719.1 [25174.9-36235.7] | 13633.6 [12971.1-16996.0] | 1108.1 [1063.7-1206.9] |
| uplink CPU, upload (ms/GB) | n/a | n/a | n/a | 1450.1 [1395.4-1583.1] |
| uplink CPU, download (ms/GB) | n/a | n/a | n/a | 716.3 [624.5-798.1] |
| uplink thread busy, upload (%) | n/a | n/a | n/a | 77.4 [57.1-77.9] |
| uplink thread busy, download (%) | n/a | n/a | n/a | 9.6 [8.3-12.0] |

### What the numbers say, and what they do not decide

- Set-up through the uplink (the guest's SYN is held until the host connect succeeds, so this
  includes the host-side handshake) is 0.25 ms at the median, below `runsc`'s 0.35 ms in the same
  run and an order of magnitude above native.
- Upload through the uplink reaches 4.2 Gbit/s, with the gateway thread busy 57-78 % of the
  transfer: the uplink is busiest in this direction. Download stays at
  1.06-1.21 Gbit/s with the gateway 8-12 % busy; see "Attribution".
- Upload against download CPU per GB of the gateway thread: 1395-1583 against 625-798 ms/GB in
  this run, upload higher in every trial. The earlier record's ranges overlapped; this one does
  not, at a load average of about 25 instead of 80.
- Feeding each pass's frames to a sandbox's stack in one `process_rx_batch` call (commit
  `cd5e7c5`) was compared with one call per frame in three interleaved before/after pairs at a
  load average of about 150-188: lower upload CPU medians after in each pair, ranges overlapping.
  Nothing is decided; the batch stays because it is one stack call per sandbox and pass.
- Not measured: ICMP (not carried), IPv6 (not carried), many concurrent flows or sandboxes,
  a real internet path (see `docs/swaths/network.md` for the one manual fetch).

### Attribution of the rvisor download

Each rvisor transfer prints a `probe` line: on-CPU and run-queue wait of each thread name over the
transfer's wall time, frames each way through the switch, the sandbox pump's stack calls, the
uplink's relay turns and how they ended, the guest reader's polls, the uplink's `TCP_INFO` sample
of the latest gateway connection that filled its send buffer, and the guest connection's
`TCP_INFO`. Measured in the full run above and in six back-to-back `-- rvisor-only` invocations
at the same commit, alternating `uplink-send-buffer=262144` and `=1048576`:

- **Not the switch loop's CPU or scheduling.** Under `Switch::run` its thread is 1-3 % on CPU
  with 0-3 % run-queue wait during downloads. Its wake on each guest acknowledgement is on the
  path named below and was not measured.
- **Not the gateway's CPU, the NIC ring, or congestion control.** The gateway thread is 7-12 % on
  CPU, `nic_full` stays 0, and the gateway connection's congestion window (about 1000-1330
  segments at 256 KiB) is far above what is in flight.
- **The gateway is ACK-clocked.** At 256 KiB, 96-99 % of its relay turns end with its send buffer
  towards the guest full. In flight is exactly that buffer: 182 segments (263 KB) at 256 KiB. Each turn
  sends what one guest acknowledgement frees: about 560-640 turns and 545-670 guest frames per
  64 MiB, so about 110 KB per acknowledgement, every 0.8 ms.
- **A 4x window helps 2-9 %.** With a 1 MiB send buffer, in flight rises to 725 segments
  (1.05 MB) and only 55-70 % of turns end on a full buffer. Download medians go from 1077-1134 to
  1137-1200 Mbit/s over three invocations each; the two sets do not overlap. The round trip
  implied by in flight over goodput grows from about 1.9 ms to about 7 ms, so something after the
  gateway's send queues; the window is not what binds.
- **The guest side receives in small, late batches.** The pump's RX thread wakes 390-780 times
  per 64 MiB at 256 KiB and finds about 2.5-5 frames of 33 KB each time. The guest reader finds nothing in all
  but a few hundred of several hundred thousand polls. The guest's receive window is not the
  limit (`rcv_space` 4 MiB), and the guest's `srtt` reads 1.0-1.1 ms (millisecond-granular
  timestamps).
- **What this decides.** The download limit lies on the path from the gateway's emitted frames
  through the NIC ring, the pump's RX wake, the guest stack and its acknowledgement back. It
  does not lie in the uplink's CPU, its window or its congestion control. Which stage on that path
  is not yet located: the next measurement is per-frame timestamps at gateway emit, pump RX and
  guest ACK emit. The 256 KiB send buffer stays, since 4x the per-flow memory bought 2-9 %.
- **Slow uploads** (98-191 Mbit/s in three of five trials of an earlier run at `67ded18`, under a
  load average of about 80) coincided with 64-128 guest retransmissions while the uplink dropped
  nothing. The runs at `a793791` (load about 25) had none: uploads were 3.2-4.3 Gbit/s, and the
  switch, pump and uplink counted no drops. Whether those were spurious timeouts under scheduling
  stalls or uncounted drops is open.

<details><summary>Raw output, full run (commit a793791)</summary>

```
egress_uplink_3col: 5 interleaved trials; 200 connects, 64 MiB each way
trial 0 native loopback: Sample { connect_p50_us: 30.127000000000002, connect_p90_us: 52.608999999999995, up_mbps: 8811.632444583334, down_mbps: 25375.189934299797, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 0 native veth: Sample { connect_p50_us: 23.1, connect_p90_us: 38.0, up_mbps: 27162.1, down_mbps: 36235.7, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 0 runsc sandbox veth: Sample { connect_p50_us: 363.2, connect_p90_us: 590.7, up_mbps: 12702.4, down_mbps: 13087.8, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
probe upload: wall 137.4 ms; egress_uplink_3 cpu 87% runq 1%; rvisor-uplink cpu 77% runq 1%; switch-loop cpu 38% runq 2%; rvisor-warden-n cpu 53% runq 3%; frames guest->uplink 46350, uplink->guest 773; pump rx 709 batches 773 frames 52 B avg, stack rx 14%; pump tx 1644 drains 46350 frames, stack tx 49%; uplink relay turns 791, ended on a full send buffer to the guest 0, on a full host socket 0; guest app reads 1 (empty polls 887); gateway flow at its last full send buffer: cwnd 0 segs, unacked 0 segs, srtt 0 us, mss 0
probe upload guest TCP_INFO: srtt 1000 us, rttvar 0 us, cwnd 1550 segs, unacked 0, rcv_rtt 1000 us, rcv_space 262144 B, retrans total 0, rto 200000 us
probe download: wall 503.6 ms; egress_uplink_3 cpu 95% runq 3%; rvisor-uplink cpu 10% runq 5%; switch-loop cpu 2% runq 2%; rvisor-warden-n cpu 8% runq 5%; bench-server cpu 3% runq 1%; frames guest->uplink 574, uplink->guest 2051; pump rx 641 batches 2051 frames 32772 B avg, stack rx 4%; pump tx 1883 drains 574 frames, stack tx 3%; uplink relay turns 581, ended on a full send buffer to the guest 570, on a full host socket 0; guest app reads 659 (empty polls 671046); gateway flow at its last full send buffer: cwnd 1138 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
trial 0 rvisor uplink: Sample { connect_p50_us: 245.134, connect_p90_us: 298.014, up_mbps: 3912.6973587774423, down_mbps: 1066.6397037964039, up_cpu_ms_per_gb: Some(1583.1269025802612), down_cpu_ms_per_gb: Some(716.3403928279876), up_busy_pct: Some(77.42870562919127), down_busy_pct: Some(9.550963805293055) }
trial 1 native loopback: Sample { connect_p50_us: 26.038999999999998, connect_p90_us: 55.665000000000006, up_mbps: 18407.67967900808, down_mbps: 19853.026101247193, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 1 native veth: Sample { connect_p50_us: 22.8, connect_p90_us: 40.7, up_mbps: 17110.3, down_mbps: 25174.9, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 1 runsc sandbox veth: Sample { connect_p50_us: 418.0, connect_p90_us: 614.0, up_mbps: 15207.2, down_mbps: 12971.1, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
probe upload: wall 167.0 ms; egress_uplink_3 cpu 77% runq 14%; rvisor-uplink cpu 57% runq 19%; switch-loop cpu 35% runq 13%; rvisor-warden-n cpu 38% runq 22%; frames guest->uplink 46357, uplink->guest 1024; pump rx 799 batches 1024 frames 52 B avg, stack rx 14%; pump tx 1722 drains 46357 frames, stack tx 44%; uplink relay turns 1116, ended on a full send buffer to the guest 0, on a full host socket 0; guest app reads 1 (empty polls 752); gateway flow at its last full send buffer: cwnd 1138 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe upload guest TCP_INFO: srtt 1000 us, rttvar 0 us, cwnd 2051 segs, unacked 0, rcv_rtt 1000 us, rcv_space 262144 B, retrans total 0, rto 200000 us
probe download: wall 505.0 ms; egress_uplink_3 cpu 94% runq 4%; rvisor-uplink cpu 8% runq 5%; switch-loop cpu 2% runq 1%; rvisor-warden-n cpu 8% runq 8%; bench-server cpu 2% runq 2%; frames guest->uplink 671, uplink->guest 2038; pump rx 597 batches 2038 frames 32980 B avg, stack rx 4%; pump tx 1910 drains 671 frames, stack tx 3%; uplink relay turns 615, ended on a full send buffer to the guest 610, on a full host socket 0; guest app reads 818 (empty polls 625299); gateway flow at its last full send buffer: cwnd 1330 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1125 us, rttvar 625 us, cwnd 10 segs, unacked 0, rcv_rtt 1125 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
trial 1 rvisor uplink: Sample { connect_p50_us: 246.797, connect_p90_us: 303.625, up_mbps: 3219.4980052722995, down_mbps: 1063.6647366145162, up_cpu_ms_per_gb: Some(1420.0208783149717), down_cpu_ms_per_gb: Some(624.5270669460297), up_busy_pct: Some(57.14692981475088), down_busy_pct: Some(8.303592727147311) }
trial 2 native loopback: Sample { connect_p50_us: 26.038999999999998, connect_p90_us: 34.474999999999994, up_mbps: 30830.58808125612, down_mbps: 25687.072496874705, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 2 native veth: Sample { connect_p50_us: 18.1, connect_p90_us: 21.1, up_mbps: 17749.9, down_mbps: 33719.1, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 2 runsc sandbox veth: Sample { connect_p50_us: 350.6, connect_p90_us: 541.8, up_mbps: 16333.5, down_mbps: 13633.6, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
probe upload: wall 125.7 ms; egress_uplink_3 cpu 86% runq 0%; rvisor-uplink cpu 77% runq 0%; switch-loop cpu 36% runq 0%; rvisor-warden-n cpu 55% runq 0%; frames guest->uplink 46350, uplink->guest 744; pump rx 699 batches 744 frames 52 B avg, stack rx 14%; pump tx 1576 drains 46350 frames, stack tx 48%; uplink relay turns 755, ended on a full send buffer to the guest 0, on a full host socket 0; guest app reads 1 (empty polls 658); gateway flow at its last full send buffer: cwnd 1330 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe upload guest TCP_INFO: srtt 1101 us, rttvar 194 us, cwnd 1492 segs, unacked 0, rcv_rtt 1101 us, rcv_space 262144 B, retrans total 0, rto 200000 us
probe download: wall 445.0 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 12% runq 0%; switch-loop cpu 3% runq 0%; rvisor-warden-n cpu 11% runq 0%; bench-server cpu 3% runq 0%; frames guest->uplink 548, uplink->guest 2024; pump rx 456 batches 2024 frames 33208 B avg, stack rx 5%; pump tx 1569 drains 548 frames, stack tx 3%; uplink relay turns 575, ended on a full send buffer to the guest 560, on a full host socket 0; guest app reads 728 (empty polls 726180); gateway flow at its last full send buffer: cwnd 1097 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
trial 2 rvisor uplink: Sample { connect_p50_us: 236.257, connect_p90_us: 293.104, up_mbps: 4276.0135750596255, down_mbps: 1206.8607083422062, up_cpu_ms_per_gb: Some(1450.07748901844), down_cpu_ms_per_gb: Some(798.1283068656921), up_busy_pct: Some(77.50688784914031), down_busy_pct: Some(12.040371172148687) }
trial 3 native loopback: Sample { connect_p50_us: 20.177999999999997, connect_p90_us: 22.934, up_mbps: 22827.799039003465, down_mbps: 31116.774965942994, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 3 native veth: Sample { connect_p50_us: 20.3, connect_p90_us: 39.0, up_mbps: 20941.0, down_mbps: 30067.3, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 3 runsc sandbox veth: Sample { connect_p50_us: 335.1, connect_p90_us: 508.2, up_mbps: 16045.2, down_mbps: 16996.0, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
probe upload: wall 126.0 ms; egress_uplink_3 cpu 87% runq 0%; rvisor-uplink cpu 74% runq 1%; switch-loop cpu 37% runq 0%; rvisor-warden-n cpu 55% runq 2%; frames guest->uplink 46349, uplink->guest 742; pump rx 691 batches 742 frames 52 B avg, stack rx 13%; pump tx 1552 drains 46349 frames, stack tx 49%; uplink relay turns 748, ended on a full send buffer to the guest 0, on a full host socket 0; guest app reads 1 (empty polls 1190); gateway flow at its last full send buffer: cwnd 1097 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe upload guest TCP_INFO: srtt 1000 us, rttvar 0 us, cwnd 1488 segs, unacked 0, rcv_rtt 1000 us, rcv_space 262144 B, retrans total 0, rto 200000 us
probe download: wall 484.7 ms; egress_uplink_3 cpu 96% runq 0%; rvisor-uplink cpu 11% runq 0%; switch-loop cpu 3% runq 0%; rvisor-warden-n cpu 11% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 549, uplink->guest 2030; pump rx 456 batches 2030 frames 33110 B avg, stack rx 5%; pump tx 1572 drains 549 frames, stack tx 3%; uplink relay turns 583, ended on a full send buffer to the guest 578, on a full host socket 0; guest app reads 737 (empty polls 760349); gateway flow at its last full send buffer: cwnd 1082 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
trial 3 rvisor uplink: Sample { connect_p50_us: 243.27100000000002, connect_p90_us: 330.165, up_mbps: 4267.2559746668485, down_mbps: 1108.105132647278, up_cpu_ms_per_gb: Some(1395.3556269407272), down_cpu_ms_per_gb: Some(760.8762681484222), up_busy_pct: Some(74.4292454480978), down_busy_pct: Some(10.539136225559666) }
trial 4 native loopback: Sample { connect_p50_us: 21.48, connect_p90_us: 24.355999999999998, up_mbps: 18411.147835569835, down_mbps: 25999.791273660234, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 4 native veth: Sample { connect_p50_us: 22.7, connect_p90_us: 43.0, up_mbps: 21236.2, down_mbps: 35269.3, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
trial 4 runsc sandbox veth: Sample { connect_p50_us: 333.2, connect_p90_us: 494.0, up_mbps: 16040.6, down_mbps: 16157.9, up_cpu_ms_per_gb: None, down_cpu_ms_per_gb: None, up_busy_pct: None, down_busy_pct: None }
probe upload: wall 126.8 ms; egress_uplink_3 cpu 87% runq 0%; rvisor-uplink cpu 78% runq 0%; switch-loop cpu 37% runq 1%; rvisor-warden-n cpu 54% runq 0%; frames guest->uplink 46348, uplink->guest 744; pump rx 703 batches 744 frames 52 B avg, stack rx 14%; pump tx 1625 drains 46348 frames, stack tx 47%; uplink relay turns 754, ended on a full send buffer to the guest 0, on a full host socket 0; guest app reads 1 (empty polls 826); gateway flow at its last full send buffer: cwnd 1082 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe upload guest TCP_INFO: srtt 1000 us, rttvar 0 us, cwnd 1492 segs, unacked 0, rcv_rtt 1000 us, rcv_space 262144 B, retrans total 0, rto 200000 us
probe download: wall 477.1 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 3% runq 0%; rvisor-warden-n cpu 10% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 545, uplink->guest 2037; pump rx 438 batches 2037 frames 32996 B avg, stack rx 4%; pump tx 1526 drains 545 frames, stack tx 3%; uplink relay turns 598, ended on a full send buffer to the guest 593, on a full host socket 0; guest app reads 727 (empty polls 809184); gateway flow at its last full send buffer: cwnd 1054 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
trial 4 rvisor uplink: Sample { connect_p50_us: 255.243, connect_p90_us: 319.234, up_mbps: 4237.927671334653, down_mbps: 1125.8189599749214, up_cpu_ms_per_gb: Some(1471.2680727243423), down_cpu_ms_per_gb: Some(682.0494085550307), up_busy_pct: Some(77.93909596687116), down_busy_pct: Some(9.598301947386688) }
uplink stats: HostUplinkStats { tcp_opened: 1010, tcp_open: 0, udp_opened: 0, udp_open: 0, udp_evicted: 0, refused_destination: 0, refused_capacity: 0, connect_failed: 0, bytes_to_host: 335544410, bytes_to_sandbox: 335544325, inbox_drops: 0, unsupported_frames: 0, sandboxes: 1, nic_full: 0, relay_turns: 9392, sandbox_send_full: 2911, send_full_cwnd: 1054, send_full_unacked: 182, send_full_srtt_us: 1000, send_full_mss: 1448, host_write_full: 0, loop_passes: 11509, max_flows: 4096, running: true, cpu_ns: Some(934470210) }
switch stats: SwitchStats { local_forwarded_frames: 0, tunnel_tx_datagrams: 0, tunnel_rx_datagrams: 0, gso_segments_emitted: 0, gro_frames_delivered: 0, egress_forwarded_datagrams: 0, egress_uplink_frames: 238671, egress_return_frames: 17227, egress_return_drops: 0, dns_queries_handled: 0, control_endpoint_delivered: 0, control_prefix_drops: 0, unauthenticated_control_drops: 0, cross_tenant_drops: 0, spoofed_egress_drops: 0, egress_policy_drops: 0, stale_epoch_drops: 0, lease_fenced_drops: 0, rate_limited_drops: 0, crypto_auth_drops: 0, tunnel_recv_errors: 0, moved_control_sent: 0, moved_control_received: 0, move_out_drained_frames: 0, move_out_stragglers_forwarded: 0, move_in_buffered_frames: 0, move_in_delivered_frames: 0, loop_passes: 11002 }
pump stats: WardenNicPumpStats { rx_frames: 17227, rx_bytes: 336448209, tx_frames: 238671, tx_bytes: 347963382, timer_polls: 1620, tx_wakeups: 10276 }
runsc: runsc version release-20261123.2
```

</details>

<details><summary>Raw output, send buffer 256 KiB against 1 MiB (commit a793791)</summary>

```
== uplink-send-buffer=262144 run 1
probe download: wall 473.7 ms; egress_uplink_3 cpu 98% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 8% runq 0%; bench-server cpu 1% runq 1%; frames guest->uplink 545, uplink->guest 2034; pump rx 419 batches 2034 frames 33045 B avg, stack rx 4%; pump tx 1532 drains 545 frames, stack tx 2%; uplink relay turns 575, ended on a full send buffer to the guest 567, on a full host socket 0; guest app reads 755 (empty polls 803305); gateway flow at its last full send buffer: cwnd 1058 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 481.0 ms; egress_uplink_3 cpu 98% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 8% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 526, uplink->guest 2045; pump rx 394 batches 2045 frames 32868 B avg, stack rx 3%; pump tx 1474 drains 526 frames, stack tx 2%; uplink relay turns 564, ended on a full send buffer to the guest 554, on a full host socket 0; guest app reads 703 (empty polls 810062); gateway flow at its last full send buffer: cwnd 1022 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 483.6 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 11% runq 0%; switch-loop cpu 3% runq 0%; rvisor-warden-n cpu 10% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 534, uplink->guest 2030; pump rx 432 batches 2030 frames 33110 B avg, stack rx 4%; pump tx 1525 drains 534 frames, stack tx 2%; uplink relay turns 584, ended on a full send buffer to the guest 577, on a full host socket 0; guest app reads 704 (empty polls 834830); gateway flow at its last full send buffer: cwnd 1046 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 469.2 ms; egress_uplink_3 cpu 98% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 9% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 518, uplink->guest 2029; pump rx 405 batches 2029 frames 33126 B avg, stack rx 3%; pump tx 1444 drains 518 frames, stack tx 2%; uplink relay turns 573, ended on a full send buffer to the guest 567, on a full host socket 0; guest app reads 673 (empty polls 805407); gateway flow at its last full send buffer: cwnd 1012 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 469.3 ms; egress_uplink_3 cpu 98% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 9% runq 0%; bench-server cpu 1% runq 0%; frames guest->uplink 539, uplink->guest 2030; pump rx 447 batches 2030 frames 33110 B avg, stack rx 3%; pump tx 1556 drains 539 frames, stack tx 2%; uplink relay turns 578, ended on a full send buffer to the guest 573, on a full host socket 0; guest app reads 740 (empty polls 815010); gateway flow at its last full send buffer: cwnd 1054 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
| upload goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 4533.5 [4298.8-4965.0] |
| download goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 1133.8 [1110.5-1144.6] |
== uplink-send-buffer=1048576 run 1
probe download: wall 438.3 ms; egress_uplink_3 cpu 99% runq 0%; rvisor-uplink cpu 7% runq 0%; switch-loop cpu 1% runq 0%; rvisor-warden-n cpu 6% runq 0%; bench-server cpu 1% runq 0%; frames guest->uplink 455, uplink->guest 1620; pump rx 316 batches 1620 frames 41477 B avg, stack rx 3%; pump tx 1166 drains 455 frames, stack tx 2%; uplink relay turns 432, ended on a full send buffer to the guest 272, on a full host socket 0; guest app reads 606 (empty polls 762840); gateway flow at its last full send buffer: cwnd 826 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 448.5 ms; egress_uplink_3 cpu 98% runq 0%; rvisor-uplink cpu 9% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 8% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 506, uplink->guest 1626; pump rx 381 batches 1626 frames 41324 B avg, stack rx 4%; pump tx 1311 drains 506 frames, stack tx 2%; uplink relay turns 424, ended on a full send buffer to the guest 255, on a full host socket 0; guest app reads 651 (empty polls 778542); gateway flow at its last full send buffer: cwnd 776 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 451.7 ms; egress_uplink_3 cpu 98% runq 0%; rvisor-uplink cpu 9% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 9% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 514, uplink->guest 1703; pump rx 392 batches 1703 frames 39458 B avg, stack rx 4%; pump tx 1355 drains 514 frames, stack tx 2%; uplink relay turns 401, ended on a full send buffer to the guest 227, on a full host socket 0; guest app reads 689 (empty polls 764235); gateway flow at its last full send buffer: cwnd 823 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 447.5 ms; egress_uplink_3 cpu 98% runq 0%; rvisor-uplink cpu 8% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 7% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 454, uplink->guest 1643; pump rx 338 batches 1643 frames 40897 B avg, stack rx 3%; pump tx 1206 drains 454 frames, stack tx 2%; uplink relay turns 420, ended on a full send buffer to the guest 245, on a full host socket 0; guest app reads 586 (empty polls 765022); gateway flow at its last full send buffer: cwnd 798 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 445.8 ms; egress_uplink_3 cpu 98% runq 0%; rvisor-uplink cpu 9% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 8% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 475, uplink->guest 1631; pump rx 357 batches 1631 frames 41197 B avg, stack rx 4%; pump tx 1228 drains 475 frames, stack tx 2%; uplink relay turns 418, ended on a full send buffer to the guest 260, on a full host socket 0; guest app reads 634 (empty polls 765258); gateway flow at its last full send buffer: cwnd 918 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
| upload goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 5042.2 [4677.6-5700.4] |
| download goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 1200.1 [1189.0-1225.3] |
== uplink-send-buffer=262144 run 2
probe download: wall 475.1 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 3% runq 0%; rvisor-warden-n cpu 10% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 509, uplink->guest 2030; pump rx 404 batches 2030 frames 33110 B avg, stack rx 5%; pump tx 1429 drains 509 frames, stack tx 3%; uplink relay turns 574, ended on a full send buffer to the guest 566, on a full host socket 0; guest app reads 634 (empty polls 771069); gateway flow at its last full send buffer: cwnd 998 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 478.8 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 3% runq 0%; rvisor-warden-n cpu 9% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 529, uplink->guest 2026; pump rx 438 batches 2026 frames 33175 B avg, stack rx 4%; pump tx 1513 drains 529 frames, stack tx 2%; uplink relay turns 600, ended on a full send buffer to the guest 596, on a full host socket 0; guest app reads 681 (empty polls 794838); gateway flow at its last full send buffer: cwnd 1030 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 483.2 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 11% runq 0%; switch-loop cpu 3% runq 0%; rvisor-warden-n cpu 10% runq 0%; bench-server cpu 3% runq 0%; frames guest->uplink 530, uplink->guest 2030; pump rx 456 batches 2030 frames 33110 B avg, stack rx 4%; pump tx 1572 drains 530 frames, stack tx 3%; uplink relay turns 589, ended on a full send buffer to the guest 573, on a full host socket 0; guest app reads 697 (empty polls 787371); gateway flow at its last full send buffer: cwnd 1045 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 432.1 ms; egress_uplink_3 cpu 93% runq 4%; rvisor-uplink cpu 8% runq 3%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 10% runq 7%; bench-server cpu 1% runq 1%; frames guest->uplink 567, uplink->guest 2029; pump rx 622 batches 2029 frames 33126 B avg, stack rx 5%; pump tx 1939 drains 567 frames, stack tx 5%; uplink relay turns 629, ended on a full send buffer to the guest 624, on a full host socket 0; guest app reads 808 (empty polls 671322); gateway flow at its last full send buffer: cwnd 1112 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 488.1 ms; egress_uplink_3 cpu 89% runq 9%; rvisor-uplink cpu 10% runq 4%; switch-loop cpu 2% runq 1%; rvisor-warden-n cpu 11% runq 6%; bench-server cpu 2% runq 1%; frames guest->uplink 646, uplink->guest 2021; pump rx 778 batches 2021 frames 33257 B avg, stack rx 4%; pump tx 2209 drains 646 frames, stack tx 3%; uplink relay turns 638, ended on a full send buffer to the guest 627, on a full host socket 0; guest app reads 868 (empty polls 551425); gateway flow at its last full send buffer: cwnd 1276 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
| upload goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 4508.1 [3943.8-5020.0] |
| download goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 1121.8 [1100.5-1243.2] |
== uplink-send-buffer=1048576 run 2
probe download: wall 473.3 ms; egress_uplink_3 cpu 95% runq 2%; rvisor-uplink cpu 11% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 10% runq 2%; bench-server cpu 3% runq 0%; frames guest->uplink 444, uplink->guest 1640; pump rx 332 batches 1640 frames 40972 B avg, stack rx 5%; pump tx 1152 drains 444 frames, stack tx 3%; uplink relay turns 438, ended on a full send buffer to the guest 271, on a full host socket 0; guest app reads 564 (empty polls 651003); gateway flow at its last full send buffer: cwnd 840 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 452.9 ms; egress_uplink_3 cpu 98% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 8% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 469, uplink->guest 1602; pump rx 382 batches 1602 frames 41942 B avg, stack rx 4%; pump tx 1304 drains 469 frames, stack tx 2%; uplink relay turns 432, ended on a full send buffer to the guest 257, on a full host socket 0; guest app reads 638 (empty polls 747209); gateway flow at its last full send buffer: cwnd 812 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 465.0 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 11% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 9% runq 0%; bench-server cpu 4% runq 0%; frames guest->uplink 440, uplink->guest 1669; pump rx 333 batches 1669 frames 40261 B avg, stack rx 5%; pump tx 1212 drains 440 frames, stack tx 3%; uplink relay turns 423, ended on a full send buffer to the guest 246, on a full host socket 0; guest app reads 598 (empty polls 780962); gateway flow at its last full send buffer: cwnd 818 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 472.5 ms; egress_uplink_3 cpu 96% runq 0%; rvisor-uplink cpu 11% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 11% runq 0%; bench-server cpu 4% runq 0%; frames guest->uplink 439, uplink->guest 1652; pump rx 332 batches 1652 frames 40674 B avg, stack rx 5%; pump tx 1189 drains 439 frames, stack tx 3%; uplink relay turns 439, ended on a full send buffer to the guest 282, on a full host socket 0; guest app reads 583 (empty polls 685625); gateway flow at its last full send buffer: cwnd 853 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 489.9 ms; egress_uplink_3 cpu 90% runq 8%; rvisor-uplink cpu 9% runq 5%; switch-loop cpu 1% runq 2%; rvisor-warden-n cpu 9% runq 12%; bench-server cpu 2% runq 3%; frames guest->uplink 454, uplink->guest 1804; pump rx 508 batches 1804 frames 37252 B avg, stack rx 4%; pump tx 1454 drains 454 frames, stack tx 3%; uplink relay turns 441, ended on a full send buffer to the guest 284, on a full host socket 0; guest app reads 551 (empty polls 606785); gateway flow at its last full send buffer: cwnd 814 segs, unacked 725 segs, srtt 1582 us, mss 1448
probe download guest TCP_INFO: srtt 1032 us, rttvar 397 us, cwnd 10 segs, unacked 0, rcv_rtt 1032 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
| upload goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 3951.7 [2557.1-4665.3] |
| download goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 1137.1 [1096.6-1185.9] |
== uplink-send-buffer=262144 run 3
probe download: wall 514.6 ms; egress_uplink_3 cpu 96% runq 1%; rvisor-uplink cpu 11% runq 3%; switch-loop cpu 2% runq 1%; rvisor-warden-n cpu 10% runq 6%; bench-server cpu 2% runq 1%; frames guest->uplink 586, uplink->guest 2030; pump rx 545 batches 2030 frames 33110 B avg, stack rx 6%; pump tx 1765 drains 586 frames, stack tx 3%; uplink relay turns 631, ended on a full send buffer to the guest 620, on a full host socket 0; guest app reads 845 (empty polls 669195); gateway flow at its last full send buffer: cwnd 1162 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 498.8 ms; egress_uplink_3 cpu 96% runq 2%; rvisor-uplink cpu 10% runq 2%; switch-loop cpu 2% runq 1%; rvisor-warden-n cpu 9% runq 4%; bench-server cpu 2% runq 1%; frames guest->uplink 601, uplink->guest 2028; pump rx 627 batches 2028 frames 33143 B avg, stack rx 4%; pump tx 1897 drains 601 frames, stack tx 3%; uplink relay turns 611, ended on a full send buffer to the guest 599, on a full host socket 0; guest app reads 732 (empty polls 751187); gateway flow at its last full send buffer: cwnd 1186 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 580.7 ms; egress_uplink_3 cpu 93% runq 4%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 2% runq 3%; rvisor-warden-n cpu 9% runq 1%; bench-server cpu 2% runq 1%; frames guest->uplink 547, uplink->guest 2020; pump rx 461 batches 2020 frames 33274 B avg, stack rx 4%; pump tx 1575 drains 547 frames, stack tx 2%; uplink relay turns 588, ended on a full send buffer to the guest 568, on a full host socket 0; guest app reads 706 (empty polls 735665); gateway flow at its last full send buffer: cwnd 1074 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1250 us, rttvar 875 us, cwnd 10 segs, unacked 0, rcv_rtt 1250 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 494.9 ms; egress_uplink_3 cpu 96% runq 0%; rvisor-uplink cpu 11% runq 0%; switch-loop cpu 3% runq 0%; rvisor-warden-n cpu 12% runq 0%; bench-server cpu 3% runq 0%; frames guest->uplink 565, uplink->guest 2030; pump rx 498 batches 2030 frames 33110 B avg, stack rx 5%; pump tx 1648 drains 565 frames, stack tx 3%; uplink relay turns 613, ended on a full send buffer to the guest 593, on a full host socket 0; guest app reads 747 (empty polls 635251); gateway flow at its last full send buffer: cwnd 1110 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 487.7 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 3% runq 0%; rvisor-warden-n cpu 11% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 529, uplink->guest 2027; pump rx 439 batches 2027 frames 33159 B avg, stack rx 5%; pump tx 1507 drains 529 frames, stack tx 3%; uplink relay turns 604, ended on a full send buffer to the guest 591, on a full host socket 0; guest app reads 684 (empty polls 815302); gateway flow at its last full send buffer: cwnd 1038 segs, unacked 182 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
| upload goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 3710.4 [2321.6-4266.5] |
| download goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 1076.8 [924.9-1101.2] |
== uplink-send-buffer=1048576 run 3
probe download: wall 487.7 ms; egress_uplink_3 cpu 94% runq 3%; rvisor-uplink cpu 9% runq 3%; switch-loop cpu 2% runq 2%; rvisor-warden-n cpu 7% runq 8%; bench-server cpu 2% runq 3%; frames guest->uplink 477, uplink->guest 1661; pump rx 492 batches 1661 frames 40454 B avg, stack rx 6%; pump tx 1420 drains 477 frames, stack tx 4%; uplink relay turns 435, ended on a full send buffer to the guest 268, on a full host socket 0; guest app reads 462 (empty polls 665517); gateway flow at its last full send buffer: cwnd 446 segs, unacked 447 segs, srtt 3272 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 453.3 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 9% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 9% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 484, uplink->guest 1681; pump rx 378 batches 1681 frames 39973 B avg, stack rx 4%; pump tx 1296 drains 484 frames, stack tx 2%; uplink relay turns 408, ended on a full send buffer to the guest 245, on a full host socket 0; guest app reads 643 (empty polls 707159); gateway flow at its last full send buffer: cwnd 866 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1821 us, rttvar 961 us, cwnd 10 segs, unacked 0, rcv_rtt 1821 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 457.4 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 10% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 9% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 446, uplink->guest 1625; pump rx 306 batches 1625 frames 41349 B avg, stack rx 5%; pump tx 1151 drains 446 frames, stack tx 2%; uplink relay turns 436, ended on a full send buffer to the guest 277, on a full host socket 0; guest app reads 597 (empty polls 766253); gateway flow at its last full send buffer: cwnd 828 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 457.9 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 9% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 9% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 462, uplink->guest 1609; pump rx 321 batches 1609 frames 41760 B avg, stack rx 4%; pump tx 1197 drains 462 frames, stack tx 2%; uplink relay turns 422, ended on a full send buffer to the guest 261, on a full host socket 0; guest app reads 611 (empty polls 778576); gateway flow at its last full send buffer: cwnd 850 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
probe download: wall 453.6 ms; egress_uplink_3 cpu 97% runq 0%; rvisor-uplink cpu 9% runq 0%; switch-loop cpu 2% runq 0%; rvisor-warden-n cpu 10% runq 0%; bench-server cpu 2% runq 0%; frames guest->uplink 429, uplink->guest 1601; pump rx 318 batches 1601 frames 41968 B avg, stack rx 5%; pump tx 1146 drains 429 frames, stack tx 2%; uplink relay turns 446, ended on a full send buffer to the guest 302, on a full host socket 0; guest app reads 567 (empty polls 768571); gateway flow at its last full send buffer: cwnd 774 segs, unacked 725 segs, srtt 1000 us, mss 1448
probe download guest TCP_INFO: srtt 1000 us, rttvar 375 us, cwnd 10 segs, unacked 0, rcv_rtt 1000 us, rcv_space 4194304 B, retrans total 0, rto 200000 us
| upload goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 4320.5 [2806.3-4399.3] |
| download goodput (Mbit/s) | not measured: no samples | not measured: no samples | not measured: no samples | 1174.2 [1101.4-1185.0] |
```

</details>

## Switch Loop: Polling vs Event-Driven `Switch::run`

`Switch::run` replaces `run_until(stop, idle_sleep)`. One epoll set (`mio`) holds every
sandbox's TX ring wake fd (`rvisor-ring` `eventfd`, armed with the same Dekker handshake the
warden pump uses), the tunnel UDP socket, and a waker for registration changes and stop. The loop
blocks with no timeout while idle. It serves only the rings that signalled, one `tx_batch_size`
batch each per pass, and re-arms a ring when it comes up empty. Ports or transports without a
wake fd (`InMemoryNicPort`, `UnixNicPort`) are still polled: every pass while any of them fills
its batch, every 1 ms while idle. The switch has no timers. Lease fences, TTLs and straggler
grace are read from the clock on the packet path.

### Environment & Reproduction

- **Commit**: `02fed97` (after merging `origin/main` with PR `#310`)
- **Command**: `cargo bench -p rvisor-worker-switch --bench switch_loop_bench`, run twice back to
  back (`5` trials each, every strategy in every trial, interleaved)
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`,
  `bench` profile
- **Machine**: x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB, Ubuntu 24.04 under
  WSL2, kernel `6.18.58.1-microsoft-standard-WSL2`, nested KVM
- **Host load**: shared with other agents. The 1-minute load average was `11.70` and `18.54` at
  the start of the two runs.
- **Topology**: sandboxes are bare `WardenShmNicHandle` endpoints on threads blocking on the ring
  `eventfd` (`spin_iters = 0`), so the rows differ only in the switch loop. Switch CPU comes from
  `/proc/self/task/*/schedstat` of the switch threads. During bulk it is sampled every 2 ms and
  taken up to the last delivered frame.
- **Rows**:
  - `poll + 1 ms sleep` is the old production CLI loop.
  - `poll + spin/yield/50us` is the switch pump that `guest_tcp_3col` and `l2_wakeup_bench` used.
  - `epoll run, N us spin` is `Switch::run` with `SwitchConfig::idle_spin = N us` (keep polling
    for `N` us after the last frame before blocking).

### Summary (median `[min–max]` over 5 trials; run 1 / run 2)

| Loop | local RTT p50 (us) | tunnel RTT p50 (us) | idle CPU, 100 sandboxes (% core) | trickle CPU, 100 x 1 frame / 10 ms (% core) |
|---|---:|---:|---:|---:|
| poll + 1 ms sleep (old CLI) | 2223.01 `[17.27–2240.66]` / 2198.45 `[2188.05–2232.29]` | 3334.49 `[3326.24–3342.62]` / 3288.51 `[3280.93–3302.17]` | 2.760 `[1.949–2.921]` / 1.845 `[1.304–2.059]` | 5.58 `[5.05–6.42]` / 4.97 `[4.01–5.29]` |
| poll + spin/yield/50us (old bench) | 66.38 `[15.76–79.42]` / 62.86 `[58.49–76.24]` | 76.58 `[28.38–94.61]` / 89.68 `[76.39–100.72]` | 13.963 `[10.332–15.205]` / 10.946 `[10.001–12.331]` | 99.97 `[66.19–99.99]` / 99.67 `[97.72–99.98]` |
| **epoll run, no spin (default)** | **143.15** `[24.85–145.39]` / **129.29** `[111.60–158.05]` | **235.92** `[44.19–249.49]` / **214.30** `[195.91–246.97]` | **0.000** `[0.000–0.000]` / **0.000** `[0.000–0.000]` | **12.86** `[8.83–20.05]` / **23.00** `[21.72–23.65]` |
| epoll run, 25 us spin | 22.56 `[17.38–81.61]` / 69.36 `[62.30–74.85]` | 128.13 `[123.69–185.44]` / 144.97 `[138.72–158.03]` | 0.000 / 0.000 | 34.93 `[29.94–34.98]` / 42.38 `[35.30–45.93]` |
| epoll run, 50 us spin | 77.57 `[18.11–90.34]` / 66.57 `[62.12–69.50]` | 159.57 `[40.03–206.57]` / 144.86 `[82.60–170.45]` | 0.000 / 0.000 | 49.70 `[33.86–56.23]` / 65.85 `[61.65–67.58]` |
| epoll run, 100 us spin | 73.84 `[18.34–84.48]` / 64.36 `[61.12–73.55]` | 106.39 `[72.49–258.86]` / 84.87 `[81.65–86.09]` | 0.000 / 0.000 | 78.10 `[64.81–92.94]` / 96.40 `[89.19–96.84]` |

Bulk, 1,500 B frames, median over 5 trials, run 1 / run 2:

| Loop | 1 pair (Gbps) | 8 pairs (Gbps) | switch CPU, 1 pair (% core) | switch CPU, 8 pairs (% core) |
|---|---:|---:|---:|---:|
| poll + 1 ms sleep (old CLI) | 6.86 / 9.89 | 5.85 / 10.15 | 87.9 / 97.5 | 93.2 / 98.1 |
| poll + spin/yield/50us (old bench) | 6.58 / 10.08 | 7.68 / 6.85 | 97.5 / 98.0 | 98.4 / 98.1 |
| **epoll run, no spin (default)** | 6.55 / 10.08 | 6.10 / 9.79 | 97.7 / 97.6 | 92.4 / 98.0 |
| epoll run, 25 us spin | 5.39 / 10.97 | 6.08 / 10.15 | 70.7 / 98.0 | 95.1 / 97.5 |
| epoll run, 50 us spin | 5.07 / 9.39 | 5.83 / 9.77 | 86.2 / 97.2 | 91.1 / 97.4 |
| epoll run, 100 us spin | 5.68 / 10.80 | 4.77 / 10.31 | 91.3 / 97.4 | 78.6 / 98.5 |

The p99 values, switch CPU per round trip, the bulk spreads and the delivered fractions are in the
raw output. Single low trials (`15-25 us` local p50) recur in several rows of both runs. They look
like moments when the host kept the endpoint vCPUs awake, and they do not change any median except
`25 us spin` in run 1, which therefore decides nothing.

### What this decides

- **`Switch::run` with no spin is the default** (`SwitchConfig::idle_spin = 0`). Against the old
  production loop:
  - local RTT p50 drops from `~2,200` to `~130-145 us`;
  - tunnel RTT p50 drops from `~3,300` to `~215-235 us`;
  - idle CPU with 100 registered sandboxes drops from `1.3-2.9%` of a core (up to `1,000`
    wakeups/s) to `0.000%` in all 10 trials.

  Bulk throughput is within spread of every other row.
- **Against the spinning bench pump the cost is the wakeups**. Local round trips (two switch
  wakeups) go from `~63-66` to `~129-143 us` (`+66-77 us`). Tunnel round trips cross two switches
  (four wakeups) and go from `~77-90` to `~214-236 us` (`+125-159 us`). The previous run at
  `80e0ee6` gave `+59-63` and `+133-154 us`.
- **What the old loop bought cheaply, and the new one does not**: under trickle traffic (10,000
  frames/s spread over 100 sandboxes) the 1 ms sleep batched about 10 frames per wakeup, at
  `5-6%` of a core. `Switch::run` wakes once per frame and used `13-23%`. That is the price of not
  adding up to 1 ms per hop.
- **Spin windows trade CPU for RTT**: each step (`25`, `50`, `100` us) costs `15-31` points of a
  core under trickle. With `100 us`, tunnel RTT comes within the spinning pump's spread (`85-106`
  vs `77-90 us`). Any spin brings local RTT to the spinning pump's (`~65-78 us`). Idle CPU stays at
  `0%` with any spin, since spinning only follows traffic. `idle_spin` stays a knob, off by default
  as in the warden pump (`WardenNicPumpConfig::rx_spin`, PR `#310`). Turning it on is a
  latency/CPU policy call.
- **In run 2 one switch thread was busy near a full core at `~10 Gbps` of 1,500 B frames**:
  - Every row ran at `97.2-98.5%` of a core (median) during bulk and delivered `9.4-11.0 Gbps`
    with 1 pair and `6.9-10.3 Gbps` with 8 pairs. 8 pairs did not raise the aggregate.
  - Run 1, at load `~12-20`, delivered `5.1-6.9 Gbps` at `71-98%` of a core. That is the host
    varying, not a second ceiling, so it decides nothing about the rate.
  - Every loop row lands at the same rate, so the switch's per-frame work (decode, copies,
    policy) is what fills the core, not the loop.
  - The guest path peaks at `~2.4 Gbps` at Layer 2 (`guest_tcp_3col`), well below this, so
    per-core shards can wait until a workload gets near it.

### Not measured here

- No arm64 run and no bare-metal run. The per-wakeup cost (`~30-35 us` of switch CPU per wakeup
  here) is this nested-virtualised host's and will differ on bare metal.
- The endpoints are bare ring handles, not `WardenShmNicPump` + `NetStack`. The guest-level
  effect is in `crates/rvisor-infra-edge/BENCHMARKS.md` (section 12).

### Raw Output

```text
# run 1 commit 02fed97 start=2026-11-29T18:43:27Z load=11.70 20.72 22.68
=== Switch loop: polling vs epoll, same run ===
trials=5 rtt=100+1000 x 64 B | bulk 100000 x 1,500 B over 1 and 8 pairs | idle 100 sandboxes, 3 s
  trial 1 | poll + 1 ms sleep (old CLI)        | local p50= 2223.01 p99= 2353.03 cpu/rtt=  76.70 us | tunnel p50= 3326.62 p99= 4522.21 cpu/rtt= 195.72 us | bulk 1p=  4.13 Gbps (93.9%, sw cpu 64%) 8p=  5.85 Gbps (100.0%, sw cpu 90%) | idle=  2.794% trickle=  5.44%
  trial 1 | poll + spin/yield/50us (old bench) | local p50=   66.38 p99=  118.30 cpu/rtt=  68.00 us | tunnel p50=   76.58 p99=  140.33 cpu/rtt= 159.99 us | bulk 1p=  6.58 Gbps (98.9%, sw cpu 97%) 8p=  7.74 Gbps (100.0%, sw cpu 99%) | idle= 10.332% trickle= 99.98%
  trial 1 | epoll run, no spin                 | local p50=  143.15 p99=  227.57 cpu/rtt=  61.15 us | tunnel p50=  207.74 p99=  342.00 cpu/rtt= 142.38 us | bulk 1p=  7.50 Gbps (100.0%, sw cpu 98%) 8p=  6.11 Gbps (100.0%, sw cpu 99%) | idle=  0.000% trickle=  9.27%
  trial 1 | epoll run, 25 us spin              | local p50=   22.03 p99=  158.64 cpu/rtt=  19.26 us | tunnel p50=  124.05 p99= 3341.95 cpu/rtt= 114.54 us | bulk 1p=  2.82 Gbps (92.7%, sw cpu 48%) 8p=  2.02 Gbps (94.2%, sw cpu 53%) | idle=  0.000% trickle= 29.94%
  trial 1 | epoll run, 50 us spin              | local p50=   18.11 p99=  882.17 cpu/rtt=  37.09 us | tunnel p50=  159.57 p99=  447.43 cpu/rtt= 167.18 us | bulk 1p=  2.26 Gbps (93.9%, sw cpu 42%) 8p=  2.09 Gbps (99.8%, sw cpu 52%) | idle=  0.000% trickle= 37.52%
  trial 1 | epoll run, 100 us spin             | local p50=   18.34 p99=  149.91 cpu/rtt=  21.73 us | tunnel p50=  123.55 p99=  680.61 cpu/rtt= 174.83 us | bulk 1p=  2.85 Gbps (84.3%, sw cpu 55%) 8p=  4.67 Gbps (99.5%, sw cpu 74%) | idle=  0.000% trickle= 64.81%
  trial 2 | poll + 1 ms sleep (old CLI)        | local p50=   17.27 p99= 2986.16 cpu/rtt=  12.28 us | tunnel p50= 3326.24 p99= 7177.91 cpu/rtt= 189.35 us | bulk 1p=  6.88 Gbps (89.7%, sw cpu 88%) 8p=  5.81 Gbps (100.0%, sw cpu 93%) | idle=  2.760% trickle=  6.30%
  trial 2 | poll + spin/yield/50us (old bench) | local p50=   15.76 p99=  134.32 cpu/rtt=  25.64 us | tunnel p50=   30.12 p99=  216.66 cpu/rtt=  99.23 us | bulk 1p=  3.99 Gbps (83.1%, sw cpu 87%) 8p=  6.39 Gbps (100.0%, sw cpu 98%) | idle= 13.963% trickle= 66.19%
  trial 2 | epoll run, no spin                 | local p50=   24.85 p99=   90.50 cpu/rtt=  14.97 us | tunnel p50=   44.19 p99=   98.45 cpu/rtt=  35.60 us | bulk 1p=  1.92 Gbps (90.4%, sw cpu 34%) 8p=  2.60 Gbps (98.5%, sw cpu 56%) | idle=  0.000% trickle=  8.83%
  trial 2 | epoll run, 25 us spin              | local p50=   17.38 p99=   77.66 cpu/rtt=  17.77 us | tunnel p50=  123.69 p99=  209.96 cpu/rtt= 113.01 us | bulk 1p=  3.05 Gbps (82.9%, sw cpu 57%) 8p=  2.49 Gbps (99.6%, sw cpu 54%) | idle=  0.000% trickle= 33.02%
  trial 2 | epoll run, 50 us spin              | local p50=   90.34 p99=  178.77 cpu/rtt=  91.59 us | tunnel p50=   40.03 p99=  299.93 cpu/rtt= 125.97 us | bulk 1p=  5.07 Gbps (78.5%, sw cpu 86%) 8p=  6.42 Gbps (100.0%, sw cpu 95%) | idle=  0.000% trickle= 33.86%
  trial 2 | epoll run, 100 us spin             | local p50=   19.55 p99=  975.66 cpu/rtt=  23.48 us | tunnel p50=  258.86 p99=  566.94 cpu/rtt= 254.92 us | bulk 1p=  5.28 Gbps (84.4%, sw cpu 73%) 8p=  2.54 Gbps (98.1%, sw cpu 59%) | idle=  0.000% trickle= 78.10%
  trial 3 | poll + 1 ms sleep (old CLI)        | local p50= 2240.66 p99= 2410.43 cpu/rtt=  85.95 us | tunnel p50= 3334.49 p99= 4518.98 cpu/rtt= 199.47 us | bulk 1p=  8.72 Gbps (100.0%, sw cpu 98%) 8p=  8.01 Gbps (100.0%, sw cpu 97%) | idle=  1.949% trickle=  5.58%
  trial 3 | poll + spin/yield/50us (old bench) | local p50=   16.73 p99=  121.68 cpu/rtt=  29.20 us | tunnel p50=   28.38 p99=  210.37 cpu/rtt=  83.06 us | bulk 1p=  1.28 Gbps (57.5%, sw cpu 55%) 8p=  2.27 Gbps (99.0%, sw cpu 51%) | idle= 15.205% trickle= 99.97%
  trial 3 | epoll run, no spin                 | local p50=  145.24 p99=  212.74 cpu/rtt=  61.27 us | tunnel p50=  249.49 p99=  361.23 cpu/rtt= 158.69 us | bulk 1p=  8.34 Gbps (100.0%, sw cpu 98%) 8p=  6.10 Gbps (100.0%, sw cpu 92%) | idle=  0.000% trickle= 12.86%
  trial 3 | epoll run, 25 us spin              | local p50=   22.56 p99=  128.79 cpu/rtt=  18.86 us | tunnel p50=  128.13 p99=  271.41 cpu/rtt= 117.13 us | bulk 1p=  5.39 Gbps (87.6%, sw cpu 71%) 8p=  6.08 Gbps (100.0%, sw cpu 95%) | idle=  0.000% trickle= 34.98%
  trial 3 | epoll run, 50 us spin              | local p50=   77.57 p99=  132.18 cpu/rtt=  79.80 us | tunnel p50=  175.74 p99=  271.22 cpu/rtt= 272.48 us | bulk 1p=  3.98 Gbps (83.8%, sw cpu 65%) 8p=  5.83 Gbps (100.0%, sw cpu 91%) | idle=  0.000% trickle= 49.70%
  trial 3 | epoll run, 100 us spin             | local p50=   73.84 p99=  111.97 cpu/rtt=  75.78 us | tunnel p50=  103.70 p99=  160.80 cpu/rtt= 213.32 us | bulk 1p=  8.02 Gbps (100.0%, sw cpu 99%) 8p=  6.19 Gbps (100.0%, sw cpu 94%) | idle=  0.000% trickle= 76.16%
  trial 4 | poll + 1 ms sleep (old CLI)        | local p50= 1110.86 p99= 3235.82 cpu/rtt=  36.74 us | tunnel p50= 3339.08 p99= 5095.99 cpu/rtt= 201.53 us | bulk 1p=  4.90 Gbps (81.1%, sw cpu 77%) 8p=  4.33 Gbps (100.0%, sw cpu 81%) | idle=  2.237% trickle=  5.05%
  trial 4 | poll + spin/yield/50us (old bench) | local p50=   72.12 p99=  109.09 cpu/rtt=  71.96 us | tunnel p50=   90.02 p99=  130.12 cpu/rtt= 184.00 us | bulk 1p=  9.73 Gbps (100.0%, sw cpu 98%) 8p=  9.33 Gbps (100.0%, sw cpu 99%) | idle= 14.594% trickle= 97.65%
  trial 4 | epoll run, no spin                 | local p50=  145.39 p99=  200.78 cpu/rtt=  61.17 us | tunnel p50=  244.47 p99=  449.18 cpu/rtt= 158.59 us | bulk 1p=  6.05 Gbps (96.4%, sw cpu 87%) 8p=  3.27 Gbps (99.0%, sw cpu 60%) | idle=  0.000% trickle= 19.74%
  trial 4 | epoll run, 25 us spin              | local p50=   78.26 p99=  168.82 cpu/rtt=  79.94 us | tunnel p50=  175.69 p99=  296.12 cpu/rtt= 219.50 us | bulk 1p=  7.88 Gbps (100.0%, sw cpu 97%) 8p=  8.70 Gbps (100.0%, sw cpu 97%) | idle=  0.000% trickle= 34.93%
  trial 4 | epoll run, 50 us spin              | local p50=   90.25 p99=  167.56 cpu/rtt=  91.78 us | tunnel p50=  206.57 p99=  313.05 cpu/rtt= 298.96 us | bulk 1p=  6.67 Gbps (100.0%, sw cpu 98%) 8p=  3.49 Gbps (98.8%, sw cpu 62%) | idle=  0.000% trickle= 51.79%
  trial 4 | epoll run, 100 us spin             | local p50=   84.48 p99=  160.34 cpu/rtt=  85.04 us | tunnel p50=   72.49 p99=  518.51 cpu/rtt= 169.26 us | bulk 1p=  5.68 Gbps (77.5%, sw cpu 91%) 8p=  4.77 Gbps (100.0%, sw cpu 79%) | idle=  0.000% trickle= 84.99%
  trial 5 | poll + 1 ms sleep (old CLI)        | local p50= 2240.48 p99= 2818.54 cpu/rtt=  76.71 us | tunnel p50= 3342.62 p99= 7853.22 cpu/rtt= 224.24 us | bulk 1p=  6.86 Gbps (100.0%, sw cpu 97%) 8p=  9.52 Gbps (100.0%, sw cpu 97%) | idle=  2.921% trickle=  6.42%
  trial 5 | poll + spin/yield/50us (old bench) | local p50=   79.42 p99=  128.03 cpu/rtt=  84.01 us | tunnel p50=   94.61 p99=  146.64 cpu/rtt= 191.96 us | bulk 1p=  7.09 Gbps (100.0%, sw cpu 98%) 8p=  7.68 Gbps (100.0%, sw cpu 98%) | idle= 12.452% trickle= 99.99%
  trial 5 | epoll run, no spin                 | local p50=  132.29 p99=  219.10 cpu/rtt=  59.27 us | tunnel p50=  235.92 p99=  337.34 cpu/rtt= 151.73 us | bulk 1p=  6.55 Gbps (99.8%, sw cpu 99%) 8p=  7.01 Gbps (100.0%, sw cpu 98%) | idle=  0.000% trickle= 20.05%
  trial 5 | epoll run, 25 us spin              | local p50=   81.61 p99=  177.73 cpu/rtt=  83.48 us | tunnel p50=  185.44 p99=  280.73 cpu/rtt= 225.47 us | bulk 1p=  7.60 Gbps (99.8%, sw cpu 99%) 8p=  7.89 Gbps (100.0%, sw cpu 100%) | idle=  0.000% trickle= 34.98%
  trial 5 | epoll run, 50 us spin              | local p50=   74.14 p99=  112.17 cpu/rtt=  76.48 us | tunnel p50=  151.15 p99=  227.68 cpu/rtt= 232.78 us | bulk 1p= 10.22 Gbps (100.0%, sw cpu 99%) 8p=  9.65 Gbps (100.0%, sw cpu 99%) | idle=  0.000% trickle= 56.23%
  trial 5 | epoll run, 100 us spin             | local p50=   78.75 p99=  114.27 cpu/rtt=  79.63 us | tunnel p50=  106.39 p99=  166.03 cpu/rtt= 219.52 us | bulk 1p= 10.39 Gbps (100.0%, sw cpu 97%) 8p= 10.04 Gbps (100.0%, sw cpu 96%) | idle=  0.000% trickle= 92.94%

| Loop | local RTT p50 (us) | local RTT p99 (us) | switch CPU / local RTT (us) | tunnel RTT p50 (us) | tunnel RTT p99 (us) | switch CPU / tunnel RTT (us) | bulk 1 pair (Gbps) | bulk 8 pairs (Gbps) | idle CPU, 100 sandboxes (% core) | trickle CPU, 100 x 1 frame / 10 ms (% core) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| poll + 1 ms sleep (old CLI) | 2223.01 `[17.27–2240.66]` | 2818.54 `[2353.03–3235.82]` | 76.70 `[12.28–85.95]` | 3334.49 `[3326.24–3342.62]` | 5095.99 `[4518.98–7853.22]` | 199.47 `[189.35–224.24]` | 6.86 `[4.13–8.72]` | 5.85 `[4.33–9.52]` | 2.760 `[1.949–2.921]` | 5.58 `[5.05–6.42]` |
| poll + spin/yield/50us (old bench) | 66.38 `[15.76–79.42]` | 121.68 `[109.09–134.32]` | 68.00 `[25.64–84.01]` | 76.58 `[28.38–94.61]` | 146.64 `[130.12–216.66]` | 159.99 `[83.06–191.96]` | 6.58 `[1.28–9.73]` | 7.68 `[2.27–9.33]` | 13.963 `[10.332–15.205]` | 99.97 `[66.19–99.99]` |
| epoll run, no spin | 143.15 `[24.85–145.39]` | 212.74 `[90.50–227.57]` | 61.15 `[14.97–61.27]` | 235.92 `[44.19–249.49]` | 342.00 `[98.45–449.18]` | 151.73 `[35.60–158.69]` | 6.55 `[1.92–8.34]` | 6.10 `[2.60–7.01]` | 0.000 `[0.000–0.000]` | 12.86 `[8.83–20.05]` |
| epoll run, 25 us spin | 22.56 `[17.38–81.61]` | 158.64 `[77.66–177.73]` | 19.26 `[17.77–83.48]` | 128.13 `[123.69–185.44]` | 280.73 `[209.96–3341.95]` | 117.13 `[113.01–225.47]` | 5.39 `[2.82–7.88]` | 6.08 `[2.02–8.70]` | 0.000 `[0.000–0.000]` | 34.93 `[29.94–34.98]` |
| epoll run, 50 us spin | 77.57 `[18.11–90.34]` | 167.56 `[112.17–882.17]` | 79.80 `[37.09–91.78]` | 159.57 `[40.03–206.57]` | 299.93 `[227.68–447.43]` | 232.78 `[125.97–298.96]` | 5.07 `[2.26–10.22]` | 5.83 `[2.09–9.65]` | 0.000 `[0.000–0.000]` | 49.70 `[33.86–56.23]` |
| epoll run, 100 us spin | 73.84 `[18.34–84.48]` | 149.91 `[111.97–975.66]` | 75.78 `[21.73–85.04]` | 106.39 `[72.49–258.86]` | 518.51 `[160.80–680.61]` | 213.32 `[169.26–254.92]` | 5.68 `[2.85–10.39]` | 4.77 `[2.54–10.04]` | 0.000 `[0.000–0.000]` | 78.10 `[64.81–92.94]` |

bulk switch-thread CPU, % of one core until the last frame (median [min–max]):
  poll + 1 ms sleep (old CLI)        1 pair 87.9 `[64.2–98.4]` | 8 pairs 93.2 `[80.8–97.2]`
  poll + spin/yield/50us (old bench) 1 pair 97.5 `[55.4–98.5]` | 8 pairs 98.4 `[51.1–99.3]`
  epoll run, no spin                 1 pair 97.7 `[34.3–99.1]` | 8 pairs 92.4 `[56.4–99.2]`
  epoll run, 25 us spin              1 pair 70.7 `[48.1–98.9]` | 8 pairs 95.1 `[53.3–99.7]`
  epoll run, 50 us spin              1 pair 86.2 `[42.2–99.4]` | 8 pairs 91.1 `[51.7–99.4]`
  epoll run, 100 us spin             1 pair 91.3 `[55.3–98.6]` | 8 pairs 78.6 `[59.2–96.5]`

bulk delivered % (median [min–max]):
  poll + 1 ms sleep (old CLI)        1 pair 93.9 `[81.1–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  poll + spin/yield/50us (old bench) 1 pair 98.9 `[57.5–100.0]` | 8 pairs 100.0 `[99.0–100.0]`
  epoll run, no spin                 1 pair 99.8 `[90.4–100.0]` | 8 pairs 100.0 `[98.5–100.0]`
  epoll run, 25 us spin              1 pair 92.7 `[82.9–100.0]` | 8 pairs 100.0 `[94.2–100.0]`
  epoll run, 50 us spin              1 pair 93.9 `[78.5–100.0]` | 8 pairs 100.0 `[98.8–100.0]`
  epoll run, 100 us spin             1 pair 84.4 `[77.5–100.0]` | 8 pairs 100.0 `[98.1–100.0]`
exit 0
```

```text
# run 2 commit 02fed97 start=2026-11-29T18:48:03Z load=18.54 23.96 23.96
=== Switch loop: polling vs epoll, same run ===
trials=5 rtt=100+1000 x 64 B | bulk 100000 x 1,500 B over 1 and 8 pairs | idle 100 sandboxes, 3 s
  trial 1 | poll + 1 ms sleep (old CLI)        | local p50= 2232.29 p99= 2321.85 cpu/rtt=  80.10 us | tunnel p50= 3300.19 p99=12332.82 cpu/rtt= 187.19 us | bulk 1p=  9.89 Gbps (100.0%, sw cpu 98%) 8p=  8.37 Gbps (100.0%, sw cpu 98%) | idle=  2.059% trickle=  4.97%
  trial 1 | poll + spin/yield/50us (old bench) | local p50=   71.42 p99=  105.31 cpu/rtt=  71.98 us | tunnel p50=   89.68 p99=  135.15 cpu/rtt= 183.93 us | bulk 1p= 10.08 Gbps (100.0%, sw cpu 97%) 8p=  6.42 Gbps (100.0%, sw cpu 98%) | idle= 11.844% trickle= 99.98%
  trial 1 | epoll run, no spin                 | local p50=  115.42 p99=  231.52 cpu/rtt=  53.18 us | tunnel p50=  195.91 p99=  294.04 cpu/rtt= 132.90 us | bulk 1p= 10.81 Gbps (100.0%, sw cpu 100%) 8p= 10.22 Gbps (100.0%, sw cpu 100%) | idle=  0.000% trickle= 23.65%
  trial 1 | epoll run, 25 us spin              | local p50=   62.30 p99=  137.98 cpu/rtt=  64.38 us | tunnel p50=  143.27 p99=  261.56 cpu/rtt= 193.61 us | bulk 1p= 11.20 Gbps (100.0%, sw cpu 96%) 8p= 10.36 Gbps (100.0%, sw cpu 97%) | idle=  0.000% trickle= 45.93%
  trial 1 | epoll run, 50 us spin              | local p50=   63.11 p99=  129.96 cpu/rtt=  65.45 us | tunnel p50=   82.60 p99=  204.64 cpu/rtt= 185.44 us | bulk 1p= 11.40 Gbps (100.0%, sw cpu 97%) 8p= 10.44 Gbps (100.0%, sw cpu 99%) | idle=  0.000% trickle= 61.65%
  trial 1 | epoll run, 100 us spin             | local p50=   73.55 p99=  107.80 cpu/rtt=  71.95 us | tunnel p50=   81.65 p99=  127.62 cpu/rtt= 167.55 us | bulk 1p= 11.13 Gbps (100.0%, sw cpu 96%) 8p= 10.72 Gbps (100.0%, sw cpu 98%) | idle=  0.000% trickle= 95.03%
  trial 2 | poll + 1 ms sleep (old CLI)        | local p50= 2208.08 p99= 2296.08 cpu/rtt=  69.30 us | tunnel p50= 3288.51 p99= 4378.75 cpu/rtt= 151.02 us | bulk 1p= 10.92 Gbps (100.0%, sw cpu 99%) 8p= 10.15 Gbps (100.0%, sw cpu 96%) | idle=  1.481% trickle=  5.29%
  trial 2 | poll + spin/yield/50us (old bench) | local p50=   76.24 p99=  177.51 cpu/rtt=  76.63 us | tunnel p50=  100.72 p99=  154.68 cpu/rtt= 207.97 us | bulk 1p=  6.44 Gbps (97.9%, sw cpu 100%) 8p=  4.07 Gbps (100.0%, sw cpu 72%) | idle= 12.331% trickle= 99.67%
  trial 2 | epoll run, no spin                 | local p50=  158.05 p99=  283.98 cpu/rtt=  68.09 us | tunnel p50=  242.23 p99=  357.74 cpu/rtt= 154.48 us | bulk 1p=  7.06 Gbps (99.8%, sw cpu 98%) 8p=  9.92 Gbps (100.0%, sw cpu 98%) | idle=  0.000% trickle= 23.01%
  trial 2 | epoll run, 25 us spin              | local p50=   69.97 p99=  146.10 cpu/rtt=  71.56 us | tunnel p50=  144.97 p99=  258.91 cpu/rtt= 195.09 us | bulk 1p= 10.97 Gbps (100.0%, sw cpu 98%) 8p=  8.99 Gbps (100.0%, sw cpu 99%) | idle=  0.000% trickle= 45.01%
  trial 2 | epoll run, 50 us spin              | local p50=   62.12 p99=  125.98 cpu/rtt=  66.34 us | tunnel p50=   87.97 p99=  194.92 cpu/rtt= 196.33 us | bulk 1p= 11.12 Gbps (100.0%, sw cpu 96%) 8p= 10.28 Gbps (100.0%, sw cpu 100%) | idle=  0.000% trickle= 67.05%
  trial 2 | epoll run, 100 us spin             | local p50=   66.08 p99=  115.47 cpu/rtt=  67.95 us | tunnel p50=   84.87 p99=  136.98 cpu/rtt= 172.20 us | bulk 1p= 10.98 Gbps (100.0%, sw cpu 98%) 8p= 10.31 Gbps (100.0%, sw cpu 99%) | idle=  0.000% trickle= 96.84%
  trial 3 | poll + 1 ms sleep (old CLI)        | local p50= 2198.45 p99= 2284.88 cpu/rtt=  64.30 us | tunnel p50= 3302.17 p99= 4448.13 cpu/rtt= 178.68 us | bulk 1p=  7.11 Gbps (100.0%, sw cpu 97%) 8p=  7.87 Gbps (100.0%, sw cpu 99%) | idle=  1.921% trickle=  4.21%
  trial 3 | poll + spin/yield/50us (old bench) | local p50=   62.86 p99=   97.55 cpu/rtt=  63.98 us | tunnel p50=   81.18 p99=  130.69 cpu/rtt= 167.90 us | bulk 1p= 11.04 Gbps (100.0%, sw cpu 98%) 8p= 10.31 Gbps (100.0%, sw cpu 98%) | idle= 10.759% trickle= 99.89%
  trial 3 | epoll run, no spin                 | local p50=  146.87 p99=  245.67 cpu/rtt=  63.82 us | tunnel p50=  246.97 p99=  422.10 cpu/rtt= 159.26 us | bulk 1p= 10.08 Gbps (100.0%, sw cpu 97%) 8p=  9.79 Gbps (100.0%, sw cpu 97%) | idle=  0.000% trickle= 23.00%
  trial 3 | epoll run, 25 us spin              | local p50=   74.85 p99=  143.72 cpu/rtt=  76.17 us | tunnel p50=  155.12 p99=  290.65 cpu/rtt= 204.61 us | bulk 1p=  9.92 Gbps (100.0%, sw cpu 97%) 8p=  6.48 Gbps (100.0%, sw cpu 98%) | idle=  0.000% trickle= 35.30%
  trial 3 | epoll run, 50 us spin              | local p50=   69.50 p99=  113.67 cpu/rtt=  72.33 us | tunnel p50=  169.33 p99=  241.31 cpu/rtt= 262.79 us | bulk 1p=  9.39 Gbps (100.0%, sw cpu 97%) 8p=  7.86 Gbps (100.0%, sw cpu 97%) | idle=  0.000% trickle= 67.58%
  trial 3 | epoll run, 100 us spin             | local p50=   62.57 p99=  105.21 cpu/rtt=  63.99 us | tunnel p50=   82.48 p99=  133.26 cpu/rtt= 175.50 us | bulk 1p=  7.83 Gbps (100.0%, sw cpu 97%) 8p=  9.81 Gbps (100.0%, sw cpu 99%) | idle=  0.000% trickle= 96.40%
  trial 4 | poll + 1 ms sleep (old CLI)        | local p50= 2188.05 p99= 2284.84 cpu/rtt=  59.56 us | tunnel p50= 3288.47 p99= 4332.39 cpu/rtt= 156.69 us | bulk 1p= 10.74 Gbps (100.0%, sw cpu 96%) 8p= 10.52 Gbps (100.0%, sw cpu 99%) | idle=  1.845% trickle=  5.06%
  trial 4 | poll + spin/yield/50us (old bench) | local p50=   62.84 p99=  102.33 cpu/rtt=  67.99 us | tunnel p50=   90.52 p99=  147.47 cpu/rtt= 184.04 us | bulk 1p=  8.41 Gbps (100.0%, sw cpu 99%) 8p=  6.85 Gbps (100.0%, sw cpu 100%) | idle= 10.946% trickle= 98.52%
  trial 4 | epoll run, no spin                 | local p50=  111.60 p99=  184.26 cpu/rtt=  51.50 us | tunnel p50=  211.43 p99=  325.19 cpu/rtt= 144.68 us | bulk 1p= 11.26 Gbps (100.0%, sw cpu 98%) 8p=  9.75 Gbps (100.0%, sw cpu 97%) | idle=  0.000% trickle= 21.72%
  trial 4 | epoll run, 25 us spin              | local p50=   68.09 p99=  142.84 cpu/rtt=  70.04 us | tunnel p50=  138.72 p99=  235.47 cpu/rtt= 187.96 us | bulk 1p= 11.41 Gbps (100.0%, sw cpu 99%) 8p= 10.15 Gbps (100.0%, sw cpu 98%) | idle=  0.000% trickle= 39.86%
  trial 4 | epoll run, 50 us spin              | local p50=   66.61 p99=  156.19 cpu/rtt=  69.29 us | tunnel p50=  170.45 p99=  339.51 cpu/rtt= 249.06 us | bulk 1p=  7.24 Gbps (100.0%, sw cpu 95%) 8p=  5.91 Gbps (99.9%, sw cpu 95%) | idle=  0.000% trickle= 65.85%
  trial 4 | epoll run, 100 us spin             | local p50=   64.36 p99=  110.66 cpu/rtt=  67.83 us | tunnel p50=   85.58 p99=  154.25 cpu/rtt= 180.55 us | bulk 1p= 10.80 Gbps (100.0%, sw cpu 99%) 8p= 10.42 Gbps (100.0%, sw cpu 98%) | idle=  0.000% trickle= 96.47%
  trial 5 | poll + 1 ms sleep (old CLI)        | local p50= 2193.82 p99= 2287.25 cpu/rtt=  61.21 us | tunnel p50= 3280.93 p99= 4359.12 cpu/rtt= 143.25 us | bulk 1p=  9.54 Gbps (100.0%, sw cpu 98%) 8p= 10.49 Gbps (100.0%, sw cpu 96%) | idle=  1.304% trickle=  4.01%
  trial 5 | poll + spin/yield/50us (old bench) | local p50=   58.49 p99=  121.93 cpu/rtt=  60.00 us | tunnel p50=   76.39 p99=  113.66 cpu/rtt= 160.00 us | bulk 1p= 11.15 Gbps (100.0%, sw cpu 96%) 8p= 10.44 Gbps (100.0%, sw cpu 97%) | idle= 10.001% trickle= 97.72%
  trial 5 | epoll run, no spin                 | local p50=  129.29 p99=  212.26 cpu/rtt=  58.45 us | tunnel p50=  214.30 p99=  360.43 cpu/rtt= 146.07 us | bulk 1p=  8.57 Gbps (100.0%, sw cpu 97%) 8p=  5.91 Gbps (100.0%, sw cpu 99%) | idle=  0.000% trickle= 22.74%
  trial 5 | epoll run, 25 us spin              | local p50=   69.36 p99=  123.71 cpu/rtt=  71.37 us | tunnel p50=  158.03 p99=  251.10 cpu/rtt= 204.32 us | bulk 1p= 10.58 Gbps (100.0%, sw cpu 99%) 8p= 10.46 Gbps (100.0%, sw cpu 97%) | idle=  0.000% trickle= 42.38%
  trial 5 | epoll run, 50 us spin              | local p50=   66.57 p99=  162.83 cpu/rtt=  63.12 us | tunnel p50=  144.86 p99=  247.45 cpu/rtt= 228.15 us | bulk 1p=  7.36 Gbps (100.0%, sw cpu 98%) 8p=  9.77 Gbps (100.0%, sw cpu 97%) | idle=  0.000% trickle= 64.47%
  trial 5 | epoll run, 100 us spin             | local p50=   61.12 p99=  111.80 cpu/rtt=  63.76 us | tunnel p50=   86.09 p99=  152.94 cpu/rtt= 181.31 us | bulk 1p= 10.67 Gbps (100.0%, sw cpu 97%) 8p=  6.67 Gbps (100.0%, sw cpu 99%) | idle=  0.000% trickle= 89.19%

| Loop | local RTT p50 (us) | local RTT p99 (us) | switch CPU / local RTT (us) | tunnel RTT p50 (us) | tunnel RTT p99 (us) | switch CPU / tunnel RTT (us) | bulk 1 pair (Gbps) | bulk 8 pairs (Gbps) | idle CPU, 100 sandboxes (% core) | trickle CPU, 100 x 1 frame / 10 ms (% core) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| poll + 1 ms sleep (old CLI) | 2198.45 `[2188.05–2232.29]` | 2287.25 `[2284.84–2321.85]` | 64.30 `[59.56–80.10]` | 3288.51 `[3280.93–3302.17]` | 4378.75 `[4332.39–12332.82]` | 156.69 `[143.25–187.19]` | 9.89 `[7.11–10.92]` | 10.15 `[7.87–10.52]` | 1.845 `[1.304–2.059]` | 4.97 `[4.01–5.29]` |
| poll + spin/yield/50us (old bench) | 62.86 `[58.49–76.24]` | 105.31 `[97.55–177.51]` | 67.99 `[60.00–76.63]` | 89.68 `[76.39–100.72]` | 135.15 `[113.66–154.68]` | 183.93 `[160.00–207.97]` | 10.08 `[6.44–11.15]` | 6.85 `[4.07–10.44]` | 10.946 `[10.001–12.331]` | 99.67 `[97.72–99.98]` |
| epoll run, no spin | 129.29 `[111.60–158.05]` | 231.52 `[184.26–283.98]` | 58.45 `[51.50–68.09]` | 214.30 `[195.91–246.97]` | 357.74 `[294.04–422.10]` | 146.07 `[132.90–159.26]` | 10.08 `[7.06–11.26]` | 9.79 `[5.91–10.22]` | 0.000 `[0.000–0.000]` | 23.00 `[21.72–23.65]` |
| epoll run, 25 us spin | 69.36 `[62.30–74.85]` | 142.84 `[123.71–146.10]` | 71.37 `[64.38–76.17]` | 144.97 `[138.72–158.03]` | 258.91 `[235.47–290.65]` | 195.09 `[187.96–204.61]` | 10.97 `[9.92–11.41]` | 10.15 `[6.48–10.46]` | 0.000 `[0.000–0.000]` | 42.38 `[35.30–45.93]` |
| epoll run, 50 us spin | 66.57 `[62.12–69.50]` | 129.96 `[113.67–162.83]` | 66.34 `[63.12–72.33]` | 144.86 `[82.60–170.45]` | 241.31 `[194.92–339.51]` | 228.15 `[185.44–262.79]` | 9.39 `[7.24–11.40]` | 9.77 `[5.91–10.44]` | 0.000 `[0.000–0.000]` | 65.85 `[61.65–67.58]` |
| epoll run, 100 us spin | 64.36 `[61.12–73.55]` | 110.66 `[105.21–115.47]` | 67.83 `[63.76–71.95]` | 84.87 `[81.65–86.09]` | 136.98 `[127.62–154.25]` | 175.50 `[167.55–181.31]` | 10.80 `[7.83–11.13]` | 10.31 `[6.67–10.72]` | 0.000 `[0.000–0.000]` | 96.40 `[89.19–96.84]` |

bulk switch-thread CPU, % of one core until the last frame (median [min–max]):
  poll + 1 ms sleep (old CLI)        1 pair 97.5 `[96.4–98.6]` | 8 pairs 98.1 `[95.8–99.0]`
  poll + spin/yield/50us (old bench) 1 pair 98.0 `[96.5–99.6]` | 8 pairs 98.1 `[72.2–99.6]`
  epoll run, no spin                 1 pair 97.6 `[97.0–99.5]` | 8 pairs 98.0 `[97.3–99.5]`
  epoll run, 25 us spin              1 pair 98.0 `[96.2–99.0]` | 8 pairs 97.5 `[96.7–99.0]`
  epoll run, 50 us spin              1 pair 97.2 `[95.2–98.3]` | 8 pairs 97.4 `[95.1–99.6]`
  epoll run, 100 us spin             1 pair 97.4 `[96.5–98.7]` | 8 pairs 98.5 `[97.6–99.5]`

bulk delivered % (median [min–max]):
  poll + 1 ms sleep (old CLI)        1 pair 100.0 `[100.0–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  poll + spin/yield/50us (old bench) 1 pair 100.0 `[97.9–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  epoll run, no spin                 1 pair 100.0 `[99.8–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  epoll run, 25 us spin              1 pair 100.0 `[100.0–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
  epoll run, 50 us spin              1 pair 100.0 `[100.0–100.0]` | 8 pairs 100.0 `[99.9–100.0]`
  epoll run, 100 us spin             1 pair 100.0 `[100.0–100.0]` | 8 pairs 100.0 `[100.0–100.0]`
exit 0
```

## Egress destinations no tenant rule can allow: per-packet cost (issue 527)

`SwitchConfig::refused_egress` runs on every external egress packet before the sandbox's policy
(`SwitchConfig::egress_denied`, then the protected metadata, link-local, loopback and unspecified
ranges). Question: does it change the steady-state verdict cost?

- **Command**: `cargo test -p rvisor-worker-switch --release --test acceptance_t6 bench_ -- --nocapture`,
  the "remembered-verdict steady-state" line: 50,000 x 1,400 B TCP packets on an authorised flow.
  At this branch the loop also runs `refused_egress` with four `egress_denied` entries (a listen
  address and three control-plane addresses), as a worker will configure it. Three binaries built
  back to back, run interleaved (before, after, after2, six rounds): "before" is
  `crates/rvisor-worker-switch` from `origin/main` (`31392da`, no check); "after" is a first
  version that compared each entry as an `IpCidr` and checked the IPv4-mapped form separately;
  "after2" is the committed version, which keeps each entry as a 128-bit network and mask in the
  IPv4-mapped space and compares the destination once.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`.
- **Machine**: x86-64 AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under
  WSL2, Linux 6.18.58, shared with other agents (1-minute load average 21 before and after).

| binary | ns/pkt, six interleaved runs (sorted) | median |
|---|---|---:|
| before (no check) | 70.2, 70.5, 72.0, 75.8, 102.3, 110.7 | 73.9 |
| after (first version) | 77.3, 78.1, 79.0, 80.2, 84.1, 104.3 | 79.6 |
| after2 (committed) | 70.4, 70.7, 72.7, 75.1, 76.6, 83.1 | 73.9 |

An earlier three-pair run of before against after, at a 1-minute load of about 11, gave
69.3 / 74.8, 69.0 / 74.4 and 68.9 / 76.4 ns/pkt.

**Decided**:
- The first version cost about 6 ns per packet, about 8 % of the verdict. The committed
  precompiled matcher shows no difference from no check at all: the medians are equal, and the
  spread is wider than any gap. So the steady-state verdict cost is unchanged within what this host
  can resolve.
- Not measured: lists longer than four entries. The check is linear in the list, and a worker
  configures a handful of entries.

---

## Host-socket uplink download asymmetry re-measurement (post-`#610`, Phase 2 Step 9)

At commit `a793791` (above), `egress_uplink_3col` showed a 3.8x download asymmetry: `1,108.1` Mbit/s
download (`9.6%` uplink thread busy) against `4,237.9` Mbit/s upload (`77.4%` busy), attributed to
late guest acknowledgements on 32 KiB GSO frames. PR `#610` fixed delayed-ACK MSS-segment counting
for GSO frames in `rvisor-kernel-net`. This re-measurement checks whether any download bottleneck
remains in `HostSocketUplink` after `#610` and after the Step 9 hardening changes (7/8 small-tenant
reserve, `is_running()` health check + `egress_uplink_down_drops`, prompt lease-expiry teardown, and
UDP admission-before-eviction).

### Environment & reproduction

- **Command**: `cargo bench -p rvisor-worker-switch --bench egress_uplink_3col` (5 interleaved trials
  across all 4 columns).
- **Commits**:
  - Baseline (pre-Step-9, post-`#610`): `a0036747753d435bccec26ccd6ce7c83050b9a53` (`a003674`), 1-minute load average `7.03` after run.
  - Post-Step-9 hardening (branch `net-step9-uplink-hardening`): 1-minute load average `12.12` before and `11.87` after run.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (optimised).
- **Machine**: x86-64 AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under
  WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`, shared with other agents.
- **`runsc`**: `release-20261123.2`, `--platform=systrap --network=sandbox`, over veth MTU 1500 inside `unshare -Urn`.

### Summary (median `[min-max]` over 5 trials)

#### Baseline on `main` post-`#610` (`a003674`, load ~7.0)

| metric | native Linux (loopback) | native Linux (veth mtu 1500) | runsc systrap --network=sandbox (veth mtu 1500) | rvisor guest stack -> switch -> uplink (host leg loopback) |
|---|---:|---:|---:|---:|
| connect p50 (us) | 18.6 [18.1-19.2] | 16.5 [15.2-18.7] | 245.5 [240.8-259.4] | 182.2 [181.4-184.1] |
| connect p90 (us) | 24.9 [22.1-28.1] | 23.5 [20.7-28.9] | 353.9 [309.2-359.8] | 226.4 [219.7-241.4] |
| upload goodput (Mbit/s) | 23532.7 [22674.5-24672.8] | 25245.4 [23949.3-34422.2] | 24848.9 [17594.1-29545.8] | 6024.8 [5944.3-6142.0] |
| download goodput (Mbit/s) | 37713.3 [32138.7-37965.3] | 37329.1 [27850.1-39940.7] | 24046.8 [21845.7-26073.3] | 8995.2 [8278.5-9356.8] |
| uplink CPU, upload (ms/GB) | n/a | n/a | n/a | 1077.2 [1053.7-1104.8] |
| uplink CPU, download (ms/GB) | n/a | n/a | n/a | 530.3 [503.6-590.6] |
| uplink thread busy, upload (%) | n/a | n/a | n/a | 81.1 [80.5-83.0] |
| uplink thread busy, download (%) | n/a | n/a | n/a | 59.6 [57.7-63.7] |

#### Post-Step-9 hardening (`net-step9-uplink-hardening`, load ~12.0)

| metric | native Linux (loopback) | native Linux (veth mtu 1500) | runsc systrap --network=sandbox (veth mtu 1500) | rvisor guest stack -> switch -> uplink (host leg loopback) |
|---|---:|---:|---:|---:|
| connect p50 (us) | 19.4 [19.2-22.8] | 18.8 [15.9-23.5] | 328.3 [263.4-360.3] | 221.8 [196.4-248.2] |
| connect p90 (us) | 24.2 [21.5-47.2] | 22.1 [18.2-39.9] | 495.4 [370.0-527.8] | 281.4 [238.5-307.8] |
| upload goodput (Mbit/s) | 19938.6 [13531.8-21765.2] | 18607.9 [13202.1-22744.2] | 14481.1 [12237.5-22313.2] | 4297.3 [3016.5-5833.7] |
| download goodput (Mbit/s) | 33653.3 [22879.3-35812.8] | 23927.9 [17789.8-38031.6] | 13701.4 [11014.5-20190.6] | 7332.9 [5878.2-9017.5] |
| uplink CPU, upload (ms/GB) | n/a | n/a | n/a | 1478.5 [1124.6-1631.9] |
| uplink CPU, download (ms/GB) | n/a | n/a | n/a | 668.2 [592.1-765.8] |
| uplink thread busy, upload (%) | n/a | n/a | n/a | 79.9 [61.5-82.6] |
| uplink thread busy, download (%) | n/a | n/a | n/a | 60.0 [54.3-67.7] |

### Conclusions & decisions

1. **The `1.1 Gbit/s` download asymmetry is completely eliminated by `#610`.** Download jumped from
   `1,108.1` Mbit/s (`9.6%` uplink busy at `a793791`) to `8,995.2` Mbit/s (`59.6%` busy) on `main`
   (`a003674`) and `7,332.9` Mbit/s (`60.0%` busy) under higher host load on the hardening branch —
   now **1.5x–1.7x faster than upload** (`6,024.8` / `4,297.3` Mbit/s) with `retrans total 0` in
   every trial.
2. **Why download is now faster than upload:** Probe counters show the gateway stack emits `~2,016`
   x `33 KiB` GSO frames on download (`gso_enabled: true`), whereas the guest stack in
   `tests/support/mod.rs` uses `TcpConfig::default()` (`gso_enabled: false`) and emits `~46,350` x
   `1.4 KiB` MSS frames on upload.
3. **No extra dataplane complexity added to `relay_turn`:** A direct-copy variant bypassing the
   `to_host`/`to_sandbox` staging vectors on empty-buffer turns was tested in `rvisor-only` and
   3-column runs; on this shared host, run-to-run variance (~20%) was far wider than any copy
   difference, so `relay_turn` stays in its simpler form per the Core Engineering Rule.
4. **Not measured here:** Bare-metal Linux, native arm64, real WAN RTT / `netem` delay, or multiple
   concurrent bulk flows.

<details><summary>Raw summary output (baseline a003674 and post-Step-9 hardening)</summary>

```text
=== Baseline a003674 (load_after=7.03) ===
egress_uplink_3col: 5 interleaved trials; 200 connects, 64 MiB each way
trial 0 rvisor uplink: connect p50=181.7 us, p90=226.9 us, up=6142.0 Mbps, down=9225.7 Mbps, up_cpu=1081.3 ms/GB (83.0%), down_cpu=503.6 ms/GB (58.1%)
trial 1 rvisor uplink: connect p50=181.4 us, p90=219.7 us, up=6123.0 Mbps, down=8623.5 Mbps, up_cpu=1053.7 ms/GB (80.7%), down_cpu=590.6 ms/GB (63.7%)
trial 2 rvisor uplink: connect p50=182.2 us, p90=224.5 us, up=6024.8 Mbps, down=9356.8 Mbps, up_cpu=1077.2 ms/GB (81.1%), down_cpu=527.0 ms/GB (61.6%)
trial 3 rvisor uplink: connect p50=183.2 us, p90=241.4 us, up=5944.3 Mbps, down=8995.2 Mbps, up_cpu=1104.8 ms/GB (82.1%), down_cpu=530.3 ms/GB (59.6%)
trial 4 rvisor uplink: connect p50=184.1 us, p90=226.4 us, up=5994.8 Mbps, down=8278.5 Mbps, up_cpu=1074.8 ms/GB (80.5%), down_cpu=557.3 ms/GB (57.7%)
uplink stats: tcp_opened=1010, tcp_open=0, bytes_to_host=335544410, bytes_to_sandbox=335544325, inbox_drops=0, nic_full=0, relay_turns=8663, sandbox_send_full=2745, host_write_full=0, running=true
runsc: runsc version release-20261123.2

=== Post-Step-9 hardening (load_before=12.12, load_after=11.87) ===
egress_uplink_3col: 5 interleaved trials; 200 connects, 64 MiB each way
probe upload (trial 4): wall 125.2 ms; rvisor-uplink cpu 79%; frames guest->uplink 46350, uplink->guest 739; retrans total 0
probe download (trial 4): wall 59.7 ms; rvisor-uplink cpu 68%; frames guest->uplink 652, uplink->guest 2010 (33439 B avg); retrans total 0
uplink stats: tcp_opened=1010, tcp_open=0, bytes_to_host=335544410, bytes_to_sandbox=335544325, inbox_drops=0, nic_full=0, relay_turns=8778, sandbox_send_full=2698, host_write_full=0, running=true
switch stats: egress_uplink_frames=238933, egress_uplink_down_drops=0, egress_return_frames=16803, egress_return_drops=0
runsc: runsc version release-20261123.2
```

</details>

---

## Quiet x86-64 `l2_wakeup_bench` Run (`c8i.2xlarge`, Issue `#1059` Cell 1 — Settles Open Decision 2)

### Environment & Reproduction

- **Date**: 2026-11-30
- **Issue**: `#1059` (Cell 1, Phase 2 Step 3 under `#229`)
- **Commit**: `6fa6f10fe3a608bfa1a04555daf30526e75d0c20` (`6fa6f10f`, `origin/main`)
- **Command**:
  ```bash
  ulimit -n 16384 && cargo bench -p rvisor-worker-switch --bench l2_wakeup_bench
  ```
- **Toolchain & Build Profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimised)
- **Hardware / OS / Kernel**: AWS EC2 `c8i.2xlarge` (Intel Xeon 6975P-C Granite Rapids, 8 vCPU / 4 cores × 2 threads, 16 GiB RAM, AWS Nitro nested KVM `--cpu-options NestedVirtualization=enabled`, Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws x86_64`), `net.core.rmem_max=4194304`, `net.core.wmem_max=4194304`. Quiet dedicated instance (no concurrent builds).
- **Operational FD finding**: `100` idle `WardenShmNicPump` instances hold `1,436` file descriptors, which exceeds Ubuntu's default `ulimit -n 1024` soft limit; `ulimit -n 16384` was required for the run (matching the arm64 `#373` finding). Production workers hosting dense sandboxes must raise `RLIMIT_NOFILE` accordingly.

### Summary (5 Interleaved Trials, Median `[min–max]`)

| Strategy | RTT p50 (us) | RTT p99 (us) | pump CPU / RTT (us) | idle CPU, 100 pumps (% core) | trickle CPU, 100 pumps (% core) |
|---|---:|---:|---:|---:|---:|
| blocking, 25ms (old) | 35.04 `[32.96–52.20]` | 56.02 `[46.76–70.58]` | 27.73 `[26.91–39.65]` | 2.436 `[2.229–3.306]` | 12.80 `[12.50–14.43]` |
| inline TX (`rx_spin = 0`, default) | **30.12** `[27.57–36.24]` | **42.86** `[40.31–46.58]` | **19.24** `[13.59–20.26]` | **0.090** `[0.089–0.092]` | **7.27** `[4.09–7.75]` |
| inline TX + 25us spin | **4.71** `[4.46–4.78]` | **14.32** `[11.29–15.64]` | **10.20** `[9.42–10.31]` | **0.091** `[0.087–0.092]` | **31.88** `[30.68–32.92]` |
| inline TX + 50us spin | 4.71 `[4.40–4.82]` | 12.18 `[11.07–14.79]` | 9.77 `[9.54–10.15]` | 0.090 `[0.089–0.093]` | 56.96 `[55.75–57.98]` |

### Decisions Guided by These Numbers (Settles Open Decision 2)

1. **Keep `WardenNicPumpConfig::rx_spin = 0` (`inline TX`) as the dense multi-tenant default:**
   - Across 5 interleaved trials on a quiet Granite Rapids x86-64 host, `inline TX` (`rx_spin = 0`) delivers **`30.12 us`** p50 RTT (`42.86 us` p99), **`0.090%`** idle CPU across 100 pumps (a **27×** reduction from the old `25 ms` blocking pump's `2.436%`), and **`7.27%`** trickle CPU across 100 pumps.
   - Enabling `rx_spin = 25 us` raises trickle CPU to **`31.88%`** of a core across 100 pumps (**`4.4×`** higher, costing an extra **`24.6%`** of a core per 100 trickling sandboxes), and `rx_spin = 50 us` burns **`56.96%`** of a core with zero p50 RTT improvement over `25 us` (`4.71 us` vs `4.71 us`). For dense multi-tenant workers where idle and trickle efficiency govern packing density, `rx_spin = 0` remains the right default (consistent with the quiet arm64 Neoverse-V1 run in `#373`, where `25 us` spin cost `7.4×` trickle CPU).
2. **Keep `rx_spin = 25 us` as the documented opt-in for latency-sensitive / dedicated-core sandboxes:**
   - On a quiet x86-64 host, `rx_spin = 25 us` cuts 64 B RTT p50 by **`6.4×`** (`30.12 -> 4.71 us`, disjoint spreads `[27.57–36.24]` vs `[4.46–4.78]`) and p99 by **`3.0×`** (`42.86 -> 14.32 us`) while keeping idle CPU unchanged at **`0.091%`** across 100 pumps and lowering active pump CPU/RTT (`19.24 -> 10.20 us` by avoiding `eventfd` sleep/wake syscalls on back-to-back traffic). Operators running latency-critical or dedicated-core sandboxes can opt into `WardenNicPumpConfig::rx_spin = Duration::from_micros(25)`.
3. **File descriptor budget for dense workers:** `100` idle pumps require `1,436` FDs; workers should configure `ulimit -n >= 16384` (or scale linearly with max sandboxes per worker).

### What Was Not Measured Here

- Bare-metal Linux without AWS Nitro nested virtualization (`c8i.2xlarge` has `NestedVirtualization=enabled` hypervisor).
- Native `arm64` in this same invocation (see `#373` Neoverse-V1 section above for the separate arm64 run).
- Cross-process warden/switch (`SCM_RIGHTS`) and the production `Switch::run` epoll loop (the bench runs pumps and a spinning switch thread in one process).

### Raw Output (Verbatim from Issue `#1059`, Hostname Redacted)

<details>
<summary>Host metadata and <code>l2_wakeup_bench</code> output at <code>6fa6f10fe3a608bfa1a04555daf30526e75d0c20</code></summary>

```text
=== HOST METADATA ===
commit: 6fa6f10fe3a608bfa1a04555daf30526e75d0c20
Linux <redacted> 7.0.0-1018-aws #19~24.04.1-Ubuntu SMP PREEMPT Thu Nov 12 17:17:32 UTC 2026 x86_64 x86_64 x86_64 GNU/Linux
Ubuntu 24.04.5 LTS
Architecture:                            x86_64
CPU(s):                                  8
Model name:                              Intel(R) Xeon(R) 6975P-C
Thread(s) per core:                      2
Core(s) per socket:                      4
Socket(s):                               1
Virtualization:                          VT-x
Virtualization type:                     full
               total        used        free      shared  buff/cache   available
Mem:              15           1          11           0           3          14
net.core.rmem_max = 4194304
net.core.wmem_max = 4194304
rustc 1.100.0 (0ef1bc386 2026-11-09)

=== Cell 1: l2_wakeup_bench (Open Decision 2) ===
=== L2 wakeup strategy: WardenShmNicPump + Switch local forwarding ===
trials=5 rtt=200+2000 x 64 B echo | idle/trickle: 100 pumps, 3 s window, trickle 1 frame/pump/10 ms
  trial 1 | blocking, 25ms (old)     | rtt p50=  32.96 us p99=  65.64 us cpu/rtt= 29.14 us | idle= 3.306% | trickle= 14.43%
  trial 1 | inline TX                | rtt p50=  27.57 us p99=  40.31 us cpu/rtt= 13.59 us | idle= 0.089% | trickle=  7.75%
  trial 1 | inline TX + 25us spin    | rtt p50=   4.71 us p99=  14.81 us cpu/rtt= 10.31 us | idle= 0.091% | trickle= 31.88%
  trial 1 | inline TX + 50us spin    | rtt p50=   4.82 us p99=  11.90 us cpu/rtt= 10.14 us | idle= 0.089% | trickle= 56.96%
  trial 2 | blocking, 25ms (old)     | rtt p50=  35.04 us p99=  56.02 us cpu/rtt= 26.91 us | idle= 2.229% | trickle= 12.80%
  trial 2 | inline TX                | rtt p50=  30.12 us p99=  42.86 us cpu/rtt= 19.98 us | idle= 0.090% | trickle=  6.68%
  trial 2 | inline TX + 25us spin    | rtt p50=   4.61 us p99=  14.25 us cpu/rtt=  9.79 us | idle= 0.091% | trickle= 31.36%
  trial 2 | inline TX + 50us spin    | rtt p50=   4.82 us p99=  12.63 us cpu/rtt= 10.15 us | idle= 0.089% | trickle= 57.98%
  trial 3 | blocking, 25ms (old)     | rtt p50=  52.20 us p99=  70.58 us cpu/rtt= 39.65 us | idle= 2.436% | trickle= 13.83%
  trial 3 | inline TX                | rtt p50=  36.24 us p99=  46.58 us cpu/rtt= 19.24 us | idle= 0.089% | trickle=  7.52%
  trial 3 | inline TX + 25us spin    | rtt p50=   4.78 us p99=  15.64 us cpu/rtt= 10.20 us | idle= 0.092% | trickle= 32.92%
  trial 3 | inline TX + 50us spin    | rtt p50=   4.55 us p99=  14.79 us cpu/rtt=  9.54 us | idle= 0.090% | trickle= 56.60%
  trial 4 | blocking, 25ms (old)     | rtt p50=  36.25 us p99=  50.80 us cpu/rtt= 27.60 us | idle= 2.387% | trickle= 12.68%
  trial 4 | inline TX                | rtt p50=  30.41 us p99=  42.07 us cpu/rtt= 20.26 us | idle= 0.091% | trickle=  4.09%
  trial 4 | inline TX + 25us spin    | rtt p50=   4.71 us p99=  11.29 us cpu/rtt= 10.31 us | idle= 0.087% | trickle= 32.44%
  trial 4 | inline TX + 50us spin    | rtt p50=   4.71 us p99=  12.18 us cpu/rtt=  9.77 us | idle= 0.093% | trickle= 55.75%
  trial 5 | blocking, 25ms (old)     | rtt p50=  33.56 us p99=  46.76 us cpu/rtt= 27.73 us | idle= 2.439% | trickle= 12.50%
  trial 5 | inline TX                | rtt p50=  30.04 us p99=  44.33 us cpu/rtt= 13.96 us | idle= 0.092% | trickle=  7.27%
  trial 5 | inline TX + 25us spin    | rtt p50=   4.46 us p99=  14.32 us cpu/rtt=  9.42 us | idle= 0.090% | trickle= 30.68%
  trial 5 | inline TX + 50us spin    | rtt p50=   4.40 us p99=  11.07 us cpu/rtt=  9.57 us | idle= 0.092% | trickle= 57.15%

| Strategy | RTT p50 (us) | RTT p99 (us) | pump CPU / RTT (us) | idle CPU, 100 pumps (% core) | trickle CPU, 100 pumps (% core) |
|---|---:|---:|---:|---:|---:|
| blocking, 25ms (old) | 35.04 `[32.96–52.20]` | 56.02 `[46.76–70.58]` | 27.73 `[26.91–39.65]` | 2.436 `[2.229–3.306]` | 12.80 `[12.50–14.43]` |
| inline TX | 30.12 `[27.57–36.24]` | 42.86 `[40.31–46.58]` | 19.24 `[13.59–20.26]` | 0.090 `[0.089–0.092]` | 7.27 `[4.09–7.75]` |
| inline TX + 25us spin | 4.71 `[4.46–4.78]` | 14.32 `[11.29–15.64]` | 10.20 `[9.42–10.31]` | 0.091 `[0.087–0.092]` | 31.88 `[30.68–32.92]` |
| inline TX + 50us spin | 4.71 `[4.40–4.82]` | 12.18 `[11.07–14.79]` | 9.77 `[9.54–10.15]` | 0.090 `[0.089–0.093]` | 56.96 `[55.75–57.98]` |
step=l2-wakeup exit=0
```

</details>

---

## Sandbox-to-Sandbox Mesh Packet Paths (`mesh_paths`: `same-worker` | `cross-worker` | `native`)

Measures the UDP packet paths between sandboxes on distinct home networks joined by one shared mesh (`Switch::set_mesh_memberships(job_id, 0, mesh)`), interleaved by round in one run, and proves from the switches' counters which path each frame took (issues `#1553`, `#1479`, `#1591`).

- **`same-worker`**: sandbox A -> shared-memory NIC ring -> Switch 1 -> ring -> sandbox B. No tunnel.
- **`cross-worker`**: sandbox A -> Switch 1 -> RVTN tunnel over UDP with the intra-region HMAC-SHA256 key -> Switch 2 -> sandbox B. Switch 1 finds B through a location directory.
- **`native`**: plain UDP between the same two addresses the tunnel uses (loopback in single-host mode, the two hosts in two-host mode), with the same application payloads and the same requested socket buffers.

After every column's round the benchmark reads the switches' counters and exits non-zero if they do not match the column's path or if any isolation, authentication, epoch, rate-limit, lease or receive-error drop counter moved. The counter lines are printed beside the numbers.

### What is and is not comparable between the columns

- **Payload, not wire size, is equal.** A 64 B payload is a 112 B frame on the ring, a 220 B IPv4 datagram on the tunnel and a 92 B IPv4 datagram natively; a 1,244 B payload is 1,292 B, 1,400 B and 1,272 B. The tunnel carries 128 B more per datagram than native UDP (48 B inner IPv6/UDP, 48 B RVTN header, 32 B HMAC).
- **The bulk senders differ.** The switch batches tunnel datagrams with `UDP_SEGMENT` (up to 64 per `sendmsg`); the native sender makes one `send` per datagram. Native bulk is therefore a single-send baseline, not an upper bound for the link, and `cross-worker` bulk can exceed it.
- **Round trips are closed loop, one flow.** A stall delays the next probe instead of queueing arrivals behind it (coordinated omission), so p99 and above understate what an open-loop workload would see. A probe that times out (200 ms) is retried and measured from its first send; the summary prints the timeouts.
- **Bulk is open loop.** The sender transmits as fast as it can for the window; loss means the sender outran the receiver, not that the path loses packets at a rate it can sustain.
- **`same-worker` never leaves the host**, so its bulk rate is not comparable with the other two.

### Switch loop mode

The default is the event-driven `Switch::run` (epoll, blocking ring endpoints), which is what a worker runs (`WorkerNet::start` in `crates/rvisor-worker/src/net.rs`). `RVISOR_BENCH_BUSY_POLL=1` busy-polls `Switch::poll_once` and spins the sandbox and native endpoints. Both are recorded.

### Commands

```sh
# Single host: both switches in one process, tunnel over loopback.
ulimit -n 65536
cargo bench -q -p rvisor-worker-switch --bench mesh_paths
RVISOR_BENCH_BUSY_POLL=1 cargo bench -q -p rvisor-worker-switch --bench mesh_paths

# Two hosts, started in either order. Host A runs Switch 1, sandbox A, the same-worker pair and the driver;
# host B runs Switch 2, sandbox B and the native responder. Role a decides every knob; role b follows.
ulimit -n 65536
RVISOR_NET_ROLE=a RVISOR_LISTEN=<host-a-ip>:<port> [RVISOR_BENCH_BUSY_POLL=1] cargo bench -q -p rvisor-worker-switch --bench mesh_paths
RVISOR_NET_ROLE=b RVISOR_NET_PEER_ADDR=<host-a-ip>:<port> cargo bench -q -p rvisor-worker-switch --bench mesh_paths
```

Knobs: `RVISOR_BENCH_ROUNDS` (default 5), `RVISOR_BENCH_RTT_ITERS` (default 20000 after a 10 % warm-up), `RVISOR_BENCH_SECS` (default 3, at most 60), `RVISOR_BENCH_BUSY_POLL` (0 or 1). Nothing printed contains an address, a host name or an interface name.

### Environment

- **Commit:** `89ce7975` (`89ce79754903f48a6a0b4327f5c78da9646dbc14`), the benchmark code; every run recorded here was made at it, and this record is the commit after it.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised), built on each host from the same tree.
- **Single-host runs:** one cloud VM, Intel Xeon Platinum 8488C, 64 hardware threads, 247 GiB RAM, Linux `7.0.0-1014-aws`, `x86_64`; tunnel over loopback (MTU 65536). Shared with other users' builds. One-minute load average at the start of each invocation: event-driven 1 3.83, event-driven 2 7.17, event-driven 3 8.41, busy-poll 1 8.49, busy-poll 2 9.18, busy-poll 3 8.16.
- **Two-host runs:** two cloud VMs in one availability zone and one subnet, both Intel Xeon 6975P-C, Linux `7.0.0-1017-aws`, `x86_64`. Host A: 96 CPUs available to the process, 743 GiB RAM. Host B: 192 CPUs, 371 GiB RAM. The link is the VMs' private network interfaces, MTU 9001 on both (the header reports the link each host routes the other over), IPv4, so the 1,400 B tunnel datagram is not fragmented. Three ICMP echoes between them before the first set of runs: 0.217 / 0.269 / 0.372 ms min / avg / max. The provider does not expose the path between the VMs. Both are shared; one-minute load average at the start of each invocation, A / B: event-driven 1 11.23 / 21.96, event-driven 2 7.44 / 18.89, event-driven 3 3.67 / 16.67, busy-poll 1 11.79 / 23.72, busy-poll 2 11.08 / 19.58, busy-poll 3 15.36 / 13.22.
- **Socket buffers:** 8 MiB receive and send on the tunnel and native sockets, as the kernel reported them (printed in each header).
- **Exit status:** all 6 single-host processes and all 12 two-host processes exited `0`; the route counters matched in all 60 rounds. Round-trip timeouts across all runs: 0.

### Summaries, exactly as printed (5 interleaved rounds each; median `[min-max]`)

#### Single host over loopback

**event-driven 1**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 32.14 [30.60-32.71] | 58.67 [53.40-1094.22] | 19.22 [18.96-19.40] |
| RTT p90 (us) | 36.34 [33.56-39.43] | 1061.29 [62.45-1237.24] | 23.18 [22.34-23.90] |
| RTT p99 (us) | 50.93 [48.11-531.18] | 1228.91 [73.04-1371.09] | 35.74 [35.19-43.63] |
| RTT p99.9 (us) | 602.04 [60.63-818.68] | 1339.61 [336.51-1463.61] | 49.58 [47.72-306.24] |
| RTT max (us) | 886.73 [81.88-961.57] | 1433.01 [1370.30-1666.60] | 251.50 [68.01-1349.19] |
| Bulk recv (pps) | 901042 [881137-918236] | 347547 [339684-351476] | 235246 [232818-247480] |
| Bulk recv (Mbit/s) | 8967.17 [8769.08-9138.29] | 3458.79 [3380.54-3497.89] | 2341.16 [2317.01-2462.92] |
| Bulk loss (%) | 0.00 [0.00-0.01] | 14.62 [12.20-15.45] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=13733600 mesh=13733600 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6169392 tun_tx=6169392 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5311402 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**event-driven 2**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 31.37 [16.26-32.66] | 57.49 [57.09-58.33] | 19.18 [18.98-19.59] |
| RTT p90 (us) | 35.98 [18.87-38.09] | 76.33 [63.17-938.91] | 24.08 [23.04-25.16] |
| RTT p99 (us) | 50.53 [33.79-50.92] | 1126.29 [75.40-1245.42] | 36.34 [35.33-39.49] |
| RTT p99.9 (us) | 180.39 [62.18-561.59] | 1357.09 [1032.32-1371.31] | 52.88 [51.29-366.38] |
| RTT max (us) | 609.13 [78.18-949.95] | 1484.92 [1298.94-1684.63] | 255.52 [64.94-673.89] |
| Bulk recv (pps) | 922077 [903256-942005] | 354969 [332740-359232] | 228692 [227346-233959] |
| Bulk recv (Mbit/s) | 9176.51 [8989.20-9374.84] | 3532.65 [3311.42-3575.08] | 2275.94 [2262.55-2328.36] |
| Bulk loss (%) | 0.01 [0.00-0.10] | 12.80 [12.43-13.35] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14074272 mesh=14074272 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6125552 tun_tx=6125552 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5351694 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**event-driven 3**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 28.06 [18.95-32.69] | 57.43 [49.75-58.08] | 19.22 [18.89-19.35] |
| RTT p90 (us) | 34.23 [21.99-38.75] | 722.23 [70.63-826.19] | 23.30 [23.11-23.75] |
| RTT p99 (us) | 47.50 [33.00-593.41] | 1156.76 [1073.77-1186.94] | 35.57 [35.25-35.79] |
| RTT p99.9 (us) | 83.16 [50.12-822.02] | 1318.50 [1241.66-1320.06] | 51.58 [48.93-52.58] |
| RTT max (us) | 684.01 [88.50-959.73] | 1463.97 [1414.59-1938.10] | 265.08 [66.84-371.86] |
| Bulk recv (pps) | 926417 [871281-947547] | 338598 [329906-345373] | 243518 [234046-249825] |
| Bulk recv (Mbit/s) | 9219.70 [8670.99-9429.99] | 3369.73 [3283.22-3437.15] | 2423.49 [2329.23-2486.26] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 15.81 [14.02-16.82] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=13916256 mesh=13916256 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6119856 tun_tx=6119856 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5197800 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**busy-poll 1**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.30 [2.23-2.47] | 12.53 [12.38-13.99] | 7.49 [7.23-7.69] |
| RTT p90 (us) | 2.42 [2.33-2.60] | 13.52 [13.22-15.22] | 7.93 [7.63-8.13] |
| RTT p99 (us) | 2.66 [2.59-3.57] | 22.28 [21.05-24.75] | 9.94 [9.19-11.15] |
| RTT p99.9 (us) | 11.83 [10.53-12.27] | 25.13 [23.39-34.02] | 16.73 [15.97-19.66] |
| RTT max (us) | 13.86 [12.05-16.31] | 44.25 [25.70-94.60] | 20.84 [17.69-129.15] |
| Bulk recv (pps) | 990853 [964918-1031123] | 401788 [392264-409046] | 282069 [274561-293965] |
| Bulk recv (Mbit/s) | 9860.97 [9602.87-10261.73] | 3998.60 [3903.81-4070.82] | 2807.15 [2732.43-2925.54] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=15117921 mesh=15117921 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6141041 tun_tx=6141041 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=6141041 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**busy-poll 2**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.33 [2.32-2.33] | 11.96 [11.86-12.11] | 7.30 [7.28-7.33] |
| RTT p90 (us) | 2.45 [2.44-2.47] | 12.78 [12.68-12.92] | 7.67 [7.64-7.80] |
| RTT p99 (us) | 2.70 [2.69-3.38] | 20.29 [20.07-20.49] | 9.25 [9.20-9.62] |
| RTT p99.9 (us) | 10.82 [10.72-11.08] | 22.34 [22.12-22.50] | 16.21 [16.04-16.26] |
| RTT max (us) | 12.26 [11.73-15.00] | 25.23 [24.43-53.66] | 17.78 [17.25-18.33] |
| Bulk recv (pps) | 985604 [984104-986913] | 415045 [414546-415419] | 290961 [288807-291719] |
| Bulk recv (Mbit/s) | 9808.73 [9793.81-9821.76] | 4130.53 [4125.56-4134.25] | 2895.65 [2874.21-2903.18] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=15003553 mesh=15003553 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6336814 tun_tx=6336814 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=6336814 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**busy-poll 3**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.31 [2.28-2.36] | 12.23 [12.03-12.51] | 7.30 [7.24-7.36] |
| RTT p90 (us) | 2.42 [2.39-2.48] | 13.04 [12.84-13.30] | 7.73 [7.65-7.76] |
| RTT p99 (us) | 2.72 [2.62-3.53] | 20.59 [20.44-21.66] | 9.30 [9.25-9.92] |
| RTT p99.9 (us) | 10.93 [10.77-11.21] | 22.66 [22.35-24.03] | 16.37 [16.34-16.94] |
| RTT max (us) | 15.40 [12.89-18.93] | 29.89 [24.32-49.59] | 18.56 [18.02-20.80] |
| Bulk recv (pps) | 929573 [910573-936149] | 402234 [399209-403311] | 289923 [289017-291936] |
| Bulk recv (Mbit/s) | 9251.11 [9062.02-9316.56] | 4003.04 [3972.93-4013.75] | 2885.31 [2876.30-2905.35] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14107557 mesh=14107557 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6136177 tun_tx=6136177 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=6136177 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

#### Two hosts over a private link

**event-driven 1**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 56.56 [55.88-56.96] | 202.04 [194.84-202.92] | 117.99 [107.53-121.03] |
| RTT p90 (us) | 59.03 [58.04-59.46] | 346.40 [220.48-409.28] | 133.73 [126.44-135.19] |
| RTT p99 (us) | 73.89 [73.08-75.76] | 534.97 [491.50-789.41] | 329.88 [247.44-411.56] |
| RTT p99.9 (us) | 250.10 [114.34-340.87] | 894.20 [712.27-1044.83] | 604.30 [413.02-1426.41] |
| RTT max (us) | 545.40 [431.32-2255.06] | 7451.46 [3007.06-7554.79] | 6592.27 [5746.89-25086.42] |
| Bulk recv (pps) | 1069909 [1020296-1125629] | 350560 [262804-363665] | 473778 [463232-478511] |
| Bulk recv (Mbit/s) | 10647.73 [10153.98-11202.26] | 3488.77 [2615.43-3619.19] | 4715.04 [4610.08-4762.14] |
| Bulk loss (%) | 0.02 [0.00-0.03] | 13.17 [0.34-27.47] | 2.59 [1.60-4.71] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=16290656 mesh=16290656 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5803120 tun_tx=5803120 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5142789 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**event-driven 2**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 58.61 [58.27-59.12] | 201.28 [195.69-209.43] | 116.72 [111.56-125.98] |
| RTT p90 (us) | 62.65 [60.79-63.37] | 399.16 [365.71-416.99] | 129.81 [126.50-264.17] |
| RTT p99 (us) | 76.12 [74.47-81.87] | 689.54 [576.77-791.30] | 307.02 [176.81-348.23] |
| RTT p99.9 (us) | 202.66 [79.96-287.74] | 965.54 [734.91-1020.73] | 527.66 [464.62-548.76] |
| RTT max (us) | 502.63 [298.97-749.27] | 1501.95 [1031.68-5146.30] | 1588.59 [716.68-12509.33] |
| Bulk recv (pps) | 906892 [833457-1061038] | 284267 [227121-333418] | 409698 [354643-485128] |
| Bulk recv (Mbit/s) | 9025.39 [8294.57-10559.45] | 2829.03 [2260.30-3318.17] | 4077.31 [3529.40-4827.99] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 16.30 [0.06-33.27] | 3.02 [0.24-27.07] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14434464 mesh=14434464 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5229808 tun_tx=5229808 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=4433546 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**event-driven 3**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 56.96 [14.28-58.52] | 200.08 [193.13-201.71] | 119.86 [110.49-125.88] |
| RTT p90 (us) | 58.35 [56.20-62.68] | 254.85 [214.81-375.49] | 136.20 [128.99-142.40] |
| RTT p99 (us) | 72.07 [62.71-91.88] | 495.54 [398.72-864.56] | 428.41 [333.63-445.24] |
| RTT p99.9 (us) | 194.98 [78.67-747.19] | 681.49 [633.08-6465.80] | 621.47 [533.44-628.89] |
| RTT max (us) | 482.81 [381.64-3688.58] | 7351.81 [2389.76-15766.25] | 3082.25 [755.47-18001.23] |
| Bulk recv (pps) | 980281 [854214-1066078] | 346646 [295662-350475] | 474822 [393269-481991] |
| Bulk recv (Mbit/s) | 9755.75 [8501.13-10609.61] | 3449.82 [2942.43-3487.92] | 4725.43 [3913.82-4796.78] |
| Bulk loss (%) | 0.01 [0.00-0.04] | 11.14 [6.76-24.99] | 2.33 [0.88-19.17] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14724768 mesh=14724768 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5932272 tun_tx=5932272 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5168050 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**busy-poll 1**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.35 [2.27-3.62] | 104.18 [101.17-105.23] | 90.95 [89.69-91.77] |
| RTT p90 (us) | 2.59 [2.50-3.69] | 137.58 [129.83-138.12] | 100.98 [97.89-110.32] |
| RTT p99 (us) | 3.06 [2.90-6.65] | 407.36 [368.86-435.83] | 374.53 [287.59-387.93] |
| RTT p99.9 (us) | 12.95 [10.52-13.54] | 575.84 [529.86-576.62] | 536.86 [501.80-553.67] |
| RTT max (us) | 22.71 [14.80-35.56] | 5307.48 [3750.54-17497.44] | 806.48 [652.16-1574.87] |
| Bulk recv (pps) | 1032565 [981671-1059150] | 339408 [338453-388400] | 482926 [463897-486052] |
| Bulk recv (Mbit/s) | 10276.09 [9769.59-10540.66] | 3377.79 [3368.29-3865.36] | 4806.08 [4616.70-4837.19] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.05 [0.03-0.13] | 0.64 [0.02-4.54] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=15705477 mesh=15705477 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5353763 tun_tx=5353763 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5350800 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**busy-poll 2**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.34 [2.16-2.51] | 98.58 [97.99-99.69] | 94.65 [94.30-94.93] |
| RTT p90 (us) | 2.59 [2.32-2.77] | 106.39 [105.82-256.07] | 129.18 [104.64-135.57] |
| RTT p99 (us) | 3.35 [2.84-3.57] | 165.80 [157.57-274.74] | 351.31 [292.87-388.31] |
| RTT p99.9 (us) | 12.42 [10.99-13.41] | 260.61 [233.80-492.51] | 528.44 [495.38-564.13] |
| RTT max (us) | 17.30 [14.36-112.22] | 1989.59 [811.13-3718.11] | 774.49 [596.90-1696.63] |
| Bulk recv (pps) | 928266 [853028-1030688] | 374492 [359902-375741] | 451393 [440667-484079] |
| Bulk recv (Mbit/s) | 9238.11 [8489.33-10257.40] | 3726.94 [3581.75-3739.37] | 4492.26 [4385.52-4817.55] |
| Bulk loss (%) | 0.00 [0.00-0.02] | 0.00 [0.00-0.59] | 0.72 [0.00-6.97] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14332632 mesh=14332632 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5677133 tun_tx=5677133 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5670247 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

**busy-poll 3**

```text
=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.20 [1.99-2.21] | 97.15 [97.01-97.45] | 96.05 [86.20-261.19] |
| RTT p90 (us) | 2.30 [2.08-2.37] | 102.90 [102.62-104.30] | 248.42 [91.06-305.11] |
| RTT p99 (us) | 3.15 [2.65-3.53] | 111.84 [110.67-117.95] | 430.31 [126.80-511.62] |
| RTT p99.9 (us) | 11.90 [11.79-13.22] | 166.25 [134.21-190.50] | 563.99 [226.82-636.75] |
| RTT max (us) | 85.96 [14.58-215.12] | 934.21 [752.73-1591.14] | 1001.88 [577.28-3102.61] |
| Bulk recv (pps) | 1093784 [1077769-1199237] | 350652 [345370-352169] | 434593 [416335-441831] |
| Bulk recv (Mbit/s) | 10885.33 [10725.96-11934.81] | 3489.69 [3437.12-3504.79] | 4325.07 [4143.36-4397.11] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] | 0.00 [0.00-2.42] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=16856201 mesh=16856201 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5356174 tun_tx=5356174 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5356174 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

### What the numbers say and what they do NOT decide

Every figure below is computed from the raw output at the end of this section. "By invocation" is the range of the three invocations' medians; "by round" is the range over all 15 rounds of that mode.

**1. The route.** In every round the counters matched the path: `same-worker` frames were forwarded by the mesh rule on Switch 1 and no tunnel counter moved; `cross-worker` frames were forwarded by the mesh rule on Switch 1, left on its tunnel and arrived on Switch 2's, with zero isolation, authentication, epoch, rate-limit and lease drops on both switches.

**2. Round trip, 64 B, p50 (us).**

| | same-worker, by invocation | cross-worker | native | same-worker, by round | cross-worker | native |
|---|---:|---:|---:|---:|---:|---:|
| single host, event-driven | 28.1-32.1 | 57.4-58.7 | 19.2 | 16.3-32.7 | 49.8-1094.2 | 18.9-19.6 |
| single host, busy-poll | 2.3 | 12.0-12.5 | 7.3-7.5 | 2.2-2.5 | 11.9-14.0 | 7.2-7.7 |
| two hosts, event-driven | 56.6-58.6 | 200.1-202.0 | 116.7-119.9 | 14.3-59.1 | 193.1-209.4 | 107.5-126.0 |
| two hosts, busy-poll | 2.2-2.4 | 97.2-104.2 | 91.0-96.0 | 2.0-3.6 | 97.0-105.2 | 86.2-261.2 |

- Two hosts, event-driven (what a worker runs): the `cross-worker` p50 is 80.2-84.6 us above `native` by invocation median and 75.0-94.8 us by round; `same-worker` is below `cross-worker` in every one of the 15 rounds; `native` is below `cross-worker` in every one of the 15 rounds.
- Two hosts, busy-poll: the `cross-worker` p50 is 1.1-13.2 us above `native` by invocation median and -164.2 to 15.0 us by round (in 1 of 15 rounds `cross-worker` was not above `native`); `same-worker` is below `cross-worker` in every one of the 15 rounds; the per-round ranges of `native` (86.2-261.2 us) and `cross-worker` (97.0-105.2 us) overlap: nothing is decided between them at p50.
- Single host, event-driven: the `cross-worker` p50 is 38.2-39.5 us above `native` by invocation median and 30.5-1075.0 us by round; `same-worker` is below `cross-worker` in every one of the 15 rounds; `native` is below `cross-worker` in every one of the 15 rounds.
- Single host, busy-poll: the `cross-worker` p50 is 4.7-5.0 us above `native` by invocation median and 4.6-6.3 us by round; `same-worker` is below `cross-worker` in every one of the 15 rounds; `native` is below `cross-worker` in every one of the 15 rounds.

What `cross-worker` adds over `native` at p50 on the two hosts is 80.2-84.6 us event-driven and 1.1-13.2 us busy-polled (by invocation). That is consistent with most of the event-driven difference being the waking of sleeping threads (a frame passes two switch threads each way) rather than forwarding work; the benchmark does not measure that split directly.

**3. Tails.** p99 by invocation and by round (us), two hosts:

| | same-worker, by invocation | cross-worker | native | same-worker, by round | cross-worker | native |
|---|---:|---:|---:|---:|---:|---:|
| event-driven | 72.1-76.1 | 495.5-689.5 | 307.0-428.4 | 62.7-91.9 | 398.7-864.6 | 176.8-445.2 |
| busy-poll | 3.1-3.4 | 111.8-407.4 | 351.3-430.3 | 2.6-6.7 | 110.7-435.8 | 126.8-511.6 |

- Event-driven: `same-worker` is below `cross-worker` in every one of the 15 rounds; the per-round ranges of `native` (176.8-445.2 us) and `cross-worker` (398.7-864.6 us) overlap: nothing is decided between them at p99.
- Busy-poll: `same-worker` is below `cross-worker` in every one of the 15 rounds; the per-round ranges of `native` (126.8-511.6 us) and `cross-worker` (110.7-435.8 us) overlap, and in 11 rounds `cross-worker` was not above `native`: nothing is decided between them at p99.

The hosts were shared and the round trips are closed loop, so the tails are indicative only.

**4. One-way bulk, 1,244 B payload, open loop** (delivered rate and loss, by invocation):

| | same-worker | cross-worker | native (one send per datagram) |
|---|---|---|---|
| single host, event-driven | 8.97-9.22 Gbit/s, 0.00-0.01 % lost | 3.37-3.53 Gbit/s, 12.80-15.81 % lost | 2.28-2.42 Gbit/s, 0.00 % lost |
| single host, busy-poll | 9.25-9.86 Gbit/s, 0.00 % lost | 4.00-4.13 Gbit/s, 0.00 % lost | 2.81-2.90 Gbit/s, 0.00 % lost |
| two hosts, event-driven | 9.03-10.65 Gbit/s, 0.00-0.02 % lost | 2.83-3.49 Gbit/s, 11.14-16.30 % lost | 4.08-4.73 Gbit/s, 2.33-3.02 % lost |
| two hosts, busy-poll | 9.24-10.89 Gbit/s, 0.00 % lost | 3.38-3.73 Gbit/s, 0.00-0.05 % lost | 4.33-4.81 Gbit/s, 0.00-0.72 % lost |

Where the lost datagrams went, from each round's `sent`, `received`, `unsent` and `k_rcvbuf_drops`:

- two hosts, event-driven, `cross-worker`: 2,225,007 datagrams lost over 15 rounds: Switch 1 sent every frame it forwarded (`unsent=0` in every round); the receiving socket's buffer dropped 2,197,484 (98.8 %); Switch 2 received 4,192 that it did not deliver to the sandbox's ring (`tun_rx - gro_deliv`); the remaining 23,331 left Switch 1's socket and reached neither Switch 2 nor its socket's drop counter: lost below the sockets, on the network or in either host's queues; by round, the buffer's share of the loss was 76.1-100.0 % in the 13 rounds where it dropped anything.
- two hosts, event-driven, `native`: 1,329,867 datagrams lost over 15 rounds: the receiving socket's buffer dropped 1,196,935 (90.0 %); the remaining 132,932 are not in the receiving socket's drop counter: lost below the sockets, on the network or in either host's queues; by round, the buffer's share of the loss was 1.1-99.9 % in the 14 rounds where it dropped anything.
- two hosts, busy-poll, `cross-worker`: 10,570 datagrams lost over 15 rounds: Switch 1 sent every frame it forwarded (`unsent=0` in every round); the receiving socket's buffer dropped none; Switch 2 received 721 that it did not deliver to the sandbox's ring (`tun_rx - gro_deliv`); the remaining 9,849 left Switch 1's socket and reached neither Switch 2 nor its socket's drop counter: lost below the sockets, on the network or in either host's queues.
- two hosts, busy-poll, `native`: 328,593 datagrams lost over 15 rounds: the receiving socket's buffer dropped none; they are not in the receiving socket's drop counter: lost below the sockets, on the network or in either host's queues.
- single host, event-driven, `cross-worker`: 2,553,904 datagrams lost over 15 rounds: Switch 1 sent every frame it forwarded (`unsent=0` in every round); the receiving socket's buffer dropped 2,553,904 (100.0 %); by round, the buffer's share of the loss was 100.0 % in the 15 rounds where it dropped anything.
- single host, event-driven, `native`: no datagram was lost in any of the 15 rounds.
- single host, busy-poll, `cross-worker`: no datagram was lost in any of the 15 rounds.
- single host, busy-poll, `native`: no datagram was lost in any of the 15 rounds.

**5. Tunnel sends that failed were not counted by the switch at `89ce7975`.** `Switch::send_run` (`src/switch.rs`) added only the datagrams the transport reported as sent to `tunnel_tx_datagrams`, and `SwitchStats` had no counter for the rest; the benchmark computed `unsent = mesh_forwarded_frames - tunnel_tx_datagrams` itself and accepted `tunnel_tx_datagrams <= frames`. In the runs recorded here `unsent` was 0 in every round. It is not always: one earlier two-host invocation, made at `423abe86` before the review changes and kept below for that reason only, has a round in which Switch 1 forwarded 1,500,160 frames and sent 1,333,409 (166,751 unsent, every drop counter zero).

Since this record was made the switch counts them: `SwitchStats::tunnel_tx_failed_datagrams` (#1776). The benchmark now prints that counter as `tx_failed=` on every switch route line, in place of the `unsent=` it computed, and its cross-worker bulk check is the equality `mesh == tun_tx + tx_failed`. The summaries above and the raw output below predate that change and are left as they were printed; no run was repeated for it.

**6. What is NOT decided.** No default changes on these numbers. Single-host `cross-worker` measures the switch and tunnel code path over loopback, not a network. The hosts were shared and loaded, so tails and bulk rates carry that noise. A sustainable rate at zero loss was not measured (it needs a rate-controlled sender). A native sender that batches with `UDP_SEGMENT`, TCP, a GSO on/off comparison, a guest kernel's own stack (the sandboxes here are bare rings), arm64, and a quiet pair of hosts were not measured.

### Raw output (commit `89ce7975`)

Role `b` of a two-host run prints only its connection and completion lines; role `a` prints the results.

<details>
<summary>single host, event-driven 1</summary>

```text
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=single-host loopback rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=event-driven (Switch::run)
env: arch=x86_64 os=linux kernel=7.0.0-1014-aws cpus=64 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=65536, host_b=65536 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=   32.70 us  p90=   39.43 us  p99=  531.18 us  p99.9=  818.68 us  max=  961.57 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    901042 pps    8967.17 Mbit/s  sent=2703232  received=2703056  loss=0.01%
    route[same-worker bulk]: sw1(local=2703232 mesh=2703232 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50= 1094.22 us  p90= 1237.24 us  p99= 1371.09 us  p99.9= 1463.61 us  max= 1666.60 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    347547 pps    3458.79 Mbit/s  sent=1236352  received=1045389  loss=15.45%  k_rcvbuf_drops=190963
    route[cross-worker bulk]: sw1(local=0 mesh=1236352 tun_tx=1236352 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1045389 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1045389)
  rtt  64 B  native        p50=   19.22 us  p90=   22.59 us  p99=   35.56 us  p99.9=   47.72 us  max=   68.01 us  timeouts=0
  bulk 1244 B  native        recv=    247480 pps    2462.92 Mbit/s  sent=742400  received=742400  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=   32.71 us  p90=   38.18 us  p99=   66.35 us  p99.9=  714.93 us  max=  886.73 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    906177 pps    9018.27 Mbit/s  sent=2718592  received=2718519  loss=0.00%
    route[same-worker bulk]: sw1(local=2718592 mesh=2718592 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   58.67 us  p90= 1064.74 us  p99= 1237.79 us  p99.9= 1339.61 us  max= 1421.29 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    348264 pps    3465.92 Mbit/s  sent=1205120  received=1047705  loss=13.06%  k_rcvbuf_drops=157415
    route[cross-worker bulk]: sw1(local=0 mesh=1205120 tun_tx=1205120 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1047705 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1047705)
  rtt  64 B  native        p50=   19.12 us  p90=   23.90 us  p99=   35.74 us  p99.9=   51.29 us  max=  251.50 us  timeouts=0
  bulk 1244 B  native        recv=    235246 pps    2341.16 Mbit/s  sent=705728  received=705728  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=   31.16 us  p90=   34.74 us  p99=   48.11 us  p99.9=   60.63 us  max=   81.88 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    881137 pps    8769.08 Mbit/s  sent=2643520  received=2643465  loss=0.00%
    route[same-worker bulk]: sw1(local=2643520 mesh=2643520 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   57.30 us  p90=   62.45 us  p99=   73.04 us  p99.9=  336.51 us  max= 1370.30 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    341986 pps    3403.45 Mbit/s  sent=1215552  received=1028964  loss=15.35%  k_rcvbuf_drops=186588
    route[cross-worker bulk]: sw1(local=0 mesh=1215552 tun_tx=1215552 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1028964 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1028964)
  rtt  64 B  native        p50=   18.96 us  p90=   22.34 us  p99=   35.19 us  p99.9=   49.42 us  max=   81.64 us  timeouts=0
  bulk 1244 B  native        recv=    233117 pps    2319.98 Mbit/s  sent=699392  received=699392  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=   30.60 us  p90=   33.56 us  p99=   50.93 us  p99.9=  602.04 us  max=  910.09 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    897789 pps    8934.79 Mbit/s  sent=2693440  received=2693440  loss=0.00%
    route[same-worker bulk]: sw1(local=2693440 mesh=2693440 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   59.53 us  p90= 1061.29 us  p99= 1228.91 us  p99.9= 1350.08 us  max= 1433.01 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    351476 pps    3497.89 Mbit/s  sent=1238592  received=1057525  loss=14.62%  k_rcvbuf_drops=181067
    route[cross-worker bulk]: sw1(local=0 mesh=1238592 tun_tx=1238592 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1057525 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1057525)
  rtt  64 B  native        p50=   19.22 us  p90=   23.18 us  p99=   35.85 us  p99.9=   49.58 us  max=  293.04 us  timeouts=0
  bulk 1244 B  native        recv=    246553 pps    2453.70 Mbit/s  sent=739648  received=739648  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=   32.14 us  p90=   36.34 us  p99=   49.85 us  p99.9=   61.40 us  max=   85.19 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    918236 pps    9138.29 Mbit/s  sent=2754816  received=2754816  loss=0.00%
    route[same-worker bulk]: sw1(local=2754816 mesh=2754816 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   53.40 us  p90=  828.43 us  p99= 1166.16 us  p99.9= 1310.36 us  max= 1453.04 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    339684 pps    3380.54 Mbit/s  sent=1163776  received=1021819  loss=12.20%  k_rcvbuf_drops=141957
    route[cross-worker bulk]: sw1(local=0 mesh=1163776 tun_tx=1163776 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1021819 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1021819)
  rtt  64 B  native        p50=   19.40 us  p90=   23.65 us  p99=   43.63 us  p99.9=  306.24 us  max= 1349.19 us  timeouts=0
  bulk 1244 B  native        recv=    232818 pps    2317.01 Mbit/s  sent=698496  received=698496  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 32.14 [30.60-32.71] | 58.67 [53.40-1094.22] | 19.22 [18.96-19.40] |
| RTT p90 (us) | 36.34 [33.56-39.43] | 1061.29 [62.45-1237.24] | 23.18 [22.34-23.90] |
| RTT p99 (us) | 50.93 [48.11-531.18] | 1228.91 [73.04-1371.09] | 35.74 [35.19-43.63] |
| RTT p99.9 (us) | 602.04 [60.63-818.68] | 1339.61 [336.51-1463.61] | 49.58 [47.72-306.24] |
| RTT max (us) | 886.73 [81.88-961.57] | 1433.01 [1370.30-1666.60] | 251.50 [68.01-1349.19] |
| Bulk recv (pps) | 901042 [881137-918236] | 347547 [339684-351476] | 235246 [232818-247480] |
| Bulk recv (Mbit/s) | 8967.17 [8769.08-9138.29] | 3458.79 [3380.54-3497.89] | 2341.16 [2317.01-2462.92] |
| Bulk loss (%) | 0.00 [0.00-0.01] | 14.62 [12.20-15.45] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=13733600 mesh=13733600 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6169392 tun_tx=6169392 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5311402 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>single host, event-driven 2</summary>

```text
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=single-host loopback rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=event-driven (Switch::run)
env: arch=x86_64 os=linux kernel=7.0.0-1014-aws cpus=64 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=65536, host_b=65536 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=   32.54 us  p90=   38.09 us  p99=   50.92 us  p99.9=   65.76 us  max=   92.83 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    910614 pps    9062.44 Mbit/s  sent=2731968  received=2731963  loss=0.00%
    route[same-worker bulk]: sw1(local=2731968 mesh=2731968 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   57.75 us  p90=  850.69 us  p99= 1196.14 us  p99.9= 1357.09 us  max= 1484.92 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    340346 pps    3387.12 Mbit/s  sent=1180608  received=1023982  loss=13.27%  k_rcvbuf_drops=156626
    route[cross-worker bulk]: sw1(local=0 mesh=1180608 tun_tx=1180608 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1023982 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1023982)
  rtt  64 B  native        p50=   19.59 us  p90=   25.16 us  p99=   39.49 us  p99.9=  366.38 us  max=  673.89 us  timeouts=0
  bulk 1244 B  native        recv=    228692 pps    2275.94 Mbit/s  sent=686080  received=686080  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=   16.26 us  p90=   18.87 us  p99=   33.79 us  p99.9=  180.39 us  max=  949.95 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    903256 pps    8989.20 Mbit/s  sent=2712640  received=2709956  loss=0.10%
    route[same-worker bulk]: sw1(local=2712640 mesh=2712640 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   57.49 us  p90=   76.33 us  p99= 1126.29 us  p99.9= 1371.31 us  max= 1595.41 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    332740 pps    3311.42 Mbit/s  sent=1155264  received=1001069  loss=13.35%  k_rcvbuf_drops=154195
    route[cross-worker bulk]: sw1(local=0 mesh=1155264 tun_tx=1155264 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1001069 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1001069)
  rtt  64 B  native        p50=   19.18 us  p90=   24.19 us  p99=   36.71 us  p99.9=   52.96 us  max=  255.52 us  timeouts=0
  bulk 1244 B  native        recv=    227346 pps    2262.55 Mbit/s  sent=682048  received=682048  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=   31.37 us  p90=   36.20 us  p99=   50.75 us  p99.9=  295.75 us  max=  609.13 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    942005 pps    9374.84 Mbit/s  sent=2826368  received=2826235  loss=0.00%
    route[same-worker bulk]: sw1(local=2826368 mesh=2826368 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   58.33 us  p90=  938.91 us  p99= 1245.42 us  p99.9= 1367.73 us  max= 1684.63 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    359232 pps    3575.08 Mbit/s  sent=1235264  received=1080622  loss=12.52%  k_rcvbuf_drops=154642
    route[cross-worker bulk]: sw1(local=0 mesh=1235264 tun_tx=1235264 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1080622 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1080622)
  rtt  64 B  native        p50=   19.57 us  p90=   23.04 us  p99=   35.33 us  p99.9=   51.29 us  max=   72.30 us  timeouts=0
  bulk 1244 B  native        recv=    227729 pps    2266.36 Mbit/s  sent=683200  received=683200  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=   32.66 us  p90=   35.98 us  p99=   50.36 us  p99.9=   62.18 us  max=   78.18 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    922077 pps    9176.51 Mbit/s  sent=2766592  received=2766416  loss=0.01%
    route[same-worker bulk]: sw1(local=2766592 mesh=2766592 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   57.09 us  p90=   64.21 us  p99=  519.86 us  p99.9= 1196.67 us  max= 1298.94 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    355089 pps    3533.85 Mbit/s  sent=1219904  received=1068255  loss=12.43%  k_rcvbuf_drops=151649
    route[cross-worker bulk]: sw1(local=0 mesh=1219904 tun_tx=1219904 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1068255 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1068255)
  rtt  64 B  native        p50=   18.98 us  p90=   23.73 us  p99=   35.92 us  p99.9=   52.88 us  max=  335.18 us  timeouts=0
  bulk 1244 B  native        recv=    229952 pps    2288.48 Mbit/s  sent=689856  received=689856  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=   29.84 us  p90=   35.48 us  p99=   50.53 us  p99.9=  561.59 us  max=  828.42 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    938815 pps    9343.08 Mbit/s  sent=2816704  received=2816483  loss=0.01%
    route[same-worker bulk]: sw1(local=2816704 mesh=2816704 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   57.34 us  p90=   63.17 us  p99=   75.40 us  p99.9= 1032.32 us  max= 1446.49 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    354969 pps    3532.65 Mbit/s  sent=1224512  received=1067766  loss=12.80%  k_rcvbuf_drops=156746
    route[cross-worker bulk]: sw1(local=0 mesh=1224512 tun_tx=1224512 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1067766 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1067766)
  rtt  64 B  native        p50=   19.03 us  p90=   24.08 us  p99=   36.34 us  p99.9=   51.37 us  max=   64.94 us  timeouts=0
  bulk 1244 B  native        recv=    233959 pps    2328.36 Mbit/s  sent=701888  received=701888  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 31.37 [16.26-32.66] | 57.49 [57.09-58.33] | 19.18 [18.98-19.59] |
| RTT p90 (us) | 35.98 [18.87-38.09] | 76.33 [63.17-938.91] | 24.08 [23.04-25.16] |
| RTT p99 (us) | 50.53 [33.79-50.92] | 1126.29 [75.40-1245.42] | 36.34 [35.33-39.49] |
| RTT p99.9 (us) | 180.39 [62.18-561.59] | 1357.09 [1032.32-1371.31] | 52.88 [51.29-366.38] |
| RTT max (us) | 609.13 [78.18-949.95] | 1484.92 [1298.94-1684.63] | 255.52 [64.94-673.89] |
| Bulk recv (pps) | 922077 [903256-942005] | 354969 [332740-359232] | 228692 [227346-233959] |
| Bulk recv (Mbit/s) | 9176.51 [8989.20-9374.84] | 3532.65 [3311.42-3575.08] | 2275.94 [2262.55-2328.36] |
| Bulk loss (%) | 0.01 [0.00-0.10] | 12.80 [12.43-13.35] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14074272 mesh=14074272 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6125552 tun_tx=6125552 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5351694 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>single host, event-driven 3</summary>

```text
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=single-host loopback rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=event-driven (Switch::run)
env: arch=x86_64 os=linux kernel=7.0.0-1014-aws cpus=64 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=65536, host_b=65536 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=   32.69 us  p90=   38.75 us  p99=  531.53 us  p99.9=  796.30 us  max=  959.73 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    871281 pps    8670.99 Mbit/s  sent=2613952  received=2613840  loss=0.00%
    route[same-worker bulk]: sw1(local=2613952 mesh=2613952 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   57.43 us  p90=  826.19 us  p99= 1186.94 us  p99.9= 1319.42 us  max= 1463.97 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    333821 pps    3322.19 Mbit/s  sent=1192832  received=1004229  loss=15.81%  k_rcvbuf_drops=188603
    route[cross-worker bulk]: sw1(local=0 mesh=1192832 tun_tx=1192832 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1004229 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1004229)
  rtt  64 B  native        p50=   19.12 us  p90=   23.75 us  p99=   35.65 us  p99.9=   48.93 us  max=   66.84 us  timeouts=0
  bulk 1244 B  native        recv=    243518 pps    2423.49 Mbit/s  sent=730560  received=730560  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=   28.06 us  p90=   34.23 us  p99=   47.50 us  p99.9=   83.16 us  max=  684.01 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    926417 pps    9219.70 Mbit/s  sent=2779520  received=2779401  loss=0.00%
    route[same-worker bulk]: sw1(local=2779520 mesh=2779520 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   57.89 us  p90=   70.63 us  p99= 1073.77 us  p99.9= 1241.66 us  max= 1414.59 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    343371 pps    3417.23 Mbit/s  sent=1241984  received=1033084  loss=16.82%  k_rcvbuf_drops=208900
    route[cross-worker bulk]: sw1(local=0 mesh=1241984 tun_tx=1241984 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1033084 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1033084)
  rtt  64 B  native        p50=   19.29 us  p90=   23.55 us  p99=   35.79 us  p99.9=   51.58 us  max=  183.91 us  timeouts=0
  bulk 1244 B  native        recv=    246879 pps    2456.94 Mbit/s  sent=740608  received=740608  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=   18.95 us  p90=   21.99 us  p99=   33.00 us  p99.9=   50.12 us  max=   88.50 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    947547 pps    9429.99 Mbit/s  sent=2842944  received=2842824  loss=0.00%
    route[same-worker bulk]: sw1(local=2842944 mesh=2842944 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   58.08 us  p90=  703.82 us  p99= 1156.76 us  p99.9= 1291.87 us  max= 1467.66 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    338598 pps    3369.73 Mbit/s  sent=1211584  received=1018705  loss=15.92%  k_rcvbuf_drops=192879
    route[cross-worker bulk]: sw1(local=0 mesh=1211584 tun_tx=1211584 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1018705 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1018705)
  rtt  64 B  native        p50=   19.35 us  p90=   23.30 us  p99=   35.25 us  p99.9=   52.35 us  max=  371.86 us  timeouts=0
  bulk 1244 B  native        recv=    234046 pps    2329.23 Mbit/s  sent=702144  received=702144  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=   22.75 us  p90=   32.61 us  p99=   46.34 us  p99.9=   58.96 us  max=  230.31 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    892167 pps    8878.84 Mbit/s  sent=2676800  received=2676783  loss=0.00%
    route[same-worker bulk]: sw1(local=2676800 mesh=2676800 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   54.35 us  p90=  722.23 us  p99= 1186.80 us  p99.9= 1320.06 us  max= 1938.10 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    345373 pps    3437.15 Mbit/s  sent=1208512  received=1038799  loss=14.04%  k_rcvbuf_drops=169713
    route[cross-worker bulk]: sw1(local=0 mesh=1208512 tun_tx=1208512 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1038799 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1038799)
  rtt  64 B  native        p50=   18.89 us  p90=   23.11 us  p99=   35.57 us  p99.9=   52.58 us  max=  356.81 us  timeouts=0
  bulk 1244 B  native        recv=    249825 pps    2486.26 Mbit/s  sent=749440  received=749440  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=   31.72 us  p90=   37.56 us  p99=  593.41 us  p99.9=  822.02 us  max=  940.95 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    927630 pps    9231.78 Mbit/s  sent=2783040  received=2782945  loss=0.00%
    route[same-worker bulk]: sw1(local=2783040 mesh=2783040 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   49.75 us  p90=  726.58 us  p99= 1145.52 us  p99.9= 1318.50 us  max= 1442.79 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    329906 pps    3283.22 Mbit/s  sent=1154944  received=992983  loss=14.02%  k_rcvbuf_drops=161961
    route[cross-worker bulk]: sw1(local=0 mesh=1154944 tun_tx=1154944 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=992983 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=992983)
  rtt  64 B  native        p50=   19.22 us  p90=   23.27 us  p99=   35.39 us  p99.9=   48.93 us  max=  265.08 us  timeouts=0
  bulk 1244 B  native        recv=    236665 pps    2355.29 Mbit/s  sent=710016  received=710016  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 28.06 [18.95-32.69] | 57.43 [49.75-58.08] | 19.22 [18.89-19.35] |
| RTT p90 (us) | 34.23 [21.99-38.75] | 722.23 [70.63-826.19] | 23.30 [23.11-23.75] |
| RTT p99 (us) | 47.50 [33.00-593.41] | 1156.76 [1073.77-1186.94] | 35.57 [35.25-35.79] |
| RTT p99.9 (us) | 83.16 [50.12-822.02] | 1318.50 [1241.66-1320.06] | 51.58 [48.93-52.58] |
| RTT max (us) | 684.01 [88.50-959.73] | 1463.97 [1414.59-1938.10] | 265.08 [66.84-371.86] |
| Bulk recv (pps) | 926417 [871281-947547] | 338598 [329906-345373] | 243518 [234046-249825] |
| Bulk recv (Mbit/s) | 9219.70 [8670.99-9429.99] | 3369.73 [3283.22-3437.15] | 2423.49 [2329.23-2486.26] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 15.81 [14.02-16.82] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=13916256 mesh=13916256 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6119856 tun_tx=6119856 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5197800 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>single host, busy-poll 1</summary>

```text
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=single-host loopback rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=busy-poll (Switch::poll_once)
env: arch=x86_64 os=linux kernel=7.0.0-1014-aws cpus=64 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=65536, host_b=65536 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=    2.47 us  p90=    2.60 us  p99=    3.57 us  p99.9=   11.49 us  max=   16.31 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    986194 pps    9814.60 Mbit/s  sent=2958861  received=2958861  loss=0.00%
    route[same-worker bulk]: sw1(local=2958861 mesh=2958861 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.38 us  p90=   13.23 us  p99=   21.05 us  p99.9=   23.39 us  max=   63.43 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    401788 pps    3998.60 Mbit/s  sent=1205709  received=1205709  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1205709 tun_tx=1205709 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1205709 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1205709)
  rtt  64 B  native        p50=    7.53 us  p90=    8.02 us  p99=   11.15 us  p99.9=   16.73 us  max=   18.31 us  timeouts=0
  bulk 1244 B  native        recv=    278127 pps    2767.92 Mbit/s  sent=834432  received=834432  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=    2.33 us  p90=    2.45 us  p99=    2.67 us  p99.9=   12.27 us  max=   13.79 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1031123 pps   10261.73 Mbit/s  sent=3093773  received=3093773  loss=0.00%
    route[same-worker bulk]: sw1(local=3093773 mesh=3093773 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   13.01 us  p90=   13.82 us  p99=   21.91 us  p99.9=   24.01 us  max=   25.70 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    397981 pps    3960.70 Mbit/s  sent=1194381  received=1194381  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1194381 tun_tx=1194381 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1194381 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1194381)
  rtt  64 B  native        p50=    7.49 us  p90=    7.93 us  p99=    9.94 us  p99.9=   16.74 us  max=   21.73 us  timeouts=0
  bulk 1244 B  native        recv=    274561 pps    2732.43 Mbit/s  sent=823680  received=823680  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=    2.30 us  p90=    2.42 us  p99=    2.66 us  p99.9=   11.83 us  max=   16.00 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    964918 pps    9602.87 Mbit/s  sent=2895117  received=2895117  loss=0.00%
    route[same-worker bulk]: sw1(local=2895117 mesh=2895117 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   13.99 us  p90=   15.22 us  p99=   24.75 us  p99.9=   34.02 us  max=   94.60 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    392264 pps    3903.81 Mbit/s  sent=1177165  received=1177165  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1177165 tun_tx=1177165 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1177165 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1177165)
  rtt  64 B  native        p50=    7.69 us  p90=    8.13 us  p99=   10.39 us  p99.9=   19.66 us  max=   20.84 us  timeouts=0
  bulk 1244 B  native        recv=    282069 pps    2807.15 Mbit/s  sent=846208  received=846208  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=    2.23 us  p90=    2.35 us  p99=    2.64 us  p99.9=   11.89 us  max=   13.86 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    992294 pps    9875.31 Mbit/s  sent=2977229  received=2977229  loss=0.00%
    route[same-worker bulk]: sw1(local=2977229 mesh=2977229 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.47 us  p90=   13.22 us  p99=   22.34 us  p99.9=   25.13 us  max=   44.25 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    408612 pps    4066.51 Mbit/s  sent=1226253  received=1226253  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1226253 tun_tx=1226253 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1226253 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1226253)
  rtt  64 B  native        p50=    7.30 us  p90=    7.67 us  p99=    9.19 us  p99.9=   16.05 us  max=   17.69 us  timeouts=0
  bulk 1244 B  native        recv=    291479 pps    2900.79 Mbit/s  sent=874432  received=874432  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=    2.23 us  p90=    2.33 us  p99=    2.59 us  p99.9=   10.53 us  max=   12.05 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    990853 pps    9860.97 Mbit/s  sent=2972941  received=2972941  loss=0.00%
    route[same-worker bulk]: sw1(local=2972941 mesh=2972941 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.53 us  p90=   13.52 us  p99=   22.28 us  p99.9=   25.54 us  max=   33.97 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    409046 pps    4070.82 Mbit/s  sent=1227533  received=1227533  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1227533 tun_tx=1227533 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1227533 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1227533)
  rtt  64 B  native        p50=    7.23 us  p90=    7.63 us  p99=    9.20 us  p99.9=   15.97 us  max=  129.15 us  timeouts=0
  bulk 1244 B  native        recv=    293965 pps    2925.54 Mbit/s  sent=881920  received=881920  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.30 [2.23-2.47] | 12.53 [12.38-13.99] | 7.49 [7.23-7.69] |
| RTT p90 (us) | 2.42 [2.33-2.60] | 13.52 [13.22-15.22] | 7.93 [7.63-8.13] |
| RTT p99 (us) | 2.66 [2.59-3.57] | 22.28 [21.05-24.75] | 9.94 [9.19-11.15] |
| RTT p99.9 (us) | 11.83 [10.53-12.27] | 25.13 [23.39-34.02] | 16.73 [15.97-19.66] |
| RTT max (us) | 13.86 [12.05-16.31] | 44.25 [25.70-94.60] | 20.84 [17.69-129.15] |
| Bulk recv (pps) | 990853 [964918-1031123] | 401788 [392264-409046] | 282069 [274561-293965] |
| Bulk recv (Mbit/s) | 9860.97 [9602.87-10261.73] | 3998.60 [3903.81-4070.82] | 2807.15 [2732.43-2925.54] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=15117921 mesh=15117921 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6141041 tun_tx=6141041 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=6141041 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>single host, busy-poll 2</summary>

```text
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=single-host loopback rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=busy-poll (Switch::poll_once)
env: arch=x86_64 os=linux kernel=7.0.0-1014-aws cpus=64 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=65536, host_b=65536 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=    2.33 us  p90=    2.44 us  p99=    3.38 us  p99.9=   11.08 us  max=   15.00 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    986913 pps    9821.76 Mbit/s  sent=2961101  received=2961101  loss=0.00%
    route[same-worker bulk]: sw1(local=2961101 mesh=2961101 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   11.86 us  p90=   12.78 us  p99=   20.10 us  p99.9=   22.32 us  max=   53.66 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    414837 pps    4128.46 Mbit/s  sent=1244877  received=1244877  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1244877 tun_tx=1244877 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1244877 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1244877)
  rtt  64 B  native        p50=    7.29 us  p90=    7.67 us  p99=    9.20 us  p99.9=   16.21 us  max=   17.51 us  timeouts=0
  bulk 1244 B  native        recv=    290961 pps    2895.65 Mbit/s  sent=872896  received=872896  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=    2.32 us  p90=    2.45 us  p99=    2.69 us  p99.9=   10.82 us  max=   12.26 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    985995 pps    9812.62 Mbit/s  sent=2958299  received=2958299  loss=0.00%
    route[same-worker bulk]: sw1(local=2958299 mesh=2958299 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.04 us  p90=   12.79 us  p99=   20.49 us  p99.9=   22.50 us  max=   25.19 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    415045 pps    4130.53 Mbit/s  sent=1245578  received=1245578  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1245578 tun_tx=1245578 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1245578 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1245578)
  rtt  64 B  native        p50=    7.28 us  p90=    7.64 us  p99=    9.25 us  p99.9=   16.24 us  max=   17.89 us  timeouts=0
  bulk 1244 B  native        recv=    290806 pps    2894.10 Mbit/s  sent=872448  received=872448  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=    2.33 us  p90=    2.45 us  p99=    2.70 us  p99.9=   10.81 us  max=   11.99 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    984104 pps    9793.81 Mbit/s  sent=2952653  received=2952653  loss=0.00%
    route[same-worker bulk]: sw1(local=2952653 mesh=2952653 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   11.96 us  p90=   12.71 us  p99=   20.29 us  p99.9=   22.34 us  max=   30.37 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    415419 pps    4134.25 Mbit/s  sent=1246669  received=1246669  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1246669 tun_tx=1246669 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1246669 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1246669)
  rtt  64 B  native        p50=    7.30 us  p90=    7.68 us  p99=    9.36 us  p99.9=   16.07 us  max=   17.25 us  timeouts=0
  bulk 1244 B  native        recv=    288807 pps    2874.21 Mbit/s  sent=866432  received=866432  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=    2.33 us  p90=    2.47 us  p99=    2.70 us  p99.9=   10.72 us  max=   11.73 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    984669 pps    9799.43 Mbit/s  sent=2954367  received=2954367  loss=0.00%
    route[same-worker bulk]: sw1(local=2954367 mesh=2954367 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.11 us  p90=   12.92 us  p99=   20.36 us  p99.9=   22.36 us  max=   25.23 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    414546 pps    4125.56 Mbit/s  sent=1244045  received=1244045  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1244045 tun_tx=1244045 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1244045 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1244045)
  rtt  64 B  native        p50=    7.33 us  p90=    7.80 us  p99=    9.62 us  p99.9=   16.26 us  max=   17.78 us  timeouts=0
  bulk 1244 B  native        recv=    291719 pps    2903.18 Mbit/s  sent=875200  received=875200  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=    2.33 us  p90=    2.44 us  p99=    2.70 us  p99.9=   10.83 us  max=   13.10 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    985604 pps    9808.73 Mbit/s  sent=2957133  received=2957133  loss=0.00%
    route[same-worker bulk]: sw1(local=2957133 mesh=2957133 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   11.86 us  p90=   12.68 us  p99=   20.07 us  p99.9=   22.12 us  max=   24.43 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    415086 pps    4130.94 Mbit/s  sent=1245645  received=1245645  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1245645 tun_tx=1245645 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1245645 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1245645)
  rtt  64 B  native        p50=    7.30 us  p90=    7.64 us  p99=    9.22 us  p99.9=   16.04 us  max=   18.33 us  timeouts=0
  bulk 1244 B  native        recv=    291334 pps    2899.36 Mbit/s  sent=874048  received=874048  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.33 [2.32-2.33] | 11.96 [11.86-12.11] | 7.30 [7.28-7.33] |
| RTT p90 (us) | 2.45 [2.44-2.47] | 12.78 [12.68-12.92] | 7.67 [7.64-7.80] |
| RTT p99 (us) | 2.70 [2.69-3.38] | 20.29 [20.07-20.49] | 9.25 [9.20-9.62] |
| RTT p99.9 (us) | 10.82 [10.72-11.08] | 22.34 [22.12-22.50] | 16.21 [16.04-16.26] |
| RTT max (us) | 12.26 [11.73-15.00] | 25.23 [24.43-53.66] | 17.78 [17.25-18.33] |
| Bulk recv (pps) | 985604 [984104-986913] | 415045 [414546-415419] | 290961 [288807-291719] |
| Bulk recv (Mbit/s) | 9808.73 [9793.81-9821.76] | 4130.53 [4125.56-4134.25] | 2895.65 [2874.21-2903.18] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=15003553 mesh=15003553 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6336814 tun_tx=6336814 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=6336814 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>single host, busy-poll 3</summary>

```text
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=single-host loopback rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=busy-poll (Switch::poll_once)
env: arch=x86_64 os=linux kernel=7.0.0-1014-aws cpus=64 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=65536, host_b=65536 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=    2.35 us  p90=    2.48 us  p99=    3.53 us  p99.9=   11.09 us  max=   15.40 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    936149 pps    9316.56 Mbit/s  sent=2808712  received=2808712  loss=0.00%
    route[same-worker bulk]: sw1(local=2808712 mesh=2808712 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.05 us  p90=   12.93 us  p99=   20.59 us  p99.9=   22.69 us  max=   30.59 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    402704 pps    4007.71 Mbit/s  sent=1208461  received=1208461  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1208461 tun_tx=1208461 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1208461 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1208461)
  rtt  64 B  native        p50=    7.30 us  p90=    7.73 us  p99=    9.25 us  p99.9=   16.37 us  max=   18.02 us  timeouts=0
  bulk 1244 B  native        recv=    291936 pps    2905.35 Mbit/s  sent=875840  received=875840  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=    2.28 us  p90=    2.39 us  p99=    2.62 us  p99.9=   10.77 us  max=   18.93 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    930709 pps    9262.41 Mbit/s  sent=2792397  received=2792397  loss=0.00%
    route[same-worker bulk]: sw1(local=2792397 mesh=2792397 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.03 us  p90=   12.84 us  p99=   20.44 us  p99.9=   22.42 us  max=   29.89 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    403311 pps    4013.75 Mbit/s  sent=1210317  received=1210317  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1210317 tun_tx=1210317 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1210317 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1210317)
  rtt  64 B  native        p50=    7.30 us  p90=    7.73 us  p99=    9.30 us  p99.9=   16.34 us  max=   18.07 us  timeouts=0
  bulk 1244 B  native        recv=    289269 pps    2878.80 Mbit/s  sent=867840  received=867840  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=    2.30 us  p90=    2.42 us  p99=    2.72 us  p99.9=   10.90 us  max=   12.89 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    929573 pps    9251.11 Mbit/s  sent=2789069  received=2789069  loss=0.00%
    route[same-worker bulk]: sw1(local=2789069 mesh=2789069 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.26 us  p90=   13.09 us  p99=   20.76 us  p99.9=   22.66 us  max=   26.85 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    402234 pps    4003.04 Mbit/s  sent=1207053  received=1207053  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1207053 tun_tx=1207053 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1207053 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1207053)
  rtt  64 B  native        p50=    7.24 us  p90=    7.65 us  p99=    9.30 us  p99.9=   16.34 us  max=   19.12 us  timeouts=0
  bulk 1244 B  native        recv=    289017 pps    2876.30 Mbit/s  sent=867072  received=867072  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=    2.36 us  p90=    2.48 us  p99=    2.80 us  p99.9=   11.21 us  max=   15.59 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    910573 pps    9062.02 Mbit/s  sent=2731981  received=2731981  loss=0.00%
    route[same-worker bulk]: sw1(local=2731981 mesh=2731981 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.23 us  p90=   13.04 us  p99=   20.47 us  p99.9=   22.35 us  max=   24.32 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    400643 pps    3987.20 Mbit/s  sent=1202317  received=1202317  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1202317 tun_tx=1202317 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1202317 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1202317)
  rtt  64 B  native        p50=    7.36 us  p90=    7.76 us  p99=    9.92 us  p99.9=   16.41 us  max=   18.56 us  timeouts=0
  bulk 1244 B  native        recv=    289923 pps    2885.31 Mbit/s  sent=869760  received=869760  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=    2.31 us  p90=    2.42 us  p99=    2.68 us  p99.9=   10.93 us  max=   14.60 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    921683 pps    9172.59 Mbit/s  sent=2765398  received=2765398  loss=0.00%
    route[same-worker bulk]: sw1(local=2765398 mesh=2765398 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   12.51 us  p90=   13.30 us  p99=   21.66 us  p99.9=   24.03 us  max=   49.59 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    399209 pps    3972.93 Mbit/s  sent=1198029  received=1198029  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1198029 tun_tx=1198029 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1198029 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1198029)
  rtt  64 B  native        p50=    7.35 us  p90=    7.73 us  p99=    9.75 us  p99.9=   16.94 us  max=   20.80 us  timeouts=0
  bulk 1244 B  native        recv=    291842 pps    2904.41 Mbit/s  sent=875520  received=875520  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.31 [2.28-2.36] | 12.23 [12.03-12.51] | 7.30 [7.24-7.36] |
| RTT p90 (us) | 2.42 [2.39-2.48] | 13.04 [12.84-13.30] | 7.73 [7.65-7.76] |
| RTT p99 (us) | 2.72 [2.62-3.53] | 20.59 [20.44-21.66] | 9.30 [9.25-9.92] |
| RTT p99.9 (us) | 10.93 [10.77-11.21] | 22.66 [22.35-24.03] | 16.37 [16.34-16.94] |
| RTT max (us) | 15.40 [12.89-18.93] | 29.89 [24.32-49.59] | 18.56 [18.02-20.80] |
| Bulk recv (pps) | 929573 [910573-936149] | 402234 [399209-403311] | 289923 [289017-291936] |
| Bulk recv (Mbit/s) | 9251.11 [9062.02-9316.56] | 4003.04 [3972.93-4013.75] | 2885.31 [2876.30-2905.35] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14107557 mesh=14107557 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=6136177 tun_tx=6136177 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=6136177 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>two hosts, role a, event-driven 1</summary>

```text
role=a waiting up to 900s for role=b
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=two-host rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=event-driven (Switch::run)
env: arch=x86_64 os=linux kernel=7.0.0-1017-aws cpus=96 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=9001, host_b=9001 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=   56.52 us  p90=   58.41 us  p99=   73.96 us  p99.9=  240.67 us  max=  569.38 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1069909 pps   10647.73 Mbit/s  sent=3210752  received=3210049  loss=0.02%
    route[same-worker bulk]: sw1(local=3210752 mesh=3210752 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  202.04 us  p90=  346.40 us  p99=  560.73 us  p99.9=  894.20 us  max= 3007.06 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    345060 pps    3434.04 Mbit/s  sent=1077184  received=1037740  loss=3.66%  k_rcvbuf_drops=30035
    route[cross-worker bulk]: sw1(local=0 mesh=1077184 tun_tx=1077184 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1037740 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1037740)
  rtt  64 B  native        p50=  121.03 us  p90=  135.19 us  p99=  247.44 us  p99.9=  413.02 us  max= 6213.75 us  timeouts=0
  bulk 1244 B  native        recv=    463232 pps    4610.08 Mbit/s  sent=1460096  received=1391372  loss=4.71%  k_rcvbuf_drops=43341
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=   56.85 us  p90=   59.46 us  p99=   73.89 us  p99.9=  250.38 us  max=  527.23 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1102262 pps   10969.72 Mbit/s  sent=3307328  received=3307040  loss=0.01%
    route[same-worker bulk]: sw1(local=3307328 mesh=3307328 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  202.92 us  p90=  346.54 us  p99=  534.97 us  p99.9=  712.27 us  max= 7525.32 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    262804 pps    2615.43 Mbit/s  sent=1090048  received=790617  loss=27.47%  k_rcvbuf_drops=298927
    route[cross-worker bulk]: sw1(local=0 mesh=1090048 tun_tx=1090048 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=790617 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=790617)
  rtt  64 B  native        p50=  119.65 us  p90=  133.73 us  p99=  329.88 us  p99.9=  604.30 us  max=25086.42 us  timeouts=0
  bulk 1244 B  native        recv=    473778 pps    4715.04 Mbit/s  sent=1461056  received=1423620  loss=2.56%  k_rcvbuf_drops=10883
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=   55.88 us  p90=   58.04 us  p99=   73.08 us  p99.9=  250.10 us  max=  545.40 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1125629 pps   11202.26 Mbit/s  sent=3377920  received=3376988  loss=0.03%
    route[same-worker bulk]: sw1(local=3377920 mesh=3377920 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  201.41 us  p90=  409.28 us  p99=  789.41 us  p99.9= 1044.83 us  max= 6272.92 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    363665 pps    3619.19 Mbit/s  sent=1095232  received=1091502  loss=0.34%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1095232 tun_tx=1095232 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1091692 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1091502)
  rtt  64 B  native        p50=  115.74 us  p90=  134.85 us  p99=  411.56 us  p99.9=  588.38 us  max=11540.73 us  timeouts=0
  bulk 1244 B  native        recv=    478511 pps    4762.14 Mbit/s  sent=1462272  received=1438939  loss=1.60%  k_rcvbuf_drops=17921
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=   56.56 us  p90=   59.03 us  p99=   75.76 us  p99.9=  340.87 us  max= 2255.06 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1037608 pps   10326.28 Mbit/s  sent=3113536  received=3113009  loss=0.02%
    route[same-worker bulk]: sw1(local=3113536 mesh=3113536 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  194.84 us  p90=  223.55 us  p99=  522.76 us  p99.9=  825.58 us  max= 7554.79 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    350821 pps    3491.37 Mbit/s  sent=1215808  received=1055678  loss=13.17%  k_rcvbuf_drops=154995
    route[cross-worker bulk]: sw1(local=0 mesh=1215808 tun_tx=1215808 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1057852 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1055678)
  rtt  64 B  native        p50=  117.99 us  p90=  133.52 us  p99=  386.02 us  p99.9=  638.38 us  max= 5746.89 us  timeouts=0
  bulk 1244 B  native        recv=    473854 pps    4715.79 Mbit/s  sent=1461824  received=1423912  loss=2.59%  k_rcvbuf_drops=417
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=   56.96 us  p90=   59.32 us  p99=   73.23 us  p99.9=  114.34 us  max=  431.32 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1020296 pps   10153.98 Mbit/s  sent=3061120  received=3061000  loss=0.00%
    route[same-worker bulk]: sw1(local=3061120 mesh=3061120 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  202.38 us  p90=  220.48 us  p99=  491.50 us  p99.9=  987.28 us  max= 7451.46 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    350560 pps    3488.77 Mbit/s  sent=1214848  received=1054888  loss=13.17%  k_rcvbuf_drops=159960
    route[cross-worker bulk]: sw1(local=0 mesh=1214848 tun_tx=1214848 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1054888 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1054888)
  rtt  64 B  native        p50=  107.53 us  p90=  126.44 us  p99=  309.20 us  p99.9= 1426.41 us  max= 6592.27 us  timeouts=0
  bulk 1244 B  native        recv=    467846 pps    4656.00 Mbit/s  sent=1460096  received=1405261  loss=3.76%  k_rcvbuf_drops=51369
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 56.56 [55.88-56.96] | 202.04 [194.84-202.92] | 117.99 [107.53-121.03] |
| RTT p90 (us) | 59.03 [58.04-59.46] | 346.40 [220.48-409.28] | 133.73 [126.44-135.19] |
| RTT p99 (us) | 73.89 [73.08-75.76] | 534.97 [491.50-789.41] | 329.88 [247.44-411.56] |
| RTT p99.9 (us) | 250.10 [114.34-340.87] | 894.20 [712.27-1044.83] | 604.30 [413.02-1426.41] |
| RTT max (us) | 545.40 [431.32-2255.06] | 7451.46 [3007.06-7554.79] | 6592.27 [5746.89-25086.42] |
| Bulk recv (pps) | 1069909 [1020296-1125629] | 350560 [262804-363665] | 473778 [463232-478511] |
| Bulk recv (Mbit/s) | 10647.73 [10153.98-11202.26] | 3488.77 [2615.43-3619.19] | 4715.04 [4610.08-4762.14] |
| Bulk loss (%) | 0.02 [0.00-0.03] | 13.17 [0.34-27.47] | 2.59 [1.60-4.71] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=16290656 mesh=16290656 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5803120 tun_tx=5803120 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5142789 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>two hosts, role a, event-driven 2</summary>

```text
role=a waiting up to 900s for role=b
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=two-host rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=event-driven (Switch::run)
env: arch=x86_64 os=linux kernel=7.0.0-1017-aws cpus=96 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=9001, host_b=9001 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=   59.12 us  p90=   63.07 us  p99=   76.12 us  p99.9=  202.66 us  max=  364.20 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    906892 pps    9025.39 Mbit/s  sent=2720768  received=2720768  loss=0.00%
    route[same-worker bulk]: sw1(local=2720768 mesh=2720768 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  209.43 us  p90=  385.69 us  p99=  576.77 us  p99.9=  734.91 us  max= 1031.68 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    332392 pps    3307.96 Mbit/s  sent=998080  received=997474  loss=0.06%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=998080 tun_tx=998080 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=997688 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=997474)
  rtt  64 B  native        p50=  125.98 us  p90=  264.17 us  p99=  348.23 us  p99.9=  527.66 us  max=12509.33 us  timeouts=0
  bulk 1244 B  native        recv=    354643 pps    3529.40 Mbit/s  sent=1462144  received=1066324  loss=27.07%  k_rcvbuf_drops=395466
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=   58.61 us  p90=   62.65 us  p99=   76.85 us  p99.9=  263.44 us  max=  749.27 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1061038 pps   10559.45 Mbit/s  sent=3183296  received=3183296  loss=0.00%
    route[same-worker bulk]: sw1(local=3183296 mesh=3183296 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  201.28 us  p90=  365.71 us  p99=  671.49 us  p99.9= 1020.73 us  max= 5146.30 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    227121 pps    2260.30 Mbit/s  sent=1021952  received=681995  loss=33.27%  k_rcvbuf_drops=339053
    route[cross-worker bulk]: sw1(local=0 mesh=1021952 tun_tx=1021952 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=681995 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=681995)
  rtt  64 B  native        p50=  114.28 us  p90=  128.56 us  p99=  176.81 us  p99.9=  531.21 us  max= 9782.89 us  timeouts=0
  bulk 1244 B  native        recv=    409698 pps    4077.31 Mbit/s  sent=1267456  received=1229139  loss=3.02%  k_rcvbuf_drops=37752
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=   58.27 us  p90=   62.16 us  p99=   75.16 us  p99.9=   83.41 us  max=  502.63 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1040422 pps   10354.27 Mbit/s  sent=3121472  received=3121472  loss=0.00%
    route[same-worker bulk]: sw1(local=3121472 mesh=3121472 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  202.78 us  p90=  405.60 us  p99=  725.21 us  p99.9=  965.54 us  max= 3745.82 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    262344 pps    2610.85 Mbit/s  sent=980992  received=787286  loss=19.75%  k_rcvbuf_drops=193706
    route[cross-worker bulk]: sw1(local=0 mesh=980992 tun_tx=980992 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=787286 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=787286)
  rtt  64 B  native        p50=  118.44 us  p90=  133.61 us  p99=  313.61 us  p99.9=  519.87 us  max= 1352.57 us  timeouts=0
  bulk 1244 B  native        recv=    395260 pps    3933.62 Mbit/s  sent=1461056  received=1188003  loss=18.69%  k_rcvbuf_drops=272343
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=   58.80 us  p90=   63.37 us  p99=   81.87 us  p99.9=  287.74 us  max=  663.13 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    833457 pps    8294.57 Mbit/s  sent=2500480  received=2500480  loss=0.00%
    route[same-worker bulk]: sw1(local=2500480 mesh=2500480 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  195.69 us  p90=  416.99 us  p99=  791.30 us  p99.9= 1010.02 us  max= 1166.07 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    284267 pps    2829.03 Mbit/s  sent=1018816  received=852742  loss=16.30%  k_rcvbuf_drops=166074
    route[cross-worker bulk]: sw1(local=0 mesh=1018816 tun_tx=1018816 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=852742 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=852742)
  rtt  64 B  native        p50=  116.72 us  p90=  129.81 us  p99=  307.02 us  p99.9=  548.76 us  max= 1588.59 us  timeouts=0
  bulk 1244 B  native        recv=    484450 pps    4821.24 Mbit/s  sent=1460800  received=1455213  loss=0.38%  k_rcvbuf_drops=2367
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=   58.45 us  p90=   60.79 us  p99=   74.47 us  p99.9=   79.96 us  max=  298.97 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    896095 pps    8917.93 Mbit/s  sent=2688448  received=2688431  loss=0.00%
    route[same-worker bulk]: sw1(local=2688448 mesh=2688448 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  200.85 us  p90=  399.16 us  p99=  689.54 us  p99.9=  951.31 us  max= 1501.95 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    333418 pps    3318.17 Mbit/s  sent=1099968  received=1003273  loss=8.79%  k_rcvbuf_drops=94592
    route[cross-worker bulk]: sw1(local=0 mesh=1099968 tun_tx=1099968 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1003835 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1003273)
  rtt  64 B  native        p50=  111.56 us  p90=  126.50 us  p99=  290.28 us  p99.9=  464.62 us  max=  716.68 us  timeouts=0
  bulk 1244 B  native        recv=    485128 pps    4827.99 Mbit/s  sent=1461312  received=1457828  loss=0.24%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 58.61 [58.27-59.12] | 201.28 [195.69-209.43] | 116.72 [111.56-125.98] |
| RTT p90 (us) | 62.65 [60.79-63.37] | 399.16 [365.71-416.99] | 129.81 [126.50-264.17] |
| RTT p99 (us) | 76.12 [74.47-81.87] | 689.54 [576.77-791.30] | 307.02 [176.81-348.23] |
| RTT p99.9 (us) | 202.66 [79.96-287.74] | 965.54 [734.91-1020.73] | 527.66 [464.62-548.76] |
| RTT max (us) | 502.63 [298.97-749.27] | 1501.95 [1031.68-5146.30] | 1588.59 [716.68-12509.33] |
| Bulk recv (pps) | 906892 [833457-1061038] | 284267 [227121-333418] | 409698 [354643-485128] |
| Bulk recv (Mbit/s) | 9025.39 [8294.57-10559.45] | 2829.03 [2260.30-3318.17] | 4077.31 [3529.40-4827.99] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 16.30 [0.06-33.27] | 3.02 [0.24-27.07] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14434464 mesh=14434464 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5229808 tun_tx=5229808 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=4433546 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>two hosts, role a, event-driven 3</summary>

```text
role=a waiting up to 900s for role=b
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=two-host rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=event-driven (Switch::run)
env: arch=x86_64 os=linux kernel=7.0.0-1017-aws cpus=96 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=9001, host_b=9001 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=   56.68 us  p90=   58.12 us  p99=   70.67 us  p99.9=   78.72 us  max=  453.58 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    946059 pps    9415.18 Mbit/s  sent=2838336  received=2838336  loss=0.00%
    route[same-worker bulk]: sw1(local=2838336 mesh=2838336 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  200.89 us  p90=  375.49 us  p99=  864.56 us  p99.9= 6465.80 us  max=15766.25 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    348603 pps    3469.30 Mbit/s  sent=1125184  received=1049093  loss=6.76%  k_rcvbuf_drops=76091
    route[cross-worker bulk]: sw1(local=0 mesh=1125184 tun_tx=1125184 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1049093 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1049093)
  rtt  64 B  native        p50=  125.88 us  p90=  142.40 us  p99=  443.20 us  p99.9=  621.47 us  max=  755.47 us  timeouts=0
  bulk 1244 B  native        recv=    479579 pps    4772.77 Mbit/s  sent=1462016  received=1441835  loss=1.38%  k_rcvbuf_drops=18822
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=   14.28 us  p90=   56.20 us  p99=   62.71 us  p99.9=   78.67 us  max=  381.64 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    980281 pps    9755.75 Mbit/s  sent=2941504  received=2941072  loss=0.01%
    route[same-worker bulk]: sw1(local=2941504 mesh=2941504 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  201.71 us  p90=  273.26 us  p99=  496.17 us  p99.9=  681.49 us  max= 7351.81 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    339348 pps    3377.19 Mbit/s  sent=1168256  received=1021364  loss=12.57%  k_rcvbuf_drops=146169
    route[cross-worker bulk]: sw1(local=0 mesh=1168256 tun_tx=1168256 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1021364 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1021364)
  rtt  64 B  native        p50=  120.34 us  p90=  140.34 us  p99=  428.41 us  p99.9=  600.72 us  max=18001.23 us  timeouts=0
  bulk 1244 B  native        recv=    393269 pps    3913.82 Mbit/s  sent=1461888  received=1181607  loss=19.17%  k_rcvbuf_drops=277142
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=   56.96 us  p90=   58.35 us  p99=   72.07 us  p99.9=  194.98 us  max=  482.81 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1066078 pps   10609.61 Mbit/s  sent=3199424  received=3198277  loss=0.04%
    route[same-worker bulk]: sw1(local=3199424 mesh=3199424 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  200.08 us  p90=  254.85 us  p99=  481.23 us  p99.9=  649.79 us  max=12509.62 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    346646 pps    3449.82 Mbit/s  sent=1173888  received=1043145  loss=11.14%  k_rcvbuf_drops=129278
    route[cross-worker bulk]: sw1(local=0 mesh=1173888 tun_tx=1173888 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1044093 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1043145)
  rtt  64 B  native        p50=  119.86 us  p90=  136.20 us  p99=  445.24 us  p99.9=  625.49 us  max= 3430.87 us  timeouts=0
  bulk 1244 B  native        recv=    471633 pps    4693.69 Mbit/s  sent=1462336  received=1418300  loss=3.01%  k_rcvbuf_drops=42134
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=   57.71 us  p90=   62.66 us  p99=   91.88 us  p99.9=  747.19 us  max= 3688.58 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    854214 pps    8501.13 Mbit/s  sent=2563136  received=2562953  loss=0.01%
    route[same-worker bulk]: sw1(local=2563136 mesh=2563136 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  195.20 us  p90=  214.81 us  p99=  398.72 us  p99.9=  633.08 us  max= 2389.76 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    350475 pps    3487.92 Mbit/s  sent=1169600  received=1054255  loss=9.86%  k_rcvbuf_drops=113473
    route[cross-worker bulk]: sw1(local=0 mesh=1169600 tun_tx=1169600 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1054255 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1054255)
  rtt  64 B  native        p50=  110.49 us  p90=  128.99 us  p99=  333.63 us  p99.9=  533.44 us  max=  866.28 us  timeouts=0
  bulk 1244 B  native        recv=    481991 pps    4796.78 Mbit/s  sent=1462464  received=1449577  loss=0.88%  k_rcvbuf_drops=9144
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=   58.52 us  p90=   62.68 us  p99=   76.97 us  p99.9=  257.68 us  max=  571.31 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    987391 pps    9826.51 Mbit/s  sent=2962368  received=2962312  loss=0.00%
    route[same-worker bulk]: sw1(local=2962368 mesh=2962368 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  193.13 us  p90=  218.18 us  p99=  495.54 us  p99.9=  930.84 us  max= 2733.14 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    295662 pps    2942.43 Mbit/s  sent=1185344  received=889141  loss=24.99%  k_rcvbuf_drops=295131
    route[cross-worker bulk]: sw1(local=0 mesh=1185344 tun_tx=1185344 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=889245 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=889141)
  rtt  64 B  native        p50=  116.28 us  p90=  132.58 us  p99=  423.76 us  p99.9=  628.89 us  max= 3082.25 us  timeouts=0
  bulk 1244 B  native        recv=    474822 pps    4725.43 Mbit/s  sent=1461312  received=1427331  loss=2.33%  k_rcvbuf_drops=17834
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 56.96 [14.28-58.52] | 200.08 [193.13-201.71] | 119.86 [110.49-125.88] |
| RTT p90 (us) | 58.35 [56.20-62.68] | 254.85 [214.81-375.49] | 136.20 [128.99-142.40] |
| RTT p99 (us) | 72.07 [62.71-91.88] | 495.54 [398.72-864.56] | 428.41 [333.63-445.24] |
| RTT p99.9 (us) | 194.98 [78.67-747.19] | 681.49 [633.08-6465.80] | 621.47 [533.44-628.89] |
| RTT max (us) | 482.81 [381.64-3688.58] | 7351.81 [2389.76-15766.25] | 3082.25 [755.47-18001.23] |
| Bulk recv (pps) | 980281 [854214-1066078] | 346646 [295662-350475] | 474822 [393269-481991] |
| Bulk recv (Mbit/s) | 9755.75 [8501.13-10609.61] | 3449.82 [2942.43-3487.92] | 4725.43 [3913.82-4796.78] |
| Bulk loss (%) | 0.01 [0.00-0.04] | 11.14 [6.76-24.99] | 2.33 [0.88-19.17] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14724768 mesh=14724768 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5932272 tun_tx=5932272 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5168050 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>two hosts, role a, busy-poll 1</summary>

```text
role=a waiting up to 900s for role=b
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=two-host rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=busy-poll (Switch::poll_once)
env: arch=x86_64 os=linux kernel=7.0.0-1017-aws cpus=96 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=9001, host_b=9001 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=    3.62 us  p90=    3.69 us  p99=    6.65 us  p99.9=   13.54 us  max=   35.56 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    981671 pps    9769.59 Mbit/s  sent=2945266  received=2945266  loss=0.00%
    route[same-worker bulk]: sw1(local=2945266 mesh=2945266 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  101.17 us  p90=  137.58 us  p99=  409.65 us  p99.9=  575.84 us  max=17497.44 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    388400 pps    3865.36 Mbit/s  sent=1167309  received=1165741  loss=0.13%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1167309 tun_tx=1167309 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1165763 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1165741)
  rtt  64 B  native        p50=   89.69 us  p90=  100.98 us  p99=  374.53 us  p99.9=  553.67 us  max= 1284.97 us  timeouts=0
  bulk 1244 B  native        recv=    478270 pps    4759.74 Mbit/s  sent=1461440  received=1439351  loss=1.51%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=    2.27 us  p90=    2.54 us  p99=    3.58 us  p99.9=   12.98 us  max=   15.97 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1059150 pps   10540.66 Mbit/s  sent=3177804  received=3177804  loss=0.00%
    route[same-worker bulk]: sw1(local=3177804 mesh=3177804 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  104.18 us  p90=  134.91 us  p99=  387.15 us  p99.9=  529.86 us  max= 5307.48 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    338479 pps    3368.55 Mbit/s  sent=1016383  received=1015870  loss=0.05%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1016383 tun_tx=1016383 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1015870 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1015870)
  rtt  64 B  native        p50=   90.95 us  p90=  110.32 us  p99=  380.23 us  p99.9=  536.86 us  max=  806.48 us  timeouts=0
  bulk 1244 B  native        recv=    486052 pps    4837.19 Mbit/s  sent=1461376  received=1461018  loss=0.02%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=    2.27 us  p90=    2.50 us  p99=    3.02 us  p99.9=   12.95 us  max=   14.80 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1057533 pps   10524.57 Mbit/s  sent=3172941  received=3172941  loss=0.00%
    route[same-worker bulk]: sw1(local=3172941 mesh=3172941 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  105.23 us  p90=  138.12 us  p99=  435.83 us  p99.9=  576.27 us  max= 3750.54 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    341192 pps    3395.54 Mbit/s  sent=1024269  received=1024006  loss=0.03%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1024269 tun_tx=1024269 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1024006 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1024006)
  rtt  64 B  native        p50=   91.09 us  p90=   99.17 us  p99=  324.68 us  p99.9=  519.67 us  max=  652.16 us  timeouts=0
  bulk 1244 B  native        recv=    463897 pps    4616.70 Mbit/s  sent=1461120  received=1394756  loss=4.54%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=    2.35 us  p90=    2.60 us  p99=    3.06 us  p99.9=   10.52 us  max=   24.34 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1032565 pps   10276.09 Mbit/s  sent=3098061  received=3098061  loss=0.00%
    route[same-worker bulk]: sw1(local=3098061 mesh=3098061 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  104.08 us  p90=  129.83 us  p99=  368.86 us  p99.9=  576.62 us  max= 4056.41 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    339408 pps    3377.79 Mbit/s  sent=1019661  received=1018642  loss=0.10%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1019661 tun_tx=1019661 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1019341 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1018642)
  rtt  64 B  native        p50=   91.77 us  p90=  103.35 us  p99=  387.93 us  p99.9=  537.06 us  max=  683.37 us  timeouts=0
  bulk 1244 B  native        recv=    482926 pps    4806.08 Mbit/s  sent=1462144  received=1452810  loss=0.64%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=    2.36 us  p90=    2.59 us  p99=    2.90 us  p99.9=   12.86 us  max=   22.71 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1030346 pps   10254.01 Mbit/s  sent=3091405  received=3091405  loss=0.00%
    route[same-worker bulk]: sw1(local=3091405 mesh=3091405 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  105.02 us  p90=  137.91 us  p99=  407.36 us  p99.9=  538.31 us  max=17306.54 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    338453 pps    3368.29 Mbit/s  sent=1016141  received=1015820  loss=0.03%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1016141 tun_tx=1016141 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1015820 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1015820)
  rtt  64 B  native        p50=   89.97 us  p90=   97.89 us  p99=  287.59 us  p99.9=  501.80 us  max= 1574.87 us  timeouts=0
  bulk 1244 B  native        recv=    484591 pps    4822.65 Mbit/s  sent=1462464  received=1457691  loss=0.33%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.35 [2.27-3.62] | 104.18 [101.17-105.23] | 90.95 [89.69-91.77] |
| RTT p90 (us) | 2.59 [2.50-3.69] | 137.58 [129.83-138.12] | 100.98 [97.89-110.32] |
| RTT p99 (us) | 3.06 [2.90-6.65] | 407.36 [368.86-435.83] | 374.53 [287.59-387.93] |
| RTT p99.9 (us) | 12.95 [10.52-13.54] | 575.84 [529.86-576.62] | 536.86 [501.80-553.67] |
| RTT max (us) | 22.71 [14.80-35.56] | 5307.48 [3750.54-17497.44] | 806.48 [652.16-1574.87] |
| Bulk recv (pps) | 1032565 [981671-1059150] | 339408 [338453-388400] | 482926 [463897-486052] |
| Bulk recv (Mbit/s) | 10276.09 [9769.59-10540.66] | 3377.79 [3368.29-3865.36] | 4806.08 [4616.70-4837.19] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.05 [0.03-0.13] | 0.64 [0.02-4.54] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=15705477 mesh=15705477 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5353763 tun_tx=5353763 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5350800 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>two hosts, role a, busy-poll 2</summary>

```text
role=a waiting up to 900s for role=b
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=two-host rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=busy-poll (Switch::poll_once)
env: arch=x86_64 os=linux kernel=7.0.0-1017-aws cpus=96 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=9001, host_b=9001 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=    2.16 us  p90=    2.32 us  p99=    3.55 us  p99.9=   11.07 us  max=   17.30 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1030688 pps   10257.40 Mbit/s  sent=3092429  received=3092429  loss=0.00%
    route[same-worker bulk]: sw1(local=3092429 mesh=3092429 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   99.14 us  p90=  106.39 us  p99=  183.65 us  p99.9=  386.49 us  max= 3718.11 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    375741 pps    3739.37 Mbit/s  sent=1134414  received=1127678  loss=0.59%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1134414 tun_tx=1134414 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1127678 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1127678)
  rtt  64 B  native        p50=   94.30 us  p90=  107.00 us  p99=  382.27 us  p99.9=  564.13 us  max= 1689.57 us  timeouts=0
  bulk 1244 B  native        recv=    451393 pps    4492.26 Mbit/s  sent=1459968  received=1358280  loss=6.97%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=    2.51 us  p90=    2.77 us  p99=    3.57 us  p99.9=   10.99 us  max=   14.36 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    900336 pps    8960.14 Mbit/s  sent=2701380  received=2701380  loss=0.00%
    route[same-worker bulk]: sw1(local=2701380 mesh=2701380 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   97.99 us  p90=  256.07 us  p99=  274.74 us  p99.9=  492.51 us  max= 2928.33 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    374492 pps    3726.94 Mbit/s  sent=1124117  received=1123967  loss=0.01%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1124117 tun_tx=1124117 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1123967 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1123967)
  rtt  64 B  native        p50=   94.55 us  p90=  104.64 us  p99=  292.87 us  p99.9=  495.38 us  max=  660.95 us  timeouts=0
  bulk 1244 B  native        recv=    441564 pps    4394.44 Mbit/s  sent=1396160  received=1328666  loss=4.83%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=    2.29 us  p90=    2.54 us  p99=    2.84 us  p99.9=   12.42 us  max=  112.22 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    991067 pps    9863.09 Mbit/s  sent=2973581  received=2973581  loss=0.00%
    route[same-worker bulk]: sw1(local=2973581 mesh=2973581 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   98.58 us  p90=  105.93 us  p99=  165.80 us  p99.9=  260.61 us  max= 1117.63 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    375377 pps    3735.75 Mbit/s  sent=1126560  received=1126560  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1126560 tun_tx=1126560 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1126560 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1126560)
  rtt  64 B  native        p50=   94.65 us  p90=  130.11 us  p99=  347.72 us  p99.9=  509.50 us  max=  774.49 us  timeouts=0
  bulk 1244 B  native        recv=    440667 pps    4385.52 Mbit/s  sent=1321920  received=1321920  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=    2.45 us  p90=    2.74 us  p99=    3.35 us  p99.9=   13.04 us  max=   15.26 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    853028 pps    8489.33 Mbit/s  sent=2560077  received=2559456  loss=0.02%
    route[same-worker bulk]: sw1(local=2560077 mesh=2560077 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   98.44 us  p90=  105.82 us  p99=  157.57 us  p99.9=  233.80 us  max= 1989.59 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    367177 pps    3654.15 Mbit/s  sent=1101965  received=1101965  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1101965 tun_tx=1101965 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1101965 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1101965)
  rtt  64 B  native        p50=   94.67 us  p90=  129.18 us  p99=  351.31 us  p99.9=  528.44 us  max=  596.90 us  timeouts=0
  bulk 1244 B  native        recv=    482651 pps    4803.35 Mbit/s  sent=1462208  received=1451613  loss=0.72%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=    2.34 us  p90=    2.59 us  p99=    2.86 us  p99.9=   13.41 us  max=   18.55 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=    928266 pps    9238.11 Mbit/s  sent=2785165  received=2785165  loss=0.00%
    route[same-worker bulk]: sw1(local=2785165 mesh=2785165 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   99.69 us  p90=  106.42 us  p99=  163.83 us  p99.9=  252.56 us  max=  811.13 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    359902 pps    3581.75 Mbit/s  sent=1080077  received=1080077  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1080077 tun_tx=1080077 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1080077 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1080077)
  rtt  64 B  native        p50=   94.93 us  p90=  135.57 us  p99=  388.31 us  p99.9=  548.40 us  max= 1696.63 us  timeouts=0
  bulk 1244 B  native        recv=    484079 pps    4817.55 Mbit/s  sent=1460992  received=1455074  loss=0.41%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.34 [2.16-2.51] | 98.58 [97.99-99.69] | 94.65 [94.30-94.93] |
| RTT p90 (us) | 2.59 [2.32-2.77] | 106.39 [105.82-256.07] | 129.18 [104.64-135.57] |
| RTT p99 (us) | 3.35 [2.84-3.57] | 165.80 [157.57-274.74] | 351.31 [292.87-388.31] |
| RTT p99.9 (us) | 12.42 [10.99-13.41] | 260.61 [233.80-492.51] | 528.44 [495.38-564.13] |
| RTT max (us) | 17.30 [14.36-112.22] | 1989.59 [811.13-3718.11] | 774.49 [596.90-1696.63] |
| Bulk recv (pps) | 928266 [853028-1030688] | 374492 [359902-375741] | 451393 [440667-484079] |
| Bulk recv (Mbit/s) | 9238.11 [8489.33-10257.40] | 3726.94 [3581.75-3739.37] | 4492.26 [4385.52-4817.55] |
| Bulk loss (%) | 0.00 [0.00-0.02] | 0.00 [0.00-0.59] | 0.72 [0.00-6.97] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=14332632 mesh=14332632 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5677133 tun_tx=5677133 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5670247 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>two hosts, role a, busy-poll 3</summary>

```text
role=a waiting up to 900s for role=b
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=two-host rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=busy-poll (Switch::poll_once)
env: arch=x86_64 os=linux kernel=7.0.0-1017-aws cpus=96 profile=release/bench (optimized)
payloads: rtt=64 B UDP (same-worker ring=112 B, cross-worker on-wire=220 B [IPv4=220 B, IPv6=240 B], native on-wire=92 B [IPv4=92 B, IPv6=112 B])
          bulk=1244 B UDP (same-worker ring=1292 B, cross-worker on-wire=1400 B [IPv4=1400 B, IPv6=1420 B, tunnel UDP=1372 B: +48B RVTN +32B HMAC], native on-wire=1272 B [IPv4=1272 B, IPv6=1292 B])
bulk senders: switch batches tunnel datagrams with UDP_SEGMENT when available; native sender makes one send per datagram
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608, native_a(rtt 8388608/8388608, bulk 8388608/8388608), native_b 8388608/8388608
mtu: host_a=9001, host_b=9001 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=    1.99 us  p90=    2.08 us  p99=    3.53 us  p99.9=   11.87 us  max=   85.96 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1077769 pps   10725.96 Mbit/s  sent=3233743  received=3233618  loss=0.00%
    route[same-worker bulk]: sw1(local=3233743 mesh=3233743 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   97.45 us  p90=  103.78 us  p99=  113.50 us  p99.9=  178.87 us  max= 1422.57 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    345370 pps    3437.12 Mbit/s  sent=1036497  received=1036497  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1036497 tun_tx=1036497 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1036497 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1036497)
  rtt  64 B  native        p50=   86.20 us  p90=   91.06 us  p99=  126.80 us  p99.9=  226.82 us  max=  577.28 us  timeouts=0
  bulk 1244 B  native        recv=    433855 pps    4317.73 Mbit/s  sent=1301504  received=1301504  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=    2.21 us  p90=    2.33 us  p99=    3.15 us  p99.9=   13.22 us  max=  215.12 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1093784 pps   10885.33 Mbit/s  sent=3281715  received=3281715  loss=0.00%
    route[same-worker bulk]: sw1(local=3281715 mesh=3281715 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   97.43 us  p90=  104.30 us  p99=  117.95 us  p99.9=  190.50 us  max= 1591.14 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    352169 pps    3504.79 Mbit/s  sent=1056909  received=1056909  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1056909 tun_tx=1056909 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1056909 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1056909)
  rtt  64 B  native        p50=   96.05 us  p90=  248.42 us  p99=  430.31 us  p99.9=  552.94 us  max= 1001.88 us  timeouts=0
  bulk 1244 B  native        recv=    437888 pps    4357.86 Mbit/s  sent=1313664  received=1313664  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=    2.20 us  p90=    2.30 us  p99=    2.65 us  p99.9=   11.79 us  max=  198.73 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1094354 pps   10891.01 Mbit/s  sent=3283405  received=3283405  loss=0.00%
    route[same-worker bulk]: sw1(local=3283405 mesh=3283405 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   97.09 us  p90=  102.90 us  p99=  111.84 us  p99.9=  166.25 us  max=  752.73 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    350652 pps    3489.69 Mbit/s  sent=1052390  received=1052390  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1052390 tun_tx=1052390 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1052390 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1052390)
  rtt  64 B  native        p50=   95.25 us  p90=  222.60 us  p99=  409.85 us  p99.9=  606.34 us  max= 3102.61 us  timeouts=0
  bulk 1244 B  native        recv=    434593 pps    4325.07 Mbit/s  sent=1312832  received=1303767  loss=0.69%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=    2.17 us  p90=    2.29 us  p99=    3.16 us  p99.9=   12.62 us  max=   29.73 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1199237 pps   11934.81 Mbit/s  sent=3598093  received=3598093  loss=0.00%
    route[same-worker bulk]: sw1(local=3598093 mesh=3598093 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   97.15 us  p90=  102.62 us  p99=  110.67 us  p99.9=  141.12 us  max=  850.50 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    348390 pps    3467.18 Mbit/s  sent=1045517  received=1045517  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1045517 tun_tx=1045517 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1045517 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1045517)
  rtt  64 B  native        p50=   96.48 us  p90=  264.48 us  p99=  432.38 us  p99.9=  563.99 us  max=  635.93 us  timeouts=0
  bulk 1244 B  native        recv=    441831 pps    4397.11 Mbit/s  sent=1326080  received=1326080  loss=0.00%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=    2.21 us  p90=    2.37 us  p99=    2.99 us  p99.9=   11.90 us  max=   14.58 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1079632 pps   10744.50 Mbit/s  sent=3239245  received=3239245  loss=0.00%
    route[same-worker bulk]: sw1(local=3239245 mesh=3239245 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=   97.01 us  p90=  102.81 us  p99=  111.45 us  p99.9=  134.21 us  max=  934.21 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 unsent=0 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    351489 pps    3498.02 Mbit/s  sent=1054861  received=1054861  loss=0.00%  k_rcvbuf_drops=0
    route[cross-worker bulk]: sw1(local=0 mesh=1054861 tun_tx=1054861 unsent=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 unsent=0 tun_rx=1054861 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1054861)
  rtt  64 B  native        p50=  261.19 us  p90=  305.11 us  p99=  511.62 us  p99.9=  636.75 us  max= 1517.33 us  timeouts=0
  bulk 1244 B  native        recv=    416335 pps    4143.36 Mbit/s  sent=1279872  received=1248957  loss=2.42%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 2.20 [1.99-2.21] | 97.15 [97.01-97.45] | 96.05 [86.20-261.19] |
| RTT p90 (us) | 2.30 [2.08-2.37] | 102.90 [102.62-104.30] | 248.42 [91.06-305.11] |
| RTT p99 (us) | 3.15 [2.65-3.53] | 111.84 [110.67-117.95] | 430.31 [126.80-511.62] |
| RTT p99.9 (us) | 11.90 [11.79-13.22] | 166.25 [134.21-190.50] | 563.99 [226.82-636.75] |
| RTT max (us) | 85.96 [14.58-215.12] | 934.21 [752.73-1591.14] | 1001.88 [577.28-3102.61] |
| Bulk recv (pps) | 1093784 [1077769-1199237] | 350652 [345370-352169] | 434593 [416335-441831] |
| Bulk recv (Mbit/s) | 10885.33 [10725.96-11934.81] | 3489.69 [3437.12-3504.79] | 4325.07 [4143.36-4397.11] |
| Bulk loss (%) | 0.00 [0.00-0.00] | 0.00 [0.00-0.00] | 0.00 [0.00-2.42] |
RTT cumulative timeouts across 5 rounds: same-worker=0, cross-worker=0, native=0

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=16856201 mesh=16856201 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5356174 tun_tx=5356174 unsent=0 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 unsent=0 tun_rx=5356174 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>

<details>
<summary>earlier two-host invocation at `423abe86` (event-driven), kept for the round with unsent frames (round 1)</summary>

```text
role=a waiting up to 900s for role=b
=== mesh_paths: sandbox-to-sandbox shared-mesh paths (same-worker | cross-worker | native) ===
mode=two-host rounds=5 rtt_iters=20000 rtt_warmup=2000 bulk_secs=3 switch_loop=event-driven (Switch::run)
env: arch=x86_64 os=linux kernel=7.0.0-1017-aws cpus=96 profile=release/bench (optimized)
payloads: rtt=64 B UDP (inner IPv6/UDP=112 B); bulk=1244 B UDP (inner IPv6/UDP=1292 B, tunnel UDP=1372 B [+48B RVTN +32B HMAC], on-wire=1400 B [IPv4=1400 B, IPv6=1420 B], native on-wire=1272 B)
tunnel: intra-region HMAC-SHA256 enabled; switch1 UDP_SEGMENT=available, switch2 UDP_SEGMENT=available
socket buffers rcv/snd bytes (kernel-reported): switch1 8388608/8388608, switch2 8388608/8388608
mtu: host_a=9001, host_b=9001 (the link each host routes the other over; 0 = unknown); tunnel bulk datagram=1400 B
--- round 1/5 ---
  rtt  64 B  same-worker   p50=   29.27 us  p90=   57.08 us  p99=   68.65 us  p99.9=   80.37 us  max=  393.39 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1142619 pps   11371.34 Mbit/s  sent=3428352  received=3428176  loss=0.01%
    route[same-worker bulk]: sw1(local=3428352 mesh=3428352 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  189.06 us  p90=  266.64 us  p99=  611.11 us  p99.9= 1092.52 us  max=20978.92 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    384827 pps    3829.80 Mbit/s  sent=1500160  received=1158680  loss=22.76%  k_rcvbuf_drops=164943
    route[cross-worker bulk]: sw1(local=0 mesh=1500160 tun_tx=1333409 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 tun_rx=1158680 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=1158680)
  rtt  64 B  native        p50=  116.34 us  p90=  133.32 us  p99=  323.87 us  p99.9=  599.64 us  max= 6352.05 us  timeouts=0
  bulk 1244 B  native        recv=    453571 pps    4513.94 Mbit/s  sent=1461184  received=1363417  loss=6.69%  k_rcvbuf_drops=28804
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 2/5 ---
  rtt  64 B  same-worker   p50=   45.31 us  p90=   58.24 us  p99=   73.64 us  p99.9=  286.21 us  max= 1211.43 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1096208 pps   10909.46 Mbit/s  sent=3343808  received=3288963  loss=1.64%
    route[same-worker bulk]: sw1(local=3343808 mesh=3343808 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  183.41 us  p90=  206.59 us  p99=  496.96 us  p99.9=  927.54 us  max= 6878.16 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    300144 pps    2987.03 Mbit/s  sent=1089408  received=900778  loss=17.31%  k_rcvbuf_drops=180794
    route[cross-worker bulk]: sw1(local=0 mesh=1089408 tun_tx=1089408 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 tun_rx=900897 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=900778)
  rtt  64 B  native        p50=  116.76 us  p90=  133.16 us  p99=  302.03 us  p99.9=  859.27 us  max=21511.80 us  timeouts=0
  bulk 1244 B  native        recv=    404965 pps    4030.21 Mbit/s  sent=1461120  received=1217198  loss=16.69%  k_rcvbuf_drops=219585
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 3/5 ---
  rtt  64 B  same-worker   p50=   57.43 us  p90=   60.78 us  p99=   76.72 us  p99.9=  319.44 us  max=  551.86 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1122987 pps   11175.97 Mbit/s  sent=3369408  received=3369120  loss=0.01%
    route[same-worker bulk]: sw1(local=3369408 mesh=3369408 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  171.73 us  p90=  203.17 us  p99=  430.34 us  p99.9= 1854.92 us  max=18678.58 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    291285 pps    2898.87 Mbit/s  sent=1023936  received=876143  loss=14.43%  k_rcvbuf_drops=145296
    route[cross-worker bulk]: sw1(local=0 mesh=1023936 tun_tx=1023936 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 tun_rx=878640 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=876143)
  rtt  64 B  native        p50=  117.84 us  p90=  133.29 us  p99=  273.17 us  p99.9=  500.41 us  max=14287.06 us  timeouts=0
  bulk 1244 B  native        recv=    441736 pps    4396.15 Mbit/s  sent=1461184  received=1327807  loss=9.13%  k_rcvbuf_drops=102322
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 4/5 ---
  rtt  64 B  same-worker   p50=   56.84 us  p90=   62.32 us  p99=   79.00 us  p99.9=  269.95 us  max= 1040.69 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1124495 pps   11190.98 Mbit/s  sent=3374016  received=3373527  loss=0.01%
    route[same-worker bulk]: sw1(local=3374016 mesh=3374016 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  187.84 us  p90=  260.93 us  p99=  583.62 us  p99.9= 2205.86 us  max=14851.06 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    188028 pps    1871.25 Mbit/s  sent=1056256  received=564071  loss=46.60%  k_rcvbuf_drops=481896
    route[cross-worker bulk]: sw1(local=0 mesh=1056256 tun_tx=1056256 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 tun_rx=564071 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=564071)
  rtt  64 B  native        p50=  117.28 us  p90=  260.16 us  p99=  499.93 us  p99.9= 1847.87 us  max=16077.10 us  timeouts=0
  bulk 1244 B  native        recv=    484203 pps    4818.79 Mbit/s  sent=1461248  received=1455403  loss=0.40%  k_rcvbuf_drops=0
    route[native]: plain UDP socket (no switch, no tunnel)
--- round 5/5 ---
  rtt  64 B  same-worker   p50=   57.31 us  p90=   60.96 us  p99=   80.97 us  p99.9=  363.81 us  max=  573.85 us  timeouts=0
    route[same-worker rtt]:  sw1(local=44000 mesh=44000 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  same-worker   recv=   1004832 pps   10000.08 Mbit/s  sent=3014656  received=3014628  loss=0.00%
    route[same-worker bulk]: sw1(local=3014656 mesh=3014656 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  rtt  64 B  cross-worker  p50=  182.83 us  p90=  257.09 us  p99=  541.17 us  p99.9=  947.13 us  max= 7046.28 us  timeouts=0
    route[cross-worker rtt]:  sw1(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=22000 tun_tx=22000 tun_rx=22000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  bulk 1244 B  cross-worker  recv=    171913 pps    1710.88 Mbit/s  sent=1045696  received=517049  loss=50.55%  k_rcvbuf_drops=526259
    route[cross-worker bulk]: sw1(local=0 mesh=1045696 tun_tx=1045696 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=0 tun_tx=0 tun_rx=517954 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0), gro_deliv=517049)
  rtt  64 B  native        p50=  119.84 us  p90=  135.64 us  p99=  349.76 us  p99.9= 1830.06 us  max=10214.18 us  timeouts=0
  bulk 1244 B  native        recv=    430753 pps    4286.86 Mbit/s  sent=1461248  received=1294377  loss=11.42%  k_rcvbuf_drops=143103
    route[native]: plain UDP socket (no switch, no tunnel)

=== summary over 5 rounds: median [min-max] ===
| Metric | same-worker | cross-worker | native |
|---|---:|---:|---:|
| RTT p50 (us) | 56.84 [29.27-57.43] | 183.41 [171.73-189.06] | 117.28 [116.34-119.84] |
| RTT p90 (us) | 60.78 [57.08-62.32] | 257.09 [203.17-266.64] | 133.32 [133.16-260.16] |
| RTT p99 (us) | 76.72 [68.65-80.97] | 541.17 [430.34-611.11] | 323.87 [273.17-499.93] |
| RTT p99.9 (us) | 286.21 [80.37-363.81] | 1092.52 [927.54-2205.86] | 859.27 [500.41-1847.87] |
| RTT max (us) | 573.85 [393.39-1211.43] | 14851.06 [6878.16-20978.92] | 14287.06 [6352.05-21511.80] |
| Bulk recv (pps) | 1122987 [1004832-1142619] | 291285 [171913-384827] | 441736 [404965-484203] |
| Bulk recv (Mbit/s) | 11175.97 [10000.08-11371.34] | 2898.87 [1710.88-3829.80] | 4396.15 [4030.21-4818.79] |
| Bulk loss (%) | 0.01 [0.00-1.64] | 22.76 [14.43-50.55] | 9.13 [0.40-16.69] |

=== cumulative route counters verified across 5 rounds ===
  same-worker:  sw1(local=16750240 mesh=16750240 tun_tx=0 tun_rx=0 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  cross-worker: sw1(local=0 mesh=5825456 tun_tx=5658705 tun_rx=110000 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0)) | sw2(local=0 mesh=110000 tun_tx=110000 tun_rx=4130242 drops(tenant=0 auth=0 epoch=0 rate=0 lease=0 rx_err=0))
  native:       plain UDP socket (no switch, no tunnel)
```

</details>


---

## Wave 3A D3a (#2891): Per-Sandbox Dataplane Activity Telemetry (`SandboxActivityHandle` vs Mutex Snapshot)

### Environment & Reproduction

- **Commit**: `24aa03035`
- **Command**:
  ```bash
  cargo bench -p rvisor-worker-switch --bench activity_telemetry_bench
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Build Profile**: `bench` (`--release` optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (32 vCPUs), 78 GiB RAM
- **Repetitions**: 3 consecutive trials inside the same invocation (20,000 x 1,500 B UDP frames and 2,000 x 64 KiB GSO frames per trial; 1,000 snapshot reads per trial)

### Summary (3 Trials, Median + Min–Max Spread)

#### 1. Local Forwarding Packet-Path Throughput Under Concurrent Heartbeat Polling

| Registered Sandboxes | Concurrent Heartbeat Mode | 1,500 B UDP Throughput (Median) | 1,500 B UDP Latency (Min–Max) | 64 KiB GSO Throughput (Median) | 64 KiB GSO Latency (Min–Max) |
|---:|---|---:|---|---:|---|
| 100 | Baseline (no poller, inline activity updates) | **4,938.7 kpps** | `202.5 ns/f` (`198.2–277.5`) | **185.86 Gbps** | `2,820.8 ns/f` (`2,522.0–2,845.4`) |
| 100 | Lock-free `SandboxActivityHandle` (tight loop) | **1,816.6 kpps** | `550.5 ns/f` (`446.2–630.1`) | **181.93 Gbps** | `2,881.9 ns/f` (`2,684.8–3,047.7`) |
| 100 | Mutex `Switch::sandbox_activity_snapshot()` | **250.1 kpps** | `3,998.0 ns/f` (`3,137.7–4,655.4`) | **138.20 Gbps** | `3,793.7 ns/f` (`3,723.1–4,250.0`) |
| 1,000 | Baseline (no poller, inline activity updates) | **1,870.3 kpps** | `534.7 ns/f` (`534.3–538.7`) | **174.76 Gbps** | `3,000.0 ns/f` (`2,949.6–3,201.6`) |
| 1,000 | Lock-free `SandboxActivityHandle` (tight loop) | **1,810.7 kpps** | `552.3 ns/f` (`549.1–613.4`) | **208.49 Gbps** | `2,514.7 ns/f` (`2,476.0–3,062.0`) |
| 1,000 | Mutex `Switch::sandbox_activity_snapshot()` | **66.5 kpps** | `15,041.9 ns/f` (`13,782.2–20,488.2`) | **0.78 Gbps** | `671,530.3 ns/f` (`589,754.6–715,848.8`) |

#### 2. Heartbeat Snapshot Read Latency (`3 trials x 1,000 reads`)

| Scale & Load | Lock-Free `Vec<SandboxActivityHandle>` | Mutex `sandbox_activity_snapshot()` | Speedup |
|---|---:|---:|---:|
| 100 sandboxes (quiet) | **0.07 us/read** (`0.07–0.07`) | `0.88 us/read` (`0.86–0.89`) | **12.5x** |
| 100 sandboxes (active forwarding) | **0.08 us/read** (`0.07–0.08`) | `1.40 us/read` (`1.30–1.41`) | **18.2x** |
| 1,000 sandboxes (quiet) | **0.66 us/read** (`0.66–0.66`) | `13.41 us/read` (`13.29–13.87`) | **20.2x** |
| 1,000 sandboxes (active forwarding) | **0.67 us/read** (`0.66–0.74`) | `32.60 us/read` (`32.21–34.75`) | **48.9x** |

### Decision Guided by These Numbers

1. **Use lock-free `SandboxActivityHandle` for `rvisor-worker` heartbeats:** Acquiring `Switch::sandbox_activity_handle(job_id)` once on sandbox registration and reading atomics directly avoids taking `Switch::state` on every heartbeat. Even under worst-case tight-loop background polling at 1,000 sandboxes, lock-free handles sustain **1,810.7 kpps** (96.8% of baseline) and **208.49 Gbps** GSO, whereas polling `sandbox_activity_snapshot()` under the dataplane mutex collapses throughput by **27x** on 1,500 B UDP (`66.5 kpps`) and **224x** on 64 KiB GSO (`0.78 Gbps`), and reads **48.9x slower** (`32.60 us` vs `0.67 us`).
2. **Guard monotonic `last_active_ms` updates with a relaxed load check:** Checking `last_active_ms.load(Relaxed) < now_ms` before `fetch_max(now_ms, Relaxed)` avoids redundant atomic RMW writes for multiple packets arriving within the same millisecond while remaining sound across concurrent dataplane and `deliver_egress_return` threads.

### What Was Not Measured Here

- Multi-socket NUMA systems and arm64 Linux cache-coherency behavior (128-byte cache lines).
- Full `rvisor-worker` RPC heartbeat serialization overhead (measures switch dataplane + activity read boundary only).

### Raw Output

```text
=== rvisor-worker-switch Activity Telemetry & Contention Benchmark ===

--- Bench 1: Local Forwarding Packet-Path Throughput & Latency (3 trials) ---
  [ 100 sb] baseline (no poller)         (bg polls: 0)
    1500B UDP (20k):    202.5 ns/frame [198.2..277.5] |  4938.7 kpps [3603.6..5046.6]
    64KiB GSO (2k):    2820.8 ns/frame [2522.0..2845.4] |  185.86 Gbps [184.26..207.89]
  [ 100 sb] concurrent lock-free handles (bg polls: 472726)
    1500B UDP (20k):    550.5 ns/frame [446.2..630.1] |  1816.6 kpps [1587.0..2241.3]
    64KiB GSO (2k):    2881.9 ns/frame [2684.8..3047.7] |  181.93 Gbps [172.03..195.28]
  [ 100 sb] concurrent mutex snapshot    (bg polls: 138933)
    1500B UDP (20k):   3998.0 ns/frame [3137.7..4655.4] |   250.1 kpps [214.8..318.7]
    64KiB GSO (2k):    3793.7 ns/frame [3723.1..4250.0] |  138.20 Gbps [123.36..140.82]
  [1000 sb] baseline (no poller)         (bg polls: 0)
    1500B UDP (20k):    534.7 ns/frame [534.3..538.7] |  1870.3 kpps [1856.3..1871.7]
    64KiB GSO (2k):    3000.0 ns/frame [2949.6..3201.6] |  174.76 Gbps [163.76..177.75]
  [1000 sb] concurrent lock-free handles (bg polls: 68347)
    1500B UDP (20k):    552.3 ns/frame [549.1..613.4] |  1810.7 kpps [1630.2..1821.2]
    64KiB GSO (2k):    2514.7 ns/frame [2476.0..3062.0] |  208.49 Gbps [171.22..211.75]
  [1000 sb] concurrent mutex snapshot    (bg polls: 156883)
    1500B UDP (20k):  15041.9 ns/frame [13782.2..20488.2] |    66.5 kpps [48.8..72.6]
    64KiB GSO (2k):   671530.3 ns/frame [589754.6..715848.8] |    0.78 Gbps [0.73..0.89]

--- Bench 2: Heartbeat Snapshot Read Latency (3 trials x 1,000 reads) ---
  [ 100 sb | quiet ] lock-free handles:   0.07 us/read [0.07..0.07] | mutex snapshot:   0.88 us/read [0.86..0.89] (speedup: 12.5x, fwd: 0)
  [ 100 sb | active] lock-free handles:   0.08 us/read [0.07..0.08] | mutex snapshot:   1.40 us/read [1.30..1.41] (speedup: 18.2x, fwd: 1408)
  [1000 sb | quiet ] lock-free handles:   0.66 us/read [0.66..0.66] | mutex snapshot:  13.41 us/read [13.29..13.87] (speedup: 20.2x, fwd: 0)
  [1000 sb | active] lock-free handles:   0.67 us/read [0.66..0.74] | mutex snapshot:  32.60 us/read [32.21..34.75] (speedup: 48.9x, fwd: 7584)
```

---

## Wave 3A D5 (#2896): Secrets Injection & Switch-Hosted MITM Egress Proxy — Option A vs Option B

### Environment & Reproduction

- **Commit**: `bdb2cb00f`
- **Command**:
  ```bash
  cargo bench -p rvisor-worker-switch --bench secrets_mitm_ab_bench
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Build Profile**: `bench` (`--release` optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (32 vCPUs), 78 GiB RAM
- **Repetitions**: 3 consecutive trials inside the same invocation (200 spawns / 200 HTTPS requests / 1,000-sandbox scale per trial)

### Summary (3 Trials, Median + Min–Max Spread)

#### 1. Per-Sandbox Spawn Setup Latency (`3 trials x 200 sandboxes`)

| Path | Median p50 | Min–Max p50 | p99 | Mean | Throughput |
|---|---:|---:|---:|---:|---:|
| Option A (always-on SVID fetch + switch MITM admin RPC) | **758.2 us** | `757.9–774.2 us` | `1,007.0 us` | `770.5 us` | `1,297.6/s` |
| Option B (no secrets: no-op) | **0.0 us** | `0.0–0.0 us` | `0.0 us` | `0.0 us` | — |
| Option B (`env_secrets`: sealed AEAD unseal + JSON) | **0.5 us** | `0.5–0.5 us` | `0.8 us` | `0.5 us` | `1,957,291.9/s` |
| Option B (`egress_secrets`: opt-in MITM admin RPC + ephemeral CA) | **152.4 us** | `150.8–159.1 us` | `300.4 us` | `159.2 us` | `6,277.2/s` |

- **Fleet-weighted spawn overhead (70% no-secret / 20% `env_secrets` / 10% `egress_secrets`):** Option A = **770.5 us/sandbox** vs Option B = **16.0 us/sandbox** (**48.11x reduction**).

#### 2. HTTPS Egress Request Latency & Throughput (`3 trials x 200 reqs`, loopback TLS 1.3)

| Path | Median p50 | Min–Max p50 | p99 | Mean | Throughput |
|---|---:|---:|---:|---:|---:|
| Direct TLS (warm keep-alive) | **150.0 us** | `149.3–151.4 us` | `244.2 us` | `152.9 us` | `6,533.2/s` |
| Direct TLS (fresh TCP+TLS) | **592.1 us** | `585.2–597.6 us` | `802.7 us` | `600.3 us` | `1,664.8/s` |
| Switch blind passthrough (warm keep-alive) | **262.4 us** | `261.8–274.7 us` | `360.4 us` | `269.9 us` | `3,703.0/s` |
| Switch blind passthrough (fresh CONNECT+TLS) | **1,104.6 us** | `1,100.5–1,109.9 us` | `1,353.0 us` | `1,115.3 us` | `896.4/s` |
| MITM header-only (warm keep-alive) | **300.4 us** | `299.0–303.4 us` | `422.1 us` | `308.7 us` | `3,237.4/s` |
| MITM header-only (fresh CONNECT, warm leaf) | **1,286.9 us** | `1,277.2–1,289.6 us` | `1,539.1 us` | `1,300.5 us` | `768.7/s` |
| MITM header-only (fresh CONNECT, cold leaf) | **1,507.3 us** | `1,462.5–1,513.0 us` | `1,761.8 us` | `1,521.8 us` | `656.7/s` |
| MITM header + 4 KiB body (warm keep-alive) | **334.0 us** | `333.6–342.5 us` | `471.1 us` | `342.9 us` | `2,915.1/s` |
| MITM header + 4 KiB body (fresh CONNECT+TLS) | **1,321.3 us** | `1,320.5–1,337.7 us` | `1,577.4 us` | `1,340.0 us` | `746.1/s` |

#### 3. 1,000-Sandbox Registration Scale & Memory (`3 trials`, 10% `egress_secrets` adoption)

| Strategy | Median Total | Min–Max | RSS Delta |
|---|---:|---:|---:|
| Option A (1,000 ephemeral CAs registered) | **156.52 ms** | `154.83–159.62 ms` | `+1,748 KiB` |
| Option B (100 CAs + 200 AEAD + 700 no-ops) | **15.93 ms** | `15.75–16.04 ms` | `0 KiB` |

- **1,000-sandbox registration speedup:** **9.83x** (Option B vs Option A), with spread (`< 5 ms` / `< 0.3 ms`) far narrower than the `140.6 ms` gap.

### Decision Guided by These Numbers

**Adopt Option B** (sealed `env_secrets` carried in `SpawnItem` + opt-in switch-hosted MITM via `EgressProxyAdminClient` only when `egress_secrets` are configured):

1. **Zero tax on the ~90% of sandboxes without `egress_secrets`:** Option A imposes `758.2 us` p50 spawn overhead per sandbox (including SVID/secret fetch + ECDSA P-256 CA minting) plus **+112.4 us (+74.9%)** warm keep-alive and **+512.5 us (+86.6%)** fresh-connection HTTPS latency even for blind-passthrough traffic that needs no secret substitution.
2. **Negligible cost for `env_secrets`:** Unsealing AEAD-encrypted `env_secrets` from `SpawnItem` takes **0.5 us p50** (zero extra network RTT, zero ephemeral CA, zero proxy hop).
3. **Clean opt-in isolation for `egress_secrets`:** Sandboxes that configure `egress_secrets` register on-demand over the switch's `0o600` Unix admin socket in **152.4 us p50**, inject real credentials only on allowlisted hosts (`300.4 us` warm keep-alive header-only, `334.0 us` warm header + 4 KiB body), and pay zero overhead for other sandboxes on the same worker.

### What Was Not Measured Here

- Cross-host WAN RTT to real external API endpoints (loopback TLS 1.3 isolates switch/proxy CPU and handshake overhead; real WAN RTT amortizes the ~150 us MITM hop further).
- Real control-plane network RTT for Option A's SVID secret fetch (modeled via local loopback HTTP, so real cross-AZ RTT makes Option A slower still).
- arm64 Linux hardware (x86-64 WSL2 Linux only).

### Raw Output

```text
=== Option A vs Option B Secrets & Switch-Hosted MITM Benchmark (#2896) ===
config: trials=3 spawn_n=200 req_n=200 scale_n=1000

--- Bench 1: Per-sandbox spawn setup latency (3 trials x 200 sandboxes) ---
  Option A (always-on SVID + MITM register)    p50=   758.2 us (min= 757.9, max= 774.2)  p99=  1007.0 us  mean=   770.5 us  rate=   1297.6/s
  Option B (no secrets: no-op)                 p50=     0.0 us (min=   0.0, max=   0.0)  p99=     0.0 us  mean=     0.0 us  rate=      inf/s
  Option B (env_secrets: AEAD + JSON)          p50=     0.5 us (min=   0.5, max=   0.5)  p99=     0.8 us  mean=     0.5 us  rate=1957291.9/s
  Option B (egress_secrets: MITM register)     p50=   152.4 us (min= 150.8, max= 159.1)  p99=   300.4 us  mean=   159.2 us  rate=   6277.2/s
  Fleet-weighted spawn overhead (70/20/10 mix): Option A = 770.5 us/sandbox vs Option B = 16.0 us/sandbox (48.11x reduction)

--- Bench 2: HTTPS egress request latency & throughput (3 trials x 200 reqs) ---
  Direct TLS (warm keep-alive)                 p50=   150.0 us (min= 149.3, max= 151.4)  p99=   244.2 us  mean=   152.9 us  rate=   6533.2/s
  Direct TLS (fresh TCP+TLS)                   p50=   592.1 us (min= 585.2, max= 597.6)  p99=   802.7 us  mean=   600.3 us  rate=   1664.8/s
  Switch blind passthrough (warm keep-alive)   p50=   262.4 us (min= 261.8, max= 274.7)  p99=   360.4 us  mean=   269.9 us  rate=   3703.0/s
  Switch blind passthrough (fresh CONNECT+TLS) p50=  1104.6 us (min=1100.5, max=1109.9)  p99=  1353.0 us  mean=  1115.3 us  rate=    896.4/s
  MITM header-only (warm keep-alive)           p50=   300.4 us (min= 299.0, max= 303.4)  p99=   422.1 us  mean=   308.7 us  rate=   3237.4/s
  MITM header-only (fresh CONNECT, warm leaf)  p50=  1286.9 us (min=1277.2, max=1289.6)  p99=  1539.1 us  mean=  1300.5 us  rate=    768.7/s
  MITM header-only (fresh CONNECT, cold leaf)  p50=  1507.3 us (min=1462.5, max=1513.0)  p99=  1761.8 us  mean=  1521.8 us  rate=    656.7/s
  MITM header+4KiB body (warm keep-alive)      p50=   334.0 us (min= 333.6, max= 342.5)  p99=   471.1 us  mean=   342.9 us  rate=   2915.1/s
  MITM header+4KiB body (fresh CONNECT+TLS)    p50=  1321.3 us (min=1320.5, max=1337.7)  p99=  1577.4 us  mean=  1340.0 us  rate=    746.1/s

--- Bench 3: 1000-sandbox registration scale (3 trials, 10% egress_secrets adoption) ---
  Option A (1000 CAs registered):              total=  156.52 ms (min=154.83, max=159.62)  rss_delta_kib=1748
  Option B (100 CAs + 200 AEAD + 700 no-ops):  total=   15.93 ms (min= 15.75, max= 16.04)  rss_delta_kib=0
  1,000-sandbox registration speedup: 9.83x (Option B vs Option A)
```


---

## Wave 4 (#3163): Per-Sandbox External Egress Bandwidth Token-Bucket Throttling (1,000 Sandboxes)

### Environment & Reproduction

- **Commit**: `062eabd7f`
- **Command**:
  ```bash
  cargo bench -p rvisor-worker-switch --bench egress_bandwidth_bench
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Build Profile**: `bench` (`--release` optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (32 vCPUs), 78 GiB RAM
- **Repetitions**: 3 consecutive trials inside the same invocation (`1,000,000` bucket ops/trial; `100,000`–`200,000` x `1,250 B` IPv4 UDP frames across `1,000` registered sandboxes/trial)

### Summary (3 Trials, Median + Min–Max Spread)

#### 1. Pure `EgressBandwidthBucket::try_consume` Across 1,000 Sandboxes

| Mode | Median Latency (Min–Max) | Median Rate (Min–Max) |
|---|---:|---:|
| Uncapped (`EgressBandwidthLimit::UNLIMITED`) | **0.54 ns/op** (`0.54–0.56`) | **1,837.58 Mop/s** (`1,783.37–1,838.19`) |
| Capped (`100 Mbps`, `64 KiB` burst) | **19.61 ns/op** (`19.52–19.66`) | **51.00 Mop/s** (`50.86–51.24`) |

#### 2. Full `Switch` External Egress Dataplane Across 1,000 Sandboxes (`1,250 B` IPv4 UDP Frames)

| Mode | Median Latency (Min–Max) | Median Throughput (Min–Max) | Delivered / Throttled | Accuracy / Delta |
|---|---:|---:|---:|---|
| Mode A: 1,000 uncapped (`UNLIMITED`) | **281.2 ns/f** (`278.9–301.8`) | **3,556.5 kpps** (`3,313.1–3,585.5`) | `100,000 / 0` (`35.56 Gbps` wall) | Baseline |
| Mode B: 1,000 capped 100 Mbps (0 drops) | **295.1 ns/f** (`279.4–295.6`) | **3,388.9 kpps** (`3,382.7–3,578.6`) | `100,000 / 0` (`33.89 Gbps` wall) | **+13.9 ns/frame (+4.94%, 0.953x kpps)** |
| Mode C: 1,000 capped 5 Mbps (active pacing) | **277.9 ns/f** (`265.3–278.0`) | **3,598.9 kpps** (`3,597.7–3,769.8`) | `104,000 / 96,000` (`18.71 Gbps` wall) | **99.52%** (`130.00 MB` vs `130.63 MB` theory) |
| Mode D: Mixed MIG (700 uncapped + 300 capped `1/7` share) | **376.9 ns/f** (`279.0–416.2`) | **2,653.1 kpps** (`2,402.8–3,584.7`) | `171,200 / 28,800` (`22.71 Gbps` wall) | Uncapped: **140,000/140,000 (0 drops)**; Capped: **99.52%** |

### Decision Guided by These Numbers

1. **Lock-free millibit `EgressBandwidthBucket` with uncapped fast path:** Uncapped sandboxes execute a single relaxed atomic load (`0.54 ns/op`), preserving full uncapped switch throughput (`3,556.5 kpps` / `35.56 Gbps` across 1,000 sandboxes) with zero regression.
2. **Negligible capped overhead & exact proportional MIG pacing:** Enforcing caps across all 1,000 sandboxes adds only **+13.9 ns/frame** (`+4.94%`, still `3.39 Mpps`), and actively pacing 1,000 sandboxes or a mixed 700/300 proportional MIG fleet achieves **99.52%** exact byte accuracy (`< 1` frame per-sandbox quantization) with **0 drops** on uncapped neighbors.

### What Was Not Measured Here

- Host kernel TCP/UDP socket stack backpressure and physical NIC transmission queues (measures `rvisor-worker-switch` userspace dataplane + `EgressBandwidthBucket` overhead directly).
- arm64 Linux hardware (x86-64 WSL2 Linux only).

### Raw Output

```text
=== Wave 4 Per-Sandbox Egress Bandwidth Throttling Benchmark (1,000 Sandboxes) ===
--- Bench 1: Pure EgressBandwidthBucket::try_consume across 1000 sandboxes (3 trials x 1000000 ops) ---
  uncapped (UNLIMITED):     0.54 ns/op [ 0.54.. 0.56] | 1837.58 Mop/s [1783.37..1838.19]
  capped (100Mbps/64KiB):  19.61 ns/op [19.52..19.66] |  51.00 Mop/s [50.86..51.24] (passed=1000000, throttled=0)

--- Bench 2: Full Switch External Egress across 1000 sandboxes (3 trials x 100000 x 1250 B frames) ---
  Mode A: 1000 uncapped (UNLIMITED)      281.2 ns/f [ 278.9.. 301.8] |  3556.5 kpps [3313.1..3585.5] | delivered=100000 throttled=0 (35.56 Gbps wall)
  Mode B: 1000 capped 100Mbps (0 drop)   295.1 ns/f [ 279.4.. 295.6] |  3388.9 kpps [3382.7..3578.6] | delivered=100000 throttled=0 (33.89 Gbps wall)
    => capped hot-path overhead vs uncapped: +13.9 ns/frame (+4.94%, kpps ratio: 0.953x)
  Mode C: 1000 capped 5Mbps (paced)      277.9 ns/f [ 265.3.. 278.0] |  3598.9 kpps [3597.7..3769.8] | delivered=104000 throttled=96000 (18.71 Gbps wall)
    => Mode C pacing accuracy: delivered=104000 frames (130000000 B) vs theoretical 130625000 B (99.52%)
  Mode D: Mixed MIG (700 uncap/300 cap)   376.9 ns/f [ 279.0.. 416.2] |  2653.1 kpps [2402.8..3584.7] | delivered=171200 throttled=28800 (22.71 Gbps wall)
    => Mode D mixed fleet: 700 uncapped delivered=140000/140000 (100.00%, 0 drops) | 300 capped=39000000 B vs theoretical 39187500 B (99.52%)
```
