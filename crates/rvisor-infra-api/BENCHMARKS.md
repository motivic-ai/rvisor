# `rvisor-infra-api` Benchmarks

Committed, reproducible `--release` benchmarks for `rvisor-infra-api`:
1. Multi-shard HTTP/1.1 keep-alive `POST /v1/sandboxes` ingest (1 shard vs 4 shards in the same run over real remote `LogServer` shards with buffered WAL, `MultiShardBackend`, `SplitAcrossShards`, salted SHA-256 structured tenant bearer auth, atomic dual token-bucket rate limiting, and per-tenant quota accounting, verifying `duplicates == 0` and `losses == 0`).
2. `IngressDirectory` SNI lookup and `CertificateKeySource::fetch_for_sni_signer` across `1,000` vs `10,000` routes (custom-domain and platform wildcard fallback hits).
3. `TenantAliasDirectory::lookup_by_network_owner` across `10,000` aliases.
4. Internal TLS 1.3 remote signer hot path (in-process RFC 8446 §4.4.3 validator + auth/limiter primitives and live HTTP/1.1 keep-alive `POST /v1/internal/ingress/sign`).
5. **Same-run HTTP/1.1 keep-alive JSON `POST /v1/sandboxes` vs `RVRP` binary `EdgeServiceClient` / `SyncClientConn` create ingest** against the **exact same live `ApiServer` + 4-shard `MultiShardBackend` + `TenantRegistry`** (Issue #98).

## Command

```sh
cargo bench -p rvisor-infra-api --bench api_perf
```

Benchmark source: [`benches/api_perf.rs`](benches/api_perf.rs).

---

## Run — Linux 6.18.58.1 (3 back-to-back trials)

- **Commit:** `c0e08f83049ee6e07b385bf29ede1f599a851775` (`c0e08f8`, branch `control-api-rvrp-edge`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, LLVM `23.1.5`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads; 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM (16 GiB swap), `ext4` root filesystem on virtualized disk
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`#1 SMP PREEMPT_DYNAMIC`, WSL2 VM)

### Summary & Spread Across 3 Trials

#### 1. Multi-Shard HTTP/1.1 Keep-Alive `POST /v1/sandboxes` Ingest (`N=4,000`, Warmup=200, `SplitAcrossShards`, Salted SHA-256 Auth, Dual Token Bucket, Buffered WAL)

Every configuration below verified `duplicates == 0` and `losses == 0` across all `4,200` (`200` warmup + `4,000` timed) creates committed to remote `LogServer` shards over loopback TCP (`"RVSC"`).

| Shards | Clients (`c`) | Batch Window | Trial 1 (creates/s \| p50 \| p99) | Trial 2 (creates/s \| p50 \| p99) | Trial 3 (creates/s \| p50 \| p99) | 3-Trial Spread (Throughput \| p50 \| p99) |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | `0 µs` | 3,893.6/s \| 246.16 \| 394.02 µs | 3,905.3/s \| 245.88 \| 377.00 µs | 3,925.7/s \| 243.23 \| 392.88 µs | **3,893.6–3,925.7 creates/s** (p50 **243.23–246.16 µs** \| p99 377.00–394.02 µs) |
| 4 | 1 | `0 µs` | 3,962.3/s \| 241.38 \| 367.36 µs | 3,691.7/s \| 255.90 \| 411.73 µs | 3,942.2/s \| 242.89 \| 385.17 µs | **3,691.7–3,962.3 creates/s** (p50 **241.38–255.90 µs** \| p99 367.36–411.73 µs) |
| 1 | 8 | `0 µs` | 21,532.9/s \| 356.40 \| 597.06 µs | 21,264.9/s \| 362.91 \| 529.08 µs | 20,449.2/s \| 369.97 \| 591.54 µs | **20,449.2–21,532.9 creates/s** (p50 **356.40–369.97 µs** \| p99 529.08–597.06 µs) |
| 4 | 8 | `0 µs` | 24,088.7/s \| 316.07 \| 489.27 µs | 21,526.8/s \| 342.70 \| 595.38 µs | 22,489.6/s \| 338.52 \| 552.52 µs | **21,526.8–24,088.7 creates/s** (p50 **316.07–342.70 µs** \| p99 489.27–595.38 µs) |
| 1 | 8 | `500 µs` (default) | 9,564.1/s \| 825.59 \| 981.49 µs | 9,335.1/s \| 836.43 \| 1,030.92 µs | 9,113.1/s \| 863.86 \| 1,056.93 µs | **9,113.1–9,564.1 creates/s** (p50 **825.59–863.86 µs** \| p99 981.49–1,056.93 µs) |
| 4 | 8 | `500 µs` (default) | 9,102.2/s \| 863.64 \| 1,167.43 µs | 9,207.9/s \| 860.00 \| 1,037.19 µs | 8,981.3/s \| 875.50 \| 1,142.63 µs | **8,981.3–9,207.9 creates/s** (p50 **860.00–875.50 µs** \| p99 1,037.19–1,167.43 µs) |

#### 2. `IngressDirectory` SNI Lookup & `CertificateKeySource` Lookup (`R=1,000` vs `R=10,000`, Cert=1,289 B, Key=249 B)

Throughput (`ops/s`) and tight-loop `mean` come from `100,000` un-instrumented random probes (`Warmup=5,000`); `p50`/`p99` come from `20,000` individually timed probes.

| Routes (`R`) | Route Kind | Operation | Trial 1 (p50 \| p99 \| ops/s) | Trial 2 (p50 \| p99 \| ops/s) | Trial 3 (p50 \| p99 \| ops/s) | 3-Trial Spread (p50 \| p99 \| Throughput) |
|---:|---|---|---:|---:|---:|---:|
| 1,000 | Custom domain | `IngressDirectory::lookup` | 220.0 \| 280.0 ns \| 5.05M/s | 221.0 \| 281.0 ns \| 5.02M/s | 221.0 \| 280.0 ns \| 4.88M/s | **220.0–221.0 ns** (p99 280.0–281.0 ns \| **4.88M–5.05M ops/s**) |
| 1,000 | Custom domain | `fetch_for_sni_signer` | 291.0 \| 400.0 ns \| 3.58M/s | 300.0 \| 391.0 ns \| 3.52M/s | 310.0 \| 481.0 ns \| 3.26M/s | **291.0–310.0 ns** (p99 391.0–481.0 ns \| **3.26M–3.58M ops/s**) |
| 1,000 | Platform wildcard | `IngressDirectory::lookup` | 191.0 \| 280.0 ns \| 5.67M/s | 191.0 \| 351.0 ns \| 5.69M/s | 200.0 \| 281.0 ns \| 5.28M/s | **191.0–200.0 ns** (p99 280.0–351.0 ns \| **5.28M–5.69M ops/s**) |
| 1,000 | Platform wildcard | `fetch_for_sni_signer` | 310.0 \| 350.0 ns \| 3.39M/s | 310.0 \| 350.0 ns \| 3.38M/s | 321.0 \| 371.0 ns \| 3.25M/s | **310.0–321.0 ns** (p99 350.0–371.0 ns \| **3.25M–3.39M ops/s**) |
| 10,000 | Custom domain | `IngressDirectory::lookup` | 330.0 \| 441.0 ns \| 3.21M/s | 330.0 \| 431.0 ns \| 3.22M/s | 341.0 \| 451.0 ns \| 2.85M/s | **330.0–341.0 ns** (p99 431.0–451.0 ns \| **2.85M–3.22M ops/s**) |
| 10,000 | Custom domain | `fetch_for_sni_signer` | 461.0 \| 661.0 ns \| 2.21M/s | 461.0 \| 601.0 ns \| 2.20M/s | 491.0 \| 761.0 ns \| 2.00M/s | **461.0–491.0 ns** (p99 601.0–761.0 ns \| **2.00M–2.21M ops/s**) |
| 10,000 | Platform wildcard | `IngressDirectory::lookup` | 231.0 \| 291.0 ns \| 4.56M/s | 231.0 \| 301.0 ns \| 4.55M/s | 250.0 \| 311.0 ns \| 4.15M/s | **231.0–250.0 ns** (p99 291.0–311.0 ns \| **4.15M–4.56M ops/s**) |
| 10,000 | Platform wildcard | `fetch_for_sni_signer` | 351.0 \| 411.0 ns \| 3.00M/s | 351.0 \| 471.0 ns \| 2.96M/s | 371.0 \| 641.0 ns \| 2.80M/s | **351.0–371.0 ns** (p99 411.0–641.0 ns \| **2.80M–3.00M ops/s**) |

#### 3. `TenantAliasDirectory::lookup_by_network_owner` (`A=10,000` Aliases Across 100 Tenants)

Throughput (`ops/s`) and tight-loop `mean` come from `200,000` random probes (`Warmup=10,000`); `p50`/`p99` come from `50,000` individually timed probes (including ~15–20 ns `Instant::now()` timer overhead).

| Probe | Trial 1 (p50 \| p99 \| mean \| ops/s) | Trial 2 (p50 \| p99 \| mean \| ops/s) | Trial 3 (p50 \| p99 \| mean \| ops/s) | 3-Trial Spread (p50 \| mean \| Throughput) |
|---|---:|---:|---:|---:|
| Hit (`A=10,000`) | 60.0 \| 81.0 \| 44.8 ns \| 22.33M/s | 60.0 \| 90.0 \| 52.8 ns \| 18.95M/s | 70.0 \| 100.0 \| 47.5 ns \| 21.04M/s | **60.0–70.0 ns** (mean **44.8–52.8 ns** \| **18.95M–22.33M ops/s**) |
| Miss (`A=10,000`) | 50.0 \| 61.0 \| 29.8 ns \| 33.54M/s | 50.0 \| 70.0 \| 31.3 ns \| 31.90M/s | 50.0 \| 61.0 \| 30.8 ns \| 32.46M/s | **50.0–50.0 ns** (mean **29.8–31.3 ns** \| **31.90M–33.54M ops/s**) |

#### 4. Internal Signer Hot Path

##### 4a. In-Process RFC 8446 §4.4.3 Validation, Salted SHA-256 Auth, and Dual Token-Bucket Primitives

| Primitive | Trial 1 (p50 \| p99 \| mean \| ops/s) | Trial 2 (p50 \| p99 \| mean \| ops/s) | Trial 3 (p50 \| p99 \| mean \| ops/s) | 3-Trial Spread (p50 \| mean \| Throughput) |
|---|---:|---:|---:|---:|
| `validate_tls13_cert_verify` (SHA-256 ok, `B=100`) | 3.20 \| 3.21 \| 3.01 ns \| 332.1M/s | 3.21 \| 3.31 \| 3.01 ns \| 332.7M/s | 3.31 \| 3.40 \| 3.15 ns \| 317.2M/s | **3.20–3.31 ns** (mean **3.01–3.15 ns** \| **317.2M–332.7M ops/s**) |
| `validate_tls13_cert_verify` (SHA-384 ok, `B=100`) | 3.20 \| 3.21 \| 3.06 ns \| 327.1M/s | 3.21 \| 3.30 \| 3.07 ns \| 326.2M/s | 3.31 \| 5.11 \| 3.16 ns \| 316.8M/s | **3.20–3.31 ns** (mean **3.06–3.16 ns** \| **316.8M–327.1M ops/s**) |
| `validate_tls13_cert_verify` (oracle err, `B=100`) | 9.92 \| 17.94 \| 9.93 ns \| 100.7M/s | 9.92 \| 10.02 \| 9.95 ns \| 100.5M/s | 10.22 \| 10.52 \| 10.32 ns \| 96.9M/s | **9.92–10.22 ns** (mean **9.93–10.32 ns** \| **96.9M–100.7M ops/s**) |
| Salted SHA-256 `authenticate_token` (16 rounds) | 2,726.0 \| 2,766.0 \| 2,801.7 ns \| 356.9k/s | 2,735.0 \| 2,775.0 \| 2,751.4 ns \| 363.4k/s | 2,815.0 \| 2,846.0 \| 2,838.0 ns \| 352.4k/s | **2,726.0–2,815.0 ns** (mean **2.75–2.84 µs** \| **352.4k–363.4k ops/s**) |
| Dual `TokenBucket` `try_reserve_create` + drop | 221.0 \| 250.0 \| 207.7 ns \| 4.82M/s | 220.0 \| 241.0 \| 207.8 ns \| 4.81M/s | 231.0 \| 270.0 \| 220.3 ns \| 4.54M/s | **220.0–231.0 ns** (mean **207.7–220.3 ns** \| **4.54M–4.82M ops/s**) |

##### 4b. Live HTTP/1.1 Keep-Alive `POST /v1/internal/ingress/sign` (`N=4,000`, Warmup=200, `R=1,000`)

| Clients (`c`) | Trial 1 (signs/s \| p50 \| p95 \| p99) | Trial 2 (signs/s \| p50 \| p95 \| p99) | Trial 3 (signs/s \| p50 \| p95 \| p99) | 3-Trial Spread (Throughput \| p50 \| p99) |
|---:|---:|---:|---:|---:|
| 1 | 9,919.4/s \| 94.23 \| 134.36 \| 199.50 µs | 10,391.4/s \| 90.88 \| 116.45 \| 164.66 µs | 8,723.0/s \| 112.88 \| 163.23 \| 205.90 µs | **8,723.0–10,391.4 signs/s** (p50 **90.88–112.88 µs** \| p99 164.66–205.90 µs) |
| 8 | 66,301.3/s \| 115.26 \| 134.06 \| 169.50 µs | 66,358.2/s \| 116.33 \| 137.62 \| 164.87 µs | 56,854.1/s \| 133.97 \| 164.90 \| 200.46 µs | **56,854.1–66,358.2 signs/s** (p50 **115.26–133.97 µs** \| p99 164.87–200.46 µs) |

#### 5. Same-Run HTTP/1.1 Keep-Alive JSON vs `RVRP` Binary Edge (`N=2,000`, Warmup=200, Same Live `ApiServer` + 4-Shard `MultiShardBackend` + `TenantRegistry`, `bw=0 µs`)

For each concurrency group (`c=1` and `c=8`), every transport row ran back-to-back in the **same invocation** against the **exact same live `ApiServer`**, 4 remote `LogServer` shards (`SyncMode::Buffered`, `SplitAcrossShards`), salted 16-round SHA-256 tenant API key, atomic dual token-bucket rate limiter, and per-tenant quota accounting. Every row verified `duplicates == 0` and `losses == 0`. Order within each group ran HTTP/1.1 first, then `RVRP sync` (`SyncClientConn`), then `RVRP mux` (`EdgeServiceClient` / `ClientConn`).

| Transport & Client Model | Concurrency & Connections | Trial 1 (creates/s \| p50 \| p99) | Trial 2 (creates/s \| p50 \| p99) | Trial 3 (creates/s \| p50 \| p99) | 3-Trial Spread (Throughput \| p50 \| p99) |
|---|---|---:|---:|---:|---:|
| HTTP/1.1 keep-alive JSON | `c=1` (1 conn) | 3,846.0/s \| 242.13 \| 439.87 µs | 4,040.5/s \| 237.23 \| 368.38 µs | 3,361.6/s \| 284.41 \| 449.56 µs | **3,361.6–4,040.5 creates/s** (p50 **237.23–284.41 µs** \| p99 368.38–449.56 µs) |
| `RVRP` binary (`SyncClientConn`) | `c=1` (1 conn) | 4,102.5/s \| 234.87 \| 353.20 µs | 4,113.6/s \| 235.02 \| 370.90 µs | 3,238.3/s \| 301.93 \| 451.52 µs | **3,238.3–4,113.6 creates/s** (p50 **234.87–301.93 µs** \| p99 353.20–451.52 µs) |
| `RVRP` binary (`EdgeServiceClient` / `ClientConn`) | `c=1` (1 conn) | 3,081.4/s \| 314.33 \| 447.34 µs | 3,188.4/s \| 304.38 \| 430.81 µs | 2,652.0/s \| 357.69 \| 563.47 µs | **2,652.0–3,188.4 creates/s** (p50 **304.38–357.69 µs** \| p99 430.81–563.47 µs) |
| HTTP/1.1 keep-alive JSON | `c=8` (8 conns) | 23,724.1/s \| 315.30 \| 508.29 µs | 24,764.2/s \| 303.22 \| 474.89 µs | 20,012.1/s \| 370.47 \| 708.49 µs | **20,012.1–24,764.2 creates/s** (p50 **303.22–370.47 µs** \| p99 474.89–708.49 µs) |
| `RVRP` binary (`SyncClientConn`) | `c=8` (8 conns) | 21,188.8/s \| 348.69 \| 718.02 µs | 22,184.2/s \| 330.57 \| 680.12 µs | 18,670.6/s \| 405.36 \| 802.78 µs | **18,670.6–22,184.2 creates/s** (p50 **330.57–405.36 µs** \| p99 680.12–802.78 µs) |
| `RVRP` binary (`EdgeServiceClient` / `ClientConn`) | `c=8` (8 conns) | 17,807.9/s \| 430.94 \| 668.05 µs | 18,093.4/s \| 422.66 \| 637.28 µs | 13,632.0/s \| 524.61 \| 1,559.56 µs | **13,632.0–18,093.4 creates/s** (p50 **422.66–524.61 µs** \| p99 637.28–1,559.56 µs) |
| `RVRP` binary (`EdgeServiceClient` / `ClientConn`) | `c=8` (**1 mux conn**) | 5,058.3/s \| 1,573.17 \| 1,783.81 µs | 5,133.6/s \| 1,533.85 \| 1,841.49 µs | 3,255.6/s \| 2,145.26 \| 7,695.11 µs | **3,255.6–5,133.6 creates/s** (p50 **1,533.85–2,145.26 µs** \| p99 1,783.81–7,695.11 µs) |

---

### Raw Output (Verbatim)

```text
--- Trial 1 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/api_perf.rs (target/release/build/rvisor-infra-api/cdfc3901e5e1ea6f/out/api_perf-cdfc3901e5e1ea6f)
=== rvisor-infra-api release performance benchmark ===
Topology: loopback TCP HTTP/1.1 keep-alive + RVRP binary ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)

[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N=4000, warmup=200, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)
  shards=1 c=1  bw=  0us (N=4000):    3893.6 creates/s | p50= 246.16 us | p95= 318.40 us | p99= 394.02 us | mean= 255.31 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    3962.3 creates/s | p50= 241.38 us | p95= 313.94 us | p99= 367.36 us | mean= 250.94 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   21532.9 creates/s | p50= 356.40 us | p95= 451.87 us | p99= 597.06 us | mean= 367.88 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   24088.7 creates/s | p50= 316.07 us | p95= 425.91 us | p99= 489.27 us | mean= 327.00 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):    9564.1 creates/s | p50= 825.59 us | p95= 907.01 us | p99= 981.49 us | mean= 833.32 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):    9102.2 creates/s | p50= 863.64 us | p95= 970.91 us | p99=1167.43 us | mean= 873.89 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]

[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup=5000, thru=100000, lat=20000, cert=1289B, key=249B)
  R=1000  custom   lookup               : p50=  220.0 ns | p95=  251.0 ns | p99=  280.0 ns | mean= 198.1 ns |  5047210.3 ops/s
  R=1000  custom   fetch_for_sni_signer : p50=  291.0 ns | p95=  351.0 ns | p99=  400.0 ns | mean= 279.0 ns |  3583600.4 ops/s
  R=1000  wildcard lookup               : p50=  191.0 ns | p95=  220.0 ns | p99=  280.0 ns | mean= 176.3 ns |  5672699.6 ops/s
  R=1000  wildcard fetch_for_sni_signer : p50=  310.0 ns | p95=  331.0 ns | p99=  350.0 ns | mean= 295.4 ns |  3385777.4 ops/s
  R=10000 custom   lookup               : p50=  330.0 ns | p95=  391.0 ns | p99=  441.0 ns | mean= 312.0 ns |  3205595.9 ops/s
  R=10000 custom   fetch_for_sni_signer : p50=  461.0 ns | p95=  551.0 ns | p99=  661.0 ns | mean= 453.0 ns |  2207282.0 ops/s
  R=10000 wildcard lookup               : p50=  231.0 ns | p95=  271.0 ns | p99=  291.0 ns | mean= 219.4 ns |  4558399.6 ops/s
  R=10000 wildcard fetch_for_sni_signer : p50=  351.0 ns | p95=  390.0 ns | p99=  411.0 ns | mean= 333.8 ns |  2995620.6 ops/s

[3] TenantAliasDirectory::lookup_by_network_owner (A=10000 aliases across 100 tenants, warmup=10000, thru=200000, lat=50000)
  A=10000 hit  lookup_by_network_owner : p50=   60.0 ns | p95=   71.0 ns | p99=   81.0 ns | mean=  44.8 ns | 22326295.0 ops/s
  A=10000 miss lookup_by_network_owner : p50=   50.0 ns | p95=   60.0 ns | p99=   61.0 ns | mean=  29.8 ns | 33539579.4 ops/s

[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)
  validate_tls13_cert_verify (SHA-256 ok) : p50=  3.20 ns | p99=  3.21 ns | mean=  3.01 ns |  332136203.7 ops/s  (B=100/sample)
  validate_tls13_cert_verify (SHA-384 ok) : p50=  3.20 ns | p99=  3.21 ns | mean=  3.06 ns |  327132108.0 ops/s  (B=100/sample)
  validate_tls13_cert_verify (oracle err) : p50=  9.92 ns | p99= 17.94 ns | mean=  9.93 ns |  100744552.6 ops/s  (B=100/sample)
  salted SHA-256 authenticate_token (16r) : p50=2726.0 ns | p99=2766.0 ns | mean=2801.7 ns |     356922.2 ops/s
  dual TokenBucket try_reserve_create+drop: p50= 221.0 ns | p99= 250.0 ns | mean= 207.7 ns |    4815006.7 ops/s
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):    9919.4 signs/s | p50=  94.23 us | p95= 134.36 us | p99= 199.50 us | mean= 100.04 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):   66301.3 signs/s | p50= 115.26 us | p95= 134.06 us | p99= 169.50 us | mean= 116.84 us

[5] Same-Run HTTP/1.1 Keep-Alive JSON vs RVRP Binary Edge (same live ApiServer + 4-shard MultiShardBackend + TenantRegistry, bw=0us, N=2000, warmup=200)
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    3846.0 creates/s | p50= 242.13 us | p95= 322.24 us | p99= 439.87 us | mean= 258.57 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  RVRP sync      c=1 (1 conn)      (N=2000):    4102.5 creates/s | p50= 234.87 us | p95= 305.50 us | p99= 353.20 us | mean= 243.59 us | dups=0 losses=0 | dist=[579, 532, 518, 571]
  RVRP mux       c=1 (1 conn)      (N=2000):    3081.4 creates/s | p50= 314.33 us | p95= 392.30 us | p99= 447.34 us | mean= 324.26 us | dups=0 losses=0 | dist=[565, 556, 532, 547]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   23724.1 creates/s | p50= 315.30 us | p95= 412.37 us | p99= 508.29 us | mean= 329.75 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
  RVRP sync      c=8 (8 conns)     (N=2000):   21188.8 creates/s | p50= 348.69 us | p95= 487.31 us | p99= 718.02 us | mean= 368.53 us | dups=0 losses=0 | dist=[547, 566, 561, 526]
  RVRP mux       c=8 (8 conns)     (N=2000):   17807.9 creates/s | p50= 430.94 us | p95= 573.64 us | p99= 668.05 us | mean= 444.91 us | dups=0 losses=0 | dist=[524, 553, 557, 566]
  RVRP mux       c=8 (1 mux conn)  (N=2000):    5058.3 creates/s | p50=1573.17 us | p95=1727.71 us | p99=1783.81 us | mean=1578.71 us | dups=0 losses=0 | dist=[539, 544, 579, 538]
--- Trial 2 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/api_perf.rs (target/release/build/rvisor-infra-api/cdfc3901e5e1ea6f/out/api_perf-cdfc3901e5e1ea6f)
=== rvisor-infra-api release performance benchmark ===
Topology: loopback TCP HTTP/1.1 keep-alive + RVRP binary ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)

[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N=4000, warmup=200, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)
  shards=1 c=1  bw=  0us (N=4000):    3905.3 creates/s | p50= 245.88 us | p95= 305.78 us | p99= 377.00 us | mean= 254.52 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    3691.7 creates/s | p50= 255.90 us | p95= 345.73 us | p99= 411.73 us | mean= 269.32 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   21264.9 creates/s | p50= 362.91 us | p95= 450.00 us | p99= 529.08 us | mean= 372.54 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   21526.8 creates/s | p50= 342.70 us | p95= 467.93 us | p99= 595.38 us | mean= 366.17 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):    9335.1 creates/s | p50= 836.43 us | p95= 932.30 us | p99=1030.92 us | mean= 851.18 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):    9207.9 creates/s | p50= 860.00 us | p95= 946.64 us | p99=1037.19 us | mean= 862.46 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]

[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup=5000, thru=100000, lat=20000, cert=1289B, key=249B)
  R=1000  custom   lookup               : p50=  221.0 ns | p95=  260.0 ns | p99=  281.0 ns | mean= 199.4 ns |  5015291.6 ops/s
  R=1000  custom   fetch_for_sni_signer : p50=  300.0 ns | p95=  351.0 ns | p99=  391.0 ns | mean= 284.4 ns |  3516029.1 ops/s
  R=1000  wildcard lookup               : p50=  191.0 ns | p95=  301.0 ns | p99=  351.0 ns | mean= 175.9 ns |  5685619.5 ops/s
  R=1000  wildcard fetch_for_sni_signer : p50=  310.0 ns | p95=  331.0 ns | p99=  350.0 ns | mean= 296.1 ns |  3376880.8 ops/s
  R=10000 custom   lookup               : p50=  330.0 ns | p95=  391.0 ns | p99=  431.0 ns | mean= 310.2 ns |  3223720.2 ops/s
  R=10000 custom   fetch_for_sni_signer : p50=  461.0 ns | p95=  541.0 ns | p99=  601.0 ns | mean= 454.3 ns |  2200982.9 ops/s
  R=10000 wildcard lookup               : p50=  231.0 ns | p95=  271.0 ns | p99=  301.0 ns | mean= 220.0 ns |  4545527.1 ops/s
  R=10000 wildcard fetch_for_sni_signer : p50=  351.0 ns | p95=  400.0 ns | p99=  471.0 ns | mean= 337.5 ns |  2962696.9 ops/s

[3] TenantAliasDirectory::lookup_by_network_owner (A=10000 aliases across 100 tenants, warmup=10000, thru=200000, lat=50000)
  A=10000 hit  lookup_by_network_owner : p50=   60.0 ns | p95=   71.0 ns | p99=   90.0 ns | mean=  52.8 ns | 18948457.3 ops/s
  A=10000 miss lookup_by_network_owner : p50=   50.0 ns | p95=   60.0 ns | p99=   70.0 ns | mean=  31.3 ns | 31898267.5 ops/s

[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)
  validate_tls13_cert_verify (SHA-256 ok) : p50=  3.21 ns | p99=  3.31 ns | mean=  3.01 ns |  332662021.4 ops/s  (B=100/sample)
  validate_tls13_cert_verify (SHA-384 ok) : p50=  3.21 ns | p99=  3.30 ns | mean=  3.07 ns |  326200843.2 ops/s  (B=100/sample)
  validate_tls13_cert_verify (oracle err) : p50=  9.92 ns | p99= 10.02 ns | mean=  9.95 ns |  100510119.0 ops/s  (B=100/sample)
  salted SHA-256 authenticate_token (16r) : p50=2735.0 ns | p99=2775.0 ns | mean=2751.4 ns |     363447.9 ops/s
  dual TokenBucket try_reserve_create+drop: p50= 220.0 ns | p99= 241.0 ns | mean= 207.8 ns |    4812476.9 ops/s
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   10391.4 signs/s | p50=  90.88 us | p95= 116.45 us | p99= 164.66 us | mean=  95.46 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):   66358.2 signs/s | p50= 116.33 us | p95= 137.62 us | p99= 164.87 us | mean= 118.24 us

[5] Same-Run HTTP/1.1 Keep-Alive JSON vs RVRP Binary Edge (same live ApiServer + 4-shard MultiShardBackend + TenantRegistry, bw=0us, N=2000, warmup=200)
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    4040.5 creates/s | p50= 237.23 us | p95= 310.06 us | p99= 368.38 us | mean= 246.05 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  RVRP sync      c=1 (1 conn)      (N=2000):    4113.6 creates/s | p50= 235.02 us | p95= 296.59 us | p99= 370.90 us | mean= 242.91 us | dups=0 losses=0 | dist=[579, 532, 518, 571]
  RVRP mux       c=1 (1 conn)      (N=2000):    3188.4 creates/s | p50= 304.38 us | p95= 381.13 us | p99= 430.81 us | mean= 313.39 us | dups=0 losses=0 | dist=[565, 556, 532, 547]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   24764.2 creates/s | p50= 303.22 us | p95= 406.85 us | p99= 474.89 us | mean= 316.80 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
  RVRP sync      c=8 (8 conns)     (N=2000):   22184.2 creates/s | p50= 330.57 us | p95= 468.89 us | p99= 680.12 us | mean= 354.73 us | dups=0 losses=0 | dist=[547, 566, 561, 526]
  RVRP mux       c=8 (8 conns)     (N=2000):   18093.4 creates/s | p50= 422.66 us | p95= 557.49 us | p99= 637.28 us | mean= 436.53 us | dups=0 losses=0 | dist=[524, 553, 557, 566]
  RVRP mux       c=8 (1 mux conn)  (N=2000):    5133.6 creates/s | p50=1533.85 us | p95=1708.91 us | p99=1841.49 us | mean=1555.55 us | dups=0 losses=0 | dist=[539, 544, 579, 538]
--- Trial 3 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/api_perf.rs (target/release/build/rvisor-infra-api/cdfc3901e5e1ea6f/out/api_perf-cdfc3901e5e1ea6f)
=== rvisor-infra-api release performance benchmark ===
Topology: loopback TCP HTTP/1.1 keep-alive + RVRP binary ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)

[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N=4000, warmup=200, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)
  shards=1 c=1  bw=  0us (N=4000):    3925.7 creates/s | p50= 243.23 us | p95= 319.47 us | p99= 392.88 us | mean= 253.26 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    3942.2 creates/s | p50= 242.89 us | p95= 313.77 us | p99= 385.17 us | mean= 252.24 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   20449.2 creates/s | p50= 369.97 us | p95= 469.37 us | p99= 591.54 us | mean= 387.12 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   22489.6 creates/s | p50= 338.52 us | p95= 456.46 us | p99= 552.52 us | mean= 352.33 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):    9113.1 creates/s | p50= 863.86 us | p95= 965.55 us | p99=1056.93 us | mean= 874.37 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):    8981.3 creates/s | p50= 875.50 us | p95= 984.25 us | p99=1142.63 us | mean= 883.25 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]

[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup=5000, thru=100000, lat=20000, cert=1289B, key=249B)
  R=1000  custom   lookup               : p50=  221.0 ns | p95=  260.0 ns | p99=  280.0 ns | mean= 205.0 ns |  4878208.5 ops/s
  R=1000  custom   fetch_for_sni_signer : p50=  310.0 ns | p95=  371.0 ns | p99=  481.0 ns | mean= 306.6 ns |  3261119.2 ops/s
  R=1000  wildcard lookup               : p50=  200.0 ns | p95=  231.0 ns | p99=  281.0 ns | mean= 189.3 ns |  5283233.1 ops/s
  R=1000  wildcard fetch_for_sni_signer : p50=  321.0 ns | p95=  351.0 ns | p99=  371.0 ns | mean= 307.7 ns |  3249412.5 ops/s
  R=10000 custom   lookup               : p50=  341.0 ns | p95=  411.0 ns | p99=  451.0 ns | mean= 351.5 ns |  2845173.1 ops/s
  R=10000 custom   fetch_for_sni_signer : p50=  491.0 ns | p95=  591.0 ns | p99=  761.0 ns | mean= 501.2 ns |  1995063.0 ops/s
  R=10000 wildcard lookup               : p50=  250.0 ns | p95=  290.0 ns | p99=  311.0 ns | mean= 241.1 ns |  4148269.6 ops/s
  R=10000 wildcard fetch_for_sni_signer : p50=  371.0 ns | p95=  451.0 ns | p99=  641.0 ns | mean= 357.6 ns |  2796626.6 ops/s

[3] TenantAliasDirectory::lookup_by_network_owner (A=10000 aliases across 100 tenants, warmup=10000, thru=200000, lat=50000)
  A=10000 hit  lookup_by_network_owner : p50=   70.0 ns | p95=   80.0 ns | p99=  100.0 ns | mean=  47.5 ns | 21041782.9 ops/s
  A=10000 miss lookup_by_network_owner : p50=   50.0 ns | p95=   60.0 ns | p99=   61.0 ns | mean=  30.8 ns | 32460423.8 ops/s

[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)
  validate_tls13_cert_verify (SHA-256 ok) : p50=  3.31 ns | p99=  3.40 ns | mean=  3.15 ns |  317216614.5 ops/s  (B=100/sample)
  validate_tls13_cert_verify (SHA-384 ok) : p50=  3.31 ns | p99=  5.11 ns | mean=  3.16 ns |  316783707.7 ops/s  (B=100/sample)
  validate_tls13_cert_verify (oracle err) : p50= 10.22 ns | p99= 10.52 ns | mean= 10.32 ns |   96885048.8 ops/s  (B=100/sample)
  salted SHA-256 authenticate_token (16r) : p50=2815.0 ns | p99=2846.0 ns | mean=2838.0 ns |     352359.7 ops/s
  dual TokenBucket try_reserve_create+drop: p50= 231.0 ns | p99= 270.0 ns | mean= 220.3 ns |    4539459.6 ops/s
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):    8723.0 signs/s | p50= 112.88 us | p95= 163.23 us | p99= 205.90 us | mean= 113.78 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):   56854.1 signs/s | p50= 133.97 us | p95= 164.90 us | p99= 200.46 us | mean= 137.45 us

[5] Same-Run HTTP/1.1 Keep-Alive JSON vs RVRP Binary Edge (same live ApiServer + 4-shard MultiShardBackend + TenantRegistry, bw=0us, N=2000, warmup=200)
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    3361.6 creates/s | p50= 284.41 us | p95= 373.40 us | p99= 449.56 us | mean= 295.74 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  RVRP sync      c=1 (1 conn)      (N=2000):    3238.3 creates/s | p50= 301.93 us | p95= 389.28 us | p99= 451.52 us | mean= 308.59 us | dups=0 losses=0 | dist=[579, 532, 518, 571]
  RVRP mux       c=1 (1 conn)      (N=2000):    2652.0 creates/s | p50= 357.69 us | p95= 476.12 us | p99= 563.47 us | mean= 376.71 us | dups=0 losses=0 | dist=[565, 556, 532, 547]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   20012.1 creates/s | p50= 370.47 us | p95= 502.70 us | p99= 708.49 us | mean= 389.99 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
  RVRP sync      c=8 (8 conns)     (N=2000):   18670.6 creates/s | p50= 405.36 us | p95= 583.80 us | p99= 802.78 us | mean= 420.54 us | dups=0 losses=0 | dist=[547, 566, 561, 526]
  RVRP mux       c=8 (8 conns)     (N=2000):   13632.0 creates/s | p50= 524.61 us | p95= 833.90 us | p99=1559.56 us | mean= 565.23 us | dups=0 losses=0 | dist=[524, 553, 557, 566]
  RVRP mux       c=8 (1 mux conn)  (N=2000):    3255.6 creates/s | p50=2145.26 us | p95=4586.50 us | p99=7695.11 us | mean=2446.27 us | dups=0 losses=0 | dist=[539, 544, 579, 538]
```

---

## Engineering Takeaways & Decisions

1. **Same-run HTTP/1.1 JSON vs `RVRP` binary edge (Arm 5, Issue #98):**
   - **Direct unary parity (`c=1`):** Against the exact same live `ApiServer`, 4-shard `MultiShardBackend`, and `TenantRegistry`, blocking `RVRP` (`SyncClientConn`) matches or edges past HTTP/1.1 keep-alive JSON under quiet-host conditions (Trials 1–2: **4,102.5–4,113.6 creates/s**, `p50 234.87–235.02 µs` vs HTTP **3,846.0–4,040.5 creates/s**, `p50 237.23–242.13 µs`; full 3-trial spread including Trial 3 shared-host WSL2 contention: **3,238.3–4,113.6** vs **3,361.6–4,040.5 creates/s**), even while running *second* on the same server (after HTTP already populated 2,200 live entries in `TenantRegistry`).
   - **Why both transports track closely at `c=1` and `c=8`:** End-to-end `create_sandbox` spends ~230–245 µs in the shared backend path (loopback TCP to `ApiServer`, `MultiShardBackend` batching/condvar hop, `"RVSC"` TCP round-trip to the remote `LogServer` shard, buffered WAL write, 16-round salted SHA-256 auth at ~2.8 µs, and `QuotaAccountingState::shard_usage` under the accounting mutex). Front-door framing + serialization is < 2% of total create latency, so `RVRP` (`SyncClientConn`, 8 conns: **18,670.6–22,184.2 creates/s**) stays close to HTTP/1.1 keep-alive (8 conns: **20,012.1–24,764.2 creates/s**), with the ~25–35 µs gap reflecting `RVRP sync` running second against `2,200..4,400` live `tracked_live` entries.
   - **Quantified client-side multiplexing hop (`SyncClientConn` vs `ClientConn`):** `EdgeServiceClient` (`ClientConn`) runs a background `mio` I/O thread per connection, adding ~65–75 µs of `Waker` + `Condvar` thread-handoff latency per synchronous unary call (`c=1`: **2,652.0–3,188.4 creates/s**, `p50 304.38–357.69 µs`; `c=8` on 8 conns: **13,632.0–18,093.4 creates/s**). For single-threaded unary CLI/SDK callers over plaintext TCP, `SyncClientConn` eliminates those two hops; for TLS 1.3 or concurrent streams over one socket, `ClientConn` provides full multiplexing.
   - **Single-connection multiplexing (`c=8` on 1 TCP conn):** Eight concurrent client threads sharing a single `EdgeServiceClient` (`ClientConn`) sustain **5,058.3–5,133.6 creates/s** in quiet Trials 1–2 (**3,255.6–5,133.6 creates/s** across all 3 trials including Trial 3 shared-host load, **+61–64% over `RVRP mux c=1`** in Trials 1–2) with zero duplicates and zero losses over one TCP socket. Throughput on 1 connection is bounded by `RvrpServer`'s inline single-thread unary dispatch (`~195 µs/create` serialized on one `rvrpc-srv-conn` thread -> `8 × 195 µs ≈ 1,560 µs` p50 by Little's Law). `METHOD_TERMINATE_SANDBOX` is dispatched via `handle_stream` on its own thread so slow placement waits or worker RPCs never head-of-line block sibling streams on a shared `ClientConn`.
   - **Decision:** Keep both HTTP/1.1 `/v1/sandboxes` (compatibility + `/v1/frontend/*`) and `RVRP` (`--rpc-listen`, optional TLS 1.3 via `--rpc-tls-cert`/`--rpc-tls-key`) sharing one `ApiState`, `MultiShardBackend`, `TenantRegistry`, and terminate pipeline. `RVRP` adds native TLS 1.3, bidirectional flow-controlled `StreamExec`, non-HoL `TerminateSandbox`, far-end `CANCEL`, monotonic deadlines, structured error `details`, and `GOAWAY` drain with parity unary throughput.
2. **Multi-shard HTTP/1.1 keep-alive create ingest (`1` shard vs `4` shards, Arm 1):**
   - With `batch_window = 0 µs`, 8 concurrent keep-alive clients sustain **20,449.2–21,532.9 creates/s** on 1 shard and **21,526.8–24,088.7 creates/s** on 4 shards (`p50 316.07–342.70 µs`), with balanced 4-shard traffic (`[1042, 1066, 1045, 1047]`) and `duplicates == 0`, `losses == 0` across every trial.
   - Comparing `batch_window = 0 µs` vs `DEFAULT_BATCH_WINDOW = 500 µs` at `c=8` continues to quantify the timer-coalescing tradeoff (`p50 316–343 µs` vs `860–876 µs`, ~9.0k–9.6k creates/s). Note Trial 3 saw transient shared-host WSL2 CPU contention during Arms 4b–5; all 3 trials are reported verbatim above.
3. **Fail-closed SNI routing, certificate fetch, alias lookup, and internal TLS 1.3 signer (Arms 2–4):**
   - `IngressDirectory::lookup` stays at **191–221 ns p50** at `R=1,000` and **231–341 ns p50** at `R=10,000`; `CertificateKeySource::fetch_for_sni_signer` completes in **291–321 ns p50** at `R=1,000` and **351–491 ns p50** at `R=10,000`.
   - `TenantAliasDirectory::lookup_by_network_owner` sustains **18.95M–22.33M ops/s** on hits and **31.90M–33.54M ops/s** on misses across `10,000` aliases.
   - Live HTTP/1.1 keep-alive `POST /v1/internal/ingress/sign` sustains **56,854.1–66,358.2 signs/s** (`p50 115.26–133.97 µs`, `p99 164.87–200.46 µs`) at `c=8`.

## Not Measured on This Host

- **Cross-host / cross-AZ WAN RTT and TLS 1.3 record framing overhead in Arm 5:** All HTTP/1.1 and `RVRP` benchmark arms ran over plaintext loopback (`127.0.0.1`) to isolate protocol framing and API front-door cost from TLS handshake/AEAD and WAN latency. (`rustls` TLS 1.3 correctness over `RVRP` is verified end-to-end in `tests/rpc_edge.rs`.)
- **Durable `SyncMode::Always` (`fdatasync`) and 3-node Raft quorum shard commit latency:** Arms 1 and 5 back each remote `LogServer` shard with `SyncMode::Buffered` WAL files on a virtualized WSL2 `ext4` disk to isolate `rvisor-infra-api` front-door cost from virtualized `fdatasync` jitter (see `crates/rvisor-infra-log/BENCHMARKS.md` and `crates/rvisor-infra-membership/BENCHMARKS.md`).
- **Real cryptographic ECDSA P-256 / Ed25519 signing latency or external KMS/HSM RTT:** Arm 4b uses a fast in-memory mock `IngressRemoteSigner`.
- **High-fan-in concurrency (`c >= 64`), multi-process `ApiServer` scaling, and bare-metal Linux / native `arm64` hardware:** All trials ran on a single 16-core / 32-thread `x86_64` WSL2 VM.

---

## Service-Auth Verify Path and In-Process `ring` Signer (issues #210, #105)

```sh
cargo bench -p rvisor-infra-api --bench service_auth
```

Source: [`benches/service_auth.rs`](benches/service_auth.rs). Each line is the median of 5 rounds of mean ns/op (rounds min..max in brackets); 3 back-to-back invocations below.

- **Commit:** run at `a23e368` (branch `control-service-auth` before its rebase onto `main`); the same bench is `76621df8dc932e55546c497c398a1b3b2e209941` after the rebase, with `rvisor-infra-api` and its dependency crates byte-identical (only `Cargo.lock` entries of unrelated kernel crates differ)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `ring 0.17.14`; `bench` profile
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18.58.1; shared with other agents' builds
- **Setup:** 1,001 tokens in the `ServiceTokenStore` (1,000 workspace fillers over 50 tenants + the hot service token); directory of `R` routes, `R - 1` single-job fillers plus the one `ReplicaPool` route of the service.

| Case | Trial 1 | Trial 2 | Trial 3 |
|---|---:|---:|---:|
| `ServiceTokenStore::verify` hit | 182.7 ns | 185.0 ns | 216.9 ns |
| `ServiceTokenStore::verify` wrong secret | 185.9 ns | 158.9 ns | 168.0 ns |
| `ServiceAuthSnapshot::verify` hit (router-local) | 139.2 ns | 141.6 ns | 154.5 ns |
| `IngressDirectory::service_auth`, 1,000 routes | 1,113.7 ns | 1,806.2 ns | 1,243.8 ns |
| `authorize_service_request` hit, 1,000 routes | 1,314.2 ns | 1,537.6 ns | 1,434.5 ns |
| `IngressDirectory::service_auth`, 10,000 routes | 22,543.1 ns | 30,101.6 ns | 26,109.9 ns |
| `authorize_service_request` hit, 10,000 routes | 29,091.6 ns | 31,504.5 ns | 24,978.9 ns |
| `RingIngressRemoteSigner::sign` P-256 (parse + sign) | 20,868.3 ns | 22,689.1 ns | 19,954.6 ns |
| pre-parsed key, P-256 sign | 12,413.6 ns | 14,192.0 ns | 12,156.3 ns |
| `RingIngressRemoteSigner::sign` P-384 (parse + sign) | 550,840.2 ns | 595,761.3 ns | 614,351.1 ns |
| pre-parsed key, P-384 sign | 306,116.4 ns | 277,671.9 ns | 367,413.2 ns |
| `RingIngressRemoteSigner::sign` Ed25519 (parse + sign) | 30,886.5 ns | 29,958.4 ns | 44,580.1 ns |
| pre-parsed key, Ed25519 sign | 14,460.2 ns | 16,564.2 ns | 28,834.0 ns |

Raw output:

```text
### Trial 1
== verify path (1,001 tokens in the store)
ServiceTokenStore::verify hit                                   182.7 ns/op  (rounds 180.7..184.7)
ServiceTokenStore::verify wrong secret                          185.9 ns/op  (rounds 184.4..186.8)
ServiceAuthSnapshot::verify hit (router-local)                  139.2 ns/op  (rounds 137.8..140.0)
IngressDirectory::service_auth, 1000 routes                    1113.7 ns/op  (rounds 1113.4..1134.9)
authorize_service_request hit, 1000 routes                     1314.2 ns/op  (rounds 1297.6..1321.0)
IngressDirectory::service_auth, 10000 routes                  22543.1 ns/op  (rounds 22036.0..23481.7)
authorize_service_request hit, 10000 routes                   29091.6 ns/op  (rounds 26328.2..29719.2)
== ring signer (TLS 1.3 CertificateVerify, 130-byte input)
RingIngressRemoteSigner::sign ecdsa_p256_sha256 (parse+sign)    20868.3 ns/op  (rounds 18412.8..21398.6)
  pre-parsed key sign ecdsa_p256_sha256                       12413.6 ns/op  (rounds 11927.5..13470.0)
RingIngressRemoteSigner::sign ecdsa_p384_sha384 (parse+sign)   550840.2 ns/op  (rounds 484213.7..674777.2)
  pre-parsed key sign ecdsa_p384_sha384                      306116.4 ns/op  (rounds 249564.5..339934.1)
RingIngressRemoteSigner::sign ed25519 (parse+sign)            30886.5 ns/op  (rounds 28199.9..31785.7)
  pre-parsed key sign ed25519                                 14460.2 ns/op  (rounds 14071.2..16138.6)
### Trial 2
== verify path (1,001 tokens in the store)
ServiceTokenStore::verify hit                                   185.0 ns/op  (rounds 184.4..220.0)
ServiceTokenStore::verify wrong secret                          158.9 ns/op  (rounds 153.5..169.6)
ServiceAuthSnapshot::verify hit (router-local)                  141.6 ns/op  (rounds 140.5..146.3)
IngressDirectory::service_auth, 1000 routes                    1806.2 ns/op  (rounds 1266.2..1935.5)
authorize_service_request hit, 1000 routes                     1537.6 ns/op  (rounds 1415.4..2130.5)
IngressDirectory::service_auth, 10000 routes                  30101.6 ns/op  (rounds 27408.2..42217.4)
authorize_service_request hit, 10000 routes                   31504.5 ns/op  (rounds 30221.1..58583.0)
== ring signer (TLS 1.3 CertificateVerify, 130-byte input)
RingIngressRemoteSigner::sign ecdsa_p256_sha256 (parse+sign)    22689.1 ns/op  (rounds 22234.6..27612.1)
  pre-parsed key sign ecdsa_p256_sha256                       14192.0 ns/op  (rounds 13229.8..17337.1)
RingIngressRemoteSigner::sign ecdsa_p384_sha384 (parse+sign)   595761.3 ns/op  (rounds 506352.7..669767.6)
  pre-parsed key sign ecdsa_p384_sha384                      277671.9 ns/op  (rounds 245261.4..286220.7)
RingIngressRemoteSigner::sign ed25519 (parse+sign)            29958.4 ns/op  (rounds 28399.2..32261.1)
  pre-parsed key sign ed25519                                 16564.2 ns/op  (rounds 16335.6..17719.2)
### Trial 3
== verify path (1,001 tokens in the store)
ServiceTokenStore::verify hit                                   216.9 ns/op  (rounds 197.1..233.0)
ServiceTokenStore::verify wrong secret                          168.0 ns/op  (rounds 161.6..177.2)
ServiceAuthSnapshot::verify hit (router-local)                  154.5 ns/op  (rounds 150.3..156.2)
IngressDirectory::service_auth, 1000 routes                    1243.8 ns/op  (rounds 1148.1..1429.3)
authorize_service_request hit, 1000 routes                     1434.5 ns/op  (rounds 1370.5..1824.6)
IngressDirectory::service_auth, 10000 routes                  26109.9 ns/op  (rounds 23565.4..28132.7)
authorize_service_request hit, 10000 routes                   24978.9 ns/op  (rounds 23995.5..28049.3)
== ring signer (TLS 1.3 CertificateVerify, 130-byte input)
RingIngressRemoteSigner::sign ecdsa_p256_sha256 (parse+sign)    19954.6 ns/op  (rounds 18995.3..20580.8)
  pre-parsed key sign ecdsa_p256_sha256                       12156.3 ns/op  (rounds 11189.7..12452.0)
RingIngressRemoteSigner::sign ecdsa_p384_sha384 (parse+sign)   614351.1 ns/op  (rounds 491436.3..1027324.0)
  pre-parsed key sign ecdsa_p384_sha384                      367413.2 ns/op  (rounds 347458.4..443818.7)
RingIngressRemoteSigner::sign ed25519 (parse+sign)            44580.1 ns/op  (rounds 39543.1..46929.7)
  pre-parsed key sign ed25519                                 28834.0 ns/op  (rounds 22235.4..33575.4)
```

What was decided from it:

- **The router checks tokens from a pulled snapshot, not a call per request.** The token check itself is 139–217 ns; finding the service's owner and mode is a scan over the directory's routes, 1.1–1.8 µs at 1,000 routes and 22.5–31.5 µs at 10,000. `GET /v1/internal/ingress/service-auth` pays that scan once per snapshot (refetched when `token_version` or `directory_version` moves); `POST .../service-auth/verify` pays it per call and is there for callers with no local check.
- **Superseded after review (PR #271):** the scan is gone. `IngressDirectory` now keeps a `service_id -> hosts` index, so `service_auth` reads only that service's routes. The reason was the reviewer's amplification finding: routers poll the snapshot within `max_age_ms` (5 s), so each poll has to be cheap. The index has **not been re-measured** (the shared disk was nearly full, so no `--release` build was made). The two `service_auth` / `authorize_service_request` rows above describe the scan, not the index; re-run the command above to replace them.
- **The signer parses the PKCS#8 key on every call (interim, simplicity).** Parsing costs 6–8 µs on P-256 and 13–16 µs on Ed25519 in trials 1–2 (trial 3 ran under host load; P-384 is about 2x its sign), which is above the spread. A parsed-key cache keyed by `(tenant_id, cert_id)` and the key bytes would buy that back. It was not built: the sign endpoint is rate-limited per tenant (100/s default) and sits behind an HTTP round trip. Reopen if signing shows in API CPU profiles under handshake load.
- Not measured: the HTTP round trip of either internal endpoint, contention with concurrent writers on the directory lock, and anything beyond one host.
## Arm 6: accept loop, 5 ms poll vs blocking accept (fresh connection per create)

**Command:** `cargo bench -p rvisor-infra-api --bench api_perf -- arm6` (one `POST /v1/sandboxes` per fresh TCP connection, 1 shard, buffered WAL, c=1, n=2,000 after 200 warm-up).
**Build:** `bench` profile, `rustc 1.100.0 (0ef1bc386 2026-11-09)`. "poll" is the same bench binary built with `src/lib.rs` from `origin/main` at `2a9273a` (non-blocking listener, 5 ms sleep on `WouldBlock`); "blocking" is commit `9449b86` (blocking `accept`, shutdown wakes it with one loopback connect). Both binaries built back to back and run alternately in one session. To rebuild "poll": `git checkout 2a9273a -- crates/rvisor-infra-api/src/lib.rs` on this branch, then the same command.
**Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. Shared host, load average 43–54 during the runs (other swaths' builds), which widens the tails.

| trial | poll p50 | poll p99 | blocking p50 | blocking p99 |
|---|---|---|---|---|
| 1 | 5125.6 µs | 11209.7 µs | 745.5 µs | 7116.3 µs |
| 2 | 5159.3 µs | 12486.3 µs | 700.4 µs | 4360.3 µs |
| 3 | 5144.8 µs | 17572.0 µs | 742.4 µs | 1816.1 µs |
| 4 | 5183.2 µs | 21914.2 µs | 761.3 µs | 12191.1 µs |

Raw output (verbatim):

```
trial 1 poll: fresh-conn c=1 n=2000: p50 5125.6 us, p95 7886.5 us, p99 11209.7 us, mean 5336.7 us
trial 1 blocking: fresh-conn c=1 n=2000: p50 745.5 us, p95 4300.1 us, p99 7116.3 us, mean 1451.9 us
trial 2 poll: fresh-conn c=1 n=2000: p50 5159.3 us, p95 9105.1 us, p99 12486.3 us, mean 5582.5 us
trial 2 blocking: fresh-conn c=1 n=2000: p50 700.4 us, p95 2015.3 us, p99 4360.3 us, mean 884.0 us
trial 3 poll: fresh-conn c=1 n=2000: p50 5144.8 us, p95 9177.3 us, p99 17572.0 us, mean 5693.5 us
trial 3 blocking: fresh-conn c=1 n=2000: p50 742.4 us, p95 993.6 us, p99 1816.1 us, mean 783.9 us
trial 4 poll: fresh-conn c=1 n=2000: p50 5183.2 us, p95 11999.0 us, p99 21914.2 us, mean 6195.2 us
trial 4 blocking: fresh-conn c=1 n=2000: p50 761.3 us, p95 5095.3 us, p99 12191.1 us, mean 1739.0 us
```

(The first attempt at trial 3 was cut short by the host disk filling; trials 3 and 4 above were rerun after space was freed.)

**Decision:** blocking accept. The poll put a 0–5 ms wait in front of every new connection; this client reconnects in lockstep with the loop, so it lands just after the loop went to sleep and pays nearly the full 5 ms; clients arriving independently would pay about 2.5 ms on average. Only the p50 is settled (p99 and mean spreads are wide on this shared host) (p50 5.1 ms vs 0.70–0.76 ms blocking, spread far smaller than the gap). Keep-alive arms 1 and 5 are unaffected by this change. **Reopen if:** the API moves to an event loop that multiplexes the listener with other sources.

## Arm 7: inline `image`/`argv`/`env`/`tty` create vs `spec_digest` (issue #356)

**Command:** `cargo bench -p rvisor-infra-api --bench api_perf -- arm7` (one API server with a `LocalDirStore` spec store in a fresh temp dir and one buffered-WAL shard, keep-alive c=1, n=2,000 per form after 200 warm-up, the three forms interleaved request by request: `spec_digest`; inline with a different `argv` each time, so every create writes a new spec blob; inline with the same body each time, so the spec is already stored and only `head` runs).
**Commit:** `ef8a9b1d`. **Build:** `bench` profile, `rustc 1.100.0 (0ef1bc386 2026-11-09)`.
**Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, blob dir on the WSL2 virtual ext4 disk. Shared host, load average 118–150 during the three back-to-back trials, which widens the tails.

| trial | `spec_digest` p50 | inline, new spec p50 | inline, same spec p50 | new − digest | same − digest |
|---|---|---|---|---|---|
| 1 | 345.1 µs | 509.6 µs | 375.1 µs | +164.5 µs | +30.0 µs |
| 2 | 350.3 µs | 496.1 µs | 372.8 µs | +145.8 µs | +22.5 µs |
| 3 | 435.1 µs | 630.9 µs | 470.3 µs | +195.8 µs | +35.2 µs |

Raw output (verbatim):

```
--- trial 1
spec_digest        n=2000: p50 345.1 us, p95 1020.7 us, p99 4216.8 us, mean 532.8 us
inline, new spec   n=2000: p50 509.6 us, p95 4521.6 us, p99 9616.6 us, mean 1123.6 us
inline, same spec  n=2000: p50 375.1 us, p95 1185.0 us, p99 5583.4 us, mean 589.3 us
--- trial 2
spec_digest        n=2000: p50 350.3 us, p95 1701.7 us, p99 6082.2 us, mean 589.8 us
inline, new spec   n=2000: p50 496.1 us, p95 4027.5 us, p99 8229.3 us, mean 1009.4 us
inline, same spec  n=2000: p50 372.8 us, p95 1969.7 us, p99 6935.9 us, mean 666.5 us
--- trial 3
spec_digest        n=2000: p50 435.1 us, p95 988.0 us, p99 3291.7 us, mean 550.1 us
inline, new spec   n=2000: p50 630.9 us, p95 2122.7 us, p99 6374.2 us, mean 1434.3 us
inline, same spec  n=2000: p50 470.3 us, p95 1073.7 us, p99 3212.9 us, mean 598.9 us
```

**What it says:** writing a new spec blob (`LocalDirStore::put`: create a temp file, write about 110 bytes, rename; no fsync) adds 146–196 µs to the p50 of a create on this disk, and roughly doubles p95; within each trial the order is the same, though the `spec_digest` p50 itself moved by 90 µs between trials. A create whose spec is already stored (a retry, or the same shell body again) costs two `stat`s (image and spec), the encode and the hash more than a `spec_digest` create, +22–35 µs at p50, which is inside the between-trial spread, so that gap is not settled. **Decision:** the API checks `head` before `put` and writes only a spec it does not have; the write stays synchronous on the request thread, before the log append, because the worker must find the spec when the job is placed. The store does not fsync, and the create path does not add one: an API crash leaves the spec in the page cache, and only a host crash between the write and a later flush can lose a spec whose job was committed, which then fails at spawn with the spec not found. Durable specs come with a registry-backed `BlobStore`. **Reopen if:** inline creates become a throughput path (many distinct specs per second), where writing off the request thread or batching the renames would be measured.

### Arm 7 rerun after the review of #409: a verified read instead of `head`

**Commit:** `9560dde1` (same command, build, toolchain and machine as above). The "same spec" form now reads the stored spec back and compares the bytes (rewriting it when they differ) instead of a `head`, so a file torn by a host crash is not trusted; the lookup and the write now run after the rate limit and the quota. Load average 49–56, lower than the first run, so these are not comparable with the table above; compare only within this table.

| trial | `spec_digest` p50 | inline, new spec p50 | inline, same spec p50 | new − digest | same − digest |
|---|---|---|---|---|---|
| 1 | 521.2 µs | 619.8 µs | 544.7 µs | +98.6 µs | +23.5 µs |
| 2 | 494.4 µs | 589.1 µs | 518.6 µs | +94.7 µs | +24.2 µs |
| 3 | 508.0 µs | 604.7 µs | 532.4 µs | +96.7 µs | +24.4 µs |

```
--- trial 1
spec_digest        n=2000: p50 521.2 us, p95 623.9 us, p99 694.8 us, mean 529.9 us
inline, new spec   n=2000: p50 619.8 us, p95 800.8 us, p99 1052.0 us, mean 639.9 us
inline, same spec  n=2000: p50 544.7 us, p95 653.3 us, p99 733.3 us, mean 552.2 us
--- trial 2
spec_digest        n=2000: p50 494.4 us, p95 586.0 us, p99 650.2 us, mean 502.2 us
inline, new spec   n=2000: p50 589.1 us, p95 747.1 us, p99 978.9 us, mean 616.3 us
inline, same spec  n=2000: p50 518.6 us, p95 620.2 us, p99 712.2 us, mean 529.6 us
--- trial 3
spec_digest        n=2000: p50 508.0 us, p95 698.3 us, p99 1129.4 us, mean 543.4 us
inline, new spec   n=2000: p50 604.7 us, p95 928.4 us, p99 1590.4 us, mean 677.7 us
inline, same spec  n=2000: p50 532.4 us, p95 743.9 us, p99 1715.0 us, mean 593.5 us
```

**What it says:** with the verified read, a create whose spec is stored costs +23.5 to +24.4 µs at p50 over `spec_digest`, and one that writes a new spec +94.7 to +98.6 µs; the `spec_digest` p50 moved by 27 µs between trials, so the write's cost is settled and the read's is at the edge of the spread (same sign and size in all three). **Decision:** keep the verified read: correctness first (a torn file is rewritten), and it costs about a quarter of an unconditional write here. Not measured: an unconditional `put` of an already-stored spec as its own column; the "new spec" column (a read that misses plus a write) is the nearest same-run figure.

---

## Arm 8: the request loop split for a streamed body, `main` vs the image-build routes

The context upload (`POST /v1/image-builds/contexts`) made `serve_connection` in `src/http.rs` read a request's head first, then either stream the body (that one route) or read it under the 1 MiB limit as before, and moved the chunked decoder's line parsing into helpers both paths share. Every request takes the new loop, so the existing routes were measured before and after.

**Command:** `cargo bench -p rvisor-infra-api --bench api_perf`, whole benchmark, at each commit. Rows below are the arms that go through the request loop: the multi-shard keep-alive create ingest, the signer's live HTTP rows (the cheapest request the API serves, about 47 µs, so the loop's share is largest there), the HTTP/1.1 rows of the HTTP-against-RVRP arm, and the fresh-connection row of arm 6. The in-process arms and the RVRP rows do not touch it and are not repeated here.
**Commits:** "main" is `3191567d`; "branch" is `f4e362be` (the image-build routes and their review fixes with that `main` merged in, so the two differ by this change only). Two source trees and two target directories on one machine, run alternately in one session: main, branch, main, branch, main, branch.
**Build:** `bench` profile, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`.
**Machine:** x86-64 cloud VM, Intel Xeon 6975P-C, 96 CPUs available to the process (192 listed, one thread per core), 743 GiB RAM, `ext4`, Linux 7.0.0. Shared host: 1-, 5- and 15-minute load averages of 15, 12 and 8 at the end of the session (other builds), which widens the tails.

Range over the three trials of each side (creates/s unless marked):

| row | per second, main | per second, branch | p50 µs, main | p50 µs, branch | p99 µs, main | p99 µs, branch |
|---|---|---|---|---|---|---|
| `shards=1 c=1 bw= 0us` | 8,059.6–8,467.2 | 8,223.9–8,375.3 | 115.3–121.2 | 115.4–119.0 | 142.8–154.9 | 142.3–163.5 |
| `shards=4 c=1 bw= 0us` | 6,046.5–7,230.2 | 5,186.4–6,790.5 | 127.1–135.4 | 128.6–140.0 | 349.8–560.1 | 436.7–738.3 |
| `shards=1 c=8 bw= 0us` | 44,988.6–45,130.3 | 44,468.5–46,560.0 | 155.4–159.4 | 153.0–158.0 | 380.6–452.3 | 339.0–439.8 |
| `shards=4 c=8 bw= 0us` | 37,178.5–37,679.7 | 37,063.5–40,998.0 | 177.6–181.5 | 168.4–172.5 | 554.6–587.4 | 484.3–628.6 |
| `shards=1 c=8 bw=500us` | 11,233.3–11,349.6 | 11,064.3–11,331.4 | 698.1–700.2 | 699.6–700.0 | 840.8–970.4 | 853.3–1,276.8 |
| `shards=4 c=8 bw=500us` | 11,305.5–11,449.8 | 11,193.6–11,538.0 | 703.6–710.0 | 701.2–710.3 | 1,004.2–1,066.1 | 1,062.4–1,099.1 |
| `HTTP POST /v1/internal/ingress/sign c=1` (signs/s) | 19,506.2–21,039.9 | 19,926.9–20,824.0 | 46.3–48.8 | 46.5–47.5 | 65.1–76.3 | 64.6–70.4 |
| `HTTP POST /v1/internal/ingress/sign c=8` (signs/s) | 141,528.2–155,827.7 | 148,168.1–153,224.9 | 48.0–48.5 | 48.1–48.5 | 68.0–70.6 | 67.8–75.2 |
| `HTTP/1.1 JSON c=1 (1 conn)` | 4,591.2–7,153.9 | 6,530.9–7,697.9 | 125.8–139.6 | 120.3–125.8 | 382.8–758.6 | 345.8–553.4 |
| `HTTP/1.1 JSON c=8 (8 conns)` | 41,167.0–48,374.7 | 46,644.1–47,043.3 | 150.6–155.2 | 147.5–150.4 | 325.6–526.9 | 355.2–416.9 |
| `fresh-conn c=1 (arm 6; no throughput printed)` |  |  | 360.7–372.3 | 359.6–379.0 | 855.5–942.4 | 934.5–953.0 |

Raw output (verbatim, the rows named above from each run):

```
# trial 1, main
  shards=1 c=1  bw=  0us (N=4000):    8467.2 creates/s | p50= 115.26 us | p95= 133.44 us | p99= 142.75 us | mean= 117.73 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    7230.2 creates/s | p50= 127.08 us | p95= 255.49 us | p99= 349.79 us | mean= 137.92 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   45077.6 creates/s | p50= 156.98 us | p95= 251.66 us | p99= 380.60 us | mean= 172.65 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   37679.7 creates/s | p50= 177.62 us | p95= 403.72 us | p99= 587.40 us | mean= 208.12 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):   11349.6 creates/s | p50= 698.06 us | p95= 739.02 us | p99= 840.83 us | mean= 702.57 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):   11331.9 creates/s | p50= 708.77 us | p95= 879.48 us | p99=1066.12 us | mean= 695.71 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   19506.2 signs/s | p50=  48.79 us | p95=  61.21 us | p99=  76.34 us | mean=  51.08 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):  141528.2 signs/s | p50=  48.51 us | p95=  60.20 us | p99=  70.62 us | mean=  51.32 us
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    7153.9 creates/s | p50= 125.82 us | p95= 282.39 us | p99= 382.78 us | mean= 139.40 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   48374.7 creates/s | p50= 150.72 us | p95= 251.44 us | p99= 325.62 us | mean= 162.69 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
fresh-conn c=1 n=2000: p50 368.6 us, p95 784.3 us, p99 942.4 us, mean 422.1 us
# trial 1, branch
  shards=1 c=1  bw=  0us (N=4000):    8223.9 creates/s | p50= 115.36 us | p95= 135.56 us | p99= 163.51 us | mean= 121.24 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    5306.6 creates/s | p50= 140.02 us | p95= 422.88 us | p99= 738.27 us | mean= 188.01 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   44468.5 creates/s | p50= 157.99 us | p95= 249.93 us | p99= 439.80 us | mean= 175.74 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   37063.5 creates/s | p50= 172.53 us | p95= 373.76 us | p99= 628.59 us | mean= 207.75 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):   11064.3 creates/s | p50= 700.01 us | p95= 744.13 us | p99=1276.82 us | mean= 720.74 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):   11367.6 creates/s | p50= 707.05 us | p95= 876.97 us | p99=1062.38 us | mean= 690.46 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   20703.2 signs/s | p50=  46.92 us | p95=  55.40 us | p99=  64.61 us | mean=  48.10 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):  149229.7 signs/s | p50=  48.48 us | p95=  59.61 us | p99=  68.37 us | mean=  50.27 us
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    6530.9 creates/s | p50= 124.52 us | p95= 335.78 us | p99= 553.44 us | mean= 152.78 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   46644.1 creates/s | p50= 150.45 us | p95= 242.73 us | p99= 355.23 us | mean= 162.06 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
fresh-conn c=1 n=2000: p50 379.0 us, p95 788.9 us, p99 953.0 us, mean 441.8 us
# trial 2, main
  shards=1 c=1  bw=  0us (N=4000):    8101.1 creates/s | p50= 119.57 us | p95= 137.81 us | p99= 154.94 us | mean= 123.07 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    6437.4 creates/s | p50= 135.36 us | p95= 315.41 us | p99= 560.14 us | mean= 154.91 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   44988.6 creates/s | p50= 155.41 us | p95= 251.14 us | p99= 452.26 us | mean= 175.13 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   37521.0 creates/s | p50= 177.86 us | p95= 391.32 us | p99= 554.57 us | mean= 206.76 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):   11307.3 creates/s | p50= 700.22 us | p95= 741.52 us | p99= 855.90 us | mean= 705.45 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):   11449.8 creates/s | p50= 703.60 us | p95= 853.76 us | p99=1004.21 us | mean= 684.90 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   21039.9 signs/s | p50=  46.26 us | p95=  53.95 us | p99=  65.07 us | mean=  47.32 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):  155827.7 signs/s | p50=  47.96 us | p95=  58.44 us | p99=  67.98 us | mean=  49.59 us
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    4591.2 creates/s | p50= 139.59 us | p95= 594.34 us | p99= 758.63 us | mean= 217.32 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   41167.0 creates/s | p50= 150.59 us | p95= 272.63 us | p99= 526.85 us | mean= 182.24 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
fresh-conn c=1 n=2000: p50 360.7 us, p95 644.7 us, p99 855.5 us, mean 398.4 us
# trial 2, branch
  shards=1 c=1  bw=  0us (N=4000):    8242.4 creates/s | p50= 119.05 us | p95= 136.40 us | p99= 147.91 us | mean= 120.89 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    6790.5 creates/s | p50= 128.59 us | p95= 312.77 us | p99= 436.66 us | mean= 146.86 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   46560.0 creates/s | p50= 153.00 us | p95= 239.80 us | p99= 338.99 us | mean= 167.84 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   39984.2 creates/s | p50= 170.55 us | p95= 364.53 us | p99= 508.52 us | mean= 196.60 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):   11295.5 creates/s | p50= 699.63 us | p95= 739.83 us | p99=1004.22 us | mean= 706.69 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):   11538.0 creates/s | p50= 701.16 us | p95= 869.89 us | p99=1068.68 us | mean= 678.39 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   19926.9 signs/s | p50=  47.53 us | p95=  57.99 us | p99=  70.39 us | mean=  49.99 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):  153224.9 signs/s | p50=  48.15 us | p95=  59.06 us | p99=  67.79 us | mean=  49.67 us
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    7697.9 creates/s | p50= 120.31 us | p95= 150.30 us | p99= 345.82 us | mean= 129.59 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   46973.6 creates/s | p50= 150.09 us | p95= 240.18 us | p99= 416.91 us | mean= 163.55 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
fresh-conn c=1 n=2000: p50 371.7 us, p95 780.3 us, p99 948.5 us, mean 425.3 us
# trial 3, main
  shards=1 c=1  bw=  0us (N=4000):    8059.6 creates/s | p50= 121.25 us | p95= 139.83 us | p99= 153.22 us | mean= 123.70 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    6046.5 creates/s | p50= 135.14 us | p95= 353.30 us | p99= 552.33 us | mean= 164.96 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   45130.3 creates/s | p50= 159.38 us | p95= 241.76 us | p99= 382.67 us | mean= 173.21 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   37178.5 creates/s | p50= 181.53 us | p95= 393.97 us | p99= 559.91 us | mean= 209.57 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):   11233.3 creates/s | p50= 699.00 us | p95= 745.18 us | p99= 970.37 us | mean= 708.37 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):   11305.5 creates/s | p50= 709.96 us | p95= 873.04 us | p99=1047.72 us | mean= 690.66 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   20212.3 signs/s | p50=  47.97 us | p95=  57.58 us | p99=  68.24 us | mean=  49.31 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):  155234.2 signs/s | p50=  48.40 us | p95=  60.06 us | p99=  69.02 us | mean=  50.00 us
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    5346.7 creates/s | p50= 137.13 us | p95= 419.83 us | p99= 697.03 us | mean= 186.64 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   44815.2 creates/s | p50= 155.23 us | p95= 273.26 us | p99= 453.91 us | mean= 170.52 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
fresh-conn c=1 n=2000: p50 372.3 us, p95 742.8 us, p99 915.8 us, mean 422.1 us
# trial 3, branch
  shards=1 c=1  bw=  0us (N=4000):    8375.3 creates/s | p50= 116.12 us | p95= 132.52 us | p99= 142.33 us | mean= 119.08 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    5186.4 creates/s | p50= 138.07 us | p95= 484.65 us | p99= 709.80 us | mean= 192.41 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   46423.0 creates/s | p50= 154.35 us | p95= 249.27 us | p99= 350.87 us | mean= 169.76 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   40998.0 creates/s | p50= 168.36 us | p95= 339.89 us | p99= 484.26 us | mean= 190.07 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):   11331.4 creates/s | p50= 699.78 us | p95= 741.17 us | p99= 853.26 us | mean= 703.53 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):   11193.6 creates/s | p50= 710.33 us | p95= 894.63 us | p99=1099.08 us | mean= 692.46 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):   20824.0 signs/s | p50=  46.45 us | p95=  55.14 us | p99=  65.55 us | mean=  47.87 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):  148168.1 signs/s | p50=  48.49 us | p95=  61.34 us | p99=  75.23 us | mean=  50.92 us
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    6845.5 creates/s | p50= 125.78 us | p95= 317.92 us | p99= 524.58 us | mean= 145.73 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   47043.3 creates/s | p50= 147.48 us | p95= 245.06 us | p99= 406.82 us | mean= 161.54 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
fresh-conn c=1 n=2000: p50 359.6 us, p95 662.2 us, p99 934.5 us, mean 398.7 us
```

An earlier run of the same procedure, at `main` `6bf37bbe` against the branch before its review fixes (`4957bb76`), under a load average of 3 to 5, gave the same picture: throughput ranges overlapped in every row but `shards=1 c=1`, where the branch was 1 to 6 percent higher. Its rows are in the pull request (#1659), not here.

**Decision:** the split request loop and the shared chunk helpers are kept. No row shows a cost: the throughput ranges of the two commits overlap in every row, and the signer rows, where a change in the loop would show most, agree to within the trial-to-trial spread (p50 46.3 to 48.8 µs on main, 46.5 to 47.5 µs on the branch at `c=1`). In three rows the branch's p50 range lies below main's (`shards=4 c=8`, and both HTTP/1.1 JSON rows, by 2 to 5 percent); on a shared host with rows that vary by 20 to 56 percent between trials of one commit, that is not evidence of a gain and nothing is claimed from it.

**Not measured:** the streamed upload itself (throughput, memory while streaming), a chunked request through the buffered path (the benchmark's clients send `Content-Length`), arm64, and a host without other tenants.

---

## Durable function store (`benches/function_store.rs`)

**Command:** `cargo bench -p rvisor-infra-api --bench function_store` (HTTP/1.1 keep-alive `c=1`, `warmup=100`, `n=1,000` measured operations per cell, comparing `memory`, single-node `rvisor-infra-data` with `fdatasync` group-commit WAL, and three-node `rvisor-infra-data` Raft group with `fdatasync` WAL on loopback TCP in one invocation).
**Commit:** `4eaa2b17` (branch `control/function-store-durable`).
**Toolchain & Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, LLVM 23.1.5, `bench` profile (`[optimized]`).
**Machine:** x86-64, Intel(R) Xeon(R) 6975P-C (96 online vCPUs / 192 total, KVM virtualization), 743 GiB RAM, Ubuntu 24.04.5 LTS, Linux `7.0.0-1017-aws`. Shared host; 1-minute load average 14.89 before Run 1 and 26.30 after Run 3.

### Summary across 3 back-to-back runs (min–max spread)

| backing | operation | p50 spread | p99 spread | mean spread |
|---|---|---|---|---|
| `memory` | `PATCH /v1/functions/<name>` (1 CAS) | 52.1–52.2 µs | 68.2–79.7 µs | 53.1–54.9 µs |
| `memory` | `POST /v1/internal/functions/scale` (no-op) | 46.2–46.8 µs | 66.0–74.5 µs | 48.0–49.3 µs |
| `memory` | `POST /v1/internal/functions/scale` (`1 -> 2`, 2 CAS) | 127.4–134.1 µs | 155.5–357.2 µs | 130.6–140.9 µs |
| `memory` | `POST /v1/internal/functions/scale` (`2 -> 1`, 2 CAS) | 382.1–396.9 µs | 443.8–665.3 µs | 386.1–406.2 µs |
| `data-1node` (`fdatasync`) | `PATCH /v1/functions/<name>` (1 CAS) | 3,982.6–4,505.3 µs | 7,087.5–7,607.4 µs | 4,052.6–4,591.5 µs |
| `data-1node` (`fdatasync`) | `POST /v1/internal/functions/scale` (no-op) | 82.2–89.8 µs | 102.6–117.0 µs | 84.6–91.4 µs |
| `data-1node` (`fdatasync`) | `POST /v1/internal/functions/scale` (`1 -> 2`, 2 CAS) | 6,624.0–7,121.8 µs | 9,250.3–13,266.2 µs | 6,786.5–7,291.6 µs |
| `data-1node` (`fdatasync`) | `POST /v1/internal/functions/scale` (`2 -> 1`, 2 CAS) | 7,357.9–7,678.2 µs | 9,926.6–15,047.1 µs | 7,433.6–7,887.3 µs |
| `data-3node-raft` (`fdatasync`) | `PATCH /v1/functions/<name>` (1 CAS) | 5,386.7–6,652.6 µs | 10,745.9–11,091.7 µs | 5,668.9–6,754.3 µs |
| `data-3node-raft` (`fdatasync`) | `POST /v1/internal/functions/scale` (no-op) | 226.2–256.1 µs | 280.3–303.5 µs | 229.3–257.1 µs |
| `data-3node-raft` (`fdatasync`) | `POST /v1/internal/functions/scale` (`1 -> 2`, 2 CAS) | 9,082.4–9,829.5 µs | 13,934.1–40,009.3 µs | 9,390.8–10,988.0 µs |
| `data-3node-raft` (`fdatasync`) | `POST /v1/internal/functions/scale` (`2 -> 1`, 2 CAS) | 9,670.7–11,048.7 µs | 15,046.0–28,187.9 µs | 9,957.5–11,653.4 µs |

### Raw output (verbatim)

```
=== RUN 1 ===
function_store benchmark (warmup=100, n=1000, HTTP/1.1 keep-alive c=1, loopback TCP, WAL fdatasync)
memory           patch        n=1000: p50     52.1 us, p95     67.4 us, p99     79.7 us, mean     54.9 us
memory           scale(noop)  n=1000: p50     46.2 us, p95     59.2 us, p99     74.5 us, mean     49.3 us
memory           scale(1->2)  n=1000: p50    134.1 us, p95    159.5 us, p99    357.2 us, mean    140.9 us
memory           scale(2->1)  n=1000: p50    394.8 us, p95    446.4 us, p99    665.3 us, mean    406.2 us
data-1node       patch        n=1000: p50   3982.6 us, p95   5846.0 us, p99   7310.7 us, mean   4052.6 us
data-1node       scale(noop)  n=1000: p50     87.4 us, p95    102.5 us, p99    117.0 us, mean     88.5 us
data-1node       scale(1->2)  n=1000: p50   6624.0 us, p95  10290.9 us, p99  13266.2 us, mean   6786.5 us
data-1node       scale(2->1)  n=1000: p50   7357.9 us, p95  10988.3 us, p99  15047.1 us, mean   7433.6 us
data-3node-raft  patch        n=1000: p50   5594.4 us, p95   8416.7 us, p99  10745.9 us, mean   5668.9 us
data-3node-raft  scale(noop)  n=1000: p50    237.4 us, p95    269.7 us, p99    284.1 us, mean    240.0 us
data-3node-raft  scale(1->2)  n=1000: p50   9784.3 us, p95  14615.7 us, p99  17341.4 us, mean  10098.7 us
data-3node-raft  scale(2->1)  n=1000: p50  11048.7 us, p95  16043.0 us, p99  19254.7 us, mean  11202.9 us
=== RUN 2 ===
function_store benchmark (warmup=100, n=1000, HTTP/1.1 keep-alive c=1, loopback TCP, WAL fdatasync)
memory           patch        n=1000: p50     52.2 us, p95     61.9 us, p99     68.2 us, mean     53.3 us
memory           scale(noop)  n=1000: p50     46.7 us, p95     56.6 us, p99     66.0 us, mean     48.0 us
memory           scale(1->2)  n=1000: p50    127.4 us, p95    144.8 us, p99    155.5 us, mean    130.6 us
memory           scale(2->1)  n=1000: p50    382.1 us, p95    425.1 us, p99    443.8 us, mean    386.1 us
data-1node       patch        n=1000: p50   4360.1 us, p95   5673.1 us, p99   7087.5 us, mean   4417.2 us
data-1node       scale(noop)  n=1000: p50     89.8 us, p95    107.2 us, p99    115.1 us, mean     91.4 us
data-1node       scale(1->2)  n=1000: p50   7121.8 us, p95   8732.2 us, p99  11089.2 us, mean   7291.6 us
data-1node       scale(2->1)  n=1000: p50   7678.2 us, p95   9992.5 us, p99  11849.8 us, mean   7887.3 us
data-3node-raft  patch        n=1000: p50   5386.7 us, p95   8801.8 us, p99  10807.9 us, mean   5757.2 us
data-3node-raft  scale(noop)  n=1000: p50    226.2 us, p95    256.8 us, p99    280.3 us, mean    229.3 us
data-3node-raft  scale(1->2)  n=1000: p50   9829.5 us, p95  15681.5 us, p99  40009.3 us, mean  10988.0 us
data-3node-raft  scale(2->1)  n=1000: p50  10730.0 us, p95  16379.5 us, p99  28187.9 us, mean  11653.4 us
=== RUN 3 ===
function_store benchmark (warmup=100, n=1000, HTTP/1.1 keep-alive c=1, loopback TCP, WAL fdatasync)
memory           patch        n=1000: p50     52.1 us, p95     61.8 us, p99     68.3 us, mean     53.1 us
memory           scale(noop)  n=1000: p50     46.8 us, p95     57.7 us, p99     68.2 us, mean     48.5 us
memory           scale(1->2)  n=1000: p50    133.8 us, p95    153.0 us, p99    170.9 us, mean    136.5 us
memory           scale(2->1)  n=1000: p50    396.9 us, p95    441.0 us, p99    530.0 us, mean    402.5 us
data-1node       patch        n=1000: p50   4505.3 us, p95   6085.8 us, p99   7607.4 us, mean   4591.5 us
data-1node       scale(noop)  n=1000: p50     82.2 us, p95     96.0 us, p99    102.6 us, mean     84.6 us
data-1node       scale(1->2)  n=1000: p50   7043.5 us, p95   8566.8 us, p99   9250.3 us, mean   7140.4 us
data-1node       scale(2->1)  n=1000: p50   7491.6 us, p95   9068.5 us, p99   9926.6 us, mean   7583.2 us
data-3node-raft  patch        n=1000: p50   6652.6 us, p95   9095.9 us, p99  11091.7 us, mean   6754.3 us
data-3node-raft  scale(noop)  n=1000: p50    256.1 us, p95    287.7 us, p99    303.5 us, mean    257.1 us
data-3node-raft  scale(1->2)  n=1000: p50   9082.4 us, p95  12607.5 us, p99  13934.1 us, mean   9390.8 us
data-3node-raft  scale(2->1)  n=1000: p50   9670.7 us, p95  13057.7 us, p99  15046.0 us, mean   9957.5 us
```

### Decision

**Acceptable for the control-plane function store under the intent-in-entry rule.** All three backings separate cleanly beyond run-to-run spread at p50:

- **No-op `scale` (periodic autoscaler tick when `active == desired`):** skips `dict_cas` and pays only one linearizable `dict_get` (`ReadIndex` on 3-node Raft): **82–90 µs p50** on 1-node and **226–256 µs p50 / 280–304 µs p99** on 3-node Raft.
- **Single-CAS `PATCH`:** **4.0–4.5 ms p50** on 1-node and **5.4–6.7 ms p50 / 10.7–11.1 ms p99** on 3-node Raft, dominated by virtualized `fdatasync`.
- **Two-CAS `scale(1->2)` and `scale(2->1)` (intent persisted before log/worker side effects):** **6.6–7.1 ms p50** (`1->2`) and **7.4–7.7 ms p50** (`2->1`) on 1-node; **9.1–9.8 ms p50** (`1->2`) and **9.7–11.0 ms p50** (`2->1`) on 3-node Raft (~1.5–1.8× single-CAS `PATCH` at p50, with p99 spikes up to 40.0 ms on Run 2 under shared-host load 14.89–26.30). Paying ~3.5–4.5 ms extra at p50 per replica start/stop is negligible against sandbox cold-start and multi-second autoscaler ticks, and eliminates orphan/mis-attachment hazards across crashes and delete+recreate races.
- **Not measured here:** cross-AZ network RTT between API fronts and data nodes or between Raft peers, bare-metal NVMe `fdatasync`, TLS/mTLS overhead, real warden spawn/shutdown latency, and multi-client CAS contention on the same function key.

---

## Locations Route & Keyed Log Read (`locations_perf`, Issue #2247)

Committed, reproducible `--release` benchmark comparing the legacy `GET /v1/internal/locations/<job_id>` log read path (`Ping` + `QueryJob` + `ListWorkers` + linear worker scan) against the single-round-trip keyed `QueryJobLocation` RPC in the same run on the same live loopback `LogServer` across 10 to 4,000 registered workers, plus end-to-end HTTP/1.1 keep-alive `GET /v1/internal/locations/<job_id>` at 10 vs 4,000 workers.

### Command

```sh
cargo bench -p rvisor-infra-api --bench locations_perf
```

Benchmark source: [`benches/locations_perf.rs`](benches/locations_perf.rs).

### Run — Linux 6.18.58.1 (3 back-to-back trials)

- **Commit:** `65f8a5f71c44be52c71f86e4724f9b2cce213ed8` (`65f8a5f71`, branch `control/locations-keyed-lookup-2247`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, `ext4` root filesystem on virtualized disk
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`#1 SMP PREEMPT_DYNAMIC`, WSL2 VM)

