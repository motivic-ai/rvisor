# Network Swath Status & Architecture

**Crates owned:** `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge`
**Cross-swath tracking issues:**
- `#11` (`[to:storage]` `rvisor-ring` NIC seam) — **Closed** (verified end-to-end in PR `#85`)
- `#12` (`[to:control]` worker/log/API/membership seams) — Open / aligned
- `#13` (`[to:kernel]` table/frames/fs/snapshot seams) — Open / aligned
- `#55` (`[to:network]` `#![forbid(unsafe_code)]` on `acceptance_t7_t10.rs`) — **Closed** (fixed in PR `#69`)
- `#101` (`[to:network]` shared-address port-443 proxy tier & replica-pool balancing) — Active (`net-proxy-tier`)
- `#105` (`[to:control]` `rvisor-infra-api` name/service directory & cert key source seam for `#101`) — Open

## Current Status

| Package | Crate | Status | PR / Branch |
|---|---|---|---|
| **T1** Stack evaluation (`smoltcp 0.14` vs `netstack3-core` vs custom table-backed stack) + `BENCHMARKS.md` | `rvisor-kernel-net` | **Merged** | PR `#64` (`7d2020d`) |
| **T2 / T8** Production columnar/4 KiB CoW extent-buffered/32-shard TCP/IP/UDP/ICMP stack, egress NAT, guardrail, durable/transient snapshots, clone reset, M8 schema upgrades, `/proc/net`, 71 gVisor TCP conformance tests | `rvisor-kernel-net` | **Merged** | PR `#102` |
| **T3** `AF_UNIX` + cycle collector (Hazard O:D11.4 safe) | `rvisor-kernel-net` | **Merged** | PR `#41` (`dbadae6`) |
| **T4** Route netlink, interfaces & Rule 6 `sockopt/` codegen | `rvisor-kernel-net` | **Merged** | PR `#41` (`dbadae6`) |
| **T9 (Eval)** TLS 1.3 warden/worker split verification & benchmarks | `rvisor-kernel-net` | **Merged** | PR `#45` (`d79e1b6`) |
| **T9 (Impl)** Production TLS 1.3 Option A2 handshake, serializable record layer, PROXY v2 & worker signer (`ring = "0.17"`) | `rvisor-kernel-net` | **Merged** | PR `#66` (`7b22edd`) |
| **T5 / T6 / L4** Virtual NIC ring protocol, worker switch & move cutover | `rvisor-worker-switch` | **Merged** | PR `#48` (`44ce19f`) |
| **T5 `rvisor-ring` Integration** `SharedMemNicPort` + `WardenShmNicHandle` + standby attach + `drain_unconsumed_from` + 3-transport benchmark | `rvisor-worker-switch` | **Merged** | PR `#85` (`006e60a`) |
| **T7 / T10 / L10** Stateless edge router, SNI proxy, resumable control streams, port-block allocator & hairpin relay | `rvisor-infra-edge` | **Merged** | PR `#42` (`7c1403e`) |
| **Wire Harmonize + Benchmarks + #55** Canonical 48 B `RVTN` v2 tunnel across switch & edge, real UDP E2E test, Issue #51 `BENCHMARKS.md` (switch & edge) | `rvisor-worker-switch`, `rvisor-infra-edge` | **Merged** | PR `#69` (`e4ba39c`) |
| **Issue #101 Proxy Tier** Shared-address port-443 proxy evaluation ((a) pass-through vs (b) shared TLS vs (c) tenant-boundary router + HAProxy comparator), replica-pool balancing policies, scale-from-zero hold, dual draining, domain isolation | `rvisor-infra-edge` | In flight | `net-proxy-tier` |
| **Wave 3B M6 E2E Dataplane** Full 3-crate M6 demos (`NetStack` + `tls` <-> `SharedMemNicPort`/`Switch` <-> `EdgeUdpNode`/`SniProxyServer`) + consolidated `rvisor-kernel-net/BENCHMARKS.md` | `rvisor-worker-switch`, `rvisor-kernel-net` | In flight | `net-e2e-m6-dataplane` |

## What Other Swaths Can Rely On (Merged on `main`)

### Canonical Addressing & Tunnel Wire Conventions (Aligned Across All 3 Crates)
- **Private sandbox IPv6 (bijective, zero allocation, invariant across moves, renumbered on clone):**
  - 128-bit address = `/48` private prefix (`fd00:7276:0000::/48`, configurable) + `job_id.shard` (16-bit big-endian) + `job_id.sequence` (64-bit big-endian).
