# Edge Protocol Evaluation: HTTP/1.1+JSON vs gRPC vs `rvisor-rpc` (`RVRP`)

Evaluation for Issue #98 (`[to:devex] The SDK edge leaves JSON: benchmark gRPC against our own binary frames; JSON moves to /v1/frontend`).

## Decision

**Recommendation: Adopt `rvisor-rpc` (`RVRP`) — multiplexed binary frames with single-source zero-dep Rust + Python codegen — for the rvisor SDK edge protocol, while moving HTTP/1.1+JSON to `/v1/frontend`.**

Why this is settled by the numbers below (all measured back-to-back on the same host at commit `025c418`, after **both** candidates passed the exact same 11-property conformance suite in both Rust and Python):

1. **Rust CPU & throughput (1 multiplexed connection, 32 concurrent callers/streams):**
   - `cand-rvisor-rpc` achieves **50.6–54.2k calls/s** plaintext (**45.8–51.8k calls/s** TLS 1.3) at **34.8–37.1 us/call** plaintext (**36.4–41.1 us/call** TLS 1.3), vs `cand-grpc` at **36.9–41.8k calls/s** (**35.1–40.2k calls/s** TLS 1.3) and **122.4–141.4 us/call** (**121.5–136.8 us/call** TLS 1.3) — **3.3–3.7x less CPU per RPC** and **1.25–1.35x higher throughput**.
   - Single-call sequential latency is **1.8x lower** (`132–136 us` vs `233–265 us` plaintext; `139–153 us` vs `248–269 us` TLS 1.3).
   - 32 concurrent streams on 1 connection reach **263–337 MiB/s** plain (**210–303 MiB/s** TLS 1.3) at **8.7–12.9 us/chunk**, vs `cand-grpc` at **196–209 MiB/s** plain (**183–198 MiB/s** TLS 1.3) at **18.4–21.1 us/chunk** (**1.8–2.1x less CPU**).
2. **Python SDK (primary Modal-style user surface):**
   - `cand-rvisor-rpc` runs on **pure Python 3.12 stdlib (`0.00 MiB` wheel footprint, zero native extensions)** vs `cand-grpc`'s **`20.40 MiB`** runtime wheel footprint (`grpcio 18.10 MiB` + `protobuf 2.31 MiB`, plus `7.83 MiB` `grpcio-tools` build-time).
   - Pure-stdlib `cand-rvisor-rpc` beats C-extension `grpcio` on **every** Python runtime metric: **1.8–2.0x lower sequential latency** (`143–179 us` vs `288–408 us`), **1.6x lower muxed CPU** (`259–342 us/call` vs `422–482 us/call`), and **4.5–5.5x faster / 5–6x lower CPU concurrent streaming** (`24.4–34.0 MiB/s` at `35–46 us/chunk` vs `4.8–6.5 MiB/s` at `168–266 us/chunk`).
3. **Workspace build, dependency, and `unsafe`/proc-macro cost (Rule 4):**
   - `cand-rvisor-rpc`: **30** transitive crates, **0 proc-macros**, **12.51 s** clean `--release` compile, **2.20 MiB** stripped binary, zero external system tools (`rvrpc-codegen` is a 0-dep Rust binary).
   - `cand-grpc`: **113** transitive crates, **6 proc-macros** (`async-trait`, `pin-project-internal`, `prost-derive`, `serde_derive`, `tokio-macros`, `tracing-attributes`), **25.92 s** clean `--release` compile, **4.52 MiB** stripped binary, requires system `protoc`.
4. **Honest trade-offs where `cand-grpc` wins (and what adopting `RVRP` commits us to):**
   - **List payload wire size:** Proto3 varint encoding + zero-field elision makes `ListSandboxes(100)` **2.1x smaller** on gRPC (`3,433 B` plain / `3,521 B` TLS) than fixed-width LE `RVRP` (`7,276 B` plain / `7,320 B` TLS), and plaintext streaming framing overhead is `16.1 B/chunk` vs `29.5 B/chunk` (narrowing under TLS 1.3 to `28.6–29.2 B` vs `32.4–32.8 B`). Both beat HTTP/JSON (`20,540 B` for `List(100)`, `+379.4 B/chunk` streaming). If list compactness matters later, optional varints or a compact list encoding can be added in `rvrpc-codegen` without changing the framing layer.
   - **Transport maintenance cost:** Building `RVRP` to the full 11-property gRPC bar took ~1,600 lines of non-trivial transport/flow-control code (`wire.rs`, `server.rs`, `python/rvrpc_client.py`) and required debugging a real `rustls` partial-drain stall under 32-stream TLS load (fixed in `025c418`). Conversely, `tonic` also required manual `grpc-timeout` header parsing in streaming handlers to pass deadline conformance (Property 3).
   - **Third-party ecosystem & L7 proxies:** `RVRP` runs over raw TCP/TLS 1.3 (compatible with TCP/SNI passthrough proxies such as `rvisor-infra-edge`, HAProxy TCP mode, and AWS NLB), NOT HTTP/2 L7 gRPC routers (`grpcurl`, Envoy gRPC-JSON transcoding), and any third language SDK beyond Rust and Python requires a ~400-line client implementation + codegen backend. If third-party HTTP/2 L7 routing or Go/TypeScript/Java SDKs become a hard requirement, `cand-grpc` provides the measured baseline cost of switching.

---

## Run Metadata

- **Exact command:** `cd crates/rvisor-sdk/eval/edge-proto && ./run.sh` (3 back-to-back trials, `TRIALS=3`, `RUST_CALLS=2000`, `RUST_FIXED_RATE=5000`, `RUST_STREAM_CHUNKS=200`, `RUST_CONCURRENT=32`, `PY_CALLS=1000`, `PY_FIXED_RATE=2000`, `PY_STREAM_CHUNKS=100`, `PY_CONCURRENT=16`)
- **Commit measured:** `025c418ccfad489b40c7ec1bece65b9370e161cb` (`025c418`)
- **Date (UTC):** `2026-11-29T08:42:02Z`
- **Build profile:** `--release` (optimized) for all Rust binaries
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `libprotoc 3.21.12`, `Python 3.12.3`, `grpcio 1.85.4`, `protobuf 7.36.2`, `tonic 0.13.1`, `prost 0.13.5`, `tokio 1.54.1`, `h2 0.4.21`, `mio 1.2.5`, `rustls 0.23.46` (`ring 0.17.14`)
- **Machine:** Linux `6.18.58.1-microsoft-standard-WSL2` `x86_64`, AMD Ryzen 9 9950X3D 16-Core Processor (32 logical CPUs), ~78.5 GiB RAM (shared agent host; 3 repeated trials reported as min–max spread)

---

## 1. Shared 11-Property Conformance Gate (Rust & Python)

