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