- **Warden control endpoint IPv6 (exec/PTY, isolated from guest filters and sibling sandboxes):**
  - Separate `/48` control prefix (`fd00:7276:0001::/48`, configurable) + same 80-bit big-endian `JobId`.
  - Routed exclusively from authenticated edges; dropped by switches if originated by any sandbox.
- **Switch DNS proxy & local IPv4:**
  - Switch DNS proxy: `fd00:7276:0002::53` (IPv6) / `100.64.0.53` (IPv4), UDP/53 and TCP/53.
  - Fixed local IPv4 on every sandbox's `eth0`: `100.64.0.2/32`, translated beside the sandbox onto its egress port block(s).
  - Inbound flows accepted on a dedicated public address reply from that address directly (never translated through an egress block).
- **Canonical `RVTN` UDP tunnel protocol (PR `#69`, `N = 2` / `N - 1 = 1`):**
  - Fixed 48-byte little-endian `TunnelHeader`, 40-byte `MovedPayload`, 32-byte intra-region HMAC-SHA256 trailer, and 16-byte `AeadEnvelopePrefix` + RFC 8439 ChaCha20-Poly1305 AEAD envelope (64-byte AAD).

### `PlacementRecord::egress_block: u64` Encoding (T10)
Implemented identically in `rvisor_infra_edge::port_blocks::EgressBlock` and `rvisor_kernel_net::nat::EgressPortBlock`:
- Bits `63..32`: `public_ipv4` (big-endian `u32` octets)
- Bits `31..16`: `block_index: u16` (from `port_start = 1024`, default `64` ports/block = `1,008` blocks/IP)
- Bits `15..0`: `port_count: u16` (default `64`; `0` = unassigned)

### Bundle Entrypoints & Worker/Control Contracts
- `rvisor_worker_switch::run_cli(args: &[String]) -> Result<(), String>` is merged and ready for `rvisor-worker --personality switch`.
- `rvisor_infra_edge::run_cli(args: &[String]) -> Result<(), String>` is merged for local and regional edge runs.
- **Worker-authoritative switch registration:** Only `rvisor-worker` calls `Switch::{register_sandbox, unregister_sandbox, update_lease_deadline, export_sandbox_state, import_sandbox_state, begin_move_out, prepare_move_in, attach_moved_sandbox, on_worker_departed}`. Wardens supply nothing the switch trusts.
- **Shared-memory virtual NIC (`rvisor_worker_switch::shm_nic`, PR `#85`):** `SharedMemNicPort`, `WardenShmNicHandle`, `StandbyWardenShmNic` backed directly by `rvisor-ring` (`SCM_RIGHTS` + `SO_PEERCRED`, 64 KiB GSO/GRO, exact byte-cursor `drain_unconsumed_from`, blue-green standby commit/rollback, `eventfd` wake).
- **Worker TLS remote signer (`rvisor_kernel_net::tls`, PR `#66`):** `WorkerRemoteSigner` + `RemoteSigner` (in-proc & UDS IPC). Private keys stay strictly inside `rvisor-worker` (keyed by `(JobId, CertId)`), behind a dedicated signing thread with per-job token bucket (Hazard B:F4.3) and strict RFC 8446 §4.4.3 98-byte context prefix validation (`[0x20; 64] || b"TLS 1.3, server CertificateVerify\0"`, total length `130` or `146` bytes).

### Kernel Seams (`rvisor-kernel-net`, Merged on `main`)
- `rvisor_kernel_net::stack::NetStack` (PR `#102`): Unified per-sandbox TCP/IPv4/IPv6/UDP/ICMP stack (`420 B/conn` V1 plain-data columns, 4 KiB CoW extent buffers, 32 flow-hash shards, egress port-block NAT, split-segment SNI/Host `DomainGuardrail`), `snapshot_transient`/`snapshot_durable`, `on_clone` (eager TCP reset preserving listeners & domain policy + `sandbox_epoch` bump + `epoll_needs_rescan` + deferred `DeferredActions` wakes), M8 chained schema upgrades (`V1 -> V2 -> V3` + rollback), and `/proc/net/*` + `/proc/sys/net/*` formatters (`procfs`).
- `rvisor_kernel_net::unix::UnixTable` (PR `#41`): `SOCK_STREAM`, `SOCK_DGRAM`, `SOCK_SEQPACKET`, `SCM_RIGHTS` (up to 253), `SCM_CREDENTIALS`, mark-and-sweep cycle collector preserving `blocker_pins > 0` (Hazard O:D11.4), `DeferredActions` draining wakes and foreign FD drops strictly outside locks, binary snapshot/restore.
- `rvisor_kernel_net::iface::InterfaceTable` & `rvisor_kernel_net::netlink` (PR `#41`): `lo` + `eth0`, IPv4/IPv6 routes, clone renumbering, `NETLINK_ROUTE` (`RTM_GETLINK`/`RTM_GETADDR`/`RTM_GETROUTE`).
- `rvisor_kernel_net::sockopt` (PR `#41`): 27 one-file-per-item options in `src/sockopt/` with build-time generated dispatch and compile-time duplicate `(level, optname)` rejection.
- `rvisor_kernel_net::tls` (PR `#66`): Production server-only RFC 8446 TLS 1.3 handshake (`HelloRetryRequest`, zero `NewSessionTicket`, bounded mid-handshake freeze), plain-data `SerializableTls13State` (`120 B` compact / `216 B` full), `Tls13RecordLayer` (bidirectional `KeyUpdate`, blue-green standby guard, durable secret stripping to `Reset`), `TlsConnTable` (lazy AEAD side-table expansion), and streaming PROXY protocol v2 + per-port `Terminate`/`Passthrough` router.

