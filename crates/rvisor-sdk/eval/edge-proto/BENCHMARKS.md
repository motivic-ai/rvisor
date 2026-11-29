# Edge Protocol Evaluation: HTTP/1.1+JSON vs gRPC vs `rvisor-rpc` (`RVRP`)

Evaluation for Issue #98 (`[to:devex] The SDK edge leaves JSON: benchmark gRPC against our own binary frames; JSON moves to /v1/frontend`).

## Decision

**Recommendation: Adopt `rvisor-rpc` (`RVRP`) — multiplexed binary frames with single-source zero-dep Rust + Python codegen — for the rvisor SDK edge protocol, while moving HTTP/1.1+JSON to `/v1/frontend`.**

Why this is settled by the numbers below (all measured back-to-back on the same host at commit `4f86aa3`, after **both** candidates passed the exact same 11-property conformance suite in both Rust and Python, with identical `MockBackend`, identical `CreateSandboxRequest` payloads, identical 200+200 warmup, and identical 2,000-call open-loop fixed-rate and 32-way multiplexed harnesses):

1. **Rust CPU & throughput (1 multiplexed connection, 32 concurrent callers/streams):**
   - `cand-rvisor-rpc` achieves **52.6–53.2k `Get`/s** plaintext (**50.8–52.6k `Get`/s** TLS 1.3) at **34.1–34.6 us/call** plaintext (**35.0–36.2 us/call** TLS 1.3), vs `cand-grpc` at **34.3–41.2k `Get`/s** (**41.4–42.7k `Get`/s** TLS 1.3) and **123.7–154.5 us/call** (**117.5–120.1 us/call** TLS 1.3) — **3.3–4.5x less CPU per RPC** and **1.2–1.5x higher throughput** (and matching ratios on `Create`: **33.7–36.1 us/call** vs **115.7–150.9 us/call**).
   - Single-call sequential `Get` latency is **1.7–1.8x lower** (`133.8–135.0 us` vs `233.5–242.6 us` plaintext; `142.0–143.1 us` vs `247.1–248.4 us` TLS 1.3).
   - Open-loop fixed-rate `Get` @ 5,000 calls/s uses **1.36–1.43x less CPU** (`167.1–172.0 us/call` vs `233.8–239.2 us/call` plain; `176.5–179.2 us/call` vs `244.4–248.1 us/call` TLS 1.3) with tighter `p99` (`321.2–354.4 us` vs `412.1–471.9 us` plain; `368.1–416.1 us` vs `436.9–443.5 us` TLS 1.3).
   - 32 concurrent streams on 1 connection reach **287.8–344.8 MiB/s** plain (**202.4–308.5 MiB/s** TLS 1.3) at **8.1–12.2 us/chunk**, vs `cand-grpc` at **191.0–219.5 MiB/s** plain (**186.7–192.2 MiB/s** TLS 1.3) at **17.7–20.4 us/chunk** (**1.6–2.5x less CPU**).
2. **Python SDK (primary Modal-style user surface):**
   - `cand-rvisor-rpc` runs on **pure Python 3.12 stdlib (`0.00 MiB` wheel footprint, zero native extensions)** vs `cand-grpc`'s **`20.40 MiB`** runtime wheel footprint (`grpcio 18.10 MiB` + `protobuf 2.31 MiB`, plus `7.83 MiB` `grpcio-tools` build-time).
   - Pure-stdlib `cand-rvisor-rpc` beats C-extension `grpcio` on **every** Python runtime metric: **1.8–2.0x lower sequential `Get` latency** (`143.1–145.5 us` vs `290.9–297.4 us` plain; `168.5–169.9 us` vs `302.3–312.5 us` TLS 1.3), **1.5–1.6x lower muxed CPU** (`258.6–271.5 us/call` vs `403.8–425.7 us/call`), and **4.0–6.1x faster / 4.7–6.9x lower CPU concurrent streaming** (`24.2–25.4 MiB/s` plain and `34.8–35.9 MiB/s` TLS at `33.1–46.4 us/chunk` vs `5.8–6.1 MiB/s` at `218.1–229.5 us/chunk`).
3. **Workspace build, dependency, and `unsafe`/proc-macro cost (Rule 4):**
   - `cand-rvisor-rpc`: **30** transitive external crates, **0 proc-macros**, **11.992 s** clean `--release` compile, **2.26 MiB** stripped binary, zero external system tools (`rvrpc-codegen` is a 0-dep Rust binary).
   - `cand-grpc`: **113** transitive external crates, **6 proc-macros** (`async-trait`, `pin-project-internal`, `prost-derive`, `serde_derive`, `tokio-macros`, `tracing-attributes`), **23.438 s** clean `--release` compile, **4.52 MiB** stripped binary, requires system `protoc`.
4. **Honest trade-offs where `cand-grpc` wins (and what adopting `RVRP` commits us to):**
   - **List payload wire size:** Proto3 varint encoding + zero-field elision makes `ListSandboxes(100)` **2.1x smaller** on gRPC (`3,433 B` plain / `3,521 B` TLS) than fixed-width LE `RVRP` (`7,276 B` plain / `7,320 B` TLS), and plaintext streaming framing overhead is `16.1–16.2 B/chunk` vs `29.5–29.7 B/chunk` (narrowing under TLS 1.3 to `28.2–28.9 B` vs `32.2–32.4 B`). Both crush HTTP/JSON (`20,540 B` for `List(100)`, `+379.4 B/chunk` streaming). If list compactness matters later, optional varints or a compact list encoding can be added in `rvrpc-codegen` without changing the framing layer.
   - **Transport implementation & maintenance cost:** Building `RVRP` to the full 11-property gRPC bar required **3,262 lines** of transport/flow-control code (`cand-rvisor-rpc/src/wire.rs` 1,631 + `cand-rvisor-rpc/src/server.rs` 1,074 + `python/rvrpc_client.py` 557), plus **887 lines** for the zero-dep dual-target schema compiler (`rvrpc-codegen/src/main.rs`) = **4,149 lines total**. During this evaluation, we hit and fixed two real custom-transport bugs — a `rustls` partial-drain stall under 32-stream TLS load (`025c418`) and a Python `_reader` thread FD-reuse race on rapid TLS reconnect (`4f86aa3`). Conversely, `tonic` also required manual `grpc-timeout` header parsing inside streaming handlers to pass deadline conformance (Property 03).
   - **Third-party ecosystem & L7 proxies:** `RVRP` runs over raw TCP/TLS 1.3 (compatible with TCP/SNI passthrough proxies such as `rvisor-infra-edge`, HAProxy TCP mode, and AWS NLB), NOT HTTP/2 L7 gRPC routers (`grpcurl`, Envoy gRPC-JSON transcoding), and any third language SDK beyond Rust and Python requires a ~550-line client implementation + codegen backend. If third-party HTTP/2 L7 routing or Go/TypeScript/Java SDKs become a hard requirement, `cand-grpc` provides the exact measured cost of switching.

---

## Run Metadata

- **Exact command:** `cd crates/rvisor-sdk/eval/edge-proto && ./run.sh` (3 back-to-back trials, `TRIALS=3`, `RUST_CALLS=2000`, `RUST_FIXED_RATE=5000`, `RUST_STREAM_CHUNKS=200`, `RUST_CONCURRENT=32`, `PY_CALLS=1000`, `PY_FIXED_RATE=2000`, `PY_STREAM_CHUNKS=100`, `PY_CONCURRENT=16`)
- **Commit measured:** `4f86aa374dfd384f9bc3e6275d7ba9aef0db5a6b` (`4f86aa3`)
- **Date (UTC):** `2026-11-29T09:05:55Z`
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
| 04 | Far-end cancellation (Rust asserts server `backend.cancelled_count() > 0`; Python asserts client `cancel()` + subsequent RPC health on same conn) | PASS | PASS | PASS | PASS |
| 05 | Explicit `END_STREAM` / trailers truncation detection (abrupt mid-stream TCP cut via `TruncatingTcpProxy` -> error, never clean EOF) | PASS | PASS | PASS | PASS |
| 06 | Bidirectional stream client half-close (`close_send`) before reading response stream | PASS | PASS | PASS | PASS |
| 07 | Keepalive liveness (HTTP/2 periodic keepalive pings on `cand-grpc`; explicit `PING`/`PONG` RTT on `cand-rvisor-rpc`) | PASS | PASS | PASS | PASS |
| 08 | Graceful `GOAWAY` drain (in-flight open stream finishes cleanly; new streams & new TCP connections rejected) | PASS | PASS | PASS | PASS |
| 09 | Hard `max_message_bytes` cap (oversized 16 KiB payload sent over TCP to server, rejected cleanly; connection remains healthy for subsequent RPCs) | PASS | PASS | PASS | PASS |
| 10 | Per-call bearer auth + custom metadata over TLS 1.3 (valid succeeds; missing/wrong -> `Unauthenticated`) | PASS | PASS | PASS | PASS |
| 11 | Wire version check (`v1`/`v2` accepted, `v99` rejected on `RVRP`; `/rvisor.edge.v99.EdgeService/GetSandbox` -> `Unimplemented` on `gRPC`) + forward-compat unknown trailing field skip | PASS | PASS | PASS | PASS |

---

## 2. Build, Dependency, Proc-Macro, Binary Size & Python Wheel Audit