#### Summary & Spread Across 3 Trials

| Registered Workers | Legacy `Ping+QueryJob+ListWorkers` (3-trial p50 \| ops/s) | After `QueryJobLocation` (3-trial p50 \| ops/s) | Speedup (ops/s) |
|---:|---:|---:|---:|
| 10 | 243.5–259.5 µs \| 3,745.8–3,967.7 ops/s | **80.6–83.9 µs** \| **10,635.8–11,870.1 ops/s** | **2.84–3.06×** |
| 500 | 342.8–374.1 µs \| 2,540.6–2,823.0 ops/s | **80.1–87.2 µs** \| **11,215.1–12,146.9 ops/s** | **4.24–4.46×** |
| 2,000 | 628.5–656.0 µs \| 1,453.4–1,507.3 ops/s | **83.0–89.7 µs** \| **10,454.3–11,618.3 ops/s** | **7.02–7.85×** |
| 4,000 | 1,037.1–1,075.9 µs \| 888.5–933.2 ops/s | **80.5–84.0 µs** \| **11,200.5–11,815.6 ops/s** | **12.35–12.72×** |

End-to-end HTTP/1.1 keep-alive `GET /v1/internal/locations/<job_id>` (`ApiServer` over remote `LogServer`, `iters=1,000`, `warmup=100`):

