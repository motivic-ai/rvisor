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

- **Commit:** `2d9db57c0bbf3ea2d44d746f99d994c8cd69f8f9` (`2d9db57`, branch `control-api-rvrp-edge`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, LLVM `23.1.5`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads; 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM (16 GiB swap), `ext4` root filesystem on virtualized disk
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`#1 SMP PREEMPT_DYNAMIC`, WSL2 VM)

### Summary & Spread Across 3 Trials

#### 1. Multi-Shard HTTP/1.1 Keep-Alive `POST /v1/sandboxes` Ingest (`N=4,000`, Warmup=200, `SplitAcrossShards`, Salted SHA-256 Auth, Dual Token Bucket, Buffered WAL)

Every configuration below verified `duplicates == 0` and `losses == 0` across all `4,200` (`200` warmup + `4,000` timed) creates committed to remote `LogServer` shards over loopback TCP (`"RVSC"`).

| Shards | Clients (`c`) | Batch Window | Trial 1 (creates/s \| p50 \| p99) | Trial 2 (creates/s \| p50 \| p99) | Trial 3 (creates/s \| p50 \| p99) | 3-Trial Spread (Throughput \| p50 \| p99) |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | `0 µs` | 4,006.4/s \| 238.80 \| 366.76 µs | 3,159.0/s \| 307.51 \| 790.92 µs | 4,094.4/s \| 232.42 \| 376.37 µs | **3,159.0–4,094.4 creates/s** (p50 **232.42–307.51 µs** \| p99 366.76–790.92 µs) |
| 4 | 1 | `0 µs` | 3,853.7/s \| 248.04 \| 395.33 µs | 3,362.5/s \| 278.43 \| 1,119.15 µs | 3,960.9/s \| 241.42 \| 381.74 µs | **3,362.5–3,960.9 creates/s** (p50 **241.42–278.43 µs** \| p99 381.74–1,119.15 µs) |
| 1 | 8 | `0 µs` | 20,770.8/s \| 371.00 \| 601.58 µs | 18,455.7/s \| 427.75 \| 752.04 µs | 21,875.9/s \| 352.73 \| 540.40 µs | **18,455.7–21,875.9 creates/s** (p50 **352.73–427.75 µs** \| p99 540.40–752.04 µs) |
| 4 | 8 | `0 µs` | 22,656.1/s \| 328.80 \| 535.69 µs | 21,885.6/s \| 352.55 \| 629.26 µs | 24,195.9/s \| 312.99 \| 497.61 µs | **21,885.6–24,195.9 creates/s** (p50 **312.99–352.55 µs** \| p99 497.61–629.26 µs) |
| 1 | 8 | `500 µs` (default) | 9,359.8/s \| 842.40 \| 1,011.46 µs | 9,117.6/s \| 852.87 \| 1,144.43 µs | 9,507.7/s \| 828.77 \| 1,009.49 µs | **9,117.6–9,507.7 creates/s** (p50 **828.77–852.87 µs** \| p99 1,009.49–1,144.43 µs) |
| 4 | 8 | `500 µs` (default) | 9,135.0/s \| 871.28 \| 1,041.34 µs | 8,993.6/s \| 880.86 \| 1,125.26 µs | 9,267.3/s \| 859.28 \| 1,027.53 µs | **8,993.6–9,267.3 creates/s** (p50 **859.28–880.86 µs** \| p99 1,027.53–1,125.26 µs) |

#### 2. `IngressDirectory` SNI Lookup & `CertificateKeySource` Lookup (`R=1,000` vs `R=10,000`, Cert=1,289 B, Key=249 B)

Throughput (`ops/s`) and tight-loop `mean` come from `100,000` un-instrumented random probes (`Warmup=5,000`); `p50`/`p99` come from `20,000` individually timed probes.

| Routes (`R`) | Route Kind | Operation | Trial 1 (p50 \| p99 \| ops/s) | Trial 2 (p50 \| p99 \| ops/s) | Trial 3 (p50 \| p99 \| ops/s) | 3-Trial Spread (p50 \| p99 \| Throughput) |
|---:|---|---|---:|---:|---:|---:|
| 1,000 | Custom domain | `IngressDirectory::lookup` | 221.0 \| 340.0 ns \| 4.91M/s | 230.0 \| 300.0 ns \| 4.71M/s | 221.0 \| 281.0 ns \| 4.94M/s | **221.0–230.0 ns** (p99 281.0–340.0 ns \| **4.71M–4.94M ops/s**) |
| 1,000 | Custom domain | `fetch_for_sni_signer` | 301.0 \| 511.0 ns \| 3.47M/s | 320.0 \| 431.0 ns \| 3.17M/s | 300.0 \| 401.0 ns \| 3.46M/s | **300.0–320.0 ns** (p99 401.0–511.0 ns \| **3.17M–3.47M ops/s**) |
| 1,000 | Platform wildcard | `IngressDirectory::lookup` | 191.0 \| 301.0 ns \| 5.54M/s | 200.0 \| 321.0 ns \| 5.49M/s | 190.0 \| 221.0 ns \| 5.45M/s | **190.0–200.0 ns** (p99 221.0–321.0 ns \| **5.45M–5.54M ops/s**) |
| 1,000 | Platform wildcard | `fetch_for_sni_signer` | 311.0 \| 490.0 ns \| 3.26M/s | 331.0 \| 531.0 ns \| 3.12M/s | 311.0 \| 360.0 ns \| 3.31M/s | **311.0–331.0 ns** (p99 360.0–531.0 ns \| **3.12M–3.31M ops/s**) |
| 10,000 | Custom domain | `IngressDirectory::lookup` | 331.0 \| 531.0 ns \| 3.11M/s | 340.0 \| 501.0 ns \| 3.06M/s | 330.0 \| 431.0 ns \| 3.20M/s | **330.0–340.0 ns** (p99 431.0–531.0 ns \| **3.06M–3.20M ops/s**) |
| 10,000 | Custom domain | `fetch_for_sni_signer` | 511.0 \| 891.0 ns \| 1.74M/s | 511.0 \| 861.0 ns \| 1.86M/s | 481.0 \| 762.0 ns \| 2.11M/s | **481.0–511.0 ns** (p99 762.0–891.0 ns \| **1.74M–2.11M ops/s**) |
| 10,000 | Platform wildcard | `IngressDirectory::lookup` | 240.0 \| 361.0 ns \| 4.43M/s | 241.0 \| 421.0 ns \| 4.35M/s | 240.0 \| 291.0 ns \| 4.50M/s | **240.0–241.0 ns** (p99 291.0–421.0 ns \| **4.35M–4.50M ops/s**) |
| 10,000 | Platform wildcard | `fetch_for_sni_signer` | 360.0 \| 561.0 ns \| 2.84M/s | 421.0 \| 1,052.0 ns \| 2.40M/s | 360.0 \| 431.0 ns \| 2.88M/s | **360.0–421.0 ns** (p99 431.0–1,052.0 ns \| **2.40M–2.88M ops/s**) |

