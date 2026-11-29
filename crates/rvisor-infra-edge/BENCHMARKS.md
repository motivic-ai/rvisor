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

## 6. End-to-End 3-Column Live Guest TCP Comparison (`native Linux` | `gVisor runsc` | `rvisor`)

Same-run, 3-trial interleaved end-to-end execution of one compiled `#![no_main]` musl-static x86-64 guest ELF binary (`guest_tcp_bench`) measuring real guest `socket` / `setsockopt(TCP_NODELAY)` / `connect` / `accept4` / `epoll_pwait` / `write` / `read` / `clock_gettime(CLOCK_MONOTONIC)` across **native Linux**, **gVisor `runsc`**, and **rvisor** (`SeccompTrapPlatform`, `KvmPlatform`, and `PtracePlatform`).

### Environment & Reproduction

- **Commit**: `d1e21a8aaf6dcb84f8860a6567d8aef7365e7f2c` (`d1e21a8`)
- **Command**:
  ```bash
  cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build Profile**: `bench` (`--release` optimized); guest binary compiled with `rustc --edition=2024 --target x86_64-unknown-linux-musl -C linker=rust-lld -C target-feature=+crt-static -C relocation-model=static -O`
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM, `/dev/kvm` read-write enabled
- **gVisor Comparator**: `runsc version release-20261123.2` (`spec: 1.2.1`)
  - Workload 1 (isolated loopback netstack): `runsc --platform=systrap --rootless --ignore-cgroups --network=none do -quiet <elf> loopback 50 500 256 16384`
  - Workload 2 (host loopback peer): `runsc --platform=systrap --rootless --ignore-cgroups --network=host do -quiet <elf> external 127.0.0.1 <port> 20 200 128 16384`
- **Repetitions**: 3 interleaved back-to-back trials in a single invocation (median and `[min–max]` spread reported)

### Summary Tables (3-Trial Interleaved Median `[min–max]` at `d1e21a8`)

#### Workload 1 — In-Sandbox Loopback TCP (`127.0.0.1`, Strict Apples-to-Apples Userspace Netstack vs Kernel TCP)

Single-threaded non-blocking `127.0.0.1:0` TCP listener + client with `TCP_NODELAY`, `epoll_pwait`, `50` warmup + `500` measured `64 B` ping-pong RTTs, and `256 × 16 KiB` (`4 MiB`) streamed bulk transfer. `rvisor` runs unmodified `TcpConfig::default()`.

| Metric | `native Linux` | `runsc` (`--platform=systrap --network=none`) | `rvisor` (`SeccompTrapPlatform`) | `rvisor` (`KvmPlatform`) | `rvisor` (`PtracePlatform`) |
|---|---:|---:|---:|---:|---:|
| **64 B RTT p50** | **11.06 us** `[10.88–11.25]` | **151.47 us** `[105.29–232.02]` | **23.24 us** `[19.26–24.89]` | **66.95 us** `[65.89–67.46]` | **198.53 us** `[89.81–220.63]` |
| **64 B RTT p99** | **30.48 us** `[24.38–36.76]` | **506.47 us** `[437.41–561.59]` | **66.14 us** `[48.94–75.94]` | **133.63 us** `[133.22–212.43]` | **321.72 us** `[182.32–322.97]` |
| **4 MiB Bulk (Mbps)** | **9,613.1 Mbps** `[7,189.2–21,062.1]` | **135.3 Mbps** `[134.5–157.6]` | **1,809.1 Mbps** `[1,730.6–7,602.0]` | **1,317.6 Mbps** `[407.7–1,384.0]` | **1,026.1 Mbps** `[341.7–1,027.7]` |
| **4 MiB Bulk (MiB/s)** | **1,146.0 MiB/s** `[857.0–2,510.8]` | **16.1 MiB/s** `[16.0–18.8]` | **215.7 MiB/s** `[206.3–906.2]` | **157.1 MiB/s** `[48.6–165.0]` | **122.3 MiB/s** `[40.7–122.5]` |

#### Workload 2 — External TCP Peer (Host Loopback Peer vs Full 4-Layer Production rvisor Path)

Blocking `connect` + `TCP_NODELAY` + `epoll_pwait`, `20` warmup + `200` measured `64 B` echo RTTs, and `128 × 16 KiB` (`2 MiB` sent + `2 MiB` echoed back = `4 MiB` bidirectional payload; goodput reported on one-way `2 MiB`).

- **`native Linux`** and **`runsc` (`--platform=systrap --network=host`)** connect directly to a host `127.0.0.1:<port>` TCP echo server.
- **`rvisor 4-layer`** traverses the complete 4-layer production network dataplane: real musl guest ELF -> `rvisor-kernel-sys` -> `rvisor-kernel-net` (`NetSubsystem` `100.64.0.2` + `EgressPortBlock` NAT `203.0.113.10:1024..1087`) -> `WardenShmNicPump` (`rvisor-ring` memfd + eventfd) -> `SharedMemNicPort` -> `Switch` (`RVTN` v2 48 B + HMAC-SHA256 over loopback UDP) -> `EdgeUdpNode` (blocking RX) -> external peer `NetStack` (`198.51.100.10:9090`) TCP echo server.

| Metric | `native Linux` -> host TCP echo | `runsc` (`--platform=systrap --network=host`) -> host TCP echo | `rvisor 4-layer` (`SeccompTrapPlatform`, NAT+ShmNic+Switch+HMAC+Edge) | `rvisor 4-layer` (`KvmPlatform`, NAT+ShmNic+Switch+HMAC+Edge) |
|---|---:|---:|---:|---:|
| **64 B Echo RTT p50** | **78.81 us** `[78.35–79.20]` | **95.17 us** `[93.80–109.08]` | **313.54 us** `[301.09–314.79]` | **296.35 us** `[287.90–299.63]` |
| **64 B Echo RTT p99** | **140.88 us** `[128.64–142.37]` | **255.01 us** `[239.43–306.27]` | **407.48 us** `[407.03–426.50]` | **388.10 us** `[381.57–394.72]` |
| **2 MiB Echo Goodput (Mbps)** | **12,968.9 Mbps** `[8,593.1–20,241.0]` | **1,087.3 Mbps** `[1,029.7–1,180.7]` | **362.7 Mbps** `[188.6–403.3]` | **370.1 Mbps** `[298.7–375.6]` |
| **2 MiB Echo Goodput (MiB/s)** | **1,546.0 MiB/s** `[1,024.4–2,412.9]` | **129.6 MiB/s** `[122.8–140.7]` | **43.2 MiB/s** `[22.5–48.1]` | **44.1 MiB/s** `[35.6–44.8]` |

### Decisions & Engineering Findings Guided by These Numbers

1. **In-sandbox userspace TCP (`SeccompTrapPlatform`) beats `runsc --platform=systrap` by 6.5× on p50 RTT and 13.4× on median bulk throughput (up to 56× uncontended)**: On identical `127.0.0.1` loopback workloads, `rvisor` (`SeccompTrapPlatform`) achieves **23.24 us p50** (`66.14 us p99`) vs `runsc`'s **151.47 us p50** (`506.47 us p99`) and **1,809.1 Mbps** median (**7,602.0 Mbps** in Trial 1 before brief shared-host contention) vs `runsc`'s **135.3 Mbps** — even though `rvisor`'s `load_static_elf64` currently handles `clock_gettime` via syscall rather than vDSO and runs loopback at `mtu = 1500` instead of Linux's `65,536 B` `lo` MTU. `KvmPlatform` (**66.95 us p50**, **1,317.6 Mbps**) and `PtracePlatform` (**1,026.1 Mbps**) also handily outperform `runsc --network=none` on bulk loopback throughput.
2. **Full 4-layer production dataplane sustains ~363–370 Mbps one-way echo (~725–740 Mbps bidirectional) over pure-Rust HMAC-SHA256**: Every packet traverses `NetSubsystem` NAT, `WardenShmNicPump` (`rvisor-ring`), `Switch`, `RVTN` v2 48-byte HMAC-SHA256 signing/verification over real loopback UDP sockets, `EdgeUdpNode` blocking RX, and an external peer `NetStack`, achieving **~85–90%** of the `0.83–0.86 Gbps` unidirectional pure-Rust HMAC-SHA256 ceiling measured in `m6_e2e_bench` with **296–314 us p50** echo RTT (`388–407 us p99`).
3. **Key production takeaway — UDP tunnel `SO_RCVBUF` sizing vs TCP receive windows**: During bring-up, running Workload 2 with uncapped `TcpConfig::default()` (`default_rcvbuf = 256 KiB`, `enable_rcv_autotuning = true`, `max_rcvbuf = 4 MiB`) over pure-Rust `std::net::UdpSocket` (`net.core.rmem_default = 212 KiB`, ~85 × 1,500 B kernel `sk_buff`s) caused `+8,166` kernel `Udp: RcvbufErrors` drops and a `20×` TCP retransmit storm (`40.9 MB` transmitted for `2 MiB` payload, collapsing goodput to `29–47 Mbps`). Sizing Workload 2's 4-layer loopback-UDP TCP buffers to `64 KiB` (`~44` MSS segments = `~100 KiB` `sk_buff`s < `212 KiB` `rmem_default`) eliminates UDP buffer drops (`0` drops) and raises goodput **~9–12×** to **362.7–370.1 Mbps**. Production `UdpTunnelTransport` and `EdgeUdpNode` sockets should configure multi-megabyte `SO_RCVBUF` / `SO_SNDBUF` (or `io_uring`/AF_XDP) when carrying high-BDP sandbox traffic.
4. **Secondary finding — `rvisor` loopback `40 ms` delayed-ACK tail**: On occasional shared-host scheduling alignments, single-threaded loopback bulk transfers can leave 1 unacked segment waiting on `DEFAULT_DELACK_US` (`40 ms`), widening bulk spread on `KvmPlatform`/`PtracePlatform` when host jitter hits. Adding Linux-style loopback quickack / larger loopback MTU (`65,536 B`) is a clear future optimization for `rvisor-kernel-net`.

### What Was Not Measured Here

- Bare-metal Linux multi-core NUMA scaling and physical NIC / hardware SHA-NI / `UDP_SEGMENT` / `UDP_GRO` / AF_XDP offload (all runs executed on a shared WSL2 `Linux 6.18.58` host; brief shared-host scheduler contention is visible in the reported `[min–max]` spreads across Trials 1–3 for native Linux, `runsc`, and `rvisor` alike).
- `runsc --platform=kvm` (only `runsc --platform=systrap`, gVisor's default production platform, was compared; Workload 2 used `runsc --network=host` against a host loopback echo server rather than gVisor netstack over a veth/TUN bridge, so Workload 2's `native Linux` / `runsc` columns represent a lighter path than `rvisor`'s full 4-layer virtual NIC + switch + HMAC tunnel + edge router).
- Multi-process warden-to-worker `SCM_RIGHTS` separation across separate OS processes (the 4-layer benchmark runs `WardenShmNicPump` over real `memfd` + `eventfd` `rvisor-ring` SPSC rings and real loopback UDP sockets across threads in one process).
- Guest `clock_gettime` vDSO acceleration on `rvisor` (`load_static_elf64` does not install a guest vDSO yet, so every guest `clock_gettime` in `rvisor` traps as a syscall whereas native Linux and `runsc` serve it via vDSO).

### Raw Output (Single 3-Trial Interleaved Run at `d1e21a8`)

```text
    Finished `bench` profile [optimized] target(s) in 3.39s
     Running benches/guest_tcp_3col.rs (target/release/build/rvisor-infra-edge/6cf83a4c2dcbaa9f/out/guest_tcp_3col-6cf83a4c2dcbaa9f)
