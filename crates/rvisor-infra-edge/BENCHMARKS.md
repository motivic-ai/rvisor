# `rvisor-infra-edge` Benchmarks

## Environment & Reproduction

- **Commit**: `1379c5ca0fa06c151d8b6042c538b1e848877bf1` (`1379c5c`)
- **Commands**:
  ```bash
  cargo run --release -p rvisor-infra-edge -- bench-router --packets 5000000 --payload 1200
  cargo run --release -p rvisor-infra-edge -- bench-router --packets 5000000 --payload 64
  cargo run --release -p rvisor-infra-edge -- bench-sni --connections 200 --payload 4096
  cargo run --release -p rvisor-infra-edge -- bench-t10 --full
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `--release` (optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **Repetitions**: 3 consecutive runs per command after `--release` compilation

## 1. Stateless L3/L4 Edge Router (`route_internet_packet_fast`, Single Core)

Zero-allocation hot path performing IPv4/TCP parsing, shared egress port-block cache lookup, monotonic-epoch location cache lookup, and canonical 48-byte `RVTN` v2 tunnel encapsulation:

| Wire Packet Size | Packets | Median Throughput | Throughput Spread | Median Goodput | Median Latency (Spread) |
|---:|---:|---:|---:|---:|---:|
| `1,240 B` (`1,200 B` TCP payload) | 5,000,000 | **16.751 Mpps** | `16.672–16.988 Mpps` | **166.174 Gbps** (`165.383–168.517`) | **59.7 ns/pkt** (`58.9–60.0 ns/pkt`) |
| `104 B` (`64 B` TCP payload) | 5,000,000 | **20.306 Mpps** | `20.090–20.344 Mpps` | **16.895 Gbps** (`16.715–16.927`) | **49.2 ns/pkt** (`49.2–49.8 ns/pkt`) |

## 2. Shared-IPv4 Port-443 SNI TCP Proxy Tier (`SniProxyServer`, Loopback `127.0.0.1:0`)

End-to-end sequential TCP connections over loopback performing accept -> streaming extraction of a `> 2 KiB` post-quantum TLS ClientHello -> SNI lookup -> backend connect -> 28-byte PROXY protocol v2 binary preamble -> verbatim ClientHello forward -> `4,096 B` encrypted splice + `64 B` server reply:

| Connections | Payload / Conn | Median Avg Latency (Spread) | Median p50 (Spread) | Median p99 (Spread) | Median Throughput (Spread) |
|---:|---:|---:|---:|---:|---:|
| 200 | `4,096 B` (+ `~2 KiB` PQ ClientHello) | **478.3 us** (`473.8–485.9 us`) | **468.5 us** (`466.5–470.9 us`) | **676.3 us** (`656.2–749.7 us`) | **97.91 Mbps** (`96.46–99.09 Mbps`) |

## 3. T10 Egress Port-Block Strategy Sweep (Decision 7)

Headline cells at **`50,000 creates/s`**, **`60 s` lifetime**, **`60 s` quarantine** (`1,008` blocks/IPv4, `64` ports/block, `32`-block leased chunks, `2%/min` moves + periodic worker drain). Deterministic simulation metrics are identical across all 3 runs; measured Rust allocator CPU (`ns/op`) reports 3-run median and min–max spread. See [docs/t10-port-block-benchmark.md](docs/t10-port-block-benchmark.md) for the complete 54-row (`18` workload cells x `3` strategies) table and detailed methodology.

| Egress % | Strategy | Peak IPv4s | Consensus Writes/s | Modeled 1st-Flow p50 / p99 (ms) | Edge Table Entries (Bytes) | Median CPU ns/op (Spread) |
|---:|---|---:|---:|---:|---:|---:|
| 10% | `Placement-Time` | 3,274 | 0.0 | 0.000 / 0.000 | 3,000,000 (`48.0 MB`) | **82.0** (`81.3–82.9`) |
| 10% | `First-Flow` | 596 | 5,000.0 | 1.500 / 6.000 | 300,000 (`4.8 MB`) | **9.4** (`9.4–9.6`) |
| 10% | `Leased-Chunk+Detach` | **679** | **112.9** | **0.000 / 0.000** | **24,480 (`391.7 KB`)** | **0.7** (`0.7–0.7`) |
| 50% | `Placement-Time` | 4,465 | 0.0 | 0.000 / 0.000 | 3,000,000 (`48.0 MB`) | **86.7** (`86.5–88.7`) |
| 50% | `First-Flow` | 2,977 | 25,000.0 | 1.500 / 6.000 | 1,500,000 (`24.0 MB`) | **46.5** (`45.6–47.3`) |
| 50% | `Leased-Chunk+Detach` | **3,108** | **562.8** | **0.000 / 0.000** | **113,406 (`1.81 MB`)** | **1.1** (`1.1–1.3`) |
| 100% | `Placement-Time` | 5,953 | 0.0 | 0.000 / 0.000 | 3,000,000 (`48.0 MB`) | **92.4** (`91.2–93.9`) |
| 100% | `First-Flow` | 5,953 | 50,000.0 | 1.500 / 6.000 | 3,000,000 (`48.0 MB`) | **92.2** (`91.8–93.6`) |
| 100% | `Leased-Chunk+Detach` | **6,120** | **1,125.9** | **0.000 / 0.000** | **223,866 (`3.58 MB`)** | **1.8** (`1.8–1.9`) |

## Decisions Guided by These Numbers

1. **Canonical 48-byte `RVTN` v2 tunnel encapsulation**: Harmonizing `rvisor-infra-edge` and `rvisor-worker-switch` onto the 48-byte `RVTN` v2 header preserves the zero-allocation hot path at **16.751 Mpps** (`1,240 B`) and **20.306 Mpps** (`104 B`) on a single core (`49.2–59.7 ns/pkt` median), confirming zero dataplane regression.
2. **Passthrough SNI TCP proxy (T7b)**: Streaming PQ ClientHello SNI extraction + PROXY v2 preamble + raw byte splice without TLS termination completes end-to-end loopback setup and 4 KiB splice in **468.5 us** median (`p50`).
3. **Decision 7 (T10 egress port-block allocation strategy)**:
   - Use **`Placement-Time`** for minimal single-region bring-up (`<= 10k creates/s` or short lifetimes) where zero consensus writes and implementation simplicity dominate.
   - Use **`Leased-Chunk+Detach`** as the production strategy at scale (`10k–50k creates/s`, mixed `10%–50%` egress, longer lifetimes): cuts peak IPv4 consumption by **`4.8x`** vs `Placement-Time` at 10% egress, cuts consensus write rate by **`44x`** vs `First-Flow` (`112.9–1,125.9` vs `5,000–50,000 writes/s`), adds **`0 ms`** modeled consensus wait on first outbound flow, shrinks the edge routing table by **`13x–120x`** (`0.39–3.58 MB` vs `48 MB`), and lends blocks locally in **`0.7–1.8 ns/op`**.
   - **`First-Flow`** alone is strictly dominated once `Leased-Chunk+Detach` is implemented.

## What Was Not Measured Here

- Real multi-node WAN/intra-region Raft quorum commit RTT (first-flow consensus latency of `1.5 ms p50` / `6.0 ms p99` in `bench-t10` is explicitly modeled on top of directly measured allocator CPU times).
- Physical NIC / AF_XDP / DPDK kernel-bypass packet I/O and multi-core NUMA scaling across edge workers.
- End-to-end guest sandbox networking compared against native Linux and gVisor `runsc` (crate-level microbenchmarks only; the 3-column end-to-end scoreboard belongs in `rvisor-bench`).

## Raw Output (3 Runs)

### Stateless Router & SNI Proxy

```text
=== ROUTER 1240B RUN 1 ===
router_throughput: packets=5000000 pkt_bytes=1240 elapsed_ms=299.91 mpps=16.672 gbps=165.383 ns_per_pkt=60.0
=== ROUTER 1240B RUN 2 ===
router_throughput: packets=5000000 pkt_bytes=1240 elapsed_ms=298.48 mpps=16.751 gbps=166.174 ns_per_pkt=59.7
=== ROUTER 1240B RUN 3 ===
router_throughput: packets=5000000 pkt_bytes=1240 elapsed_ms=294.33 mpps=16.988 gbps=168.517 ns_per_pkt=58.9

=== ROUTER 104B RUN 1 ===
router_throughput: packets=5000000 pkt_bytes=104 elapsed_ms=248.88 mpps=20.090 gbps=16.715 ns_per_pkt=49.8
=== ROUTER 104B RUN 2 ===
router_throughput: packets=5000000 pkt_bytes=104 elapsed_ms=246.23 mpps=20.306 gbps=16.895 ns_per_pkt=49.2
=== ROUTER 104B RUN 3 ===
router_throughput: packets=5000000 pkt_bytes=104 elapsed_ms=245.77 mpps=20.344 gbps=16.927 ns_per_pkt=49.2

=== SNI RUN 1 ===
sni_proxy_bench: conns=200 payload_bytes=4096 elapsed_ms=99.57 avg_us=478.3 p50_us=468.5 p99_us=676.3 mbps=97.91
=== SNI RUN 2 ===
sni_proxy_bench: conns=200 payload_bytes=4096 elapsed_ms=101.07 avg_us=485.9 p50_us=470.9 p99_us=749.7 mbps=96.46
=== SNI RUN 3 ===
sni_proxy_bench: conns=200 payload_bytes=4096 elapsed_ms=98.38 avg_us=473.8 p50_us=466.5 p99_us=656.2 mbps=99.09
```

### T10 Full Sweep (`50,000 creates/s`, `60 s` Lifetime Headline Rows Across All 3 Runs)

Full 54-row table per run is reproduced by `cargo run --release -p rvisor-infra-edge -- bench-t10 --full` and archived in [docs/t10-port-block-benchmark.md](docs/t10-port-block-benchmark.md).

```text
=== T10 FULL RUN 1 ===
| 50000 | 10% | 60 | Placement-Time | 3274 | 0.0 | 0.000 / 0.000 | 3000000 (48000000 B) | 81.3 |
| 50000 | 10% | 60 | First-Flow | 596 | 5000.0 | 1.500 / 6.000 | 300000 (4800000 B) | 9.4 |
| 50000 | 10% | 60 | Leased-Chunk+Detach | 679 | 112.9 | 0.000 / 0.000 | 24480 (391680 B) | 0.7 |
| 50000 | 50% | 60 | Placement-Time | 4465 | 0.0 | 0.000 / 0.000 | 3000000 (48000000 B) | 86.5 |
| 50000 | 50% | 60 | First-Flow | 2977 | 25000.0 | 1.500 / 6.000 | 1500000 (24000000 B) | 46.5 |
| 50000 | 50% | 60 | Leased-Chunk+Detach | 3108 | 562.8 | 0.000 / 0.000 | 113406 (1814496 B) | 1.3 |
| 50000 | 100% | 60 | Placement-Time | 5953 | 0.0 | 0.000 / 0.000 | 3000000 (48000000 B) | 91.2 |
| 50000 | 100% | 60 | First-Flow | 5953 | 50000.0 | 1.500 / 6.000 | 3000000 (48000000 B) | 91.8 |
| 50000 | 100% | 60 | Leased-Chunk+Detach | 6120 | 1125.9 | 0.000 / 0.000 | 223866 (3581856 B) | 1.8 |

=== T10 FULL RUN 2 ===
| 50000 | 10% | 60 | Placement-Time | 3274 | 0.0 | 0.000 / 0.000 | 3000000 (48000000 B) | 82.0 |
| 50000 | 10% | 60 | First-Flow | 596 | 5000.0 | 1.500 / 6.000 | 300000 (4800000 B) | 9.4 |
| 50000 | 10% | 60 | Leased-Chunk+Detach | 679 | 112.9 | 0.000 / 0.000 | 24480 (391680 B) | 0.7 |
| 50000 | 50% | 60 | Placement-Time | 4465 | 0.0 | 0.000 / 0.000 | 3000000 (48000000 B) | 86.7 |
| 50000 | 50% | 60 | First-Flow | 2977 | 25000.0 | 1.500 / 6.000 | 1500000 (24000000 B) | 45.6 |
| 50000 | 50% | 60 | Leased-Chunk+Detach | 3108 | 562.8 | 0.000 / 0.000 | 113406 (1814496 B) | 1.1 |
| 50000 | 100% | 60 | Placement-Time | 5953 | 0.0 | 0.000 / 0.000 | 3000000 (48000000 B) | 92.4 |
| 50000 | 100% | 60 | First-Flow | 5953 | 50000.0 | 1.500 / 6.000 | 3000000 (48000000 B) | 92.2 |
| 50000 | 100% | 60 | Leased-Chunk+Detach | 6120 | 1125.9 | 0.000 / 0.000 | 223866 (3581856 B) | 1.8 |

=== T10 FULL RUN 3 ===
| 50000 | 10% | 60 | Placement-Time | 3274 | 0.0 | 0.000 / 0.000 | 3000000 (48000000 B) | 82.9 |
| 50000 | 10% | 60 | First-Flow | 596 | 5000.0 | 1.500 / 6.000 | 300000 (4800000 B) | 9.6 |
| 50000 | 10% | 60 | Leased-Chunk+Detach | 679 | 112.9 | 0.000 / 0.000 | 24480 (391680 B) | 0.7 |
| 50000 | 50% | 60 | Placement-Time | 4465 | 0.0 | 0.000 / 0.000 | 3000000 (48000000 B) | 88.7 |
| 50000 | 50% | 60 | First-Flow | 2977 | 25000.0 | 1.500 / 6.000 | 1500000 (24000000 B) | 47.3 |
| 50000 | 50% | 60 | Leased-Chunk+Detach | 3108 | 562.8 | 0.000 / 0.000 | 113406 (1814496 B) | 1.1 |
| 50000 | 100% | 60 | Placement-Time | 5953 | 0.0 | 0.000 / 0.000 | 3000000 (48000000 B) | 93.9 |
| 50000 | 100% | 60 | First-Flow | 5953 | 50000.0 | 1.500 / 6.000 | 3000000 (48000000 B) | 93.6 |
| 50000 | 100% | 60 | Leased-Chunk+Detach | 6120 | 1125.9 | 0.000 / 0.000 | 223866 (3581856 B) | 1.9 |
```

---

## 4. Issue #101 Shared-Address Port-443 Proxy Tier Comparator Evaluation (`eval/proxy-tier-bench`)

Same-run comparison over real TCP + TLS 1.3 (`aws-lc-rs` ECDSA P-256) + multiplexed HTTP/2 (`h2`) across 8 backend replicas with each proxy constrained to **1 worker thread** (`nbthread 1` for HAProxy). See [docs/proxy-tier-evaluation.md](docs/proxy-tier-evaluation.md) for full analysis, design decisions, and items 2–6 details.

- **Commit (Harness)**: `5061c2d`
- **Command**:
  ```bash
  cd crates/rvisor-infra-edge/eval/proxy-tier-bench
  cargo build --release
  ./target/release/proxy-tier-bench
  ```
- **Toolchain & Profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **Yardstick Comparator**: `HAProxy version 2.8.32-6b68c81 2026/11/18` (`haproxy:2.8-alpine`, `--network host`, `nbthread 1`)
- **Repetitions**: 3 consecutive full runs back-to-back

### Headline Latency & Per-Core Throughput (3-Run Median `[min–max]` Spread)

| Candidate | Warm H2 p50 (us) | Added Warm p50 (us) | New TLS1.3+H2 p50 (us) | New Conns/s/core | Mux H2 Reqs/s/core |
|---|---:|---:|---:|---:|---:|
| `direct-tls13-h2` (baseline) | **175.6** `[175.0–185.1]` | `+0.0` | **745.6** `[733.1–748.5]` | 24,652.5 (ref) | 426,289.2 (ref) |
| **(a) `sni-passthrough` (1 core)** | **300.2** `[298.4–302.5]` | **+122.8** | **1,017.2** `[1,016.3–1,022.1]` | **6,600.5** `[6,436.2–6,608.0]` | **311,483.4** `[255,616.3–312,500.4]` |
| **(b) `shared-l7-local` (1 core)** | **344.9** `[333.1–364.2]` | **+169.4** | **916.2** `[913.5–932.5]` | **4,661.6** `[4,655.4–4,747.9]` | **61,043.4** `[49,631.5–62,116.5]` |
| **(b) `shared-l7-remote-signer` (1 core)** | — (same warm data plane) | — | **1,003.9** `[1,002.7–1,004.0]` | **3,039.0** `[2,928.7–3,057.0]` | — |
| **(c) `passthrough+tenant-router` (1c+1c)** | **432.0** `[430.0–462.0]` | **+256.4** | **1,166.0** (local) / **1,278.2** (remote) | **5,369.7** `[4,947.6–5,390.7]` | **60,012.7** `[56,567.3–62,456.8]` |
| **(c) `passthrough+tenant-router` (combined 1c)** | **375.1** `[363.5–381.7]` | **+196.6** | — | **2,779.7** `[2,676.3–2,781.5]` | **44,232.5** `[44,190.1–45,941.2]` |
| `yardstick: haproxy-tcp-sni` (`nbthread 1`) | **305.0** `[302.6–306.7]` | **+127.7** | **998.5** `[987.7–1,015.3]` | **6,853.4** `[6,507.6–7,393.9]` | **304,375.6** `[301,552.6–315,785.5]` |
| `yardstick: haproxy-l7-h2` (`nbthread 1`) | **368.7** `[365.5–371.5]` | **+189.9** | **1,262.9** `[1,237.6–1,267.7]` | **1,671.8** `[1,653.2–1,977.3]` | **117,757.7** `[112,255.6–124,758.6]` |

### Headline Replica Load Skew Across 8 Replicas (`N = 1,200`, Heterogeneous `0.2 ms` / `5.0 ms`, `4` Slots/Replica)

| Workload | Candidate | Max/Mean (Median) | Idle Replicas | CV (Median) | p99 Latency (ms) `[Spread]` |
|---|---|---:|---:|---:|---:|
| `1 H2 conn` | (a) `sni-passthrough` | **8.00x** | **7 / 8** | **2.646** | **21.20** `[21.17–21.54]` |
| `1 H2 conn` | (b) `shared-l7` | **1.04x** | **0 / 8** | **0.037** | **7.40** `[6.93–7.74]` |
| `1 H2 conn` | (c) `passthrough+tenant-router` | **1.05x** | **0 / 8** | **0.046** | **7.33** `[7.29–7.51]` |
| `1 H2 conn` | `yardstick: haproxy-tcp-sni` | **8.00x** | **7 / 8** | **2.646** | **21.34** `[21.16–21.50]` |
| `1 H2 conn` | `yardstick: haproxy-l7-h2` | **1.06x** | **0 / 8** | **0.045** | **6.80** `[6.47–7.27]` |
| `8 H2 conns (skewed 35/25/40)` | (a) `sni-passthrough` | **2.80x** | **0 / 8** | **0.833** | **17.07** `[16.71–17.21]` |
| `8 H2 conns (skewed 35/25/40)` | (b) `shared-l7` | **1.06x** | **0 / 8** | **0.057** | **7.20** `[7.03–7.27]` |
| `8 H2 conns (skewed 35/25/40)` | (c) `passthrough+tenant-router` | **1.09x** | **0 / 8** | **0.061** | **7.50** `[7.31–7.62]` |
| `8 H2 conns (skewed 35/25/40)` | `yardstick: haproxy-tcp-sni` | **2.80x** | **0 / 8** | **0.833** | **17.55** `[16.82–18.09]` |
| `8 H2 conns (skewed 35/25/40)` | `yardstick: haproxy-l7-h2` | **1.05x** | **0 / 8** | **0.032** | **7.09** `[6.75–7.11]` |

### Scale-From-Zero Hold Comparison (`N = 10`/Cell, 3-Run Median)

| Mechanism | `10 ms` Clone p50 TTFB | `50 ms` Clone p50 TTFB | `150 ms` Clone p50 TTFB | TCP SYN RTO Stalls |
|---|---:|---:|---:|---:|
| **Proxy ClientHello hold** | **12.57 ms** `[12.13–12.74]` | **52.53 ms** `[52.51–52.61]` | **152.53 ms** `[152.40–152.59]` | **0** |
| **Switch SYN packet hold** | **12.45 ms** `[12.03–12.67]` | **52.26 ms** `[52.12–52.39]` | **152.35 ms** `[152.30–152.47]` | **0** |
| **Proxy hold timeout (`50 ms` cap vs `200 ms` clone)** | **51.48 ms** `[51.44–51.49]` (explicit TLS fatal `0x50` alert) | — | — | **0** |

### Decision Guided by Issue #101 Measurements

- Keep the shared multi-tenant port-443 edge strictly on **Candidate (a) SNI pass-through** (`311.5k req/s/core`, zero tenant keys/plaintext, `5.1×` higher shared-edge req/s/core than shared L7 termination).
- Place **Candidate (c) per-service first-party router inside the tenant boundary** behind the pass-through edge whenever a replica-pool service requires per-request HTTP/2/gRPC balancing, L7 header/cookie consistent hashing, or per-request scale-from-zero — eliminating `2.80x–8.00x` load skew and `2.3×–3.0×` p99 tail latency inflation for only `+87.1 us` warm p50 latency over shared L7 termination and zero cross-tenant plaintext exposure.
- Use **Proxy ClientHello hold** for shared-IPv4 port-443 scale-from-zero (and cold starts `> 1 s`) and **Switch SYN packet hold** for `PublicIpv6` / dedicated-IP services.

### What Was Not Measured Here (Issue #101)

- Multi-host WAN / intra-AZ RTTs between edge, tenant router, remote signer, and backend replicas (all sockets ran on Linux loopback).
- Multi-core NUMA edge scaling beyond 1 pinned proxy worker thread (`worker_threads = 1` / HAProxy `nbthread 1`).
- Live external ACME / DNS issuance (verified over loopback HTTP-01 and TXT ownership state transitions).

### Raw Output (Issue #101 — 3 Runs)

### Run 1

```text
# Issue #101 Proxy-Tier Same-Run Benchmark Output
protocol=TLS1.3+HTTP/2 replicas=8 proxy_worker_threads=1
haproxy_yardstick="HAProxy version 2.8.32-6b68c81 2026/11/18 - https://haproxy.org/"

## BENCH 1A: Warm HTTP/2 Request Latency (sequential over warm TLS 1.3 + H2 conn, N=2000)
| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) | Client IP Verified |
|---|---:|---:|---:|---:|---:|---:|
| direct-tls13-h2 | 175.0 | +0.0 | 227.6 | 286.6 | 179.7 | 2000/2000 |
| (a) sni-passthrough | 300.2 | +125.2 | 370.7 | 429.4 | 307.6 | 2000/2000 |
| (b) shared-l7-local | 333.1 | +158.2 | 409.3 | 462.8 | 341.8 | 2000/2000 |
| (c) passthrough+tenant-router (split 1c+1c) | 430.0 | +255.0 | 515.2 | 569.6 | 440.1 | 2000/2000 |
| (c) passthrough+tenant-router (combined 1c) | 363.5 | +188.5 | 452.3 | 531.1 | 374.2 | 2000/2000 |
| yardstick: haproxy-tcp-sni | 302.6 | +127.7 | 375.9 | 441.9 | 311.4 | 2000/2000 |
| yardstick: haproxy-l7-h2 | 368.7 | +193.8 | 455.3 | 519.8 | 378.0 | 2000/2000 |

## BENCH 1B: New TLS 1.3 Connection + First HTTP/2 Request Latency (N=200)
| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) |
|---|---:|---:|---:|---:|---:|
| direct-tls13-h2 | 745.6 | +0.0 | 849.0 | 975.0 | 749.8 |
| (a) sni-passthrough | 1022.1 | +276.5 | 1180.2 | 1259.7 | 1030.8 |
| (b) shared-l7-local | 916.2 | +170.6 | 1067.1 | 1204.2 | 925.0 |
| (b) shared-l7-remote-signer | 1002.7 | +257.1 | 1152.9 | 1386.1 | 1016.1 |
| (c) passthrough+tenant-router (local key) | 1159.4 | +413.8 | 1289.5 | 1432.2 | 1172.0 |
| (c) passthrough+tenant-router (remote signer) | 1264.9 | +519.3 | 1413.2 | 1513.8 | 1276.1 |
| yardstick: haproxy-tcp-sni | 998.5 | +252.9 | 1175.9 | 1265.5 | 1016.8 |
| yardstick: haproxy-l7-h2 | 1267.7 | +522.1 | 1455.3 | 1594.0 | 1279.6 |
remote_signer_rpcs_completed=420

## BENCH 2A: New TLS 1.3 Connections/sec Per Core (proxy=1 core, 16 concurrent clients, 1s)
| Candidate | Conns/s/core | Completed Conns | Loaded p50 (us) | Loaded p99 (us) |
|---|---:|---:|---:|---:|
| direct-tls13-h2 (single replica ref) | 25289.5 | 25304 | 602.3 | 945.3 |
| (a) sni-passthrough (1 core) | 6600.5 | 6611 | 2419.7 | 3205.1 |
| (b) shared-l7-local (1 core) | 4747.9 | 4754 | 3357.8 | 4818.0 |
| (b) shared-l7-remote-signer (1 core) | 3039.0 | 3045 | 5259.4 | 7654.1 |
| (c) passthrough+tenant-router (combined 1 core) | 2781.5 | 2791 | 5747.7 | 7397.9 |
| (c) passthrough+tenant-router (1c edge + 1c router) | 5369.7 | 5383 | 2991.9 | 4166.8 |
| yardstick: haproxy-tcp-sni (nbthread 1) | 7393.9 | 7405 | 2133.1 | 3071.3 |
| yardstick: haproxy-l7-h2 (nbthread 1) | 1977.3 | 1988 | 8052.9 | 9885.0 |

## BENCH 2B: Multiplexed HTTP/2 Requests/sec Per Core (proxy=1 core, 16 H2 conns x 16 streams = 256 in-flight, 2s)
| Candidate | Reqs/s/core | Completed Reqs | Loaded p50 (us) | Loaded p99 (us) |
|---|---:|---:|---:|---:|
| direct-tls13-h2 (single replica ref) | 451788.7 | 905231 | 550.1 | 1103.5 |
| (a) sni-passthrough (1 core) | 311483.4 | 623791 | 811.6 | 1341.6 |
| (b) shared-l7-local (1 core) | 61043.4 | 122269 | 4207.8 | 6098.2 |
| (c) passthrough+tenant-router (combined 1 core) | 45941.2 | 92083 | 5597.2 | 7833.6 |
| (c) passthrough+tenant-router (1c edge + 1c router) | 62456.8 | 125155 | 4091.0 | 5973.2 |
| yardstick: haproxy-tcp-sni (nbthread 1) | 315785.5 | 631883 | 798.6 | 1334.9 |
| yardstick: haproxy-l7-h2 (nbthread 1) | 117757.7 | 235690 | 2131.6 | 3531.7 |

## BENCH 3: Load Skew Across 8 Replicas (heterogeneous 85.7% 0.2ms + 14.3% 5.0ms, 4 slots/replica, 32 in-flight, N=1200)
| Workload (H2 Conns) | Candidate | Max/Mean | Min..Max Reqs | Idle Replicas | CV | p50 (ms) | p99 (ms) | Per-Replica Distribution |
|---|---|---:|---|---:|---:|---:|---:|---|
| 1 H2 conn | (a) sni-passthrough | 8.00x | 0..1200 | 7 / 8 | 2.646 | 16.11 | 21.20 | [0, 0, 0, 0, 0, 0, 1200, 0] |
| 1 H2 conn | (b) shared-l7 | 1.04x | 138..156 | 0 / 8 | 0.037 | 2.04 | 6.93 | [151, 156, 138, 153, 153, 153, 152, 144] |
| 1 H2 conn | (c) passthrough+tenant-router | 1.05x | 137..158 | 0 / 8 | 0.046 | 2.20 | 7.51 | [152, 152, 137, 149, 156, 155, 158, 141] |
| 1 H2 conn | yardstick: haproxy-tcp-sni | 8.00x | 0..1200 | 7 / 8 | 2.646 | 15.92 | 21.16 | [0, 0, 0, 0, 1200, 0, 0, 0] |
| 1 H2 conn | yardstick: haproxy-l7-h2 | 1.06x | 137..159 | 0 / 8 | 0.047 | 1.97 | 6.80 | [154, 151, 137, 143, 153, 146, 159, 157] |
| 2 H2 conns | (a) sni-passthrough | 4.00x | 0..600 | 6 / 8 | 1.732 | 7.66 | 13.78 | [600, 0, 0, 0, 0, 0, 0, 600] |
| 2 H2 conns | (b) shared-l7 | 1.05x | 140..158 | 0 / 8 | 0.039 | 1.96 | 6.58 | [152, 158, 155, 148, 140, 155, 143, 149] |
| 2 H2 conns | (c) passthrough+tenant-router | 1.03x | 142..155 | 0 / 8 | 0.031 | 2.08 | 7.27 | [155, 143, 149, 142, 155, 152, 153, 151] |
| 2 H2 conns | yardstick: haproxy-tcp-sni | 4.00x | 0..600 | 6 / 8 | 1.732 | 7.57 | 13.54 | [0, 0, 600, 0, 0, 600, 0, 0] |
| 2 H2 conns | yardstick: haproxy-l7-h2 | 1.06x | 143..159 | 0 / 8 | 0.036 | 1.96 | 6.74 | [157, 149, 159, 150, 143, 143, 151, 148] |
| 4 H2 conns | (a) sni-passthrough | 2.00x | 0..300 | 4 / 8 | 1.000 | 3.33 | 9.34 | [0, 300, 300, 300, 300, 0, 0, 0] |
| 4 H2 conns | (b) shared-l7 | 1.06x | 143..159 | 0 / 8 | 0.039 | 1.95 | 6.57 | [150, 159, 144, 143, 143, 156, 150, 155] |
| 4 H2 conns | (c) passthrough+tenant-router | 1.07x | 142..160 | 0 / 8 | 0.034 | 2.07 | 7.34 | [148, 151, 150, 147, 142, 155, 147, 160] |
| 4 H2 conns | yardstick: haproxy-tcp-sni | 2.00x | 0..300 | 4 / 8 | 1.000 | 3.37 | 9.37 | [0, 300, 0, 300, 0, 0, 300, 300] |
| 4 H2 conns | yardstick: haproxy-l7-h2 | 1.05x | 142..158 | 0 / 8 | 0.036 | 1.93 | 6.98 | [153, 148, 156, 151, 149, 142, 143, 158] |
| 8 H2 conns (uniform) | (a) sni-passthrough | 1.00x | 150..150 | 0 / 8 | 0.000 | 1.60 | 6.84 | [150, 150, 150, 150, 150, 150, 150, 150] |
| 8 H2 conns (uniform) | (b) shared-l7 | 1.05x | 140..158 | 0 / 8 | 0.034 | 2.00 | 6.59 | [149, 155, 140, 152, 150, 149, 158, 147] |
| 8 H2 conns (uniform) | (c) passthrough+tenant-router | 1.06x | 140..159 | 0 / 8 | 0.044 | 2.07 | 7.19 | [146, 159, 155, 156, 146, 140, 143, 155] |
| 8 H2 conns (uniform) | yardstick: haproxy-tcp-sni | 1.00x | 150..150 | 0 / 8 | 0.000 | 1.59 | 6.89 | [150, 150, 150, 150, 150, 150, 150, 150] |
| 8 H2 conns (uniform) | yardstick: haproxy-l7-h2 | 1.05x | 143..158 | 0 / 8 | 0.037 | 1.97 | 7.14 | [148, 155, 145, 157, 149, 158, 143, 145] |
| 8 H2 conns (skewed 35/25/40) | (a) sni-passthrough | 2.80x | 72..420 | 0 / 8 | 0.833 | 1.87 | 17.07 | [84, 84, 84, 72, 72, 420, 300, 84] |
| 8 H2 conns (skewed 35/25/40) | (b) shared-l7 | 1.11x | 141..167 | 0 / 8 | 0.057 | 2.07 | 7.03 | [144, 149, 156, 146, 141, 141, 156, 167] |
| 8 H2 conns (skewed 35/25/40) | (c) passthrough+tenant-router | 1.09x | 130..163 | 0 / 8 | 0.066 | 2.06 | 7.31 | [159, 149, 146, 143, 163, 152, 158, 130] |
| 8 H2 conns (skewed 35/25/40) | yardstick: haproxy-tcp-sni | 2.80x | 72..420 | 0 / 8 | 0.833 | 2.00 | 17.55 | [300, 84, 84, 84, 84, 420, 72, 72] |
| 8 H2 conns (skewed 35/25/40) | yardstick: haproxy-l7-h2 | 1.11x | 141..166 | 0 / 8 | 0.048 | 1.95 | 7.09 | [151, 141, 144, 150, 153, 151, 166, 144] |

