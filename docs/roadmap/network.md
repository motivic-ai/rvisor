# Network Swath Roadmap

Crates owned: `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge` (all `#![forbid(unsafe_code)]` in crate roots, tests and benches). Updated on 2026-12-01 against `origin/main` at `3e67bf19` (**Phase 2 complete + Phase 3 Waves 6–7 merged**); sections 2, 3c, 5 and 6 were refreshed after the `#1362` scrum at `9781c6f9`; pull request numbers are the source for anything this file summarises, and `docs/swaths/network.md` is the handbook other swaths read.

Every number below was measured on one shared x86-64 host (AMD Ryzen 9 9950X3D, 16 cores / 32 threads, Ubuntu 24.04 under WSL2, Linux 6.18, nested KVM) unless a line says otherwise. The host is loaded by other swaths' builds, so absolute latencies move between runs; each `BENCHMARKS.md` section carries its own command, commit, raw output and spread.

---

## 1. State on `main`

No network-crate test is `#[ignore]`d. Proof for everything in this section: `cargo test -p rvisor-kernel-net -p rvisor-worker-switch -p rvisor-infra-edge` and `cargo xtask check`.

**What a guest can do today.** A stock Ubuntu 24.04 guest under the real `rvisor-worker --net --egress-uplink host` + `rvisor-warden` stack (`#265`, `#486`, `#534`, `#977`, `#986`, `#1174`, `#1175`, all merged) opens TCP/UDP/ICMP/`AF_UNIX`/netlink sockets, reads `/proc/net` and `/etc/resolv.conf` (`100.64.0.53` / `fd00:7276:2::53`), resolves upstream DNS via `SystemUpstreamResolver` (`#1175`), runs `apt-get update`, installs packages, and performs TLS 1.3 HTTPS requests (**1,075.4 ms** vs `runsc` **1,607.3 ms**, **1.49× faster** hermetic; **16.24 s** vs `runsc` **16.27 s** real-internet), isolates cross-tenant sandboxes by `SpawnItem::tenant_id` (`#977`), talks over `lo` and `eth0` -> `Switch` -> `RVTN` tunnel -> `EdgeUdpNode` / `EdgeTunNode` (`#701`), and survives both M8 `RVHO` live warden handover (`#922`) and `rvisor-worker` `U5` live switch upgrade via `StandbySwitch` (`#707`, `#1100`) with zero TCP resets. On gVisor's 17-binary `--preset net-sockets` conformance suite (`3e67bf19`, after Phase 3 Waves 6–7 `#1285`, `#1287`, `#1309`, `#1321`), `rvisor` passes **3,693 / 4,323 (85.4%)** subtests — **98.3% (3,565 / 3,628)** of every subtest that passes natively on the host, exceeding native Linux total (`3,628 / 4,323`, `83.9%`) by `+65` and **+890 subtests ahead of `runsc` (`2,803 / 4,323`, `64.8%`)** in faster wall time (`35.65s` vs `37.23s` native vs `39.27s` `runsc`); across the full 96-binary `--category net` suite (`11,373` subtests), Wave 7 lifted `rvisor` to **36/96 binaries passing (+10)** and **6,003 passing subtests (+207, -468 failures)**. Edge SVID mTLS 1.3 (`#954`), direct-attach `AttachProxy` (`#938`), unplanned `RegionState::Blackout` cutover (`#919`), `rvisor-warden` 3-col rows (`#334`, `#1101`), and 2-host `guest_tcp_3col` (`#887`) are all on `main`.

- **Stack (`rvisor-kernel-net`; PRs `#41`, `#64`, `#102`, `#171`, `#265`, `#303`, `#357`, `#471`, `#501`, `#507`, `#548`, `#566`, `#610`, `#722`, `#892`, `#979`, `#1099`, `#1101`, `#1103`, `#1136`, `#1138`, `#1166`, `#1175`, `#1201`, `#1285`, `#1287`, `#1309`, `#1321`).** Own columnar TCP/IPv4/IPv6/UDP/ICMP stack (decision 1): 420 B per connection, 4 KiB copy-on-write extent buffers, 16 flow shards by default, egress port-block NAT, split-SNI/Host guardrail, transient and durable snapshots with TCP clock-base rebasing (`#892`), clone reset, `rvisor-kernel-table` schema descriptors and `V1 -> V2 -> V3` / `V3 -> V2` rollback upgrades (`#722`), `tx_queue` drop-tail bound at 4096 frames counted in `eth0` `tx_drop` + `ENETUNREACH` without NIC (`#265`), RFC 5961 §7 challenge-ACK rate limiting & serialized per-flow loopback drain (`#892`), opt-in RFC 9406 HyStart++ (`#1138`), and 71 ported gVisor TCP conformance tests plus Waves 1–7 `net-sockets` & `--category net` parity (`#979`, `#1099`, `#1103`, `#1136`, `#1166`, `#1175`, `#1201`, `#1285`, `#1287`, `#1309`, `#1321`: non-blocking TCP `connect`/`shutdown`/`listen`, `TCP_MAXSEG`, UDP `MSG_ERRQUEUE`/`IPV6_RECVERR`/dual-stack, ICMP ping options & cmsgs, `SOCK_RAW` `EPERM`, `AF_UNIX` autobind/coalescing/listener-close reset). `AF_UNIX` (stream, datagram, seqpacket, `SCM_RIGHTS`, cycle collector, endpoint-leak fix `#566`, autobind & post-FD coalescing `#1309`), route netlink (trailing `NLMSG_DONE` framing, `RTM_NEWADDR`/`RTM_DELADDR`, `RTM_NEWROUTE`/`RTM_DELROUTE`, `RTM_NEWRULE`/`RTM_DELRULE`/`RTM_GETRULE`, `RTM_SETLINK` noop suppression, `LookupAllAddrOrder`, caller-PID auto-bind `#1321`, `RTMGRP_LINK`/`IPV4_IFADDR`/`IPV6_IFADDR`/`IPV4_ROUTE`/`IPV6_ROUTE` multicast + `ENOBUFS`, `#1201`, `#1285`), 57 Rule-6 one-file-per-item socket options (`#41`, `#501`, `#1166`, `#1175`, `#1287`, `#1321`), `/proc/net` (exact 150-byte `/proc/net/tcp` header `#1309`), and `/proc/sys/net`. Socket, fd, epoll and poll syscalls are in `rvisor-kernel-sys` (`#183`, `#1090`, `#1103`), and `rvisor-warden` attaches `NetSubsystem`, `/proc/net`, `/etc/resolv.conf` (`#986`), deadline-driven `warden-net-timers` (`#534`), and `--nic-socket` (`#265`, `#1101`).
  - **Loss recovery, autotuning & GSO:** SACK recovery resends only lost holes (`#303`); RACK-TLP (RFC 8985) runs on every ACK (`#357`); timestamps are monotonic per connection (`#471`) and rebased across host clocks on snapshot restore (`#892`); loopback delivery drains past 64 frames (`#507`) with per-flow serialization (`#892`); burst-drop recovery at a bounded queue completes without RTOs + Linux PAWS (`#548`); TCP send-buffer autotuning with `SO_SNDBUF`/`SO_RCVBUF` locking (`#501`); delayed-ACK MSS-segment counting eliminates the 7.8x GSO download stall (`#610`); opt-in RFC 9406 HyStart++ compared across 6 variants and kept off by default (`#1138`, decision 15). Benchmarks: `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench` (`crates/rvisor-kernel-net/BENCHMARKS.md`).
