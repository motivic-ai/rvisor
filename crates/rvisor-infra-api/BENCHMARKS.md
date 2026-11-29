# `rvisor-infra-api` Benchmarks

Committed, reproducible `--release` benchmarks for `rvisor-infra-api`: multi-shard HTTP/1.1 keep-alive `POST /v1/sandboxes` ingest (1 shard vs 4 shards in the same run over real remote `LogServer` shards with buffered WAL, `MultiShardBackend`, `SplitAcrossShards`, salted SHA-256 structured tenant bearer auth, atomic dual token-bucket rate limiting, and per-tenant quota accounting, verifying `duplicates == 0` and `losses == 0`), `IngressDirectory` SNI lookup and `CertificateKeySource::fetch_for_sni_signer` across `1,000` vs `10,000` routes (custom-domain and platform wildcard fallback hits), `TenantAliasDirectory::lookup_by_network_owner` across `10,000` aliases, and the internal TLS 1.3 remote signer hot path (in-process RFC 8446 §4.4.3 validator + auth/limiter primitives and live HTTP/1.1 keep-alive `POST /v1/internal/ingress/sign`).

## Command

```sh
cargo bench -p rvisor-infra-api --bench api_perf
```

Benchmark source: [`benches/api_perf.rs`](benches/api_perf.rs).

---

## Run — Linux 6.18.58.1 (3 back-to-back trials)

- **Commit:** `7874e38d92d93951158001bd17193c16ba0d5718` (`7874e38`, branch `control-api-bench`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, LLVM `23.1.5`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads; 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM (16 GiB swap), `ext4` root filesystem on virtualized disk
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`#1 SMP PREEMPT_DYNAMIC`, WSL2 VM)

### Summary & Spread Across 3 Trials

#### 1. Multi-Shard HTTP/1.1 Keep-Alive `POST /v1/sandboxes` Ingest (`N=4,000`, Warmup=200, `SplitAcrossShards`, Salted SHA-256 Auth, Dual Token Bucket, Buffered WAL)

Every configuration below verified `duplicates == 0` and `losses == 0` across all `4,200` (`200` warmup + `4,000` timed) creates committed to remote `LogServer` shards over loopback TCP (`"RVSC"`).

| Shards | Clients (`c`) | Batch Window | Trial 1 (creates/s \| p50 \| p99) | Trial 2 (creates/s \| p50 \| p99) | Trial 3 (creates/s \| p50 \| p99) | 3-Trial Spread (Throughput \| p50 \| p99) |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | `0 µs` | 4,041.9/s \| 236.97 \| 373.12 µs | 4,138.9/s \| 234.82 \| 346.93 µs | 4,227.7/s \| 226.79 \| 354.32 µs | **4,041.9–4,227.7 creates/s** (p50 **226.79–236.97 µs** \| p99 346.93–373.12 µs) |
| 4 | 1 | `0 µs` | 3,950.2/s \| 241.72 \| 386.61 µs | 4,000.4/s \| 237.77 \| 357.59 µs | 3,991.6/s \| 241.00 \| 361.57 µs | **3,950.2–4,000.4 creates/s** (p50 **237.77–241.72 µs** \| p99 357.59–386.61 µs) |
| 1 | 8 | `0 µs` | 21,871.4/s \| 351.07 \| 539.84 µs | 21,993.7/s \| 350.79 \| 538.57 µs | 21,861.0/s \| 352.18 \| 529.43 µs | **21,861.0–21,993.7 creates/s** (p50 **350.79–352.18 µs** \| p99 529.43–539.84 µs) |
| 4 | 8 | `0 µs` | 24,352.0/s \| 311.88 \| 493.74 µs | 24,430.0/s \| 310.85 \| 498.36 µs | 24,144.1/s \| 315.42 \| 508.41 µs | **24,144.1–24,430.0 creates/s** (p50 **310.85–315.42 µs** \| p99 493.74–508.41 µs) |
| 1 | 8 | `500 µs` (default) | 9,546.1/s \| 825.78 \| 997.71 µs | 9,522.2/s \| 826.08 \| 1,019.47 µs | 9,528.9/s \| 827.62 \| 985.81 µs | **9,522.2–9,546.1 creates/s** (p50 **825.78–827.62 µs** \| p99 985.81–1,019.47 µs) |
| 4 | 8 | `500 µs` (default) | 9,257.8/s \| 859.48 \| 1,039.92 µs | 9,268.1/s \| 858.94 \| 1,061.34 µs | 9,256.3/s \| 858.02 \| 1,045.85 µs | **9,256.3–9,268.1 creates/s** (p50 **858.02–859.48 µs** \| p99 1,039.92–1,061.34 µs) |