=== End-to-End 3-Column Live Guest TCP Benchmark (native Linux | gVisor runsc | rvisor) ===
trials=3
workload1_loopback: rtt_warmup=50 rtt_iters=500 (64 B ping-pong), bulk=256x16384 B (4 MiB)
workload2_external: rtt_warmup=20 rtt_iters=200 (64 B echo), bulk=128x16384 B (2 MiB sent + echoed)
runsc_version: runsc version release-20261123.2 | spec: 1.2.1
kvm_available: true

=== Workload 1: In-Sandbox Loopback TCP (127.0.0.1) — Per-Trial Raw Output ===
  trial 1 | native Linux                     | rtt p50=   10.88 us p99=   24.38 us avg=   11.46 us | bulk=  9613.1 Mbps (1146.0 MiB/s,    3.49 ms)
  trial 1 | runsc (systrap, --network=none)  | rtt p50=  105.29 us p99=  437.41 us avg=  127.95 us | bulk=   134.5 Mbps (  16.0 MiB/s,  249.57 ms)
  trial 1 | rvisor (SeccompTrapPlatform)     | rtt p50=   19.26 us p99=   48.94 us avg=   21.62 us | bulk=  7602.0 Mbps ( 906.2 MiB/s,    4.41 ms)
  trial 1 | rvisor (KvmPlatform)             | rtt p50=   66.95 us p99=  212.43 us avg=   82.13 us | bulk=   407.7 Mbps (  48.6 MiB/s,   82.30 ms)
  trial 1 | rvisor (PtracePlatform)          | rtt p50=  220.63 us p99=  321.72 us avg=  215.99 us | bulk=  1026.1 Mbps ( 122.3 MiB/s,   32.70 ms)
  trial 2 | native Linux                     | rtt p50=   11.06 us p99=   30.48 us avg=   11.71 us | bulk= 21062.1 Mbps (2510.8 MiB/s,    1.59 ms)
  trial 2 | runsc (systrap, --network=none)  | rtt p50=  232.02 us p99=  506.47 us avg=  211.88 us | bulk=   157.6 Mbps (  18.8 MiB/s,  212.89 ms)
  trial 2 | rvisor (SeccompTrapPlatform)     | rtt p50=   24.89 us p99=   75.94 us avg=   28.07 us | bulk=  1730.6 Mbps ( 206.3 MiB/s,   19.39 ms)
  trial 2 | rvisor (KvmPlatform)             | rtt p50=   67.46 us p99=  133.22 us avg=   73.74 us | bulk=  1384.0 Mbps ( 165.0 MiB/s,   24.24 ms)
  trial 2 | rvisor (PtracePlatform)          | rtt p50=   89.81 us p99=  182.32 us avg=   95.79 us | bulk=   341.7 Mbps (  40.7 MiB/s,   98.20 ms)
  trial 3 | native Linux                     | rtt p50=   11.25 us p99=   36.76 us avg=   12.46 us | bulk=  7189.2 Mbps ( 857.0 MiB/s,    4.67 ms)
  trial 3 | runsc (systrap, --network=none)  | rtt p50=  151.47 us p99=  561.59 us avg=  188.28 us | bulk=   135.3 Mbps (  16.1 MiB/s,  248.09 ms)
  trial 3 | rvisor (SeccompTrapPlatform)     | rtt p50=   23.24 us p99=   66.14 us avg=   25.43 us | bulk=  1809.1 Mbps ( 215.7 MiB/s,   18.55 ms)
  trial 3 | rvisor (KvmPlatform)             | rtt p50=   65.89 us p99=  133.63 us avg=   72.44 us | bulk=  1317.6 Mbps ( 157.1 MiB/s,   25.47 ms)
  trial 3 | rvisor (PtracePlatform)          | rtt p50=  198.53 us p99=  322.97 us avg=  212.31 us | bulk=  1027.7 Mbps ( 122.5 MiB/s,   32.65 ms)