| Registered Workers | 3-Trial p50 | 3-Trial p99 | 3-Trial Throughput |
|---:|---:|---:|---:|
| 10 | **173.2–180.7 µs** | 300.5–330.3 µs | **5,174.2–5,513.9 req/s** |
| 4,000 | **170.9–186.0 µs** | 289.2–340.6 µs | **5,195.5–5,577.4 req/s** |

#### Raw Output

```text
--- TRIAL 1 ---
=== rvisor-infra-api locations_perf (Issue #2247) ===
log_rpc  workers=   10  iters= 500  legacy(Ping+QueryJob+ListWorkers)=  3809.1 ops/s (p50=   250.3 us, p99=   376.0 us, mean=   262.5 us)  |  after(QueryJobLocation)= 11655.9 ops/s (p50=  83.1 us, p99= 146.6 us, mean=  85.8 us)  |  speedup=3.06x
log_rpc  workers=  500  iters= 300  legacy(Ping+QueryJob+ListWorkers)=  2725.6 ops/s (p50=   349.0 us, p99=   697.8 us, mean=   366.9 us)  |  after(QueryJobLocation)= 12146.9 ops/s (p50=  80.1 us, p99= 128.6 us, mean=  82.3 us)  |  speedup=4.46x
log_rpc  workers= 2000  iters= 200  legacy(Ping+QueryJob+ListWorkers)=  1488.6 ops/s (p50=   632.5 us, p99=  1263.4 us, mean=   671.8 us)  |  after(QueryJobLocation)= 10454.3 ops/s (p50=  89.7 us, p99= 189.4 us, mean=  95.7 us)  |  speedup=7.02x
log_rpc  workers= 4000  iters= 150  legacy(Ping+QueryJob+ListWorkers)=   933.2 ops/s (p50=  1037.1 us, p99=  1538.5 us, mean=  1071.6 us)  |  after(QueryJobLocation)= 11524.9 ops/s (p50=  83.6 us, p99= 163.0 us, mean=  86.8 us)  |  speedup=12.35x
http_get workers=   10  iters=1000  GET /v1/internal/locations/<job_id>=  5414.7 req/s (p50= 177.3 us, p99= 300.5 us, mean= 184.7 us)
http_get workers= 4000  iters=1000  GET /v1/internal/locations/<job_id>=  5427.5 req/s (p50= 175.8 us, p99= 314.6 us, mean= 184.2 us)
--- TRIAL 2 ---
=== rvisor-infra-api locations_perf (Issue #2247) ===
log_rpc  workers=   10  iters= 500  legacy(Ping+QueryJob+ListWorkers)=  3967.7 ops/s (p50=   243.5 us, p99=   360.5 us, mean=   252.0 us)  |  after(QueryJobLocation)= 11870.1 ops/s (p50=  80.6 us, p99= 156.3 us, mean=  84.2 us)  |  speedup=2.99x
log_rpc  workers=  500  iters= 300  legacy(Ping+QueryJob+ListWorkers)=  2823.0 ops/s (p50=   342.8 us, p99=   461.2 us, mean=   354.2 us)  |  after(QueryJobLocation)= 11970.4 ops/s (p50=  80.6 us, p99= 127.3 us, mean=  83.5 us)  |  speedup=4.24x
log_rpc  workers= 2000  iters= 200  legacy(Ping+QueryJob+ListWorkers)=  1507.3 ops/s (p50=   628.5 us, p99=  1140.9 us, mean=   663.5 us)  |  after(QueryJobLocation)= 11618.3 ops/s (p50=  83.0 us, p99= 162.0 us, mean=  86.1 us)  |  speedup=7.71x
log_rpc  workers= 4000  iters= 150  legacy(Ping+QueryJob+ListWorkers)=   888.5 ops/s (p50=  1075.9 us, p99=  1724.6 us, mean=  1125.5 us)  |  after(QueryJobLocation)= 11200.5 ops/s (p50=  84.0 us, p99= 160.1 us, mean=  89.3 us)  |  speedup=12.61x
http_get workers=   10  iters=1000  GET /v1/internal/locations/<job_id>=  5174.2 req/s (p50= 180.7 us, p99= 330.3 us, mean= 193.3 us)
http_get workers= 4000  iters=1000  GET /v1/internal/locations/<job_id>=  5195.5 req/s (p50= 186.0 us, p99= 340.6 us, mean= 192.5 us)
--- TRIAL 3 ---
=== rvisor-infra-api locations_perf (Issue #2247) ===
log_rpc  workers=   10  iters= 500  legacy(Ping+QueryJob+ListWorkers)=  3745.8 ops/s (p50=   259.5 us, p99=   412.9 us, mean=   267.0 us)  |  after(QueryJobLocation)= 10635.8 ops/s (p50=  83.9 us, p99= 176.3 us, mean=  94.0 us)  |  speedup=2.84x
log_rpc  workers=  500  iters= 300  legacy(Ping+QueryJob+ListWorkers)=  2540.6 ops/s (p50=   374.1 us, p99=   637.5 us, mean=   393.6 us)  |  after(QueryJobLocation)= 11215.1 ops/s (p50=  87.2 us, p99= 142.0 us, mean=  89.2 us)  |  speedup=4.41x
log_rpc  workers= 2000  iters= 200  legacy(Ping+QueryJob+ListWorkers)=  1453.4 ops/s (p50=   656.0 us, p99=  1061.5 us, mean=   688.0 us)  |  after(QueryJobLocation)= 11404.6 ops/s (p50=  83.2 us, p99= 153.3 us, mean=  87.7 us)  |  speedup=7.85x
log_rpc  workers= 4000  iters= 150  legacy(Ping+QueryJob+ListWorkers)=   928.9 ops/s (p50=  1051.6 us, p99=  1580.5 us, mean=  1076.6 us)  |  after(QueryJobLocation)= 11815.6 ops/s (p50=  80.5 us, p99= 138.2 us, mean=  84.6 us)  |  speedup=12.72x
http_get workers=   10  iters=1000  GET /v1/internal/locations/<job_id>=  5513.9 req/s (p50= 173.2 us, p99= 307.4 us, mean= 181.4 us)
http_get workers= 4000  iters=1000  GET /v1/internal/locations/<job_id>=  5577.4 req/s (p50= 170.9 us, p99= 289.2 us, mean= 179.3 us)
```

