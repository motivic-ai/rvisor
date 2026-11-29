# Package T9 Production Benchmarks (`rvisor-kernel-net::tls`)

Production measurements for the promoted **Option A2** TLS 1.3 warden/worker split inside `rvisor-kernel-net::tls`, backed exclusively by `ring = "0.17"` (`ring 0.17.14`) under `#![forbid(unsafe_code)]`.

> Note: These results are stored in `docs/t9-production-benchmarks.md` rather than `BENCHMARKS.md` to avoid merge conflicts with concurrent T1 evaluation work; they can be folded into `crates/rvisor-kernel-net/BENCHMARKS.md` once both branches merge.

---

## Measurement Environment & Provenance

- **Command (3 back-to-back runs):**
  ```bash
  cargo bench -p rvisor-kernel-net --bench tls_split
  ```
- **Commit measured:** `3c274f35fa9c4dc90e100acae7c4914c29551692` (`net-t9-tls-impl`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, Cargo `bench` profile (`[optimized]`)
- **Hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`; CPU flags include `aes`, `pclmulqdq`, `vaes`, `vpclmulqdq`, `avx2`, `avx512f`, `sha_ni`)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`, virtualised host — hence 3 back-to-back runs reporting full spread)
- **Crypto dependency:** `ring 0.17.14` (5 normal crates, 0 proc-macros, no CMake)
- **Interop peer verified in acceptance tests:** `OpenSSL 3.0.13 30 Jan 2024`
- **Not verified on this host:** arm64 (ARMv8 Crypto Extensions `aes`/`pmull`/`sha2`) AEAD throughput and signing latencies, bare-metal Linux (non-WSL2) IPC jitter, real cross-host WAN RTT, and `rvisor-ring` shared-memory IPC transport latency (benchmarked here over in-process queue and Linux Unix domain sockets).

---

## Summary (3-Run Spread: Min / Median / Max)

### 1. Remote Worker Signing Hop (`CertificateVerify`, 1,000 iters, 100 warmup)

| Variant | p50 (µs) min / med / max | p99 (µs) min / med / max | mean (µs) min / med / max |
|---|---:|---:|---:|
| Ed25519 / in-proc `WorkerRemoteSigner` | 64.8 / **79.8** / 99.7 | 124.7 / **125.9** / 160.4 | 68.0 / **81.0** / 102.0 |
| Ed25519 / Unix domain socket IPC | 139.6 / **163.3** / 188.9 | 209.6 / **248.5** / 266.0 | 143.2 / **168.3** / 191.6 |
| ECDSA P-256 / in-proc `WorkerRemoteSigner` | 63.7 / **70.1** / 93.3 | 110.7 / **124.1** / 369.4 | 66.5 / **72.3** / 88.5 |
| ECDSA P-256 / Unix domain socket IPC | 145.2 / **149.9** / 159.8 | 232.1 / **242.2** / 249.1 | 149.1 / **154.5** / 165.9 |

### 2. Production `Tls13RecordLayer` Throughput (`ring 0.17`, Single Core)

Encrypt measured over 256 MiB per arm; Decrypt measured over 64 MiB of pre-encrypted sequential records.

