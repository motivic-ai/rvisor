# Network Swath Status & Architecture

**Crates owned:** `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge` (all strictly `#![forbid(unsafe_code)]` across every crate root, test, benchmark, and evaluation harness)
**Permanent test suite on `main`:** 0 ignored tests across the 3 crates; the command that proves it is in `docs/roadmap/network.md` section 1, which is the current source of truth for state, in-flight work and next steps. This handbook keeps the longer history.

**Cross-swath tracking issues** (read at 2026-11-29 22:07Z; `docs/roadmap/network.md` section 6 is kept current):
- `#12` (`[to:control]`) — open: the worker registers each sandbox with the switch and hands the warden its NIC (PR `#486`, in review); `export_sandbox_state` / `import_sandbox_state` from the worker; `egress_block_used` in the exit record
- `#249` (`[to:kernel]`) — `NetSubsystem` and the switch NIC in the `rvisor-warden` binary: PR `#265`; kernel's reviewer asked for one blocking fix (an unbounded transmit queue when no NIC is attached), in progress (issue `#494`)
- `#278` (`[to:network]`) — `ServiceRouter` consumes the API's service auth and domain state: PR `#349`; the scoped router credential is issue `#433` (`[to:control]`)
- `#451`, `#481` (`[to:network]`) — the macOS build of `rvisor-infra-edge`; the Raft `OutcomeUnknown` doc line once PR `#434` merges
- `#192` (`[to:devex]`) — `cargo xtask bench net` runs `guest_tcp_3col` (PR `#345`); warden rows wait on `#265`
- `#356` (`[to:all]`) — `rvisor shell`: network's part is `eth0` through the real worker, internet egress (PR `#411`) and name resolution; none of it blocks the first prompt
- Closed: `#11`, `#13`, `#55`, `#101`, `#105` (endpoints and signer live), `#319`, `#373`

## Merged Packages & Deliverables

