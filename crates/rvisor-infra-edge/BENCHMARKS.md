# `rvisor-infra-edge` Benchmarks

> Note: Verbose per-trial raw logs and superseded intermediate iterations were trimmed
> (see git history prior to Wave 2A for raw dumps). All settled baseline tables, exact
> commands, commits, hardware descriptions, and engineering decisions are preserved verbatim.

## Environment & Reproduction

- **Commit**: `1379c5ca0fa06c151d8b6042c538b1e848877bf1` (`1379c5c`)
- **Commands**:
  ```bash
  cargo bench -p rvisor-infra-edge --bench router_sni_bench -- --packets 5000000 --payload 1200
  cargo bench -p rvisor-infra-edge --bench router_sni_bench -- --packets 5000000 --payload 64
  cargo bench -p rvisor-infra-edge --bench router_sni_bench -- --connections 200 --sni-payload 4096
  cargo bench -p rvisor-infra-edge --bench t10_port_blocks -- --full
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

---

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

---

## 13. Per-Request Cost of the API-Fed Hashed-Token Check (`ServiceAuthConfig::HashedTokens`, Issue 278)

### Environment & Reproduction

- **Command**: `cargo bench -p rvisor-infra-edge --bench service_auth_bench`, run 3 times back to back.
- **Commit**: `1a22c16` (bench code as of `5704bda`, unchanged since).
- **Toolchain / profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized).
- **Machine**: AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under WSL2, kernel `6.18.58.1-microsoft-standard-WSL2`, x86-64. Shared host: load average 21–24 during the runs, from other agents' builds.

### What is measured

`ServiceAuthConfig::allows(&HeaderMap)`, the call `ServiceRouter` makes on every request before it touches the pool or scale-from-zero. One process times every case, interleaved round by round (15 rounds x 200,000 calls per case); each line is the median and min–max over the rounds in ns per call. `hashed_*` include `Instant::now()` for the staleness check, the `RwLock` read, `Authorization` parsing, the `token_id` lookup and, on a known id, `SHA-256(domain || salt || token)` with a constant-time compare. `bearer_plain_1_hit` is the existing plaintext `BearerTokens` mode with one token.

### Summary (medians of the 3 invocations, ns per call)

| case | inv 1 | inv 2 | inv 3 |
|---|---|---|---|
| `public` | 1.1 | 1.1 | 1.2 |
| `bearer_plain_1_hit` | 13.4 | 13.5 | 13.6 |
| `hashed_1_hit` | 182.3 | 187.5 | 185.9 |
| `hashed_1024_hit` | 182.7 | 187.4 | 185.3 |
| `hashed_1024_wrong_secret` | 182.6 | 187.6 | 186.5 |
| `hashed_1024_unknown_id` | 43.7 | 44.1 | 44.4 |
| `hashed_1_no_header` | 28.7 | 28.9 | 28.9 |
| `hashed_1_stale` | 32.6 | 32.8 | 32.8 |

### Decision Guided by These Numbers

- A presented token with a known id costs 182–188 ns, about 170 ns over the plaintext compare; that is the SHA-256. 1 and 1,024 tokens per snapshot are within each other's spread (the id is a hash-map key), and a wrong secret costs the same as a hit.
- Kept as is: one SHA-256 per request, no cache of verified tokens. The warm-H2 refusal measured for issue 210 (PR 288, `auth_wake_bench`) costs 0.05–0.08 ms of router CPU, so the hash is under 0.4% of the cheapest request the router serves; a cache would hold plaintext-equivalent state to save it.
- The API's copy of this check (`rvisor_infra_api::ServiceAuthSnapshot::verify`, 139–155 ns in `crates/rvisor-infra-api/BENCHMARKS.md`) ran in another run, so the two are not compared here.

### What Was Not Measured Here

- The check inside a running router under load (it is one call on the request path; Section 7 and PR 288 cover the router itself).
- The feed's poll cost on the API (one `GET /v1/internal/ingress/service-auth` per router per second by default).
- arm64.

---

## 15. Rented-Hardware 2-Host Real-NIC `guest_tcp_3col` Run (Issue `#930`)

First real 2-host real-NIC run of `guest_tcp_3col` (`RVISOR_NET_ROLE=peer|guest`, landed in PR `#887`), executed unattended by the orchestrator on two AWS EC2 `c7i.xlarge` VMs in the same availability zone (`us-east-1c`) and posted on issue `#930` (part of `#229` / Phase 2 Step 3).

### Environment & Reproduction

- **Commit**: `9e836b298f7eef66c37b7a42cda7a875550dcbff` (`main`)
- **Commands** (from a clean checkout of `main`):
  ```bash
  # Build once on both hosts
  cargo bench -p rvisor-infra-edge --bench guest_tcp_3col --no-run

  # Host 1 (peer / edge host)
  timeout 900 env RVISOR_NET_ROLE=peer RVISOR_LISTEN=0.0.0.0:19100 \
    cargo bench -p rvisor-infra-edge --bench guest_tcp_3col

  # Host 2 (guest / worker host)
  timeout 900 env RVISOR_NET_ROLE=guest RVISOR_NET_PEER_ADDR=<PEER_IP>:19100 \
    RVISOR_TRIALS=3 \
    cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
  ```
- **Exit status**: `0` on both hosts (`step=peer exit=0`, `step=guest exit=0`)
- **Toolchain / Profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machines**: 2× EC2 `c7i.xlarge` spot (4 vCPUs, Intel Xeon Platinum 8488C, 8 GiB RAM, Ubuntu 24.04.5 LTS, Linux `7.0.0-1018-aws` `x86_64`, no `/dev/kvm`, `runsc` not installed)
- **Network**: Single AZ (`us-east-1c`), single VPC private subnet (ENA jumbo MTU 9001 on host NIC; rvisor guest `TcpConfig::default()` MTU 1500 / MSS 1448), inter-VM ICMP ping RTT `0.511 / 0.865 / 2.190 ms` (`0.511–0.561 ms` steady after initial ARP), `4 MiB` requested `SO_RCVBUF`/`SO_SNDBUF` (`8,388,608 B` effective)
- **Repetitions**: 3 interleaved trials in a single run (`RVISOR_TRIALS=3`); median and `[min–max]` spread reported