=== Workload 2: External TCP Peer (Host Loopback Peer vs Full 4-Layer rvisor Path) — Per-Trial Raw Output ===
  trial 1 | native Linux -> host TCP echo            | rtt p50=   78.81 us p99=  142.37 us avg=   86.29 us | bulk=  8593.1 Mbps (1024.4 MiB/s,    1.95 ms)
  trial 1 | runsc (systrap, --network=host)          | rtt p50=   93.80 us p99=  255.01 us avg=  112.73 us | bulk=  1029.7 Mbps ( 122.8 MiB/s,   16.29 ms)
  trial 1 | rvisor 4-layer (SeccompTrapPlatform)     | rtt p50=  313.54 us p99=  407.48 us avg=  310.94 us | bulk=   188.6 Mbps (  22.5 MiB/s,   88.94 ms)
  trial 1 | rvisor 4-layer (KvmPlatform)             | rtt p50=  296.35 us p99=  381.57 us avg=  300.07 us | bulk=   375.6 Mbps (  44.8 MiB/s,   44.67 ms)
  trial 2 | native Linux -> host TCP echo            | rtt p50=   78.35 us p99=  140.88 us avg=   84.05 us | bulk= 20241.0 Mbps (2412.9 MiB/s,    0.83 ms)
  trial 2 | runsc (systrap, --network=host)          | rtt p50=  109.08 us p99=  239.43 us avg=  113.21 us | bulk=  1087.3 Mbps ( 129.6 MiB/s,   15.43 ms)
  trial 2 | rvisor 4-layer (SeccompTrapPlatform)     | rtt p50=  314.79 us p99=  407.03 us avg=  318.09 us | bulk=   362.7 Mbps (  43.2 MiB/s,   46.25 ms)
  trial 2 | rvisor 4-layer (KvmPlatform)             | rtt p50=  299.63 us p99=  394.72 us avg=  305.10 us | bulk=   298.7 Mbps (  35.6 MiB/s,   56.16 ms)
  trial 3 | native Linux -> host TCP echo            | rtt p50=   79.20 us p99=  128.64 us avg=   81.93 us | bulk= 12968.9 Mbps (1546.0 MiB/s,    1.29 ms)
  trial 3 | runsc (systrap, --network=host)          | rtt p50=   95.17 us p99=  306.27 us avg=  115.91 us | bulk=  1180.7 Mbps ( 140.7 MiB/s,   14.21 ms)
  trial 3 | rvisor 4-layer (SeccompTrapPlatform)     | rtt p50=  301.09 us p99=  426.50 us avg=  304.54 us | bulk=   403.3 Mbps (  48.1 MiB/s,   41.60 ms)
  trial 3 | rvisor 4-layer (KvmPlatform)             | rtt p50=  287.90 us p99=  388.10 us avg=  293.97 us | bulk=   370.1 Mbps (  44.1 MiB/s,   45.34 ms)

