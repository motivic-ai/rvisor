# Network Swath Status & Architecture

**Crates owned:** `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge` (all strictly `#![forbid(unsafe_code)]` across every crate root, test, benchmark, and evaluation harness)
**Permanent test suite on `main`:** 0 ignored tests across the 3 crates (`cargo test -p rvisor-kernel-net -p rvisor-worker-switch -p rvisor-infra-edge` and `cargo xtask check`). See `docs/roadmap/network.md` for live Phase 2 priorities, in-flight PRs, decisions, and traps; this handbook documents the merged contracts and history other swaths rely on.

**Cross-swath tracking issues** (updated 2026-11-30 against `origin/main` `42bd35ab`):
- `#799` (`[to:control]`) — Phase 2 alignment: SVID mTLS (`#954`), `AttachProxy` (`#938`), and `RegionState::Blackout` (`#919`) merged on `main`; `StandbySwitch` (`#707`) wired into `rvisor-worker` live `SCM_RIGHTS` upgrade remains
- `#12` (`[to:control]`) — open: `rvisor-worker --net` (`#486`, merged); `SpawnItem::tenant_id` + `--egress-uplink host` (`#977`, in review); `export_sandbox_state` / `import_sandbox_state` across switch restarts/moves, `egress_block_used` in exit record
- `#192` (`[to:devex]`) — `cargo xtask bench net` runs `guest_tcp_3col` (`#345`) with `rvisor-warden` binary rows (`#334`, merged)
- `#356` (`[to:all]`) — `rvisor shell`: network's part is `eth0` through the real worker (`#486`, merged), `/etc/resolv.conf` (`#986`, merged), unprivileged internet egress (`#411` + `#977`), and M6 Demo 1
- Closed: `#11`, `#13`, `#55`, `#101`, `#105`, `#278`, `#319`, `#373`, `#429`, `#433` (`#692`/`#684`), `#451` (`#517`), `#481` (`#656`), `#524` (`#566`), `#527` (`#535`), `#550` (`#549`), `#800` (`#922`/`#986`), `#930`, `#931`, `#969`, `#970`, `#1059`

## Merged Packages & Deliverables