#### 2. `IngressDirectory` SNI Lookup & `CertificateKeySource` Lookup (`R=1,000` vs `R=10,000`, Cert=1,289 B, Key=249 B)

Throughput (`ops/s`) and tight-loop `mean` come from `100,000` un-instrumented random probes (`Warmup=5,000`); `p50`/`p99` come from `20,000` individually timed probes.

| Routes (`R`) | Route Kind | Operation | Trial 1 (p50 \| p99 \| ops/s) | Trial 2 (p50 \| p99 \| ops/s) | Trial 3 (p50 \| p99 \| ops/s) | 3-Trial Spread (p50 \| p99 \| Throughput) |
|---:|---|---|---:|---:|---:|---:|
| 1,000 | Custom domain | `IngressDirectory::lookup` | 211.0 \| 330.0 ns \| 5.09M/s | 220.0 \| 290.0 ns \| 5.07M/s | 220.0 \| 261.0 ns \| 5.05M/s | **211.0–220.0 ns** (p99 261.0–330.0 ns \| **5.05M–5.09M ops/s**) |
| 1,000 | Custom domain | `fetch_for_sni_signer` | 291.0 \| 410.0 ns \| 3.58M/s | 301.0 \| 401.0 ns \| 3.54M/s | 300.0 \| 371.0 ns \| 3.51M/s | **291.0–301.0 ns** (p99 371.0–410.0 ns \| **3.51M–3.58M ops/s**) |
| 1,000 | Platform wildcard | `IngressDirectory::lookup` | 190.0 \| 221.0 ns \| 5.69M/s | 190.0 \| 230.0 ns \| 5.67M/s | 191.0 \| 231.0 ns \| 5.58M/s | **190.0–191.0 ns** (p99 221.0–231.0 ns \| **5.58M–5.69M ops/s**) |
| 1,000 | Platform wildcard | `fetch_for_sni_signer` | 321.0 \| 361.0 ns \| 3.33M/s | 321.0 \| 461.0 ns \| 3.18M/s | 321.0 \| 361.0 ns \| 3.15M/s | **321.0–321.0 ns** (p99 361.0–461.0 ns \| **3.15M–3.33M ops/s**) |
| 10,000 | Custom domain | `IngressDirectory::lookup` | 320.0 \| 421.0 ns \| 3.30M/s | 321.0 \| 451.0 ns \| 2.96M/s | 321.0 \| 451.0 ns \| 3.21M/s | **320.0–321.0 ns** (p99 421.0–451.0 ns \| **2.96M–3.30M ops/s**) |
| 10,000 | Custom domain | `fetch_for_sni_signer` | 461.0 \| 581.0 ns \| 2.24M/s | 480.0 \| 741.0 ns \| 1.87M/s | 470.0 \| 681.0 ns \| 2.19M/s | **461.0–480.0 ns** (p99 581.0–741.0 ns \| **1.87M–2.24M ops/s**) |
| 10,000 | Platform wildcard | `IngressDirectory::lookup` | 230.0 \| 281.0 ns \| 4.62M/s | 231.0 \| 281.0 ns \| 4.59M/s | 231.0 \| 331.0 ns \| 4.60M/s | **230.0–231.0 ns** (p99 281.0–331.0 ns \| **4.59M–4.62M ops/s**) |
| 10,000 | Platform wildcard | `fetch_for_sni_signer` | 361.0 \| 441.0 ns \| 2.95M/s | 370.0 \| 431.0 ns \| 2.90M/s | 361.0 \| 451.0 ns \| 2.93M/s | **361.0–370.0 ns** (p99 431.0–451.0 ns \| **2.90M–2.95M ops/s**) |

#### 3. `TenantAliasDirectory::lookup_by_network_owner` (`A=10,000` Aliases Across 100 Tenants)