| Cipher Suite | Record Size | Enc (Gbps) min / med / max | Dec (Gbps) min / med / max | Enc+Dec (ns/rec) min / med / max |
|---|---:|---:|---:|---:|
| `TLS_AES_128_GCM_SHA256` | 1024 B | 49.50 / **50.61** / 52.38 | 52.19 / **54.56** / 55.78 | 303.3 / **312.0** / 322.5 |
| `TLS_AES_128_GCM_SHA256` | 4096 B | 78.80 / **82.24** / 83.19 | 69.79 / **89.79** / 90.10 | 758.8 / **762.1** / 885.4 |
| `TLS_AES_128_GCM_SHA256` | 16384 B | 94.10 / **99.15** / 99.36 | 98.42 / **102.58** / 103.44 | 2586.3 / **2599.7** / 2724.8 |
| `TLS_AES_256_GCM_SHA384` | 1024 B | 45.57 / **48.05** / 48.51 | 52.09 / **54.03** / 54.36 | 320.5 / **321.2** / 337.0 |
| `TLS_AES_256_GCM_SHA384` | 4096 B | 72.90 / **75.83** / 75.92 | 84.38 / **85.75** / 87.51 | 806.1 / **814.3** / 837.8 |
| `TLS_AES_256_GCM_SHA384` | 16384 B | 85.28 / **87.81** / 88.70 | 89.85 / **97.89** / 103.87 | 2739.6 / **2875.8** / 2951.6 |
| `TLS_CHACHA20_POLY1305_SHA256` | 1024 B | 17.74 / **18.09** / 18.72 | 17.25 / **17.90** / 17.92 | 895.1 / **910.2** / 936.8 |
| `TLS_CHACHA20_POLY1305_SHA256` | 4096 B | 23.51 / **24.01** / 24.08 | 21.31 / **23.22** / 24.15 | 2717.8 / **2805.0** / 2902.4 |
| `TLS_CHACHA20_POLY1305_SHA256` | 16384 B | 25.66 / **25.71** / 26.05 | 25.64 / **26.15** / 26.90 | 9903.7 / **10110.9** / 10219.5 |

### 3. `TlsConnTable` Snapshot Serialize, Durable Strip & Lazy vs. Eager Restore (10,000 Conns)

- In-memory `SerializableTls13State`: **208 bytes**
- Compact table row (`COMPACT_ROW_BYTES`): **120 bytes/conn** (1.20 MiB per 10k conns)
- Full table row (`FULL_ROW_BYTES`): **216 bytes/conn** (2.16 MiB per 10k conns)

| Operation (10,000 live TLS 1.3 conns) | Total (ms) min / med / max | Per-conn (ns) min / med / max |
|---|---:|---:|
| Transient serialize (compact 120 B/conn) | 0.418 / **0.431** / 0.615 | 41.8 / **43.1** / 61.5 |
| Transient serialize (full 216 B/conn) | 0.740 / **0.789** / 1.088 | 74.0 / **78.9** / 108.8 |
| Durable strip + serialize (compact 120 B `Reset`) | 0.402 / **0.429** / 0.652 | 40.2 / **42.9** / 65.2 |
| Durable strip + serialize (full 216 B `Reset`) | 0.710 / **0.729** / 1.009 | 71.0 / **72.9** / 100.9 |
| Transient restore (compact 120 B, **LAZY** HKDF+AEAD) | 0.922 / **0.928** / 1.279 | 92.2 / **92.8** / 127.9 |
| Transient restore (full 216 B, **LAZY** AEAD) | 0.946 / **0.963** / 1.368 | 94.6 / **96.3** / 136.8 |
| Transient restore (full 216 B, EAGER `ring` AEAD) | 6.376 / **6.579** / 7.363 | 637.6 / **657.9** / 736.3 |
| Transient restore (compact 120 B, EAGER HKDF+`ring`) | 13.794 / **13.942** / 14.767 | 1379.4 / **1394.2** / 1476.7 |

First-packet lazy TX expansion cost (measured across 1,000 lazily restored connections after `commit_standby_all()`):
- From full 216 B row (AEAD expand only): **352.7 / 369.4 / 477.9 ns/conn**
- From compact 120 B row (HKDF + AEAD expand): **1097.1 / 1101.1 / 1497.3 ns/conn**

---

## Decisions Settled by These Measurements

1. **Lazy AEAD side-table expansion is the clear default for `TlsConnTable` restore:** At 10,000 live TLS 1.3 connections, lazy restore completes in **0.93–0.96 ms** median (both compact 120 B and full 216 B rows), versus **6.58 ms** (eager full, **6.8× slower**) and **13.94 ms** (eager compact, **15.0× slower**). The 3-run spread (~0.4 ms) is far smaller than the 5.6–13.0 ms gap.
2. **Compact 120 B rows with deferred HKDF match full 216 B lazy restore pause while cutting snapshot payload by 44%:** `restore_compact_lazy` (0.928 ms median) is slightly faster than `restore_full_lazy` (0.963 ms median) at 10k connections because less memory is touched during restore, while adding only ~730 ns of one-time HKDF work on each connection's first post-restore packet (1.10 µs vs 0.37 µs).
3. **Single `ring = "0.17"` dependency meets both data-plane and signing-plane targets:** Production `Tls13RecordLayer` reaches **99.15 Gbps encrypt / 102.58 Gbps decrypt** median on 16 KiB `TLS_AES_128_GCM_SHA256` on one core, and `ring`-backed ECDSA P-256 signing matches Ed25519 (~70 µs in-proc, ~150 µs over UDS IPC) without adding any extra crypto crates.

