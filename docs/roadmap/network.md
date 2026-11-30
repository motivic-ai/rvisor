# Network Swath Roadmap

Crates owned: `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge` (all `#![forbid(unsafe_code)]` in crate roots, tests and benches). Updated on 2026-11-30 against `origin/main` at `42bd35ab` (recording hardware runs `#969`, `#970`, and `#1059`, and all Phase 2 merges through `#1057`); pull request numbers are the source for anything this file summarises, and `docs/swaths/network.md` is the handbook other swaths read.

Every number below was measured on one shared x86-64 host (AMD Ryzen 9 9950X3D, 16 cores / 32 threads, Ubuntu 24.04 under WSL2, Linux 6.18, nested KVM) unless a line says otherwise. The host is loaded by other swaths' builds, so absolute latencies move between runs; each `BENCHMARKS.md` section carries its own command, commit, raw output and spread.

---

## 1. State on `main`

No network-crate test is `#[ignore]`d. Proof for everything in this section: `cargo test -p rvisor-kernel-net -p rvisor-worker-switch -p rvisor-infra-edge` and `cargo xtask check`.

**What a guest can do today.** A static or dynamic guest under the real `rvisor-worker --net` + `rvisor-warden` stack (`#265`, `#486`, `#534`, `#986`, merged) or the in-process harness opens TCP/UDP/ICMP/`AF_UNIX`/netlink sockets, reads `/proc/net` and `/etc/resolv.conf` (`100.64.0.53` / `fd00:7276:2::53`), talks over `lo`, reaches peers via internal DNS and `eth0` -> `Switch` -> `RVTN` tunnel -> `EdgeUdpNode` / `EdgeTunNode` (`#701`, merged), and survives M8 `RVHO` live warden handover (`#922`, merged). An unprivileged host-socket uplink (`HostSocketUplink`, `#411` + hardened `#898`, `7.3–9.0 Gbit/s` download, `0` retransmits) carries guest IPv4 TCP/UDP to real internet hosts without root; `rvisor-worker --egress-uplink host` + real `SpawnItem.tenant_id` isolation are open in `#977`. Edge SVID mTLS 1.3 (`#954`), direct-attach `AttachProxy` (`#938`), unplanned `RegionState::Blackout` cutover (`#919`), `rvisor-warden` 3-col rows (`#334`), 2-host `guest_tcp_3col` (`#887`), and gVisor `tier3` conformance Wave 1 (`#979`, `+423` subtests) are all on `main`.

- **Stack (`rvisor-kernel-net`; PRs `#41`, `#64`, `#102`, `#171`, `#265`, `#303`, `#357`, `#471`, `#501`, `#507`, `#548`, `#566`, `#610`, `#722`).** Own columnar TCP/IPv4/IPv6/UDP/ICMP stack (decision 1): 420 B per connection, 4 KiB copy-on-write extent buffers, 16 flow shards by default, egress port-block NAT, split-SNI/Host guardrail, transient and durable snapshots, clone reset, `rvisor-kernel-table` schema descriptors and `V1 -> V2 -> V3` / `V3 -> V2` rollback upgrades (`#722`), `tx_queue` drop-tail bound at 4096 frames counted in `eth0` `tx_drop` + `ENETUNREACH` without NIC (`#265`), 71 ported gVisor TCP conformance tests. `AF_UNIX` (stream, datagram, seqpacket, `SCM_RIGHTS`, cycle collector, endpoint-leak fix `#566`), route netlink, 27 socket options generated one file per option, `/proc/net` and `/proc/sys/net`. Socket, fd, epoll and poll syscalls are in `rvisor-kernel-sys` (PR `#183`), and `rvisor-warden` attaches `NetSubsystem`, `/proc/net`, and `--nic-socket` (`#265`).
  - **Loss recovery, autotuning & GSO:** SACK recovery resends only lost holes (`#303`); RACK-TLP (RFC 8985) runs on every ACK (`#357`); timestamps are monotonic per connection (`#471`); loopback delivery drains past 64 frames (`#507`); burst-drop recovery at a bounded queue completes without RTOs + Linux PAWS (`#548`); TCP send-buffer autotuning with `SO_SNDBUF`/`SO_RCVBUF` locking (`#501`); delayed-ACK MSS-segment counting eliminates the 7.8x GSO download stall (`#610`). Benchmarks: `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench` (`crates/rvisor-kernel-net/BENCHMARKS.md`).