| Package | Crate(s) | Status | PR / Merge Commit |
|---|---|---|---|
| **T1** Stack evaluation (`smoltcp 0.14` vs `netstack3-core 0.1` vs custom table-backed stack) + `BENCHMARKS.md` | `rvisor-kernel-net` | **Merged** | PR `#64` (`7d2020d`) |
| **T2 / T8** Production columnar (`420 B/conn` V1), 4 KiB CoW extent-buffered, sharded (16 flow shards by default) TCP/IPv4/IPv6/UDP/ICMP stack, egress port-block NAT, split-SNI/Host guardrail, durable/transient snapshots, clone reset + `sandbox_epoch`, M8 schema upgrades (`V1->V2->V3` + rollback), `/proc/net`, 71 gVisor packet-level TCP conformance tests | `rvisor-kernel-net` | **Merged** | PR `#102` (`9f2836b`) |
| **T3** `AF_UNIX` + cycle collector (Hazard O:D11.4 safe) | `rvisor-kernel-net` | **Merged** | PR `#41` (`dbadae6`) |
| **T4** Route netlink, interfaces & Rule 6 one-file-per-item `sockopt/` codegen | `rvisor-kernel-net` | **Merged** | PR `#41` (`dbadae6`) |
| **T9 (Eval)** TLS 1.3 warden/worker split empirical verification & benchmarks | `rvisor-kernel-net` | **Merged** | PR `#45` (`d79e1b6`) |
| **T9 (Impl)** Production TLS 1.3 Option A2 handshake, 120 B/216 B serializable record layer, lazy AEAD restore, `KeyUpdate`, PROXY v2 & worker remote signer (`ring = "0.17"`) | `rvisor-kernel-net` | **Merged** | PR `#66` (`7b22edd`) |
| **T5 / T6 / L4** Virtual NIC ring protocol, worker switch & live-move cutover | `rvisor-worker-switch` | **Merged** | PR `#48` (`44ce19f`) |
| **T5 `rvisor-ring` Integration** `SharedMemNicPort` + `WardenShmNicHandle` + `StandbyWardenShmNic` + exact cursor `drain_unconsumed_from` + 3-transport benchmark | `rvisor-worker-switch` | **Merged** | PR `#85` (`006e60a`) |
| **T7 / T10 / L10** Stateless edge router, SNI proxy, resumable control streams, port-block allocator (Decision 7) & encrypted cross-region hairpin relay | `rvisor-infra-edge` | **Merged** | PR `#42` (`7c1403e`) |
| **Wire Harmonize + Benchmarks + #55** Canonical 48 B `RVTN` v2 tunnel across switch & edge, real UDP E2E test, Issue `#51` `BENCHMARKS.md` (switch & edge) | `rvisor-worker-switch`, `rvisor-infra-edge` | **Merged** | PR `#69` (`e4ba39c`) |
| **Issue `#101` Proxy Tier** Shared-address port-443 empirical evaluation (`(a)` pass-through vs `(b)` shared TLS vs `(c)` tenant-boundary router + `HAProxy 2.8.32` yardstick) & production replica-pool proxy tier (`proxy_tier.rs`, balancing policies, scale-from-zero hold, dual draining, domain isolation, ACME HTTP-01) | `rvisor-infra-edge` | **Merged** | PR `#131` (`e590a41`) |
| **Wave 3B M6 E2E Dataplane** All 7 full 3-crate M6 E2E dataplane demos (`NetStack` + `tls` <-> `SharedMemNicPort`/`Switch` <-> `EdgeUdpNode`/`SniProxyServer`), `m6_e2e_bench`, and consolidated `rvisor-kernel-net/BENCHMARKS.md` (incl. 6.18.58 T3/T4 re-run) | `rvisor-infra-edge`, `rvisor-kernel-net` | **Merged** | PR `#142` (`59394aa`) |
| **Pass 2: `EdgeUdpNode` Blocking-RX** Replaced 1 ms idle poll with 3 per-socket blocking `recv_from` threads + condvar cold-lookup holds (**19.0x live RTT speedup**: `2,216.64 us` -> `116.84 us` p50) | `rvisor-infra-edge` | **Merged** | PR `#155` (`f2d1aef`) |
| **Pass 2: Issue `#105` API Client & Async Signer** Pure-std HTTP/1.1 `ApiIngressDirectory` (TTL/negative cache, `directory_version`, live `ServicePool` reconciliation, `ReplicaState::Ready` `"ready"` compat), `AcmeChallengeLookup` + `AcmeHttp01Server::start_with_lookup`, `ApiReplicaWakeup`, `AsyncRemoteSignerPool` (RFC 8446 §4.4.3 prefix check + Hazard B:F4.3 per-tenant rate limiter), `HttpCertFetchClient` | `rvisor-infra-edge` | **Merged** | PR `#166` (`dee14b4`), PR `#169` (`6be6380`) |
| **Pass 2: Issue `#13` Part 1 (VFS/Epoll/Procfs Socket Seam)** `sockabi` Linux binary codecs (`sockaddr_{in,in6,un,nl}`, `msghdr`, `cmsghdr` `SCM_RIGHTS`/`SCM_CREDENTIALS`), `NetSubsystem` + `FileOps` for `INET_SOCKET`/`UNIX_SOCKET`/`NETLINK_SOCKET` with `EpollRegistry` `WaitQueue`s + `SCM_RIGHTS` `FileDescription` pin accounting + `/proc/net/*` & `/proc/sys/net/*` `AttrOps` (0 warnings in `rvisor-kernel-net`) | `rvisor-kernel-net` | **Merged** | PR `#171` (`2e63f52`) |
| **Pass 2: Event-Driven `WardenShmNicPump`** Object-safe `WardenNicDriver`, blocking `eventfd` RX batch thread + condvar-parked TX/timer thread, 64 KiB GSO, bounded `RingFull` recovery, `pause_for_snapshot()` preserving open rings for `drain_rx_from_checked`, arm64 `Release`/`Acquire` stats ordering | `rvisor-worker-switch` | **Merged** | PR `#179` (`b3d2ada`) |
| **Pass 2: Issue `#13` Part 2 (Kernel Socket/FD/Epoll Syscalls)** All 16 one-file-per-item socket syscalls + `read`/`write`/`writev`/`close`/`ioctl`/`fcntl`/`openat`/`open`/`epoll_*`/`poll`/`ppoll`, backwards-compatible `RunLoopServices`, blocking `WaitQueue` readiness + `connect(2)` `EINTR`, live musl-static x86-64 guest TCP round trip on `PtracePlatform` (50/50 tests passing, CI green on x86_64 & arm64) | `rvisor-kernel-sys` | **Merged** | PR `#183` (`d5581d0`) |
| **Pass 2: Full 4-Layer Live Guest TCP E2E & 3-Column `native \| runsc \| rvisor` Benchmark** `live_guest_4layer_e2e.rs` (`SeccompTrapPlatform`/`PtracePlatform`/`KvmPlatform` through `NetSubsystem+NAT` -> `WardenShmNicPump` -> `Switch` `RVTN` v2 HMAC -> `EdgeUdpNode` -> peer) + `guest_tcp_3col.rs` benchmark + `BENCHMARKS.md` §6 + Issue `#192` | `rvisor-infra-edge` | **Merged** | PR `#191` (`9eb231a`) |
| **UDP tunnel buffers** `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` via `socket2` on `UdpTunnelTransport` and `EdgeUdpNode` | `rvisor-worker-switch`, `rvisor-infra-edge` | **Merged** | PR `#218` (`666976e`) |
| **T10 replicated egress** `PortBlockStateMachine` + 3-node `ReplicatedPortBlockGroup`, live `rvisor-infra-api` E2E | `rvisor-infra-edge` | **Merged** | PR `#225` (`7882947`) |
| **`ServiceRouter`** production per-service tenant-boundary L7 router (TLS 1.3, PROXY v2, bearer gate, 4 policies, H2/gRPC/WebSocket, drain, autoscaler signals) | `rvisor-infra-edge` | **Merged** | PR `#228` (`93b58e8`) |
| **Issue `#210` service URLs** single-label generated URLs, `ServiceDomainRegistry` ownership proof + dangling tombstone, multi-cert SNI, `DEFAULT_SERVICE_AUTH_REQUIRED = true` | `rvisor-infra-edge` | **Merged** | PR `#235` (`0a18642`) |

## What Other Swaths Can Rely On (Merged on `main`)

