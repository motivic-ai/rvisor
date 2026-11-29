# Network Swath Status & Architecture

**Crates owned:** `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge`
**Cross-swath tracking issues:** `#11` (`[to:storage]` `rvisor-ring`), `#12` (`[to:control]` worker/log/API/membership), `#13` (`[to:kernel]` table/frames/fs/snapshot)

## Current Status

| Package | Crate | Status | PR / Branch |
|---|---|---|---|
| **T3** `AF_UNIX` + cycle collector | `rvisor-kernel-net` | **Merged** | PR `#41` (`dbadae6`) |
| **T4** Route netlink, interfaces & Rule 6 `sockopt/` codegen | `rvisor-kernel-net` | **Merged** | PR `#41` (`dbadae6`) |
| **T5 / T6 / L4** Virtual NIC ring protocol, worker switch & move cutover | `rvisor-worker-switch` | **Merged** | PR `#48` (`44ce19f`) |
| **T7 / T10 / L10** Stateless edge router, SNI proxy, resumable control streams, port-block allocator & hairpin relay | `rvisor-infra-edge` | **Merged** | PR `#42` (`7c1403e`) |
| **T9 (Eval)** TLS 1.3 warden/worker split verification & benchmarks | `rvisor-kernel-net` | **Merged** | PR `#45` (`d79e1b6`) |
| **T9 (Impl)** Production TLS 1.3 Option A2 handshake, serializable record layer & worker signer (`ring = "0.17"`) | `rvisor-kernel-net` | In flight | `net-t9-tls-impl` |
| **T1** Stack evaluation (`smoltcp 0.14` vs `netstack3-core` vs custom table-backed stack) | `rvisor-kernel-net` | In flight | `net-t1-eval` |
| **T2 / T8** Core TCP/IP/UDP/ICMP stack, egress NAT, durable/transient snapshots, gVisor TCP conformance | `rvisor-kernel-net` | Queued (after T1) | — |
| **Integration** Wire `rvisor-ring` shared-memory NIC transport + `rvisor-kernel-net <-> switch <-> edge` end-to-end tunnel harmonization | All 3 crates | Queued (after T2 & PR `#43`) | — |

## What Other Swaths Can Rely On (Merged on `main`)

### Canonical Addressing Conventions (Aligned Across All 3 Crates)
- **Private sandbox IPv6 (bijective, zero allocation, invariant across moves, renumbered on clone):**
  - 128-bit address = `/48` private prefix (`fd00:7276:0000::/48`, configurable) + `job_id.shard` (16-bit big-endian) + `job_id.sequence` (64-bit big-endian).
- **Warden control endpoint IPv6 (exec/PTY, isolated from guest filters and sibling sandboxes):**
  - Separate `/48` control prefix (`fd00:7276:0001::/48`, configurable) + same 80-bit big-endian `JobId`.
  - Routed exclusively from authenticated edges; dropped by switches if originated by any sandbox.
- **Switch DNS proxy & local IPv4:**
  - Switch DNS proxy: `fd00:7276:0002::53` (IPv6) / `100.64.0.53` (IPv4), UDP/53 and TCP/53.
  - Fixed local IPv4 on every sandbox's `eth0`: `100.64.0.2/32`, translated beside the sandbox onto its egress port block(s).
  - Inbound flows accepted on a dedicated public address reply from that address directly (never translated through an egress block).

### `PlacementRecord::egress_block: u64` Encoding (T10)
Implemented in `rvisor_infra_edge::port_blocks::EgressBlock::{to_placement_u64, from_placement_u64}`:
- Bits `63..32`: `public_ipv4` (big-endian `u32` octets)
- Bits `31..16`: `block_index: u16` (from `port_start = 1024`, default `64` ports/block = `1,008` blocks/IP)
- Bits `15..0`: `port_count: u16` (default `64`; `0` = unassigned)

### Bundle Entrypoints & Worker/Control Contracts
- `rvisor_worker_switch::run_cli(args: &[String]) -> Result<(), String>` is merged and ready for `rvisor-worker --personality switch`.
- `rvisor_infra_edge::run_cli(args: &[String]) -> Result<(), String>` is merged for local and regional edge runs.
- **Worker-authoritative switch registration:** Only `rvisor-worker` calls `Switch::{register_sandbox, unregister_sandbox, update_lease_deadline, export_sandbox_state, import_sandbox_state, begin_move_out, prepare_move_in, attach_moved_sandbox, on_worker_departed}`. Wardens supply nothing the switch trusts.
- **Worker TLS remote signer (T9):** Private keys stay inside `rvisor-worker` (keyed by `(job_id, cert_id)`), behind a dedicated signing queue with per-job token bucket and RFC 8446 §4.4.3 98-byte context prefix validation (`[0x20; 64] || b"TLS 1.3, server CertificateVerify\0"`, total length `130` or `146` bytes).

### Kernel Seams (`rvisor-kernel-net`, Merged on `main`)
- `rvisor_kernel_net::unix::UnixTable` (`SOCK_STREAM`, `SOCK_DGRAM`, `SOCK_SEQPACKET`, `SCM_RIGHTS` up to `253`, `SCM_CREDENTIALS`, mark-and-sweep cycle collector preserving `blocker_pins > 0` under Hazard O:D11.4, `DeferredActions` draining wakes and foreign FD drops strictly outside locks, binary snapshot/restore).
- `rvisor_kernel_net::iface::InterfaceTable` & `rvisor_kernel_net::netlink` (`lo` + `eth0`, IPv4/IPv6 routes, clone renumbering, `NETLINK_ROUTE` `RTM_GETLINK`/`RTM_GETADDR`/`RTM_GETROUTE`).
- `rvisor_kernel_net::sockopt` (27 one-file-per-item options in `src/sockopt/` with build-time generated dispatch and compile-time duplicate `(level, optname)` rejection).