- **TLS 1.3 warden/worker split (`rvisor-kernel-net::tls`; PRs `#45`, `#66`).** Server-only RFC 8446 handshake on `ring` (decision 2), serialisable record layer (120 B / 216 B), lazy AEAD restore, `KeyUpdate`, PROXY v2, worker remote signer. `cargo test -p rvisor-kernel-net --test acceptance_t9` (live `openssl s_client` interop in `crates/rvisor-kernel-net/eval/t9-tls`), `cargo bench -p rvisor-kernel-net --bench tls_split`.
- **Virtual NIC and worker switch (`rvisor-worker-switch`; PRs `#48`, `#69`, `#85`, `#179`, `#218`, `#310`, `#311`, `#342`, `#411`, `#531`, `#535`, `#549`, `#707`).** `SharedMemNicPort` / `WardenShmNicHandle` / `StandbyWardenShmNic` over `rvisor-ring` (decision 5), `WardenShmNicPump` with inline TX and explicit RX stop wake, event-driven `Switch::run` (decision 9), worker-authoritative `Switch::register_sandbox`, tenant isolation, non-overridable protected/operator-denied destinations (`SwitchConfig::deny_egress`, `#535`), egress policy (CIDR, domain rules with split-SNI reassembly), DNS proxy with upstream forwarding and learned allowances, `RVTN` v2 UDP tunnel with `ring::hmac` MAC, 4 MiB buffers, and `UDP_SEGMENT` TX batching on by default (`#549`, decision 11), move-out / move-in hooks, `StandbySwitch` live self-upgrade with `SCM_RIGHTS` NIC handover (`#707`), `rvisor-worker --personality switch`, and the unprivileged `HostSocketUplink` gateway behind `EgressUplink` (`#411`, decision 10). Benchmarks: `nic_ring_bench`, `l2_wakeup_bench`, `tunnel_mac_bench`, `switch_loop_bench`, `egress_uplink_3col`.
- **Edge (`rvisor-infra-edge`; PRs `#42`, `#131`, `#142`, `#155`, `#166`, `#225`, `#228`, `#235`, `#288`, `#318`, `#324`, `#348`, `#349`, `#352`, `#368`, `#509`, `#517`, `#549`, `#592`, `#605`, `#641`, `#650`, `#656`, `#666`, `#684`, `#725`).** Stateless L3/L4 `EdgeRouter` and `EdgeUdpNode` with `UDP_GRO` tunnel receive and `UDP_SEGMENT` egress batching on by default (`#549`), MAC verified before router lock, optional `SO_REUSEPORT` reactors; replicated port-block group on `rvisor-infra-log`'s Raft with idempotent `RequestId` (`#352`), `RaftError::OutcomeUnknown` (`#656`), replicated IPv4 address-pool draining + M11 cross-region live evacuation E2E (`#725`), and 3-node cross-process failover benchmark (`#666`); ChaCha20-Poly1305 inter-region relay with per-sender-instance nonces (`#324`, trap 11); shared-address SNI pass-through proxy tier and per-service `ServiceRouter` (decisions 3, 6, 7) with unified `tenant--env--app--member` labels (`#592`), startup known-host seeding + bounded failing-host backoff (`#605`), open WebSocket closure on token revocation/expiry (`#641`), env-supplied `RemoteSigner` benchmark mode (`#650`), and full `service-router` CLI wiring with scoped router tokens, remote-signed TLS 1.3, host checks, and scale-from-zero (`#684`); resumable `(session_id, offset)` exec/PTY stream router (`control_stream.rs`, ready to wire to direct-attach tickets); macOS build restored (`#517`). Benchmarks: `m6_e2e_bench`, `service_router_bench`, `auth_wake_bench`, `multihost_tunnel`, `edge_tunnel_rx`, `portblock_failover`.
- **End-to-end yardstick (PR `#191`).** `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` (wrap in `timeout 1200`): one static guest, columns native Linux over veth | `runsc --network=sandbox` | rvisor Layers 1-4, in-process harness. `cargo xtask bench net` (devex, `#345`) runs it unchanged.
- **Hardware runs recorded on `main`:**
  - **Two-host `m7i.xlarge` tunnel GSO/GRO run (issue `#550`, PR `#549`, `crates/rvisor-infra-edge/BENCHMARKS.md` §14):** **4.38 [4.06-4.41] Gbit/s** vs `base` 2.38 [1.68-2.79] Gbit/s (**90.5%** of native UDP 4.84 Gbit/s), datagram loss **0.00% [0.00-0.81%]** vs 6.03% (7 of 9 trials 0.00%), switch CPU 3.28 -> 1.92 s/GB and edge CPU 3.27 -> 1.72 s/GB.
  - **Two-host `c7i.xlarge` real-NIC `guest_tcp_3col` run (issue `#930`, `crates/rvisor-infra-edge/BENCHMARKS.md` §15, `9e836b29`):** rvisor Layer 4 (`SeccompTrapPlatform`, RVTN v2 HMAC-SHA256, MSS 1448) **467.34 us** `[381.26–554.77]` 64 B echo RTT p50 (vs native Linux jumbo MSS 8949 **438.83 us** `[377.47–613.13]`) and **933.9 Mbps** `[892.6–1,401.1]` 2 MiB echo goodput, **0** retransmits, **0** SHM drops, **0** UDP drops across 3 trials.
  - **Three-host `c7i.large` real-NIC Raft `port_block_failover` run (issue `#931`, `crates/rvisor-infra-edge/BENCHMARKS.md` §16, `9e836b29`):** `election_ms=200.35`, **271.60 ops/s** steady-state (`3.70 ms` p50 / `4.08 ms` p99 commit on `gp3` EBS), hard `SIGKILL` failover **158.80 ms** (`4.09 ms` p50 / `4.58 ms` p99 post-failover), `double_alloc_count=0`, `idempotent_ok=true`.
  - **Two-host native arm64 `c7g.xlarge` `multihost_tunnel` run (issue `#969`, `crates/rvisor-infra-edge/BENCHMARKS.md` §17, `37be950f`):** default `UDP_SEGMENT` + `UDP_GRO` (`spin`) hits **3.50 [3.12–4.17] Gbit/s** (2.36× baseline `1.48 Gbit/s`) and **117.73 [116.25–118.33] us** 64 B RTT p50 (+19.56 us over native UDP `98.17 us`), cutting edge CPU `5.28 -> 2.28 s/GB`; production `Switch::run` delivers **3.28 [3.13–3.29] Gbit/s** and **124.33 [123.38–124.53] us** p50 RTT at `1.91 s/GB` switch CPU.
  - **Two-host `c7i.xlarge` real-NIC `service_router_bench` remote TLS 1.3 signer run (issue `#970`, `crates/rvisor-infra-edge/BENCHMARKS.md` §18, `37be950f`):** `RemoteSigner` (`workers=4`, 0.30 ms inter-VM hop) sustains **3,545.7 [3,511.2–3,547.5] new TLS 1.3 + H2 conns/s** per router thread (81.5% of local key `4,353.2 conns/s`) at **4.44 [4.34–4.51] ms** p50 (+0.90 ms vs `3.54 ms` local key) and **7.18 ms** p99 with **0** signer errors across all 1,200 handshakes (settles Made Decision 13).
  - **Quiet x86-64 nested-KVM `c8i.2xlarge` run (issue `#1059`, `6fa6f10f`, Granite Rapids Intel Xeon 6975P-C, `Linux 7.0.0-1018-aws`):**
    - **Cell 1 (`l2_wakeup_bench`, `crates/rvisor-worker-switch/BENCHMARKS.md`, settles Made Decision 14):** `inline TX` (`rx_spin = 0`) hits **30.12 us** p50 RTT, **0.090%** idle CPU, and **7.27%** trickle CPU across 100 pumps vs **4.71 us** p50 RTT and **31.88%** trickle CPU (`4.4x` cost) at `rx_spin = 25 us`; 100 idle pumps require `1,436` FDs (`ulimit -n 16384`).
    - **Cell 2 (`guest_tcp_3col`, `crates/rvisor-infra-edge/BENCHMARKS.md` §19):** `rvisor-warden (SeccompTrap)` loopback **15.74 us** / **6,497.0 Mbps** (vs `runsc --platform=systrap` **48.79 us** / **163.5 Mbps**); `rvisor` Layer 2 (`SeccompTrap`) **69.64 us** / **3,982.0 Mbps** beats `runsc --network=sandbox` (**98.59 us** / **3,793.5 Mbps**) on both RTT and bulk; `rvisor-warden` Layer 2 **92.73 us** / **3,406.8 Mbps** (`SeccompTrap`) and **120.04 us** / **1,943.2 Mbps** (nested `Kvm`); `rvisor` Layer 4 HMAC-SHA256 **133.55 us** / **1,745.2 Mbps** (`SeccompTrap`) and **177.99 us** / **1,488.0 Mbps** (nested `Kvm`); **`0 / 0`** retransmits across every row.
    - **Cell 3 (`EdgeTunNode` M6 Demo 3, `crates/rvisor-infra-edge/BENCHMARKS.md` §20):** `live_tun_egress_and_move` **3 passed; 0 failed** in `0.28s` on real Linux kernel `/dev/net/tun`.
  - **Native arm64 Neoverse-V1 micro-benchmarks (issue `#373`, PR `#398`):** `t2_tcp_bench`, `tls_split`, `nic_ring_bench`, `tunnel_mac_bench`, `l2_wakeup_bench`, `m6_e2e_bench` recorded under "Native arm64 Run" in the three crates' `BENCHMARKS.md`.