| Metric | `baseline-http-json` | `cand-grpc` | `cand-rvisor-rpc` |
|---|---:|---:|---:|
| Clean `--release` compile (offline, cached registry) | `2.979 s` | `23.438 s` | `11.992 s` |
| Transitive external crates | `1` | `113` | `30` |
| Proc-macro crates | `0` | `6` (`async-trait`, `pin-project-internal`, `prost-derive`, `serde_derive`, `tokio-macros`, `tracing-attributes`) | `0` |
| Unstripped release binary | `0.72 MiB` | `5.72 MiB` | `2.70 MiB` |
| Stripped release binary | `0.57 MiB` | `4.52 MiB` | `2.26 MiB` |
| Python runtime wheel footprint | `0.00 MiB` (stdlib) | `20.40 MiB` (`grpc 18.10` + `protobuf 2.31`; `+7.83 MiB` `grpc_tools` build-only) | `0.00 MiB` (stdlib) |

---

## 3. Exact Wire Bytes (via `WireByteProxy`, post-warmup)

*(Note: Rust arms use `name="bench-sb"` (8 B) and `wait_ready=false`; Python arms use `name="eval-sandbox"` (12 B) and `wait_ready=true`, explaining the 4 B difference on `RVRP CreateSandbox` between Rust `203 B`/`247 B` and Python `207 B`/`251 B`.)*

| Operation | `baseline-http-json` (Rust / Py) | `cand-grpc` plain (Rust / Py) | `cand-grpc` TLS 1.3 (Rust / Py) | `cand-rvisor-rpc` plain (Rust / Py) | `cand-rvisor-rpc` TLS 1.3 (Rust / Py) |
|---|---:|---:|---:|---:|---:|
| `CreateSandbox` | `702 B` / `751 B` | `247 B` / `340 B` | `313 B` / `428 B` | `203 B` / `207 B` | `247 B` / `251 B` |
| `GetSandbox` | `426 B` / `487 B` | `162–185 B` / `173 B` | `228 B` / `217 B` | `146 B` / `146 B` | `190 B` / `190 B` |
| `ListSandboxes(1)` | `446 B` / `507 B` | `166 B` / `223 B` | `232 B` / `267 B` | `148 B` / `148 B` | `192 B` / `192 B` |
| `ListSandboxes(10)` | `2,267 B` / `2,328 B` | `463 B` / `472 B` | `551 B` / `538 B` | `796 B` / `796 B` | `840 B` / `840 B` |
| `ListSandboxes(100)` | `20,540 B` / `20,601 B` | `3,433 B` / `3,442 B` | `3,521 B` / `3,508 B` | `7,276 B` / `7,276 B` | `7,320 B` / `7,320 B` |
| `TerminateSandbox` | `345 B` / `375 B` | `140 B` / `198 B` | `206 B` / `242 B` | `97 B` / `97 B` | `141 B` / `141 B` |
| `StreamExec(100x1 KiB)` total | `140,340 B` / `140,374 B` | `104,005–104,018 B` / `104,057 B` | `105,224–105,294 B` / `105,258 B` | `105,354–105,370 B` / `105,370 B` | `105,618–105,640 B` / `105,744–105,788 B` |
| `StreamExec` overhead / 1 KiB chunk | `+379.4 B` / `+379.7 B` | `+16.1–16.2 B` / `+16.6 B` | `+28.2–28.9 B` / `+28.6 B` | `+29.5–29.7 B` / `+29.7 B` | `+32.2–32.4 B` / `+33.4–33.9 B` |

---

## 4. Rust Client + Server Performance (3-Trial Min–Max Spread, n=2,000 Calls)

*Methodology notes: Rust `CPU/call` is **client + server combined** (in-process `CLOCK_PROCESS_CPUTIME_ID`), and `fixed_rate` includes the final 40 us `yield_now()` spin in `FixedRatePacer`/`pace_until_blocking`. `baseline-http-json` fixed-rate is closed-loop sequential (HTTP/1.1 cannot multiplex); both `cand-grpc` and `cand-rvisor-rpc` run identical 2,000-call **open-loop** fixed-rate pacing. `cand-rvisor-rpc` dispatches unary calls inline on its connection `mio` I/O thread; in production `rvisor-infra-api` (where unary handlers perform Raft/storage I/O), unary handlers would offload to a worker/async pool to avoid blocking sibling streams.*

| Metric | `baseline-http-json` (plain) | `cand-grpc` (plain) | `cand-grpc` (TLS 1.3) | `cand-rvisor-rpc` (plain) | `cand-rvisor-rpc` (TLS 1.3) |
|---|---:|---:|---:|---:|---:|
| Fixed-rate `Get` @ 5k/s `p50` | `135.2–138.7 us` | `237.2–244.8 us` | `247.8–252.7 us` | `226.3–228.2 us` | `233.4–238.3 us` |
| Fixed-rate `Get` @ 5k/s `p99` | `222.3–464.5 us` | `412.1–471.9 us` | `436.9–443.5 us` | `321.2–354.4 us` | `368.1–416.1 us` |
| Fixed-rate `Get` @ 5k/s `CPU/call` | `95.1–96.6 us` | `233.8–239.2 us` | `244.4–248.1 us` | `167.1–172.0 us` | `176.5–179.2 us` |
| Fixed-rate `Create` @ 5k/s `p50` | `138.0–139.0 us` | `243.3–251.3 us` | `251.4–258.4 us` | `219.0–228.3 us` | `234.8–240.9 us` |
| Fixed-rate `Create` @ 5k/s `CPU/call` | `96.7–98.5 us` | `235.5–243.4 us` | `247.8–252.8 us` | `163.7–172.5 us` | `178.7–181.0 us` |
| Max 1-conn seq `Get` tput | `11,785–12,060 /s` | `4,001–4,160 /s` | `3,921–3,937 /s` | `7,157–7,216 /s` | `6,727–6,769 /s` |
| Max 1-conn seq `Get` `p50` | `79.3–81.9 us` | `233.5–242.6 us` | `247.1–248.4 us` | `133.8–135.0 us` | `142.0–143.1 us` |
| Max 1-conn seq `Create` tput | `11,307–11,629 /s` | `4,031–4,142 /s` | `3,865–3,939 /s` | `7,075–7,164 /s` | `6,781–6,968 /s` |
| **Max 1-conn mux 32x `Get` tput** | N/A (no mux) | `34,310–41,180 /s` | `41,448–42,688 /s` | **`52,558–53,226 /s`** | **`50,760–52,619 /s`** |
| **Max 1-conn mux 32x `Get` `p50`** | N/A | `721.2–889.4 us` | `701.5–731.4 us` | **`567.4–572.6 us`** | **`574.7–592.9 us`** |
| **Max 1-conn mux 32x `Get` `CPU/call`** | N/A | `123.7–154.5 us` | `117.5–120.1 us` | **`34.1–34.6 us`** | **`35.0–36.2 us`** |
| **Max 1-conn mux 32x `Create` tput** | N/A | `34,639–42,220 /s` | `41,995–43,797 /s` | **`50,544–53,835 /s`** | **`48,463–50,504 /s`** |
| **Max 1-conn mux 32x `Create` `CPU/call`** | N/A | `121.2–150.9 us` | `115.7–121.2 us` | **`33.7–35.0 us`** | **`35.4–36.1 us`** |
| Stream 1x (1 conn) tput (`CPU/chunk`) | `82.5–111.1 MiB/s` (`14.2–17.8 us`) | `98.6–119.7 MiB/s` (`18.7–22.3 us`) | `99.9–106.9 MiB/s` (`19.7–22.5 us`) | **`143.3–147.7 MiB/s`** (`9.0–10.2 us`) | **`126.1–144.2 MiB/s`** (`10.5–11.8 us`) |
| **Stream 32x (1 conn) agg tput** | N/A (`32 TCP conns: 458–484 MiB/s`) | `191.0–219.5 MiB/s` | `186.7–192.2 MiB/s` | **`287.8–344.8 MiB/s`** | **`202.4–308.5 MiB/s`** |
| **Stream 32x (1 conn) `CPU/chunk`** | N/A | `17.7–20.4 us` | `19.3–19.9 us` | **`8.1–10.0 us`** | **`9.2–12.2 us`** |

---

## 5. Python Client -> Rust Server Performance (3-Trial Min–Max Spread, n=1,000 Calls)

*Methodology note: Python `CPU/call` is **Python client process CPU only** (`time.process_time_ns()`), excluding pacer sleep; the Rust server runs in a separate child process.*