Throughput (`ops/s`) and tight-loop `mean` come from `200,000` random probes (`Warmup=10,000`); `p50`/`p99` come from `50,000` individually timed probes (including ~15–20 ns `Instant::now()` timer overhead).

| Probe | Trial 1 (p50 \| p99 \| mean \| ops/s) | Trial 2 (p50 \| p99 \| mean \| ops/s) | Trial 3 (p50 \| p99 \| mean \| ops/s) | 3-Trial Spread (p50 \| mean \| Throughput) |
|---|---:|---:|---:|---:|
| Hit (`A=10,000`) | 60.0 \| 80.0 \| 42.7 ns \| 23.40M/s | 60.0 \| 90.0 \| 44.7 ns \| 22.37M/s | 60.0 \| 81.0 \| 42.9 ns \| 23.33M/s | **60.0–60.0 ns** (mean **42.7–44.7 ns** \| **22.37M–23.40M ops/s**) |
| Miss (`A=10,000`) | 50.0 \| 70.0 \| 29.3 ns \| 34.10M/s | 50.0 \| 60.0 \| 29.1 ns \| 34.39M/s | 41.0 \| 60.0 \| 29.3 ns \| 34.09M/s | **41.0–50.0 ns** (mean **29.1–29.3 ns** \| **34.09M–34.39M ops/s**) |

#### 4. Internal Signer Hot Path

##### 4a. In-Process RFC 8446 §4.4.3 Validation, Salted SHA-256 Auth, and Dual Token-Bucket Primitives

`SignRateLimiter` itself is `pub(crate)` and is exercised end-to-end inside `ApiServer` on every live HTTP request in 4b; in-process rows below benchmark the public `validate_tls13_server_cert_verify_payload` validator, the same 16-round salted SHA-256 verifier (`TenantRegistry::authenticate_token`), and the same fixed-point micro-token `TokenBucket` engine (`TenantRegistry::try_reserve_create` + immediate drop).

| Primitive | Trial 1 (p50 \| p99 \| mean \| ops/s) | Trial 2 (p50 \| p99 \| mean \| ops/s) | Trial 3 (p50 \| p99 \| mean \| ops/s) | 3-Trial Spread (p50 \| mean \| Throughput) |
|---|---:|---:|---:|---:|
| `validate_tls13_server_cert_verify_payload` (SHA-256 ok, `B=100`) | 3.20 \| 3.21 \| 2.96 ns \| 337.7M/s | 3.21 \| 3.21 \| 3.00 ns \| 333.0M/s | 3.11 \| 3.21 \| 2.99 ns \| 334.1M/s | **3.11–3.21 ns** (mean **2.96–3.00 ns** \| **333.0M–337.7M ops/s**) |
| `validate_tls13_server_cert_verify_payload` (SHA-384 ok, `B=100`) | 3.11 \| 5.11 \| 3.06 ns \| 326.4M/s | 3.21 \| 3.31 \| 3.07 ns \| 325.5M/s | 3.20 \| 3.21 \| 3.01 ns \| 331.7M/s | **3.11–3.21 ns** (mean **3.01–3.07 ns** \| **325.5M–331.7M ops/s**) |
| `validate_tls13_server_cert_verify_payload` (oracle err, `B=100`) | 10.02 \| 10.12 \| 9.84 ns \| 101.7M/s | 10.12 \| 10.22 \| 9.86 ns \| 101.4M/s | 10.02 \| 10.12 \| 9.66 ns \| 103.5M/s | **10.02–10.12 ns** (mean **9.66–9.86 ns** \| **101.4M–103.5M ops/s**) |
| Salted SHA-256 `authenticate_token` (16 rounds) | 2,695.0 \| 2,736.0 \| 2,729.4 ns \| 366.4k/s | 2,715.0 \| 2,756.0 \| 2,736.8 ns \| 365.4k/s | 2,706.0 \| 2,765.0 \| 2,731.7 ns \| 366.1k/s | **2,695.0–2,715.0 ns** (mean **2.73–2.74 µs** \| **365.4k–366.4k ops/s**) |
| Dual `TokenBucket` `try_reserve_create` + drop | 220.0 \| 241.0 \| 206.6 ns \| 4.84M/s | 221.0 \| 241.0 \| 208.8 ns \| 4.79M/s | 220.0 \| 250.0 \| 208.0 ns \| 4.81M/s | **220.0–221.0 ns** (mean **206.6–208.8 ns** \| **4.79M–4.84M ops/s**) |