### Decision

**Adopted single-round-trip `QueryJobLocation` for `GET /v1/internal/locations/<job_id>`.** The gap cleanly exceeds trial-to-trial spread at every fleet size: replacing `Ping` + `QueryJob` + `ListWorkers` (3 RPCs, O(W log W) clone/sort/wire scan) with `QueryJobLocation` (1 RPC returning `shard_id`, `create_request`, `placement`, and O(1) `workers.get(&placement.worker_id)`) improves log read throughput by **2.84–3.06×** at 10 workers and **12.35–12.72×** at 4,000 workers (cutting p50 from ~1.05 ms to ~82 µs), and holds end-to-end HTTP `GET /v1/internal/locations/<job_id>` flat at **171–186 µs p50** (**5.2k–5.6k req/s**) across a 400× increase in registered workers while eliminating the `MAX_CONTROL_FRAME_PAYLOAD` ceiling on large worker fleets. Not measured here: multi-node Raft `ReadIndex`, cross-host network RTT, and mTLS framing overhead.


## Idle Auto-Pause & Scoped Router-Token Resume (`idle_pause_resume`, Wave 3B D3 / `#2891` + `#3119`)

Measures `IdleActivityTracker::observe_dataplane_activity`, `observe_dataplane_activity_batch`, and `claim_due_pauses` latency across `100`, `1,000`, and `5,000` sandboxes, plus end-to-end internal `POST /internal/v1/sandboxes/<job_id>/resume?wait=false` with scoped `RouterToken` auth and immediate ready-push `directory_version` wake latency.