| Package | Crate(s) | Status | PR / Merge Commit |
|---|---|---|---|
| **T1** Stack evaluation (`smoltcp 0.14` vs `netstack3-core 0.1` vs custom table-backed stack) + `BENCHMARKS.md` | `rvisor-kernel-net` | **Merged** | PR `#64` (`7d2020d`) |
| **T2 / T8** Production columnar (`420 B/conn` V1), 4 KiB CoW extent-buffered, 16-shard TCP/IPv4/IPv6/UDP/ICMP stack, egress port-block NAT, split-SNI/Host guardrail, durable/transient snapshots, clone reset + `sandbox_epoch`, M8 schema upgrades (`V1->V2->V3` + rollback), `/proc/net`, 71 gVisor packet-level TCP conformance tests | `rvisor-kernel-net` | **Merged** | PR `#102` (`9f2836b`) |
| **T2 Recovery, Autotuning & GSO** Per-flow TX ordering + SACK holes (`#303`), RACK-TLP + window scale (`#357`), monotonic TSval (`#471`), loopback drain past 64 frames (`#507`), burst-drop recovery without RTOs + PAWS (`#548`), send-buffer autotuning + `SO_SNDBUF`/`SO_RCVBUF` locking (`#501`), delayed-ACK MSS counting fixing 7.8x GSO download stall (`#610`) | `rvisor-kernel-net` | **Merged** | `#303`, `#357`, `#471`, `#507`, `#548`, `#501`, `#610` (`db972713`) |
| **T3** `AF_UNIX` + cycle collector (Hazard O:D11.4 safe) + concurrent stress endpoint-leak fix (`#566`) | `rvisor-kernel-net` | **Merged** | PR `#41` (`dbadae6`), `#566` (`4a0131f0`) |
| **T4** Route netlink, interfaces & Rule 6 one-file-per-item `sockopt/` codegen | `rvisor-kernel-net` | **Merged** | PR `#41` (`dbadae6`) |
| **T9 (Eval & Impl)** Production TLS 1.3 Option A2 handshake, 120 B/216 B serializable record layer, lazy AEAD restore, `KeyUpdate`, PROXY v2 & worker remote signer (`ring = "0.17"`) | `rvisor-kernel-net` | **Merged** | PR `#45` (`d79e1b6`), `#66` (`7b22edd`) |
| **VFS/Epoll/Procfs Socket Seam, Syscalls & Warden Attach (`#13`, `#249`)** `sockabi`, `NetSubsystem`, `FileOps`, `EpollRegistry` `WaitQueue`s, `/proc/net` + `/proc/sys/net`, 16 one-file-per-item socket syscalls in `rvisor-kernel-sys`, and `rvisor-warden` `--nic-socket` / `tx_queue` drop-tail bound (`#265`) | `rvisor-kernel-net`, `rvisor-kernel-sys`, `rvisor-warden` | **Merged** | PR `#171` (`2e63f52`), `#183` (`d5581d0`), `#265` (`a5f2e658`) |
| **M8 Network Upgrade Primitives** `rvisor-kernel-table` schema descriptors + `V1->V2->V3` / `V3->V2` TCP rollback upgrades (`#722`), and `StandbySwitch` side-by-side `AF_UNIX`/`SCM_RIGHTS` NIC handover (`#707`) | `rvisor-kernel-net`, `rvisor-worker-switch` | **Merged** | PR `#722` (`33868636`), `#707` (`c03e44b0`) |
| **T5 / T6 / L4** Virtual NIC ring protocol (`SharedMemNicPort` / `WardenShmNicHandle` / `StandbyWardenShmNic` over `rvisor-ring`), event-driven `WardenShmNicPump` & `Switch::run`, tenant isolation, non-overridable protected/denied egress (`#535`), `ring::hmac` `RVTN` v2 tunnel (`#311`), 4 MiB buffers (`#218`), `UDP_SEGMENT` TX offload (`#549`) | `rvisor-worker-switch` | **Merged** | `#48`, `#69`, `#85`, `#179`, `#218`, `#310`, `#311`, `#342`, `#535`, `#549` (`6ad8569c`) |
| **Unprivileged Internet Egress (`HostSocketUplink`)** Per-sandbox terminating gateway on fixed-buffer host sockets behind `EgressUplink`, tenant/sandbox flow caps, SSRF/metadata/host-address refusal, `egress_uplink_3col` | `rvisor-worker-switch` | **Merged** | PR `#411` (`862ed642`) |
| **T7 / T10 / L10 / L11** Stateless `EdgeRouter` + `EdgeUdpNode` (`UDP_GRO`/`UDP_SEGMENT` `#549`, batched RX + opt-in `SO_REUSEPORT` `#348`), replicated port-block group on Raft (`RequestId` idempotency `#352`, `OutcomeUnknown` `#656`, 3-node failover bench `#666`), replicated IPv4 address-pool draining + M11 cross-region live evacuation E2E (`#725`), ChaCha20-Poly1305 inter-region relay with per-instance nonces (`#324`), resumable `control_stream.rs`, macOS build (`#517`) | `rvisor-infra-edge` | **Merged** | `#42`, `#155`, `#225`, `#318`, `#324`, `#348`, `#352`, `#517`, `#549`, `#656`, `#666`, `#725` (`66a971cb`) |
| **Proxy Tier & Production `ServiceRouter` (`#101`, `#210`, Step 6)** Shared SNI pass-through + per-service tenant-boundary L7 `ServiceRouter`, unified `tenant--env--app--member` labels (`#592`), API ingress/auth/signer client (`#166`, `#349`), known-host seeding + backoff (`#605`), WebSocket revocation closure (`#641`), remote-signer bench (`#650`), full `service-router` CLI with scoped router tokens, remote-signed TLS 1.3, host checks, and scale-from-zero (`#684`) | `rvisor-infra-edge` | **Merged** | `#131`, `#166`, `#228`, `#235`, `#349`, `#592`, `#605`, `#641`, `#650`, `#684` (`402e1a32`) |
| **Wave 3B M6 E2E & 3-Column Yardstick** 7 full 3-crate M6 E2E demos (`#142`), 4-layer live guest TCP E2E + `guest_tcp_3col` (`native \| runsc \| rvisor`, `#191`), two-machine `m7i.xlarge` `multihost_tunnel` GSO/GRO (`#550` / `#549`) & native arm64 Neoverse-V1 run (`#373` / `#398`) | `rvisor-infra-edge`, `rvisor-kernel-net`, `rvisor-worker-switch` | **Merged** | `#142`, `#191`, `#368`, `#398`, `#509`, `#549` (`6ad8569c`) |

## What Other Swaths Can Rely On (Merged on `main`)

### Canonical Addressing & Tunnel Wire Conventions (Aligned Across All 3 Crates)
- **Private sandbox IPv6 (bijective, zero allocation, invariant across moves, renumbered on clone):**
  - 128-bit address = `/48` private prefix (`fd00:7276:0000::/48`, configurable) + 80-bit big-endian `JobId` (`job_id.shard` 16-bit BE + `job_id.sequence` 64-bit BE).