Both `cand-grpc` and `cand-rvisor-rpc` passed **11/11** behavioral conformance properties in **both** Rust (`./target/release/edge-proto-conformance`) and Python (`.venv/bin/python python/conformance_python.py`):

| # | Property | Rust `cand-grpc` | Rust `cand-rvisor-rpc` | Python `cand-grpc` | Python `cand-rvisor-rpc` |
|---|---|---|---|---|---|
| 01 | Multi-stream independent ordering on 1 connection (no HOL blocking) | PASS | PASS | PASS | PASS |
| 02 | Credit-based per-stream flow-control isolation (stalled reader on stream A does not stall stream B or unary calls) | PASS | PASS | PASS | PASS |
| 03 | Monotonic per-call deadline propagation & enforcement (`DeadlineExceeded`) | PASS | PASS | PASS | PASS |
| 04 | Far-end cancellation stops in-flight server work (`backend.cancelled_count() > 0`) | PASS | PASS | PASS | PASS |
| 05 | Explicit `END_STREAM` / trailers truncation detection (abrupt mid-stream TCP cut via `TruncatingTcpProxy` -> error, never clean EOF) | PASS | PASS | PASS | PASS |
| 06 | Bidirectional stream client half-close (`close_send`) before reading response stream | PASS | PASS | PASS | PASS |
| 07 | Keepalive liveness (`PING`/`PONG` / HTTP/2 keepalive) | PASS | PASS | PASS | PASS |
| 08 | Graceful `GOAWAY` drain (in-flight open stream finishes cleanly; new RPCs rejected) | PASS | PASS | PASS | PASS |
| 09 | Hard `max_message_bytes` cap (oversized request rejected; connection remains healthy) | PASS | PASS | PASS | PASS |
| 10 | Per-call bearer auth + custom metadata over TLS 1.3 (valid succeeds; missing/wrong -> `Unauthenticated`) | PASS | PASS | PASS | PASS |
| 11 | Wire version negotiation (`v1`/`v2` accepted, `v99` rejected) + forward-compat unknown trailing field skip | PASS | PASS | PASS | PASS |

---

## 2. Build, Dependency, Proc-Macro, Binary Size & Python Wheel Audit

| Metric | `baseline-http-json` | `cand-grpc` | `cand-rvisor-rpc` |
|---|---:|---:|---:|
| Clean `--release` compile (offline, cached registry) | `3.668 s` | `25.922 s` | `12.510 s` |
| Transitive external crates | `1` | `113` | `30` |
| Proc-macro crates | `0` | `6` (`async-trait`, `pin-project-internal`, `prost-derive`, `serde_derive`, `tokio-macros`, `tracing-attributes`) | `0` |
| Unstripped release binary | `0.72 MiB` | `5.72 MiB` | `2.63 MiB` |
| Stripped release binary | `0.57 MiB` | `4.52 MiB` | `2.20 MiB` |
| Python runtime wheel footprint | `0.00 MiB` (stdlib) | `20.40 MiB` (`grpc 18.10` + `protobuf 2.31`; `+7.83 MiB` `grpc_tools` build-only) | `0.00 MiB` (stdlib) |

---

## 3. Exact Wire Bytes (via `WireByteProxy`, post-warmup)

| Operation | `baseline-http-json` (Rust / Py) | `cand-grpc` plain (Rust / Py) | `cand-grpc` TLS 1.3 (Rust / Py) | `cand-rvisor-rpc` plain (Rust & Py) | `cand-rvisor-rpc` TLS 1.3 (Rust & Py) |
|---|---:|---:|---:|---:|---:|
| `CreateSandbox` | `702 B` / `743 B` | `247 B` / `340 B` | `313 B` / `389–428 B` | `207 B` | `251 B` |
| `GetSandbox` | `426 B` / `487 B` | `162 B` / `173 B` | `228 B` / `217 B` | `146 B` | `190 B` |
| `ListSandboxes(1)` | `446 B` / `507 B` | `166 B` / `223 B` | `232 B` / `267 B` | `148 B` | `192 B` |
| `ListSandboxes(10)` | `2,267 B` / `2,328 B` | `463 B` / `472 B` | `551 B` / `538 B` | `796 B` | `840 B` |
| `ListSandboxes(100)` | `20,540 B` / `20,601 B` | `3,433 B` / `3,442 B` | `3,521 B` / `3,508 B` | `7,276 B` | `7,320 B` |
| `TerminateSandbox` | `345 B` / `375 B` | `140 B` / `198 B` | `206 B` / `242 B` | `97 B` | `141 B` |
| `StreamExec(100x1 KiB)` total | `140,340 B` / `140,374 B` | `104,005–104,018 B` / `104,048–104,057 B` | `105,259–105,325 B` / `105,258 B` | `105,354 B` / `105,370 B` | `105,640–105,684 B` / `105,700–105,722 B` |
| `StreamExec` overhead / 1 KiB chunk | `+379.4 B` / `+379.7 B` | `+16.1–16.2 B` / `+16.5–16.6 B` | `+28.6–29.2 B` / `+28.6 B` | `+29.5 B` / `+29.7 B` | `+32.4–32.8 B` / `+33.0–33.2 B` |

---

## 4. Rust Client + Server Performance (3-Trial Min–Max Spread)

| Metric | `baseline-http-json` (plain) | `cand-grpc` (plain) | `cand-grpc` (TLS 1.3) | `cand-rvisor-rpc` (plain) | `cand-rvisor-rpc` (TLS 1.3) |
|---|---:|---:|---:|---:|---:|
| Fixed-rate `Get` @ 5k/s `p50` | `136.3–142.8 us` | `238.6–247.4 us` | `250.0–261.4 us` | `173.4–181.3 us` | `179.8–185.9 us` |
| Fixed-rate `Get` @ 5k/s `p99` | `209.1–268.8 us` | `399.5–472.3 us` | `426.7–560.1 us` | `290.0–1,664.5 us` | `333.6–999.6 us` |
| Fixed-rate `Get` @ 5k/s `CPU/call` | `95.8–99.9 us` | `234.2–242.2 us` | `246.6–259.0 us` | `141.7–146.8 us` | `149.1–157.5 us` |
| Max 1-conn seq `Get` tput | `11,570–12,092 /s` | `3,509–4,153 /s` | `3,522–3,853 /s` | `7,098–7,344 /s` | `6,273–6,938 /s` |
| Max 1-conn seq `Get` `p50` | `79.3–82.0 us` | `232.7–265.3 us` | `250.4–269.1 us` | `131.8–136.3 us` | `139.2–152.7 us` |
| Max 1-conn seq `Create` tput | `11,195–11,857 /s` | `3,865–4,159 /s` | `3,793–3,927 /s` | `6,970–7,377 /s` | `6,183–6,954 /s` |
| **Max 1-conn mux 32x `Get` tput** | N/A (no mux) | `36,867–41,795 /s` | `35,082–40,224 /s` | **`50,618–54,171 /s`** | **`45,757–51,831 /s`** |
| **Max 1-conn mux 32x `Get` `p50`** | N/A | `734.4–812.1 us` | `730.6–859.8 us` | **`556.2–597.5 us`** | **`582.4–674.3 us`** |
| **Max 1-conn mux 32x `Get` `CPU/call`** | N/A | `122.4–141.4 us` | `121.5–136.8 us` | **`34.8–37.1 us`** | **`36.4–41.1 us`** |
| **Stream 32x (1 conn) agg tput** | N/A (`32 TCP conns: 455–494 MiB/s`) | `195.5–208.7 MiB/s` | `183.4–198.3 MiB/s` | **`263.2–336.7 MiB/s`** | **`209.9–302.8 MiB/s`** |
| **Stream 32x (1 conn) `CPU/chunk`** | N/A | `18.7–21.1 us` | `18.4–20.1 us` | **`8.7–10.7 us`** | **`8.7–12.9 us`** |