---

## 2. In flight

One row per open pull request or active local branch, read at 2026-11-30 against `origin/main` `42bd35ab` (`#334`, `#486`, `#534`, `#701`, `#887`, `#898`, `#919`, `#922`, `#938`, `#954`, `#967`, `#979`, `#986`, `#1057` all merged on `main`; CI OOM issue `#1054` fixed in `#1071`). States move by the hour; GitHub is the source.

| What | Branch | PR | State | Next |
|---|---|---|---|---|
| `rvisor-kernel-net` TCP clock-base snapshot rebasing, RFC 5961 §7 challenge-ACK limit, loopback serialization (Step 9) | `net-step9-tcp-hardening` | `#892` `[network]` | Approved, mergeable on `main`, locally green | Re-run CI on `main` post-`#1071`, queue `/trunk merge` |
| Worker `SpawnItem::tenant_id` isolation & `--egress-uplink host` (Step 1) | `net-worker-tenant` | `#977` `[network][control]` | Network review approved, mergeable on `main`; awaiting control lead review | Ping control lead once CI green; land to unblock Step 2 M6 Demo 1 |
| Hermetic M6 Demo 1 (`apt-get` HTTP + TLS 1.3 HTTPS under stock Ubuntu 24.04) | `net-step2-m6-demo1` | local; stacked on `#977` | Passing locally (`5.91s`) | Rebase onto `main` after `#977`, add 3-col measurement, open PR |
| Record `#1059` (quiet x86-64 nested-KVM `l2_wakeup_bench`, `guest_tcp_3col`, `live_tun_egress_and_move`) + roadmap refresh | `net-step3-hw-1059-docs` | local | Docs-only | Review and queue `/trunk merge` |

---

## 3. Phase 2 Roadmap (Next Steps, in order)

Phase 1 delivered the crate-level dataplane (`T1`–`T10`, `L4`, `L10`), `rvisor-warden` attach (`#265`), service router CLI (`#684`), host-socket egress (`#411`), tunnel GSO/GRO (`#549`/`#550`), stateless L3 TUN edge (`#701`), switch/table M8 primitives (`#707`/`#722`), and cross-region IPv4 pool draining + evacuation (`#725`). Phase 2 connects these end to end into the real worker/warden stack, aligns with the 2026-11-30 architecture (`rvisor-infra-svid`, direct attach tickets, live `rvisor-worker` `SCM_RIGHTS` upgrades, kernel `RVHO` warden handover, autonomous per-region cells & region blackout), and closes the remaining conformance and performance gaps.