### Canonical Addressing & Tunnel Wire Conventions (Aligned Across All 3 Crates)
- **Private sandbox IPv6 (bijective, zero allocation, invariant across moves, renumbered on clone):**
  - 128-bit address = `/48` private prefix (`fd00:7276:0000::/48`, configurable) + `job_id.shard` (16-bit big-endian) + `job_id.sequence` (64-bit big-endian).
- **Warden control endpoint IPv6 (exec/PTY, isolated from guest filters and sibling sandboxes):**
  - Separate `/48` control prefix (`fd00:7276:0001::/48`, configurable) + same 80-bit big-endian `JobId`.
  - Routed exclusively from authenticated edges; dropped by switches if originated by any sandbox.
- **Switch DNS proxy & local IPv4:**
  - Switch DNS proxy: `fd00:7276:0002::53` (IPv6) / `100.64.0.53` (IPv4), UDP/53 and TCP/53.
    A guest's resolver is told `nameserver fd00:7276:2::53` (one line of `/etc/resolv.conf` in its root). It resolves `<shard>-<seq>.rvisor.internal` for sandboxes on its own network, and with `rvisor-worker --net` that is every sandbox of the worker's tenant on the worker.
  - Fixed local IPv4 on every sandbox's `eth0`: `100.64.0.2/32`, translated beside the sandbox onto its egress port block(s).
  - Inbound flows accepted on a dedicated public address reply from that address directly (never translated through an egress block).
- **Canonical `RVTN` UDP tunnel protocol (PR `#69`, `N = 2` / `N - 1 = 1`):**
  - Fixed 48-byte little-endian `TunnelHeader`, 40-byte `MovedPayload`, 32-byte intra-region HMAC-SHA256 trailer, and 16-byte `AeadEnvelopePrefix` + RFC 8439 ChaCha20-Poly1305 AEAD envelope (64-byte AAD).

### `PlacementRecord::egress_block: u64` Encoding (T10)
Implemented identically in `rvisor_infra_edge::port_blocks::EgressBlock` and `rvisor_kernel_net::nat::EgressPortBlock`:
- Bits `63..32`: `public_ipv4` (big-endian `u32` octets)
- Bits `31..16`: `block_index: u16` (from `port_start = 1024`, default `64` ports/block = `1,008` blocks/IP)
- Bits `15..0`: `port_count: u16` (default `64`; `0` = unassigned)

### Worker & Control-Plane Contracts
- **Destinations no tenant rule can allow (issue `#527`):** `SwitchConfig::deny_egress(dest)` adds a destination, given as a `SocketAddr` (one port) or an `IpCidr` (every port); it also parses from strings such as `10.0.0.5:7000`, `10.0.0.0/8` or `[fd00::1]:7000`. The switch refuses these to every sandbox before the sandbox's policy, so no tenant CIDR rule and no learned DNS allowance can open them, whichever way the packet would leave (uplink or edge tunnel). It matches IPv4-mapped IPv6 as the IPv4 address, and counts the refusals in `SwitchStats::egress_denied_destination_drops`. The worker fills it with its own `--listen` address and the control-plane addresses it dials. The metadata, link-local, loopback and unspecified ranges are refused the same way, counted in `egress_protected_range_drops`: a tenant rule, however specific, can no longer open them. Only an operator can, through `SwitchConfig::special_egress_allow`.
- **`rvisor-worker --personality switch`:** `rvisor_worker_switch::run_cli(args: &[String]) -> Result<(), String>` is already wired into `rvisor-worker` (`04af93f`).
- **`rvisor-infra-edge` CLI:** `rvisor_infra_edge::run_cli(args: &[String]) -> Result<(), String>` supports `run`, `bench-t10`, `bench-router`, `bench-sni`.
- **`rvisor-worker --net [--net-tenant <id>] [--net-egress-block <ipv4>:<port>:<count>]...`:** the worker owns a `Switch`. Each warden job gets `eth0` through `--nic-socket`, registered at spawn and unregistered on exit. The tenant is the worker's `--net-tenant` (interim: one tenant per worker, not isolation) until `SpawnItem::tenant_id` lands.
- **Worker-authoritative switch registration:** Only `rvisor-worker` calls `Switch::{register_sandbox, unregister_sandbox, update_lease_deadline, export_sandbox_state, import_sandbox_state, begin_move_out, prepare_move_in, attach_moved_sandbox, on_worker_departed}`. Wardens supply nothing the switch trusts.
- **Shared-memory virtual NIC (`rvisor_worker_switch::shm_nic`, PR `#85`):** `SharedMemNicPort`, `WardenShmNicHandle`, `StandbyWardenShmNic` backed directly by `rvisor-ring` (`SCM_RIGHTS` + `SO_PEERCRED`, 64 KiB GSO/GRO, exact byte-cursor `drain_unconsumed_from` / `drain_rx_from_checked`, blue-green standby commit/rollback, `eventfd` wake).
- **Worker TLS remote signer (`rvisor_kernel_net::tls`, PR `#66`):** `WorkerRemoteSigner` + `RemoteSigner` (in-proc & UDS IPC). Private keys stay strictly inside `rvisor-worker` (keyed by `(JobId, CertId)`), behind a dedicated signing thread with per-job token bucket (Hazard B:F4.3) and strict RFC 8446 §4.4.3 98-byte context prefix validation (`[0x20; 64] || b"TLS 1.3, server CertificateVerify\0"`, total length `130` or `146` bytes).
- **Shared-address port-443 proxy tier (`rvisor_infra_edge::proxy_tier`, PR `#131`, aligned with `control` in `#105`):**
  - `IngressDirectory` and `ReplicaWakeup` traits ready to wire to `rvisor-infra-api`.
  - `DomainConfig` (strictly separates `apps_domain` single-label `<= 63 B` wildcard from `api_domain` / `console_domain`), `CustomDomainState::{PendingOwnership, Verified, Revoked}` (constant-time TXT verify + dangling-CNAME quarantine + `AcmeHttp01Server`), `ExposureMode::{SharedProxy, PublicIpv6, DedicatedUrl}`.
  - Named balancing policies (zero tenant code in proxy): `BalancingPolicy::{RoundRobin, LeastInFlight, BoundedConsistentHash, LeastLoadedReported}` with RAII `InFlightLease`.
  - `ScaleFromZeroCoordinator` (proxy ClientHello hold with coalesced wakeups, per-service/global conn & byte caps, explicit TLS fatal `internal_error` / HTTP `503 Retry-After`), dual graceful draining (`begin_replica_drain` + `StickyFrontBalancer` / `StickyTcpFrontBalancer`), `PerServiceTenantRouter`, and client IP preservation on every path (PROXY v2 + `PP2_TYPE_AUTHORITY`, anti-spoofing `X-Forwarded-For` + RFC 7239 `Forwarded`, native L3 on `PublicIpv6`).