---

## Raw Output (3 Back-to-Back Invocations)

### Run 1

```text
==============================================================================
rvisor-kernel-net::tls (Package T9 Option A2, ring 0.17) Production Benchmark
==============================================================================

## 1. Remote Worker Signing Hop (CertificateVerify, 1,000 iters, 100 warmup)
Variant                                      p50 (us)   p99 (us)  mean (us)   min (us)
--------------------------------------------------------------------------------------
Ed25519 / in-proc WorkerRemoteSigner             99.7      160.4      102.0       22.6
Ed25519 / Unix domain socket IPC                188.9      266.0      191.6      133.5
ECDSA P-256 / in-proc WorkerRemoteSigner         93.3      369.4       88.5       16.0
ECDSA P-256 / Unix domain socket IPC            159.8      249.1      165.9      124.5

## 2. Production Tls13RecordLayer Throughput (ring 0.17, Single Core)
    (Encrypt: 256 MiB; Decrypt: 64 MiB pre-encrypted sequential records)
Cipher Suite                  RecSize  Enc (Gbps)  Dec (Gbps) Enc+Dec (ns)
----------------------------------------------------------------------------
TLS_AES_128_GCM_SHA256         1024 B       49.50       52.19        322.5
TLS_AES_128_GCM_SHA256         4096 B       78.80       69.79        885.4
TLS_AES_128_GCM_SHA256        16384 B       94.10       98.42       2724.8
TLS_AES_256_GCM_SHA384         1024 B       45.57       52.09        337.0
TLS_AES_256_GCM_SHA384         4096 B       72.90       84.38        837.8
TLS_AES_256_GCM_SHA384        16384 B       85.28       97.89       2875.8
TLS_CHACHA20_POLY1305_SHA256   1024 B       17.74       17.25        936.8
TLS_CHACHA20_POLY1305_SHA256   4096 B       23.51       23.22       2805.0
TLS_CHACHA20_POLY1305_SHA256  16384 B       25.66       25.64      10219.5

## 3. TlsConnTable Snapshot Serialize, Durable Strip & Lazy vs Eager Restore
    In-memory SerializableTls13State size : 208 bytes
    Compact table row (secrets + seqs)    : 120 bytes/conn
    Full table row (+ pre-derived key/iv) : 216 bytes/conn

Operation                                                   Conns  Total (ms) Per-conn (ns)
--------------------------------------------------------------------------------------------
Transient serialize (compact 120 B/conn)                     1000       0.069          68.8
Transient serialize (full 216 B/conn)                        1000       0.113         113.2
Durable strip + serialize (full 216 B Reset rows)            1000       0.103         103.3
Durable strip + serialize (compact 120 B Reset rows)         1000       0.062          62.1
Transient restore (full 216 B, LAZY AEAD)                    1000       0.132         132.4
Transient restore (compact 120 B, LAZY HKDF+AEAD)            1000       0.157         156.6
Transient restore (full 216 B, EAGER ring AEAD)              1000       0.809         808.9
Transient restore (compact 120 B, EAGER HKDF+ring)           1000       1.826        1825.5
First-packet lazy TX expand (from full 216 B)                1000       0.478         477.9
First-packet lazy TX expand (from compact 120 B)             1000       1.497        1497.3
--------------------------------------------------------------------------------------------
Transient serialize (compact 120 B/conn)                    10000       0.615          61.5
Transient serialize (full 216 B/conn)                       10000       1.088         108.8
Durable strip + serialize (full 216 B Reset rows)           10000       1.009         100.9
Durable strip + serialize (compact 120 B Reset rows)        10000       0.652          65.2
Transient restore (full 216 B, LAZY AEAD)                   10000       1.368         136.8
Transient restore (compact 120 B, LAZY HKDF+AEAD)           10000       1.279         127.9
Transient restore (full 216 B, EAGER ring AEAD)             10000       7.363         736.3
Transient restore (compact 120 B, EAGER HKDF+ring)          10000      14.767        1476.7
--------------------------------------------------------------------------------------------
```