##### 4b. Live HTTP/1.1 Keep-Alive `POST /v1/internal/ingress/sign` (`N=4,000`, Warmup=200, `R=1,000`, Constant-Time `ingress_signer_token` Auth + `SignRateLimiter` + 64-Byte Mock `IngressRemoteSigner`)

| Clients (`c`) | Trial 1 (signs/s \| p50 \| p95 \| p99) | Trial 2 (signs/s \| p50 \| p95 \| p99) | Trial 3 (signs/s \| p50 \| p95 \| p99) | 3-Trial Spread (Throughput \| p50 \| p99) |
|---:|---:|---:|---:|---:|
| 1 | 10,458.5/s \| 90.09 \| 116.79 \| 191.16 µs | 10,268.6/s \| 91.60 \| 119.31 \| 168.59 µs | 10,452.5/s \| 89.87 \| 120.24 \| 166.04 µs | **10,268.6–10,458.5 signs/s** (p50 **89.87–91.60 µs** \| p99 166.04–191.16 µs) |
| 8 | 67,398.1/s \| 114.41 \| 133.52 \| 156.44 µs | 67,133.0/s \| 115.06 \| 133.55 \| 167.14 µs | 66,869.3/s \| 114.96 \| 133.73 \| 163.88 µs | **66,869.3–67,398.1 signs/s** (p50 **114.41–115.06 µs** \| p99 156.44–167.14 µs) |

---

### Raw Output (Verbatim)