- **TLS 1.3 warden/worker split (`rvisor-kernel-net::tls`; PRs `#45`, `#66`, `#922`).** Server-only RFC 8446 handshake on `ring` (decision 2), serialisable record layer (120 B / 216 B), lazy AEAD restore, `KeyUpdate`, PROXY v2, worker remote signer, and M8 `RVHO` blue-green standby commit/rollback guard (`#922`). `cargo test -p rvisor-kernel-net --test acceptance_t9` (live `openssl s_client` interop in `crates/rvisor-kernel-net/eval/t9-tls`), `cargo bench -p rvisor-kernel-net --bench tls_split`.
- **Virtual NIC and worker switch (`rvisor-worker-switch`; PRs `#48`, `#69`, `#85`, `#179`, `#218`, `#310`, `#311`, `#342`, `#411`, `#486`, `#531`, `#535`, `#549`, `#707`, `#898`, `#977`, `#1100`, `#1175`).** `SharedMemNicPort` / `WardenShmNicHandle` / `StandbyWardenShmNic` over `rvisor-ring` (decision 5), `WardenShmNicPump` with inline TX (`rx_spin = 0` default, `rx_spin = 25 us` opt-in, decision 14) and explicit RX stop wake, event-driven `Switch::run` (decision 9), worker-authoritative `Switch::register_sandbox` keyed by real `SpawnItem::tenant_id` (`#977`), tenant isolation, non-overridable protected/operator-denied destinations (`SwitchConfig::deny_egress`, `#535`), egress policy (CIDR, domain rules with split-SNI reassembly), DNS proxy with `SystemUpstreamResolver` host-resolv forwarding (`#1175`) and learned allowances, `RVTN` v2 UDP tunnel with `ring::hmac` MAC, 4 MiB buffers, and `UDP_SEGMENT` TX batching on by default (`#549`, decision 11), move-out / move-in hooks, `StandbySwitch` live self-upgrade with `SCM_RIGHTS` NIC handover wired into `rvisor-worker` `U5` (`#707`, `#1100`), `rvisor-worker --personality switch`, and the hardened unprivileged `HostSocketUplink` gateway (`7.3–9.0 Gbit/s` download, `0` retransmits, 7/8 small-tenant flow reserve, health signal, prompt lease reset, UDP admission-before-evict, `#411`, `#898`, `#977`, decision 10). Benchmarks: `nic_ring_bench`, `l2_wakeup_bench`, `tunnel_mac_bench`, `switch_loop_bench`, `egress_uplink_3col`.
- **Edge (`rvisor-infra-edge`; PRs `#42`, `#131`, `#142`, `#155`, `#166`, `#225`, `#228`, `#235`, `#288`, `#318`, `#324`, `#348`, `#349`, `#352`, `#368`, `#509`, `#517`, `#549`, `#592`, `#605`, `#641`, `#650`, `#656`, `#666`, `#684`, `#701`, `#725`, `#887`, `#919`, `#938`, `#954`).** Stateless L3/L4 `EdgeRouter`, `EdgeUdpNode` (`UDP_GRO`/`UDP_SEGMENT` on by default `#549`, MAC verified before router lock, optional `SO_REUSEPORT` reactors), and safe `tappers`-based `EdgeTunNode` (`#701`, decision 12); replicated port-block group on `rvisor-infra-log`'s Raft with idempotent `RequestId` (`#352`), `RaftError::OutcomeUnknown` (`#656`), replicated IPv4 address-pool draining + M11 cross-region live evacuation E2E (`#725`), and 3-node cross-process failover benchmark (`#666`); ChaCha20-Poly1305 inter-region relay with per-sender-instance nonces (`#324`, trap 11) and unplanned `RegionState::Blackout` eviction + epoch fencing (`#919`); per-connection X.509-SVID mTLS 1.3 with zero-drop two-loop key rotation on internal links (`#954`); shared-address SNI pass-through proxy tier and per-service `ServiceRouter` (decisions 3, 6, 7, 13) with unified `tenant--env--app--member` labels (`#592`), startup known-host seeding + bounded failing-host backoff (`#605`), open WebSocket closure on token revocation/expiry (`#641`), env-supplied `RemoteSigner` benchmark mode (`#650`), and full `service-router` CLI wiring (`#684`); `AttachProxy` wired to `rvisor-infra-svid::AttachTicketVerifier` + resumable `(session_id, offset)` `control_stream` (`#938`); macOS build restored (`#517`). Benchmarks: `m6_e2e_bench`, `service_router_bench`, `auth_wake_bench`, `multihost_tunnel`, `edge_tunnel_rx`, `portblock_failover`.
- **End-to-end yardsticks (`#191`, `#334`, `#887`, `#1101`, `#1175`).**
  - `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` (wrap in `timeout 1200`): one static guest, columns native Linux over veth | `runsc --network=sandbox` | rvisor Layers 1–4 + `rvisor-warden` binary rows (`#334`, `#1101`) + 2-host mode (`#887`). `cargo xtask bench net` (devex, `#345`) runs it unchanged.
  - `crates/rvisor-warden/tests/m6_demo1_ubuntu_apt.rs` (`#1175`, `crates/rvisor-warden/BENCHMARKS.md`): hermetic CI test + 3-column (`native | runsc | rvisor`) stock Ubuntu 24.04 `apt-get` + TLS 1.3 HTTPS benchmark (**1,075.4 ms** vs `runsc` **1,607.3 ms** hermetic = **1.49× faster**; **16.24 s** vs **16.27 s** real-internet).
