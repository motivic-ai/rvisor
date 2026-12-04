# Package T9 Evaluation: TLS 1.3 Warden/Worker Split, Secret Extraction, and Record-Layer Benchmarks

> **Historical note (Wave 2A):** The standalone `crates/rvisor-kernel-net/eval/t9-tls/` evaluation workspace was retired in Wave 2A after the Option A2 (`ring 0.17`) decision settled and the production `tls_split` benchmark (`cargo bench -p rvisor-kernel-net --bench tls_split`) superseded it. All settled decisions and baseline tables below remain preserved verbatim.

## Executive Summary

This report empirically settles the unverified design assumption behind Package T9 (*"the TLS library hands over session secrets after the handshake"*), compares **Option A1** (`rustls 0.23` + remote signer + secret extraction) against **Option A2** (a minimal pure-Rust RFC 8446 TLS 1.3 server handshake + direct serializable record layer), verifies every T9 security and migration hazard end to end (including live interoperability against OpenSSL 3.0.13), and benchmarks handshake latency, AEAD record-layer throughput, and 1,000–10,000 connection snapshot pauses.

### Headline Findings

1. **`rustls 0.23.46` does NOT cleanly hand over serializable TLS 1.3 `application_traffic_secret` values needed for RFC 8446 §4.6.3 `KeyUpdate`.**
   - `dangerous_extract_secrets()` (now `#[deprecated]` on `UnbufferedServerConnection`) and `dangerous_into_kernel_connection()` export `ExtractedSecrets { tx: (u64, ConnectionTrafficSecrets), rx: (u64, ConnectionTrafficSecrets) }`, which contains **only the derived AEAD `(key, iv)`** intended for in-process Linux kTLS—**not** `client_application_traffic_secret_N` or `server_application_traffic_secret_N`.
   - `KernelConnection<ServerConnectionData>` keeps `KeyScheduleTraffic` inside a crate-private `Box<dyn KernelState>` trait object that cannot be serialized across warden live migration or blue-green upgrades.
   - Furthermore, buffered `ServerConnection::dangerous_extract_secrets()` **silently drops** trailing partial ciphertext records trapped in its private `deframer_buffer` (and unread plaintext in `received_plaintext` unless manually drained first); only `UnbufferedServerConnection` preserves partial trailing ciphertext cleanly.
   - Capturing `*_TRAFFIC_SECRET_0` via `ServerConfig::key_log` is fragile: `ServerConnection` does not expose `client_random`, and `rustls` never logs post-handshake `KeyUpdate` generations—so a client pipelining `[Finished][KeyUpdate]` in a single flight leaves `KeyLog` holding a stale generation-0 secret while `ExtractedSecrets` holds generation-1 `(key, iv)`.
2. **Option A2 (minimal RFC 8446 TLS 1.3 server handshake + plain-data record layer) is simpler, strictly safer for live migration, matches `rustls` handshake latency, and supports arbitrary `KeyUpdate` before and after migration.**
   - Because T9 is server-only, TLS 1.3-only, zero-ticket, no client authentication, and delegates signing to `rvisor-worker`, the entire RFC 8446 handshake state machine (including `HelloRetryRequest`, multi-record reassembly, SNI, SHA-256 & SHA-384 key schedules, and zero-loss post-`Finished` pipelining) is self-contained `#![forbid(unsafe_code)]` Rust (`src/custom_tls13.rs`: 1,066 LoC including dual ECDHE backends and test helpers; `src/record_layer.rs`: 864 LoC including both compact and full codecs).
   - It owns `client_app_traffic_secret` and `server_app_traffic_secret` directly, interops cleanly with both `rustls::ClientConnection` and `OpenSSL 3.0.13 s_client` across live transient migration and bidirectional `KeyUpdate`.
3. **Hardware-accelerated AEAD is 15×–30× faster than zero-dep `#![forbid(unsafe_code)]` ChaCha20-Poly1305 and 6×–12× faster than RustCrypto (`aes-gcm`)—strongly justifying a hardware-accelerated crypto dependency.**
   - At 16 KiB records on one core: `aws-lc-rs` AES-128-GCM achieves **169.93 Gbps encrypt / 120.58 Gbps decrypt** (VAES + VPCLMULQDQ), `ring` AES-128-GCM achieves **84.62 Gbps encrypt / 98.53 Gbps decrypt** (AES-NI + PCLMULQDQ), `rustcrypto` (`aes-gcm`) achieves **13.83 / 14.01 Gbps**, and zero-dep `#![forbid(unsafe_code)]` ChaCha20-Poly1305 achieves **4.91 / 6.10 Gbps**.