### Kernel Seams (`rvisor-kernel-net`, Merged on `main`)
- `rvisor_kernel_net::stack::NetStack` (PR `#102`): Unified per-sandbox TCP/IPv4/IPv6/UDP/ICMP stack (`420 B/conn` V1 plain-data columns, 4 KiB CoW extent buffers, 16 flow-hash shards by default, egress port-block NAT, split-segment SNI/Host `DomainGuardrail`), `snapshot_transient`/`snapshot_durable`, `on_clone` (eager TCP reset preserving listeners & domain policy + `sandbox_epoch` bump + `epoll_needs_rescan` + deferred `DeferredActions` wakes), M8 chained schema upgrades (`V1 -> V2 -> V3` + rollback), and `/proc/net/*` + `/proc/sys/net/*` formatters (`procfs`).
- `rvisor_kernel_net::unix::UnixTable` (PR `#41`): `SOCK_STREAM`, `SOCK_DGRAM`, `SOCK_SEQPACKET`, `SCM_RIGHTS` (up to 253), `SCM_CREDENTIALS`, mark-and-sweep cycle collector preserving `blocker_pins > 0` (Hazard O:D11.4), `DeferredActions` draining wakes and foreign FD drops strictly outside locks, binary snapshot/restore.
- `rvisor_kernel_net::iface::InterfaceTable` & `rvisor_kernel_net::netlink` (PR `#41`): `lo` + `eth0`, IPv4/IPv6 routes, clone renumbering, `NETLINK_ROUTE` (`RTM_GETLINK`/`RTM_GETADDR`/`RTM_GETROUTE`).
- `rvisor_kernel_net::sockopt` (PR `#41`): 27 one-file-per-item options in `src/sockopt/` with build-time generated dispatch and compile-time duplicate `(level, optname)` rejection.
- `rvisor_kernel_net::tls` (PR `#66`): Production server-only RFC 8446 TLS 1.3 handshake (`HelloRetryRequest`, zero `NewSessionTicket`, bounded mid-handshake freeze), plain-data `SerializableTls13State` (`120 B` compact / `216 B` full), `Tls13RecordLayer` (bidirectional `KeyUpdate`, blue-green standby guard, durable secret stripping to `Reset`), `TlsConnTable` (lazy AEAD side-table expansion), and streaming PROXY protocol v2 + per-port `Terminate`/`Passthrough` router.

## Settled Decisions & Measured Benchmarks

All measurements below were repeated **3 times back-to-back** in optimized builds on **`Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, `/dev/kvm` rw, `rustc 1.100.0`** (full provenance, commands, `[min–max]` spreads, and raw logs live in each crate's `BENCHMARKS.md` and `docs/`). Hardware-dependent characteristics **not** verified on this machine: arm64 (Graviton) AES/NEON/16 KiB-page/128 B-cache-line behavior, bare-metal physical NIC / AF_XDP / kernel `UDP_SEGMENT` / `UDP_GRO` / `io_uring`, multi-socket NUMA, real WAN Raft quorum RTT, and multi-process OS-isolated `rvisor-warden` CLI runs (the 3-column live guest TCP benchmark in PR `#191` runs real musl-static guest ELFs on `SeccompTrapPlatform`/`KvmPlatform`/`PtracePlatform` against `runsc version release-20261123.2 --platform=systrap` in-process with real `memfd`+`eventfd` rings and loopback UDP tunnels).