- **Hardware runs recorded on `main`:**
  - **Two-host `m7i.xlarge` tunnel GSO/GRO run (issue `#550`, PR `#549`, `crates/rvisor-infra-edge/BENCHMARKS.md` §14):** **4.38 [4.06-4.41] Gbit/s** vs `base` 2.38 [1.68-2.79] Gbit/s (**90.5%** of native UDP 4.84 Gbit/s), datagram loss **0.00% [0.00-0.81%]** vs 6.03% (7 of 9 trials 0.00%), switch CPU 3.28 -> 1.92 s/GB and edge CPU 3.27 -> 1.72 s/GB.
  - **Two-host `c7i.xlarge` real-NIC `guest_tcp_3col` run (issue `#930`, `crates/rvisor-infra-edge/BENCHMARKS.md` §15, `9e836b29`):** rvisor Layer 4 (`SeccompTrapPlatform`, RVTN v2 HMAC-SHA256, MSS 1448) **467.34 us** `[381.26–554.77]` 64 B echo RTT p50 (vs native Linux jumbo MSS 8949 **438.83 us** `[377.47–613.13]`) and **933.9 Mbps** `[892.6–1,401.1]` 2 MiB echo goodput, **0** retransmits, **0** SHM drops, **0** UDP drops across 3 trials.
  - **Three-host `c7i.large` real-NIC Raft `port_block_failover` run (issue `#931`, `crates/rvisor-infra-edge/BENCHMARKS.md` §16, `9e836b29`):** `election_ms=200.35`, **271.60 ops/s** steady-state (`3.70 ms` p50 / `4.08 ms` p99 commit on `gp3` EBS), hard `SIGKILL` failover **158.80 ms** (`4.09 ms` p50 / `4.58 ms` p99 post-failover), `double_alloc_count=0`, `idempotent_ok=true`.
  - **Two-host native arm64 `c7g.xlarge` `multihost_tunnel` run (issue `#969`, `crates/rvisor-infra-edge/BENCHMARKS.md` §17, `37be950f`):** default `UDP_SEGMENT` + `UDP_GRO` (`spin`) hits **3.50 [3.12–4.17] Gbit/s** (2.36× baseline `1.48 Gbit/s`) and **117.73 [116.25–118.33] us** 64 B RTT p50 (+19.56 us over native UDP `98.17 us`), cutting edge CPU `5.28 -> 2.28 s/GB`; production `Switch::run` delivers **3.28 [3.13–3.29] Gbit/s** and **124.33 [123.38–124.53] us** p50 RTT at `1.91 s/GB` switch CPU.
  - **Two-host `c7i.xlarge` real-NIC `service_router_bench` remote TLS 1.3 signer run (issue `#970`, `crates/rvisor-infra-edge/BENCHMARKS.md` §18, `37be950f`):** `RemoteSigner` (`workers=4`, 0.30 ms inter-VM hop) sustains **3,545.7 [3,511.2–3,547.5] new TLS 1.3 + H2 conns/s** per router thread (81.5% of local key `4,353.2 conns/s`) at **4.44 [4.34–4.51] ms** p50 (+0.90 ms vs `3.54 ms` local key) and **7.18 ms** p99 with **0** signer errors across all 1,200 handshakes (settles Made Decision 13).
  - **Quiet x86-64 nested-KVM `c8i.2xlarge` run (issue `#1059`, PR `#1097`, `6fa6f10f`, Granite Rapids Intel Xeon 6975P-C, `Linux 7.0.0-1018-aws`):**
    - **Cell 1 (`l2_wakeup_bench`, `crates/rvisor-worker-switch/BENCHMARKS.md`, settles Made Decision 14):** `inline TX` (`rx_spin = 0`) hits **30.12 us** p50 RTT, **0.090%** idle CPU, and **7.27%** trickle CPU across 100 pumps vs **4.71 us** p50 RTT and **31.88%** trickle CPU (`4.4x` cost) at `rx_spin = 25 us`; 100 idle pumps require `1,436` FDs (`ulimit -n 16384`).
    - **Cell 2 (`guest_tcp_3col`, `crates/rvisor-infra-edge/BENCHMARKS.md` §19):** `rvisor-warden (SeccompTrap)` loopback **15.74 us** / **6,497.0 Mbps** (vs `runsc --platform=systrap` **48.79 us** / **163.5 Mbps**); `rvisor` Layer 2 (`SeccompTrap`) **69.64 us** / **3,982.0 Mbps** beats `runsc --network=sandbox` (**98.59 us** / **3,793.5 Mbps**) on both RTT and bulk; `rvisor-warden` Layer 2 **92.73 us** / **3,406.8 Mbps** (`SeccompTrap`) and **120.04 us** / **1,943.2 Mbps** (nested `Kvm`); `rvisor` Layer 4 HMAC-SHA256 **133.55 us** / **1,745.2 Mbps** (`SeccompTrap`) and **177.99 us** / **1,488.0 Mbps** (nested `Kvm`); **`0 / 0`** retransmits across every row.
    - **Cell 3 (`EdgeTunNode` M6 Demo 3, `crates/rvisor-infra-edge/BENCHMARKS.md` §20):** `live_tun_egress_and_move` **3 passed; 0 failed** in `0.28s` on real Linux kernel `/dev/net/tun`.
  - **Native arm64 Neoverse-V1 micro-benchmarks (issue `#373`, PR `#398`):** `t2_tcp_bench`, `tls_split`, `nic_ring_bench`, `tunnel_mac_bench`, `l2_wakeup_bench`, `m6_e2e_bench` recorded under "Native arm64 Run" in the three crates' `BENCHMARKS.md`.

---

## 2. In flight

Checked on 2026-12-01 after the `#1362` scrum. The Wave 7 docs PR named here before merged as `#1332`. Open network work, all of it from section 3c:

- `#1400` per-job policy bytes (`NetPolicySpec` v1) and destination port matching in the switch.
- `#1404` held-request depth on the edge wake, and hold outcome counters.
- Branch `network/worker-attach-policy` (no PR yet, stacked on `#1400`): `WorkerNet::attach` installs a job's policy bytes; golden vectors for SDK encoders.

**Correction to section 1.** "Real-worker networking" there means `eth0`, same-worker peers and internet egress. On `main` the real worker's switch (`WorkerNet::start`, `crates/rvisor-worker/src/net.rs`) binds its tunnel socket to loopback and is given empty location and alias directories, and `rvisor local up` starts no edge. So on the real stack there is no sandbox-to-sandbox traffic across workers, no ingress from an edge to a sandbox port, and no private DNS. The switch, tunnel and edge code for these is tested in-process only. Tracked in `#1421`.

---

## 3. Phase 2 Roadmap — Complete

All 9 Phase 2 steps are complete and merged on `main`:

1. **~~Drain Phase 1 backlog and give real-worker sandboxes `eth0` + internet egress.~~ — Done (`#334`, `#486`, `#534`, `#701`, `#977`, `#986`, devex `#1174`, closes `#1002`).**
   - Real-worker sandboxes register on `Switch` keyed by `SpawnItem::tenant_id` with cross-tenant isolation, receive `/etc/resolv.conf` (`100.64.0.53` / `fd00:7276:2::53`) via `ExtentFs` copy-up (`#986`), and reach external IPv4 TCP/UDP hosts via `rvisor-worker --egress-uplink host` (`#977`), enabled by default in `rvisor local up --worker real` (`#1174`).
2. **~~M6 Demo 1 through the real stack in 3 columns (`native | runsc | rvisor`) + warden timer & 3-col rows.~~ — Done (`#334`, `#534`, `#1175`, closes `#1001`).**
   - `warden-net-timers` (`#534`) delivers zero idle network wakeups; `guest_tcp_3col` (`#334`, `#1101`) publishes `rvisor-warden` binary rows; `m6_demo1_ubuntu_apt.rs` (`#1175`) runs stock Ubuntu 24.04 `apt-get update`, package install, and TLS 1.3 HTTPS through `rvisor-worker` + `rvisor-warden` + `SystemUpstreamResolver` in CI (`~5.5 s`), and `crates/rvisor-warden/BENCHMARKS.md` records the 3-column benchmark (**1,075.4 ms** vs `runsc` **1,607.3 ms** hermetic = **1.49× faster**; **16.24 s** vs **16.27 s** real-internet).