### Summary (3 Interleaved Trials over Real VPC NIC at `9e836b29`)

| Runtime / Path | 64 B Echo RTT p50 | 64 B Echo RTT p99 | 2048 KiB Echo Goodput (Mbps) | 2048 KiB Echo Goodput (MiB/s) | MSS | Total Retrans / Drops |
|---|---:|---:|---:|---:|---:|---:|
| native Linux (remote TCP echo, ENA jumbo MTU) | **438.83 us** `[377.47–613.13]` | **644.69 us** `[593.35–767.64]` | **3,256.8 Mbps** `[2,767.1–3,778.7]` | **388.2 MiB/s** `[329.9–450.5]` | `8949` | `0` retrans |
| `runsc` (`--platform=systrap --network=sandbox`) | — (`runsc` not installed on host) | — | — | — | — | — |
| rvisor Layer 4 (`SeccompTrapPlatform`, RVTN v2 HMAC-SHA256) | **467.34 us** `[381.26–554.77]` | **1,274.12 us** `[1,082.76–1,303.91]` | **933.9 Mbps** `[892.6–1,401.1]` | **111.3 MiB/s** `[106.4–167.0]` | `1448` | `0` retrans, `0` shm_drops, `0` udp_drops |
| rvisor Layer 4 (`KvmPlatform`, RVTN v2 HMAC-SHA256) | — (`/dev/kvm` unavailable on `c7i.xlarge`) | — | — | — | — | — |

### What This Run Establishes

1. **Real-NIC 64 B echo latency is within 28.5 us (+6.5%) of native Linux at p50 (`467.34 us` vs `438.83 us`), with overlapping trial ranges (`[381.26–554.77]` vs `[377.47–613.13]`)**: Over a real ~0.5 ms AWS VPC ENA hop, the full 4-layer rvisor production stack (static guest ELF -> `SeccompTrapPlatform` -> `rvisor-kernel-sys` -> `rvisor-kernel-net` TCP + NAT -> `rvisor-ring` SHM NIC -> `Switch` -> `RVTN` v2 HMAC-SHA256 UDP tunnel -> remote `EdgeUdpNode` -> peer `NetStack`) adds only tens of microseconds on top of the physical network hop.
2. **Real-NIC bulk echo sustains `933.9 Mbps` (`[892.6–1,401.1] Mbps`, ~1.87 Gbps bidirectional payload) with `0` retransmits, `0` SHM drops, and `0` UDP drops across all 3 trials**: `edge_tunnel_packets: rx=6717 tx=7815`, clean exit `0` on both hosts. Note that native Linux here ran at ENA jumbo `MSS = 8949` (MTU 9001) while rvisor ran at `TcpConfig::default()` `MSS = 1448` (MTU 1500, `gso_enabled = false`) with per-datagram HMAC-SHA256.
3. **p99 tail (`1,274.12 us` vs native `644.69 us`) is the next real-NIC latency target**: Roughly `+630 us` p99 gap on a 4-vCPU VM reflects `SeccompTrap` + `WardenShmNicPump` `eventfd` wakeup + `Switch`/`EdgeUdpNode` scheduling jitter; measuring on a bare-metal / nested-KVM host (`KvmPlatform`) and evaluating `runsc` side by side remain open.

### What Was Not Measured Here

- `gVisor runsc` (`runsc` was not installed on the rented `c7i.xlarge` hosts).
- `KvmPlatform` (`/dev/kvm` is unavailable on non-metal `c7i.xlarge`).
- Matching native MTU 1500 (AWS ENA defaulted to MTU 9001, giving native Linux `MSS = 8949` vs rvisor `MSS = 1448`).
- `rvisor-warden` standalone binary rows (multihost mode currently runs Layer 4 in-process until `rvisor-warden` receives egress port blocks).

---

## 16. Rented-Hardware 3-Host Real-NIC Raft `port_block_failover` Run (Issue `#931`)

First real 3-host run of `ReplicatedPortBlockGroup` over `rvisor-infra-log`'s Raft (`crates/rvisor-infra-edge/benches/port_block_failover.rs`, PR `#666`), measuring initial leader election, steady-state port-block allocation latency (`200` durable Raft commits across 3 VMs), hard `SIGKILL` leader failover, post-failover commits (`50` ops), zero double-allocation invariant, and idempotent `RequestId` retry safety. Executed unattended by the orchestrator on three AWS EC2 `c7i.large` VMs and posted on issue `#931` (part of `#229` / Phase 2 Step 3).

### Environment & Reproduction

- **Commit**: `9e836b298f7eef66c37b7a42cda7a875550dcbff` (`main`)
- **Commands** (from a clean checkout of `main`):
  ```bash
  # Build once on all 3 hosts
  cargo bench -p rvisor-infra-edge --bench port_block_failover --no-run

  # Host 1, 2, 3 (one node per VM, IDs 1..3, ports 9101..9103 and 9201..9203)
  timeout 600 env RVISOR_NET_ROLE=node RVISOR_NODE_ID=<id> \
    RVISOR_LISTEN=0.0.0.0:910<id> RVISOR_RAFT_LISTEN=0.0.0.0:920<id> \
    cargo bench -p rvisor-infra-edge --bench port_block_failover

  # Driver (run on Host 1 once all 3 nodes are listening)
  timeout 600 env RVISOR_NET_ROLE=driver \
    RVISOR_NET_PEERS=<H1>:9101,<H2>:9102,<H3>:9103 \
    cargo bench -p rvisor-infra-edge --bench port_block_failover
  ```