1. **Drain the open backlog (`#334`, `#486`, `#534`, `#701`) and give real-worker sandboxes `eth0` + internet egress (`net-worker-tenant`).**
   - **Action:** Finish rebasing, verifying, reviewing, and queueing `#334`, `#486`, `#534`, and `#701` onto `main` (`#265`, `#707`, `#722` are already on `main`). Then land `net-worker-tenant` (real `SpawnItem.tenant_id` registration) and worker CLI flags `--egress-uplink host`, `--egress-uplink-allow`, `--egress-uplink-deny` wiring `HostSocketUplink::attach`.
   - **Follow-on seams:** Wire `/etc/resolv.conf` (`nameserver 100.64.0.53` / `fd00:7276:2::53`) into the warden's `ExtentFs` copy-up layer on `--nic-socket` attach (coordinated with kernel in `#800`), and ask devex (`[to:devex]`) to pass `--net` and `--egress-uplink host` from `rvisor local up --worker real`.
   - **Done when:** `cargo test -p rvisor-warden --test worker_net` passes on `main`, two real-worker sandboxes reach each other by internal DNS name while cross-tenant sandboxes are isolated, and a real-worker sandbox reaches an external TCP/UDP peer through `--egress-uplink host`.

2. **M6 Demo 1 through the real stack in 3 columns (`native | runsc | rvisor`) + warden timer & 3-col rows (`#534`, `#334`).**
   - **Action:** Rebase and land `#534` (deadline-driven `warden-net-timers` so idle sandboxes have 0 network wakeups) and `#334` (`rvisor-warden` binary rows in `guest_tcp_3col`, filling `cargo xtask bench net` `#192`). Build a committed E2E test executing `apt-get update` + package install + `curl` HTTPS from a stock Ubuntu root under `rvisor-worker` + `rvisor-warden` against a local mirror and local HTTPS server (no internet in CI), plus record one manual 3-column run against the real internet.
   - **Done when:** Committed local-mirror M6 Demo 1 test passes in CI, `#534` and `#334` are on `main`, and `crates/rvisor-infra-edge/BENCHMARKS.md` + `cargo xtask bench net` carry the 3-column warden rows.

3. **Multi-host real-NIC benchmarks & rented hardware runs (`#887` merged, issue `#229`).**
   - **Status:** `guest_tcp_3col` 2-host mode (`#887`) is merged on `main`, and all initial rented-hardware cells have landed and been recorded:
     1. ~~3 small VMs: `portblock_failover` (`#666`) with cross-process Raft leader kill~~ — **done** (`#931`, `crates/rvisor-infra-edge/BENCHMARKS.md` §16);
     2. ~~2 x86-64 VMs: 2-host `guest_tcp_3col` and 2-host `service_router_bench` with `TlsKeySource::RemoteSigner` (`#650`)~~ — **done** (`#930` §15, `#970` §18); single-host kernel `/dev/net/tun` `EdgeTunNode` M6 Demo 3 **done** (`#1059` Cell 3 §20); 2-host physical-NIC `EdgeTunNode` M6 Demo 3 remains optional follow-up;
     3. ~~1 quiet x86-64 nested-KVM VM (`c8i.2xlarge`): `l2_wakeup_bench` and 3-column `guest_tcp_3col` (`KvmPlatform` + `rvisor-warden`)~~ — **done** (`#1059` Cells 1–2, settling Made Decision 14); bare-metal KVM without nested VM-exit overhead remains open;
     4. ~~2 arm64 VMs: `multihost_tunnel` (`#549`)~~ — **done** (`#969`, §17); 10–25 Gbit/s `ring::hmac` vs AES-128-GCM evaluation remains open (Open Decision 1).
   - **Done when:** Remaining bare-metal KVM and 10–25 Gbit/s runs (when hardware is available) are recorded in `BENCHMARKS.md`.

4. **M8 live upgrade end-to-end integration: warden `RVHO` handover (`#671`, `#800`) and worker `SCM_RIGHTS` switch handover (`#707`, `#799`).**
   - **Action:**
     - **Warden blue-green handover (`#800`):** Wire `NetSubsystem`, `TlsConnTable` (`Tls13RecordLayer` standby guard), `StandbyWardenShmNic` FDs, and `#722`'s `TableSchemaUpgrade` (`V1 -> V2 -> V3` + rollback) descriptors into `rvisor-warden-snapshot`'s `RVHO` protocol (`#671`), with crash-injection tests across Blue rollback and Green commit proving zero replayed NIC frames and zero reused TLS 1.3 record numbers.
     - **Worker/switch live self-upgrade (`#799`):** Wire `StandbySwitch` (`#707`) into `rvisor-worker`'s side-by-side `AF_UNIX`/`SCM_RIGHTS` live upgrade (`Active -> Upgrading -> Active`) and hardcoded per-job `/run/rvisor/jobs/<job_id>/` socket paths so upgrading `rvisor-worker` preserves live `eth0` rings and learned egress policy with zero TCP resets.
   - **Done when:** An E2E test upgrades both a running `rvisor-warden` (across a TCP schema epoch bump) and a running `rvisor-worker` + `Switch` while an open TLS 1.3 / TCP stream continues uninterrupted, and aborts cleanly before commit on fault injection.