- **Warden control endpoint IPv6 (exec/PTY, isolated from guest filters and sibling sandboxes):**
  - Separate `/48` control prefix (`fd00:7276:0001::/48`, configurable) + same 80-bit big-endian `JobId`.
  - Routed exclusively from authenticated edges; dropped by switches if originated by any sandbox.
- **Switch DNS proxy & local IPv4:**
  - Switch DNS proxy: `fd00:7276:0002::53` (IPv6) / `100.64.0.53` (IPv4), UDP/53 and TCP/53.
  - Fixed local IPv4 on every sandbox's `eth0`: `100.64.0.2/32`, translated beside the sandbox onto its egress port block(s).
  - Inbound flows accepted on a dedicated public address reply from that address directly (never translated through an egress block).
- **Canonical `RVTN` UDP tunnel protocol (PR `#69`, `N = 2` / `N - 1 = 1`; `UDP_SEGMENT`/`UDP_GRO` on by default via `#549`):**
  - Fixed 48-byte little-endian `TunnelHeader`, 40-byte `MovedPayload`, 32-byte intra-region HMAC-SHA256 trailer, and 16-byte `AeadEnvelopePrefix` + RFC 8439 ChaCha20-Poly1305 AEAD envelope (64-byte AAD).

### `PlacementRecord::egress_block: u64` Encoding (T10)
Implemented identically in `rvisor_infra_edge::port_blocks::EgressBlock` and `rvisor_kernel_net::nat::EgressPortBlock`:
- Bits `63..32`: `public_ipv4` (big-endian `u32` octets)
- Bits `31..16`: `block_index: u16` (from `port_start = 1024`, default `64` ports/block = `1,008` blocks/IP)
- Bits `15..0`: `port_count: u16` (default `64`; `0` = unassigned)

### Worker & Control-Plane Contracts
- **Destinations no tenant rule can allow (`#535` / `#527`):** `SwitchConfig::deny_egress(dest)` refuses operator-specified `SocketAddr` or `IpCidr` destinations before any tenant policy or DNS-learned allowance, on both uplink and tunnel paths (matching IPv4-mapped IPv6 as IPv4). Metadata, link-local, loopback, and unspecified ranges are likewise refused unless explicitly opened via `SwitchConfig::special_egress_allow`.
- **`rvisor-worker --personality switch`:** `rvisor_worker_switch::run_cli(args: &[String]) -> Result<(), String>` is wired into `rvisor-worker`.
- **`rvisor-infra-edge` CLI:** `rvisor_infra_edge::run_cli(args: &[String]) -> Result<(), String>` supports `run`, `service-router` (full scoped router token + remote-signed TLS 1.3 + host check + scale-from-zero, `#684`), `bench-t10`, `bench-router`, `bench-sni`.
- **Worker-authoritative switch registration:** Only `rvisor-worker` calls `Switch::{register_sandbox, unregister_sandbox, update_lease_deadline, export_sandbox_state, import_sandbox_state, begin_move_out, prepare_move_in, attach_moved_sandbox, on_worker_departed}`. Wardens supply nothing the switch trusts.
- **Shared-memory virtual NIC (`rvisor_worker_switch::shm_nic`, `#85`):** `SharedMemNicPort`, `WardenShmNicHandle`, `StandbyWardenShmNic` backed directly by `rvisor-ring` (`SCM_RIGHTS` + `SO_PEERCRED`, 64 KiB GSO/GRO, exact byte-cursor `drain_unconsumed_from` / `drain_rx_from_checked`, blue-green standby commit/rollback, `eventfd` wake).
- **Worker TLS remote signer (`rvisor_kernel_net::tls`, `#66`):** `WorkerRemoteSigner` + `RemoteSigner` (in-proc & UDS IPC). Private keys stay strictly inside `rvisor-worker` (keyed by `(JobId, CertId)`), behind a dedicated signing thread with per-job token bucket (Hazard B:F4.3) and strict RFC 8446 §4.4.3 98-byte context prefix validation.
- **Shared-address port-443 proxy tier & `ServiceRouter` (`rvisor_infra_edge::{proxy_tier, service_router, service_domains}`, `#131`, `#228`, `#235`, `#592`, `#605`, `#641`, `#684`):**
  - Unified service hostname label `tenant--env--app--member` (`service_domains::format_service_label`, `#592`), `DEFAULT_SERVICE_AUTH_REQUIRED = true`, startup known-host seeding + bounded failing-host backoff (`#605`), WebSocket disconnect on token revocation/expiry (`#641`), scoped router token auth against `rvisor-infra-api` (`#684`).
  - `DomainConfig`, `CustomDomainState::{PendingOwnership, Verified, Revoked}`, `AcmeHttp01Server`, `BalancingPolicy::{RoundRobin, LeastInFlight, BoundedConsistentHash, LeastLoadedReported}`, `ScaleFromZeroCoordinator`, dual graceful draining, PROXY v2 + `X-Forwarded-For`/`Forwarded`.