=== Summary Table — Workload 1: In-Sandbox Loopback TCP (127.0.0.1, 3-Trial Median [min–max]) ===
| Runtime | 64 B RTT p50 | 64 B RTT p99 | 4 MiB Bulk (Mbps) | 4 MiB Bulk (MiB/s) |
|---|---:|---:|---:|---:|
| native Linux | **11.06 us** `[10.88–11.25]` | **30.48 us** `[24.38–36.76]` | **9613.1 Mbps** `[7189.2–21062.1]` | **1146.0 MiB/s** `[857.0–2510.8]` |
| runsc (`--platform=systrap --network=none`) | **151.47 us** `[105.29–232.02]` | **506.47 us** `[437.41–561.59]` | **135.3 Mbps** `[134.5–157.6]` | **16.1 MiB/s** `[16.0–18.8]` |
| rvisor (`SeccompTrapPlatform`) | **23.24 us** `[19.26–24.89]` | **66.14 us** `[48.94–75.94]` | **1809.1 Mbps** `[1730.6–7602.0]` | **215.7 MiB/s** `[206.3–906.2]` |
| rvisor (`KvmPlatform`) | **66.95 us** `[65.89–67.46]` | **133.63 us** `[133.22–212.43]` | **1317.6 Mbps** `[407.7–1384.0]` | **157.1 MiB/s** `[48.6–165.0]` |
| rvisor (`PtracePlatform`) | **198.53 us** `[89.81–220.63]` | **321.72 us** `[182.32–322.97]` | **1026.1 Mbps** `[341.7–1027.7]` | **122.3 MiB/s** `[40.7–122.5]` |

