# Issue #101 Evaluation: Shared-Address Port-443 Proxy Tier, Replica-Pool Balancing, Scale-From-Zero, Draining, and Naming

## 1. Executive Summary & Architectural Recommendation

This report evaluates all three port-443 proxy-tier architectures specified in Issue #101 alongside an off-the-shelf **HAProxy 2.8.32** yardstick on the same host in the same invocation over real TCP, real TLS 1.3 (`aws-lc-rs` ECDSA P-256), and real multiplexed HTTP/2 (`h2`), and documents the production implementation landed in `crates/rvisor-infra-edge/src/proxy_tier.rs`.

### Recommendation: Composed Architecture — **(a) at the Shared Edge + (c) Inside the Tenant Boundary for L7 Replica Pools**

| Deployment Case | Recommended Architecture | Why (Measured & Structural) |
|---|---|---|
| **Shared multi-tenant port-443 edge fleet (all shared-IPv4 traffic)** | **Candidate (a) — SNI Pass-Through Proxy** | **5.1× higher shared-edge req/s/core** than shared L7 termination (`311.5k` vs `61.0k req/s/core`), matches HAProxy TCP SNI (`304.4k req/s/core`, `+122.8 us` vs `+127.7 us` warm p50), holds **zero tenant keys and zero tenant plaintext**, and directly serves single-sandbox URLs, raw TLS/WebSocket streams, and high-fan-in uniform pools (`C >= R`). |
| **Multi-replica services with multiplexed HTTP/2 / gRPC or L7 balancing policies** | **Candidate (c) — Pass-Through Edge + Per-Service First-Party Router Inside Tenant Boundary** | Eliminates connection-level skew completely (`8.00x -> 1.05x` max/mean and `7/8 -> 0/8` idle replicas at 1 H2 conn; `2.80x -> 1.09x` max/mean and `17.07 ms -> 7.50 ms` p99 even at 8 skewed H2 conns), adds only **`+87.1 us` warm p50** over Candidate (b) (`+63 us` above HAProxy L7), preserves **zero cross-tenant plaintext/keys in the shared edge**, and charges L7 TLS/HTTP/2 CPU (`~60k req/s/core`) strictly to the tenant's own router boundary while the shared edge stays at `311.5k req/s/core`. |
| **Shared multi-tenant L7 TLS termination** | **Candidate (b) — Rejected as multi-tenant default** | Exposes every tenant's decrypted HTTP headers, cookies, auth tokens, and payloads inside one shared multi-tenant process; consumes **5.1× more shared-edge CPU cores** per request; and keeping private keys off the shared proxy via remote signing (`b-remote-signer`) adds `+87.7 us` per handshake and reduces single-core handshake rate by `35%` (`3,039` vs `4,662 conns/s/core`) under synchronous `Signer` calls. |
| **Direct non-HTTP / any-port / zero-proxy services** | **`ExposureMode::PublicIpv6`** | Stateless L3/L4 `EdgeRouter` forwarding (`16.8–20.3 Mpps/core`), zero proxy hop, native L3 client IPv6 source preserved unchanged, paired with switch-side SYN hold for scale-from-zero. |

---

## 2. Environment, Methodology & Reproduction

- **Harness Commit**: `5061c2d` (`crates/rvisor-infra-edge/eval/proxy-tier-bench/` — retired from the repository in Wave 2A now that the architecture decision is settled; check out commit `5061c2d` to re-run the historical harness)
- **Historical Reproduction Command (at commit `5061c2d`)**:
  ```bash
  git checkout 5061c2d
  cd crates/rvisor-infra-edge/eval/proxy-tier-bench
  cargo build --release
  ./target/release/proxy-tier-bench
  ```
  (Pass `--skip-haproxy` on hosts without Docker; the harness auto-detects `haproxy:2.8-alpine` and cleans up every container and temp directory via RAII drop guards.)