### 1. T1 Stack Evaluation & T2/T8 Production Stack (`crates/rvisor-kernel-net/BENCHMARKS.md`, `docs/t1-stack-evaluation.md`, `docs/t2-t8-benchmarks.md`)
- **Decision:** Custom columnar plain-data (`420 B/conn` V1), 4 KiB CoW extent-buffered, sharded (16 flow shards by default) Rust TCP/IP stack (`#![forbid(unsafe_code)]`, zero external deps in the TCP/IP stack; `rvisor-kernel-net::tls` uses `ring = "0.17"`) over `smoltcp 0.14.0` and `netstack3-core 0.1.0`.
- **Production T2/T8 (`cargo bench -p rvisor-kernel-net --bench t2_tcp_bench`, 3-run median):**
  - **Single-flow 64 KiB GSO bulk (closed T1 scratch-copy gap):** **83.34 Gbps** software 4-lane SIMD csum (**2.16x** over T1 prototype), **119.83 Gbps** offloaded csum; 64 B RTT **0.482 us p50** offloaded / **0.644 us p50** software.
  - **Multi-core 1,024 flows (32 shards, full wire-frame ingress + recv):** **116.05 Mpps (1.15 Tbps equiv.)** @ 32T (**16.93x** scaling, `< 1.8%` spread) — **10.8x** higher than 32-way sharded `smoltcp` (10.70 Mpps) and **12.3x** higher than 32-way sharded `netstack3-core` (9.42 Mpps).
  - **50,000 established connections (256 KiB lazy cap/dir):** **67.60 MiB RSS delta** (**51x** smaller than `netstack3-core`, **6.4x** smaller than `smoltcp`); incremental snapshot pause **0.221–0.255 ms p50** (1%–10% dirty) / **1.193 ms p50** (100% dirty).
  - **Egress port-block NAT (1,500 B TCP, bidirectional, RFC 1624 incremental csum):** **30.93–33.17 Mpps (371–398 Gbps)** single core.
  - **M8 schema upgrades @ 50k conns:** **17.72 us** (`V1 -> V2` additive), **0.407 ms** (`V2 -> V3` add-then-switch), **0.56 us** (`V3 -> V2` canary rollback).
  - **T3/T4 (re-measured 3x on Linux `6.18.58` in `crates/rvisor-kernel-net/BENCHMARKS.md`):** `AF_UNIX` `SOCK_STREAM` (32 MiB, 64 KiB chunks) **52,494.7 MiB/s (`51.26 GiB/s`, `0.61 ms`)**; 10k-socket `SCM_RIGHTS` GC pause **0.510 ms**; `NETLINK_ROUTE` dump **0.23 us/dump**.

### 2. T9 TLS 1.3 Warden/Worker Split (`crates/rvisor-kernel-net/docs/t9-production-benchmarks.md`)
- **Decision:** Production **Option A2** server-only RFC 8446 TLS 1.3 handshake + plain-data 120 B/216 B serializable record layer + lazy AEAD side-table rebuild backed solely by **`ring = "0.17"`** (5 normal Linux crates, 0 proc-macros, no CMake). (`rustls 0.23.46` was empirically disqualified because `dangerous_extract_secrets()` does not export `application_traffic_secret_N`, breaking post-migration `KeyUpdate`.)
- **Measured numbers (`cargo bench -p rvisor-kernel-net --bench tls_split`, 3-run median):**
  - Single-core 16 KiB AEAD (enc / dec): `TLS_AES_128_GCM_SHA256` **99.15 / 102.58 Gbps**, `TLS_AES_256_GCM_SHA384` **87.81 / 97.89 Gbps**, `TLS_CHACHA20_POLY1305_SHA256` **25.71 / 26.15 Gbps**.
  - 10,000 live TLS 1.3 conns: compact 120 B transient serialize **0.431 ms** (`43.1 ns/conn`), durable secret-zeroing strip **0.429 ms**, **lazy restore 0.928 ms** (vs **6.579–13.942 ms** eager, **6.8x–15.0x faster**).
  - Worker `CertificateVerify` hop: **70.1–79.8 us** in-proc / **149.9–163.3 us** over UDS IPC.
  - Live interop verified against `OpenSSL 3.0.13 s_client` across P-256, Ed25519, HRR, live migration, standby guard, and post-migration `KeyUpdate`.