## Settled Decisions & Measured Benchmarks

All measurements below were run on **Linux `6.6.87.2-microsoft-standard-WSL2` x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, `rustc 1.100.0`** in `--release` profile. Hardware-dependent characteristics not verified on this machine: arm64 (Graviton) AES/NEON throughput, bare-metal NIC / AF_XDP PPS, and multi-node WAN Raft quorum RTT.

### 1. T9 TLS 1.3 Warden/Worker Split (`crates/rvisor-kernel-net/docs/t9-tls-split-evaluation.md`)
- **Decision:** Adopt **Option A2** (minimal server-only RFC 8446 TLS 1.3 handshake + plain-data 120 B/216 B serializable record layer + lazy AEAD side-table rebuild) backed by **`ring = "0.17"`** (5 normal crates, zero proc-macros, no CMake).
- **Why not `rustls` secret extraction (Option A1):** Verified empirically against `rustls 0.23.46`: `dangerous_extract_secrets()` / `dangerous_into_kernel_connection()` export only derived AEAD `(key, iv)` — **not** `application_traffic_secret_N` — so migrated connections cannot perform RFC 8446 §4.6.3 `KeyUpdate`; buffered `ServerConnection` drops trailing partial ciphertext in its private deframer; `KeyLog` goes stale on pipelined `[Finished][KeyUpdate]`.
- **Measured numbers:**
  - Server handshake incl. remote Ed25519 worker channel hop: Option A2 (`ring`) **`140.0 us` p50 / `206.1 us` p99** vs Option A1 `rustls(aws-lc-rs)` `134.5 / 227.9 us` (UDS IPC adds `~90 us`).
  - Single-core 16 KiB record-layer throughput (enc / dec): `aws-lc-rs` AES-128-GCM **169.9 / 120.6 Gbps**, `ring` AES-128-GCM **84.6 / 98.5 Gbps**, `rustcrypto` `aes-gcm` 13.8 / 14.0 Gbps, zero-dep `#![forbid(unsafe_code)]` ChaCha20-Poly1305 **4.9 / 6.1 Gbps** (`ring` is 15x–20x faster than zero-dep).
  - 10,000 live TLS connections: transient serialize **0.90 ms** (120 B compact) / **1.19 ms** (216 B full), durable secret-zeroing strip **0.93 ms**, **lazy restore 0.89 ms** (vs 13.4 ms eager AEAD expansion).
  - Interop verified live with both `rustls::ClientConnection` and `OpenSSL 3.0.13 s_client` across transient migration + bidirectional `KeyUpdate`.

### 2. T10 Egress Port-Block Allocation Strategy (`crates/rvisor-infra-edge/docs/t10-port-block-benchmark.md`)
- **Decision (M6 Decision 7):** Support `Placement-Time` for simple single-region bring-up (`<= 10k creates/s`), and use **`Leased-Chunk+Detach`** (workers lease 32-block chunks from membership, lend locally at 0 consensus cost, detach to group only on move/drain) as the production strategy at scale. `First-Flow` is strictly dominated by `Leased-Chunk+Detach`.
- **Measured numbers (50,000 creates/s, 60 s lifetime, 60 s quarantine, 10% egress):**
  - `Placement-Time`: 3,274 IPv4s, 48.0 MB edge table, 0 extra consensus writes/s, 0 ms first-flow wait, 86.5 ns/op CPU.
  - `First-Flow`: 596 IPv4s, 4.8 MB edge table, 5,000 consensus writes/s, +1.5/6.0 ms modeled consensus wait, 10.0 ns/op CPU.
  - `Leased-Chunk+Detach`: **679 IPv4s** (4.8x less than Placement-Time), **0.39 MB edge table** (123x smaller), **112.9 writes/s** (44x less than First-Flow), **0 ms** first-flow wait, **0.7 ns/op** local lend CPU.

### 3. Dataplane & Kernel Net Microbenchmarks
- **T3 `AF_UNIX` `SOCK_STREAM` (32 MiB, 64 KiB chunks):** **49.88 GiB/s** (`0.64 ms`).
- **T3 10,000-socket `SCM_RIGHTS` GC pause (8k live + 2k in 1,000 2-node cycles):** **0.503 ms**.
- **T4 `NETLINK_ROUTE` dump latency:** **0.23 us/dump**.
- **T6 `rvisor-worker-switch` local 64 KiB GSO forwarding:** **346.55 Gbps** (`1.51 us/frame`).
- **T6 cross-switch UDP GSO/GRO (32 KiB frames over `127.0.0.1:0`):** **4.96 Gbps**; inter-region ChaCha20-Poly1305 (`1400 B`): **1.71 Gbps**.
- **T6 split-segment 2 KiB PQ TLS SNI check:** **2.24 us/flow**; steady-state remembered-verdict check: **70.1 ns/pkt**.
- **T6 sandbox registration (10,000 sandboxes, 0 host netns/veth):** **0.93 us/sandbox** (`9.31 ms` total).
- **T7 `rvisor-infra-edge` stateless L3/L4 router (single core, 5M packets):** **16.58 Mpps / 164.5 Gbps** (`60.3 ns/pkt` at 1,240 B), **20.00 Mpps** (`50.0 ns/pkt` at 104 B).
- **T7 shared-IPv4 SNI TCP proxy (`200` loopback conns, >2 KiB PQ ClientHello + PROXY v2 + 4 KiB splice):** **425 us p50 / 656 us p99**.

*(T1 stack evaluation and T2/T8 TCP/IP stack numbers will be added as `net-t1-eval` and Wave 2 complete.)*