3. **~~Multi-host real-NIC benchmarks & initial rented-hardware runs.~~ — Done (`#887`, `#930`, `#931`, `#969`, `#970`, `#1059` / `#1097`).**
   - All four initial hardware cells are completed and recorded in `BENCHMARKS.md`, settling Made Decisions 13 and 14 (`RemoteSigner` 3,545.7 conns/s/thread; `rx_spin = 0` dense default; nested-KVM 3-col `guest_tcp_3col`; Linux `/dev/net/tun` `EdgeTunNode` M6 Demo 3). Bare-metal KVM and 10–25 Gbit/s runs move to Phase 3 Step 1 pending hardware availability (`#229`).
4. **~~M8 live upgrade end-to-end integration: warden `RVHO` handover and worker `SCM_RIGHTS` switch handover.~~ — Done (`#707`, `#722`, `#922`, `#1100`, closes `#799` & `#800`).**
   - `rvisor-warden` carries `NetSubsystem`, `TlsConnTable` standby guard, `StandbyWardenShmNic` FDs, and `#722` `V1 -> V2 -> V3` schema upgrades across `RVHO` blue-green handover (`#922`), and `rvisor-worker` wires `StandbySwitch` (`#707`) into live `U5` upgrade (`#1100`) with zero dropped TCP/TLS connections and clean fault rollback.
5. **~~Direct interactive attach (`rvisor shell`) via `rvisor-infra-edge::control_stream`.~~ — Done (`#938`, `#799`).**
   - `AttachProxy` verifies short-lived signed tickets via `rvisor-infra-svid::AttachTicketVerifier` and streams resumable `(session_id, offset)` exec/PTY traffic directly over `fd00:7276:0001::/48 + JobId`, bypassing `rvisor-infra-api` on the data path.
6. **~~Per-connection mTLS 1.3 X.509-SVIDs (`rvisor-infra-svid`) on internal network links.~~ — Done (`#954`, `#799`).**
   - `rvisor-infra-edge` authenticates internal API, `ReplicatedPortBlockGroup` Raft peer, and inter-region control links with SPIFFE X.509-SVIDs and zero-drop two-loop key rotation.
7. **~~Autonomous per-region cells (`JobId` `region_id` bits) and unplanned Region Blackout cutover.~~ — Done (`#919`, `#799`).**
   - Bijective 80-bit `JobId` regional IPv6 routing, immediate dead-origin relay eviction on `RegionState::Blackout`, and epoch-fenced rejection of stale packets from resurrected regions.
8. **~~gVisor socket syscall conformance suite in `rvisor-conformance` (3 columns).~~ — Done (`#903`, `#979`, `#1099`, `#1103`, `#1136`, `#1166`, `#1175`, `#1201`, closes `#980`).**
   - Lifted `--preset net-sockets` from `1,250 / 4,323` (`28.9%`) to **`3,635 / 4,323` (`84.1%`)** on committed `main` (`104ba17e`) — **97.8% (`3,548 / 3,628`) of natively-passing subtests**, beating native Linux total (`3,628`) and **`+841` subtests ahead of `runsc` (`2,794 / 4,323`, `64.6%`)** in `37.16s` wall time (full progression & 17-binary table in `crates/rvisor-kernel-net/BENCHMARKS.md`).
9. **~~TCP, `HostSocketUplink`, and Layer 2 performance & hardening hills.~~ — Done (`#892`, `#898`, `#1101`, `#1138`).**
   - `#892`: TCP clock-base snapshot rebasing, RFC 5961 §7 challenge-ACK rate limiting, serialized per-flow loopback drain + snapshot preservation.
   - `#898`: `HostSocketUplink` 7/8 small-tenant flow reserve, `stats().running` health signal, prompt lease-expiry reset, UDP admission-before-evict, and post-`#610` `egress_uplink_3col` (`7.3–9.0 Gbit/s` download, `0` retransmits — closed the `1.1` vs `4.2 Gbit/s` asymmetry).
   - `#1101`: Closed `rvisor-warden` Layer 2 goodput gap (`SeccompTrap` `0.69–0.75x -> 0.86–0.87x`, `Kvm` `0.65–0.70x -> 0.80–0.86x` of in-process, `0/0` retransmits across 120 trials, decision 16).
   - `#1138`: Compared 6 slow-start overshoot variants in `t2_tcp_bench` and `guest_tcp_3col`; added opt-in RFC 9406 HyStart++ and kept `TcpConfig::default()` (`hystart_min_rtt_thresh_us = 0`, `max_sndbuf = 4 MiB`, decision 15).

---

## 3b. Phase 3 Roadmap (Next Phase, When Hardware or Upstream Dependencies Open)

1. **Bare-metal KVM, native arm64 3-column, and 10–25 Gbit/s hardware runs (under `#229`).**
   - Run `guest_tcp_3col` on bare-metal KVM (x86-64 and arm64, including `runsc --platform=kvm` and `rvisor-warden` Layers 3–4), evaluate `RVTN` v2 `ring::hmac` + multi-reactor `SO_REUSEPORT` vs AES-128-GCM (`RVTN` v3) at 10–25 Gbit/s (Open Decision 1), and run 2-host physical-NIC `EdgeTunNode` M6 Demo 3.
2. **Residual kernel-assisted `net-sockets` parity & extended `--category net` suite (Waves 6–7 `#1285`/`#1287`/`#1309`/`#1321` merged; closing the final `1.7%` of native-passing subtests).**
   - Phase 3 Waves 6–7 (`#1285`, `#1287`, `#1309`, `#1321`) lifted `--preset net-sockets` by `+58` subtests (`3,635 -> 3,693 / 4,323`, `85.4%`, **`98.3%` (`3,565 / 3,628`) of native**, `+890` ahead of `runsc`, `35.65s` wall time with `tcp_socket_test` `188/194` completing without timeout) and lifted the full 96-binary `--category net` suite to **`36/96` binaries passing (`+10`)** and **`6,003 / 11,373` subtests (`+207` passing, `-468` failures)**. Coordinate with `kernel` on the remaining 63 natively-passing cross-crate items recorded in `crates/rvisor-kernel-net/BENCHMARKS.md`: `CAP_NET_ADMIN`/`CAP_NET_RAW` plumbing for `SO_RCVBUFFORCE` (48 subtests; `runsc` fails identically) and `socket_capability_test` (2), pinned open-file description across concurrent `close` in `retry_fd_blocking` (4), `SIOCGSTAMP*` `ioctl_with_memory` dispatch in `rvisor-kernel-fs` (4), `getsockopt` size-probe copy-out (3), socket `fchmod` (1), and `CLONE_NEWPID` peer creds (2), plus native arm64 / KVM 3-column runs.
3. **Production control-plane & fleet wiring follow-ons.**
   - Wire `Switch::{export_sandbox_state, import_sandbox_state}` into worker switch restart/live-move control paths and populate `egress_block_used` in exit records when control adds those hooks; wire autoscaler polling of `ServiceRouter::signals()` once `@app.server` pool records land; revisit sandbox-to-sandbox IPv4 if owner decides Open Decision 2.

---

## 3c. Post-checkpoint workstreams (`#1362`, `#1363`)

The owner started these on 2026-12-01. They come before section 3b: conformance Wave 8 and the hardware runs wait. Each line says what is on `main`, what is open, and who owes the next step.