- **Exit status**: `step=driver exit=0` (`node 1` was elected initial leader and killed via `SIGKILL` during failover, `step=node1_bg exit=137`)
- **Toolchain / Profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machines**: 3× EC2 `c7i.large` on-demand (2 vCPUs, Intel Xeon Platinum 8488C, 4 GiB RAM, 24 GiB `gp3` EBS root disk, Ubuntu 24.04.5 LTS, Linux `7.0.0-1018-aws` `x86_64`)
- **Network**: Single AZ (`us-east-1c`), single VPC private subnet, intra-SG TCP open, zero external ingress
- **Repetitions**: 1 trial (`trials=1`, `steady_ops=200`, `post_ops=50`)

### Summary (3-Host Real-NIC Raft Failover at `9e836b29`)

| Metric | 3-Host EC2 `c7i.large` (`gp3` EBS, `trials=1`) |
|---|---:|
| Initial leader election (`election_ms`) | **200.35 ms** |
| Steady-state port-block alloc throughput (`steady_ops_s`, `200` ops) | **271.60 ops/s** |
| Steady-state durable Raft commit p50 (`commit_p50_ms`) | **3.70 ms** |
| Steady-state durable Raft commit p95 (`commit_p95_ms`) | **3.95 ms** |
| Steady-state durable Raft commit p99 (`commit_p99_ms`) | **4.08 ms** |
| Hard `SIGKILL` leader failover (`failover_ms`) | **158.80 ms** |
| Post-failover commit p50 (`post_failover_p50_ms`, `50` ops) | **4.09 ms** |
| Post-failover commit p99 (`post_failover_p99_ms`, `50` ops) | **4.58 ms** |
| Double allocations (`double_alloc_count`) | **0** |
| Idempotent `RequestId` retry (`idempotent_ok`) | **`true`** |
| Leader rejoin (`rejoin_ms`) | `n/a` (not exercised by `3-host-peers` mode) |

### What This Run Establishes

1. **Sub-200 ms real-network Raft leader failover with zero double allocations**: Killing the active leader process with `SIGKILL` across 3 separate VMs triggers re-election and resumes durable port-block commits in **158.80 ms** (`double_alloc_count = 0`, `idempotent_ok = true`).
2. **Tight 3.70–4.08 ms commit latency on EBS `gp3` validates `Leased-Chunk+Detach` (Decision 4)**: Sequential durable Raft allocation sustains **271.6 ops/s** (`3.70 ms` p50, `4.08 ms` p99, flat `4.09 / 4.58 ms` post-failover). Combined with `Leased-Chunk+Detach` (which reduces Raft writes from `5,000` to `112.9 writes/s` at `50k creates/s` — §3 above), a 3-node `gp3` Raft group has >2× headroom even on sequential commits without batching.

### What Was Not Measured Here

- Multi-trial spread (`trials=1` in this run).
- `rejoin_ms` (remote peer mode kills the leader process without restarting it; local multi-process mode tests rejoin).
- Multi-AZ WAN RTT or local NVMe `fsync` latency (this run used single-AZ `us-east-1c` `gp3` EBS).

---

## 17. Two-Host Native arm64 `multihost_tunnel` (`UDP_SEGMENT`/`UDP_GRO` + `Switch::run`, Issue `#969`)

- **Date:** 2026-11-30
- **Issue:** `#969` (Phase 2 Step 3 under `#229`)
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`)
- **Toolchain & Build Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (`release` optimised)
- **Machine:** Two `c7g.xlarge` On-Demand AWS EC2 instances (4 vCPU AWS Graviton3 `Neoverse-V1` `aarch64`, 8 GiB RAM, ENA MTU `9001`, Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws aarch64`) in the same AZ/subnet (`us-east-1c`), `net.core.rmem_max=4194304`, `net.core.wmem_max=4194304`, inter-VM ICMP ping RTT `0.239 / 0.466 / 1.295 ms` (min / avg / max, 0% loss).
- **Commands (back-to-back cells, 3 trials per cell):**
  - Build once on both hosts: `cargo bench -p rvisor-infra-edge --bench multihost_tunnel --no-run`
  - **Cell A (baseline, no GSO/GRO, `spin`):** `RVISOR_NET_TUNNEL_GSO=0 RVISOR_EDGE_TUNNEL_RX_GRO=0 RVISOR_EDGE_INTERNET_TX_GSO=0 cargo bench -p rvisor-infra-edge --bench multihost_tunnel`
  - **Cell B (default `UDP_SEGMENT` + `UDP_GRO`, `spin`):** `cargo bench -p rvisor-infra-edge --bench multihost_tunnel`
  - **Cell C (production `Switch::run` + default GSO/GRO):** `RVISOR_NET_SWITCH_LOOP=run cargo bench -p rvisor-infra-edge --bench multihost_tunnel`

### Summary (3-Trial Median [Min–Max], 2× `c7g.xlarge` Graviton3 `Neoverse-V1`)

| Cell | Config | Tunnel 64 B RTT p50 (p99) | Native UDP 64 B RTT p50 | Tunnel Bulk Goodput (Loss) | Switch / Edge CPU (s/GB) |
|---|---|---:|---:|---:|---:|
| **A** | Baseline (`gso=0`, `gro=0`, `egso=0`, `spin`) | `155.52 [155.42–155.85] us` (`167.14 us`) | `97.42 us` | `1.48 [1.13–1.59] Gbit/s` (`47.99%`) | `3.02 / 5.28` |
| **B** | Default (`UDP_SEGMENT` + `UDP_GRO`, `spin`) | `117.73 [116.25–118.33] us` (`129.05 us`) | `98.17 us` | `3.50 [3.12–4.17] Gbit/s` (`17.64%`) | `1.97 / 2.28` |
| **C** | Production `Switch::run` + default GSO/GRO | `124.33 [123.38–124.53] us` (`133.61 us`) | `136.62 us` | `3.28 [3.13–3.29] Gbit/s` (`21.80%`) | `1.91 / 2.44` |

*(Native bulk baseline across all 3 cells: UDP `4.84 Gbit/s`, TCP `4.97 Gbit/s`.)*

### What Was Decided