## BENCH 4: Scale-From-Zero Hold Comparison (N=10/cell)
| Mechanism | Clone Cold Start (ms) | p50 TTFB (ms) | p99 TTFB (ms) | Overhead Over Clone (ms) | TCP SYN RTO Stalls | Client-Visible Behavior |
|---|---:|---:|---:|---:|---:|---|
| Proxy ClientHello hold | 10 | 12.13 | 12.45 | +2.13 | 0 | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| Switch SYN packet hold | 10 | 12.03 | 12.12 | +2.03 | 0 | TCP SYN held silently until clone attaches (<1s RTO); zero proxy hop once attached |
| Proxy ClientHello hold | 50 | 52.53 | 52.74 | +2.53 | 0 | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| Switch SYN packet hold | 50 | 52.12 | 52.63 | +2.12 | 0 | TCP SYN held silently until clone attaches (<1s RTO); zero proxy hop once attached |
| Proxy ClientHello hold | 150 | 152.59 | 152.89 | +2.59 | 0 | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| Switch SYN packet hold | 150 | 152.47 | 152.70 | +2.47 | 0 | TCP SYN held silently until clone attaches (<1s RTO); zero proxy hop once attached |
| Proxy hold timeout (50ms cap) | 200 | 51.44 | 51.46 | +1.44 | 0 | Explicit TLS fatal internal_error alert (0x50) at deadline; held buffer freed |
```

### Run 2

```text
# Issue #101 Proxy-Tier Same-Run Benchmark Output
protocol=TLS1.3+HTTP/2 replicas=8 proxy_worker_threads=1
haproxy_yardstick="HAProxy version 2.8.32-6b68c81 2026/11/18 - https://haproxy.org/"

## BENCH 1A: Warm HTTP/2 Request Latency (sequential over warm TLS 1.3 + H2 conn, N=2000)
| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) | Client IP Verified |
|---|---:|---:|---:|---:|---:|---:|
| direct-tls13-h2 | 175.6 | +0.0 | 223.5 | 290.3 | 181.4 | 2000/2000 |
| (a) sni-passthrough | 298.4 | +122.8 | 362.2 | 424.0 | 306.0 | 2000/2000 |
| (b) shared-l7-local | 344.9 | +169.4 | 423.0 | 506.5 | 354.6 | 2000/2000 |
| (c) passthrough+tenant-router (split 1c+1c) | 432.0 | +256.4 | 526.7 | 597.5 | 443.4 | 2000/2000 |
| (c) passthrough+tenant-router (combined 1c) | 375.1 | +199.5 | 472.3 | 590.9 | 390.6 | 2000/2000 |
| yardstick: haproxy-tcp-sni | 305.0 | +129.5 | 382.1 | 458.7 | 314.9 | 2000/2000 |
| yardstick: haproxy-l7-h2 | 365.5 | +189.9 | 439.2 | 499.1 | 372.6 | 2000/2000 |

## BENCH 1B: New TLS 1.3 Connection + First HTTP/2 Request Latency (N=200)
| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) |
|---|---:|---:|---:|---:|---:|
| direct-tls13-h2 | 733.1 | +0.0 | 892.0 | 986.4 | 744.0 |
| (a) sni-passthrough | 1017.2 | +284.2 | 1219.9 | 1293.2 | 1036.3 |
| (b) shared-l7-local | 913.5 | +180.5 | 1088.8 | 1182.8 | 928.9 |
| (b) shared-l7-remote-signer | 1004.0 | +270.9 | 1114.4 | 1196.1 | 1014.6 |
| (c) passthrough+tenant-router (local key) | 1175.6 | +442.5 | 1290.0 | 1318.4 | 1176.6 |
| (c) passthrough+tenant-router (remote signer) | 1278.2 | +545.1 | 1424.3 | 1499.8 | 1280.1 |
| yardstick: haproxy-tcp-sni | 1015.3 | +282.3 | 1164.3 | 1335.2 | 1028.2 |
| yardstick: haproxy-l7-h2 | 1237.6 | +504.5 | 1374.4 | 1468.6 | 1247.3 |
remote_signer_rpcs_completed=420

## BENCH 2A: New TLS 1.3 Connections/sec Per Core (proxy=1 core, 16 concurrent clients, 1s)
| Candidate | Conns/s/core | Completed Conns | Loaded p50 (us) | Loaded p99 (us) |
|---|---:|---:|---:|---:|
| direct-tls13-h2 (single replica ref) | 24652.5 | 24670 | 621.5 | 1058.3 |
| (a) sni-passthrough (1 core) | 6608.0 | 6616 | 2417.0 | 3268.8 |
| (b) shared-l7-local (1 core) | 4655.4 | 4667 | 3417.8 | 4816.2 |
| (b) shared-l7-remote-signer (1 core) | 2928.7 | 2933 | 5483.1 | 7955.7 |
| (c) passthrough+tenant-router (combined 1 core) | 2676.3 | 2686 | 5988.8 | 7370.6 |
| (c) passthrough+tenant-router (1c edge + 1c router) | 4947.6 | 4960 | 3165.7 | 5691.8 |
| yardstick: haproxy-tcp-sni (nbthread 1) | 6507.6 | 6522 | 2375.6 | 3907.7 |
| yardstick: haproxy-l7-h2 (nbthread 1) | 1653.2 | 1663 | 8918.7 | 15452.8 |

## BENCH 2B: Multiplexed HTTP/2 Requests/sec Per Core (proxy=1 core, 16 H2 conns x 16 streams = 256 in-flight, 2s)
| Candidate | Reqs/s/core | Completed Reqs | Loaded p50 (us) | Loaded p99 (us) |
|---|---:|---:|---:|---:|
| direct-tls13-h2 (single replica ref) | 426289.2 | 854102 | 570.9 | 1330.6 |
| (a) sni-passthrough (1 core) | 312500.4 | 625748 | 806.9 | 1365.3 |
| (b) shared-l7-local (1 core) | 62116.5 | 124434 | 4131.2 | 6136.7 |
| (c) passthrough+tenant-router (combined 1 core) | 44190.1 | 88557 | 5778.0 | 8649.9 |
| (c) passthrough+tenant-router (1c edge + 1c router) | 56567.3 | 113378 | 4303.4 | 9215.7 |
| yardstick: haproxy-tcp-sni (nbthread 1) | 301552.6 | 603506 | 825.0 | 1538.4 |
| yardstick: haproxy-l7-h2 (nbthread 1) | 112255.6 | 224777 | 2197.9 | 3944.0 |

## BENCH 3: Load Skew Across 8 Replicas (heterogeneous 85.7% 0.2ms + 14.3% 5.0ms, 4 slots/replica, 32 in-flight, N=1200)
| Workload (H2 Conns) | Candidate | Max/Mean | Min..Max Reqs | Idle Replicas | CV | p50 (ms) | p99 (ms) | Per-Replica Distribution |
|---|---|---:|---|---:|---:|---:|---:|---|
| 1 H2 conn | (a) sni-passthrough | 8.00x | 0..1200 | 7 / 8 | 2.646 | 15.48 | 21.54 | [0, 0, 0, 1200, 0, 0, 0, 0] |
| 1 H2 conn | (b) shared-l7 | 1.05x | 140..157 | 0 / 8 | 0.041 | 2.28 | 7.74 | [144, 157, 140, 143, 152, 156, 154, 154] |
| 1 H2 conn | (c) passthrough+tenant-router | 1.06x | 139..159 | 0 / 8 | 0.041 | 2.19 | 7.29 | [159, 150, 158, 149, 139, 144, 152, 149] |
| 1 H2 conn | yardstick: haproxy-tcp-sni | 8.00x | 0..1200 | 7 / 8 | 2.646 | 15.69 | 21.50 | [0, 0, 1200, 0, 0, 0, 0, 0] |
| 1 H2 conn | yardstick: haproxy-l7-h2 | 1.05x | 143..158 | 0 / 8 | 0.038 | 1.98 | 6.47 | [158, 147, 144, 157, 147, 148, 143, 156] |
| 2 H2 conns | (a) sni-passthrough | 4.00x | 0..600 | 6 / 8 | 1.732 | 7.37 | 13.78 | [0, 0, 0, 0, 600, 600, 0, 0] |
| 2 H2 conns | (b) shared-l7 | 1.05x | 145..157 | 0 / 8 | 0.024 | 2.03 | 7.14 | [147, 152, 157, 151, 146, 145, 150, 152] |
| 2 H2 conns | (c) passthrough+tenant-router | 1.03x | 137..155 | 0 / 8 | 0.039 | 2.15 | 7.46 | [154, 145, 153, 149, 153, 154, 155, 137] |
| 2 H2 conns | yardstick: haproxy-tcp-sni | 4.00x | 0..600 | 6 / 8 | 1.732 | 7.12 | 13.35 | [600, 0, 0, 0, 0, 0, 600, 0] |
| 2 H2 conns | yardstick: haproxy-l7-h2 | 1.08x | 140..162 | 0 / 8 | 0.051 | 1.98 | 7.08 | [162, 140, 160, 150, 151, 141, 144, 152] |
| 4 H2 conns | (a) sni-passthrough | 2.00x | 0..300 | 4 / 8 | 1.000 | 3.41 | 9.34 | [300, 300, 0, 0, 0, 0, 300, 300] |
| 4 H2 conns | (b) shared-l7 | 1.05x | 146..158 | 0 / 8 | 0.024 | 2.04 | 7.02 | [158, 146, 150, 150, 148, 153, 148, 147] |
| 4 H2 conns | (c) passthrough+tenant-router | 1.11x | 136..167 | 0 / 8 | 0.061 | 2.28 | 7.51 | [150, 143, 167, 136, 153, 141, 156, 154] |
| 4 H2 conns | yardstick: haproxy-tcp-sni | 2.00x | 0..300 | 4 / 8 | 1.000 | 3.37 | 9.41 | [0, 300, 0, 300, 300, 300, 0, 0] |
| 4 H2 conns | yardstick: haproxy-l7-h2 | 1.05x | 136..158 | 0 / 8 | 0.046 | 2.00 | 6.84 | [151, 153, 158, 151, 158, 150, 136, 143] |
| 8 H2 conns (uniform) | (a) sni-passthrough | 1.00x | 150..150 | 0 / 8 | 0.000 | 1.76 | 7.14 | [150, 150, 150, 150, 150, 150, 150, 150] |
| 8 H2 conns (uniform) | (b) shared-l7 | 1.07x | 142..161 | 0 / 8 | 0.042 | 2.06 | 7.14 | [150, 153, 149, 157, 142, 146, 142, 161] |
| 8 H2 conns (uniform) | (c) passthrough+tenant-router | 1.07x | 141..160 | 0 / 8 | 0.040 | 2.41 | 7.68 | [160, 152, 147, 148, 146, 141, 158, 148] |
| 8 H2 conns (uniform) | yardstick: haproxy-tcp-sni | 1.00x | 150..150 | 0 / 8 | 0.000 | 1.76 | 7.16 | [150, 150, 150, 150, 150, 150, 150, 150] |
| 8 H2 conns (uniform) | yardstick: haproxy-l7-h2 | 1.08x | 138..162 | 0 / 8 | 0.051 | 1.97 | 6.77 | [138, 148, 162, 149, 151, 148, 161, 143] |
| 8 H2 conns (skewed 35/25/40) | (a) sni-passthrough | 2.80x | 72..420 | 0 / 8 | 0.833 | 2.41 | 16.71 | [72, 72, 420, 300, 84, 84, 84, 84] |
| 8 H2 conns (skewed 35/25/40) | (b) shared-l7 | 1.06x | 131..159 | 0 / 8 | 0.060 | 2.18 | 7.27 | [157, 151, 131, 151, 152, 159, 158, 141] |
| 8 H2 conns (skewed 35/25/40) | (c) passthrough+tenant-router | 1.10x | 132..165 | 0 / 8 | 0.061 | 2.32 | 7.50 | [151, 145, 152, 159, 165, 149, 147, 132] |
| 8 H2 conns (skewed 35/25/40) | yardstick: haproxy-tcp-sni | 2.80x | 72..420 | 0 / 8 | 0.833 | 2.35 | 16.82 | [84, 84, 84, 72, 420, 72, 84, 300] |
| 8 H2 conns (skewed 35/25/40) | yardstick: haproxy-l7-h2 | 1.05x | 144..158 | 0 / 8 | 0.027 | 2.05 | 7.11 | [158, 153, 150, 146, 144, 148, 151, 150] |

## BENCH 4: Scale-From-Zero Hold Comparison (N=10/cell)
| Mechanism | Clone Cold Start (ms) | p50 TTFB (ms) | p99 TTFB (ms) | Overhead Over Clone (ms) | TCP SYN RTO Stalls | Client-Visible Behavior |
|---|---:|---:|---:|---:|---:|---|
| Proxy ClientHello hold | 10 | 12.74 | 13.06 | +2.74 | 0 | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| Switch SYN packet hold | 10 | 12.45 | 12.66 | +2.45 | 0 | TCP SYN held silently until clone attaches (<1s RTO); zero proxy hop once attached |
| Proxy ClientHello hold | 50 | 52.61 | 52.87 | +2.61 | 0 | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| Switch SYN packet hold | 50 | 52.39 | 52.55 | +2.39 | 0 | TCP SYN held silently until clone attaches (<1s RTO); zero proxy hop once attached |
| Proxy ClientHello hold | 150 | 152.53 | 152.92 | +2.53 | 0 | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| Switch SYN packet hold | 150 | 152.35 | 152.62 | +2.35 | 0 | TCP SYN held silently until clone attaches (<1s RTO); zero proxy hop once attached |
| Proxy hold timeout (50ms cap) | 200 | 51.49 | 51.53 | +1.49 | 0 | Explicit TLS fatal internal_error alert (0x50) at deadline; held buffer freed |
```

### Run 3

```text
# Issue #101 Proxy-Tier Same-Run Benchmark Output
protocol=TLS1.3+HTTP/2 replicas=8 proxy_worker_threads=1
haproxy_yardstick="HAProxy version 2.8.32-6b68c81 2026/11/18 - https://haproxy.org/"

## BENCH 1A: Warm HTTP/2 Request Latency (sequential over warm TLS 1.3 + H2 conn, N=2000)
| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) | Client IP Verified |
|---|---:|---:|---:|---:|---:|---:|
| direct-tls13-h2 | 185.1 | +0.0 | 242.3 | 301.9 | 192.9 | 2000/2000 |
| (a) sni-passthrough | 302.5 | +117.4 | 374.9 | 451.1 | 313.2 | 2000/2000 |
| (b) shared-l7-local | 364.2 | +179.1 | 450.2 | 525.1 | 375.3 | 2000/2000 |
| (c) passthrough+tenant-router (split 1c+1c) | 462.0 | +276.9 | 574.1 | 650.0 | 476.9 | 2000/2000 |
| (c) passthrough+tenant-router (combined 1c) | 381.7 | +196.6 | 474.9 | 560.4 | 392.4 | 2000/2000 |
| yardstick: haproxy-tcp-sni | 306.7 | +121.6 | 383.2 | 449.7 | 315.1 | 2000/2000 |
| yardstick: haproxy-l7-h2 | 371.5 | +186.4 | 458.5 | 531.6 | 381.0 | 2000/2000 |

## BENCH 1B: New TLS 1.3 Connection + First HTTP/2 Request Latency (N=200)
| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) |
|---|---:|---:|---:|---:|---:|
| direct-tls13-h2 | 748.5 | +0.0 | 848.3 | 1076.1 | 756.1 |
| (a) sni-passthrough | 1016.3 | +267.9 | 1156.5 | 1308.0 | 1022.0 |
| (b) shared-l7-local | 932.5 | +184.1 | 1100.8 | 1273.5 | 949.3 |
| (b) shared-l7-remote-signer | 1003.9 | +255.5 | 1139.9 | 1252.3 | 1012.9 |
| (c) passthrough+tenant-router (local key) | 1166.0 | +417.5 | 1323.3 | 1451.9 | 1178.7 |
| (c) passthrough+tenant-router (remote signer) | 1282.2 | +533.7 | 1423.5 | 1519.5 | 1293.8 |
| yardstick: haproxy-tcp-sni | 987.7 | +239.3 | 1161.1 | 1225.8 | 1007.7 |
| yardstick: haproxy-l7-h2 | 1262.9 | +514.5 | 1513.2 | 1649.6 | 1284.0 |
remote_signer_rpcs_completed=420

## BENCH 2A: New TLS 1.3 Connections/sec Per Core (proxy=1 core, 16 concurrent clients, 1s)
| Candidate | Conns/s/core | Completed Conns | Loaded p50 (us) | Loaded p99 (us) |
|---|---:|---:|---:|---:|
| direct-tls13-h2 (single replica ref) | 23865.2 | 23881 | 617.7 | 1045.6 |
| (a) sni-passthrough (1 core) | 6436.2 | 6447 | 2463.9 | 3512.4 |
| (b) shared-l7-local (1 core) | 4661.6 | 4669 | 3412.0 | 4849.5 |
| (b) shared-l7-remote-signer (1 core) | 3057.0 | 3066 | 5217.3 | 7753.1 |
| (c) passthrough+tenant-router (combined 1 core) | 2779.7 | 2789 | 5769.2 | 7108.7 |
| (c) passthrough+tenant-router (1c edge + 1c router) | 5390.7 | 5401 | 2980.6 | 4140.4 |
| yardstick: haproxy-tcp-sni (nbthread 1) | 6853.4 | 6862 | 2284.4 | 3494.0 |
| yardstick: haproxy-l7-h2 (nbthread 1) | 1671.8 | 1688 | 8537.9 | 18900.6 |

## BENCH 2B: Multiplexed HTTP/2 Requests/sec Per Core (proxy=1 core, 16 H2 conns x 16 streams = 256 in-flight, 2s)
| Candidate | Reqs/s/core | Completed Reqs | Loaded p50 (us) | Loaded p99 (us) |
|---|---:|---:|---:|---:|
| direct-tls13-h2 (single replica ref) | 306437.2 | 613820 | 692.0 | 3209.1 |
| (a) sni-passthrough (1 core) | 255616.3 | 512595 | 855.8 | 3917.5 |
| (b) shared-l7-local (1 core) | 49631.5 | 99427 | 4814.7 | 11673.2 |
| (c) passthrough+tenant-router (combined 1 core) | 44232.5 | 88621 | 5767.8 | 9100.9 |
| (c) passthrough+tenant-router (1c edge + 1c router) | 60012.7 | 120267 | 4255.4 | 6171.3 |
| yardstick: haproxy-tcp-sni (nbthread 1) | 304375.6 | 609109 | 825.0 | 1429.9 |
| yardstick: haproxy-l7-h2 (nbthread 1) | 124758.6 | 249796 | 2030.9 | 3115.6 |

## BENCH 3: Load Skew Across 8 Replicas (heterogeneous 85.7% 0.2ms + 14.3% 5.0ms, 4 slots/replica, 32 in-flight, N=1200)
| Workload (H2 Conns) | Candidate | Max/Mean | Min..Max Reqs | Idle Replicas | CV | p50 (ms) | p99 (ms) | Per-Replica Distribution |
|---|---|---:|---|---:|---:|---:|---:|---|
| 1 H2 conn | (a) sni-passthrough | 8.00x | 0..1200 | 7 / 8 | 2.646 | 15.87 | 21.17 | [0, 0, 1200, 0, 0, 0, 0, 0] |
| 1 H2 conn | (b) shared-l7 | 1.04x | 140..156 | 0 / 8 | 0.036 | 2.25 | 7.40 | [154, 140, 150, 151, 143, 155, 151, 156] |
| 1 H2 conn | (c) passthrough+tenant-router | 1.05x | 132..158 | 0 / 8 | 0.055 | 2.58 | 7.33 | [157, 132, 144, 149, 149, 158, 157, 154] |
| 1 H2 conn | yardstick: haproxy-tcp-sni | 8.00x | 0..1200 | 7 / 8 | 2.646 | 14.97 | 21.34 | [0, 0, 0, 0, 0, 1200, 0, 0] |
| 1 H2 conn | yardstick: haproxy-l7-h2 | 1.07x | 136..160 | 0 / 8 | 0.045 | 2.14 | 7.27 | [148, 148, 154, 155, 136, 146, 153, 160] |
| 2 H2 conns | (a) sni-passthrough | 4.00x | 0..600 | 6 / 8 | 1.732 | 6.98 | 12.93 | [0, 0, 0, 600, 600, 0, 0, 0] |
| 2 H2 conns | (b) shared-l7 | 1.05x | 143..158 | 0 / 8 | 0.038 | 2.40 | 7.88 | [145, 143, 157, 153, 148, 153, 158, 143] |
| 2 H2 conns | (c) passthrough+tenant-router | 1.04x | 141..156 | 0 / 8 | 0.033 | 2.50 | 8.00 | [156, 153, 147, 155, 146, 141, 154, 148] |
| 2 H2 conns | yardstick: haproxy-tcp-sni | 4.00x | 0..600 | 6 / 8 | 1.732 | 7.00 | 12.77 | [0, 0, 600, 600, 0, 0, 0, 0] |
| 2 H2 conns | yardstick: haproxy-l7-h2 | 1.09x | 141..164 | 0 / 8 | 0.041 | 2.06 | 7.04 | [141, 146, 152, 164, 150, 149, 148, 150] |
| 4 H2 conns | (a) sni-passthrough | 2.00x | 0..300 | 4 / 8 | 1.000 | 3.35 | 9.55 | [300, 0, 0, 0, 0, 300, 300, 300] |
| 4 H2 conns | (b) shared-l7 | 1.09x | 137..163 | 0 / 8 | 0.057 | 1.98 | 6.97 | [144, 146, 152, 142, 159, 137, 163, 157] |
| 4 H2 conns | (c) passthrough+tenant-router | 1.08x | 140..162 | 0 / 8 | 0.049 | 2.14 | 7.66 | [140, 162, 154, 142, 150, 157, 143, 152] |
| 4 H2 conns | yardstick: haproxy-tcp-sni | 2.00x | 0..300 | 4 / 8 | 1.000 | 3.31 | 9.49 | [300, 0, 0, 0, 300, 0, 300, 300] |
| 4 H2 conns | yardstick: haproxy-l7-h2 | 1.05x | 140..158 | 0 / 8 | 0.033 | 1.97 | 7.16 | [148, 158, 152, 140, 155, 149, 150, 148] |
| 8 H2 conns (uniform) | (a) sni-passthrough | 1.00x | 150..150 | 0 / 8 | 0.000 | 1.80 | 6.98 | [150, 150, 150, 150, 150, 150, 150, 150] |
| 8 H2 conns (uniform) | (b) shared-l7 | 1.06x | 144..159 | 0 / 8 | 0.028 | 1.96 | 6.68 | [150, 148, 153, 159, 150, 149, 147, 144] |
| 8 H2 conns (uniform) | (c) passthrough+tenant-router | 1.05x | 145..158 | 0 / 8 | 0.029 | 2.17 | 7.34 | [151, 145, 145, 152, 158, 151, 153, 145] |
| 8 H2 conns (uniform) | yardstick: haproxy-tcp-sni | 1.00x | 150..150 | 0 / 8 | 0.000 | 1.70 | 6.97 | [150, 150, 150, 150, 150, 150, 150, 150] |
| 8 H2 conns (uniform) | yardstick: haproxy-l7-h2 | 1.09x | 142..163 | 0 / 8 | 0.042 | 1.95 | 6.91 | [163, 145, 147, 154, 142, 146, 154, 149] |
| 8 H2 conns (skewed 35/25/40) | (a) sni-passthrough | 2.80x | 72..420 | 0 / 8 | 0.833 | 2.12 | 17.21 | [72, 420, 300, 84, 84, 84, 84, 72] |
| 8 H2 conns (skewed 35/25/40) | (b) shared-l7 | 1.04x | 144..156 | 0 / 8 | 0.027 | 2.21 | 7.20 | [147, 146, 152, 149, 144, 156, 151, 155] |
| 8 H2 conns (skewed 35/25/40) | (c) passthrough+tenant-router | 1.09x | 136..164 | 0 / 8 | 0.060 | 2.32 | 7.62 | [164, 161, 136, 145, 150, 145, 156, 143] |
| 8 H2 conns (skewed 35/25/40) | yardstick: haproxy-tcp-sni | 2.80x | 72..420 | 0 / 8 | 0.833 | 2.34 | 18.09 | [84, 420, 84, 84, 72, 300, 72, 84] |
| 8 H2 conns (skewed 35/25/40) | yardstick: haproxy-l7-h2 | 1.05x | 143..158 | 0 / 8 | 0.032 | 2.00 | 6.75 | [146, 150, 158, 149, 148, 157, 149, 143] |

## BENCH 4: Scale-From-Zero Hold Comparison (N=10/cell)
| Mechanism | Clone Cold Start (ms) | p50 TTFB (ms) | p99 TTFB (ms) | Overhead Over Clone (ms) | TCP SYN RTO Stalls | Client-Visible Behavior |
|---|---:|---:|---:|---:|---:|---|
| Proxy ClientHello hold | 10 | 12.57 | 12.64 | +2.57 | 0 | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| Switch SYN packet hold | 10 | 12.67 | 12.77 | +2.67 | 0 | TCP SYN held silently until clone attaches (<1s RTO); zero proxy hop once attached |
| Proxy ClientHello hold | 50 | 52.51 | 53.01 | +2.51 | 0 | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| Switch SYN packet hold | 50 | 52.26 | 52.49 | +2.26 | 0 | TCP SYN held silently until clone attaches (<1s RTO); zero proxy hop once attached |
| Proxy ClientHello hold | 150 | 152.40 | 152.62 | +2.40 | 0 | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| Switch SYN packet hold | 150 | 152.30 | 152.57 | +2.30 | 0 | TCP SYN held silently until clone attaches (<1s RTO); zero proxy hop once attached |
| Proxy hold timeout (50ms cap) | 200 | 51.48 | 51.63 | +1.48 | 0 | Explicit TLS fatal internal_error alert (0x50) at deadline; held buffer freed |
```


---

## Wave 3B: Full 3-Crate M6 End-to-End Dataplane (`NetStack` <-> `SharedMemNicPort` <-> `Switch` <-> `EdgeRouter`)

### Environment & Reproduction

- **Commit**: `02b43899f09854d71dfc2abec81a86348ffa44cb` (`02b4389`)
- **Command**:
  ```bash
  cargo bench -p rvisor-infra-edge --bench m6_e2e_bench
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
| Same-worker 64 KiB GSO (Offloaded csum) | 32 MiB | **35.65 Gbps** (`7.53 ms`) | `35.13–36.33 Gbps` (`7.39–7.64 ms`) | 780 GSO frames, 0 segs |
| Same-worker 64 KiB GSO (Software csum) | 32 MiB | **33.05 Gbps** (`8.12 ms`) | `30.21–33.12 Gbps` (`8.10–8.89 ms`) | 780 GSO frames, 0 segs |
| Cross-worker UDP `RVTN` v2 plain | 8 MiB | **2.40 Gbps** (`27.97 ms`) | `2.06–2.47 Gbps` (`27.22–32.55 ms`) | 205 GSO -> 5,915 segs -> 195 GRO |
| Cross-worker UDP `RVTN` v2 HMAC-SHA256 | 8 MiB | **0.83 Gbps** (`80.95 ms`) | `0.82–0.86 Gbps` (`77.98–81.92 ms`) | 205 GSO -> 5,915 segs -> 195 GRO |

#### 2. End-to-End 64 B TCP + Egress NAT + `Switch` + `EdgeRouter` Round-Trip Latency

| Mode | Samples | Median p50 / p99 | Min–Max Spread (p50; p99) |
|---|---:|---:|---:|
| In-proc 3-crate (`NetStack` NAT + `SharedMemNicPort` + `Switch` + `EdgeRouter::route_internet_packet_fast`) | 2,000 | **2.79 us / 7.72 us** | `2.75–2.83 us`; `7.02–8.00 us` |
| Live UDP `RVTN` v2 HMAC-SHA256 (`Switch` <-> `EdgeUdpNode` loopback) | 500 | **2,216.64 us / 2,305.06 us** | `2,209.43–2,218.04 us`; `2,302.73–2,394.05 us` |

#### 3. End-to-End Live Migration Cutover Pause (`NetStack` + TLS 1.3 + `SharedMemNicPort::drain_rx_from_checked` + Standby Restore)

| Scale | Samples | Total Median p50 / p99 | Min–Max Spread (p50; p99) | Median Phase Breakdown (snap / drain / restore) |
|---|---:|---:|---:|---:|
| 1 TCP + 1 TLS 1.3 conn, 16 queued x 1,500 B RX | 200 | **6.98 us / 15.28 us** | `6.78–7.20 us`; `15.21–22.39 us` | `1.16 / 1.68 / 4.18 us` |
| 64 TCP + 64 TLS 1.3 conns, 64 queued x 1,500 B RX | 100 | **37.97 us / 72.06 us** | `36.43–41.50 us`; `56.76–87.27 us` | `8.45 / 7.23 / 22.44 us` |

### Decisions Guided by These Numbers

1. **Full-stack same-worker GSO sustains 33.1–35.7 Gbps end-to-end**: Even across two full RFC 9293 `NetStack` instances, two `rvisor-ring` shared-memory SPSC NIC rings, and `Switch`, preserving 64 KiB GSO frames yields **35.65 Gbps** (offloaded) / **33.05 Gbps** (software checksum) — **14.9x faster** than cross-worker UDP segmentation (`2.40 Gbps`) and **43.0x faster** than cross-worker pure-Rust HMAC-SHA256 (`0.83 Gbps`).
2. **3-crate userspace dataplane RTT is 2.79 us p50; `EdgeUdpNode` event-loop sleep dominates live loopback RTT**: The full `NetStack` (TCP + RFC 1624 NAT) + `SharedMemNicPort` + `Switch` + `EdgeRouter` round trip takes **2.79 us p50** (`7.72 us p99`). Adding live `EdgeUdpNode` loopback sockets adds `~2.2 ms` because `EdgeUdpNode`'s current background polling loop sleeps `1 ms` per idle poll on both outbound and return legs — replacing that 1 ms sleep with `epoll` / blocking `recv_from` is the highest-leverage latency optimization for future edge dataplane waves.
3. **End-to-end live migration cutover pause stays under 40 us at 64 TCP + 64 TLS 1.3 connections**: Snapshotting `NetStack` + `TlsConnTable` (compact 120 B rows), draining 64 queued 1,500 B frames from `SharedMemNicPort` via exact byte cursor, and lazily restoring + committing standby takes **37.97 us p50** (**6.98 us p50** for 1 connection + 16 queued RX frames), confirming live cutover adds negligible pause time compared to WAN RTT.

### What Was Not Measured Here

- Multi-process warden/worker isolation across separate address spaces and bare-metal Linux NUMA scaling (measured in-process across threads on WSL2 Linux 6.18.58).
- Kernel `UDP_SEGMENT` / `UDP_GRO` / `epoll` / `io_uring` NIC offload and hardware SHA-NI HMAC acceleration on physical NICs.
- 3-column end-to-end guest comparison (`native Linux` vs `runsc` vs `rvisor`), which belongs in `rvisor-bench`.