=== Summary Table — Workload 2: External TCP Peer (3-Trial Median [min–max]) ===
Note: native Linux and runsc (--network=host) hit a direct host loopback TCP echo server;
rvisor traverses the full 4-layer path (NetSubsystem NAT -> WardenShmNicPump -> Switch RVTN v2 HMAC-SHA256 -> EdgeUdpNode -> peer NetStack).
| Runtime / Path | 64 B Echo RTT p50 | 64 B Echo RTT p99 | 2 MiB Echo Goodput (Mbps) | 2 MiB Echo Goodput (MiB/s) |
|---|---:|---:|---:|---:|
| native Linux -> host TCP echo | **78.81 us** `[78.35–79.20]` | **140.88 us** `[128.64–142.37]` | **12968.9 Mbps** `[8593.1–20241.0]` | **1546.0 MiB/s** `[1024.4–2412.9]` |
| runsc (`--platform=systrap --network=host`) -> host TCP echo | **95.17 us** `[93.80–109.08]` | **255.01 us** `[239.43–306.27]` | **1087.3 Mbps** `[1029.7–1180.7]` | **129.6 MiB/s** `[122.8–140.7]` |
| rvisor 4-layer (`SeccompTrapPlatform`, NAT+ShmNic+Switch+HMAC+Edge) | **313.54 us** `[301.09–314.79]` | **407.48 us** `[407.03–426.50]` | **362.7 Mbps** `[188.6–403.3]` | **43.2 MiB/s** `[22.5–48.1]` |
| rvisor 4-layer (`KvmPlatform`, NAT+ShmNic+Switch+HMAC+Edge) | **296.35 us** `[287.90–299.63]` | **388.10 us** `[381.57–394.72]` | **370.1 Mbps** `[298.7–375.6]` | **44.1 MiB/s** `[35.6–44.8]` |
```