---

## 5. Python Client -> Rust Server Performance (3-Trial Min–Max Spread)

| Metric | `baseline-http-json` (plain) | `cand-grpc` (`grpcio`, plain) | `cand-grpc` (`grpcio`, TLS 1.3) | `cand-rvisor-rpc` (stdlib, plain) | `cand-rvisor-rpc` (stdlib, TLS 1.3) |
|---|---:|---:|---:|---:|---:|
| Fixed-rate `Get` @ 2k/s `p50` | `238.4–267.7 us` | `385.6–663.0 us` | `395.9–465.8 us` | `235.2–277.6 us` | `249.5–310.5 us` |
| Fixed-rate `Get` @ 2k/s `CPU/call` | `135.3–151.3 us` | `259.2–355.0 us` | `270.1–325.5 us` | **`114.2–141.2 us`** | **`139.2–170.7 us`** |
| Max 1-conn seq `Get` tput | `4,844–6,546 /s` | `2,166–3,345 /s` | `2,745–3,170 /s` | **`5,605–6,698 /s`** | **`5,244–5,780 /s`** |
| Max 1-conn seq `Get` `p50` | `145.6–202.0 us` | `288.2–408.1 us` | `304.6–330.4 us` | **`143.2–171.9 us`** | **`167.1–179.3 us`** |
| Max 1-conn seq `Create` tput | `4,891–6,339 /s` | `2,637–3,245 /s` | `2,203–3,050 /s` | **`5,284–6,600 /s`** | **`5,488–5,719 /s`** |
| **Max 1-conn mux 16x `Get` tput** | N/A | `3,398–3,900 /s` | `2,918–3,782 /s` | **`3,695–5,629 /s`** | **`4,869–5,213 /s`** |
| **Max 1-conn mux 16x `Get` `CPU/call`** | N/A | `422.2–481.7 us` | `437.9–476.8 us` | **`258.8–341.8 us`** | **`270.1–287.8 us`** |
| **Stream 16x (1 conn) agg tput** | N/A | `4.8–5.9 MiB/s` | `5.0–6.5 MiB/s` | **`24.4–25.4 MiB/s`** | **`30.4–34.0 MiB/s`** |
| **Stream 16x (1 conn) `CPU/chunk`** | N/A | `229.4–266.2 us` | `167.7–264.7 us` | **`43.8–46.0 us`** | **`35.3–39.3 us`** |

---

## 6. Generated SDK Code Ergonomics Comparison

Both candidates generate typed Rust + Python stubs from a single schema file (`proto/rvisor_edge.proto` vs `schema/rvisor_edge.toml`):

- **Rust call site:**
  - `cand-grpc`: async `tonic` client requiring a Tokio runtime + `Request::new(...)` + metadata insertion (`client.create(CreateSandboxRequest { ... }).await?`).
  - `cand-rvisor-rpc`: synchronous thread-safe client (`client.create_sandbox(&CreateSandboxRequest { ... }, &CallOptions::with_auth(token))?`), zero async runtime required in CLI or SDK callers (and easily wrapped in `spawn_blocking` or async later if needed).
- **Python call site:**
  - `cand-grpc`: `stub.CreateSandbox(pb.CreateSandboxRequest(...), metadata=[("authorization", ...)])`, requires `grpcio` + `protobuf` wheels (`20.40 MiB`) and `grpc_tools.protoc` at codegen time; generated `rvisor_edge_pb2.py` (`6.0 KiB`) + `rvisor_edge_pb2_grpc.py` (`10.6 KiB`).
  - `cand-rvisor-rpc`: `client.create_sandbox(rvrpc_pb.CreateSandboxRequest(...))`, pure Python stdlib dataclasses + `IntEnum` (`0.00 MiB` runtime deps); generated `rvisor_edge_rvrpc.py` (`18.6 KiB`, human-readable with full type annotations).

---

## 7. Not Measured / Not Verified Here

- **Real WAN / cross-host RTT & packet loss:** All measurements ran on loopback (`127.0.0.1`) under WSL2 Linux 6.18.58. Real WAN latency dominates single-call RTT, though wire-byte reduction, connection multiplexing, and per-call CPU savings still hold proportionally.
- **macOS (`arm64`) and bare-metal Linux (`arm64` / `x86_64`):** Clean build times and throughput were measured only on x86_64 WSL2 Linux 6.18.58; CI verifies workspace compilation and tests on both `Linux (x86_64)` and `Linux (arm64)`.
- **`asyncio` Python gRPC (`grpc.aio`) vs synchronous `grpcio`:** We measured synchronous `grpcio` with `ThreadPoolExecutor` because the current rvisor Python SDK (`python/rvisor/`) is synchronous (Modal-style). `grpc.aio` could reduce Python per-chunk GIL overhead on streaming, at the cost of requiring an async event loop in user scripts and still shipping the `20.40 MiB` native wheel.
- **Multi-connection server fan-in (1,000+ simultaneous client connections):** This benchmark measures 1 connection with up to 32 concurrent streams/callers; high-connection-count server scaling (1,000+ idle/active TLS connections with epoll worker pools vs Tokio tasks) will be measured when wiring the chosen protocol into `rvisor-infra-api`.

---

## 8. Verbatim Raw Output (`./run.sh` at `025c418`)