### 3. Issue `#101` Shared-Address Port-443 Proxy Tier (`crates/rvisor-infra-edge/BENCHMARKS.md`, `docs/proxy-tier-evaluation.md`)
- **Decision:** Composed **(a) + (c)** architecture (same-run benchmark on real TCP + TLS 1.3 + multiplexed HTTP/2 against **`HAProxy 2.8.32-6b68c81`**):
  - **Shared multi-tenant edge = Candidate (a) SNI Pass-Through + PROXY v2:** **311,483 req/s/core** (**5.1x** shared L7 `61,043 req/s/core`), matching HAProxy TCP SNI (`304,376 req/s/core`), `+122.8 us` vs `+127.7 us` warm p50, zero tenant plaintext or keys in the shared edge.
  - **Multiplexed HTTP/2 / gRPC replica pools = Candidate (c) Pass-Through Edge + Per-Service First-Party Router inside the tenant boundary:** cuts 8-replica load skew from **`8.00x` / `7/8` idle / `21.20 ms` p99** (1 H2 conn) and **`2.80x` / `17.07 ms` p99** (8 skewed conns) down to **`1.05x–1.09x` / `0/8` idle / `7.33–7.50 ms` p99** (matching HAProxy L7 `6.80–7.09 ms`) for only **`+87.1 us`** above `(b)`, keeping tenant plaintext/keys isolated and billing L7 CPU (`~60k req/s/core`) to the tenant boundary.
  - **Scale-from-zero:** Proxy-side ClientHello hold on shared IPv4 (`52.53 ms` p50 TTFB for 50 ms clone, 0 SYN RTOs, avoids RFC 6298 1s/3s/7s SYN backoff for >1s cold starts); Switch-side SYN hold on `PublicIpv6` (`52.26 ms`).
  - **Remote signer finding:** Synchronous `rustls::sign::Signer::sign` stalled a single Tokio worker (`-35%` conns/s: `3,039` vs `4,662 conns/s/core`); production remote signing over network hops must run asynchronously / on a dedicated pool.

### 4. T10 Egress Port-Block Allocation (`crates/rvisor-infra-edge/BENCHMARKS.md`)
- **Decision (M6 Decision 7):** `Placement-Time` for simple single-region bring-up (`<= 10k creates/s`), and **`Leased-Chunk+Detach`** in production at scale (strictly dominates `First-Flow`):
  - At 50,000 creates/s, 60 s life, 60 s quarantine, 10% egress (3-run median): **679 IPv4s** (vs 3,274 `Placement-Time`), **0.39 MB** edge table (vs 48.0 MB), **112.9 writes/s** (vs 5,000 `First-Flow`), **0 ms** wait, **0.7 ns/op** CPU.

### 5. Switch, Edge & Wave 3B Full 3-Crate M6 Dataplane Benchmarks
- **`rvisor-worker-switch` (`crates/rvisor-worker-switch/BENCHMARKS.md`):**
  - `SharedMemNicPort` (`rvisor-ring`, PR `#85`): **8.644 Mpps / 103.73 Gbps** @ 1,500 B MTU (**11.5x** `UnixNicPort`, **2.46x** mutex `InMemoryNicPort`), **219.12 Gbps** @ 64 KiB GSO (0-alloc `recv_blocking_into`), **0.21 us p50** 64 B ping-pong RTT (**145x** `UnixNicPort`), **5.77 us p50** live-move drain for 64 queued frames.
  - Local 64 KiB GSO forwarding: **321.86 Gbps**; cross-switch UDP GSO/GRO (`RVTN` v2 48 B): **2,011.5 Mbps**; inter-region ChaCha20-Poly1305: **1,102.6 Mbps**; 2 KiB PQ split-SNI: **3.32 us/flow**; steady-state verdict: **93.9 ns/pkt**; 10k sandbox registration: **1.81 us/sandbox** (0 host netns/veth).
- **`rvisor-infra-edge` (`crates/rvisor-infra-edge/BENCHMARKS.md`):**
  - Stateless L3/L4 router (`route_internet_packet_fast`, 48 B `RVTN` v2): **16.751 Mpps / 166.174 Gbps** (`59.7 ns/pkt` @ 1,240 B), **20.306 Mpps** (`49.2 ns/pkt` @ 104 B).
  - **Wave 3B 3-crate M6 E2E (`cargo bench -p rvisor-infra-edge --bench m6_e2e_bench`, 3-run median):**
    - Same-worker 64 KiB GSO bulk (`NetStack` <-> `SharedMemNicPort` <-> `Switch`): **35.65 Gbps** offloaded / **33.05 Gbps** software csum; cross-worker UDP `RVTN` v2 **2.40 Gbps** plain / **0.83 Gbps** HMAC-SHA256.
    - 3-crate 64 B TCP + NAT + `SharedMemNicPort` + `Switch` + `EdgeRouter` RTT: **2.67 us p50 / 7.73 us p99** in-proc; **116.84 us p50 / 209.34 us p99** over live `EdgeUdpNode` loopback (PR `#155`, `87cbc79` — **19.0x faster** than the initial `2,216.64 us` 1 ms poll baseline in the same run).
    - End-to-end live migration cutover pause (`NetStack` + TLS 1.3 + `SharedMemNicPort::drain_rx_from_checked` + lazy restore): **7.34 us p50** (1 conn, 16 queued RX) / **35.74 us p50** (64 conns, 64 queued RX).