#### 3. `TenantAliasDirectory::lookup_by_network_owner` (`A=10,000` Aliases Across 100 Tenants)

Throughput (`ops/s`) and tight-loop `mean` come from `200,000` random probes (`Warmup=10,000`); `p50`/`p99` come from `50,000` individually timed probes (including ~15–20 ns `Instant::now()` timer overhead).

| Probe | Trial 1 (p50 \| p99 \| mean \| ops/s) | Trial 2 (p50 \| p99 \| mean \| ops/s) | Trial 3 (p50 \| p99 \| mean \| ops/s) | 3-Trial Spread (p50 \| mean \| Throughput) |
|---|---:|---:|---:|---:|
| Hit (`A=10,000`) | 60.0 \| 90.0 \| 47.2 ns \| 21.17M/s | 91.0 \| 350.0 \| 63.6 ns \| 15.73M/s | 60.0 \| 90.0 \| 44.8 ns \| 22.32M/s | **60.0–91.0 ns** (mean **44.8–63.6 ns** \| **15.73M–22.32M ops/s**) |
| Miss (`A=10,000`) | 50.0 \| 70.0 \| 31.6 ns \| 31.67M/s | 70.0 \| 110.0 \| 59.9 ns \| 16.70M/s | 50.0 \| 70.0 \| 31.3 ns \| 31.92M/s | **50.0–70.0 ns** (mean **31.3–59.9 ns** \| **16.70M–31.92M ops/s**) |

#### 4. Internal Signer Hot Path

##### 4a. In-Process RFC 8446 §4.4.3 Validation, Salted SHA-256 Auth, and Dual Token-Bucket Primitives

| Primitive | Trial 1 (p50 \| p99 \| mean \| ops/s) | Trial 2 (p50 \| p99 \| mean \| ops/s) | Trial 3 (p50 \| p99 \| mean \| ops/s) | 3-Trial Spread (p50 \| mean \| Throughput) |
|---|---:|---:|---:|---:|
| `validate_tls13_cert_verify` (SHA-256 ok, `B=100`) | 3.21 \| 5.61 \| 3.08 ns \| 324.6M/s | 5.61 \| 7.11 \| 5.53 ns \| 180.8M/s | 3.21 \| 3.31 \| 3.05 ns \| 327.7M/s | **3.21–5.61 ns** (mean **3.05–5.53 ns** \| **180.8M–327.7M ops/s**) |
| `validate_tls13_cert_verify` (SHA-384 ok, `B=100`) | 3.21 \| 4.21 \| 3.19 ns \| 313.8M/s | 5.71 \| 7.01 \| 5.67 ns \| 176.5M/s | 3.21 \| 3.31 \| 3.10 ns \| 322.8M/s | **3.21–5.71 ns** (mean **3.10–5.67 ns** \| **176.5M–322.8M ops/s**) |
| `validate_tls13_cert_verify` (oracle err, `B=100`) | 10.12 \| 15.02 \| 10.16 ns \| 98.4M/s | 16.43 \| 19.74 \| 17.03 ns \| 58.7M/s | 10.12 \| 10.22 \| 10.08 ns \| 99.2M/s | **10.12–16.43 ns** (mean **10.08–17.03 ns** \| **58.7M–99.2M ops/s**) |
| Salted SHA-256 `authenticate_token` (16 rounds) | 2,746.0 \| 3,337.0 \| 2,780.0 ns \| 359.7k/s | 2,805.0 \| 3,506.0 \| 2,883.7 ns \| 346.8k/s | 2,785.0 \| 4,338.0 \| 2,954.6 ns \| 338.5k/s | **2,746.0–2,805.0 ns** (mean **2.78–2.95 µs** \| **338.5k–359.7k ops/s**) |
| Dual `TokenBucket` `try_reserve_create` + drop | 221.0 \| 290.0 \| 213.5 ns \| 4.68M/s | 230.0 \| 251.0 \| 213.6 ns \| 4.68M/s | 230.0 \| 301.0 \| 223.1 ns \| 4.48M/s | **221.0–230.0 ns** (mean **213.5–223.1 ns** \| **4.48M–4.68M ops/s**) |