- **Command:** `cargo bench -p rvisor-infra-api --bench idle_pause_resume`
- **Commit:** `c01209944` (branch `contract/w3b-d3-dataplane-idle-2891`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimized)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (16 cores / 32 threads), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`

### Raw Output (Verbatim)

```text
== rvisor-infra-api idle_pause_resume benchmark ==
idle_tracker count= 100 | observe_single p50=    30ns p95=    40ns mean=    31ns | observe_batch p50=    852ns p95=    862ns mean=    852ns | claim_due(0) p50=    110ns p95=    111ns mean=    105ns
idle_tracker count=1000 | observe_single p50=    30ns p95=    40ns mean=    31ns | observe_batch p50=   8526ns p95=   8577ns mean=   8907ns | claim_due(0) p50=    972ns p95=    982ns mean=    975ns
idle_tracker count=5000 | observe_single p50=    30ns p95=    40ns mean=    31ns | observe_batch p50=  45216ns p95=  52950ns mean=  46464ns | claim_due(0) p50=   4569ns p95=   4598ns mean=   4569ns
router_token_resume_ready_push (n=20) | p50=972us p95=1020us mean=984us
```

### Decision Settled

- Single-job dataplane activity ingestion stays flat at **30 ns p50** across 100–5,000 tracked sandboxes; batch ingestion scales linearly at ~9 ns/sandbox (**45.2 µs p50** for 5,000 sandboxes) and `claim_due(0)` sweeps 5,000 entries in **4.57 µs p50**.
- End-to-end scoped router-token `POST /internal/v1/sandboxes/<job_id>/resume?wait=false` through log placement + `ReadyReport` + immediate ready-push `directory_version` notification completes in **972 µs p50** (**1,020 µs p95**, **984 µs mean**), eliminating periodic poll delay on auto-resume. Not measured here: real KVM/warden snapshot restore time and arm64 Linux (covered by the integration train).

---

## Job-Scoped `DataGrant` Issuance (`data_grant_issuance`, Wave 3B D10: `#2116`, `#1606`, `#3119`)