5. **Direct interactive attach (`rvisor shell`) via `rvisor-infra-edge::control_stream` (`#687`, `#689`, `#799`).**
   - **Action:** Once `control` defines the short-lived signed direct-attach ticket verifier in `rvisor-infra-svid` (`#799`), wire `rvisor-infra-edge::control_stream` (`ControlStreamRouter`) to accept and verify direct-attach tickets on a dedicated `rvisor-infra-edge attach-proxy` listener, routing PTY/exec byte streams directly to the target warden's isolated control prefix (`fd00:7276:0001::/48 + JobId`) while preserving `(session_id, offset)` resumption across live moves and bypassing `rvisor-infra-api` on the byte stream.
   - **Done when:** A live cross-process E2E test negotiates a signed attach ticket, streams interactive PTY bytes directly through `rvisor-infra-edge` to a warden, and resumes cleanly after an edge reconnect or sandbox move with zero lost/duplicated bytes.

6. **Per-connection mTLS 1.3 X.509-SVIDs (`rvisor-infra-svid`, `#685`, `#799`) on internal network links.**
   - **Action:** Once `rvisor-infra-svid` lands mTLS 1.3 connector/acceptor and two-loop zero-downtime key rotation (`#687`, `#799`), switch `rvisor-infra-edge`'s internal links onto SVIDs: `ApiIngressDirectory` / `AsyncRemoteSignerPool` (`api_client.rs` <-> `rvisor-infra-api`), `ReplicatedPortBlockGroup` Raft peer links, and inter-region edge control/key-rotation links, verifying SPIFFE workload URIs (`region/<r>/edge/<id>`, `region/<r>/worker/<id>`). Keep `RVTN` UDP dataplane keys rotating cleanly over the SVID-authenticated control channel.
   - **Done when:** Integration tests prove mutual X.509-SVID verification, rejection of wrong SPIFFE identities, and zero-drop two-loop rotation across `rvisor-infra-edge` <-> `rvisor-infra-api` and `ReplicatedPortBlockGroup` peers.

7. **Autonomous per-region cells (`JobId` `region_id` bits) and unplanned Region Blackout cutover (`#799`).**
   - **Action:** When `rvisor-protocol::JobId` embeds `region_id` bits inside its 80-bit representation, verify bijective zero-allocation IPv6 derivation (`fd00:7276:0000::/48` and `fd00:7276:0001::/48`) across all three network crates and add direct regional edge routing hints without extra hops. Extend `rvisor-infra-edge` / `Switch` (building on `#725`'s planned evacuation) to subscribe to confirmed `Region::Blackout` signals: immediately evict dead origin-region relay peers, fence stale origin epochs so recovered regions cannot split-brain resurrected `spot`/`batch` jobs, and route rescheduled jobs in healthy replication-group peers cleanly.
   - **Done when:** Multi-region blackout E2E proves immediate origin-relay eviction, epoch-fenced rejection of late packets from a resurrected blacked-out region, and clean traffic cutover for rescheduled `spot`/`batch` jobs.

8. **gVisor socket syscall conformance suite in `rvisor-conformance` (3 columns).**
   - **Action:** Once `#265` lands on `main`, file a `[to:devex]` issue (or contribute directly with devex) to enable gVisor's socket/TCP/UDP/`AF_UNIX`/netlink syscall suites in `rvisor-conformance` (using `#703`'s multi-platform matrix). Drive the wide tail — missing `sockopt/` items (Rule 6 one-file-per-item), interface ioctls, netlink messages, `/proc/net` & `/proc/sys/net` entries, UDP/ICMP/IPv6 edge cases — strictly by what `cargo xtask conform` reports failing.
   - **Done when:** 3-column (`native | runsc | rvisor`) socket conformance pass rates are published in `BENCHMARKS.md` and tracked per PR.