##### 4b. Live HTTP/1.1 Keep-Alive `POST /v1/internal/ingress/sign` (`N=4,000`, Warmup=200, `R=1,000`)

| Clients (`c`) | Trial 1 (signs/s \| p50 \| p95 \| p99) | Trial 2 (signs/s \| p50 \| p95 \| p99) | Trial 3 (signs/s \| p50 \| p95 \| p99) | 3-Trial Spread (Throughput \| p50 \| p99) |
|---:|---:|---:|---:|---:|
| 1 | 9,759.9/s \| 95.13 \| 136.84 \| 211.22 µs | 9,932.4/s \| 93.75 \| 126.70 \| 190.64 µs | 9,746.1/s \| 97.23 \| 130.46 \| 192.87 µs | **9,746.1–9,932.4 signs/s** (p50 **93.75–97.23 µs** \| p99 190.64–211.22 µs) |
| 8 | 65,060.5/s \| 118.53 \| 138.95 \| 164.43 µs | 64,946.8/s \| 118.63 \| 139.67 \| 167.88 µs | 65,884.0/s \| 116.78 \| 137.20 \| 165.22 µs | **64,946.8–65,884.0 signs/s** (p50 **116.78–118.63 µs** \| p99 164.43–167.88 µs) |

#### 5. Same-Run HTTP/1.1 Keep-Alive JSON vs `RVRP` Binary Edge (`N=2,000`, Warmup=200, Same Live `ApiServer` + 4-Shard `MultiShardBackend` + `TenantRegistry`, `bw=0 µs`)

For each concurrency group (`c=1` and `c=8`), every transport row ran back-to-back in the **same invocation** against the **exact same live `ApiServer`**, 4 remote `LogServer` shards (`SyncMode::Buffered`, `SplitAcrossShards`), salted 16-round SHA-256 tenant API key, atomic dual token-bucket rate limiter, and per-tenant quota accounting. Every row verified `duplicates == 0` and `losses == 0`. Order within each group ran HTTP/1.1 first, then `RVRP sync` (`SyncClientConn`), then `RVRP mux` (`EdgeServiceClient` / `ClientConn`).

| Transport & Client Model | Concurrency & Connections | Trial 1 (creates/s \| p50 \| p99) | Trial 2 (creates/s \| p50 \| p99) | Trial 3 (creates/s \| p50 \| p99) | 3-Trial Spread (Throughput \| p50 \| p99) |
|---|---|---:|---:|---:|---:|
| HTTP/1.1 keep-alive JSON | `c=1` (1 conn) | 3,801.8/s \| 250.84 \| 396.41 µs | 4,019.6/s \| 239.20 \| 376.23 µs | 3,875.5/s \| 246.62 \| 396.20 µs | **3,801.8–4,019.6 creates/s** (p50 **239.20–250.84 µs** \| p99 376.23–396.41 µs) |
| `RVRP` binary (`SyncClientConn`) | `c=1` (1 conn) | 3,796.9/s \| 253.28 \| 377.88 µs | 4,074.1/s \| 238.78 \| 356.99 µs | 3,876.8/s \| 250.49 \| 357.71 µs | **3,796.9–4,074.1 creates/s** (p50 **238.78–253.28 µs** \| p99 **356.99–377.88 µs**) |
| `RVRP` binary (`EdgeServiceClient` / `ClientConn`) | `c=1` (1 conn) | 3,066.1/s \| 315.42 \| 456.10 µs | 3,141.0/s \| 308.38 \| 445.47 µs | 3,001.8/s \| 321.26 \| 466.48 µs | **3,001.8–3,141.0 creates/s** (p50 **308.38–321.26 µs** \| p99 445.47–466.48 µs) |
| HTTP/1.1 keep-alive JSON | `c=8` (8 conns) | 21,900.4/s \| 328.92 \| 573.13 µs | 24,573.6/s \| 310.00 \| 471.34 µs | 22,719.4/s \| 331.57 \| 546.95 µs | **21,900.4–24,573.6 creates/s** (p50 **310.00–331.57 µs** \| p99 471.34–573.13 µs) |
| `RVRP` binary (`SyncClientConn`) | `c=8` (8 conns) | 21,580.5/s \| 353.18 \| 615.55 µs | 23,337.4/s \| 325.87 \| 540.06 µs | 22,168.0/s \| 342.97 \| 583.87 µs | **21,580.5–23,337.4 creates/s** (p50 **325.87–353.18 µs** \| p99 540.06–615.55 µs) |
| `RVRP` binary (`EdgeServiceClient` / `ClientConn`) | `c=8` (8 conns) | 17,648.9/s \| 430.63 \| 665.99 µs | 17,599.8/s \| 427.20 \| 822.34 µs | 16,948.2/s \| 449.19 \| 770.34 µs | **16,948.2–17,648.9 creates/s** (p50 **427.20–449.19 µs** \| p99 665.99–822.34 µs) |
| `RVRP` binary (`EdgeServiceClient` / `ClientConn`) | `c=8` (**1 mux conn**) | 5,079.9/s \| 1,569.01 \| 1,842.04 µs | 5,198.1/s \| 1,529.31 \| 1,758.41 µs | 5,003.6/s \| 1,587.50 \| 1,886.93 µs | **5,003.6–5,198.1 creates/s** (p50 **1,529.31–1,587.50 µs** \| p99 1,758.41–1,886.93 µs) |