```text
--- Trial 1 ---
    Finished `bench` profile [optimized] target(s) in 0.04s
     Running benches/api_perf.rs (target/release/build/rvisor-infra-api/31b1088fd6152777/out/api_perf-31b1088fd6152777)
=== rvisor-infra-api release performance benchmark ===
Topology: loopback TCP HTTP/1.1 keep-alive ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)

[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N=4000, warmup=200, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)
  shards=1 c=1  bw=  0us (N=4000):    4041.9 creates/s | p50= 236.97 us | p95= 305.99 us | p99= 373.12 us | mean= 245.95 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    3950.2 creates/s | p50= 241.72 us | p95= 318.85 us | p99= 386.61 us | mean= 251.72 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   21871.4 creates/s | p50= 351.07 us | p95= 447.32 us | p99= 539.84 us | mean= 362.47 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   24352.0 creates/s | p50= 311.88 us | p95= 420.13 us | p99= 493.74 us | mean= 324.64 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):    9546.1 creates/s | p50= 825.78 us | p95= 907.67 us | p99= 997.71 us | mean= 835.31 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):    9257.8 creates/s | p50= 859.48 us | p95= 953.73 us | p99=1039.92 us | mean= 860.80 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]

[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup=5000, thru=100000, lat=20000, cert=1289B, key=249B)
  R=1000  custom   lookup               : p50=  211.0 ns | p95=  251.0 ns | p99=  330.0 ns | mean= 196.5 ns |  5088135.7 ops/s
  R=1000  custom   fetch_for_sni_signer : p50=  291.0 ns | p95=  351.0 ns | p99=  410.0 ns | mean= 279.6 ns |  3577094.6 ops/s
  R=1000  wildcard lookup               : p50=  190.0 ns | p95=  211.0 ns | p99=  221.0 ns | mean= 175.7 ns |  5690067.5 ops/s
  R=1000  wildcard fetch_for_sni_signer : p50=  321.0 ns | p95=  341.0 ns | p99=  361.0 ns | mean= 300.6 ns |  3327085.1 ops/s
  R=10000 custom   lookup               : p50=  320.0 ns | p95=  381.0 ns | p99=  421.0 ns | mean= 303.3 ns |  3297182.8 ops/s
  R=10000 custom   fetch_for_sni_signer : p50=  461.0 ns | p95=  531.0 ns | p99=  581.0 ns | mean= 447.4 ns |  2235133.0 ops/s
  R=10000 wildcard lookup               : p50=  230.0 ns | p95=  261.0 ns | p99=  281.0 ns | mean= 216.6 ns |  4617399.3 ops/s
  R=10000 wildcard fetch_for_sni_signer : p50=  361.0 ns | p95=  401.0 ns | p99=  441.0 ns | mean= 338.5 ns |  2953885.0 ops/s

[3] TenantAliasDirectory::lookup_by_network_owner (A=10000 aliases across 100 tenants, warmup=10000, thru=200000, lat=50000)
  A=10000 hit  lookup_by_network_owner : p50=   60.0 ns | p95=   70.0 ns | p99=   80.0 ns | mean=  42.7 ns | 23401767.5 ops/s
  A=10000 miss lookup_by_network_owner : p50=   50.0 ns | p95=   60.0 ns | p99=   70.0 ns | mean=  29.3 ns | 34099718.8 ops/s

[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)
  validate_tls13_cert_verify (SHA-256 ok) : p50=  3.20 ns | p99=  3.21 ns | mean=  2.96 ns |  337690668.6 ops/s  (B=100/sample)
  validate_tls13_cert_verify (SHA-384 ok) : p50=  3.11 ns | p99=  5.11 ns | mean=  3.06 ns |  326354460.8 ops/s  (B=100/sample)
  validate_tls13_cert_verify (oracle err) : p50= 10.02 ns | p99= 10.12 ns | mean=  9.84 ns |  101657619.0 ops/s  (B=100/sample)
  salted SHA-256 authenticate_token (16r) : p50=2695.0 ns | p99=2736.0 ns | mean=2729.4 ns |     366375.6 ops/s
  dual TokenBucket try_reserve_create+drop: p50= 220.0 ns | p99= 241.0 ns | mean= 206.6 ns |    4839328.4 ops/s
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   10458.5 signs/s | p50=  90.09 us | p95= 116.79 us | p99= 191.16 us | mean=  94.86 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):   67398.1 signs/s | p50= 114.41 us | p95= 133.52 us | p99= 156.44 us | mean= 115.75 us
--- Trial 2 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/api_perf.rs (target/release/build/rvisor-infra-api/31b1088fd6152777/out/api_perf-31b1088fd6152777)
=== rvisor-infra-api release performance benchmark ===
Topology: loopback TCP HTTP/1.1 keep-alive ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)

[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N=4000, warmup=200, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)
  shards=1 c=1  bw=  0us (N=4000):    4138.9 creates/s | p50= 234.82 us | p95= 290.31 us | p99= 346.93 us | mean= 240.27 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    4000.4 creates/s | p50= 237.77 us | p95= 298.82 us | p99= 357.59 us | mean= 248.57 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   21993.7 creates/s | p50= 350.79 us | p95= 427.15 us | p99= 538.57 us | mean= 360.82 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   24430.0 creates/s | p50= 310.85 us | p95= 418.85 us | p99= 498.36 us | mean= 323.41 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):    9522.2 creates/s | p50= 826.08 us | p95= 910.83 us | p99=1019.47 us | mean= 835.98 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):    9268.1 creates/s | p50= 858.94 us | p95= 949.41 us | p99=1061.34 us | mean= 857.74 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]

[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup=5000, thru=100000, lat=20000, cert=1289B, key=249B)
  R=1000  custom   lookup               : p50=  220.0 ns | p95=  250.0 ns | p99=  290.0 ns | mean= 197.3 ns |  5069434.8 ops/s
  R=1000  custom   fetch_for_sni_signer : p50=  301.0 ns | p95=  351.0 ns | p99=  401.0 ns | mean= 282.1 ns |  3544524.5 ops/s
  R=1000  wildcard lookup               : p50=  190.0 ns | p95=  211.0 ns | p99=  230.0 ns | mean= 176.5 ns |  5666024.8 ops/s
  R=1000  wildcard fetch_for_sni_signer : p50=  321.0 ns | p95=  350.0 ns | p99=  461.0 ns | mean= 314.1 ns |  3183596.5 ops/s
  R=10000 custom   lookup               : p50=  321.0 ns | p95=  391.0 ns | p99=  451.0 ns | mean= 337.6 ns |  2962059.5 ops/s
  R=10000 custom   fetch_for_sni_signer : p50=  480.0 ns | p95=  601.0 ns | p99=  741.0 ns | mean= 534.6 ns |  1870585.1 ops/s
  R=10000 wildcard lookup               : p50=  231.0 ns | p95=  261.0 ns | p99=  281.0 ns | mean= 217.9 ns |  4588263.7 ops/s
  R=10000 wildcard fetch_for_sni_signer : p50=  370.0 ns | p95=  410.0 ns | p99=  431.0 ns | mean= 344.9 ns |  2899588.4 ops/s

[3] TenantAliasDirectory::lookup_by_network_owner (A=10000 aliases across 100 tenants, warmup=10000, thru=200000, lat=50000)
  A=10000 hit  lookup_by_network_owner : p50=   60.0 ns | p95=   71.0 ns | p99=   90.0 ns | mean=  44.7 ns | 22365210.5 ops/s
  A=10000 miss lookup_by_network_owner : p50=   50.0 ns | p95=   51.0 ns | p99=   60.0 ns | mean=  29.1 ns | 34387593.9 ops/s

[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)
  validate_tls13_cert_verify (SHA-256 ok) : p50=  3.21 ns | p99=  3.21 ns | mean=  3.00 ns |  332959419.9 ops/s  (B=100/sample)
  validate_tls13_cert_verify (SHA-384 ok) : p50=  3.21 ns | p99=  3.31 ns | mean=  3.07 ns |  325547538.4 ops/s  (B=100/sample)
  validate_tls13_cert_verify (oracle err) : p50= 10.12 ns | p99= 10.22 ns | mean=  9.86 ns |  101444858.8 ops/s  (B=100/sample)
  salted SHA-256 authenticate_token (16r) : p50=2715.0 ns | p99=2756.0 ns | mean=2736.8 ns |     365394.0 ops/s
  dual TokenBucket try_reserve_create+drop: p50= 221.0 ns | p99= 241.0 ns | mean= 208.8 ns |    4789156.9 ops/s
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   10268.6 signs/s | p50=  91.60 us | p95= 119.31 us | p99= 168.59 us | mean=  96.56 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):   67133.0 signs/s | p50= 115.06 us | p95= 133.55 us | p99= 167.14 us | mean= 116.73 us
--- Trial 3 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/api_perf.rs (target/release/build/rvisor-infra-api/31b1088fd6152777/out/api_perf-31b1088fd6152777)
=== rvisor-infra-api release performance benchmark ===
Topology: loopback TCP HTTP/1.1 keep-alive ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)

[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N=4000, warmup=200, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)
  shards=1 c=1  bw=  0us (N=4000):    4227.7 creates/s | p50= 226.79 us | p95= 288.33 us | p99= 354.32 us | mean= 235.17 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    3991.6 creates/s | p50= 241.00 us | p95= 306.80 us | p99= 361.57 us | mean= 249.12 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   21861.0 creates/s | p50= 352.18 us | p95= 433.42 us | p99= 529.43 us | mean= 362.98 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   24144.1 creates/s | p50= 315.42 us | p95= 418.94 us | p99= 508.41 us | mean= 327.93 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):    9528.9 creates/s | p50= 827.62 us | p95= 909.00 us | p99= 985.81 us | mean= 836.35 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):    9256.3 creates/s | p50= 858.02 us | p95= 954.82 us | p99=1045.85 us | mean= 857.74 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]

[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup=5000, thru=100000, lat=20000, cert=1289B, key=249B)
  R=1000  custom   lookup               : p50=  220.0 ns | p95=  241.0 ns | p99=  261.0 ns | mean= 198.2 ns |  5046525.2 ops/s
  R=1000  custom   fetch_for_sni_signer : p50=  300.0 ns | p95=  340.0 ns | p99=  371.0 ns | mean= 284.8 ns |  3511501.0 ops/s
  R=1000  wildcard lookup               : p50=  191.0 ns | p95=  220.0 ns | p99=  231.0 ns | mean= 179.2 ns |  5581558.8 ops/s
  R=1000  wildcard fetch_for_sni_signer : p50=  321.0 ns | p95=  350.0 ns | p99=  361.0 ns | mean= 317.6 ns |  3148123.6 ops/s
  R=10000 custom   lookup               : p50=  321.0 ns | p95=  391.0 ns | p99=  451.0 ns | mean= 311.6 ns |  3209387.6 ops/s
  R=10000 custom   fetch_for_sni_signer : p50=  470.0 ns | p95=  551.0 ns | p99=  681.0 ns | mean= 457.0 ns |  2188267.0 ops/s
  R=10000 wildcard lookup               : p50=  231.0 ns | p95=  271.0 ns | p99=  331.0 ns | mean= 217.5 ns |  4598272.2 ops/s
  R=10000 wildcard fetch_for_sni_signer : p50=  361.0 ns | p95=  401.0 ns | p99=  451.0 ns | mean= 341.4 ns |  2928906.6 ops/s

[3] TenantAliasDirectory::lookup_by_network_owner (A=10000 aliases across 100 tenants, warmup=10000, thru=200000, lat=50000)
  A=10000 hit  lookup_by_network_owner : p50=   60.0 ns | p95=   70.0 ns | p99=   81.0 ns | mean=  42.9 ns | 23334905.7 ops/s
  A=10000 miss lookup_by_network_owner : p50=   41.0 ns | p95=   51.0 ns | p99=   60.0 ns | mean=  29.3 ns | 34088821.2 ops/s

[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)
  validate_tls13_cert_verify (SHA-256 ok) : p50=  3.11 ns | p99=  3.21 ns | mean=  2.99 ns |  334092837.7 ops/s  (B=100/sample)
  validate_tls13_cert_verify (SHA-384 ok) : p50=  3.20 ns | p99=  3.21 ns | mean=  3.01 ns |  331678148.8 ops/s  (B=100/sample)
  validate_tls13_cert_verify (oracle err) : p50= 10.02 ns | p99= 10.12 ns | mean=  9.66 ns |  103490667.8 ops/s  (B=100/sample)
  salted SHA-256 authenticate_token (16r) : p50=2706.0 ns | p99=2765.0 ns | mean=2731.7 ns |     366076.1 ops/s
  dual TokenBucket try_reserve_create+drop: p50= 220.0 ns | p99= 250.0 ns | mean= 208.0 ns |    4807851.7 ops/s
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   10452.5 signs/s | p50=  89.87 us | p95= 120.24 us | p99= 166.04 us | mean=  94.91 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):   66869.3 signs/s | p50= 114.96 us | p95= 133.73 us | p99= 163.88 us | mean= 116.53 us
```