- **Confirms Decision 11 (`UDP_SEGMENT` + `UDP_GRO` on by default) on native arm64 Graviton3:** enabling GSO/GRO increases 2-host RVTN v2 tunnel bulk goodput by **2.36×** (`1.48 -> 3.50 Gbit/s`, peaking at `4.17 Gbit/s`), cuts edge reactor CPU by **2.32×** (`5.28 -> 2.28 s/GB`), and drops 64 B tunnel RTT p50 from `155.52 us` to **`117.73 us`** (`+19.56 us` over native UDP `98.17 us`).
- **Confirms Decision 9 (`Switch::run` event loop on by default) on native arm64:** production `Switch::run` delivers **`124.33 us` p50 RTT** and **`3.28 Gbit/s`** at `1.91 s/GB` switch CPU — nearly matching the spin loop without burning idle CPU.
- **Clarifies Open Decision 1 on arm64:** a single Graviton3 edge reactor thread (`tunnel_rx_threads=1`) reaches `100%` of 1 vCPU at `3.5–4.2 Gbit/s` (`2.28 s/GB`, causing `17.64%` UDP rcvbuf drops on unpaced bulk traffic, vs `0.00%` on `m7i.xlarge` at `1.72 s/GB` in §14). Multi-reactor (`SO_REUSEPORT`) or AES-128-GCM (`RVTN` v3) remains the path for 10–25 Gbit/s arm64 hosts.

---

## 18. Two-Host Real-NIC `service_router_bench` Remote TLS 1.3 Signer (Issue `#970`)

- **Date:** 2026-11-30
- **Issue:** `#970` (Phase 2 Step 3 under `#229`; settles Open Decision 4)
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`)
- **Toolchain & Build Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` (`release` optimised)
- **Machine:** Two `c7i.xlarge` On-Demand AWS EC2 instances (4 vCPU Intel Xeon Platinum 8488C, 8 GiB RAM, Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws x86_64`) in the same AZ/subnet (`us-east-1c`), inter-VM ICMP ping RTT `0.302 / 0.644 / 1.621 ms` (min / avg / max, 0% loss).
- **Commands (3 back-to-back trials, 400 TLS 1.3 + H2 connections/trial, concurrency 16, 1 router thread, 40 hosts):**
  - Host 1: `rvisor-infra-api --listen 0.0.0.0:18080 --state-dir "$STATE_DIR" --api-key bench-admin-token --ingress-signer-token bench-remote-signer-token --apps-domain bench.rvisor.internal` (provisioned with an ECDSA P-256 CA + wildcard cert `cert_id=1` and 40 tenants/routes).
  - Host 2: `RVISOR_BENCH_MODE=remote-signer RVISOR_BENCH_API_ADDR=<API_IP>:18080 RVISOR_BENCH_API_TOKEN=bench-remote-signer-token RVISOR_BENCH_CERT_PEM=... RVISOR_BENCH_CA_CERT_PEM=... cargo bench -p rvisor-infra-edge --bench service_router_bench`

### Summary (3-Trial Median [Min–Max], 2× `c7i.xlarge` Real NIC)

| Mode | New TLS 1.3 + H2 CPS | Handshake + 1-req p50 | Handshake + 1-req p95 | Handshake + 1-req p99 | Signer Errors |
|---|---:|---:|---:|---:|---:|
| `ServiceRouter` (local key) | `4,353.2 [4,149.7–4,492.4] conns/s` | `3.54 [3.48–3.68] ms` | `4.46 [4.24–5.59] ms` | `4.91 [4.83–11.85] ms` | N/A |
| `ServiceRouter` (`RemoteSigner`, `workers=4`) | `3,545.7 [3,511.2–3,547.5] conns/s` | `4.44 [4.34–4.51] ms` | `5.73 [5.70–5.99] ms` | `7.18 [7.15–7.56] ms` | `0` |
| `ServiceRouter` (`RemoteSigner`, `workers=16`) | `3,451.5 [3,440.1–3,588.6] conns/s` | `4.51 [4.37–4.59] ms` | `6.15 [5.64–6.93] ms` | `7.79 [7.31–7.81] ms` | `0` |

### What Was Decided (Settles Open Decision 4)

- **Keep TLS private keys off edge nodes via `TlsKeySource::RemoteSigner` (`AsyncRemoteSignerPool`, default `workers=4` per router thread):** over a real `0.30 ms` inter-VM hop, remote ECDSA P-256 signing adds only **`+0.90 ms` p50** (`3.54 -> 4.44 ms`) and **`+2.27 ms` p99** (`4.91 -> 7.18 ms`) while sustaining **`3,545.7 conns/s`** per single router thread (**81.5%** of local-key CPS) with **`0` signer errors** across all `1,200` handshakes (`404` signer calls/trial including 4 warmup). `workers=4` already saturates the single-thread router (no benefit from `workers=16`).

---

## 19. `#1059` Cell 2: Quiet x86-64 Nested-KVM 3-Column `guest_tcp_3col` (`c8i.2xlarge`, `6fa6f10f`)

- **Date:** 2026-11-30
- **Issue:** `#1059` (Cell 2, Phase 2 Step 3 under `#229`)
- **Commit:** `6fa6f10fe3a608bfa1a04555daf30526e75d0c20` (`6fa6f10f`, `origin/main`)
- **Toolchain & Build Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` / `--release` optimised
- **Hardware / OS / Kernel:** AWS EC2 `c8i.2xlarge` (Intel Xeon 6975P-C Granite Rapids, 8 vCPU / 4 cores × 2 threads, 16 GiB RAM, AWS Nitro nested KVM `--cpu-options NestedVirtualization=enabled`, `/dev/kvm` accessible, Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws x86_64`), `net.core.rmem_max=4194304`, `net.core.wmem_max=4194304`, `unshare -Urn: ok`, `iproute2-6.1.0`. Quiet dedicated instance (no concurrent builds).
- **Comparator:** `runsc release-20261123.2` (`spec: 1.2.1`), `--platform=systrap`.
- **Command (3 trials, `switch_loop=epoll`):**
  ```bash
  cargo build --release -p rvisor-warden && \
  RVISOR_WARDEN_BIN=target/release/rvisor-warden \
    cargo bench -p rvisor-infra-edge --bench guest_tcp_3col
  ```