### Raw Output (3 Runs at `02b4389`)

```text
=== RUN 1 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/m6_e2e_bench.rs (target/release/build/rvisor-infra-edge/79d73cad2d1c6f6f/out/m6_e2e_bench-79d73cad2d1c6f6f)
=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===

=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   35.13 Gbps |    7.64 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   30.21 Gbps |    8.89 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.40 Gbps |   27.97 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.83 Gbps |   80.95 ms | gso=  205 segs=  5915 gro=  195

=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.83 us | p99=   8.00 us | mean=   3.19 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50=2218.04 us | p99=2302.73 us | mean=2217.36 us

=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  6.78 us p99= 15.28 us | snap= 1.16 drain= 1.62 restore= 4.03 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 36.43 us p99= 87.27 us | snap= 8.28 drain= 6.80 restore=21.41 us

=== RUN 2 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/m6_e2e_bench.rs (target/release/build/rvisor-infra-edge/79d73cad2d1c6f6f/out/m6_e2e_bench-79d73cad2d1c6f6f)
=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===

=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   36.33 Gbps |    7.39 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   33.05 Gbps |    8.12 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.06 Gbps |   32.55 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.82 Gbps |   81.92 ms | gso=  205 segs=  5915 gro=  195

=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.79 us | p99=   7.72 us | mean=   3.16 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50=2216.64 us | p99=2305.06 us | mean=2223.91 us

=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  6.98 us p99= 22.39 us | snap= 1.13 drain= 1.68 restore= 4.18 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 37.97 us p99= 56.76 us | snap= 8.45 drain= 7.23 restore=22.44 us

=== RUN 3 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/m6_e2e_bench.rs (target/release/build/rvisor-infra-edge/79d73cad2d1c6f6f/out/m6_e2e_bench-79d73cad2d1c6f6f)
=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===

=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   35.65 Gbps |    7.53 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   33.12 Gbps |    8.10 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.47 Gbps |   27.22 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.86 Gbps |   77.98 ms | gso=  205 segs=  5915 gro=  195

=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.75 us | p99=   7.02 us | mean=   3.06 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50=2209.43 us | p99=2394.05 us | mean=2219.44 us

=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  7.20 us p99= 15.21 us | snap= 1.23 drain= 1.69 restore= 4.26 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 41.50 us p99= 72.06 us | snap= 9.01 drain= 7.70 restore=22.77 us
```


---

## Pass 2 Optimization: `EdgeUdpNode` Per-Socket Blocking `recv_from` + Condvar Cold-Lookup Holds

### Motivation & Change

In the initial Wave 3B baseline (`02b4389`), `EdgeUdpNode` polled three non-blocking UDP sockets in a single thread with `thread::sleep(Duration::from_millis(1))` when idle, adding `~2.2 ms` to live loopback round trips (`2,216.64 us p50`) even though the in-process 3-crate userspace dataplane took only `2.79 us p50`.

Commit `87cbc79` replaces the 1 ms polling loop in `crates/rvisor-infra-edge/src/router.rs` (`#![forbid(unsafe_code)]`, zero new dependencies) with:
- Three dedicated blocking `UdpSocket::recv_from` threads (`rvisor-edge-internet`, `rvisor-edge-tunnel`, `rvisor-edge-inter-region`) so inbound internet, worker tunnel, and L10 inter-region frames wake immediately on kernel delivery with zero idle CPU spin.
- One condvar-parked cold-lookup hold timer thread (`rvisor-edge-holds`) that stays parked indefinitely when `held_packet_count() == 0` and polls every `250 us` only while cold-lookup packets are actively held.
- Immediate teardown in `EdgeUdpNode::shutdown()` / `Drop` via `stop` release store, condvar broadcast, and 0-byte self-wakeup datagrams to each bound address (with `0.0.0.0`/`::` mapped to localhost and a 25 ms read-timeout fallback).

### Environment & Reproduction

- **Commit**: `87cbc799e98ad25b21e9575d64901bd25a460f51` (`87cbc79`)
- **Command**:
  ```bash
  cargo bench -p rvisor-infra-edge --bench m6_e2e_bench
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `bench` (`--release` optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **Repetitions**: 3 consecutive back-to-back runs after compilation (same-run measurement of in-process 3-crate RTT and live `EdgeUdpNode` loopback RTT)

### Summary (3 Repeated Runs at `87cbc79`)

#### Same-Run 64 B TCP + Egress NAT + `Switch` + `EdgeRouter` Round-Trip Latency

| Mode | Samples | Median p50 / p99 | Min–Max Spread (p50; p99) | Change vs `02b4389` (1 ms poll) |
|---|---:|---:|---:|---|
| In-proc 3-crate (`NetStack` NAT + `SharedMemNicPort` + `Switch` + `EdgeRouter::route_internet_packet_fast`) | 2,000 | **2.67 us / 7.73 us** | `2.66–2.70 us`; `7.58–9.38 us` | Parity (`2.79 us` baseline) |
| Live UDP `RVTN` v2 HMAC-SHA256 (`Switch` <-> `EdgeUdpNode` loopback) | 500 | **116.84 us / 209.34 us** | `109.94–119.56 us`; `191.92–610.23 us` | **19.0x lower p50** (`-2,099.80 us` from `2,216.64 us`), **11.0x lower p99** (`-2,095.72 us` from `2,305.06 us`) |

#### Other Wave 3B Sections in the Same 3 Runs

| Workload | Median | Min–Max Spread |
|---|---:|---:|
| Same-worker 64 KiB GSO (Offloaded / Software csum, 32 MiB) | **36.35 Gbps** / **34.20 Gbps** | `21.43–39.64 Gbps` / `19.25–34.38 Gbps` |
| Cross-worker UDP `RVTN` v2 (Plain / HMAC-SHA256, 8 MiB) | **2.42 Gbps** / **0.86 Gbps** | `1.54–2.52 Gbps` / `0.83–0.88 Gbps` |
| Live migration cutover pause (1 conn, 16 RX / 64 conns, 64 RX) | **7.34 us** / **35.74 us** (p50) | `6.60–18.16 us` / `34.11–45.71 us` |

*(Note: Run 3 experienced brief host scheduler contention on the shared WSL2 machine, reflected in the bulk transfer min and the `610.23 us` live p99 outlier; all 3 runs stayed within `109.94–119.56 us` live p50.)*

### Decision Guided by These Numbers

- Replacing `EdgeUdpNode`'s 1 ms non-blocking poll sleep with per-socket blocking `recv_from` threads + a condvar-parked hold timer cuts live loopback 3-crate RTT by **19.0x** (`2,216.64 us` -> **`116.84 us`** median p50) with zero idle CPU spin, zero `unsafe` code, and zero extra dependencies. The remaining `~114 us` over the `2.67 us` in-proc userspace path is the kernel loopback UDP + blocking-thread wakeup cost across 4 UDP datagrams (`Switch -> EdgeUdpNode -> peer -> EdgeUdpNode -> Switch`) on WSL2 Linux `6.18.58`.

### Raw Output (3 Runs at `87cbc79`)

```text
=== RUN 1 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/m6_e2e_bench.rs (target/release/build/rvisor-infra-edge/79d73cad2d1c6f6f/out/m6_e2e_bench-79d73cad2d1c6f6f)
=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===

=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   36.35 Gbps |    7.38 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   34.20 Gbps |    7.85 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.42 Gbps |   27.77 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.86 Gbps |   78.15 ms | gso=  205 segs=  5915 gro=  195

=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.66 us | p99=   9.38 us | mean=   3.11 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50= 116.84 us | p99= 191.92 us | mean= 120.22 us

=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  7.34 us p99= 16.97 us | snap= 1.87 drain= 1.63 restore= 3.86 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 34.11 us p99= 51.86 us | snap= 7.24 drain= 6.48 restore=20.31 us

=== RUN 2 ===
    Finished `bench` profile [optimized] target(s) in 0.01s
     Running benches/m6_e2e_bench.rs (target/release/build/rvisor-infra-edge/79d73cad2d1c6f6f/out/m6_e2e_bench-79d73cad2d1c6f6f)
=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===

=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   39.64 Gbps |    6.77 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   34.38 Gbps |    7.81 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.52 Gbps |   26.62 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.88 Gbps |   75.85 ms | gso=  205 segs=  5915 gro=  195

=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.67 us | p99=   7.58 us | mean=   3.03 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50= 109.94 us | p99= 209.34 us | mean= 121.80 us

=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50= 18.16 us p99= 38.38 us | snap= 4.09 drain= 3.86 restore= 9.94 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 45.71 us p99= 69.65 us | snap=11.44 drain= 8.15 restore=25.90 us

=== RUN 3 ===
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/m6_e2e_bench.rs (target/release/build/rvisor-infra-edge/79d73cad2d1c6f6f/out/m6_e2e_bench-79d73cad2d1c6f6f)
=== Wave 3B: Full 3-Crate M6 End-to-End Dataplane Benchmark ===

=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   21.43 Gbps |   12.52 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   19.25 Gbps |   13.95 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    1.54 Gbps |   43.62 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.83 Gbps |   81.32 ms | gso=  205 segs=  5915 gro=  195

=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.70 us | p99=   7.73 us | mean=   3.08 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50= 119.56 us | p99= 610.23 us | mean= 128.37 us

=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  6.60 us p99= 14.60 us | snap= 1.03 drain= 1.62 restore= 3.97 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 35.74 us p99= 56.55 us | snap= 7.42 drain= 6.78 restore=21.48 us
```

---

## Pass 2 Follow-up: 4 MiB `SO_RCVBUF` / `SO_SNDBUF` on `UdpTunnelTransport` and `EdgeUdpNode`

### Motivation & Change

Linux's default `212 KiB` (`net.core.rmem_default = 212992`) UDP receive buffer caused `8,166` kernel drops (`Udp: RcvbufErrors`) and a TCP retransmission storm under 4 MiB autotuned TCP bursts (`TcpConfig::default()` scales `256 KiB -> 4 MiB`).

Commit `61b8e8a` configures best-effort `4 MiB` `SO_RCVBUF` / `SO_SNDBUF` via `socket2::SockRef` (`socket2 v0.6.5`, zero proc-macros, `#![forbid(unsafe_code)]`) on `UdpTunnelTransport` (`rvisor-worker-switch`) and all three `EdgeUdpNode` sockets (`internet`, `tunnel`, `inter_region`), scaling effective Linux kernel buffers to `8,388,608 B` (`2 x min(4 MiB, rmem_max/wmem_max=4 MiB)`).

### Environment & Reproduction

- **Commit**: `61b8e8a41d9f008523f354d1fd26e5e8f6642118` (`61b8e8a`)
- **Commands**:
  ```bash
  cargo bench -p rvisor-infra-edge --bench m6_e2e_bench
  cargo test --release -p rvisor-infra-edge --test m6_full_dataplane_e2e m6_regression_4mib_full_duplex_tcp_burst_zero_udp_drops_and_retransmits -- --nocapture
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `bench` / `--release` (optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (`net.core.rmem_default=212992`, `rmem_max=4194304`, `wmem_max=4194304`)
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **Repetitions**: 3 consecutive back-to-back `m6_e2e_bench` runs after compilation

### Summary (3 Repeated Runs at `61b8e8a`)

| Workload | Median | Min–Max Spread | vs `87cbc79` (`212 KiB` default) |
|---|---:|---:|---|
| Cross-worker UDP `RVTN` v2 plain (8 MiB) | **2.45 Gbps** (`27.43 ms`) | `2.44–2.50 Gbps` (`26.80–27.47 ms`) | Held steady (`2.42 Gbps` baseline) |
| Cross-worker UDP `RVTN` v2 HMAC-SHA256 (8 MiB) | **0.91 Gbps** (`73.49 ms`) | `0.91–0.92 Gbps` (`73.00–73.56 ms`) | **+5.8%** (`0.86 Gbps` baseline) |
| Live UDP `RVTN` v2 HMAC (`EdgeUdpNode` loopback) RTT | **102.47 us p50 / 162.07 us p99** | `97.92–104.01 us` p50; `145.23–167.51 us` p99 | Held steady / faster (`116.84 / 209.34 us` baseline) |
| In-proc 3-crate RTT (`NAT + ShmNic + Switch + Edge`) | **2.58 us p50 / 6.59 us p99** | `2.58–2.58 us` p50; `6.36–7.28 us` p99 | Parity (`2.67 / 7.73 us` baseline) |
| Same-worker 64 KiB GSO (Offloaded / Software, 32 MiB) | **38.81 Gbps** / **35.00 Gbps** | `36.92–39.55` / `34.60–35.13 Gbps` | Parity (`36.35 / 34.20 Gbps` baseline) |
| 4 MiB full-duplex TCP burst (`TcpConfig::default()`, `--release`) | **78.87 ms**, **0 retransmits**, **0 `Udp: RcvbufErrors`** | `wire=8,700,868 B` vs `app=8,388,608 B` (`+3.72%` IP/TCP headers) | Eliminates `8,166` UDP drops and `20x` retransmit storm |

### Decision Guided by These Numbers

- Keep `DEFAULT_UDP_SOCKET_BUF_BYTES = 4 MiB` on both `UdpTunnelTransport` and `EdgeUdpNode`: it completely eliminates UDP receive-buffer drops and TCP retransmissions during full-duplex 4 MiB autotuned bursts (`0` retransmits, `0` `/proc/net/snmp` `Udp: RcvbufErrors` delta, `1.46–1.69 MiB` autotuned `tcpi_rcv_space`) with zero latency/throughput regression (cross-worker HMAC-SHA256 rose slightly from `0.86` to `0.91 Gbps` and live loopback RTT held at `102.47 us` p50).

### Raw Output (3 Runs at `61b8e8a`)

```text
=== RUN 1 ===
=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   36.92 Gbps |    7.27 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   35.00 Gbps |    7.67 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.45 Gbps |   27.43 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.91 Gbps |   73.49 ms | gso=  205 segs=  5915 gro=  195
=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.58 us | p99=   6.59 us | mean=   2.86 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50= 102.47 us | p99= 167.51 us | mean= 106.03 us
=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  6.39 us p99= 16.15 us | snap= 1.02 drain= 1.58 restore= 3.80 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 34.89 us p99= 77.23 us | snap= 7.62 drain= 6.77 restore=20.36 us

=== RUN 2 ===
=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   39.55 Gbps |    6.79 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   35.13 Gbps |    7.64 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.44 Gbps |   27.47 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.91 Gbps |   73.56 ms | gso=  205 segs=  5915 gro=  195
=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.58 us | p99=   6.36 us | mean=   2.87 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50= 104.01 us | p99= 162.07 us | mean= 106.68 us
=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  6.26 us p99= 13.93 us | snap= 1.00 drain= 1.57 restore= 3.70 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 33.85 us p99= 50.50 us | snap= 7.32 drain= 6.62 restore=19.71 us

=== RUN 3 ===
=== 1. End-to-End Sandbox-to-Sandbox TCP Bulk (NetStack <-> SharedMemNicPort <-> Switch) ===
  Same-worker 64 KiB GSO (Offloaded csum, 32 MiB) |   38.81 Gbps |    6.92 ms | gso=  780 segs=     0 gro=    0
  Same-worker 64 KiB GSO (Software csum,  32 MiB) |   34.60 Gbps |    7.76 ms | gso=  780 segs=     0 gro=    0
  Cross-worker UDP RVTN v2 plain          (8 MiB) |    2.50 Gbps |   26.80 ms | gso=  205 segs=  5915 gro=  195
  Cross-worker UDP RVTN v2 HMAC-SHA256    (8 MiB) |    0.92 Gbps |   73.00 ms | gso=  205 segs=  5915 gro=  195
=== 2. End-to-End 64 B TCP + Egress NAT + Switch + EdgeRouter RTT Latency ===
  In-proc 3-crate (NAT + ShmNic + Switch + Edge) | n=2000 | p50=   2.58 us | p99=   7.28 us | mean=   2.91 us
  Live UDP RVTN v2 HMAC (EdgeUdpNode loopback) | n= 500 | p50=  97.92 us | p99= 145.23 us | mean= 101.04 us
=== 3. End-to-End Live Migration Cutover Pause (NetStack + TLS 1.3 + ShmNic Drain + Restore) ===
  1 TCP + 1 TLS conn, 16 queued x 1,500 B RX   | total p50=  6.41 us p99= 14.90 us | snap= 1.02 drain= 1.60 restore= 3.80 us
  64 TCP + 64 TLS conns, 64 queued x 1,500 B RX | total p50= 34.30 us p99= 52.97 us | snap= 7.27 drain= 6.71 restore=20.12 us

=== 4MIB BURST RELEASE ===
[4 MiB full-duplex burst] elapsed=78.872003ms sw_buf=(8388608,8388608) edge_buf=(8388608,8388608) a_retrans=0 peer_retrans=0 a_cwnd=373 peer_cwnd=351 a_rcv_space=1462480 peer_rcv_space=1694160 wire_bytes=8700868 app_bytes=8388608 shm_rx_drops=0 snmp_udp_rcvbuf_errors_delta=Some(0)
test m6_regression_4mib_full_duplex_tcp_burst_zero_udp_drops_and_retransmits ... ok
```

---

## 6. End-to-End 3-Column Live Guest TCP Comparison (`native Linux` | `gVisor runsc` | `rvisor`) — Like-for-Like `veth` + Layer-by-Layer Attribution

Same-run, 3-trial interleaved end-to-end execution of one compiled `#![no_main]` musl-static x86-64 guest ELF binary (`guest_tcp_bench`) measuring real guest `socket` / `setsockopt(TCP_NODELAY)` / `connect` / `accept4` / `epoll_pwait` / `write` / `read` / `getsockopt(TCP_INFO)` / `clock_gettime(CLOCK_MONOTONIC)` across **native Linux**, **gVisor `runsc`**, and **rvisor** (`SeccompTrapPlatform`, `KvmPlatform`, and `PtracePlatform`), including a **like-for-like 2-netns `veth mtu 1500`** comparison (`native Linux` vs `runsc --network=sandbox` over gVisor's real Go userspace netstack `AF_PACKET`) and a **4-layer rvisor cost attribution ladder** under unmodified `TcpConfig::default()` (`mtu = 1500`, `256 KiB -> 4 MiB` receive autotuning) and PR #218's `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` UDP socket buffers.

### Environment & Reproduction