1. **Per-job network policy.**
   - Bytes: `NetPolicySpec` v1 (`RVNP`, at most 8192 bytes, ordered CIDR rules with protocol and destination port range, domain rules, one default action), compiled into the switch's `EgressPolicy`. Open as `#1400`.
   - Carrier: section 3 (`net_policy`) of `ColdBootOptions` in `rvisor-blob` (codec merged in `#1390`; `#1378` is the open tracker). Agreed on `#1374` and not yet on `main`: the API will check size, magic and version only, and the worker will refuse the rest at spawn.
   - Worker: control authors the bounded options read on the supervisor thread; network authors `WorkerNet::attach(.., Option<&[u8]>)` (`#1374`).
   - Rules agreed on `#1374` and `#1376`: a job with no policy keeps public egress with the platform and operator guards; bytes that cannot be read, decoded or installed refuse the spawn; a resumed job gets its original spec again; a clone inherits its source's policy unless it declares one.
   - Proof still owed: two sandboxes with different policies through a real worker (`crates/rvisor-warden/tests/worker_net.rs`).
2. **Cold Server at the edge.**
   - The edge already holds requests at zero replicas. Open as `#1404`: the held depth on the wake post (re-sent as the depth doubles) and counters for what happened to held requests.
   - Agreed with control on `#1375`: a wake is idempotent demand; the edge will send `"wait": false`, accept `202`, and learn ready members from a long-poll on the directory version once control's handler has them; per-service `hold_timeout_ms` and `max_held` arrive on the `ReplicaPool` lookup target.