- **Replicated IPv4 pool draining & cross-region live evacuation (`rvisor_infra_edge::port_blocks`, `#725`):**
  - `ReplicatedPortBlockGroup` supports `RequestId`-idempotent mutations (`RaftError::OutcomeUnknown` safe, `#656`), IPv4 address-pool draining (refusing new leases while tracking active/quarantined blocks until empty), and cross-region hairpin relay cutover + emptiness verification (`tests/m11_region_evacuation_e2e.rs`).
- **Resumable control streams (`rvisor_infra_edge::control_stream`, `#42`):**
  - Byte-offset-resumable `(session_id, client_ack_offset, server_ack_offset)` exec/PTY stream router over `fd00:7276:0001::/48 + JobId`, ready to bind to `rvisor-infra-svid` direct-attach tickets (`#799`).

### Kernel Seams (`rvisor-kernel-net`, Merged on `main`)
- `rvisor_kernel_net::stack::NetStack` (`#102`, `#303`, `#357`, `#471`, `#501`, `#507`, `#548`, `#610`): Unified per-sandbox TCP/IPv4/IPv6/UDP/ICMP stack (`420 B/conn` V1 plain-data columns, 4 KiB CoW extent buffers, 16 flow-hash shards by default, egress port-block NAT, split-segment SNI/Host `DomainGuardrail`), `snapshot_transient`/`snapshot_durable`, `on_clone`, M8 chained schema upgrades (`V1 -> V2 -> V3` + rollback), and `/proc/net/*` + `/proc/sys/net/*` formatters (`procfs`).
- `rvisor_kernel_net::unix::UnixTable` (`#41`, `#566`): `SOCK_STREAM`, `SOCK_DGRAM`, `SOCK_SEQPACKET`, `SCM_RIGHTS` (up to 253), `SCM_CREDENTIALS`, mark-and-sweep cycle collector preserving `blocker_pins > 0` (Hazard O:D11.4), `DeferredActions`, binary snapshot/restore.
- `rvisor_kernel_net::iface::InterfaceTable` & `rvisor_kernel_net::netlink` (`#41`): `lo` + `eth0`, IPv4/IPv6 routes, clone renumbering, `NETLINK_ROUTE` (`RTM_GETLINK`/`RTM_GETADDR`/`RTM_GETROUTE`).
- `rvisor_kernel_net::sockopt` (`#41`, `#501`): 27 one-file-per-item options in `src/sockopt/` with build-time generated dispatch and compile-time duplicate `(level, optname)` rejection.
- `rvisor_kernel_net::tls` (`#66`): Production server-only RFC 8446 TLS 1.3 handshake, `SerializableTls13State` (`120 B` compact / `216 B` full), `Tls13RecordLayer` (bidirectional `KeyUpdate`, blue-green standby guard, durable secret stripping), `TlsConnTable` (lazy AEAD restore), PROXY v2 + per-port `Terminate`/`Passthrough`.

## Settled Decisions & Headline Measured Benchmarks

Full provenance, exact commands, machine specs, `[min–max]` spreads, and raw outputs live in `crates/rvisor-kernel-net/BENCHMARKS.md`, `crates/rvisor-worker-switch/BENCHMARKS.md`, and `crates/rvisor-infra-edge/BENCHMARKS.md`.