## Settled Decisions & Measured Benchmarks

All Linux `6.18.58` measurements below were repeated 3 times back-to-back in optimized builds on **Linux `6.18.58.1-microsoft-standard-WSL2` x86-64, AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, `rustc 1.100.0`** (full provenance and raw logs live in each crate's `BENCHMARKS.md` or `docs/`). Earlier single-run T3/T4 baseline numbers are labeled with Linux `6.6.87`. Hardware-dependent characteristics not verified here: arm64 (Graviton) AES/NEON/16 KiB-page/128 B-cache-line behavior, bare-metal physical NIC / AF_XDP / kernel `UDP_SEGMENT` PPS, multi-socket NUMA, real WAN Raft quorum RTT, and end-to-end guest comparison vs `runsc`.

### 1. T1 Stack Evaluation & T2/T8 Production Stack (`crates/rvisor-kernel-net/BENCHMARKS.md`, `docs/t1-stack-evaluation.md`, `docs/t2-t8-benchmarks.md`, Linux 6.18.58)
- **Decision:** Custom columnar plain-data (`420 B/conn` V1), 4 KiB CoW extent-buffered, 32-shard Rust TCP/IP stack (`#![forbid(unsafe_code)]`, zero external deps) over `smoltcp 0.14.0` and `netstack3-core 0.1.0`.
- **Production T2/T8 (`cargo bench -p rvisor-kernel-net --bench t2_tcp_bench`, 3-run median):**
  - **Single-flow 64 KiB GSO bulk (closed T1 scratch-copy gap):** **83.34 Gbps** software 4-lane SIMD csum (**2.16x** over T1 prototype), **119.83 Gbps** offloaded csum; 64 B RTT **0.482 us p50** offloaded / **0.644 us p50** software.
  - **Multi-core 1,024 flows (32 shards, full wire-frame ingress + recv):** **116.05 Mpps (1.15 Tbps equiv.)** @ 32T (**16.93x** scaling, `< 1.8%` spread) — **10.8x** higher than 32-way sharded `smoltcp` (10.70 Mpps) and **12.3x** higher than 32-way sharded `netstack3-core` (9.42 Mpps).
  - **50,000 established connections (256 KiB lazy cap/dir):** **67.60 MiB RSS delta** (**51x** smaller than `netstack3-core`, **6.4x** smaller than `smoltcp`); incremental snapshot pause **0.221–0.255 ms p50** (1%–10% dirty) / **1.193 ms p50** (100% dirty).
  - **Egress port-block NAT (1,500 B TCP, bidirectional, RFC 1624 incremental csum):** **30.93–33.17 Mpps (371–398 Gbps)** single core.
  - **M8 schema upgrades @ 50k conns:** **17.72 us** (`V1 -> V2` additive), **0.407 ms** (`V2 -> V3` add-then-switch), **0.56 us** (`V3 -> V2` canary rollback).
  - **Conformance:** **71 ported gVisor packet-level TCP conformance tests** + 10 T2/T8/NAT acceptance tests passing permanently (0 `#[ignore]`).

### 2. T9 TLS 1.3 Warden/Worker Split (`crates/rvisor-kernel-net/docs/t9-production-benchmarks.md`, Linux 6.18.58)
- **Decision:** Production **Option A2** server-only RFC 8446 TLS 1.3 handshake + plain-data 120 B/216 B serializable record layer + lazy AEAD side-table rebuild backed solely by **`ring = "0.17"`** (5 normal Linux crates, 0 proc-macros, no CMake). (`rustls 0.23.46` was empirically disqualified because `dangerous_extract_secrets()` does not export `application_traffic_secret_N`, breaking post-migration `KeyUpdate`.)
- **Measured numbers (`cargo bench -p rvisor-kernel-net --bench tls_split`, 3-run median):**
  - Single-core 16 KiB AEAD (enc / dec): `TLS_AES_128_GCM_SHA256` **99.15 / 102.58 Gbps**, `TLS_AES_256_GCM_SHA384` **87.81 / 97.89 Gbps**, `TLS_CHACHA20_POLY1305_SHA256` **25.71 / 26.15 Gbps**.
  - 10,000 live TLS 1.3 conns: compact 120 B transient serialize **0.431 ms** (`43.1 ns/conn`), durable secret-zeroing strip **0.429 ms**, **lazy restore 0.928 ms** (vs **6.579–13.942 ms** eager, **6.8x–15.0x faster**).
  - Worker `CertificateVerify` hop: **70.1–79.8 us** in-proc / **149.9–163.3 us** over UDS IPC.
  - Live interop verified against `OpenSSL 3.0.13 s_client` across P-256, Ed25519, HRR, live migration, standby guard, and post-migration `KeyUpdate`.

### 3. T10 Egress Port-Block Allocation Strategy (`crates/rvisor-infra-edge/BENCHMARKS.md`, Linux 6.18.58)
- **Decision (M6 Decision 7):** Use `Placement-Time` for simple single-region bring-up (`<= 10k creates/s`), and **`Leased-Chunk+Detach`** in production at scale (strictly dominates `First-Flow`).
- **Measured headline (50,000 creates/s, 60 s lifetime, 60 s quarantine, 10% egress, 3-run median):**
  - `Placement-Time`: 3,274 IPv4s, 48.0 MB edge table, 0 extra consensus writes/s, 0 ms wait, 82.0 ns/op CPU.
  - `First-Flow`: 596 IPv4s, 4.8 MB edge table, 5,000 writes/s, +1.5/6.0 ms modeled wait, 9.4 ns/op CPU.
  - `Leased-Chunk+Detach`: **679 IPv4s** (4.8x less than Placement-Time), **0.39 MB edge table** (123x smaller), **112.9 writes/s** (44x less than First-Flow), **0 ms** wait, **0.7 ns/op** local lend CPU.

### 4. Switch, Edge & T3/T4 Microbenchmarks
- **`rvisor-worker-switch` (`crates/rvisor-worker-switch/BENCHMARKS.md`, Linux 6.18.58, 3-run median):**
  - `SharedMemNicPort` (`rvisor-ring`, PR `#85`): **8.644 Mpps / 103.73 Gbps** @ 1,500 B MTU (11.5x faster than `UnixNicPort`, 2.46x faster than mutex `InMemoryNicPort`), **219.12 Gbps** @ 64 KiB GSO (zero-alloc `recv_blocking_into`), **0.21 us p50** 64 B ping-pong RTT (145x faster than `UnixNicPort`), **5.77 us p50** live-move drain for 64 queued frames (`90.2 ns/frame`).
  - Local 64 KiB GSO forwarding: **321.86 Gbps** (`1,629 ns/frame`).
  - Cross-switch UDP GSO/GRO (32 KiB over `127.0.0.1:0`, canonical 48 B `RVTN` v2): **2,011.5 Mbps**; inter-region ChaCha20-Poly1305 (`1400 B`): **1,102.6 Mbps**.
  - Split-segment 2 KiB PQ TLS SNI check: **3.32 us/flow**; steady-state verdict: **93.9 ns/pkt**; 10k sandbox registration: **1.81 us/sandbox** (0 host netns/veth).
- **`rvisor-infra-edge` (`crates/rvisor-infra-edge/BENCHMARKS.md`, Linux 6.18.58, 3-run median):**
  - Stateless L3/L4 router (`route_internet_packet_fast`, 5M packets, 48 B `RVTN` v2): **16.751 Mpps / 166.174 Gbps** (`59.7 ns/pkt` at 1,240 B), **20.306 Mpps** (`49.2 ns/pkt` at 104 B).
  - Shared-IPv4 SNI TCP proxy (200 loopback conns, >2 KiB PQ ClientHello + PROXY v2 + 4 KiB splice): **468.5 us p50 / 676.3 us p99**.
- **T3/T4 `rvisor-kernel-net` (Linux 6.6.87 baseline):**
  - `AF_UNIX` `SOCK_STREAM` (32 MiB, 64 KiB chunks): **49.88 GiB/s** (`0.64 ms`); 10k-socket `SCM_RIGHTS` GC pause: **0.503 ms**; `NETLINK_ROUTE` dump: **0.23 us/dump**.