---

## Engineering Takeaways

1. **Multi-shard HTTP/1.1 keep-alive create ingest (`1` shard vs `4` shards) scales cleanly with zero duplicates and zero losses:**
   - With `batch_window = 0 µs` (opportunistic pipelined coalescing without artificial timer delay), 8 concurrent keep-alive clients sustain **21,861–21,994 creates/s** on 1 shard (`p50 350.79–352.18 µs`, `p99 529.43–539.84 µs`) and **24,144–24,430 creates/s** on 4 shards (`p50 310.85–315.42 µs`, `p99 493.74–508.41 µs`) — a clean, non-overlapping **+10–11% throughput gain** and **~37 µs lower p50** even against buffered-WAL loopback shards where `ShardLog` append itself is <1 µs.
   - All 4 shards receive balanced traffic under `SplitAcrossShards` (`[1042, 1066, 1045, 1047]` across `4,200` total creates at `c=8`) with **`duplicates == 0`** and **`losses == 0`** across every trial.
   - Comparing `batch_window = 0 µs` vs `DEFAULT_BATCH_WINDOW = 500 µs` at `c=8` quantifies the coalescing-window tradeoff directly: when concurrent callers (`c=8`) sit below `max_batch_size` (`64`), the `500 µs` timer sleeps the full window per batch, shifting `p50` from `311–352 µs` to `826–859 µs` (`9.26k–9.55k creates/s`). That window is designed to amortize durable `fdatasync` / Raft consensus commits (see `crates/rvisor-infra-log/BENCHMARKS.md`), while low-latency or already-pipelined workloads can reduce `batch_window` directly via `MultiShardConfig::with_batch_window`.
   - At `c=8`, multi-shard scaling on buffered loopback is bounded not by `ShardLog` but by the two loopback TCP/Condvar hops per create plus `TenantRegistry`'s `QuotaAccountingState::shard_usage` scan over `tracked_live` (which grows to `4,200` entries during the run under one mutex) — making `O(1)` incremental per-`(shard, tenant, tier)` usage counters the clearest future optimization if single-API-front create concurrency needs to scale well past `25k/s`.