### Run 2

```text
==============================================================================
rvisor-kernel-net::tls (Package T9 Option A2, ring 0.17) Production Benchmark
==============================================================================

## 1. Remote Worker Signing Hop (CertificateVerify, 1,000 iters, 100 warmup)
Variant                                      p50 (us)   p99 (us)  mean (us)   min (us)
--------------------------------------------------------------------------------------
Ed25519 / in-proc WorkerRemoteSigner             79.8      125.9       81.0       47.2
Ed25519 / Unix domain socket IPC                163.3      248.5      168.3      123.1
ECDSA P-256 / in-proc WorkerRemoteSigner         70.1      124.1       72.3       38.6
ECDSA P-256 / Unix domain socket IPC            149.9      242.2      154.5      113.2

## 2. Production Tls13RecordLayer Throughput (ring 0.17, Single Core)
    (Encrypt: 256 MiB; Decrypt: 64 MiB pre-encrypted sequential records)
Cipher Suite                  RecSize  Enc (Gbps)  Dec (Gbps) Enc+Dec (ns)
----------------------------------------------------------------------------
TLS_AES_128_GCM_SHA256         1024 B       50.61       54.56        312.0
TLS_AES_128_GCM_SHA256         4096 B       82.24       90.10        762.1
TLS_AES_128_GCM_SHA256        16384 B       99.15      102.58       2599.7
TLS_AES_256_GCM_SHA384         1024 B       48.05       54.36        321.2
TLS_AES_256_GCM_SHA384         4096 B       75.92       87.51        806.1
TLS_AES_256_GCM_SHA384        16384 B       88.70      103.87       2739.6
TLS_CHACHA20_POLY1305_SHA256   1024 B       18.72       17.90        895.1
TLS_CHACHA20_POLY1305_SHA256   4096 B       24.08       24.15       2717.8
TLS_CHACHA20_POLY1305_SHA256  16384 B       26.05       26.90       9903.7

## 3. TlsConnTable Snapshot Serialize, Durable Strip & Lazy vs Eager Restore
    In-memory SerializableTls13State size : 208 bytes
    Compact table row (secrets + seqs)    : 120 bytes/conn
    Full table row (+ pre-derived key/iv) : 216 bytes/conn

Operation                                                   Conns  Total (ms) Per-conn (ns)
--------------------------------------------------------------------------------------------
Transient serialize (compact 120 B/conn)                     1000       0.050          50.0
Transient serialize (full 216 B/conn)                        1000       0.078          78.4
Durable strip + serialize (full 216 B Reset rows)            1000       0.073          72.9
Durable strip + serialize (compact 120 B Reset rows)         1000       0.047          46.8
Transient restore (full 216 B, LAZY AEAD)                    1000       0.094          94.1
Transient restore (compact 120 B, LAZY HKDF+AEAD)            1000       0.094          94.0
Transient restore (full 216 B, EAGER ring AEAD)              1000       0.607         607.1
Transient restore (compact 120 B, EAGER HKDF+ring)           1000       1.379        1378.6
First-packet lazy TX expand (from full 216 B)                1000       0.353         352.7
First-packet lazy TX expand (from compact 120 B)             1000       1.097        1097.1
--------------------------------------------------------------------------------------------
Transient serialize (compact 120 B/conn)                    10000       0.418          41.8
Transient serialize (full 216 B/conn)                       10000       0.740          74.0
Durable strip + serialize (full 216 B Reset rows)           10000       0.710          71.0
Durable strip + serialize (compact 120 B Reset rows)        10000       0.402          40.2
Transient restore (full 216 B, LAZY AEAD)                   10000       0.946          94.6
Transient restore (compact 120 B, LAZY HKDF+AEAD)           10000       0.922          92.2
Transient restore (full 216 B, EAGER ring AEAD)             10000       6.579         657.9
Transient restore (compact 120 B, EAGER HKDF+ring)          10000      13.942        1394.2
--------------------------------------------------------------------------------------------
```