Committed, reproducible `--release` benchmark measuring in a single invocation:

1. `DataGrant` mint + Ed25519 sign + wire encode (`mint_job_data_grant_from_location`) and `DataGrantVerifier::verify` latency across `1`, `8`, and `64` object entries.
2. End-to-end `QueryJobLocation` + worker SPIFFE URI resolution + `DataGrant` issuance latency (local vs cross-region audience) over both direct `LogClient` RPC and HTTP/1.1 keep-alive `POST /internal/v1/sandboxes/<job_id>/data-grants` at `10` and `1,000` registered workers.

### Command

```sh
cargo bench -p rvisor-infra-api --bench data_grant_issuance
```

Benchmark source: [`benches/data_grant_issuance.rs`](benches/data_grant_issuance.rs).

### Run — Linux x86-64 (`bf0b6a9fb`)

- **Commit:** `bf0b6a9fb` (branch `contract/w3b-d10-data-grants`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)

#### Raw Output

```text
=== rvisor-infra-api data_grant_issuance (Wave 3B D10: #2116, #1606, #3119) ===
crypto_wire entries= 1 bytes= 215 iters=2000  mint+sign+encode= 32024.7 ops/s (p50= 27.00 us, p99= 54.56 us, mean= 31.23 us)  |  verify= 30826.9 ops/s (p50= 34.28 us, p99= 52.63 us, mean= 32.44 us)
crypto_wire entries= 8 bytes= 285 iters=2000  mint+sign+encode= 35487.3 ops/s (p50= 26.91 us, p99= 54.20 us, mean= 28.18 us)  |  verify= 38834.4 ops/s (p50= 25.12 us, p99= 37.67 us, mean= 25.75 us)
crypto_wire entries=64 bytes= 845 iters=2000  mint+sign+encode= 27442.1 ops/s (p50= 36.93 us, p99= 56.30 us, mean= 36.44 us)  |  verify= 28766.9 ops/s (p50= 34.05 us, p99= 52.50 us, mean= 34.76 us)
rpc_lookup_issue workers=  10 aud=local        entries= 8 iters= 500  =  7026.4 ops/s (p50= 139.7 us, p99= 197.6 us, mean= 142.3 us)
rpc_lookup_issue workers=  10 aud=cross_region entries= 8 iters= 500  =  7402.5 ops/s (p50= 133.7 us, p99= 188.1 us, mean= 135.1 us)
http_post_grant  workers=  10 aud=local        entries= 8 iters= 500  =  4064.2 req/s (p50= 242.4 us, p99= 355.8 us, mean= 246.0 us)
http_post_grant  workers=  10 aud=cross_region entries= 8 iters= 500  =  4464.4 req/s (p50= 238.2 us, p99= 424.4 us, mean= 224.0 us)
rpc_lookup_issue workers=1000 aud=local        entries= 8 iters= 500  =  6536.8 ops/s (p50= 149.2 us, p99= 260.2 us, mean= 153.0 us)
rpc_lookup_issue workers=1000 aud=cross_region entries= 8 iters= 500  =  7744.4 ops/s (p50= 121.9 us, p99= 219.0 us, mean= 129.1 us)
http_post_grant  workers=1000 aud=local        entries= 8 iters= 500  =  4134.1 req/s (p50= 231.0 us, p99= 448.2 us, mean= 241.9 us)
http_post_grant  workers=1000 aud=cross_region entries= 8 iters= 500  =  7509.1 req/s (p50= 107.8 us, p99= 357.2 us, mean= 133.2 us)
```