2. **Fail-closed SNI routing and certificate lookup stay sub-microsecond at 10,000 routes:**
   - `IngressDirectory::lookup` stays at **190–220 ns p50** (`5.05M–5.69M ops/s`) at `R=1,000` and scales logarithmically to **230–321 ns p50** (`2.96M–4.62M ops/s`) at `R=10,000`, even with hostname normalization and fail-closed `DomainOwnership::Verified` enforcement.
   - Full `CertificateKeySource::fetch_for_sni_signer` (including `IngressDirectory::lookup`, ownership enforcement, and cloning a `1,289 B` PEM chain + `249 B` private key) completes in **291–321 ns p50** (`3.15M–3.58M ops/s`) at `R=1,000` and **361–480 ns p50** (`1.87M–2.95M ops/s`) at `R=10,000`.
   - Platform wildcard fallback lookups (`230–231 ns` at `R=10,000`) avoid the secondary `custom_domains` `BTreeMap` probe and resolve the single shared wildcard certificate in O(1) independent of route count (`361–370 ns` at `R=10,000` vs `461–480 ns` for per-domain custom leaf certs).
3. **Network-scoped alias lookup is ~43 ns mean (`>22M ops/s`) at 10,000 aliases:**
   - `TenantAliasDirectory::lookup_by_network_owner` delivers **42.7–44.7 ns mean** (`60 ns` p50 including `Instant::now()` overhead, **22.37M–23.40M ops/s**) on hits and **29.1–29.3 ns mean** (**34.09M–34.39M ops/s**) on misses across `10,000` aliases, giving `rvisor-worker-switch` internal DNS resolution orders of magnitude of headroom.