| Metric | `baseline-http-json` (plain) | `cand-grpc` (`grpcio`, plain) | `cand-grpc` (`grpcio`, TLS 1.3) | `cand-rvisor-rpc` (stdlib, plain) | `cand-rvisor-rpc` (stdlib, TLS 1.3) |
|---|---:|---:|---:|---:|---:|
| Fixed-rate `Get` @ 2k/s `p50` | `236.0–240.2 us` | `385.0–391.6 us` | `396.8–406.4 us` | `228.9–239.6 us` | `253.2–259.3 us` |
| Fixed-rate `Get` @ 2k/s `CPU/call` | `130.5–138.6 us` | `258.8–266.3 us` | `268.5–269.5 us` | **`111.1–122.2 us`** | **`132.7–142.6 us`** |
| Max 1-conn seq `Get` tput | `6,518–6,731 /s` | `3,202–3,311 /s` | `3,095–3,182 /s` | **`6,607–6,758 /s`** | **`5,677–5,703 /s`** |
| Max 1-conn seq `Get` `p50` | `141.2–147.3 us` | `290.9–297.4 us` | `302.3–312.5 us` | **`143.1–145.5 us`** | **`168.5–169.9 us`** |
| Max 1-conn seq `Create` tput | `6,069–6,324 /s` | `3,209–3,274 /s` | `3,110–3,182 /s` | **`6,449–6,574 /s`** | **`5,581–5,773 /s`** |
| **Max 1-conn mux 16x `Get` tput** | N/A | `3,997–4,077 /s` | `3,892–3,983 /s` | **`5,430–5,652 /s`** | **`5,217–5,227 /s`** |
| **Max 1-conn mux 16x `Get` `CPU/call`** | N/A | `403.8–412.0 us` | `417.3–425.7 us` | **`258.6–264.8 us`** | **`268.1–271.5 us`** |
| **Stream 16x (1 conn) agg tput** | N/A | `5.8–6.1 MiB/s` | `5.9–6.1 MiB/s` | **`24.2–25.4 MiB/s`** | **`34.8–35.9 MiB/s`** |
| **Stream 16x (1 conn) `CPU/chunk`** | N/A | `218.1–225.9 us` | `221.8–229.5 us` | **`43.9–46.4 us`** | **`33.1–34.3 us`** |

---

## 6. Generated SDK Code Ergonomics Comparison

Both candidates generate typed Rust + Python stubs from a single schema file (`proto/rvisor_edge.proto` vs `schema/rvisor_edge.toml`):

- **Rust call site:**
  - `cand-grpc`: async `tonic` client requiring a Tokio runtime + `Request::new(...)` + metadata insertion (`client.create(CreateSandboxRequest { ... }).await?`).
  - `cand-rvisor-rpc`: synchronous thread-safe client (`client.create_sandbox(&CreateSandboxRequest { ... }, &CallOptions::with_auth(token))?`), zero async runtime required in CLI or SDK callers (and easily wrapped in `spawn_blocking` or async later if needed).
- **Python call site:**
  - `cand-grpc`: `stub.CreateSandbox(pb.CreateSandboxRequest(...), metadata=[("authorization", ...)])`, requires `grpcio` + `protobuf` wheels (`20.40 MiB`) and `grpc_tools.protoc` at codegen time; generated `rvisor_edge_pb2.py` (`6,002 B` = `5.86 KiB`) + `rvisor_edge_pb2_grpc.py` (`10,569 B` = `10.32 KiB`).
  - `cand-rvisor-rpc`: `client.create_sandbox(rvrpc_pb.CreateSandboxRequest(...))`, pure Python stdlib dataclasses + `IntEnum` (`0.00 MiB` runtime deps); generated `rvisor_edge_rvrpc.py` (`18,601 B` = `18.17 KiB`, human-readable with full type annotations).

---

## 7. Not Measured / Not Verified Here

- **Real WAN / cross-host RTT & packet loss:** All measurements ran on loopback (`127.0.0.1`) under WSL2 Linux 6.18.58. Real WAN latency dominates single-call RTT, though wire-byte reduction, connection multiplexing, and per-call CPU savings still hold proportionally.
- **macOS (`arm64`) and bare-metal Linux (`arm64` / `x86_64`):** Clean build times and throughput were measured only on x86_64 WSL2 Linux 6.18.58. Note that GitHub Actions CI (`.github/workflows/ci.yml`) checks the root workspace (`crates/*`) on `Linux (x86_64)` and `Linux (arm64)`; the standalone `crates/rvisor-sdk/eval/edge-proto` workspace is checked and executed locally via `./run.sh` (which uses Linux `date +%s%N`, `lscpu`, and `nproc`).
- **`asyncio` Python gRPC (`grpc.aio`) vs synchronous `grpcio`:** We measured synchronous `grpcio` with `ThreadPoolExecutor` because the current rvisor Python SDK (`python/src/rvisor/`) is synchronous (Modal-style). `grpc.aio` could reduce Python per-chunk GIL overhead on streaming, at the cost of requiring an async event loop in user scripts and still shipping the `20.40 MiB` native wheel.
- **Multi-connection server fan-in (1,000+ simultaneous client connections):** This benchmark measures 1 connection with up to 32 concurrent streams/callers; high-connection-count server scaling (1,000+ idle/active TLS connections with epoll worker pools vs Tokio tasks) will be measured when wiring the chosen protocol into `rvisor-infra-api`.
- **Background keepalive timer on `cand-rvisor-rpc`:** Property 07 exercises explicit `conn.ping()` on `cand-rvisor-rpc` vs automatic periodic HTTP/2 keepalive pings on `cand-grpc`; a production `RVRP` client/server will add a periodic idle `PING` timer on top of the existing `FRAME_PING`/`FLAG_ACK` handling.

---

## 8. Complete Verbatim Raw Output (`./run.sh` at `4f86aa3`)