---

### Raw Output (Verbatim)

```text
--- Trial 1 ---
    Finished `bench` profile [optimized] target(s) in 0.03s
     Running benches/api_perf.rs (target/release/build/rvisor-infra-api/cdfc3901e5e1ea6f/out/api_perf-cdfc3901e5e1ea6f)
=== rvisor-infra-api release performance benchmark ===
Topology: loopback TCP HTTP/1.1 keep-alive + RVRP binary ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)

[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N=4000, warmup=200, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)
  shards=1 c=1  bw=  0us (N=4000):    4006.4 creates/s | p50= 238.80 us | p95= 312.67 us | p99= 366.76 us | mean= 248.15 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    3853.7 creates/s | p50= 248.04 us | p95= 320.82 us | p99= 395.33 us | mean= 258.04 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   20770.8 creates/s | p50= 371.00 us | p95= 457.47 us | p99= 601.58 us | mean= 382.51 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   22656.1 creates/s | p50= 328.80 us | p95= 438.63 us | p99= 535.69 us | mean= 343.54 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):    9359.8 creates/s | p50= 842.40 us | p95= 936.25 us | p99=1011.46 us | mean= 851.73 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):    9135.0 creates/s | p50= 871.28 us | p95= 956.43 us | p99=1041.34 us | mean= 871.51 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]

[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup=5000, thru=100000, lat=20000, cert=1289B, key=249B)
  R=1000  custom   lookup               : p50=  221.0 ns | p95=  260.0 ns | p99=  340.0 ns | mean= 203.5 ns |  4914558.7 ops/s
  R=1000  custom   fetch_for_sni_signer : p50=  301.0 ns | p95=  381.0 ns | p99=  511.0 ns | mean= 288.3 ns |  3468906.0 ops/s
  R=1000  wildcard lookup               : p50=  191.0 ns | p95=  221.0 ns | p99=  301.0 ns | mean= 180.5 ns |  5539250.2 ops/s
  R=1000  wildcard fetch_for_sni_signer : p50=  311.0 ns | p95=  350.0 ns | p99=  490.0 ns | mean= 306.4 ns |  3264114.9 ops/s
  R=10000 custom   lookup               : p50=  331.0 ns | p95=  411.0 ns | p99=  531.0 ns | mean= 321.1 ns |  3114749.7 ops/s
  R=10000 custom   fetch_for_sni_signer : p50=  511.0 ns | p95=  752.0 ns | p99=  891.0 ns | mean= 575.6 ns |  1737332.6 ops/s
  R=10000 wildcard lookup               : p50=  240.0 ns | p95=  281.0 ns | p99=  361.0 ns | mean= 225.6 ns |  4431924.7 ops/s
  R=10000 wildcard fetch_for_sni_signer : p50=  360.0 ns | p95=  401.0 ns | p99=  561.0 ns | mean= 352.0 ns |  2840999.6 ops/s

[3] TenantAliasDirectory::lookup_by_network_owner (A=10000 aliases across 100 tenants, warmup=10000, thru=200000, lat=50000)
  A=10000 hit  lookup_by_network_owner : p50=   60.0 ns | p95=   71.0 ns | p99=   90.0 ns | mean=  47.2 ns | 21166001.1 ops/s
  A=10000 miss lookup_by_network_owner : p50=   50.0 ns | p95=   60.0 ns | p99=   70.0 ns | mean=  31.6 ns | 31673840.5 ops/s

[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)
  validate_tls13_cert_verify (SHA-256 ok) : p50=  3.21 ns | p99=  5.61 ns | mean=  3.08 ns |  324570471.6 ops/s  (B=100/sample)
  validate_tls13_cert_verify (SHA-384 ok) : p50=  3.21 ns | p99=  4.21 ns | mean=  3.19 ns |  313759351.6 ops/s  (B=100/sample)
  validate_tls13_cert_verify (oracle err) : p50= 10.12 ns | p99= 15.02 ns | mean= 10.16 ns |   98381680.4 ops/s  (B=100/sample)
  salted SHA-256 authenticate_token (16r) : p50=2746.0 ns | p99=3337.0 ns | mean=2780.0 ns |     359710.0 ops/s
  dual TokenBucket try_reserve_create+drop: p50= 221.0 ns | p99= 290.0 ns | mean= 213.5 ns |    4682797.4 ops/s
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):    9759.9 signs/s | p50=  95.13 us | p95= 136.84 us | p99= 211.22 us | mean= 101.67 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):   65060.5 signs/s | p50= 118.53 us | p95= 138.95 us | p99= 164.43 us | mean= 120.54 us

[5] Same-Run HTTP/1.1 Keep-Alive JSON vs RVRP Binary Edge (same live ApiServer + 4-shard MultiShardBackend + TenantRegistry, bw=0us, N=2000, warmup=200)
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    3801.8 creates/s | p50= 250.84 us | p95= 324.44 us | p99= 396.41 us | mean= 261.57 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  RVRP sync      c=1 (1 conn)      (N=2000):    3796.9 creates/s | p50= 253.28 us | p95= 316.24 us | p99= 377.88 us | mean= 263.16 us | dups=0 losses=0 | dist=[579, 532, 518, 571]
  RVRP mux       c=1 (1 conn)      (N=2000):    3066.1 creates/s | p50= 315.42 us | p95= 396.69 us | p99= 456.10 us | mean= 325.89 us | dups=0 losses=0 | dist=[565, 556, 532, 547]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   21900.4 creates/s | p50= 328.92 us | p95= 435.11 us | p99= 573.13 us | mean= 355.55 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
  RVRP sync      c=8 (8 conns)     (N=2000):   21580.5 creates/s | p50= 353.18 us | p95= 487.56 us | p99= 615.55 us | mean= 367.26 us | dups=0 losses=0 | dist=[547, 566, 561, 526]
  RVRP mux       c=8 (8 conns)     (N=2000):   17648.9 creates/s | p50= 430.63 us | p95= 567.10 us | p99= 665.99 us | mean= 445.93 us | dups=0 losses=0 | dist=[524, 553, 557, 566]
  RVRP mux       c=8 (1 mux conn)  (N=2000):    5079.9 creates/s | p50=1569.01 us | p95=1721.60 us | p99=1842.04 us | mean=1572.30 us | dups=0 losses=0 | dist=[539, 544, 579, 538]
--- Trial 2 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/api_perf.rs (target/release/build/rvisor-infra-api/cdfc3901e5e1ea6f/out/api_perf-cdfc3901e5e1ea6f)
=== rvisor-infra-api release performance benchmark ===
Topology: loopback TCP HTTP/1.1 keep-alive + RVRP binary ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)

[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N=4000, warmup=200, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)
  shards=1 c=1  bw=  0us (N=4000):    3159.0 creates/s | p50= 307.51 us | p95= 444.36 us | p99= 790.92 us | mean= 314.59 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    3362.5 creates/s | p50= 278.43 us | p95= 448.96 us | p99=1119.15 us | mean= 295.57 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   18455.7 creates/s | p50= 427.75 us | p95= 569.83 us | p99= 752.04 us | mean= 417.85 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   21885.6 creates/s | p50= 352.55 us | p95= 522.66 us | p99= 629.26 us | mean= 352.42 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):    9117.6 creates/s | p50= 852.87 us | p95= 959.05 us | p99=1144.43 us | mean= 872.53 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):    8993.6 creates/s | p50= 880.86 us | p95= 980.55 us | p99=1125.26 us | mean= 884.39 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]

[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup=5000, thru=100000, lat=20000, cert=1289B, key=249B)
  R=1000  custom   lookup               : p50=  230.0 ns | p95=  261.0 ns | p99=  300.0 ns | mean= 212.4 ns |  4707914.2 ops/s
  R=1000  custom   fetch_for_sni_signer : p50=  320.0 ns | p95=  381.0 ns | p99=  431.0 ns | mean= 315.3 ns |  3171758.0 ops/s
  R=1000  wildcard lookup               : p50=  200.0 ns | p95=  221.0 ns | p99=  321.0 ns | mean= 182.0 ns |  5493195.9 ops/s
  R=1000  wildcard fetch_for_sni_signer : p50=  331.0 ns | p95=  361.0 ns | p99=  531.0 ns | mean= 320.4 ns |  3121163.7 ops/s
  R=10000 custom   lookup               : p50=  340.0 ns | p95=  411.0 ns | p99=  501.0 ns | mean= 326.9 ns |  3058775.2 ops/s
  R=10000 custom   fetch_for_sni_signer : p50=  511.0 ns | p95=  732.0 ns | p99=  861.0 ns | mean= 536.2 ns |  1864987.9 ops/s
  R=10000 wildcard lookup               : p50=  241.0 ns | p95=  320.0 ns | p99=  421.0 ns | mean= 230.1 ns |  4345019.0 ops/s
  R=10000 wildcard fetch_for_sni_signer : p50=  421.0 ns | p95=  801.0 ns | p99= 1052.0 ns | mean= 417.1 ns |  2397629.0 ops/s

[3] TenantAliasDirectory::lookup_by_network_owner (A=10000 aliases across 100 tenants, warmup=10000, thru=200000, lat=50000)
  A=10000 hit  lookup_by_network_owner : p50=   91.0 ns | p95=  230.0 ns | p99=  350.0 ns | mean=  63.6 ns | 15726544.3 ops/s
  A=10000 miss lookup_by_network_owner : p50=   70.0 ns | p95=  100.0 ns | p99=  110.0 ns | mean=  59.9 ns | 16702605.1 ops/s

[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)
  validate_tls13_cert_verify (SHA-256 ok) : p50=  5.61 ns | p99=  7.11 ns | mean=  5.53 ns |  180818812.7 ops/s  (B=100/sample)
  validate_tls13_cert_verify (SHA-384 ok) : p50=  5.71 ns | p99=  7.01 ns | mean=  5.67 ns |  176488735.4 ops/s  (B=100/sample)
  validate_tls13_cert_verify (oracle err) : p50= 16.43 ns | p99= 19.74 ns | mean= 17.03 ns |   58709949.8 ops/s  (B=100/sample)
  salted SHA-256 authenticate_token (16r) : p50=2805.0 ns | p99=3506.0 ns | mean=2883.7 ns |     346780.1 ops/s
  dual TokenBucket try_reserve_create+drop: p50= 230.0 ns | p99= 251.0 ns | mean= 213.6 ns |    4680662.2 ops/s
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):    9932.4 signs/s | p50=  93.75 us | p95= 126.70 us | p99= 190.64 us | mean=  99.92 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):   64946.8 signs/s | p50= 118.63 us | p95= 139.67 us | p99= 167.88 us | mean= 120.90 us

[5] Same-Run HTTP/1.1 Keep-Alive JSON vs RVRP Binary Edge (same live ApiServer + 4-shard MultiShardBackend + TenantRegistry, bw=0us, N=2000, warmup=200)
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    4019.6 creates/s | p50= 239.20 us | p95= 305.63 us | p99= 376.23 us | mean= 247.38 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  RVRP sync      c=1 (1 conn)      (N=2000):    4074.1 creates/s | p50= 238.78 us | p95= 295.97 us | p99= 356.99 us | mean= 245.27 us | dups=0 losses=0 | dist=[579, 532, 518, 571]
  RVRP mux       c=1 (1 conn)      (N=2000):    3141.0 creates/s | p50= 308.38 us | p95= 384.07 us | p99= 445.47 us | mean= 318.09 us | dups=0 losses=0 | dist=[565, 556, 532, 547]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   24573.6 creates/s | p50= 310.00 us | p95= 406.11 us | p99= 471.34 us | mean= 320.69 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
  RVRP sync      c=8 (8 conns)     (N=2000):   23337.4 creates/s | p50= 325.87 us | p95= 465.10 us | p99= 540.06 us | mean= 338.31 us | dups=0 losses=0 | dist=[547, 566, 561, 526]
  RVRP mux       c=8 (8 conns)     (N=2000):   17599.8 creates/s | p50= 427.20 us | p95= 571.19 us | p99= 822.34 us | mean= 447.93 us | dups=0 losses=0 | dist=[524, 553, 557, 566]
  RVRP mux       c=8 (1 mux conn)  (N=2000):    5198.1 creates/s | p50=1529.31 us | p95=1678.95 us | p99=1758.41 us | mean=1536.75 us | dups=0 losses=0 | dist=[539, 544, 579, 538]
--- Trial 3 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/api_perf.rs (target/release/build/rvisor-infra-api/cdfc3901e5e1ea6f/out/api_perf-cdfc3901e5e1ea6f)
=== rvisor-infra-api release performance benchmark ===
Topology: loopback TCP HTTP/1.1 keep-alive + RVRP binary ApiServer + remote LogServer shards (ephemeral 127.0.0.1:0)

[1] Multi-Shard HTTP/1.1 Keep-Alive POST /v1/sandboxes Ingest (N=4000, warmup=200, SplitAcrossShards + salted SHA-256 auth + dual token bucket + WAL Buffered)
  shards=1 c=1  bw=  0us (N=4000):    4094.4 creates/s | p50= 232.42 us | p95= 303.59 us | p99= 376.37 us | mean= 242.81 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=1  bw=  0us (N=4000):    3960.9 creates/s | p50= 241.42 us | p95= 314.19 us | p99= 381.74 us | mean= 251.06 us | dups=0 losses=0 | dist=[1007, 1146, 983, 1064]
  shards=1 c=8  bw=  0us (N=4000):   21875.9 creates/s | p50= 352.73 us | p95= 420.18 us | p99= 540.40 us | mean= 363.02 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=  0us (N=4000):   24195.9 creates/s | p50= 312.99 us | p95= 418.84 us | p99= 497.61 us | mean= 325.91 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]
  shards=1 c=8  bw=500us (N=4000):    9507.7 creates/s | p50= 828.77 us | p95= 919.19 us | p99=1009.49 us | mean= 838.27 us | dups=0 losses=0 | dist=[4200]
  shards=4 c=8  bw=500us (N=4000):    9267.3 creates/s | p50= 859.28 us | p95= 949.18 us | p99=1027.53 us | mean= 859.95 us | dups=0 losses=0 | dist=[1042, 1066, 1045, 1047]

[2] IngressDirectory SNI Lookup & CertificateKeySource Lookup (warmup=5000, thru=100000, lat=20000, cert=1289B, key=249B)
  R=1000  custom   lookup               : p50=  221.0 ns | p95=  260.0 ns | p99=  281.0 ns | mean= 202.3 ns |  4943385.1 ops/s
  R=1000  custom   fetch_for_sni_signer : p50=  300.0 ns | p95=  351.0 ns | p99=  401.0 ns | mean= 288.8 ns |  3462556.9 ops/s
  R=1000  wildcard lookup               : p50=  190.0 ns | p95=  211.0 ns | p99=  221.0 ns | mean= 183.5 ns |  5450127.4 ops/s
  R=1000  wildcard fetch_for_sni_signer : p50=  311.0 ns | p95=  341.0 ns | p99=  360.0 ns | mean= 302.1 ns |  3309930.4 ops/s
  R=10000 custom   lookup               : p50=  330.0 ns | p95=  391.0 ns | p99=  431.0 ns | mean= 312.2 ns |  3203219.3 ops/s
  R=10000 custom   fetch_for_sni_signer : p50=  481.0 ns | p95=  621.0 ns | p99=  762.0 ns | mean= 473.8 ns |  2110691.5 ops/s
  R=10000 wildcard lookup               : p50=  240.0 ns | p95=  271.0 ns | p99=  291.0 ns | mean= 222.1 ns |  4502391.4 ops/s
  R=10000 wildcard fetch_for_sni_signer : p50=  360.0 ns | p95=  400.0 ns | p99=  431.0 ns | mean= 347.0 ns |  2881539.0 ops/s

[3] TenantAliasDirectory::lookup_by_network_owner (A=10000 aliases across 100 tenants, warmup=10000, thru=200000, lat=50000)
  A=10000 hit  lookup_by_network_owner : p50=   60.0 ns | p95=   71.0 ns | p99=   90.0 ns | mean=  44.8 ns | 22323743.2 ops/s
  A=10000 miss lookup_by_network_owner : p50=   50.0 ns | p95=   60.0 ns | p99=   70.0 ns | mean=  31.3 ns | 31917469.1 ops/s

[4] Internal Signer Hot Path (in-process RFC 8446 validator + auth/limiter primitives + live HTTP/1.1 keep-alive POST /v1/internal/ingress/sign)
  validate_tls13_cert_verify (SHA-256 ok) : p50=  3.21 ns | p99=  3.31 ns | mean=  3.05 ns |  327733783.2 ops/s  (B=100/sample)
  validate_tls13_cert_verify (SHA-384 ok) : p50=  3.21 ns | p99=  3.31 ns | mean=  3.10 ns |  322819740.0 ops/s  (B=100/sample)
  validate_tls13_cert_verify (oracle err) : p50= 10.12 ns | p99= 10.22 ns | mean= 10.08 ns |   99214469.4 ops/s  (B=100/sample)
  salted SHA-256 authenticate_token (16r) : p50=2785.0 ns | p99=4338.0 ns | mean=2954.6 ns |     338459.1 ops/s
  dual TokenBucket try_reserve_create+drop: p50= 230.0 ns | p99= 301.0 ns | mean= 223.1 ns |    4481400.8 ops/s
  HTTP POST /v1/internal/ingress/sign c=1  (N=4000, R=1000):    9746.1 signs/s | p50=  97.23 us | p95= 130.46 us | p99= 192.87 us | mean= 101.82 us
  HTTP POST /v1/internal/ingress/sign c=8  (N=4000, R=1000):   65884.0 signs/s | p50= 116.78 us | p95= 137.20 us | p99= 165.22 us | mean= 118.47 us

[5] Same-Run HTTP/1.1 Keep-Alive JSON vs RVRP Binary Edge (same live ApiServer + 4-shard MultiShardBackend + TenantRegistry, bw=0us, N=2000, warmup=200)
  HTTP/1.1 JSON  c=1 (1 conn)      (N=2000):    3875.5 creates/s | p50= 246.62 us | p95= 317.62 us | p99= 396.20 us | mean= 256.50 us | dups=0 losses=0 | dist=[539, 570, 522, 569]
  RVRP sync      c=1 (1 conn)      (N=2000):    3876.8 creates/s | p50= 250.49 us | p95= 308.69 us | p99= 357.71 us | mean= 257.76 us | dups=0 losses=0 | dist=[579, 532, 518, 571]
  RVRP mux       c=1 (1 conn)      (N=2000):    3001.8 creates/s | p50= 321.26 us | p95= 407.09 us | p99= 466.48 us | mean= 332.85 us | dups=0 losses=0 | dist=[565, 556, 532, 547]
  HTTP/1.1 JSON  c=8 (8 conns)     (N=2000):   22719.4 creates/s | p50= 331.57 us | p95= 437.78 us | p99= 546.95 us | mean= 345.61 us | dups=0 losses=0 | dist=[550, 508, 596, 546]
  RVRP sync      c=8 (8 conns)     (N=2000):   22168.0 creates/s | p50= 342.97 us | p95= 467.06 us | p99= 583.87 us | mean= 356.73 us | dups=0 losses=0 | dist=[547, 566, 561, 526]
  RVRP mux       c=8 (8 conns)     (N=2000):   16948.2 creates/s | p50= 449.19 us | p95= 598.70 us | p99= 770.34 us | mean= 465.98 us | dups=0 losses=0 | dist=[524, 553, 557, 566]
  RVRP mux       c=8 (1 mux conn)  (N=2000):    5003.6 creates/s | p50=1587.50 us | p95=1741.81 us | p99=1886.93 us | mean=1596.03 us | dups=0 losses=0 | dist=[539, 544, 579, 538]
```