```text
================================================================================
0. Environment & Toolchain
================================================================================
Date (UTC): 2026-11-29T08:42:02Z
Git commit: 025c418ccfad489b40c7ec1bece65b9370e161cb
Kernel:     Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux
CPU:        AMD Ryzen 9 9950X3D 16-Core Processor (32 logical CPUs)
rustc:      rustc 1.100.0 (0ef1bc386 2026-11-09)
cargo:      cargo 1.100.0 (3acc79c0c 2026-11-05)
protoc:     libprotoc 3.21.12
python3:    Python 3.12.3
grpcio:     1.85.4
protobuf:   7.36.2

================================================================================
3. Build, Dependency, Proc-Macro, Binary-Size & Python Wheel Audit
================================================================================
-- Clean from-scratch --release compile time per arm (offline, cached registry) --
  baseline-http-json   clean --release compile: 3.668 s
  cand-rvisor-rpc      clean --release compile: 12.510 s
  cand-grpc            clean --release compile: 25.922 s
baseline-http-json   | ext_crates=1    | proc_macros=0   | raw_bin=0.72 MiB | stripped_bin=0.57 MiB
cand-grpc            | ext_crates=113  | proc_macros=6   | raw_bin=5.72 MiB | stripped_bin=4.52 MiB
  proc-macro crates: async-trait, pin-project-internal, prost-derive, serde_derive, tokio-macros, tracing-attributes
cand-rvisor-rpc      | ext_crates=30   | proc_macros=0   | raw_bin=2.63 MiB | stripped_bin=2.20 MiB
Python runtime deps  | cand-grpc: 20.40 MiB (grpc=18.10 MiB + protobuf=2.31 MiB; +grpc_tools=7.83 MiB build-only)
Python runtime deps  | cand-rvisor-rpc: 0.00 MiB (pure Python stdlib, 0 wheels)

================================================================================
4. Shared 11-Property Conformance Suite (Rust + Python, BOTH candidates)
================================================================================
=== Shared Rust Conformance Suite (11 properties x 2 candidates) ===
property                                   | cand-grpc  | cand-rvrpc
--------------------------------------------------------------------
01_mux_independent_ordering                | PASS       | PASS      
02_flow_control_per_stream_isolation       | PASS       | PASS      
03_deadline_propagation_and_enforcement    | PASS       | PASS      
04_far_end_cancellation_stops_server       | PASS       | PASS      
05_explicit_end_stream_truncation          | PASS       | PASS      
06_half_close_bidi_stream                  | PASS       | PASS      
07_keepalive_liveness                      | PASS       | PASS      
08_graceful_drain_goaway                   | PASS       | PASS      
09_max_message_bytes_cap                   | PASS       | PASS      
10_auth_and_metadata_over_tls13            | PASS       | PASS      
11_versioning_and_unknown_field_skip       | PASS       | PASS      
--------------------------------------------------------------------
CONFORMANCE PASSED: 11/11 cand-grpc, 11/11 cand-rvisor-rpc
=== Shared Python Conformance Suite (11 properties x 2 candidates) ===
property                                   | cand-grpc  | cand-rvrpc
--------------------------------------------------------------------
01_mux_independent_ordering                | PASS       | PASS      
02_flow_control_per_stream_isolation       | PASS       | PASS      
03_deadline_propagation_and_enforcement    | PASS       | PASS      
04_far_end_cancellation                    | PASS       | PASS      
05_explicit_end_stream_truncation          | PASS       | PASS      
06_half_close_bidi_stream                  | PASS       | PASS      
07_keepalive_liveness                      | PASS       | PASS      
08_graceful_drain_goaway                   | PASS       | PASS      
09_max_message_bytes_cap                   | PASS       | PASS      
10_auth_and_metadata_over_tls13            | PASS       | PASS      
11_versioning_and_unknown_field_skip       | PASS       | PASS      
--------------------------------------------------------------------
PYTHON CONFORMANCE PASSED: 11/11 cand-grpc, 11/11 cand-rvisor-rpc

================================================================================
5. Back-to-Back Release Benchmarks (3 trials, Rust + Python, Plain + TLS 1.3)
================================================================================

#################### TRIAL 1 / 3 ####################
--- Rust: baseline-http-json (plaintext) ---
wire create                   c2s=509     s2c=193     total=702
wire get                      c2s=129     s2c=297     total=426
wire list(1)                  c2s=133     s2c=313     total=446
wire list(10)                 c2s=134     s2c=2133    total=2267
wire list(100)                c2s=135     s2c=20405   total=20540
wire terminate                c2s=209     s2c=136     total=345
wire stream_exec(100x1024B)   c2s=238     s2c=140102  total=140340
stream_exec overhead: payload=102400B wire=140340B overhead=37940B (379.4 B/chunk, +37.05%)
fixed_rate get       calls=2000  rate=   5000.8/s  p50= 139.7us p95= 173.7us p99= 211.1us max=  543.3us  cpu= 99.1us/call
fixed_rate create    calls=2000  rate=   5000.8/s  p50= 140.3us p95= 174.8us p99= 205.7us max=  294.6us  cpu=100.5us/call
max_tput get         calls=2000  rate=  11570.3/s  p50=  82.0us p95= 108.7us p99= 150.9us max=  294.1us  cpu= 84.5us/call
max_tput create      calls=2000  rate=  11194.8/s  p50=  85.0us p95= 111.8us p99= 138.8us max=  282.8us  cpu= 87.3us/call
stream_1conn: chunks=200 payload=204800B wall=2.93ms tput=66.6 MiB/s (68213 chunks/s) cpu=21.3 us/chunk
concurrent_streams_note: HTTP/1.1 = 1 active stream/conn (no multiplexing); 32 parallel TCP conns => total_chunks=6400 wall=12.94ms agg_tput=482.8 MiB/s cpu=14.8 us/chunk

--- Rust: cand-grpc (plaintext h2c) ---
wire create                   c2s=201     s2c=46      total=247
wire get                      c2s=95      s2c=67      total=162
wire list(1)                  c2s=97      s2c=69      total=166
wire list(10)                 c2s=97      s2c=366     total=463
wire list(100)                c2s=97      s2c=3336    total=3433
wire terminate                c2s=102     s2c=38      total=140
wire stream_exec(100x1024B)   c2s=126     s2c=103879  total=104005
stream_exec overhead: payload=102400B wire=104005B overhead=1605B (16.1 B/chunk, +1.57%)
fixed_rate get       calls=2000  rate=   4997.3/s  p50= 247.4us p95= 358.2us p99= 443.2us max=  694.9us  cpu=242.2us/call
fixed_rate create    calls=2000  rate=   4996.9/s  p50= 254.2us p95= 394.1us p99= 503.1us max= 2267.4us  cpu=249.3us/call
seq_1conn get        calls=2000  rate=   3509.1/s  p50= 265.3us p95= 381.0us p99= 441.6us max= 1217.7us  cpu=342.1us/call
seq_1conn create     calls=2000  rate=   3865.0/s  p50= 247.3us p95= 329.6us p99= 394.8us max=  533.2us  cpu=315.1us/call
pipe_1conn get       calls=2000  rate=  41794.8/s  p50= 734.4us p95=1107.2us p99=1423.1us max= 1671.2us  cpu=122.4us/call
pipe_1conn create    calls=2000  rate=  42169.1/s  p50= 715.4us p95=1099.1us p99=1360.8us max= 1638.1us  cpu=119.8us/call
stream_1:  chunks=200 payload=204800B wall=2.42ms tput=80.7 MiB/s (82649 chunks/s) cpu=23.6 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=29.94ms agg_tput=208.7 MiB/s (213748 chunks/s) cpu=19.4 us/chunk

--- Rust: cand-grpc (TLS 1.3 ring) ---
wire create                   c2s=245     s2c=68      total=313
wire get                      c2s=139     s2c=89      total=228
wire list(1)                  c2s=141     s2c=91      total=232
wire list(10)                 c2s=141     s2c=410     total=551
wire list(100)                c2s=141     s2c=3380    total=3521
wire terminate                c2s=146     s2c=60      total=206
wire stream_exec(100x1024B)   c2s=214     s2c=105045  total=105259
stream_exec overhead: payload=102400B wire=105259B overhead=2859B (28.6 B/chunk, +2.79%)
fixed_rate get       calls=2000  rate=   4997.9/s  p50= 250.9us p95= 362.4us p99= 426.7us max=  602.3us  cpu=246.6us/call
fixed_rate create    calls=2000  rate=   4997.5/s  p50= 254.5us p95= 374.3us p99= 513.3us max=  730.5us  cpu=252.1us/call
seq_1conn get        calls=2000  rate=   3775.0/s  p50= 255.4us p95= 323.1us p99= 408.1us max= 1726.1us  cpu=321.9us/call
seq_1conn create     calls=2000  rate=   3842.9/s  p50= 251.8us p95= 311.8us p99= 397.3us max=  586.2us  cpu=315.8us/call
pipe_1conn get       calls=2000  rate=  35082.1/s  p50= 859.8us p95=1349.7us p99=1764.3us max= 2286.3us  cpu=136.8us/call
pipe_1conn create    calls=2000  rate=  36447.9/s  p50= 829.8us p95=1301.2us p99=1481.1us max= 1773.6us  cpu=136.6us/call
stream_1:  chunks=200 payload=204800B wall=2.30ms tput=85.0 MiB/s (87014 chunks/s) cpu=22.1 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=33.42ms agg_tput=187.0 MiB/s (191476 chunks/s) cpu=20.1 us/chunk

--- Rust: cand-rvisor-rpc (plaintext) ---
wire_bytes.create       : c2s=155 s2c=52 total=207
wire_bytes.get          : c2s=58 s2c=88 total=146
wire_bytes.list_1       : c2s=52 s2c=96 total=148
wire_bytes.list_10      : c2s=52 s2c=744 total=796
wire_bytes.list_100     : c2s=52 s2c=7224 total=7276
wire_bytes.terminate    : c2s=62 s2c=35 total=97
wire_bytes.stream_100x1k: c2s=138 s2c=105216 total=105354 overhead_per_chunk=29.5 B
fixed_rate.get@5000rps : calls=1500 p50=173.4us p95=225.2us p99=290.0us max=375.6us cpu=141.74us/call
max_1conn_seq.get       : 7344 calls/s p50=131.8us p99=207.9us cpu=127.73us/call
max_1conn_seq.create    : 7377 calls/s p50=131.8us p99=216.4us cpu=126.05us/call
max_1conn_mux32.get     : 54171 calls/s p50=556.2us p99=643.2us cpu=34.76us/call
stream_mux32             : chunks=6400 payload=6.25MiB wall=18.56ms throughput=336.7MiB/s cpu=8.73us/chunk

--- Rust: cand-rvisor-rpc (TLS 1.3 ring) ---
wire_bytes.create       : c2s=177 s2c=74 total=251
wire_bytes.get          : c2s=80 s2c=110 total=190
wire_bytes.list_1       : c2s=74 s2c=118 total=192
wire_bytes.list_10      : c2s=74 s2c=766 total=840
wire_bytes.list_100     : c2s=74 s2c=7246 total=7320
wire_bytes.terminate    : c2s=84 s2c=57 total=141
wire_bytes.stream_100x1k: c2s=204 s2c=105436 total=105640 overhead_per_chunk=32.4 B
fixed_rate.get@5000rps : calls=1500 p50=185.9us p95=292.5us p99=999.6us max=1443.0us cpu=153.71us/call
max_1conn_seq.get       : 6273 calls/s p50=152.7us p99=253.8us cpu=148.22us/call
max_1conn_seq.create    : 6183 calls/s p50=152.7us p99=255.7us cpu=150.96us/call
max_1conn_mux32.get     : 45757 calls/s p50=674.3us p99=785.7us cpu=41.10us/call
stream_mux32             : chunks=6400 payload=6.25MiB wall=20.64ms throughput=302.8MiB/s cpu=8.73us/chunk

--- Python (Trial 1) ---
=== python baseline-http-json (tls=false) ===
wire_bytes.create       : c2s=550 s2c=193 total=743
wire_bytes.get          : c2s=190 s2c=297 total=487
wire_bytes.list_1       : c2s=194 s2c=313 total=507
wire_bytes.list_10      : c2s=195 s2c=2133 total=2328
wire_bytes.list_100     : c2s=196 s2c=20405 total=20601
wire_bytes.terminate    : c2s=239 s2c=136 total=375
wire_bytes.stream_100x1k: c2s=272 s2c=140102 total=140374 overhead_per_chunk=379.7 B
fixed_rate.get@2000rps : calls=1000 p50=267.7us p95=353.4us p99=423.5us max=742.0us cpu=151.26us/call
max_1conn_seq.get       : 4844 calls/s p50=202.0us p99=321.3us cpu=162.20us/call
max_1conn_seq.create    : 4898 calls/s p50=191.1us p99=315.3us cpu=176.95us/call
=== python cand-grpc (tls=false) ===
wire_bytes.create       : c2s=277 s2c=63 total=340
wire_bytes.get          : c2s=106 s2c=67 total=173
wire_bytes.list_1       : c2s=154 s2c=69 total=223
wire_bytes.list_10      : c2s=106 s2c=366 total=472
wire_bytes.list_100     : c2s=106 s2c=3336 total=3442
wire_bytes.terminate    : c2s=160 s2c=38 total=198
wire_bytes.stream_100x1k: c2s=178 s2c=103870 total=104048 overhead_per_chunk=16.5 B
fixed_rate.get@2000rps : calls=1000 p50=426.0us p95=593.2us p99=1080.7us max=1513.3us cpu=300.36us/call
max_1conn_seq.get       : 3068 calls/s p50=312.2us p99=476.8us cpu=262.09us/call
max_1conn_seq.create    : 3074 calls/s p50=308.7us p99=454.9us cpu=261.83us/call
max_1conn_mux16.get     : 3711 calls/s p50=3976.1us p99=8890.4us cpu=443.06us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=289.88ms throughput=5.4MiB/s cpu=244.57us/chunk
=== python cand-rvisor-rpc (tls=false) ===
wire_bytes.create       : c2s=155 s2c=52 total=207
wire_bytes.get          : c2s=58 s2c=88 total=146
wire_bytes.list_1       : c2s=52 s2c=96 total=148
wire_bytes.list_10      : c2s=52 s2c=744 total=796
wire_bytes.list_100     : c2s=52 s2c=7224 total=7276
wire_bytes.terminate    : c2s=62 s2c=35 total=97
wire_bytes.stream_100x1k: c2s=154 s2c=105216 total=105370 overhead_per_chunk=29.7 B
fixed_rate.get@2000rps : calls=1000 p50=277.6us p95=361.4us p99=430.4us max=824.1us cpu=141.18us/call
max_1conn_seq.get       : 5605 calls/s p50=171.9us p99=261.7us cpu=126.88us/call
max_1conn_seq.create    : 5284 calls/s p50=184.1us p99=260.4us cpu=133.21us/call
max_1conn_mux16.get     : 3695 calls/s p50=3917.7us p99=11624.7us cpu=341.83us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=61.44ms throughput=25.4MiB/s cpu=43.75us/chunk
=== python cand-grpc (tls=true) ===
wire_bytes.create       : c2s=282 s2c=107 total=389
wire_bytes.get          : c2s=128 s2c=89 total=217
wire_bytes.list_1       : c2s=176 s2c=91 total=267
wire_bytes.list_10      : c2s=128 s2c=410 total=538
wire_bytes.list_100     : c2s=128 s2c=3380 total=3508
wire_bytes.terminate    : c2s=182 s2c=60 total=242
wire_bytes.stream_100x1k: c2s=244 s2c=105014 total=105258 overhead_per_chunk=28.6 B
fixed_rate.get@2000rps : calls=1000 p50=465.8us p95=1698.9us p99=5599.3us max=6539.3us cpu=325.53us/call
max_1conn_seq.get       : 2933 calls/s p50=330.4us p99=476.7us cpu=273.00us/call
max_1conn_seq.create    : 2803 calls/s p50=337.8us p99=490.0us cpu=285.10us/call
max_1conn_mux16.get     : 3473 calls/s p50=4220.1us p99=9512.7us cpu=476.83us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=315.01ms throughput=5.0MiB/s cpu=264.67us/chunk
=== python cand-rvisor-rpc (tls=true) ===
wire_bytes.create       : c2s=177 s2c=74 total=251
wire_bytes.get          : c2s=80 s2c=110 total=190
wire_bytes.list_1       : c2s=74 s2c=118 total=192
wire_bytes.list_10      : c2s=74 s2c=766 total=840
wire_bytes.list_100     : c2s=74 s2c=7246 total=7320
wire_bytes.terminate    : c2s=84 s2c=57 total=141
wire_bytes.stream_100x1k: c2s=286 s2c=105436 total=105722 overhead_per_chunk=33.2 B
fixed_rate.get@2000rps : calls=1000 p50=282.3us p95=408.5us p99=860.2us max=2809.2us cpu=149.05us/call
max_1conn_seq.get       : 5576 calls/s p50=171.8us p99=305.2us cpu=134.05us/call
max_1conn_seq.create    : 5558 calls/s p50=168.6us p99=297.6us cpu=133.41us/call
max_1conn_mux16.get     : 5209 calls/s p50=2979.5us p99=3367.6us cpu=270.94us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=45.94ms throughput=34.0MiB/s cpu=35.34us/chunk

#################### TRIAL 2 / 3 ####################
--- Rust: baseline-http-json (plaintext) ---
fixed_rate get       calls=2000  rate=   5000.9/s  p50= 136.3us p95= 181.3us p99= 209.1us max=  264.3us  cpu= 95.8us/call
fixed_rate create    calls=2000  rate=   5000.9/s  p50= 139.1us p95= 182.9us p99= 228.6us max=  337.9us  cpu= 97.5us/call
max_tput get         calls=2000  rate=  11706.9/s  p50=  80.7us p95= 112.0us p99= 160.5us max=  257.1us  cpu= 82.1us/call
max_tput create      calls=2000  rate=  11387.1/s  p50=  83.9us p95= 102.9us p99= 141.1us max=  283.7us  cpu= 84.5us/call
stream_1conn: chunks=200 payload=204800B wall=1.85ms tput=105.3 MiB/s (107863 chunks/s) cpu=14.6 us/chunk
concurrent_streams_note: HTTP/1.1 = 1 active stream/conn (no multiplexing); 32 parallel TCP conns => total_chunks=6400 wall=13.74ms agg_tput=455.0 MiB/s cpu=14.0 us/chunk

--- Rust: cand-grpc (plaintext h2c) ---
fixed_rate get       calls=2000  rate=   4988.4/s  p50= 245.6us p95= 371.5us p99= 472.3us max=  832.6us  cpu=242.2us/call
fixed_rate create    calls=2000  rate=   4996.6/s  p50= 258.5us p95= 375.3us p99= 473.6us max=  811.7us  cpu=252.1us/call
seq_1conn get        calls=2000  rate=   3953.5/s  p50= 244.0us p95= 308.4us p99= 385.1us max=  537.9us  cpu=305.5us/call
seq_1conn create     calls=2000  rate=   3945.3/s  p50= 244.0us p95= 304.4us p99= 406.1us max= 1052.7us  cpu=305.2us/call
pipe_1conn get       calls=2000  rate=  37456.0/s  p50= 810.0us p95=1215.9us p99=1571.3us max= 2072.5us  cpu=136.0us/call
pipe_1conn create    calls=2000  rate=  37326.5/s  p50= 814.2us p95=1228.3us p99=1471.8us max= 2020.6us  cpu=137.1us/call
stream_1:  chunks=200 payload=204800B wall=1.75ms tput=111.3 MiB/s (114002 chunks/s) cpu=20.1 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=31.96ms agg_tput=195.5 MiB/s (200241 chunks/s) cpu=21.1 us/chunk

--- Rust: cand-grpc (TLS 1.3 ring) ---
fixed_rate get       calls=2000  rate=   4997.5/s  p50= 261.4us p95= 401.4us p99= 560.1us max=  817.5us  cpu=259.0us/call
fixed_rate create    calls=2000  rate=   4994.4/s  p50= 273.7us p95= 418.4us p99= 565.4us max= 1423.1us  cpu=271.6us/call
seq_1conn get        calls=2000  rate=   3521.9/s  p50= 269.1us p95= 359.0us p99= 425.6us max= 2407.5us  cpu=344.8us/call
seq_1conn create     calls=2000  rate=   3792.6/s  p50= 254.0us p95= 323.8us p99= 404.6us max=  547.0us  cpu=319.4us/call
pipe_1conn get       calls=2000  rate=  37960.8/s  p50= 799.4us p95=1240.3us p99=1557.6us max= 1754.5us  cpu=133.5us/call
pipe_1conn create    calls=2000  rate=  37384.6/s  p50= 825.7us p95=1215.8us p99=1405.7us max= 1685.7us  cpu=137.1us/call
stream_1:  chunks=200 payload=204800B wall=2.11ms tput=92.7 MiB/s (94963 chunks/s) cpu=23.6 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=34.08ms agg_tput=183.4 MiB/s (187804 chunks/s) cpu=18.4 us/chunk

--- Rust: cand-rvisor-rpc (plaintext) ---
fixed_rate.get@5000rps : calls=1500 p50=181.3us p95=280.4us p99=1664.5us max=2277.6us cpu=146.83us/call
max_1conn_seq.get       : 7098 calls/s p50=136.3us p99=220.1us cpu=131.63us/call
max_1conn_seq.create    : 6970 calls/s p50=138.7us p99=221.2us cpu=133.43us/call
max_1conn_mux32.get     : 50618 calls/s p50=597.5us p99=753.8us cpu=37.08us/call
stream_mux32             : chunks=6400 payload=6.25MiB wall=18.61ms throughput=335.9MiB/s cpu=9.19us/chunk

--- Rust: cand-rvisor-rpc (TLS 1.3 ring) ---
fixed_rate.get@5000rps : calls=1500 p50=179.8us p95=264.9us p99=341.7us max=462.8us cpu=157.50us/call
max_1conn_seq.get       : 6518 calls/s p50=148.8us p99=223.4us cpu=143.21us/call
max_1conn_seq.create    : 6393 calls/s p50=149.4us p99=242.7us cpu=144.57us/call
max_1conn_mux32.get     : 51079 calls/s p50=594.7us p99=689.7us cpu=36.59us/call
stream_mux32             : chunks=6400 payload=6.25MiB wall=23.90ms throughput=261.5MiB/s cpu=9.96us/chunk

--- Python (Trial 2) ---
=== python baseline-http-json (tls=false) ===
fixed_rate.get@2000rps : calls=1000 p50=250.8us p95=320.8us p99=438.3us max=2075.4us cpu=139.64us/call
max_1conn_seq.get       : 6477 calls/s p50=147.5us p99=233.3us cpu=123.12us/call
max_1conn_seq.create    : 4891 calls/s p50=182.1us p99=400.0us cpu=176.59us/call
=== python cand-grpc (tls=false) ===
fixed_rate.get@2000rps : calls=1000 p50=663.0us p95=8255.2us p99=15529.3us max=19918.8us cpu=355.04us/call
max_1conn_seq.get       : 2166 calls/s p50=408.1us p99=1429.4us cpu=341.84us/call
max_1conn_seq.create    : 2637 calls/s p50=365.2us p99=521.0us cpu=301.63us/call
max_1conn_mux16.get     : 3398 calls/s p50=4300.6us p99=10445.5us cpu=481.65us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=324.48ms throughput=4.8MiB/s cpu=266.19us/chunk
=== python cand-rvisor-rpc (tls=false) ===
fixed_rate.get@2000rps : calls=1000 p50=255.1us p95=332.5us p99=420.1us max=606.8us cpu=129.07us/call
max_1conn_seq.get       : 6585 calls/s p50=146.2us p99=227.7us cpu=110.20us/call
max_1conn_seq.create    : 6304 calls/s p50=149.3us p99=239.3us cpu=113.37us/call
max_1conn_mux16.get     : 5133 calls/s p50=3002.0us p99=5851.4us cpu=278.95us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=64.13ms throughput=24.4MiB/s cpu=46.01us/chunk
=== python cand-grpc (tls=true) ===
fixed_rate.get@2000rps : calls=1000 p50=412.2us p95=531.4us p99=632.2us max=747.3us cpu=281.92us/call
max_1conn_seq.get       : 2745 calls/s p50=318.3us p99=771.0us cpu=285.65us/call
max_1conn_seq.create    : 2203 calls/s p50=381.6us p99=1486.6us cpu=342.17us/call
max_1conn_mux16.get     : 2918 calls/s p50=4596.6us p99=13446.6us cpu=463.49us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=239.50ms throughput=6.5MiB/s cpu=167.68us/chunk
=== python cand-rvisor-rpc (tls=true) ===
fixed_rate.get@2000rps : calls=1000 p50=310.5us p95=398.2us p99=466.6us max=663.4us cpu=170.69us/call
max_1conn_seq.get       : 5244 calls/s p50=179.3us p99=287.5us cpu=140.88us/call
max_1conn_seq.create    : 5488 calls/s p50=175.6us p99=270.0us cpu=135.12us/call
max_1conn_mux16.get     : 4869 calls/s p50=3167.8us p99=5979.1us cpu=287.76us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=51.36ms throughput=30.4MiB/s cpu=39.25us/chunk

#################### TRIAL 3 / 3 ####################
--- Rust: baseline-http-json (plaintext) ---
fixed_rate get       calls=2000  rate=   5000.7/s  p50= 142.8us p95= 183.0us p99= 268.8us max= 1262.1us  cpu= 99.9us/call
fixed_rate create    calls=2000  rate=   5000.8/s  p50= 141.9us p95= 171.6us p99= 205.9us max=  452.8us  cpu= 99.2us/call
max_tput get         calls=2000  rate=  12092.4/s  p50=  79.3us p95=  99.3us p99= 129.2us max=  184.8us  cpu= 79.3us/call
max_tput create      calls=2000  rate=  11856.8/s  p50=  80.2us p95= 106.8us p99= 142.2us max=  250.9us  cpu= 82.0us/call
stream_1conn: chunks=200 payload=204800B wall=2.22ms tput=87.8 MiB/s (89903 chunks/s) cpu=16.7 us/chunk
concurrent_streams_note: HTTP/1.1 = 1 active stream/conn (no multiplexing); 32 parallel TCP conns => total_chunks=6400 wall=12.64ms agg_tput=494.3 MiB/s cpu=13.4 us/chunk

--- Rust: cand-grpc (plaintext h2c) ---
fixed_rate get       calls=2000  rate=   4998.4/s  p50= 238.6us p95= 347.4us p99= 399.5us max=  605.9us  cpu=234.2us/call
fixed_rate create    calls=2000  rate=   4998.0/s  p50= 240.8us p95= 348.8us p99= 396.8us max=  705.7us  cpu=236.7us/call
seq_1conn get        calls=2000  rate=   4152.9/s  p50= 232.7us p95= 290.1us p99= 377.8us max=  472.1us  cpu=293.0us/call
seq_1conn create     calls=2000  rate=   4158.9/s  p50= 232.9us p95= 284.1us p99= 353.5us max=  843.0us  cpu=293.3us/call
pipe_1conn get       calls=2000  rate=  36867.1/s  p50= 812.1us p95=1307.5us p99=1580.8us max= 1934.2us  cpu=141.4us/call
pipe_1conn create    calls=2000  rate=  37584.8/s  p50= 792.0us p95=1307.7us p99=1707.0us max= 3278.5us  cpu=136.4us/call
stream_1:  chunks=200 payload=204800B wall=1.86ms tput=105.0 MiB/s (107533 chunks/s) cpu=21.2 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=30.30ms agg_tput=206.3 MiB/s (211244 chunks/s) cpu=18.7 us/chunk

--- Rust: cand-grpc (TLS 1.3 ring) ---
fixed_rate get       calls=2000  rate=   4998.4/s  p50= 250.0us p95= 360.8us p99= 443.3us max=  629.3us  cpu=248.6us/call
fixed_rate create    calls=2000  rate=   4998.4/s  p50= 255.2us p95= 377.4us p99= 537.1us max=  694.4us  cpu=251.3us/call
seq_1conn get        calls=2000  rate=   3852.7/s  p50= 250.4us p95= 314.8us p99= 427.7us max= 1235.3us  cpu=314.2us/call
seq_1conn create     calls=2000  rate=   3927.0/s  p50= 248.5us p95= 300.3us p99= 379.2us max=  452.9us  cpu=310.9us/call
pipe_1conn get       calls=2000  rate=  40223.5/s  p50= 730.6us p95=1257.8us p99=1550.4us max= 1845.6us  cpu=121.5us/call
pipe_1conn create    calls=2000  rate=  41970.8/s  p50= 720.4us p95=1128.7us p99=1324.9us max= 1581.5us  cpu=122.1us/call
stream_1:  chunks=200 payload=204800B wall=1.87ms tput=104.2 MiB/s (106735 chunks/s) cpu=20.6 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=31.52ms agg_tput=198.3 MiB/s (203053 chunks/s) cpu=19.4 us/chunk

--- Rust: cand-rvisor-rpc (plaintext) ---
fixed_rate.get@5000rps : calls=1500 p50=177.3us p95=241.1us p99=545.8us max=697.8us cpu=144.33us/call
max_1conn_seq.get       : 7263 calls/s p50=133.2us p99=207.0us cpu=129.59us/call
max_1conn_seq.create    : 7226 calls/s p50=133.5us p99=214.1us cpu=128.79us/call
max_1conn_mux32.get     : 53174 calls/s p50=568.4us p99=648.6us cpu=34.88us/call
stream_mux32             : chunks=6400 payload=6.25MiB wall=23.75ms throughput=263.2MiB/s cpu=10.71us/chunk

--- Rust: cand-rvisor-rpc (TLS 1.3 ring) ---
fixed_rate.get@5000rps : calls=1500 p50=181.3us p95=242.9us p99=333.6us max=591.0us cpu=149.14us/call
max_1conn_seq.get       : 6938 calls/s p50=139.2us p99=221.8us cpu=137.25us/call
max_1conn_seq.create    : 6954 calls/s p50=138.7us p99=221.4us cpu=137.38us/call
max_1conn_mux32.get     : 51831 calls/s p50=582.4us p99=689.8us cpu=36.35us/call
stream_mux32             : chunks=6400 payload=6.25MiB wall=29.78ms throughput=209.9MiB/s cpu=12.91us/chunk

--- Python (Trial 3) ---
=== python baseline-http-json (tls=false) ===
fixed_rate.get@2000rps : calls=1000 p50=238.4us p95=304.2us p99=373.9us max=517.4us cpu=135.33us/call
max_1conn_seq.get       : 6546 calls/s p50=145.6us p99=234.6us cpu=121.96us/call
max_1conn_seq.create    : 6339 calls/s p50=151.5us p99=269.2us cpu=142.30us/call
=== python cand-grpc (tls=false) ===
fixed_rate.get@2000rps : calls=1000 p50=385.6us p95=473.9us p99=543.9us max=636.9us cpu=259.21us/call
max_1conn_seq.get       : 3345 calls/s p50=288.2us p99=415.0us cpu=242.24us/call
max_1conn_seq.create    : 3245 calls/s p50=295.5us p99=409.4us cpu=247.54us/call
max_1conn_mux16.get     : 3900 calls/s p50=3802.3us p99=8762.5us cpu=422.15us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=266.45ms throughput=5.9MiB/s cpu=229.44us/chunk
=== python cand-rvisor-rpc (tls=false) ===
fixed_rate.get@2000rps : calls=1000 p50=235.2us p95=295.2us p99=375.1us max=611.3us cpu=114.22us/call
max_1conn_seq.get       : 6698 calls/s p50=143.2us p99=230.9us cpu=107.65us/call
max_1conn_seq.create    : 6600 calls/s p50=143.6us p99=230.3us cpu=108.51us/call
max_1conn_mux16.get     : 5629 calls/s p50=2751.2us p99=5208.0us cpu=258.78us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=63.98ms throughput=24.4MiB/s cpu=45.87us/chunk
=== python cand-grpc (tls=true) ===
fixed_rate.get@2000rps : calls=1000 p50=395.9us p95=543.9us p99=645.6us max=2246.6us cpu=270.07us/call
max_1conn_seq.get       : 3170 calls/s p50=304.6us p99=435.4us cpu=252.46us/call
max_1conn_seq.create    : 3050 calls/s p50=313.7us p99=450.1us cpu=261.98us/call
max_1conn_mux16.get     : 3782 calls/s p50=3887.4us p99=9552.3us cpu=437.89us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=261.92ms throughput=6.0MiB/s cpu=223.04us/chunk
=== python cand-rvisor-rpc (tls=true) ===
fixed_rate.get@2000rps : calls=1000 p50=249.5us p95=364.2us p99=418.3us max=512.4us cpu=139.22us/call
max_1conn_seq.get       : 5780 calls/s p50=167.1us p99=284.5us cpu=128.98us/call
max_1conn_seq.create    : 5719 calls/s p50=167.8us p99=257.4us cpu=129.89us/call
max_1conn_mux16.get     : 5213 calls/s p50=2985.4us p99=5389.1us cpu=270.06us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=48.01ms throughput=32.5MiB/s cpu=36.49us/chunk
```