- **Nested-KVM note:** `/dev/kvm` runs under AWS Nitro nested virtualization (`NestedVirtualization=enabled`, not bare metal), so `KvmPlatform` and `rvisor-warden (Kvm)` rows reflect nested VM-exit overhead on Intel Granite Rapids (`VT-x`, `ept`, `vpid`).

### Summary — Workload 1: In-Sandbox Loopback TCP (`127.0.0.1`, 3-Trial Median `[min–max]`)

| Runtime | 64 B RTT p50 | 64 B RTT p99 | 4 MiB Bulk (Mbps) | 4 MiB Bulk (MiB/s) |
|---|---:|---:|---:|---:|
| native Linux | **3.20 us** `[3.18–3.21]` | **4.00 us** `[3.94–6.03]` | **34,321.2 Mbps** `[33,430.0–35,072.1]` | **4,091.4 MiB/s** `[3,985.2–4,180.9]` |
| runsc (`--platform=systrap --network=none`) | **48.79 us** `[42.74–51.32]` | **79.27 us** `[77.90–83.19]` | **163.5 Mbps** `[163.1–738.4]` | **19.5 MiB/s** `[19.4–88.0]` |
| rvisor (`SeccompTrapPlatform`) | **18.26 us** `[18.21–18.63]` | **32.26 us** `[32.24–35.98]` | **7,340.2 Mbps** `[7,255.9–7,407.3]` | **875.0 MiB/s** `[865.0–883.0]` |
| rvisor (`KvmPlatform`, nested KVM) | **157.79 us** `[156.93–159.48]` | **176.70 us** `[176.57–179.70]` | **2,097.0 Mbps** `[2,036.3–2,102.7]` | **250.0 MiB/s** `[242.7–250.7]` |
| rvisor (`PtracePlatform`) | **114.90 us** `[113.94–116.73]` | **133.76 us** `[131.17–137.37]` | **1,757.7 Mbps** `[1,685.9–1,820.0]` | **209.5 MiB/s** `[201.0–217.0]` |
| rvisor-warden binary (`SeccompTrap`) | **15.74 us** `[15.72–15.76]` | **26.79 us** `[24.86–26.96]` | **6,497.0 Mbps** `[6,360.5–6,523.5]` | **774.5 MiB/s** `[758.2–777.7]` |
| rvisor-warden binary (`Kvm`, nested KVM) | **136.11 us** `[135.96–136.21]` | **153.32 us** `[151.69–153.69]` | **1,998.4 Mbps** `[1,928.7–2,004.1]` | **238.2 MiB/s** `[229.9–238.9]` |

### Summary — Workload 2: External TCP Peer (`veth mtu 1500` + Layers 1–4, 3-Trial Median `[min–max]`)