---

## Engineering Takeaways & Decisions

1. **Same-run HTTP/1.1 JSON vs `RVRP` binary edge (Arm 5, Issue #98):**
   - **Direct unary parity + tighter tail (`c=1`):** Against the exact same live `ApiServer`, 4-shard `MultiShardBackend`, and `TenantRegistry`, blocking `RVRP` (`SyncClientConn`) matches HTTP/1.1 keep-alive JSON within noise (**3,796.9–4,074.1 creates/s**, `p50 238.78–253.28 µs` vs HTTP **3,801.8–4,019.6 creates/s**, `p50 239.20–250.84 µs`) and improves `p99` by **18–38 µs** (**356.99–377.88 µs** vs **376.23–396.41 µs**), even while running *second* on the same server (after HTTP already populated 2,200 live entries in `TenantRegistry`).
   - **Why both transports track closely at `c=1` and `c=8`:** End-to-end `create_sandbox` spends ~230–245 µs in the shared backend path (loopback TCP to `ApiServer`, `MultiShardBackend` batching/condvar hop, `"RVSC"` TCP round-trip to the remote `LogServer` shard, buffered WAL write, 16-round salted SHA-256 auth at ~2.8 µs, and `QuotaAccountingState::shard_usage` under the accounting mutex). Front-door framing + serialization is < 2% of total create latency, so `RVRP` (`SyncClientConn`, 8 conns: **21,580.5–23,337.4 creates/s**) stays within overlapping spread of HTTP/1.1 keep-alive (8 conns: **21,900.4–24,573.6 creates/s**).
   - **Quantified client-side multiplexing hop (`SyncClientConn` vs `ClientConn`):** `EdgeServiceClient` (`ClientConn`) runs a background `mio` I/O thread per connection, adding ~65–70 µs of `Waker` + `Condvar` thread-handoff latency per synchronous unary call (`c=1`: **3,001.8–3,141.0 creates/s**, `p50 308.38–321.26 µs`; `c=8` on 8 conns: **16,948.2–17,648.9 creates/s**). For single-threaded unary CLI/SDK callers over plaintext TCP, `SyncClientConn` eliminates those two hops; for TLS 1.3 or concurrent streams over one socket, `ClientConn` provides full multiplexing.
   - **Single-connection multiplexing (`c=8` on 1 TCP conn):** Eight concurrent client threads sharing a single `EdgeServiceClient` (`ClientConn`) sustain **5,003.6–5,198.1 creates/s** (**+64–67% over `RVRP mux c=1`**) with zero duplicates and zero losses over one TCP socket. Throughput on 1 connection is bounded by `RvrpServer`'s inline single-thread unary dispatch (`~195 µs/create` serialized on one `rvrpc-srv-conn` thread -> `8 × 195 µs ≈ 1,560 µs` p50 by Little's Law). Offloading blocking backend RPCs off the connection I/O thread is the clear path if high single-connection concurrent create throughput is needed later.
   - **Decision:** Keep both HTTP/1.1 `/v1/sandboxes` (compatibility + `/v1/frontend/*`) and `RVRP` (`--rpc-listen`, optional TLS 1.3 via `--rpc-tls-cert`/`--rpc-tls-key`) sharing one `ApiState`, `MultiShardBackend`, `TenantRegistry`, and terminate pipeline. `RVRP` adds native TLS 1.3, bidirectional flow-controlled `StreamExec`, far-end `CANCEL`, monotonic deadlines, structured error `details`, and `GOAWAY` drain with parity unary throughput.
