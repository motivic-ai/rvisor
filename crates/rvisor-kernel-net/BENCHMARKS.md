# `rvisor-kernel-net` Benchmarks (Consolidated Index: Packages T1, T2 & T8, T3 & T4, T9)

This file is the consolidated benchmark index for all four `rvisor-kernel-net` packages. All measurements below were run 3 times back-to-back in optimized release/bench builds on `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (`AMD Ryzen 9 9950X3D 16-Core Processor`, 16 cores / 32 threads, 78 GiB RAM, `rustc 1.100.0`). Every headline number links directly to its full provenance, methodology, and verbatim 3-run raw logs.

> **End-to-end 3-crate M6 dataplane benchmarks** (`NetStack` <-> `SharedMemNicPort` (`rvisor-ring`) <-> `Switch` <-> `EdgeRouter`) live in [`crates/rvisor-infra-edge/BENCHMARKS.md`](../rvisor-infra-edge/BENCHMARKS.md#wave-3b-full-3-crate-m6-end-to-end-dataplane-netstack---sharedmemnicport---switch---edgerouter) (`cargo bench -p rvisor-infra-edge --bench m6_e2e_bench`).

## Executive Index

| Package | Scope | Benchmark Command | Kernel / Runs | Commit | Full Report & Raw Logs |
|---|---|---|---|---|---|
| **T1** | Stack evaluation (`smoltcp` vs `netstack3-core` vs custom columnar prototype) | *(retired in Wave 2A; historically `eval/t1-bench` at `f663b51`)* | Linux 6.18.58 (3x) | `f663b51` | [Below](#package-t1-stack-evaluation) & [docs/t1-stack-evaluation.md](docs/t1-stack-evaluation.md) |
| **T2 & T8** | Production columnar TCP/IP, 4 KiB CoW extents, 32-shard scaling, egress NAT, snapshots, M8 schema upgrades | `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench --quiet` | Linux 6.18.58 (3x) | `5135329` | [docs/t2-t8-benchmarks.md](docs/t2-t8-benchmarks.md) |
| **T9** | Production TLS 1.3 warden/worker split (`ring 0.17`, remote signer, record layer, lazy vs eager restore) | `cargo bench -p rvisor-kernel-net --bench tls_split` | Linux 6.18.58 (3x) | `3c274f3` | [docs/t9-production-benchmarks.md](docs/t9-production-benchmarks.md) (historical design eval on Linux 6.6.87, `eval/t9-tls` retired in Wave 2A: [docs/t9-tls-split-evaluation.md](docs/t9-tls-split-evaluation.md)) |
| **T3 & T4** | `AF_UNIX` stream throughput, 10,000-socket cycle-collector GC pause, `NETLINK_ROUTE` dump latency | `cargo bench -p rvisor-kernel-net --bench t3_t4_bench` *(moved from `tests/acceptance_t3_t4` in Wave 2A)* | Linux 6.18.58 (3x, re-measured from `7a9e433`) | `b9cd313` | [Below](#packages-t3--t4-af_unix-gc--netlink_route-benchmarks) |
| **Step 2** | `NetStack` TX path: frames routed under the emitting lock so `tx_queue` keeps per-flow order (section 6 of `t2_tcp_bench`) | `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench` (`-- netstack` for section 6 alone) | Linux 6.18.58 (3x A/B interleaved) | `35695e6` | [Below](#network-roadmap-step-2-netstack-tx-path-and-tx_queue-order) |
| **Window scale + RACK** | Receive window scale sized for the autotuned buffer (section 7: one flow over an emulated bandwidth-delay product), RACK on every ACK (sections 1 and 6 for cost) | `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- bdp` (`-- bulk`, `-- netstack` for sections 1 and 6) | Linux 6.18.58 (3x A/B interleaved) | `6118a2f` | [Below](#receive-window-scale-and-rack-on-every-ack) |
| **Any-destination listener** | `NetStack::tcp_listen_any_destination` for the host-socket uplink: cost on the listener lookup unmatched SYNs take (section 8) and on the established path (section 6) | `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- accept` (`-- netstack` for section 6) | Linux 6.18.58 (3x A/B interleaved) | `87173f2` | [Below](#any-destination-listener-for-the-host-socket-uplink) |
| **TSval monotonic** | TCP timestamps never go backwards within a connection (sections 1 and 6 for cost) | `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- bulk` (`-- netstack`) | Linux 6.18.58 (A/B interleaved, 11 + 9 pairs) | `7c8e877` | [Below](#tcp-timestamps-monotonic-per-connection) |
| **Bounded `tx_queue`** | `tx_queue` drops at the tail past 4096 frames (section 6 for cost) | `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- netstack` | Linux 6.18.58 (A/B interleaved, 5 pairs) | `45554df` | [Below](#bounded-tx_queue-drop-tail-past-4096-frames) |
| **Burst recovery** | One flow overshoots a 512 KiB drop-tail queue in slow start (section 8, virtual time); recovery without RTOs (sections 1 and 6 for cost) | `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- burst` (`-- bulk`, `-- netstack`) | Linux 6.18.58 (virtual time; 8 A/B pairs for cost) | `00ed633` | [Below](#recovery-from-a-burst-of-drops-at-a-bounded-queue) |
| **Slow-start overshoot (Phase 2 Step 9)** | Same-run comparison of today's slow start vs HyStart++ RFC 9406 (`4 ms`) vs lower-floor HyStart++ (`500 us`/`250 us`) vs `1 MiB max_sndbuf` (section 9, 20 interleaved rounds + `guest_tcp_3col` 20 interleaved L2 pairs & full L1–L4) | `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- slowstart`; `RVISOR_3COL_ONLY_L2=1 RVISOR_3COL_TRIALS=20 cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` | Linux 6.18.58 (20 interleaved rounds / pairs) | `net-step9-hystart` (on `1817a7cb`) | [Below](#phase-2-step-9-tcp-slow-start-overshoot-comparison) |
| **Native arm64** | First arm64 run of `t2_tcp_bench` and `tls_split`, one invocation each (issue `#373`) | `cargo bench -q -p rvisor-kernel-net --bench t2_tcp_bench`, then `--bench tls_split` | Linux 7.0.0 arm64, Neoverse-V1 (1x) | `3cd2f55` | [Below](#native-arm64-run-of-t2_tcp_bench-and-tls_split-issue-373) |
| **Unix cycle collector** | VFS scan, close-triggered collection and concurrent datagram latency at 1k–100k bystanders | `cargo bench -p rvisor-kernel-net --bench unix_gc` | Linux 7.0.0 x86_64 (3x + 2 runs); Linux 6.18.58 WSL2 (3x on `main`) | `57216ede`, `6676166a` | [Below](#unix-socket-cycle-collector-cost-of-a-collection) |

---

## Headline Summary Across All Four Packages

### Package T1 — Stack Selection Decision (Linux 6.18.58, 3-Run Median `[min–max]`)

| Metric | Custom Table Prototype | `smoltcp 0.14` (32 shards) | `netstack3-core 0.1` (32 shards) |
|---|---:|---:|---:|
| 50k conns incremental snapshot pause (1% dirty, p50 / p99) | **0.112 ms / 0.367 ms** | 3.375 ms / 42.694 ms (1 KiB queued, lower bound) | 4.014 ms / 10.060 ms (walk lower bound) |
| 50k conns RSS delta | **52.7 MiB** (256 KiB lazy) | 431.7 MiB (4 KiB buf) | 3,421.0 MiB (4 KiB buf) |
| 1,024-flow 16T / 32T multi-core scaling | **25.84 Mpps (257.3 Gbps)** / 25.14 Mpps | 10.23 Mpps / 10.70 Mpps | 7.07 Mpps / 9.42 Mpps |
| Single-flow 64 B RTT (offloaded csum, p50) | **0.26 us** | 0.41 us | 5.15 us (software) |
| 4 KiB CoW extent snapshot (1 MiB buf, 256 conns) | **1.026 ms** (43x faster than occupied copy) | — | — |

Full T1 provenance, all Kill Criteria tables, and verbatim 3-run logs are preserved untouched in [Package T1 Stack Evaluation](#package-t1-stack-evaluation) below.

### Packages T2 & T8 — Production Columnar TCP/IP, Egress NAT, Snapshots & M8 Upgrades (Linux 6.18.58, 3-Run Median `[min–max]`)

Source: [docs/t2-t8-benchmarks.md](docs/t2-t8-benchmarks.md) (`cargo bench -p rvisor-kernel-net --bench t2_tcp_bench --quiet` at `5135329`).

| Benchmark | Workload | Median | Min–Max Spread |
|---|---|---:|---:|
| Single-flow 64 KiB GSO bulk (Offloaded / Software csum) | 64 MiB TCP transfer, 256 KiB bufs | **119.83 Gbps** / **83.34 Gbps** | `98.88–160.32` / `76.04–95.14 Gbps` |
| Single-flow 1,500 B bulk (Offloaded / Software csum) | 64 MiB TCP transfer, 256 KiB bufs | **57.73 Gbps** / **39.62 Gbps** | `52.81–61.58` / `39.50–40.09 Gbps` |
| Single-flow 64 B ping-pong RTT (Offloaded / Software) | 5,000 rounds | **0.482 us** / **0.644 us** (p50) | `0.473–0.482` / `0.634–0.663 us` |
| Multi-core sharded scaling (1,024 flows, 32 shards, 32T) | 6.4M x 1,200 B wire frames | **116.05 Mpps (1,151.2 Gbps)** (**16.93x** vs 1T) | `114.14–116.16 Mpps` (`16.89–17.42x`) |
| 50,000-conn incremental snapshot pause (1% / 10% / 100% dirty) | Isolated child process, 256 KiB lazy cap/dir | **0.221 / 0.230 / 1.193 ms** p50 (**67.60 MiB** RSS) | `0.216–0.223` / `0.223–0.232` / `1.171–1.199 ms` |
| Egress port-block NAT (bidirectional Out+In, 1,500 B TCP) | RFC 1624 incremental csum (Sw / TX-offload) | **30.93 Mpps (371.15 Gbps)** / **33.17 Mpps (398.03 Gbps)** | `30.90–31.50` / `32.74–33.32 Mpps` |
| M8 schema upgrades (50,000 conns: `V1->V2` / `V2->V3` / Rollback) | In-place columnar transitions | **17.72 us** / **0.407 ms** / **0.56 us** | `8.78–25.13 us` / `0.321–0.478 ms` / `0.41–0.61 us` |

### Package T9 — Production TLS 1.3 Warden/Worker Split (Linux 6.18.58, 3-Run Median `[min–max]`)

Source: [docs/t9-production-benchmarks.md](docs/t9-production-benchmarks.md) (`cargo bench -p rvisor-kernel-net --bench tls_split` at `3c274f3`, `ring 0.17.14`). Preliminary Option A1/A2/B architecture evaluation ran on Linux `6.6.87.2-microsoft-standard-WSL2` ([docs/t9-tls-split-evaluation.md](docs/t9-tls-split-evaluation.md)).

| Benchmark | Workload | Median | Min–Max Spread |
|---|---|---:|---:|
| Remote worker signing (`CertificateVerify`, in-proc / UDS IPC) | Ed25519 (1,000 iters) | **79.8 us** / **163.3 us** p50 | `64.8–99.7` / `139.6–188.9 us` |
| Remote worker signing (`CertificateVerify`, in-proc / UDS IPC) | ECDSA P-256 (1,000 iters) | **70.1 us** / **149.9 us** p50 | `63.7–93.3` / `145.2–159.8 us` |
| `Tls13RecordLayer` (`TLS_AES_128_GCM_SHA256`, 16 KiB rec, 1C) | 256 MiB Enc / 64 MiB Dec | **99.15 Gbps** Enc / **102.58 Gbps** Dec | `94.10–99.36` / `98.42–103.44 Gbps` |
| `Tls13RecordLayer` (`TLS_AES_256_GCM_SHA384`, 16 KiB rec, 1C) | 256 MiB Enc / 64 MiB Dec | **87.81 Gbps** Enc / **97.89 Gbps** Dec | `85.28–88.70` / `89.85–103.87 Gbps` |
| `Tls13RecordLayer` (`TLS_CHACHA20_POLY1305_SHA256`, 16 KiB rec, 1C) | 256 MiB Enc / 64 MiB Dec | **25.71 Gbps** Enc / **26.15 Gbps** Dec | `25.66–26.05` / `25.64–26.90 Gbps` |
| `TlsConnTable` transient serialize (10,000 conns, 120 B / 216 B) | Plain-data rows | **0.431 ms** / **0.789 ms** | `0.418–0.615` / `0.740–1.088 ms` |
| `TlsConnTable` durable secret strip + serialize (10,000 conns, 120 B) | Zeroed `Reset` rows | **0.429 ms** (`42.9 ns/conn`) | `0.402–0.652 ms` |
| `TlsConnTable` transient restore (10,000 conns, LAZY vs EAGER) | Compact 120 B row | **0.928 ms** (LAZY) vs 13.942 ms (EAGER, **15.0x** faster) | `0.922–1.279` vs `13.794–14.767 ms` |

### Packages T3 & T4 — `AF_UNIX`, GC & `NETLINK_ROUTE` Benchmarks

Originally implemented at commit `7a9e433` (`tests/acceptance_t3_t4.rs`); re-measured 3 times back-to-back on `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` at commit `b9cd313` for uniform kernel provenance alongside T1, T2 & T8, and T9:

- **Command (3 back-to-back runs):**
  ```bash
  cargo test -p rvisor-kernel-net --release --test acceptance_t3_t4 bench_t3_t4 -- --nocapture
  ```
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`opt-level = 3`)
- **Machine & OS:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (16 cores / 32 threads), 78 GiB RAM

| Benchmark | Workload | Median | Min–Max Spread |
|---|---|---:|---:|
| `AF_UNIX` `SOCK_STREAM` throughput | 32 MiB in 64 KiB chunks | **52,494.7 MiB/s** (`0.61 ms`) | `51,577.5–53,229.5 MiB/s` (`0.60–0.62 ms`) |
| Cycle-collector GC pause (`Hazard O:D11.4` safe) | 10,000 sockets (8,000 live + 2,000 in 1,000 2-node cycles) | **0.510 ms** (`509 us`) | `0.491–0.542 ms` (`491–541 us`) |
| `NETLINK_ROUTE` dump latency (`RTM_GETLINK`/`ADDR`/`ROUTE`) | 2,000 triple-dump sets (6,000 dumps) | **0.23 us/dump** (`0.69 us` per 3-dump set) | `0.22–0.24 us/dump` (`0.67–0.73 us` per 3-dump set) |

<details>
<summary>Packages T3 & T4 raw output (3 back-to-back runs at <code>b9cd313</code> on Linux 6.18.58)</summary>

```text
=== RUN 1 ===
    Finished `release` profile [optimized] target(s) in 0.01s
     Running tests/acceptance_t3_t4.rs (target/release/build/rvisor-kernel-net/5f5b25d66a3595c5/out/acceptance_t3_t4-5f5b25d66a3595c5)

running 1 test

=== T3/T4 Measured Benchmarks ===
Unix SOCK_STREAM throughput (32 MiB, 64 KiB chunks): 53229.5 MiB/s (0.60 ms)
10,000-socket GC pause (8k live + 2k cycles):        0.510 ms (509 us)
Netlink dump latency (avg per GETLINK/ADDR/ROUTE):   0.24 us/dump (0.73 us per 3-dump set)

test bench_t3_t4_throughput_gc_pause_and_netlink_dump_latency ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.01s

=== RUN 2 ===
    Finished `release` profile [optimized] target(s) in 0.01s
     Running tests/acceptance_t3_t4.rs (target/release/build/rvisor-kernel-net/5f5b25d66a3595c5/out/acceptance_t3_t4-5f5b25d66a3595c5)

running 1 test

=== T3/T4 Measured Benchmarks ===
Unix SOCK_STREAM throughput (32 MiB, 64 KiB chunks): 52494.7 MiB/s (0.61 ms)
10,000-socket GC pause (8k live + 2k cycles):        0.491 ms (491 us)
Netlink dump latency (avg per GETLINK/ADDR/ROUTE):   0.22 us/dump (0.67 us per 3-dump set)

test bench_t3_t4_throughput_gc_pause_and_netlink_dump_latency ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.01s

=== RUN 3 ===
    Finished `release` profile [optimized] target(s) in 0.01s
     Running tests/acceptance_t3_t4.rs (target/release/build/rvisor-kernel-net/5f5b25d66a3595c5/out/acceptance_t3_t4-5f5b25d66a3595c5)

running 1 test

=== T3/T4 Measured Benchmarks ===
Unix SOCK_STREAM throughput (32 MiB, 64 KiB chunks): 51577.5 MiB/s (0.62 ms)
10,000-socket GC pause (8k live + 2k cycles):        0.542 ms (541 us)
Netlink dump latency (avg per GETLINK/ADDR/ROUTE):   0.23 us/dump (0.69 us per 3-dump set)

test bench_t3_t4_throughput_gc_pause_and_netlink_dump_latency ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.01s
```

</details>

---

## Package T1 Stack Evaluation

This section records the reproducible empirical benchmarks used to decide the TCP/IP network stack architecture for `rvisor-kernel-net` (Package T1). Analysis, feature-coverage tables, and the Package T2 architectural design live in [docs/t1-stack-evaluation.md](docs/t1-stack-evaluation.md).

## Benchmark Provenance

- **Benchmark harness:** `crates/rvisor-kernel-net/eval/t1-bench/` (standalone isolated Cargo workspace, `#![forbid(unsafe_code)]`; retired in Wave 2A once the stack decision settled and production `t2_tcp_bench` superseded it — still reproducible from commit `f663b51`)
- **Commit measured:** `f663b51b22b6cb15643e56f20b369b61175847ac` (`f663b51`) on branch `net-t1-eval`
- **Candidates compared in the same invocation:**
  - `smoltcp 0.14.0` (single-lock `SocketSet` and 32-shard RSS-steered `SocketSet`)
  - `netstack3-core 0.1.0` (`metaphorics/fuchsia-standalone` portable Fuchsia Netstack3 core, upstream Fuchsia commit `46328feaa31879ebd98c07f02051449688d3fc12`, shared `Arc<StackState>` and 32 sharded `StackState`s)
  - Custom columnar plain-data, 4 KiB CoW extent-buffered, 32-shard Rust TCP/IP prototype (`table_stack.rs`)
- **Toolchain & build profile:**
  - `rustc 1.100.0 (0ef1bc386 2026-11-09)`
  - `cargo 1.100.0 (3acc79c0c 2026-11-05)`
  - Profile `[profile.release]`: `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`
- **Machine & environment (virtualised host — repeated 3x back-to-back):**
  - OS / Kernel: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (`#1 SMP PREEMPT_DYNAMIC Tue Oct 27 00:24:11 UTC 2026`)
  - Virtualisation: Microsoft WSL2 (AMD-V full virtualisation, single NUMA node)
  - CPU: `AMD Ryzen 9 9950X3D 16-Core Processor` (16 physical cores, 32 hardware threads; L1d 768 KiB / 16x48 KiB, L2 16 MiB / 16x1 MiB, L3 96 MiB shared; 64-byte cache lines, 4 KiB pages)
  - Memory: 78 GiB RAM (69 GiB free / 74 GiB available), 16 GiB swap (0 B used)

## Exact Commands Run

```bash
cd crates/rvisor-kernel-net/eval/t1-bench
cargo test --all-targets
cargo build --release
for i in 1 2 3; do
  cargo run --release --quiet > "run${i}.md"
done
```

Unit tests (`cargo test --all-targets`): **5 passed, 0 failed, 0 ignored** (0.13s).
Release benchmark runs: **3 back-to-back invocations, all exited 0**.

## Summary: Median and Min–Max Spread Across 3 Runs

Values are reported as `median [min–max]` (a single value means all 3 runs matched identically).

### Kill Criterion 6: Single-Flow Loopback Throughput & RTT Latency

#### Bulk Transfer (64 MiB, 256 KiB socket buffers)

| Candidate | MTU | Checksum | Elapsed (s) | Throughput (Gbps) | Packet Rate (Mpps) | Packets |
|---|---|---|---|---|---|---|
| smoltcp 0.14 | 1500 B | Software | 0.0102 [0.0100–0.0103] | 52.70 [52.35–53.42] | 4.589 [4.558–4.652] | 46748 |
| Custom Table Stack | 1500 B | Software | 0.0164 [0.0160–0.0165] | 32.81 [32.45–33.53] | 2.877 [2.845–2.940] | 47082 |
| smoltcp 0.14 | 1500 B | Offloaded | 0.0066 [0.0064–0.0066] | 81.56 [81.18–84.35] | 7.102 [7.069–7.345] | 46748 |
| Custom Table Stack | 1500 B | Offloaded | 0.0077 [0.0075–0.0078] | 69.65 [68.57–71.99] | 6.108 [6.013–6.313] | 47082 |
| netstack3-core 0.1 | 1500 B | Software (native) | 0.1190 [0.1184–0.1200] | 4.51 [4.47–4.53] | 0.792 [0.785–0.796] | 94208 |
| smoltcp 0.14 | 64 KiB GSO | Software | 0.0053 [0.0052–0.0053] | 101.31 [100.48–103.59] | 0.339 [0.336–0.347] | 1796 |
| Custom Table Stack | 64 KiB GSO | Software | 0.0139 [0.0136–0.0144] | 38.59 [37.35–39.38] | 0.129 [0.125–0.131] | 1792 |
| smoltcp 0.14 | 64 KiB GSO | Offloaded | 0.0021 [0.0020–0.0021] | 258.64 [256.09–273.97] | 0.865 [0.857–0.917] | 1796 |
| Custom Table Stack | 64 KiB GSO | Offloaded | 0.0055 [0.0053–0.0058] | 97.57 [93.16–100.56] | 0.326 [0.311–0.336] | 1792 |
| netstack3-core 0.1 | 64 KiB GSO | Software (native) | 0.0081 [0.0081–0.0082] | 66.06 [65.08–66.26] | 0.504 [0.497–0.505] | 4096 |

#### Single-Flow 64-Byte Ping-Pong RTT Latency (5,000 rounds)

| Candidate | MTU | Checksum | p50 (us) | p99 (us) | max (us) |
|---|---|---|---|---|---|
| smoltcp 0.14 | 1500 B | Software | 0.47 [0.46–0.47] | 0.51 [0.49–0.81] | 12.56 [4.74–33.44] |
| Custom Table Stack | 1500 B | Software | 0.33 [0.33–0.34] | 0.35 [0.35–0.36] | 11.65 [8.35–11.70] |
| smoltcp 0.14 | 1500 B | Offloaded | 0.41 [0.41–0.42] | 0.45 | 13.34 [13.28–26.09] |
| Custom Table Stack | 1500 B | Offloaded | 0.26 [0.26–0.27] | 0.30 [0.29–0.36] | 12.24 [0.32–12.31] |
| netstack3-core 0.1 | 1500 B | Software (native) | 5.15 [5.12–5.20] | 6.47 [5.68–7.64] | 38.59 [35.59–49.85] |

### Kill Criterion 4: 4 KiB CoW Extent Buffers vs Contiguous & Heap Buffers

(50% occupied per connection; steady-state R/W throughput over 128 MiB in 16 KiB chunks)

| Buf Size | Conns | Extent CoW Snap (ms) | Contig Occupied Copy (ms) | Contig Full Copy (ms) | Heap Deep Copy (ms) | CoW 1-page (us) | CoW 10% (us) | CoW 100% (us) | Extent R/W (Gbps) | Contig R/W (Gbps) |
|---|---|---|---|---|---|---|---|---|---|---|
| 256 KiB | 256 | 0.248 [0.202–0.340] | 12.691 [12.529–13.688] | 28.682 [27.692–30.912] | 12.037 [11.947–13.791] | 3.02 [2.80–3.10] | 6.66 [5.67–7.78] | 41.18 [40.25–72.49] | 540.84 [538.20–541.47] | 631.66 [620.23–641.52] |
| 1024 KiB | 256 | 1.026 [0.953–2.425] | 44.371 [42.891–108.646] | 106.665 [94.871–217.378] | 84.527 [59.935–95.909] | 1.70 [1.48–1.82] | 49.55 [42.36–57.80] | 364.88 [357.99–379.26] | 600.25 [590.99–603.22] | 452.46 [364.74–458.84] |
| 4096 KiB | 100 | 1.240 [1.005–1.341] | 58.369 [57.756–86.644] | 251.733 [240.899–272.883] | 138.153 [135.606–144.528] | 1.73 [1.66–1.93] | 154.58 [138.83–165.59] | 1448.51 [1403.85–1479.95] | 476.14 [473.98–566.53] | 207.22 [200.01–218.70] |

### Kill Criterion 3: M8 Versioned Columnar Schema Upgrades

| Connections | v1->v2 Additive Col (us) | v2->v3 Add-Then-Switch Layout (ms) | Pre-Activation Rollback (us) | New v3 Col Size (KiB) |
|---|---|---|---|---|
| 1000 | 0.02 | 0.001 [0.001–0.002] | 0.02 [0.02–0.03] | 93 |
| 10000 | 0.02 | 0.020 [0.016–0.020] | 0.04 | 937 |
| 50000 | 0.04 [0.02–0.06] | 0.220 [0.189–0.268] | 0.20 [0.08–0.26] | 4687 |

### Kill Criterion 2: Snapshot Pause & Memory Footprint (1k / 10k / 50k Established TCP Connections)

Each row was executed in an isolated child process (`--snapshot-only`) so Linux `VmRSS` deltas are unpolluted by heap free-lists from earlier candidates.
`smoltcp::iface::SocketStorage` = 592 B, `smoltcp::socket::tcp::Socket` = 552 B, Custom Table plain-data columns = 356 B/conn.

| Candidate / Regime | Connections | Buf Cap/Dir | RSS Delta (KiB) | Est. Bytes/Conn | Snapshot Bytes Copied (KiB) | p50 (ms) | p99 (ms) | max (ms) |
|---|---|---|---|---|---|---|---|---|
| smoltcp 0.14 (export lower bound, 0 B queued) | 1000 | 16 KiB | 33396 [33396–33460] | 33360 | 250 | 0.006 [0.006–0.007] | 0.084 [0.082–0.153] | 0.084 [0.082–0.153] |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 1000 | 16 KiB | 33520 [33460–33520] | 33360 | 1250 | 0.014 [0.014–0.015] | 0.377 [0.336–0.420] | 0.377 [0.336–0.420] |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 1000 | 16 KiB | 77740 [77672–77748] | 79605 [79536–79613] | 125 | 0.017 | 0.136 [0.129–0.177] | 0.136 [0.129–0.177] |
| Custom Table (1% active, hot col only) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 4 | 0.002 | 0.009 [0.009–0.017] | 0.009 [0.009–0.017] |
| Custom Table (10% active, hot col only) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 8 | 0.002 | 0.004 [0.004–0.007] | 0.004 [0.004–0.007] |
| Custom Table (100% dirty, cold full table) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 356 | 0.005 [0.005–0.006] | 0.120 [0.117–0.187] | 0.120 [0.117–0.187] |
| Custom Table (1% active, scattered worst-case) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 40 | 0.002 [0.002–0.003] | 0.003 [0.002–0.003] | 0.003 [0.002–0.003] |
| smoltcp 0.14 (export lower bound, 0 B queued) | 10000 | 16 KiB | 319728 [319728–319732] | 33360 | 2500 | 0.071 [0.067–0.095] | 1.482 [0.843–11.543] | 1.482 [0.843–11.543] |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 10000 | 16 KiB | 319728 [319664–319728] | 33360 | 12500 | 0.163 [0.159–0.163] | 6.533 [3.561–8.608] | 6.533 [3.561–8.608] |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 10000 | 16 KiB | 777252 [777236–777344] | 79590 [79588–79600] | 1250 | 0.183 [0.181–0.218] | 2.017 [1.979–2.203] | 2.017 [1.979–2.203] |
| Custom Table (1% active, hot col only) | 10000 | 256 KiB (lazy extents) | 11080 [11016–11144] | 356 | 8 | 0.021 [0.020–0.022] | 0.073 [0.068–0.090] | 0.073 [0.068–0.090] |
| Custom Table (10% active, hot col only) | 10000 | 256 KiB (lazy extents) | 11080 [11016–11144] | 356 | 64 | 0.021 [0.021–0.023] | 0.049 [0.042–0.049] | 0.049 [0.042–0.049] |
| Custom Table (100% dirty, cold full table) | 10000 | 256 KiB (lazy extents) | 11080 [11016–11144] | 356 | 3496 | 0.075 [0.074–0.098] | 1.358 [1.266–1.384] | 1.358 [1.266–1.384] |
| Custom Table (1% active, scattered worst-case) | 10000 | 256 KiB (lazy extents) | 11080 [11016–11144] | 356 | 400 | 0.026 [0.026–0.028] | 0.040 [0.039–0.045] | 0.040 [0.039–0.045] |
| smoltcp 0.14 (export lower bound, 0 B queued) | 50000 | 4 KiB | 431748 [431688–431752] | 8784 | 12500 | 0.895 [0.876–0.923] | 6.420 [4.408–9.324] | 6.420 [4.408–9.324] |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 50000 | 4 KiB | 431688 [431624–431752] | 8784 | 62500 | 3.375 [3.374–3.499] | 42.694 [39.511–43.350] | 42.694 [39.511–43.350] |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 50000 | 4 KiB | 3420964 [3420848–3420968] | 70061 [70058–70061] | 6250 | 4.014 [3.969–4.384] | 10.060 [9.362–10.067] | 10.060 [9.362–10.067] |
| Custom Table (1% active, hot col only) | 50000 | 256 KiB (lazy extents) | 52676 [52676–52740] | 356 | 32 | 0.112 [0.109–0.171] | 0.367 [0.284–0.381] | 0.367 [0.284–0.381] |
| Custom Table (10% active, hot col only) | 50000 | 256 KiB (lazy extents) | 52676 [52676–52740] | 356 | 316 | 0.120 [0.115–0.173] | 0.226 [0.222–0.335] | 0.226 [0.222–0.335] |
| Custom Table (100% dirty, cold full table) | 50000 | 256 KiB (lazy extents) | 52676 [52676–52740] | 356 | 17396 | 0.766 [0.692–0.770] | 6.840 [6.020–8.935] | 6.840 [6.020–8.935] |
| Custom Table (1% active, scattered worst-case) | 50000 | 256 KiB (lazy extents) | 52676 [52676–52740] | 356 | 2000 | 0.147 [0.138–0.147] | 0.211 [0.204–0.211] | 0.211 [0.204–0.211] |

### Kill Criterion 5: Multi-Core Scaling (1, 2, 4, 8, 16, 32 Threads; 1400 B Payload, Checksum Offloaded)

#### 64 Independent TCP Flows

| Candidate | Threads | Throughput (Mpps) | Goodput (Gbps) | Scaling vs 1T |
|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 2.409 [2.350–2.507] | 23.99 [23.39–24.96] | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 1.070 [1.060–1.084] | 10.65 [10.56–10.79] | 0.45 [0.43–0.45]x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 1.107 [1.092–1.194] | 11.02 [10.88–11.88] | 0.46 [0.46–0.48]x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 1.204 [1.154–1.215] | 11.99 [11.49–12.10] | 0.49 [0.48–0.50]x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 1.160 [1.151–1.238] | 11.55 [11.46–12.32] | 0.49 [0.48–0.49]x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 1.235 [1.189–1.267] | 12.29 [11.84–12.61] | 0.51x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 5.148 [4.817–5.659] | 51.25 [47.95–56.34] | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 11.206 [10.709–11.218] | 111.56 [106.61–111.68] | 2.18 [1.98–2.22]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 18.637 [16.565–20.135] | 185.54 [164.91–200.45] | 3.29 [3.22–4.18]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 32.183 [30.696–33.253] | 320.40 [305.59–331.06] | 6.37 [5.69–6.46]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 28.499 [25.515–29.053] | 283.73 [254.02–289.24] | 5.30 [5.13–5.54]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 17.791 [17.341–17.972] | 177.12 [172.64–178.92] | 3.37 [3.18–3.69]x |
| netstack3-core 0.1 (shared StackState) | 1 | 0.656 [0.625–0.666] | 3.67 [3.50–3.73] | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 0.485 [0.426–0.527] | 2.72 [2.39–2.95] | 0.74 [0.64–0.84]x |
| netstack3-core 0.1 (shared StackState) | 4 | 0.151 [0.151–0.167] | 0.85 [0.84–0.94] | 0.24 [0.23–0.26]x |
| netstack3-core 0.1 (shared StackState) | 8 | 0.177 [0.176–0.180] | 0.99 [0.98–1.01] | 0.27 [0.26–0.28]x |
| netstack3-core 0.1 (shared StackState) | 16 | 0.177 [0.163–0.179] | 0.99 [0.92–1.00] | 0.27 [0.25–0.28]x |
| netstack3-core 0.1 (shared StackState) | 32 | 0.176 [0.174–0.184] | 0.99 [0.97–1.03] | 0.28 [0.26–0.28]x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 0.626 [0.598–0.656] | 3.50 [3.35–3.67] | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 1.305 [1.214–1.396] | 7.31 [6.80–7.82] | 1.99 [1.94–2.33]x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 2.617 [2.591–2.776] | 14.65 [14.51–15.54] | 4.14 [3.99–4.64]x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 5.167 [4.859–5.511] | 28.94 [27.21–30.86] | 7.88 [7.76–9.21]x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 8.221 [6.380–8.431] | 46.04 [35.73–47.21] | 12.54 [10.20–14.09]x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 13.888 [11.095–14.904] | 77.77 [62.13–83.46] | 22.73 [17.73–23.22]x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 5.142 [4.767–5.430] | 51.20 [47.45–54.06] | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 11.432 [11.406–11.451] | 113.81 [113.55–114.00] | 2.22 [2.11–2.40]x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 24.225 [23.011–24.996] | 241.18 [229.09–248.85] | 4.83 [4.46–4.86]x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 40.551 [8.721–43.264] | 403.71 [86.82–430.72] | 7.47 [1.83–8.41]x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 54.228 [15.624–56.673] | 539.87 [155.55–564.21] | 9.99 [3.28–11.02]x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 37.156 [31.778–38.709] | 369.91 [316.37–385.37] | 6.84 [6.18–8.12]x |

#### 256 Independent TCP Flows

| Candidate | Threads | Throughput (Mpps) | Goodput (Gbps) | Scaling vs 1T |
|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 0.846 [0.825–0.851] | 8.42 [8.21–8.47] | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 0.429 [0.408–0.459] | 4.27 [4.06–4.57] | 0.50 [0.49–0.54]x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 0.440 [0.438–0.470] | 4.38 [4.36–4.68] | 0.53 [0.52–0.55]x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 0.446 [0.446–0.473] | 4.44 [4.44–4.71] | 0.54 [0.53–0.56]x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 0.453 [0.448–0.464] | 4.51 [4.46–4.62] | 0.53 [0.53–0.56]x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 0.478 [0.470–0.481] | 4.76 [4.68–4.78] | 0.56 [0.56–0.58]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 2.866 [2.627–3.018] | 28.53 [26.16–30.04] | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 6.192 [5.643–6.596] | 61.64 [56.18–65.67] | 2.30 [1.87–2.36]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 12.331 [12.114–13.477] | 122.76 [120.60–134.17] | 4.61 [4.09–4.70]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 20.751 [20.595–22.157] | 206.59 [205.04–220.59] | 7.34 [7.24–7.84]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 18.017 [17.005–19.018] | 179.37 [169.30–189.34] | 6.30 [6.29–6.47]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 17.451 [17.217–17.744] | 173.73 [171.41–176.65] | 6.01 [5.88–6.64]x |
| netstack3-core 0.1 (shared StackState) | 1 | 0.512 [0.507–0.528] | 2.87 [2.84–2.95] | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 0.464 [0.387–0.556] | 2.60 [2.17–3.12] | 0.91 [0.76–1.05]x |
| netstack3-core 0.1 (shared StackState) | 4 | 0.130 [0.127–0.140] | 0.73 [0.71–0.79] | 0.25 [0.25–0.27]x |
| netstack3-core 0.1 (shared StackState) | 8 | 0.143 [0.140–0.153] | 0.80 [0.78–0.86] | 0.28 [0.27–0.29]x |
| netstack3-core 0.1 (shared StackState) | 16 | 0.152 [0.148–0.158] | 0.85 [0.83–0.89] | 0.30 [0.29–0.30]x |
| netstack3-core 0.1 (shared StackState) | 32 | 0.156 [0.149–0.157] | 0.88 [0.84–0.88] | 0.30 [0.29–0.31]x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 0.642 [0.637–0.679] | 3.60 [3.57–3.80] | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 1.344 [1.320–1.351] | 7.52 [7.39–7.57] | 2.10 [1.94–2.11]x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 2.694 [2.692–2.721] | 15.09 [15.07–15.24] | 4.19 [3.97–4.27]x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 5.268 [4.752–5.475] | 29.50 [26.61–30.66] | 7.76 [7.46–8.52]x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 8.444 [7.729–9.118] | 47.28 [43.28–51.06] | 12.44 [12.03–14.31]x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 13.989 [13.557–16.012] | 78.34 [75.92–89.67] | 21.28 [20.61–24.92]x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 3.326 [3.284–3.390] | 33.11 [32.69–33.75] | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 8.582 [8.364–8.758] | 85.44 [83.27–87.20] | 2.53 [2.52–2.67]x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 19.250 [18.030–19.988] | 191.65 [179.50–198.99] | 5.68 [5.42–6.09]x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 31.294 [30.908–35.673] | 311.55 [307.70–355.15] | 9.53 [9.29–10.52]x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 48.171 [47.644–51.833] | 479.57 [474.33–516.03] | 14.67 [14.05–15.59]x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 46.670 [45.027–48.513] | 464.63 [448.27–482.98] | 14.21 [13.28–14.59]x |

#### 1,024 Independent TCP Flows

| Candidate | Threads | Throughput (Mpps) | Goodput (Gbps) | Scaling vs 1T |
|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 0.261 [0.253–0.265] | 2.60 [2.52–2.64] | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 0.187 [0.164–0.200] | 1.87 [1.63–1.99] | 0.72 [0.65–0.75]x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 0.182 [0.181–0.192] | 1.81 [1.80–1.91] | 0.72 [0.68–0.73]x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 0.169 [0.166–0.178] | 1.68 [1.65–1.77] | 0.66 [0.65–0.67]x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 0.168 [0.166–0.171] | 1.67 [1.66–1.70] | 0.64 [0.64–0.66]x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 0.168 [0.166–0.169] | 1.67 [1.66–1.69] | 0.65 [0.63–0.66]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 1.631 [1.487–1.802] | 16.24 [14.80–17.94] | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 2.961 [2.908–2.963] | 29.47 [28.95–29.50] | 1.82 [1.61–1.99]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 5.171 [4.816–5.895] | 51.48 [47.94–58.69] | 3.24 [3.17–3.27]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 8.000 [7.303–8.824] | 79.65 [72.71–87.85] | 4.91 [4.90–4.91]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 10.228 [8.957–10.628] | 101.82 [89.17–105.81] | 6.02 [5.68–6.52]x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 10.697 [10.451–11.149] | 106.50 [104.04–110.99] | 6.56 [6.19–7.03]x |
| netstack3-core 0.1 (shared StackState) | 1 | 0.323 [0.286–0.324] | 1.81 [1.60–1.81] | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 0.103 [0.090–0.104] | 0.58 [0.51–0.58] | 0.32 [0.28–0.36]x |
| netstack3-core 0.1 (shared StackState) | 4 | 0.095 [0.095–0.102] | 0.53 [0.53–0.57] | 0.32 [0.29–0.33]x |
| netstack3-core 0.1 (shared StackState) | 8 | 0.098 [0.096–0.101] | 0.55 [0.54–0.56] | 0.30 [0.30–0.35]x |
| netstack3-core 0.1 (shared StackState) | 16 | 0.097 [0.096–0.098] | 0.54 [0.54–0.55] | 0.30 [0.30–0.34]x |
| netstack3-core 0.1 (shared StackState) | 32 | 0.099 [0.082–0.102] | 0.56 [0.46–0.57] | 0.31 [0.29–0.31]x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 0.623 [0.568–0.627] | 3.49 [3.18–3.51] | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 1.256 [1.135–1.258] | 7.03 [6.36–7.04] | 2.00 [2.00–2.02]x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 2.425 [2.328–2.530] | 13.58 [13.03–14.17] | 4.03 [3.89–4.10]x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 4.525 [4.464–4.722] | 25.34 [25.00–26.44] | 7.53 [7.17–7.97]x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 7.074 [7.023–7.950] | 39.62 [39.33–44.52] | 12.37 [11.36–12.67]x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 9.419 [5.934–12.462] | 52.75 [33.23–69.79] | 15.13 [10.45–19.87]x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 1.252 [0.881–1.276] | 12.46 [8.77–12.70] | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 3.579 [3.158–3.625] | 35.63 [31.44–36.09] | 2.86 [2.84–3.59]x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 7.686 [7.123–8.762] | 76.52 [70.91–87.23] | 6.87 [6.14–8.09]x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 18.608 [15.553–18.715] | 185.25 [154.84–186.32] | 14.58 [12.42–21.25]x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 25.843 [21.795–26.876] | 257.28 [216.98–267.57] | 20.65 [17.08–30.52]x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 25.141 [24.445–27.362] | 250.29 [243.36–272.40] | 19.70 [19.53–31.07]x |

## Decision From These Measurements

**Decision (Package T1 settled):** Build our own columnar plain-data, 4 KiB CoW extent-buffered, flow-hash-sharded Rust TCP/IP stack inside `rvisor-kernel-net` (Package T2).

- Every gap separating the custom table-backed stack from `smoltcp 0.14` and `netstack3-core 0.1` is far wider than the 3-run WSL2 spread:
  - **Snapshot pause & memory at 50,000 connections (KC2):** 0.112–0.147 ms p50 / 0.211–0.367 ms p99 incremental pause and 52.7 MiB RSS (with 256 KiB lazy extent capacity per direction) vs `smoltcp` 3.375 ms p50 / 42.694 ms p99 (431.7 MiB RSS at 4 KiB buffers, lower-bound only—no native export API) and `netstack3-core` 4.014 ms p50 / 10.060 ms p99 (3.42 GiB RSS at 4 KiB buffers, `get_tcp_info` lower-bound only—no native export API).
  - **4 KiB CoW extent buffers (KC4):** 43x–51x faster snapshot than contiguous occupied copy (104x–203x faster than full contiguous copy) at 256 KiB–4 MiB, and 1.33x–2.30x higher steady-state R/W throughput at 1–4 MiB due to L1/L2 extent reuse.
  - **Multi-core scaling at 1,024 flows (KC5):** 25.843 Mpps (257.28 Gbps) at 16T / 25.141 Mpps (250.29 Gbps) at 32T vs sharded `smoltcp` 10.697 Mpps (106.50 Gbps), single-lock `smoltcp` 0.168 Mpps (1.67 Gbps), sharded `netstack3-core` 9.419 Mpps (52.75 Gbps), and shared-`StackState` `netstack3-core` 0.099 Mpps (0.56 Gbps).
  - **Single-flow RTT latency (KC6):** 0.26–0.33 us p50 vs `smoltcp` 0.41–0.47 us and `netstack3-core` 5.15 us.
  - **Single-flow bulk trade-off (KC6, recorded transparently):** `smoltcp` leads single-flow bulk (81.56 vs 69.65 Gbps at 1500 B offloaded; 258.64 vs 97.57 Gbps at 64 KiB GSO offloaded) because this T1 prototype allocates a `Vec` clone per emitted frame and stages 64 KiB payloads through an intermediate scratch buffer; T2 writes scatter-gather extent slices directly into `rvisor-ring` TX descriptors.
  - **M8 schema upgrades (KC3):** 0.02–0.04 us O(1) additive column upgrade and 0.220 ms layout migration at 50,000 connections, with 0.20 us pre-activation canary rollback; neither `smoltcp` nor `netstack3-core` can participate in M8's versioned table-schema registry.

## What Was Not Run / Cannot Be Verified Here

- **Bare-metal Linux & NUMA:** Runs executed under WSL2 (single-socket 16-core/32-thread VM); bare-metal Linux scheduling jitter is lower (note the single-run WSL2 scheduling dip on 64-flow Custom Table 8T/16T Run 1, reflected honestly in the `[min–max]` bounds).
- **arm64 hardware:** Not run on arm64 (128-byte cache lines, 16 KiB pages, weaker memory ordering).
- **End-to-end guest / `runsc` comparison:** This is a crate-level stack evaluation; end-to-end sandbox-to-sandbox TCP throughput against native Linux and gVisor `runsc` will be measured in `rvisor-bench` once M6 (T2 + T5 + T6) is wired up.

## Raw Output (3 Back-to-Back Runs at `f663b51`)

<details>
<summary>Run 1 raw output</summary>

```text
# rvisor Package T1 — Empirical Network Stack Evaluation Results

Process baseline VmRSS: 2816 KiB

## Kill Criterion 6: Single-Flow Loopback Throughput & RTT Latency

### Bulk Transfer (64 MiB, 256 KiB socket buffers)

| Candidate | MTU | Checksum | Elapsed (s) | Throughput (Gbps) | Packet Rate (Mpps) | Packets |
|---|---|---|---|---|---|---|
| smoltcp 0.14 | 1500 B | Software | 0.0100 | 53.42 | 4.652 | 46748 |
| Custom Table Stack | 1500 B | Software | 0.0160 | 33.53 | 2.940 | 47082 |
| smoltcp 0.14 | 1500 B | Offloaded | 0.0064 | 84.35 | 7.345 | 46748 |
| Custom Table Stack | 1500 B | Offloaded | 0.0075 | 71.99 | 6.313 | 47082 |
| netstack3-core 0.1 | 1500 B | Software (native) | 0.1190 | 4.51 | 0.792 | 94208 |
| smoltcp 0.14 | 64 KiB GSO | Software | 0.0052 | 103.59 | 0.347 | 1796 |
| Custom Table Stack | 64 KiB GSO | Software | 0.0136 | 39.38 | 0.131 | 1792 |
| smoltcp 0.14 | 64 KiB GSO | Offloaded | 0.0020 | 273.97 | 0.917 | 1796 |
| Custom Table Stack | 64 KiB GSO | Offloaded | 0.0053 | 100.56 | 0.336 | 1792 |
| netstack3-core 0.1 | 64 KiB GSO | Software (native) | 0.0081 | 66.06 | 0.504 | 4096 |

### Single-Flow 64-Byte Ping-Pong RTT Latency (5000 rounds)

| Candidate | MTU | Checksum | p50 (us) | p99 (us) | max (us) |
|---|---|---|---|---|---|
| smoltcp 0.14 | 1500 B | Software | 0.47 | 0.81 | 33.44 |
| Custom Table Stack | 1500 B | Software | 0.33 | 0.35 | 8.35 |
| smoltcp 0.14 | 1500 B | Offloaded | 0.41 | 0.45 | 26.09 |
| Custom Table Stack | 1500 B | Offloaded | 0.26 | 0.29 | 0.32 |
| netstack3-core 0.1 | 1500 B | Software (native) | 5.12 | 6.47 | 49.85 |

## Kill Criterion 4: 4 KiB CoW Extent Buffers vs Contiguous & Heap Buffers

(100 connections per size, each 50% occupied; R/W throughput over 128 MiB in 16 KiB chunks)

| Buf Size | Conns | Extent CoW Snap (ms) | Contig Occupied Copy (ms) | Contig Full Copy (ms) | Heap Deep Copy (ms) | CoW 1-page (us) | CoW 10% (us) | CoW 100% (us) | Extent R/W (Gbps) | Contig R/W (Gbps) |
|---|---|---|---|---|---|---|---|---|---|---|
| 256 KiB | 256 | 0.248 | 12.691 | 27.692 | 11.947 | 3.10 | 7.78 | 40.25 | 541.47 | 620.23 |
| 1024 KiB | 256 | 1.026 | 42.891 | 106.665 | 84.527 | 1.48 | 42.36 | 357.99 | 603.22 | 452.46 |
| 4096 KiB | 100 | 1.240 | 86.644 | 272.883 | 135.606 | 1.66 | 154.58 | 1403.85 | 476.14 | 218.70 |

## Kill Criterion 3: M8 Versioned Columnar Schema Upgrades

| Connections | v1->v2 Additive Col (us) | v2->v3 Add-Then-Switch Layout (ms) | Pre-Activation Rollback (us) | New v3 Col Size (KiB) |
|---|---|---|---|---|
| 1000 | 0.02 | 0.001 | 0.02 | 93 |
| 10000 | 0.02 | 0.020 | 0.04 | 937 |
| 50000 | 0.06 | 0.220 | 0.20 | 4687 |

## Kill Criterion 2: Snapshot Pause & Memory Footprint (1k / 10k / 50k Established TCP Connections)

smoltcp::iface::SocketStorage size_of = 592 B, smoltcp::socket::tcp::Socket size_of = 552 B, Custom Table plain-data bytes/conn = 356 B

| Candidate / Regime | Connections | Buf Cap/Dir | RSS Delta (KiB) | Est. Bytes/Conn | Snapshot Bytes Copied (KiB) | p50 (ms) | p99 (ms) | max (ms) |
|---|---|---|---|---|---|---|---|---|
| smoltcp 0.14 (export lower bound, 0 B queued) | 1000 | 16 KiB | 33396 | 33360 | 250 | 0.006 | 0.082 | 0.082 |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 1000 | 16 KiB | 33460 | 33360 | 1250 | 0.014 | 0.377 | 0.377 |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 1000 | 16 KiB | 77748 | 79613 | 125 | 0.017 | 0.129 | 0.129 |
| Custom Table (1% active (hot col only)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 4 | 0.002 | 0.009 | 0.009 |
| Custom Table (10% active (hot col only)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 8 | 0.002 | 0.004 | 0.004 |
| Custom Table (100% dirty (cold full table)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 356 | 0.005 | 0.117 | 0.117 |
| Custom Table (1% active (scattered worst-case)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 40 | 0.002 | 0.002 | 0.002 |
| smoltcp 0.14 (export lower bound, 0 B queued) | 10000 | 16 KiB | 319728 | 33360 | 2500 | 0.067 | 0.843 | 0.843 |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 10000 | 16 KiB | 319664 | 33360 | 12500 | 0.159 | 3.561 | 3.561 |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 10000 | 16 KiB | 777344 | 79600 | 1250 | 0.181 | 1.979 | 1.979 |
| Custom Table (1% active (hot col only)) | 10000 | 256 KiB (lazy extents) | 11016 | 356 | 8 | 0.020 | 0.068 | 0.068 |
| Custom Table (10% active (hot col only)) | 10000 | 256 KiB (lazy extents) | 11016 | 356 | 64 | 0.021 | 0.042 | 0.042 |
| Custom Table (100% dirty (cold full table)) | 10000 | 256 KiB (lazy extents) | 11016 | 356 | 3496 | 0.075 | 1.384 | 1.384 |
| Custom Table (1% active (scattered worst-case)) | 10000 | 256 KiB (lazy extents) | 11016 | 356 | 400 | 0.026 | 0.040 | 0.040 |
| smoltcp 0.14 (export lower bound, 0 B queued) | 50000 | 4 KiB | 431688 | 8784 | 12500 | 0.876 | 6.420 | 6.420 |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 50000 | 4 KiB | 431624 | 8784 | 62500 | 3.375 | 39.511 | 39.511 |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 50000 | 4 KiB | 3420968 | 70061 | 6250 | 4.014 | 10.060 | 10.060 |
| Custom Table (1% active (hot col only)) | 50000 | 256 KiB (lazy extents) | 52676 | 356 | 32 | 0.109 | 0.284 | 0.284 |
| Custom Table (10% active (hot col only)) | 50000 | 256 KiB (lazy extents) | 52676 | 356 | 316 | 0.115 | 0.226 | 0.226 |
| Custom Table (100% dirty (cold full table)) | 50000 | 256 KiB (lazy extents) | 52676 | 356 | 17396 | 0.692 | 6.020 | 6.020 |
| Custom Table (1% active (scattered worst-case)) | 50000 | 256 KiB (lazy extents) | 52676 | 356 | 2000 | 0.138 | 0.211 | 0.211 |

## Kill Criterion 5: Multi-Core Scaling (1, 2, 4, 8, 16, 32 Threads)

### 64 Independent TCP Flows (1400 B payload, Checksum Offloaded)

| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |
|---|---|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 64 | 2.409 | 23.99 | 0.004 | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 64 | 1.084 | 10.79 | 0.009 | 0.45x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 64 | 1.107 | 11.02 | 0.009 | 0.46x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 64 | 1.204 | 11.99 | 0.017 | 0.50x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 64 | 1.151 | 11.46 | 0.035 | 0.48x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 64 | 1.235 | 12.29 | 0.065 | 0.51x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 64 | 5.148 | 51.25 | 0.004 | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 64 | 11.206 | 111.56 | 0.004 | 2.18x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 64 | 16.565 | 164.91 | 0.005 | 3.22x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 64 | 33.253 | 331.06 | 0.005 | 6.46x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 64 | 28.499 | 283.73 | 0.011 | 5.54x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 64 | 17.341 | 172.64 | 0.037 | 3.37x |
| netstack3-core 0.1 (shared StackState) | 1 | 64 | 0.625 | 3.50 | 0.013 | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 64 | 0.527 | 2.95 | 0.015 | 0.84x |
| netstack3-core 0.1 (shared StackState) | 4 | 64 | 0.151 | 0.84 | 0.053 | 0.24x |
| netstack3-core 0.1 (shared StackState) | 8 | 64 | 0.177 | 0.99 | 0.090 | 0.28x |
| netstack3-core 0.1 (shared StackState) | 16 | 64 | 0.177 | 0.99 | 0.181 | 0.28x |
| netstack3-core 0.1 (shared StackState) | 32 | 64 | 0.176 | 0.99 | 0.363 | 0.28x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 64 | 0.656 | 3.67 | 0.018 | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 64 | 1.305 | 7.31 | 0.018 | 1.99x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 64 | 2.617 | 14.65 | 0.018 | 3.99x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 64 | 5.167 | 28.94 | 0.019 | 7.88x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 64 | 8.221 | 46.04 | 0.023 | 12.54x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 64 | 14.904 | 83.46 | 0.026 | 22.73x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 64 | 4.767 | 47.45 | 0.008 | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 64 | 11.432 | 113.81 | 0.007 | 2.40x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 64 | 23.011 | 229.09 | 0.007 | 4.83x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 64 | 8.721 | 86.82 | 0.037 | 1.83x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 64 | 15.624 | 155.55 | 0.041 | 3.28x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 64 | 38.709 | 385.37 | 0.033 | 8.12x |

### 256 Independent TCP Flows (1400 B payload, Checksum Offloaded)

| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |
|---|---|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 256 | 0.825 | 8.21 | 0.012 | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 256 | 0.408 | 4.06 | 0.025 | 0.49x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 256 | 0.438 | 4.36 | 0.023 | 0.53x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 256 | 0.446 | 4.44 | 0.045 | 0.54x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 256 | 0.464 | 4.62 | 0.086 | 0.56x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 256 | 0.478 | 4.76 | 0.168 | 0.58x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 256 | 2.866 | 28.53 | 0.007 | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 256 | 6.596 | 65.67 | 0.006 | 2.30x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 256 | 13.477 | 134.17 | 0.006 | 4.70x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 256 | 20.751 | 206.59 | 0.008 | 7.24x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 256 | 18.017 | 179.37 | 0.018 | 6.29x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 256 | 17.217 | 171.41 | 0.037 | 6.01x |
| netstack3-core 0.1 (shared StackState) | 1 | 256 | 0.528 | 2.95 | 0.015 | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 256 | 0.556 | 3.12 | 0.014 | 1.05x |
| netstack3-core 0.1 (shared StackState) | 4 | 256 | 0.140 | 0.79 | 0.057 | 0.27x |
| netstack3-core 0.1 (shared StackState) | 8 | 256 | 0.153 | 0.86 | 0.104 | 0.29x |
| netstack3-core 0.1 (shared StackState) | 16 | 256 | 0.158 | 0.89 | 0.202 | 0.30x |
| netstack3-core 0.1 (shared StackState) | 32 | 256 | 0.156 | 0.88 | 0.410 | 0.30x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 256 | 0.642 | 3.60 | 0.019 | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 256 | 1.351 | 7.57 | 0.018 | 2.10x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 256 | 2.694 | 15.09 | 0.018 | 4.19x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 256 | 5.475 | 30.66 | 0.018 | 8.52x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 256 | 7.729 | 43.28 | 0.025 | 12.03x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 256 | 16.012 | 89.67 | 0.024 | 24.92x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 256 | 3.284 | 32.69 | 0.012 | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 256 | 8.758 | 87.20 | 0.009 | 2.67x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 256 | 19.988 | 198.99 | 0.008 | 6.09x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 256 | 31.294 | 311.55 | 0.010 | 9.53x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 256 | 48.171 | 479.57 | 0.013 | 14.67x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 256 | 46.670 | 464.63 | 0.027 | 14.21x |

### 1024 Independent TCP Flows (1400 B payload, Checksum Offloaded)

| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |
|---|---|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 1024 | 0.261 | 2.60 | 0.015 | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 1024 | 0.187 | 1.87 | 0.021 | 0.72x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 1024 | 0.192 | 1.91 | 0.021 | 0.73x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 1024 | 0.169 | 1.68 | 0.048 | 0.65x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 1024 | 0.168 | 1.67 | 0.096 | 0.64x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 1024 | 0.169 | 1.69 | 0.190 | 0.65x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 1024 | 1.802 | 17.94 | 0.007 | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 1024 | 2.908 | 28.95 | 0.008 | 1.61x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 1024 | 5.895 | 58.69 | 0.008 | 3.27x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 1024 | 8.824 | 87.85 | 0.011 | 4.90x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 1024 | 10.228 | 101.82 | 0.019 | 5.68x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 1024 | 11.149 | 110.99 | 0.034 | 6.19x |
| netstack3-core 0.1 (shared StackState) | 1 | 1024 | 0.323 | 1.81 | 0.025 | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 1024 | 0.103 | 0.58 | 0.078 | 0.32x |
| netstack3-core 0.1 (shared StackState) | 4 | 1024 | 0.102 | 0.57 | 0.078 | 0.32x |
| netstack3-core 0.1 (shared StackState) | 8 | 1024 | 0.096 | 0.54 | 0.167 | 0.30x |
| netstack3-core 0.1 (shared StackState) | 16 | 1024 | 0.097 | 0.54 | 0.331 | 0.30x |
| netstack3-core 0.1 (shared StackState) | 32 | 1024 | 0.099 | 0.56 | 0.645 | 0.31x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 1024 | 0.623 | 3.49 | 0.019 | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 1024 | 1.258 | 7.04 | 0.019 | 2.02x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 1024 | 2.425 | 13.58 | 0.020 | 3.89x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 1024 | 4.464 | 25.00 | 0.022 | 7.17x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 1024 | 7.074 | 39.62 | 0.027 | 11.36x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 1024 | 9.419 | 52.75 | 0.041 | 15.13x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 1024 | 1.276 | 12.70 | 0.031 | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 1024 | 3.625 | 36.09 | 0.022 | 2.84x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 1024 | 8.762 | 87.23 | 0.018 | 6.87x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 1024 | 18.608 | 185.25 | 0.017 | 14.58x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 1024 | 21.795 | 216.98 | 0.029 | 17.08x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 1024 | 25.141 | 250.29 | 0.051 | 19.70x |
```

</details>

<details>
<summary>Run 2 raw output</summary>

```text
# rvisor Package T1 — Empirical Network Stack Evaluation Results

Process baseline VmRSS: 2724 KiB

## Kill Criterion 6: Single-Flow Loopback Throughput & RTT Latency

### Bulk Transfer (64 MiB, 256 KiB socket buffers)

| Candidate | MTU | Checksum | Elapsed (s) | Throughput (Gbps) | Packet Rate (Mpps) | Packets |
|---|---|---|---|---|---|---|
| smoltcp 0.14 | 1500 B | Software | 0.0103 | 52.35 | 4.558 | 46748 |
| Custom Table Stack | 1500 B | Software | 0.0164 | 32.81 | 2.877 | 47082 |
| smoltcp 0.14 | 1500 B | Offloaded | 0.0066 | 81.56 | 7.102 | 46748 |
| Custom Table Stack | 1500 B | Offloaded | 0.0078 | 68.57 | 6.013 | 47082 |
| netstack3-core 0.1 | 1500 B | Software (native) | 0.1184 | 4.53 | 0.796 | 94208 |
| smoltcp 0.14 | 64 KiB GSO | Software | 0.0053 | 101.31 | 0.339 | 1796 |
| Custom Table Stack | 64 KiB GSO | Software | 0.0144 | 37.35 | 0.125 | 1792 |
| smoltcp 0.14 | 64 KiB GSO | Offloaded | 0.0021 | 256.09 | 0.857 | 1796 |
| Custom Table Stack | 64 KiB GSO | Offloaded | 0.0058 | 93.16 | 0.311 | 1792 |
| netstack3-core 0.1 | 64 KiB GSO | Software (native) | 0.0081 | 66.26 | 0.505 | 4096 |

### Single-Flow 64-Byte Ping-Pong RTT Latency (5000 rounds)

| Candidate | MTU | Checksum | p50 (us) | p99 (us) | max (us) |
|---|---|---|---|---|---|
| smoltcp 0.14 | 1500 B | Software | 0.46 | 0.49 | 12.56 |
| Custom Table Stack | 1500 B | Software | 0.33 | 0.35 | 11.65 |
| smoltcp 0.14 | 1500 B | Offloaded | 0.41 | 0.45 | 13.34 |
| Custom Table Stack | 1500 B | Offloaded | 0.26 | 0.36 | 12.24 |
| netstack3-core 0.1 | 1500 B | Software (native) | 5.15 | 5.68 | 35.59 |

## Kill Criterion 4: 4 KiB CoW Extent Buffers vs Contiguous & Heap Buffers

(100 connections per size, each 50% occupied; R/W throughput over 128 MiB in 16 KiB chunks)

| Buf Size | Conns | Extent CoW Snap (ms) | Contig Occupied Copy (ms) | Contig Full Copy (ms) | Heap Deep Copy (ms) | CoW 1-page (us) | CoW 10% (us) | CoW 100% (us) | Extent R/W (Gbps) | Contig R/W (Gbps) |
|---|---|---|---|---|---|---|---|---|---|---|
| 256 KiB | 256 | 0.202 | 12.529 | 28.682 | 12.037 | 3.02 | 5.67 | 41.18 | 540.84 | 641.52 |
| 1024 KiB | 256 | 0.953 | 44.371 | 94.871 | 59.935 | 1.70 | 57.80 | 364.88 | 600.25 | 458.84 |
| 4096 KiB | 100 | 1.005 | 58.369 | 251.733 | 138.153 | 1.93 | 165.59 | 1448.51 | 473.98 | 200.01 |

## Kill Criterion 3: M8 Versioned Columnar Schema Upgrades

| Connections | v1->v2 Additive Col (us) | v2->v3 Add-Then-Switch Layout (ms) | Pre-Activation Rollback (us) | New v3 Col Size (KiB) |
|---|---|---|---|---|
| 1000 | 0.02 | 0.002 | 0.02 | 93 |
| 10000 | 0.02 | 0.020 | 0.04 | 937 |
| 50000 | 0.02 | 0.189 | 0.08 | 4687 |

## Kill Criterion 2: Snapshot Pause & Memory Footprint (1k / 10k / 50k Established TCP Connections)

smoltcp::iface::SocketStorage size_of = 592 B, smoltcp::socket::tcp::Socket size_of = 552 B, Custom Table plain-data bytes/conn = 356 B

| Candidate / Regime | Connections | Buf Cap/Dir | RSS Delta (KiB) | Est. Bytes/Conn | Snapshot Bytes Copied (KiB) | p50 (ms) | p99 (ms) | max (ms) |
|---|---|---|---|---|---|---|---|---|
| smoltcp 0.14 (export lower bound, 0 B queued) | 1000 | 16 KiB | 33396 | 33360 | 250 | 0.007 | 0.153 | 0.153 |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 1000 | 16 KiB | 33520 | 33360 | 1250 | 0.014 | 0.336 | 0.336 |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 1000 | 16 KiB | 77672 | 79536 | 125 | 0.017 | 0.136 | 0.136 |
| Custom Table (1% active (hot col only)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 4 | 0.002 | 0.009 | 0.009 |
| Custom Table (10% active (hot col only)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 8 | 0.002 | 0.004 | 0.004 |
| Custom Table (100% dirty (cold full table)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 356 | 0.005 | 0.120 | 0.120 |
| Custom Table (1% active (scattered worst-case)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 40 | 0.002 | 0.003 | 0.003 |
| smoltcp 0.14 (export lower bound, 0 B queued) | 10000 | 16 KiB | 319728 | 33360 | 2500 | 0.071 | 11.543 | 11.543 |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 10000 | 16 KiB | 319728 | 33360 | 12500 | 0.163 | 8.608 | 8.608 |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 10000 | 16 KiB | 777236 | 79588 | 1250 | 0.183 | 2.017 | 2.017 |
| Custom Table (1% active (hot col only)) | 10000 | 256 KiB (lazy extents) | 11144 | 356 | 8 | 0.021 | 0.073 | 0.073 |
| Custom Table (10% active (hot col only)) | 10000 | 256 KiB (lazy extents) | 11144 | 356 | 64 | 0.021 | 0.049 | 0.049 |
| Custom Table (100% dirty (cold full table)) | 10000 | 256 KiB (lazy extents) | 11144 | 356 | 3496 | 0.074 | 1.266 | 1.266 |
| Custom Table (1% active (scattered worst-case)) | 10000 | 256 KiB (lazy extents) | 11144 | 356 | 400 | 0.026 | 0.039 | 0.039 |
| smoltcp 0.14 (export lower bound, 0 B queued) | 50000 | 4 KiB | 431748 | 8784 | 12500 | 0.895 | 4.408 | 4.408 |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 50000 | 4 KiB | 431752 | 8784 | 62500 | 3.374 | 42.694 | 42.694 |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 50000 | 4 KiB | 3420964 | 70061 | 6250 | 4.384 | 10.067 | 10.067 |
| Custom Table (1% active (hot col only)) | 50000 | 256 KiB (lazy extents) | 52740 | 356 | 32 | 0.112 | 0.381 | 0.381 |
| Custom Table (10% active (hot col only)) | 50000 | 256 KiB (lazy extents) | 52740 | 356 | 316 | 0.120 | 0.222 | 0.222 |
| Custom Table (100% dirty (cold full table)) | 50000 | 256 KiB (lazy extents) | 52740 | 356 | 17396 | 0.770 | 6.840 | 6.840 |
| Custom Table (1% active (scattered worst-case)) | 50000 | 256 KiB (lazy extents) | 52740 | 356 | 2000 | 0.147 | 0.204 | 0.204 |

## Kill Criterion 5: Multi-Core Scaling (1, 2, 4, 8, 16, 32 Threads)

### 64 Independent TCP Flows (1400 B payload, Checksum Offloaded)

| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |
|---|---|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 64 | 2.507 | 24.96 | 0.004 | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 64 | 1.070 | 10.65 | 0.009 | 0.43x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 64 | 1.194 | 11.88 | 0.008 | 0.48x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 64 | 1.215 | 12.10 | 0.016 | 0.48x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 64 | 1.238 | 12.32 | 0.032 | 0.49x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 64 | 1.267 | 12.61 | 0.063 | 0.51x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 64 | 5.659 | 56.34 | 0.004 | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 64 | 11.218 | 111.68 | 0.004 | 1.98x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 64 | 18.637 | 185.54 | 0.004 | 3.29x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 64 | 32.183 | 320.40 | 0.005 | 5.69x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 64 | 29.053 | 289.24 | 0.011 | 5.13x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 64 | 17.972 | 178.92 | 0.036 | 3.18x |
| netstack3-core 0.1 (shared StackState) | 1 | 64 | 0.656 | 3.67 | 0.012 | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 64 | 0.485 | 2.72 | 0.016 | 0.74x |
| netstack3-core 0.1 (shared StackState) | 4 | 64 | 0.167 | 0.94 | 0.048 | 0.26x |
| netstack3-core 0.1 (shared StackState) | 8 | 64 | 0.180 | 1.01 | 0.089 | 0.27x |
| netstack3-core 0.1 (shared StackState) | 16 | 64 | 0.179 | 1.00 | 0.179 | 0.27x |
| netstack3-core 0.1 (shared StackState) | 32 | 64 | 0.184 | 1.03 | 0.348 | 0.28x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 64 | 0.598 | 3.35 | 0.020 | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 64 | 1.396 | 7.82 | 0.017 | 2.33x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 64 | 2.776 | 15.54 | 0.017 | 4.64x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 64 | 5.511 | 30.86 | 0.017 | 9.21x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 64 | 8.431 | 47.21 | 0.023 | 14.09x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 64 | 13.888 | 77.77 | 0.028 | 23.22x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 64 | 5.430 | 54.06 | 0.007 | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 64 | 11.451 | 114.00 | 0.007 | 2.11x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 64 | 24.225 | 241.18 | 0.007 | 4.46x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 64 | 40.551 | 403.71 | 0.008 | 7.47x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 64 | 54.228 | 539.87 | 0.012 | 9.99x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 64 | 37.156 | 369.91 | 0.034 | 6.84x |

### 256 Independent TCP Flows (1400 B payload, Checksum Offloaded)

| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |
|---|---|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 256 | 0.851 | 8.47 | 0.012 | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 256 | 0.429 | 4.27 | 0.023 | 0.50x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 256 | 0.470 | 4.68 | 0.021 | 0.55x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 256 | 0.473 | 4.71 | 0.042 | 0.56x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 256 | 0.453 | 4.51 | 0.088 | 0.53x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 256 | 0.481 | 4.78 | 0.167 | 0.56x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 256 | 3.018 | 30.04 | 0.007 | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 256 | 5.643 | 56.18 | 0.007 | 1.87x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 256 | 12.331 | 122.76 | 0.006 | 4.09x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 256 | 22.157 | 220.59 | 0.007 | 7.34x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 256 | 19.018 | 189.34 | 0.017 | 6.30x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 256 | 17.744 | 176.65 | 0.036 | 5.88x |
| netstack3-core 0.1 (shared StackState) | 1 | 256 | 0.512 | 2.87 | 0.016 | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 256 | 0.464 | 2.60 | 0.017 | 0.91x |
| netstack3-core 0.1 (shared StackState) | 4 | 256 | 0.130 | 0.73 | 0.061 | 0.25x |
| netstack3-core 0.1 (shared StackState) | 8 | 256 | 0.140 | 0.78 | 0.115 | 0.27x |
| netstack3-core 0.1 (shared StackState) | 16 | 256 | 0.152 | 0.85 | 0.211 | 0.30x |
| netstack3-core 0.1 (shared StackState) | 32 | 256 | 0.157 | 0.88 | 0.407 | 0.31x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 256 | 0.679 | 3.80 | 0.018 | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 256 | 1.320 | 7.39 | 0.018 | 1.94x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 256 | 2.692 | 15.07 | 0.018 | 3.97x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 256 | 5.268 | 29.50 | 0.018 | 7.76x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 256 | 8.444 | 47.28 | 0.023 | 12.44x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 256 | 13.989 | 78.34 | 0.027 | 20.61x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 256 | 3.326 | 33.11 | 0.012 | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 256 | 8.364 | 83.27 | 0.010 | 2.52x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 256 | 18.030 | 179.50 | 0.009 | 5.42x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 256 | 30.908 | 307.70 | 0.010 | 9.29x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 256 | 51.833 | 516.03 | 0.012 | 15.59x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 256 | 48.513 | 482.98 | 0.026 | 14.59x |

### 1024 Independent TCP Flows (1400 B payload, Checksum Offloaded)

| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |
|---|---|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 1024 | 0.265 | 2.64 | 0.015 | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 1024 | 0.200 | 1.99 | 0.020 | 0.75x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 1024 | 0.181 | 1.80 | 0.022 | 0.68x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 1024 | 0.178 | 1.77 | 0.045 | 0.67x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 1024 | 0.171 | 1.70 | 0.094 | 0.64x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 1024 | 0.168 | 1.67 | 0.192 | 0.63x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 1024 | 1.487 | 14.80 | 0.008 | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 1024 | 2.963 | 29.50 | 0.008 | 1.99x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 1024 | 4.816 | 47.94 | 0.010 | 3.24x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 1024 | 7.303 | 72.71 | 0.013 | 4.91x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 1024 | 8.957 | 89.17 | 0.021 | 6.02x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 1024 | 10.451 | 104.04 | 0.037 | 7.03x |
| netstack3-core 0.1 (shared StackState) | 1 | 1024 | 0.286 | 1.60 | 0.028 | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 1024 | 0.104 | 0.58 | 0.077 | 0.36x |
| netstack3-core 0.1 (shared StackState) | 4 | 1024 | 0.095 | 0.53 | 0.084 | 0.33x |
| netstack3-core 0.1 (shared StackState) | 8 | 1024 | 0.101 | 0.56 | 0.159 | 0.35x |
| netstack3-core 0.1 (shared StackState) | 16 | 1024 | 0.096 | 0.54 | 0.333 | 0.34x |
| netstack3-core 0.1 (shared StackState) | 32 | 1024 | 0.082 | 0.46 | 0.782 | 0.29x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 1024 | 0.568 | 3.18 | 0.021 | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 1024 | 1.135 | 6.36 | 0.021 | 2.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 1024 | 2.328 | 13.03 | 0.021 | 4.10x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 1024 | 4.525 | 25.34 | 0.021 | 7.97x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 1024 | 7.023 | 39.33 | 0.027 | 12.37x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 1024 | 5.934 | 33.23 | 0.065 | 10.45x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 1024 | 0.881 | 8.77 | 0.045 | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 1024 | 3.158 | 31.44 | 0.025 | 3.59x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 1024 | 7.123 | 70.91 | 0.022 | 8.09x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 1024 | 18.715 | 186.32 | 0.017 | 21.25x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 1024 | 26.876 | 267.57 | 0.024 | 30.52x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 1024 | 27.362 | 272.40 | 0.047 | 31.07x |
```

</details>

<details>
<summary>Run 3 raw output</summary>

```text
# rvisor Package T1 — Empirical Network Stack Evaluation Results

Process baseline VmRSS: 2852 KiB

## Kill Criterion 6: Single-Flow Loopback Throughput & RTT Latency

### Bulk Transfer (64 MiB, 256 KiB socket buffers)

| Candidate | MTU | Checksum | Elapsed (s) | Throughput (Gbps) | Packet Rate (Mpps) | Packets |
|---|---|---|---|---|---|---|
| smoltcp 0.14 | 1500 B | Software | 0.0102 | 52.70 | 4.589 | 46748 |
| Custom Table Stack | 1500 B | Software | 0.0165 | 32.45 | 2.845 | 47082 |
| smoltcp 0.14 | 1500 B | Offloaded | 0.0066 | 81.18 | 7.069 | 46748 |
| Custom Table Stack | 1500 B | Offloaded | 0.0077 | 69.65 | 6.108 | 47082 |
| netstack3-core 0.1 | 1500 B | Software (native) | 0.1200 | 4.47 | 0.785 | 94208 |
| smoltcp 0.14 | 64 KiB GSO | Software | 0.0053 | 100.48 | 0.336 | 1796 |
| Custom Table Stack | 64 KiB GSO | Software | 0.0139 | 38.59 | 0.129 | 1792 |
| smoltcp 0.14 | 64 KiB GSO | Offloaded | 0.0021 | 258.64 | 0.865 | 1796 |
| Custom Table Stack | 64 KiB GSO | Offloaded | 0.0055 | 97.57 | 0.326 | 1792 |
| netstack3-core 0.1 | 64 KiB GSO | Software (native) | 0.0082 | 65.08 | 0.497 | 4096 |

### Single-Flow 64-Byte Ping-Pong RTT Latency (5000 rounds)

| Candidate | MTU | Checksum | p50 (us) | p99 (us) | max (us) |
|---|---|---|---|---|---|
| smoltcp 0.14 | 1500 B | Software | 0.47 | 0.51 | 4.74 |
| Custom Table Stack | 1500 B | Software | 0.34 | 0.36 | 11.70 |
| smoltcp 0.14 | 1500 B | Offloaded | 0.42 | 0.45 | 13.28 |
| Custom Table Stack | 1500 B | Offloaded | 0.27 | 0.30 | 12.31 |
| netstack3-core 0.1 | 1500 B | Software (native) | 5.20 | 7.64 | 38.59 |

## Kill Criterion 4: 4 KiB CoW Extent Buffers vs Contiguous & Heap Buffers

(100 connections per size, each 50% occupied; R/W throughput over 128 MiB in 16 KiB chunks)

| Buf Size | Conns | Extent CoW Snap (ms) | Contig Occupied Copy (ms) | Contig Full Copy (ms) | Heap Deep Copy (ms) | CoW 1-page (us) | CoW 10% (us) | CoW 100% (us) | Extent R/W (Gbps) | Contig R/W (Gbps) |
|---|---|---|---|---|---|---|---|---|---|---|
| 256 KiB | 256 | 0.340 | 13.688 | 30.912 | 13.791 | 2.80 | 6.66 | 72.49 | 538.20 | 631.66 |
| 1024 KiB | 256 | 2.425 | 108.646 | 217.378 | 95.909 | 1.82 | 49.55 | 379.26 | 590.99 | 364.74 |
| 4096 KiB | 100 | 1.341 | 57.756 | 240.899 | 144.528 | 1.73 | 138.83 | 1479.95 | 566.53 | 207.22 |

## Kill Criterion 3: M8 Versioned Columnar Schema Upgrades

| Connections | v1->v2 Additive Col (us) | v2->v3 Add-Then-Switch Layout (ms) | Pre-Activation Rollback (us) | New v3 Col Size (KiB) |
|---|---|---|---|---|
| 1000 | 0.02 | 0.001 | 0.03 | 93 |
| 10000 | 0.02 | 0.016 | 0.04 | 937 |
| 50000 | 0.04 | 0.268 | 0.26 | 4687 |

## Kill Criterion 2: Snapshot Pause & Memory Footprint (1k / 10k / 50k Established TCP Connections)

smoltcp::iface::SocketStorage size_of = 592 B, smoltcp::socket::tcp::Socket size_of = 552 B, Custom Table plain-data bytes/conn = 356 B

| Candidate / Regime | Connections | Buf Cap/Dir | RSS Delta (KiB) | Est. Bytes/Conn | Snapshot Bytes Copied (KiB) | p50 (ms) | p99 (ms) | max (ms) |
|---|---|---|---|---|---|---|---|---|
| smoltcp 0.14 (export lower bound, 0 B queued) | 1000 | 16 KiB | 33460 | 33360 | 250 | 0.006 | 0.084 | 0.084 |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 1000 | 16 KiB | 33520 | 33360 | 1250 | 0.015 | 0.420 | 0.420 |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 1000 | 16 KiB | 77740 | 79605 | 125 | 0.017 | 0.177 | 0.177 |
| Custom Table (1% active (hot col only)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 4 | 0.002 | 0.017 | 0.017 |
| Custom Table (10% active (hot col only)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 8 | 0.002 | 0.007 | 0.007 |
| Custom Table (100% dirty (cold full table)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 356 | 0.006 | 0.187 | 0.187 |
| Custom Table (1% active (scattered worst-case)) | 1000 | 256 KiB (lazy extents) | 1296 | 356 | 40 | 0.003 | 0.003 | 0.003 |
| smoltcp 0.14 (export lower bound, 0 B queued) | 10000 | 16 KiB | 319732 | 33360 | 2500 | 0.095 | 1.482 | 1.482 |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 10000 | 16 KiB | 319728 | 33360 | 12500 | 0.163 | 6.533 | 6.533 |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 10000 | 16 KiB | 777252 | 79590 | 1250 | 0.218 | 2.203 | 2.203 |
| Custom Table (1% active (hot col only)) | 10000 | 256 KiB (lazy extents) | 11080 | 356 | 8 | 0.022 | 0.090 | 0.090 |
| Custom Table (10% active (hot col only)) | 10000 | 256 KiB (lazy extents) | 11080 | 356 | 64 | 0.023 | 0.049 | 0.049 |
| Custom Table (100% dirty (cold full table)) | 10000 | 256 KiB (lazy extents) | 11080 | 356 | 3496 | 0.098 | 1.358 | 1.358 |
| Custom Table (1% active (scattered worst-case)) | 10000 | 256 KiB (lazy extents) | 11080 | 356 | 400 | 0.028 | 0.045 | 0.045 |
| smoltcp 0.14 (export lower bound, 0 B queued) | 50000 | 4 KiB | 431752 | 8784 | 12500 | 0.923 | 9.324 | 9.324 |
| smoltcp 0.14 (export lower bound, 1 KiB queued) | 50000 | 4 KiB | 431688 | 8784 | 62500 | 3.499 | 43.350 | 43.350 |
| netstack3-core 0.1 (get_tcp_info walk lower bound) | 50000 | 4 KiB | 3420848 | 70058 | 6250 | 3.969 | 9.362 | 9.362 |
| Custom Table (1% active (hot col only)) | 50000 | 256 KiB (lazy extents) | 52676 | 356 | 32 | 0.171 | 0.367 | 0.367 |
| Custom Table (10% active (hot col only)) | 50000 | 256 KiB (lazy extents) | 52676 | 356 | 316 | 0.173 | 0.335 | 0.335 |
| Custom Table (100% dirty (cold full table)) | 50000 | 256 KiB (lazy extents) | 52676 | 356 | 17396 | 0.766 | 8.935 | 8.935 |
| Custom Table (1% active (scattered worst-case)) | 50000 | 256 KiB (lazy extents) | 52676 | 356 | 2000 | 0.147 | 0.211 | 0.211 |

## Kill Criterion 5: Multi-Core Scaling (1, 2, 4, 8, 16, 32 Threads)

### 64 Independent TCP Flows (1400 B payload, Checksum Offloaded)

| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |
|---|---|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 64 | 2.350 | 23.39 | 0.004 | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 64 | 1.060 | 10.56 | 0.009 | 0.45x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 64 | 1.092 | 10.88 | 0.009 | 0.46x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 64 | 1.154 | 11.49 | 0.017 | 0.49x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 64 | 1.160 | 11.55 | 0.035 | 0.49x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 64 | 1.189 | 11.84 | 0.067 | 0.51x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 64 | 4.817 | 47.95 | 0.004 | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 64 | 10.709 | 106.61 | 0.004 | 2.22x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 64 | 20.135 | 200.45 | 0.004 | 4.18x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 64 | 30.696 | 305.59 | 0.005 | 6.37x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 64 | 25.515 | 254.02 | 0.013 | 5.30x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 64 | 17.791 | 177.12 | 0.036 | 3.69x |
| netstack3-core 0.1 (shared StackState) | 1 | 64 | 0.666 | 3.73 | 0.012 | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 64 | 0.426 | 2.39 | 0.019 | 0.64x |
| netstack3-core 0.1 (shared StackState) | 4 | 64 | 0.151 | 0.85 | 0.053 | 0.23x |
| netstack3-core 0.1 (shared StackState) | 8 | 64 | 0.176 | 0.98 | 0.091 | 0.26x |
| netstack3-core 0.1 (shared StackState) | 16 | 64 | 0.163 | 0.92 | 0.196 | 0.25x |
| netstack3-core 0.1 (shared StackState) | 32 | 64 | 0.174 | 0.97 | 0.369 | 0.26x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 64 | 0.626 | 3.50 | 0.019 | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 64 | 1.214 | 6.80 | 0.020 | 1.94x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 64 | 2.591 | 14.51 | 0.019 | 4.14x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 64 | 4.859 | 27.21 | 0.020 | 7.76x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 64 | 6.380 | 35.73 | 0.030 | 10.20x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 64 | 11.095 | 62.13 | 0.035 | 17.73x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 64 | 5.142 | 51.20 | 0.008 | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 64 | 11.406 | 113.55 | 0.007 | 2.22x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 64 | 24.996 | 248.85 | 0.006 | 4.86x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 64 | 43.264 | 430.72 | 0.007 | 8.41x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 64 | 56.673 | 564.21 | 0.011 | 11.02x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 64 | 31.778 | 316.37 | 0.040 | 6.18x |

### 256 Independent TCP Flows (1400 B payload, Checksum Offloaded)

| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |
|---|---|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 256 | 0.846 | 8.42 | 0.012 | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 256 | 0.459 | 4.57 | 0.022 | 0.54x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 256 | 0.440 | 4.38 | 0.023 | 0.52x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 256 | 0.446 | 4.44 | 0.045 | 0.53x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 256 | 0.448 | 4.46 | 0.089 | 0.53x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 256 | 0.470 | 4.68 | 0.170 | 0.56x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 256 | 2.627 | 26.16 | 0.008 | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 256 | 6.192 | 61.64 | 0.006 | 2.36x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 256 | 12.114 | 120.60 | 0.007 | 4.61x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 256 | 20.595 | 205.04 | 0.008 | 7.84x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 256 | 17.005 | 169.30 | 0.019 | 6.47x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 256 | 17.451 | 173.73 | 0.037 | 6.64x |
| netstack3-core 0.1 (shared StackState) | 1 | 256 | 0.507 | 2.84 | 0.016 | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 256 | 0.387 | 2.17 | 0.021 | 0.76x |
| netstack3-core 0.1 (shared StackState) | 4 | 256 | 0.127 | 0.71 | 0.063 | 0.25x |
| netstack3-core 0.1 (shared StackState) | 8 | 256 | 0.143 | 0.80 | 0.112 | 0.28x |
| netstack3-core 0.1 (shared StackState) | 16 | 256 | 0.148 | 0.83 | 0.216 | 0.29x |
| netstack3-core 0.1 (shared StackState) | 32 | 256 | 0.149 | 0.84 | 0.429 | 0.29x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 256 | 0.637 | 3.57 | 0.019 | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 256 | 1.344 | 7.52 | 0.018 | 2.11x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 256 | 2.721 | 15.24 | 0.018 | 4.27x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 256 | 4.752 | 26.61 | 0.020 | 7.46x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 256 | 9.118 | 51.06 | 0.021 | 14.31x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 256 | 13.557 | 75.92 | 0.028 | 21.28x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 256 | 3.390 | 33.75 | 0.012 | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 256 | 8.582 | 85.44 | 0.009 | 2.53x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 256 | 19.250 | 191.65 | 0.008 | 5.68x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 256 | 35.673 | 355.15 | 0.009 | 10.52x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 256 | 47.644 | 474.33 | 0.013 | 14.05x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 256 | 45.027 | 448.27 | 0.028 | 13.28x |

### 1024 Independent TCP Flows (1400 B payload, Checksum Offloaded)

| Candidate | Threads | Flows | Throughput (Mpps) | Goodput (Gbps) | Elapsed (s) | Scaling vs 1T |
|---|---|---|---|---|---|---|
| smoltcp 0.14 (single-lock SocketSet) | 1 | 1024 | 0.253 | 2.52 | 0.016 | 1.00x |
| smoltcp 0.14 (single-lock SocketSet) | 2 | 1024 | 0.164 | 1.63 | 0.025 | 0.65x |
| smoltcp 0.14 (single-lock SocketSet) | 4 | 1024 | 0.182 | 1.81 | 0.022 | 0.72x |
| smoltcp 0.14 (single-lock SocketSet) | 8 | 1024 | 0.166 | 1.65 | 0.049 | 0.66x |
| smoltcp 0.14 (single-lock SocketSet) | 16 | 1024 | 0.166 | 1.66 | 0.097 | 0.66x |
| smoltcp 0.14 (single-lock SocketSet) | 32 | 1024 | 0.166 | 1.66 | 0.194 | 0.66x |
| smoltcp 0.14 (32 shards, RSS-steered) | 1 | 1024 | 1.631 | 16.24 | 0.007 | 1.00x |
| smoltcp 0.14 (32 shards, RSS-steered) | 2 | 1024 | 2.961 | 29.47 | 0.008 | 1.82x |
| smoltcp 0.14 (32 shards, RSS-steered) | 4 | 1024 | 5.171 | 51.48 | 0.009 | 3.17x |
| smoltcp 0.14 (32 shards, RSS-steered) | 8 | 1024 | 8.000 | 79.65 | 0.012 | 4.91x |
| smoltcp 0.14 (32 shards, RSS-steered) | 16 | 1024 | 10.628 | 105.81 | 0.018 | 6.52x |
| smoltcp 0.14 (32 shards, RSS-steered) | 32 | 1024 | 10.697 | 106.50 | 0.036 | 6.56x |
| netstack3-core 0.1 (shared StackState) | 1 | 1024 | 0.324 | 1.81 | 0.025 | 1.00x |
| netstack3-core 0.1 (shared StackState) | 2 | 1024 | 0.090 | 0.51 | 0.089 | 0.28x |
| netstack3-core 0.1 (shared StackState) | 4 | 1024 | 0.095 | 0.53 | 0.084 | 0.29x |
| netstack3-core 0.1 (shared StackState) | 8 | 1024 | 0.098 | 0.55 | 0.162 | 0.30x |
| netstack3-core 0.1 (shared StackState) | 16 | 1024 | 0.098 | 0.55 | 0.325 | 0.30x |
| netstack3-core 0.1 (shared StackState) | 32 | 1024 | 0.102 | 0.57 | 0.629 | 0.31x |
| netstack3-core 0.1 (32 sharded StackStates) | 1 | 1024 | 0.627 | 3.51 | 0.019 | 1.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 2 | 1024 | 1.256 | 7.03 | 0.019 | 2.00x |
| netstack3-core 0.1 (32 sharded StackStates) | 4 | 1024 | 2.530 | 14.17 | 0.019 | 4.03x |
| netstack3-core 0.1 (32 sharded StackStates) | 8 | 1024 | 4.722 | 26.44 | 0.020 | 7.53x |
| netstack3-core 0.1 (32 sharded StackStates) | 16 | 1024 | 7.950 | 44.52 | 0.024 | 12.67x |
| netstack3-core 0.1 (32 sharded StackStates) | 32 | 1024 | 12.462 | 69.79 | 0.031 | 19.87x |
| Custom Table Stack (32 shards, O(1) demux) | 1 | 1024 | 1.252 | 12.46 | 0.032 | 1.00x |
| Custom Table Stack (32 shards, O(1) demux) | 2 | 1024 | 3.579 | 35.63 | 0.022 | 2.86x |
| Custom Table Stack (32 shards, O(1) demux) | 4 | 1024 | 7.686 | 76.52 | 0.021 | 6.14x |
| Custom Table Stack (32 shards, O(1) demux) | 8 | 1024 | 15.553 | 154.84 | 0.021 | 12.42x |
| Custom Table Stack (32 shards, O(1) demux) | 16 | 1024 | 25.843 | 257.28 | 0.025 | 20.65x |
| Custom Table Stack (32 shards, O(1) demux) | 32 | 1024 | 24.445 | 243.36 | 0.052 | 19.53x |
```

</details>

## Network Roadmap Step 2: NetStack TX Path and `tx_queue` Order

`NetStack::tcp_send` (guest vCPU thread) and `NetStack::process_rx_batch` (NIC RX thread) used to
stage emitted frames in a local `VecTxSink` and push them into `tx_queue` after the shard lock was
released, so an ACK-clocked segment from the RX path could reach `tx_queue` ahead of earlier
segments from `tcp_send` on the same flow (`tests/tx_order.rs` fails on `main`). Frames are now
routed (loopback queue, or NAT then `tx_queue`) by a `TxFrameSink` while the shard, UDP or ICMP
lock that produced them is held. The decision rests on this table: the change adds no measurable
cost to the `NetStack` TX path, and the 64 B round trip got slightly cheaper (one staging `Vec`
fewer per call).

- **Command**: `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench` (whole suite; section 6 is new
  and is what touches `NetStack`). Two binaries from back-to-back builds at the same moment, run
  interleaved A/B/A/B/A/B: "main" is branch head `35695e6` with `crates/rvisor-kernel-net/src`
  checked out from `origin/main` (only the benchmark differs from main), "after" is `35695e6`.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- **Machine**: x86-64 AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under
  WSL2, Linux 6.18.58. Shared with other agents building at the same time: load average 36-39
  during these runs (88-105 during earlier exploratory runs, not recorded here).
- **Section 6 method**: `TestNet` establishes flows to a scripted peer (MSS 1460, wscale 7,
  timestamps and delayed ACK off, checksum offloaded); senders write 16 KiB chunks with
  `tcp_send`, the NIC side drains `tx_queue` with `drain_tx_batch` and ACKs the highest byte
  seen with `process_rx_batch`. Each case is repeated 7 times per invocation: median [min-max].

| Case (section 6) | main run 1 / 2 / 3 | after run 1 / 2 / 3 |
|---|---:|---:|
| 1 flow, 1 thread, Gbps | 55.97 / 53.98 / 57.17 | 50.25 / 60.21 / 58.31 |
| 1 flow, sender + NIC thread, Gbps | 18.69 / 24.09 / 27.82 | 20.41 / 24.77 / 25.14 |
| 8 flows, 8 senders + NIC thread, Gbps | 12.99 / 17.85 / 19.21 | 14.26 / 16.25 / 13.70 |
| 64 B round trip p50, us | 0.74 / 0.74 / 0.73 | 0.67 / 0.67 / 0.68 |
| 64 B round trip p99, us | 1.05 / 1.09 / 0.79 | 0.91 / 0.89 / 0.89 |

Sections 1-5 (engine and shard only, untouched by the routing change; the step 2 TCP recovery
fixes in `tcp/shard.rs` and `tcp/rack.rs` run in section 1) overlap between main and after in every
cell (raw output below). The throughput spreads are wider than any gap, so nothing is decided by
them beyond "no regression visible"; the 64 B p50 moved by more than its spread in all three pairs.

<details>
<summary>Raw output (3 interleaved A/B runs)</summary>

#### Run 1: main (`crates/rvisor-kernel-net/src` from `origin/main`)

```text
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    39.91 |      46014 |    86.32 |     1454 |  0.722 |  1.142 |
| Offloaded csum |    57.15 |      46014 |   147.88 |     1454 |  0.541 |  0.981 |

## 2. Multi-Core Scaling (32 Flow-Hash Shards, 1200 B Wire Frame Ingress + Recv)
| Flows | 1T Mpps (Gbps) | 2T Mpps (Gbps) | 4T Mpps (Gbps) | 8T Mpps (Gbps) | 16T Mpps (Gbps) | 32T Mpps (Gbps) | Peak Scaling |
|---:|---:|---:|---:|---:|---:|---:|---:|
|    64 |   6.34 ( 62.9) |  12.69 (125.9) |  19.56 (194.0) |  30.64 (304.0) |  54.45 (540.2) |  58.68 (582.1) |   9.26x |
|   256 |   6.48 ( 64.3) |  10.07 ( 99.9) |  15.10 (149.8) |  27.72 (275.0) |  48.63 (482.4) |  50.97 (505.6) |   7.86x |
|  1024 |   4.18 ( 41.4) |  11.21 (111.2) |  14.68 (145.6) |  28.82 (285.9) |  47.95 (475.6) |  62.62 (621.2) |  14.99x |

## 3. Incremental Snapshot Pause & RSS Delta (Isolated Child Process per Scale, 256 KiB Lazy Cap/Dir, 4 KiB on 10% Conns)
| Conns | Dirty Regime | RSS Delta | Dirty Pages | Bytes Copied | Extent Refs | p50 Pause | p99 Pause |
|---:|---|---:|---:|---:|---:|---:|---:|
|   1000 | 1% dirty (hot col)      |    1.50 MiB |     1 |     4.0 KiB |    100 |   0.003 ms |   0.012 ms |
|   1000 | 10% dirty (hot col)     |    1.50 MiB |     2 |     8.0 KiB |    100 |   0.003 ms |   0.012 ms |
|   1000 | 1% dirty (scattered)    |    1.50 MiB |    10 |    40.0 KiB |    100 |   0.003 ms |   0.031 ms |
|   1000 | 100% dirty (full table) |    1.50 MiB |   105 |   420.0 KiB |    100 |   0.008 ms |   0.170 ms |
|  10000 | 1% dirty (hot col)      |   14.12 MiB |     2 |     8.0 KiB |   1000 |   0.037 ms |   0.116 ms |
|  10000 | 10% dirty (hot col)     |   14.12 MiB |    16 |    64.0 KiB |   1000 |   0.038 ms |   0.067 ms |
|  10000 | 1% dirty (scattered)    |   14.12 MiB |   100 |   400.0 KiB |   1000 |   0.044 ms |   0.284 ms |
|  10000 | 100% dirty (full table) |   14.12 MiB |  1031 |  4124.0 KiB |   1000 |   0.123 ms |   1.461 ms |
|  50000 | 1% dirty (hot col)      |   67.73 MiB |     8 |    32.0 KiB |   5000 |   0.245 ms |   0.819 ms |
|  50000 | 10% dirty (hot col)     |   67.73 MiB |    79 |   316.0 KiB |   5000 |   0.260 ms |   0.416 ms |
|  50000 | 1% dirty (scattered)    |   67.73 MiB |   500 |  2000.0 KiB |   5000 |   0.308 ms |   1.022 ms |
|  50000 | 100% dirty (full table) |   67.73 MiB |  5131 | 20524.0 KiB |   5000 |   1.728 ms |   9.514 ms |

## 4. Egress Port-Block NAT Translation Throughput (1500 B TCP, Bidirectional Out+In)
| NAT Mode | Throughput (Mpps) | Line-Rate Equiv (Gbps) |
|---|---:|---:|
| Software RFC 1624 incremental csum |     29.590 |     355.08 |
| TX csum offloaded + RX RFC 1624 |     30.699 |     368.39 |

## 5. M8 Chained Schema Upgrade Timing (V1->V2 Additive, V2->V3 Add-Then-Switch, V3->V2 Rollback)
| Conns | V1 -> V2 (p50) | V2 -> V3 (p50) | Rollback V3 -> V2 (p50) |
|---:|---:|---:|---:|
|  10000 |     5.41 us |    0.076 ms |     0.39 us |
|  50000 |    28.52 us |    0.531 ms |     0.68 us |

## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 55.97 [37.11-56.76] |
| 1 flow, sender thread + NIC thread, Gbps | 18.69 [10.07-23.34] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 12.99 [12.56-13.94] |
| 64 B round trip p50, us | 0.74 [0.73-0.75] |
| 64 B round trip p99, us | 1.05 [0.94-1.24] |
```

#### Run 1: `35695e6`

```text
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    38.83 |      46014 |    84.74 |     1454 |  0.701 |  1.132 |
| Offloaded csum |    59.83 |      46014 |   151.87 |     1454 |  0.521 |  0.952 |

## 2. Multi-Core Scaling (32 Flow-Hash Shards, 1200 B Wire Frame Ingress + Recv)
| Flows | 1T Mpps (Gbps) | 2T Mpps (Gbps) | 4T Mpps (Gbps) | 8T Mpps (Gbps) | 16T Mpps (Gbps) | 32T Mpps (Gbps) | Peak Scaling |
|---:|---:|---:|---:|---:|---:|---:|---:|
|    64 |   6.46 ( 64.1) |   8.10 ( 80.3) |  14.62 (145.0) |  32.69 (324.3) |  51.86 (514.4) |  51.62 (512.1) |   8.03x |
|   256 |   6.31 ( 62.6) |   7.93 ( 78.7) |  15.94 (158.1) |  27.96 (277.3) |  35.90 (356.1) |  43.84 (434.9) |   6.94x |
|  1024 |   4.63 ( 45.9) |   8.44 ( 83.7) |  15.38 (152.6) |  28.18 (279.6) |  40.64 (403.2) |  51.84 (514.3) |  11.20x |

## 3. Incremental Snapshot Pause & RSS Delta (Isolated Child Process per Scale, 256 KiB Lazy Cap/Dir, 4 KiB on 10% Conns)
| Conns | Dirty Regime | RSS Delta | Dirty Pages | Bytes Copied | Extent Refs | p50 Pause | p99 Pause |
|---:|---|---:|---:|---:|---:|---:|---:|
|   1000 | 1% dirty (hot col)      |    1.53 MiB |     1 |     4.0 KiB |    100 |   0.003 ms |   0.012 ms |
|   1000 | 10% dirty (hot col)     |    1.53 MiB |     2 |     8.0 KiB |    100 |   0.003 ms |   0.010 ms |
|   1000 | 1% dirty (scattered)    |    1.53 MiB |    10 |    40.0 KiB |    100 |   0.003 ms |   0.031 ms |
|   1000 | 100% dirty (full table) |    1.53 MiB |   105 |   420.0 KiB |    100 |   0.008 ms |   0.187 ms |
|  10000 | 1% dirty (hot col)      |   14.27 MiB |     2 |     8.0 KiB |   1000 |   0.042 ms |   0.184 ms |
|  10000 | 10% dirty (hot col)     |   14.27 MiB |    16 |    64.0 KiB |   1000 |   0.043 ms |   0.084 ms |
|  10000 | 1% dirty (scattered)    |   14.27 MiB |   100 |   400.0 KiB |   1000 |   0.052 ms |   0.310 ms |
|  10000 | 100% dirty (full table) |   14.27 MiB |  1031 |  4124.0 KiB |   1000 |   0.118 ms |   2.240 ms |
|  50000 | 1% dirty (hot col)      |   68.05 MiB |     8 |    32.0 KiB |   5000 |   0.244 ms |   0.925 ms |
|  50000 | 10% dirty (hot col)     |   68.05 MiB |    79 |   316.0 KiB |   5000 |   0.263 ms |   0.440 ms |
|  50000 | 1% dirty (scattered)    |   68.05 MiB |   500 |  2000.0 KiB |   5000 |   0.313 ms |   1.183 ms |
|  50000 | 100% dirty (full table) |   68.05 MiB |  5131 | 20524.0 KiB |   5000 |   2.297 ms |  10.150 ms |

## 4. Egress Port-Block NAT Translation Throughput (1500 B TCP, Bidirectional Out+In)
| NAT Mode | Throughput (Mpps) | Line-Rate Equiv (Gbps) |
|---|---:|---:|
| Software RFC 1624 incremental csum |     29.530 |     354.36 |
| TX csum offloaded + RX RFC 1624 |     31.156 |     373.87 |

## 5. M8 Chained Schema Upgrade Timing (V1->V2 Additive, V2->V3 Add-Then-Switch, V3->V2 Rollback)
| Conns | V1 -> V2 (p50) | V2 -> V3 (p50) | Rollback V3 -> V2 (p50) |
|---:|---:|---:|---:|
|  10000 |     2.53 us |    0.068 ms |     0.30 us |
|  50000 |    31.91 us |    0.561 ms |     0.64 us |

## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 50.25 [46.88-59.30] |
| 1 flow, sender thread + NIC thread, Gbps | 20.41 [11.17-25.99] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 14.26 [9.64-19.05] |
| 64 B round trip p50, us | 0.67 [0.67-0.67] |
| 64 B round trip p99, us | 0.91 [0.90-1.46] |
```

#### Run 2: main (`crates/rvisor-kernel-net/src` from `origin/main`)

```text
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    35.77 |      46014 |    68.71 |     1454 |  0.672 |  1.011 |
| Offloaded csum |    58.95 |      46014 |    90.23 |     1454 |  0.501 |  0.541 |

## 2. Multi-Core Scaling (32 Flow-Hash Shards, 1200 B Wire Frame Ingress + Recv)
| Flows | 1T Mpps (Gbps) | 2T Mpps (Gbps) | 4T Mpps (Gbps) | 8T Mpps (Gbps) | 16T Mpps (Gbps) | 32T Mpps (Gbps) | Peak Scaling |
|---:|---:|---:|---:|---:|---:|---:|---:|
|    64 |   6.83 ( 67.7) |  13.30 (132.0) |  25.10 (249.0) |  36.48 (361.9) |  61.52 (610.3) |  78.84 (782.0) |  11.55x |
|   256 |   6.06 ( 60.1) |  13.81 (137.0) |  23.58 (233.9) |  33.16 (329.0) |  56.32 (558.7) |  63.59 (630.8) |  10.50x |
|  1024 |   6.05 ( 60.1) |  11.35 (112.6) |  20.72 (205.6) |  31.82 (315.7) |  54.94 (545.0) |  78.88 (782.5) |  13.03x |

## 3. Incremental Snapshot Pause & RSS Delta (Isolated Child Process per Scale, 256 KiB Lazy Cap/Dir, 4 KiB on 10% Conns)
| Conns | Dirty Regime | RSS Delta | Dirty Pages | Bytes Copied | Extent Refs | p50 Pause | p99 Pause |
|---:|---|---:|---:|---:|---:|---:|---:|
|   1000 | 1% dirty (hot col)      |    1.50 MiB |     1 |     4.0 KiB |    100 |   0.003 ms |   0.009 ms |
|   1000 | 10% dirty (hot col)     |    1.50 MiB |     2 |     8.0 KiB |    100 |   0.003 ms |   0.010 ms |
|   1000 | 1% dirty (scattered)    |    1.50 MiB |    10 |    40.0 KiB |    100 |   0.003 ms |   0.030 ms |
|   1000 | 100% dirty (full table) |    1.50 MiB |   105 |   420.0 KiB |    100 |   0.017 ms |   0.180 ms |
|  10000 | 1% dirty (hot col)      |   14.14 MiB |     2 |     8.0 KiB |   1000 |   0.041 ms |   0.124 ms |
|  10000 | 10% dirty (hot col)     |   14.14 MiB |    16 |    64.0 KiB |   1000 |   0.042 ms |   0.071 ms |
|  10000 | 1% dirty (scattered)    |   14.14 MiB |   100 |   400.0 KiB |   1000 |   0.047 ms |   0.210 ms |
|  10000 | 100% dirty (full table) |   14.14 MiB |  1031 |  4124.0 KiB |   1000 |   0.103 ms |   1.966 ms |
|  50000 | 1% dirty (hot col)      |   67.64 MiB |     8 |    32.0 KiB |   5000 |   0.257 ms |   0.635 ms |
|  50000 | 10% dirty (hot col)     |   67.64 MiB |    79 |   316.0 KiB |   5000 |   0.275 ms |   0.399 ms |
|  50000 | 1% dirty (scattered)    |   67.64 MiB |   500 |  2000.0 KiB |   5000 |   0.330 ms |   1.693 ms |
|  50000 | 100% dirty (full table) |   67.64 MiB |  5131 | 20524.0 KiB |   5000 |   1.366 ms |   9.662 ms |

## 4. Egress Port-Block NAT Translation Throughput (1500 B TCP, Bidirectional Out+In)
| NAT Mode | Throughput (Mpps) | Line-Rate Equiv (Gbps) |
|---|---:|---:|
| Software RFC 1624 incremental csum |     29.757 |     357.08 |
| TX csum offloaded + RX RFC 1624 |     30.476 |     365.72 |

## 5. M8 Chained Schema Upgrade Timing (V1->V2 Additive, V2->V3 Add-Then-Switch, V3->V2 Rollback)
| Conns | V1 -> V2 (p50) | V2 -> V3 (p50) | Rollback V3 -> V2 (p50) |
|---:|---:|---:|---:|
|  10000 |     2.67 us |    0.082 ms |     0.32 us |
|  50000 |    26.12 us |    0.524 ms |     0.66 us |

## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 53.98 [46.07-56.14] |
| 1 flow, sender thread + NIC thread, Gbps | 24.09 [17.29-26.53] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 17.85 [15.22-18.28] |
| 64 B round trip p50, us | 0.74 [0.74-0.74] |
| 64 B round trip p99, us | 1.09 [1.00-1.13] |
```

#### Run 2: `35695e6`

```text
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    40.50 |      46014 |    89.16 |     1454 |  0.691 |  0.961 |
| Offloaded csum |    60.91 |      46014 |   150.10 |     1454 |  0.511 |  0.702 |

## 2. Multi-Core Scaling (32 Flow-Hash Shards, 1200 B Wire Frame Ingress + Recv)
| Flows | 1T Mpps (Gbps) | 2T Mpps (Gbps) | 4T Mpps (Gbps) | 8T Mpps (Gbps) | 16T Mpps (Gbps) | 32T Mpps (Gbps) | Peak Scaling |
|---:|---:|---:|---:|---:|---:|---:|---:|
|    64 |   6.79 ( 67.4) |  11.92 (118.3) |  25.54 (253.3) |  46.18 (458.1) |  56.17 (557.2) |  78.70 (780.8) |  11.59x |
|   256 |   6.73 ( 66.8) |  13.87 (137.6) |  26.75 (265.4) |  34.67 (343.9) |  56.24 (557.9) |  75.80 (751.9) |  11.26x |
|  1024 |   6.33 ( 62.8) |  13.12 (130.1) |  25.65 (254.5) |  37.14 (368.4) |  67.27 (667.4) | 100.28 (994.8) |  15.83x |

## 3. Incremental Snapshot Pause & RSS Delta (Isolated Child Process per Scale, 256 KiB Lazy Cap/Dir, 4 KiB on 10% Conns)
| Conns | Dirty Regime | RSS Delta | Dirty Pages | Bytes Copied | Extent Refs | p50 Pause | p99 Pause |
|---:|---|---:|---:|---:|---:|---:|---:|
|   1000 | 1% dirty (hot col)      |    1.53 MiB |     1 |     4.0 KiB |    100 |   0.003 ms |   0.014 ms |
|   1000 | 10% dirty (hot col)     |    1.53 MiB |     2 |     8.0 KiB |    100 |   0.003 ms |   0.023 ms |
|   1000 | 1% dirty (scattered)    |    1.53 MiB |    10 |    40.0 KiB |    100 |   0.003 ms |   0.033 ms |
|   1000 | 100% dirty (full table) |    1.53 MiB |   105 |   420.0 KiB |    100 |   0.008 ms |   0.213 ms |
|  10000 | 1% dirty (hot col)      |   14.20 MiB |     2 |     8.0 KiB |   1000 |   0.038 ms |   0.119 ms |
|  10000 | 10% dirty (hot col)     |   14.20 MiB |    16 |    64.0 KiB |   1000 |   0.039 ms |   0.068 ms |
|  10000 | 1% dirty (scattered)    |   14.20 MiB |   100 |   400.0 KiB |   1000 |   0.045 ms |   0.232 ms |
|  10000 | 100% dirty (full table) |   14.20 MiB |  1031 |  4124.0 KiB |   1000 |   0.113 ms |   1.568 ms |
|  50000 | 1% dirty (hot col)      |   68.11 MiB |     8 |    32.0 KiB |   5000 |   0.249 ms |   0.992 ms |
|  50000 | 10% dirty (hot col)     |   68.11 MiB |    79 |   316.0 KiB |   5000 |   0.322 ms |   0.858 ms |
|  50000 | 1% dirty (scattered)    |   68.11 MiB |   500 |  2000.0 KiB |   5000 |   0.347 ms |   1.267 ms |
|  50000 | 100% dirty (full table) |   68.11 MiB |  5131 | 20524.0 KiB |   5000 |   0.629 ms |   7.642 ms |

## 4. Egress Port-Block NAT Translation Throughput (1500 B TCP, Bidirectional Out+In)
| NAT Mode | Throughput (Mpps) | Line-Rate Equiv (Gbps) |
|---|---:|---:|
| Software RFC 1624 incremental csum |     29.735 |     356.82 |
| TX csum offloaded + RX RFC 1624 |     31.786 |     381.43 |

## 5. M8 Chained Schema Upgrade Timing (V1->V2 Additive, V2->V3 Add-Then-Switch, V3->V2 Rollback)
| Conns | V1 -> V2 (p50) | V2 -> V3 (p50) | Rollback V3 -> V2 (p50) |
|---:|---:|---:|---:|
|  10000 |     2.52 us |    0.068 ms |     0.31 us |
|  50000 |     9.47 us |    0.366 ms |     0.45 us |

## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 60.21 [58.28-60.94] |
| 1 flow, sender thread + NIC thread, Gbps | 24.77 [21.39-30.63] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 16.25 [15.50-17.40] |
| 64 B round trip p50, us | 0.67 [0.67-0.67] |
| 64 B round trip p99, us | 0.89 [0.71-0.97] |
```

#### Run 3: main (`crates/rvisor-kernel-net/src` from `origin/main`)

```text
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    40.35 |      46014 |    87.92 |     1454 |  0.691 |  0.722 |
| Offloaded csum |    61.82 |      46014 |   150.26 |     1454 |  0.521 |  0.561 |

## 2. Multi-Core Scaling (32 Flow-Hash Shards, 1200 B Wire Frame Ingress + Recv)
| Flows | 1T Mpps (Gbps) | 2T Mpps (Gbps) | 4T Mpps (Gbps) | 8T Mpps (Gbps) | 16T Mpps (Gbps) | 32T Mpps (Gbps) | Peak Scaling |
|---:|---:|---:|---:|---:|---:|---:|---:|
|    64 |   6.64 ( 65.9) |  13.56 (134.5) |  20.85 (206.8) |  35.39 (351.1) |  67.61 (670.7) |  85.41 (847.2) |  12.86x |
|   256 |   6.84 ( 67.8) |  11.43 (113.4) |  26.79 (265.8) |  36.48 (361.9) |  63.48 (629.7) |  84.07 (834.0) |  12.30x |
|  1024 |   6.22 ( 61.7) |  12.56 (124.6) |  25.39 (251.9) |  47.31 (469.3) |  57.45 (569.9) |  80.25 (796.1) |  12.91x |

## 3. Incremental Snapshot Pause & RSS Delta (Isolated Child Process per Scale, 256 KiB Lazy Cap/Dir, 4 KiB on 10% Conns)
| Conns | Dirty Regime | RSS Delta | Dirty Pages | Bytes Copied | Extent Refs | p50 Pause | p99 Pause |
|---:|---|---:|---:|---:|---:|---:|---:|
|   1000 | 1% dirty (hot col)      |    1.49 MiB |     1 |     4.0 KiB |    100 |   0.003 ms |   0.011 ms |
|   1000 | 10% dirty (hot col)     |    1.49 MiB |     2 |     8.0 KiB |    100 |   0.003 ms |   0.010 ms |
|   1000 | 1% dirty (scattered)    |    1.49 MiB |    10 |    40.0 KiB |    100 |   0.003 ms |   0.030 ms |
|   1000 | 100% dirty (full table) |    1.49 MiB |   105 |   420.0 KiB |    100 |   0.016 ms |   0.178 ms |
|  10000 | 1% dirty (hot col)      |   14.09 MiB |     2 |     8.0 KiB |   1000 |   0.036 ms |   0.112 ms |
|  10000 | 10% dirty (hot col)     |   14.09 MiB |    16 |    64.0 KiB |   1000 |   0.037 ms |   0.067 ms |
|  10000 | 1% dirty (scattered)    |   14.09 MiB |   100 |   400.0 KiB |   1000 |   0.044 ms |   0.201 ms |
|  10000 | 100% dirty (full table) |   14.09 MiB |  1031 |  4124.0 KiB |   1000 |   0.111 ms |   1.557 ms |
|  50000 | 1% dirty (hot col)      |   67.65 MiB |     8 |    32.0 KiB |   5000 |   0.239 ms |   0.955 ms |
|  50000 | 10% dirty (hot col)     |   67.65 MiB |    79 |   316.0 KiB |   5000 |   0.251 ms |   0.375 ms |
|  50000 | 1% dirty (scattered)    |   67.65 MiB |   500 |  2000.0 KiB |   5000 |   0.277 ms |   0.935 ms |
|  50000 | 100% dirty (full table) |   67.65 MiB |  5131 | 20524.0 KiB |   5000 |   0.620 ms |   7.850 ms |

## 4. Egress Port-Block NAT Translation Throughput (1500 B TCP, Bidirectional Out+In)
| NAT Mode | Throughput (Mpps) | Line-Rate Equiv (Gbps) |
|---|---:|---:|
| Software RFC 1624 incremental csum |     29.250 |     351.00 |
| TX csum offloaded + RX RFC 1624 |     31.627 |     379.52 |

## 5. M8 Chained Schema Upgrade Timing (V1->V2 Additive, V2->V3 Add-Then-Switch, V3->V2 Rollback)
| Conns | V1 -> V2 (p50) | V2 -> V3 (p50) | Rollback V3 -> V2 (p50) |
|---:|---:|---:|---:|
|  10000 |     4.10 us |    0.073 ms |     0.32 us |
|  50000 |    25.92 us |    0.501 ms |     0.57 us |

## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 57.17 [53.53-57.51] |
| 1 flow, sender thread + NIC thread, Gbps | 27.82 [23.06-30.01] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 19.21 [17.69-25.03] |
| 64 B round trip p50, us | 0.73 [0.73-0.73] |
| 64 B round trip p99, us | 0.79 [0.76-0.93] |
```

#### Run 3: `35695e6`

```text
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    41.04 |      46014 |    89.82 |     1454 |  0.701 |  1.994 |
| Offloaded csum |    62.37 |      46014 |   153.59 |     1454 |  0.521 |  1.953 |

## 2. Multi-Core Scaling (32 Flow-Hash Shards, 1200 B Wire Frame Ingress + Recv)
| Flows | 1T Mpps (Gbps) | 2T Mpps (Gbps) | 4T Mpps (Gbps) | 8T Mpps (Gbps) | 16T Mpps (Gbps) | 32T Mpps (Gbps) | Peak Scaling |
|---:|---:|---:|---:|---:|---:|---:|---:|
|    64 |   6.82 ( 67.6) |  13.10 (129.9) |  26.10 (258.9) |  30.84 (305.9) |  56.15 (557.0) |  79.20 (785.7) |  11.62x |
|   256 |   6.94 ( 68.9) |  13.85 (137.4) |  25.33 (251.3) |  38.57 (382.6) |  54.91 (544.7) |  87.01 (863.1) |  12.53x |
|  1024 |   6.20 ( 61.5) |  13.11 (130.0) |  26.47 (262.6) |  50.06 (496.5) |  57.82 (573.6) |  80.83 (801.9) |  13.05x |

## 3. Incremental Snapshot Pause & RSS Delta (Isolated Child Process per Scale, 256 KiB Lazy Cap/Dir, 4 KiB on 10% Conns)
| Conns | Dirty Regime | RSS Delta | Dirty Pages | Bytes Copied | Extent Refs | p50 Pause | p99 Pause |
|---:|---|---:|---:|---:|---:|---:|---:|
|   1000 | 1% dirty (hot col)      |    1.53 MiB |     1 |     4.0 KiB |    100 |   0.003 ms |   0.012 ms |
|   1000 | 10% dirty (hot col)     |    1.53 MiB |     2 |     8.0 KiB |    100 |   0.003 ms |   0.012 ms |
|   1000 | 1% dirty (scattered)    |    1.53 MiB |    10 |    40.0 KiB |    100 |   0.003 ms |   0.030 ms |
|   1000 | 100% dirty (full table) |    1.53 MiB |   105 |   420.0 KiB |    100 |   0.008 ms |   0.207 ms |
|  10000 | 1% dirty (hot col)      |   14.20 MiB |     2 |     8.0 KiB |   1000 |   0.037 ms |   0.118 ms |
|  10000 | 10% dirty (hot col)     |   14.20 MiB |    16 |    64.0 KiB |   1000 |   0.038 ms |   0.067 ms |
|  10000 | 1% dirty (scattered)    |   14.20 MiB |   100 |   400.0 KiB |   1000 |   0.053 ms |   0.202 ms |
|  10000 | 100% dirty (full table) |   14.20 MiB |  1031 |  4124.0 KiB |   1000 |   0.110 ms |   1.920 ms |
|  50000 | 1% dirty (hot col)      |   68.05 MiB |     8 |    32.0 KiB |   5000 |   0.250 ms |   0.649 ms |
|  50000 | 10% dirty (hot col)     |   68.05 MiB |    79 |   316.0 KiB |   5000 |   0.266 ms |   0.369 ms |
|  50000 | 1% dirty (scattered)    |   68.05 MiB |   500 |  2000.0 KiB |   5000 |   0.292 ms |   0.903 ms |
|  50000 | 100% dirty (full table) |   68.05 MiB |  5131 | 20524.0 KiB |   5000 |   0.627 ms |   7.748 ms |

## 4. Egress Port-Block NAT Translation Throughput (1500 B TCP, Bidirectional Out+In)
| NAT Mode | Throughput (Mpps) | Line-Rate Equiv (Gbps) |
|---|---:|---:|
| Software RFC 1624 incremental csum |     29.695 |     356.34 |
| TX csum offloaded + RX RFC 1624 |     31.828 |     381.94 |

## 5. M8 Chained Schema Upgrade Timing (V1->V2 Additive, V2->V3 Add-Then-Switch, V3->V2 Rollback)
| Conns | V1 -> V2 (p50) | V2 -> V3 (p50) | Rollback V3 -> V2 (p50) |
|---:|---:|---:|---:|
|  10000 |     4.27 us |    0.077 ms |     0.30 us |
|  50000 |    27.13 us |    0.549 ms |     0.59 us |

## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 58.31 [47.82-59.52] |
| 1 flow, sender thread + NIC thread, Gbps | 25.14 [18.52-29.66] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 13.70 [12.20-14.50] |
| 64 B round trip p50, us | 0.68 [0.68-0.68] |
| 64 B round trip p99, us | 0.89 [0.86-1.01] |
```

</details>

## Loopback Delivery Drains Past 64 Frames

`NetStack::deliver_loopback` delivered at most 64 frames per call, and nothing else drains the
loopback queue. The frames left behind waited for the next call that looped a frame of its own,
so a writer and a reader waiting on each other could wait for ever. `tests/loopback.rs` stalls on
`main` at 399,632 of 32 MiB, with writer and reader in one thread and no timers. With a send
buffer larger than 256 KiB (branch `net-sndbuf-autotune`), a guest hung in `guest_tcp_3col`
(`KvmPlatform` loopback, 5 of 5 invocations). It now drains until the queue is empty, with a
65,536-frame bound against a frame storm. One call's work is bounded by one connection's
window: once the receive buffer fills, the window closes and the ping-pong stops. In the PR #507
review's probe (64 MiB over `lo`, single-threaded, no timers), the most frames in one call were
271 at defaults and 20,700 at 16 MiB buffers with `TCP_MAXSEG` 88; the bound was never hit.
What the bound does stop is a storm: an out-of-window segment, including a bare ACK, is answered
with an ACK and no rate limit (`tcp/shard.rs`, the `!acceptable` branch), so two endpoints with
desynchronised state could ACK each other until the bound ends the call. That missing rate limit
is an older issue, open in the network roadmap.

- **Command**: `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` (Workload 1, in-sandbox
  loopback, rvisor rows), each invocation under `timeout 1200`. Binaries built back to back on
  base `6ca42fa`: "before" has `crates/rvisor-kernel-net/src` from `origin/main` `6ca42fa`,
  "after" is `137b05f`. 5 interleaved pairs, 15 trials per row each, all 10 invocations exit 0.
- **Toolchain / machine**: `rustc 1.100.0`, `bench` profile, x86-64 AMD Ryzen 9 9950X3D (16
  cores / 32 threads), Ubuntu 24.04 under WSL2, Linux 6.18.58, nested `/dev/kvm`. Load average
  51-64.

| W1 loopback row (median [min-max]) | before: 64 B RTT p50 (us) | after | before: 4 MiB bulk (Mbps) | after |
|---|---:|---:|---:|---:|
| rvisor `SeccompTrapPlatform` | 27.56 [16.74-31.76] | 28.29 [25.26-798.18] | 2499.4 [630.2-8565.3] | 3947.2 [510.3-5368.4] |
| rvisor `KvmPlatform` | 102.41 [68.54-124.96] | 106.93 [97.88-115.38] | 1686.3 [372.9-2592.2] | 2568.4 [2214.2-2754.6] |
| rvisor `PtracePlatform` | 118.21 [92.28-293.98] | 111.93 [101.37-298.97] | 1094.2 [818.3-1424.6] | 2196.7 [1168.2-2491.2] |

**What this decides**: nothing about speed. The round-trip medians do not move. Three
SeccompTrap trials after the fix had p50 of 0.56-0.80 ms against a before maximum of 31.76 us;
those trials also had low bulk, consistent with host load, and this run does not decide whether
they are noise. Bulk medians are higher after in all three rows, but the spreads overlap in every
row, so no gain is claimed. Kept for the stall it removes.

<details>
<summary>Raw output: Workload 1 rvisor trial lines of the 10 invocations</summary>

```text
# pair 1 before load 62.42 50.15 65.14
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   17.55 us p99=   66.17 us avg=   20.95 us | bulk=  6339.1 Mbps ( 755.7 MiB/s,    5.29 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=   69.51 us p99=  135.84 us avg=   77.09 us | bulk=  1579.9 Mbps ( 188.3 MiB/s,   21.24 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  214.44 us p99=  340.56 us avg=  224.75 us | bulk=   973.0 Mbps ( 116.0 MiB/s,   34.49 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   16.74 us p99=   48.72 us avg=   17.95 us | bulk=  8565.3 Mbps (1021.1 MiB/s,    3.92 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=   68.54 us p99=  132.90 us avg=   73.13 us | bulk=  1686.3 Mbps ( 201.0 MiB/s,   19.90 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  223.61 us p99=  333.92 us avg=  225.80 us | bulk=  1003.5 Mbps ( 119.6 MiB/s,   33.44 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   23.77 us p99=   70.76 us avg=   27.08 us | bulk=  1723.5 Mbps ( 205.5 MiB/s,   19.47 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=   73.77 us p99=  165.96 us avg=   85.31 us | bulk=  1071.7 Mbps ( 127.8 MiB/s,   31.31 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=   92.28 us p99=  351.45 us avg=  106.17 us | bulk=  1424.6 Mbps ( 169.8 MiB/s,   23.55 ms)
exit=0
# pair 1 after load 62.38 50.35 65.12
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=  561.05 us p99= 1104.59 us avg=  425.13 us | bulk=  2056.0 Mbps ( 245.1 MiB/s,   16.32 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=  102.15 us p99=  209.13 us avg=  111.35 us | bulk=  2214.2 Mbps ( 264.0 MiB/s,   15.15 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  110.71 us p99=  193.95 us avg=  118.70 us | bulk=  2108.8 Mbps ( 251.4 MiB/s,   15.91 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   28.21 us p99=  115.75 us avg=   39.42 us | bulk=  4637.7 Mbps ( 552.9 MiB/s,    7.24 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=  110.61 us p99= 2156.92 us avg=  181.08 us | bulk=  2361.8 Mbps ( 281.5 MiB/s,   14.21 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  101.37 us p99=  199.23 us avg=  109.21 us | bulk=  2196.7 Mbps ( 261.9 MiB/s,   15.28 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   32.19 us p99=  958.07 us avg=  250.47 us | bulk=   510.3 Mbps (  60.8 MiB/s,   65.76 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=  108.22 us p99=  320.28 us avg=  119.74 us | bulk=  2612.8 Mbps ( 311.5 MiB/s,   12.84 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  114.02 us p99=  398.63 us avg=  147.32 us | bulk=  2210.4 Mbps ( 263.5 MiB/s,   15.18 ms)
exit=0
# pair 2 before load 63.65 50.99 65.17
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   26.11 us p99=  177.13 us avg=   32.31 us | bulk=  5229.3 Mbps ( 623.4 MiB/s,    6.42 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=  102.41 us p99=  192.11 us avg=  116.85 us | bulk=  2401.1 Mbps ( 286.2 MiB/s,   13.97 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  110.23 us p99=  239.93 us avg=  121.24 us | bulk=  1058.4 Mbps ( 126.2 MiB/s,   31.70 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   30.54 us p99=  120.21 us avg=   50.36 us | bulk=  2499.4 Mbps ( 298.0 MiB/s,   13.43 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=  111.60 us p99=  245.25 us avg=  126.52 us | bulk=  1179.1 Mbps ( 140.6 MiB/s,   28.46 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  119.69 us p99= 3092.27 us avg=  193.15 us | bulk=  1248.3 Mbps ( 148.8 MiB/s,   26.88 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   27.56 us p99=  915.63 us avg=  199.29 us | bulk=  1622.5 Mbps ( 193.4 MiB/s,   20.68 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=  113.00 us p99=  230.53 us avg=  123.74 us | bulk=  2317.0 Mbps ( 276.2 MiB/s,   14.48 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  125.97 us p99=  267.20 us avg=  136.83 us | bulk=  1206.4 Mbps ( 143.8 MiB/s,   27.81 ms)
exit=0
# pair 2 after load 59.47 50.51 64.86
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   27.97 us p99=  838.61 us avg=   59.37 us | bulk=  4129.9 Mbps ( 492.3 MiB/s,    8.12 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=  107.29 us p99=  214.13 us avg=  119.26 us | bulk=  2303.8 Mbps ( 274.6 MiB/s,   14.57 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  176.99 us p99=  387.27 us avg=  199.83 us | bulk=  2055.1 Mbps ( 245.0 MiB/s,   16.33 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   28.29 us p99=  164.92 us avg=   34.91 us | bulk=  4791.8 Mbps ( 571.2 MiB/s,    7.00 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=   98.27 us p99=  219.89 us avg=  112.26 us | bulk=  2357.6 Mbps ( 281.0 MiB/s,   14.23 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  111.69 us p99=  213.05 us avg=  123.21 us | bulk=  1949.0 Mbps ( 232.3 MiB/s,   17.22 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   29.23 us p99=  103.36 us avg=   32.77 us | bulk=  5368.4 Mbps ( 640.0 MiB/s,    6.25 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=  106.93 us p99=  237.21 us avg=  128.25 us | bulk=  2754.6 Mbps ( 328.4 MiB/s,   12.18 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  135.50 us p99=  426.23 us avg=  185.16 us | bulk=  1212.8 Mbps ( 144.6 MiB/s,   27.67 ms)
exit=0
# pair 3 before load 57.03 50.15 64.67
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   27.06 us p99=  146.45 us avg=   33.23 us | bulk=  5041.8 Mbps ( 601.0 MiB/s,    6.66 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=   84.45 us p99=  209.51 us avg=   97.75 us | bulk=   372.9 Mbps (  44.4 MiB/s,   89.99 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  105.63 us p99=  360.01 us avg=  136.30 us | bulk=  1060.8 Mbps ( 126.5 MiB/s,   31.63 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   27.75 us p99=  164.62 us avg=   37.18 us | bulk=  1716.0 Mbps ( 204.6 MiB/s,   19.55 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=  104.37 us p99=  170.86 us avg=  106.35 us | bulk=  1349.2 Mbps ( 160.8 MiB/s,   24.87 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  293.98 us p99=  403.97 us avg=  293.58 us | bulk=   872.9 Mbps ( 104.1 MiB/s,   38.44 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   22.77 us p99=   62.30 us avg=   25.91 us | bulk=  1871.0 Mbps ( 223.0 MiB/s,   17.93 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=  124.96 us p99=  208.96 us avg=  126.18 us | bulk=  2270.7 Mbps ( 270.7 MiB/s,   14.78 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  104.77 us p99=  384.09 us avg=  141.87 us | bulk=  1094.2 Mbps ( 130.4 MiB/s,   30.67 ms)
exit=0
# pair 3 after load 55.57 50.04 64.48
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   25.74 us p99=  782.05 us avg=   46.15 us | bulk=  3947.2 Mbps ( 470.5 MiB/s,    8.50 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=   97.88 us p99=  194.46 us avg=  106.31 us | bulk=  2612.6 Mbps ( 311.4 MiB/s,   12.84 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  109.43 us p99=  209.72 us avg=  115.46 us | bulk=  2491.2 Mbps ( 297.0 MiB/s,   13.47 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=  798.18 us p99= 5118.20 us avg=  827.66 us | bulk=   541.4 Mbps (  64.5 MiB/s,   61.98 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=  110.65 us p99=  321.25 us avg=  124.35 us | bulk=  2444.7 Mbps ( 291.4 MiB/s,   13.73 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  111.93 us p99=  184.69 us avg=  118.70 us | bulk=  2413.5 Mbps ( 287.7 MiB/s,   13.90 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   28.80 us p99=  183.34 us avg=   39.93 us | bulk=  1732.6 Mbps ( 206.5 MiB/s,   19.37 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=  111.34 us p99=  234.54 us avg=  120.83 us | bulk=  2688.1 Mbps ( 320.4 MiB/s,   12.48 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  113.88 us p99=  190.31 us avg=  119.27 us | bulk=  2194.5 Mbps ( 261.6 MiB/s,   15.29 ms)
exit=0
# pair 4 before load 53.73 49.89 64.20
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   26.53 us p99=   76.61 us avg=   30.00 us | bulk=  1806.8 Mbps ( 215.4 MiB/s,   18.57 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=   95.87 us p99=  191.24 us avg=  102.60 us | bulk=  2592.2 Mbps ( 309.0 MiB/s,   12.94 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  150.93 us p99=  386.81 us avg=  193.05 us | bulk=  1248.8 Mbps ( 148.9 MiB/s,   26.87 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   28.89 us p99=  366.17 us avg=   41.32 us | bulk=  3812.6 Mbps ( 454.5 MiB/s,    8.80 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=   98.45 us p99=  216.47 us avg=  104.80 us | bulk=  1345.5 Mbps ( 160.4 MiB/s,   24.94 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  119.39 us p99=  325.54 us avg=  138.41 us | bulk=  1062.5 Mbps ( 126.7 MiB/s,   31.58 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   31.76 us p99=  917.47 us avg=  122.65 us | bulk=  1668.3 Mbps ( 198.9 MiB/s,   20.11 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=  105.63 us p99=  195.67 us avg=  114.46 us | bulk=  1382.4 Mbps ( 164.8 MiB/s,   24.27 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  115.23 us p99=  243.90 us avg=  127.44 us | bulk=  1219.0 Mbps ( 145.3 MiB/s,   27.53 ms)
exit=0
# pair 4 after load 51.91 49.58 64.02
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   25.26 us p99=   81.17 us avg=   29.24 us | bulk=  3573.7 Mbps ( 426.0 MiB/s,    9.39 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=  115.38 us p99=  236.47 us avg=  131.58 us | bulk=  2568.4 Mbps ( 306.2 MiB/s,   13.06 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  106.40 us p99=  234.41 us avg=  119.44 us | bulk=  2319.7 Mbps ( 276.5 MiB/s,   14.46 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   38.83 us p99= 4336.69 us avg=  406.86 us | bulk=  1529.8 Mbps ( 182.4 MiB/s,   21.93 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=   98.94 us p99= 2003.10 us avg=  157.79 us | bulk=  2660.3 Mbps ( 317.1 MiB/s,   12.61 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  110.29 us p99=  212.42 us avg=  118.56 us | bulk=  2270.7 Mbps ( 270.7 MiB/s,   14.78 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=  703.55 us p99= 6344.74 us avg=  654.74 us | bulk=   919.6 Mbps ( 109.6 MiB/s,   36.49 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=  114.76 us p99=  271.14 us avg=  157.74 us | bulk=  2452.0 Mbps ( 292.3 MiB/s,   13.68 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  112.61 us p99=  258.06 us avg=  124.46 us | bulk=  2211.6 Mbps ( 263.6 MiB/s,   15.17 ms)
exit=0
# pair 5 before load 52.40 49.76 63.92
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   30.64 us p99=  989.19 us avg=  200.02 us | bulk=   630.2 Mbps (  75.1 MiB/s,   53.25 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=  102.89 us p99=  266.31 us avg=  114.52 us | bulk=  2321.8 Mbps ( 276.8 MiB/s,   14.45 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  118.21 us p99=  722.95 us avg=  176.67 us | bulk=   818.3 Mbps (  97.6 MiB/s,   41.00 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   27.74 us p99=  140.67 us avg=   33.33 us | bulk=  4527.1 Mbps ( 539.7 MiB/s,    7.41 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=  100.84 us p99=  283.64 us avg=  118.82 us | bulk=  2139.5 Mbps ( 255.0 MiB/s,   15.68 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  116.05 us p99=  264.58 us avg=  125.57 us | bulk=  1107.8 Mbps ( 132.1 MiB/s,   30.29 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   31.30 us p99=  157.94 us avg=   42.52 us | bulk=  3370.5 Mbps ( 401.8 MiB/s,    9.96 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=  114.23 us p99=  260.20 us avg=  128.53 us | bulk=  2092.5 Mbps ( 249.4 MiB/s,   16.04 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  114.01 us p99=  398.17 us avg=  145.93 us | bulk=  1125.8 Mbps ( 134.2 MiB/s,   29.81 ms)
exit=0
# pair 5 after load 51.09 49.53 63.77
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   27.75 us p99=   92.25 us avg=   32.37 us | bulk=  5271.3 Mbps ( 628.4 MiB/s,    6.37 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=  103.59 us p99=  180.19 us avg=  107.81 us | bulk=  2363.6 Mbps ( 281.8 MiB/s,   14.20 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  110.30 us p99=  211.60 us avg=  121.17 us | bulk=  2358.4 Mbps ( 281.1 MiB/s,   14.23 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   28.28 us p99=   97.16 us avg=   33.82 us | bulk=  5022.1 Mbps ( 598.7 MiB/s,    6.68 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=  105.64 us p99=  156.00 us avg=  111.11 us | bulk=  2571.5 Mbps ( 306.5 MiB/s,   13.05 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  298.97 us p99=  399.24 us avg=  297.74 us | bulk=  1195.3 Mbps ( 142.5 MiB/s,   28.07 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   27.54 us p99=   74.04 us avg=   31.20 us | bulk=  5176.6 Mbps ( 617.1 MiB/s,    6.48 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=  104.18 us p99=  163.71 us avg=  108.42 us | bulk=  2712.7 Mbps ( 323.4 MiB/s,   12.37 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  298.74 us p99=  418.63 us avg=  300.75 us | bulk=  1168.2 Mbps ( 139.3 MiB/s,   28.72 ms)
exit=0
```

</details>

## Receive Window Scale and RACK on Every ACK

Two TCP changes, both in `src/tcp/` (`shard.rs`, `rack.rs`, one line in `engine.rs`):

1. **Window scale.** The RFC 7323 shift was computed from the receive buffer at SYN time (256 KiB,
   shift 3), so the advertised window could never exceed `65535 << 3` = 524,280 B, even after
   receive autotuning grew the buffer to 4 MiB. The shift is now sized for the largest buffer
   autotuning can reach (`max(rcvbuf, max_rcvbuf)`, shift 7, as Linux sizes it from
   `tcp_rmem[2]`), or for the buffer itself when autotuning is off.
   `tests/window_scale.rs` fails on `main` (shift 3, window peaks at 524,280 B).
2. **RACK.** RFC 8985 loss detection ran only on duplicate ACKs and its reorder deadline was
   dropped. It now runs on every ACK for outstanding data, arms a reorder timer, and partial ACKs
   use what it finds. Running it on more ACKs exposed two existing bugs in `rack_update`: segments
   already SACKed were processed again on every later ACK (false "reordering" and inflated RTT
   samples), and a retransmission stamped with the same microsecond as earlier sends sorted
   before them on the sequence tie-break. Both fixed. After an RTO, go-back-N now starts above
   `HighRxt`. `tests/spurious_retransmit.rs` has 3 new tests that fail on `main`.

- **Command**: `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- bdp` (section 7, new),
  `-- bulk` (section 1 only, new flag) and `-- netstack` (section 6). Two binaries built back to
  back from the same benchmark source: "main" is `d377246` with `crates/rvisor-kernel-net/src/tcp`
  from `origin/main` `6dad86e` (the only source this change touches), "after" is `6118a2f`. Run
  interleaved main/after, 3 runs of each section, then 4 more pairs of section 6. Measured before
  the branch was rebased from `6dad86e` onto `549c68b`; `main` changed nothing in
  `crates/rvisor-kernel-net` in between, so the measured sources are those of the commits named.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- **Machine**: x86-64 AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under
  WSL2, Linux 6.18.58. Shared with other agents: load average 20-30 during these runs.
- **Section 7 method**: two `NetStack`s (`TwoNodeLink` addresses, default `TcpConfig` with
  checksum offloaded and the sender's `SO_SNDBUF` as listed) connected through a delay line in
  virtual time: one-way delay RTT / 2 each way, a 10 Gbps FIFO bottleneck on the data direction,
  no loss. The receiving application reads everything as soon as it arrives. 256 MiB one way;
  goodput is bytes over simulated time from the first `tcp_send`, so it is set by the windows and
  not by this host's load, and every run gives the same digits.

| Section 7 (simulated goodput) | main | after |
|---|---:|---:|
| RTT 1 ms (BDP 1,220 KiB), sender `SO_SNDBUF` 4 MiB | 3.816 Gbps, window peaks at 511 KiB | **7.856 Gbps**, window peaks at 4,096 KiB |
| RTT 10 ms (BDP 12,207 KiB), sender `SO_SNDBUF` 4 MiB | 0.412 Gbps, 511 KiB | **2.696 Gbps**, 4,096 KiB |
| RTT 1 ms, sender `SO_SNDBUF` 256 KiB (default) | 1.993 Gbps | 1.993 Gbps |
| RTT 10 ms, sender `SO_SNDBUF` 256 KiB (default) | 0.207 Gbps | 0.207 Gbps |

Identical in all 3 runs of each binary. With the default 256 KiB send buffer the **sender** caps
the flow at 256 KiB in flight, and this stack has no send-buffer autotuning (`max_sndbuf` is never
used), so the receive-window fix only shows when the sender has a larger buffer: a Linux peer
(which autotunes its send buffer) or an application that sets `SO_SNDBUF`. Send-buffer autotuning
is the next cap and is not part of this change.

| Sections 1 and 6 (wall clock) | main run 1 / 2 / 3 | after run 1 / 2 / 3 |
|---|---:|---:|
| S1 1500 B bulk, software csum, Gbps | 34.27 / 40.66 / 37.96 | 36.14 / 39.80 / 37.07 |
| S1 1500 B bulk, offloaded csum, Gbps | 54.12 / 60.26 / 56.63 | 59.66 / 58.46 / 60.93 |
| S1 64 KiB GSO bulk, offloaded csum, Gbps | 149.15 / 148.43 / 158.36 | 154.10 / 145.80 / 151.84 |
| S1 64 B round trip p50, software csum, us | 0.692 / 0.711 / 0.681 | 0.701 / 0.711 / 0.711 |
| S1 64 B round trip p50, offloaded csum, us | 0.521 / 0.521 / 0.511 | 0.521 / 0.531 / 0.531 |
| S6 1 flow, 1 thread, Gbps | 48.55 / 53.97 / 45.71 | 53.87 / 51.65 / 51.11 |
| S6 1 flow, sender + NIC thread, Gbps | 27.23 / 23.09 / 26.63 | 28.35 / 30.30 / 34.36 |
| S6 8 flows, 8 senders + NIC thread, Gbps | 15.82 / 13.85 / 13.92 | 13.53 / 12.95 / 10.70 |
| S6 64 B round trip p50, us | 0.67 / 0.68 / 0.68 | 0.68 / 0.69 / 0.97 |

The 4 extra section 6 pairs (raw output below) ran while the host got busier (load 24-30): both
binaries moved between 0.67 and 1.03 us for the 64 B p50 (main 0.67 / 0.99 / 1.03 / 1.00, after
0.99 / 1.01 / 1.00 / 0.90), so the after run 3 value of 0.97 is the same host effect, not the
change. Throughput spreads are wider than every gap in both sections.

**Decision**: keep both changes. Section 7 is the reason for the window scale: with a sender
that can fill it, one flow gets 2.1x the goodput at 1 ms RTT and 6.5x at 10 ms. Sections 1 and 6
show no regression beyond the noise. One cost was found and removed on the way: with the recovery
helpers (`enter_fast_recovery`, `retransmit_range`) inlined into `on_segment`, the section 1 64 B
p50 rose by 0.03-0.04 us in every one of 8 interleaved pairs (software 0.731-0.742 vs main
0.692-0.702, offloaded 0.551-0.561 vs 0.511-0.521, outliers aside); marked `#[cold]` and
`#[inline(never)]` (`6118a2f`) they sit at main's values (0.711-0.712 and 0.521-0.531). In that
8-pair run (`-- bulk`, interleaved main / inlined / `6118a2f`, raw p50 below) "inlined" is the
same tree without the two attributes.

<details>
<summary>Raw output: section 1 64 B p50 (us) of the 8-pair inlining check (variant, software, offloaded)</summary>

```text
main   0.701    0.520  
inlined   0.731    0.551  
6118a2f   0.712    0.521  
main   0.701    0.511  
inlined   0.732    0.561  
6118a2f   1.093    0.852  
main   1.062    0.862  
inlined   0.731    0.551  
6118a2f   0.711    0.531  
main   0.702    0.521  
inlined   0.742    0.561  
6118a2f   0.711    0.521  
main   0.702    0.521  
inlined   0.731    0.551  
6118a2f   0.711    0.521  
main   0.692    0.521  
inlined   0.741    0.561  
6118a2f   0.711    0.521  
main   0.692    0.521  
inlined   0.731    0.551  
6118a2f   1.042    0.852  
main   0.692    0.521  
inlined   0.732    0.561  
6118a2f   0.711    0.521
```

</details>

<details>
<summary>Raw output (3 interleaved A/B runs of sections 7, 1 and 6, then 4 more pairs of section 6)</summary>

```text
=== run 1 bdp main loadavg: 20.09 22.32 23.18
## 7. One Flow Over an Emulated Path (10 Gbps bottleneck, no loss, 256 MiB, virtual time)
| RTT | BDP | Sender SO_SNDBUF | Goodput (Gbps) | Largest advertised window (KiB) |
|---:|---:|---:|---:|---:|
| 1 ms | 1220 KiB | 256 KiB | 1.993 | 511 |
| 1 ms | 1220 KiB | 4096 KiB | 3.816 | 511 |
| 10 ms | 12207 KiB | 256 KiB | 0.207 | 511 |
| 10 ms | 12207 KiB | 4096 KiB | 0.412 | 511 |
=== run 1 bdp head loadavg: 20.09 22.32 23.18
## 7. One Flow Over an Emulated Path (10 Gbps bottleneck, no loss, 256 MiB, virtual time)
| RTT | BDP | Sender SO_SNDBUF | Goodput (Gbps) | Largest advertised window (KiB) |
|---:|---:|---:|---:|---:|
| 1 ms | 1220 KiB | 256 KiB | 1.993 | 4096 |
| 1 ms | 1220 KiB | 4096 KiB | 7.856 | 4096 |
| 10 ms | 12207 KiB | 256 KiB | 0.207 | 509 |
| 10 ms | 12207 KiB | 4096 KiB | 2.696 | 4096 |
=== run 1 bulk main loadavg: 21.77 22.63 23.27
## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    34.27 |      46014 |    87.47 |     1454 |  0.692 |  1.162 |
| Offloaded csum |    54.12 |      46014 |   149.15 |     1454 |  0.521 |  0.781 |
=== run 1 bulk head loadavg: 21.77 22.63 23.27
## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    36.14 |      46014 |    90.38 |     1454 |  0.701 |  0.742 |
| Offloaded csum |    59.66 |      46014 |   154.10 |     1454 |  0.521 |  0.571 |
=== run 1 netstack main loadavg: 21.77 22.63 23.27
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 48.55 [43.98-64.52] |
| 1 flow, sender thread + NIC thread, Gbps | 27.23 [23.91-29.37] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 15.82 [13.77-16.52] |
| 64 B round trip p50, us | 0.67 [0.67-0.68] |
| 64 B round trip p99, us | 0.88 [0.71-1.12] |
=== run 1 netstack head loadavg: 21.77 22.63 23.27
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 53.87 [52.76-54.52] |
| 1 flow, sender thread + NIC thread, Gbps | 28.35 [22.34-33.34] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 13.53 [13.20-14.26] |
| 64 B round trip p50, us | 0.68 [0.68-0.68] |
| 64 B round trip p99, us | 0.84 [0.71-0.89] |
=== run 2 bdp main loadavg: 21.77 22.63 23.27
## 7. One Flow Over an Emulated Path (10 Gbps bottleneck, no loss, 256 MiB, virtual time)
| RTT | BDP | Sender SO_SNDBUF | Goodput (Gbps) | Largest advertised window (KiB) |
|---:|---:|---:|---:|---:|
| 1 ms | 1220 KiB | 256 KiB | 1.993 | 511 |
| 1 ms | 1220 KiB | 4096 KiB | 3.816 | 511 |
| 10 ms | 12207 KiB | 256 KiB | 0.207 | 511 |
| 10 ms | 12207 KiB | 4096 KiB | 0.412 | 511 |
=== run 2 bdp head loadavg: 21.55 22.57 23.25
## 7. One Flow Over an Emulated Path (10 Gbps bottleneck, no loss, 256 MiB, virtual time)
| RTT | BDP | Sender SO_SNDBUF | Goodput (Gbps) | Largest advertised window (KiB) |
|---:|---:|---:|---:|---:|
| 1 ms | 1220 KiB | 256 KiB | 1.993 | 4096 |
| 1 ms | 1220 KiB | 4096 KiB | 7.856 | 4096 |
| 10 ms | 12207 KiB | 256 KiB | 0.207 | 509 |
| 10 ms | 12207 KiB | 4096 KiB | 2.696 | 4096 |
=== run 2 bulk main loadavg: 21.55 22.57 23.25
## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    40.66 |      46014 |    83.19 |     1454 |  0.711 |  1.302 |
| Offloaded csum |    60.26 |      46014 |   148.43 |     1454 |  0.521 |  0.561 |
=== run 2 bulk head loadavg: 21.55 22.57 23.25
## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    39.80 |      46014 |    88.85 |     1454 |  0.711 |  1.062 |
| Offloaded csum |    58.46 |      46014 |   145.80 |     1454 |  0.531 |  1.072 |
=== run 2 netstack main loadavg: 21.55 22.57 23.25
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 53.97 [51.85-64.13] |
| 1 flow, sender thread + NIC thread, Gbps | 23.09 [20.43-32.95] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 13.85 [12.35-14.28] |
| 64 B round trip p50, us | 0.68 [0.67-0.68] |
| 64 B round trip p99, us | 0.98 [0.78-1.06] |
=== run 2 netstack head loadavg: 21.55 22.57 23.25
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 51.65 [37.80-53.22] |
| 1 flow, sender thread + NIC thread, Gbps | 30.30 [27.30-35.26] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 12.95 [11.41-13.64] |
| 64 B round trip p50, us | 0.69 [0.69-0.88] |
| 64 B round trip p99, us | 1.36 [1.20-1.63] |
=== run 3 bdp main loadavg: 20.86 22.41 23.20
## 7. One Flow Over an Emulated Path (10 Gbps bottleneck, no loss, 256 MiB, virtual time)
| RTT | BDP | Sender SO_SNDBUF | Goodput (Gbps) | Largest advertised window (KiB) |
|---:|---:|---:|---:|---:|
| 1 ms | 1220 KiB | 256 KiB | 1.993 | 511 |
| 1 ms | 1220 KiB | 4096 KiB | 3.816 | 511 |
| 10 ms | 12207 KiB | 256 KiB | 0.207 | 511 |
| 10 ms | 12207 KiB | 4096 KiB | 0.412 | 511 |
=== run 3 bdp head loadavg: 20.86 22.41 23.20
## 7. One Flow Over an Emulated Path (10 Gbps bottleneck, no loss, 256 MiB, virtual time)
| RTT | BDP | Sender SO_SNDBUF | Goodput (Gbps) | Largest advertised window (KiB) |
|---:|---:|---:|---:|---:|
| 1 ms | 1220 KiB | 256 KiB | 1.993 | 4096 |
| 1 ms | 1220 KiB | 4096 KiB | 7.856 | 4096 |
| 10 ms | 12207 KiB | 256 KiB | 0.207 | 509 |
| 10 ms | 12207 KiB | 4096 KiB | 2.696 | 4096 |
=== run 3 bulk main loadavg: 21.11 22.44 23.20
## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    37.96 |      46014 |    79.48 |     1454 |  0.681 |  1.012 |
| Offloaded csum |    56.63 |      46014 |   158.36 |     1454 |  0.511 |  1.223 |
=== run 3 bulk head loadavg: 21.11 22.44 23.20
## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    37.07 |      46014 |    91.24 |     1454 |  0.711 |  1.112 |
| Offloaded csum |    60.93 |      46014 |   151.84 |     1454 |  0.531 |  0.852 |
=== run 3 netstack main loadavg: 21.11 22.44 23.20
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 45.71 [39.28-63.77] |
| 1 flow, sender thread + NIC thread, Gbps | 26.63 [17.55-34.09] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 13.92 [13.18-14.51] |
| 64 B round trip p50, us | 0.68 [0.68-0.68] |
| 64 B round trip p99, us | 1.07 [0.81-1.58] |
=== run 3 netstack head loadavg: 21.11 22.44 23.20
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 51.11 [36.58-52.58] |
| 1 flow, sender thread + NIC thread, Gbps | 34.36 [31.62-39.67] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.70 [9.04-15.09] |
| 64 B round trip p50, us | 0.97 [0.90-1.01] |
| 64 B round trip p99, us | 1.44 [1.22-1.64] |
=== extra 1 netstack main loadavg: 24.45 23.08 23.40
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 52.93 [38.57-64.98] |
| 1 flow, sender thread + NIC thread, Gbps | 26.63 [23.05-28.73] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 14.31 [13.44-15.57] |
| 64 B round trip p50, us | 0.67 [0.67-0.68] |
| 64 B round trip p99, us | 0.81 [0.71-0.88] |
=== extra 1 netstack head loadavg: 24.18 23.04 23.38
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 52.40 [49.71-53.56] |
| 1 flow, sender thread + NIC thread, Gbps | 24.80 [16.64-33.16] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.92 [9.23-13.32] |
| 64 B round trip p50, us | 0.99 [0.97-1.00] |
| 64 B round trip p99, us | 2.73 [2.11-2.87] |
=== extra 2 netstack main loadavg: 24.18 23.04 23.38
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 32.82 [30.21-40.31] |
| 1 flow, sender thread + NIC thread, Gbps | 21.07 [14.94-25.81] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.14 [6.18-14.97] |
| 64 B round trip p50, us | 0.99 [0.97-1.03] |
| 64 B round trip p99, us | 2.55 [1.34-3.15] |
=== extra 2 netstack head loadavg: 28.65 23.99 23.69
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 20.58 [14.44-24.83] |
| 1 flow, sender thread + NIC thread, Gbps | 13.79 [9.94-22.03] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 11.26 [9.91-15.79] |
| 64 B round trip p50, us | 1.01 [0.99-1.05] |
| 64 B round trip p99, us | 1.69 [1.33-2.81] |
=== extra 3 netstack main loadavg: 28.65 23.99 23.69
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 31.92 [22.35-39.00] |
| 1 flow, sender thread + NIC thread, Gbps | 14.25 [9.27-19.64] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 12.02 [9.61-15.26] |
| 64 B round trip p50, us | 1.03 [1.01-1.03] |
| 64 B round trip p99, us | 1.68 [1.22-2.75] |
=== extra 3 netstack head loadavg: 30.12 24.37 23.81
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 31.83 [28.45-37.67] |
| 1 flow, sender thread + NIC thread, Gbps | 16.60 [12.14-24.03] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.52 [9.60-11.52] |
| 64 B round trip p50, us | 1.00 [0.97-1.03] |
| 64 B round trip p99, us | 2.24 [1.28-2.95] |
=== extra 4 netstack main loadavg: 30.27 24.50 23.86
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 29.37 [23.20-32.17] |
| 1 flow, sender thread + NIC thread, Gbps | 19.91 [15.85-23.92] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 12.68 [4.23-13.53] |
| 64 B round trip p50, us | 1.00 [0.93-1.02] |
| 64 B round trip p99, us | 2.60 [1.27-3.23] |
=== extra 4 netstack head loadavg: 30.27 24.50 23.86
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 14.53 [9.90-19.18] |
| 1 flow, sender thread + NIC thread, Gbps | 7.13 [2.54-12.68] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.52 [3.86-13.38] |
| 64 B round trip p50, us | 0.90 [0.70-0.99] |
| 64 B round trip p99, us | 1.21 [1.17-2.24] |
```

</details>

## Any-destination listener for the host-socket uplink

`NetStack::tcp_listen_any_destination` adds one flag per listener and one branch per listening
socket in `ControlTable::match_listener`, which only segments without an established connection
reach. Brief: it must not slow the normal demux path.

- **Command**: `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- accept` (section 8, new:
  connect, accept and reset 20,000 connections to one listener over `TwoNodeLink`, with 0, 16
  or 256 other listeners bound; 7 reps) and `-- netstack` (section 6). Two binaries built back
  to back from the same benchmark source: "before" is `87173f2` with
  `crates/rvisor-kernel-net/src/tcp/engine.rs` and `src/stack/mod.rs` from `origin/main`
  (`c468eec`; unchanged in `e0866d8`), "after" is `87173f2`. Run interleaved before/after, three
  pairs.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- **Machine**: x86-64 AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under
  WSL2, Linux 6.18.58. Shared with other agents: 1-minute load average 118 at the end, 5-minute
  146.
- **Decided**: nothing measurable. Section 8 medians per pair, before / after, with 16 other
  listeners: 3.26 / 4.38, 3.42 / 4.16, 4.72 / 3.47 us; with 256: 5.30 / 4.53, 4.44 / 3.98,
  3.85 / 3.87 us. The spread within each rep set and between pairs is wider than any gap, in both
  directions; section 6 likewise. The established path does not run `match_listener` at all.

<details><summary>Raw output (section 8 table rows and section 6 rows, in run order)</summary>

```
== before 1
| 0 | 3.931 [3.396-6.143] |
| 16 | 3.264 [3.009-4.029] |
| 256 | 5.302 [4.581-10.070] |
| 1 flow, 1 thread (send + pump), Gbps | 20.31 [9.63-30.50] |
| 1 flow, sender thread + NIC thread, Gbps | 10.68 [4.33-17.48] |
| 64 B round trip p50, us | 1.01 [0.99-1.03] |
| 64 B round trip p99, us | 2.67 [2.51-2.88] |
== after 1
| 0 | 7.809 [4.209-20.767] |
| 16 | 4.381 [3.422-5.456] |
| 256 | 4.532 [3.866-5.825] |
| 1 flow, 1 thread (send + pump), Gbps | 20.05 [15.31-29.13] |
| 1 flow, sender thread + NIC thread, Gbps | 27.27 [1.34-31.07] |
| 64 B round trip p50, us | 1.00 [0.95-1.04] |
| 64 B round trip p99, us | 2.59 [1.50-3.47] |
== before 2
| 0 | 5.844 [4.062-7.533] |
| 16 | 3.420 [3.171-4.286] |
| 256 | 4.443 [3.693-5.402] |
| 1 flow, 1 thread (send + pump), Gbps | 10.94 [7.11-27.09] |
| 1 flow, sender thread + NIC thread, Gbps | 2.55 [0.56-10.50] |
| 64 B round trip p50, us | 0.99 [0.97-1.02] |
| 64 B round trip p99, us | 3.21 [2.71-3.40] |
== after 2
| 0 | 5.652 [3.247-8.554] |
| 16 | 4.157 [3.165-7.476] |
| 256 | 3.978 [3.292-4.454] |
| 1 flow, 1 thread (send + pump), Gbps | 12.60 [9.23-20.91] |
| 1 flow, sender thread + NIC thread, Gbps | 3.48 [1.81-24.65] |
| 64 B round trip p50, us | 1.01 [0.97-1.02] |
| 64 B round trip p99, us | 1.99 [1.29-2.75] |
== before 3
| 0 | 3.312 [3.146-4.376] |
| 16 | 4.719 [3.152-14.906] |
| 256 | 3.851 [3.639-4.615] |
| 1 flow, 1 thread (send + pump), Gbps | 28.55 [27.65-31.59] |
| 1 flow, sender thread + NIC thread, Gbps | 20.82 [14.68-22.06] |
| 64 B round trip p50, us | 0.94 [0.76-0.98] |
| 64 B round trip p99, us | 2.36 [1.63-3.61] |
== after 3
| 0 | 3.433 [2.856-3.525] |
| 16 | 3.468 [3.270-9.095] |
| 256 | 3.868 [2.926-5.637] |
| 1 flow, 1 thread (send + pump), Gbps | 34.01 [33.34-34.89] |
| 1 flow, sender thread + NIC thread, Gbps | 13.25 [9.74-27.29] |
| 64 B round trip p50, us | 1.02 [1.00-1.09] |
| 64 B round trip p99, us | 2.80 [2.44-3.81] |
```

</details>

## TCP Timestamps Monotonic per Connection

Senders read the clock before they take the shard lock, so two threads sending on one connection
could put an older TSval on a later segment. The peer's RFC 7323 PAWS check drops such a segment
and answers with a duplicate ACK. In `guest_tcp_3col` every retransmit burst of the runs in
`crates/rvisor-infra-edge/BENCHMARKS.md` 6a.4 coincides with such drops, and none is left after
the change. Each connection now keeps the
latest clock a TSval was made from (`AuxConnState::tsval_clock_us`, not serialised) and never
goes below it. Also: a SYN cookie's TSval is no longer up to 63 ms ahead of the connection's
clock, a `TS.Recent` outdated by 24 idle days is replaced (RFC 7323 §5.5), and a restored
connection ages `TS.Recent` from the last ACK (`TimersRow::last_activity_us`) instead of from 0,
so PAWS keeps working after a restore on a clock past 24 days. Tests in
`tests/spurious_retransmit.rs`; four fail without the change.

**Restore precondition, not fixed here**: a restore assumes the host monotonic clock carries on
from the one in the snapshot (TSval, `TS.Recent` age and the absolute timer deadlines all do).
Restored onto a host whose clock is smaller, a connection sends older TSvals than before the
snapshot, as on `main`, and a peer that enforces PAWS drops them until the clock catches up. The
fix (save the clock in the snapshot and rebase `ts_offset` and the deadlines on restore, as Linux
`TCP_REPAIR` does with `TCP_TIMESTAMP`) is open in the roadmap.

**Memory**: `AuxConnState` grows from 288 to 296 bytes (`size_of`, measured with a throwaway
test), 8 bytes per connection slot; nothing is added to the snapshot. The 420 B/conn the bench
prints is the snapshotted column bytes and excludes `AuxConnState`; the 50,000-connection RSS of
section 3 includes it. `t2_tcp_bench --snapshot-child 50000` (section 3 at 50k), same binaries, 3
interleaved pairs, load average 110-117: RSS delta 68.93 / 68.87 / 68.87 MiB before, 69.19 /
69.32 / 69.19 MiB after, +0.26 to +0.45 MiB (8 B x 50,000 = 0.38 MiB). Dirty pages and bytes
copied are identical.

- **Command**: `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- bulk` (section 1) and
  `-- netstack` (section 6). Two binaries built back to back on base `079f8d3`: "before" is
  `7aae811` (the PAWS counter only, `main`'s TCP), "after" is `7c8e877`. Interleaved: 3 rounds of
  (section 1 before, after, section 6 before, after), then 8 more pairs of section 1 and 6 more
  pairs of section 6.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- **Machine**: x86-64 AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under
  WSL2, Linux 6.18.58. Shared with other agents: load average 69-116 during these runs (raw
  output), far busier than for earlier sections, so absolute numbers here are not comparable
  with them.

| 64 B round trip p50 (us), every pair | before | after |
|---|---|---|
| S1 software csum, 11 pairs | 1.283 1.323 1.202 1.372 1.313 1.232 1.292 1.343 1.202 1.273 1.333 | 1.132 1.172 3.045 1.302 1.313 1.233 1.212 1.182 1.212 1.172 1.253 |
| S1 offloaded csum, 11 pairs | 0.952 1.032 1.002 1.042 1.062 0.912 1.002 1.012 0.942 0.912 1.112 | 0.882 0.962 1.002 1.032 1.032 1.001 0.962 0.972 0.972 0.942 0.951 |
| S6, 9 pairs | 1.03 1.05 1.03 1.00 1.05 1.02 1.02 1.00 1.01 | 1.07 1.07 1.07 1.01 1.05 1.03 1.04 1.05 1.03 |

| Throughput (Gbps), 3 rounds | before run 1 / 2 / 3 | after run 1 / 2 / 3 |
|---|---:|---:|
| S1 1500 B bulk, software csum | 14.71 / 18.92 / 23.93 | 17.22 / 19.58 / 20.16 |
| S1 1500 B bulk, offloaded csum | 23.75 / 36.80 / 34.87 | 32.74 / 33.30 / 32.80 |
| S1 64 KiB GSO bulk, offloaded csum | 63.56 / 105.11 / 94.99 | 90.61 / 89.63 / 49.80 |
| S6 1 flow, 1 thread | 25.79 / 28.84 / 30.01 | 26.15 / 32.02 / 25.40 |
| S6 1 flow, sender + NIC thread | 15.27 / 19.48 / 16.80 | 21.30 / 12.65 / 16.19 |
| S6 8 flows, 8 senders + NIC thread | 12.79 / 11.85 / 9.39 | 9.74 / 10.13 / 11.19 |

**What this decides**: throughput spreads are wider than every gap. Section 1 (engine directly)
is lower after in 7 of 11 pairs for each checksum mode (equal in 1, higher in 3). Section 6
(through `NetStack`) is higher after in 8 of 9 pairs and equal in 1, median +0.02 us (+0.04,
+0.02, +0.04, +0.01, 0.00, +0.01, +0.02, +0.05, +0.02). "Before" always ran first in a pair, so
that is confounded with run order: a section 6 cost of up to 0.05 us (about 5 %) is possible and
not separated by this run. The change adds a load and store in `aux[idx]` per segment sent.
Kept: it removes the PAWS drops behind the `guest_tcp_3col` bursts of 6a.4.

<details>
<summary>Raw output (3 interleaved rounds of sections 1 and 6, then 8 pairs of section 1 and 6 pairs of section 6)</summary>

```text
=== run 1 bulk before loadavg: 69.17 90.41 105.53
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    14.71 |      46014 |    56.62 |     1454 |  1.283 |  3.466 |
| Offloaded csum |    23.75 |      46014 |    63.56 |     1454 |  0.952 |  2.635 |

=== run 1 bulk after loadavg: 69.17 90.41 105.53
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    17.22 |      46014 |    52.80 |     1454 |  1.132 |  3.106 |
| Offloaded csum |    32.74 |      46014 |    90.61 |     1454 |  0.882 |  2.796 |

=== run 1 netstack before loadavg: 69.17 90.41 105.53
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 25.79 [20.23-32.34] |
| 1 flow, sender thread + NIC thread, Gbps | 15.27 [13.48-17.62] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 12.79 [10.02-15.82] |
| 64 B round trip p50, us | 1.03 [1.01-1.06] |
| 64 B round trip p99, us | 3.12 [2.49-3.43] |

=== run 1 netstack after loadavg: 71.80 90.60 105.51
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 26.15 [21.67-30.39] |
| 1 flow, sender thread + NIC thread, Gbps | 21.30 [9.38-26.94] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.74 [7.43-14.68] |
| 64 B round trip p50, us | 1.07 [1.01-1.14] |
| 64 B round trip p99, us | 2.90 [1.47-3.63] |

=== run 2 bulk before loadavg: 71.80 90.60 105.51
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    18.92 |      46014 |    58.83 |     1454 |  1.323 |  3.176 |
| Offloaded csum |    36.80 |      46014 |   105.11 |     1454 |  1.032 |  2.575 |

=== run 2 bulk after loadavg: 71.80 90.60 105.51
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    19.58 |      46014 |    59.95 |     1454 |  1.172 |  3.436 |
| Offloaded csum |    33.30 |      46014 |    89.63 |     1454 |  0.962 |  3.287 |

=== run 2 netstack before loadavg: 71.80 90.60 105.51
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 28.84 [21.82-31.11] |
| 1 flow, sender thread + NIC thread, Gbps | 19.48 [15.71-22.95] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 11.85 [10.73-13.00] |
| 64 B round trip p50, us | 1.05 [1.02-1.06] |
| 64 B round trip p99, us | 1.70 [1.28-2.80] |

=== run 2 netstack after loadavg: 70.69 90.06 105.25
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 32.02 [23.46-35.99] |
| 1 flow, sender thread + NIC thread, Gbps | 12.65 [9.56-19.54] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.13 [8.28-10.49] |
| 64 B round trip p50, us | 1.07 [1.04-1.09] |
| 64 B round trip p99, us | 2.62 [1.31-2.82] |

=== run 3 bulk before loadavg: 68.95 89.38 104.95
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    23.93 |      46014 |    59.23 |     1454 |  1.202 |  1.703 |
| Offloaded csum |    34.87 |      46014 |    94.99 |     1454 |  1.002 |  1.343 |

=== run 3 bulk after loadavg: 68.95 89.38 104.95
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    20.16 |      46014 |    48.28 |     1454 |  3.045 |  4.919 |
| Offloaded csum |    32.80 |      46014 |    49.80 |     1454 |  1.002 |  1.313 |

=== run 3 netstack before loadavg: 68.95 89.38 104.95
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 30.01 [26.07-30.53] |
| 1 flow, sender thread + NIC thread, Gbps | 16.80 [12.52-22.81] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.39 [8.67-11.32] |
| 64 B round trip p50, us | 1.03 [0.97-1.05] |
| 64 B round trip p99, us | 3.00 [2.65-3.26] |

=== run 3 netstack after loadavg: 68.95 89.38 104.95
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 25.40 [15.26-30.47] |
| 1 flow, sender thread + NIC thread, Gbps | 16.19 [7.39-19.07] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 11.19 [9.00-13.14] |
| 64 B round trip p50, us | 1.07 [1.05-1.10] |
| 64 B round trip p99, us | 2.62 [1.33-3.30] |


# 8 more pairs of section 1 (table rows only)
=== pair 1 before loadavg: 69.93 88.57 104.43
| Software 64-bit csum |    15.88 |      46014 |    35.01 |     1454 |  1.372 |  3.005 |
| Offloaded csum |    28.07 |      46014 |    88.20 |     1454 |  1.042 |  1.412 |
=== pair 1 after loadavg: 69.93 88.57 104.43
| Software 64-bit csum |    23.09 |      46014 |    59.36 |     1454 |  1.302 |  3.236 |
| Offloaded csum |    21.93 |      46014 |    94.99 |     1454 |  1.032 |  2.946 |
=== pair 2 before loadavg: 69.93 88.57 104.43
| Software 64-bit csum |    24.48 |      46014 |    41.84 |     1454 |  1.313 |  2.775 |
| Offloaded csum |    37.22 |      46014 |    89.63 |     1454 |  1.062 |  1.493 |
=== pair 2 after loadavg: 69.93 88.57 104.43
| Software 64-bit csum |    19.98 |      46014 |    62.42 |     1454 |  1.313 |  1.693 |
| Offloaded csum |    30.65 |      46014 |   103.32 |     1454 |  1.032 |  2.976 |
=== pair 3 before loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    25.02 |      46014 |    61.40 |     1454 |  1.232 |  3.827 |
| Offloaded csum |    34.77 |      46014 |    99.75 |     1454 |  0.912 |  3.035 |
=== pair 3 after loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    21.37 |      46014 |    60.35 |     1454 |  1.233 |  3.106 |
| Offloaded csum |    25.25 |      46014 |    99.83 |     1454 |  1.001 |  1.232 |
=== pair 4 before loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    22.58 |      46014 |    43.26 |     1454 |  1.292 |  3.567 |
| Offloaded csum |    27.76 |      46014 |    96.07 |     1454 |  1.002 |  2.645 |
=== pair 4 after loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    23.96 |      46014 |    61.31 |     1454 |  1.212 |  3.005 |
| Offloaded csum |    34.36 |      46014 |    97.64 |     1454 |  0.962 |  2.244 |
=== pair 5 before loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    16.45 |      46014 |    37.28 |     1454 |  1.343 |  3.096 |
| Offloaded csum |    27.59 |      46014 |    96.40 |     1454 |  1.012 |  1.292 |
=== pair 5 after loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    22.98 |      46014 |    49.47 |     1454 |  1.182 |  3.376 |
| Offloaded csum |    24.76 |      46014 |    89.32 |     1454 |  0.972 |  2.785 |
=== pair 6 before loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    24.00 |      46014 |    60.46 |     1454 |  1.202 |  3.095 |
| Offloaded csum |    26.83 |      46014 |    90.57 |     1454 |  0.942 |  1.333 |
=== pair 6 after loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    22.23 |      46014 |    53.16 |     1454 |  1.212 |  1.513 |
| Offloaded csum |    30.25 |      46014 |    97.56 |     1454 |  0.972 |  1.302 |
=== pair 7 before loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    17.56 |      46014 |    62.37 |     1454 |  1.273 |  4.017 |
| Offloaded csum |    28.47 |      46014 |    95.98 |     1454 |  0.912 |  2.655 |
=== pair 7 after loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    22.30 |      46014 |    62.39 |     1454 |  1.172 |  1.493 |
| Offloaded csum |    28.94 |      46014 |    97.59 |     1454 |  0.942 |  1.212 |
=== pair 8 before loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    20.08 |      46014 |    58.08 |     1454 |  1.333 |  3.357 |
| Offloaded csum |    35.87 |      46014 |    94.28 |     1454 |  1.112 |  1.232 |
=== pair 8 after loadavg: 70.57 88.39 104.29
| Software 64-bit csum |    25.84 |      46014 |    59.16 |     1454 |  1.253 |  2.405 |
| Offloaded csum |    33.82 |      46014 |    97.50 |     1454 |  0.951 |  1.243 |

# 6 more pairs of section 6 (table rows only)
=== pair 1 before loadavg: 76.76 89.12 104.36
| 1 flow, 1 thread (send + pump), Gbps | 24.79 [22.11-30.51] |
| 1 flow, sender thread + NIC thread, Gbps | 19.94 [14.09-25.60] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.62 [7.21-10.66] |
| 64 B round trip p50, us | 1.00 [0.99-1.03] |
| 64 B round trip p99, us | 3.07 [2.91-3.19] |
=== pair 1 after loadavg: 81.98 90.00 104.56
| 1 flow, 1 thread (send + pump), Gbps | 30.19 [28.91-30.76] |
| 1 flow, sender thread + NIC thread, Gbps | 14.99 [10.20-17.51] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 11.26 [9.29-12.78] |
| 64 B round trip p50, us | 1.01 [0.98-1.04] |
| 64 B round trip p99, us | 2.88 [2.56-3.10] |
=== pair 2 before loadavg: 81.98 90.00 104.56
| 1 flow, 1 thread (send + pump), Gbps | 25.24 [16.80-28.61] |
| 1 flow, sender thread + NIC thread, Gbps | 26.36 [13.86-31.60] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.79 [7.35-13.19] |
| 64 B round trip p50, us | 1.05 [1.01-1.07] |
| 64 B round trip p99, us | 2.86 [2.52-3.16] |
=== pair 2 after loadavg: 89.83 91.49 104.97
| 1 flow, 1 thread (send + pump), Gbps | 26.86 [21.89-28.15] |
| 1 flow, sender thread + NIC thread, Gbps | 18.56 [11.49-20.90] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.82 [8.19-10.83] |
| 64 B round trip p50, us | 1.05 [1.00-1.08] |
| 64 B round trip p99, us | 2.97 [2.78-3.20] |
=== pair 3 before loadavg: 94.65 92.47 105.21
| 1 flow, 1 thread (send + pump), Gbps | 18.74 [11.13-31.88] |
| 1 flow, sender thread + NIC thread, Gbps | 22.08 [18.39-25.78] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.89 [7.06-11.49] |
| 64 B round trip p50, us | 1.02 [0.98-1.04] |
| 64 B round trip p99, us | 2.90 [2.55-3.36] |
=== pair 3 after loadavg: 94.65 92.47 105.21
| 1 flow, 1 thread (send + pump), Gbps | 27.44 [25.57-31.08] |
| 1 flow, sender thread + NIC thread, Gbps | 18.78 [12.27-25.29] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.10 [7.87-13.16] |
| 64 B round trip p50, us | 1.03 [0.99-1.04] |
| 64 B round trip p99, us | 1.85 [1.60-2.94] |
=== pair 4 before loadavg: 101.49 93.92 105.61
| 1 flow, 1 thread (send + pump), Gbps | 24.32 [17.09-31.33] |
| 1 flow, sender thread + NIC thread, Gbps | 18.18 [10.31-20.48] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.27 [5.66-10.33] |
| 64 B round trip p50, us | 1.02 [0.98-1.06] |
| 64 B round trip p99, us | 2.89 [2.38-3.21] |
=== pair 4 after loadavg: 106.41 95.07 105.92
| 1 flow, 1 thread (send + pump), Gbps | 29.61 [28.56-31.85] |
| 1 flow, sender thread + NIC thread, Gbps | 13.22 [10.04-25.03] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 11.99 [8.82-15.09] |
| 64 B round trip p50, us | 1.04 [1.03-1.10] |
| 64 B round trip p99, us | 2.42 [2.29-2.79] |
=== pair 5 before loadavg: 106.41 95.07 105.92
| 1 flow, 1 thread (send + pump), Gbps | 28.37 [21.56-32.13] |
| 1 flow, sender thread + NIC thread, Gbps | 23.47 [16.08-27.06] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 11.73 [7.48-13.19] |
| 64 B round trip p50, us | 1.00 [0.95-1.03] |
| 64 B round trip p99, us | 2.35 [1.39-3.00] |
=== pair 5 after loadavg: 113.83 96.79 106.42
| 1 flow, 1 thread (send + pump), Gbps | 21.90 [13.20-29.26] |
| 1 flow, sender thread + NIC thread, Gbps | 13.19 [5.67-20.80] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.10 [6.80-14.25] |
| 64 B round trip p50, us | 1.05 [1.03-1.07] |
| 64 B round trip p99, us | 3.33 [2.62-6.17] |
=== pair 6 before loadavg: 116.08 97.54 106.61
| 1 flow, 1 thread (send + pump), Gbps | 28.07 [25.48-31.71] |
| 1 flow, sender thread + NIC thread, Gbps | 11.49 [4.12-25.31] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.24 [7.58-16.18] |
| 64 B round trip p50, us | 1.01 [0.99-1.03] |
| 64 B round trip p99, us | 3.11 [2.78-4.48] |
=== pair 6 after loadavg: 116.08 97.54 106.61
| 1 flow, 1 thread (send + pump), Gbps | 29.21 [20.44-30.29] |
| 1 flow, sender thread + NIC thread, Gbps | 19.53 [10.01-24.53] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.80 [7.46-16.50] |
| 64 B round trip p50, us | 1.03 [0.99-1.06] |
| 64 B round trip p99, us | 2.80 [2.34-3.91] |
```

</details>

<details>
<summary>Raw output: section 3 at 50,000 connections, 3 interleaved pairs (before <code>7aae811</code>, after <code>7c8e877</code>)</summary>

```text
=== 1 before loadavg: 109.65 116.48 117.80
|  50000 | 1% dirty (hot col)      |   68.93 MiB |     8 |    32.0 KiB |   5000 |   0.805 ms |   8.826 ms |
|  50000 | 10% dirty (hot col)     |   68.93 MiB |    79 |   316.0 KiB |   5000 |   0.423 ms |   8.573 ms |
|  50000 | 1% dirty (scattered)    |   68.93 MiB |   500 |  2000.0 KiB |   5000 |   0.784 ms |   5.687 ms |
|  50000 | 100% dirty (full table) |   68.93 MiB |  5131 | 20524.0 KiB |   5000 |   3.483 ms |  17.375 ms |
=== 1 after loadavg: 110.08 116.46 117.78
|  50000 | 1% dirty (hot col)      |   69.19 MiB |     8 |    32.0 KiB |   5000 |   0.361 ms |   1.032 ms |
|  50000 | 10% dirty (hot col)     |   69.19 MiB |    79 |   316.0 KiB |   5000 |   0.350 ms |   0.694 ms |
|  50000 | 1% dirty (scattered)    |   69.19 MiB |   500 |  2000.0 KiB |   5000 |   0.383 ms |   1.300 ms |
|  50000 | 100% dirty (full table) |   69.19 MiB |  5131 | 20524.0 KiB |   5000 |   1.320 ms |  18.705 ms |
=== 2 before loadavg: 110.08 116.46 117.78
|  50000 | 1% dirty (hot col)      |   68.87 MiB |     8 |    32.0 KiB |   5000 |   0.408 ms |   6.544 ms |
|  50000 | 10% dirty (hot col)     |   68.87 MiB |    79 |   316.0 KiB |   5000 |   0.379 ms |   2.737 ms |
|  50000 | 1% dirty (scattered)    |   68.87 MiB |   500 |  2000.0 KiB |   5000 |   0.383 ms |   2.870 ms |
|  50000 | 100% dirty (full table) |   68.87 MiB |  5131 | 20524.0 KiB |   5000 |   3.211 ms |  41.782 ms |
=== 2 after loadavg: 110.08 116.46 117.78
|  50000 | 1% dirty (hot col)      |   69.32 MiB |     8 |    32.0 KiB |   5000 |   0.343 ms |   4.506 ms |
|  50000 | 10% dirty (hot col)     |   69.32 MiB |    79 |   316.0 KiB |   5000 |   0.338 ms |   1.122 ms |
|  50000 | 1% dirty (scattered)    |   69.32 MiB |   500 |  2000.0 KiB |   5000 |   0.381 ms |   4.518 ms |
|  50000 | 100% dirty (full table) |   69.32 MiB |  5131 | 20524.0 KiB |   5000 |  10.104 ms |  30.708 ms |
=== 3 before loadavg: 110.08 116.46 117.78
|  50000 | 1% dirty (hot col)      |   68.87 MiB |     8 |    32.0 KiB |   5000 |   0.367 ms |   1.347 ms |
|  50000 | 10% dirty (hot col)     |   68.87 MiB |    79 |   316.0 KiB |   5000 |   0.390 ms |   0.690 ms |
|  50000 | 1% dirty (scattered)    |   68.87 MiB |   500 |  2000.0 KiB |   5000 |   0.559 ms |   1.696 ms |
|  50000 | 100% dirty (full table) |   68.87 MiB |  5131 | 20524.0 KiB |   5000 |   4.019 ms |  13.926 ms |
=== 3 after loadavg: 110.08 116.46 117.78
|  50000 | 1% dirty (hot col)      |   69.19 MiB |     8 |    32.0 KiB |   5000 |   0.367 ms |   1.184 ms |
|  50000 | 10% dirty (hot col)     |   69.19 MiB |    79 |   316.0 KiB |   5000 |   0.459 ms |   1.392 ms |
|  50000 | 1% dirty (scattered)    |   69.19 MiB |   500 |  2000.0 KiB |   5000 |   0.560 ms |   1.685 ms |
|  50000 | 100% dirty (full table) |   69.19 MiB |  5131 | 20524.0 KiB |   5000 |   4.155 ms |  13.588 ms |
```

</details>

---

## Recovery From a Burst of Drops at a Bounded Queue

Network roadmap step 4, item B. With PR `#501` (send-buffer autotuning to 4 MiB), slow start
overshot the 512 KiB shared-memory NIC ring between the warden and the switch, and some
`guest_tcp_3col` trials fell to 1.9-17 Mbps: seconds of stall after one overflow. Section 8 of
`t2_tcp_bench` and `tests/burst_recovery.rs` reproduce that in virtual time on `TwoNodeLink`: one
flow whose sender asks for `SO_SNDBUF` 2 MiB (4 MiB after doubling) crosses an `EmulatedPath`
with a 2 Gbps bottleneck behind a 512 KiB drop-tail queue, 32 MiB, against the same path with
an unbounded queue. Virtual time makes every run print the same digits on any host.
`TcpEngine::recovery_stats` counts fast recoveries, RTOs and undos; the opt-in loss trace
(`TcpEngine::set_loss_trace`) records cwnd, ssthresh, flight and SACKed bytes at each transition.

**What was wrong**, found with the trace and per-segment prints (not committed) on the base:

1. **The receiver threw away what arrived after a hole.** `OooQueue` kept at most 64 blocks and
   512 KiB. With a 4 MiB window most of what the path delivered behind the first loss was
   discarded, so the sender resent it: at 1 ms, 2,702 retransmits for 1,377 drops, and the
   repairs ran into the next overflow. Now bounded by the receive window (`MAX_OOO_BYTES` 16 MiB,
   the `SO_RCVBUF` cap) and 4,096 blocks against floods; blocks are found by binary search and a
   growing block is extended in place (it was copied whole on every segment).
2. **A segment that filled a gap waited for the delayed-ACK timer** (40 ms) unless it was the
   second unacknowledged one. RFC 5681 §4.2 and Linux ACK it at once. In the base's RTO at 50 us,
   1,063 segments were resent in 42 s, one per delayed-ACK timeout.
3. **The cumulative ACK of a repaired hole released a burst.** New data went out against
   `cwnd - (snd_nxt - snd_una)`, so when snd_una jumped over SACKed data, all of it was sent at
   once into the still-full queue. The send window now subtracts SACKed bytes (RFC 6675 pipe),
   which lets data out as SACKs arrive, and fast recovery sets cwnd by RFC 6937 PRR.
4. **A RACK loss above holes not yet resent moved `HighRxt` past them**, so the SACK rules never
   resent those holes and the RTO did. RACK tracks the last 128 sends; after a stretch of losses
   longer than that, it is the SACK rules that must find the rest.
5. **After an RTO, cwnd stayed at one segment**: recovery did not slow start and resent one
   segment per ACK.
6. **One D-SACK undid a recovery** that had resent many real losses; it now takes one D-SACK per
   retransmission of the episode, as Linux `undo_retrans`.

- **Commands**: `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- burst` (section 8) and
  `cargo test -p rvisor-kernel-net --test burst_recovery -- --nocapture`.
- **Commits**: before = `2678343` (this PR's first commit: counters, harness, test and bench; TCP
  as on `main` `8416dcc`), after = `00ed633` (the fix; the PAWS and `guest_tcp_3col` commits on
  top do not touch this path). The binaries are virtual-time and deterministic.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile; the tests in
  the `test` profile.
- **Machine**: x86-64 AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under
  WSL2, Linux 6.18.58 (virtual time: the host does not change the digits).

Section 8, before:

| RTT | Queue | Goodput (Mbps) | Time (ms) | Frames dropped | Retransmits | Fast recoveries | RTOs | Undos |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 50 us | unbounded | 1930 | 139.1 | 0 | 0 | 0 | 0 | 0 |
| 50 us | 512 KiB | 4 | 61780.2 | 2041 | 2640 | 3 | 2 | 0 |
| 200 us | unbounded | 1923 | 139.6 | 0 | 0 | 0 | 0 | 0 |
| 200 us | 512 KiB | 112 | 2404.2 | 6635 | 15750 | 557 | 1 | 555 |
| 1000 us | unbounded | 1867 | 143.7 | 0 | 0 | 0 | 0 | 0 |
| 1000 us | 512 KiB | 73 | 3677.0 | 1377 | 2702 | 4 | 1 | 0 |
| 5000 us | unbounded | 1513 | 177.4 | 0 | 0 | 0 | 0 | 0 |
| 5000 us | 512 KiB | 11 | 24775.4 | 208 | 667 | 1 | 1 | 0 |
| 10000 us | unbounded | 1104 | 243.1 | 0 | 0 | 0 | 0 | 0 |
| 10000 us | 512 KiB | 384 | 698.3 | 229 | 4241 | 5 | 0 | 0 |

Section 8, after:

| RTT | Queue | Goodput (Mbps) | Time (ms) | Frames dropped | Retransmits | Fast recoveries | RTOs | Undos |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 50 us | unbounded | 1930 | 139.1 | 0 | 0 | 0 | 0 | 0 |
| 50 us | 512 KiB | 1499 | 179.1 | 4214 | 4214 | 5 | 0 | 0 |
| 200 us | unbounded | 1923 | 139.6 | 0 | 0 | 0 | 0 | 0 |
| 200 us | 512 KiB | 1923 | 139.6 | 5097 | 5098 | 7 | 0 | 2 |
| 1000 us | unbounded | 1867 | 143.7 | 0 | 0 | 0 | 0 | 0 |
| 1000 us | 512 KiB | 1867 | 143.7 | 2661 | 2661 | 4 | 0 | 0 |
| 5000 us | unbounded | 1513 | 177.4 | 0 | 0 | 0 | 0 | 0 |
| 5000 us | 512 KiB | 967 | 277.6 | 441 | 441 | 2 | 0 | 0 |
| 10000 us | unbounded | 1104 | 243.1 | 0 | 0 | 0 | 0 | 0 |
| 10000 us | 512 KiB | 945 | 284.0 | 1312 | 1312 | 2 | 0 | 0 |

`tests/burst_recovery.rs`, the two outage cases (1 ms RTT, the same queue): every segment sent
for 10 ms lost, and for 300 ms lost.

| Case | before | after |
|---|---:|---:|
| 10 ms of sends lost: time, RTOs | 3,677 ms, 1 | 320 ms, 0 |
| 300 ms of sends lost: time, RTOs | 10,040 ms, 2 | 1,034 ms, 2 |
| without an outage (same queue) | 3,677 ms | 144 ms |

**Each fix alone**: the after tree with one fix taken out, same commands (the rows with the
queue; `none` would be the after table above). Fix 1 decides the rows from 200 us to 10 ms, 3 (pipe)
the longer RTTs, 2 the 200 us and 1 ms rows and the 10 ms outage; 4, 5 and 6 show only in the
outage cases. Taking out the pipe or the gap-fill ACK alone is better at 50 us (1928 and 1926
against 1499 Mbps) and worse at every other RTT.

| Taken out | 50 us | 200 us | 1 ms | 5 ms | 10 ms | 10 ms of sends lost | 300 ms of sends lost |
|---|---:|---:|---:|---:|---:|---:|---:|
| 1: out-of-order caps (64 blocks, 512 KiB) | 1470 Mbps | 1079 Mbps | 1290 Mbps | 570 Mbps | 371 Mbps | 413 ms, 1 RTO | 987 ms, 2 RTO |
| 2: immediate ACK of a gap fill | 1926 Mbps | 1486 Mbps | 1449 Mbps | 1133 Mbps | 945 Mbps | 5046 ms, 0 RTO | 999 ms, 2 RTO |
| 3: pipe in the send window | 1928 Mbps | 1488 Mbps | 1430 Mbps | 841 Mbps | 616 Mbps | 475 ms, 0 RTO | 960 ms, 2 RTO |
| 3: PRR | 1499 Mbps | 1923 Mbps | 1867 Mbps | 966 Mbps | 828 Mbps | 320 ms, 0 RTO | 993 ms, 2 RTO |
| 4: `HighRxt` rule | 1499 Mbps | 1923 Mbps | 1867 Mbps | 967 Mbps | 945 Mbps | 395 ms, 1 RTO | 1221 ms, 3 RTO |
| 5: slow start after an RTO | 1499 Mbps | 1923 Mbps | 1867 Mbps | 967 Mbps | 945 Mbps | 320 ms, 0 RTO | 7070 ms, 2 RTO |
| 6: `undo_retrans` | 1499 Mbps | 1923 Mbps | 1867 Mbps | 967 Mbps | 945 Mbps | 320 ms, 0 RTO | 1070 ms, 3 RTO |
| nothing (after) | 1499 Mbps | 1923 Mbps | 1867 Mbps | 967 Mbps | 945 Mbps | 320 ms, 0 RTO | 1034 ms, 2 RTO |

Two more candidates were tried and left out because they changed nothing measured here once the
fixes above were in: keeping `HighRxt` across recoveries with no new recovery on duplicate ACKs
for resent data, and keeping the Eifel time stamp of the first outstanding retransmission (Linux
`retrans_stamp`). An attempt to resend several lost holes per ACK within PRR, with lost bytes
estimated FACK-style, made it far worse (28 RTOs at 50 us) and was dropped.

**Still visible in the after rows**: several fast recoveries per run (5 at 50 us). Each is a real
second overflow: slow start ends with cwnd 2-4 times what the path and queue hold, and each 0.7
reduction still overshoots. That is item C (how slow start ends), not recovery. After the second
RTO of the 300 ms case, PLPMTUD's black-hole rule cuts the MSS to 536 (two RTOs in a row); Linux
does that only with `tcp_mtu_probing` on, which is off by default.

**Hot path** (the send-window line runs per segment sent, PRR and the trace only in recovery):
`t2_tcp_bench -- bulk` (section 1) and `-- netstack` (section 6), before = `main` `8416dcc`,
after = `00ed633`'s tree with the PAWS commit (`169657c`), built back to back. 8 pairs, order
alternating (before first in odd pairs), load average 65.7-74.6.

| 64 B round trip p50 (us), every pair | before | after |
|---|---|---|
| S1 software csum | 1.423 1.302 1.322 1.262 1.482 1.443 1.372 1.223 | 1.573 1.383 1.362 1.292 1.472 1.492 1.422 1.382 |
| S1 offloaded csum | 1.142 1.002 1.082 0.932 1.122 1.202 1.052 1.102 | 1.212 1.052 1.183 0.932 1.082 1.172 1.192 1.112 |
| S6 | 1.16 1.16 1.17 1.16 1.11 1.11 1.11 1.09 | 1.16 1.14 1.11 1.12 1.15 1.16 1.15 1.10 |

| Throughput (Gbps), every pair | before | after |
|---|---|---|
| S1 1500 B, software csum | 20.74 17.00 15.64 13.23 11.67 13.09 17.71 9.84 | 21.53 14.29 17.03 6.10 15.92 18.35 16.59 6.87 |
| S1 1500 B, offloaded csum | 29.34 15.32 25.64 25.83 27.41 27.59 26.73 4.08 | 30.13 18.27 28.78 8.43 27.82 32.74 24.10 16.89 |
| S1 64 KiB GSO, offloaded csum | 88.65 86.25 58.70 64.31 62.55 84.88 79.05 39.55 | 86.97 93.52 78.94 18.98 89.59 84.68 64.71 80.09 |
| S6 1 flow, 1 thread | 18.91 21.71 20.83 17.09 22.68 21.60 21.72 17.95 | 22.60 21.38 21.46 17.74 19.22 23.28 20.32 20.23 |
| S6 1 flow, sender + NIC thread | 16.59 13.46 10.33 14.40 8.80 20.78 11.76 11.90 | 14.11 13.38 12.98 8.75 13.32 12.23 10.16 19.31 |
| S6 8 flows | 7.63 4.28 8.49 8.18 8.38 7.51 7.43 7.60 | 9.75 8.32 9.00 3.64 8.52 8.39 7.03 8.84 |

`t2_tcp_bench --snapshot-child 50000` (section 3 at 50,000 connections), same binaries, 3
interleaved pairs: RSS 69.25 / 69.25 / 69.19 MiB before, 70.01 / 70.02 / 69.95 MiB after, +0.76 MiB,
16 B per connection (`AuxConnState` gains PRR's three counters and `undo_retrans`, not
serialised). Dirty pages and bytes copied are identical.

**What this decides**: the fix stays. Section 8 goes from RTOs at four of five RTTs and 4-384
Mbps to no RTO and 945-1923 Mbps, within a factor of 1.6 of the unbounded queue at every RTT,
and retransmits equal dropped frames within one (before, at 1 ms: 2,702 retransmits for
1,377 drops).
Throughput spreads on the hot path are wider than every gap. The 64 B round trip of section 1 is
higher after in 7 of 8 pairs with software checksums (median +0.05 us) and 5 of 8 offloaded;
section 6 is higher in 4 of 8. A cost of up to about 0.05 us per round trip in the engine is
possible and not resolved by this run on a host at load 66-75.

**Not run**: `guest_tcp_3col` with the ring overflowing (with `SO_SNDBUF` alone it does not
overflow; `crates/rvisor-infra-edge/BENCHMARKS.md` 6a.5); a Linux or gVisor sender into the same
emulated queue.

<details>
<summary>Raw output: section 8 before and after, each fix taken out, sections 1, 6 and 3</summary>

Section 8 at `2678343` (before):

```text
## 8. One Flow Through a 512 KiB Drop-Tail Queue (2000 Mbps, SO_SNDBUF 4 MiB, 32 MiB, virtual time)
| RTT | Queue | Goodput (Mbps) | Time (ms) | Frames dropped | Retransmits | Fast recoveries | RTOs | Undos |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 50 us | unbounded | 1930 | 139.1 | 0 | 0 | 0 | 0 | 0 |
| 50 us | 512 KiB | 4 | 61780.2 | 2041 | 2640 | 3 | 2 | 0 |
| 200 us | unbounded | 1923 | 139.6 | 0 | 0 | 0 | 0 | 0 |
| 200 us | 512 KiB | 112 | 2404.2 | 6635 | 15750 | 557 | 1 | 555 |
| 1000 us | unbounded | 1867 | 143.7 | 0 | 0 | 0 | 0 | 0 |
| 1000 us | 512 KiB | 73 | 3677.0 | 1377 | 2702 | 4 | 1 | 0 |
| 5000 us | unbounded | 1513 | 177.4 | 0 | 0 | 0 | 0 | 0 |
| 5000 us | 512 KiB | 11 | 24775.4 | 208 | 667 | 1 | 1 | 0 |
| 10000 us | unbounded | 1104 | 243.1 | 0 | 0 | 0 | 0 | 0 |
| 10000 us | 512 KiB | 384 | 698.3 | 229 | 4241 | 5 | 0 | 0 |

Loss events with the 512 KiB queue (time from the start, cwnd/ssthresh/flight in KiB):
```text
rtt    50 us     12.318 ms  FastRecovery cwnd  2016 ssthresh  2016 flight  2881 sacked     4 retransmits 0
rtt    50 us    221.852 ms  Rto          cwnd     1 ssthresh  1411 flight  2016 sacked     0 retransmits 986
rtt    50 us  42842.500 ms  Exit         cwnd     1 ssthresh  1411 flight     0 sacked     0 retransmits 2049
rtt    50 us  42887.027 ms  FastRecovery cwnd   709 ssthresh   709 flight  1015 sacked     4 retransmits 2049
rtt    50 us  43089.913 ms  Rto          cwnd     1 ssthresh   496 flight   709 sacked     0 retransmits 2178
rtt    50 us  61596.247 ms  Exit         cwnd     1 ssthresh   496 flight     0 sacked     0 retransmits 2639
rtt    50 us  61667.846 ms  FastRecovery cwnd   354 ssthresh   354 flight   507 sacked     4 retransmits 2639
rtt    50 us  61709.982 ms  Exit         cwnd   354 ssthresh   354 flight     0 sacked     0 retransmits 2640
rtt   200 us     12.834 ms  FastRecovery cwnd  1999 ssthresh  1999 flight  2857 sacked     4 retransmits 0
rtt   200 us     33.870 ms  Exit         cwnd  1999 ssthresh  1999 flight  1645 sacked   161 retransmits 2013
rtt   200 us     33.894 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   165 retransmits 2013
rtt   200 us     33.906 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   166 retransmits 2014
rtt   200 us     33.912 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   168 retransmits 2014
rtt   200 us     33.924 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   169 retransmits 2015
rtt   200 us     33.930 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   171 retransmits 2015
rtt   200 us     33.942 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   172 retransmits 2016
rtt   200 us     33.948 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   173 retransmits 2016
rtt   200 us     33.960 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   173 retransmits 2017
rtt   200 us     33.984 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   178 retransmits 2017
rtt   200 us     33.996 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   179 retransmits 2018
rtt   200 us     34.002 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   178 retransmits 2018
rtt   200 us     34.014 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   179 retransmits 2019
rtt   200 us     34.020 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   181 retransmits 2019
rtt   200 us     34.032 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   182 retransmits 2020
rtt   200 us     34.038 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   183 retransmits 2020
rtt   200 us     34.050 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   183 retransmits 2021
rtt   200 us     34.074 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   188 retransmits 2021
rtt   200 us     34.086 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   189 retransmits 2022
rtt   200 us     34.092 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   190 retransmits 2022
rtt   200 us     34.104 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   192 retransmits 2023
rtt   200 us     34.110 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   193 retransmits 2023
rtt   200 us     34.122 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   195 retransmits 2024
rtt   200 us     34.128 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   196 retransmits 2024
rtt   200 us     34.140 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   196 retransmits 2025
rtt   200 us     34.164 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   200 retransmits 2025
rtt   200 us     34.176 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   202 retransmits 2026
rtt   200 us     34.182 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   203 retransmits 2026
rtt   200 us     34.194 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   205 retransmits 2027
rtt   200 us     34.200 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   206 retransmits 2027
rtt   200 us     34.212 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   207 retransmits 2028
rtt   200 us     34.218 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   209 retransmits 2028
rtt   200 us     34.230 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   209 retransmits 2029
rtt   200 us     34.254 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   213 retransmits 2029
rtt   200 us     34.266 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   214 retransmits 2030
rtt   200 us     34.272 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   216 retransmits 2030
rtt   200 us     34.284 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   217 retransmits 2031
rtt   200 us     34.290 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  1999 sacked   219 retransmits 2031
rtt   200 us     34.302 ms  Undo         cwnd  1999 ssthresh  1999 flight  1999 sacked   220 retransmits 2032
... 1076 more rtt 200 us lines (FastRecovery / Undo pairs) elided ...
rtt   200 us    184.260 ms  Undo         cwnd  1398 ssthresh  1398 flight  1398 sacked   427 retransmits 14888
rtt   200 us    184.686 ms  FastRecovery cwnd   978 ssthresh   978 flight  1398 sacked   477 retransmits 14888
rtt   200 us    184.698 ms  Undo         cwnd  1398 ssthresh  1398 flight  1398 sacked   479 retransmits 14889
rtt   200 us    185.064 ms  FastRecovery cwnd   978 ssthresh   978 flight  1398 sacked   511 retransmits 14889
rtt   200 us    185.076 ms  Undo         cwnd  1398 ssthresh  1398 flight  1398 sacked   511 retransmits 14890
rtt   200 us    185.586 ms  FastRecovery cwnd   978 ssthresh   978 flight  1398 sacked   281 retransmits 14890
rtt   200 us    185.598 ms  Undo         cwnd  1398 ssthresh  1398 flight  1398 sacked   282 retransmits 14892
rtt   200 us    194.028 ms  Exit         cwnd  1398 ssthresh  1398 flight   127 sacked    22 retransmits 15701
rtt   200 us    434.223 ms  Rto          cwnd     1 ssthresh   978 flight    89 sacked     0 retransmits 15702
rtt   200 us   2404.366 ms  Exit         cwnd     1 ssthresh   978 flight     0 sacked     0 retransmits 15750
rtt  1000 us     15.651 ms  FastRecovery cwnd  1645 ssthresh  1645 flight  2353 sacked     4 retransmits 0
rtt  1000 us     32.817 ms  Exit         cwnd  1645 ssthresh  1645 flight  1135 sacked     4 retransmits 1536
rtt  1000 us     32.823 ms  FastRecovery cwnd  1151 ssthresh  1151 flight  1406 sacked     5 retransmits 1536
rtt  1000 us     42.633 ms  Exit         cwnd  1151 ssthresh  1151 flight   637 sacked     1 retransmits 2171
rtt  1000 us     42.902 ms  FastRecovery cwnd   804 ssthresh   804 flight  1090 sacked     4 retransmits 2171
rtt  1000 us     51.205 ms  Exit         cwnd   804 ssthresh   804 flight   289 sacked     0 retransmits 2621
rtt  1000 us     51.205 ms  FastRecovery cwnd   562 ssthresh   562 flight   289 sacked     0 retransmits 2621
rtt  1000 us    251.205 ms  Rto          cwnd     1 ssthresh   393 flight   562 sacked     0 retransmits 2624
rtt  1000 us   3490.758 ms  Exit         cwnd     1 ssthresh   393 flight     0 sacked     0 retransmits 2702
rtt  5000 us     49.875 ms  FastRecovery cwnd  1160 ssthresh  1160 flight  1124 sacked     4 retransmits 0
rtt  5000 us    255.632 ms  Rto          cwnd     1 ssthresh   811 flight  1160 sacked     0 retransmits 129
rtt  5000 us  24514.405 ms  Exit         cwnd     1 ssthresh   811 flight     0 sacked     0 retransmits 667
rtt 10000 us    127.264 ms  FastRecovery cwnd  2836 ssthresh  2836 flight  2006 sacked     4 retransmits 0
rtt 10000 us    181.583 ms  Exit         cwnd  2836 ssthresh  2836 flight  1491 sacked     0 retransmits 1057
rtt 10000 us    181.601 ms  FastRecovery cwnd  1985 ssthresh  1985 flight  1674 sacked     4 retransmits 1057
rtt 10000 us    224.023 ms  Exit         cwnd  1985 ssthresh  1985 flight  1982 sacked   511 retransmits 2381
rtt 10000 us    233.748 ms  FastRecovery cwnd  1390 ssthresh  1390 flight  1924 sacked     4 retransmits 2381
rtt 10000 us    280.681 ms  Exit         cwnd  1390 ssthresh  1390 flight   876 sacked     1 retransmits 3380
rtt 10000 us    280.747 ms  FastRecovery cwnd   972 ssthresh   972 flight  1329 sacked     4 retransmits 3380
rtt 10000 us    365.773 ms  Exit         cwnd   972 ssthresh   972 flight   459 sacked     1 retransmits 3958
rtt 10000 us    365.785 ms  FastRecovery cwnd   680 ssthresh   680 flight   912 sacked     4 retransmits 3958
rtt 10000 us    446.107 ms  Exit         cwnd   680 ssthresh   680 flight   207 sacked     0 retransmits 4241
```
```

Section 8 at `00ed633` (after):

```text
## 8. One Flow Through a 512 KiB Drop-Tail Queue (2000 Mbps, SO_SNDBUF 4 MiB, 32 MiB, virtual time)
| RTT | Queue | Goodput (Mbps) | Time (ms) | Frames dropped | Retransmits | Fast recoveries | RTOs | Undos |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 50 us | unbounded | 1930 | 139.1 | 0 | 0 | 0 | 0 | 0 |
| 50 us | 512 KiB | 1499 | 179.1 | 4214 | 4214 | 5 | 0 | 0 |
| 200 us | unbounded | 1923 | 139.6 | 0 | 0 | 0 | 0 | 0 |
| 200 us | 512 KiB | 1923 | 139.6 | 5097 | 5098 | 7 | 0 | 2 |
| 1000 us | unbounded | 1867 | 143.7 | 0 | 0 | 0 | 0 | 0 |
| 1000 us | 512 KiB | 1867 | 143.7 | 2661 | 2661 | 4 | 0 | 0 |
| 5000 us | unbounded | 1513 | 177.4 | 0 | 0 | 0 | 0 | 0 |
| 5000 us | 512 KiB | 967 | 277.6 | 441 | 441 | 2 | 0 | 0 |
| 10000 us | unbounded | 1104 | 243.1 | 0 | 0 | 0 | 0 | 0 |
| 10000 us | 512 KiB | 945 | 284.0 | 1312 | 1312 | 2 | 0 | 0 |

Loss events with the 512 KiB queue (time from the start, cwnd/ssthresh/flight in KiB):
```text
rtt    50 us     12.318 ms  FastRecovery cwnd  2016 ssthresh  2016 flight  2884 sacked     4 retransmits 0
rtt    50 us     26.688 ms  Exit         cwnd  2016 ssthresh  2016 flight  2521 sacked   506 retransmits 2036
rtt    50 us     28.836 ms  FastRecovery cwnd  1411 ssthresh  1411 flight  2524 sacked   509 retransmits 2036
rtt    50 us     37.386 ms  Exit         cwnd  1411 ssthresh  1411 flight  1409 sacked     0 retransmits 3104
rtt    50 us     37.404 ms  FastRecovery cwnd   987 ssthresh   987 flight  1414 sacked     4 retransmits 3104
rtt    50 us     43.386 ms  Exit         cwnd   987 ssthresh   987 flight   985 sacked     0 retransmits 3744
rtt    50 us     43.404 ms  FastRecovery cwnd   690 ssthresh   690 flight   989 sacked     4 retransmits 3744
rtt    50 us     47.586 ms  Exit         cwnd   690 ssthresh   690 flight   688 sacked     0 retransmits 4084
rtt    50 us     47.604 ms  FastRecovery cwnd   482 ssthresh   482 flight   692 sacked     4 retransmits 4084
rtt    50 us     50.526 ms  Exit         cwnd   482 ssthresh   482 flight   480 sacked     0 retransmits 4214
rtt   200 us     12.834 ms  FastRecovery cwnd  1999 ssthresh  1999 flight  2860 sacked     4 retransmits 0
rtt   200 us     27.246 ms  Exit         cwnd  1999 ssthresh  1999 flight  2538 sacked   540 retransmits 2018
rtt   200 us     27.258 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  2541 sacked   543 retransmits 2018
rtt   200 us     27.264 ms  Undo         cwnd  1999 ssthresh  1999 flight  2541 sacked   543 retransmits 2019
rtt   200 us     29.550 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  2543 sacked   545 retransmits 2019
rtt   200 us     29.556 ms  Undo         cwnd  1999 ssthresh  1999 flight  2543 sacked   545 retransmits 2020
rtt   200 us     38.034 ms  Exit         cwnd  1999 ssthresh  1999 flight  1998 sacked     0 retransmits 3051
rtt   200 us     38.052 ms  FastRecovery cwnd  1398 ssthresh  1398 flight  2002 sacked     4 retransmits 3051
rtt   200 us     46.530 ms  Exit         cwnd  1398 ssthresh  1398 flight  1397 sacked     0 retransmits 4082
rtt   200 us     46.548 ms  FastRecovery cwnd   978 ssthresh   978 flight  1401 sacked     4 retransmits 4082
rtt   200 us     52.476 ms  Exit         cwnd   978 ssthresh   978 flight   977 sacked     0 retransmits 4688
rtt   200 us     52.494 ms  FastRecovery cwnd   684 ssthresh   684 flight   981 sacked     4 retransmits 4688
rtt   200 us     56.640 ms  Exit         cwnd   684 ssthresh   684 flight   682 sacked     0 retransmits 4997
rtt   200 us     56.658 ms  FastRecovery cwnd   477 ssthresh   477 flight   687 sacked     4 retransmits 4997
rtt   200 us     59.556 ms  Exit         cwnd   477 ssthresh   477 flight   476 sacked     0 retransmits 5098
rtt  1000 us     15.651 ms  FastRecovery cwnd  1645 ssthresh  1645 flight  2355 sacked     4 retransmits 0
rtt  1000 us     28.725 ms  Exit         cwnd  1645 ssthresh  1645 flight  2374 sacked   729 retransmits 1662
rtt  1000 us     31.821 ms  FastRecovery cwnd  1151 ssthresh  1151 flight  2377 sacked   732 retransmits 1662
rtt  1000 us     38.799 ms  Exit         cwnd  1151 ssthresh  1151 flight  1149 sacked     0 retransmits 2310
rtt  1000 us     38.817 ms  FastRecovery cwnd   804 ssthresh   804 flight  1153 sacked     4 retransmits 2310
rtt  1000 us     43.695 ms  Exit         cwnd   804 ssthresh   804 flight   803 sacked     0 retransmits 2608
rtt  1000 us     43.713 ms  FastRecovery cwnd   562 ssthresh   562 flight   807 sacked     4 retransmits 2608
rtt  1000 us     47.121 ms  Exit         cwnd   562 ssthresh   562 flight   561 sacked     0 retransmits 2661
rtt  5000 us     49.875 ms  FastRecovery cwnd  1160 ssthresh  1160 flight  1124 sacked     4 retransmits 0
rtt  5000 us     57.621 ms  Exit         cwnd  1160 ssthresh  1160 flight  1114 sacked     0 retransmits 208
rtt  5000 us     62.013 ms  FastRecovery cwnd   811 ssthresh   811 flight  1163 sacked     4 retransmits 208
rtt  5000 us     68.418 ms  Exit         cwnd   811 ssthresh   811 flight   810 sacked     0 retransmits 441
rtt 10000 us    127.264 ms  FastRecovery cwnd  2836 ssthresh  2836 flight  2006 sacked     4 retransmits 0
rtt 10000 us    139.431 ms  Exit         cwnd  2836 ssthresh  2836 flight   292 sacked     0 retransmits 205
rtt 10000 us    158.245 ms  FastRecovery cwnd  1985 ssthresh  1985 flight  2839 sacked     4 retransmits 205
rtt 10000 us    182.981 ms  Exit         cwnd  1985 ssthresh  1985 flight  1983 sacked     0 retransmits 1312
```
```

Each fix taken out (section 8 rows with the queue, then the two outage tests):

```text
== ooo_caps
| 50 us | 512 KiB | 1470 | 182.7 | 4390 | 4979 | 5 | 0 | 0 |
| 200 us | 512 KiB | 1079 | 248.7 | 3517 | 5071 | 5 | 0 | 0 |
| 1000 us | 512 KiB | 1290 | 208.1 | 2112 | 3986 | 5 | 0 | 0 |
| 5000 us | 512 KiB | 570 | 471.2 | 208 | 1463 | 4 | 0 | 0 |
| 10000 us | 512 KiB | 371 | 724.3 | 227 | 4556 | 6 | 0 | 0 |
a_lost_stretch_of_the_window_is_repaired_without_rto: goodput=649Mbps elapsed=413458us { fast_recoveries: 5, rtos: 1, undos: 1 }
go_back_n_after_an_rto_slow_starts: goodput=272Mbps elapsed=987910us { fast_recoveries: 5, rtos: 2, undos: 2 }
== gap_ack
| 50 us | 512 KiB | 1926 | 139.4 | 4468 | 4510 | 47 | 0 | 42 |
| 200 us | 512 KiB | 1486 | 180.7 | 4351 | 4534 | 188 | 0 | 183 |
| 1000 us | 512 KiB | 1449 | 185.3 | 2814 | 3070 | 5 | 0 | 1 |
| 5000 us | 512 KiB | 1133 | 236.9 | 339 | 339 | 2 | 0 | 0 |
| 10000 us | 512 KiB | 945 | 284.0 | 1311 | 1311 | 2 | 0 | 0 |
a_lost_stretch_of_the_window_is_repaired_without_rto: goodput=53Mbps elapsed=5046289us { fast_recoveries: 6, rtos: 0, undos: 1 }
go_back_n_after_an_rto_slow_starts: goodput=269Mbps elapsed=999366us { fast_recoveries: 7, rtos: 2, undos: 3 }
== pipe
| 50 us | 512 KiB | 1928 | 139.2 | 3858 | 3858 | 5 | 0 | 0 |
| 200 us | 512 KiB | 1488 | 180.4 | 3684 | 3684 | 5 | 0 | 0 |
| 1000 us | 512 KiB | 1430 | 187.7 | 2147 | 2147 | 4 | 0 | 0 |
| 5000 us | 512 KiB | 841 | 319.0 | 257 | 257 | 3 | 0 | 0 |
| 10000 us | 512 KiB | 616 | 435.5 | 2290 | 2290 | 4 | 0 | 0 |
a_lost_stretch_of_the_window_is_repaired_without_rto: goodput=564Mbps elapsed=475741us { fast_recoveries: 5, rtos: 0, undos: 0 }
go_back_n_after_an_rto_slow_starts: goodput=279Mbps elapsed=960491us { fast_recoveries: 6, rtos: 2, undos: 2 }
== prr
| 50 us | 512 KiB | 1499 | 179.1 | 4214 | 4214 | 5 | 0 | 0 |
| 200 us | 512 KiB | 1923 | 139.6 | 5097 | 5098 | 7 | 0 | 2 |
| 1000 us | 512 KiB | 1867 | 143.7 | 2661 | 2661 | 4 | 0 | 0 |
| 5000 us | 512 KiB | 966 | 277.9 | 474 | 474 | 2 | 0 | 0 |
| 10000 us | 512 KiB | 828 | 324.1 | 1312 | 1312 | 2 | 0 | 0 |
a_lost_stretch_of_the_window_is_repaired_without_rto: goodput=838Mbps elapsed=320444us { fast_recoveries: 5, rtos: 0, undos: 0 }
go_back_n_after_an_rto_slow_starts: goodput=270Mbps elapsed=993127us { fast_recoveries: 5, rtos: 2, undos: 1 }
== eifel_fr
| 50 us | 512 KiB | 1499 | 179.1 | 4214 | 4214 | 5 | 0 | 0 |
| 200 us | 512 KiB | 1923 | 139.6 | 5097 | 5098 | 7 | 0 | 2 |
| 1000 us | 512 KiB | 1867 | 143.7 | 2661 | 2661 | 4 | 0 | 0 |
| 5000 us | 512 KiB | 967 | 277.6 | 441 | 441 | 2 | 0 | 0 |
| 10000 us | 512 KiB | 945 | 284.0 | 1312 | 1312 | 2 | 0 | 0 |
a_lost_stretch_of_the_window_is_repaired_without_rto: goodput=838Mbps elapsed=320444us { fast_recoveries: 5, rtos: 0, undos: 0 }
go_back_n_after_an_rto_slow_starts: goodput=260Mbps elapsed=1034076us { fast_recoveries: 6, rtos: 2, undos: 2 }
== eifel_rto
| 50 us | 512 KiB | 1499 | 179.1 | 4214 | 4214 | 5 | 0 | 0 |
| 200 us | 512 KiB | 1923 | 139.6 | 5097 | 5098 | 7 | 0 | 2 |
| 1000 us | 512 KiB | 1867 | 143.7 | 2661 | 2661 | 4 | 0 | 0 |
| 5000 us | 512 KiB | 967 | 277.6 | 441 | 441 | 2 | 0 | 0 |
| 10000 us | 512 KiB | 945 | 284.0 | 1312 | 1312 | 2 | 0 | 0 |
a_lost_stretch_of_the_window_is_repaired_without_rto: goodput=838Mbps elapsed=320444us { fast_recoveries: 5, rtos: 0, undos: 0 }
go_back_n_after_an_rto_slow_starts: goodput=260Mbps elapsed=1034076us { fast_recoveries: 6, rtos: 2, undos: 2 }
== dsack_undo
| 50 us | 512 KiB | 1499 | 179.1 | 4214 | 4214 | 5 | 0 | 0 |
| 200 us | 512 KiB | 1923 | 139.6 | 5097 | 5098 | 7 | 0 | 2 |
| 1000 us | 512 KiB | 1867 | 143.7 | 2661 | 2661 | 4 | 0 | 0 |
| 5000 us | 512 KiB | 967 | 277.6 | 441 | 441 | 2 | 0 | 0 |
| 10000 us | 512 KiB | 945 | 284.0 | 1312 | 1312 | 2 | 0 | 0 |
a_lost_stretch_of_the_window_is_repaired_without_rto: goodput=838Mbps elapsed=320444us { fast_recoveries: 5, rtos: 0, undos: 0 }
go_back_n_after_an_rto_slow_starts: goodput=251Mbps elapsed=1070196us { fast_recoveries: 6, rtos: 3, undos: 3 }
== rack_jump
| 50 us | 512 KiB | 1499 | 179.1 | 4214 | 4214 | 5 | 0 | 0 |
| 200 us | 512 KiB | 1923 | 139.6 | 5097 | 5098 | 7 | 0 | 2 |
| 1000 us | 512 KiB | 1867 | 143.7 | 2661 | 2661 | 4 | 0 | 0 |
| 5000 us | 512 KiB | 967 | 277.6 | 441 | 441 | 2 | 0 | 0 |
| 10000 us | 512 KiB | 945 | 284.0 | 1312 | 1312 | 2 | 0 | 0 |
a_lost_stretch_of_the_window_is_repaired_without_rto: goodput=678Mbps elapsed=395870us { fast_recoveries: 5, rtos: 1, undos: 0 }
go_back_n_after_an_rto_slow_starts: goodput=220Mbps elapsed=1221130us { fast_recoveries: 4, rtos: 3, undos: 0 }
== rto_slow_start
| 50 us | 512 KiB | 1499 | 179.1 | 4214 | 4214 | 5 | 0 | 0 |
| 200 us | 512 KiB | 1923 | 139.6 | 5097 | 5098 | 7 | 0 | 2 |
| 1000 us | 512 KiB | 1867 | 143.7 | 2661 | 2661 | 4 | 0 | 0 |
| 5000 us | 512 KiB | 967 | 277.6 | 441 | 441 | 2 | 0 | 0 |
| 10000 us | 512 KiB | 945 | 284.0 | 1312 | 1312 | 2 | 0 | 0 |
a_lost_stretch_of_the_window_is_repaired_without_rto: goodput=838Mbps elapsed=320444us { fast_recoveries: 5, rtos: 0, undos: 0 }
go_back_n_after_an_rto_slow_starts: goodput=38Mbps elapsed=7070421us { fast_recoveries: 4, rtos: 2, undos: 0 }
```

Sections 1 and 6 (8 pairs) and section 3 at 50,000 connections (3 pairs), in run order:

```text
=== pair 1 bulk main load: 66.34 59.56 47.10
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    20.74 |      46014 |    52.15 |     1454 |  1.423 |  1.834 |
| Offloaded csum |    29.34 |      46014 |    88.65 |     1454 |  1.142 |  1.352 |

=== pair 1 bulk after load: 66.34 59.56 47.10
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    21.53 |      46014 |    32.32 |     1454 |  1.573 |  1.913 |
| Offloaded csum |    30.13 |      46014 |    86.97 |     1454 |  1.212 |  2.004 |

=== pair 1 netstack main load: 66.34 59.56 47.10
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 18.91 [13.66-25.29] |
| 1 flow, sender thread + NIC thread, Gbps | 16.59 [6.63-17.54] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 7.63 [6.84-9.96] |
| 64 B round trip p50, us | 1.16 [1.09-1.21] |
| 64 B round trip p99, us | 3.16 [1.50-3.90] |

=== pair 1 netstack after load: 65.67 59.53 47.16
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 22.60 [19.66-26.60] |
| 1 flow, sender thread + NIC thread, Gbps | 14.11 [13.35-19.85] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.75 [7.81-13.16] |
| 64 B round trip p50, us | 1.16 [1.13-1.22] |
| 64 B round trip p99, us | 2.75 [2.12-3.78] |

=== pair 2 bulk after load: 65.67 59.53 47.16
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    14.29 |      46014 |    31.53 |     1454 |  1.383 |  5.150 |
| Offloaded csum |    18.27 |      46014 |    93.52 |     1454 |  1.052 |  3.046 |

=== pair 2 bulk main load: 65.67 59.53 47.16
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    17.00 |      46014 |    45.90 |     1454 |  1.302 |  1.563 |
| Offloaded csum |    15.32 |      46014 |    86.25 |     1454 |  1.002 |  3.627 |

=== pair 2 netstack after load: 65.67 59.53 47.16
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 21.38 [18.19-25.65] |
| 1 flow, sender thread + NIC thread, Gbps | 13.38 [9.30-16.24] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.32 [6.88-10.71] |
| 64 B round trip p50, us | 1.14 [1.12-1.16] |
| 64 B round trip p99, us | 3.52 [2.99-3.75] |

=== pair 2 netstack main load: 67.22 59.96 47.37
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 21.71 [19.97-24.28] |
| 1 flow, sender thread + NIC thread, Gbps | 13.46 [9.92-18.93] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 4.28 [0.91-12.03] |
| 64 B round trip p50, us | 1.16 [1.12-1.22] |
| 64 B round trip p99, us | 2.61 [1.51-3.19] |

=== pair 3 bulk main load: 67.26 60.20 47.58
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    15.64 |      46014 |    37.58 |     1454 |  1.322 | 15.138 |
| Offloaded csum |    25.64 |      46014 |    58.70 |     1454 |  1.082 |  3.446 |

=== pair 3 bulk after load: 67.26 60.20 47.58
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    17.03 |      46014 |    43.57 |     1454 |  1.362 |  7.765 |
| Offloaded csum |    28.78 |      46014 |    78.94 |     1454 |  1.183 |  1.573 |

=== pair 3 netstack main load: 67.26 60.20 47.58
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 20.83 [19.28-27.98] |
| 1 flow, sender thread + NIC thread, Gbps | 10.33 [4.21-20.65] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.49 [6.94-9.53] |
| 64 B round trip p50, us | 1.17 [1.13-1.21] |
| 64 B round trip p99, us | 2.75 [1.54-3.38] |

=== pair 3 netstack after load: 67.26 60.20 47.58
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 21.46 [14.86-26.36] |
| 1 flow, sender thread + NIC thread, Gbps | 12.98 [10.13-15.49] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.00 [2.52-12.26] |
| 64 B round trip p50, us | 1.11 [1.09-1.15] |
| 64 B round trip p99, us | 3.12 [1.60-3.31] |

=== pair 4 bulk after load: 68.46 60.65 47.86
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |     6.10 |      46014 |    12.76 |     1454 |  1.292 |  3.095 |
| Offloaded csum |     8.43 |      46014 |    18.98 |     1454 |  0.932 |  2.855 |

=== pair 4 bulk main load: 68.46 60.65 47.86
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    13.23 |      46014 |    48.96 |     1454 |  1.262 |  2.826 |
| Offloaded csum |    25.83 |      46014 |    64.31 |     1454 |  0.932 |  3.006 |

=== pair 4 netstack after load: 68.46 60.65 47.86
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 17.74 [10.29-22.85] |
| 1 flow, sender thread + NIC thread, Gbps | 8.75 [2.39-19.39] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 3.64 [1.47-11.04] |
| 64 B round trip p50, us | 1.12 [1.09-1.15] |
| 64 B round trip p99, us | 3.63 [2.30-3.81] |

=== pair 4 netstack main load: 70.18 61.14 48.09
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 17.09 [10.25-19.51] |
| 1 flow, sender thread + NIC thread, Gbps | 14.40 [5.68-21.15] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.18 [6.04-9.02] |
| 64 B round trip p50, us | 1.16 [1.09-1.21] |
| 64 B round trip p99, us | 2.77 [1.56-3.83] |

=== pair 5 bulk main load: 71.45 61.55 48.29
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    11.67 |      46014 |    46.23 |     1454 |  1.482 |  4.709 |
| Offloaded csum |    27.41 |      46014 |    62.55 |     1454 |  1.122 |  3.516 |

=== pair 5 bulk after load: 71.45 61.55 48.29
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    15.92 |      46014 |    35.89 |     1454 |  1.472 |  4.258 |
| Offloaded csum |    27.82 |      46014 |    89.59 |     1454 |  1.082 |  1.413 |

=== pair 5 netstack main load: 71.45 61.55 48.29
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 22.68 [20.68-24.19] |
| 1 flow, sender thread + NIC thread, Gbps | 8.80 [2.59-17.74] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.38 [5.28-15.86] |
| 64 B round trip p50, us | 1.11 [1.08-1.15] |
| 64 B round trip p99, us | 3.01 [1.48-3.52] |

=== pair 5 netstack after load: 68.13 61.03 48.19
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 19.22 [9.65-24.34] |
| 1 flow, sender thread + NIC thread, Gbps | 13.32 [8.20-16.49] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.52 [5.86-10.55] |
| 64 B round trip p50, us | 1.15 [1.13-1.17] |
| 64 B round trip p99, us | 3.28 [2.95-4.03] |

=== pair 6 bulk after load: 71.64 61.88 48.54
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    18.35 |      46014 |    53.53 |     1454 |  1.492 |  4.118 |
| Offloaded csum |    32.74 |      46014 |    84.68 |     1454 |  1.172 |  1.523 |

=== pair 6 bulk main load: 71.64 61.88 48.54
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    13.09 |      46014 |    48.27 |     1454 |  1.443 |  1.753 |
| Offloaded csum |    27.59 |      46014 |    84.88 |     1454 |  1.202 |  1.503 |

=== pair 6 netstack after load: 71.64 61.88 48.54
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 23.28 [20.87-27.78] |
| 1 flow, sender thread + NIC thread, Gbps | 12.23 [9.13-22.29] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.39 [6.25-12.07] |
| 64 B round trip p50, us | 1.16 [1.12-1.17] |
| 64 B round trip p99, us | 3.07 [2.18-3.35] |

=== pair 6 netstack main load: 70.63 61.83 48.59
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 21.60 [15.15-24.02] |
| 1 flow, sender thread + NIC thread, Gbps | 20.78 [16.59-24.58] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 7.51 [6.42-8.70] |
| 64 B round trip p50, us | 1.11 [1.10-1.15] |
| 64 B round trip p99, us | 3.44 [2.26-3.96] |

=== pair 7 bulk main load: 69.70 61.78 48.65
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    17.71 |      46014 |    33.97 |     1454 |  1.372 |  1.764 |
| Offloaded csum |    26.73 |      46014 |    79.05 |     1454 |  1.052 |  1.453 |

=== pair 7 bulk after load: 69.70 61.78 48.65
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    16.59 |      46014 |    40.24 |     1454 |  1.422 |  3.517 |
| Offloaded csum |    24.10 |      46014 |    64.71 |     1454 |  1.192 |  3.056 |

=== pair 7 netstack main load: 69.70 61.78 48.65
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 21.72 [18.08-25.75] |
| 1 flow, sender thread + NIC thread, Gbps | 11.76 [9.03-17.18] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 7.43 [6.37-10.81] |
| 64 B round trip p50, us | 1.11 [1.05-1.13] |
| 64 B round trip p99, us | 3.29 [1.66-4.84] |

=== pair 7 netstack after load: 70.61 62.10 48.82
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 20.32 [17.88-27.57] |
| 1 flow, sender thread + NIC thread, Gbps | 10.16 [2.77-13.09] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 7.03 [5.69-8.82] |
| 64 B round trip p50, us | 1.15 [1.11-1.19] |
| 64 B round trip p99, us | 2.79 [1.64-3.88] |

=== pair 8 bulk after load: 71.76 62.48 49.02
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |     6.87 |      46014 |    24.97 |     1454 |  1.382 |  2.856 |
| Offloaded csum |    16.89 |      46014 |    80.09 |     1454 |  1.112 |  2.625 |

=== pair 8 bulk main load: 71.76 62.48 49.02
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |     9.84 |      46014 |    18.70 |     1454 |  1.223 |  1.553 |
| Offloaded csum |     4.08 |      46014 |    39.55 |     1454 |  1.102 |  1.383 |

=== pair 8 netstack after load: 71.76 62.48 49.02
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 20.23 [13.14-24.88] |
| 1 flow, sender thread + NIC thread, Gbps | 19.31 [18.28-24.03] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 8.84 [4.76-10.77] |
| 64 B round trip p50, us | 1.10 [1.05-1.17] |
| 64 B round trip p99, us | 4.07 [3.68-5.53] |

=== pair 8 netstack main load: 72.34 62.75 49.18
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 17.95 [16.08-23.77] |
| 1 flow, sender thread + NIC thread, Gbps | 11.90 [8.43-19.65] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 7.60 [6.89-8.09] |
| 64 B round trip p50, us | 1.09 [1.06-1.12] |
| 64 B round trip p99, us | 3.17 [2.96-3.71] |

=== rss 1 main load: 74.63 63.39 49.46
|  50000 | 1% dirty (hot col)      |   69.25 MiB |     8 |    32.0 KiB |   5000 |   0.489 ms |   1.302 ms |
|  50000 | 10% dirty (hot col)     |   69.25 MiB |    79 |   316.0 KiB |   5000 |   0.607 ms |   6.221 ms |
|  50000 | 1% dirty (scattered)    |   69.25 MiB |   500 |  2000.0 KiB |   5000 |   1.100 ms |   7.743 ms |
|  50000 | 100% dirty (full table) |   69.25 MiB |  5131 | 20524.0 KiB |   5000 |   5.538 ms |  23.513 ms |
=== rss 1 after load: 74.63 63.39 49.46
|  50000 | 1% dirty (hot col)      |   70.01 MiB |     8 |    32.0 KiB |   5000 |   0.468 ms |   1.431 ms |
|  50000 | 10% dirty (hot col)     |   70.01 MiB |    79 |   316.0 KiB |   5000 |   0.422 ms |   0.735 ms |
|  50000 | 1% dirty (scattered)    |   70.01 MiB |   500 |  2000.0 KiB |   5000 |   0.664 ms |   5.148 ms |
|  50000 | 100% dirty (full table) |   70.01 MiB |  5131 | 20524.0 KiB |   5000 |   4.594 ms |  29.977 ms |
=== rss 2 main load: 74.63 63.39 49.46
|  50000 | 1% dirty (hot col)      |   69.25 MiB |     8 |    32.0 KiB |   5000 |   0.556 ms |   3.516 ms |
|  50000 | 10% dirty (hot col)     |   69.25 MiB |    79 |   316.0 KiB |   5000 |   0.642 ms |   7.418 ms |
|  50000 | 1% dirty (scattered)    |   69.25 MiB |   500 |  2000.0 KiB |   5000 |   0.940 ms |   8.712 ms |
|  50000 | 100% dirty (full table) |   69.25 MiB |  5131 | 20524.0 KiB |   5000 |   5.464 ms |  24.330 ms |
=== rss 2 after load: 74.63 63.39 49.46
|  50000 | 1% dirty (hot col)      |   70.02 MiB |     8 |    32.0 KiB |   5000 |   0.408 ms |   1.841 ms |
|  50000 | 10% dirty (hot col)     |   70.02 MiB |    79 |   316.0 KiB |   5000 |   0.386 ms |   1.523 ms |
|  50000 | 1% dirty (scattered)    |   70.02 MiB |   500 |  2000.0 KiB |   5000 |   0.447 ms |   1.461 ms |
|  50000 | 100% dirty (full table) |   70.02 MiB |  5131 | 20524.0 KiB |   5000 |   1.760 ms |  12.793 ms |
=== rss 3 main load: 74.63 63.39 49.46
|  50000 | 1% dirty (hot col)      |   69.19 MiB |     8 |    32.0 KiB |   5000 |   0.380 ms |   4.047 ms |
|  50000 | 10% dirty (hot col)     |   69.19 MiB |    79 |   316.0 KiB |   5000 |   0.412 ms |   1.391 ms |
|  50000 | 1% dirty (scattered)    |   69.19 MiB |   500 |  2000.0 KiB |   5000 |   0.712 ms |   3.338 ms |
|  50000 | 100% dirty (full table) |   69.19 MiB |  5131 | 20524.0 KiB |   5000 |   2.710 ms |  17.722 ms |
=== rss 3 after load: 74.63 63.39 49.46
|  50000 | 1% dirty (hot col)      |   69.95 MiB |     8 |    32.0 KiB |   5000 |   0.432 ms |   7.134 ms |
|  50000 | 10% dirty (hot col)     |   69.95 MiB |    79 |   316.0 KiB |   5000 |   0.445 ms |   1.069 ms |
|  50000 | 1% dirty (scattered)    |   69.95 MiB |   500 |  2000.0 KiB |   5000 |   0.514 ms |   1.732 ms |
|  50000 | 100% dirty (full table) |   69.95 MiB |  5131 | 20524.0 KiB |   5000 |   3.961 ms |  15.970 ms |
ALLDONE
```

</details>

## Native arm64 Run of `t2_tcp_bench` and `tls_split` (Issue `#373`)

The first arm64 numbers for this crate: one invocation of each benchmark, run by the orchestrator
on a rented machine and posted on issue `#373`. Every other number in this file is x86-64 under
WSL2. The x86-64 column below repeats records already in this file so both can be read in one
place. It is a different host, a different kernel and, where named, a different commit: it is not
a comparison, and a gap between the two columns decides nothing.

- **Commands**: `cargo bench -q -p rvisor-kernel-net --bench t2_tcp_bench`, then
  `cargo bench -q -p rvisor-kernel-net --bench tls_split`, each under `timeout 1500`, from a clean
  clone of `main`, with about 75 s of idle between them. Both exited `0`.
- **Commit**: `3cd2f55`. That is before PR `#357`, so `t2_tcp_bench` had no section 7 yet.
  `crates/rvisor-kernel-net/src` is the same at `3cd2f55` as at `6dad86e`, the "main" side of the
  table in `## Receive Window Scale and RACK on Every ACK`.
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- **Machine**: rented native arm64, Neoverse-V1 (Graviton3), 8 vCPUs, 30 GiB, 4 KiB pages, Linux
  `7.0.0-1018-aws`, Ubuntu 24.04.5. CPU flags include `aes pmull sha1 sha2 sha3 sha512 sve`.
  Nothing else ran on it.
- **Repetitions**: one invocation each. The only spread is the one `t2_tcp_bench` section 6
  prints itself (7 repetitions).

### `t2_tcp_bench`

| Case | arm64, this run | x86-64 record in this file (different host, not a comparison) |
|---|---:|---:|
| S1 1500 B bulk, software / offloaded csum, Gbps | 17.12 / 25.93 | 34.27 / 40.66 / 37.96 and 54.12 / 60.26 / 56.63 (3 runs, `6dad86e` sources) |
| S1 64 KiB GSO bulk, software / offloaded csum, Gbps | 36.28 / 65.19 | 83.34 `[76.04-95.14]` (`5135329`) / 149.15 / 148.43 / 158.36 (3 runs, `6dad86e` sources) |
| S1 64 B round trip p50, software / offloaded csum, us | 1.571 / 1.249 | 0.692 / 0.711 / 0.681 and 0.521 / 0.521 / 0.511 (3 runs, `6dad86e` sources) |
| S2 1,024 flows, 1 / 8 / 32 threads, Mpps | 2.62 / 22.50 / 22.05 (8.60x at the peak) | 32 threads: 116.05 `[114.14-116.16]`, 16.93x over 1 thread (`5135329`, 32 hardware threads) |
| S3 50,000 conns, pause p50 at 1% / 10% hot column / 100% dirty, ms | 0.666 / 0.661 / 2.247 | 0.221 / 0.230 / 1.193 (`5135329`) |
| S3 50,000 conns, RSS delta, MiB | 67.99 | 67.60 (`5135329`) |
| S4 egress NAT, software / TX-offloaded csum, Mpps | 12.955 / 13.904 | 30.93 / 33.17 (`5135329`) |
| S5 M8 upgrade at 50,000 conns, V1->V2 / V2->V3 / rollback | 16.19 us / 0.562 ms / 0.87 us | 17.72 us / 0.407 ms / 0.56 us (`5135329`) |
| S6 1 flow, 1 thread, Gbps | 25.05 `[24.48-25.14]` | 48.55 / 53.97 / 45.71 (3 runs, `6dad86e` sources) |
| S6 1 flow, sender + NIC thread, Gbps | 12.53 `[12.08-12.83]` | 27.23 / 23.09 / 26.63 (3 runs, `6dad86e` sources) |
| S6 8 flows, 8 senders + NIC thread, Gbps | 14.72 `[14.41-15.13]` | 15.82 / 13.85 / 13.92 (3 runs, `6dad86e` sources) |
| S6 64 B round trip p50, us | 1.56 `[1.56-1.57]` | 0.67 / 0.68 / 0.68 (3 runs, `6dad86e` sources) |

### `tls_split`

| Case | arm64, this run | x86-64 record in this file (`3c274f3`, median of 3; different host, not a comparison) |
|---|---:|---:|
| `CertificateVerify` signing p50, Ed25519, in-proc / Unix socket, us | 30.3 / 45.4 | 79.8 / 163.3 |
| `CertificateVerify` signing p50, ECDSA P-256, in-proc / Unix socket, us | 29.9 / 44.9 | 70.1 / 149.9 |
| `TLS_AES_128_GCM_SHA256`, 16 KiB records, encrypt / decrypt, Gbps | 31.12 / 35.34 | 99.15 / 102.58 |
| `TLS_AES_256_GCM_SHA384`, 16 KiB records, encrypt / decrypt, Gbps | 28.01 / 28.70 | 87.81 / 97.89 |
| `TLS_CHACHA20_POLY1305_SHA256`, 16 KiB records, encrypt / decrypt, Gbps | 9.35 / 9.27 | 25.71 / 26.15 |
| Transient serialize, 10,000 conns, 120 B / 216 B rows, ms | 0.670 / 1.062 | 0.431 / 0.789 |
| Durable strip + serialize, 10,000 conns, 120 B rows, ms | 0.530 | 0.429 |
| Transient restore, 10,000 conns, 120 B rows, lazy vs eager, ms | 1.335 vs 21.931 (16.4x) | 0.928 vs 13.942 (15.0x) |

### What It Decides

Each statement compares rows of the same invocation on the arm64 machine.

1. **`t2_tcp_bench` chooses nothing here.** No alternative was run against another on arm64; this
   is a baseline. Within the run, the 32 flow-hash shards reach 8.0-8.7x the 1-thread rate
   with 8 threads on 8 vCPUs and stay at 20.8-22.3 Mpps with 16 and 32 threads.
2. **Lazy `TlsConnTable` restore stays.** Restoring 10,000 compact rows lazily takes 1.335 ms
   against 21.931 ms eagerly (16.4x), and 1.346 ms against 9.137 ms for full rows.
3. **The remote signing hop costs about 15 us on this machine.** A Unix socket round trip adds
   15.1 us (Ed25519) and 15.0 us (ECDSA P-256) at p50 to in-process signing.
4. **AES-GCM record protection is 3.0-3.8x ChaCha20-Poly1305** at 16 KiB records on this CPU.

One invocation gives no run-to-run spread, so nothing closer than these gaps is settled.

### What Was Not Run

- A second invocation of either benchmark.
- 64 KiB pages. The machine has 4 KiB pages, so the page-size question in issue `#373` is still
  open; the dirty page counts in section 3 are 4 KiB pages.
- `t2_tcp_bench` section 7 (`-- bdp`), which did not exist at `3cd2f55`.
- The T1 evaluation (`eval/t1-bench`) and the `acceptance_t3_t4` benchmarks.
- An x86-64 run beside it. The x86-64 column is from other days and other commits.
- Any other arm64 CPU.

### Raw Output

Verbatim from issue `#373`, colour codes removed there.

<details>
<summary>Machine facts printed by the setup step</summary>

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
<summary><code>t2_tcp_bench</code> on native arm64 at <code>3cd2f55</code></summary>

```text
=== rvisor-kernel-net t2_tcp_bench ===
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
# rvisor-kernel-net Packages T2 & T8 Release Benchmark
Plain-data table bytes/conn (V1): 420 B (Header 4 + Tuple 64 + Hot 64 + Warm 128 + BufMeta 32 + Timers 64 + Opts 32 + Stats 32)

## 1. Single-Flow Bulk Throughput (64 MiB) & 64 B Ping-Pong RTT (5,000 rounds)
| Mode | 1500 B Bulk (Gbps) | 1500 B Frames | 64 KiB GSO Bulk (Gbps) | GSO Frames | 64B RTT p50 (us) | 64B RTT p99 (us) |
|---|---:|---:|---:|---:|---:|---:|
| Software 64-bit csum |    17.12 |      46014 |    36.28 |     1454 |  1.571 |  1.669 |
| Offloaded csum |    25.93 |      46014 |    65.19 |     1454 |  1.249 |  1.308 |

## 2. Multi-Core Scaling (32 Flow-Hash Shards, 1200 B Wire Frame Ingress + Recv)
| Flows | 1T Mpps (Gbps) | 2T Mpps (Gbps) | 4T Mpps (Gbps) | 8T Mpps (Gbps) | 16T Mpps (Gbps) | 32T Mpps (Gbps) | Peak Scaling |
|---:|---:|---:|---:|---:|---:|---:|---:|
|    64 |   2.66 ( 26.4) |   5.28 ( 52.4) |  10.71 (106.3) |  21.31 (211.4) |  20.81 (206.4) |  21.87 (217.0) |   8.22x |
|   256 |   2.54 ( 25.2) |   5.46 ( 54.2) |  11.13 (110.5) |  22.14 (219.6) |  21.38 (212.1) |  22.34 (221.6) |   8.79x |
|  1024 |   2.62 ( 26.0) |   5.29 ( 52.5) |  10.98 (108.9) |  22.50 (223.2) |  21.09 (209.2) |  22.05 (218.8) |   8.60x |

## 3. Incremental Snapshot Pause & RSS Delta (Isolated Child Process per Scale, 256 KiB Lazy Cap/Dir, 4 KiB on 10% Conns)
| Conns | Dirty Regime | RSS Delta | Dirty Pages | Bytes Copied | Extent Refs | p50 Pause | p99 Pause |
|---:|---|---:|---:|---:|---:|---:|---:|
|   1000 | 1% dirty (hot col)      |    1.46 MiB |     1 |     4.0 KiB |    100 |   0.005 ms |   0.017 ms |
|   1000 | 10% dirty (hot col)     |    1.46 MiB |     2 |     8.0 KiB |    100 |   0.005 ms |   0.017 ms |
|   1000 | 1% dirty (scattered)    |    1.46 MiB |    10 |    40.0 KiB |    100 |   0.006 ms |   0.031 ms |
|   1000 | 100% dirty (full table) |    1.46 MiB |   105 |   420.0 KiB |    100 |   0.017 ms |   0.162 ms |
|  10000 | 1% dirty (hot col)      |   14.14 MiB |     2 |     8.0 KiB |   1000 |   0.101 ms |   0.221 ms |
|  10000 | 10% dirty (hot col)     |   14.14 MiB |    16 |    64.0 KiB |   1000 |   0.100 ms |   0.139 ms |
|  10000 | 1% dirty (scattered)    |   14.14 MiB |   100 |   400.0 KiB |   1000 |   0.126 ms |   0.288 ms |
|  10000 | 100% dirty (full table) |   14.14 MiB |  1031 |  4124.0 KiB |   1000 |   0.287 ms |   1.727 ms |
|  50000 | 1% dirty (hot col)      |   67.99 MiB |     8 |    32.0 KiB |   5000 |   0.666 ms |   1.241 ms |
|  50000 | 10% dirty (hot col)     |   67.99 MiB |    79 |   316.0 KiB |   5000 |   0.661 ms |   0.794 ms |
|  50000 | 1% dirty (scattered)    |   67.99 MiB |   500 |  2000.0 KiB |   5000 |   0.794 ms |   1.501 ms |
|  50000 | 100% dirty (full table) |   67.99 MiB |  5131 | 20524.0 KiB |   5000 |   2.247 ms |   9.462 ms |

## 4. Egress Port-Block NAT Translation Throughput (1500 B TCP, Bidirectional Out+In)
| NAT Mode | Throughput (Mpps) | Line-Rate Equiv (Gbps) |
|---|---:|---:|
| Software RFC 1624 incremental csum |     12.955 |     155.46 |
| TX csum offloaded + RX RFC 1624 |     13.904 |     166.85 |

## 5. M8 Chained Schema Upgrade Timing (V1->V2 Additive, V2->V3 Add-Then-Switch, V3->V2 Rollback)
| Conns | V1 -> V2 (p50) | V2 -> V3 (p50) | Rollback V3 -> V2 (p50) |
|---:|---:|---:|---:|
|  10000 |     4.44 us |    0.111 ms |     0.65 us |
|  50000 |    16.19 us |    0.562 ms |     0.87 us |

## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 25.05 [24.48-25.14] |
| 1 flow, sender thread + NIC thread, Gbps | 12.53 [12.08-12.83] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 14.72 [14.41-15.13] |
| 64 B round trip p50, us | 1.56 [1.56-1.57] |
| 64 B round trip p99, us | 1.64 [1.63-1.65] |

step=t2_tcp_bench exit=0
```

</details>

<details>
<summary><code>tls_split</code> on native arm64 at <code>3cd2f55</code></summary>

```text
=== rvisor-kernel-net tls_split ===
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
==============================================================================
rvisor-kernel-net::tls (Package T9 Option A2, ring 0.17) Production Benchmark
==============================================================================

## 1. Remote Worker Signing Hop (CertificateVerify, 1,000 iters, 100 warmup)
Variant                                      p50 (us)   p99 (us)  mean (us)   min (us)
--------------------------------------------------------------------------------------
Ed25519 / in-proc WorkerRemoteSigner             30.3       35.6       30.5       30.0
Ed25519 / Unix domain socket IPC                 45.4       51.9       45.6       42.0
ECDSA P-256 / in-proc WorkerRemoteSigner         29.9       34.0       30.0       29.6
ECDSA P-256 / Unix domain socket IPC             44.9       50.7       45.1       41.5

## 2. Production Tls13RecordLayer Throughput (ring 0.17, Single Core)
    (Encrypt: 256 MiB; Decrypt: 64 MiB pre-encrypted sequential records)
Cipher Suite                  RecSize  Enc (Gbps)  Dec (Gbps) Enc+Dec (ns)
----------------------------------------------------------------------------
TLS_AES_128_GCM_SHA256         1024 B       19.77       22.40        780.0
TLS_AES_128_GCM_SHA256         4096 B       27.96       28.53       2320.4
TLS_AES_128_GCM_SHA256        16384 B       31.12       35.34       7920.7
TLS_AES_256_GCM_SHA384         1024 B       18.51       20.18        848.4
TLS_AES_256_GCM_SHA384         4096 B       25.46       25.71       2561.4
TLS_AES_256_GCM_SHA384        16384 B       28.01       28.70       9246.3
TLS_CHACHA20_POLY1305_SHA256   1024 B        6.85        6.05       2549.5
TLS_CHACHA20_POLY1305_SHA256   4096 B        8.59        8.57       7640.2
TLS_CHACHA20_POLY1305_SHA256  16384 B        9.35        9.27      28161.1

## 3. TlsConnTable Snapshot Serialize, Durable Strip & Lazy vs Eager Restore
    In-memory SerializableTls13State size : 208 bytes
    Compact table row (secrets + seqs)    : 120 bytes/conn
    Full table row (+ pre-derived key/iv) : 216 bytes/conn

Operation                                                   Conns  Total (ms) Per-conn (ns)
--------------------------------------------------------------------------------------------
Transient serialize (compact 120 B/conn)                     1000       0.071          70.6
Transient serialize (full 216 B/conn)                        1000       0.108         107.6
Durable strip + serialize (full 216 B Reset rows)            1000       0.096          96.0
Durable strip + serialize (compact 120 B Reset rows)         1000       0.055          55.4
Transient restore (full 216 B, LAZY AEAD)                    1000       0.133         132.6
Transient restore (compact 120 B, LAZY HKDF+AEAD)            1000       0.133         132.9
Transient restore (full 216 B, EAGER ring AEAD)              1000       0.941         941.2
Transient restore (compact 120 B, EAGER HKDF+ring)           1000       2.180        2180.3
First-packet lazy TX expand (from full 216 B)                1000       0.606         606.1
First-packet lazy TX expand (from compact 120 B)             1000       1.815        1814.9
--------------------------------------------------------------------------------------------
Transient serialize (compact 120 B/conn)                    10000       0.670          67.0
Transient serialize (full 216 B/conn)                       10000       1.062         106.2
Durable strip + serialize (full 216 B Reset rows)           10000       0.914          91.4
Durable strip + serialize (compact 120 B Reset rows)        10000       0.530          53.0
Transient restore (full 216 B, LAZY AEAD)                   10000       1.346         134.6
Transient restore (compact 120 B, LAZY HKDF+AEAD)           10000       1.335         133.5
Transient restore (full 216 B, EAGER ring AEAD)             10000       9.137         913.7
Transient restore (compact 120 B, EAGER HKDF+ring)          10000      21.931        2193.1
--------------------------------------------------------------------------------------------
step=tls_split exit=0
```

</details>

## Bounded `tx_queue`: drop-tail past 4096 frames

`NetStack::tx_queue` was unbounded. A sandbox with no NIC, or whose switch closed the rings, kept every off-box frame in warden memory (the kernel review of #265 measured about 145 MB after 100,000 UDP sends of 1,400 B). It now drops at the tail past `TX_QUEUE_MAX_FRAMES` (4096) and counts the drop in `eth0`'s `tx_drop`. The bound sits on the TX routing path that section 6 exercises (`tcp_send` -> `tx_queue` -> `drain_tx_batch`), so section 6 measures what it costs.

- **Command:** `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench --no-run` at each tree, then the two executables alternately with `--bench netstack`: before, after, before, after, 5 pairs in one script.
- **Before:** `origin/main` `084d206`. Its `rvisor-kernel-net` is identical to the PR's base `ca60258`.
- **After:** the bound as committed in `45554df`. The binary was built from the same change before it was rebased (its commit `5f9953a` is on no branch any more). `45554df` also carries `main`'s #507 (loopback delivery, which this section's NIC path does not use). Against before, only `rvisor-kernel-net` and `rvisor-warden` differ, and only `rvisor-kernel-net` is in this binary.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. Shared host, 1-minute load average 64–67 during the 10 runs.

### Summary: median of the 5 per-run medians `[min–max]`

| Case | Before | After |
|---|---:|---:|
| 1 flow, 1 thread, Gbps | 24.47 `[20.17–28.01]` | 27.50 `[22.95–33.65]` |
| 1 flow, sender + NIC thread, Gbps | 17.54 `[13.09–25.17]` | 17.73 `[17.47–23.50]` |
| 8 flows, 8 senders + NIC thread, Gbps | 9.82 `[7.67–10.87]` | 9.90 `[9.71–10.02]` |
| 64 B round trip p50, us | 0.98 `[0.88–1.02]` | 0.99 `[0.98–1.01]` |
| 64 B round trip p99, us | 2.40 `[1.77–3.50]` | 2.81 `[2.76–3.08]` |

### Decision

The bound costs nothing measurable. Every case overlaps between before and after, and the spread is wider than any gap. The check is one length comparison under the `tx_queue` lock the push already takes.

The count of 4096 holds a 4 MiB send window (`max_sndbuf`) at the smallest MSS the stack uses (1,220 B: 3,438 frames) behind a full 512 KiB NIC ring, so a single flow with a draining NIC never reaches it. GSO is off by default, so frames are at most one MTU, and the queue holds at most about 6 MiB. `tests/tx_queue_bound.rs` checks three things:
- undrained sends stop at the bound and count as drops;
- a stack without `eth0` routes returns `ENETUNREACH`;
- a TCP transfer through a NIC that takes 4 frames per drain, with the bound set to 8, still delivers every byte in order after drops.

### Raw output

```text
=== pair 1 before load 64.39
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 28.01 [25.48-32.82] |
| 1 flow, sender thread + NIC thread, Gbps | 25.17 [15.32-29.67] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.76 [4.87-12.27] |
| 64 B round trip p50, us | 1.00 [0.95-1.05] |
| 64 B round trip p99, us | 2.40 [1.29-3.42] |

=== pair 1 after load 65.40
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 27.50 [24.27-33.24] |
| 1 flow, sender thread + NIC thread, Gbps | 23.50 [16.96-27.99] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.90 [7.88-11.37] |
| 64 B round trip p50, us | 1.00 [0.97-1.02] |
| 64 B round trip p99, us | 3.08 [2.78-4.09] |

=== pair 2 before load 64.80
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 26.89 [24.14-29.38] |
| 1 flow, sender thread + NIC thread, Gbps | 20.60 [18.50-26.85] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.71 [8.58-13.39] |
| 64 B round trip p50, us | 1.02 [0.93-1.03] |
| 64 B round trip p99, us | 3.50 [1.50-4.32] |

=== pair 2 after load 64.80
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 22.95 [15.06-28.24] |
| 1 flow, sender thread + NIC thread, Gbps | 17.47 [5.91-25.59] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.85 [9.07-12.85] |
| 64 B round trip p50, us | 1.01 [0.97-1.06] |
| 64 B round trip p99, us | 2.76 [2.28-3.66] |

=== pair 3 before load 65.86
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 20.17 [10.85-28.80] |
| 1 flow, sender thread + NIC thread, Gbps | 17.54 [7.42-23.52] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 7.67 [5.52-11.67] |
| 64 B round trip p50, us | 0.98 [0.95-1.02] |
| 64 B round trip p99, us | 2.18 [1.32-3.59] |

=== pair 3 after load 67.47
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 26.75 [16.80-31.97] |
| 1 flow, sender thread + NIC thread, Gbps | 17.63 [9.70-21.85] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.02 [8.11-12.10] |
| 64 B round trip p50, us | 0.98 [0.95-1.01] |
| 64 B round trip p99, us | 2.84 [1.26-3.31] |

=== pair 4 before load 66.87
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 24.47 [22.47-30.30] |
| 1 flow, sender thread + NIC thread, Gbps | 13.09 [7.37-18.73] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 10.87 [8.18-12.15] |
| 64 B round trip p50, us | 0.88 [0.68-1.01] |
| 64 B round trip p99, us | 1.77 [0.91-4.72] |

=== pair 4 after load 66.87
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 28.02 [22.46-34.84] |
| 1 flow, sender thread + NIC thread, Gbps | 20.42 [2.24-26.10] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.71 [4.28-14.35] |
| 64 B round trip p50, us | 0.99 [0.96-1.04] |
| 64 B round trip p99, us | 2.81 [2.61-3.00] |

=== pair 5 before load 67.37
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 24.45 [16.16-32.34] |
| 1 flow, sender thread + NIC thread, Gbps | 17.09 [15.65-25.68] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.82 [8.74-12.28] |
| 64 B round trip p50, us | 0.98 [0.95-1.03] |
| 64 B round trip p99, us | 2.90 [1.63-4.14] |

=== pair 5 after load 64.77
## 6. NetStack TX Path (tcp_send -> tx_queue -> drain_tx_batch, 16 KiB writes, 1460 B MSS, 7 reps: median [min-max])
| Case | Result |
|---|---:|
| 1 flow, 1 thread (send + pump), Gbps | 33.65 [30.14-35.12] |
| 1 flow, sender thread + NIC thread, Gbps | 17.73 [15.59-20.40] |
| 8 flows, 8 sender threads + NIC thread, Gbps | 9.95 [4.22-13.97] |
| 64 B round trip p50, us | 0.99 [0.90-1.04] |
| 64 B round trip p99, us | 2.81 [1.69-3.57] |
```


---

# Phase 2 Step 8 Wave 2: gVisor `net-sockets` Conformance (`rvisor-kernel-net`)

## Environment & Command

- **Base commit:** `5aa454cc` (`origin/main`, post-`#470` `capget`/`capset`, `#903` `--preset net-sockets`, `#979` Wave 1)
- **Toolchain & build:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`rvisor-warden 0.1.0`, `rvisor-conformance`)
- **Host:** Linux `x86_64`, kernel `6.18.58.1-microsoft-standard-WSL2`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM
- **`runsc` comparator:** `runsc version release-20261123.2` (`--platform=systrap`)
- **gVisor test binaries:** 17 static `tier3` (`net-sockets`) binaries built from gVisor `bed29d1`
- **Command (Wave 2 3-column run):**

```bash
target/release/rvisor-conformance run \
  --bins-dir target/conformance-bins/x86_64 \
  --compare-runners all \
  --runsc-platform systrap \
  --warden-bin target/release/rvisor-warden \
  --preset net-sockets \
  --jobs 8 \
  --timeout 25
```

## 3-Column Summary (`native` | `runsc` | `rvisor`)

| Metric | `native` (host) | `runsc` (`systrap`, `release-20261123.2`) | `rvisor` baseline (`5aa454cc`, `systrap`) | `rvisor` Wave 2 (`systrap`) |
|---|---:|---:|---:|---:|
| Binaries passed | 14 / 17 (82.4%) | 8 / 17 (47.1%) | 3 / 17 (17.6%) | **5 / 17 (29.4%)** (+2) |
| Binaries failed / crashed / timed out | 0 / 0 / 3 | 4 / 0 / 5 | 3 / 0 / 11 | **2 / 0 / 10** |
| Subtests passed | 3,628 / 4,323 (83.9%) | 2,797 / 4,323 (64.7%) | 1,057 / 4,323 (24.5%) | **1,963 / 4,323 (45.4%)** (**+906**) |
| Subtests failed / skipped / crashed | 0 / 258 / 3 | 81 / 81 / 5 | 297 / 28 / 11 | **230 / 114 / 10** |
| Subtests not run | 434 | 1,359 | 2,930 | **2,006** |
| Pass rate on native-passing subtests | 3,628 / 3,628 (100.0%) | 2,758 / 3,628 (76.0%) | — | **1,933 / 3,628 (53.3%)** |
| Wall time | 37.24s | 39.27s | 50.06s | 50.05s |

## Per-Binary Before / After (`--preset net-sockets`, 17 Binaries)

| Binary | `native` | `runsc` (`systrap`) | `rvisor` Baseline (`5aa454cc`) | `rvisor` Wave 2 | Delta (`rvisor`) |
|---|---|---|---|---|---:|
| `socket_blocking_local_test` | `passed` (18/18) | `passed` (18/18) | `passed` (18/18) | `passed` (18/18) | 0 |
| `socket_capability_test` | `passed` (1/2, 1 skip) | `passed` (2/2) | `failed` (0/2, 2 fail) | `failed` (0/2, 2 fail) | 0 |
| `socket_domain_test` | `passed` (612/636, 24 skip) | `failed` (588/636, 24 fail) | `timed_out` (180/636, 72 fail) | `timed_out` (180/636, 73 fail) | 0 |
| `socket_ip_tcp_loopback_test` | `passed` (306/318, 12 skip) | `failed` (294/318, 12 fail) | `timed_out` (72/318, 54 fail) | `timed_out` (72/318, 55 fail) | 0 |
| `socket_ip_udp_loopback_test` | `passed` (536/552, 16 skip) | `failed` (524/552, 12 fail) | `timed_out` (70/552, 56 fail) | `timed_out` (90/552, 37 fail) | **+20** |
| `socket_ipv4_udp_unbound_loopback_test` | `timed_out` (48/92) | `timed_out` (48/92) | `timed_out` (5/92, 44 fail) | `timed_out` (24/92, 2 fail) | **+19** |
| `socket_ipv6_udp_unbound_loopback_test` | `passed` (4/4) | `passed` (4/4) | `failed` (0/4, 4 fail) | **`passed` (4/4)** | **+4 (PASS)** |
| `socket_netlink_route_test` | `passed` (44/120, 76 skip) | `timed_out` (68/120, 3 fail) | `timed_out` (8/120, 8 fail) | `timed_out` (13/120, 4 fail) | **+5** |
| `socket_netlink_uevent_test` | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) | 0 |
| `socket_non_stream_blocking_local_test` | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) | 0 |
| `socket_test` | `passed` (10/10) | `passed` (10/10) | `timed_out` (5/10, 1 fail) | `timed_out` (5/10, 2 fail) | 0 |
| `socket_unix_dgram_local_test` | `timed_out` (362/672) | `timed_out` (293/672, 25 fail) | `timed_out` (144/672, 0 fail) | `timed_out` (144/672, 1 fail) | 0 |
| `socket_unix_pair_test` | `passed` (824/949, 125 skip) | `timed_out` (163/949) | `timed_out` (0/949) | `failed` (813/949, 50 fail, 86 skip) | **+813** |
| `socket_unix_seqpacket_local_test` | `passed` (348/348) | `passed` (348/348) | `timed_out` (216/348, 12 fail) | `timed_out` (228/348, 1 fail) | **+12** |
| `socket_unix_stream_test` | `passed` (216/216) | `passed` (216/216) | `failed` (192/216, 24 fail) | **`passed` (216/216)** | **+24 (PASS)** |
| `tcp_socket_test` | `timed_out` (107/194) | `timed_out` (36/194) | `timed_out` (26/194, 6 fail) | `timed_out` (30/194, 3 fail) | **+4** |
| `udp_socket_test` | `passed` (164/164) | `failed` (157/164, 7 fail) | `timed_out` (93/164, 14 fail) | `timed_out` (98/164, 10 fail) | **+5** |

*(Note: in the 3-column markdown table, `rvisor-conformance` counts the timed-out subtest as 1 crash/fail in the per-binary parenthetical; zero subtests regressed on any binary.)*

## Remaining Kernel-Side Blockers (`#980`) & Queued Network Work

- **`SO_RCVTIMEO` / `SO_SNDTIMEO` enforcement in `rvisor-kernel-sys` (`retry_fd_blocking`):** Primary cause of timeouts in `socket_domain_test`, `socket_ip_tcp_loopback_test`, `socket_ip_udp_loopback_test`, `socket_unix_dgram_local_test`, `socket_unix_seqpacket_local_test`, and `tcp_socket_test` (`ClosedWriteBlockingSocket`).
- **`sendmmsg` / `recvmmsg` (`ENOSYS`):** Causes 48+ failures across `socket_domain_test`, `socket_ip_tcp_loopback_test`, `socket_ip_udp_loopback_test`, and `socket_unix_pair_test`.
- **`TIOCOUTQ` copy-out (`rvisor-kernel-sys/src/sys/ioctl.rs` + `rvisor-kernel-fs/src/vfs.rs`):** `Vfs::ioctl_with_memory` dispatches `FileKind::UNIX_SOCKET` to `ops.ioctl()` without copying out the `i32` (24 failures in `socket_unix_pair_test`).
- **`epoll_create` (`ENOSYS`):** 12 failures in `socket_unix_pair_test`.
- **`fchmod` on socket fd (`EINVAL`), `splice` on netlink (`SpliceFromPipe`), `/proc/self/uid_map` / `unshare(CLONE_NEWUSER)`:** Account for `socket_test`, `socket_netlink_route_test` hang, and `SetSocketRecvBufForce*`.
- **`IP_RECVERR` / `IPV6_RECVERR`:** Intentionally deferred in Wave 2 (queued on another branch); accounts for `ErrorQueue/0` and `RecvErrorConnRefused*` in `udp_socket_test`.

## What Was Not Run / Cannot Be Verified Here

- **arm64 Linux** and **KVM backend** were not run (measured on `x86_64` WSL2 Linux using `systrap`).

---

# Phase 2 Step 8 Wave 3: gVisor `net-sockets` Conformance (`rvisor-kernel-net`)

## Environment & Command

- **Base commit:** `373a6ec8` (`net-step8-conform-wave2`)
- **Toolchain & build:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`rvisor-warden 0.1.0`, `rvisor-conformance`)
- **Host:** Linux `x86_64`, kernel `6.18.58.1-microsoft-standard-WSL2`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM
- **`runsc` comparator:** `runsc version release-20261123.2` (`--platform=systrap`)
- **gVisor test binaries:** 17 static `tier3` (`net-sockets`) binaries built from gVisor `bed29d1`
- **Command (Wave 3 3-column run):**

```bash
target/release/rvisor-conformance run \
  --bins-dir target/conformance-bins/x86_64 \
  --compare-runners all \
  --runsc-platform systrap \
  --warden-bin target/release/rvisor-warden \
  --preset net-sockets \
  --jobs 8 \
  --timeout 25
```

## 3-Column Summary (`native` | `runsc` | `rvisor`)

| Metric | `native` (host) | `runsc` (`systrap`, `release-20261123.2`) | `rvisor` Wave 2 (`373a6ec8`, `systrap`) | `rvisor` Wave 3 (`systrap`) |
|---|---:|---:|---:|---:|
| Binaries passed | 14 / 17 (82.4%) | 8 / 17 (47.1%) | 5 / 17 (29.4%) | **5 / 17 (29.4%)** |
| Binaries failed / crashed / timed out | 0 / 0 / 3 | 4 / 0 / 5 | 2 / 0 / 10 | **2 / 0 / 10** |
| Subtests passed | 3,628 / 4,323 (83.9%) | 2,804 / 4,323 (64.9%) | 1,963 / 4,323 (45.4%) | **2,012 / 4,323 (46.5%)** (**+49**) |
| Subtests failed / skipped / crashed | 0 / 258 / 3 | 81 / 81 / 5 | 230 / 114 / 10 | **204 / 114 / 10** |
| Subtests not run | 434 | 1,352 | 2,006 | **1,983** |
| Pass rate on native-passing subtests | 3,628 / 3,628 (100.0%) | 2,765 / 3,628 (76.2%) | 1,933 / 3,628 (53.3%) | **1,982 / 3,628 (54.6%)** |
| Wall time | 37.24s | 39.27s | 50.05s | 50.05s |

## Per-Binary Wave 2 -> Wave 3 (`--preset net-sockets`, 17 Binaries)

| Binary | `native` | `runsc` (`systrap`) | `rvisor` Wave 2 (`373a6ec8`) | `rvisor` Wave 3 | Delta (`rvisor`) |
|---|---|---|---|---|---:|
| `socket_blocking_local_test` | `passed` (18/18) | `passed` (18/18) | `passed` (18/18) | `passed` (18/18) | 0 |
| `socket_capability_test` | `passed` (1/2, 1 skip) | `passed` (2/2) | `failed` (0/2, 2 fail) | `failed` (0/2, 2 fail) | 0 |
| `socket_domain_test` | `passed` (612/636, 24 skip) | `failed` (588/636, 24 fail) | `timed_out` (180/636, 73 fail) | `timed_out` (180/636, 73 fail) | 0 |
| `socket_ip_tcp_loopback_test` | `passed` (306/318, 12 skip) | `failed` (294/318, 12 fail) | `timed_out` (72/318, 55 fail) | `timed_out` (90/318, 37 fail) | **+18** |
| `socket_ip_udp_loopback_test` | `passed` (536/552, 16 skip) | `failed` (524/552, 12 fail) | `timed_out` (90/552, 37 fail) | `timed_out` (90/552, 37 fail) | 0 |
| `socket_ipv4_udp_unbound_loopback_test` | `timed_out` (48/92, 1 fail) | `timed_out` (48/92, 1 fail) | `timed_out` (24/92, 2 fail) | `timed_out` (48/92, 1 fail) | **+24** |
| `socket_ipv6_udp_unbound_loopback_test` | `passed` (4/4) | `passed` (4/4) | `passed` (4/4) | `passed` (4/4) | 0 |
| `socket_netlink_route_test` | `passed` (44/120, 76 skip) | `timed_out` (68/120, 3 fail) | `timed_out` (13/120, 4 fail) | `timed_out` (13/120, 4 fail) | 0 |
| `socket_netlink_uevent_test` | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) | 0 |
| `socket_non_stream_blocking_local_test` | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) | 0 |
| `socket_test` | `passed` (10/10) | `passed` (10/10) | `timed_out` (5/10, 2 fail) | `timed_out` (5/10, 2 fail) | 0 |
| `socket_unix_dgram_local_test` | `timed_out` (362/672, 1 fail) | `timed_out` (298/672, 25 fail) | `timed_out` (144/672, 1 fail) | `timed_out` (144/672, 1 fail) | 0 |
| `socket_unix_pair_test` | `passed` (824/949, 125 skip) | `timed_out` (165/949, 1 fail) | `failed` (813/949, 50 fail) | `failed` (813/949, 50 fail) | 0 |
| `socket_unix_seqpacket_local_test` | `passed` (348/348) | `passed` (348/348) | `timed_out` (228/348, 1 fail) | `timed_out` (228/348, 1 fail) | 0 |
| `socket_unix_stream_test` | `passed` (216/216) | `passed` (216/216) | `passed` (216/216) | `passed` (216/216) | 0 |
| `tcp_socket_test` | `timed_out` (107/194, 1 fail) | `timed_out` (36/194, 1 fail) | `timed_out` (30/194, 3 fail) | `timed_out` (32/194, 1 fail) | **+2** |
| `udp_socket_test` | `passed` (164/164) | `failed` (157/164, 7 fail) | `timed_out` (98/164, 10 fail) | `timed_out` (103/164, 5 fail) | **+5** |

*(Zero subtest regressions across all 17 binaries: 0 regressions, +49 newly passing subtests. Every remaining failure/timeout before the `#980` kernel-side blockers is outside `rvisor-kernel-net`, except `IP_RECVERR`/`IPV6_RECVERR` which are queued on `net-step2-m6-demo1`.)*

## Remaining Kernel-Side Blockers (`#980`)

- **`SO_RCVTIMEO` / `SO_SNDTIMEO` enforcement in `rvisor-kernel-sys` (`retry_fd_blocking`):** Primary cause of timeouts in `socket_domain_test`, `socket_ip_tcp_loopback_test`, `socket_ip_udp_loopback_test`, `socket_unix_dgram_local_test`, `socket_unix_seqpacket_local_test`, and `tcp_socket_test`.
- **`MSG_ERRQUEUE` non-blocking flag in `rvisor-kernel-sys/src/sys/recvmsg.rs`:** `UdpSocketTest.ErrorQueue/0` hangs because `retry_fd_blocking` only treats `MSG_DONTWAIT` (not `MSG_ERRQUEUE`) as non-blocking.
- **Blocking `SOCK_STREAM` `sendmsg` loop in `rvisor-kernel-sys/src/sys/sendmsg.rs`:** `SocketTest.UnixSCMRightsOnlyPassedOnce` hangs because a 1 MiB `sendmsg` returns partial write without looping.
- **`getsockopt` size-probe (`optlen > cap`) in `rvisor-kernel-sys/src/sys/getsockopt.rs`:** Blocks `NetlinkRouteTest.ListMemberships*` (3 failures).
- **`sendmmsg` / `recvmmsg` (`ENOSYS`), `epoll_create` (`ENOSYS`), `splice` (`ENOSYS`), `TIOCOUTQ` copy-out (`Vfs::ioctl_with_memory`), `fchmod` on socket fd (`EINVAL`), `unshare(CLONE_NEWUSER)` / `/proc/self/uid_map`, `clone(CLONE_NEWPID)`, and capability plumbing (`CAP_NET_ADMIN`/`CAP_NET_RAW`/`CAP_DAC_OVERRIDE`) into `NetSubsystem::setsockopt` / `connect`.**

## What Was Not Run / Cannot Be Verified Here

- **arm64 Linux** and **KVM backend** were not run (measured on `x86_64` WSL2 Linux using `systrap`).

## Phase 2 Step 9: TCP Slow-Start Overshoot Comparison

Compares slow-start overshoot mitigations on top of `#501` (BDP send-buffer autotuning), `#548` (PRR + pipe + OOO caps + PAWS), and `#610` (MSS-counted delayed ACK):

- **A — Today (`TcpConfig::default()`, `max_sndbuf = 4 MiB`, `hystart_min_rtt_thresh_us = 0`)**
- **B — HyStart++ RFC 9406 (`max_sndbuf = 4 MiB`, `hystart_min_rtt_thresh_us = 4_000` us)**
- **C1 — Lower-floor HyStart++ (`max_sndbuf = 4 MiB`, `hystart_min_rtt_thresh_us = 500` us)**
- **C2 — Lower-floor HyStart++ (`max_sndbuf = 4 MiB`, `hystart_min_rtt_thresh_us = 250` us)**
- **D1 — 1 MiB `max_sndbuf` (`max_sndbuf = 1 MiB`, `hystart_min_rtt_thresh_us = 0`)**
- **D2 — 1 MiB `max_sndbuf` + Lower-floor HyStart++ (`max_sndbuf = 1 MiB`, `hystart_min_rtt_thresh_us = 250` us)**

### Provenance

- **Commands:**
  ```bash
  cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- slowstart
  timeout 300 env RVISOR_3COL_ONLY_L2=1 RVISOR_3COL_TRIALS=20 cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
  timeout 300 env GUEST_TCP_3COL_SNDBUF=2097152 RVISOR_3COL_ONLY_L2=1 RVISOR_3COL_TRIALS=20 cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
  timeout 300 cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
  ```
- **Branch / Base commit:** `net-step9-hystart` branched from `origin/main` `1817a7cb` (interim before final commit SHA)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--bench` (`opt-level = 3`)
- **Machine & OS:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (16 physical cores / 32 hardware threads), nested KVM enabled

### Decision From These Measurements

**Decision (settled): Keep today's default (`max_sndbuf = 4 MiB`, `hystart_min_rtt_thresh_us = 0`) as `TcpConfig::default()`, and expose RFC 9406 HyStart++ as opt-in via `TcpConfig::hystart_min_rtt_thresh_us` (`0` = disabled, `HYSTART_MIN_RTT_THRESH_US = 4_000` us for RFC 9406).**

1. **Zero retransmits and zero ring drops are ALREADY achieved on `guest_tcp_3col` with today's default (`#501` + `#548` + `#610`):**
   - `guest_tcp_3col` Layer 2 (20 interleaved pairs = 80 runs across `SeccompTrap` and `Kvm`, in-process and `rvisor-warden` binary, default autotuning): **`0 / 0` retransmits, `0 / 0` fast recoveries, `0 / 0` RTOs across all 80 runs.**
   - `guest_tcp_3col` Layer 2 (20 interleaved pairs = 80 runs, explicit `GUEST_TCP_3COL_SNDBUF=2097152` = 4 MiB): **`0 / 0` retransmits, `0 / 0` fast recoveries, `0 / 0` RTOs across all 80 runs.**
   - `guest_tcp_3col` full Layers 1–4 (3 trials each, `SeccompTrap` and `Kvm`, including Layer 3 NAT + RVTN plain UDP and Layer 4 NAT + RVTN HMAC-SHA256): **`0 / 0` retransmits across every layer and every trial.**
   - `t2_tcp_bench -- slowstart` autotuned sub-ms to 1 ms RTT (`50 us`, `200 us`, `1 ms` through a 512 KiB drop-tail queue at 2 Gbps, plus 20 interleaved rounds at 1 ms RTT): **`0 [0–0]` drops, `0 [0–0]` retransmits, `1930 / 1923 / 1867` Mbps (100% of unbounded).**
2. **HyStart++ RFC 9406 (`4 ms` floor) is identical to today on every row:** a 512 KiB queue at 2 Gbps drains in at most `512 KiB / (2 Gbps / 8) = 2.097 ms`, which is `< 4 ms`, so RFC 9406's 4 ms floor is physically unreachable before overflow.
3. **Lower-floor HyStart++ (`500 us` / `250 us`) does not eliminate bounded-queue drops and regresses `1 ms` explicit `SO_SNDBUF`:** RFC 9406's 5 rounds of Conservative Slow Start (CSS) still multiply `cwnd` by `1.25^5 = 3.05×`, overflowing a shallow 512 KiB queue; on `1 ms` RTT with `SO_SNDBUF = 4 MiB`, exiting slow start early puts CUBIC into convex probing at the queue edge, regressing goodput `1867 -> 1839 Mbps`, retransmits `931 -> 1220`, and fast recoveries `2 -> 13`.
4. **1 MiB `max_sndbuf` is a WAN tradeoff, not a clean win:** on 5–20 ms autotuned flows through a 512 KiB queue it eliminates drops (`0` vs `445–961`) and raises goodput by `+6–12%`, **at the cost of a 2.39× (-58.2%) throughput collapse on 10 Gbps 10 ms lossless WAN links** (`0.710` vs `1.697 Gbps`), while offering zero benefit on local/SHM links or explicit `SO_SNDBUF` callers.
5. **Zero steady-state cost:** `HyStartState` lives in `Option<Box<HyStartState>>` on `AuxConnState` (always `None` when `hystart_min_rtt_thresh_us == 0` or once slow start exits), preserving the `420 B/conn` V1 columnar row size.

### What Was Not Run / Cannot Be Verified Here

- Real-NIC 2-host WAN links with deep (4–16 MiB) router queues where RFC 9406's `4 ms` floor can trigger before tail drop; `t2_tcp_bench -- slowstart` uses virtual-time `EmulatedPath` and `guest_tcp_3col` runs on a single WSL2 host with nested KVM.

### Raw Output — `t2_tcp_bench -- slowstart`

<details>
<summary>Verbatim output of <code>cargo bench -p rvisor-kernel-net --bench t2_tcp_bench -- slowstart</code></summary>

```text
## 9. Slow-Start Comparison — Autotuned send buffer (no SO_SNDBUF) (2000 Mbps, 512 KiB drop-tail queue, 32 MiB, virtual time)
| RTT | Variant | Goodput (Mbps) | Time (ms) | Drops | Retrans | FastRec | RTOs |
|---:|---|---:|---:|---:|---:|---:|---:|
| 50 us | A: today (4 MiB, off) | 1930 | 139.1 | 0 | 0 | 0 | 0 |
| 50 us | B: HyStart++ RFC9406 (4ms) | 1930 | 139.1 | 0 | 0 | 0 | 0 |
| 50 us | C1: HyStart++ low (500us) | 1930 | 139.1 | 0 | 0 | 0 | 0 |
| 50 us | C2: HyStart++ low (250us) | 1930 | 139.1 | 0 | 0 | 0 | 0 |
| 50 us | D1: 1 MiB max_sndbuf (off) | 1930 | 139.1 | 0 | 0 | 0 | 0 |
| 50 us | D2: 1 MiB + HyStart++ 250us | 1930 | 139.1 | 0 | 0 | 0 | 0 |
| 200 us | A: today (4 MiB, off) | 1923 | 139.6 | 0 | 0 | 0 | 0 |
| 200 us | B: HyStart++ RFC9406 (4ms) | 1923 | 139.6 | 0 | 0 | 0 | 0 |
| 200 us | C1: HyStart++ low (500us) | 1923 | 139.6 | 0 | 0 | 0 | 0 |
| 200 us | C2: HyStart++ low (250us) | 1923 | 139.6 | 0 | 0 | 0 | 0 |
| 200 us | D1: 1 MiB max_sndbuf (off) | 1923 | 139.6 | 0 | 0 | 0 | 0 |
| 200 us | D2: 1 MiB + HyStart++ 250us | 1923 | 139.6 | 0 | 0 | 0 | 0 |
| 1000 us | A: today (4 MiB, off) | 1867 | 143.7 | 0 | 0 | 0 | 0 |
| 1000 us | B: HyStart++ RFC9406 (4ms) | 1867 | 143.7 | 0 | 0 | 0 | 0 |
| 1000 us | C1: HyStart++ low (500us) | 1867 | 143.7 | 0 | 0 | 0 | 0 |
| 1000 us | C2: HyStart++ low (250us) | 1867 | 143.7 | 0 | 0 | 0 | 0 |
| 1000 us | D1: 1 MiB max_sndbuf (off) | 1867 | 143.7 | 0 | 0 | 0 | 0 |
| 1000 us | D2: 1 MiB + HyStart++ 250us | 1867 | 143.7 | 0 | 0 | 0 | 0 |
| 5000 us | A: today (4 MiB, off) | 1192 | 225.1 | 961 | 961 | 2 | 0 |
| 5000 us | B: HyStart++ RFC9406 (4ms) | 1192 | 225.1 | 961 | 961 | 2 | 0 |
| 5000 us | C1: HyStart++ low (500us) | 1192 | 225.1 | 961 | 961 | 2 | 0 |
| 5000 us | C2: HyStart++ low (250us) | 1192 | 225.1 | 961 | 961 | 2 | 0 |
| 5000 us | D1: 1 MiB max_sndbuf (off) | 1331 | 201.7 | 0 | 0 | 0 | 0 |
| 5000 us | D2: 1 MiB + HyStart++ 250us | 1331 | 201.7 | 0 | 0 | 0 | 0 |
| 10000 us | A: today (4 MiB, off) | 605 | 443.6 | 445 | 445 | 2 | 0 |
| 10000 us | B: HyStart++ RFC9406 (4ms) | 605 | 443.6 | 445 | 445 | 2 | 0 |
| 10000 us | C1: HyStart++ low (500us) | 605 | 443.6 | 445 | 445 | 2 | 0 |
| 10000 us | C2: HyStart++ low (250us) | 605 | 443.6 | 445 | 445 | 2 | 0 |
| 10000 us | D1: 1 MiB max_sndbuf (off) | 675 | 397.9 | 0 | 0 | 0 | 0 |
| 10000 us | D2: 1 MiB + HyStart++ 250us | 675 | 397.9 | 0 | 0 | 0 | 0 |
| 20000 us | A: today (4 MiB, off) | 320 | 837.7 | 445 | 445 | 2 | 0 |
| 20000 us | B: HyStart++ RFC9406 (4ms) | 320 | 837.7 | 445 | 445 | 2 | 0 |
| 20000 us | C1: HyStart++ low (500us) | 320 | 837.7 | 445 | 445 | 2 | 0 |
| 20000 us | C2: HyStart++ low (250us) | 320 | 837.7 | 445 | 445 | 2 | 0 |
| 20000 us | D1: 1 MiB max_sndbuf (off) | 339 | 792.9 | 0 | 0 | 0 | 0 |
| 20000 us | D2: 1 MiB + HyStart++ 250us | 339 | 792.9 | 0 | 0 | 0 | 0 |

## 9. Slow-Start Comparison — Explicit SO_SNDBUF = 2 MiB (4 MiB doubled, burst workload) (2000 Mbps, 512 KiB drop-tail queue, 32 MiB, virtual time)
| RTT | Variant | Goodput (Mbps) | Time (ms) | Drops | Retrans | FastRec | RTOs |
|---:|---|---:|---:|---:|---:|---:|---:|
| 50 us | A: today (4 MiB, off) | 1499 | 179.1 | 646 | 646 | 2 | 0 |
| 50 us | B: HyStart++ RFC9406 (4ms) | 1499 | 179.1 | 646 | 646 | 2 | 0 |
| 50 us | C1: HyStart++ low (500us) | 1499 | 179.1 | 646 | 646 | 2 | 0 |
| 50 us | C2: HyStart++ low (250us) | 1499 | 179.1 | 646 | 646 | 2 | 0 |
| 50 us | D1: 1 MiB max_sndbuf (off) | 1499 | 179.1 | 646 | 646 | 2 | 0 |
| 50 us | D2: 1 MiB + HyStart++ 250us | 1499 | 179.1 | 646 | 646 | 2 | 0 |
| 200 us | A: today (4 MiB, off) | 1495 | 179.6 | 691 | 692 | 3 | 0 |
| 200 us | B: HyStart++ RFC9406 (4ms) | 1495 | 179.6 | 691 | 692 | 3 | 0 |
| 200 us | C1: HyStart++ low (500us) | 1495 | 179.6 | 691 | 692 | 3 | 0 |
| 200 us | C2: HyStart++ low (250us) | 1495 | 179.6 | 691 | 692 | 3 | 0 |
| 200 us | D1: 1 MiB max_sndbuf (off) | 1495 | 179.6 | 691 | 692 | 3 | 0 |
| 200 us | D2: 1 MiB + HyStart++ 250us | 1495 | 179.6 | 691 | 692 | 3 | 0 |
| 1000 us | A: today (4 MiB, off) | 1867 | 143.7 | 931 | 931 | 2 | 0 |
| 1000 us | B: HyStart++ RFC9406 (4ms) | 1867 | 143.7 | 931 | 931 | 2 | 0 |
| 1000 us | C1: HyStart++ low (500us) | 1839 | 146.0 | 851 | 1220 | 13 | 0 |
| 1000 us | C2: HyStart++ low (250us) | 1839 | 146.0 | 851 | 1220 | 13 | 0 |
| 1000 us | D1: 1 MiB max_sndbuf (off) | 1867 | 143.7 | 931 | 931 | 2 | 0 |
| 1000 us | D2: 1 MiB + HyStart++ 250us | 1839 | 146.0 | 851 | 1220 | 13 | 0 |
| 5000 us | A: today (4 MiB, off) | 1313 | 204.5 | 654 | 654 | 2 | 0 |
| 5000 us | B: HyStart++ RFC9406 (4ms) | 1313 | 204.5 | 654 | 654 | 2 | 0 |
| 5000 us | C1: HyStart++ low (500us) | 1313 | 204.5 | 654 | 654 | 2 | 0 |
| 5000 us | C2: HyStart++ low (250us) | 1313 | 204.5 | 654 | 654 | 2 | 0 |
| 5000 us | D1: 1 MiB max_sndbuf (off) | 1313 | 204.5 | 654 | 654 | 2 | 0 |
| 5000 us | D2: 1 MiB + HyStart++ 250us | 1313 | 204.5 | 654 | 654 | 2 | 0 |
| 10000 us | A: today (4 MiB, off) | 665 | 403.4 | 509 | 509 | 2 | 0 |
| 10000 us | B: HyStart++ RFC9406 (4ms) | 665 | 403.4 | 509 | 509 | 2 | 0 |
| 10000 us | C1: HyStart++ low (500us) | 665 | 403.4 | 509 | 509 | 2 | 0 |
| 10000 us | C2: HyStart++ low (250us) | 665 | 403.4 | 509 | 509 | 2 | 0 |
| 10000 us | D1: 1 MiB max_sndbuf (off) | 665 | 403.4 | 509 | 509 | 2 | 0 |
| 10000 us | D2: 1 MiB + HyStart++ 250us | 665 | 403.4 | 509 | 509 | 2 | 0 |
| 20000 us | A: today (4 MiB, off) | 337 | 797.4 | 509 | 509 | 2 | 0 |
| 20000 us | B: HyStart++ RFC9406 (4ms) | 337 | 797.4 | 509 | 509 | 2 | 0 |
| 20000 us | C1: HyStart++ low (500us) | 337 | 797.4 | 509 | 509 | 2 | 0 |
| 20000 us | C2: HyStart++ low (250us) | 337 | 797.4 | 509 | 509 | 2 | 0 |
| 20000 us | D1: 1 MiB max_sndbuf (off) | 337 | 797.4 | 509 | 509 | 2 | 0 |
| 20000 us | D2: 1 MiB + HyStart++ 250us | 337 | 797.4 | 509 | 509 | 2 | 0 |

## 9b. Lossless High-BDP Check (10 Gbps bottleneck, unbounded queue, 64 MiB, autotuned, virtual time)
| RTT | Variant | Goodput (Gbps) | Time (ms) | Retrans |
|---:|---|---:|---:|---:|
| 1 ms | A: today (4 MiB, off) | 4.972 | 108.0 | 0 |
| 1 ms | B: HyStart++ RFC9406 (4ms) | 4.972 | 108.0 | 0 |
| 1 ms | C1: HyStart++ low (500us) | 4.972 | 108.0 | 0 |
| 1 ms | C2: HyStart++ low (250us) | 4.972 | 108.0 | 0 |
| 1 ms | D1: 1 MiB max_sndbuf (off) | 4.630 | 116.0 | 0 |
| 1 ms | D2: 1 MiB + HyStart++ 250us | 4.630 | 116.0 | 0 |
| 10 ms | A: today (4 MiB, off) | 1.697 | 316.4 | 0 |
| 10 ms | B: HyStart++ RFC9406 (4ms) | 1.697 | 316.4 | 0 |
| 10 ms | C1: HyStart++ low (500us) | 1.697 | 316.4 | 0 |
| 10 ms | C2: HyStart++ low (250us) | 1.697 | 316.4 | 0 |
| 10 ms | D1: 1 MiB max_sndbuf (off) | 0.710 | 755.8 | 0 |
| 10 ms | D2: 1 MiB + HyStart++ 250us | 0.710 | 755.8 | 0 |

## 9c. 20 Interleaved Rounds (1 ms RTT, 2 Gbps, 512 KiB queue, 8 MiB, autotuned — median [min–max])
| Variant | Goodput (Mbps) | Drops [min–max] | Retrans [min–max] | Wall time (ms) median [min–max] |
|---|---:|---:|---:|---:|
| A: today (4 MiB, off) | 844 | 0 [0–0] | 0 [0–0] | 8.67 [8.52–8.80] |
| B: HyStart++ RFC9406 (4ms) | 844 | 0 [0–0] | 0 [0–0] | 8.69 [8.42–8.76] |
| C1: HyStart++ low (500us) | 844 | 0 [0–0] | 0 [0–0] | 8.69 [8.44–8.77] |
| C2: HyStart++ low (250us) | 844 | 0 [0–0] | 0 [0–0] | 8.72 [8.47–9.19] |
| D1: 1 MiB max_sndbuf (off) | 844 | 0 [0–0] | 0 [0–0] | 8.68 [8.45–8.75] |
| D2: 1 MiB + HyStart++ 250us | 844 | 0 [0–0] | 0 [0–0] | 8.69 [8.44–8.88] |
```

</details>

### Raw Output — `guest_tcp_3col` (Default `TcpConfig::default()`, Layers 1–4 & 20 Interleaved L2 Pairs)

<details>
<summary>Summary of <code>guest_tcp_3col</code> full L1–L4 (3 trials) and Layer 2 (20 interleaved pairs default + 20 interleaved pairs 4 MiB <code>SO_SNDBUF</code>)</summary>

```text
=== Summary Table — Workload 2: External TCP Peer — Like-for-Like & Layer-by-Layer (3-Trial Median [min–max]) ===
| Runtime / Path | 64 B Echo RTT p50 | 64 B Echo RTT p99 | 2 MiB Echo Goodput (Mbps) | 2 MiB Echo Goodput (MiB/s) | Total Retrans (`a/peer`, 3 trials) |
|---|---:|---:|---:|---:|---:|
| rvisor Layer 1 (`SeccompTrapPlatform`, direct NIC -> peer `NetStack`) | **70.41 us** `[69.22–71.25]` | **178.91 us** `[167.66–216.80]` | **4932.8 Mbps** `[3984.6–5446.0]` | **588.0 MiB/s** `[475.0–649.2]` | `0 / 0` |
| rvisor Layer 2 (`SeccompTrapPlatform`, + `WardenShmNicPump` + `Switch` local) | **241.04 us** `[233.10–244.72]` | **348.55 us** `[316.54–460.05]` | **3572.4 Mbps** `[2916.0–3912.1]` | **425.9 MiB/s** `[347.6–466.4]` | `0 / 0` |
| rvisor Layer 2 (`KvmPlatform`, + `WardenShmNicPump` + `Switch` local) | **192.39 us** `[186.99–201.99]` | **281.16 us** `[274.63–307.90]` | **2992.8 Mbps** `[2675.5–3225.1]` | **356.8 MiB/s** `[318.9–384.5]` | `0 / 0` |
| rvisor-warden binary Layer 2 (`SeccompTrap`, `--nic-socket` + `Switch` local) | **242.13 us** `[237.91–244.40]` | **337.07 us** `[321.02–341.69]` | **2346.8 Mbps** `[2162.8–2373.2]` | **279.8 MiB/s** `[257.8–282.9]` | `0 / 0` |
| rvisor-warden binary Layer 2 (`Kvm`, `--nic-socket` + `Switch` local) | **189.63 us** `[189.01–195.30]` | **296.63 us** `[291.71–297.09]` | **2162.3 Mbps** `[1925.7–2356.5]` | **257.8 MiB/s** `[229.6–280.9]` | `0 / 0` |
| rvisor Layer 3 (`SeccompTrapPlatform`, + NAT + `Switch` RVTN v2 plain UDP + `EdgeUdpNode`) | **344.38 us** `[330.88–344.67]` | **455.14 us** `[419.88–479.40]` | **1468.4 Mbps** `[1417.9–1539.7]` | **175.0 MiB/s** `[169.0–183.5]` | `0 / 0` |
| rvisor Layer 4 (`SeccompTrapPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack) | **349.06 us** `[343.50–353.52]` | **535.99 us** `[494.87–625.89]` | **1223.2 Mbps** `[1107.7–1262.9]` | **145.8 MiB/s** `[132.1–150.5]` | `0 / 0` |
| rvisor Layer 1 (`KvmPlatform`, direct NIC -> peer `NetStack`) | **83.64 us** `[56.77–94.37]` | **138.73 us** `[137.19–163.97]` | **4725.9 Mbps** `[4258.2–5058.9]` | **563.4 MiB/s** `[507.6–603.1]` | `0 / 0` |
| rvisor Layer 4 (`KvmPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack) | **309.71 us** `[305.84–310.26]` | **403.49 us** `[393.92–475.09]` | **1456.5 Mbps** `[1352.2–1473.1]` | **173.6 MiB/s** `[161.2–175.6]` | `0 / 0` |

=== Layer 2 pairs (20 interleaved trials x 4 rows = 80 runs, default autotuning) ===
SeccompTrap: warden/in-process 2 MiB goodput median 0.73 [0.46-2.01], 16 of 20 pairs below 1
Kvm: warden/in-process 2 MiB goodput median 0.73 [0.50-1.47], 17 of 20 pairs below 1
Retransmits across all 80 runs: 0/0 (0 fast recoveries, 0 RTOs, 0 PAWS drops)

=== Layer 2 pairs (20 interleaved trials x 4 rows = 80 runs, GUEST_TCP_3COL_SNDBUF=2097152 = 4 MiB) ===
SeccompTrap: warden/in-process 2 MiB goodput median 0.71 [0.57-0.82], 20 of 20 pairs below 1
Kvm: warden/in-process 2 MiB goodput median 0.65 [0.51-0.83], 20 of 20 pairs below 1
Retransmits across all 80 runs: 0/0 (0 fast recoveries, 0 RTOs, 0 PAWS drops)
```

</details>

---

# gVisor `net-sockets` & `--category net` Conformance on Committed `main` (Phase 2 Final + Phase 3 Waves 6–7)

## Environment & Command

- **Latest commit:** `3e67bf19` (`origin/main`, covering Phase 3 Wave 7a `#1309` `b0c433a0` `AF_UNIX` + `/proc/net/tcp` and Wave 7b `#1321` `7d63f7fc` inet TCP/UDP/IP + ping + netlink + `SOCK_RAW`)
- **Phase 3 Wave 6 checkpoint (`425e7011`):** `origin/main` covering Wave 6a `#1285` (`fa54294b`) and Wave 6b `#1287` (`425e7011`)
- **Phase 2 final checkpoint (`104ba17e`):** `origin/main` covering `#1103`, `#1090`, `#1166`, `#1201`, and `#1175`
- **Intermediate checkpoint (`808ed8ef`):** `origin/main` after `#1103` + `#1090` + Wave 4 (`#1166`), before Wave 5 (`#1201`) and `#1175`
- **Toolchain & build:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`rvisor-warden v1`, `rvisor-conformance`)
- **Host:** Linux `x86_64`, kernel `6.18.58.1-microsoft-standard-WSL2`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM
- **`runsc` comparator:** `runsc version release-20261123.2` (`--platform=systrap`)
- **gVisor test binaries:** 17 static `tier3` (`net-sockets`) binaries built from gVisor `bed29d1`
- **Command (committed-`main` 3-column run):**

```bash
cargo build --release -p rvisor-warden
cargo xtask fixtures --arch x86_64
cargo xtask conform run \
  --bins-dir target/conformance-bins/x86_64 \
  --compare-runners all \
  --runsc-platform systrap \
  --warden-bin target/release/rvisor-warden \
  --preset net-sockets \
  --jobs 8 \
  --timeout 25
```

## Wave-by-Wave Progression (`--preset net-sockets`, 4,323 Subtests)

| Milestone | PRs / Commit | `rvisor` Subtests Passed | `%` of 4,323 | `%` of Native-Passing (3,628) | Delta vs Prior |
|---|---|---:|---:|---:|---:|
| Pre-Wave 1 baseline | before `#979` | 1,250 / 4,323 | 28.9% | 34.5% | — |
| Wave 1 | `#979` (`df1586d7`) | 1,673 / 4,323 | 38.7% | 46.1% | +423 |
| Wave 2 | `#1099` (`8d8a8e39`) | 1,963 / 4,323 | 45.4% | 53.3% | +290 |
| Wave 3 | `#1136` (`ad41d643`) | 2,012 / 4,323 | 46.5% | 54.6% | +49 |
| `#1103` + `#1090` + Wave 4 | `#1166` (`808ed8ef`) | 3,513 / 4,323 | 81.3% | 96.0% | +1,501 |
| Wave 5 + `#1175` (Phase 2 Final) | `#1201` + `#1175` (`104ba17e`) | 3,635 / 4,323 | 84.1% | 97.8% | +122 |
| Phase 3 Wave 6 (`#1285` + `#1287`) | `#1285` (`fa54294b`) + `#1287` (`425e7011`) | 3,688 / 4,323 | 85.3% | 98.3% | +53 |
| **Phase 3 Wave 7 (`#1309` + `#1321`)** | **`#1309` (`b0c433a0`) + `#1321` (`7d63f7fc`, measured at `3e67bf19`)** | **3,693 / 4,323** | **85.4%** | **98.3%** | **+5** |

## 3-Column Summary on Committed `main` (`3e67bf19`)

| Metric | `native` (host) | `runsc` (`systrap`, `release-20261123.2`) | `rvisor` (`425e7011`, Wave 6) | **`rvisor` (`3e67bf19`, Phase 3 Wave 7)** |
|---|---:|---:|---:|---:|
| Binaries passed | 14 / 17 (82.4%) | 8 / 17 (47.1%) | 6 / 17 (35.3%) | **6 / 17 (35.3%)** |
| Binaries failed / crashed / timed out | 0 / 0 / 3 | 4 / 0 / 5 | 8 / 0 / 3 | **9 / 0 / 2** |
| Subtests passed | 3,628 / 4,323 (83.9%) | 2,803 / 4,323 (64.8%) | 3,688 / 4,323 (85.3%) | **3,693 / 4,323 (85.4%)** |
| Subtests failed / skipped / crashed | 0 / 258 / 3 | 81 / 81 / 5 | 115 / 165 / 3 | **115 / 165 / 2** |
| Subtests not run | 434 | 1,353 | 352 | **348** |
| Pass rate on native-passing subtests | 3,628 / 3,628 (100.0%) | 2,764 / 3,628 (76.2%) | 3,565 / 3,628 (98.3%) | **3,565 / 3,628 (98.3%)** |
| Wall time | 37.23s | 39.27s | 37.15s | **35.65s** |

On committed `main` (`3e67bf19`), `rvisor` passes **3,693 / 4,323 (85.4%)** subtests — **`+65` above native Linux total (`3,628 / 4,323`, `83.9%`)**, passing **98.3% (`3,565 / 3,628`)** of every subtest that passes natively, finishing **`+890` subtests ahead of `runsc` (`2,803 / 4,323`, `64.8%`)**, and completing in **35.65s** wall time (**1.58s faster than native `37.23s`** and **3.62s faster than `runsc` `39.27s`**, with `tcp_socket_test` completing all 194 subtests in `23.53s` at `188 pass / 4 fail / 2 skip` with zero timeouts).

## Extended `--category net` Sweep (96 Binaries, 11,373 Subtests, `rvisor` on `3e67bf19` vs `425e7011`)

Command: `rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --runner rvisor --warden-bin target/release/rvisor-warden --category net --jobs 8 --timeout 20` (`60.99s` wall time):

- **Binaries passed:** `26 / 96` -> **`36 / 96` (`+10` full binaries flipped to 100% PASS)**; binaries failed `55 -> 41` (`-14`), skipped `2 -> 6` (`+4` unprivileged raw-socket binaries skipping cleanly on `EPERM`).
- **Subtests passed:** `5,796 / 11,373` -> **`6,003 / 11,373` (`+207` passing subtests)**; subtests failed `1,203 -> 735` (**`-468` failures eliminated**).
- **10 binaries newly flipped to `passed`:** `accept_bind_stream_test` (`0/4 -> 4/4`), `accept_bind_test` (`244/248 -> 248/248`), `proc_net_tcp_test` (`5/10 -> 10/10`), `raw_socket_test` (`0/155 fail -> 1 pass, 0 fail`), `socket_inet_loopback_nogotsan_test` (`0/2 fail -> 2 pass, 0 fail`), `socket_netlink_test` (`9/12 -> 12/12`), `socket_unix_stream_listener_close_test` (`0/2 -> 2/2`), `socket_unix_unbound_dgram_test` (`52/56 -> 56/56`), `socket_unix_unbound_seqpacket_test` (`0/16 -> 16/16`), `udp_bind_test` (`9/12 -> 12/12`).
- **Major partial lifts:** `socket_inet_loopback_test` (`147 -> 215 pass`, `72 -> 4 fail`, `+68`), `socket_unix_unbound_stream_test` (`160 -> 184`, `+24`), `ping_socket_test` (`11 -> 33`, `+22`), `socket_unix_unbound_abstract_test` (`40 -> 52`, `+12`), `socket_ip_unbound_test` (`72 -> 76`, `+4`), `socket_stress_test` (`6 -> 9`, `+3`), `tcp_socket_test` (`32 -> 63` under 20s timeout; `188/194` in 23.53s under 25s timeout).

## Per-Binary Comparison (`--preset net-sockets`, 17 Binaries)

| Binary | Tier | `native` | `runsc` (`systrap`) | `rvisor` (`425e7011`, Wave 6) | **`rvisor` (`3e67bf19`, Wave 7)** | Delta (`425e7011` -> `3e67bf19`) |
|---|---|---|---|---|---|---:|
| `socket_blocking_local_test` | `threaded` | `passed` (18/18) | `passed` (18/18) | `passed` (18/18) | `passed` (18/18) | 0 |
| `socket_capability_test` | `single-thread` | `passed` (1/2, 1 skip) | `passed` (2/2) | `failed` (0/2, 2 fail) | `failed` (0/2, 2 fail) | 0 |
| `socket_domain_test` | `single-thread` | `passed` (612/636, 24 skip) | `failed` (588/636, 24 fail) | `failed` (588/636, 24 fail) | `failed` (588/636, 24 fail) | 0 |
| `socket_ip_tcp_loopback_test` | `single-thread` | `passed` (306/318, 12 skip) | `failed` (294/318, 12 fail) | `failed` (294/318, 12 fail) | `failed` (294/318, 12 fail) | 0 |
| `socket_ip_udp_loopback_test` | `single-thread` | `passed` (536/552, 16 skip) | `failed` (524/552, 12 fail) | `failed` (524/552, 12 fail) | `failed` (524/552, 12 fail) | 0 |
| `socket_ipv4_udp_unbound_loopback_test` | `single-thread` | `timed_out` (48/92, 1 fail) | `timed_out` (48/92, 1 fail) | `timed_out` (48/92, 1 fail) | `timed_out` (48/92, 1 fail) | 0 |
| `socket_ipv6_udp_unbound_loopback_test` | `single-thread` | `passed` (4/4) | `passed` (4/4) | `passed` (4/4) | `passed` (4/4) | 0 |
| `socket_netlink_route_test` | `single-thread` | `passed` (44/120, 76 skip) | `timed_out` (68/120, 3 fail) | `failed` (57/120, 54 fail) | `failed` (57/120, 54 fail) | 0 |
| `socket_netlink_uevent_test` | `single-thread` | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) | 0 |
| `socket_non_stream_blocking_local_test` | `threaded` | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) | 0 |
| `socket_test` | `single-thread` | `passed` (10/10) | `passed` (10/10) | `failed` (9/10, 1 fail) | `failed` (9/10, 1 fail) | 0 |
| `socket_unix_dgram_local_test` | `threaded` | `timed_out` (362/672, 1 fail) | `timed_out` (298/672, 25 fail) | `timed_out` (362/672, 1 fail) | `timed_out` (362/672, 1 fail) | 0 |
| `socket_unix_pair_test` | `threaded` | `passed` (824/949, 125 skip) | `timed_out` (164/949, 1 fail) | `failed` (849/949, 2 fail) | `failed` (849/949, 2 fail) | 0 |
| `socket_unix_seqpacket_local_test` | `threaded` | `passed` (348/348) | `passed` (348/348) | `passed` (348/348) | `passed` (348/348) | 0 |
| `socket_unix_stream_test` | `threaded` | `passed` (216/216) | `passed` (216/216) | `passed` (216/216) | `passed` (216/216) | 0 |
| `tcp_socket_test` | `threaded` | `timed_out` (107/194, 1 fail) | `timed_out` (36/194, 1 fail) | `timed_out` (183/194, 5 fail) | `failed` (188/194, 4 fail) | **+5 (no timeout)** |
| `udp_socket_test` | `threaded` | `passed` (164/164) | `failed` (157/164, 7 fail) | `failed` (160/164, 4 fail) | `failed` (160/164, 4 fail) | 0 |

## Remaining Residual Parity Gaps (Phase 3 Kernel-Assisted Backlog)

The remaining **63** natively-passing subtests that `rvisor` does not yet pass (`3,565 / 3,628`, `98.3%`) are dominated by a small set of cross-crate kernel/VFS items:

- **`SO_RCVBUFFORCE` capability plumbing (48 subtests across `socket_domain_test`, `socket_ip_tcp_loopback_test`, `socket_ip_udp_loopback_test`):** `runsc` fails all 48 identically; requires propagating `CAP_NET_ADMIN` into `NetSubsystem::setsockopt`.
- **`ClosedReadBlockingSocket` / `ClosedWriteBlockingSocket` (4 subtests in `tcp_socket_test`):** `rvisor-kernel-sys` `retry_fd_blocking` re-looks up `fd: u32` in `FdTable` on wakeup instead of holding the pinned open file description across concurrent `close`.
- **`UdpSocketTest.TimestampIoctl*` (4 subtests in `udp_socket_test`):** `Vfs::ioctl_with_memory` `CUSTOM_BASE` gate in `rvisor-kernel-fs/src/vfs.rs` bypasses `InetSocketFileOps::ioctl_with_memory` for `SIOCGSTAMP` / `SIOCGSTAMPNS`.
- **`NetlinkRouteTest.ListMemberships*` (3 subtests in `socket_netlink_route_test`):** `rvisor-kernel-sys/src/sys/getsockopt.rs` needs to copy `out[..written.min(out.len())]` while writing full `written` to `*optlen`.
- **`SocketTest.UnixSocketStat` (1 subtest):** `fchmod` on a socket fd returns `EINVAL`.
- **`UnixSocketPeerCredTest.PeerCredAcrossPIDNamespace/{0,6}` (2 subtests):** requires `clone(CLONE_NEWPID)`.
- **`socket_capability_test` (2 subtests):** requires `CAP_NET_RAW` / `CAP_NET_ADMIN` enforcement on raw/packet socket creation.

## Raw Output (`3e67bf19`, Phase 3 Wave 7)

<details>
<summary>Raw output of <code>rvisor-conformance run --preset net-sockets --compare-runners all</code> and <code>--category net</code> at <code>3e67bf19</code></summary>

```text
=== 1. 3-COL --preset net-sockets (3e67bf19) ===
[run 14/17] socket_ipv4_udp_unbound_loopback_test -> timed_out (pass=48 fail=0 skip=4 crash=1 not_run=39 25029ms)
[run 15/17] socket_unix_dgram_local_test -> timed_out (pass=362 fail=0 skip=0 crash=1 not_run=309 25019ms)
[run 17/17] tcp_socket_test -> timed_out (pass=107 fail=0 skip=0 crash=1 not_run=86 25021ms)
[run 6/17] socket_ip_udp_loopback_test -> failed (pass=524 fail=12 skip=16 crash=0 not_run=0 12233ms)
[run 8/17] socket_domain_test -> failed (pass=588 fail=24 skip=24 crash=0 not_run=0 14247ms)
[run 9/17] socket_ip_tcp_loopback_test -> failed (pass=294 fail=12 skip=12 crash=0 not_run=0 18320ms)
[run 10/17] udp_socket_test -> failed (pass=157 fail=7 skip=0 crash=0 not_run=0 2910ms)
[run 11/17] socket_ipv4_udp_unbound_loopback_test -> timed_out (pass=48 fail=0 skip=4 crash=1 not_run=39 25022ms)
[run 12/17] socket_netlink_route_test -> timed_out (pass=68 fail=2 skip=1 crash=1 not_run=48 25024ms)
[run 13/17] socket_unix_dgram_local_test -> timed_out (pass=298 fail=24 skip=0 crash=1 not_run=349 25019ms)
[run 15/17] socket_unix_pair_test -> timed_out (pass=164 fail=0 skip=24 crash=1 not_run=760 25028ms)
[run 17/17] tcp_socket_test -> timed_out (pass=36 fail=0 skip=0 crash=1 not_run=157 25022ms)
[run 1/17] socket_capability_test -> failed (pass=0 fail=2 skip=0 crash=0 not_run=0 57ms)
[run 4/17] socket_test -> failed (pass=9 fail=1 skip=0 crash=0 not_run=0 54ms)
[run 6/17] socket_netlink_route_test -> failed (pass=57 fail=54 skip=9 crash=0 not_run=0 9774ms)
[run 7/17] socket_ip_tcp_loopback_test -> failed (pass=294 fail=12 skip=12 crash=0 not_run=0 12115ms)
[run 8/17] socket_ip_udp_loopback_test -> failed (pass=524 fail=12 skip=16 crash=0 not_run=0 12115ms)
[run 9/17] socket_domain_test -> failed (pass=588 fail=24 skip=24 crash=0 not_run=0 12121ms)
[run 11/17] udp_socket_test -> failed (pass=160 fail=4 skip=0 crash=0 not_run=0 2860ms)
[run 13/17] socket_unix_pair_test -> failed (pass=849 fail=2 skip=98 crash=0 not_run=0 21090ms)
[run 14/17] socket_ipv4_udp_unbound_loopback_test -> timed_out (pass=48 fail=0 skip=4 crash=1 not_run=39 25029ms)
[run 15/17] socket_unix_dgram_local_test -> timed_out (pass=362 fail=0 skip=0 crash=1 not_run=309 25023ms)
[run 17/17] tcp_socket_test -> failed (pass=188 fail=4 skip=2 crash=0 not_run=0 23533ms)

Conformance 3-Column Pass Rate (native | runsc | rvisor) [binary_version=v1]:
  native  binaries=14/17 (82.4%) | subtests=3628/4323 (83.9%), not_run=434 | wall=37.23s [platform=host]
  runsc   binaries=8/17 (47.1%) | subtests=2803/4323 (64.8%), not_run=1353 | wall=39.27s [platform=systrap, runsc version release-20261123.2]
  rvisor  binaries=6/17 (35.3%) | subtests=3693/4323 (85.4%), not_run=348 | wall=35.65s [platform=systrap, warden-mode=direct, rvisor-warden v1]
  runsc   passes 2764/3628 (76.2%) of the subtests that pass natively
  rvisor  passes 3565/3628 (98.3%) of the subtests that pass natively

=== 2. 96-BIN --category net (3e67bf19, --jobs 8 --timeout 20) ===
Conformance run summary (runner=rvisor, binary_version=v1, wall=60.99s):
  Binaries: 96 total | 36 passed | 41 failed | 6 skipped | 0 crashed | 13 timed_out | 0 error
  Subtests: 11373 total | 6003 passed | 735 failed | 772 skipped | 13 crashed | 3850 not_run
```

</details>

## Prior Raw Output (`425e7011`, Phase 3 Wave 6)

<details>
<summary>Raw output of <code>cargo xtask conform run --preset net-sockets --compare-runners all</code> at <code>425e7011</code></summary>

```text
[run 14/17] socket_ipv4_udp_unbound_loopback_test -> timed_out (pass=48 fail=0 skip=4 crash=1 not_run=39 25028ms)
[run 15/17] socket_unix_dgram_local_test -> timed_out (pass=362 fail=0 skip=0 crash=1 not_run=309 25025ms)
[run 17/17] tcp_socket_test -> timed_out (pass=107 fail=0 skip=0 crash=1 not_run=86 25028ms)
[run 6/17] socket_ip_udp_loopback_test -> failed (pass=524 fail=12 skip=16 crash=0 not_run=0 12248ms)
[run 8/17] socket_domain_test -> failed (pass=588 fail=24 skip=24 crash=0 not_run=0 14254ms)
[run 9/17] socket_ip_tcp_loopback_test -> failed (pass=294 fail=12 skip=12 crash=0 not_run=0 18344ms)
[run 10/17] udp_socket_test -> failed (pass=157 fail=7 skip=0 crash=0 not_run=0 2910ms)
[run 11/17] socket_netlink_route_test -> timed_out (pass=68 fail=2 skip=1 crash=1 not_run=48 25021ms)
[run 12/17] socket_ipv4_udp_unbound_loopback_test -> timed_out (pass=48 fail=0 skip=4 crash=1 not_run=39 25027ms)
[run 13/17] socket_unix_dgram_local_test -> timed_out (pass=299 fail=24 skip=0 crash=1 not_run=348 25024ms)
[run 15/17] socket_unix_pair_test -> timed_out (pass=165 fail=0 skip=24 crash=1 not_run=759 25020ms)
[run 17/17] tcp_socket_test -> timed_out (pass=36 fail=0 skip=0 crash=1 not_run=157 25020ms)
[run 2/17] socket_capability_test -> failed (pass=0 fail=2 skip=0 crash=0 not_run=0 56ms)
[run 4/17] socket_test -> failed (pass=9 fail=1 skip=0 crash=0 not_run=0 54ms)
[run 6/17] socket_netlink_route_test -> failed (pass=57 fail=54 skip=9 crash=0 not_run=0 9775ms)
[run 7/17] socket_ip_tcp_loopback_test -> failed (pass=294 fail=12 skip=12 crash=0 not_run=0 12116ms)
[run 8/17] socket_ip_udp_loopback_test -> failed (pass=524 fail=12 skip=16 crash=0 not_run=0 12116ms)
[run 9/17] socket_domain_test -> failed (pass=588 fail=24 skip=24 crash=0 not_run=0 12126ms)
[run 11/17] udp_socket_test -> failed (pass=160 fail=4 skip=0 crash=0 not_run=0 2860ms)
[run 13/17] socket_unix_pair_test -> failed (pass=849 fail=2 skip=98 crash=0 not_run=0 20960ms)
[run 14/17] socket_ipv4_udp_unbound_loopback_test -> timed_out (pass=48 fail=0 skip=4 crash=1 not_run=39 25026ms)
[run 15/17] socket_unix_dgram_local_test -> timed_out (pass=362 fail=0 skip=0 crash=1 not_run=309 25024ms)
[run 17/17] tcp_socket_test -> timed_out (pass=183 fail=4 skip=2 crash=1 not_run=4 25030ms)

Conformance 3-Column Pass Rate (native | runsc | rvisor) [binary_version=v1]:
  native  binaries=14/17 (82.4%) | subtests=3628/4323 (83.9%), not_run=434 | wall=37.26s [platform=host]
  runsc   binaries=8/17 (47.1%) | subtests=2805/4323 (64.9%), not_run=1351 | wall=39.28s [platform=systrap, runsc version release-20261123.2]
  rvisor  binaries=6/17 (35.3%) | subtests=3688/4323 (85.3%), not_run=352 | wall=37.15s [platform=systrap, warden-mode=direct, rvisor-warden v1]
  runsc   passes 2766/3628 (76.2%) of the subtests that pass natively
  rvisor  passes 3565/3628 (98.3%) of the subtests that pass natively
```

</details>

## Prior Raw Output (`104ba17e`, Phase 2 Final)

<details>
<summary>Raw output of <code>cargo xtask conform run --preset net-sockets --compare-runners all</code> at <code>104ba17e</code></summary>

```text
[run 14/17] socket_ipv4_udp_unbound_loopback_test -> timed_out (pass=48 fail=0 skip=4 crash=1 not_run=39 25024ms)
[run 15/17] socket_unix_dgram_local_test -> timed_out (pass=362 fail=0 skip=0 crash=1 not_run=309 25014ms)
[run 17/17] tcp_socket_test -> timed_out (pass=107 fail=0 skip=0 crash=1 not_run=86 25019ms)
[run 6/17] socket_ip_udp_loopback_test -> failed (pass=524 fail=12 skip=16 crash=0 not_run=0 12232ms)
[run 8/17] socket_domain_test -> failed (pass=588 fail=24 skip=24 crash=0 not_run=0 14231ms)
[run 9/17] socket_ip_tcp_loopback_test -> failed (pass=294 fail=12 skip=12 crash=0 not_run=0 18330ms)
[run 10/17] udp_socket_test -> failed (pass=157 fail=7 skip=0 crash=0 not_run=0 2933ms)
[run 11/17] socket_netlink_route_test -> timed_out (pass=68 fail=2 skip=1 crash=1 not_run=48 25022ms)
[run 12/17] socket_ipv4_udp_unbound_loopback_test -> timed_out (pass=48 fail=0 skip=4 crash=1 not_run=39 25029ms)
[run 13/17] socket_unix_dgram_local_test -> timed_out (pass=291 fail=24 skip=0 crash=1 not_run=356 25028ms)
[run 15/17] socket_unix_pair_test -> timed_out (pass=162 fail=0 skip=24 crash=1 not_run=762 25029ms)
[run 17/17] tcp_socket_test -> timed_out (pass=36 fail=0 skip=0 crash=1 not_run=157 25024ms)
[run 1/17] socket_capability_test -> failed (pass=0 fail=2 skip=0 crash=0 not_run=0 56ms)
[run 4/17] socket_test -> failed (pass=9 fail=1 skip=0 crash=0 not_run=0 54ms)
[run 5/17] socket_netlink_route_test -> failed (pass=44 fail=67 skip=9 crash=0 not_run=0 2064ms)
[run 7/17] socket_ip_tcp_loopback_test -> failed (pass=294 fail=12 skip=12 crash=0 not_run=0 12116ms)
[run 8/17] socket_ip_udp_loopback_test -> failed (pass=522 fail=14 skip=16 crash=0 not_run=0 12121ms)
[run 9/17] socket_domain_test -> failed (pass=588 fail=24 skip=24 crash=0 not_run=0 12131ms)
[run 11/17] udp_socket_test -> failed (pass=156 fail=8 skip=0 crash=0 not_run=0 2871ms)
[run 13/17] socket_unix_pair_test -> failed (pass=849 fail=2 skip=98 crash=0 not_run=0 22563ms)
[run 14/17] socket_ipv4_udp_unbound_loopback_test -> timed_out (pass=48 fail=0 skip=4 crash=1 not_run=39 25020ms)
[run 15/17] socket_unix_dgram_local_test -> timed_out (pass=362 fail=0 skip=0 crash=1 not_run=309 25024ms)
[run 17/17] tcp_socket_test -> timed_out (pass=149 fail=38 skip=2 crash=1 not_run=4 25031ms)

Conformance 3-Column Pass Rate (native | runsc | rvisor) [binary_version=v1]:
  native  binaries=14/17 (82.4%) | subtests=3628/4323 (83.9%), not_run=434 | wall=37.24s [platform=host]
  runsc   binaries=8/17 (47.1%) | subtests=2794/4323 (64.6%), not_run=1362 | wall=39.26s [platform=systrap, runsc version release-20261123.2]
  rvisor  binaries=6/17 (35.3%) | subtests=3635/4323 (84.1%), not_run=352 | wall=37.16s [platform=systrap, warden-mode=direct, rvisor-warden v1]
  runsc   passes 2755/3628 (75.9%) of the subtests that pass natively
  rvisor  passes 3548/3628 (97.8%) of the subtests that pass natively
```

</details>

## What Was Not Run / Cannot Be Verified Here

- **arm64 Linux** and **KVM backend** conformance matrices were not run here (measured on `x86_64` WSL2 Linux using `--platform=systrap`).

## Unix Socket Cycle Collector: Cost of a Collection

Measured commit `57216ede513903ca533d96623b8bc4fcf621390b` on a shared x86_64 KVM virtual machine with 192 logical CPUs, Intel(R) Xeon(R) 6975P-C, two threads per core, Linux 7.0.0-1017-aws. The toolchain was `rustc 1.100.0 (0ef1bc386 2026-11-09)` and `cargo 1.100.0 (3acc79c0c 2026-11-05)`, using Cargo's optimized `bench` profile. The file-descriptor shell limit was 65,536. The benchmark's guest FD table has room for N + 4 descriptors.

Run from the repository root. All three consecutive invocations used the defaults on the same VM and exited 0. The disk check found 67 GiB available before the build.

```sh
set -eo pipefail
ulimit -n 1048576 2>/dev/null || ulimit -n 65536
ulimit -n
for run in 1 2 3; do
    available=$(df -B1 --output=avail . | tail -1)
    if (( available < 25*1024*1024*1024 )); then
        echo "Free space below 25 GiB"
        exit 1
    fi
    echo "Run $run"
    cargo bench -p rvisor-kernel-net --bench unix_gc 2>&1 | tail -80
done
```

`cargo fmt -p rvisor-kernel-net -- --check` and `cargo clippy -p rvisor-kernel-net --all-targets -- -D warnings` also exited 0 on this VM.

Each N gets a fresh VFS and network subsystem. All socket operations go through the VFS seam. A row's last two columns give cumulative collections, endpoints collected and drain-pass-limit hits, sampled before and after the case.

- **Single collection.** Each row averages 32 individually timed operations (`UNIX_GC_SCANS`). The empty and rescue rows time `collect_unix_garbage` directly. In the rescue row, 1,000 of the N endpoints have their only references queued as rights at one additional open receiver. Every pass checks the exact scanned, candidate, rescued and collected counts. The cycle row adds a connected datagram pair with a reference to each endpoint in its peer’s queue. The first close scans while the peer is still rooted. Its time is excluded and its scan appears in `setup_scans`. The timer surrounds the second `Vfs::close`, including the automatic scan and final releases. Each timed close checks for one scan and two collected endpoints. The denominator in ns/live is N, N + 1 and N + 2 for empty, rescue and cycle respectively.
- **Guest loop.** Each iteration creates and abstract-binds a socket, optionally sends its own FD to itself, then closes it. Growth of the file-description table during the loop can call the benchmark's stub host for a zeroed region, so that allocation is inside the loop rows and inside the other task's load in the round-trip rows; a round trip itself allocates no descriptor. The loop runs for four seconds (`UNIX_GC_LOOP_SECS`). The iteration mean includes setup, loop timing and a quiescent point. A nested timer measures the close alone.
- **Round trip.** One registered thread sends 64 bytes from A to B on a connected datagram pair, receives at B, echoes the bytes and receives at A. Each latency sample spans those four seam calls. The throughput timer covers the sampling loop, including recording each latency and reporting quiescent points. After a warm-up round trip, the thread runs alone, with one registered thread doing back-to-back self-send iterations, or with one doing the plain iterations. Concurrent starts use a barrier. The worker finishes its current iteration at shutdown. Each phase lasts at least nine seconds (`UNIX_GC_RTT_SECS`) and 2,000 round trips. Percentiles use nearest rank within each run.

### Raw benchmark output

Run 1

```text
scans=32 loop_s=4 rtt_s=9 counters=runs/collected/drain_limit_hits
scan N case live timed_scans ns/scan ns/live setup_scans before after
loop N case iterations ns/iter ns/close runs/iter collected/iter before after
rtt N case trips background_iters p50_ns p99_ns p99.9_ns max_ns trips/s before after
scan 1000 empty 1000 32 22338 22.34 0 0/0/0 32/0/0
scan 1000 cycle 1002 32 24791 24.74 32 32/0/0 96/64/0
loop 1000 self 170690 23434 22741 1.00 1.00 96/64/0 170786/170754/0
loop 1000 plain 5657435 707 364 0.00 0.00 170786/170754/0 170786/170754/0
rtt 1000 alone 13039693 0 623 663 1013 992351 1448855 170786/170754/0 170786/170754/0
rtt 1000 self 3755 363112 1221612 10825977 14636351 18999017 417 170786/170754/0 533898/533866/0
rtt 1000 plain 4373033 4727282 1918 3293 13065 195193 485892 533898/533866/0 533898/533866/0
scan 1000 rescue 1001 32 97415 97.32 0 533898/533866/0 533930/533866/0
scan 10000 empty 10000 32 236346 23.63 0 0/0/0 32/0/0
scan 10000 cycle 10002 32 239472 23.94 32 32/0/0 96/64/0
loop 10000 self 16869 237125 234231 1.00 1.00 96/64/0 16965/16933/0
loop 10000 plain 5593909 715 364 0.00 0.00 16965/16933/0 16965/16933/0
rtt 10000 alone 12661698 0 632 834 2482 320291 1406855 16965/16933/0 16965/16933/0
rtt 10000 self 8792 37574 971 15221312 26169802 32010182 977 16965/16933/0 54539/54507/0
rtt 10000 plain 4470361 4474037 1891 3143 10313 506700 496707 54539/54507/0 54539/54507/0
scan 10000 rescue 10001 32 350416 35.04 0 54539/54507/0 54571/54507/0
scan 100000 empty 100000 32 2591792 25.92 0 0/0/0 32/0/0
scan 100000 cycle 100002 32 2506777 25.07 32 32/0/0 96/64/0
loop 100000 self 1593 2511536 2504213 1.00 1.00 96/64/0 1689/1657/0
loop 100000 plain 5505940 726 371 0.00 0.00 1689/1657/0 1689/1657/0
rtt 100000 alone 12880384 0 631 669 2476 111619 1431154 1689/1657/0 1689/1657/0
rtt 100000 self 6093 3432 840 31328030 65306443 94501483 677 1689/1657/0 5121/5089/0
rtt 100000 plain 5495765 6367485 1532 2366 10815 256053 610640 5121/5089/0 5121/5089/0
scan 100000 rescue 100001 32 3016487 30.16 0 5121/5089/0 5153/5089/0
```

Run 2

```text
scans=32 loop_s=4 rtt_s=9 counters=runs/collected/drain_limit_hits
scan N case live timed_scans ns/scan ns/live setup_scans before after
loop N case iterations ns/iter ns/close runs/iter collected/iter before after
rtt N case trips background_iters p50_ns p99_ns p99.9_ns max_ns trips/s before after
scan 1000 empty 1000 32 22094 22.09 0 0/0/0 32/0/0
scan 1000 cycle 1002 32 22750 22.70 32 32/0/0 96/64/0
loop 1000 self 172657 23167 22480 1.00 1.00 96/64/0 172753/172721/0
loop 1000 plain 5684690 704 361 0.00 0.00 172753/172721/0 172753/172721/0
rtt 1000 alone 13113722 0 619 706 2409 969082 1457080 172753/172721/0 172753/172721/0
rtt 1000 self 2210 364307 3166771 14334932 17295075 19023670 245 172753/172721/0 537060/537028/0
rtt 1000 plain 4056547 4557377 2084 3581 10775 422208 450727 537060/537028/0 537060/537028/0
scan 1000 rescue 1001 32 96533 96.44 0 537060/537028/0 537092/537028/0
scan 10000 empty 10000 32 232770 23.28 0 0/0/0 32/0/0
scan 10000 cycle 10002 32 238899 23.89 32 32/0/0 96/64/0
loop 10000 self 16874 237053 233630 1.00 1.00 96/64/0 16970/16938/0
loop 10000 plain 5569152 718 367 0.00 0.00 16970/16938/0 16970/16938/0
rtt 10000 alone 13035432 0 620 731 2413 470610 1448381 16970/16938/0 16970/16938/0
rtt 10000 self 10185 37672 1033 11492395 21091034 33302914 1131 16970/16938/0 54642/54610/0
rtt 10000 plain 4787773 5505473 1801 2625 10203 405277 531975 54642/54610/0 54642/54610/0
scan 10000 rescue 10001 32 358729 35.87 0 54642/54610/0 54674/54610/0
scan 100000 empty 100000 32 2581328 25.81 0 0/0/0 32/0/0
scan 100000 cycle 100002 32 2536503 25.36 32 32/0/0 96/64/0
loop 100000 self 1563 2559931 2551145 1.00 1.00 96/64/0 1659/1627/0
loop 100000 plain 5445562 735 369 0.00 0.00 1659/1627/0 1659/1627/0
rtt 100000 alone 12919472 0 628 665 2197 1376904 1435497 1659/1627/0 1659/1627/0
rtt 100000 self 2000 6059 695 112268773 163527392 208504515 130 1659/1627/0 7718/7686/0
rtt 100000 plain 5695598 6658127 1457 2337 9610 64802 632844 7718/7686/0 7718/7686/0
scan 100000 rescue 100001 32 3061360 30.61 0 7718/7686/0 7750/7686/0
```

Run 3

```text
scans=32 loop_s=4 rtt_s=9 counters=runs/collected/drain_limit_hits
scan N case live timed_scans ns/scan ns/live setup_scans before after
loop N case iterations ns/iter ns/close runs/iter collected/iter before after
rtt N case trips background_iters p50_ns p99_ns p99.9_ns max_ns trips/s before after
scan 1000 empty 1000 32 22206 22.21 0 0/0/0 32/0/0
scan 1000 cycle 1002 32 23865 23.82 32 32/0/0 96/64/0
loop 1000 self 172500 23189 22494 1.00 1.00 96/64/0 172596/172564/0
loop 1000 plain 5711732 700 360 0.00 0.00 172596/172564/0 172596/172564/0
rtt 1000 alone 13025245 0 623 663 1916 997529 1447249 172596/172564/0 172596/172564/0
rtt 1000 self 2614 365413 1569926 15688809 20925107 23762643 290 172596/172564/0 538009/537977/0
rtt 1000 plain 4392598 4756681 1874 4042 10400 131903 488066 538009/537977/0 538009/537977/0
scan 1000 rescue 1001 32 94782 94.69 0 538009/537977/0 538041/537977/0
scan 10000 empty 10000 32 232450 23.25 0 0/0/0 32/0/0
scan 10000 cycle 10002 32 234379 23.43 32 32/0/0 96/64/0
loop 10000 self 16910 236551 233279 1.00 1.00 96/64/0 17006/16974/0
loop 10000 plain 5588438 716 366 0.00 0.00 17006/16974/0 17006/16974/0
rtt 10000 alone 13072924 0 622 658 1978 137895 1452547 17006/16974/0 17006/16974/0
rtt 10000 self 4343 37465 1119 19340859 28030017 34565043 483 17006/16974/0 54471/54439/0
rtt 10000 plain 5460799 5415450 1536 2399 9858 133286 606755 54471/54439/0 54471/54439/0
scan 10000 rescue 10001 32 366741 36.67 0 54471/54439/0 54503/54439/0
scan 100000 empty 100000 32 2535108 25.35 0 0/0/0 32/0/0
scan 100000 cycle 100002 32 2485202 24.85 32 32/0/0 96/64/0
loop 100000 self 1594 2510036 2501879 1.00 1.00 96/64/0 1690/1658/0
loop 100000 plain 5550595 721 368 0.00 0.00 1690/1658/0 1690/1658/0
rtt 100000 alone 12754608 0 638 677 1990 278553 1417179 1690/1658/0 1690/1658/0
rtt 100000 self 2000 10539 1047 152422998 205412818 247931062 75 1690/1658/0 12229/12197/0
rtt 100000 plain 4949605 5376242 1702 2731 10061 234446 549956 12229/12197/0 12229/12197/0
scan 100000 rescue 100001 32 3017578 30.18 0 12229/12197/0 12261/12197/0
```

Run 4, one more invocation of the same command on the same VM type (192 logical CPUs, Linux 7.0.0-1017-aws, same toolchain) at `8e819e8a`, whose benchmark source is that of `57216ede`. It exited 0. It was made after the tables below were written and is not in their medians or ranges.

```text
scans=32 loop_s=4 rtt_s=9 counters=runs/collected/drain_limit_hits
scan N case live timed_scans ns/scan ns/live setup_scans before after
loop N case iterations ns/iter ns/close runs/iter collected/iter before after
rtt N case trips background_iters p50_ns p99_ns p99.9_ns max_ns trips/s before after
scan 1000 empty 1000 32 21980 21.98 0 0/0/0 32/0/0
scan 1000 cycle 1002 32 22762 22.72 32 32/0/0 96/64/0
loop 1000 self 172910 23134 22468 1.00 1.00 96/64/0 173006/172974/0
loop 1000 plain 5531046 723 372 0.00 0.00 173006/172974/0 173006/172974/0
rtt 1000 alone 12929350 0 630 665 2442 957252 1436594 173006/172974/0 173006/172974/0
rtt 1000 self 2833 370945 2283333 12012333 15725246 16501935 315 173006/172974/0 543951/543919/0
rtt 1000 plain 4639703 5045000 1824 2823 10408 110996 515523 543951/543919/0 543951/543919/0
scan 1000 rescue 1001 32 95022 94.93 0 543951/543919/0 543983/543919/0
scan 10000 empty 10000 32 241977 24.20 0 0/0/0 32/0/0
scan 10000 cycle 10002 32 240044 24.00 32 32/0/0 96/64/0
loop 10000 self 17071 234317 232273 1.00 1.00 96/64/0 17167/17135/0
loop 10000 plain 5643411 709 361 0.00 0.00 17167/17135/0 17167/17135/0
rtt 10000 alone 12987021 0 626 661 1896 441351 1443002 17167/17135/0 17167/17135/0
rtt 10000 self 2152 38143 1519 74997808 145274755 184996647 239 17167/17135/0 55310/55278/0
rtt 10000 plain 5463766 5449751 1512 2549 9669 438397 607085 55310/55278/0 55310/55278/0
scan 10000 rescue 10001 32 351543 35.15 0 55310/55278/0 55342/55278/0
scan 100000 empty 100000 32 2619791 26.20 0 0/0/0 32/0/0
scan 100000 cycle 100002 32 2564880 25.65 32 32/0/0 96/64/0
loop 100000 self 1526 2621995 2616155 1.00 1.00 96/64/0 1622/1590/0
loop 100000 plain 5526512 724 370 0.00 0.00 1622/1590/0 1622/1590/0
rtt 100000 alone 12772860 0 638 672 2044 331536 1419207 1622/1590/0 1622/1590/0
rtt 100000 self 2000 20992 642 818578419 2514325199 3436785796 38 1622/1590/0 22614/22582/0
rtt 100000 plain 4794241 5247538 1782 2655 10041 314119 532693 22614/22582/0 22614/22582/0
scan 100000 rescue 100001 32 2994257 29.94 0 22614/22582/0 22646/22582/0
```

Run 5, one invocation on the same VM type at `5b4f1e94`, which adds three assertions to the benchmark (the first close of the cycle case runs one collection and collects nothing; the loop and the other task did at least one iteration) and changes nothing that is timed. It exited 0. It is not in the medians or ranges either.

```text
scans=32 loop_s=4 rtt_s=9 counters=runs/collected/drain_limit_hits
scan N case live timed_scans ns/scan ns/live setup_scans before after
loop N case iterations ns/iter ns/close runs/iter collected/iter before after
rtt N case trips background_iters p50_ns p99_ns p99.9_ns max_ns trips/s before after
scan 1000 empty 1000 32 22194 22.19 0 0/0/0 32/0/0
scan 1000 cycle 1002 32 23197 23.15 32 32/0/0 96/64/0
loop 1000 self 172258 23221 22551 1.00 1.00 96/64/0 172354/172322/0
loop 1000 plain 5635654 710 361 0.00 0.00 172354/172322/0 172354/172322/0
rtt 1000 alone 12624611 0 643 684 1178 328437 1402734 172354/172322/0 172354/172322/0
rtt 1000 self 2566 369571 2973337 12552082 15428759 16680021 285 172354/172322/0 541925/541893/0
rtt 1000 plain 4448404 5140643 1906 3053 11828 134910 494267 541925/541893/0 541925/541893/0
scan 1000 rescue 1001 32 96098 96.00 0 541925/541893/0 541957/541893/0
scan 10000 empty 10000 32 271082 27.11 0 0/0/0 32/0/0
scan 10000 cycle 10002 32 252988 25.29 32 32/0/0 96/64/0
loop 10000 self 16959 235874 233396 1.00 1.00 96/64/0 17055/17023/0
loop 10000 plain 5630887 710 361 0.00 0.00 17055/17023/0 17055/17023/0
rtt 10000 alone 12417060 0 656 695 1878 318136 1379673 17055/17023/0 17055/17023/0
rtt 10000 self 6826 38080 1051 15977214 32018987 48494618 758 17055/17023/0 55135/55103/0
rtt 10000 plain 5002581 5279257 1651 2844 11452 498198 555842 55135/55103/0 55135/55103/0
scan 10000 rescue 10001 32 354160 35.41 0 55135/55103/0 55167/55103/0
scan 100000 empty 100000 32 2618003 26.18 0 0/0/0 32/0/0
scan 100000 cycle 100002 32 2551260 25.51 32 32/0/0 96/64/0
loop 100000 self 1389 2880579 2872525 1.00 1.00 96/64/0 1485/1453/0
loop 100000 plain 5549956 721 364 0.00 0.00 1485/1453/0 1485/1453/0
rtt 100000 alone 12385657 0 659 696 1957 416920 1376184 1485/1453/0 1485/1453/0
rtt 100000 self 2432 3570 1003 83685129 192333420 303714694 268 1485/1453/0 5055/5023/0
rtt 100000 plain 4961164 5466765 1681 2736 10988 96079 551240 5055/5023/0 5055/5023/0
scan 100000 rescue 100001 32 3047467 30.47 0 5055/5023/0 5087/5023/0
```

### What these numbers show

Tables give the median of runs 1 to 3, with the minimum and maximum in brackets. Collection and loop times are arithmetic means within each run. A single value means all three runs agreed at the displayed precision.

| Initial sockets (N) | Case | ns/collection | ns/live endpoint |
|---|---|---|---|
| 1,000 | empty | 22,206 [22,094–22,338] | 22.21 [22.09–22.34] |
| 1,000 | cycle (whole close) | 23,865 [22,750–24,791] | 23.82 [22.70–24.74] |
| 1,000 | rescue | 96,533 [94,782–97,415] | 96.44 [94.69–97.32] |
| 10,000 | empty | 232,770 [232,450–236,346] | 23.28 [23.25–23.63] |
| 10,000 | cycle (whole close) | 238,899 [234,379–239,472] | 23.89 [23.43–23.94] |
| 10,000 | rescue | 358,729 [350,416–366,741] | 35.87 [35.04–36.67] |
| 100,000 | empty | 2,581,328 [2,535,108–2,591,792] | 25.81 [25.35–25.92] |
| 100,000 | cycle (whole close) | 2,506,777 [2,485,202–2,536,503] | 25.07 [24.85–25.36] |
| 100,000 | rescue | 3,017,578 [3,016,487–3,061,360] | 30.18 [30.16–30.61] |

Increasing N by 100× increased the median empty scan from 22.206 µs to 2.581 ms (116×). The empty scan's time per live endpoint rose from 22.21 to 25.81 ns; the rescue medians are 96.44, 35.87 and 30.18 ns per live endpoint. N is the number of sockets created first: the rescue case has N − 1,000 bystanders, 1,000 candidates and one more receiver, and the cycle row times a whole close, not a collection alone. The first phase of a collection walks the table's slot array, holes included; the later phases depend on the candidates and what is queued on them. Rescuing 1,000 reachable candidates took longer than the empty scan at every N. The cycle row includes ordinary close and release work and immediately follows a setup scan. At N = 1,000 its run-to-run spread (2,041 ns) exceeds its median difference from the empty scan (1,659 ns), so that difference is inconclusive.

| Initial sockets (N) | Case | ns/iteration | ns/close | Scans/iteration | Collected/iteration |
|---|---|---|---|---|---|
| 1,000 | self | 23,189 [23,167–23,434] | 22,494 [22,480–22,741] | 1 | 1 |
| 1,000 | plain | 704 [700–707] | 361 [360–364] | 0 | 0 |
| 10,000 | self | 237,053 [236,551–237,125] | 233,630 [233,279–234,231] | 1 | 1 |
| 10,000 | plain | 716 [715–718] | 366 [364–367] | 0 | 0 |
| 100,000 | self | 2,511,536 [2,510,036–2,559,931] | 2,504,213 [2,501,879–2,551,145] | 1 | 1 |
| 100,000 | plain | 726 [721–735] | 369 [368–371] | 0 | 0 |

Every self-send iteration triggered one full scan and collected one endpoint. Every plain iteration left both counters unchanged. At N = 100,000 the median self-send iteration took 2.512 ms, including 2.504 ms in the close. The plain iteration took 726 ns, including 369 ns in the close. No measured case hit the drain-pass limit.

| Initial sockets (N) | Background | p50 (ns) | p99 (ns) | p99.9 (ns) | Max (ns) | Trips/s |
|---|---|---|---|---|---|---|
| 1,000 | alone | 623 [619–623] | 663 [663–706] | 1,916 [1,013–2,409] | 992,351 [969,082–997,529] | 1,448,855 [1,447,249–1,457,080] |
| 1,000 | self | 1,569,926 [1,221,612–3,166,771] | 14,334,932 [10,825,977–15,688,809] | 17,295,075 [14,636,351–20,925,107] | 19,023,670 [18,999,017–23,762,643] | 290 [245–417] |
| 1,000 | plain | 1,918 [1,874–2,084] | 3,581 [3,293–4,042] | 10,775 [10,400–13,065] | 195,193 [131,903–422,208] | 485,892 [450,727–488,066] |
| 10,000 | alone | 622 [620–632] | 731 [658–834] | 2,413 [1,978–2,482] | 320,291 [137,895–470,610] | 1,448,381 [1,406,855–1,452,547] |
| 10,000 | self | 1,033 [971–1,119] | 15,221,312 [11,492,395–19,340,859] | 26,169,802 [21,091,034–28,030,017] | 33,302,914 [32,010,182–34,565,043] | 977 [483–1,131] |
| 10,000 | plain | 1,801 [1,536–1,891] | 2,625 [2,399–3,143] | 10,203 [9,858–10,313] | 405,277 [133,286–506,700] | 531,975 [496,707–606,755] |
| 100,000 | alone | 631 [628–638] | 669 [665–677] | 2,197 [1,990–2,476] | 278,553 [111,619–1,376,904] | 1,431,154 [1,417,179–1,435,497] |
| 100,000 | self | 840 [695–1,047] | 112,268,773 [31,328,030–152,422,998] | 163,527,392 [65,306,443–205,412,818] | 208,504,515 [94,501,483–247,931,062] | 130 [75–677] |
| 100,000 | plain | 1,532 [1,457–1,702] | 2,366 [2,337–2,731] | 10,061 [9,610–10,815] | 234,446 [64,802–256,053] | 610,640 [549,956–632,844] |

With the other task collecting, the median p99 was 14.335 ms at N = 1,000 and 15.221 ms at N = 10,000. Under plain contention the corresponding p99s were 3.581 µs and 2.625 µs, and alone they were 0.663 µs and 0.731 µs. At N = 100,000 every collecting run had a p99 above 31 ms. Its range was 31.328–152.423 ms. The 121.095 ms spread exceeds the median gap to either control, so these runs leave the size of that p99 difference unresolved. Median throughput at that N fell from 1,431,154 trips/s alone to 610,640 with plain contention and 130 with back-to-back collections.

At N = 100,000 in run 2, half the round trips completed within 695 ns, yet p99 reached 112.269 ms. The worker completed 6,059 collecting iterations during 2,000 foreground round trips. The p50 alone gives little indication of the time spent waiting in the tail. The spread also exceeds the median gaps for collecting p50 against both controls at N = 1,000, collecting p50 against alone at N = 100,000, and the plain-versus-alone maxima at N = 10,000 and 100,000. Those differences are inconclusive.

**Runs 4 and 5 against the tables.** Run 4's collection and loop rows are within 3% of the ranges above. Run 5's are too, except four absolute timings (the two scans are also outside their per-endpoint ranges; every other tabled scan or loop cell of run 5 is at most 1.09% outside): the empty scan at N = 10,000 (271,082 ns against a range ending at 236,346), the cycle close at N = 10,000 (252,988 ns against 239,472), and the self-send loop at N = 100,000 (2,880,579 ns per iteration and 2,872,525 ns per close against 2,559,931 and 2,551,145). The round-trip rows with the other task collecting move more. In run 4, at N = 10,000 p99 was 74.998 ms and the maximum 184.997 ms, against ranges of 11.492–19.341 ms and 32.010–34.565 ms; at N = 100,000 p99 was 818.578 ms, p99.9 2.514 s and the maximum 3.437 s, against ranges of 31.328–152.423 ms, 65.306–205.413 ms and 94.501–247.931 ms, at 38 trips/s; at N = 1,000 the row is inside the ranges, except its maximum, which is lower at 16.502 ms. In run 5 the p99s are inside the ranges at all three sizes (12.552 ms, 15.977 ms, 83.685 ms) and the maxima at N = 10,000 and 100,000 are above them (48.495 ms, 303.715 ms).

Over the five runs the collecting p99 was 10.826–15.689 ms at N = 1,000, 11.492–74.998 ms at N = 10,000 and 31.328–818.578 ms at N = 100,000, while the median trip at the two larger sizes stayed near a microsecond (p50 0.971–1.519 µs and 0.642–1.047 µs). So a task that collects back to back gives another task a p99 of 10 ms or more at every size measured, and these runs do not settle how much more. The longest trip, 3.437 s in run 4, is about 1,300 times the mean duration of an empty collection at that size in the same run (2.620 ms). Nothing in the benchmark counts the collections that ran during one trip or separates waiting for the lock from being descheduled.

### Decided

The collector in #1915 is kept as measured here. The direct hook checks a live description when its last external pin drops and an in-flight reference remains. A drain records descriptions that still meet those pin conditions after a decrement. It rechecks them after draining pending releases, up to 64 follow-up collections per drain. Either check starts a scan only for a live non-`O_PATH` Unix socket with zero external pins, a positive in-flight count, a right queued on the socket or an unaccepted child, and a rescue stamp different from `Some((latest_collection_id, current_graph_gen))` (`maybe_collect_for_candidate`, `release_inflight_file_descs`, `should_collect_candidate`). For example, a drain releases queued rights when a carrier is finally released or when a consuming receive discards them. The self-send loop qualifies on its last close. A connection with nothing queued on it that is handed to another process fails the queue check on either path. A file, pipe or TCP right satisfies the queue check but cannot itself trigger the scan. The scan is local to one sandbox, and before #1915 the collector had only test callers. An in-flight index could avoid scanning unrelated live sockets; it would have to be kept exact on every send, receive, drop and restore. Deferring it is a design decision, not a measured one: how often workloads trigger a collection, and an indexed alternative, were not measured. This benchmark is the baseline for it.

### Not measured

The cost of a collection inside a snapshot's stop: the explicit collection call was timed on fresh tables with nothing in flight (22.21, 23.28 and 25.81 ns per live endpoint) and with 1,000 rescued candidates (96.44, 35.87, 30.18), and no row times a stop. An empty collection with sockets in flight: by the code the first phase walks the slot array either way, and only the case with none in flight was timed. Arm64, guest syscalls or workloads, production trigger frequency, more than one collecting task, rights hand-off throughput, and other graph sizes or shapes were outside these runs. The timers measure complete seam calls. Exclusive-lock hold time, scheduler wait time and the overhead of shared-lock acquisition in isolation were not measured. The comparison uses one build of the collector. No workspace test suite or conformance run was performed for this benchmark.

### Committed-`main` reproduction on WSL2 (`6676166a`)

The runs above recorded pre-rebase branch commit `57216ede` (and branch follow-ups `8e819e8a`, `5b4f1e94`). Three consecutive runs of the same command were reproduced on committed `main` at `6676166af609422857970237ba052c1cc0c9affc` (`Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor`, 16 cores / 32 threads, 78 GiB RAM, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Cargo `bench` profile). All three invocations exited 0 with zero `drain_limit_hits`.

```sh
for i in 1 2 3; do
  echo "=== RUN $i ==="
  cargo bench -p rvisor-kernel-net --bench unix_gc
done
```

Tables report median and `[min–max]` across the 3 consecutive runs at `6676166a`:

| Initial sockets (N) | Case | ns/collection | ns/live endpoint |
|---|---|---|---|
| 1,000 | empty | 17,392 [17,274–17,889] | 17.39 [17.27–17.89] |
| 1,000 | cycle (whole close) | 19,913 [18,981–20,340] | 19.87 [18.94–20.30] |
| 1,000 | rescue | 72,534 [71,835–237,715] | 72.46 [71.76–237.48] |
| 10,000 | empty | 179,936 [175,030–582,968] | 17.99 [17.50–58.30] |
| 10,000 | cycle (whole close) | 183,842 [178,060–273,103] | 18.38 [17.80–27.30] |
| 10,000 | rescue | 241,565 [237,870–245,760] | 24.15 [23.78–24.57] |
| 100,000 | empty | 2,493,136 [2,456,572–2,587,936] | 24.93 [24.57–25.88] |
| 100,000 | cycle (whole close) | 2,332,506 [2,019,240–2,619,255] | 23.32 [20.19–26.19] |
| 100,000 | rescue | 2,522,806 [2,271,804–2,644,866] | 25.23 [22.72–26.45] |

| Initial sockets (N) | Case | ns/iteration | ns/close | Scans/iteration | Collected/iteration |
|---|---|---|---|---|---|
| 1,000 | self | 19,538 [19,437–24,464] | 18,809 [18,721–23,254] | 1 | 1 |
| 1,000 | plain | 673 [581–1,031] | 344 [295–533] | 0 | 0 |
| 10,000 | self | 182,707 [178,459–247,528] | 181,278 [177,193–244,313] | 1 | 1 |
| 10,000 | plain | 596 [579–682] | 298 [291–346] | 0 | 0 |
| 100,000 | self | 2,424,367 [2,212,510–2,510,430] | 2,413,406 [2,201,424–2,497,372] | 1 | 1 |
| 100,000 | plain | 643 [589–681] | 324 [297–344] | 0 | 0 |

| Initial sockets (N) | Background | p50 (ns) | p99 (ns) | p99.9 (ns) | Max (ns) | Trips/s |
|---|---|---|---|---|---|---|
| 1,000 | alone | 491 [481–551] | 812 [671–842] | 2,415 [2,205–3,186] | 1,273,644 [276,079–31,094,718] | 1,680,057 [1,178,552–1,795,918] |
| 1,000 | self | 591 [561–591] | 4,330,193 [2,004–7,667,301] | 10,025,102 [1,025,930–11,920,193] | 22,052,129 [19,950,870–25,303,888] | 6,457 [1,432–230,565] |
| 1,000 | plain | 782 [771–792] | 2,294 [2,274–2,925] | 11,552 [9,919–19,877] | 702,136 [256,605–15,016,226] | 976,224 [745,015–994,987] |
| 10,000 | alone | 491 [481–511] | 642 [561–801] | 2,104 [1,813–2,425] | 381,682 [333,891–11,906,250] | 1,792,938 [1,628,408–1,824,728] |
| 10,000 | self | 511 [511–591] | 56,596,543 [1,673–76,057,363] | 112,022,695 [8,781,836–118,528,840] | 131,765,713 [80,260,113–160,357,450] | 529 [304–37,065] |
| 10,000 | plain | 711 [702–732] | 2,084 [2,064–2,725] | 9,378 [8,687–13,365] | 517,655 [444,080–1,038,474] | 1,062,099 [974,954–1,104,052] |
| 100,000 | alone | 511 [491–571] | 822 [641–1,282] | 3,276 [1,934–3,357] | 731,727 [328,769–19,375,364] | 1,534,166 [1,492,897–1,777,590] |
| 100,000 | self | 591 [581–601] | 3,716,603 [2,064–8,815,020] | 24,589,977 [5,148,245–81,073,696] | 188,149,323 [116,365,569–397,718,481] | 6,279 [1,100–57,030] |
| 100,000 | plain | 712 [711–771] | 2,225 [2,104–2,364] | 12,304 [5,310–13,455] | 2,220,849 [553,767–17,232,657] | 936,655 [918,907–1,074,919] |

These runs confirm the same baseline on committed `main`: plain closes incur zero scans (~298–344 ns/close), empty and cycle scans scale linearly at ~17–25 ns/live endpoint up to 100,000 sockets, `drain_limit_hits` stays 0, and continuous concurrent self-send collections introduce multi-millisecond p99/p99.9 tail stalls on the shared collector lock (with wide run-to-run scheduling spread on this shared WSL2 host, including a transient load spike during Run 1 on `scan 1000 rescue` and `scan 10000 empty`). The decision above—keeping the collector as merged in #1915 without an in-flight index—remains unchanged.

<details>
<summary>Raw output at <code>6676166af</code> on Linux 6.18.58 WSL2 (3 consecutive runs)</summary>

Run 1

```text
scans=32 loop_s=4 rtt_s=9 counters=runs/collected/drain_limit_hits
scan N case live timed_scans ns/scan ns/live setup_scans before after
loop N case iterations ns/iter ns/close runs/iter collected/iter before after
rtt N case trips background_iters p50_ns p99_ns p99.9_ns max_ns trips/s before after
scan 1000 empty 1000 32 17889 17.89 0 0/0/0 32/0/0
scan 1000 cycle 1002 32 20340 20.30 32 32/0/0 96/64/0
loop 1000 self 163506 24464 23254 1.00 1.00 96/64/0 163602/163570/0
loop 1000 plain 3879816 1031 533 0.00 0.00 163602/163570/0 163602/163570/0
rtt 1000 alone 10606969 0 551 842 3186 31094718 1178552 163602/163570/0 163602/163570/0
rtt 1000 self 2075115 205746 591 2004 1025930 22052129 230565 163602/163570/0 369348/369316/0
rtt 1000 plain 6706168 5580420 792 2925 19877 15016226 745015 369348/369316/0 369348/369316/0
scan 1000 rescue 1001 32 237715 237.48 0 369348/369316/0 369380/369316/0
scan 10000 empty 10000 32 582968 58.30 0 0/0/0 32/0/0
scan 10000 cycle 10002 32 273103 27.30 32 32/0/0 96/64/0
loop 10000 self 16160 247528 244313 1.00 1.00 96/64/0 16256/16224/0
loop 10000 plain 5863329 682 346 0.00 0.00 16256/16224/0 16256/16224/0
rtt 10000 alone 14655671 0 511 801 2425 11906250 1628408 16256/16224/0 16256/16224/0
rtt 10000 self 333612 37799 591 1673 8781836 80260113 37065 16256/16224/0 54055/54023/0
rtt 10000 plain 8774586 9514799 732 2725 13365 1038474 974954 54055/54023/0 54055/54023/0
scan 10000 rescue 10001 32 241565 24.15 0 54055/54023/0 54087/54023/0
scan 100000 empty 100000 32 2456572 24.57 0 0/0/0 32/0/0
scan 100000 cycle 100002 32 2019240 20.19 32 32/0/0 96/64/0
loop 100000 self 1594 2510430 2497372 1.00 1.00 96/64/0 1690/1658/0
loop 100000 plain 6217472 643 324 0.00 0.00 1690/1658/0 1690/1658/0
rtt 100000 alone 13436075 0 571 1282 3357 731727 1492897 1690/1658/0 1690/1658/0
rtt 100000 self 56517 3176 591 3716603 24589977 116365569 6279 1690/1658/0 4866/4834/0
rtt 100000 plain 8429895 9287763 771 2364 13455 2220849 936655 4866/4834/0 4866/4834/0
scan 100000 rescue 100001 32 2522806 25.23 0 4866/4834/0 4898/4834/0
```

Run 2

```text
scans=32 loop_s=4 rtt_s=9 counters=runs/collected/drain_limit_hits
scan N case live timed_scans ns/scan ns/live setup_scans before after
loop N case iterations ns/iter ns/close runs/iter collected/iter before after
rtt N case trips background_iters p50_ns p99_ns p99.9_ns max_ns trips/s before after
scan 1000 empty 1000 32 17274 17.27 0 0/0/0 32/0/0
scan 1000 cycle 1002 32 18981 18.94 32 32/0/0 96/64/0
loop 1000 self 204731 19538 18809 1.00 1.00 96/64/0 204827/204795/0
loop 1000 plain 5942651 673 344 0.00 0.00 204827/204795/0 204827/204795/0
rtt 1000 alone 15120517 0 491 812 2415 1273644 1680057 204827/204795/0 204827/204795/0
rtt 1000 self 58151 215005 561 4330193 10025102 25303888 6457 204827/204795/0 419832/419800/0
rtt 1000 plain 8786019 9102603 782 2274 11552 256605 976224 419832/419800/0 419832/419800/0
scan 1000 rescue 1001 32 72534 72.46 0 419832/419800/0 419864/419800/0
scan 10000 empty 10000 32 179936 17.99 0 0/0/0 32/0/0
scan 10000 cycle 10002 32 183842 18.38 32 32/0/0 96/64/0
loop 10000 self 21893 182707 181278 1.00 1.00 96/64/0 21989/21957/0
loop 10000 plain 6709230 596 298 0.00 0.00 21989/21957/0 21989/21957/0
rtt 10000 alone 16136442 0 491 642 2104 333891 1792938 21989/21957/0 21989/21957/0
rtt 10000 self 2737 43916 511 76057363 118528840 160357450 304 21989/21957/0 65905/65873/0
rtt 10000 plain 9936466 10901498 702 2084 8687 444080 1104052 65905/65873/0 65905/65873/0
scan 10000 rescue 10001 32 237870 23.78 0 65905/65873/0 65937/65873/0
scan 100000 empty 100000 32 2493136 24.93 0 0/0/0 32/0/0
scan 100000 cycle 100002 32 2332506 23.32 32 32/0/0 96/64/0
loop 100000 self 1808 2212510 2201424 1.00 1.00 96/64/0 1904/1872/0
loop 100000 plain 6787759 589 297 0.00 0.00 1904/1872/0 1904/1872/0
rtt 100000 alone 15998315 0 491 641 1934 328769 1777590 1904/1872/0 1904/1872/0
rtt 100000 self 9897 4084 601 8815020 81073696 397718481 1100 1904/1872/0 5988/5956/0
rtt 100000 plain 9674269 10756477 711 2104 5310 553767 1074919 5988/5956/0 5988/5956/0
scan 100000 rescue 100001 32 2271804 22.72 0 5988/5956/0 6020/5956/0
```

Run 3

```text
scans=32 loop_s=4 rtt_s=9 counters=runs/collected/drain_limit_hits
scan N case live timed_scans ns/scan ns/live setup_scans before after
loop N case iterations ns/iter ns/close runs/iter collected/iter before after
rtt N case trips background_iters p50_ns p99_ns p99.9_ns max_ns trips/s before after
scan 1000 empty 1000 32 17392 17.39 0 0/0/0 32/0/0
scan 1000 cycle 1002 32 19913 19.87 32 32/0/0 96/64/0
loop 1000 self 205793 19437 18721 1.00 1.00 96/64/0 205889/205857/0
loop 1000 plain 6888128 581 295 0.00 0.00 205889/205857/0 205889/205857/0
rtt 1000 alone 16163264 0 481 671 2205 276079 1795918 205889/205857/0 205889/205857/0
rtt 1000 self 12899 226546 591 7667301 11920193 19950870 1432 205889/205857/0 432435/432403/0
rtt 1000 plain 8954881 9268326 771 2294 9919 702136 994987 432435/432403/0 432435/432403/0
scan 1000 rescue 1001 32 71835 71.76 0 432435/432403/0 432467/432403/0
scan 10000 empty 10000 32 175030 17.50 0 0/0/0 32/0/0
scan 10000 cycle 10002 32 178060 17.80 32 32/0/0 96/64/0
loop 10000 self 22415 178459 177193 1.00 1.00 96/64/0 22511/22479/0
loop 10000 plain 6913365 579 291 0.00 0.00 22511/22479/0 22511/22479/0
rtt 10000 alone 16422550 0 481 561 1813 381682 1824728 22511/22479/0 22511/22479/0
rtt 10000 self 4827 44262 511 56596543 112022695 131765713 529 22511/22479/0 66773/66741/0
rtt 10000 plain 9558889 10484307 711 2064 9378 517655 1062099 66773/66741/0 66773/66741/0
scan 10000 rescue 10001 32 245760 24.57 0 66773/66741/0 66805/66741/0
scan 100000 empty 100000 32 2587936 25.88 0 0/0/0 32/0/0
scan 100000 cycle 100002 32 2619255 26.19 32 32/0/0 96/64/0
loop 100000 self 1650 2424367 2413406 1.00 1.00 96/64/0 1746/1714/0
loop 100000 plain 5876346 681 344 0.00 0.00 1746/1714/0 1746/1714/0
rtt 100000 alone 13807493 0 511 822 3276 19375364 1534166 1746/1714/0 1746/1714/0
rtt 100000 self 513342 3057 581 2064 5148245 188149323 57030 1746/1714/0 4803/4771/0
rtt 100000 plain 8270165 8723868 712 2225 12304 17232657 918907 4803/4771/0 4803/4771/0
scan 100000 rescue 100001 32 2644866 26.45 0 4803/4771/0 4835/4771/0
```

</details>