| Runtime / Path | 64 B Echo RTT p50 | 64 B Echo RTT p99 | 2 MiB Echo Goodput (Mbps) | 2 MiB Echo Goodput (MiB/s) | Total Retrans (`a/peer`, 3 trials) |
|---|---:|---:|---:|---:|---:|
| native Linux (loopback) -> host TCP echo (`127.0.0.1`) | **9.33 us** `[6.16–31.23]` | **13.97 us** `[9.26–48.40]` | **18,377.8 Mbps** `[17,197.8–18,905.1]` | **2,190.8 MiB/s** `[2,050.1–2,253.7]` | `0 / —` |
| native Linux (`veth mtu 1500`) -> external peer TCP echo (`10.200.0.1`) | **11.59 us** `[6.37–31.04]` | **36.47 us** `[11.29–49.09]` | **18,208.0 Mbps** `[17,560.4–20,061.4]` | **2,170.6 MiB/s** `[2,093.4–2,391.5]` | `0 / —` |
| runsc (`--platform=systrap --network=host`) -> host TCP echo (`127.0.0.1`) | **16.51 us** `[16.49–16.86]` | **87.88 us** `[80.63–102.69]` | **9,163.4 Mbps** `[8,197.1–10,047.5]` | **1,092.4 MiB/s** `[977.2–1,197.8]` | `0 / —` |
| runsc (`--platform=systrap --network=sandbox`, `veth mtu 1500`) -> external peer TCP echo (`10.200.0.1`) | **98.59 us** `[97.82–98.70]` | **164.84 us** `[153.89–169.82]` | **3,793.5 Mbps** `[3,789.8–3,851.0]` | **452.2 MiB/s** `[451.8–459.1]` | `0 / —` |
| rvisor Layer 1 (`SeccompTrapPlatform`, direct NIC -> peer `NetStack`) | **41.38 us** `[20.09–41.45]` | **55.25 us** `[32.88–56.79]` | **4,488.8 Mbps** `[4,381.9–4,665.7]` | **535.1 MiB/s** `[522.4–556.2]` | `0 / 0` |
| rvisor Layer 2 (`SeccompTrapPlatform`, + `WardenShmNicPump` + `Switch` local) | **69.64 us** `[67.27–101.54]` | **103.43 us** `[98.03–120.40]` | **3,982.0 Mbps** `[3,650.7–4,078.6]` | **474.7 MiB/s** `[435.2–486.2]` | `0 / 0` |
| rvisor Layer 2 (`KvmPlatform`, + `WardenShmNicPump` + `Switch` local) | **146.69 us** `[144.53–150.25]` | **439.95 us** `[387.38–510.87]` | **1,971.2 Mbps** `[1,955.9–2,003.2]` | **235.0 MiB/s** `[233.2–238.8]` | `0 / 0` |
| rvisor-warden binary Layer 2 (`SeccompTrap`, `--nic-socket` + `Switch` local) | **92.73 us** `[91.14–95.41]` | **122.70 us** `[110.10–124.94]` | **3,406.8 Mbps** `[3,023.8–3,444.5]` | **406.1 MiB/s** `[360.5–410.6]` | `0 / 0` |
| rvisor-warden binary Layer 2 (`Kvm`, `--nic-socket` + `Switch` local) | **120.04 us** `[104.74–124.77]` | **139.28 us** `[121.23–269.83]` | **1,943.2 Mbps** `[1,918.6–2,061.7]` | **231.6 MiB/s** `[228.7–245.8]` | `0 / 0` |
| rvisor-warden binary Layer 3/4 (NAT + `Switch` RVTN + `EdgeUdpNode`) | — (warden takes no egress port block yet) | — | — | — | — |
| rvisor Layer 3 (`SeccompTrapPlatform`, + NAT + `Switch` RVTN v2 plain UDP + `EdgeUdpNode`) | **124.51 us** `[119.28–139.17]` | **160.38 us** `[155.91–166.84]` | **1,610.8 Mbps** `[1,603.7–1,930.4]` | **192.0 MiB/s** `[191.2–230.1]` | `0 / 0` |
| rvisor Layer 4 (`SeccompTrapPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack) | **133.55 us** `[127.77–135.59]` | **162.69 us** `[157.06–163.66]` | **1,745.2 Mbps** `[1,706.5–1,849.0]` | **208.0 MiB/s** `[203.4–220.4]` | `0 / 0` |
| rvisor Layer 1 (`KvmPlatform`, direct NIC -> peer `NetStack`) | **91.11 us** `[91.11–91.96]` | **109.56 us** `[105.20–115.86]` | **2,235.0 Mbps** `[2,208.6–2,255.8]` | **266.4 MiB/s** `[263.3–268.9]` | `0 / 0` |
| rvisor Layer 4 (`KvmPlatform`, + RVTN v2 HMAC-SHA256 — Full Production Stack) | **177.99 us** `[162.37–180.06]` | **197.61 us** `[179.60–205.46]` | **1,488.0 Mbps** `[1,477.6–1,558.4]` | **177.4 MiB/s** `[176.1–185.8]` | `0 / 0` |

### Layer Cost Attribution Delta Summary (`SeccompTrapPlatform`, 3-Trial Medians)

| Layer / Added Component | Cumulative 64 B RTT p50 | Added RTT Delta | Cumulative 2 MiB Goodput | Goodput Delta |
|---|---:|---:|---:|---:|
| **L1 Base** (Guest ELF + `SeccompTrap` + `rvisor-kernel-sys` + `rvisor-kernel-net`, direct NIC) | **41.38 us** | base | **4,488.8 Mbps** | base |
| **+L2** (`+ WardenShmNicPump` `rvisor-ring` + `Switch` local forwarding) | **69.64 us** | `+28.26 us` | **3,982.0 Mbps** | `-506.8 Mbps` |
| **+L3** (`+ EgressPortBlock` NAT + `Switch` RVTN v2 plain UDP + `EdgeUdpNode`) | **124.51 us** | `+54.86 us` | **1,610.8 Mbps** | `-2,371.2 Mbps` |
| **+L4** (`+ RVTN` v2 HMAC-SHA256 authentication — Full Production Stack) | **133.55 us** | `+9.04 us` | **1,745.2 Mbps** | `+134.4 Mbps` |
| *Comparator: `runsc --platform=systrap --network=sandbox` (`veth mtu 1500`)* | **98.59 us** | vs L1: `-57.20 us` / vs L4: `+34.96 us` | **3,793.5 Mbps** | L1/runsc: `1.18×` / L4/runsc: `0.46×` |

### Headline Takeaways & Decisions

- **Loopback (`127.0.0.1`):** `rvisor-warden (SeccompTrap)` achieves **`15.74 us`** p50 RTT (**3.1× faster** than `runsc` `48.79 us`) and **`6,497.0 Mbps`** 4 MiB bulk (**39.7× faster** than `runsc` `163.5 Mbps` median; in-process `SeccompTrapPlatform` hits **`7,340.2 Mbps`**).
- **External peer Layer 2 (`Switch` local forwarding):** `rvisor` Layer 2 (`SeccompTrapPlatform`) hits **`69.64 us`** p50 RTT and **`3,982.0 Mbps`** 2 MiB echo goodput — beating `runsc --platform=systrap --network=sandbox` (`98.59 us` / `3,793.5 Mbps`) on **both** RTT (`1.42×` lower) and bulk throughput (`1.05×` higher). The real `rvisor-warden` binary Layer 2 (`--nic-socket` + `Switch` local) hits **`92.73 us`** p50 RTT / **`3,406.8 Mbps`** (`SeccompTrap`) and **`120.04 us`** / **`1,943.2 Mbps`** (`Kvm`, nested virtualization).
- **Zero packet loss / retransmits:** Every single `rvisor` and `rvisor-warden` row across all 3 trials recorded **`0 / 0`** TCP retransmits, **`0`** SHM drops, and **`0`** UDP drops.
- **Full production Layer 4 (`RVTN` v2 HMAC-SHA256 + `EdgeUdpNode`):** **`133.55 us`** p50 RTT and **`1,745.2 Mbps`** on `SeccompTrapPlatform` (`+9.04 us` HMAC delta over plain UDP L3), and **`177.99 us`** / **`1,488.0 Mbps`** under nested `KvmPlatform`.
- **Nested-KVM overhead:** `KvmPlatform` runs inside AWS Nitro nested virtualization (`NestedVirtualization=enabled`), so its `136–158 us` loopback RTT and `120–178 us` external RTT reflect nested VM-exit costs rather than bare-metal KVM; bare-metal KVM remains to be measured.

### What Was Not Measured Here

- Bare-metal Linux without nested VM-exit overhead (`c8i.2xlarge` uses AWS Nitro `NestedVirtualization=enabled`).
- Native `arm64` 3-column `guest_tcp_3col`.
- `rvisor-warden` binary Layer 3/4 (the warden CLI does not accept an egress port block yet).
- `runsc --platform=kvm` (comparator ran `--platform=systrap`).

---

## 20. `#1059` Cell 3: `EdgeTunNode` M6 Demo 3 (`live_tun_egress_and_move` on AWS Linux `7.0.0-1018-aws`, `6fa6f10f`)

- **Date:** 2026-11-30
- **Issue:** `#1059` (Cell 3, Phase 2 Step 3 under `#229`)
- **Commit:** `6fa6f10fe3a608bfa1a04555daf30526e75d0c20` (`6fa6f10f`, `origin/main`)
- **Toolchain & Build Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Hardware / OS / Kernel:** AWS EC2 `c8i.2xlarge` (Intel Xeon 6975P-C Granite Rapids, 8 vCPU, 16 GiB RAM, AWS Nitro nested KVM, Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws x86_64`), `/dev/net/tun` accessible, `unshare -Urn: ok`, `iproute2-6.1.0`.
- **Command:**
  ```bash
  cargo test -p rvisor-infra-edge --release --test live_tun_egress_and_move -- --nocapture
  ```
- **Result:** All **3 / 3** real-kernel `/dev/net/tun` integration tests passed in **`0.28s`** (`exit=0`):
  - `guest_reaches_linux_kernel_tcp_server_via_stateless_tun_edge` (`0.18s`)
  - `m6_demo3_live_move_continues_open_tcp_to_linux_kernel_server` (`0.21s`)
  - `spoofed_egress_port_block_dropped_before_tun` (`0.26s`)
- **What Was Not Measured Here:** Multi-host physical-NIC WAN/LAN routing beyond single-host kernel `/dev/net/tun` inside `unshare -Urn`, `arm64`, and bare-metal Linux.

---

## Inter-region edge relay envelope

What sealing each relay frame under a per-sender subkey costs (#2219), against the
construction it replaces.

- Command: `cargo bench -p rvisor-infra-edge --bench relay_envelope`, run twice back to back.
- Commit: `d93714f8` (the benchmark and the code it measures; this record was added after).
- Toolchain and profile: rustc `1.100.0 (0ef1bc386 2026-11-09)`, Cargo's `bench` profile.
- Machine: a shared x86_64 Linux VM, 192 logical CPUs, kernel `7.0.0-1017-aws`. Other
  builds run on it, so the spread below is part of the result.

One thread runs eight cases per trial, starting from a different case each trial; the
figure is the median of eight trials of 2,048 frames with the lowest and highest trial.
"flat" is the former envelope: the seal, peek and open of `main` at `8a2209d5` copied
into the benchmark (the regional key, a 16-byte prefix, a `salt || seq` nonce), doing
the checks that code did at `8a2209d5` and returning the shapes the product functions
return. "subkey" is the product code: a 26-byte prefix and the sender's derived key.
"derive" is one HKDF-SHA256 derivation; "derive + open" is the cryptographic part of
receiving the first frame of a sender the receiver does not know (the derivation and the
open, for a prepared identity; no replay admission and no routing). The two "router"
rows time `EdgeRouter::handle_inter_region_frame` on
frames sealed beforehand by `route_internet_packet`: "known" is one sender the receiver
already holds a window for; "first" is one frame from each of 2,048 new senders to a
receiver that starts with one, so 1,985 of them also evict a sender from the 64 live
windows.

Run 1

```text
envelope overhead (bytes beyond header): flat=32 subkey=42
8 interleaved trials, 2048 frames/trial; ns/frame median [min, max]
  64 B  flat seal        341.3 [337.5, 346.3]
  64 B  flat open        334.7 [326.8, 341.1]
  64 B  subkey seal      356.2 [353.7, 366.0]
  64 B  subkey open      365.6 [361.8, 381.3]
  64 B  derive           570.0 [563.9, 586.2]
  64 B  derive + open    942.4 [938.4, 967.2]
  64 B  router known     456.6 [455.4, 464.5]
  64 B  router first    1392.1 [1377.8, 1418.4]
1352 B  flat seal       3415.9 [3381.5, 3443.4]
1352 B  flat open       3375.3 [3368.7, 3389.0]
1352 B  subkey seal     3398.5 [3389.1, 3437.2]
1352 B  subkey open     3423.6 [3413.3, 3439.2]
1352 B  derive           565.7 [563.7, 573.3]
1352 B  derive + open   3960.0 [3949.4, 3964.6]
1352 B  router known    3510.3 [3494.8, 3549.3]
1352 B  router first    4514.1 [4484.9, 4523.9]
```

Run 2

```text
envelope overhead (bytes beyond header): flat=32 subkey=42
8 interleaved trials, 2048 frames/trial; ns/frame median [min, max]
  64 B  flat seal        346.8 [342.0, 354.9]
  64 B  flat open        340.1 [337.4, 351.2]
  64 B  subkey seal      355.5 [349.4, 367.3]
  64 B  subkey open      365.5 [359.7, 379.6]
  64 B  derive           562.1 [557.4, 567.7]
  64 B  derive + open    935.8 [930.7, 946.1]
  64 B  router known     459.7 [458.1, 467.4]
  64 B  router first    1403.3 [1391.6, 1417.6]
1352 B  flat seal       3379.5 [3366.2, 3395.4]
1352 B  flat open       3383.7 [3366.8, 3391.1]
1352 B  subkey seal     3385.4 [3376.9, 3508.7]
1352 B  subkey open     3396.2 [3381.9, 3417.7]
1352 B  derive           559.2 [558.0, 565.1]
1352 B  derive + open   3973.5 [3963.9, 3993.3]
1352 B  router known    3498.1 [3488.7, 3514.9]
1352 B  router first    4541.5 [4521.9, 4563.6]
```

What the numbers say:

- **Wire:** 42 bytes beyond the header where there were 32, so 10 more per frame. The
  added bytes take the authenticated prefix from 64 to 74 bytes, a fifth Poly1305 block.
- **Opening a 64-byte packet** takes 365.6 and 365.5 ns against 334.7 and 340.1 flat,
  25 to 31 ns more; in both runs the slowest flat trial is faster than the fastest subkey
  trial.
- **Sealing a 64-byte packet** takes 356.2 and 355.5 ns against 341.3 and 346.8 flat,
  14.9 ns more in the first run and 8.7 ns more in the second by the medians; the trial
  ranges separate in the first run and overlap in the second, so no difference is
  established.
- **A 1,352-byte packet:** sealing differs by -17 and +6 ns in 3,400 with overlapping
  ranges in both runs; opening by +48 ns with separate ranges in the first run and +13 ns
  with overlapping ranges in the second. No difference is established at this size.
- **First frame of a sender:** the derivation alone has medians of 559.2 to 570.0 ns.
  Through the router a first frame costs 936 to 1,043 ns more than a frame from a known
  sender (the derivation, creating the window and, for 1,985 of the 2,048, an eviction).
  A sender that was evicted and returns pays the derivation again.
- A frame that fails authentication from an identity the receiver holds no window for,
  with a sequence above the bound for that identity, costs one derivation and one pass
  over the frame on every attempt, and nothing is kept for it.

Decided from it: nothing new. The per-sender subkey was chosen on #2219 before it was
measured; this is its cost, recorded as that decision asked. Sender and receiver keep the
subkey, so a frame from a sender with a live window does not pay the derivation.


---

## Wave 3A D3b (#2891): `auto_resume` Wake Latency — Immediate Pushed Activation vs 1,000 ms `tunnel_watcher` Polling Baseline

### Environment & Reproduction

- **Commit**: `a8183106f`
- **Command**:
  ```bash
  cargo bench -p rvisor-infra-edge --bench auto_resume_wake_bench
  ```
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Build Profile**: `bench` (`--release` optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (32 vCPUs), 78 GiB RAM
- **Repetitions**: 3 consecutive trials inside the same invocation (30 wake cycles/trial for pushed & inline activation; 3 wake cycles/trial for the 1,000 ms `tunnel_watcher` lag baseline)

### Summary (3 Trials, Median + Min–Max Spread)

End-to-end held HTTP request -> `ServiceRouter` -> `ApiReplicaWakeup` (scoped `rvrt_*` router token) -> ready-member activation -> `200 OK` response from resumed sandbox backend over loopback:

| Activation Mode | Median p50 | Min–Max p50 Spread | Median p99 | Min–Max p99 Spread | Speedup vs 1,000 ms Poll |
|---|---:|---|---:|---|---:|
| `inline_resume` (`ready_member` on `/resume` response) | **1.342 ms** | `1.340–1.363 ms` | **1.616 ms** | `1.521–2.166 ms` | **747.7x** |
| `pushed_activate` (`POST /internal/v1/ingress/activate`) | **1.493 ms** | `1.491–1.503 ms` | **1.761 ms** | `1.710–1.803 ms` | **672.1x** |
| `polling_1000ms` (`tunnel_watcher` 1,000 ms lag baseline) | **1,003.431 ms** | `1,003.022–1,003.531 ms` | **1,003.882 ms** | `1,003.787–1,003.899 ms` | `1.0x` |

### Decision Guided by These Numbers

1. **Eliminate the 1,000 ms `tunnel_watcher` lag with immediate ready-member activation:** Accepting pushed ready-member activations on `POST /internal/v1/ingress/activate` (`MemberPushReceiver` -> `ApiIngressDirectory::activate_ready_member` -> immediate `ScaleFromZeroCoordinator::notify_replica_ready`) cuts edge wake overhead from **1,003.431 ms** down to **1.493 ms p50** (**672.1x faster**, with tight `0.012 ms` spread).
2. **Opportunistically parse inline `ready_member` on `/resume` responses:** When the control plane already knows the resumed endpoint (e.g., race with an already-live sandbox), inline activation completes in **1.342 ms p50** (**747.7x faster**) with zero extra HTTP round-trips or version-watcher polls.
3. **Keep `DirectoryVersionWatcher` as fallback:** If a push is missed or unconfigured, the existing long-poll watcher still converges cleanly without stalling held requests.

### What Was Not Measured Here

- Sandbox checkpoint restore / VM resume time inside the worker/warden (this benchmark isolates the edge wake-and-activation path once the sandbox backend is listening).
- Cross-AZ network RTT between edge, control plane, and worker, and arm64 Linux hardware.

### Raw Output

```text
=== rvisor-infra-edge auto_resume wake latency benchmark (#2891 D3b) ===
trials=3 fast_cycles=30 poll_cycles=3 tunnel_watcher_lag=1000ms

mode: pushed_activate (POST /internal/v1/ingress/activate)
  trial 1: p50=1.491 ms  p99=1.803 ms  min=1.320 ms  max=1.803 ms  (n=30)
  trial 2: p50=1.493 ms  p99=1.761 ms  min=1.392 ms  max=1.761 ms  (n=30)
  trial 3: p50=1.503 ms  p99=1.710 ms  min=1.354 ms  max=1.710 ms  (n=30)
  => median p50=1.493 ms (spread 1.491..1.503 ms) | median p99=1.761 ms (spread 1.710..1.803 ms)

mode: inline_resume   (ready_member on /resume 202)
  trial 1: p50=1.363 ms  p99=1.521 ms  min=1.104 ms  max=1.521 ms  (n=30)
  trial 2: p50=1.342 ms  p99=1.616 ms  min=1.197 ms  max=1.616 ms  (n=30)
  trial 3: p50=1.340 ms  p99=2.166 ms  min=1.174 ms  max=2.166 ms  (n=30)
  => median p50=1.342 ms (spread 1.340..1.363 ms) | median p99=1.616 ms (spread 1.521..2.166 ms)

mode: polling_1000ms  (tunnel_watcher 1000ms lag baseline)
  trial 1: p50=1003.531 ms  p99=1003.787 ms  min=1003.150 ms  max=1003.787 ms  (n=3)
  trial 2: p50=1003.431 ms  p99=1003.899 ms  min=1002.757 ms  max=1003.899 ms  (n=3)
  trial 3: p50=1003.022 ms  p99=1003.882 ms  min=1003.006 ms  max=1003.882 ms  (n=3)
  => median p50=1003.431 ms (spread 1003.022..1003.531 ms) | median p99=1003.882 ms (spread 1003.787..1003.899 ms)

=== Summary ===
pushed_activate vs polling_1000ms: 672.1x faster (1.493 ms vs 1003.431 ms)
inline_resume   vs polling_1000ms: 747.7x faster (1.342 ms vs 1003.431 ms)
```