- **T1/T2/T8 stack (`t2_tcp_bench`, x86-64):** `116.05 Mpps` @ 32T (`10.8x` `smoltcp`, `12.3x` `netstack3-core`); `67.60 MiB` RSS @ 50k conns (`51x` smaller than `netstack3-core`); `0.221–1.193 ms` snapshot pause; `83.34–119.83 Gbps` single-flow GSO; `30.93–33.17 Mpps` single-core NAT; `17.72 us` / `0.407 ms` / `0.56 us` M8 schema upgrades @ 50k conns; `51.26 GiB/s` `AF_UNIX` stream.
- **T9 TLS 1.3 split (`tls_split`, x86-64):** `99.15 / 102.58 Gbps` AES-128-GCM; `0.431 ms` serialize / `0.928 ms` lazy restore @ 10k conns (`6.8–15.0x` faster than eager); `OpenSSL 3.0.13` interop verified.
- **Proxy tier & `ServiceRouter` (`#101`, `service_router_bench`, `auth_wake_bench`):** Shared SNI pass-through `311,483 req/s/core` (`5.1x` shared L7, matches `HAProxy 2.8`); `ServiceRouter` warm H2 p50 `341.6 us` (vs `HAProxy` `358.2 us`), TLS 1.3 CPS `4,524.3/s/core`, 8-replica skew `8.00x -> 1.08x`; `0 us` idle auth CPU, `0/127,200` refused wakes.
- **T10 egress port blocks (`bench-t10`):** `Leased-Chunk+Detach` at 50k creates/s uses `679` IPv4s (vs `3,274`), `0.39 MB` edge table (vs `48.0 MB`), `112.9` writes/s (vs `5,000`), `0 ms` wait.
- **Switch & Virtual NIC (`nic_ring_bench`, `switch_loop_bench`, `egress_uplink_3col`):** `SharedMemNicPort` `103.73–219.12 Gbps` (`0.21 us p50` RTT, `11.5x` UDS); event-driven `Switch::run` `0.000%` idle CPU @ 100 sandboxes, `9.4–11.0 Gbps` bulk; `HostSocketUplink` connect p50 `245 us` (vs `runsc` `351 us`), `4.2 Gbit/s` up / `1.1 Gbit/s` down.
- **Two-machine `m7i.xlarge` `RVTN` v2 tunnel with `UDP_SEGMENT` / `UDP_GRO` (`#550`, `#549`):** **4.38 [4.06–4.41] Gbit/s** (**90.5%** of native UDP `4.84` Gbit/s, up from `2.38` Gbit/s baseline), loss **0.00% [0.00–0.81%]** (vs `6.03%`), switch CPU `3.28 -> 1.92` and edge CPU `3.27 -> 1.72` s/GB.
- **3-column live guest TCP (`guest_tcp_3col`, quiet x86-64 `c8i.2xlarge` nested KVM `#1059` vs `runsc release-20261123.2 --platform=systrap`):** Loopback `rvisor-warden (SeccompTrap)` **15.74 us** p50 / **6,497.0 Mbps** (vs `runsc` **48.79 us** / **163.5 Mbps**; native **3.20 us** / **34,321.2 Mbps**); Layer 2 `rvisor (SeccompTrap)` **69.64 us** / **3,982.0 Mbps** beats `runsc --network=sandbox` (**98.59 us** / **3,793.5 Mbps**) on both RTT and bulk; `rvisor-warden` Layer 2 **92.73 us** / **3,406.8 Mbps** (`SeccompTrap`) and **120.04 us** / **1,943.2 Mbps** (nested `Kvm`); Layer 4 full HMAC-SHA256 **133.55 us** / **1,745.2 Mbps** (`SeccompTrap`), **`0 / 0`** retransmits across every row. `l2_wakeup_bench` (`#1059` Cell 1) settles `WardenNicPumpConfig::rx_spin = 0` as the dense default (`30.12 us` p50, `0.090%` idle, `7.27%` trickle vs `31.88%` at `25 us` spin) with `rx_spin = 25 us` (`4.71 us` p50) as the latency opt-in. `EdgeTunNode` M6 Demo 3 (`live_tun_egress_and_move`, `#1059` Cell 3) passed **3 / 3** in `0.28s` on AWS Linux `7.0.0-1018-aws`.
- **Unprivileged internet egress (`rvisor_worker_switch::uplink`, `#411`):**
  ```rust
  let uplink = rvisor_worker_switch::HostSocketUplink::attach(
      &switch, // Arc<Switch>, before sandboxes send
      rvisor_worker_switch::HostUplinkConfig::default(),
  )?;
  ```
  Run manually against the internet with `cargo run -p rvisor-worker-switch --example egress_fetch -- example.com`. Proposed worker flags (to be wired on top of `#486`): `--egress-uplink host`, `--egress-uplink-allow <cidr>`, `--egress-uplink-deny <cidr>` (allow skips built-in range checks except loopback/unspecified/host-owned; operators behind 1:1 NAT must put the worker's public IP in `--egress-uplink-deny`).

## Next Steps

See `docs/roadmap/network.md` section 3 ("Phase 2 Roadmap (Next Steps, in order)").