4. **Internal TLS 1.3 remote signing sustains >66k signs/s over loopback HTTP/1.1:**
   - Pure RFC 8446 §4.4.3 `validate_tls13_server_cert_verify_payload` costs **2.96–3.07 ns/op** (**325M–338M ops/s**) on valid SHA-256/SHA-384 payloads and rejects non-TLS signing oracles in **9.66–9.86 ns/op** (**>101M ops/s**).
   - Pure-Rust 16-round salted SHA-256 constant-time bearer verification (`authenticate_token`) costs **2.73–2.74 µs** (**365k–366k ops/s**), and the fixed-point dual `TokenBucket` check costs **206.6–208.8 ns** (**4.79M–4.84M ops/s**).
   - End-to-end live HTTP/1.1 keep-alive `POST /v1/internal/ingress/sign` (constant-time `ingress_signer_token` auth + JSON parse + strict Base64 decode + RFC 8446 check + 1,000-route fail-closed SNI/cert fetch + `SignRateLimiter::try_acquire` + mock 64-byte sign + JSON response) achieves **89.87–91.60 µs p50** (**10.27k–10.46k signs/s**) at `c=1` and scales 6.4× to **66,869–67,398 signs/s** (**114.41–115.06 µs p50**, **156.44–167.14 µs p99**) at `c=8`.

## Not Measured on This Host

- **Cross-host / cross-AZ WAN RTT and TLS termination overhead:** All HTTP/1.1 clients, `ApiServer`, and remote `LogServer` shards ran over plaintext loopback (`127.0.0.1`), so production cross-host / cross-AZ network RTT and TLS handshake/record framing are excluded.
- **Durable `SyncMode::Always` (`fdatasync`) and 3-node Raft quorum shard commit latency:** Arm 1 backs each remote `LogServer` shard with `SyncMode::Buffered` WAL files on a virtualized WSL2 `ext4` disk to isolate `rvisor-infra-api` front-door cost from virtualized `fdatasync` jitter (see `crates/rvisor-infra-log/BENCHMARKS.md` and `crates/rvisor-infra-membership/BENCHMARKS.md` for durable WAL and 3-node Raft measurements on this host).
- **Real cryptographic ECDSA P-256 / Ed25519 signing latency or external KMS/HSM RTT:** Arm 4b uses a fast in-memory mock `IngressRemoteSigner` to isolate API server authentication, RFC 8446 validation, fail-closed certificate resolution, `SignRateLimiter`, and HTTP/1.1 framing overhead.
- **High-fan-in concurrency (`c >= 64`), multi-process `ApiServer` scaling, and bare-metal Linux / native `arm64` hardware:** All trials ran on a single 16-core / 32-thread `x86_64` WSL2 VM.