### 6. End-to-End 3-Column Live Guest TCP Benchmark (`native Linux` | `gVisor runsc` | `rvisor`, PR `#191` / Issue `#192`)
- **Source & command:** `crates/rvisor-infra-edge/BENCHMARKS.md` (§6), commit `d1e21a8`, `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` (3 interleaved back-to-back trials executing ONE `#![no_main]` musl-static x86-64 guest ELF; comparator **`runsc version release-20261123.2 --platform=systrap`**).
- **Workload 1 — In-Sandbox Loopback TCP (`127.0.0.1`, 50+500×64 B RTT, 4 MiB bulk, strict apples-to-apples):**
  - `native Linux` (`6.18.58`): **11.06 us** p50 `[10.88–11.25]` | **30.48 us** p99 | **9,613.1 Mbps** (`1,146.0 MiB/s`)
  - `runsc` (`--platform=systrap --network=none`, gVisor Go netstack): **151.47 us** p50 `[105.29–232.02]` | **506.47 us** p99 | **135.3 Mbps** (`16.1 MiB/s`)
  - **`rvisor` (`SeccompTrapPlatform`)**: **23.24 us** p50 `[19.26–24.89]` (**6.5× faster than `runsc`**) | **66.14 us** p99 (**7.7× faster**) | **1,809.1 Mbps** (`215.7 MiB/s`, **13.4× faster** median, up to **7,602.0 Mbps / 56×** uncontended)
  - **`rvisor` (`KvmPlatform`)**: **66.95 us** p50 `[65.89–67.46]` (**2.3× faster**) | **133.63 us** p99 | **1,317.6 Mbps** (`157.1 MiB/s`, **9.7× faster**)
  - **`rvisor` (`PtracePlatform`)**: **198.53 us** p50 `[89.81–220.63]` | **321.72 us** p99 | **1,026.1 Mbps** (`122.3 MiB/s`, **7.6× faster**)
- **Workload 2 — External TCP Peer (20+200×64 B echo RTT, 2 MiB sent + 2 MiB echoed):**
  - `native Linux -> host TCP echo`: **78.81 us** p50 | **12,968.9 Mbps**
  - `runsc (--platform=systrap --network=host) -> host TCP echo`: **95.17 us** p50 | **1,087.3 Mbps**
  - **`rvisor 4-layer` (`SeccompTrapPlatform`, NAT + `WardenShmNicPump` + `Switch` `RVTN` v2 HMAC-SHA256 + `EdgeUdpNode` + peer `NetStack`)**: **313.54 us** p50 `[301.09–314.79]` | **407.48 us** p99 | **362.7 Mbps** (`~725 Mbps` bidirectional HMAC-SHA256)
  - **`rvisor 4-layer` (`KvmPlatform`)**: **296.35 us** p50 `[287.90–299.63]` | **388.10 us** p99 | **370.1 Mbps** (`~740 Mbps` bidirectional HMAC-SHA256)
- **Production sizing finding:** Default Linux `212 KiB` `net.core.rmem_default` on `std::net::UdpSocket` caused `+8,166` `Udp: RcvbufErrors` drops under uncapped 4 MiB TCP bursts; production `UdpTunnelTransport` / `EdgeUdpNode` sockets should configure multi-MiB `SO_RCVBUF`/`SO_SNDBUF` (or `io_uring`/AF_XDP).

### 7. Internet egress without privileges: the host-socket uplink (`rvisor_worker_switch::uplink`)

What it is. `HostSocketUplink` is an `EgressUplink`: when one is set on a `Switch`, every frame a
sandbox sends to the internet that passed source validation and the switch's egress policy goes to
it instead of the tunnel to an edge. One gateway thread runs one `mio` event loop. Per sandbox it
keeps a `NetStack` whose one listener takes any destination
(`NetStack::tcp_listen_any_destination`, never reachable from guest syscalls); a guest's SYN is
held while an ordinary host `TcpStream` connects to the address the guest dialled, and only then
does the stack complete the guest's handshake, so a destination that is refused, unreachable or
silent is never an accepted connection: all three reach the guest as a reset (`ECONNREFUSED`), the
last after `connect_timeout`, never as `ETIMEDOUT` or `EHOSTUNREACH`. Bytes are copied between the two sides,
each read only while the other has room. UDP uses one host socket per sandbox source port and
accepts replies only from addresses that source sent to. Replies go back through
`Switch::deliver_egress_return`, under the sandbox's lease fence and receive rate limit, to the
NIC of the sandbox that opened the flow. When the switch reports a sandbox gone (unregistered, or
its lease expired) the uplink resets that sandbox's host connections. No root, no `CAP_NET_ADMIN`/`CAP_NET_RAW`, no namespace.

Destinations. The switch's egress policy runs first (deny-all, CIDR and domain rules; domain rules
learn addresses from the DNS proxy's answers). The uplink then refuses, whatever the policy said:
loopback, unspecified, private (RFC 1918), carrier-grade NAT (`100.64/10`), link-local
(`169.254/16`, so the cloud metadata address), `192.0.0.0/24`, benchmarking (`198.18/15`), the
documentation ranges, `192.88.99.0/24`, `168.63.129.16` (a cloud platform's host service),
multicast, reserved and broadcast, any address this host owns (checked by binding it; an error
other than "address not available" counts as owned), and on the
IPv6 side `::/64` (IPv4-mapped, -compatible and -translated forms), NAT64, 6to4, Teredo, ULA,
link-local and multicast. It checks the address it is asked to connect to and that the host socket
connected to exactly that address. `HostUplinkConfig::deny` (CIDRs) is checked first: **an operator
must put the worker's own public address there when it sits behind 1:1 NAT** (it is not bound to an
interface, so the host-address check misses it), and any provider address outside the built-in
ranges. `HostUplinkConfig::allow` admits ranges explicitly, except loopback, unspecified and the
host's own addresses, which only an entry naming exactly that address (`/32`) admits.
`HostUplinkConfig::redirects` maps one dialled address to another (tests use it to reach loopback,
which a guest cannot dial itself). A SYN carrying FIN or RST is dropped.