### Run 3

```text
==============================================================================
rvisor-kernel-net::tls (Package T9 Option A2, ring 0.17) Production Benchmark
==============================================================================

## 1. Remote Worker Signing Hop (CertificateVerify, 1,000 iters, 100 warmup)
Variant                                      p50 (us)   p99 (us)  mean (us)   min (us)
--------------------------------------------------------------------------------------
Ed25519 / in-proc WorkerRemoteSigner             64.8      124.7       68.0       40.4
Ed25519 / Unix domain socket IPC                139.6      209.6      143.2      109.5
ECDSA P-256 / in-proc WorkerRemoteSigner         63.7      110.7       66.5       39.7
ECDSA P-256 / Unix domain socket IPC            145.2      232.1      149.1      108.5

## 2. Production Tls13RecordLayer Throughput (ring 0.17, Single Core)
    (Encrypt: 256 MiB; Decrypt: 64 MiB pre-encrypted sequential records)
Cipher Suite                  RecSize  Enc (Gbps)  Dec (Gbps) Enc+Dec (ns)
----------------------------------------------------------------------------
TLS_AES_128_GCM_SHA256         1024 B       52.38       55.78        303.3
TLS_AES_128_GCM_SHA256         4096 B       83.19       89.79        758.8
TLS_AES_128_GCM_SHA256        16384 B       99.36      103.44       2586.3
TLS_AES_256_GCM_SHA384         1024 B       48.51       54.03        320.5
TLS_AES_256_GCM_SHA384         4096 B       75.83       85.75        814.3
TLS_AES_256_GCM_SHA384        16384 B       87.81       89.85       2951.6
TLS_CHACHA20_POLY1305_SHA256   1024 B       18.09       17.92        910.2
TLS_CHACHA20_POLY1305_SHA256   4096 B       24.01       21.31       2902.4
TLS_CHACHA20_POLY1305_SHA256  16384 B       25.71       26.15      10110.9

## 3. TlsConnTable Snapshot Serialize, Durable Strip & Lazy vs Eager Restore
    In-memory SerializableTls13State size : 208 bytes
    Compact table row (secrets + seqs)    : 120 bytes/conn
    Full table row (+ pre-derived key/iv) : 216 bytes/conn

Operation                                                   Conns  Total (ms) Per-conn (ns)
--------------------------------------------------------------------------------------------
Transient serialize (compact 120 B/conn)                     1000       0.049          48.8
Transient serialize (full 216 B/conn)                        1000       0.083          82.6
Durable strip + serialize (full 216 B Reset rows)            1000       0.076          75.7
Durable strip + serialize (compact 120 B Reset rows)         1000       0.051          50.6
Transient restore (full 216 B, LAZY AEAD)                    1000       0.096          95.8
Transient restore (compact 120 B, LAZY HKDF+AEAD)            1000       0.100         100.0
Transient restore (full 216 B, EAGER ring AEAD)              1000       0.637         637.2
Transient restore (compact 120 B, EAGER HKDF+ring)           1000       1.382        1382.3
First-packet lazy TX expand (from full 216 B)                1000       0.369         369.4
First-packet lazy TX expand (from compact 120 B)             1000       1.101        1101.1
--------------------------------------------------------------------------------------------
Transient serialize (compact 120 B/conn)                    10000       0.431          43.1
Transient serialize (full 216 B/conn)                       10000       0.789          78.9
Durable strip + serialize (full 216 B Reset rows)           10000       0.729          72.9
Durable strip + serialize (compact 120 B Reset rows)        10000       0.429          42.9
Transient restore (full 216 B, LAZY AEAD)                   10000       0.963          96.3
Transient restore (compact 120 B, LAZY HKDF+AEAD)           10000       0.928          92.8
Transient restore (full 216 B, EAGER ring AEAD)             10000       6.376         637.6
Transient restore (compact 120 B, EAGER HKDF+ring)          10000      13.794        1379.4
--------------------------------------------------------------------------------------------
```