4. **Snapshot serialize and restore pauses at 10,000 live TLS 1.3 connections are sub-millisecond with lazy AEAD expansion.**
   - Compact row = **120 bytes/conn** (1.20 MiB for 10k conns); full row with pre-derived `(key, iv)` = **216 bytes/conn** (2.16 MiB for 10k conns).
   - Serializing 10,000 live connections takes **0.90 ms** (compact) / **1.19 ms** (full); durable secret-stripping takes **0.93 ms**; lazy restore takes **0.89 ms** (with AEAD key schedules rebuilt on first packet into the warden's non-snapshotted side table), or **13.35–13.51 ms** if all 10,000 AEAD key schedules are expanded eagerly at restore time.
5. **Recommendation:** Implement **Option A2** in `rvisor-kernel-net` backed by **`ring` (`0.17`)** declared in root `[workspace.dependencies]` in the T9 network swath PR (per repository dependency policy / Issue #18, external dependencies no longer require a `[contract]` PR—the swath PR adds them to `[workspace.dependencies]` with justification). `ring` adds only **5 normal crates** with **zero procedural macros** and **no `cmake` build requirement**, provides all primitives needed by both `rvisor-kernel-net` and `rvisor-worker`, and already approaches 100 GbE line rate per core.

---

## 1. Environment, Verification Scope, and Commands Run

### Test Environment

- **CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64; hardware features include `aes`, `pclmulqdq`, `vaes`, `vpclmulqdq`, `avx2`, `avx512f`, `sha_ni`)
- **OS / Kernel:** Linux `6.6.87.2-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Interop Peer:** `OpenSSL 3.0.13 30 Jan 2024` (`/usr/bin/openssl`)
- **Evaluated Crate Versions:** `rustls 0.23.46`, `aws-lc-rs 1.19.0`, `ring 0.17.14`, `aes-gcm 0.10.3`, `chacha20poly1305 0.10.1`, `x25519-dalek 2.0.1`, `ed25519-dalek 2.2.0`, `p256 0.13.2`, `sha2 0.10.9`, `hkdf 0.12.4`, `hmac 0.12.1`

### What Was Verified vs. Not Verified on This Host

- **Verified on this host:** All functional tests, `rustls 0.23.46` API behavior and source inspection, OpenSSL 3.0.13 interoperability (handshake, live migration, post-migration `KeyUpdate`), single-core x86-64 AEAD throughput (VAES/AES-NI/pure-Rust), handshake latency over in-process channels and Linux Unix domain sockets, and 1k/10k connection snapshot serialize/restore timing.
- **Not verified on this host:** arm64 (AWS Graviton3/4 ARMv8 Crypto Extensions `aes`/`pmull`/`sha2`) AEAD throughput and handshake timings, bare-metal Linux (non-WSL2) IPC jitter, real cross-host network RTT, and `rvisor-ring` shared-memory IPC transport latency (modeled here via both in-process bounded channel and Linux Unix domain socket).

### Exact Commands Executed

| Command | Working Directory | Result |
|---|---|---|
| `cargo fmt -- --check` | `crates/rvisor-kernel-net/eval/t9-tls` | Exit 0 |
| `cargo clippy --all-targets -- -D warnings` | `crates/rvisor-kernel-net/eval/t9-tls` | Exit 0 (0 warnings) |
| `cargo test` | `crates/rvisor-kernel-net/eval/t9-tls` | Exit 0 (**13 passed, 0 failed**: 2 unit + 11 e2e/interop) |
| `cargo build --release && ./target/release/t9-tls-eval` | `crates/rvisor-kernel-net/eval/t9-tls` | Exit 0 (all tables below are raw output from this run) |
| `cargo xtask check` | repo root | Exit 0 (policy, fmt, check, clippy `-D warnings` all green; root `Cargo.toml` & `Cargo.lock` untouched) |

---

## 2. Empirical Answer: Does `rustls 0.23` Cleanly Hand Over Session Secrets (and Support `KeyUpdate`)?

### Short Answer

**Partially—it cleanly hands over derived AEAD `(key, iv)` and exact `(write_seq, read_seq)` for immediate record encryption/decryption (when driven through `UnbufferedServerConnection`), but it does NOT hand over serializable TLS 1.3 application traffic secrets, so RFC 8446 §4.6.3 `KeyUpdate` CANNOT work after migrating/restoring a connection.**

### Exact API Findings (`rustls v0.23.46`)

1. **Remote Signing (`rustls::sign::SigningKey` + `Signer`) and Zero Session Tickets (`send_tls13_tickets = 0`) — WORKS CLEANLY:**
   - Configuring `ServerConfig` with `.with_protocol_versions(&[&rustls::version::TLS13])`, `cfg.send_tls13_tickets = 0`, and `cfg.enable_secret_extraction = true` works out of the box with both `aws-lc-rs` and `ring` providers.
   - During the handshake, `rustls` invokes `Signer::sign(&self, message: &[u8])` with the exact RFC 8446 §4.4.3 server `CertificateVerify` context (`[0x20; 64] || b"TLS 1.3, server CertificateVerify\0" || transcript_hash`, 130 bytes for SHA-256 or 146 bytes for SHA-384). Private keys never enter the warden.
   - Setting `send_tls13_tickets = 0` suppresses all `NewSessionTicket` post-handshake messages (`extracted.tx.0 == 0` immediately after handshake completion).

2. **Secret Extraction Types (`ExtractedSecrets` vs. `KeyUpdate`) — CRITICAL GAP:**
   - `ServerConnection::dangerous_extract_secrets(self)` and `UnbufferedServerConnection::dangerous_into_kernel_connection(self)` return:
     ```rust
     pub struct ExtractedSecrets {
         pub tx: (u64, ConnectionTrafficSecrets),
         pub rx: (u64, ConnectionTrafficSecrets),
     }
     pub enum ConnectionTrafficSecrets {
         Aes128Gcm { key: AeadKey, iv: Iv },
         Aes256Gcm { key: AeadKey, iv: Iv },
         Chacha20Poly1305 { key: AeadKey, iv: Iv },
     }
     ```
   - `UnbufferedServerConnection::dangerous_extract_secrets()` is explicitly marked:
     `#[deprecated = "dangerous_extract_secrets() does not support session tickets or key updates, use dangerous_into_kernel_connection() instead"]`.
   - `KeyScheduleTraffic::extract_secrets()` (`rustls-0.23.46/src/tls13/key_schedule.rs:585-612`) runs `HKDF-Expand-Label` to expand `current_client_traffic_secret` and `current_server_traffic_secret` into `(key, iv)` and **never exposes the underlying traffic secrets**.
   - `KernelConnection<ServerConnectionData>` (`rustls-0.23.46/src/conn/kernel.rs:73-150`) retains `KeyScheduleTraffic` inside a crate-private `Box<dyn KernelState>` trait object to serve in-process `update_tx_secret()` / `update_rx_secret()` calls for Linux kTLS. Because `KernelConnection` is opaque and non-serializable, it **cannot cross a transient manifest** during a live move or blue-green warden upgrade.
   - Because `key` and `iv` are one-way HKDF derivations from `application_traffic_secret_N`, a migrated record layer initialized from `ExtractedSecrets` **cannot** compute `application_traffic_secret_{N+1} = HKDF-Expand-Label(secret_N, "traffic upd", "", Hash.length)`. Any peer-initiated `KeyUpdate` (or reaching the AES-GCM confidentiality limit of $2^{23}$–$2^{24.5}$ records on a long-lived stream) forces connection termination (`RecordLayerError::KeyUpdateUnsupportedWithoutTrafficSecrets`, verified in `test_a1_rustls_extraction_edge_cases_buffered_vs_unbuffered_and_key_update_gap`).

3. **Edge Case: Pipelined Post-Handshake Data and Trailing Partial Records:**
   - `ConnectionCore::dangerous_into_kernel_connection()` (`rustls-0.23.46/src/conn.rs:1225-1263`) checks only `enable_secret_extraction`, `!is_handshaking()`, and `sendable_tls.is_empty()`. It does **not** check `ConnectionCommon::deframer_buffer` or `CommonState::received_plaintext`.
   - **Empirical test (buffered `ServerConnection`):** When a client pipelines `[Finished][AppData1][10-byte partial AppData2]` in one TCP burst:
     - `process_new_packets()` decrypts both `Finished` and `AppData1`, advancing `rx_seq` from `0` to `1` (`extracted.rx.0 == 1` is accurate) and buffering `AppData1` in `server.reader()`.
     - Failing to drain `server.reader()` before `dangerous_extract_secrets()` drops `AppData1`.
     - Worse, the 10-byte prefix of `AppData2` sits inside `ServerConnection`'s private `deframer_buffer` with **no public getter**—consuming `self` in `dangerous_extract_secrets(self)` **permanently loses those 10 ciphertext bytes** and desynchronizes the TCP stream.
   - **Empirical test (`UnbufferedServerConnection`):** Using `UnbufferedServerConnection::process_tls_records(&mut incoming)` avoids this bug: `rustls` yields `ConnectionState::ReadTraffic` for `AppData1`, returns exact `status.discard`, and leaves the 10-byte prefix of `AppData2` intact in the caller's `incoming` slice for handoff to `Tls13RecordLayer`.

4. **Edge Case: The `ServerConfig::key_log` Workaround and Why It Is Fragile:**
   - Attaching a custom `rustls::KeyLog` captures `CLIENT_TRAFFIC_SECRET_0` and `SERVER_TRAFFIC_SECRET_0` keyed by `client_random`.
   - **Pitfalls verified empirically:**
     1. `ServerConnection` / `UnbufferedServerConnection` do not expose `client_random`, forcing the warden either to pre-parse `ClientHello` externally or allocate a per-connection `Arc<ServerConfig>`.
     2. `KeyScheduleTraffic::next_application_traffic_secret()` (`rustls-0.23.46/src/tls13/key_schedule.rs:547-556`) does **not** call `key_log.log(...)`. As empirically proven in `test_a1_rustls_extraction_edge_cases_buffered_vs_unbuffered_and_key_update_gap`, if a client pipelines `[Finished][KeyUpdate]` in one TCP burst before extraction, `rustls` internally ratchets to generation-1 while `KeyLog` still holds stale generation-0 secrets (deriving keys that disagree with `ExtractedSecrets`).
     3. Relying on a debug logging hook (`SSLKEYLOGFILE`) for production cryptographic state extraction is brittle across upstream releases.

---

## 3. Raw Measured Benchmarks

All numbers below are exact raw outputs from:
```bash
cd crates/rvisor-kernel-net/eval/t9-tls && cargo build --release && ./target/release/t9-tls-eval
```

### 3.1 Isolated Remote Worker Signing Hop (`CertificateVerify`, 1,000 iters, 100 warmup)

| Variant | p50 (µs) | p99 (µs) | mean (µs) | min (µs) |
|---|---:|---:|---:|---:|
| Ed25519 / in-proc channel queue | 67.4 | 123.4 | 70.3 | 45.4 |
| Ed25519 / Unix domain socket IPC | 154.0 | 264.6 | 160.1 | 123.5 |
| ECDSA P-256 / in-proc channel queue | 154.2 | 272.7 | 160.4 | 123.5 |
| ECDSA P-256 / Unix domain socket IPC | 245.3 | 400.5 | 253.4 | 209.8 |

*Takeaway:* Ed25519 signing is ~2.3× faster than ECDSA P-256 (`p256` pure Rust), and the Unix domain socket IPC round trip adds ~87–91 µs over an in-process queue (and will be even lower over `rvisor-ring` shared memory). Even over UDS IPC, remote signing adds only **0.15–0.25 ms**—negligible relative to WAN TCP RTTs (10–100 ms).

### 3.2 Full TLS 1.3 Server Handshake Latency Including Remote Worker Signing Hop (500 iters, 50 warmup)

`srv` measures total warden server-side CPU + remote worker signing hop + transition to `Tls13RecordLayer`; `tot` includes the in-memory `rustls::ClientConnection`.

| Candidate / Backend / Key / IPC | srv p50 (µs) | srv p99 (µs) | srv mean (µs) | tot p50 (µs) |
|---|---:|---:|---:|---:|
| A1 `rustls(aws-lc-rs)` / Ed25519 / channel | 134.5 | 227.9 | 140.1 | 234.9 |
| A1 `rustls(aws-lc-rs)` / Ed25519 / UDS IPC | 239.6 | 349.2 | 246.2 | 339.0 |
| A1 `rustls(aws-lc-rs)` / P-256 / channel | 230.0 | 388.9 | 241.6 | 360.4 |
| A1 `rustls(aws-lc-rs)` / P-256 / UDS IPC | 228.5 | 1007.6 | 276.1 | 394.9 |
| A1 `rustls(ring)` / Ed25519 / channel | 168.6 | 279.2 | 172.1 | 314.5 |
| A1 `rustls(ring)` / P-256 / channel | 254.9 | 344.2 | 258.7 | 404.1 |
| A2 `custom(dalek+rustcrypto)` / Ed25519 / channel | 148.8 | 267.6 | 156.4 | 265.2 |
| A2 `custom(dalek+rustcrypto)` / Ed25519 / UDS IPC | 269.6 | 422.4 | 276.0 | 383.9 |
| A2 `custom(dalek+rustcrypto)` / P-256 / channel | 228.9 | 545.0 | 238.2 | 368.5 |
| A2 `custom(dalek+rustcrypto)` / P-256 / UDS IPC | 390.5 | 537.3 | 395.6 | 552.0 |
| A2 `custom(ring+aws-lc-rs)` / Ed25519 / channel | 139.2 | 204.4 | 142.7 | 246.0 |
| A2 `custom(ring+ring)` / Ed25519 / channel | 140.0 | 206.1 | 143.8 | 250.8 |
| A2 `custom(dalek+aws-lc-rs)` / Ed25519 / channel | 145.5 | 216.9 | 149.9 | 255.2 |

*Takeaway:* Option A2 with `ring` (`140.0 µs` p50, `206.1 µs` p99) is statistically tied with Option A1 `rustls(aws-lc-rs)` (`134.5 µs` p50, `227.9 µs` p99) and faster than Option A1 `rustls(ring)` (`168.6 µs` p50, `279.2 µs` p99). Both complete >4,000–7,000 handshakes/sec per core including the remote worker hop.

### 3.3 Record-Layer Throughput (Single Core, Zero-Allocation Hot Path)

Encrypt measured over 256 MiB per arm (32 MiB for pure-Rust baseline); Decrypt measured over 64 MiB of pre-encrypted sequential records (32 MiB for pure-Rust baseline).

| Cipher Suite | Backend | Record Size | Enc (Gbps) | Dec (Gbps) | Enc+Dec (ns/rec) |
|---|---|---:|---:|---:|---:|
| `TLS_AES_128_GCM_SHA256` | `aws-lc-rs` | 1024 B | 50.04 | 43.34 | 352.7 |
| `TLS_AES_128_GCM_SHA256` | `aws-lc-rs` | 4096 B | 97.30 | 85.68 | 719.2 |
| `TLS_AES_128_GCM_SHA256` | `aws-lc-rs` | 16384 B | **169.93** | **120.58** | 1858.3 |
| `TLS_AES_128_GCM_SHA256` | `ring` | 1024 B | 48.86 | 52.36 | 324.1 |
| `TLS_AES_128_GCM_SHA256` | `ring` | 4096 B | 73.26 | 84.33 | 835.9 |
| `TLS_AES_128_GCM_SHA256` | `ring` | 16384 B | **84.62** | **98.53** | 2879.2 |
| `TLS_AES_128_GCM_SHA256` | `rustcrypto` | 1024 B | 11.50 | 11.88 | 1401.6 |
| `TLS_AES_128_GCM_SHA256` | `rustcrypto` | 4096 B | 13.50 | 13.03 | 4942.2 |
| `TLS_AES_128_GCM_SHA256` | `rustcrypto` | 16384 B | 13.83 | 14.01 | 18830.3 |
| `TLS_AES_256_GCM_SHA384` | `aws-lc-rs` | 1024 B | 46.66 | 57.00 | 319.3 |
| `TLS_AES_256_GCM_SHA384` | `aws-lc-rs` | 4096 B | 111.08 | 86.40 | 674.2 |
| `TLS_AES_256_GCM_SHA384` | `aws-lc-rs` | 16384 B | **158.40** | **148.89** | 1707.8 |
| `TLS_AES_256_GCM_SHA384` | `ring` | 1024 B | 45.88 | 52.29 | 335.2 |
| `TLS_AES_256_GCM_SHA384` | `ring` | 4096 B | 74.73 | 84.57 | 826.0 |
| `TLS_AES_256_GCM_SHA384` | `ring` | 16384 B | **85.96** | **100.20** | 2832.9 |
| `TLS_AES_256_GCM_SHA384` | `rustcrypto` | 1024 B | 11.13 | 11.27 | 1462.6 |
| `TLS_AES_256_GCM_SHA384` | `rustcrypto` | 4096 B | 12.73 | 13.08 | 5080.5 |
| `TLS_AES_256_GCM_SHA384` | `rustcrypto` | 16384 B | 13.34 | 13.56 | 19488.7 |
| `TLS_CHACHA20_POLY1305_SHA256` | `aws-lc-rs` | 1024 B | 17.65 | 17.62 | 929.3 |
| `TLS_CHACHA20_POLY1305_SHA256` | `aws-lc-rs` | 4096 B | 22.93 | 23.75 | 2808.5 |
| `TLS_CHACHA20_POLY1305_SHA256` | `aws-lc-rs` | 16384 B | 25.36 | 24.22 | 10579.5 |
| `TLS_CHACHA20_POLY1305_SHA256` | `ring` | 1024 B | 17.49 | 15.15 | 1009.3 |
| `TLS_CHACHA20_POLY1305_SHA256` | `ring` | 4096 B | 23.19 | 21.36 | 2947.0 |
| `TLS_CHACHA20_POLY1305_SHA256` | `ring` | 16384 B | 24.92 | 24.15 | 10686.6 |
| `TLS_CHACHA20_POLY1305_SHA256` | `rustcrypto` | 1024 B | 4.17 | 4.39 | 3831.3 |
| `TLS_CHACHA20_POLY1305_SHA256` | `rustcrypto` | 4096 B | 8.08 | 7.78 | 8264.9 |
| `TLS_CHACHA20_POLY1305_SHA256` | `rustcrypto` | 16384 B | 9.78 | 9.73 | 26871.6 |
| `TLS_CHACHA20_POLY1305_SHA256` | `pure-rust-zero-dep` | 1024 B | 4.17 | 4.01 | 4006.9 |
| `TLS_CHACHA20_POLY1305_SHA256` | `pure-rust-zero-dep` | 4096 B | 4.80 | 4.75 | 13723.2 |
| `TLS_CHACHA20_POLY1305_SHA256` | `pure-rust-zero-dep` | 16384 B | **4.91** | **6.10** | 48202.5 |

*Analysis:*
- At 16 KiB records, stitched assembly AES-128-GCM in `aws-lc-rs` (VAES+VPCLMULQDQ, **169.9 Gbps**) and `ring` (AES-NI+PCLMULQDQ, **84.6–98.5 Gbps**) outperforms RustCrypto `aes-gcm` (**13.8–14.0 Gbps**) by **6×–12×** and outperforms zero-dep `#![forbid(unsafe_code)]` ChaCha20-Poly1305 (**4.9–6.1 Gbps**) by **15×–30×**.
- Even at 1 KiB small records, `ring` AES-128-GCM (**48.9–52.4 Gbps**) is **12× faster** than zero-dep pure Rust (**4.0–4.2 Gbps**) and **4.3× faster** than RustCrypto `aes-gcm` (**11.5–11.9 Gbps**).
- Note that `ring` is slightly faster than `aws-lc-rs` at 1 KiB decrypt (`52.36` vs `43.34 Gbps`), while `aws-lc-rs` pulls ahead on 4–16 KiB records thanks to Zen 5 VAES/VPCLMULQDQ wide vectorization.

### 3.4 Snapshot Serialize + Restore Pause (1,000 and 10,000 Live TLS 1.3 Connections)

- In-memory `SerializableTls13State`: **208 bytes**
- Compact fixed table row (`cipher_suite`, `client_app_traffic_secret`, `server_app_traffic_secret`, `read_seq`, `write_seq`, `key_update_generation`, status/version): **120 bytes/conn** (**120 KiB** for 1k conns; **1.20 MiB** for 10k conns)
- Full fixed table row (compact fields + pre-derived `rx_key/rx_iv/tx_key/tx_iv` to skip HKDF on restore): **216 bytes/conn** (**216 KiB** for 1k conns; **2.16 MiB** for 10k conns)

| Operation | 1,000 Conns (ms) | 1k Per-Conn (ns) | 10,000 Conns (ms) | 10k Per-Conn (ns) |
|---|---:|---:|---:|---:|
| Transient serialize (compact 120 B/conn) | 0.087 | 86.9 | **0.899** | 89.9 |
| Transient serialize (full 216 B/conn) | 0.122 | 122.3 | **1.189** | 118.9 |
| Durable strip + serialize (zeroed `Reset` rows) | 0.103 | 103.1 | **0.931** | 93.1 |
| Transient restore (full 216 B, **LAZY** AEAD init) | 0.081 | 80.9 | **0.886** | 88.6 |
| Transient restore (full 216 B, EAGER `aws-lc-rs`) | 0.792 | 792.2 | 13.513 | 1351.3 |
| Transient restore (compact 120 B, EAGER HKDF + `aws-lc-rs`) | 1.545 | 1544.9 | 20.735 | 2073.5 |
| Transient restore (full 216 B, EAGER `ring`) | 0.841 | 841.3 | 13.354 | 1335.4 |
| Transient restore (full 216 B, EAGER `rustcrypto`) | 0.765 | 765.3 | 14.532 | 1453.2 |

*Takeaway:* Storing the plain-data TLS state directly in a `rvisor-kernel-table` column and lazily rebuilding the `AeadCipher` host side-table entry on the first RX/TX packet of each connection keeps the 10,000-connection snapshot + restore pause under **1 millisecond** (versus 13–21 ms for eager AEAD key expansion across all 10,000 connections!).

---

## 4. Option A1 vs. Option A2 Comparison

| Dimension | Option A1 (`rustls 0.23` + secret extraction) | Option A2 (Minimal RFC 8446 server + record layer) |
|---|---|---|
| **RFC 8446 `KeyUpdate` across migration** | **Broken** (`ExtractedSecrets` strips traffic secrets; `KernelConnection` is non-serializable; `KeyLog` workaround breaks on pipelined `KeyUpdate`) | **First-class** (owns `client_app_traffic_secret` & `server_app_traffic_secret`; verified pre- and post-migration against `rustls` and `OpenSSL 3.0.13`) |
| **Pipelined `AppData` / partial record safety** | Buffered `ServerConnection` **drops** partial trailing ciphertext; requires `UnbufferedServerConnection` | **Exact** (stops deframing immediately after Client `Finished`; transfers untouched raw leftover bytes to `Tls13RecordLayer`) |
| **Attack surface inside warden** | Full general-purpose TLS library + `rustls-webpki` X.509 parser (unused on T9 server ingress!) | Server-only, TLS 1.3-only, no TLS 1.2, no client auth/X.509 parsing, no session tickets, no 0-RTT (~1,066 LoC handshake + ~864 LoC record layer in prototype, `#![forbid(unsafe_code)]`) |
| **Handshake latency (Ed25519, channel)** | 134.5 µs p50 / 227.9 µs p99 (`aws-lc-rs`) | **140.0 µs p50 / 206.1 µs p99** (`ring`) |
| **Record-layer throughput (16 KiB AES-128-GCM)** | Same record layer (`84.6–169.9 Gbps`) | Same record layer (**84.6–98.5 Gbps** `ring`, **120.6–169.9 Gbps** `aws-lc-rs`) |
| **Snapshot row size** | 216 B/conn (must store raw keys; cannot use 120 B compact row) | **120 B/conn** (compact) or **216 B/conn** (skip HKDF) |
| **Dependency footprint (`cargo tree -e normal`)** | **25 crates** (`rustls`, `rustls-webpki`, `rustls-pki-types`, `aws-lc-rs`/`ring`, proc-macros, CMake if `aws-lc-rs`) | **`ring` only: 5 crates, 0 proc-macros, no CMake** (`aws-lc-rs`: 11 crates; RustCrypto stack: 45 crates) |
| **Spec maintenance** | Upstream tracks future TLS extensions (e.g. hybrid PQ X25519MLKEM768) automatically | Must explicitly add new key-exchange groups (e.g. ML-KEM hybrid) when desired—isolated to a single `perform_ecdhe` function |

---

## 5. End-to-End Verification Matrix (`eval/t9-tls/tests/t9_e2e.rs`)

All 13 tests (2 unit + 11 integration/interop) pass cleanly under `cargo test`:

| T9 Requirement / Hazard | Verified Behavior | Test Name |
|---|---|---|
| Remote signer isolation (Ed25519 & P-256, channel & UDS IPC) | Private keys stay strictly in `WorkerRemoteSigner`; zero `NewSessionTicket` records emitted (`tx.0 == 0`) across all 3 cipher suites | `test_a1_rustls_remote_signer_ed25519_and_p256_all_suites_and_zero_tickets` |
| `rustls` secret extraction & `KeyUpdate` empirical proof | Proves buffered `ServerConnection` partial-record loss, `UnbufferedServerConnection` preservation, `KeyUpdate` failure without traffic secrets, and `KeyLog` stale gen-0 pitfall | `test_a1_rustls_extraction_edge_cases_buffered_vs_unbuffered_and_key_update_gap` |
| Live migration & blue-green upgrade + D11.1 rollback | Bidirectional TLS 1.3 -> transient snapshot -> drop old warden -> restore -> continue with same live client; aborted standby never reuses nonces | `test_live_migration_and_blue_green_upgrade_option_a1_and_a2` |
| `KeyUpdate` before and after migration | Client-initiated and server-initiated `KeyUpdate` (`update_requested` & `update_not_requested`) across all 3 suites before AND after transient snapshot/restore | `test_key_update_before_and_after_transient_migration_option_a2` |
| Pipelined `[Finished][KeyUpdate][AppData][partial]` + HRR | Preserves pipelined `KeyUpdate` + `AppData` + partial trailing record across migration; full RFC 8446 `HelloRetryRequest` interop with `rustls` | `test_a2_pipelined_finished_keyupdate_and_partial_record_preservation`, `test_a2_hello_retry_request_interop_with_rustls_client` |
| Durable snapshot safety (no key+nonce reuse) | Strips & zeroes all secrets, asserts zero 8-byte secret substrings in serialized bytes, verifies dual clones both return `ConnectionReset` | `test_durable_snapshot_strips_zeroes_secrets_and_blocks_dual_resume_reuse` |
| Mid-handshake freeze bound (Hazard B:F4.3 / S:D11.2) | 50 ms bound: fast client (10 ms) finishes & migrates live; stalled client times out right at ~50 ms and emits clean `Reset` row with zeroed secrets | `test_mid_handshake_freeze_bound_fast_and_stalled` |
| Worker signing isolation & rate limiting (Hazard B:F4.3) | Rejects non-TLS-1.3 signing contexts (domain separation), rejects cross-sandbox `CertId`, throttles sandbox A flood while sandbox B and lease renewals stay unblocked | `test_worker_remote_signer_isolation_and_per_sandbox_rate_limiting_f4_3` |
| Per-port TLS policy + PROXY v2 preamble (Hazard B:F4.2) | `Terminate { guest_port }` strips IPv4 PROXY v2+TLVs, preserves peer addr, terminates TLS; `Passthrough { guest_port }` strips IPv6 PROXY v2 and forwards unmodified ciphertext to guest TLS server | `test_per_port_tls_policy_terminate_and_passthrough_with_proxy_v2` |
| Real OpenSSL 3.0.13 interoperability | `openssl s_client -tls1_3` verifies remote P-256 cert, exchanges traffic, survives live transient migration AND post-migration bidirectional `KeyUpdate` | `test_openssl_s_client_interop_live_migration_and_key_update` |
| RFC 8439 pure-Rust AEAD & PROXY v2 streaming parser | Validates zero-dep ChaCha20-Poly1305 against RFC 8439 §2.8.2 test vector and PROXY v2 IPv4/IPv6 partial-read framing | `pure_chacha20_poly1305::tests::*`, `proxy_v2::tests::*` |

---

## 6. Recommendation for Integrating T9 into `rvisor-kernel-net` and `rvisor-worker`

1. **Adopt Option A2 (Minimal RFC 8446 TLS 1.3 Server Handshake + Plain-Data Serializable Record Layer) inside `rvisor-kernel-net`.**
   - It is the only option that provides clean, first-class RFC 8446 `KeyUpdate` support across live migrations and blue-green warden upgrades without relying on debug `KeyLog` hooks or dropping connections when AES-GCM confidentiality limits or peer key refreshes occur.
   - All rvisor code remains strictly `#![forbid(unsafe_code)]`.

2. **Add `ring = "0.17"` to `[workspace.dependencies]` directly in the T9 network swath PR.**
   - Per repository dependency policy (Issue #18), adding an external dependency is **not** a `[contract]` PR; the network swath PR declares `ring` in `[workspace.dependencies]` with measured justification and dependency audit.
   - **Why `ring` over zero-dep pure Rust:** Measured hardware-accelerated AEAD is **12×–20× faster** (`84.6–98.5 Gbps` vs `4.9–6.1 Gbps` at 16 KiB; `48.9–52.4 Gbps` vs `4.0–4.2 Gbps` at 1 KiB). Without hardware AEAD, a single 10 Gbps sandbox flow saturates 2+ CPU cores just on TLS encryption.
   - **Why `ring` over `aws-lc-rs` for v0:** `ring` pulls in **only 5 normal crates** (`ring`, `cfg-if`, `getrandom`, `libc`, `untrusted`), **zero procedural macros**, and **no `cmake` build dependency**, simplifies `aarch64-unknown-linux-musl` cross-compilation, and covers **all** primitives needed by both `rvisor-kernel-net` (X25519, SHA-256/384, HKDF, HMAC, AES-128-GCM, AES-256-GCM, ChaCha20-Poly1305) and `rvisor-worker` (Ed25519 and ECDSA P-256 signing). Keep AEAD behind a thin internal wrapper so `aws-lc-rs` remains a drop-in swap if >100 Gbps single-core VAES or FIPS is needed later.

3. **Store TLS 1.3 connection state in `rvisor-kernel-table` with lazy AEAD side-table rebuild.**
   - Store the fixed-size **216-byte row** (or **120-byte compact row** if table memory density outweighs a ~700 ns one-time HKDF on first post-restore packet) as plain data with no padding holes, zeroized on drop.
   - Keep expanded `AeadCipher` key schedules in the warden's non-snapshotted host-resource side table, rebuilt lazily on the first encrypted RX/TX packet after restore (sub-millisecond restore pause at 10,000 connections).
   - **Durable manifests** unconditionally overwrite every TLS row with `TlsConnStatus::Reset` and all-zero secret bytes during snapshot export, and notify `epoll` waiters on clone/durable resume so tasks do not stall on reset sockets.
   - **Mid-handshake freeze:** Bound wait to ~50 ms; complete and transition fast handshakes, cleanly emit `Reset` for stalled ones.
   - **Blue-green commit invariant (S:D11.1):** Standby warden restores rows without sending any TLS record; the worker retires the old warden before committing the standby, guaranteeing zero `(key, seq)` reuse on rollback.

4. **Harden the `rvisor-worker` remote signer (Hazard B:F4.3).**
   - Cache certificate private keys strictly in `rvisor-worker`, scoped by `(SandboxId, CertId)`.
   - Run signing on a dedicated worker queue/thread isolated from control-plane lease renewals, gated by a per-sandbox token bucket before queueing.
   - Enforce RFC 8446 §4.4.3 domain-separation validation in the worker (payload must start with the 98-byte `[0x20; 64] || "TLS 1.3, server CertificateVerify\0"` prefix and be 130 or 146 bytes total) so a compromised warden cannot use `rvisor-worker` as a general-purpose signing oracle.