- **Toolchain & Build Profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)` / `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (optimized)
- **OS / Kernel**: `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Hardware**: AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 hardware threads, 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM
- **Yardstick Comparator**: `HAProxy version 2.8.32-6b68c81 2026/11/18` (`haproxy:2.8-alpine`, `--network host`, `nbthread 1`)
- **TLS / Protocol Configuration**: TLS 1.3 only (no session tickets, ALPN `h2`, ephemeral ECDSA P-256 cert shared across all candidates), 8 backend HTTP/2 replicas on `127.0.0.1:0`, proxy under test constrained to **1 worker thread** (`worker_threads = 1` / HAProxy `nbthread 1`) while load generators and backend replicas run on a separate multi-thread runtime so only the proxy core saturates.
- **Repetitions**: **3 consecutive full runs** back-to-back on an idle host; all tables report **3-run median** and **`[min–max]` spread**.

---

## 3. Empirical Results (3-Run Median and `[min–max]` Spread)

### 3.1 Dimension 1A — Added Per-Request Latency (Warm Multiplexed HTTP/2, `N = 2,000` Sequential Requests)

Sequential requests over an established TLS 1.3 + HTTP/2 connection isolate pure per-hop proxy overhead without queueing distortion. Client IP preservation was verified on `2,000 / 2,000` responses for every candidate.

| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) |
|---|---:|---:|---:|---:|---:|
| `direct-tls13-h2` (baseline) | **175.6** `[175.0–185.1]` | `+0.0` | 227.6 `[223.5–242.3]` | 290.3 `[286.6–301.9]` | 181.4 `[179.7–192.9]` |
| **(a) `sni-passthrough`** | **300.2** `[298.4–302.5]` | **+122.8** `[+117.4–+125.2]` | 370.7 `[362.2–374.9]` | 429.4 `[424.0–451.1]` | 307.6 `[306.0–313.2]` |
| **(b) `shared-l7-local`** | **344.9** `[333.1–364.2]` | **+169.4** `[+158.2–+179.1]` | 423.0 `[409.3–450.2]` | 506.5 `[462.8–525.1]` | 354.6 `[341.8–375.3]` |
| **(c) `passthrough+tenant-router` (split 1c+1c)** | **432.0** `[430.0–462.0]` | **+256.4** `[+255.0–+276.9]` | 526.7 `[515.2–574.1]` | 597.5 `[569.6–650.0]` | 443.4 `[440.1–476.9]` |
| **(c) `passthrough+tenant-router` (combined 1c)** | **375.1** `[363.5–381.7]` | **+196.6** `[+188.5–+199.5]` | 472.3 `[452.3–474.9]` | 560.4 `[531.1–590.9]` | 390.6 `[374.2–392.4]` |
| `yardstick: haproxy-tcp-sni` | **305.0** `[302.6–306.7]` | **+127.7** `[+121.6–+129.5]` | 382.1 `[375.9–383.2]` | 449.7 `[441.9–458.7]` | 314.9 `[311.4–315.1]` |
| `yardstick: haproxy-l7-h2` | **368.7** `[365.5–371.5]` | **+189.9** `[+186.4–+193.8]` | 455.3 `[439.2–458.5]` | 519.8 `[499.1–531.6]` | 378.0 `[372.6–381.0]` |

**Key takeaway:** Candidate (a) matches HAProxy TCP SNI within `5 us` (`+122.8 us` vs `+127.7 us`). Candidate (c) adds just **`+87.1 us`** over Candidate (b) (and `+63.3 us` over HAProxy L7) — under `0.1 ms`, negligible relative to WAN RTTs (`10–80 ms`) and inference/application latencies, while completely eliminating cross-tenant plaintext mixing.

### 3.2 Dimension 1B — New TLS 1.3 Connection Handshake + First HTTP/2 Request Latency (`N = 200`, Local vs Remote Signer)

Remote signing runs over a real persistent loopback TCP RPC channel to an out-of-process `RemoteSignerServer` holding the ECDSA P-256 private key (`420` verified signing RPCs per run).

| Candidate | p50 (us) | Added p50 vs Direct (us) | p95 (us) | p99 (us) | Mean (us) |
|---|---:|---:|---:|---:|---:|
| `direct-tls13-h2` (baseline) | **745.6** `[733.1–748.5]` | `+0.0` | 849.0 `[848.3–892.0]` | 986.4 `[975.0–1076.1]` | 749.8 `[744.0–756.1]` |
| **(a) `sni-passthrough`** | **1,017.2** `[1,016.3–1,022.1]` | **+276.5** `[+267.9–+284.2]` | 1,180.2 `[1,156.5–1,219.9]` | 1,293.2 `[1,259.7–1,308.0]` | 1,030.8 `[1,022.0–1,036.3]` |
| **(b) `shared-l7-local`** | **916.2** `[913.5–932.5]` | **+180.5** `[+170.6–+184.1]` | 1,088.8 `[1,067.1–1,100.8]` | 1,204.2 `[1,182.8–1,273.5]` | 928.9 `[925.0–949.3]` |
| **(b) `shared-l7-remote-signer`** | **1,003.9** `[1,002.7–1,004.0]` | **+257.1** `[+255.5–+270.9]` | 1,139.9 `[1,114.4–1,152.9]` | 1,252.3 `[1,196.1–1,386.1]` | 1,014.6 `[1,012.9–1,016.1]` |
| **(c) `passthrough+tenant-router` (local key)** | **1,166.0** `[1,159.4–1,175.6]` | **+417.5** `[+413.8–+442.5]` | 1,290.0 `[1,289.5–1,323.3]` | 1,432.2 `[1,318.4–1,451.9]` | 1,176.6 `[1,172.0–1,178.7]` |
| **(c) `passthrough+tenant-router` (remote signer)** | **1,278.2** `[1,264.9–1,282.2]` | **+533.7** `[+519.3–+545.1]` | 1,423.5 `[1,413.2–1,424.3]` | 1,513.8 `[1,499.8–1,519.5]` | 1,280.1 `[1,276.1–1,293.8]` |
| `yardstick: haproxy-tcp-sni` | **998.5** `[987.7–1,015.3]` | **+252.9** `[+239.3–+282.3]` | 1,164.3 `[1,161.1–1,175.9]` | 1,265.5 `[1,225.8–1,335.2]` | 1,016.8 `[1,007.7–1,028.2]` |
| `yardstick: haproxy-l7-h2` | **1,262.9** `[1,237.6–1,267.7]` | **+514.5** `[+504.5–+522.1]` | 1,455.3 `[1,374.4–1,513.2]` | 1,594.0 `[1,468.6–1,649.6]` | 1,279.6 `[1,247.3–1,284.0]` |

**Key takeaway:**
- On loopback, the remote loopback TCP signing hop adds **`+87.7 us`** (`1,003.9 - 916.2 us`) for `(b)` and **`+112.2 us`** (`1,278.2 - 1,166.0 us`) for `(c)` — confirming that keeping private keys out-of-process on `rvisor-worker` (or a dedicated signer) costs `< 0.12 ms` per TLS 1.3 handshake over local IPC (plus intra-AZ RTT if remote across hosts).
- Even with **two hops + remote signing**, Candidate (c) (`1,278.2 us`) matches off-the-shelf HAProxy L7 with a local key (`1,262.9 us`)!

### 3.3 Dimension 2 — Throughput Per Proxy Core (Single-Worker Proxy Core)

#### 2A: New TLS 1.3 Connections/sec Per Core (`16` concurrent clients, `1.0 s`)

| Candidate | Conns/s/core (Median `[Spread]`) | Loaded p50 (us) | Loaded p99 (us) |
|---|---:|---:|---:|
| `direct-tls13-h2` (multi-thread replica ref) | **24,652.5** `[23,865.2–25,289.5]` | 617.7 | 1,045.6 |
| **(a) `sni-passthrough` (1 core)** | **6,600.5** `[6,436.2–6,608.0]` | 2,419.7 | 3,268.8 |
| **(b) `shared-l7-local` (1 core)** | **4,661.6** `[4,655.4–4,747.9]` | 3,412.0 | 4,818.0 |
| **(b) `shared-l7-remote-signer` (1 core)** | **3,039.0** `[2,928.7–3,057.0]` | 5,259.4 | 7,753.1 |
| **(c) `passthrough+tenant-router` (combined 1 core)** | **2,779.7** `[2,676.3–2,781.5]` | 5,769.2 | 7,370.6 |
| **(c) `passthrough+tenant-router` (1c edge + 1c router)** | **5,369.7** `[4,947.6–5,390.7]` | 2,991.9 | 4,166.8 |
| `yardstick: haproxy-tcp-sni` (`nbthread 1`) | **6,853.4** `[6,507.6–7,393.9]` | 2,284.4 | 3,494.0 |
| `yardstick: haproxy-l7-h2` (`nbthread 1`) | **1,671.8** `[1,653.2–1,977.3]` | 8,537.9 | 15,452.8 |

#### 2B: Multiplexed HTTP/2 Requests/sec Per Core (`16` H2 conns × `16` streams = `256` in-flight, `2.0 s`)

| Candidate | Reqs/s/core (Median `[Spread]`) | Loaded p50 (us) | Loaded p99 (us) |
|---|---:|---:|---:|
| `direct-tls13-h2` (multi-thread replica ref) | **426,289.2** `[306,437.2–451,788.7]` | 570.9 | 1,330.6 |
| **(a) `sni-passthrough` (1 core)** | **311,483.4** `[255,616.3–312,500.4]` | 811.6 | 1,365.3 |
| **(b) `shared-l7-local` (1 core)** | **61,043.4** `[49,631.5–62,116.5]` | 4,207.8 | 6,136.7 |
| **(c) `passthrough+tenant-router` (combined 1 core)** | **44,232.5** `[44,190.1–45,941.2]` | 5,767.8 | 8,649.9 |
| **(c) `passthrough+tenant-router` (1c edge + 1c router)** | **60,012.7** `[56,567.3–62,456.8]` | 4,255.4 | 6,171.3 |
| `yardstick: haproxy-tcp-sni` (`nbthread 1`) | **304,375.6** `[301,552.6–315,785.5]` | 825.0 | 1,429.9 |
| `yardstick: haproxy-l7-h2` (`nbthread 1`) | **117,757.7** `[112,255.6–124,758.6]` | 2,131.6 | 3,531.7 |

**Key insights from Dimension 2:**
1. **Shared-edge fleet efficiency (`5.1×` gap):** Candidate (a) sustains **`311.5k req/s/core`** (edging out HAProxy TCP SNI at `304.4k req/s/core`), whereas terminating TLS 1.3 + HTTP/2 in Candidate (b) drops shared-edge throughput to **`61.0k req/s/core`** (`117.8k` for HAProxy's C epoll L7 stack). Under Candidate (c), the shared multi-tenant edge core stays at **`311.5k req/s/core`** while each tenant's own router core handles **`60.0k req/s/core`** inside the tenant boundary!
2. **Synchronous remote-signer stall pitfall:** In Bench 2A, `b-remote-signer` drops from `4,661.6` to `3,039.0 conns/s/core` (`-35%`) because `rustls::sign::Signer::sign(&self, &[u8])` is synchronous and blocks the single Tokio worker thread during the loopback signing RPC. Any production component that invokes a remote signer over a network hop (such as the warden/tenant router talking to `rvisor-worker`) MUST offload `sign()` onto a dedicated blocking pool or drive an async handshake state machine so slow signing RPCs never stall unrelated connections.
3. **Handshake rate vs HAProxy:** `rustls` + `aws-lc-rs` ECDSA P-256 reaches `4,662 conns/s/core` (`2.8×` faster than HAProxy 2.8's OpenSSL stack at `1,672 conns/s/core`).

### 3.4 Dimension 3 — Load Skew Across 8 Replicas Under Few Long-Lived Multiplexed HTTP/2 Connections

Workload: **8 backend replicas**, each with `4` concurrent execution slots (modeling realistic per-replica compute/inference concurrency), executing a deterministic heterogeneous schedule (`85.7%` fast `0.2 ms` + `14.3%` slow `5.0 ms` inference-style tail requests), `32` concurrent in-flight streams interleaved across `C` long-lived HTTP/2 connections (`N = 1,200` requests/cell).

| Workload (`C` H2 Conns) | Candidate | Max/Mean (Median) | Idle Replicas | CV (Median) | p50 (ms) `[Spread]` | p99 (ms) `[Spread]` |
|---|---|---:|---:|---:|---:|---:|
| **1 H2 conn** | (a) `sni-passthrough` | **8.00x** | **7 / 8** | **2.646** | 15.87 `[15.48–16.11]` | **21.20** `[21.17–21.54]` |
| **1 H2 conn** | (b) `shared-l7` | **1.04x** | **0 / 8** | **0.037** | 2.25 `[2.04–2.28]` | **7.40** `[6.93–7.74]` |
| **1 H2 conn** | (c) `passthrough+tenant-router` | **1.05x** | **0 / 8** | **0.046** | 2.20 `[2.19–2.58]` | **7.33** `[7.29–7.51]` |
| **1 H2 conn** | `yardstick: haproxy-tcp-sni` | **8.00x** | **7 / 8** | **2.646** | 15.69 `[14.97–15.92]` | **21.34** `[21.16–21.50]` |
| **1 H2 conn** | `yardstick: haproxy-l7-h2` | **1.06x** | **0 / 8** | **0.045** | 1.98 `[1.97–2.14]` | **6.80** `[6.47–7.27]` |
| **2 H2 conns** | (a) `sni-passthrough` | **4.00x** | **6 / 8** | **1.732** | 7.37 `[6.98–7.66]` | **13.78** `[12.93–13.78]` |
| **2 H2 conns** | (b) `shared-l7` | **1.05x** | **0 / 8** | **0.038** | 2.03 `[1.96–2.40]` | **7.14** `[6.58–7.88]` |
| **2 H2 conns** | (c) `passthrough+tenant-router` | **1.03x** | **0 / 8** | **0.033** | 2.15 `[2.08–2.50]` | **7.46** `[7.27–8.00]` |
| **2 H2 conns** | `yardstick: haproxy-tcp-sni` | **4.00x** | **6 / 8** | **1.732** | 7.12 `[7.00–7.57]` | **13.35** `[12.77–13.54]` |
| **2 H2 conns** | `yardstick: haproxy-l7-h2` | **1.08x** | **0 / 8** | **0.041** | 1.98 `[1.96–2.06]` | **7.04** `[6.74–7.08]` |
| **4 H2 conns** | (a) `sni-passthrough` | **2.00x** | **4 / 8** | **1.000** | 3.35 `[3.33–3.41]` | **9.34** `[9.34–9.55]` |
| **4 H2 conns** | (b) `shared-l7` | **1.06x** | **0 / 8** | **0.039** | 1.98 `[1.95–2.04]` | **6.97** `[6.57–7.02]` |
| **4 H2 conns** | (c) `passthrough+tenant-router` | **1.08x** | **0 / 8** | **0.049** | 2.14 `[2.07–2.28]` | **7.51** `[7.34–7.66]` |
| **4 H2 conns** | `yardstick: haproxy-tcp-sni` | **2.00x** | **4 / 8** | **1.000** | 3.37 `[3.31–3.37]` | **9.41** `[9.37–9.49]` |
| **4 H2 conns** | `yardstick: haproxy-l7-h2` | **1.05x** | **0 / 8** | **0.036** | 1.97 `[1.93–2.00]` | **6.98** `[6.84–7.16]` |
| **8 H2 conns (uniform)** | (a) `sni-passthrough` | **1.00x** | **0 / 8** | **0.000** | 1.76 `[1.60–1.80]` | **6.98** `[6.84–7.14]` |
| **8 H2 conns (uniform)** | (b) `shared-l7` | **1.06x** | **0 / 8** | **0.034** | 2.00 `[1.96–2.06]` | **6.68** `[6.59–7.14]` |
| **8 H2 conns (uniform)** | (c) `passthrough+tenant-router` | **1.06x** | **0 / 8** | **0.040** | 2.17 `[2.07–2.41]` | **7.34** `[7.19–7.68]` |
| **8 H2 conns (uniform)** | `yardstick: haproxy-tcp-sni` | **1.00x** | **0 / 8** | **0.000** | 1.70 `[1.59–1.76]` | **6.97** `[6.89–7.16]` |
| **8 H2 conns (uniform)** | `yardstick: haproxy-l7-h2` | **1.08x** | **0 / 8** | **0.042** | 1.97 `[1.95–1.97]` | **6.91** `[6.77–7.14]` |
| **8 H2 conns (skewed 35/25/40)** | (a) `sni-passthrough` | **2.80x** | **0 / 8** | **0.833** | 2.12 `[1.87–2.41]` | **17.07** `[16.71–17.21]` |
| **8 H2 conns (skewed 35/25/40)** | (b) `shared-l7` | **1.06x** | **0 / 8** | **0.057** | 2.18 `[2.07–2.21]` | **7.20** `[7.03–7.27]` |
| **8 H2 conns (skewed 35/25/40)** | (c) `passthrough+tenant-router` | **1.09x** | **0 / 8** | **0.061** | 2.32 `[2.06–2.32]` | **7.50** `[7.31–7.62]` |
| **8 H2 conns (skewed 35/25/40)** | `yardstick: haproxy-tcp-sni` | **2.80x** | **0 / 8** | **0.833** | 2.34 `[2.00–2.35]` | **17.55** `[16.82–18.09]` |
| **8 H2 conns (skewed 35/25/40)** | `yardstick: haproxy-l7-h2` | **1.05x** | **0 / 8** | **0.032** | 2.00 `[1.95–2.05]` | **7.09** `[6.75–7.11]` |

**Key quantitative proof:**
- When `C < R` (1, 2, or 4 multiplexed HTTP/2 / gRPC connections feeding 8 replicas — the default for API gateways, SDK connection pools, and gRPC channels), connection-level pass-through `(a)` and `haproxy-tcp-sni` leave **`50%–87.5%` of replicas completely idle (`4–7 / 8`)**, push `max/mean` load to **`2.00x–8.00x`**, and inflate tail latency up to **`3.0×` (`21.20 ms` vs `7.33 ms`)**.
- Even when `C == R = 8`, realistic multi-caller traffic skew (`35% / 25% / 40%` across 8 callers) still pushes `(a)` to **`2.80x` max/mean** (`72..420` reqs/replica, `CV = 0.833`) and **`2.3×` worse p99 latency (`17.07 ms` vs `7.50 ms`)**.
- **Candidate (c)** achieves **identical load balance and tail latency** to Candidate (b) and HAProxy L7 (`max/mean = 1.03x–1.09x`, `CV = 0.033–0.061`, `0 / 8` idle replicas, `p99 = 7.33–7.51 ms`) while keeping tenant plaintext and private keys completely inside the tenant's own boundary!

### 3.5 Dimension 4 — Scale-From-Zero Hold Comparison (`N = 10` Samples/Cell)

| Mechanism | Clone Cold Start (ms) | p50 TTFB (ms) `[Spread]` | p99 TTFB (ms) `[Spread]` | Overhead Over Clone (ms) | TCP SYN RTO Stalls | Client-Visible Behavior |
|---|---:|---:|---:|---:|---:|---|
| **Proxy ClientHello hold** | 10 | **12.57** `[12.13–12.74]` | 12.64 `[12.45–13.06]` | `+2.57` | **0** | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| **Switch SYN packet hold** | 10 | **12.45** `[12.03–12.67]` | 12.66 `[12.12–12.77]` | `+2.45` | **0** | TCP SYN held silently until clone attaches (`< 1 s` RTO); zero proxy hop once attached |
| **Proxy ClientHello hold** | 50 | **52.53** `[52.51–52.61]` | 52.87 `[52.74–53.01]` | `+2.53` | **0** | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| **Switch SYN packet hold** | 50 | **52.26** `[52.12–52.39]` | 52.55 `[52.49–52.63]` | `+2.26` | **0** | TCP SYN held silently until clone attaches (`< 1 s` RTO); zero proxy hop once attached |
| **Proxy ClientHello hold** | 150 | **152.53** `[152.40–152.59]` | 152.89 `[152.62–152.92]` | `+2.53` | **0** | TCP connects immediately; TLS handshake completes seamlessly after clone attach |
| **Switch SYN packet hold** | 150 | **152.35** `[152.30–152.47]` | 152.62 `[152.57–152.70]` | `+2.35` | **0** | TCP SYN held silently until clone attaches (`< 1 s` RTO); zero proxy hop once attached |
| **Proxy hold timeout (`50 ms` cap)** | 200 | **51.48** `[51.44–51.49]` | 51.53 `[51.46–51.63]` | `+1.48` | **0** | Explicit TLS fatal `internal_error` alert (`0x50`) at deadline; held buffer freed |

**Architectural trade-off (Proxy Hold vs Switch Hold):**
- **Shared-IPv4 port-443 (`SharedProxy` / `DedicatedUrl`) MUST use Proxy-side ClientHello hold** (implemented in `ScaleFromZeroCoordinator` + `ProxyTierServer`): a TCP `SYN` arriving on a shared IPv4 carries no hostname, so the proxy cannot know which service to wake until it accepts TCP and reads the TLS ClientHello SNI. Bonus: because the TCP 3-way handshake completes immediately, proxy-side hold cleanly tolerates cold starts `> 1,000 ms` (e.g., large GPU model preload) without hitting Linux's `1 s / 3 s / 7 s` RFC 6298 initial SYN retransmission backoff, AND returns an explicit TLS fatal `internal_error` alert (pass-through) or HTTP `503 Service Unavailable` + `Retry-After` (L7) on timeout or DoS hold-cap overflow.
- **Dedicated IP / `PublicIpv6` uses Switch-side SYN packet hold**: the destination IP identifies the service on the very first `SYN` packet, so holding `SYN` in the worker switch avoids a proxy hop entirely and delivers `0` SYN RTO stalls for every fast clone cold start (`< 1,000 ms`).

---

## 4. Production Implementation Summary (`crates/rvisor-infra-edge/src/proxy_tier.rs`)

All six Issue #101 items are implemented in `#![forbid(unsafe_code)]` pure Rust with zero new workspace dependencies and verified by permanent acceptance tests in `crates/rvisor-infra-edge/tests/acceptance_proxy_tier.rs`:

1. **Exposure & Domain Directory (`ExposureMode`, `DomainConfig`, `IngressDirectory`, `InMemoryIngressDirectory`, `AcmeHttp01Server`)**:
   - Strict separation between `apps_domain` (tenant wildcard services, intended for a dedicated registered domain on the Public Suffix List) and `api_domain` / `console_domain` — enforced at config creation, service registration, custom domain request, and live SNI resolution.
   - Single-label wildcard validation (`<label>.<apps_domain>`, `1..=63` lowercase `[a-z0-9-]`, no dots, no leading/trailing hyphen) + deterministic `derive_service_label()` delegating to `service_domains::format_service_label` (`<tenant>--[<env>--]<app>[--<member>]`, with SHA-256 truncation `<prefix<=56>-<6-hex>` when the label exceeds 63 bytes) — zero DNS writes and zero ACME cert requests per service create.
   - Fail-closed custom domain ownership state machine (`PendingOwnership -> Verified -> Revoked`) with constant-time TXT token verification, port-80 ACME HTTP-01 challenge responder (`AcmeHttp01Server`), and dangling-CNAME quarantine preventing cross-tenant takeover after service deletion.
   - *Control-plane seam (Issue #105)*: `IngressDirectory` and `ReplicaWakeup` are pluggable traits in `rvisor-infra-edge` so `rvisor-infra-api` supplies authoritative domain records, certificate key signers, and scale-from-zero placement triggers.
2. **Named Balancing Policies (`BalancingPolicy`, `ServicePool`, `InFlightLease`)**:
   - Zero tenant code runs in the proxy.
   - `RoundRobin`, `LeastInFlight`, Mirrokni/Google `BoundedConsistentHash { key_source: ClientAddr | Header | Cookie, load_bound_pct }` (proving `<= ceil(1.25 * average)` cap and hot-key spill across replicas), and `LeastLoadedReported { max_staleness_ms }` (consuming replica-reported `/run/rvisor` scores with safe staleness fallback to `LeastInFlight`).
   - Strictly filters out `Draining`, `Removed`, and `Unhealthy` replicas for new assignments; RAII `InFlightLease` makes counter leaks impossible.
3. **Scale-From-Zero Hold (`ScaleFromZeroCoordinator`, `ReplicaWakeup`)**:
   - Coalesced wakeup across concurrent cold arrivals, bounded per-service + global connection and byte caps (DoS protection), seamless ClientHello replay on attach, and explicit TLS fatal alert / HTTP `503 Retry-After` on timeout.
4. **Graceful Draining for Both Departing Replicas AND Departing Proxy Nodes (Hazard B:F4.1)**:
   - `ProxyTierServer::begin_replica_drain(service_id, replica_id, timeout)`: removes the departing replica from new placements immediately, allows existing long-lived streams (WebSocket/SSE/gRPC) on that replica to finish cleanly, leaves healthy replicas' streams untouched, and forcibly resets only remaining stalled streams on the departing replica at deadline.
   - `StickyFrontBalancer` + `StickyTcpFrontBalancer`: resolves Hazard B:F4.1 (`Active -> Draining(deadline) -> Stopped`) by pinning existing 5-tuple client flows to their departing proxy node while routing 100% of new flows away via consistent hashing over `Active` nodes (explicitly contrasted against stateless consistent hashing in tests).
5. **Client Address Preservation on Every Path**:
   - Pass-through SNI leg (`ProxyTierServer`): PROXY protocol v2 binary preamble carrying exact client IPv4/IPv6 + port AND `PP2_TYPE_AUTHORITY` (`0x02`) TLV.
   - Chained pass-through -> per-service tenant router (`PerServiceTenantRouter`): decodes incoming PROXY v2 and forwards the **exact original external client address** (never the shared proxy's IP) via chained PROXY v2 and/or anti-spoofing `X-Forwarded-For` + RFC 7239 `Forwarded` (with proper IPv6 bracketing `for="[2001:db8::1]"`).
   - Dedicated `PublicIpv6` path: preserves native L3 client IPv6 source unchanged via stateless `EdgeRouter`.

---

## 5. What Was Not Measured Here

- Multi-host WAN / intra-AZ network RTTs and kernel-bypass NIC drivers (`AF_XDP` / DPDK) — all benchmarks ran over Linux `6.18.58` loopback (`127.0.0.1:0`) inside WSL2, so wire RTTs between edge, tenant router, remote signer, and backend replicas are loopback RTTs (`~30–100 us`), not multi-AZ TCP RTTs.
- Multi-core NUMA scaling across 16–64 edge proxy cores (the throughput benchmark intentionally pins each proxy to `1` worker thread / `nbthread 1` to measure per-core efficiency cleanly).
- Real warden guest workloads vs `runsc` / native Linux (crate-level proxy tier evaluation; full end-to-end 3-column guest scoreboards live in `rvisor-bench`).
- Live ACME Let's Encrypt issuance against external DNS resolvers (ACME HTTP-01 challenge serving and TXT ownership state transitions are verified end-to-end over loopback sockets).

---

## 6. Verbatim Raw Outputs (3 Back-to-Back Release Runs)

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