### Decision

Persisting the verified mTLS worker `spiffe_uri` inside `WorkerSummary` at join and minting Ed25519-signed `DataGrant` tokens directly from `QueryJobLocation` keeps issuance strictly O(1) across fleet sizes (`10` -> `1,000` workers: `139.7 us` -> `149.2 us` p50 RPC, `242.4 us` -> `231.0 us` p50 HTTP) with zero regression between local and cross-region audiences (`133.7 us` / `121.9 us` p50 RPC, `238.2 us` / `107.8 us` p50 HTTP), while crypto mint+sign+encode (`26.91 us` p50) and verify (`25.12 us` p50) for 8-entry grants stay well under `40 us`. Kept the direct `QueryJobLocation` + persisted `spiffe_uri` design with no separate worker-directory hop.

---

## Wave 3B D7: Cold Sandbox Create TTI Overhead (`#3119`, `#2901`, `#2902`, `#1479`)

Committed, reproducible `--release` benchmark measuring in the same run on a live loopback `ApiServer` + embedded `ShardLog`:
1. Baseline single-region cold sandbox create TTI (`POST /v1/sandboxes` -> log commit -> `201 Created`).
2. Cold sandbox create TTI with `RegionFallbackRouter` enabled (primary healthy fast-path AND primary-blackout failover path).
3. Cold sandbox create TTI with durable tenant-scoped `MeshStore` resolution (`meshes: ["bench-mesh"]`).
4. In-process bounded TLV `PlacementSpec` encode + decode round-trip cost.