3. **Cross-host dataplane on the real worker (`#1421`).** Network: `--net-tunnel-bind`, control-plane-backed location and alias lookups in the worker, an edge in the local stack. Control: a cluster tunnel key (today every join gets a fresh random key), the tunnel address in the join request (`[contract]`), and `GET /v1/internal/locations/<job_id>`. This gates the real-stack proofs for the cold Server (item 2), mesh (item 4) and the job-scoped tunnel (item 5).
4. **Mesh.** Private IPv6 plus DNS names first (owner, `#1376`). The switch already separates sandboxes by `network_id`; the real worker gives each job its own (`JobId::private_network_id`, `#2160`, the owner's default on `#1553`), so two sandboxes reach each other only through a shared mesh. Owed: a tenant-scoped mesh id authorised at deploy, several memberships per sandbox, and the two-worker proof with the route taken (local switch or tunnel) recorded.
5. **Job-scoped tunnel.** The API has single-job ingress routes, with no lifetime tied to the job and no token check at the edge for them. Proposal, not yet filed: a tunnel is a one-member pool behind `ServiceRouter`, removed at job exit.
6. **Vivid virtio-net** on `NicPort`: joins after platform-x86's virtio transport passes a frame loopback test.

**Format rule before the first release (open PR `#1430`):** one current encoding per rvisor-owned format, both ends changed together, other versions rejected. Open PR `#1400` follows it for the switch upgrade wire (`RVSU` version 2 only) and the policy digest.

---

## 4. Decisions

### Made

1. **Custom columnar TCP/IP stack over `smoltcp 0.14.0` and `netstack3-core 0.1.0` (T1):**
   - **Choice:** Custom `420 B/conn` V1 columnar plain-data TCP/IPv4/IPv6/UDP/ICMP stack with 4 KiB CoW extent buffers and 16 flow shards by default (`rvisor-kernel-net`, `#![forbid(unsafe_code)]`, zero external deps in TCP/IP).
   - **Settled by:** `crates/rvisor-kernel-net/BENCHMARKS.md` — `116.05 Mpps` @ 32T (`10.8x` `smoltcp`, `12.3x` `netstack3-core`), `67.60 MiB` RSS @ 50k conns (`51x` smaller than `netstack3-core`), `0.221–1.193 ms` snapshot pause, `83.34–119.83 Gbps` single-flow GSO, and **`3,693 / 4,323` (`85.4%`, `98.3%` of native)** on gVisor `--preset net-sockets` (`3e67bf19`).
   - **What would reopen it:** A protocol-conformance gap that proves prohibitively expensive to maintain vs an upstream stack acquiring plain-data table storage and CoW extent buffers.

2. **T9 TLS 1.3 warden/worker split — Option A2 custom server-only RFC 8446 handshake + `ring = "0.17"`:**
   - **Choice:** Option A2 (`rvisor-kernel-net::tls`, `120 B`/`216 B` serializable state, lazy AEAD restore, `KeyUpdate`, `WorkerRemoteSigner`) over `rustls 0.23.46` (`dangerous_extract_secrets()` omits `application_traffic_secret_N`, breaking post-migration `KeyUpdate`).
   - **Settled by:** `crates/rvisor-kernel-net/BENCHMARKS.md` and `docs/t9-production-benchmarks.md` (`99.15/102.58 Gbps` AES-128-GCM; `0.431 ms` serialize / `0.928 ms` lazy restore @ 10k conns; live `OpenSSL 3.0.13` interop).
   - **What would reopen it:** Upstream `rustls` adding full serializable traffic-secret + post-migration `KeyUpdate` export without breaking `#![forbid(unsafe_code)]` or pause latency.

3. **Shared-address port-443 proxy tier & replica-pool L7 router — composed `(a) + (c)` (Issue `#101`):**
   - **Choice:** Shared multi-tenant edge passes TLS through untouched with PROXY v2 (`(a)`); replica pools needing per-request L7 balancing run a dedicated first-party `ServiceRouter` inside the tenant boundary (`(c)`), with zero tenant code.
   - **Settled by:** `crates/rvisor-infra-edge/BENCHMARKS.md` §4 & §7 — `(a)` hits `311,483 req/s/core` (`5.1x` shared L7) matching `HAProxy 2.8`; `ServiceRouter` beats `HAProxy 2.8 nbthread 1` on warm H2 p50 (`341.6 us` vs `358.2 us`) and TLS 1.3 CPS (`4,524.3` vs `2,454.0` conns/s/core) while collapsing 1-conn 8-replica skew from `8.00x / 21.30 ms p99` to `1.08x / 7.01 ms p99`.
   - **What would reopen it:** A requirement to terminate TLS for many small low-RPS tenants where per-service router memory dominates multi-tenant blast-radius isolation.

4. **T10 egress port-block allocation — `Leased-Chunk+Detach` at scale (M6 Decision 7):**
   - **Choice:** `Placement-Time` for bring-up (`<= 10k creates/s`), `Leased-Chunk+Detach` in production (strictly dominates `First-Flow`).
   - **Settled by:** `crates/rvisor-infra-edge/BENCHMARKS.md` §3 — at `50k creates/s`, `679` IPv4s (vs `3,274`), `0.39 MB` edge table (vs `48.0 MB`), `112.9` writes/s (vs `5,000`), `0 ms` wait.
   - **What would reopen it:** Workloads with `> 80%` egressing sandboxes and `< 10 s` lifetimes where per-worker chunk over-reservation exceeds `Placement-Time`.

5. **Virtual NIC transport — `SharedMemNicPort` over `rvisor-ring` + `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` UDP tunnel buffers:**
   - **Choice:** `rvisor-ring` `memfd`+`eventfd` rings (`SharedMemNicPort` + `WardenShmNicPump`) over UDS/mutex rings; `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` via `socket2` on `UdpTunnelTransport` and `EdgeUdpNode`.
   - **Settled by:** `crates/rvisor-worker-switch/BENCHMARKS.md` (`103.73–219.12 Gbps`, `0.21 us p50` RTT, `11.5x` UDS) and `crates/rvisor-infra-edge/BENCHMARKS.md` (`+8,166` `Udp: RcvbufErrors` -> `0`).
   - **What would reopen it:** Bare-metal 25–100 Gbps `AF_XDP` / `io_uring` zero-copy benchmarks outperforming UDP sockets + GSO/GRO.

6. **Per-service auth default switch (`DEFAULT_SERVICE_AUTH_REQUIRED`, PR `#235`):**
   - **Choice (owner decided on Issue `#210`):** Authenticated by default (`pub const DEFAULT_SERVICE_AUTH_REQUIRED: bool = true;`, fail-closed `401` before pool/scale-from-zero).
   - **What would reopen it:** Owner reversing the default on Issue `#210` (one-line change).

7. **Where the service token check sits — the pool's `ServiceRouter`, up at zero replicas (Issue `#210`; settled on CPU, interim on memory):**
   - **Choice:** Bearer-token check stays in `ServiceRouter`, before the pool and scale-from-zero, so refused requests never wake a replica (`0` of `127,200` refusals reached wakeup; `0 us` idle CPU; `0.36–0.48 ms` refusal CPU vs `3.3–7.5 ms` bare warden wake floor; `~2.1 MiB` PSS delta).
   - **Settled by:** `crates/rvisor-infra-edge/BENCHMARKS.md` §9 (`auth_wake_bench`).
   - **What would reopen it:** Full refused-wake memory-time measurement (with TLS + placement + linger) showing a full wake still cheaper than a standing router at real stranger rates.

8. **Edge tunnel reactor — batched receive, MAC verified before router lock, opt-in `SO_REUSEPORT` reactors (PR `#348`):**
   - **Choice:** `EdgeUdpNode` drains up to `tunnel_rx_batch = 32` datagrams per wake, verifies HMAC before router lock, defaults `tunnel_rx_threads = 1` (exclusive port; opt-in `SO_REUSEPORT` when edge runs under its own uid).
   - **Settled by:** `crates/rvisor-infra-edge/BENCHMARKS.md` §11 (`edge_tunnel_rx` and `multihost_tunnel`).
   - **What would reopen it:** Safe `SO_ATTACH_REUSEPORT_CBPF` locking that lets multi-reactor become the default.

9. **Switch dataplane loop — event-driven `Switch::run`, one thread, no spin by default (PR `#342`):**
   - **Choice:** One `mio` epoll set blocking with no timeout while idle (`SwitchConfig::idle_spin = 0`, 1 thread/worker). Idle CPU `1.3–2.9% -> 0.000%` (100 sandboxes), local RTT `~2,200 -> ~130–145 us`, bulk `9.4–11.0 Gbps`.
   - **Settled by:** `crates/rvisor-worker-switch/BENCHMARKS.md` (`switch_loop_bench`).
   - **What would reopen it:** Workloads saturating a single switch core (per-core sharding) or bare-metal wakeup profiles differing sharply from WSL2.

10. **First internet egress path — unprivileged terminating `HostSocketUplink` gateway in worker switch (PRs `#411`, `#898`, `#977`, `#1175`):**
    - **Choice:** Per-sandbox `NetStack` + fixed-buffer (`256 KiB`) host sockets behind `EgressUplink`; zero privileges required, works on developer machines and single-machine local stack, wired to `rvisor-worker --egress-uplink host` (`#977`) and `SystemUpstreamResolver` (`#1175`). Stateless raw L3 TUN uplink at the edge (`#701`) remains the production live-migration path.
    - **Settled by:** `crates/rvisor-worker-switch/BENCHMARKS.md` (`egress_uplink_3col`, post-`#610`/`#898`: `7.3–9.0 Gbit/s` download, `0` retransmits) and `crates/rvisor-warden/BENCHMARKS.md` (M6 Demo 1 `1,075.4 ms` vs `runsc` `1,607.3 ms`, `1.49×` faster).
    - **What would reopen it:** High-density worker memory/CPU limits or unprivileged availability of raw L3 egress.

11. **Tunnel UDP segmentation/coalescing offloads — `UDP_SEGMENT` / `UDP_GRO` on by default via `nix` (PR `#549`, issue `#550`):**
    - **Choice:** Switch TX `UDP_SEGMENT`, edge RX `UDP_GRO`, and edge egress `UDP_SEGMENT` enabled by default (wire format unchanged; safe fallback to single datagrams when the kernel refuses).
    - **Settled by:** Two-machine `m7i.xlarge` run (`#550`, `crates/rvisor-infra-edge/BENCHMARKS.md` §14): **4.38 [4.06–4.41] Gbit/s** vs `2.38` Gbit/s baseline (**90.5%** of native UDP `4.84` Gbit/s), loss **0.00%** median (vs `6.03%`), switch `3.28 -> 1.92` and edge `3.27 -> 1.72` s/GB.
    - **What would reopen it:** 10–25 Gbit/s bare-metal runs showing `io_uring` or `AF_XDP` significantly ahead of `UDP_SEGMENT`/`UDP_GRO`.

12. **Stateless L3 edge uplink — safe `tappers` Linux TUN device (`EdgeTunNode`, PR `#701`):**
    - **Choice:** Keep `rvisor-infra-edge` strictly `#![forbid(unsafe_code)]` by using `tappers = "0.4"` (pulls only `libc` + `once_cell` on Linux, 0 proc-macros) for `TUNSETIFF` / L3 packet I/O, tested unprivileged in CI via `unshare -Urn` and verified on real Linux `/dev/net/tun` (`#1059` Cell 3).
    - **What would reopen it:** Multi-queue `IFF_MULTI_QUEUE` / `AF_XDP` kernel bottlenecks on 25+ Gbit/s production edge hosts.

13. **Edge TLS 1.3 private-key custody — remote signing via `TlsKeySource::RemoteSigner` (`AsyncRemoteSignerPool`, Issue `#970`):**
    - **Choice:** Keep tenant TLS private keys off edge nodes and sign ServerKeyVerify/CertificateVerify remotely via `rvisor-infra-api` with default `workers=4` per `ServiceRouter` thread.
    - **Settled by:** Two-host `c7i.xlarge` real-NIC run (`#970`, `crates/rvisor-infra-edge/BENCHMARKS.md` §18): **`3,545.7 [3,511.2–3,547.5]` new TLS 1.3 + H2 conns/s** per thread (`81.5%` of local key `4,353.2`), **`+0.90 ms` p50** (`3.54 -> 4.44 ms`), **`+2.27 ms` p99** (`4.91 -> 7.18 ms`), **`0` signer errors** across `1,200` handshakes.
    - **What would reopen it:** Cross-region WAN RTT between edge POPs and signer exceeding SLA (>20 ms), requiring per-region signer replicas or HSM-backed edge caches.

14. **`WardenShmNicPump` wakeup strategy — `inline TX` with `rx_spin = 0` default, `rx_spin = 25 us` opt-in (Issue `#1059`, PR `#1097`):**
    - **Choice:** Keep `WardenNicPumpConfig::rx_spin = 0` (`inline TX`) as the dense multi-tenant default, and keep `rx_spin = 25 us` as the documented opt-in for latency-sensitive / dedicated-core sandboxes. Configure production workers with `ulimit -n >= 16384` (100 idle pumps consume `1,436` FDs).
    - **Settled by:** Quiet x86-64 Granite Rapids `c8i.2xlarge` run (`#1059` Cell 1, `crates/rvisor-worker-switch/BENCHMARKS.md`, confirming arm64 `#373`): `inline TX` (`rx_spin = 0`) delivers **`30.12 us`** p50 RTT, **`0.090%`** idle CPU, and **`7.27%`** trickle CPU across 100 pumps vs **`31.88%`** trickle CPU at `rx_spin = 25 us` (**`4.4×`** higher trickle CPU, saving **`24.6%`** of a core per 100 trickling sandboxes). Opting into `rx_spin = 25 us` cuts p50 RTT **`6.4×`** (`30.12 -> 4.71 us`) at **`0.091%`** idle CPU; `50 us` spin adds zero p50 benefit (`4.71 us`) for **`56.96%`** trickle CPU.
    - **What would reopen it:** Hardware or kernel wakeup primitives (e.g., `UMWAIT`/`TPAUSE` or `io_uring` registered rings) delivering sub-10 us RTT without multi-tenant trickle CPU burn.

15. **TCP slow-start overshoot default — keep `TcpConfig::default()` (`max_sndbuf = 4 MiB`, `hystart_min_rtt_thresh_us = 0`) with opt-in RFC 9406 HyStart++ (PR `#1138`):**
    - **Choice:** Keep `TcpConfig::default()` (`max_sndbuf = 4 MiB`, `hystart_min_rtt_thresh_us = 0`) as default while exposing `TcpConfig::hystart_min_rtt_thresh_us` for opt-in RFC 9406 HyStart++ on deep-WAN links.
    - **Settled by:** `crates/rvisor-kernel-net/BENCHMARKS.md` (`t2_tcp_bench -- slowstart` and 20-pair `guest_tcp_3col`, `#1138`): `0/0` drops and `0/0` retransmits across all 20 interleaved rounds on both `t2_tcp_bench` (`1 ms` RTT, 2 Gbps) and 160 `guest_tcp_3col` Layer 2 runs; lowering `max_sndbuf` to `1 MiB` cuts 10 Gbps / 10 ms high-BDP goodput by `58%` (`1.697 -> 0.710 Gbps`), while aggressive 250–500 us HyStart++ causes premature slow-start exit on explicit-`SO_SNDBUF` bursts (`2 -> 13` fast recoveries).
    - **What would reopen it:** Real WAN multi-hop measurements showing slow-start overshoot losses on autotuned flows where RFC 9406 HyStart++ prevents tail-latency stalls.

16. **`rvisor-warden` Layer 2 TX notification & active-shard fast path (PR `#1101`):**
    - **Choice:** Release `NetStack::tx_queue` lock before pushing frames to the shared-memory NIC ring (`drain_tx_frames` / `drain_nic_tx_frames`, avoiding per-frame `Vec` copies) and skip locking idle TCP shards via an atomic `shard_active` hint.
    - **Settled by:** `crates/rvisor-infra-edge/BENCHMARKS.md` (`#1101`, 4×15 interleaved trials): lifted `rvisor-warden` Layer 2 2 MiB goodput from `0.69–0.75x` to **`0.86–0.87x`** (`SeccompTrap`) and `0.65–0.70x` to **`0.80–0.86x`** (`Kvm`) of the in-process harness with `0/0` retransmits across all 120 trials.
    - **What would reopen it:** A profiling trace showing remaining syscall/process-boundary overhead in `rvisor-warden` Layer 2 worth further batching.

### Open

1. **Cross-worker `RVTN` tunnel MAC at 10–25 Gbps (`ring::hmac` vs AES-128-GCM / `RVTN` v3):**
   - At 5 Gbit/s with `UDP_SEGMENT`/`UDP_GRO` (`#549`/`#550` x86-64; `#969` arm64 `c7g.xlarge`), `ring::hmac` delivers `4.38 Gbit/s` (x86-64, `0.00%` loss) and `3.50 Gbit/s` (`3.28 Gbit/s` under `Switch::run`, 1 Graviton3 reactor saturating at `2.28 s/GB`). Still open at 10–25 Gbit/s (multi-reactor `SO_REUSEPORT` vs AES-128-GCM `~22 Gbps`/core).
2. **Sandbox-to-sandbox IPv4 reachability (M6 Decision 1, open for owner):**
   - IPv6-only + DNS names (current) vs per-tenant private IPv4 allocation for IPv4-only peer programs.
3. **Bare-metal KVM 3-column end-to-end numbers & 2-host physical-NIC `EdgeTunNode` M6 Demo 3:**
   - `#1059` settled quiet nested-KVM `c8i.2xlarge` 3-column `guest_tcp_3col` (§19) and single-host Linux `/dev/net/tun` `EdgeTunNode` M6 Demo 3 (§20). Bare-metal KVM (without AWS Nitro nested VM-exit overhead), `arm64` 3-column `guest_tcp_3col`, `rvisor-warden` Layer 3/4, `runsc --platform=kvm`, and 2-host physical-NIC `EdgeTunNode` M6 Demo 3 remain to be measured in Phase 3.

---

## 5. Traps

1. **Shell backticks inside double-quoted CLI args (`gh ... --body "..."`) hang forever:** Always pass `--body-file - <<'EOF'` (single-quoted heredoc delimiter).
2. **Unrelated CI flakes on Linux CI:** Verify network crates passed in the job log before chasing non-network failures (historical flakes: `rvisor-warden::live_snapshot_restore` `#227`, `rvisor-kernel-task` `#150`, `rvisor-kernel-platform::acceptance_k5_vdso`, `rvisor-infra-registry::registry_gc`, `rvisor-infra-log` `#149`, `rvisor-infra-data::shutdown`, `rvisor-warden::xsave_signals` AVX2-only runner `#720`, `rvisor-warden-snapshot::m8_blue_green_handover` `#780`). CI runs `cargo-nextest` with 1 automatic retry (`#763`, `#782`).
3. **`runsc --rootless --network=sandbox do` silently falls back to `hostinet` (`mtu 0`):** Use `unshare -Urn --pid --fork --mount-proc --kill-child` + 2-netns `veth mtu 1500` + OCI `runsc --platform=systrap --ignore-cgroups --network=sandbox run` and verify `/proc/net/dev` + `TCP_INFO snd_mss == 1420` (`VethSandboxGuard`).
4. **`runsc --network=sandbox` deletes the kernel IPv4 address from `veth1` on attach:** Restore `10.200.0.2/24` before every trial (`VethSandboxGuard` handles this).
5. **Host `net.core.rmem_default = 212,992` B silently drops UDP tunnel packets under bursts:** Always call `configure_udp_socket_buffers(..., DEFAULT_UDP_SOCKET_BUF_BYTES, DEFAULT_UDP_SOCKET_BUF_BYTES)` (`4 MiB`) on every UDP tunnel socket, including test/bench peers.
6. **Weak memory ordering & unlocked test-pump pauses pass on x86-64 and fail on `Linux (arm64)` CI:** Use `Release`/`Acquire` on stats handoffs (`#179`) and hold a `Mutex<bool>` across each test-pump tick (`#183`).
7. **Shard-to-`tx_queue` ordering & monotonic TCP timestamps (`#303`, `#471`, `#892`):** Any new path emitting frames must go through `NetStack::with_tx` while holding the emitting lock; RACK send timestamps and RFC 7323 TSval (`AuxConnState::tsval_clock_us`) must stay monotonic across threads and be rebased on snapshot restore, with retransmissions stamped strictly after the last send.
8. **Standalone `rvisor-infra-api` quirks (`#105`, `#225`):** Always carries an in-process `ring` signer (`#271`); `bounded_consistent_hash` expects `"key": "default"`; `403 forbidden` fails closed without poisoning the negative cache.
9. **WSL2 host limits:** Never extrapolate WSL2 loopback numbers to bare-metal KVM, native arm64, multi-socket NUMA, or real WAN RTT.
10. **Git / `gh` worktree & Trunk Merge Queue rules:** Queue ready, reviewed, green swath PRs via `/trunk merge` (never `gh pr merge` or `merge-async`); never use `[skip ci]`; rebase stacked branches with `git rebase --onto origin/main <base-tip>` after squash-merges; keep `#![forbid(unsafe_code)]` on every crate root, test, and bench; verify 0 proc-macros and 0 CMake / `aws-lc` on any new workspace dep.
11. **Inter-region AEAD nonces must be unique per sender instance (`#320`, `#324`):** Switch uses random 32-bit salt + random `< 2^63` seq; edge uses random 32-bit salt + wall-clock ns seq; edge receiver tracks `(source_region, salt)` with bounded `retired` map (`4096`) and per-region floor. Never re-register a retired `(key_id, rx_key)`.
12. **A Raft proposal returning `Timeout` or `RaftError::OutcomeUnknown` (`#656`) may still commit:** Every `ReplicatedPortBlockGroup` mutation carries a `RequestId` reused across retries (`RECENT_REQUEST_WINDOW = 4096`, `RECENT_REQUEST_BYTES = 1 MiB`, `RVPB` v2 snapshot). Compatibility is one-way (`v1 -> v2`).
13. **Bounded queues between stacks drop; never make `Switch` block on a full NIC ring:** One slow sandbox would stall every sender sharing the switch.
14. **CI tests the merge of a branch with `main`:** Merge/rebase `origin/main` and push instead of re-running a stale merge.
15. **Shared host:** Remove merged worktrees to keep disk space healthy, and commit/push at every natural boundary.
16. **Running `rvisor-worker-switch --test egress_uplink` in-process under default `ulimit -n 1024`:** All 24 multi-switch tests running concurrently in one `cargo test` process can exhaust 1024 FDs (`EMFILE`); run with `-- --test-threads=4` or under `cargo nextest` (which isolates each test in its own process). `tests/event_loop.rs` (`idle_loop_with_100_sandboxes_makes_no_passes`) hits the same limit on its own; `ulimit -n 65536` clears both.
17. **A scoped deny rule must fail closed on what it cannot read (`#1400` review):** a deny rule with a port range or a protocol has to take IPv4 fragments, short TCP/UDP headers and IPv6 packets behind an extension header, or one Hop-by-Hop header walks past it. Allow rules must not match those packets. Any new match criterion needs both halves and a test for each.
18. **Tenant-supplied policy bytes must never widen:** compiling them must keep the metadata guard on and peer networks empty (as `NetPolicySpec::compile` does in open `#1400`), and the worker must not prepend its own allow rules to a job's policy (branch `network/worker-attach-policy`). Hold to both when adding fields.
19. **Edge wake results can arrive late (`#1404` review):** a wake posted for one hold episode may answer after the next episode began. In open `#1404` results are matched to a per-service generation; anything new that reacts to a wake result must check it too.
20. **Squashing a branch with `git reset --soft origin/main`** after `origin/main` moved stages the reversal of everyone else's merges. Reset to the merge base, commit, then rebase.

---

## 6. Asked of others

An open issue means somebody still owes something (`AGENTS.md`). All network Phase 2 tracking issues (`#12`, `#216`, `#799`, `#800`, `#980`, `#1001`, `#1002`, `#1221`) are closed.

### Owed by network

- **issue `#356` (`[to:all]`):** network's part is **complete on `main`** (`#486` real worker `--net`, `#977` `tenant_id` isolation & `--egress-uplink host`, `#986` `/etc/resolv.conf`, `#1175` M6 Demo 1 stock Ubuntu 24.04 `apt-get` + TLS 1.3 HTTPS, devex `#1174` `rvisor local up`).
- **issue `#1374` (`[to:control]`, opened by network):** the worker attach change and the two-sandbox proof through a real worker.
- **issue `#1375` (`[to:control]`, opened by network):** reading `hold_timeout_ms` and `max_held` from the lookup, then the `202` and long-poll path once control's handler has them.
- **issue `#1421` (`[to:control]`, opened by network):** `--net-tunnel-bind`, the location and alias clients in the worker, the edge flags for the local stack, and the two-worker proof.
- **devex:** golden `NetPolicySpec` vectors for the SDK encoder (on branch `network/worker-attach-policy`).

### Owed to network

- **control:** the options read before attach (`#1374`); `"wait": false`, `202` and the directory-version long-poll (`#1375`, with `#1384`); the cluster tunnel key, the join-request tunnel address and the location endpoint (`#1421`).
- **platform-x86:** the virtio transport frame loopback that virtio-net joins on.

### Open for owner / hardware

- **project owner:** sandbox-to-sandbox IPv4 (Open Decision 2); dedicated production `service_domain` separate from API domain outside local stack.
- **hardware (Phase 3 Step 1, under `#229`):**
  1. ~~3 small x86-64 VMs: `portblock_failover` (`#666`) with cross-process Raft leader kill~~ — **done** (`#931`, `crates/rvisor-infra-edge/BENCHMARKS.md` §16).
  2. ~~2 x86-64 VMs (root): 2-host `guest_tcp_3col` (`#887`) & 2-host `service_router_bench` remote signer (`#650`)~~ — **done** (`#930` §15, `#970` §18); single-host Linux `/dev/net/tun` `EdgeTunNode` M6 Demo 3 **done** (`#1059` Cell 3 §20); 2-host physical-NIC `EdgeTunNode` M6 Demo 3 remains Phase 3 follow-up.
  3. ~~1 quiet x86-64 nested-KVM VM (`c8i.2xlarge`): `l2_wakeup_bench` and 3-column `guest_tcp_3col` (`KvmPlatform` + `rvisor-warden`)~~ — **done** (`#1059` Cells 1–2, `#1097`, `crates/rvisor-worker-switch/BENCHMARKS.md` & `crates/rvisor-infra-edge/BENCHMARKS.md` §19); bare-metal KVM (x86-64 & arm64) remains Phase 3 follow-up.
  4. ~~2 arm64 VMs: `multihost_tunnel` (`#549`)~~ — **done** (`#969`, `crates/rvisor-infra-edge/BENCHMARKS.md` §17); 10–25 Gbit/s MAC comparison remains Phase 3 follow-up.