9. **TCP, `HostSocketUplink`, and Layer 2 performance & hardening hills.**
   - **TCP stack (`rvisor-kernel-net`):**
     - Compare slow-start overshoot mitigations on top of `#501`+`#548`+`#610` (today's slow start vs HyStart++ RFC 9406 vs lower-floor HyStart++ vs 1 MiB `max_sndbuf` default) in `t2_tcp_bench -- burst` and `guest_tcp_3col` until 0 retransmits and 0 ring drops across 20+ interleaved pairs.
     - Save clock base in TCP snapshots and rebase `ts_offset` + deadlines on restore across hosts with smaller clocks (follow-up to `#471`).
     - Add RFC 5961 §7 challenge-ACK rate limiting on out-of-window ACKs (`tcp/shard.rs`).
     - Serialize per-flow loopback queue draining (prevent two concurrent drainers reordering one flow) and preserve queued loopback frames across snapshots.
   - **Host-socket uplink (`rvisor-worker-switch::uplink`):**
     - Add small-tenant flow reserve past 7/8 of `max_flows` (so ~7 cooperating tenants cannot starve a newcomer), export `stats().running` health signal (switch drops + counts egress frames while down), promptly reset idle host flows on lease expiry instead of waiting for next reply, check admission before evicting the idlest UDP socket at cap, and size host socket buffers against worker nested-cgroup memory budgets measured over `netem` delay (`unshare -Urn`).
     - Diagnose and close the 1.1 Gbit/s download vs 4.2 Gbit/s upload asymmetry in `egress_uplink_3col` (now that `#610` fixed GSO delayed-ACK, re-measure first!) and the 0.8x `rvisor-warden` Layer 2 goodput gap vs the in-process harness (`#334`).
   - **Done when:** Each item lands with a committed regression test or before/after same-run benchmark in `BENCHMARKS.md`.

---

## 4. Decisions

### Made

1. **Custom columnar TCP/IP stack over `smoltcp 0.14.0` and `netstack3-core 0.1.0` (T1):**
   - **Choice:** Custom `420 B/conn` V1 columnar plain-data TCP/IPv4/IPv6/UDP/ICMP stack with 4 KiB CoW extent buffers and 16 flow shards by default (`rvisor-kernel-net`, `#![forbid(unsafe_code)]`, zero external deps in TCP/IP).
   - **Settled by:** `crates/rvisor-kernel-net/BENCHMARKS.md` — `116.05 Mpps` @ 32T (`10.8x` `smoltcp`, `12.3x` `netstack3-core`), `67.60 MiB` RSS @ 50k conns (`51x` smaller than `netstack3-core`), `0.221–1.193 ms` snapshot pause, `83.34–119.83 Gbps` single-flow GSO.
   - **What would reopen it:** A protocol-conformance gap in `rvisor-conformance` (gVisor TCP suite) that proves prohibitively expensive to maintain vs an upstream stack acquiring plain-data table storage and CoW extent buffers.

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

10. **First internet egress path — unprivileged terminating `HostSocketUplink` gateway in worker switch (PR `#411`):**
    - **Choice:** Per-sandbox `NetStack` + fixed-buffer (`256 KiB`) host sockets behind `EgressUplink`; zero privileges required, works on developer machines and single-machine local stack. Stateless raw L3 TUN uplink at the edge (`#701`) remains the production live-migration path.
    - **Settled by:** `crates/rvisor-worker-switch/BENCHMARKS.md` (`egress_uplink_3col`: connect p50 `245 us` vs `runsc` `351 us`, bulk `4.2 Gbit/s` up / `1.1 Gbit/s` down).
    - **What would reopen it:** High-density worker memory/CPU limits or unprivileged availability of raw L3 egress.

11. **Tunnel UDP segmentation/coalescing offloads — `UDP_SEGMENT` / `UDP_GRO` on by default via `nix` (PR `#549`, issue `#550`):**
    - **Choice:** Switch TX `UDP_SEGMENT`, edge RX `UDP_GRO`, and edge egress `UDP_SEGMENT` enabled by default (wire format unchanged; safe fallback to single datagrams when the kernel refuses).
    - **Settled by:** Two-machine `m7i.xlarge` run (`#550`, `crates/rvisor-infra-edge/BENCHMARKS.md` §14): **4.38 [4.06–4.41] Gbit/s** vs `2.38` Gbit/s baseline (**90.5%** of native UDP `4.84` Gbit/s), loss **0.00%** median (vs `6.03%`), switch `3.28 -> 1.92` and edge `3.27 -> 1.72` s/GB.
    - **What would reopen it:** 10–25 Gbit/s bare-metal runs showing `io_uring` or `AF_XDP` significantly ahead of `UDP_SEGMENT`/`UDP_GRO`.

12. **Stateless L3 edge uplink — safe `tappers` Linux TUN device (`EdgeTunNode`, PR `#701`):**
    - **Choice:** Keep `rvisor-infra-edge` strictly `#![forbid(unsafe_code)]` by using `tappers = "0.4"` (pulls only `libc` + `once_cell` on Linux, 0 proc-macros) for `TUNSETIFF` / L3 packet I/O, tested unprivileged in CI via `unshare -Urn`.
    - **What would reopen it:** Multi-queue `IFF_MULTI_QUEUE` / `AF_XDP` kernel bottlenecks on 25+ Gbit/s production edge hosts.

13. **Edge TLS 1.3 private-key custody — remote signing via `TlsKeySource::RemoteSigner` (`AsyncRemoteSignerPool`, Issue `#970`):**
    - **Choice:** Keep tenant TLS private keys off edge nodes and sign ServerKeyVerify/CertificateVerify remotely via `rvisor-infra-api` with default `workers=4` per `ServiceRouter` thread.
    - **Settled by:** Two-host `c7i.xlarge` real-NIC run (`#970`, `crates/rvisor-infra-edge/BENCHMARKS.md` §18): **`3,545.7 [3,511.2–3,547.5]` new TLS 1.3 + H2 conns/s** per thread (`81.5%` of local key `4,353.2`), **`+0.90 ms` p50** (`3.54 -> 4.44 ms`), **`+2.27 ms` p99** (`4.91 -> 7.18 ms`), **`0` signer errors** across `1,200` handshakes.
    - **What would reopen it:** Cross-region WAN RTT between edge POPs and signer exceeding SLA (>20 ms), requiring per-region signer replicas or HSM-backed edge caches.

14. **`WardenShmNicPump` wakeup strategy — `inline TX` with `rx_spin = 0` default, `rx_spin = 25 us` opt-in (Issue `#1059`):**
    - **Choice:** Keep `WardenNicPumpConfig::rx_spin = 0` (`inline TX`) as the dense multi-tenant default, and keep `rx_spin = 25 us` as the documented opt-in for latency-sensitive / dedicated-core sandboxes. Configure production workers with `ulimit -n >= 16384` (100 idle pumps consume `1,436` FDs).
    - **Settled by:** Quiet x86-64 Granite Rapids `c8i.2xlarge` run (`#1059` Cell 1, `crates/rvisor-worker-switch/BENCHMARKS.md`, confirming arm64 `#373`): `inline TX` (`rx_spin = 0`) delivers **`30.12 us`** p50 RTT, **`0.090%`** idle CPU, and **`7.27%`** trickle CPU across 100 pumps vs **`31.88%`** trickle CPU at `rx_spin = 25 us` (**`4.4×`** higher trickle CPU, saving **`24.6%`** of a core per 100 trickling sandboxes). Opting into `rx_spin = 25 us` cuts p50 RTT **`6.4×`** (`30.12 -> 4.71 us`) at **`0.091%`** idle CPU; `50 us` spin adds zero p50 benefit (`4.71 us`) for **`56.96%`** trickle CPU.
    - **What would reopen it:** Hardware or kernel wakeup primitives (e.g., `UMWAIT`/`TPAUSE` or `io_uring` registered rings) delivering sub-10 us RTT without multi-tenant trickle CPU burn.

### Open

1. **Cross-worker `RVTN` tunnel MAC at 10–25 Gbps (`ring::hmac` vs AES-128-GCM / `RVTN` v3):**
   - At 5 Gbit/s with `UDP_SEGMENT`/`UDP_GRO` (`#549`/`#550` x86-64; `#969` arm64 `c7g.xlarge`), `ring::hmac` delivers `4.38 Gbit/s` (x86-64, `0.00%` loss) and `3.50 Gbit/s` (`3.28 Gbit/s` under `Switch::run`, 1 Graviton3 reactor saturating at `2.28 s/GB`). Still open at 10–25 Gbit/s (multi-reactor `SO_REUSEPORT` vs AES-128-GCM `~22 Gbps`/core).
2. **Sandbox-to-sandbox IPv4 reachability (M6 Decision 1, open for owner):**
   - IPv6-only + DNS names (current) vs per-tenant private IPv4 allocation for IPv4-only peer programs.
3. **Bare-metal KVM 3-column end-to-end numbers & 2-host physical-NIC `EdgeTunNode` M6 Demo 3:**
   - `#1059` settled quiet nested-KVM `c8i.2xlarge` 3-column `guest_tcp_3col` (§19) and single-host Linux `/dev/net/tun` `EdgeTunNode` M6 Demo 3 (§20). Bare-metal KVM (without AWS Nitro nested VM-exit overhead), `arm64` 3-column `guest_tcp_3col`, `rvisor-warden` Layer 3/4, `runsc --platform=kvm`, and 2-host physical-NIC `EdgeTunNode` M6 Demo 3 remain to be measured.

---

## 5. Traps

1. **Shell backticks inside double-quoted CLI args (`gh ... --body "..."`) hang forever:** Always pass `--body-file - <<'EOF'` (single-quoted heredoc delimiter).
2. **Unrelated CI flakes on Linux CI:** Verify network crates passed in the job log before chasing non-network failures (historical flakes: `rvisor-warden::live_snapshot_restore` `#227`, `rvisor-kernel-task` `#150`, `rvisor-kernel-platform::acceptance_k5_vdso`, `rvisor-infra-registry::registry_gc`, `rvisor-infra-log` `#149`, `rvisor-warden::xsave_signals` AVX2-only runner `#720`, `rvisor-warden-snapshot::m8_blue_green_handover` `#780`). CI now runs `cargo-nextest` with 1 automatic retry (`#763`, `#782`).
3. **`runsc --rootless --network=sandbox do` silently falls back to `hostinet` (`mtu 0`):** Use `unshare -Urn --pid --fork --mount-proc --kill-child` + 2-netns `veth mtu 1500` + OCI `runsc --platform=systrap --ignore-cgroups --network=sandbox run` and verify `/proc/net/dev` + `TCP_INFO snd_mss == 1420` (`VethSandboxGuard`).
4. **`runsc --network=sandbox` deletes the kernel IPv4 address from `veth1` on attach:** Restore `10.200.0.2/24` before every trial (`VethSandboxGuard` handles this).
5. **Host `net.core.rmem_default = 212,992` B silently drops UDP tunnel packets under bursts:** Always call `configure_udp_socket_buffers(..., DEFAULT_UDP_SOCKET_BUF_BYTES, DEFAULT_UDP_SOCKET_BUF_BYTES)` (`4 MiB`) on every UDP tunnel socket, including test/bench peers.
6. **Weak memory ordering & unlocked test-pump pauses pass on x86-64 and fail on `Linux (arm64)` CI:** Use `Release`/`Acquire` on stats handoffs (`#179`) and hold a `Mutex<bool>` across each test-pump tick (`#183`).
7. **Shard-to-`tx_queue` ordering & monotonic TCP timestamps (`#303`, `#471`):** Any new path emitting frames must go through `NetStack::with_tx` while holding the emitting lock; RACK send timestamps and RFC 7323 TSval (`AuxConnState::tsval_clock_us`) must stay monotonic across threads, with retransmissions stamped strictly after the last send.
8. **Standalone `rvisor-infra-api` quirks (`#105`, `#225`):** Always carries an in-process `ring` signer (`#271`); `bounded_consistent_hash` expects `"key": "default"`; `403 forbidden` fails closed without poisoning the negative cache.
9. **WSL2 host limits:** Never extrapolate WSL2 loopback numbers to bare-metal KVM, native arm64, multi-socket NUMA, or real WAN RTT.
10. **Git / `gh` worktree & Trunk Merge Queue rules:** Queue ready, reviewed, green swath PRs via `/trunk merge` (never `gh pr merge` or `merge-async`); never use `[skip ci]`; rebase stacked branches with `git rebase --onto origin/main <base-tip>` after squash-merges; keep `#![forbid(unsafe_code)]` on every crate root, test, and bench; verify 0 proc-macros and 0 CMake / `aws-lc` on any new workspace dep.
11. **Inter-region AEAD nonces must be unique per sender instance (`#320`, `#324`):** Switch uses random 32-bit salt + random `< 2^63` seq; edge uses random 32-bit salt + wall-clock ns seq; edge receiver tracks `(source_region, salt)` with bounded `retired` map (`4096`) and per-region floor. Never re-register a retired `(key_id, rx_key)`.
12. **A Raft proposal returning `Timeout` or `RaftError::OutcomeUnknown` (`#656`) may still commit:** Every `ReplicatedPortBlockGroup` mutation carries a `RequestId` reused across retries (`RECENT_REQUEST_WINDOW = 4096`, `RECENT_REQUEST_BYTES = 1 MiB`, `RVPB` v2 snapshot). Compatibility is one-way (`v1 -> v2`).
13. **Bounded queues between stacks drop; never make `Switch` block on a full NIC ring:** One slow sandbox would stall every sender sharing the switch.
14. **CI tests the merge of a branch with `main`:** Merge/rebase `origin/main` and push instead of re-running a stale merge.
15. **Shared host:** Remove merged worktrees to keep disk space healthy, and commit/push at every natural boundary.
16. **Running `rvisor-worker-switch --test egress_uplink` in-process under default `ulimit -n 1024`:** All 24 multi-switch tests running concurrently in one `cargo test` process can exhaust 1024 FDs (`EMFILE`); run with `-- --test-threads=4` or under `cargo nextest` (which isolates each test in its own process).

---

## 6. Asked of others

An open issue means somebody still owes something (`AGENTS.md`).

### Owed by network

- **issue `#356`:** network's part is Phase 2 Steps 1 and 2 (`eth0` via real worker + `--egress-uplink host` + `/etc/resolv.conf` + M6 Demo 1).

### Waiting on other swaths

- **control — issue `#799`:** Items 1 (`#954` SVID mTLS), 2 (`#938` `AttachProxy`), and 4 (`#919` `RegionState::Blackout`) are merged on `main`; Item 3 (`StandbySwitch` `#707` wired into `rvisor-worker` live upgrade `U5` `#959`) is unblocked and next.
- **control — issue `#12`:** `#486` merged; review PR `#977` (`SpawnItem::tenant_id` isolation & `--egress-uplink host`); `export_sandbox_state` / `import_sandbox_state` across switch restarts/moves; `egress_block_used` in exit records.
- **control — issue `#216`:** service create routes / `@app.server` pool record (once ready, coordinate autoscaler polling of `ServiceRouter::signals()`).
- **kernel — issue `#980`:** 6 `rvisor-kernel-sys` blockers behind remaining gVisor `tier3` (`net-sockets`) crashes/timeouts (~2,400 `not_run` subtests); kernel lead invited a network PR for items 2–5.
- **kernel — issue `#1001`:** `SYS_msync` (`ENOSYS` during stock Ubuntu 24.04 `apt-get install`, M6 Demo 1); kernel lead acknowledged. (`#800` closed via `#922` + `#986`.)
- **devex — issue `#1002`:** pass `--net` and `--egress-uplink host` from `rvisor local up --worker real` (`#1002`, part of `#356`). (`#903` landed `rvisor-conformance` `net-sockets` preset; `#1054` CI OOM resolved via `#1071`.)
- **project owner:** sandbox-to-sandbox IPv4 (Open Decision 2); dedicated production `service_domain` separate from API domain outside local stack.

### Hardware (Phase 2 Step 3, under `#229`)

1. ~~3 small x86-64 VMs: `portblock_failover` (`#666`) with cross-process Raft leader kill~~ — **done** (`#931`, `crates/rvisor-infra-edge/BENCHMARKS.md` §16).
2. ~~2 x86-64 VMs (root): 2-host `guest_tcp_3col` (`#887`) & 2-host `service_router_bench` remote signer (`#650`)~~ — **done** (`#930` §15, `#970` §18); single-host Linux `/dev/net/tun` `EdgeTunNode` M6 Demo 3 **done** (`#1059` Cell 3 §20); 2-host physical-NIC `EdgeTunNode` M6 Demo 3 remains optional follow-up.
3. ~~1 quiet x86-64 nested-KVM VM (`c8i.2xlarge`): `l2_wakeup_bench` and 3-column `guest_tcp_3col` (`KvmPlatform` + `rvisor-warden`)~~ — **done** (`#1059` Cells 1–2, `crates/rvisor-worker-switch/BENCHMARKS.md` & `crates/rvisor-infra-edge/BENCHMARKS.md` §19); bare-metal KVM without nested VM-exit overhead remains open.
4. ~~2 arm64 VMs: `multihost_tunnel` (`#549`)~~ — **done** (`#969`, `crates/rvisor-infra-edge/BENCHMARKS.md` §17); 10–25 Gbit/s MAC comparison remains open.