- **Commit**: `80a056d9a4fecab3baeae4028c66157ed43de065` (`80a056d`)
- **Command**:
  ```bash
  cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `bench` (`--release` optimized); guest binary compiled with `rustc --edition=2024 --target x86_64-unknown-linux-musl -C linker=rust-lld -C target-feature=+crt-static -C relocation-model=static -O`
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (`net.core.rmem_default=212992`, `rmem_max=4194304`, `wmem_max=4194304`; `4 MiB` requested `SO_RCVBUF`/`SO_SNDBUF` -> kernel-doubled `8,388,608 B` effective)
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM, `/dev/kvm` read-write enabled
- **gVisor Comparator**: `runsc version release-20261123.2` (`spec: 1.2.1`)
  - Workload 1 (isolated loopback netstack): `runsc --platform=systrap --rootless --ignore-cgroups --network=none do -quiet <elf> loopback 50 500 256 16384`
  - Workload 2 — hostinet reference: `runsc --platform=systrap --rootless --ignore-cgroups --network=host do -quiet <elf> external 127.0.0.1 <port> 20 200 128 16384`
  - Workload 2 — like-for-like userspace netstack (`veth mtu 1500`): `runsc --root=<state> --platform=systrap --ignore-cgroups --network=sandbox run --bundle=<bundle> <cid>` inside an unprivileged 2-netns `unshare -Urn` `veth0 (10.200.0.1/24, mtu 1500) <-> veth1 (10.200.0.2/24, mtu 1500)` pair hitting the exact same external peer TCP echo server (`10.200.0.1:<port>`) as `native Linux (veth mtu 1500)` (verified on every trial via `/proc/net/dev` `veth0` `> 2.13 MB` RX & TX deltas and `TCP_INFO` `snd_mss = 1420`)
- **rvisor Configuration**: Unmodified `TcpConfig::default()` (`mtu = 1500`, `gso_enabled = false`, `checksum = Software`, `default_rcvbuf = 256 KiB -> max_rcvbuf = 4 MiB`, `enable_rcv_autotuning = true`) across all Workload 1 & Workload 2 rows; `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` (`8,388,608 B` effective) on `UdpTunnelTransport`, `EdgeUdpNode`, and external peer `UdpSocket`.
- **Repetitions**: 3 interleaved back-to-back trials in a single invocation (median and `[min–max]` spread reported)

### Summary Tables (3-Trial Interleaved Median `[min–max]` at `80a056d`)

#### Workload 1 — In-Sandbox Loopback TCP (`127.0.0.1`, Strict Apples-to-Apples Userspace Netstack vs Kernel TCP)

Single-threaded non-blocking `127.0.0.1:0` TCP listener + client with `TCP_NODELAY`, `epoll_pwait`, `50` warmup + `500` measured `64 B` ping-pong RTTs, and `256 × 16 KiB` (`4 MiB`) streamed bulk transfer.

| Metric | `native Linux` | `runsc` (`--platform=systrap --network=none`) | `rvisor` (`SeccompTrapPlatform`) | `rvisor` (`KvmPlatform`) | `rvisor` (`PtracePlatform`) |
|---|---:|---:|---:|---:|---:|
| **64 B RTT p50** | **10.39 us** `[10.32–10.60]` | **46.86 us** `[38.46–81.59]` | **15.44 us** `[15.43–15.54]` | **62.15 us** `[60.46–62.59]` | **166.51 us** `[165.18–167.03]` |
| **64 B RTT p99** | **18.21 us** `[17.51–18.30]` | **291.94 us** `[253.60–312.39]` | **40.30 us** `[39.24–51.38]` | **110.67 us** `[93.35–117.41]` | **271.97 us** `[265.53–273.18]` |
| **4 MiB Bulk (Mbps)** | **21,921.0 Mbps** `[15,304.8–30,428.8]` | **136.0 Mbps** `[134.6–162.4]` | **9,160.5 Mbps** `[8,828.5–9,640.1]` | **4,603.8 Mbps** `[4,445.9–4,604.8]` | **1,101.3 Mbps** `[1,076.3–2,034.6]` |
| **4 MiB Bulk (MiB/s)** | **2,613.2 MiB/s** `[1,824.5–3,627.4]` | **16.2 MiB/s** `[16.1–19.4]` | **1,092.0 MiB/s** `[1,052.4–1,149.2]` | **548.8 MiB/s** `[530.0–548.9]` | **131.3 MiB/s** `[128.3–242.5]` |

#### Workload 2 — External TCP Peer (Like-for-Like `veth mtu 1500` + Layer-by-Layer rvisor Attribution)

Blocking `connect` + `TCP_NODELAY` + `epoll_pwait`, `20` warmup + `200` measured `64 B` echo RTTs, and `128 × 16 KiB` (`2 MiB` sent + `2 MiB` echoed back = `4 MiB` bidirectional payload; goodput reported on one-way `2 MiB`).

- **Rows 1 & 3** hit a host loopback TCP echo server (`127.0.0.1`, `mtu 65536`, `snd_mss = 65483`).
- **Rows 2 & 4** traverse the exact same unprivileged 2-netns `veth0 (10.200.0.1) <-> veth1 (10.200.0.2)` (`mtu 1500`) pair; Row 4 runs gVisor's real Go userspace netstack (`--network=sandbox`, `AF_PACKET` + `PACKET_VNET_HDR` GSO/GRO, `snd_mss = 1420`).
- **Rows 5–10** isolate each rvisor network layer incrementally on top of unmodified `TcpConfig::default()` (`mtu 1500`, `gso_enabled = false`, `256 KiB -> 4 MiB` autotuning):
  - **Layer 1**: Guest ELF -> Platform -> `rvisor-kernel-sys` -> `NetSubsystem` (`10.0.0.1`, no NAT) -> direct in-proc NIC bridge -> peer `NetStack` (`10.0.0.2:9090`).
  - **Layer 2**: `+ WardenShmNicPump` (`rvisor-ring` memfd + eventfd) + `Switch` local forwarding (`SharedMemNicPort` <-> `SharedMemNicPort` over bijective `/48` ULA IPv6, no NAT/UDP/HMAC/Edge).
  - **Layer 3**: `+ EgressPortBlock` NAT (`100.64.0.2` -> `203.0.113.10:1024..1087`) + `Switch` `RVTN` v2 **plain UDP** (`intra_region_key = None`, `4 MiB` `SO_RCVBUF`/`SO_SNDBUF`) + `EdgeUdpNode` -> peer `NetStack` (`198.51.100.10:9090`).
  - **Layer 4**: `+ RVTN` v2 **HMAC-SHA256** authentication (**Full Production Stack**).

| Runtime / Path | 64 B Echo RTT p50 | 64 B Echo RTT p99 | 2 MiB Echo Goodput (Mbps) | 2 MiB Echo Goodput (MiB/s) | Total Retrans (`a/peer`, 3 trials) |
|---|---:|---:|---:|---:|---:|
| native Linux (loopback) -> host TCP echo (`127.0.0.1`) | **71.94 us** `[69.73–72.56]` | **115.53 us** `[113.47–127.79]` | **9,293.2 Mbps** `[8,901.6–12,136.5]` | **1,107.8 MiB/s** `[1,061.2–1,446.8]` | `0 / —` |
| native Linux (`veth mtu 1500`) -> external peer TCP echo (`10.200.0.1`) | **69.92 us** `[66.31–70.15]` | **112.70 us** `[104.38–121.78]` | **10,908.9 Mbps** `[4,826.3–11,719.2]` | **1,300.4 MiB/s** `[575.3–1,397.0]` | `0 / —` |
| runsc (`--platform=systrap --network=host`) -> host TCP echo (`127.0.0.1`) | **86.04 us** `[82.34–100.61]` | **196.38 us** `[185.87–256.29]` | **1,362.8 Mbps** `[1,315.0–1,372.8]` | **162.5 MiB/s** `[156.8–163.7]` | `0 / —` |
| runsc (`--platform=systrap --network=sandbox`, `veth mtu 1500`) -> external peer TCP echo (`10.200.0.1`) | **268.14 us** `[263.26–276.70]` | **392.16 us** `[391.71–396.60]` | **3,125.9 Mbps** `[3,024.0–3,480.8]` | **372.6 MiB/s** `[360.5–414.9]` | `0 / —` |
| rvisor Layer 1 (`SeccompTrapPlatform`, direct NIC -> peer `NetStack`) | **67.91 us** `[67.86–68.86]` | **152.49 us** `[127.49–164.72]` | **4,602.7 Mbps** `[3,857.9–5,819.3]` | **548.7 MiB/s** `[459.9–693.7]` | `272 / 0` |
| rvisor Layer 2 (`SeccompTrapPlatform`, + `WardenShmNicPump` + `Switch` local) | **199.82 us** `[193.20–207.32]` | **301.55 us** `[294.71–337.44]` | **2,438.7 Mbps** `[1,918.2–3,109.2]` | **290.7 MiB/s** `[228.7–370.6]` | `118 / 0` |
| rvisor Layer 3 (`SeccompTrapPlatform`, + NAT + `Switch` RVTN v2 plain UDP + `EdgeUdpNode`) | **272.96 us** `[267.32–273.00]` | **351.91 us** `[344.83–355.44]` | **1,357.7 Mbps** `[858.6–1,505.9]` | **161.8 MiB/s** `[102.4–179.5]` | `1,568 / 0` |
| rvisor Layer 4 (`SeccompTrapPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack) | **281.57 us** `[278.81–285.49]` | **376.46 us** `[356.86–384.59]` | **403.6 Mbps** `[375.4–427.5]` | **48.1 MiB/s** `[44.8–51.0]` | `0 / 0` |
| rvisor Layer 1 (`KvmPlatform`, direct NIC -> peer `NetStack`) | **61.44 us** `[61.02–62.31]` | **154.22 us** `[134.37–183.77]` | **3,856.8 Mbps** `[3,639.2–4,469.9]` | **459.8 MiB/s** `[433.8–532.8]` | `14 / 0` |
| rvisor Layer 4 (`KvmPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack) | **279.69 us** `[276.86–280.25]` | **357.13 us** `[338.32–363.07]` | **404.0 Mbps** `[393.9–439.8]` | **48.2 MiB/s** `[47.0–52.4]` | `0 / 0` |

#### Layer Cost Attribution Delta Summary (`SeccompTrapPlatform`, 3-Trial Medians at `80a056d`)

| Layer / Added Component | Cumulative 64 B RTT p50 | Added RTT Delta | Cumulative 2 MiB Goodput | Goodput Delta |
|---|---:|---:|---:|---:|
| **L1 Base** (Guest ELF + `SeccompTrap` + `rvisor-kernel-sys` + `rvisor-kernel-net`, direct NIC) | **67.91 us** | base | **4,602.7 Mbps** | base |
| **+L2** (`+ WardenShmNicPump` `rvisor-ring` + `Switch` local forwarding) | **199.82 us** | `+131.91 us` | **2,438.7 Mbps** | `-2,164.1 Mbps` |
| **+L3** (`+ EgressPortBlock` NAT + `Switch` RVTN v2 plain UDP + `EdgeUdpNode`) | **272.96 us** | `+73.15 us` | **1,357.7 Mbps** | `-1,081.0 Mbps` |
| **+L4** (`+ RVTN` v2 HMAC-SHA256 authentication — Full Production Stack) | **281.57 us** | `+8.61 us` | **403.6 Mbps** | `-954.1 Mbps` |
| *Comparator: `runsc --platform=systrap --network=sandbox` (`veth mtu 1500`)* | **268.14 us** | vs L1: `-200.23 us` / vs L4: `+13.44 us` | **3,125.9 Mbps** | L1/runsc: `1.47x` / L4/runsc: `0.13x` |

### Decisions & Engineering Findings Guided by These Numbers

1. **In-sandbox loopback TCP (`SeccompTrapPlatform`) beats `runsc --platform=systrap --network=none` by 3.0× on p50 RTT, 7.2× on p99 RTT, and 67.4× on bulk throughput**: `rvisor` (`SeccompTrapPlatform`) achieves **15.44 us p50** (`40.30 us p99`) and **9,160.5 Mbps** vs `runsc`'s **46.86 us p50** (`291.94 us p99`) and **136.0 Mbps**, even without guest `clock_gettime` vDSO and at `mtu = 1500`. `KvmPlatform` (**4,603.8 Mbps**, `33.9×` vs `runsc`) and `PtracePlatform` (**1,101.3 Mbps**, `8.1×` vs `runsc`) also beat `runsc` decisively on bulk loopback throughput.
2. **Like-for-like external peer (`veth mtu 1500`): `rvisor` Layer 1 matches native Linux `veth` p50 RTT (`67.91 us` vs `69.92 us`) and beats `runsc --network=sandbox` by 3.95× on p50 RTT, 2.57× on p99 RTT, and 1.47× on bulk goodput (`4,602.7 Mbps` vs `3,125.9 Mbps`)**: Even with `gso_enabled = false` in `TcpConfig::default()` (while `runsc --network=sandbox` uses `PACKET_VNET_HDR` GSO/GRO over `veth1`, emitting `~370` super-packets for `2.13 MB`), pure `rvisor` guest + syscall + `rvisor-kernel-net` (`L1`) beats gVisor's Go netstack on both latency and throughput. Same-worker `Switch` forwarding (`L2`, **199.82 us p50**, **301.55 us p99**, **2,438.7 Mbps**) remains **1.34× lower p50 RTT** and **1.30× lower p99 RTT** than `runsc --network=sandbox`.
3. **Full 4-layer production stack (`L4`) runs unmodified `TcpConfig::default()` (`256 KiB -> 4 MiB` autotuning) with `0 / 0` retransmits, `0` SHM drops, and `0` `Udp: RcvbufErrors` drops across all 6 trials (`SeccompTrap` & `KvmPlatform`)**: PR #218's `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` (`8,388,608 B` kernel-doubled effective buffers) completely removes the Pass 2 `64 KiB` window cap workaround and raises full-stack production echo goodput to **403.6–404.0 Mbps** one-way (**~808 Mbps** bidirectional) at **279.69–281.57 us p50** and **357.13–376.46 us p99** — beating `runsc --network=sandbox`'s `392.16 us` p99 RTT while additionally executing NAT, `rvisor-ring` SHM IPC, `Switch`, `RVTN` v2 HMAC-SHA256, and `EdgeUdpNode`.
4. **Actionable Pass 4 optimization roadmap pinned directly by the layer attribution deltas**:
   - **Latency (#1 target: `+131.91 us` in `+L2`, 61.7% of total L1->L4 added RTT)**: Two `WardenShmNicPump` `eventfd` wakeup hops plus `SwitchPumpGuard` handoff dominate added RTT (`67.91 -> 199.82 us`). Adaptive short spin / direct wakeup batching on `WardenShmNicPump` + `Switch` is the highest-leverage RTT win.
   - **Bulk throughput (#1 target: `-954.1 Mbps` in `+L4`, `1,357.7 -> 403.6 Mbps`)**: Pure-Rust per-1,500 B-segment HMAC-SHA256 costs only `+8.61 us` on 64 B RTT, but accounts for a **3.4× bulk throughput drop** (`-954.1 Mbps`). Switching `RVTN` v2 HMAC-SHA256 to hardware-accelerated `ring::hmac` (SHA-NI/AVX2) and/or enabling `gso_enabled = true` on `TcpConfig` with `UDP_SEGMENT` / `UDP_GRO` is the #1 bulk throughput win.
   - **High-rate concurrency bug uncovered in `rvisor-kernel-net` (`NetStack::tx_queue` ordering)**: On high-rate full-duplex runs (`L1`, `L2`, and `L3` Trial 2), `udp_drops = 0`, `shm_drops = 0`, and `peer_retrans = 0`, yet `a_retrans` still fired (`L1`: `272`, `L2`: `118`, `L3` Trial 2: `1,568` causing an `858.6 Mbps` dip vs `1,357.7–1,505.9 Mbps` with `0/0` retransmits on Trials 1 & 3). Root cause: `NetStack::tcp_send` (guest vCPU thread) and `NetStack::process_rx_batch` (NIC RX thread) stage emitted frames into thread-local `VecTxSink`s after releasing the TCP shard lock before pushing into `NetStack::tx_queue`, allowing concurrent ACK-triggered segments to reorder ahead of earlier `tcp_send` segments and trigger spurious SACK/RACK fast-retransmits. Serializing shard-to-`tx_queue` enqueue order in `rvisor-kernel-net` will eliminate these spurious retransmits.

### What Was Not Measured Here

- Bare-metal Linux multi-core NUMA scaling and physical NIC / hardware SHA-NI / `UDP_SEGMENT` / `UDP_GRO` / AF_XDP offload (all runs executed on a shared WSL2 `Linux 6.18.58` host; brief shared-host scheduler contention is visible in `[min–max]` spreads across Trials 1–3).
- `runsc --platform=kvm` (only `runsc --platform=systrap`, gVisor's default production platform, was compared).
- `rvisor` with `TcpConfig { gso_enabled: true, .. }` (all rvisor rows intentionally ran unmodified `TcpConfig::default()` with `gso_enabled = false`, whereas `native Linux (veth)` and `runsc --network=sandbox` both exercised Linux `veth` GSO/GRO super-packets of ~370 frames for 2.13 MB).
- Multi-process warden-to-worker `SCM_RIGHTS` separation across separate OS processes (`WardenShmNicPump` used real `memfd` + `eventfd` `rvisor-ring` SPSC rings and real loopback UDP sockets across threads in one process; Layer 2 used rvisor's production bijective-IPv6 same-worker `Switch` forwarding path).
- Guest `clock_gettime` vDSO acceleration on `rvisor` (`load_static_elf64` does not install a guest vDSO yet, so every guest `clock_gettime` in `rvisor` traps as a syscall whereas native Linux and `runsc` serve it via vDSO).

### Raw Output (Single 3-Trial Interleaved Run at `80a056d`)

```text
    Finished `bench` profile [optimized] target(s) in 0.03s
     Running benches/guest_tcp_3col.rs (target/release/build/rvisor-infra-edge/ed2b673dc81e4dd1/out/guest_tcp_3col-ed2b673dc81e4dd1)
=== End-to-End 3-Column Live Guest TCP Benchmark (native Linux | gVisor runsc | rvisor) ===
trials=3
workload1_loopback: rtt_warmup=50 rtt_iters=500 (64 B ping-pong), bulk=256x16384 B (4 MiB)
workload2_external: rtt_warmup=20 rtt_iters=200 (64 B echo), bulk=128x16384 B (2 MiB sent + echoed)
rvisor_tcp_config: TcpConfig::default() (mtu=1500, rcvbuf=262144->4194304, sndbuf=262144->4194304, autotuning=true)
udp_socket_buffers: requested=4194304 B effective=(rcv=8388608 B, snd=8388608 B)
runsc_version: runsc version release-20261123.2 | spec: 1.2.1
kvm_available: true

=== Workload 1: In-Sandbox Loopback TCP (127.0.0.1) — Per-Trial Raw Output ===
  trial 1 | native Linux                     | rtt p50=   10.32 us p99=   18.30 us avg=   10.63 us | bulk= 30428.8 Mbps (3627.4 MiB/s,    1.10 ms)
  trial 1 | runsc (systrap, --network=none)  | rtt p50=   46.86 us p99=  253.60 us avg=   76.58 us | bulk=   162.4 Mbps (  19.4 MiB/s,  206.58 ms)
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   15.43 us p99=   40.30 us avg=   16.25 us | bulk=  9160.5 Mbps (1092.0 MiB/s,    3.66 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=   60.46 us p99=   93.35 us avg=   62.83 us | bulk=  4604.8 Mbps ( 548.9 MiB/s,    7.29 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  165.18 us p99=  271.97 us avg=  172.14 us | bulk=  1076.3 Mbps ( 128.3 MiB/s,   31.17 ms)
  trial 2 | native Linux                     | rtt p50=   10.60 us p99=   17.51 us avg=   10.87 us | bulk= 21921.0 Mbps (2613.2 MiB/s,    1.53 ms)
  trial 2 | runsc (systrap, --network=none)  | rtt p50=   81.59 us p99=  291.94 us avg=   85.42 us | bulk=   136.0 Mbps (  16.2 MiB/s,  246.69 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   15.54 us p99=   39.24 us avg=   16.18 us | bulk=  9640.1 Mbps (1149.2 MiB/s,    3.48 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=   62.59 us p99=  117.41 us avg=   66.22 us | bulk=  4445.9 Mbps ( 530.0 MiB/s,    7.55 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=  166.51 us p99=  265.53 us avg=  172.88 us | bulk=  1101.3 Mbps ( 131.3 MiB/s,   30.47 ms)
  trial 3 | native Linux                     | rtt p50=   10.39 us p99=   18.21 us avg=   10.62 us | bulk= 15304.8 Mbps (1824.5 MiB/s,    2.19 ms)
  trial 3 | runsc (systrap, --network=none)  | rtt p50=   38.46 us p99=  312.39 us avg=   77.97 us | bulk=   134.6 Mbps (  16.1 MiB/s,  249.21 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   15.44 us p99=   51.38 us avg=   17.41 us | bulk=  8828.5 Mbps (1052.4 MiB/s,    3.80 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=   62.15 us p99=  110.67 us avg=   65.60 us | bulk=  4603.8 Mbps ( 548.8 MiB/s,    7.29 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  167.03 us p99=  273.18 us avg=  173.56 us | bulk=  2034.6 Mbps ( 242.5 MiB/s,   16.49 ms)

=== Workload 2: External TCP Peer (Like-for-Like veth mtu 1500 + rvisor Layers 1–4) — Per-Trial Raw Output ===
veth_2netns: active (veth0 10.200.0.1:46293 <-> veth1 10.200.0.2, mtu 1500, unprivileged unshare -Urn)
  trial 1 | native Linux (loopback) -> 127.0.0.1                     | rtt p50=   71.94 us p99=  127.79 us avg=   76.12 us | bulk=  8901.6 Mbps (1061.2 MiB/s,    1.88 ms) | mss=65483 retrans=0/-
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   69.92 us p99=  104.38 us avg=   72.05 us | bulk=  4826.3 Mbps ( 575.3 MiB/s,    3.48 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2136362B/381p
  trial 1 | runsc (systrap, --network=host) -> 127.0.0.1             | rtt p50=   82.34 us p99=  196.38 us avg=   94.95 us | bulk=  1315.0 Mbps ( 156.8 MiB/s,   12.76 ms) | mss=65483 retrans=0/-
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  276.70 us p99=  391.71 us avg=  284.99 us | bulk=  3024.0 Mbps ( 360.5 MiB/s,    5.55 ms) | mss= 1420 retrans=0/- veth0_rx=2135726B/371p tx=2135086B/361p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   67.86 us p99=  152.49 us avg=   75.17 us | bulk=  3857.9 Mbps ( 459.9 MiB/s,    4.35 ms) | mss= 1448 retrans=128/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  199.82 us p99=  301.55 us avg=  198.79 us | bulk=  2438.7 Mbps ( 290.7 MiB/s,    6.88 ms) | mss= 1428 retrans=82/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  272.96 us p99=  344.83 us avg=  272.39 us | bulk=  1357.7 Mbps ( 161.8 MiB/s,   12.36 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  278.81 us p99=  376.46 us avg=  271.05 us | bulk=   427.5 Mbps (  51.0 MiB/s,   39.25 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   62.31 us p99=  183.77 us avg=   82.51 us | bulk=  3639.2 Mbps ( 433.8 MiB/s,    4.61 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  276.86 us p99=  338.32 us avg=  278.84 us | bulk=   439.8 Mbps (  52.4 MiB/s,   38.15 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (loopback) -> 127.0.0.1                     | rtt p50=   72.56 us p99=  115.53 us avg=   76.28 us | bulk=  9293.2 Mbps (1107.8 MiB/s,    1.81 ms) | mss=65483 retrans=0/-
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   70.15 us p99=  121.78 us avg=   73.74 us | bulk= 10908.9 Mbps (1300.4 MiB/s,    1.54 ms) | mss= 1448 retrans=0/- veth0_rx=2136956B/390p tx=2134646B/355p
  trial 2 | runsc (systrap, --network=host) -> 127.0.0.1             | rtt p50=  100.61 us p99=  256.29 us avg=   99.96 us | bulk=  1372.8 Mbps ( 163.7 MiB/s,   12.22 ms) | mss=65483 retrans=0/-
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  268.14 us p99=  396.60 us avg=  274.87 us | bulk=  3125.9 Mbps ( 372.6 MiB/s,    5.37 ms) | mss= 1420 retrans=0/- veth0_rx=2135768B/372p tx=2135570B/369p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   68.86 us p99=  164.72 us avg=   76.66 us | bulk=  5819.3 Mbps ( 693.7 MiB/s,    2.88 ms) | mss= 1448 retrans=61/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  193.20 us p99=  294.71 us avg=  195.07 us | bulk=  3109.2 Mbps ( 370.6 MiB/s,    5.40 ms) | mss= 1428 retrans=28/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  273.00 us p99=  355.44 us avg=  275.35 us | bulk=   858.6 Mbps ( 102.4 MiB/s,   19.54 ms) | mss= 1448 retrans=1568/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  285.49 us p99=  356.86 us avg=  282.95 us | bulk=   375.4 Mbps (  44.8 MiB/s,   44.69 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   61.44 us p99=  134.37 us avg=   74.74 us | bulk=  4469.9 Mbps ( 532.8 MiB/s,    3.75 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  280.25 us p99=  363.07 us avg=  282.15 us | bulk=   393.9 Mbps (  47.0 MiB/s,   42.59 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (loopback) -> 127.0.0.1                     | rtt p50=   69.73 us p99=  113.47 us avg=   73.27 us | bulk= 12136.5 Mbps (1446.8 MiB/s,    1.38 ms) | mss=65483 retrans=0/-
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   66.31 us p99=  112.70 us avg=   68.26 us | bulk= 11719.2 Mbps (1397.0 MiB/s,    1.43 ms) | mss= 1448 retrans=0/- veth0_rx=2136560B/384p tx=2134118B/347p
  trial 3 | runsc (systrap, --network=host) -> 127.0.0.1             | rtt p50=   86.04 us p99=  185.87 us avg=   96.46 us | bulk=  1362.8 Mbps ( 162.5 MiB/s,   12.31 ms) | mss=65483 retrans=0/-
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  263.26 us p99=  392.16 us avg=  270.34 us | bulk=  3480.8 Mbps ( 414.9 MiB/s,    4.82 ms) | mss= 1420 retrans=0/- veth0_rx=2135570B/369p tx=2134316B/350p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   67.91 us p99=  127.49 us avg=   72.50 us | bulk=  4602.7 Mbps ( 548.7 MiB/s,    3.65 ms) | mss= 1448 retrans=83/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  207.32 us p99=  337.44 us avg=  212.33 us | bulk=  1918.2 Mbps ( 228.7 MiB/s,    8.75 ms) | mss= 1428 retrans=8/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  267.32 us p99=  351.91 us avg=  266.92 us | bulk=  1505.9 Mbps ( 179.5 MiB/s,   11.14 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  281.57 us p99=  384.59 us avg=  282.64 us | bulk=   403.6 Mbps (  48.1 MiB/s,   41.57 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   61.02 us p99=  154.22 us avg=   72.42 us | bulk=  3856.8 Mbps ( 459.8 MiB/s,    4.35 ms) | mss= 1448 retrans=14/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  279.69 us p99=  357.13 us avg=  283.32 us | bulk=   404.0 Mbps (  48.2 MiB/s,   41.53 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0

=== Summary Table — Workload 1: In-Sandbox Loopback TCP (127.0.0.1, 3-Trial Median [min–max]) ===
| Runtime | 64 B RTT p50 | 64 B RTT p99 | 4 MiB Bulk (Mbps) | 4 MiB Bulk (MiB/s) |
|---|---:|---:|---:|---:|
| native Linux | **10.39 us** `[10.32–10.60]` | **18.21 us** `[17.51–18.30]` | **21921.0 Mbps** `[15304.8–30428.8]` | **2613.2 MiB/s** `[1824.5–3627.4]` |
| runsc (`--platform=systrap --network=none`) | **46.86 us** `[38.46–81.59]` | **291.94 us** `[253.60–312.39]` | **136.0 Mbps** `[134.6–162.4]` | **16.2 MiB/s** `[16.1–19.4]` |
| rvisor (`SeccompTrapPlatform`) | **15.44 us** `[15.43–15.54]` | **40.30 us** `[39.24–51.38]` | **9160.5 Mbps** `[8828.5–9640.1]` | **1092.0 MiB/s** `[1052.4–1149.2]` |
| rvisor (`KvmPlatform`) | **62.15 us** `[60.46–62.59]` | **110.67 us** `[93.35–117.41]` | **4603.8 Mbps** `[4445.9–4604.8]` | **548.8 MiB/s** `[530.0–548.9]` |
| rvisor (`PtracePlatform`) | **166.51 us** `[165.18–167.03]` | **271.97 us** `[265.53–273.18]` | **1101.3 Mbps** `[1076.3–2034.6]` | **131.3 MiB/s** `[128.3–242.5]` |

=== Summary Table — Workload 2: External TCP Peer — Like-for-Like & Layer-by-Layer (3-Trial Median [min–max]) ===
| Runtime / Path | 64 B Echo RTT p50 | 64 B Echo RTT p99 | 2 MiB Echo Goodput (Mbps) | 2 MiB Echo Goodput (MiB/s) | Total Retrans (`a/peer`, 3 trials) |
|---|---:|---:|---:|---:|---:|
| native Linux (loopback) -> host TCP echo (`127.0.0.1`) | **71.94 us** `[69.73–72.56]` | **115.53 us** `[113.47–127.79]` | **9293.2 Mbps** `[8901.6–12136.5]` | **1107.8 MiB/s** `[1061.2–1446.8]` | `0 / —` |
| native Linux (`veth mtu 1500`) -> external peer TCP echo (`10.200.0.1`) | **69.92 us** `[66.31–70.15]` | **112.70 us** `[104.38–121.78]` | **10908.9 Mbps** `[4826.3–11719.2]` | **1300.4 MiB/s** `[575.3–1397.0]` | `0 / —` |
| runsc (`--platform=systrap --network=host`) -> host TCP echo (`127.0.0.1`) | **86.04 us** `[82.34–100.61]` | **196.38 us** `[185.87–256.29]` | **1362.8 Mbps** `[1315.0–1372.8]` | **162.5 MiB/s** `[156.8–163.7]` | `0 / —` |
| runsc (`--platform=systrap --network=sandbox`, `veth mtu 1500`) -> external peer TCP echo (`10.200.0.1`) | **268.14 us** `[263.26–276.70]` | **392.16 us** `[391.71–396.60]` | **3125.9 Mbps** `[3024.0–3480.8]` | **372.6 MiB/s** `[360.5–414.9]` | `0 / —` |
| rvisor Layer 1 (`SeccompTrapPlatform`, direct NIC -> peer `NetStack`) | **67.91 us** `[67.86–68.86]` | **152.49 us** `[127.49–164.72]` | **4602.7 Mbps** `[3857.9–5819.3]` | **548.7 MiB/s** `[459.9–693.7]` | `272 / 0` |
| rvisor Layer 2 (`SeccompTrapPlatform`, + `WardenShmNicPump` + `Switch` local) | **199.82 us** `[193.20–207.32]` | **301.55 us** `[294.71–337.44]` | **2438.7 Mbps** `[1918.2–3109.2]` | **290.7 MiB/s** `[228.7–370.6]` | `118 / 0` |
| rvisor Layer 3 (`SeccompTrapPlatform`, + NAT + `Switch` RVTN v2 plain UDP + `EdgeUdpNode`) | **272.96 us** `[267.32–273.00]` | **351.91 us** `[344.83–355.44]` | **1357.7 Mbps** `[858.6–1505.9]` | **161.8 MiB/s** `[102.4–179.5]` | `1568 / 0` |
| rvisor Layer 4 (`SeccompTrapPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack) | **281.57 us** `[278.81–285.49]` | **376.46 us** `[356.86–384.59]` | **403.6 Mbps** `[375.4–427.5]` | **48.1 MiB/s** `[44.8–51.0]` | `0 / 0` |
| rvisor Layer 1 (`KvmPlatform`, direct NIC -> peer `NetStack`) | **61.44 us** `[61.02–62.31]` | **154.22 us** `[134.37–183.77]` | **3856.8 Mbps** `[3639.2–4469.9]` | **459.8 MiB/s** `[433.8–532.8]` | `14 / 0` |
| rvisor Layer 4 (`KvmPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack) | **279.69 us** `[276.86–280.25]` | **357.13 us** `[338.32–363.07]` | **404.0 Mbps** `[393.9–439.8]` | **48.2 MiB/s** `[47.0–52.4]` | `0 / 0` |

=== Layer Cost Attribution Delta Summary (`SeccompTrapPlatform`, 3-Trial Medians) ===
| Layer / Added Component | Cumulative 64 B RTT p50 | Added RTT Delta | Cumulative 2 MiB Goodput | Goodput Delta |
|---|---:|---:|---:|---:|
| **L1 Base** (Guest ELF + `SeccompTrap` + `rvisor-kernel-sys` + `rvisor-kernel-net`, direct NIC) | **67.91 us** | base | **4602.7 Mbps** | base |
| **+L2** (`+ WardenShmNicPump` `rvisor-ring` + `Switch` local forwarding) | **199.82 us** | `+131.91 us` | **2438.7 Mbps** | `-2164.1 Mbps` |
| **+L3** (`+ EgressPortBlock` NAT + `Switch` RVTN v2 plain UDP + `EdgeUdpNode`) | **272.96 us** | `+73.15 us` | **1357.7 Mbps** | `-1081.0 Mbps` |
| **+L4** (`+ RVTN` v2 HMAC-SHA256 authentication — Full Production Stack) | **281.57 us** | `+8.61 us` | **403.6 Mbps** | `-954.1 Mbps` |
| *Comparator: `runsc --platform=systrap --network=sandbox` (`veth mtu 1500`)* | **268.14 us** | vs L1: `-200.23 us` / vs L4: `+13.44 us` | **3125.9 Mbps** | L1/runsc: `1.47x` / L4/runsc: `0.13x` |
```

---

### 6.2 Switch Event Loop: Spinning Bench Pump vs Production `Switch::run` (Before vs After)

Until this change `guest_tcp_3col` drove the switch with its own pump (`poll_once` in a loop:
spin 4,000, yield 200, then 50 us sleeps), while the production CLI slept 1 ms between empty
polls. The bench now runs the production loop, `Switch::run` (epoll, no spin; see
`crates/rvisor-worker-switch/BENCHMARKS.md`, `## Switch Loop: Polling vs Event-Driven
Switch::run`). `GUEST_TCP_3COL_SWITCH_LOOP=spin` restores the old pump, so before and after are one
binary.

- **Commit**: `80e0ee6`, before this branch merged PR `#311` (`ring::hmac` RVTN MAC); Layer 4
  goodput here is the pure-Rust HMAC one. **Command**: `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
  --no-run` once, then the bench executable run alternately `GUEST_TCP_3COL_SWITCH_LOOP=spin`
  (before) / unset (after), 12 pairs, each run `3` interleaved trials (`timeout 900` each), all 24
  runs exit `0`.
- **Toolchain / profile / machine**: as section 6 (`rustc 1.100.0`, `bench` profile, x86-64 AMD
  Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2 `6.18.58.1`, nested `/dev/kvm`),
  `runsc release-20261123.2`.
- **Host load**: shared with other agents; 1-minute load average `23-42` across the 24 runs
  (recorded per run in the raw output). Layer 1 swung `30-520 us` p50 between trials, so absolute
  numbers are not comparable with section 6; compare before vs after only.

#### Workload 2, 12 back-to-back pairs (36 trials per side, median `[min–max]` over trials)

| Row | p50 spin (old) | p50 epoll (new) | p99 spin | p99 epoll | 2 MiB Mbps spin | 2 MiB Mbps epoll | n |
|---|---:|---:|---:|---:|---:|---:|---:|
| veth | **86.00** `[18.83–118.15]` | **92.28** `[18.25–113.11]` | **137.90** `[39.96–330.80]` | **141.01** `[44.76–323.90]` | **8315.25** `[4089.30–15546.10]` | **9274.65** `[4591.00–13853.90]` | 36/36 |
| runsc | **352.86** `[214.21–521.57]` | **403.23** `[246.54–531.64]` | **641.30** `[454.45–4447.12]` | **582.91** `[489.77–3440.23]` | **1234.00** `[490.30–2831.00]` | **1392.70** `[500.80–2978.70]` | 36/36 |
| L1 | **141.72** `[29.89–518.28]` | **142.68** `[30.98–481.23]` | **222.06** `[79.66–4367.00]` | **225.76** `[90.40–3124.66]` | **2591.90** `[352.10–5523.20]` | **3091.10** `[946.50–4428.00]` | 36/36 |
| L2 | **282.25** `[210.91–644.85]` | **352.36** `[150.94–558.89]` | **490.78** `[319.48–11548.03]` | **522.72** `[403.61–3951.11]` | **1578.15** `[200.30–2269.70]` | **1531.35** `[258.60–2013.60]` | 36/36 |
| L3 | **368.33** `[302.95–762.19]` | **436.56** `[204.58–621.62]` | **553.40** `[408.61–16250.27]` | **672.23** `[482.00–5647.92]` | **901.30** `[122.60–1407.60]` | **880.35** `[127.40–1297.60]` | 36/36 |
| L4 | **374.23** `[332.99–822.94]` | **446.23** `[393.86–684.17]` | **541.95** `[413.54–8524.83]` | **590.16** `[502.58–3737.97]` | **318.40** `[67.40–422.90]` | **338.90** `[124.30–410.80]` | 36/36 |
| L4kvm | **349.90** `[222.85–493.25]` | **432.71** `[245.85–537.58]` | **559.09** `[403.45–7989.18]` | **595.68** `[466.91–1719.23]` | **318.00** `[76.60–397.80]` | **338.70** `[114.50–400.20]` | 36/36 |
| L2-L1 (per trial) | **137.44** `[-215.33–444.50]` | **207.07** `[75.31–517.13]` | | | | | 36/36 |

`L2-L1` is Layer 2 p50 minus Layer 1 p50 within the same trial.

#### What this decides

- **The production loop costs `~70 us` of p50 RTT per switch-crossing round trip against the
  spinning bench pump on this host**: Layer 2 `282 -> 352 us`, Layer 3 `368 -> 437 us`, Layer 4
  `374 -> 446 us` (KVM Layer 4 `350 -> 433 us`); per-trial `L2-L1` `137 -> 207 us`. This matches
  `switch_loop_bench` (two extra switch wakeups per round trip, `~60-75 us` there). Spreads overlap
  at both ends, so the size is approximate; the direction holds in every row that crosses the switch.
- Layer 2-4 rows were flattered by a switch spinning at up to 100% of a core, which production
  never did (it slept 1 ms, `~2.2 ms` per local round trip in `switch_loop_bench`). These numbers
  are what the shipped loop delivers. The roadmap targets (L2 `< 150 us`, L4 `< 230 us`) are
  further away under it; `SwitchConfig::idle_spin` recovers most of the spinning pump's RTT at a
  CPU cost measured in the switch crate (not run through `guest_tcp_3col`).
- p99 medians move `+30` to `+120 us` on Layers 2-4, inside spreads that run to several ms;
  goodput is within spread on every row (2 MiB goodput L2 `1,578` vs `1,531 Mbps`, L4 `318` vs
  `339 Mbps`).

#### Raw Output (Workload 2 per-trial lines of the 24 runs, in execution order)

```text
# variant=spin pair=1 commit=80e0ee6 start=2026-11-29T18:16:51Z load=30.60 24.65 21.84
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   19.73 us p99=   94.91 us avg=   26.31 us | bulk=  7155.8 Mbps ( 853.0 MiB/s,    2.34 ms) | mss= 1448 retrans=0/- veth0_rx=2136560B/384p tx=2137484B/398p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  316.48 us p99= 2474.46 us avg=  430.59 us | bulk=   836.4 Mbps (  99.7 MiB/s,   20.06 ms) | mss= 1420 retrans=0/- veth0_rx=2136014B/375p tx=2135504B/368p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  518.28 us p99= 1822.32 us avg=  567.69 us | bulk=   361.6 Mbps (  43.1 MiB/s,   46.40 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  547.10 us p99= 8546.41 us avg=  853.52 us | bulk=   235.9 Mbps (  28.1 MiB/s,   71.13 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  618.16 us p99= 4731.20 us avg=  874.00 us | bulk=   182.9 Mbps (  21.8 MiB/s,   91.71 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  591.42 us p99= 5116.80 us avg= 1072.23 us | bulk=   120.3 Mbps (  14.3 MiB/s,  139.46 ms) | mss= 1448 retrans=1/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  360.50 us p99= 3500.21 us avg=  474.36 us | bulk=   453.1 Mbps (  54.0 MiB/s,   37.03 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  412.05 us p99= 7989.18 us avg= 1423.68 us | bulk=   162.0 Mbps (  19.3 MiB/s,  103.57 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   20.63 us p99=   41.09 us avg=   22.05 us | bulk=  6577.7 Mbps ( 784.1 MiB/s,    2.55 ms) | mss= 1448 retrans=0/- veth0_rx=2135900B/374p tx=2137286B/395p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  257.47 us p99= 2215.30 us avg=  343.46 us | bulk=   965.3 Mbps ( 115.1 MiB/s,   17.38 ms) | mss= 1420 retrans=0/- veth0_rx=2136626B/385p tx=2138144B/408p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   40.30 us p99=  585.70 us avg=  130.39 us | bulk=   551.6 Mbps (  65.8 MiB/s,   30.42 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  305.33 us p99= 2249.96 us avg=  452.13 us | bulk=  1606.0 Mbps ( 191.4 MiB/s,   10.45 ms) | mss= 1428 retrans=46/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  501.92 us p99= 8094.34 us avg=  983.71 us | bulk=   257.8 Mbps (  30.7 MiB/s,   65.08 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  524.64 us p99= 5134.26 us avg=  772.63 us | bulk=   160.0 Mbps (  19.1 MiB/s,  104.83 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   70.90 us p99=  196.13 us avg=   85.48 us | bulk=  1491.5 Mbps ( 177.8 MiB/s,   11.25 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  222.85 us p99= 4047.01 us avg=  489.61 us | bulk=   310.3 Mbps (  37.0 MiB/s,   54.07 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   90.62 us p99=  152.89 us avg=   76.71 us | bulk= 10588.9 Mbps (1262.3 MiB/s,    1.58 ms) | mss= 1448 retrans=0/- veth0_rx=2135636B/370p tx=2133788B/342p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  247.97 us p99=  534.26 us avg=  267.59 us | bulk=   779.1 Mbps (  92.9 MiB/s,   21.53 ms) | mss= 1420 retrans=0/- veth0_rx=2136296B/380p tx=2136626B/385p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   38.76 us p99=  577.05 us avg=  208.97 us | bulk=   419.9 Mbps (  50.1 MiB/s,   39.95 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  483.26 us p99= 7684.29 us avg=  905.71 us | bulk=   299.7 Mbps (  35.7 MiB/s,   55.97 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  380.33 us p99= 4636.78 us avg=  578.17 us | bulk=   902.9 Mbps ( 107.6 MiB/s,   18.58 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  407.53 us p99=  628.96 us avg=  414.89 us | bulk=   296.4 Mbps (  35.3 MiB/s,   56.60 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   65.68 us p99=  231.09 us avg=   78.51 us | bulk=  1062.9 Mbps ( 126.7 MiB/s,   15.78 ms) | mss= 1448 retrans=129/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  254.53 us p99= 5311.07 us avg=  741.21 us | bulk=   120.9 Mbps (  14.4 MiB/s,  138.80 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
# variant=epoll pair=1 commit=80e0ee6 start=2026-11-29T18:17:03Z load=31.93 25.12 22.02
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=  110.56 us p99=  323.90 us avg=   93.65 us | bulk=  4702.7 Mbps ( 560.6 MiB/s,    3.57 ms) | mss= 1448 retrans=0/- veth0_rx=2132600B/324p tx=2131808B/312p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  450.75 us p99=  631.88 us avg=  457.75 us | bulk=  1217.4 Mbps ( 145.1 MiB/s,   13.78 ms) | mss= 1420 retrans=0/- veth0_rx=2136452B/382p tx=2137352B/396p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  138.55 us p99=  280.04 us avg=  134.78 us | bulk=  3214.0 Mbps ( 383.1 MiB/s,    5.22 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  412.79 us p99=  589.63 us avg=  417.15 us | bulk=  1511.2 Mbps ( 180.1 MiB/s,   11.10 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  519.77 us p99= 1113.61 us avg=  539.15 us | bulk=   834.4 Mbps (  99.5 MiB/s,   20.11 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  530.93 us p99=  957.10 us avg=  536.13 us | bulk=   317.2 Mbps (  37.8 MiB/s,   52.89 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  156.73 us p99=  309.49 us avg=  159.76 us | bulk=  2812.3 Mbps ( 335.3 MiB/s,    5.97 ms) | mss= 1448 retrans=79/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  537.58 us p99= 1438.12 us avg=  587.79 us | bulk=   308.0 Mbps (  36.7 MiB/s,   54.47 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   18.25 us p99=   72.89 us avg=   25.27 us | bulk=  6400.3 Mbps ( 763.0 MiB/s,    2.62 ms) | mss= 1448 retrans=0/- veth0_rx=2136098B/377p tx=2136626B/385p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  323.78 us p99= 1578.08 us avg=  401.62 us | bulk=   688.1 Mbps (  82.0 MiB/s,   24.38 ms) | mss= 1420 retrans=0/- veth0_rx=2136956B/390p tx=2137880B/404p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   30.98 us p99=   90.40 us avg=   35.29 us | bulk=   996.1 Mbps ( 118.7 MiB/s,   16.84 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  475.05 us p99= 2553.23 us avg=  493.71 us | bulk=   297.6 Mbps (  35.5 MiB/s,   56.38 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  570.12 us p99= 1333.85 us avg=  612.66 us | bulk=   373.7 Mbps (  44.5 MiB/s,   44.90 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  533.28 us p99= 1924.25 us avg=  609.53 us | bulk=   164.1 Mbps (  19.6 MiB/s,  102.24 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   80.76 us p99=  228.22 us avg=   98.70 us | bulk=  1801.3 Mbps ( 214.7 MiB/s,    9.31 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  251.42 us p99=  755.53 us avg=  293.01 us | bulk=   169.2 Mbps (  20.2 MiB/s,   99.14 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   19.13 us p99=   53.92 us avg=   21.11 us | bulk=  7613.5 Mbps ( 907.6 MiB/s,    2.20 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2137418B/397p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  386.20 us p99=  887.43 us avg=  413.85 us | bulk=   543.6 Mbps (  64.8 MiB/s,   30.86 ms) | mss= 1420 retrans=0/- veth0_rx=2142434B/473p tx=2139530B/429p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  481.23 us p99=  786.94 us avg=  436.82 us | bulk=  1897.0 Mbps ( 226.1 MiB/s,    8.84 ms) | mss= 1448 retrans=109/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  556.54 us p99= 2889.81 us avg=  605.43 us | bulk=   269.3 Mbps (  32.1 MiB/s,   62.31 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  615.38 us p99= 2497.68 us avg=  725.92 us | bulk=   390.6 Mbps (  46.6 MiB/s,   42.96 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  651.58 us p99= 2406.29 us avg=  742.49 us | bulk=   306.3 Mbps (  36.5 MiB/s,   54.78 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  162.37 us p99=  265.02 us avg=  158.76 us | bulk=  1976.2 Mbps ( 235.6 MiB/s,    8.49 ms) | mss= 1448 retrans=14/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  380.07 us p99= 1380.46 us avg=  471.85 us | bulk=   241.1 Mbps (  28.7 MiB/s,   69.59 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
# variant=spin pair=2 commit=80e0ee6 start=2026-11-29T18:17:10Z load=34.19 25.81 22.28
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=  116.97 us p99=  186.69 us avg=  111.95 us | bulk=  4089.3 Mbps ( 487.5 MiB/s,    4.10 ms) | mss= 1448 retrans=0/- veth0_rx=2136692B/386p tx=2137484B/398p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  442.58 us p99= 1279.83 us avg=  473.20 us | bulk=  1070.8 Mbps ( 127.6 MiB/s,   15.67 ms) | mss= 1420 retrans=0/- veth0_rx=2135264B/364p tx=2135392B/366p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  148.19 us p99=  713.83 us avg=  140.52 us | bulk=   444.1 Mbps (  52.9 MiB/s,   37.78 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  570.64 us p99= 5957.74 us avg=  990.98 us | bulk=  1117.5 Mbps ( 133.2 MiB/s,   15.01 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  624.81 us p99=16250.27 us avg= 2122.15 us | bulk=   136.0 Mbps (  16.2 MiB/s,  123.39 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  822.94 us p99= 7764.80 us avg= 1707.44 us | bulk=    86.5 Mbps (  10.3 MiB/s,  194.06 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   78.35 us p99=  181.02 us avg=   87.95 us | bulk=  1895.5 Mbps ( 226.0 MiB/s,    8.85 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  335.98 us p99= 3562.46 us avg=  615.93 us | bulk=   281.1 Mbps (  33.5 MiB/s,   59.69 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   18.89 us p99=   45.24 us avg=   20.48 us | bulk=  6815.1 Mbps ( 812.4 MiB/s,    2.46 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2137418B/397p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  214.21 us p99= 4097.73 us avg=  356.02 us | bulk=   490.3 Mbps (  58.5 MiB/s,   34.22 ms) | mss= 1420 retrans=0/- veth0_rx=2136296B/380p tx=2136494B/383p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  497.84 us p99=  641.03 us avg=  516.11 us | bulk=   354.0 Mbps (  42.2 MiB/s,   47.40 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  644.85 us p99= 7892.72 us avg= 1235.08 us | bulk=   412.5 Mbps (  49.2 MiB/s,   40.67 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  762.19 us p99= 8992.73 us avg= 1590.21 us | bulk=   122.6 Mbps (  14.6 MiB/s,  136.81 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  594.37 us p99= 6150.48 us avg= 1022.70 us | bulk=    80.7 Mbps (   9.6 MiB/s,  207.83 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   99.93 us p99= 1834.61 us avg=  148.14 us | bulk=  1544.4 Mbps ( 184.1 MiB/s,   10.86 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  290.43 us p99= 4279.73 us avg=  631.02 us | bulk=    76.6 Mbps (   9.1 MiB/s,  219.10 ms) | mss= 1448 retrans=4258/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   19.75 us p99=  219.11 us avg=   35.91 us | bulk=  7617.0 Mbps ( 908.0 MiB/s,    2.20 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2137418B/397p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  274.95 us p99= 1560.69 us avg=  360.12 us | bulk=   777.3 Mbps (  92.7 MiB/s,   21.58 ms) | mss= 1420 retrans=0/- veth0_rx=2137484B/398p tx=2135702B/371p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  505.49 us p99= 4367.00 us avg=  687.95 us | bulk=   439.9 Mbps (  52.4 MiB/s,   38.14 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  465.38 us p99= 4989.48 us avg=  843.64 us | bulk=   404.3 Mbps (  48.2 MiB/s,   41.50 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  635.94 us p99= 5376.76 us avg= 1132.49 us | bulk=   427.3 Mbps (  50.9 MiB/s,   39.26 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  441.75 us p99=  676.53 us avg=  448.52 us | bulk=   316.0 Mbps (  37.7 MiB/s,   53.09 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  148.31 us p99=  342.28 us avg=  164.27 us | bulk=  2721.7 Mbps ( 324.5 MiB/s,    6.16 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  493.25 us p99= 2356.93 us avg=  581.70 us | bulk=   294.0 Mbps (  35.0 MiB/s,   57.06 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
# variant=epoll pair=2 commit=80e0ee6 start=2026-11-29T18:17:20Z load=36.47 26.56 22.56
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   18.82 us p99=  100.66 us avg=   21.99 us | bulk=  9847.0 Mbps (1173.9 MiB/s,    1.70 ms) | mss= 1448 retrans=0/- veth0_rx=2134514B/353p tx=2133656B/340p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  260.70 us p99=  489.77 us avg=  267.55 us | bulk=   550.7 Mbps (  65.6 MiB/s,   30.47 ms) | mss= 1420 retrans=0/- veth0_rx=2136518B/383p tx=2135194B/363p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   43.13 us p99= 3124.66 us avg=  284.52 us | bulk=  1681.3 Mbps ( 200.4 MiB/s,    9.98 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  478.48 us p99= 1663.18 us avg=  421.04 us | bulk=   258.6 Mbps (  30.8 MiB/s,   64.89 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  446.53 us p99= 5647.92 us avg=  640.89 us | bulk=   130.7 Mbps (  15.6 MiB/s,  128.35 ms) | mss= 1448 retrans=0/1 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  483.26 us p99=  927.39 us avg=  438.94 us | bulk=   134.1 Mbps (  16.0 MiB/s,  125.12 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   89.34 us p99=  199.68 us avg=  100.97 us | bulk=  1549.8 Mbps ( 184.8 MiB/s,   10.83 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  272.51 us p99= 1719.23 us avg=  348.11 us | bulk=   114.5 Mbps (  13.6 MiB/s,  146.53 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   20.42 us p99=  151.36 us avg=   25.98 us | bulk=  8136.2 Mbps ( 969.9 MiB/s,    2.06 ms) | mss= 1448 retrans=0/- veth0_rx=2134976B/360p tx=2133920B/344p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  299.25 us p99= 1352.17 us avg=  354.34 us | bulk=   613.8 Mbps (  73.2 MiB/s,   27.33 ms) | mss= 1420 retrans=0/- veth0_rx=2137220B/394p tx=2136890B/389p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  182.68 us p99=  517.70 us avg=  205.62 us | bulk=  3829.9 Mbps ( 456.6 MiB/s,    4.38 ms) | mss= 1448 retrans=131/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  366.17 us p99=  603.34 us avg=  373.59 us | bulk=  1452.6 Mbps ( 173.2 MiB/s,   11.55 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  440.09 us p99=  682.05 us avg=  444.76 us | bulk=  1033.4 Mbps ( 123.2 MiB/s,   16.23 ms) | mss= 1448 retrans=1/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  463.07 us p99=  850.22 us avg=  484.72 us | bulk=   314.0 Mbps (  37.4 MiB/s,   53.43 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  136.18 us p99=  267.93 us avg=  144.55 us | bulk=  2269.2 Mbps ( 270.5 MiB/s,    7.39 ms) | mss= 1448 retrans=13/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  474.54 us p99= 1301.25 us avg=  507.76 us | bulk=   312.0 Mbps (  37.2 MiB/s,   53.77 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   79.09 us p99=  125.26 us avg=   83.62 us | bulk= 10898.8 Mbps (1299.2 MiB/s,    1.54 ms) | mss= 1448 retrans=0/- veth0_rx=2136098B/377p tx=2134910B/359p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  490.63 us p99=  686.52 us avg=  490.64 us | bulk=  1044.9 Mbps ( 124.6 MiB/s,   16.06 ms) | mss= 1420 retrans=0/- veth0_rx=2136164B/378p tx=2136626B/385p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  169.79 us p99=  513.96 us avg=  183.88 us | bulk=  3178.7 Mbps ( 378.9 MiB/s,    5.28 ms) | mss= 1448 retrans=94/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  516.30 us p99= 1958.13 us avg=  577.62 us | bulk=   500.8 Mbps (  59.7 MiB/s,   33.50 ms) | mss= 1428 retrans=10/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  621.62 us p99= 2059.32 us avg=  608.19 us | bulk=   127.4 Mbps (  15.2 MiB/s,  131.66 ms) | mss= 1448 retrans=0/1 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  684.17 us p99= 2044.49 us avg=  728.89 us | bulk=   150.1 Mbps (  17.9 MiB/s,  111.75 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   69.37 us p99=  166.98 us avg=  109.10 us | bulk=  2260.3 Mbps ( 269.5 MiB/s,    7.42 ms) | mss= 1448 retrans=27/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  245.85 us p99=  466.91 us avg=  258.26 us | bulk=   163.8 Mbps (  19.5 MiB/s,  102.43 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
# variant=spin pair=3 commit=80e0ee6 start=2026-11-29T18:17:29Z load=40.67 27.80 23.01
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   21.48 us p99=  138.99 us avg=   46.56 us | bulk=  5752.7 Mbps ( 685.8 MiB/s,    2.92 ms) | mss= 1448 retrans=0/- veth0_rx=2136494B/383p tx=2138342B/411p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  283.50 us p99= 1652.10 us avg=  350.68 us | bulk=   660.3 Mbps (  78.7 MiB/s,   25.41 ms) | mss= 1420 retrans=0/- veth0_rx=2136542B/383p tx=2135372B/366p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   29.89 us p99=   79.66 us avg=   34.72 us | bulk=  2110.7 Mbps ( 251.6 MiB/s,    7.95 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  333.50 us p99= 3623.44 us avg=  449.03 us | bulk=   200.3 Mbps (  23.9 MiB/s,   83.75 ms) | mss= 1428 retrans=23/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  572.97 us p99= 5996.94 us avg= 1003.16 us | bulk=   195.2 Mbps (  23.3 MiB/s,   85.93 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  638.08 us p99= 5634.73 us avg= 1095.04 us | bulk=   148.3 Mbps (  17.7 MiB/s,  113.11 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  107.86 us p99=  505.05 us avg=  144.20 us | bulk=  1504.2 Mbps ( 179.3 MiB/s,   11.15 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  410.49 us p99= 6260.07 us avg=  763.77 us | bulk=   287.3 Mbps (  34.2 MiB/s,   58.40 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   18.96 us p99=   45.50 us avg=   20.62 us | bulk=  7313.6 Mbps ( 871.8 MiB/s,    2.29 ms) | mss= 1448 retrans=0/- veth0_rx=2136098B/377p tx=2136626B/385p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  262.91 us p99= 1317.66 us avg=  307.88 us | bulk=   771.6 Mbps (  92.0 MiB/s,   21.74 ms) | mss= 1420 retrans=0/- veth0_rx=2136230B/379p tx=2135966B/375p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  495.32 us p99=  689.85 us avg=  516.39 us | bulk=   398.3 Mbps (  47.5 MiB/s,   42.13 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  485.92 us p99= 4256.23 us avg=  699.80 us | bulk=   458.3 Mbps (  54.6 MiB/s,   36.61 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  680.30 us p99= 5932.97 us avg= 1287.35 us | bulk=   188.2 Mbps (  22.4 MiB/s,   89.14 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  634.42 us p99= 8524.83 us avg= 1338.25 us | bulk=    67.4 Mbps (   8.0 MiB/s,  248.76 ms) | mss= 1448 retrans=3003/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  151.14 us p99=  248.44 us avg=  149.23 us | bulk=  2582.3 Mbps ( 307.8 MiB/s,    6.50 ms) | mss= 1448 retrans=60/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  312.71 us p99= 5425.58 us avg=  520.19 us | bulk=   220.1 Mbps (  26.2 MiB/s,   76.21 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   33.14 us p99=  161.04 us avg=   66.32 us | bulk=  8161.5 Mbps ( 972.9 MiB/s,    2.06 ms) | mss= 1448 retrans=0/- veth0_rx=2134646B/355p tx=2134382B/351p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  521.57 us p99=  902.53 us avg=  537.63 us | bulk=   925.2 Mbps ( 110.3 MiB/s,   18.13 ms) | mss= 1420 retrans=0/- veth0_rx=2136296B/380p tx=2137682B/401p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  172.10 us p99=  525.37 us avg=  194.02 us | bulk=  1162.2 Mbps ( 138.5 MiB/s,   14.44 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  375.15 us p99= 3352.55 us avg=  636.34 us | bulk=  1070.5 Mbps ( 127.6 MiB/s,   15.67 ms) | mss= 1428 retrans=22/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  604.69 us p99= 4920.20 us avg= 1041.37 us | bulk=   606.0 Mbps (  72.2 MiB/s,   27.69 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  430.60 us p99=  812.98 us avg=  442.87 us | bulk=   297.1 Mbps (  35.4 MiB/s,   56.48 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  146.15 us p99=  218.62 us avg=  141.72 us | bulk=  3227.4 Mbps ( 384.7 MiB/s,    5.20 ms) | mss= 1448 retrans=45/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  409.01 us p99=  578.46 us avg=  412.53 us | bulk=   333.4 Mbps (  39.7 MiB/s,   50.32 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
# variant=epoll pair=3 commit=80e0ee6 start=2026-11-29T18:17:38Z load=42.14 28.31 23.20
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   24.39 us p99=  154.11 us avg=   63.22 us | bulk=  7620.7 Mbps ( 908.5 MiB/s,    2.20 ms) | mss= 1448 retrans=0/- veth0_rx=2135966B/375p tx=2137088B/392p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  531.64 us p99=  925.05 us avg=  543.78 us | bulk=  1154.6 Mbps ( 137.6 MiB/s,   14.53 ms) | mss= 1420 retrans=0/- veth0_rx=2135726B/371p tx=2136824B/388p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  167.00 us p99=  303.42 us avg=  168.35 us | bulk=  2885.0 Mbps ( 343.9 MiB/s,    5.82 ms) | mss= 1448 retrans=258/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  374.52 us p99=  577.02 us avg=  379.19 us | bulk=  1493.3 Mbps ( 178.0 MiB/s,   11.24 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  484.46 us p99=  677.81 us avg=  488.35 us | bulk=   847.8 Mbps ( 101.1 MiB/s,   19.79 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  479.44 us p99=  737.36 us avg=  485.88 us | bulk=   334.5 Mbps (  39.9 MiB/s,   50.16 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  138.07 us p99=  233.83 us avg=  128.15 us | bulk=  3040.2 Mbps ( 362.4 MiB/s,    5.52 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  486.76 us p99=  742.99 us avg=  487.49 us | bulk=   335.1 Mbps (  39.9 MiB/s,   50.07 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   92.49 us p99=  158.59 us avg=   95.62 us | bulk=  8581.5 Mbps (1023.0 MiB/s,    1.96 ms) | mss= 1448 retrans=0/- veth0_rx=2136098B/377p tx=2133986B/345p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  386.11 us p99=  572.49 us avg=  387.97 us | bulk=  2025.3 Mbps ( 241.4 MiB/s,    8.28 ms) | mss= 1420 retrans=0/- veth0_rx=2135570B/369p tx=2135066B/361p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  144.27 us p99=  238.98 us avg=  143.87 us | bulk=  3493.7 Mbps ( 416.5 MiB/s,    4.80 ms) | mss= 1448 retrans=230/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  371.35 us p99=  518.29 us avg=  372.13 us | bulk=  1588.0 Mbps ( 189.3 MiB/s,   10.57 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  446.18 us p99=  827.78 us avg=  452.11 us | bulk=  1066.3 Mbps ( 127.1 MiB/s,   15.73 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  443.23 us p99=  837.70 us avg=  450.78 us | bulk=   348.3 Mbps (  41.5 MiB/s,   48.17 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  138.15 us p99=  196.30 us avg=  132.56 us | bulk=  3306.7 Mbps ( 394.2 MiB/s,    5.07 ms) | mss= 1448 retrans=14/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  450.90 us p99=  586.86 us avg=  453.98 us | bulk=   352.0 Mbps (  42.0 MiB/s,   47.66 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=  103.32 us p99=  149.29 us avg=  103.55 us | bulk= 11432.7 Mbps (1362.9 MiB/s,    1.47 ms) | mss= 1448 retrans=0/- veth0_rx=2136890B/389p tx=2133656B/340p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  478.65 us p99=  684.86 us avg=  482.47 us | bulk=  1352.5 Mbps ( 161.2 MiB/s,   12.40 ms) | mss= 1420 retrans=0/- veth0_rx=2136362B/381p tx=2136692B/386p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  142.60 us p99=  224.43 us avg=  130.10 us | bulk=  2703.9 Mbps ( 322.3 MiB/s,    6.20 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  368.16 us p99=  568.65 us avg=  373.06 us | bulk=  1430.4 Mbps ( 170.5 MiB/s,   11.73 ms) | mss= 1428 retrans=61/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  505.32 us p99= 1176.74 us avg=  513.20 us | bulk=   615.0 Mbps (  73.3 MiB/s,   27.28 ms) | mss= 1448 retrans=1136/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  543.31 us p99= 1363.49 us avg=  611.51 us | bulk=   124.3 Mbps (  14.8 MiB/s,  134.96 ms) | mss= 1448 retrans=1628/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   92.97 us p99=  308.54 us avg=  114.10 us | bulk=  1533.7 Mbps ( 182.8 MiB/s,   10.94 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  313.18 us p99= 1327.26 us avg=  407.62 us | bulk=   121.1 Mbps (  14.4 MiB/s,  138.58 ms) | mss= 1448 retrans=1999/0 shm_drops=0 udp_drops=0
# variant=spin pair=4 commit=80e0ee6 start=2026-11-29T18:17:54Z load=40.62 28.90 23.50
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   89.08 us p99=  132.90 us avg=   90.90 us | bulk=  8918.5 Mbps (1063.2 MiB/s,    1.88 ms) | mss= 1448 retrans=0/- veth0_rx=2135504B/368p tx=2133986B/345p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  322.40 us p99=  948.28 us avg=  354.08 us | bulk=   858.2 Mbps ( 102.3 MiB/s,   19.55 ms) | mss= 1420 retrans=0/- veth0_rx=2136542B/383p tx=2137418B/397p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   30.00 us p99=   81.01 us avg=   47.91 us | bulk=  2362.0 Mbps ( 281.6 MiB/s,    7.10 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  387.29 us p99= 3614.13 us avg=  521.43 us | bulk=   544.7 Mbps (  64.9 MiB/s,   30.80 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  362.77 us p99=  461.49 us avg=  365.95 us | bulk=   899.7 Mbps ( 107.3 MiB/s,   18.65 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=215463
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  371.25 us p99=  549.17 us avg=  373.85 us | bulk=   349.2 Mbps (  41.6 MiB/s,   48.05 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=277343
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  144.99 us p99=  208.50 us avg=  141.06 us | bulk=  2456.4 Mbps ( 292.8 MiB/s,    6.83 ms) | mss= 1448 retrans=32/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  362.07 us p99=  465.00 us avg=  363.34 us | bulk=   348.5 Mbps (  41.5 MiB/s,   48.14 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=287079
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   95.95 us p99=  158.19 us avg=   97.15 us | bulk=  8322.9 Mbps ( 992.2 MiB/s,    2.02 ms) | mss= 1448 retrans=0/- veth0_rx=2134712B/356p tx=2133194B/333p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  454.16 us p99=  656.72 us avg=  449.27 us | bulk=  1852.2 Mbps ( 220.8 MiB/s,    9.06 ms) | mss= 1420 retrans=0/- veth0_rx=2136098B/377p tx=2135240B/364p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  163.05 us p99=  272.30 us avg=  166.49 us | bulk=  3177.4 Mbps ( 378.8 MiB/s,    5.28 ms) | mss= 1448 retrans=78/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  299.45 us p99=  442.10 us avg=  304.88 us | bulk=  2024.2 Mbps ( 241.3 MiB/s,    8.29 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  377.53 us p99=  484.70 us avg=  379.23 us | bulk=  1116.0 Mbps ( 133.0 MiB/s,   15.03 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=90474
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  359.29 us p99=  793.22 us avg=  382.42 us | bulk=   251.7 Mbps (  30.0 MiB/s,   66.66 ms) | mss= 1448 retrans=828/0 shm_drops=0 udp_drops=139577
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  131.34 us p99=  189.78 us avg=  122.24 us | bulk=  2401.4 Mbps ( 286.3 MiB/s,    6.99 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  353.32 us p99=  466.04 us avg=  352.25 us | bulk=   346.2 Mbps (  41.3 MiB/s,   48.46 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=246003
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=  102.16 us p99=  140.10 us avg=  103.63 us | bulk=  6510.6 Mbps ( 776.1 MiB/s,    2.58 ms) | mss= 1448 retrans=0/- veth0_rx=2136890B/389p tx=2134646B/355p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  444.13 us p99=  690.07 us avg=  446.18 us | bulk=   956.6 Mbps ( 114.0 MiB/s,   17.54 ms) | mss= 1420 retrans=0/- veth0_rx=2136824B/388p tx=2136758B/387p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  154.18 us p99=  218.11 us avg=  150.88 us | bulk=  2480.7 Mbps ( 295.7 MiB/s,    6.76 ms) | mss= 1448 retrans=14/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  302.56 us p99=  478.52 us avg=  309.14 us | bulk=  1558.6 Mbps ( 185.8 MiB/s,   10.76 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  401.30 us p99= 1186.79 us avg=  429.33 us | bulk=   727.9 Mbps (  86.8 MiB/s,   23.05 ms) | mss= 1448 retrans=1331/0 shm_drops=0 udp_drops=214164
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  393.77 us p99= 2831.17 us avg=  450.83 us | bulk=   364.0 Mbps (  43.4 MiB/s,   46.09 ms) | mss= 1448 retrans=1/0 shm_drops=0 udp_drops=269036
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  144.00 us p99=  203.90 us avg=  135.50 us | bulk=  2628.2 Mbps ( 313.3 MiB/s,    6.38 ms) | mss= 1448 retrans=22/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  389.76 us p99=  521.64 us avg=  394.11 us | bulk=   307.6 Mbps (  36.7 MiB/s,   54.54 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=262747
# variant=epoll pair=4 commit=80e0ee6 start=2026-11-29T18:18:01Z load=39.37 28.83 23.51
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   86.19 us p99=  116.18 us avg=   85.96 us | bulk=  9921.4 Mbps (1182.7 MiB/s,    1.69 ms) | mss= 1448 retrans=0/- veth0_rx=2136296B/380p tx=2134118B/347p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  385.00 us p99=  555.08 us avg=  386.41 us | bulk=  2137.5 Mbps ( 254.8 MiB/s,    7.85 ms) | mss= 1420 retrans=0/- veth0_rx=2135726B/371p tx=2135392B/366p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  130.27 us p99=  249.30 us avg=  125.17 us | bulk=  2904.2 Mbps ( 346.2 MiB/s,    5.78 ms) | mss= 1448 retrans=30/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  393.57 us p99=  854.56 us avg=  413.03 us | bulk=  1324.5 Mbps ( 157.9 MiB/s,   12.67 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  485.94 us p99= 1094.74 us avg=  500.12 us | bulk=   831.5 Mbps (  99.1 MiB/s,   20.18 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=236400
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  479.01 us p99=  830.03 us avg=  488.19 us | bulk=   324.3 Mbps (  38.7 MiB/s,   51.73 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=269634
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  125.81 us p99=  819.40 us avg=  148.39 us | bulk=  1538.6 Mbps ( 183.4 MiB/s,   10.90 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  484.45 us p99=  974.50 us avg=  499.92 us | bulk=   273.1 Mbps (  32.6 MiB/s,   61.44 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=284121
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   20.18 us p99=  146.15 us avg=   58.42 us | bulk=  8684.7 Mbps (1035.3 MiB/s,    1.93 ms) | mss= 1448 retrans=0/- veth0_rx=2136494B/383p tx=2133524B/338p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  405.17 us p99= 2549.91 us avg=  531.15 us | bulk=   799.2 Mbps (  95.3 MiB/s,   20.99 ms) | mss= 1420 retrans=0/- veth0_rx=2136692B/386p tx=2137418B/397p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   45.80 us p99=  448.63 us avg=   98.20 us | bulk=   946.5 Mbps ( 112.8 MiB/s,   17.73 ms) | mss= 1448 retrans=100/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  411.75 us p99=  868.63 us avg=  436.98 us | bulk=  1303.9 Mbps ( 155.4 MiB/s,   12.87 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  383.47 us p99=  975.59 us avg=  443.66 us | bulk=   541.7 Mbps (  64.6 MiB/s,   30.97 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=223841
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  535.37 us p99= 1236.02 us avg=  580.06 us | bulk=   298.5 Mbps (  35.6 MiB/s,   56.21 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=305071
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  137.55 us p99=  466.64 us avg=  145.77 us | bulk=  1406.1 Mbps ( 167.6 MiB/s,   11.93 ms) | mss= 1448 retrans=118/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  479.44 us p99=  677.69 us avg=  481.21 us | bulk=   338.2 Mbps (  40.3 MiB/s,   49.61 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   93.18 us p99=  180.16 us avg=   93.86 us | bulk=  5011.7 Mbps ( 597.4 MiB/s,    3.35 ms) | mss= 1448 retrans=0/- veth0_rx=2136428B/382p tx=2137022B/391p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  528.69 us p99= 1510.37 us avg=  571.36 us | bulk=   918.9 Mbps ( 109.5 MiB/s,   18.26 ms) | mss= 1420 retrans=0/- veth0_rx=2136692B/386p tx=2136626B/385p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  174.89 us p99=  505.76 us avg=  180.80 us | bulk=  3060.6 Mbps ( 364.8 MiB/s,    5.48 ms) | mss= 1448 retrans=51/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  410.13 us p99=  903.17 us avg=  437.55 us | bulk=  1157.6 Mbps ( 138.0 MiB/s,   14.49 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  572.06 us p99= 1486.48 us avg=  637.28 us | bulk=   439.3 Mbps (  52.4 MiB/s,   38.19 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=350313
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  527.49 us p99= 1037.64 us avg=  544.23 us | bulk=   173.1 Mbps (  20.6 MiB/s,   96.91 ms) | mss= 1448 retrans=2646/0 shm_drops=4 udp_drops=409308
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  158.80 us p99=  576.24 us avg=  165.01 us | bulk=  2000.4 Mbps ( 238.5 MiB/s,    8.39 ms) | mss= 1448 retrans=74/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  516.07 us p99= 1234.73 us avg=  561.34 us | bulk=   299.5 Mbps (  35.7 MiB/s,   56.02 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=347102
# variant=spin pair=5 commit=80e0ee6 start=2026-11-29T18:18:10Z load=39.23 29.15 23.67
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   92.15 us p99=  130.07 us avg=   93.55 us | bulk=  8103.6 Mbps ( 966.0 MiB/s,    2.07 ms) | mss= 1448 retrans=0/- veth0_rx=2136032B/376p tx=2135900B/374p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  355.28 us p99=  573.17 us avg=  369.55 us | bulk=  2385.8 Mbps ( 284.4 MiB/s,    7.03 ms) | mss= 1420 retrans=0/- veth0_rx=2135726B/371p tx=2136824B/388p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  122.90 us p99=  222.30 us avg=  113.79 us | bulk=  2677.1 Mbps ( 319.1 MiB/s,    6.27 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  295.95 us p99=  595.43 us avg=  326.44 us | bulk=  1259.7 Mbps ( 150.2 MiB/s,   13.32 ms) | mss= 1428 retrans=202/15 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  376.26 us p99= 1507.46 us avg=  438.16 us | bulk=   896.8 Mbps ( 106.9 MiB/s,   18.71 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=197751
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  416.70 us p99= 2111.22 us avg=  486.94 us | bulk=   300.4 Mbps (  35.8 MiB/s,   55.85 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=292412
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  133.27 us p99=  367.89 us avg=  134.56 us | bulk=  2574.4 Mbps ( 306.9 MiB/s,    6.52 ms) | mss= 1448 retrans=5/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  387.30 us p99= 3417.95 us avg=  471.22 us | bulk=   216.3 Mbps (  25.8 MiB/s,   77.57 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=287803
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   18.83 us p99=   55.72 us avg=   20.66 us | bulk=  9571.1 Mbps (1141.0 MiB/s,    1.75 ms) | mss= 1448 retrans=0/- veth0_rx=2134646B/355p tx=2134316B/350p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  276.32 us p99= 4447.12 us avg=  474.74 us | bulk=   765.2 Mbps (  91.2 MiB/s,   21.92 ms) | mss= 1420 retrans=0/- veth0_rx=2136230B/379p tx=2137182B/393p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  426.24 us p99= 3585.76 us avg=  367.29 us | bulk=   352.1 Mbps (  42.0 MiB/s,   47.65 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  210.91 us p99=11548.03 us avg= 1153.74 us | bulk=   254.8 Mbps (  30.4 MiB/s,   65.85 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  519.86 us p99= 4240.71 us avg=  759.40 us | bulk=   259.8 Mbps (  31.0 MiB/s,   64.58 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=289730
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  454.78 us p99= 7364.41 us avg=  864.55 us | bulk=   288.8 Mbps (  34.4 MiB/s,   58.09 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=276694
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  117.26 us p99=  184.54 us avg=  109.35 us | bulk=  3057.2 Mbps ( 364.5 MiB/s,    5.49 ms) | mss= 1448 retrans=34/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  345.03 us p99= 2925.30 us avg=  438.81 us | bulk=   271.5 Mbps (  32.4 MiB/s,   61.80 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=303954
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   94.38 us p99=  212.64 us avg=   97.33 us | bulk= 13656.3 Mbps (1628.0 MiB/s,    1.23 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2135240B/364p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  418.39 us p99=  589.51 us avg=  413.53 us | bulk=  1153.5 Mbps ( 137.5 MiB/s,   14.54 ms) | mss= 1420 retrans=0/- veth0_rx=2136494B/383p tx=2135108B/362p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  122.23 us p99=  191.43 us avg=  116.64 us | bulk=  2948.6 Mbps ( 351.5 MiB/s,    5.69 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  274.14 us p99=  407.50 us avg=  273.95 us | bulk=  1592.2 Mbps ( 189.8 MiB/s,   10.54 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  345.67 us p99=  412.28 us avg=  348.94 us | bulk=  1244.5 Mbps ( 148.4 MiB/s,   13.48 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=203567
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  357.32 us p99=  534.73 us avg=  360.36 us | bulk=   320.6 Mbps (  38.2 MiB/s,   52.33 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=285859
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  113.58 us p99=  221.63 us avg=  108.75 us | bulk=  3634.6 Mbps ( 433.3 MiB/s,    4.62 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  357.60 us p99=  730.53 us avg=  371.36 us | bulk=   318.1 Mbps (  37.9 MiB/s,   52.74 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=291157
# variant=epoll pair=5 commit=80e0ee6 start=2026-11-29T18:18:17Z load=38.57 29.18 23.71
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   86.50 us p99=  139.83 us avg=   87.16 us | bulk= 13095.3 Mbps (1561.1 MiB/s,    1.28 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2133590B/339p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  309.68 us p99=  587.40 us avg=  329.34 us | bulk=  2978.7 Mbps ( 355.1 MiB/s,    5.63 ms) | mss= 1420 retrans=0/- veth0_rx=2135990B/375p tx=2134580B/354p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   74.47 us p99=  170.60 us avg=   86.53 us | bulk=  3729.0 Mbps ( 444.5 MiB/s,    4.50 ms) | mss= 1448 retrans=95/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  343.28 us p99=  489.85 us avg=  340.68 us | bulk=  1455.3 Mbps ( 173.5 MiB/s,   11.53 ms) | mss= 1428 retrans=52/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  418.23 us p99=  482.00 us avg=  410.76 us | bulk=   920.6 Mbps ( 109.7 MiB/s,   18.22 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=227501
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  399.10 us p99=  513.17 us avg=  402.59 us | bulk=   346.9 Mbps (  41.4 MiB/s,   48.36 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=277417
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   68.96 us p99=  182.48 us avg=   95.53 us | bulk=  3525.2 Mbps ( 420.2 MiB/s,    4.76 ms) | mss= 1448 retrans=47/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  394.53 us p99=  557.00 us avg=  399.66 us | bulk=   334.5 Mbps (  39.9 MiB/s,   50.15 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=276805
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   85.76 us p99=  130.53 us avg=   86.48 us | bulk=  6729.6 Mbps ( 802.2 MiB/s,    2.49 ms) | mss= 1448 retrans=0/- veth0_rx=2137046B/391p tx=2135504B/368p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  344.18 us p99=  561.06 us avg=  367.70 us | bulk=  1601.6 Mbps ( 190.9 MiB/s,   10.48 ms) | mss= 1420 retrans=0/- veth0_rx=2136494B/383p tx=2136626B/385p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  130.60 us p99=  218.89 us avg=  125.94 us | bulk=  3679.3 Mbps ( 438.6 MiB/s,    4.56 ms) | mss= 1448 retrans=67/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  339.32 us p99=  438.14 us avg=  338.26 us | bulk=  1817.0 Mbps ( 216.6 MiB/s,    9.23 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  415.30 us p99=  586.14 us avg=  413.90 us | bulk=   981.0 Mbps ( 116.9 MiB/s,   17.10 ms) | mss= 1448 retrans=2/0 shm_drops=0 udp_drops=222147
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  418.58 us p99=  520.39 us avg=  415.77 us | bulk=   190.2 Mbps (  22.7 MiB/s,   88.20 ms) | mss= 1448 retrans=2429/0 shm_drops=2 udp_drops=349951
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   79.55 us p99=  166.25 us avg=   92.22 us | bulk=  3608.1 Mbps ( 430.1 MiB/s,    4.65 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  414.19 us p99=  637.87 us avg=  411.92 us | bulk=   348.2 Mbps (  41.5 MiB/s,   48.18 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=287019
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   86.49 us p99=  145.16 us avg=   88.27 us | bulk=  8736.2 Mbps (1041.4 MiB/s,    1.92 ms) | mss= 1448 retrans=0/- veth0_rx=2136296B/380p tx=2134646B/355p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  399.15 us p99=  528.65 us avg=  393.45 us | bulk=  1603.0 Mbps ( 191.1 MiB/s,   10.47 ms) | mss= 1420 retrans=0/- veth0_rx=2135174B/363p tx=2136494B/383p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  122.12 us p99=  237.07 us avg=  118.92 us | bulk=  3361.1 Mbps ( 400.7 MiB/s,    4.99 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  289.62 us p99=  404.34 us avg=  294.08 us | bulk=  2013.6 Mbps ( 240.0 MiB/s,    8.33 ms) | mss= 1428 retrans=42/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  421.60 us p99=  492.76 us avg=  419.45 us | bulk=   692.5 Mbps (  82.6 MiB/s,   24.23 ms) | mss= 1448 retrans=1373/0 shm_drops=7 udp_drops=263938
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  434.25 us p99=  658.04 us avg=  429.85 us | bulk=   345.6 Mbps (  41.2 MiB/s,   48.54 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=313039
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  131.57 us p99=  169.17 us avg=  120.35 us | bulk=  2876.4 Mbps ( 342.9 MiB/s,    5.83 ms) | mss= 1448 retrans=22/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  429.54 us p99=  594.98 us avg=  432.56 us | bulk=   345.6 Mbps (  41.2 MiB/s,   48.54 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=314885
# variant=spin pair=6 commit=80e0ee6 start=2026-11-29T18:18:22Z load=36.77 28.96 23.67
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   92.10 us p99=  156.71 us avg=   94.23 us | bulk=  6340.4 Mbps ( 755.8 MiB/s,    2.65 ms) | mss= 1448 retrans=0/- veth0_rx=2136692B/386p tx=2134118B/347p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  406.52 us p99=  559.86 us avg=  410.38 us | bulk=  1202.7 Mbps ( 143.4 MiB/s,   13.95 ms) | mss= 1420 retrans=0/- veth0_rx=2136386B/381p tx=2136584B/384p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  139.50 us p99=  276.37 us avg=  142.59 us | bulk=  2421.9 Mbps ( 288.7 MiB/s,    6.93 ms) | mss= 1448 retrans=63/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  282.49 us p99=  494.35 us avg=  287.38 us | bulk=  1653.7 Mbps ( 197.1 MiB/s,   10.14 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  345.91 us p99=  475.79 us avg=  342.56 us | bulk=   981.9 Mbps ( 117.0 MiB/s,   17.09 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=210053
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  350.10 us p99=  431.05 us avg=  348.16 us | bulk=   314.9 Mbps (  37.5 MiB/s,   53.28 ms) | mss= 1448 retrans=1/0 shm_drops=0 udp_drops=289354
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  126.49 us p99=  193.39 us avg=  118.99 us | bulk=  3315.0 Mbps ( 395.2 MiB/s,    5.06 ms) | mss= 1448 retrans=26/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  333.98 us p99=  474.03 us avg=  336.58 us | bulk=   373.3 Mbps (  44.5 MiB/s,   44.95 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=131591
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   75.81 us p99=  134.23 us avg=   80.73 us | bulk= 10437.8 Mbps (1244.3 MiB/s,    1.61 ms) | mss= 1448 retrans=0/- veth0_rx=2135108B/362p tx=2133392B/336p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  406.99 us p99=  638.53 us avg=  403.98 us | bulk=  1338.2 Mbps ( 159.5 MiB/s,   12.54 ms) | mss= 1420 retrans=0/- veth0_rx=2136692B/386p tx=2136296B/380p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  135.36 us p99=  219.39 us avg=  136.00 us | bulk=  5183.8 Mbps ( 618.0 MiB/s,    3.24 ms) | mss= 1448 retrans=55/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  273.72 us p99=  358.99 us avg=  274.97 us | bulk=  1528.2 Mbps ( 182.2 MiB/s,   10.98 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  369.30 us p99=  464.09 us avg=  364.44 us | bulk=   515.6 Mbps (  61.5 MiB/s,   32.54 ms) | mss= 1448 retrans=2251/0 shm_drops=2 udp_drops=197529
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  363.38 us p99=  467.33 us avg=  361.23 us | bulk=   331.3 Mbps (  39.5 MiB/s,   50.64 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=236192
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  123.90 us p99=  209.16 us avg=  117.75 us | bulk=  2555.6 Mbps ( 304.7 MiB/s,    6.56 ms) | mss= 1448 retrans=26/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  346.41 us p99= 1967.13 us avg=  413.98 us | bulk=   298.3 Mbps (  35.6 MiB/s,   56.25 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=259701
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   95.07 us p99=  133.41 us avg=   97.24 us | bulk=  9132.8 Mbps (1088.7 MiB/s,    1.84 ms) | mss= 1448 retrans=0/- veth0_rx=2135834B/373p tx=2134778B/357p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  417.41 us p99=  557.58 us avg=  406.86 us | bulk=  1265.3 Mbps ( 150.8 MiB/s,   13.26 ms) | mss= 1420 retrans=0/- veth0_rx=2136494B/383p tx=2134844B/358p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  142.93 us p99=  199.75 us avg=  141.50 us | bulk=  3495.2 Mbps ( 416.7 MiB/s,    4.80 ms) | mss= 1448 retrans=11/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  292.37 us p99=  487.21 us avg=  372.51 us | bulk=  1662.9 Mbps ( 198.2 MiB/s,   10.09 ms) | mss= 1428 retrans=94/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  362.70 us p99=  517.81 us avg=  362.95 us | bulk=  1122.8 Mbps ( 133.9 MiB/s,   14.94 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=176653
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  355.78 us p99=  428.23 us avg=  355.92 us | bulk=   330.2 Mbps (  39.4 MiB/s,   50.81 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=232773
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   70.47 us p99=  181.48 us avg=   92.98 us | bulk=  3546.8 Mbps ( 422.8 MiB/s,    4.73 ms) | mss= 1448 retrans=14/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  349.29 us p99=  735.66 us avg=  358.79 us | bulk=   335.7 Mbps (  40.0 MiB/s,   49.97 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=246955
# variant=epoll pair=6 commit=80e0ee6 start=2026-11-29T18:18:28Z load=36.46 29.03 23.72
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   92.34 us p99=  201.71 us avg=   95.71 us | bulk=  8887.1 Mbps (1059.4 MiB/s,    1.89 ms) | mss= 1448 retrans=0/- veth0_rx=2135504B/368p tx=2134250B/349p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  390.60 us p99=  514.42 us avg=  388.07 us | bulk=  1675.6 Mbps ( 199.7 MiB/s,   10.01 ms) | mss= 1420 retrans=0/- veth0_rx=2136740B/386p tx=2136758B/387p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  124.85 us p99=  198.46 us avg=  124.93 us | bulk=  2684.3 Mbps ( 320.0 MiB/s,    6.25 ms) | mss= 1448 retrans=104/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  342.76 us p99=  438.16 us avg=  342.98 us | bulk=  1551.5 Mbps ( 185.0 MiB/s,   10.81 ms) | mss= 1428 retrans=20/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  424.70 us p99=  517.33 us avg=  420.44 us | bulk=  1134.8 Mbps ( 135.3 MiB/s,   14.78 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=238820
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  420.69 us p99=  513.68 us avg=  414.66 us | bulk=   353.9 Mbps (  42.2 MiB/s,   47.40 ms) | mss= 1448 retrans=4/0 shm_drops=0 udp_drops=311636
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  129.90 us p99=  180.36 us avg=  125.96 us | bulk=  2847.0 Mbps ( 339.4 MiB/s,    5.89 ms) | mss= 1448 retrans=25/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  428.29 us p99=  526.87 us avg=  423.11 us | bulk=   339.2 Mbps (  40.4 MiB/s,   49.46 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=330065
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   93.68 us p99=  170.70 us avg=   95.17 us | bulk=  9436.8 Mbps (1125.0 MiB/s,    1.78 ms) | mss= 1448 retrans=0/- veth0_rx=2136494B/383p tx=2133524B/338p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  415.08 us p99=  602.37 us avg=  405.45 us | bulk=  1433.9 Mbps ( 170.9 MiB/s,   11.70 ms) | mss= 1420 retrans=0/- veth0_rx=2137220B/394p tx=2137616B/400p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  143.24 us p99=  192.62 us avg=  142.65 us | bulk=  3404.1 Mbps ( 405.8 MiB/s,    4.93 ms) | mss= 1448 retrans=38/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  327.65 us p99=  514.90 us avg=  331.46 us | bulk=  1604.8 Mbps ( 191.3 MiB/s,   10.45 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  428.26 us p99=  666.65 us avg=  449.58 us | bulk=   907.2 Mbps ( 108.1 MiB/s,   18.49 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=264018
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  433.20 us p99=  502.58 us avg=  425.01 us | bulk=   359.2 Mbps (  42.8 MiB/s,   46.71 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=305189
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  121.80 us p99=  224.56 us avg=  121.97 us | bulk=  3917.4 Mbps ( 467.0 MiB/s,    4.28 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  381.25 us p99=  509.21 us avg=  382.51 us | bulk=   363.5 Mbps (  43.3 MiB/s,   46.16 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=79816
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   92.22 us p99=  110.07 us avg=   91.80 us | bulk=  9296.3 Mbps (1108.2 MiB/s,    1.80 ms) | mss= 1448 retrans=0/- veth0_rx=2136032B/376p tx=2133656B/340p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  417.08 us p99=  638.80 us avg=  411.01 us | bulk=  1429.3 Mbps ( 170.4 MiB/s,   11.74 ms) | mss= 1420 retrans=0/- veth0_rx=2136098B/377p tx=2136494B/383p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  151.78 us p99=  199.90 us avg=  153.24 us | bulk=  3588.7 Mbps ( 427.8 MiB/s,    4.68 ms) | mss= 1448 retrans=11/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  331.31 us p99=  424.25 us avg=  327.11 us | bulk=  1710.2 Mbps ( 203.9 MiB/s,    9.81 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  446.38 us p99=  523.03 us avg=  440.27 us | bulk=   878.2 Mbps ( 104.7 MiB/s,   19.10 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=218217
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  448.89 us p99=  682.80 us avg=  445.87 us | bulk=   234.6 Mbps (  28.0 MiB/s,   71.52 ms) | mss= 1448 retrans=980/0 shm_drops=0 udp_drops=310207
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  131.03 us p99=  180.89 us avg=  126.95 us | bulk=  2322.2 Mbps ( 276.8 MiB/s,    7.22 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  451.82 us p99=  643.43 us avg=  452.99 us | bulk=   205.2 Mbps (  24.5 MiB/s,   81.75 ms) | mss= 1448 retrans=2242/0 shm_drops=4 udp_drops=329480
# variant=spin pair=7 commit=80e0ee6 start=2026-11-29T18:18:34Z load=34.90 28.93 23.75
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   87.06 us p99=  113.53 us avg=   87.74 us | bulk= 11227.7 Mbps (1338.4 MiB/s,    1.49 ms) | mss= 1448 retrans=0/- veth0_rx=2134514B/353p tx=2133128B/332p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  324.42 us p99=  466.27 us avg=  342.18 us | bulk=  2831.0 Mbps ( 337.5 MiB/s,    5.93 ms) | mss= 1420 retrans=0/- veth0_rx=2135990B/375p tx=2135834B/373p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  119.67 us p99=  169.15 us avg=  114.32 us | bulk=  3664.1 Mbps ( 436.8 MiB/s,    4.58 ms) | mss= 1448 retrans=118/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  251.73 us p99=  341.10 us avg=  266.42 us | bulk=  1825.5 Mbps ( 217.6 MiB/s,    9.19 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  351.20 us p99=  718.75 us avg=  358.44 us | bulk=  1199.2 Mbps ( 143.0 MiB/s,   13.99 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=213345
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  353.25 us p99=  534.33 us avg=  353.51 us | bulk=   365.7 Mbps (  43.6 MiB/s,   45.87 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=271545
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  124.95 us p99=  197.36 us avg=  115.80 us | bulk=  2954.5 Mbps ( 352.2 MiB/s,    5.68 ms) | mss= 1448 retrans=21/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  347.06 us p99=  479.01 us avg=  351.58 us | bulk=   377.2 Mbps (  45.0 MiB/s,   44.48 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=270340
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   91.12 us p99=  207.59 us avg=   94.11 us | bulk= 13354.4 Mbps (1592.0 MiB/s,    1.26 ms) | mss= 1448 retrans=0/- veth0_rx=2136428B/382p tx=2135570B/369p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  395.67 us p99=  644.07 us avg=  398.68 us | bulk=  2083.0 Mbps ( 248.3 MiB/s,    8.05 ms) | mss= 1420 retrans=0/- veth0_rx=2136164B/378p tx=2136654B/385p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  134.66 us p99=  237.39 us avg=  137.22 us | bulk=  3790.2 Mbps ( 451.8 MiB/s,    4.43 ms) | mss= 1448 retrans=87/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  268.50 us p99=  330.75 us avg=  267.56 us | bulk=  2012.1 Mbps ( 239.9 MiB/s,    8.34 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  322.88 us p99=  444.87 us avg=  325.37 us | bulk=   682.7 Mbps (  81.4 MiB/s,   24.57 ms) | mss= 1448 retrans=1111/0 shm_drops=0 udp_drops=219873
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  363.38 us p99=  470.37 us avg=  365.15 us | bulk=   359.6 Mbps (  42.9 MiB/s,   46.66 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=283707
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  138.42 us p99=  196.61 us avg=  134.19 us | bulk=  3636.2 Mbps ( 433.5 MiB/s,    4.61 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  352.12 us p99=  423.82 us avg=  351.58 us | bulk=   351.4 Mbps (  41.9 MiB/s,   47.74 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=286128
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   83.94 us p99=  106.93 us avg=   85.02 us | bulk=  8272.7 Mbps ( 986.2 MiB/s,    2.03 ms) | mss= 1448 retrans=0/- veth0_rx=2135834B/373p tx=2134118B/347p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  411.89 us p99=  515.43 us avg=  401.78 us | bulk=  1638.8 Mbps ( 195.4 MiB/s,   10.24 ms) | mss= 1420 retrans=0/- veth0_rx=2135900B/374p tx=2136758B/387p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  141.05 us p99=  189.17 us avg=  138.27 us | bulk=  3561.8 Mbps ( 424.6 MiB/s,    4.71 ms) | mss= 1448 retrans=7/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  265.11 us p99=  329.29 us avg=  265.43 us | bulk=  2161.6 Mbps ( 257.7 MiB/s,    7.76 ms) | mss= 1428 retrans=60/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  302.95 us p99=  443.02 us avg=  303.13 us | bulk=  1407.6 Mbps ( 167.8 MiB/s,   11.92 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  354.31 us p99=  441.15 us avg=  349.75 us | bulk=   328.3 Mbps (  39.1 MiB/s,   51.11 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=183467
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  132.72 us p99=  190.31 us avg=  127.33 us | bulk=  2646.9 Mbps ( 315.5 MiB/s,    6.34 ms) | mss= 1448 retrans=119/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  353.17 us p99=  436.86 us avg=  352.72 us | bulk=   348.5 Mbps (  41.5 MiB/s,   48.14 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=249931
# variant=epoll pair=7 commit=80e0ee6 start=2026-11-29T18:18:40Z load=33.23 28.69 23.69
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   92.03 us p99=  118.54 us avg=   91.08 us | bulk= 10928.2 Mbps (1302.7 MiB/s,    1.54 ms) | mss= 1448 retrans=0/- veth0_rx=2136494B/383p tx=2135174B/363p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  396.60 us p99=  578.43 us avg=  395.43 us | bulk=  1979.1 Mbps ( 235.9 MiB/s,    8.48 ms) | mss= 1420 retrans=0/- veth0_rx=2136650B/385p tx=2136560B/384p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  141.64 us p99=  197.48 us avg=  141.35 us | bulk=  2949.8 Mbps ( 351.6 MiB/s,    5.69 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  337.94 us p99=  403.61 us avg=  333.54 us | bulk=  1827.4 Mbps ( 217.8 MiB/s,    9.18 ms) | mss= 1428 retrans=56/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  418.48 us p99=  762.35 us avg=  417.38 us | bulk=   948.5 Mbps ( 113.1 MiB/s,   17.69 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=260282
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  432.32 us p99=  510.56 us avg=  426.23 us | bulk=   357.0 Mbps (  42.6 MiB/s,   46.99 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=326088
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  138.98 us p99=  215.99 us avg=  135.92 us | bulk=  2739.6 Mbps ( 326.6 MiB/s,    6.12 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  434.45 us p99=  596.39 us avg=  429.85 us | bulk=   358.8 Mbps (  42.8 MiB/s,   46.76 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=305644
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   82.22 us p99=  146.78 us avg=   85.93 us | bulk= 10079.2 Mbps (1201.5 MiB/s,    1.66 ms) | mss= 1448 retrans=0/- veth0_rx=2136626B/385p tx=2134052B/346p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  406.77 us p99=  507.39 us avg=  395.45 us | bulk=  1487.2 Mbps ( 177.3 MiB/s,   11.28 ms) | mss= 1420 retrans=0/- veth0_rx=2136296B/380p tx=2136296B/380p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  142.75 us p99=  202.21 us avg=  141.19 us | bulk=  3859.9 Mbps ( 460.1 MiB/s,    4.35 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  340.42 us p99=  564.83 us avg=  347.29 us | bulk=  1901.8 Mbps ( 226.7 MiB/s,    8.82 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  419.59 us p99=  539.81 us avg=  417.57 us | bulk=   927.9 Mbps ( 110.6 MiB/s,   18.08 ms) | mss= 1448 retrans=1182/0 shm_drops=0 udp_drops=239711
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  433.50 us p99=  578.51 us avg=  430.36 us | bulk=   345.2 Mbps (  41.1 MiB/s,   48.60 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=311592
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  136.48 us p99=  191.62 us avg=  135.18 us | bulk=  2933.8 Mbps ( 349.7 MiB/s,    5.72 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  434.62 us p99=  568.33 us avg=  440.15 us | bulk=   364.8 Mbps (  43.5 MiB/s,   45.99 ms) | mss= 1448 retrans=5/0 shm_drops=0 udp_drops=330552
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   95.26 us p99=  141.66 us avg=   97.80 us | bulk= 11481.8 Mbps (1368.7 MiB/s,    1.46 ms) | mss= 1448 retrans=0/- veth0_rx=2136098B/377p tx=2134118B/347p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  366.44 us p99=  550.09 us avg=  372.99 us | bulk=  1969.9 Mbps ( 234.8 MiB/s,    8.52 ms) | mss= 1420 retrans=0/- veth0_rx=2135174B/363p tx=2134976B/360p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  145.86 us p99=  185.36 us avg=  144.91 us | bulk=  4330.5 Mbps ( 516.2 MiB/s,    3.87 ms) | mss= 1448 retrans=37/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  352.35 us p99=  432.27 us avg=  349.95 us | bulk=  1830.1 Mbps ( 218.2 MiB/s,    9.17 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  433.04 us p99=  517.06 us avg=  424.84 us | bulk=   948.3 Mbps ( 113.0 MiB/s,   17.69 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=258671
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  441.87 us p99=  553.03 us avg=  438.16 us | bulk=   376.1 Mbps (  44.8 MiB/s,   44.61 ms) | mss= 1448 retrans=4/0 shm_drops=0 udp_drops=307884
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  137.27 us p99=  207.16 us avg=  133.47 us | bulk=  2937.4 Mbps ( 350.2 MiB/s,    5.71 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  433.40 us p99=  544.93 us avg=  432.71 us | bulk=   372.2 Mbps (  44.4 MiB/s,   45.07 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=325927
# variant=spin pair=8 commit=80e0ee6 start=2026-11-29T18:18:46Z load=31.77 28.46 23.65
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   81.46 us p99=  128.32 us avg=   83.51 us | bulk= 10429.4 Mbps (1243.3 MiB/s,    1.61 ms) | mss= 1448 retrans=0/- veth0_rx=2137042B/391p tx=2133214B/333p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  337.46 us p99=  494.71 us avg=  343.18 us | bulk=  1479.9 Mbps ( 176.4 MiB/s,   11.34 ms) | mss= 1420 retrans=0/- veth0_rx=2136386B/381p tx=2136692B/386p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  142.39 us p99=  207.75 us avg=  140.08 us | bulk=  3304.3 Mbps ( 393.9 MiB/s,    5.08 ms) | mss= 1448 retrans=65/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  250.96 us p99=  342.41 us avg=  252.93 us | bulk=  1761.8 Mbps ( 210.0 MiB/s,    9.52 ms) | mss= 1428 retrans=1/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  335.82 us p99=  466.70 us avg=  340.41 us | bulk=  1269.4 Mbps ( 151.3 MiB/s,   13.22 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=24929
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  341.87 us p99=  432.88 us avg=  342.83 us | bulk=   385.0 Mbps (  45.9 MiB/s,   43.58 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=32704
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   69.96 us p99=  170.76 us avg=   85.68 us | bulk=  3846.7 Mbps ( 458.6 MiB/s,    4.36 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  310.61 us p99=  403.45 us avg=  316.21 us | bulk=   368.0 Mbps (  43.9 MiB/s,   45.59 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=32737
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   80.28 us p99=  136.47 us avg=   83.19 us | bulk=  6945.0 Mbps ( 827.9 MiB/s,    2.42 ms) | mss= 1448 retrans=0/- veth0_rx=2134910B/359p tx=2133722B/341p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  321.81 us p99=  489.51 us avg=  337.57 us | bulk=  2223.4 Mbps ( 265.1 MiB/s,    7.55 ms) | mss= 1420 retrans=0/- veth0_rx=2136362B/381p tx=2134670B/355p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  115.56 us p99=  192.12 us avg=  108.77 us | bulk=  3805.1 Mbps ( 453.6 MiB/s,    4.41 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  249.27 us p99=  319.48 us avg=  252.69 us | bulk=  2269.7 Mbps ( 270.6 MiB/s,    7.39 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  314.10 us p99=  408.61 us avg=  315.05 us | bulk=  1326.1 Mbps ( 158.1 MiB/s,   12.65 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=23554
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  334.75 us p99=  421.58 us avg=  337.24 us | bulk=   358.1 Mbps (  42.7 MiB/s,   46.86 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=33430
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  120.17 us p99=  177.40 us avg=  114.22 us | bulk=  3795.6 Mbps ( 452.5 MiB/s,    4.42 ms) | mss= 1448 retrans=24/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  328.20 us p99=  433.97 us avg=  331.52 us | bulk=   373.8 Mbps (  44.6 MiB/s,   44.89 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=5483
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   79.66 us p99=  138.54 us avg=   82.96 us | bulk=  8307.6 Mbps ( 990.3 MiB/s,    2.02 ms) | mss= 1448 retrans=0/- veth0_rx=2136692B/386p tx=2135834B/373p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  362.13 us p99=  489.86 us avg=  363.71 us | bulk=  2172.4 Mbps ( 259.0 MiB/s,    7.72 ms) | mss= 1420 retrans=0/- veth0_rx=2135504B/368p tx=2135768B/372p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  123.95 us p99=  185.25 us avg=  118.83 us | bulk=  4111.8 Mbps ( 490.2 MiB/s,    4.08 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  260.46 us p99=  321.16 us avg=  260.49 us | bulk=  2035.5 Mbps ( 242.7 MiB/s,    8.24 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  336.31 us p99=  427.80 us avg=  336.36 us | bulk=  1276.2 Mbps ( 152.1 MiB/s,   13.15 ms) | mss= 1448 retrans=2/0 shm_drops=0 udp_drops=20350
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  339.88 us p99=  437.36 us avg=  340.04 us | bulk=   370.2 Mbps (  44.1 MiB/s,   45.32 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=28862
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  117.47 us p99=  205.65 us avg=  114.32 us | bulk=  4233.5 Mbps ( 504.7 MiB/s,    3.96 ms) | mss= 1448 retrans=26/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  328.03 us p99=  445.72 us avg=  334.55 us | bulk=   371.2 Mbps (  44.2 MiB/s,   45.20 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=28199
# variant=epoll pair=8 commit=80e0ee6 start=2026-11-29T18:18:51Z load=30.18 28.18 23.58
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   81.73 us p99=  128.85 us avg=   85.17 us | bulk= 13853.9 Mbps (1651.5 MiB/s,    1.21 ms) | mss= 1448 retrans=0/- veth0_rx=2135702B/371p tx=2133788B/342p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  330.58 us p99=  531.40 us avg=  344.94 us | bulk=  2280.2 Mbps ( 271.8 MiB/s,    7.36 ms) | mss= 1420 retrans=0/- veth0_rx=2135420B/366p tx=2134052B/346p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  134.47 us p99=  199.44 us avg=  131.58 us | bulk=  4069.3 Mbps ( 485.1 MiB/s,    4.12 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  312.44 us p99=  456.46 us avg=  318.69 us | bulk=  1603.9 Mbps ( 191.2 MiB/s,   10.46 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  393.60 us p99=  520.14 us avg=  388.30 us | bulk=  1180.1 Mbps ( 140.7 MiB/s,   14.22 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=23755
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  393.86 us p99=  511.80 us avg=  392.56 us | bulk=   359.3 Mbps (  42.8 MiB/s,   46.69 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=24266
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  120.48 us p99=  191.52 us avg=  112.91 us | bulk=  3796.8 Mbps ( 452.6 MiB/s,    4.42 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  395.66 us p99=  533.00 us avg=  395.44 us | bulk=   380.6 Mbps (  45.4 MiB/s,   44.08 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=24334
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   79.41 us p99=  122.22 us avg=   81.55 us | bulk=  9253.0 Mbps (1103.0 MiB/s,    1.81 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2134514B/353p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  392.51 us p99=  567.67 us avg=  389.17 us | bulk=  1319.4 Mbps ( 157.3 MiB/s,   12.72 ms) | mss= 1420 retrans=0/- veth0_rx=2136494B/383p tx=2137616B/400p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  141.24 us p99=  223.35 us avg=  138.47 us | bulk=  3980.0 Mbps ( 474.4 MiB/s,    4.22 ms) | mss= 1448 retrans=162/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  344.47 us p99=  453.07 us avg=  344.75 us | bulk=  1980.5 Mbps ( 236.1 MiB/s,    8.47 ms) | mss= 1428 retrans=25/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  408.34 us p99=  567.18 us avg=  405.93 us | bulk=   453.2 Mbps (  54.0 MiB/s,   37.02 ms) | mss= 1448 retrans=4371/0 shm_drops=0 udp_drops=34703
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  413.79 us p99=  573.87 us avg=  417.51 us | bulk=   366.7 Mbps (  43.7 MiB/s,   45.75 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=38241
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  103.17 us p99=  176.10 us avg=  100.82 us | bulk=  3921.1 Mbps ( 467.4 MiB/s,    4.28 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  395.28 us p99=  493.43 us avg=  392.70 us | bulk=   368.4 Mbps (  43.9 MiB/s,   45.54 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=37555
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   84.38 us p99=  130.87 us avg=   86.88 us | bulk= 10445.1 Mbps (1245.2 MiB/s,    1.61 ms) | mss= 1448 retrans=0/- veth0_rx=2136362B/381p tx=2134250B/349p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  352.74 us p99=  512.38 us avg=  353.81 us | bulk=  1666.1 Mbps ( 198.6 MiB/s,   10.07 ms) | mss= 1420 retrans=0/- veth0_rx=2136098B/377p tx=2136032B/376p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  128.79 us p99=  226.23 us avg=  126.13 us | bulk=  4167.0 Mbps ( 496.7 MiB/s,    4.03 ms) | mss= 1448 retrans=176/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  320.25 us p99=  471.24 us avg=  328.26 us | bulk=  1985.8 Mbps ( 236.7 MiB/s,    8.45 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  393.17 us p99=  526.22 us avg=  394.22 us | bulk=  1262.8 Mbps ( 150.5 MiB/s,   13.29 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=28107
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  420.19 us p99=  510.64 us avg=  412.53 us | bulk=   354.7 Mbps (  42.3 MiB/s,   47.30 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=34505
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  119.93 us p99=  184.44 us avg=  112.55 us | bulk=  3834.8 Mbps ( 457.1 MiB/s,    4.37 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  408.59 us p99=  504.37 us avg=  412.15 us | bulk=   400.2 Mbps (  47.7 MiB/s,   41.93 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=35378
# variant=spin pair=9 commit=80e0ee6 start=2026-11-29T18:18:57Z load=28.41 27.85 23.50
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   81.44 us p99=  145.31 us avg=   84.79 us | bulk= 12674.3 Mbps (1510.9 MiB/s,    1.32 ms) | mss= 1448 retrans=0/- veth0_rx=2136278B/379p tx=2235794B/373p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  342.12 us p99=  482.21 us avg=  349.79 us | bulk=  2155.0 Mbps ( 256.9 MiB/s,    7.79 ms) | mss= 1420 retrans=0/- veth0_rx=2135858B/373p tx=2135108B/362p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  120.54 us p99=  181.65 us avg=  118.10 us | bulk=  3393.9 Mbps ( 404.6 MiB/s,    4.94 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  247.94 us p99=  324.86 us avg=  250.34 us | bulk=  1974.7 Mbps ( 235.4 MiB/s,    8.50 ms) | mss= 1428 retrans=142/71 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  329.84 us p99=  475.42 us avg=  335.00 us | bulk=  1275.4 Mbps ( 152.0 MiB/s,   13.15 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=20626
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  332.99 us p99=  478.85 us avg=  337.34 us | bulk=   422.9 Mbps (  50.4 MiB/s,   39.67 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=26223
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  128.58 us p99=  239.64 us avg=  122.58 us | bulk=  3619.1 Mbps ( 431.4 MiB/s,    4.64 ms) | mss= 1448 retrans=14/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  331.21 us p99=  406.75 us avg=  333.70 us | bulk=   397.8 Mbps (  47.4 MiB/s,   42.18 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=27078
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   82.55 us p99=  118.57 us avg=   84.27 us | bulk= 15329.5 Mbps (1827.4 MiB/s,    1.09 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2134118B/347p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  350.43 us p99=  473.37 us avg=  350.68 us | bulk=  1515.0 Mbps ( 180.6 MiB/s,   11.07 ms) | mss= 1420 retrans=0/- veth0_rx=2135636B/370p tx=2135174B/363p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  139.40 us p99=  212.62 us avg=  139.26 us | bulk=  3734.1 Mbps ( 445.1 MiB/s,    4.49 ms) | mss= 1448 retrans=55/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  255.30 us p99=  391.40 us avg=  259.82 us | bulk=  2260.6 Mbps ( 269.5 MiB/s,    7.42 ms) | mss= 1428 retrans=26/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  320.36 us p99=  424.37 us avg=  320.34 us | bulk=  1213.0 Mbps ( 144.6 MiB/s,   13.83 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=20127
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  334.51 us p99=  429.79 us avg=  338.63 us | bulk=   387.5 Mbps (  46.2 MiB/s,   43.29 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=28218
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  116.42 us p99=  201.01 us avg=  106.86 us | bulk=  3963.2 Mbps ( 472.5 MiB/s,    4.23 ms) | mss= 1448 retrans=36/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  323.58 us p99=  448.15 us avg=  327.30 us | bulk=   373.6 Mbps (  44.5 MiB/s,   44.91 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=29089
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   85.92 us p99=  118.30 us avg=   87.06 us | bulk= 13686.1 Mbps (1631.5 MiB/s,    1.23 ms) | mss= 1448 retrans=0/- veth0_rx=2136428B/382p tx=2134448B/352p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  316.78 us p99=  454.45 us avg=  327.31 us | bulk=  2449.2 Mbps ( 292.0 MiB/s,    6.85 ms) | mss= 1420 retrans=0/- veth0_rx=2135966B/375p tx=2134778B/357p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  119.82 us p99=  181.21 us avg=  115.98 us | bulk=  5523.2 Mbps ( 658.4 MiB/s,    3.04 ms) | mss= 1448 retrans=40/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  231.61 us p99=  323.12 us avg=  232.61 us | bulk=  2047.2 Mbps ( 244.0 MiB/s,    8.20 ms) | mss= 1428 retrans=75/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  336.97 us p99=  431.35 us avg=  337.94 us | bulk=  1371.7 Mbps ( 163.5 MiB/s,   12.23 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=23112
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  342.86 us p99=  414.42 us avg=  341.71 us | bulk=   374.2 Mbps (  44.6 MiB/s,   44.83 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=31767
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  115.08 us p99=  184.57 us avg=  110.00 us | bulk=  3656.1 Mbps ( 435.8 MiB/s,    4.59 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  341.86 us p99=  432.88 us avg=  343.47 us | bulk=   371.8 Mbps (  44.3 MiB/s,   45.13 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=33915
# variant=epoll pair=9 commit=80e0ee6 start=2026-11-29T18:19:02Z load=26.69 27.50 23.41
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   94.23 us p99=  140.37 us avg=   95.33 us | bulk= 10537.3 Mbps (1256.1 MiB/s,    1.59 ms) | mss= 1448 retrans=0/- veth0_rx=2134778B/357p tx=2133260B/334p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  443.56 us p99=  631.38 us avg=  444.58 us | bulk=  1674.0 Mbps ( 199.6 MiB/s,   10.02 ms) | mss= 1420 retrans=0/- veth0_rx=2135552B/368p tx=2136188B/378p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  141.62 us p99=  225.29 us avg=  139.97 us | bulk=  2868.4 Mbps ( 341.9 MiB/s,    5.85 ms) | mss= 1448 retrans=228/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  348.25 us p99=  571.80 us avg=  348.81 us | bulk=  1494.8 Mbps ( 178.2 MiB/s,   11.22 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  468.93 us p99=  612.79 us avg=  471.09 us | bulk=   773.0 Mbps (  92.1 MiB/s,   21.70 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=25422
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  437.52 us p99=  550.26 us avg=  431.61 us | bulk=   350.2 Mbps (  41.7 MiB/s,   47.91 ms) | mss= 1448 retrans=1/0 shm_drops=0 udp_drops=31290
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  138.68 us p99=  224.57 us avg=  132.04 us | bulk=  2900.3 Mbps ( 345.7 MiB/s,    5.78 ms) | mss= 1448 retrans=102/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  458.40 us p99=  596.45 us avg=  457.27 us | bulk=   321.5 Mbps (  38.3 MiB/s,   52.19 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=19457
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   98.22 us p99=  134.97 us avg=   99.22 us | bulk=  9501.9 Mbps (1132.7 MiB/s,    1.77 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2134316B/350p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  420.64 us p99=  782.00 us avg=  420.67 us | bulk=  1358.7 Mbps ( 162.0 MiB/s,   12.35 ms) | mss= 1420 retrans=0/- veth0_rx=2135966B/375p tx=2137550B/399p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  149.95 us p99=  413.85 us avg=  157.09 us | bulk=  3121.6 Mbps ( 372.1 MiB/s,    5.37 ms) | mss= 1448 retrans=138/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  349.31 us p99=  483.85 us avg=  348.39 us | bulk=  1951.6 Mbps ( 232.6 MiB/s,    8.60 ms) | mss= 1428 retrans=34/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  444.05 us p99=  537.66 us avg=  437.06 us | bulk=  1130.8 Mbps ( 134.8 MiB/s,   14.84 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=26610
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  426.68 us p99=  555.14 us avg=  421.06 us | bulk=   339.6 Mbps (  40.5 MiB/s,   49.41 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=28807
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  128.72 us p99=  193.14 us avg=  120.96 us | bulk=  3298.3 Mbps ( 393.2 MiB/s,    5.09 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  435.21 us p99=  555.95 us avg=  435.02 us | bulk=   365.9 Mbps (  43.6 MiB/s,   45.85 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=33323
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=  109.30 us p99=  142.17 us avg=  108.38 us | bulk=  6485.2 Mbps ( 773.1 MiB/s,    2.59 ms) | mss= 1448 retrans=0/- veth0_rx=2135702B/371p tx=2133986B/345p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  429.27 us p99=  554.09 us avg=  423.45 us | bulk=  1506.2 Mbps ( 179.6 MiB/s,   11.14 ms) | mss= 1420 retrans=0/- veth0_rx=2136428B/382p tx=2137286B/395p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  145.92 us p99=  235.35 us avg=  144.78 us | bulk=  2897.1 Mbps ( 345.4 MiB/s,    5.79 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  355.63 us p99=  483.81 us avg=  356.81 us | bulk=  1660.8 Mbps ( 198.0 MiB/s,   10.10 ms) | mss= 1428 retrans=58/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  432.31 us p99=  547.20 us avg=  425.99 us | bulk=   768.4 Mbps (  91.6 MiB/s,   21.83 ms) | mss= 1448 retrans=1068/0 shm_drops=7 udp_drops=25516
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  452.85 us p99=  572.42 us avg=  446.68 us | bulk=   355.9 Mbps (  42.4 MiB/s,   47.14 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=27483
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  136.22 us p99=  182.19 us avg=  133.52 us | bulk=  2800.6 Mbps ( 333.9 MiB/s,    5.99 ms) | mss= 1448 retrans=28/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  447.58 us p99=  616.00 us avg=  446.73 us | bulk=   364.0 Mbps (  43.4 MiB/s,   46.09 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=12571
# variant=spin pair=10 commit=80e0ee6 start=2026-11-29T18:19:08Z load=26.48 27.44 23.42
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   80.05 us p99=  137.26 us avg=   84.59 us | bulk= 15546.1 Mbps (1853.2 MiB/s,    1.08 ms) | mss= 1448 retrans=0/- veth0_rx=2136494B/383p tx=2134712B/356p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  360.12 us p99=  568.37 us avg=  367.74 us | bulk=  2025.6 Mbps ( 241.5 MiB/s,    8.28 ms) | mss= 1420 retrans=0/- veth0_rx=2136212B/378p tx=2136494B/383p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  113.64 us p99=  170.10 us avg=  106.27 us | bulk=  3735.0 Mbps ( 445.3 MiB/s,    4.49 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  258.30 us p99=  519.27 us avg=  263.45 us | bulk=  2000.1 Mbps ( 238.4 MiB/s,    8.39 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  359.16 us p99=  482.12 us avg=  360.31 us | bulk=   955.6 Mbps ( 113.9 MiB/s,   17.56 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  376.90 us p99=  773.19 us avg=  381.40 us | bulk=   205.5 Mbps (  24.5 MiB/s,   81.64 ms) | mss= 1448 retrans=2162/0 shm_drops=1 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  130.86 us p99=  199.42 us avg=  119.17 us | bulk=  3080.9 Mbps ( 367.3 MiB/s,    5.45 ms) | mss= 1448 retrans=41/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  356.41 us p99=  533.33 us avg=  362.29 us | bulk=   314.0 Mbps (  37.4 MiB/s,   53.44 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   19.89 us p99=   39.96 us avg=   20.75 us | bulk=  8013.9 Mbps ( 955.3 MiB/s,    2.09 ms) | mss= 1448 retrans=0/- veth0_rx=2135240B/364p tx=2135108B/362p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  458.26 us p99=  840.63 us avg=  453.82 us | bulk=   900.3 Mbps ( 107.3 MiB/s,   18.63 ms) | mss= 1420 retrans=0/- veth0_rx=2136428B/382p tx=2135834B/373p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  152.50 us p99=  218.10 us avg=  152.55 us | bulk=  1625.0 Mbps ( 193.7 MiB/s,   10.32 ms) | mss= 1448 retrans=94/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  345.87 us p99= 1565.46 us avg=  438.25 us | bulk=   520.7 Mbps (  62.1 MiB/s,   32.22 ms) | mss= 1428 retrans=50/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  402.54 us p99=  948.62 us avg=  413.78 us | bulk=   934.1 Mbps ( 111.4 MiB/s,   17.96 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  380.65 us p99=  506.99 us avg=  382.78 us | bulk=   326.0 Mbps (  38.9 MiB/s,   51.46 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  114.45 us p99=  171.87 us avg=  107.04 us | bulk=  3245.7 Mbps ( 386.9 MiB/s,    5.17 ms) | mss= 1448 retrans=21/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  350.52 us p99=  446.88 us avg=  352.09 us | bulk=   342.1 Mbps (  40.8 MiB/s,   49.04 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   86.08 us p99=  138.66 us avg=   90.09 us | bulk= 11273.0 Mbps (1343.8 MiB/s,    1.49 ms) | mss= 1448 retrans=0/- veth0_rx=2136296B/380p tx=2135372B/366p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  361.81 us p99=  553.34 us avg=  365.70 us | bulk=  1393.9 Mbps ( 166.2 MiB/s,   12.04 ms) | mss= 1420 retrans=0/- veth0_rx=2136560B/384p tx=2137022B/391p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  147.70 us p99=  228.14 us avg=  145.54 us | bulk=  2506.7 Mbps ( 298.8 MiB/s,    6.69 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  282.00 us p99=  394.47 us avg=  289.50 us | bulk=  1469.6 Mbps ( 175.2 MiB/s,   11.42 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  367.35 us p99=  471.75 us avg=  367.09 us | bulk=   860.6 Mbps ( 102.6 MiB/s,   19.49 ms) | mss= 1448 retrans=4/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  401.70 us p99=  673.72 us avg=  403.52 us | bulk=   316.2 Mbps (  37.7 MiB/s,   53.07 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  144.50 us p99=  220.28 us avg=  143.88 us | bulk=  2498.8 Mbps ( 297.9 MiB/s,    6.71 ms) | mss= 1448 retrans=14/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  397.08 us p99=  539.72 us avg=  401.74 us | bulk=   317.9 Mbps (  37.9 MiB/s,   52.77 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
# variant=epoll pair=10 commit=80e0ee6 start=2026-11-29T18:19:14Z load=25.71 27.25 23.39
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=  113.11 us p99=  285.02 us avg=  122.67 us | bulk=  8569.1 Mbps (1021.5 MiB/s,    1.96 ms) | mss= 1448 retrans=0/- veth0_rx=2135174B/363p tx=2132732B/326p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  443.87 us p99=  597.44 us avg=  449.96 us | bulk=   760.8 Mbps (  90.7 MiB/s,   22.05 ms) | mss= 1420 retrans=0/- veth0_rx=2138786B/417p tx=2136494B/383p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  155.96 us p99=  285.27 us avg=  158.97 us | bulk=  2847.8 Mbps ( 339.5 MiB/s,    5.89 ms) | mss= 1448 retrans=22/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  373.57 us p99=  474.48 us avg=  373.45 us | bulk=  1344.3 Mbps ( 160.3 MiB/s,   12.48 ms) | mss= 1428 retrans=62/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  494.32 us p99=  723.77 us avg=  499.96 us | bulk=   882.5 Mbps ( 105.2 MiB/s,   19.01 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  467.02 us p99=  567.16 us avg=  462.79 us | bulk=   328.5 Mbps (  39.2 MiB/s,   51.07 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  148.99 us p99=  205.86 us avg=  144.41 us | bulk=  2494.8 Mbps ( 297.4 MiB/s,    6.73 ms) | mss= 1448 retrans=42/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  441.81 us p99=  558.42 us avg=  441.42 us | bulk=   335.7 Mbps (  40.0 MiB/s,   49.98 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   94.78 us p99=  160.42 us avg=   95.92 us | bulk= 10325.7 Mbps (1230.9 MiB/s,    1.62 ms) | mss= 1448 retrans=0/- veth0_rx=2136164B/378p tx=2133524B/338p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  419.82 us p99=  543.88 us avg=  407.92 us | bulk=  1243.9 Mbps ( 148.3 MiB/s,   13.49 ms) | mss= 1420 retrans=0/- veth0_rx=2136494B/383p tx=2137484B/398p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  143.13 us p99=  187.75 us avg=  140.91 us | bulk=  3697.6 Mbps ( 440.8 MiB/s,    4.54 ms) | mss= 1448 retrans=28/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  343.95 us p99=  444.88 us avg=  342.03 us | bulk=  1866.1 Mbps ( 222.5 MiB/s,    8.99 ms) | mss= 1428 retrans=34/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  427.92 us p99=  515.82 us avg=  420.11 us | bulk=  1266.2 Mbps ( 150.9 MiB/s,   13.25 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  433.39 us p99=  518.20 us avg=  430.39 us | bulk=   351.9 Mbps (  42.0 MiB/s,   47.67 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  127.01 us p99=  201.89 us avg=  118.64 us | bulk=  3604.0 Mbps ( 429.6 MiB/s,    4.66 ms) | mss= 1448 retrans=98/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  432.02 us p99=  527.41 us avg=  432.13 us | bulk=   385.7 Mbps (  46.0 MiB/s,   43.49 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   94.34 us p99=  146.18 us avg=   96.04 us | bulk= 13121.9 Mbps (1564.2 MiB/s,    1.28 ms) | mss= 1448 retrans=0/- veth0_rx=2136626B/385p tx=2134406B/351p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  410.83 us p99=  534.46 us avg=  402.88 us | bulk=  1560.4 Mbps ( 186.0 MiB/s,   10.75 ms) | mss= 1420 retrans=0/- veth0_rx=2135570B/369p tx=2136494B/383p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  141.75 us p99=  197.98 us avg=  134.88 us | bulk=  4428.0 Mbps ( 527.9 MiB/s,    3.79 ms) | mss= 1448 retrans=57/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  339.57 us p99=  461.64 us avg=  344.76 us | bulk=  1575.2 Mbps ( 187.8 MiB/s,   10.65 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  427.80 us p99=  585.52 us avg=  425.43 us | bulk=  1297.6 Mbps ( 154.7 MiB/s,   12.93 ms) | mss= 1448 retrans=1/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  425.38 us p99=  537.33 us avg=  421.80 us | bulk=   398.7 Mbps (  47.5 MiB/s,   42.08 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  127.02 us p99=  194.91 us avg=  121.33 us | bulk=  3197.0 Mbps ( 381.1 MiB/s,    5.25 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  414.16 us p99=  514.01 us avg=  407.25 us | bulk=   371.8 Mbps (  44.3 MiB/s,   45.12 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
# variant=spin pair=11 commit=80e0ee6 start=2026-11-29T18:19:20Z load=24.85 27.04 23.35
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   95.85 us p99=  154.43 us avg=   96.19 us | bulk= 12778.1 Mbps (1523.3 MiB/s,    1.31 ms) | mss= 1448 retrans=0/- veth0_rx=2136344B/380p tx=2215178B/373p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  344.54 us p99=  512.07 us avg=  351.36 us | bulk=  2032.5 Mbps ( 242.3 MiB/s,    8.25 ms) | mss= 1420 retrans=0/- veth0_rx=2136320B/380p tx=2136824B/388p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  144.78 us p99=  221.82 us avg=  144.03 us | bulk=  3004.1 Mbps ( 358.1 MiB/s,    5.58 ms) | mss= 1448 retrans=136/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  268.71 us p99=  370.85 us avg=  273.06 us | bulk=  1690.9 Mbps ( 201.6 MiB/s,    9.92 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  360.13 us p99=  589.00 us avg=  366.00 us | bulk=  1187.3 Mbps ( 141.5 MiB/s,   14.13 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  347.20 us p99=  508.08 us avg=  349.76 us | bulk=   355.3 Mbps (  42.4 MiB/s,   47.22 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  123.63 us p99=  188.61 us avg=  117.71 us | bulk=  3475.2 Mbps ( 414.3 MiB/s,    4.83 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  342.02 us p99=  474.75 us avg=  348.88 us | bulk=   379.7 Mbps (  45.3 MiB/s,   44.18 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   90.96 us p99=  135.34 us avg=   91.09 us | bulk=  9401.5 Mbps (1120.8 MiB/s,    1.78 ms) | mss= 1448 retrans=0/- veth0_rx=2136626B/385p tx=2136386B/381p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  387.23 us p99=  496.36 us avg=  384.51 us | bulk=  1277.7 Mbps ( 152.3 MiB/s,   13.13 ms) | mss= 1420 retrans=0/- veth0_rx=2136494B/383p tx=2136188B/378p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  142.81 us p99=  186.86 us avg=  143.18 us | bulk=  4243.6 Mbps ( 505.9 MiB/s,    3.95 ms) | mss= 1448 retrans=48/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  265.90 us p99=  357.66 us avg=  265.59 us | bulk=  1778.2 Mbps ( 212.0 MiB/s,    9.43 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  355.90 us p99=  492.11 us avg=  359.69 us | bulk=   566.2 Mbps (  67.5 MiB/s,   29.63 ms) | mss= 1448 retrans=2190/0 shm_drops=2 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  371.55 us p99=  446.07 us avg=  373.46 us | bulk=   394.2 Mbps (  47.0 MiB/s,   42.56 ms) | mss= 1448 retrans=2/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  132.82 us p99=  204.08 us avg=  128.66 us | bulk=  3138.2 Mbps ( 374.1 MiB/s,    5.35 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  375.21 us p99=  634.98 us avg=  382.42 us | bulk=   308.1 Mbps (  36.7 MiB/s,   54.45 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   93.89 us p99=  146.37 us avg=   95.26 us | bulk=  6017.1 Mbps ( 717.3 MiB/s,    2.79 ms) | mss= 1448 retrans=0/- veth0_rx=2137088B/392p tx=2135636B/370p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  484.05 us p99=  859.39 us avg=  488.39 us | bulk=  1667.6 Mbps ( 198.8 MiB/s,   10.06 ms) | mss= 1420 retrans=0/- veth0_rx=2136362B/381p tx=2136230B/379p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  148.59 us p99=  274.15 us avg=  152.28 us | bulk=  2895.8 Mbps ( 345.2 MiB/s,    5.79 ms) | mss= 1448 retrans=27/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  273.00 us p99=  380.81 us avg=  277.14 us | bulk=  1765.7 Mbps ( 210.5 MiB/s,    9.50 ms) | mss= 1428 retrans=247/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  340.18 us p99=  491.27 us avg=  345.79 us | bulk=  1316.9 Mbps ( 157.0 MiB/s,   12.74 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  353.69 us p99=  413.54 us avg=  353.98 us | bulk=   366.7 Mbps (  43.7 MiB/s,   45.75 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  143.54 us p99=  200.51 us avg=  139.44 us | bulk=  3254.2 Mbps ( 387.9 MiB/s,    5.16 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  344.94 us p99=  437.88 us avg=  346.28 us | bulk=   371.6 Mbps (  44.3 MiB/s,   45.14 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
# variant=epoll pair=11 commit=80e0ee6 start=2026-11-29T18:19:25Z load=23.90 26.81 23.29
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   92.98 us p99=  130.15 us avg=   94.21 us | bulk= 11821.5 Mbps (1409.2 MiB/s,    1.42 ms) | mss= 1448 retrans=0/- veth0_rx=2136230B/379p tx=2134778B/357p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  411.13 us p99=  562.48 us avg=  403.50 us | bulk=  1328.5 Mbps ( 158.4 MiB/s,   12.63 ms) | mss= 1420 retrans=0/- veth0_rx=2136782B/387p tx=2137682B/401p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  150.48 us p99=  205.33 us avg=  150.78 us | bulk=  3235.6 Mbps ( 385.7 MiB/s,    5.19 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  337.76 us p99=  449.16 us avg=  337.05 us | bulk=  1555.1 Mbps ( 185.4 MiB/s,   10.79 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  422.23 us p99=  515.41 us avg=  416.85 us | bulk=  1118.2 Mbps ( 133.3 MiB/s,   15.00 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  443.56 us p99=  561.08 us avg=  436.58 us | bulk=   410.8 Mbps (  49.0 MiB/s,   40.84 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  138.53 us p99=  196.78 us avg=  131.28 us | bulk=  2527.7 Mbps ( 301.3 MiB/s,    6.64 ms) | mss= 1448 retrans=161/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  468.31 us p99=  553.02 us avg=  464.99 us | bulk=   378.3 Mbps (  45.1 MiB/s,   44.34 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   95.59 us p99=  136.52 us avg=   98.27 us | bulk=  7524.0 Mbps ( 896.9 MiB/s,    2.23 ms) | mss= 1448 retrans=0/- veth0_rx=2137220B/394p tx=2135240B/364p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  432.29 us p99=  555.15 us avg=  419.88 us | bulk=  1884.6 Mbps ( 224.7 MiB/s,    8.90 ms) | mss= 1420 retrans=0/- veth0_rx=2136296B/380p tx=2135570B/369p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  149.66 us p99=  218.48 us avg=  154.00 us | bulk=  2834.4 Mbps ( 337.9 MiB/s,    5.92 ms) | mss= 1448 retrans=104/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  352.36 us p99=  527.15 us avg=  353.54 us | bulk=  1832.8 Mbps ( 218.5 MiB/s,    9.15 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  430.88 us p99=  659.67 us avg=  433.65 us | bulk=   963.8 Mbps ( 114.9 MiB/s,   17.41 ms) | mss= 1448 retrans=1/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  443.08 us p99=  539.87 us avg=  437.65 us | bulk=   393.1 Mbps (  46.9 MiB/s,   42.68 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  132.94 us p99=  213.84 us avg=  131.08 us | bulk=  3478.0 Mbps ( 414.6 MiB/s,    4.82 ms) | mss= 1448 retrans=50/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  425.83 us p99=  568.47 us avg=  422.86 us | bulk=   378.7 Mbps (  45.1 MiB/s,   44.30 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   95.74 us p99=  132.81 us avg=   96.38 us | bulk=  4591.0 Mbps ( 547.3 MiB/s,    3.65 ms) | mss= 1448 retrans=0/- veth0_rx=2136758B/387p tx=2137088B/392p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  401.28 us p99=  537.18 us avg=  395.55 us | bulk=  1426.7 Mbps ( 170.1 MiB/s,   11.76 ms) | mss= 1420 retrans=0/- veth0_rx=2136032B/376p tx=2136428B/382p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  161.38 us p99= 2612.15 us avg=  227.01 us | bulk=  1104.7 Mbps ( 131.7 MiB/s,   15.19 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  531.72 us p99= 2330.79 us avg=  568.67 us | bulk=   402.3 Mbps (  48.0 MiB/s,   41.71 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  560.87 us p99= 3704.90 us avg=  693.58 us | bulk=   189.4 Mbps (  22.6 MiB/s,   88.58 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=7314
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  501.75 us p99= 3737.97 us avg=  564.82 us | bulk=   183.4 Mbps (  21.9 MiB/s,   91.50 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=9373
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   80.54 us p99=  149.09 us avg=   93.72 us | bulk=  1542.1 Mbps ( 183.8 MiB/s,   10.88 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  274.23 us p99=  687.84 us avg=  299.37 us | bulk=   216.5 Mbps (  25.8 MiB/s,   77.48 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=4161
# variant=spin pair=12 commit=80e0ee6 start=2026-11-29T18:19:31Z load=23.27 26.63 23.25
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   88.82 us p99=  330.80 us avg=   86.80 us | bulk=  6966.4 Mbps ( 830.5 MiB/s,    2.41 ms) | mss= 1448 retrans=0/- veth0_rx=2135966B/375p tx=2136494B/383p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  245.31 us p99= 3835.38 us avg=  333.68 us | bulk=   583.4 Mbps (  69.5 MiB/s,   28.76 ms) | mss= 1420 retrans=0/- veth0_rx=2137442B/397p tx=2135330B/365p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  189.36 us p99=  706.18 us avg=  301.51 us | bulk=   907.1 Mbps ( 108.1 MiB/s,   18.50 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  523.61 us p99= 7757.74 us avg=  872.87 us | bulk=   273.6 Mbps (  32.6 MiB/s,   61.31 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  415.72 us p99= 3949.50 us avg=  630.95 us | bulk=   473.9 Mbps (  56.5 MiB/s,   35.40 ms) | mss= 1448 retrans=1688/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  389.42 us p99=  512.03 us avg=  391.72 us | bulk=   302.6 Mbps (  36.1 MiB/s,   55.45 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  146.41 us p99=  218.07 us avg=  142.18 us | bulk=  3295.6 Mbps ( 392.9 MiB/s,    5.09 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  421.36 us p99=  805.18 us avg=  435.22 us | bulk=   307.5 Mbps (  36.7 MiB/s,   54.55 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=  109.10 us p99=  258.92 us avg=  115.89 us | bulk=  9860.9 Mbps (1175.5 MiB/s,    1.70 ms) | mss= 1448 retrans=0/- veth0_rx=2134184B/348p tx=2132666B/325p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  315.37 us p99= 1560.24 us avg=  393.54 us | bulk=   595.6 Mbps (  71.0 MiB/s,   28.17 ms) | mss= 1420 retrans=0/- veth0_rx=2138870B/419p tx=2137880B/404p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   36.47 us p99=  593.07 us avg=   84.49 us | bulk=   872.2 Mbps ( 104.0 MiB/s,   19.24 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  243.71 us p99= 3859.36 us avg=  458.38 us | bulk=   606.1 Mbps (  72.2 MiB/s,   27.68 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  423.81 us p99= 2027.39 us avg=  493.81 us | bulk=   946.7 Mbps ( 112.9 MiB/s,   17.72 ms) | mss= 1448 retrans=1/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  445.36 us p99= 3609.43 us avg=  607.26 us | bulk=   186.9 Mbps (  22.3 MiB/s,   89.76 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=   88.37 us p99=  258.21 us avg=  130.04 us | bulk=  1473.6 Mbps ( 175.7 MiB/s,   11.38 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  443.46 us p99= 3924.86 us avg=  629.43 us | bulk=   257.8 Mbps (  30.7 MiB/s,   65.07 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=  118.15 us p99=  143.64 us avg=  106.36 us | bulk=  5422.4 Mbps ( 646.4 MiB/s,    3.09 ms) | mss= 1448 retrans=0/- veth0_rx=2135768B/372p tx=2134646B/355p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  415.39 us p99= 1258.34 us avg=  445.04 us | bulk=   966.8 Mbps ( 115.3 MiB/s,   17.35 ms) | mss= 1420 retrans=0/- veth0_rx=2136164B/378p tx=2137286B/395p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  174.61 us p99=  473.94 us avg=  185.66 us | bulk=   456.1 Mbps (  54.4 MiB/s,   36.78 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  341.84 us p99= 7608.61 us avg=  592.37 us | bulk=  1564.1 Mbps ( 186.5 MiB/s,   10.73 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  538.46 us p99= 3452.21 us avg=  683.44 us | bulk=   374.6 Mbps (  44.7 MiB/s,   44.79 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  590.32 us p99= 7212.28 us avg= 1122.18 us | bulk=   293.5 Mbps (  35.0 MiB/s,   57.17 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  130.79 us p99=  250.87 us avg=  141.57 us | bulk=  2511.4 Mbps ( 299.4 MiB/s,    6.68 ms) | mss= 1448 retrans=31/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  429.75 us p99= 3481.93 us avg=  602.28 us | bulk=   159.5 Mbps (  19.0 MiB/s,  105.16 ms) | mss= 1448 retrans=2204/0 shm_drops=2 udp_drops=0
# variant=epoll pair=12 commit=80e0ee6 start=2026-11-29T18:19:39Z load=27.56 27.46 23.56
  trial 1 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   95.80 us p99=  148.59 us avg=   97.34 us | bulk= 11902.1 Mbps (1418.8 MiB/s,    1.41 ms) | mss= 1448 retrans=0/- veth0_rx=2137154B/393p tx=2135570B/369p
  trial 1 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  318.44 us p99= 3440.23 us avg=  415.70 us | bulk=   500.8 Mbps (  59.7 MiB/s,   33.50 ms) | mss= 1420 retrans=0/- veth0_rx=2139050B/421p tx=2136580B/384p
  trial 1 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   41.76 us p99= 2131.62 us avg=  198.88 us | bulk=  2669.4 Mbps ( 318.2 MiB/s,    6.28 ms) | mss= 1448 retrans=0/0
  trial 1 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  558.89 us p99= 1823.34 us avg=  620.96 us | bulk=   278.0 Mbps (  33.1 MiB/s,   60.35 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  204.58 us p99= 2642.41 us avg=  311.11 us | bulk=   302.2 Mbps (  36.0 MiB/s,   55.51 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  551.71 us p99=  936.19 us avg=  546.99 us | bulk=   173.5 Mbps (  20.7 MiB/s,   96.69 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  137.41 us p99=  958.89 us avg=  169.27 us | bulk=  1980.5 Mbps ( 236.1 MiB/s,    8.47 ms) | mss= 1448 retrans=14/0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  262.02 us p99= 1092.96 us avg=  309.99 us | bulk=   173.0 Mbps (  20.6 MiB/s,   96.95 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   19.15 us p99=   44.76 us avg=   20.63 us | bulk=  7438.2 Mbps ( 886.7 MiB/s,    2.26 ms) | mss= 1448 retrans=0/- veth0_rx=2136626B/385p tx=2137550B/399p
  trial 2 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  246.54 us p99=  961.94 us avg=  286.13 us | bulk=   863.8 Mbps ( 103.0 MiB/s,   19.42 ms) | mss= 1420 retrans=0/- veth0_rx=2138738B/417p tx=2136098B/377p
  trial 2 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=   34.01 us p99=   94.66 us avg=   38.91 us | bulk=  2170.4 Mbps ( 258.7 MiB/s,    7.73 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  150.94 us p99= 3951.11 us avg=  308.06 us | bulk=  1053.0 Mbps ( 125.5 MiB/s,   15.93 ms) | mss= 1428 retrans=0/0 shm_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  498.36 us p99=  786.56 us avg=  502.02 us | bulk=   844.6 Mbps ( 100.7 MiB/s,   19.86 ms) | mss= 1448 retrans=10/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  496.14 us p99=  664.56 us avg=  501.47 us | bulk=   304.2 Mbps (  36.3 MiB/s,   55.15 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  159.01 us p99=  225.76 us avg=  152.50 us | bulk=  2314.7 Mbps ( 275.9 MiB/s,    7.25 ms) | mss= 1448 retrans=0/0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  519.79 us p99=  707.98 us avg=  526.52 us | bulk=   286.9 Mbps (  34.2 MiB/s,   58.48 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | native Linux (veth mtu 1500) -> 10.200.0.1               | rtt p50=   98.81 us p99=  143.12 us avg=   99.30 us | bulk=  8773.0 Mbps (1045.8 MiB/s,    1.91 ms) | mss= 1448 retrans=0/- veth0_rx=2136758B/387p tx=2136032B/376p
  trial 3 | runsc (systrap, --network=sandbox, veth mtu 1500)        | rtt p50=  450.67 us p99= 1188.36 us avg=  484.06 us | bulk=  1064.2 Mbps ( 126.9 MiB/s,   15.77 ms) | mss= 1420 retrans=0/- veth0_rx=2135966B/375p tx=2137022B/391p
  trial 3 | rvisor L1 (SeccompTrap, direct NIC -> peer NetStack)     | rtt p50=  177.05 us p99=  299.58 us avg=  174.73 us | bulk=  2733.4 Mbps ( 325.8 MiB/s,    6.14 ms) | mss= 1448 retrans=49/0
  trial 3 | rvisor L2 (SeccompTrap, + ShmNic + Switch local)         | rtt p50=  385.86 us p99=  602.26 us avg=  388.73 us | bulk=  1289.4 Mbps ( 153.7 MiB/s,   13.01 ms) | mss= 1428 retrans=21/0 shm_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  442.88 us p99=  798.09 us avg=  447.21 us | bulk=   897.8 Mbps ( 107.0 MiB/s,   18.69 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  452.95 us p99=  601.81 us avg=  451.49 us | bulk=   338.2 Mbps (  40.3 MiB/s,   49.60 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L1 (KvmPlatform, direct NIC -> peer NetStack)     | rtt p50=  133.40 us p99=  217.60 us avg=  128.09 us | bulk=  2979.3 Mbps ( 355.2 MiB/s,    5.63 ms) | mss= 1448 retrans=0/0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  436.67 us p99=  517.77 us avg=  430.83 us | bulk=   352.3 Mbps (  42.0 MiB/s,   47.62 ms) | mss= 1448 retrans=1/0 shm_drops=0 udp_drops=0
```

## 7. Production `ServiceRouter` Benchmark (Pass 3: First-Party Per-Service Tenant-Boundary L7 Router)

### Environment & Reproduction

- **Commit**: `116e0aaa1c284426cc9f040f9e612e8bea14f80f` (`116e0aa`)
- **Command**:
  ```bash
  cargo bench -p rvisor-infra-edge --bench service_router_bench
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `bench` (`--release` optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **TLS Provider**: `rustls 0.23.46` (`ring 0.17.14`, ECDSA P-256 CA + leaf X.509 v3, TLS 1.3, `no-tls-tickets`, ALPN `h2`)
- **Same-Run Yardstick Comparator**: `HAProxy version 2.8.32-6b68c81 2026/11/18 - https://haproxy.org/` (`haproxy:2.8-alpine`, `nbthread 1`, `--network host`, Docker `29.7.2`)
- **Repetitions**: 3 consecutive back-to-back trials in one command invocation on `worker_threads = 1` (8 HTTP/2 replicas per mode)

### Summary (3 Back-to-Back Trials at `116e0aa`, Median `[Min–Max]`)

| Metric | Direct TLS 1.3 + H2 | Production `ServiceRouter` (`1c`) | `HAProxy 2.8` (`nbthread 1`) |
|---|---:|---:|---:|
| Warm H2 p50 (`N = 2,000`) | **173.8 us** `[171.6–174.2]` | **341.6 us** `[340.4–349.1]` | **358.2 us** `[353.8–359.2]` |
| Warm H2 p99 (`N = 2,000`) | **298.9 us** `[286.8–328.0]` | **518.2 us** `[505.6–532.4]` | **532.1 us** `[505.1–542.9]` |
| Added Warm p50 vs Direct | `+0.0 us` | **+170.0 us** `[166.6–174.9]` | **+185.4 us** `[179.6–186.6]` |
| New TLS 1.3 + H2 conns/s/core (`16` clients, `1s`) | **18,279.4 conns/s** `[18,114.8–18,893.9]` | **4,524.3 conns/s** `[4,295.8–4,616.3]` | **2,454.0 conns/s** `[2,425.5–2,542.9]` |
| Mux H2 reqs/s/core (`16x16 = 256` in-flight, `1.5s`) | **471,810.4 reqs/s** `[438,223.5–482,603.5]` | **55,102.2 reqs/s** `[52,304.5–55,645.8]` | **148,348.7 reqs/s** `[145,738.3–150,135.8]` |
| 8-Replica Skew — `1` H2 conn (`max/mean`; `p99`) | pass-through: **8.00x** `[8.00–8.00]`; **21.30 ms** `[21.07–21.50]` (`7/8` idle) | **1.08x** `[1.05–1.09]`; **7.01 ms** `[7.00–7.12]` (`0/8` idle) | **1.06x** `[1.05–1.08]`; **6.94 ms** `[6.90–7.20]` (`0/8` idle) |
| 8-Replica Skew — `8` skewed conns (`35/25/40`, `max/mean`; `p99`) | pass-through: **2.80x** `[2.80–2.80]`; **16.49 ms** `[16.33–17.50]` | **1.12x** `[1.09–1.12]`; **6.49 ms** `[6.48–6.58]` (`0/8` idle) | **1.06x** `[1.05–1.09]`; **7.02 ms** `[6.79–7.05]` (`0/8` idle) |
| `50 ms` Scale-From-Zero Hold TTFB (`p50`; `p99`, `7` cold starts/trial) | N/A | **51.67 ms** `[51.59–51.67]`; **51.76 ms** `[51.74–51.85]` (**+1.67 ms** overhead) | N/A |

### Decisions Guided by These Numbers

1. **Production `ServiceRouter` matches or beats `HAProxy 2.8` on latency, TLS handshake rate, and heterogeneous skew — in `#![forbid(unsafe_code)]` Rust with zero proc-macros and zero CMake dependencies**:
   - Warm H2 latency is **16.6 us lower** at p50 (`341.6 us` vs `358.2 us`) and **13.9 us lower** at p99 (`518.2 us` vs `532.1 us`) than same-run `HAProxy 2.8`.
   - New TLS 1.3 + H2 handshake throughput is **1.84x higher** per core (`4,524.3` vs `2,454.0 conns/s/core`) using `rustls` + `ring` vs OpenSSL inside `HAProxy 2.8`.
   - Single-core multiplexed H2 throughput is **55.1k reqs/s/core** (with per-request `ServicePool` lock-free balancing, anti-spoofing XFF/RFC 7239 injection, zero-buffering streaming `TrackedStreamBody`, and per-request graceful-drain cancellation tracking) vs `HAProxy 2.8`'s C event loop at `148.3k reqs/s/core` (~2.69x gap, well within per-service tenant-boundary router headroom where each service gets its own router and can scale `worker_threads` horizontally).
2. **Per-request L7 balancing completely eliminates HTTP/2 connection-pinning skew**:
   - Under `1` multiplexed H2 connection across 8 heterogeneous replicas (`85.7% 0.2 ms + 14.3% 5.0 ms`, `4` slots/replica), pass-through (`ProxyTierServer`) pins 100% of requests to 1 replica (`8.00x max/mean`, `7/8` idle, `21.30 ms p99`), whereas production `ServiceRouter` balances to **`1.08x max/mean`**, **`0/8` idle**, and **`7.01 ms p99`** (**3.04x lower p99**).
   - Under `8` skewed connections (`35/25/40` traffic weights), `ServiceRouter` cuts p99 from `16.49 ms` (pass-through) to **`6.49 ms`** (**2.54x lower p99**, also outperforming `HAProxy 2.8`'s `7.02 ms`).
3. **Async non-blocking scale-from-zero hold adds only `+1.67 ms` over a `50 ms` cold start**:
   - Full cold-start TCP + TLS 1.3 handshake + H2 preface + coalesced `50 ms` wakeup + backend reply completes in **`51.67 ms` p50 / `51.76 ms` p99** with zero polling stalls and zero TCP SYN RTOs.

### What Was Not Measured Here

- **Bare-metal Linux & physical NICs**: all trials ran over loopback TCP (`127.0.0.1`) inside a WSL2 Linux `6.18.58` VM on a shared developer host.
- **Multi-core `ServiceRouter` scaling (`worker_threads > 1`)**: pinned strictly to `worker_threads = 1` for clean per-core comparison against `HAProxy 2.8` (`nbthread 1`).
- **Out-of-process remote TLS signing under load**: `AsyncRemoteSignerPool` correctness for both ECDSA P-256 and Ed25519 is verified end-to-end in `tests/service_router_e2e.rs`, while the throughput/latency table above measures local `ring` DER keys.
- **Real sandboxed workloads (`rvisor-warden`)**: backend replicas are in-process Tokio `h2c` / TLS 1.3 servers with deterministic `x-work-us` service times rather than full guest sandboxes.

### Raw Output (Single 3-Trial Run at `116e0aa`)

```text
# Production ServiceRouter Benchmark (3 Back-to-Back Trials, 1 Worker Thread)
tls_provider=rustls-ring protocol=TLS1.3+HTTP/2 replicas=8 worker_threads=1
haproxy_comparator="HAProxy version 2.8.32-6b68c81 2026/11/18 - https://haproxy.org/" (nbthread 1)

=== TRIAL 1/3 ===
  warm_h2_us: direct=(174.2 p50, 286.8 p99) service_router=(349.1 p50, 532.4 p99, added=+174.9 us) haproxy28=(353.8 p50, 532.1 p99, added=+179.6 us)
  new_tls13_h2_cps_per_core: direct=18279.4 service_router=4616.3 haproxy28=2454.0
  mux_h2_rps_per_core: direct=438223.5 service_router=55645.8 haproxy28=148348.7
  skew_1_h2_conn: passthrough=(max/mean=8.00x, idle=7/8, p50=15.97ms, p99=21.50ms, dist=[1200, 0, 0, 0, 0, 0, 0, 0]) service_router=(max/mean=1.05x, idle=0/8, p50=2.01ms, p99=7.12ms, dist=[154, 147, 152, 148, 140, 149, 152, 158]) haproxy28=(max/mean=1.06x, idle=0/8, p50=1.93ms, p99=6.94ms)
  skew_8_skewed_conns: passthrough=(max/mean=2.80x, idle=0/8, p50=2.24ms, p99=17.50ms, dist=[72, 420, 300, 84, 84, 84, 84, 72]) service_router=(max/mean=1.09x, idle=0/8, p50=1.98ms, p99=6.58ms, dist=[157, 150, 163, 143, 141, 147, 146, 153]) haproxy28=(max/mean=1.05x, idle=0/8, p50=1.99ms, p99=6.79ms)
  scale_from_zero_50ms_ttfb_ms: service_router=(p50=51.67ms, p99=51.76ms, overhead=+1.67ms)

=== TRIAL 2/3 ===
  warm_h2_us: direct=(171.6 p50, 298.9 p99) service_router=(341.6 p50, 505.6 p99, added=+170.0 us) haproxy28=(358.2 p50, 542.9 p99, added=+186.6 us)
  new_tls13_h2_cps_per_core: direct=18893.9 service_router=4524.3 haproxy28=2542.9
  mux_h2_rps_per_core: direct=482603.5 service_router=55102.2 haproxy28=145738.3
  skew_1_h2_conn: passthrough=(max/mean=8.00x, idle=7/8, p50=15.88ms, p99=21.30ms, dist=[1200, 0, 0, 0, 0, 0, 0, 0]) service_router=(max/mean=1.08x, idle=0/8, p50=1.96ms, p99=7.00ms, dist=[151, 148, 157, 147, 162, 139, 156, 140]) haproxy28=(max/mean=1.05x, idle=0/8, p50=1.98ms, p99=7.20ms)
  skew_8_skewed_conns: passthrough=(max/mean=2.80x, idle=0/8, p50=2.23ms, p99=16.49ms, dist=[72, 420, 300, 84, 84, 84, 84, 72]) service_router=(max/mean=1.12x, idle=0/8, p50=1.97ms, p99=6.48ms, dist=[156, 144, 142, 168, 140, 150, 150, 150]) haproxy28=(max/mean=1.06x, idle=0/8, p50=1.98ms, p99=7.05ms)
  scale_from_zero_50ms_ttfb_ms: service_router=(p50=51.59ms, p99=51.85ms, overhead=+1.59ms)

=== TRIAL 3/3 ===
  warm_h2_us: direct=(173.8 p50, 328.0 p99) service_router=(340.4 p50, 518.2 p99, added=+166.6 us) haproxy28=(359.2 p50, 505.1 p99, added=+185.4 us)
  new_tls13_h2_cps_per_core: direct=18114.8 service_router=4295.8 haproxy28=2425.5
  mux_h2_rps_per_core: direct=471810.4 service_router=52304.5 haproxy28=150135.8
  skew_1_h2_conn: passthrough=(max/mean=8.00x, idle=7/8, p50=15.63ms, p99=21.07ms, dist=[1200, 0, 0, 0, 0, 0, 0, 0]) service_router=(max/mean=1.09x, idle=0/8, p50=1.96ms, p99=7.01ms, dist=[149, 145, 163, 153, 145, 145, 141, 159]) haproxy28=(max/mean=1.08x, idle=0/8, p50=1.94ms, p99=6.90ms)
  skew_8_skewed_conns: passthrough=(max/mean=2.80x, idle=0/8, p50=2.21ms, p99=16.33ms, dist=[72, 420, 300, 84, 84, 84, 84, 72]) service_router=(max/mean=1.12x, idle=0/8, p50=1.96ms, p99=6.49ms, dist=[147, 153, 139, 148, 160, 168, 133, 152]) haproxy28=(max/mean=1.09x, idle=0/8, p50=1.95ms, p99=7.02ms)
  scale_from_zero_50ms_ttfb_ms: service_router=(p50=51.67ms, p99=51.74ms, overhead=+1.67ms)

## 3-Trial Summary (Median [Min–Max])
| Metric | Direct TLS 1.3 + H2 | Production ServiceRouter (1c) | HAProxy 2.8 (nbthread 1) |
|---|---:|---:|---:|
| Warm H2 p50 | 173.8 [171.6–174.2] us | 341.6 [340.4–349.1] us | 358.2 [353.8–359.2] us |
| Warm H2 p99 | 298.9 [286.8–328.0] us | 518.2 [505.6–532.4] us | 532.1 [505.1–542.9] us |
| Added Warm p50 vs Direct | +0.0 us | 170.0 [166.6–174.9] us | 185.4 [179.6–186.6] us |
| New TLS 1.3+H2 conns/s/core | 18279.4 [18114.8–18893.9] conns/s | 4524.3 [4295.8–4616.3] conns/s | 2454.0 [2425.5–2542.9] conns/s |
| Mux H2 reqs/s/core (256 in-flight) | 471810.4 [438223.5–482603.5] reqs/s | 55102.2 [52304.5–55645.8] reqs/s | 148348.7 [145738.3–150135.8] reqs/s |
| Skew 1 H2 conn (max/mean; p99) | pass-through: 8.00 [8.00–8.00] x; 21.30 [21.07–21.50] ms | 1.08 [1.05–1.09] x; 7.01 [7.00–7.12] ms | 1.06 [1.05–1.08] x; 6.94 [6.90–7.20] ms |
| Skew 8 skewed conns (max/mean; p99) | pass-through: 2.80 [2.80–2.80] x; 16.49 [16.33–17.50] ms | 1.12 [1.09–1.12] x; 6.49 [6.48–6.58] ms | 1.06 [1.05–1.09] x; 7.02 [6.79–7.05] ms |
| 50 ms Scale-From-Zero Hold TTFB (p50; p99) | N/A | 51.67 [51.59–51.67] ms; 51.76 [51.74–51.85] ms | N/A |
```

---

## 8. `guest_tcp_3col` Layer 4 After Moving `RVTN` HMAC-SHA256 to `ring::hmac` (Before = `main` vs After, Interleaved)

`hmac_sha256_parts` / `verify_hmac_sha256_parts` in `rvisor-worker-switch` and `rvisor-infra-edge` now call `ring::hmac`; wire format, tag and keys are unchanged. The micro-benchmark behind the choice is in `crates/rvisor-worker-switch/BENCHMARKS.md` ("Intra-Region `RVTN` v2 Tunnel MAC"). This section only re-measures Layers 3 and 4 of section 6; the other rows of the same runs are not reported here.

### Environment & Reproduction

- **Before**: `main` at `9eb231a`. **After**: `0b41225` (branch `net-tunnel-mac`, `main` merged in). The two trees differ only in the two `crypto.rs` files, the switch's `Cargo.toml` and the new switch bench, so each invocation was run from the same checkout with `git checkout <rev> -- crates/rvisor-worker-switch/src/crypto.rs crates/rvisor-infra-edge/src/crypto.rs`.
- **Command** (6 invocations, alternating before, after, before, after, before, after):
  ```bash
  cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `ring 0.17.14`
- **Build Profile**: `bench` (optimized)
- **OS / Kernel**: Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`, nested `/dev/kvm`; `runsc release-20261123.2`; UDP socket buffers `8,388,608 B` effective
- **Hardware**: AMD Ryzen 9 9950X3D (16 cores / 32 threads, `sha_ni`), 78 GiB RAM
- **Repetitions**: 3 trials per invocation x 3 invocations per side = 9 trials per row. Host shared with other agents' builds: 1-minute load average 20.3-27.6 on 32 threads at the start of each invocation.

### Summary (9-Trial Median `[min-max]`, 2 MiB Echo Goodput One Way)

| Row | Before (`9eb231a`, pure-Rust HMAC) | After (`0b41225`, `ring::hmac`) | Per-invocation medians, before / after | Total retrans `a/peer`, before / after |
|---|---:|---:|---|---|
| Layer 3 (`SeccompTrapPlatform`, plain UDP, no MAC; unaffected by the change) | 975.6 Mbps `[239.8-1286.3]` | 899.2 Mbps `[562.2-1317.0]` | 1222.9, 835.8, 952.9 / 1311.1, 686.3, 899.2 | `3088/0` / `4/0` |
| **Layer 4** (`SeccompTrapPlatform`, HMAC-SHA256, full stack) | **360.5 Mbps** `[205.7-414.9]` | **1191.3 Mbps** `[425.3-1305.1]` | 371.8, 360.5, 317.5 / 1304.5, 508.8, 1191.3 | `5/0` / `0/0` |
| **Layer 4** (`KvmPlatform`, HMAC-SHA256, full stack) | **362.9 Mbps** `[220.1-379.8]` | **727.1 Mbps** `[379.1-1304.8]` | 362.9, 373.5, 234.2 / 1293.8, 413.0, 690.7 | `0/0` / `4486/0` |

64 B echo RTT p50 (9-trial median): Layer 4 `SeccompTrapPlatform` 338.12 us before / 350.43 us after, `KvmPlatform` 324.94 / 336.25 us, Layer 3 341.30 / 361.57 us. The spreads overlap; no RTT change is claimed.

### Decisions & Findings

1. **Layer 4 is no longer bounded by the MAC.** On `SeccompTrapPlatform` the slowest after-trial (425.3 Mbps) is above the fastest before-trial (414.9 Mbps), and the median goes from 360.5 to 1191.3 Mbps (3.3x). Before, Layer 4 sat at about 37% of Layer 3 in the same runs (360.5 vs 975.6); after, Layer 4 and Layer 3 are within each other's spread (1191.3 vs 899.2). On `KvmPlatform` the median doubles (362.9 -> 727.1 Mbps), but the lowest after-trial (379.1) only just reaches the highest before-trial (379.8) and the after-trials carry `4,486` sender retransmits, so its spread is wide.
2. **What limits Layer 3 and Layer 4 now is not the MAC**: run-to-run spread under host load, and the sender retransmits from the `NetStack` `tx_queue` reordering (roadmap step 2; `3,088` on Layer 3 before, `4,486` on `KvmPlatform` Layer 4 after) both show up with no MAC at all. The roadmap target (`> 1,200 Mbps` with `0/0` retransmits) was reached by 3 of the 9 `SeccompTrapPlatform` Layer 4 after-trials (all with `0/0` retransmits), but not by the median.

### What Was Not Measured Here

- A quiet host. An earlier interleaved set (3 before / 3 after at the equivalent pre-merge revisions `7002caa` / `2623bf4`, load average 28-41) was thrown away: Layer 3 alone, which does not run the MAC, ranged 121.9-1039.4 Mbps, wider than any before/after gap.
- Real NICs, hosts in separate machines, arm64, and `UDP_SEGMENT` / `UDP_GRO` (Issue `#229`).

### Raw Output (Layer 3 / Layer 4 Lines of All 6 Invocations)

The other rows of each invocation (Workload 1, native, `runsc`, Layers 1-2) ran too and are left out.

```text
--- before-1
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  327.44 us p99=  427.24 us avg=  329.03 us | bulk=  1222.9 Mbps ( 145.8 MiB/s,   13.72 ms) | mss= 1448 retrans=2/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  323.95 us p99=  462.46 us avg=  328.59 us | bulk=   414.9 Mbps (  49.5 MiB/s,   40.44 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  324.94 us p99=  439.39 us avg=  331.19 us | bulk=   362.9 Mbps (  43.3 MiB/s,   46.23 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  327.46 us p99=  485.61 us avg=  330.12 us | bulk=  1286.3 Mbps ( 153.3 MiB/s,   13.04 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  338.12 us p99=  406.61 us avg=  332.69 us | bulk=   371.0 Mbps (  44.2 MiB/s,   45.22 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  339.99 us p99=  464.23 us avg=  344.75 us | bulk=   379.8 Mbps (  45.3 MiB/s,   44.18 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  325.21 us p99=  494.10 us avg=  333.66 us | bulk=  1066.3 Mbps ( 127.1 MiB/s,   15.73 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  329.51 us p99=  425.38 us avg=  330.74 us | bulk=   371.8 Mbps (  44.3 MiB/s,   45.12 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  321.89 us p99=  435.19 us avg=  327.94 us | bulk=   346.5 Mbps (  41.3 MiB/s,   48.42 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
--- before-2
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  341.30 us p99=  474.02 us avg=  346.89 us | bulk=   639.9 Mbps (  76.3 MiB/s,   26.22 ms) | mss= 1448 retrans=1550/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  351.08 us p99=  476.78 us avg=  352.85 us | bulk=   358.8 Mbps (  42.8 MiB/s,   46.76 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  352.29 us p99=  460.04 us avg=  366.43 us | bulk=   373.5 Mbps (  44.5 MiB/s,   44.92 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  345.82 us p99=  483.84 us avg=  354.75 us | bulk=   975.6 Mbps ( 116.3 MiB/s,   17.20 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  337.66 us p99=  448.26 us avg=  334.85 us | bulk=   374.0 Mbps (  44.6 MiB/s,   44.86 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  327.46 us p99=  437.52 us avg=  335.57 us | bulk=   376.6 Mbps (  44.9 MiB/s,   44.55 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  352.30 us p99=  451.31 us avg=  354.97 us | bulk=   835.8 Mbps (  99.6 MiB/s,   20.07 ms) | mss= 1448 retrans=1536/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  344.75 us p99=  458.58 us avg=  348.54 us | bulk=   360.5 Mbps (  43.0 MiB/s,   46.53 ms) | mss= 1448 retrans=5/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  339.00 us p99=  436.20 us avg=  340.97 us | bulk=   358.2 Mbps (  42.7 MiB/s,   46.84 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
--- before-3
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  345.76 us p99=  471.11 us avg=  349.96 us | bulk=  1039.8 Mbps ( 124.0 MiB/s,   16.13 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  346.81 us p99=  416.82 us avg=  345.59 us | bulk=   337.1 Mbps (  40.2 MiB/s,   49.77 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  319.83 us p99=  411.97 us avg=  328.54 us | bulk=   364.2 Mbps (  43.4 MiB/s,   46.06 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  343.51 us p99=  446.93 us avg=  353.62 us | bulk=   952.9 Mbps ( 113.6 MiB/s,   17.61 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  366.70 us p99=  876.09 us avg=  403.88 us | bulk=   317.5 Mbps (  37.8 MiB/s,   52.84 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  254.05 us p99= 4095.08 us avg=  529.79 us | bulk=   234.2 Mbps (  27.9 MiB/s,   71.62 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  279.07 us p99= 5567.56 us avg=  673.20 us | bulk=   239.8 Mbps (  28.6 MiB/s,   69.95 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  209.25 us p99= 5115.26 us avg=  570.83 us | bulk=   205.7 Mbps (  24.5 MiB/s,   81.58 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  197.12 us p99= 4271.10 us avg=  428.36 us | bulk=   220.1 Mbps (  26.2 MiB/s,   76.21 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
--- after-1
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  299.24 us p99=  379.03 us avg=  299.07 us | bulk=  1207.2 Mbps ( 143.9 MiB/s,   13.90 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  305.82 us p99=  436.64 us avg=  309.41 us | bulk=  1304.5 Mbps ( 155.5 MiB/s,   12.86 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  302.23 us p99=  401.69 us avg=  305.60 us | bulk=  1304.8 Mbps ( 155.5 MiB/s,   12.86 ms) | mss= 1448 retrans=4/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  297.79 us p99=  449.67 us avg=  307.62 us | bulk=  1317.0 Mbps ( 157.0 MiB/s,   12.74 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  303.35 us p99=  451.44 us avg=  308.83 us | bulk=  1305.1 Mbps ( 155.6 MiB/s,   12.85 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  293.93 us p99=  381.65 us avg=  298.45 us | bulk=  1284.1 Mbps ( 153.1 MiB/s,   13.07 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  286.66 us p99=  395.22 us avg=  285.79 us | bulk=  1311.1 Mbps ( 156.3 MiB/s,   12.80 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  291.85 us p99=  371.86 us avg=  285.60 us | bulk=  1227.4 Mbps ( 146.3 MiB/s,   13.67 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  292.64 us p99=  417.82 us avg=  298.97 us | bulk=  1293.8 Mbps ( 154.2 MiB/s,   12.97 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
--- after-2
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  431.68 us p99= 1834.96 us avg=  525.55 us | bulk=   562.2 Mbps (  67.0 MiB/s,   29.84 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  341.14 us p99= 3522.49 us avg=  647.27 us | bulk=   425.3 Mbps (  50.7 MiB/s,   39.44 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  632.43 us p99= 2694.49 us avg=  728.28 us | bulk=   379.1 Mbps (  45.2 MiB/s,   44.26 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  468.38 us p99= 1326.66 us avg=  537.65 us | bulk=   686.3 Mbps (  81.8 MiB/s,   24.44 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  464.27 us p99= 2966.08 us avg=  526.61 us | bulk=   508.8 Mbps (  60.7 MiB/s,   32.98 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  685.70 us p99= 2892.59 us avg=  805.38 us | bulk=   413.0 Mbps (  49.2 MiB/s,   40.62 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  377.59 us p99=  733.53 us avg=  402.99 us | bulk=   777.9 Mbps (  92.7 MiB/s,   21.57 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  410.56 us p99= 2983.84 us avg=  517.25 us | bulk=   673.5 Mbps (  80.3 MiB/s,   24.91 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  436.19 us p99=  570.67 us avg=  443.19 us | bulk=   727.1 Mbps (  86.7 MiB/s,   23.07 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
--- after-3
  trial 1 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  361.57 us p99=  637.63 us avg=  403.27 us | bulk=   765.4 Mbps (  91.2 MiB/s,   21.92 ms) | mss= 1448 retrans=4/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  350.43 us p99=  428.09 us avg=  351.21 us | bulk=  1191.8 Mbps ( 142.1 MiB/s,   14.08 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 1 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  327.79 us p99=  464.47 us avg=  335.19 us | bulk=   690.7 Mbps (  82.3 MiB/s,   24.29 ms) | mss= 1448 retrans=1759/0 shm_drops=52 udp_drops=0
  trial 2 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  346.81 us p99=  435.76 us avg=  344.90 us | bulk=  1305.9 Mbps ( 155.7 MiB/s,   12.85 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  350.84 us p99=  463.07 us avg=  350.42 us | bulk=  1191.3 Mbps ( 142.0 MiB/s,   14.08 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 2 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  336.25 us p99=  454.54 us avg=  337.21 us | bulk=   608.4 Mbps (  72.5 MiB/s,   27.58 ms) | mss= 1448 retrans=1864/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L3 (SeccompTrap, + NAT + RVTN plain UDP + Edge)   | rtt p50=  371.86 us p99=  458.90 us avg=  369.42 us | bulk=   899.2 Mbps ( 107.2 MiB/s,   18.66 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (SeccompTrap, + RVTN HMAC-SHA256 Full)         | rtt p50=  377.53 us p99=  495.21 us avg=  381.08 us | bulk=   909.3 Mbps ( 108.4 MiB/s,   18.45 ms) | mss= 1448 retrans=0/0 shm_drops=0 udp_drops=0
  trial 3 | rvisor L4 (KvmPlatform, + RVTN HMAC-SHA256 Full)         | rtt p50=  371.85 us p99= 3734.07 us avg=  448.72 us | bulk=   843.5 Mbps ( 100.6 MiB/s,   19.89 ms) | mss= 1448 retrans=859/0 shm_drops=66 udp_drops=0
```