```text
================================================================================
0. Environment & Toolchain
================================================================================
Date (UTC): 2026-11-29T09:05:55Z
Git commit: 4f86aa374dfd384f9bc3e6275d7ba9aef0db5a6b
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
  baseline-http-json   clean --release compile: 2.979 s
  cand-rvisor-rpc      clean --release compile: 11.992 s
  cand-grpc            clean --release compile: 23.438 s
baseline-http-json   | ext_crates=1    | proc_macros=0   | raw_bin=0.72 MiB | stripped_bin=0.57 MiB
cand-grpc            | ext_crates=113  | proc_macros=6   | raw_bin=5.72 MiB | stripped_bin=4.52 MiB
  proc-macro crates: async-trait, pin-project-internal, prost-derive, serde_derive, tokio-macros, tracing-attributes
cand-rvisor-rpc      | ext_crates=30   | proc_macros=0   | raw_bin=2.70 MiB | stripped_bin=2.26 MiB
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
=== baseline-http-json benchmark ===
config: calls=2000 fixed_rate=5000/s stream_chunks=200 chunk_bytes=1024

-- Wire Bytes (HTTP/1.1 keep-alive + JSON, exact TCP bytes via WireByteProxy) --
wire create                   c2s=509     s2c=193     total=702
wire get                      c2s=129     s2c=297     total=426
wire list(1)                  c2s=133     s2c=313     total=446
wire list(10)                 c2s=134     s2c=2133    total=2267
wire list(100)                c2s=135     s2c=20405   total=20540
wire terminate                c2s=209     s2c=136     total=345
wire stream_exec(100x1024B)   c2s=238     s2c=140102  total=140340
stream_exec overhead: payload=102400B wire=140340B overhead=37940B (379.4 B/chunk, +37.05%)

-- Fixed-Rate Latency & CPU (5000 calls/s, n=2000, 1 keep-alive conn) --
fixed_rate get       calls=2000  rate=   5000.6/s  p50= 135.2us p95= 172.7us p99= 222.3us max=  283.6us  cpu= 95.1us/call
fixed_rate create    calls=2000  rate=   5000.7/s  p50= 138.0us p95= 173.5us p99= 225.6us max=  453.7us  cpu= 97.7us/call

-- Max Throughput (1 keep-alive conn, sequential, n=2000) --
max_tput get         calls=2000  rate=  11785.3/s  p50=  81.2us p95= 103.7us p99= 133.1us max=  205.9us  cpu= 81.3us/call
max_tput create      calls=2000  rate=  11306.7/s  p50=  84.0us p95= 114.1us p99= 157.4us max=  259.3us  cpu= 85.0us/call

-- Streaming (stream_exec 200 x 1024B) --
stream_1conn: chunks=200 payload=204800B wall=1.76ms tput=111.1 MiB/s (113771 chunks/s) cpu=14.2 us/chunk
concurrent_streams_note: HTTP/1.1 = 1 active stream/conn (no multiplexing); 32 parallel TCP conns => total_chunks=6400 wall=13.37ms agg_tput=467.6 MiB/s cpu=12.4 us/chunk
--- Rust: cand-grpc (plaintext h2c) ---
=== cand-grpc benchmark (plaintext h2c) ===
config: tls=false calls=2000 fixed_rate=5000/s stream_chunks=200 chunk_bytes=1024 concurrent_streams=32

-- Wire Bytes (gRPC HTTP/2 + Protobuf [plaintext h2c], exact TCP bytes via WireByteProxy) --
wire create                   c2s=201     s2c=46      total=247
wire get                      c2s=95      s2c=67      total=162
wire list(1)                  c2s=97      s2c=69      total=166
wire list(10)                 c2s=97      s2c=366     total=463
wire list(100)                c2s=97      s2c=3336    total=3433
wire terminate                c2s=102     s2c=38      total=140
wire stream_exec(100x1024B)   c2s=126     s2c=103888  total=104014
stream_exec overhead: payload=102400B wire=104014B overhead=1614B (16.1 B/chunk, +1.58%)

-- Fixed-Rate Latency & CPU (5000 calls/s, n=2000, 1 HTTP/2 conn) --
fixed_rate get       calls=2000  rate=   4998.3/s  p50= 237.2us p95= 347.0us p99= 419.4us max=  636.8us  cpu=233.8us/call
fixed_rate create    calls=2000  rate=   4996.8/s  p50= 243.3us p95= 351.6us p99= 396.7us max=  607.6us  cpu=235.5us/call

-- Max Throughput (1 HTTP/2 conn, sequential, n=2000) --
seq_1conn get        calls=2000  rate=   4116.3/s  p50= 235.7us p95= 283.9us p99= 351.9us max=  431.4us  cpu=293.0us/call
seq_1conn create     calls=2000  rate=   4030.7/s  p50= 239.2us p95= 297.4us p99= 362.8us max=  533.5us  cpu=300.6us/call
-- Max Throughput (1 HTTP/2 conn, pipelined 32 concurrent calls, n=2000) --
pipe_1conn get       calls=2000  rate=  39135.7/s  p50= 769.1us p95=1244.8us p99=1453.2us max= 2155.2us  cpu=129.4us/call
pipe_1conn create    calls=2000  rate=  35759.3/s  p50= 831.5us p95=1305.4us p99=2624.4us max= 3340.1us  cpu=138.2us/call

-- Streaming (stream_exec 200 x 1024B on 1 HTTP/2 conn) --
stream_1:  chunks=200 payload=204800B wall=1.98ms tput=98.6 MiB/s (101005 chunks/s) cpu=22.3 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=32.73ms agg_tput=191.0 MiB/s (195551 chunks/s) cpu=20.4 us/chunk
--- Rust: cand-grpc (TLS 1.3 ring) ---
=== cand-grpc benchmark (TLS 1.3 (ring)) ===
config: tls=true calls=2000 fixed_rate=5000/s stream_chunks=200 chunk_bytes=1024 concurrent_streams=32

-- Wire Bytes (gRPC HTTP/2 + Protobuf [TLS 1.3 (ring)], exact TCP bytes via WireByteProxy) --
wire create                   c2s=245     s2c=68      total=313
wire get                      c2s=139     s2c=89      total=228
wire list(1)                  c2s=141     s2c=91      total=232
wire list(10)                 c2s=141     s2c=410     total=551
wire list(100)                c2s=141     s2c=3380    total=3521
wire terminate                c2s=146     s2c=60      total=206
wire stream_exec(100x1024B)   c2s=249     s2c=105045  total=105294
stream_exec overhead: payload=102400B wire=105294B overhead=2894B (28.9 B/chunk, +2.83%)

-- Fixed-Rate Latency & CPU (5000 calls/s, n=2000, 1 HTTP/2 conn) --
fixed_rate get       calls=2000  rate=   4997.9/s  p50= 252.7us p95= 364.4us p99= 436.9us max=  642.3us  cpu=248.1us/call
fixed_rate create    calls=2000  rate=   4998.0/s  p50= 258.4us p95= 381.6us p99= 518.6us max= 1607.5us  cpu=252.8us/call

-- Max Throughput (1 HTTP/2 conn, sequential, n=2000) --
seq_1conn get        calls=2000  rate=   3936.3/s  p50= 247.1us p95= 299.2us p99= 382.8us max= 1231.7us  cpu=307.2us/call
seq_1conn create     calls=2000  rate=   3935.2/s  p50= 248.4us p95= 296.2us p99= 385.6us max=  719.4us  cpu=308.0us/call
-- Max Throughput (1 HTTP/2 conn, pipelined 32 concurrent calls, n=2000) --
pipe_1conn get       calls=2000  rate=  41448.3/s  p50= 731.4us p95=1160.8us p99=1401.3us max= 1623.9us  cpu=117.5us/call
pipe_1conn create    calls=2000  rate=  43797.4/s  p50= 689.8us p95=1059.1us p99=1308.3us max= 1556.0us  cpu=115.7us/call

-- Streaming (stream_exec 200 x 1024B on 1 HTTP/2 conn) --
stream_1:  chunks=200 payload=204800B wall=1.83ms tput=106.9 MiB/s (109458 chunks/s) cpu=19.7 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=32.52ms agg_tput=192.2 MiB/s (196815 chunks/s) cpu=19.9 us/chunk
--- Rust: cand-rvisor-rpc (plaintext) ---
=== cand-rvisor-rpc (tls=false) ===
wire_bytes.create       : c2s=151 s2c=52 total=203
wire_bytes.get          : c2s=58 s2c=88 total=146
wire_bytes.list_1       : c2s=52 s2c=96 total=148
wire_bytes.list_10      : c2s=52 s2c=744 total=796
wire_bytes.list_100     : c2s=52 s2c=7224 total=7276
wire_bytes.terminate    : c2s=62 s2c=35 total=97
wire_bytes.stream_100x1k: c2s=138 s2c=105216 total=105354 overhead_per_chunk=29.5 B
fixed_rate.get@5000rps : calls=2000 rate=4986.6/s p50=226.3us p95=298.8us p99=351.0us max=1446.0us cpu=167.06us/call
fixed_rate.create@5000rps : calls=2000 rate=4981.7/s p50=228.3us p95=315.7us p99=428.0us max=2473.2us cpu=172.49us/call
max_1conn_seq.get       : calls=2000 7194 calls/s p50=133.8us p99=223.6us cpu=130.04us/call
max_1conn_seq.create    : calls=2000 7086 calls/s p50=134.8us p99=237.2us cpu=130.77us/call
max_1conn_mux32.get     : calls=2000 52558 calls/s p50=572.6us p99=677.8us cpu=34.30us/call
max_1conn_mux32.create  : calls=2000 50544 calls/s p50=581.9us p99=744.2us cpu=34.95us/call
stream_1                 : chunks=200 payload=0.20MiB wall=1.32ms throughput=147.7MiB/s cpu=10.21us/chunk
stream_mux32             : chunks=6400 payload=6.25MiB wall=21.72ms throughput=287.8MiB/s cpu=9.96us/chunk
--- Rust: cand-rvisor-rpc (TLS 1.3 ring) ---
=== cand-rvisor-rpc (tls=true) ===
wire_bytes.create       : c2s=173 s2c=74 total=247
wire_bytes.get          : c2s=80 s2c=110 total=190
wire_bytes.list_1       : c2s=74 s2c=118 total=192
wire_bytes.list_10      : c2s=74 s2c=766 total=840
wire_bytes.list_100     : c2s=74 s2c=7246 total=7320
wire_bytes.terminate    : c2s=84 s2c=57 total=141
wire_bytes.stream_100x1k: c2s=204 s2c=105414 total=105618 overhead_per_chunk=32.2 B
fixed_rate.get@5000rps : calls=2000 rate=4982.0/s p50=235.2us p95=314.3us p99=416.1us max=2000.1us cpu=176.86us/call
fixed_rate.create@5000rps : calls=2000 rate=4975.9/s p50=240.9us p95=304.5us p99=415.2us max=1312.8us cpu=180.98us/call
max_1conn_seq.get       : calls=2000 6727 calls/s p50=142.0us p99=239.6us cpu=137.80us/call
max_1conn_seq.create    : calls=2000 6781 calls/s p50=141.8us p99=242.2us cpu=138.08us/call
max_1conn_mux32.get     : calls=2000 52619 calls/s p50=574.7us p99=710.9us cpu=34.97us/call
max_1conn_mux32.create  : calls=2000 50146 calls/s p50=593.2us p99=1041.8us cpu=36.13us/call
stream_1                 : chunks=200 payload=0.20MiB wall=1.51ms throughput=129.1MiB/s cpu=10.58us/chunk
stream_mux32             : chunks=6400 payload=6.25MiB wall=20.26ms throughput=308.5MiB/s cpu=9.15us/chunk
--- Python: all 3 arms (plaintext) ---
=== python baseline-http-json (tls=false) ===
wire_bytes.create       : c2s=558 s2c=193 total=751
wire_bytes.get          : c2s=190 s2c=297 total=487
wire_bytes.list_1       : c2s=194 s2c=313 total=507
wire_bytes.list_10      : c2s=195 s2c=2133 total=2328
wire_bytes.list_100     : c2s=196 s2c=20405 total=20601
wire_bytes.terminate    : c2s=239 s2c=136 total=375
wire_bytes.stream_100x1k: c2s=272 s2c=140102 total=140374 overhead_per_chunk=379.7 B
fixed_rate.get@2000rps : calls=1000 p50=236.0us p95=299.6us p99=433.0us max=1841.2us cpu=130.52us/call
max_1conn_seq.get       : 6731 calls/s p50=141.2us p99=228.1us cpu=120.25us/call
max_1conn_seq.create    : 6069 calls/s p50=154.1us p99=299.4us cpu=149.41us/call
max_1conn_mux16.get     : N/A (HTTP/1.1 does not multiplex streams on 1 connection)
stream_mux16            : N/A (HTTP/1.1 requires 1 TCP connection per concurrent stream)
=== python cand-grpc (tls=false) ===
wire_bytes.create       : c2s=277 s2c=63 total=340
wire_bytes.get          : c2s=106 s2c=67 total=173
wire_bytes.list_1       : c2s=154 s2c=69 total=223
wire_bytes.list_10      : c2s=106 s2c=366 total=472
wire_bytes.list_100     : c2s=106 s2c=3336 total=3442
wire_bytes.terminate    : c2s=160 s2c=38 total=198
wire_bytes.stream_100x1k: c2s=178 s2c=103879 total=104057 overhead_per_chunk=16.6 B
fixed_rate.get@2000rps : calls=1000 p50=391.6us p95=502.0us p99=1193.7us max=2619.4us cpu=259.89us/call
max_1conn_seq.get       : 3279 calls/s p50=294.5us p99=434.1us cpu=244.06us/call
max_1conn_seq.create    : 3255 calls/s p50=292.6us p99=428.3us cpu=246.60us/call
max_1conn_mux16.get     : 3997 calls/s p50=3766.2us p99=8253.4us cpu=411.97us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=268.36ms throughput=5.8MiB/s cpu=225.92us/chunk
=== python cand-rvisor-rpc (tls=false) ===
wire_bytes.create       : c2s=155 s2c=52 total=207
wire_bytes.get          : c2s=58 s2c=88 total=146
wire_bytes.list_1       : c2s=52 s2c=96 total=148
wire_bytes.list_10      : c2s=52 s2c=744 total=796
wire_bytes.list_100     : c2s=52 s2c=7224 total=7276
wire_bytes.terminate    : c2s=62 s2c=35 total=97
wire_bytes.stream_100x1k: c2s=154 s2c=105216 total=105370 overhead_per_chunk=29.7 B
fixed_rate.get@2000rps : calls=1000 p50=228.9us p95=284.6us p99=343.4us max=464.7us cpu=111.09us/call
max_1conn_seq.get       : 6758 calls/s p50=143.1us p99=225.2us cpu=106.53us/call
max_1conn_seq.create    : 6449 calls/s p50=145.9us p99=250.3us cpu=110.26us/call
max_1conn_mux16.get     : 5565 calls/s p50=2780.6us p99=5245.8us cpu=261.95us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=64.44ms throughput=24.2MiB/s cpu=46.36us/chunk
--- Python: cand-grpc & cand-rvisor-rpc (TLS 1.3) ---
=== python cand-grpc (tls=true) ===
wire_bytes.create       : c2s=321 s2c=107 total=428
wire_bytes.get          : c2s=128 s2c=89 total=217
wire_bytes.list_1       : c2s=176 s2c=91 total=267
wire_bytes.list_10      : c2s=128 s2c=410 total=538
wire_bytes.list_100     : c2s=128 s2c=3380 total=3508
wire_bytes.terminate    : c2s=182 s2c=60 total=242
wire_bytes.stream_100x1k: c2s=244 s2c=105014 total=105258 overhead_per_chunk=28.6 B
fixed_rate.get@2000rps : calls=1000 p50=406.4us p95=494.1us p99=2040.4us max=3767.7us cpu=268.45us/call
max_1conn_seq.get       : 3095 calls/s p50=312.5us p99=462.6us cpu=258.81us/call
max_1conn_seq.create    : 3182 calls/s p50=298.9us p99=440.1us cpu=251.52us/call
max_1conn_mux16.get     : 3983 calls/s p50=3651.7us p99=9413.8us cpu=417.50us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=261.20ms throughput=6.0MiB/s cpu=224.06us/chunk
=== python cand-rvisor-rpc (tls=true) ===
wire_bytes.create       : c2s=177 s2c=74 total=251
wire_bytes.get          : c2s=80 s2c=110 total=190
wire_bytes.list_1       : c2s=74 s2c=118 total=192
wire_bytes.list_10      : c2s=74 s2c=766 total=840
wire_bytes.list_100     : c2s=74 s2c=7246 total=7320
wire_bytes.terminate    : c2s=84 s2c=57 total=141
wire_bytes.stream_100x1k: c2s=286 s2c=105502 total=105788 overhead_per_chunk=33.9 B
fixed_rate.get@2000rps : calls=1000 p50=253.2us p95=302.2us p99=359.9us max=433.3us cpu=132.65us/call
max_1conn_seq.get       : 5677 calls/s p50=168.8us p99=275.9us cpu=130.70us/call
max_1conn_seq.create    : 5773 calls/s p50=167.6us p99=260.9us cpu=127.85us/call
max_1conn_mux16.get     : 5227 calls/s p50=2977.8us p99=5384.0us cpu=268.12us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=43.47ms throughput=35.9MiB/s cpu=33.14us/chunk

#################### TRIAL 2 / 3 ####################
--- Rust: baseline-http-json (plaintext) ---
=== baseline-http-json benchmark ===
config: calls=2000 fixed_rate=5000/s stream_chunks=200 chunk_bytes=1024

-- Wire Bytes (HTTP/1.1 keep-alive + JSON, exact TCP bytes via WireByteProxy) --
wire create                   c2s=509     s2c=193     total=702
wire get                      c2s=129     s2c=297     total=426
wire list(1)                  c2s=133     s2c=313     total=446
wire list(10)                 c2s=134     s2c=2133    total=2267
wire list(100)                c2s=135     s2c=20405   total=20540
wire terminate                c2s=209     s2c=136     total=345
wire stream_exec(100x1024B)   c2s=238     s2c=140102  total=140340
stream_exec overhead: payload=102400B wire=140340B overhead=37940B (379.4 B/chunk, +37.05%)

-- Fixed-Rate Latency & CPU (5000 calls/s, n=2000, 1 keep-alive conn) --
fixed_rate get       calls=2000  rate=   5000.9/s  p50= 135.9us p95= 171.2us p99= 239.6us max= 1156.0us  cpu= 95.2us/call
fixed_rate create    calls=2000  rate=   5000.8/s  p50= 139.0us p95= 183.7us p99= 218.7us max=  288.3us  cpu= 98.5us/call

-- Max Throughput (1 keep-alive conn, sequential, n=2000) --
max_tput get         calls=2000  rate=  12059.9/s  p50=  79.3us p95=  96.1us p99= 131.1us max=  202.8us  cpu= 80.5us/call
max_tput create      calls=2000  rate=  11575.0/s  p50=  82.0us p95= 101.4us p99= 147.7us max=  233.9us  cpu= 83.7us/call

-- Streaming (stream_exec 200 x 1024B) --
stream_1conn: chunks=200 payload=204800B wall=2.31ms tput=84.4 MiB/s (86434 chunks/s) cpu=17.3 us/chunk
concurrent_streams_note: HTTP/1.1 = 1 active stream/conn (no multiplexing); 32 parallel TCP conns => total_chunks=6400 wall=12.91ms agg_tput=484.1 MiB/s cpu=14.7 us/chunk
--- Rust: cand-grpc (plaintext h2c) ---
=== cand-grpc benchmark (plaintext h2c) ===
config: tls=false calls=2000 fixed_rate=5000/s stream_chunks=200 chunk_bytes=1024 concurrent_streams=32

-- Wire Bytes (gRPC HTTP/2 + Protobuf [plaintext h2c], exact TCP bytes via WireByteProxy) --
wire create                   c2s=201     s2c=46      total=247
wire get                      c2s=95      s2c=90      total=185
wire list(1)                  c2s=97      s2c=69      total=166
wire list(10)                 c2s=97      s2c=366     total=463
wire list(100)                c2s=97      s2c=3336    total=3433
wire terminate                c2s=102     s2c=38      total=140
wire stream_exec(100x1024B)   c2s=126     s2c=103879  total=104005
stream_exec overhead: payload=102400B wire=104005B overhead=1605B (16.1 B/chunk, +1.57%)

-- Fixed-Rate Latency & CPU (5000 calls/s, n=2000, 1 HTTP/2 conn) --
fixed_rate get       calls=2000  rate=   4998.2/s  p50= 244.8us p95= 359.6us p99= 471.9us max=  976.8us  cpu=239.2us/call
fixed_rate create    calls=2000  rate=   4998.1/s  p50= 251.3us p95= 358.0us p99= 406.2us max=  585.5us  cpu=243.4us/call

-- Max Throughput (1 HTTP/2 conn, sequential, n=2000) --
seq_1conn get        calls=2000  rate=   4001.0/s  p50= 242.6us p95= 290.9us p99= 351.5us max= 2535.8us  cpu=301.1us/call
seq_1conn create     calls=2000  rate=   4080.1/s  p50= 237.4us p95= 286.9us p99= 370.5us max=  492.3us  cpu=298.0us/call
-- Max Throughput (1 HTTP/2 conn, pipelined 32 concurrent calls, n=2000) --
pipe_1conn get       calls=2000  rate=  34310.4/s  p50= 889.4us p95=1343.3us p99=1599.3us max= 1961.9us  cpu=154.5us/call
pipe_1conn create    calls=2000  rate=  34638.8/s  p50= 895.7us p95=1283.7us p99=1466.1us max= 2043.2us  cpu=150.9us/call

-- Streaming (stream_exec 200 x 1024B on 1 HTTP/2 conn) --
stream_1:  chunks=200 payload=204800B wall=1.82ms tput=107.2 MiB/s (109791 chunks/s) cpu=21.4 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=29.45ms agg_tput=212.2 MiB/s (217307 chunks/s) cpu=17.7 us/chunk
--- Rust: cand-grpc (TLS 1.3 ring) ---
=== cand-grpc benchmark (TLS 1.3 (ring)) ===
config: tls=true calls=2000 fixed_rate=5000/s stream_chunks=200 chunk_bytes=1024 concurrent_streams=32

-- Wire Bytes (gRPC HTTP/2 + Protobuf [TLS 1.3 (ring)], exact TCP bytes via WireByteProxy) --
wire create                   c2s=245     s2c=68      total=313
wire get                      c2s=139     s2c=89      total=228
wire list(1)                  c2s=141     s2c=91      total=232
wire list(10)                 c2s=141     s2c=410     total=551
wire list(100)                c2s=141     s2c=3380    total=3521
wire terminate                c2s=146     s2c=60      total=206
wire stream_exec(100x1024B)   c2s=249     s2c=105045  total=105294
stream_exec overhead: payload=102400B wire=105294B overhead=2894B (28.9 B/chunk, +2.83%)

-- Fixed-Rate Latency & CPU (5000 calls/s, n=2000, 1 HTTP/2 conn) --
fixed_rate get       calls=2000  rate=   4997.9/s  p50= 247.8us p95= 362.6us p99= 439.2us max=  661.2us  cpu=244.4us/call
fixed_rate create    calls=2000  rate=   4997.4/s  p50= 251.4us p95= 380.8us p99= 604.2us max= 2439.3us  cpu=247.8us/call

-- Max Throughput (1 HTTP/2 conn, sequential, n=2000) --
seq_1conn get        calls=2000  rate=   3937.3/s  p50= 248.3us p95= 300.0us p99= 369.5us max=  520.4us  cpu=308.7us/call
seq_1conn create     calls=2000  rate=   3865.2/s  p50= 250.0us p95= 303.0us p99= 401.2us max= 2712.9us  cpu=312.0us/call
-- Max Throughput (1 HTTP/2 conn, pipelined 32 concurrent calls, n=2000) --
pipe_1conn get       calls=2000  rate=  42688.3/s  p50= 701.5us p95=1082.4us p99=1372.1us max= 2142.5us  cpu=120.1us/call
pipe_1conn create    calls=2000  rate=  41994.9/s  p50= 724.9us p95=1126.4us p99=1307.1us max= 1565.8us  cpu=117.6us/call

-- Streaming (stream_exec 200 x 1024B on 1 HTTP/2 conn) --
stream_1:  chunks=200 payload=204800B wall=1.95ms tput=99.9 MiB/s (102304 chunks/s) cpu=21.2 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=33.48ms agg_tput=186.7 MiB/s (191170 chunks/s) cpu=19.3 us/chunk
--- Rust: cand-rvisor-rpc (plaintext) ---
=== cand-rvisor-rpc (tls=false) ===
wire_bytes.create       : c2s=151 s2c=52 total=203
wire_bytes.get          : c2s=58 s2c=88 total=146
wire_bytes.list_1       : c2s=52 s2c=96 total=148
wire_bytes.list_10      : c2s=52 s2c=744 total=796
wire_bytes.list_100     : c2s=52 s2c=7224 total=7276
wire_bytes.terminate    : c2s=62 s2c=35 total=97
wire_bytes.stream_100x1k: c2s=138 s2c=105216 total=105354 overhead_per_chunk=29.5 B
fixed_rate.get@5000rps : calls=2000 rate=4980.1/s p50=228.2us p95=278.9us p99=321.2us max=718.2us cpu=171.97us/call
fixed_rate.create@5000rps : calls=2000 rate=4977.6/s p50=219.0us p95=290.7us p99=366.9us max=427.9us cpu=163.74us/call
max_1conn_seq.get       : calls=2000 7157 calls/s p50=135.0us p99=212.7us cpu=128.85us/call
max_1conn_seq.create    : calls=2000 7164 calls/s p50=134.6us p99=214.0us cpu=129.44us/call
max_1conn_mux32.get     : calls=2000 53226 calls/s p50=570.4us p99=676.0us cpu=34.08us/call
max_1conn_mux32.create  : calls=2000 53835 calls/s p50=564.2us p99=653.0us cpu=33.66us/call
stream_1                 : chunks=200 payload=0.20MiB wall=1.35ms throughput=144.2MiB/s cpu=9.22us/chunk
stream_mux32             : chunks=6400 payload=6.25MiB wall=20.67ms throughput=302.4MiB/s cpu=9.08us/chunk
--- Rust: cand-rvisor-rpc (TLS 1.3 ring) ---
=== cand-rvisor-rpc (tls=true) ===
wire_bytes.create       : c2s=173 s2c=74 total=247
wire_bytes.get          : c2s=80 s2c=110 total=190
wire_bytes.list_1       : c2s=74 s2c=118 total=192
wire_bytes.list_10      : c2s=74 s2c=766 total=840
wire_bytes.list_100     : c2s=74 s2c=7246 total=7320
wire_bytes.terminate    : c2s=84 s2c=57 total=141
wire_bytes.stream_100x1k: c2s=204 s2c=105414 total=105618 overhead_per_chunk=32.2 B
fixed_rate.get@5000rps : calls=2000 rate=4981.1/s p50=233.4us p95=298.2us p99=368.1us max=433.8us cpu=176.47us/call
fixed_rate.create@5000rps : calls=2000 rate=4981.0/s p50=234.8us p95=300.5us p99=368.3us max=450.7us cpu=178.67us/call
max_1conn_seq.get       : calls=2000 6741 calls/s p50=143.1us p99=227.5us cpu=138.09us/call
max_1conn_seq.create    : calls=2000 6968 calls/s p50=136.6us p99=229.6us cpu=136.74us/call
max_1conn_mux32.get     : calls=2000 50760 calls/s p50=592.9us p99=709.5us cpu=36.15us/call
max_1conn_mux32.create  : calls=2000 48463 calls/s p50=590.9us p99=2724.8us cpu=35.75us/call
stream_1                 : chunks=200 payload=0.20MiB wall=1.55ms throughput=126.1MiB/s cpu=11.79us/chunk
stream_mux32             : chunks=6400 payload=6.25MiB wall=30.88ms throughput=202.4MiB/s cpu=12.20us/chunk
--- Python: all 3 arms (plaintext) ---
=== python baseline-http-json (tls=false) ===
wire_bytes.create       : c2s=558 s2c=193 total=751
wire_bytes.get          : c2s=190 s2c=297 total=487
wire_bytes.list_1       : c2s=194 s2c=313 total=507
wire_bytes.list_10      : c2s=195 s2c=2133 total=2328
wire_bytes.list_100     : c2s=196 s2c=20405 total=20601
wire_bytes.terminate    : c2s=239 s2c=136 total=375
wire_bytes.stream_100x1k: c2s=272 s2c=140102 total=140374 overhead_per_chunk=379.7 B
fixed_rate.get@2000rps : calls=1000 p50=238.9us p95=307.5us p99=342.4us max=443.7us cpu=138.64us/call
max_1conn_seq.get       : 6526 calls/s p50=147.3us p99=243.1us cpu=124.81us/call
max_1conn_seq.create    : 6324 calls/s p50=150.3us p99=249.6us cpu=146.90us/call
max_1conn_mux16.get     : N/A (HTTP/1.1 does not multiplex streams on 1 connection)
stream_mux16            : N/A (HTTP/1.1 requires 1 TCP connection per concurrent stream)
=== python cand-grpc (tls=false) ===
wire_bytes.create       : c2s=277 s2c=63 total=340
wire_bytes.get          : c2s=106 s2c=67 total=173
wire_bytes.list_1       : c2s=154 s2c=69 total=223
wire_bytes.list_10      : c2s=106 s2c=366 total=472
wire_bytes.list_100     : c2s=106 s2c=3336 total=3442
wire_bytes.terminate    : c2s=160 s2c=38 total=198
wire_bytes.stream_100x1k: c2s=178 s2c=103879 total=104057 overhead_per_chunk=16.6 B
fixed_rate.get@2000rps : calls=1000 p50=391.1us p95=549.9us p99=592.8us max=672.9us cpu=266.28us/call
max_1conn_seq.get       : 3311 calls/s p50=290.9us p99=421.9us cpu=242.46us/call
max_1conn_seq.create    : 3209 calls/s p50=293.2us p99=442.9us cpu=248.63us/call
max_1conn_mux16.get     : 4077 calls/s p50=3734.7us p99=7885.6us cpu=403.78us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=261.37ms throughput=6.0MiB/s cpu=223.40us/chunk
=== python cand-rvisor-rpc (tls=false) ===
wire_bytes.create       : c2s=155 s2c=52 total=207
wire_bytes.get          : c2s=58 s2c=88 total=146
wire_bytes.list_1       : c2s=52 s2c=96 total=148
wire_bytes.list_10      : c2s=52 s2c=744 total=796
wire_bytes.list_100     : c2s=52 s2c=7224 total=7276
wire_bytes.terminate    : c2s=62 s2c=35 total=97
wire_bytes.stream_100x1k: c2s=154 s2c=105216 total=105370 overhead_per_chunk=29.7 B
fixed_rate.get@2000rps : calls=1000 p50=239.6us p95=314.9us p99=370.3us max=408.6us cpu=122.16us/call
max_1conn_seq.get       : 6654 calls/s p50=145.5us p99=228.4us cpu=107.56us/call
max_1conn_seq.create    : 6574 calls/s p50=144.2us p99=219.8us cpu=108.86us/call
max_1conn_mux16.get     : 5430 calls/s p50=2779.4us p99=5754.8us cpu=264.83us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=62.87ms throughput=24.9MiB/s cpu=45.51us/chunk
--- Python: cand-grpc & cand-rvisor-rpc (TLS 1.3) ---
=== python cand-grpc (tls=true) ===
wire_bytes.create       : c2s=321 s2c=107 total=428
wire_bytes.get          : c2s=128 s2c=89 total=217
wire_bytes.list_1       : c2s=176 s2c=91 total=267
wire_bytes.list_10      : c2s=128 s2c=410 total=538
wire_bytes.list_100     : c2s=128 s2c=3380 total=3508
wire_bytes.terminate    : c2s=182 s2c=60 total=242
wire_bytes.stream_100x1k: c2s=244 s2c=105014 total=105258 overhead_per_chunk=28.6 B
fixed_rate.get@2000rps : calls=1000 p50=401.5us p95=476.9us p99=552.5us max=646.3us cpu=268.68us/call
max_1conn_seq.get       : 3179 calls/s p50=302.3us p99=438.2us cpu=253.65us/call
max_1conn_seq.create    : 3110 calls/s p50=307.6us p99=449.6us cpu=258.21us/call
max_1conn_mux16.get     : 3892 calls/s p50=3852.0us p99=8844.4us cpu=425.68us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=267.09ms throughput=5.9MiB/s cpu=229.51us/chunk
=== python cand-rvisor-rpc (tls=true) ===
wire_bytes.create       : c2s=177 s2c=74 total=251
wire_bytes.get          : c2s=80 s2c=110 total=190
wire_bytes.list_1       : c2s=74 s2c=118 total=192
wire_bytes.list_10      : c2s=74 s2c=766 total=840
wire_bytes.list_100     : c2s=74 s2c=7246 total=7320
wire_bytes.terminate    : c2s=84 s2c=57 total=141
wire_bytes.stream_100x1k: c2s=286 s2c=105458 total=105744 overhead_per_chunk=33.4 B
fixed_rate.get@2000rps : calls=1000 p50=254.6us p95=357.2us p99=432.9us max=1236.2us cpu=142.58us/call
max_1conn_seq.get       : 5703 calls/s p50=169.9us p99=261.1us cpu=129.02us/call
max_1conn_seq.create    : 5581 calls/s p50=169.5us p99=276.1us cpu=131.18us/call
max_1conn_mux16.get     : 5217 calls/s p50=2974.1us p99=3636.7us cpu=269.87us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=44.85ms throughput=34.8MiB/s cpu=34.26us/chunk

#################### TRIAL 3 / 3 ####################
--- Rust: baseline-http-json (plaintext) ---
=== baseline-http-json benchmark ===
config: calls=2000 fixed_rate=5000/s stream_chunks=200 chunk_bytes=1024

-- Wire Bytes (HTTP/1.1 keep-alive + JSON, exact TCP bytes via WireByteProxy) --
wire create                   c2s=509     s2c=193     total=702
wire get                      c2s=129     s2c=297     total=426
wire list(1)                  c2s=133     s2c=313     total=446
wire list(10)                 c2s=134     s2c=2133    total=2267
wire list(100)                c2s=135     s2c=20405   total=20540
wire terminate                c2s=209     s2c=136     total=345
wire stream_exec(100x1024B)   c2s=238     s2c=140102  total=140340
stream_exec overhead: payload=102400B wire=140340B overhead=37940B (379.4 B/chunk, +37.05%)

-- Fixed-Rate Latency & CPU (5000 calls/s, n=2000, 1 keep-alive conn) --
fixed_rate get       calls=2000  rate=   5000.8/s  p50= 138.7us p95= 181.1us p99= 464.5us max= 2651.4us  cpu= 96.6us/call
fixed_rate create    calls=2000  rate=   5000.5/s  p50= 138.6us p95= 169.2us p99= 201.7us max=  389.8us  cpu= 96.7us/call

-- Max Throughput (1 keep-alive conn, sequential, n=2000) --
max_tput get         calls=2000  rate=  11863.0/s  p50=  81.9us p95= 109.1us p99= 138.8us max= 1006.1us  cpu= 81.2us/call
max_tput create      calls=2000  rate=  11628.7/s  p50=  82.6us p95= 104.6us p99= 135.6us max=  251.0us  cpu= 83.7us/call

-- Streaming (stream_exec 200 x 1024B) --
stream_1conn: chunks=200 payload=204800B wall=2.37ms tput=82.5 MiB/s (84431 chunks/s) cpu=17.8 us/chunk
concurrent_streams_note: HTTP/1.1 = 1 active stream/conn (no multiplexing); 32 parallel TCP conns => total_chunks=6400 wall=13.64ms agg_tput=458.3 MiB/s cpu=14.0 us/chunk
--- Rust: cand-grpc (plaintext h2c) ---
=== cand-grpc benchmark (plaintext h2c) ===
config: tls=false calls=2000 fixed_rate=5000/s stream_chunks=200 chunk_bytes=1024 concurrent_streams=32

-- Wire Bytes (gRPC HTTP/2 + Protobuf [plaintext h2c], exact TCP bytes via WireByteProxy) --
wire create                   c2s=201     s2c=46      total=247
wire get                      c2s=95      s2c=67      total=162
wire list(1)                  c2s=97      s2c=69      total=166
wire list(10)                 c2s=97      s2c=366     total=463
wire list(100)                c2s=97      s2c=3336    total=3433
wire terminate                c2s=102     s2c=38      total=140
wire stream_exec(100x1024B)   c2s=139     s2c=103879  total=104018
stream_exec overhead: payload=102400B wire=104018B overhead=1618B (16.2 B/chunk, +1.58%)

-- Fixed-Rate Latency & CPU (5000 calls/s, n=2000, 1 HTTP/2 conn) --
fixed_rate get       calls=2000  rate=   4997.6/s  p50= 244.8us p95= 352.3us p99= 412.1us max=  589.0us  cpu=234.4us/call
fixed_rate create    calls=2000  rate=   4997.1/s  p50= 244.2us p95= 352.4us p99= 420.0us max=  610.1us  cpu=238.9us/call

-- Max Throughput (1 HTTP/2 conn, sequential, n=2000) --
seq_1conn get        calls=2000  rate=   4159.5/s  p50= 233.5us p95= 283.3us p99= 344.3us max= 1819.5us  cpu=291.1us/call
seq_1conn create     calls=2000  rate=   4141.6/s  p50= 235.3us p95= 284.3us p99= 340.9us max=  434.9us  cpu=294.4us/call
-- Max Throughput (1 HTTP/2 conn, pipelined 32 concurrent calls, n=2000) --
pipe_1conn get       calls=2000  rate=  41180.3/s  p50= 721.2us p95=1179.1us p99=1376.0us max= 1603.2us  cpu=123.7us/call
pipe_1conn create    calls=2000  rate=  42220.4/s  p50= 716.4us p95=1090.8us p99=1283.7us max= 1499.4us  cpu=121.2us/call

-- Streaming (stream_exec 200 x 1024B on 1 HTTP/2 conn) --
stream_1:  chunks=200 payload=204800B wall=1.63ms tput=119.7 MiB/s (122618 chunks/s) cpu=18.7 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=28.47ms agg_tput=219.5 MiB/s (224773 chunks/s) cpu=17.7 us/chunk
--- Rust: cand-grpc (TLS 1.3 ring) ---
=== cand-grpc benchmark (TLS 1.3 (ring)) ===
config: tls=true calls=2000 fixed_rate=5000/s stream_chunks=200 chunk_bytes=1024 concurrent_streams=32

-- Wire Bytes (gRPC HTTP/2 + Protobuf [TLS 1.3 (ring)], exact TCP bytes via WireByteProxy) --
wire create                   c2s=245     s2c=68      total=313
wire get                      c2s=139     s2c=89      total=228
wire list(1)                  c2s=141     s2c=91      total=232
wire list(10)                 c2s=141     s2c=410     total=551
wire list(100)                c2s=141     s2c=3380    total=3521
wire terminate                c2s=146     s2c=60      total=206
wire stream_exec(100x1024B)   c2s=179     s2c=105045  total=105224
stream_exec overhead: payload=102400B wire=105224B overhead=2824B (28.2 B/chunk, +2.76%)

-- Fixed-Rate Latency & CPU (5000 calls/s, n=2000, 1 HTTP/2 conn) --
fixed_rate get       calls=2000  rate=   4998.5/s  p50= 247.9us p95= 366.3us p99= 443.5us max=  662.5us  cpu=247.5us/call
fixed_rate create    calls=2000  rate=   4998.0/s  p50= 251.4us p95= 368.1us p99= 427.3us max=  743.2us  cpu=248.6us/call

-- Max Throughput (1 HTTP/2 conn, sequential, n=2000) --
seq_1conn get        calls=2000  rate=   3921.2/s  p50= 248.4us p95= 304.4us p99= 377.6us max=  509.9us  cpu=309.8us/call
seq_1conn create     calls=2000  rate=   3938.9/s  p50= 245.1us p95= 298.9us p99= 375.9us max= 4344.9us  cpu=306.6us/call
-- Max Throughput (1 HTTP/2 conn, pipelined 32 concurrent calls, n=2000) --
pipe_1conn get       calls=2000  rate=  42413.0/s  p50= 709.5us p95=1100.6us p99=1357.7us max= 1690.5us  cpu=119.0us/call
pipe_1conn create    calls=2000  rate=  42177.6/s  p50= 726.2us p95=1121.8us p99=1312.4us max= 1595.5us  cpu=121.2us/call

-- Streaming (stream_exec 200 x 1024B on 1 HTTP/2 conn) --
stream_1:  chunks=200 payload=204800B wall=1.92ms tput=101.6 MiB/s (104043 chunks/s) cpu=22.5 us/chunk
stream_32x: total_chunks=6400 (on 1 HTTP/2 conn) wall=32.53ms agg_tput=192.1 MiB/s (196723 chunks/s) cpu=19.6 us/chunk
--- Rust: cand-rvisor-rpc (plaintext) ---
=== cand-rvisor-rpc (tls=false) ===
wire_bytes.create       : c2s=151 s2c=52 total=203
wire_bytes.get          : c2s=58 s2c=88 total=146
wire_bytes.list_1       : c2s=52 s2c=96 total=148
wire_bytes.list_10      : c2s=52 s2c=744 total=796
wire_bytes.list_100     : c2s=52 s2c=7224 total=7276
wire_bytes.terminate    : c2s=62 s2c=35 total=97
wire_bytes.stream_100x1k: c2s=154 s2c=105216 total=105370 overhead_per_chunk=29.7 B
fixed_rate.get@5000rps : calls=2000 rate=4981.5/s p50=226.8us p95=282.9us p99=354.4us max=499.8us cpu=169.81us/call
fixed_rate.create@5000rps : calls=2000 rate=4986.2/s p50=222.1us p95=294.0us p99=338.4us max=522.7us cpu=163.88us/call
max_1conn_seq.get       : calls=2000 7216 calls/s p50=134.1us p99=212.0us cpu=127.84us/call
max_1conn_seq.create    : calls=2000 7075 calls/s p50=135.8us p99=220.5us cpu=131.49us/call
max_1conn_mux32.get     : calls=2000 52923 calls/s p50=567.4us p99=675.9us cpu=34.60us/call
max_1conn_mux32.create  : calls=2000 52568 calls/s p50=574.9us p99=683.9us cpu=34.44us/call
stream_1                 : chunks=200 payload=0.20MiB wall=1.36ms throughput=143.3MiB/s cpu=9.03us/chunk
stream_mux32             : chunks=6400 payload=6.25MiB wall=18.13ms throughput=344.8MiB/s cpu=8.14us/chunk
--- Rust: cand-rvisor-rpc (TLS 1.3 ring) ---
=== cand-rvisor-rpc (tls=true) ===
wire_bytes.create       : c2s=173 s2c=74 total=247
wire_bytes.get          : c2s=80 s2c=110 total=190
wire_bytes.list_1       : c2s=74 s2c=118 total=192
wire_bytes.list_10      : c2s=74 s2c=766 total=840
wire_bytes.list_100     : c2s=74 s2c=7246 total=7320
wire_bytes.terminate    : c2s=84 s2c=57 total=141
wire_bytes.stream_100x1k: c2s=204 s2c=105436 total=105640 overhead_per_chunk=32.4 B
fixed_rate.get@5000rps : calls=2000 rate=4981.2/s p50=238.3us p95=304.5us p99=387.6us max=478.1us cpu=179.17us/call
fixed_rate.create@5000rps : calls=2000 rate=4980.9/s p50=235.5us p95=293.9us p99=387.0us max=501.8us cpu=179.53us/call
max_1conn_seq.get       : calls=2000 6769 calls/s p50=142.4us p99=230.2us cpu=139.01us/call
max_1conn_seq.create    : calls=2000 6849 calls/s p50=140.6us p99=222.2us cpu=139.50us/call
max_1conn_mux32.get     : calls=2000 50973 calls/s p50=585.6us p99=725.1us cpu=35.31us/call
max_1conn_mux32.create  : calls=2000 50504 calls/s p50=591.7us p99=730.9us cpu=35.42us/call
stream_1                 : chunks=200 payload=0.20MiB wall=1.35ms throughput=144.2MiB/s cpu=10.46us/chunk
stream_mux32             : chunks=6400 payload=6.25MiB wall=25.48ms throughput=245.3MiB/s cpu=11.57us/chunk
--- Python: all 3 arms (plaintext) ---
=== python baseline-http-json (tls=false) ===
wire_bytes.create       : c2s=558 s2c=193 total=751
wire_bytes.get          : c2s=190 s2c=297 total=487
wire_bytes.list_1       : c2s=194 s2c=313 total=507
wire_bytes.list_10      : c2s=195 s2c=2133 total=2328
wire_bytes.list_100     : c2s=196 s2c=20405 total=20601
wire_bytes.terminate    : c2s=239 s2c=136 total=375
wire_bytes.stream_100x1k: c2s=272 s2c=140102 total=140374 overhead_per_chunk=379.7 B
fixed_rate.get@2000rps : calls=1000 p50=240.2us p95=302.6us p99=360.1us max=457.3us cpu=136.52us/call
max_1conn_seq.get       : 6518 calls/s p50=147.2us p99=249.1us cpu=123.08us/call
max_1conn_seq.create    : 6307 calls/s p50=153.0us p99=251.2us cpu=143.43us/call
max_1conn_mux16.get     : N/A (HTTP/1.1 does not multiplex streams on 1 connection)
stream_mux16            : N/A (HTTP/1.1 requires 1 TCP connection per concurrent stream)
=== python cand-grpc (tls=false) ===
wire_bytes.create       : c2s=277 s2c=63 total=340
wire_bytes.get          : c2s=106 s2c=67 total=173
wire_bytes.list_1       : c2s=154 s2c=69 total=223
wire_bytes.list_10      : c2s=106 s2c=366 total=472
wire_bytes.list_100     : c2s=106 s2c=3336 total=3442
wire_bytes.terminate    : c2s=160 s2c=38 total=198
wire_bytes.stream_100x1k: c2s=178 s2c=103879 total=104057 overhead_per_chunk=16.6 B
fixed_rate.get@2000rps : calls=1000 p50=385.0us p95=462.7us p99=519.3us max=665.0us cpu=258.77us/call
max_1conn_seq.get       : 3202 calls/s p50=297.4us p99=501.1us cpu=249.98us/call
max_1conn_seq.create    : 3274 calls/s p50=289.2us p99=420.4us cpu=246.62us/call
max_1conn_mux16.get     : 4013 calls/s p50=3720.1us p99=8937.9us cpu=407.51us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=255.15ms throughput=6.1MiB/s cpu=218.08us/chunk
=== python cand-rvisor-rpc (tls=false) ===
wire_bytes.create       : c2s=155 s2c=52 total=207
wire_bytes.get          : c2s=58 s2c=88 total=146
wire_bytes.list_1       : c2s=52 s2c=96 total=148
wire_bytes.list_10      : c2s=52 s2c=744 total=796
wire_bytes.list_100     : c2s=52 s2c=7224 total=7276
wire_bytes.terminate    : c2s=62 s2c=35 total=97
wire_bytes.stream_100x1k: c2s=154 s2c=105216 total=105370 overhead_per_chunk=29.7 B
fixed_rate.get@2000rps : calls=1000 p50=230.2us p95=276.8us p99=308.0us max=413.4us cpu=112.16us/call
max_1conn_seq.get       : 6607 calls/s p50=145.5us p99=244.5us cpu=109.45us/call
max_1conn_seq.create    : 6541 calls/s p50=145.4us p99=222.8us cpu=110.91us/call
max_1conn_mux16.get     : 5652 calls/s p50=2732.0us p99=5038.4us cpu=258.59us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=61.62ms throughput=25.4MiB/s cpu=43.90us/chunk
--- Python: cand-grpc & cand-rvisor-rpc (TLS 1.3) ---
=== python cand-grpc (tls=true) ===
wire_bytes.create       : c2s=321 s2c=107 total=428
wire_bytes.get          : c2s=128 s2c=89 total=217
wire_bytes.list_1       : c2s=176 s2c=91 total=267
wire_bytes.list_10      : c2s=128 s2c=410 total=538
wire_bytes.list_100     : c2s=128 s2c=3380 total=3508
wire_bytes.terminate    : c2s=182 s2c=60 total=242
wire_bytes.stream_100x1k: c2s=244 s2c=105014 total=105258 overhead_per_chunk=28.6 B
fixed_rate.get@2000rps : calls=1000 p50=396.8us p95=552.5us p99=597.0us max=701.1us cpu=269.51us/call
max_1conn_seq.get       : 3182 calls/s p50=303.9us p99=435.4us cpu=253.23us/call
max_1conn_seq.create    : 3152 calls/s p50=303.7us p99=439.3us cpu=254.86us/call
max_1conn_mux16.get     : 3974 calls/s p50=3362.0us p99=8967.7us cpu=417.31us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=258.07ms throughput=6.1MiB/s cpu=221.84us/chunk
=== python cand-rvisor-rpc (tls=true) ===
wire_bytes.create       : c2s=177 s2c=74 total=251
wire_bytes.get          : c2s=80 s2c=110 total=190
wire_bytes.list_1       : c2s=74 s2c=118 total=192
wire_bytes.list_10      : c2s=74 s2c=766 total=840
wire_bytes.list_100     : c2s=74 s2c=7246 total=7320
wire_bytes.terminate    : c2s=84 s2c=57 total=141
wire_bytes.stream_100x1k: c2s=286 s2c=105458 total=105744 overhead_per_chunk=33.4 B
fixed_rate.get@2000rps : calls=1000 p50=259.3us p95=361.2us p99=405.3us max=470.1us cpu=140.40us/call
max_1conn_seq.get       : 5689 calls/s p50=168.5us p99=276.0us cpu=131.30us/call
max_1conn_seq.create    : 5612 calls/s p50=168.6us p99=257.8us cpu=133.14us/call
max_1conn_mux16.get     : 5220 calls/s p50=2977.7us p99=3834.5us cpu=271.52us/call
stream_mux16             : chunks=1600 payload=1.56MiB wall=44.17ms throughput=35.4MiB/s cpu=33.85us/chunk

ALL CHECKS, CONFORMANCE, AND 3 BENCHMARK TRIALS COMPLETED SUCCESSFULLY.
```