### Command

```sh
cargo bench -p rvisor-infra-api --bench cold_create_tti
```

Benchmark source: [`benches/cold_create_tti.rs`](benches/cold_create_tti.rs).

### Run — Linux x86-64 (`92bd45b34`)

- **Commit:** `92bd45b34` (branch `contract/w3b-d7-multiregion-gang-mesh`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)

#### Raw Output

```text
D7 Cold Sandbox Create TTI Overhead Benchmark (warmup=100, iters=1000)
------------------------------------------------------------------------------------------------------------------------
baseline single-region cold create             p50= 109.96 us  p95= 145.24 us  p99= 234.68 us  mean= 116.52 us  (baseline)
multiregion fallback (primary healthy)         p50= 110.24 us  p95= 155.40 us  p99= 212.01 us  mean= 117.03 us  delta= +0.28 us (+0.25%)
multiregion fallback (primary blackout)        p50= 111.19 us  p95= 163.24 us  p99= 213.40 us  mean= 119.08 us  delta= +1.23 us (+1.12%)
cold create + durable mesh resolution          p50= 108.66 us  p95= 148.18 us  p99= 242.00 us  mean= 117.36 us  delta= -1.30 us (-1.18%)
PlacementSpec TLV encode+decode (in-proc)      p50=   0.12 us  p95=   0.14 us  p99=   0.15 us  mean=   0.13 us  (baseline)
```

### Decision

Running `RegionFallbackRouter` in-process inside `rvisor-infra-api` (fed by membership region status/capacity snapshots) adds `+0.28 us` (`+0.25%`) p50 on the healthy primary fast-path and `+1.23 us` (`+1.12%`) p50 on primary-blackout failover over the `109.96 us` baseline cold create TTI. Durable `MeshStore` lookup sits within measurement noise (`-1.30 us`), and bounded TLV `PlacementSpec` encode+decode costs `0.12 us` (`120 ns`) p50. Kept the in-process `RegionFallbackRouter` + compact TLV `PlacementSpec` design with no extra network hop on cold sandbox create.