Bounds. Flows in total (4096, lowered to half the process's descriptor limit; `stats().max_flows`
shows the cap in force, so raise `RLIMIT_NOFILE` for the worker), per tenant over all its sandboxes
on the worker (2048, and never more than half the total), and per sandbox inside that (256). Past
three quarters of the total, a tenant holding a quarter of an even split among the tenants present
gets no more, so no tenant, however many sandboxes it runs, can take the budget from another. A worker that runs one tenant can therefore open only half of `max_flows` through the uplink
(2048 by default, `stats().max_flows / 2` in general; 256 under a 1024-descriptor soft limit), so an
operator who runs one tenant raises `max_flows` and `max_flows_per_tenant` together.
UDP sockets: 64 per sandbox, one per source port; at that cap the idlest is closed for a new port.
A 30 s connect timeout covering the host connect and the guest's handshake, a 60 s UDP idle timeout,
4 MiB of frames queued per sandbox towards the gateway thread. Per flow, one 64 KiB chunk each way
beyond the stacks' buffers (the send buffer towards the sandbox is
`HostUplinkConfig::stack_send_buffer`, 256 KiB; receive up to 1 MiB), and host sockets with fixed
`SO_RCVBUF`/`SO_SNDBUF` (`host_recv_buffer`, `host_send_buffer`, 256 KiB each; no setting, 0
included, turns kernel autotuning back on: values below 4 KiB are raised to 4 KiB). The two costs
of a fixed size, which is why it is configuration: memory, where the kernel holds up to about twice
the setting per flow and direction, so at the defaults about 1 MiB per flow and about 4 GiB with
all 4096 flows stalled both ways, to be weighed against the host's `net.ipv4.tcp_mem` pressure
threshold (about 3.7 GiB on the development host); and throughput, where a flow's window is
bounded by the buffer, which by arithmetic, not measured, is about 20-40 Mbit/s per flow at a
100 ms round trip and 70-130 Mbit/s at 30 ms (autotuning would grow towards `tcp_rmem`'s maximum,
6 MiB on a stock kernel). On the loopback host leg of the benchmark the round trip is microseconds,
so none of this shows there. Established TCP flows have no idle bound and host sockets no
keepalive: a flow whose two ends both go silent holds its slot and two descriptors until the
sandbox leaves (ordinary NAT behaviour; the per-tenant cap bounds what one tenant can hold). The
gateway serves sandboxes round-robin, one flow each per turn. `stats().running` is false if the
gateway thread has stopped (alarm on it). A half-closed flow is closed when the other side resets or
times out. When a full NIC refuses a frame, the gateway offers it again after 1 ms, backing off to
64 ms (nothing tells it when the guest drains its ring), and the NIC's `rx_dropped_frames` counts
the refusal although the frame is not lost. An idle uplink blocks in one epoll wait: it wakes for its
sandboxes' frames, its sockets, the stacks' TCP timers, and a sweep every 5 s while it holds a sandbox. When a sandbox is unregistered or moves out, its host connections are reset.

What it does not do. Connections through it are terminated on this worker, so they do not survive a
sandbox moving to another worker (M6 demo 3): the production path that keeps the edge stateless is a
raw L3 uplink at the edge, behind the same `EgressUplink` seam, which needs privileges and public
addresses. IPv4 TCP and UDP only: IPv6 destinations (their frames are dropped) and ICMP (ping, which unprivileged would depend
on the host's `ping_group_range`) are not carried; IP fragments are dropped.

Enabling it where a worker builds its switch:

```rust
let uplink = rvisor_worker_switch::HostSocketUplink::attach(
    &switch, // Arc<Switch>, before sandboxes send
    rvisor_worker_switch::HostUplinkConfig::default(),
)?;
// The switch holds the uplink; keep `uplink` only for `uplink.stats()`.
```

The worker flags proposed for this (not wired yet; the worker's switch construction is on the
warden NIC branch): `--egress-uplink host` to attach it, `--egress-uplink-allow <cidr>` (repeatable;
`IpCidr` parses from a string) to admit a range, and `--egress-uplink-deny <cidr>`. The allow
flag's help text must warn that an allow entry skips the range check, so `0.0.0.0/0` admits the
cloud metadata address and every private network (only loopback, unspecified and the host's own
addresses stay refused). A worker without the flag keeps tunnelling to its edge.

Running it against the internet by hand (the `egress_fetch` example: guest `NetStack` behind the
switch and the uplink, `UdpUpstreamResolver` on the host's resolver, policy `allow_domains([name])`):

```sh
cargo run -p rvisor-worker-switch --example egress_fetch -- example.com
```

Numbers: `crates/rvisor-worker-switch/BENCHMARKS.md`, "Internet egress through the host-socket
uplink" (`cargo bench -p rvisor-worker-switch --bench egress_uplink_3col`, native | `runsc
--network=sandbox` | rvisor through the uplink).

## Next Steps

See `docs/roadmap/network.md` section 3 ("Next steps, in order").