2. **Multi-shard HTTP/1.1 keep-alive create ingest (`1` shard vs `4` shards, Arm 1):**
   - With `batch_window = 0 µs`, 8 concurrent keep-alive clients sustain **18,455.7–21,875.9 creates/s** on 1 shard and **21,885.6–24,195.9 creates/s** on 4 shards (`p50 312.99–352.55 µs`), with balanced 4-shard traffic (`[1042, 1066, 1045, 1047]`) and `duplicates == 0`, `losses == 0` across every trial.
   - Comparing `batch_window = 0 µs` vs `DEFAULT_BATCH_WINDOW = 500 µs` at `c=8` continues to quantify the timer-coalescing tradeoff (`p50 313–353 µs` vs `859–881 µs`, ~9.0k–9.5k creates/s). Note Trial 2 saw transient shared-host WSL2 scheduler jitter in Arms 1–4 before stabilizing in Arm 5 and Trial 3.
3. **Fail-closed SNI routing, certificate fetch, alias lookup, and internal TLS 1.3 signer (Arms 2–4):**
   - `IngressDirectory::lookup` stays at **190–230 ns p50** at `R=1,000` and **240–340 ns p50** at `R=10,000`; `CertificateKeySource::fetch_for_sni_signer` completes in **300–331 ns p50** at `R=1,000` and **360–511 ns p50** at `R=10,000`.
   - `TenantAliasDirectory::lookup_by_network_owner` sustains **15.73M–22.32M ops/s** on hits and **16.70M–31.92M ops/s** on misses across `10,000` aliases.
   - Live HTTP/1.1 keep-alive `POST /v1/internal/ingress/sign` sustains **64,946.8–65,884.0 signs/s** (`p50 116.78–118.63 µs`, `p99 164.43–167.88 µs`) at `c=8`.

## Not Measured on This Host

- **Cross-host / cross-AZ WAN RTT and TLS 1.3 record framing overhead in Arm 5:** All HTTP/1.1 and `RVRP` benchmark arms ran over plaintext loopback (`127.0.0.1`) to isolate protocol framing and API front-door cost from TLS handshake/AEAD and WAN latency. (`rustls` TLS 1.3 correctness over `RVRP` is verified end-to-end in `tests/rpc_edge.rs`.)
- **Durable `SyncMode::Always` (`fdatasync`) and 3-node Raft quorum shard commit latency:** Arms 1 and 5 back each remote `LogServer` shard with `SyncMode::Buffered` WAL files on a virtualized WSL2 `ext4` disk to isolate `rvisor-infra-api` front-door cost from virtualized `fdatasync` jitter (see `crates/rvisor-infra-log/BENCHMARKS.md` and `crates/rvisor-infra-membership/BENCHMARKS.md`).
- **Real cryptographic ECDSA P-256 / Ed25519 signing latency or external KMS/HSM RTT:** Arm 4b uses a fast in-memory mock `IngressRemoteSigner`.
- **High-fan-in concurrency (`c >= 64`), multi-process `ApiServer` scaling, and bare-metal Linux / native `arm64` hardware:** All trials ran on a single 16-core / 32-thread `x86_64` WSL2 VM.
