# Network Swath Handover Roadmap

Crates owned: `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge` (all strictly `#![forbid(unsafe_code)]` across crate roots, tests, and benches). Base checked: `origin/main` at `9eb231a`.

---

## 1. State on `main`

Every network-crate test runs permanently in default `cargo test` (`0` ignored across all 3 crates: `138 + 42 + 84 = 264` tests, plus `11` socket syscall tests merged into `rvisor-kernel-sys` via PR `#183`).

- **Repo & lint gate (`#![forbid(unsafe_code)]`, DAG, rustfmt, clippy):**
  - Proof: `cargo xtask check`
  - Expected: exit `0`.
- **T1 Stack Evaluation & T2/T8 Columnar TCP/IP Stack (`rvisor-kernel-net`, PRs `#64`, `#102`):** Custom `420 B/conn` V1 columnar TCP/IPv4/IPv6/UDP/ICMP stack, 4 KiB CoW extent buffers, 32 flow shards, egress port-block NAT, split-SNI/Host guardrail, transient/durable snapshots, clone reset + `sandbox_epoch`, M8 `V1->V2->V3` schema upgrades + rollback, `/proc/net`, 71 ported gVisor TCP conformance tests.
  - Proof: `cargo test -p rvisor-kernel-net` (`138 passed; 0 failed; 0 ignored`) and `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench` (`83.34 Gbps` 64 KiB GSO software csum / `119.83 Gbps` offloaded; `116.05 Mpps` @ 32T; `67.60 MiB` RSS @ 50k conns; `0.221–1.193 ms` snapshot pause).
- **T3 `AF_UNIX` + Cycle Collector & T4 Route Netlink + Rule 6 `sockopt/` Codegen (`rvisor-kernel-net`, PR `#41`):** `SOCK_STREAM`/`DGRAM`/`SEQPACKET`, `SCM_RIGHTS` (up to 253) + `SCM_CREDENTIALS`, mark-and-sweep GC preserving `blocker_pins > 0` (Hazard O:D11.4), `lo`/`eth0` + `NETLINK_ROUTE`, 27 build-generated socket options.
  - Proof: `cargo test -p rvisor-kernel-net --test acceptance_t3_t4` (all pass; `0` ignored; `AF_UNIX` `52,494.7 MiB/s`, 10k-socket GC `0.510 ms` in `crates/rvisor-kernel-net/BENCHMARKS.md`).
- **T9 TLS 1.3 Warden/Worker Split (`rvisor-kernel-net`, PRs `#45`, `#66`):** Production Option A2 RFC 8446 server-only handshake (`ring = "0.17"`, 0 proc-macros), `120 B`/`216 B` serializable record layer, lazy AEAD restore, `KeyUpdate`, durable secret strip, PROXY v2, worker `WorkerRemoteSigner` with RFC 8446 §4.4.3 98-byte prefix validation & per-job rate limit.
  - Proof: `cargo test -p rvisor-kernel-net --test tls_t9` (all pass, live `OpenSSL s_client` interop) and `cargo bench -p rvisor-kernel-net --bench tls_split` (`99.15 / 102.58 Gbps` AES-128-GCM 16 KiB enc/dec; `0.431 ms` serialize / `0.928 ms` lazy restore @ 10k conns).
- **Issue `#13` Part 1 — VFS/FdTable/Epoll/Procfs Socket Seam (`rvisor-kernel-net`, PR `#171`):** `sockabi` Linux binary codecs (`sockaddr_*`, `msghdr`, `cmsghdr`), `NetSubsystem`, `FileOps` for `INET_SOCKET`/`UNIX_SOCKET`/`NETLINK_SOCKET`, `EpollRegistry` `WaitQueue`s, `SCM_RIGHTS` `FileDescription` pins, `/proc/net/*` & `/proc/sys/net/*` `AttrOps`.
  - Proof: `cargo test -p rvisor-kernel-net --test vfs_seam_integration` (`8 passed; 0 failed; 0 ignored`).
- **Issue `#13` Part 2 — Kernel Socket/FD/Epoll Syscalls (`rvisor-kernel-sys`, PR `#183`, merged by `kernel` lead):** 16 one-file-per-item socket syscalls + `read`/`write`/`writev`/`close`/`ioctl`/`fcntl`/`openat`/`open`/`epoll_*`/`poll`/`ppoll`, STW restart + deadline preservation, `SIGPIPE`/`MSG_NOSIGNAL`, live x86-64 musl guest TCP round trip on `PtracePlatform`.
  - Proof: `cargo test -p rvisor-kernel-sys --test socket_syscalls --test linux_x86_64_socket_guest` (`10 + 1 = 11 passed; 0 failed; 0 ignored`).
- **T5/T6/L4 Virtual NIC, Worker Switch, `rvisor-ring` SHM NIC & Event-Driven Pump (`rvisor-worker-switch`, PRs `#48`, `#69`, `#85`, `#179`, `#218`):** `SharedMemNicPort`/`WardenShmNicHandle`/`StandbyWardenShmNic` over `rvisor-ring` (`SCM_RIGHTS`, 64 KiB GSO/GRO, exact-cursor `drain_rx_from_checked`), `WardenShmNicPump` (`eventfd` blocking RX + condvar TX/timer), worker-authoritative registration, bijective `/48` ULA IPv6 + control prefix isolation, split-SNI/DNS egress policy, canonical 48 B `RVTN` v2 UDP tunnel with `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` (`socket2`), CLI wired to `rvisor-worker --personality switch`.
  - Proof: `cargo test -p rvisor-worker-switch` (`42 passed; 0 failed; 0 ignored`) and `cargo bench -p rvisor-worker-switch --bench nic_ring_bench` (`103.73 Gbps` @ 1,500 B / `219.12 Gbps` @ 64 KiB GSO; `0.21 us p50` 64 B RTT).
- **T7/T10/L10 Stateless Edge Router, SNI Proxy, Multi-Raft Port-Block Group & Cross-Region Relay (`rvisor-infra-edge`, PRs `#42`, `#69`, `#142`, `#155`, `#218`, `#225`):** Stateless L3/L4 `EdgeRouter` (`16.751 Mpps` / `166.174 Gbps`), blocking-RX `EdgeUdpNode` with `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` (`102.47 us p50` live loopback RTT, `0` UDP drops / `0` retransmits under 4 MiB full-duplex TCP burst), `PortBlockStateMachine` (`impl rvisor_infra_log::raft::StateMachine`) + `ReplicatedPortBlockGroup` (3-node Multi-Raft, shared + tenant-reserved static IPs, CRC-32 `RVPB` v1 snapshots, `ReadIndex` `linearizable_lookup_owner`), ChaCha20-Poly1305 inter-region relay, all 7 full 3-crate M6 E2E dataplane demos.
  - Proof: `cargo test -p rvisor-infra-edge --test acceptance_t7_t10 --test edge_switch_e2e --test m6_full_dataplane_e2e --test replicated_egress_and_live_api` (`10 + 3 + 8 + 2 = 23 passed; 0 failed; 0 ignored`) and `cargo bench -p rvisor-infra-edge --bench m6_e2e_bench`.
- **Issue `#101` / `#105` / `#210` — Shared Pass-Through Proxy Tier, Live `rvisor-infra-api` Client & Production `ServiceRouter` (`rvisor-infra-edge`, PRs `#131`, `#166`, `#169`, `#225`, `#228`):**
  - `ApiIngressDirectory` + `ApiReplicaWakeup` + `AsyncRemoteSignerPool` + `HttpCertFetchClient` + `AcmeHttp01Server` verified live cross-process against real spawned `rvisor-infra-api` (PR `#197`) across all 5 endpoints (`replicated_egress_and_live_api.rs`).
  - First-party per-service tenant-boundary L7 `ServiceRouter` (`src/service_router.rs`, `tokio`/`hyper 1`/`tokio-rustls` `ring`, 0 proc-macros, 0 CMake, zero tenant code): TLS 1.3 local DER + `AsyncRemoteSignerPool` remote signer, PROXY v2 + anti-spoofing XFF/`Forwarded`, constant-time bearer auth gate before pool/scale-from-zero, 4 named policies (`RoundRobin`, `LeastInFlight`, `BoundedConsistentHash`, `LeastLoadedReported`), H2/gRPC/H1.1/SSE/WebSocket `101`, non-blocking `acquire_or_hold_async`, `begin_replica_drain` + `drain_and_shutdown` (`GOAWAY`), `ServiceAutoscalerSignals`, CLI `rvisor-infra-edge service-router`.
  - Proof: `cargo test -p rvisor-infra-edge` (`84 passed; 0 failed; 0 ignored` at `9eb231a` on x86-64 WSL2, includes the two items below) and `cargo bench -p rvisor-infra-edge --bench service_router_bench` (vs same-run `HAProxy 2.8.32 nbthread 1`: warm H2 p50 `341.6 us` vs `358.2 us`; TLS 1.3 CPS `4,524.3` vs `2,454.0` conns/s/core; 1-conn 8-replica skew `1.08x / 7.01 ms p99` vs pass-through `8.00x / 21.30 ms p99`; 50 ms scale-from-zero TTFB `51.67 ms p50`).

- **Issue `#210` service URLs (`rvisor-infra-edge`, PR `#235`):** single-label generated URLs (`format_service_label`, `<= 56` + `-` + 6 hex of SHA-256), `ServiceDomainRegistry` (TXT ownership proof, dangling-record tombstone), multi-cert SNI + `:authority`/`Host` anti-fronting, `DEFAULT_SERVICE_AUTH_REQUIRED = true` (the owner decided authenticated-by-default on issue `#210`).
  - Proof: `cargo test -p rvisor-infra-edge --test service_router_e2e` (`9 passed`).
- **4-layer live guest TCP + 3-column benchmark (`rvisor-infra-edge`, PR `#191`):** `tests/live_guest_4layer_e2e.rs` (static musl guest -> `rvisor-kernel-sys` -> `NetSubsystem` + NAT -> `WardenShmNicPump` -> `Switch` `RVTN` v2 -> `EdgeUdpNode` -> peer), `benches/guest_tcp_3col.rs` (`native veth` | `runsc --network=sandbox` | rvisor Layers 1-4), numbers in `crates/rvisor-infra-edge/BENCHMARKS.md` section 6. In-process harness, not the `rvisor-warden` binary.
  - Proof: `cargo test -p rvisor-infra-edge --test live_guest_4layer_e2e` (`2 passed`) and `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col`.

---

## 2. In flight

Second network lead, from 2026-11-29. PRs `#191` and `#235` merged (`9eb231a`, `0a18642`). Each branch below has its own worktree beside `lead-network` and is pushed to `origin`; the PR number is filled in when its draft opens.

1. **`net-tx-order`** — step 2 below (TCP segment reordering between shards and `tx_queue`).
2. **`net-tunnel-mac`** — step 4 below (per-segment `RVTN` v2 MAC cost).
3. **`net-nic-wakeup`** — step 5 below (Layer 2 wakeup RTT, idle CPU of 100 pumps).
4. **`net-warden-attach`** — step 3 below, smallest version: `NetSubsystem` + switch NIC in the `rvisor-warden` binary (`[network][kernel]`, issue `#249`).
5. **`net-auth-wake-cost`** — issue `#210` ask: cost of an always-up `ServiceRouter` vs a refused replica wake, same run.
6. **`net-tcp-wscale`** (PR `#357`) — step 2 follow-ups from PR `#303` review: receive window scale sized for autotuning, RACK-TLP on every ACK with the reorder timer, no duplicate resend after an RTO.
7. **`net-edge-rx-scale`** — edge tunnel receive ceiling from section 10 of `crates/rvisor-infra-edge/BENCHMARKS.md`; decision 7 below.
8. **`net-egress-uplink`** (PR `#411`) — step 11 below: internet egress through a host-socket uplink in the worker switch.

---

## 3. Next steps, in order

Ordered to get real guest workloads running and measured against `runsc` soonest, then down `design-notes/milestones.md` (M6 -> Compute Primitives -> M8 -> M11) in decreasing detail.

1. **Done.** PRs `#191` and `#235` merged; `docs/swaths/network.md` synced.

2. **Fix `NetStack` concurrent shard-to-`tx_queue` frame reordering under 4+ Gbps bursts.** *(Landed on branch `net-tx-order`; residual open, see below.)*
   - **Goal:** Eliminate spurious guest-side fast-retransmits (`272` on L1, `118` on L2, `1,568` on L3 Trial 2 in `guest_tcp_3col`) caused when `NetStack::tcp_send` and `NetStack::process_rx_batch` release the TCP shard lock before draining their thread-local `VecTxSink` into `NetStack::tx_queue`.
   - **What landed:** `NetStack` routes every emitted frame (loopback queue, or NAT then `tx_queue`) through a `TxFrameSink` while the shard / UDP / ICMP lock that produced it is held, so per-flow order in `tx_queue` is production order (`crates/rvisor-kernel-net/tests/tx_order.rs`, fails on the old code). Re-measuring showed a second, larger cause: TCP loss recovery turned one trigger into hundreds to thousands of retransmits. Fixed in `tcp/shard.rs` / `tcp/rack.rs`: SACK fast recovery resends only lost holes above `HighRxt`, plus `snd_una` once on a partial ACK (go-back-N kept after an RTO), RACK send timestamps are monotonic per connection, and `recv()` no longer sends a window update identical to the previous ACK when the window is clamped to the 16-bit field (`tests/spurious_retransmit.rs`). `NetStack` TX path micro-bench: `t2_tcp_bench` section 6, no regression beyond noise (`crates/rvisor-kernel-net/BENCHMARKS.md`).
   - **Result:** `guest_tcp_3col`, 4 interleaved invocations each (12 trials per row): retransmits in 24 of 72 rvisor trials on `main` (12,198 total) vs 2 of 72 (14 total) with the fix; after the review fix (`75416b5`, partial-ACK tail resend and `HighRxt` reset on RTO) 26 of 72 (10,571) vs 2 of 72 (6) in a second interleaved run (`crates/rvisor-infra-edge/BENCHMARKS.md` sections 6a and 6a.1).
   - **Still open:** 0 retransmits in every trial is not reached. Remaining counts are single tail-loss probes when the shared host stalls a flow past the 10 ms PTO, and occasional genuine out-of-order arrivals at the peer on L2-L4 whose source was not found (no receive-window drops in the peer stack; NIC pump TX and switch pump are single producer/consumer; edge and UDP hops not checked).
   - **Follow-up (branch `net-tcp-wscale`, PR `#357`):** the receive window scale is chosen at SYN time for the largest buffer autotuning can reach (`TcpConfig::rcv_wscale`: shift 7 for the default 4 MiB `max_rcvbuf`, was 3, which capped the advertised window at 524,280 B). RACK runs on every ACK for outstanding data and arms a reorder timer (`AuxConnState::rack_reo_deadline_us`, polled in `poll_timers`); partial ACKs use what it finds; `rack_update` no longer counts already-SACKed segments again (that falsely flagged reordering and inflated RTT samples) and stamps retransmissions strictly after earlier sends; go-back-N after an RTO starts above `HighRxt`, so a hole a dupack already resent is not sent again. Tests: `tests/window_scale.rs`, 3 new in `tests/spurious_retransmit.rs` (all fail on `main`). `t2_tcp_bench` section 7 (new, `-- bdp`): one flow over an emulated 10 Gbps path with a 4 MiB sender buffer goes `3.816 -> 7.856 Gbps` at 1 ms RTT and `0.412 -> 2.696 Gbps` at 10 ms (virtual time, deterministic); sections 1 and 6 no regression beyond noise (`crates/rvisor-kernel-net/BENCHMARKS.md`). `guest_tcp_3col` for the current code is 6a.3 (item (3) below); 6a.2 is an earlier run of the pre-review code on another base and decides nothing (`crates/rvisor-infra-edge/BENCHMARKS.md`).
   - **Open after the follow-up:** (1) No send-buffer autotuning (`max_sndbuf` is unused): with the default 256 KiB `SO_SNDBUF` a sending sandbox still caps one flow at 256 KiB in flight (section 7 rows with 256 KiB show no change), so cross-host uploads gain only when the app sets `SO_SNDBUF`. (2) `SO_RCVBUF` does not lock the buffer against autotuning (Linux and gVisor do), so the shift ignores a user-set size. (3) Review of `#357` found the RACK loss test used the lifetime min RTT instead of `RACK.rtt` (RFC 8985 §6.2 step 5), which declared every segment below the newest SACK lost on any reorder once the RTT rose; fixed, along with PTO gating (§7.2, §8) and reordering learned from a timestamp undo. Re-run (6a.3, 16 pairs): 6/288 trials with retransmits on main (49 guest + 3 peer, one 37-burst) vs 7/288 after (37 guest + 31 peer); bursts also occur on main, so they are not specific to this branch, and their cause (reordering or loss) is not identified: no instrumentation, no drop counters on L1; spread wider than gap. The reorder window stays 0 after 3 dupacks until a connection has seen reordering (RFC 8985 §6.2 step 4, as Linux).
   - **Depends on:** Step 1 (PR `#191`).
   - **Size:** small.

3. **Wire `NetSubsystem` + `WardenShmNicPump` into `rvisor-warden` and `rvisor-worker` for real guest M6 workloads & `rvisor-bench` 3-column scoreboard.**
   - **Goal:** Run an unmodified musl/ubuntu-slim guest binary (`curl`, `apt-get`, and `guest_tcp_bench`) through the real `rvisor-warden` binary + `rvisor-worker --personality switch` + `rvisor-infra-edge` and plug it into `rvisor-bench` (`native | runsc | rvisor`).
   - **Touches:** `crates/rvisor-kernel-net/src/vfs_seam.rs`, `crates/rvisor-worker-switch/src/shm_nic.rs` (only if small glue needed), plus coordination with `kernel` (`crates/rvisor-warden/`, Issue `#13`), `control` (`crates/rvisor-worker/`, Issue `#12`), and `devex` (`crates/rvisor-bench/`, Issue `#192`).
   - **Done when:** `cargo xtask bench` runs the 3-column (`native Linux` | `runsc --platform=systrap --network=sandbox` | `rvisor-warden`) TCP guest workload and a live `rvisor-warden` E2E test passes M6 Demo 1 (`curl` HTTPS through `NetStack` + `Switch` + `Edge`).
   - **Depends on:** Step 1 (PR `#191`), `kernel` M2 rootfs + `rvisor-warden` `NetSubsystem` wiring (Issue `#13`, `#221`), `control` worker-to-switch registration on spawn (Issue `#12`), `devex` `rvisor-bench` hookup (Issue `#192`).
   - **Size:** medium.

4. **`RVTN` v2 intra-region MAC moved to `ring::hmac` (landed, branch `net-tunnel-mac`); GSO / `UDP_SEGMENT` across the tunnel still open.**
   - **Landed:** `hmac_sha256_parts` / `verify_hmac_sha256_parts` in `rvisor-worker-switch` and `rvisor-infra-edge` call `ring::hmac`. Wire format, 32 B tag, keys and `canonical_rvtn_wire_format_bit_for_bit_parity` unchanged; no version bump. Micro-benchmark `cargo bench -p rvisor-worker-switch --bench tunnel_mac_bench`: encode + verify per 1,500 B segment 9.1-11.5 us (pure Rust) -> 1.6-1.8 us (`ring::hmac`), 3 invocations (`crates/rvisor-worker-switch/BENCHMARKS.md`). `guest_tcp_3col` Layer 4 (`SeccompTrapPlatform`) 360.5 -> 1191.3 Mbps 9-trial median, before and after runs alternated; Layer 4 now within Layer 3's spread (`crates/rvisor-infra-edge/BENCHMARKS.md` section 8).
   - **Still open:** `> 1,200 Mbps` with `0 / 0` retransmits is not met at the median: Layer 3 itself, with no MAC, is the ceiling (spread under host load, plus the step 2 reordering retransmits). Carrying GSO super-frames across the tunnel is not done: `Switch` segments before encapsulation and the edge verifies each datagram, so one MAC per super-frame (about 25% less MAC work per 65 KB in the micro-benchmark) would need > MTU datagrams or reassembly before verification.
   - **Depends on:** Step 2 for the retransmits.

5. **Cut `+131.91 us` Layer 2 RTT (`WardenShmNicPump` `eventfd` + `Switch` handoff) and optimize in-sandbox loopback MTU.**
   - **Landed (PR for branch `net-nic-wakeup`):** `WardenShmNicPump` pushes TX frames on the thread that queued them (vCPU `tx_waker` caller, or the RX thread after `process_rx_batch`) and wakes the TX/timer thread only for timers, backpressure or lock contention (`WardenNicPumpConfig::inline_tx`, default on); the RX thread blocks in `epoll` with an explicit stop waker, so `rx_poll_timeout` went `25 ms -> 1 s`; a bounded RX spin window exists (`rx_spin`) but defaults off. Per round trip the request path now crosses 3 sleeping threads instead of 5 (Layer 1 crosses 2).
   - **Measured:** `cargo bench -p rvisor-worker-switch --bench l2_wakeup_bench` (2 runs x 5 trials): pump CPU per round trip `107-112 -> 25-32 us`, 100 idle pumps `6.95-7.94% -> 0.20-0.23%` of a core, 100 trickle pumps `41-44% -> 15-18%`. `guest_tcp_3col` 5 back-to-back before/after pairs (`crates/rvisor-infra-edge/BENCHMARKS.md` section 6.1): L2 p50 `234.83 -> 172.26 us`, L2-minus-L1 `~111 -> ~50 us`, L4 `314.27 -> 290.19 us` (same-run `runsc --network=sandbox` `303.35 us`). Layer 1 read `~112 us` on that loaded host versus `67.91 us` in section 6, so the absolute targets (L2 `< 150 us`, L4 `< 230 us`) are **not yet shown**; re-run on a quiet host.
   - **Remaining:** quiet-host / bare-metal re-measure of the targets; a blocking `Switch` loop (today `run_until` sleeps and the benches spin a core; it needs to wait on the sandbox TX ring `eventfd`s); the guest bench drivers return a constant `5 ms` `next_timer_wait`, which wakes each TX thread 200 times a second, so the warden's real driver must return real deadlines; 64 KiB `lo` MTU vs 1,500 B `eth0` MTU not evaluated.
   - **Touches:** `crates/rvisor-worker-switch/src/shm_nic.rs`, `crates/rvisor-worker-switch/src/switch.rs`, `crates/rvisor-infra-edge/BENCHMARKS.md`.
   - **Done when:** the remaining items above are done and `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` shows Layer 2 `< 150 us` p50 and Layer 4 `< 230 us` p50 beyond 3-trial spread on a quiet host.
   - **Depends on:** Step 1 (PR `#191`, merged).
   - **Size:** small (remaining).

6. **Wire `ServiceRouter` + `ServiceDomainRegistry` + `ApiIngressDirectory` end-to-end into `rvisor-infra-api`, `rvisor-infra-autoscaler`, and local stack (`@app.server(...)`).**
   - **Goal:** Run a real `@app.server(...)` service pool end-to-end through `rvisor-infra-api` (with configured `ingress_remote_signer`), `rvisor-infra-edge service-router`, `ServiceAutoscalerSignals`, and `rvisor-infra-autoscaler`.
   - **Touches:** `crates/rvisor-infra-edge/src/service_router.rs`, `crates/rvisor-infra-edge/src/api_client.rs`, `crates/rvisor-infra-edge/src/lib.rs` (CLI wiring for `--api-url`, `--service-domain`, remote signer), plus `control` (`rvisor-infra-api` remote signer flag + pool record, Issues `#105`, `#212`, `#216`) and `devex` (local stack + Python `@app.server`, Issue `#210`).
   - **Done when:** A live cross-process E2E test starts `rvisor-infra-api` (with signing key enabled) + `rvisor-infra-edge service-router` + replicas and passes TLS 1.3 remote-signed HTTPS requests on both the generated `*.<service_domain>` URL and a verified custom domain, plus scale-from-zero hold and bearer auth enforcement.
   - **Depends on:** Step 1 (PR `#235`), `control` enabling `ingress_remote_signer` in `rvisor-infra-api` binary and exposing pool records (Issues `#105`, `#212`, `#216`).
   - **Size:** medium.

7. **Run multi-host real-network benchmarks & 3-node Raft failover on rented Linux VMs (Issue `#229`).**
   - **Goal:** Replace single-host WSL2 loopback-only numbers for cross-worker `RVTN` v2 tunnels, edge-to-worker RTT, 3-node `ReplicatedPortBlockGroup` WAN failover, and `runsc --network=sandbox` vs `rvisor` on real multi-machine Linux (and bare-metal KVM once available).
   - **Done so far (PR `#318`):** `crates/rvisor-infra-edge/benches/multihost_tunnel.rs` runs a real `Switch` and `EdgeUdpNode` (4 MiB buffers, HMAC) on two hosts, with native UDP/TCP between the same hosts as the baseline column: 64 B RTT p50/p99 and switch -> edge bulk goodput. Roles and addresses come from the environment (`RVISOR_NET_ROLE=switch|edge`, `RVISOR_LISTEN`, `RVISOR_NET_PEER_ADDR`); with none set it runs both roles in one process over loopback. Loopback numbers and the two-host run (Issue `#319`, two rented 4-vCPU x86-64 VMs on one subnet) are in `crates/rvisor-infra-edge/BENCHMARKS.md` section 10: across the real network the tunnel carries 1.79 [1.67-1.91] Gbit/s against native UDP 4.84 [4.11-4.84], with 24-39% of tunnel datagrams dropped at the edge's tunnel socket in two of three trials (edge receive is the limit in those two; PR `#348`; the third trial's switch sent fewer datagrams, cause not shown). The RTT column is not comparable on that shape (likely polling asymmetry) and decides nothing.
   - **Left:** re-run on the same two machines after PR `#348` merges (default and `RVISOR_EDGE_TUNNEL_RX_THREADS=4`), and on an arm64 pair; 3-node `ReplicatedPortBlockGroup` failover across hosts (not built: needs 3 machines and a cross-process leader kill; match `bench_raft`'s `RVISOR_NODE_ID` / `RVISOR_LISTEN` / `RVISOR_RAFT_PEERS` from PR `#266`); `guest_tcp_3col` and `service_router_bench` across a real hop.
   - **Touches:** `crates/rvisor-infra-edge/benches/`, `crates/rvisor-infra-edge/BENCHMARKS.md`, `crates/rvisor-worker-switch/BENCHMARKS.md`.
   - **Done when:** Multi-host commands run cleanly from env-supplied peer addresses on rented machines, and raw 3-trial outputs + hardware descriptions are committed to `BENCHMARKS.md`.
   - **Depends on:** the orchestrator run in Issue `#319`.
   - **Size:** medium.

8. **M6 wide tail driven by `rvisor-conformance` gVisor socket syscall tests.**
   - **Goal:** Drive missing `sockopt/` options, interface ioctls (`SIOCGIF*`), netlink messages, `/proc/net/*` & `/proc/sys/net/*` entries, and UDP/ICMP/IPv6 edge cases from real gVisor syscall test failures.
   - **Touches:** `crates/rvisor-kernel-net/src/{sockopt/,netlink.rs,procfs.rs,sockabi.rs,vfs_seam.rs,stack/}`.
   - **Done when:** `cargo xtask conform` socket test pass rate is published in the 3-column (`native | runsc | rvisor`) matrix and tracked upward per PR.
   - **Depends on:** Step 3 and `devex`/`kernel` `rvisor-conformance` static gVisor socket suite (Issue `#6`).
   - **Size:** medium.

9. **M8 live-upgrade integration (`U1`, `U3`, `M8 Demo 1/4/7`).**
   - **Goal:** Register `rvisor-kernel-net`'s `V1->V2->V3` schema migrations in `rvisor-warden-snapshot` (`U1`), validate `rvisor-worker-switch` self-upgrade under jailed wardens (`export_sandbox_state`/`import_sandbox_state` + FD handover, Demo 4), and verify `StandbyWardenShmNic` commit/abort never replays ring frames or reuses TLS 1.3 record numbers (Demo 7).
   - **Touches:** `crates/rvisor-kernel-net/src/stack/snapshot.rs`, `crates/rvisor-worker-switch/src/{shm_nic.rs,switch.rs,lib.rs}`, `crates/rvisor-infra-edge/src/service_router.rs` (`GOAWAY` rollover tests), plus `kernel` (`U1`/`U3`) and `control` (`U5`).
   - **Done when:** M8 Demos 1, 4, and 7 pass in the workspace E2E suite with zero dropped connections or duplicate TLS record numbers.
   - **Depends on:** Step 3, `kernel` `U1`/`U3`, `control` `U5`.
   - **Size:** medium.

10. **M11 live migration & region evacuation (`L4`, `L10`, `L11`, M11 Demos 1/5/8/9).**
    - **Goal:** Integrate `Switch::{begin_move_out,prepare_move_in,attach_moved_sandbox}` + `drain_rx_from_checked` + `EdgeRouter` epoch cutover + `CrossRegionRelay` + `ReplicatedPortBlockGroup` address-pool draining into `rvisor-worker` / `rvisor-warden-snapshot` live migration and evacuation flows.
    - **Touches:** `crates/rvisor-worker-switch/src/{switch.rs,shm_nic.rs,tunnel.rs}`, `crates/rvisor-infra-edge/src/{router.rs,port_blocks.rs,relay.rs}`, plus `kernel` (`L1`) and `control` (`L7`, `L11`).
    - **Done when:** M11 Demos 1 (continuous move loop, 0 resets/duplicates), 5 (cross-AZ live TLS move), 8 (cross-region hairpin relay + new egress block), and 9 (region evacuation pool drain/retirement) pass end-to-end.
    - **Depends on:** Step 7, Step 9, `kernel` `L1`, `control` `L7`/`L11`.
    - **Size:** large.

11. **Internet egress for sandboxes (issue `#356` target, M6 demo 1).** *(Unprivileged path on branch `net-egress-uplink`, PR `#411`; raw L3 uplink open.)*
    - **Goal:** A guest opens TCP connections and sends UDP datagrams to real hosts outside the sandbox network, through the warden's stack and the worker switch, with no privileges on the host.
    - **Done (PR `#411`):** `HostSocketUplink` behind the `EgressUplink` seam in `rvisor-worker-switch`: per-sandbox gateway `NetStack` with an any-destination listener, host sockets per flow, the switch's policy first and the uplink's own destination refusals after, bounded flows and buffers, replies to the right sandbox's NIC. Loopback tests, the `egress_fetch` example against a real internet host by name, `egress_uplink_3col` (native | `runsc --network=sandbox` | rvisor) in `crates/rvisor-worker-switch/BENCHMARKS.md`.
    - **Open:** wire it into `rvisor-worker` (`HostSocketUplink::attach` where the worker builds its switch, flag `--egress-uplink host`), a row with a guest under the `rvisor-warden` binary, IPv6 and ICMP. Flows through it end on the worker, so they do not survive a sandbox move (M6 demo 3); the production path is a raw L3 uplink at the edge behind the same seam (raw/packet sockets or TUN with host routing, privileges and public addresses; on this host only measurable inside `unshare -Urn` against a peer namespace).
    - **Touches:** `crates/rvisor-worker-switch/src/{uplink/,switch.rs}`, `crates/rvisor-kernel-net/src/tcp/engine.rs`, `rvisor-worker` (wiring).
    - **Size:** medium (wiring small; raw L3 uplink medium).

---

## 4. Decisions

### Made

1. **Custom columnar TCP/IP stack over `smoltcp 0.14.0` and `netstack3-core 0.1.0` (T1):**
   - **Choice:** Custom `420 B/conn` V1 columnar plain-data TCP/IPv4/IPv6/UDP/ICMP stack with 4 KiB CoW extent buffers and 32 flow shards (`rvisor-kernel-net`, `#![forbid(unsafe_code)]`, zero external deps in TCP/IP).
   - **Settled by:** `crates/rvisor-kernel-net/BENCHMARKS.md` (`## Package T1 Stack Evaluation`, `## Headline Summary Across All Four Packages`) — `116.05 Mpps` @ 32T (`10.8×` `smoltcp`, `12.3×` `netstack3-core`), `67.60 MiB` RSS @ 50k conns (`51×` smaller than `netstack3-core`, `6.4×` smaller than `smoltcp`), `0.221–1.193 ms` snapshot pause, `83.34–119.83 Gbps` single-flow GSO.
   - **What would reopen it:** A protocol-conformance gap in `rvisor-conformance` (gVisor TCP suite) that proves prohibitively expensive to maintain vs an upstream stack acquiring plain-data table storage and CoW extent buffers.

2. **T9 TLS 1.3 warden/worker split — Option A2 custom server-only RFC 8446 handshake + `ring = "0.17"`:**
   - **Choice:** Option A2 (`rvisor-kernel-net::tls`, `120 B`/`216 B` serializable state, lazy AEAD restore, `KeyUpdate`, `WorkerRemoteSigner`) over `rustls 0.23.46` (`dangerous_extract_secrets()` omits `application_traffic_secret_N`, breaking post-migration `KeyUpdate`).
   - **Settled by:** `crates/rvisor-kernel-net/BENCHMARKS.md` (`## Headline Summary Across All Four Packages`) and `crates/rvisor-kernel-net/docs/t9-production-benchmarks.md` (`99.15/102.58 Gbps` AES-128-GCM; `0.431 ms` serialize / `0.928 ms` lazy restore @ 10k conns; live `OpenSSL 3.0.13` interop).
   - **What would reopen it:** Upstream `rustls` adding full serializable traffic-secret + post-migration `KeyUpdate` export without breaking `#![forbid(unsafe_code)]` or pause latency, or a requirement for TLS 1.2 / client-cert auth on warden-terminated ingress.

3. **Shared-address port-443 proxy tier & replica-pool L7 router — composed `(a) + (c)` (Issue `#101`, adopted in `design-notes/primitives.md` & `contracts.md` §10):**
   - **Choice:** Shared multi-tenant edge passes TLS through untouched with PROXY v2 (`(a)`); replica pools needing per-request L7 balancing run a dedicated first-party `ServiceRouter` inside the tenant boundary (`(c)`), with zero tenant code.
   - **Settled by:** `crates/rvisor-infra-edge/BENCHMARKS.md` (`## 4. Issue #101 Shared-Address Port-443 Proxy Tier Comparator Evaluation` and `## 7. Production ServiceRouter Benchmark`) — `(a)` hits `311,483 req/s/core` (`5.1×` shared L7) matching `HAProxy 2.8`; production `ServiceRouter` beats `HAProxy 2.8 nbthread 1` on warm H2 p50 (`341.6 us` vs `358.2 us`) and TLS 1.3 CPS (`4,524.3` vs `2,454.0` conns/s/core) while collapsing 1-conn 8-replica skew from `8.00× / 21.30 ms p99` to `1.08× / 7.01 ms p99`.
   - **What would reopen it:** A requirement to terminate TLS for many small low-RPS tenants without per-service router overhead where hardware/memory cost of per-service routers dominates multi-tenant blast-radius isolation.

4. **T10 egress port-block allocation — `Leased-Chunk+Detach` at scale (M6 Decision 7):**
   - **Choice:** `Placement-Time` for bring-up (`<= 10k creates/s`), `Leased-Chunk+Detach` in production (strictly dominates `First-Flow`).
   - **Settled by:** `crates/rvisor-infra-edge/BENCHMARKS.md` (`## 3. T10 Egress Port-Block Strategy Sweep (Decision 7)`) — at `50k creates/s`, `679` IPv4s (vs `3,274`), `0.39 MB` edge table (vs `48.0 MB`), `112.9` writes/s (vs `5,000`), `0 ms` wait.
   - **What would reopen it:** Workload profiles with `> 80%` egressing sandboxes and `< 10 s` lifetimes where per-worker chunk over-reservation exceeds `Placement-Time` IPv4 usage.

5. **Virtual NIC transport — `SharedMemNicPort` over `rvisor-ring` + `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` UDP tunnel buffers:**
   - **Choice:** `rvisor-ring` `memfd`+`eventfd` rings (`SharedMemNicPort` + `WardenShmNicPump`) over UDS/mutex rings; `4 MiB` `SO_RCVBUF`/`SO_SNDBUF` via `socket2` on `UdpTunnelTransport` and `EdgeUdpNode`.
   - **Settled by:** `crates/rvisor-worker-switch/BENCHMARKS.md` (`## Wave 3A: Virtual NIC Transport Comparison`: `103.73–219.12 Gbps`, `0.21 us p50` RTT, `11.5×` UDS) and `crates/rvisor-infra-edge/BENCHMARKS.md` (`## Pass 2 Follow-up: 4 MiB SO_RCVBUF / SO_SNDBUF`: eliminates `+8,166` `Udp: RcvbufErrors` to `0` / `0` retransmits under 4 MiB full-duplex TCP burst).
   - **What would reopen it:** Hardware NIC `AF_XDP` / `io_uring` zero-copy benchmarks on bare-metal Linux outperforming UDP sockets + `socket2` on multi-host 25–100 Gbps links.

6. **Per-service auth default switch (`DEFAULT_SERVICE_AUTH_REQUIRED`, PR `#235`):**
   - **Choice (owner decided on Issue `#210`: authenticated by default):** One constant `pub const DEFAULT_SERVICE_AUTH_REQUIRED: bool = true;` in `crates/rvisor-infra-edge/src/service_router.rs` (fail-closed `BearerTokens(vec![])` -> `401` before pool/scale-from-zero), so flipping to public-by-default is a one-line change.
   - **What would reopen it:** The owner reversing the default on Issue `#210` (a one-line change).

7. **Where the service token check sits — the pool's `ServiceRouter`, up whenever the server is, including at zero replicas (Issue `#210`; taken on CPU and the owner's rule, interim on memory):**
   - **Choice:** The bearer-token check stays in `ServiceRouter`, before the pool and scale-from-zero, and not in the replica's warden, so a refused request never wakes a replica (the owner's rule on `#210`: a request that will be refused should not start a replica).
   - **Settled on CPU by:** `crates/rvisor-infra-edge/BENCHMARKS.md` (`## 9. Where the Service Auth Check Sits`), `cargo bench -p rvisor-infra-edge --bench auth_wake_bench`, six trials at `e40e240`: an idle router uses `0 us` CPU and `0` context switches per minute; refusing a stranger on a new TLS 1.3 connection costs `0.36–0.48 ms` router CPU, against `3.3–4.1 ms` (`systrap`) / `4.8–7.5 ms` (`kvm`) for the floor of a wake (bare `rvisor-warden` boot + teardown, no TLS); `0` of `127,200` refusals reached the scale-from-zero hook. CPU break-even is `0` strangers per minute.
   - **Interim on memory:** the router holds `2,783–2,872 KiB` PSS (`2,082–2,154 KiB` over an empty process). The measured wake floor uses less memory-time than that below `10,156–20,683` strangers/min (`systrap`) or `452–909` (`kvm`) in every trial, so at low stranger rates the measured numbers favour the wake on memory; the choice accepts about `2 MiB` PSS per authenticated server. The floor excludes warden TLS, placement, image and linger, so the real break-even is lower.
   - **Measurement that settles memory:** a full refused wake's memory-time, with TLS terminated and the token checked in the warden, from placement through the replica's linger until scale-down (once a replica scale-down window exists), in the same run as this router.
   - **What would reopen it:** That measurement showing a full refused wake still cheaper in memory-time than a standing router at the stranger rates servers actually see, or routers shared across servers changing the per-server cost.

7. **Edge tunnel reactor: batched receive, MAC verified before the router lock, opt-in `SO_REUSEPORT` reactors (PR `#348`):**
   - **Choice:** `EdgeUdpNode` takes up to `tunnel_rx_batch = 32` datagrams per wake-up (`recv(MSG_DONTWAIT)` via `rustix`) and sends their internet-bound packets back to back; frames carrying a hairpin `seq` are sent as soon as they are routed. `verify_worker_frame` checks the HMAC before the router lock. `tunnel_rx_threads` (default `1`, the port stays exclusive) puts N reactors in one `SO_REUSEPORT` group, so each worker's flow stays on one reactor and in order; any same-uid process could join that group, so raise it only when the edge runs under a uid of its own. `sendmmsg` was measured and dropped (spreads overlapped).
   - **Settled by:** `cargo bench -p rvisor-infra-edge --bench edge_tunnel_rx` and `multihost_tunnel` before/after (`crates/rvisor-infra-edge/BENCHMARKS.md` section 11), loopback on one WSL2 host only. Shipped default (one reactor), one worker, end to end: 0.53-0.61 -> 0.77-0.84 Gbit/s medians. With 4 reactors and 8 workers: 47-79k -> 235-412k datagrams/s medians.
   - **What would reopen it:** a real-NIC run (section 10's rented machines) where the single-flow ceiling or the reactor count behaves differently; `UDP_SEGMENT` / `sendmmsg` re-measured with `ring::hmac`; a safe way to lock the reuseport group (`SO_ATTACH_REUSEPORT_CBPF`), which would let multi-reactor be the default.

### Open

1. **Cross-worker `RVTN` v2 tunnel transport & MAC algorithm at 10–25 Gbps (`UDP_SEGMENT`/`UDP_GRO` vs `io_uring` vs `AF_XDP`; AES-128-GCM vs `ring::hmac`):**
   - **Settled:** the MAC part of the Layer 3 -> Layer 4 drop. `ring::hmac` shipped (step 4); Layer 4 now tracks Layer 3 on this host.
   - **Question:** At 10–25 Gbps per worker, is `ring::hmac` (1.6-1.8 us per 1,500 B segment, 6.3-7.3 Gbps encode + verify per core here) still enough, or should intra-region traffic move to AES-128-GCM (0.44-0.53 us, and confidential)? That needs `RVTN` v3 (per-datagram nonce, 16 B tag) and a guarantee that no switch or edge repeats a nonce under the region-wide `tunnel_key`, restarts included. And how much do `UDP_SEGMENT`/`UDP_GRO` or `io_uring` add on top?
   - **Measurement that settles it:** 2-host real-NIC UDP tunnel benchmark (Issue `#229`) comparing `ring::hmac` vs AES-128-GCM vs each with `UDP_SEGMENT`/`UDP_GRO`, plus `tunnel_mac_bench` on arm64.
2. **`WardenShmNicPump` wakeup strategy (pure blocking `eventfd` vs adaptive short busy-poll spin before `eventfd`):**
   - **Interim answer:** remove hops rather than spin. Inline TX + TX-thread wake only on timers/backpressure + explicit RX stop wake is the default; `rx_spin` stays `0`. In `l2_wakeup_bench` (same run, 2 x 5 trials) a 25 us or 50 us spin window gave no RTT win beyond spread over inline TX and cost 2-4x its CPU under trickle traffic (`42-70%` vs `15-18%` of a core across 100 pumps); idle CPU is `~0.2%` across 100 pumps for every strategy now that the RX timeout re-wake is gone. Numbers: `crates/rvisor-worker-switch/BENCHMARKS.md` (`## Layer 2 Wakeup Strategy`).
   - **What would settle it:** the same bench and `guest_tcp_3col` on a quiet bare-metal host (WSL2 wakeups cost `~25-35 us` each, and every run here shared the host with other builds), where spin might show an RTT win beyond spread; if it does, weigh it against the trickle CPU row.
3. **Sandbox-to-sandbox IPv4 reachability (M6 Decision 1, open for owner):**
   - **Question:** Keep IPv6-only + DNS names between sandboxes (current implementation, like Fly) or allocate per-tenant private IPv4s for IPv4-only peer programs?
   - **Measurement/evidence that settles it:** Compatibility audit of target user workloads (distributed PyTorch/Ray/vLLM/Postgres) + owner decision.
4. **Remote TLS 1.3 signer latency & throughput under real WAN / cross-process RPC (`AsyncRemoteSignerPool` vs `rvisor-infra-api`):**
   - **Question:** What is the real new-connection CPS and p99 handshake latency over a real network hop (not loopback)?
   - **Measurement that settles it:** 2-host `service_router_bench` run with `TlsKeySource::RemoteSigner` pointing across a real network hop to `rvisor-infra-api` (`--ingress-signer-key`, once `control` exposes it).
5. **Real-hardware arm64 & bare-metal KVM numbers (not verified on WSL2 x86-64):**
   - **Question:** Does `rvisor` (`KvmPlatform` non-nested and arm64 Graviton) beat `runsc` on real bare-metal KVM and 16 KiB-page / 128 B-cache-line arm64?
   - **Measurement that settles it:** Same-run `guest_tcp_3col` + `t2_tcp_bench` + `tls_split` on rented bare-metal x86-64/arm64 hosts (Issue `#229`).

---

## 5. Traps

1. **Shell backticks inside double-quoted CLI args (`gh ... --body "..."`) hang forever:** Never put backticks inside `"..."` on a command line — bash executes them as command substitution, and `x86_64` is a real Linux command (`setarch` alias) that opens an interactive shell and blocks forever. Always pass `--body-file - <<'EOF'` (single-quoted heredoc delimiter).
2. **Unrelated CI flakes on `Linux (x86_64)`:** Default workspace CI regularly fails on non-network tests (do not chase them as network regressions; verify your crate passed in the job log and run `gh run rerun <run_id> --failed`):
   - `rvisor-warden::live_snapshot_restore` (`ExtentPool` leak assertions — Issue `#227`),
   - `rvisor-kernel-task::f7_threads_futex_and_s3_stw` (`regression_futex_unqueue_vs_concurrent_requeue_stress` / Issue `#150`),
   - `rvisor-kernel-platform::acceptance_k5_vdso` (`k5_vvar_clone_generation_and_odd_seqlock_torn_read_prevention`),
   - `rvisor-infra-registry::registry_gc` (`dedupe_vs_gc_chaos_stress_short_lived_passes`),
   - `rvisor-infra-log` raft cluster test (Issue `#149`).
3. **`runsc --rootless --network=sandbox do` silently falls back to `hostinet` (`mtu 0`):** If you run `runsc --rootless --network=sandbox do ...`, gVisor does NOT use its Go userspace netstack (`AF_PACKET`). To benchmark gVisor's real userspace netstack without sudo, use `unshare -Urn --pid --fork --mount-proc --kill-child` + 2-netns `veth mtu 1500` + OCI `runsc --platform=systrap --ignore-cgroups --network=sandbox run` with `{"type": "network", "path": "/proc/self/ns/net"}` in `config.json`, AND verify `/proc/net/dev` byte counts and `TCP_INFO` `snd_mss == 1420` (as implemented in `VethSandboxGuard` in PR `#191`).
4. **`runsc --network=sandbox` deletes the kernel IPv4 address from `veth1` on attach:** Re-running a second trial or `native Linux (veth)` trial on the same `veth1` fails unless you restore `10.200.0.2/24` on `veth1` before every trial (`VethSandboxGuard` already handles this).
5. **Host `net.core.rmem_default = 212,992` B silently drops UDP tunnel packets under high-BDP TCP bursts:** Leaving `std::net::UdpSocket` at default buffers caused `+8,166` `/proc/net/snmp` `Udp: RcvbufErrors` and a `20×` TCP retransmission storm under 4 MiB bursts. Always call `configure_udp_socket_buffers(..., DEFAULT_UDP_SOCKET_BUF_BYTES, DEFAULT_UDP_SOCKET_BUF_BYTES)` (`4 MiB` -> `8,388,608 B` kernel-doubled effective on this host where `rmem_max=wmem_max=4 MiB`) on every UDP tunnel socket, including test/bench peer sockets.
6. **Weak memory ordering & unlocked test-pump pauses pass on x86-64 and fail on `Linux (arm64)` CI:**
   - Use `Release`/`Acquire` (not `Relaxed`) on stats/counter handoffs read immediately after an atomic signal (`rvisor-worker-switch` PR `#179` caught on arm64).
   - Never pause a background test NIC pump with an unlocked `AtomicBool::store(false)` — an in-flight tick can race ahead of a blocking syscall test. Hold a `Mutex<bool>` across each tick (PR `#183` `612db90` fix).
7. **`rvisor-kernel-net` `stack/mod.rs` shard-to-`tx_queue` reordering race at 4+ Gbps (fixed by Step 2):** `NetStack::tcp_send` (vCPU thread) and `NetStack::process_rx_batch` (NIC RX thread) staged frames in thread-local `VecTxSink`s and released the TCP shard lock before pushing into `NetStack::tx_queue`, so ACK-triggered segments overtook earlier `tcp_send` segments. Frames are now routed while the emitting lock is held; keep it that way: any new path that emits frames must go through `NetStack::with_tx`, never stage frames and route them after the lock is dropped. The same concurrency also feeds the TCP engine clock values read before the lock, out of order between threads; RACK now clamps send timestamps to be monotonic, and anything else that compares per-segment times across callers needs the same care. Equal timestamps sort by sequence number, which is only true for original sends: retransmissions are stamped strictly after the last send, otherwise RACK sees a retransmission as sent before the segment just SACKed and resends it on every dupack.
8. **Standalone `rvisor-infra-api` binary quirks (Issue `#105`):**
   - Takes `--api-key` and `--ingress-signer-token`, and currently hardcodes `ingress_remote_signer: None` (`POST /v1/internal/ingress/sign` returns `503 signer_not_configured` until `control` wires a signer key flag).
   - `bounded_consistent_hash` expects `"key": "default"` (not `"source"`), `certs/fetch` expects server-returned `hostname`/`tenant_id`/`cert_id`, and `403 forbidden` must fail closed without poisoning the negative cache (all fixed in `api_client.rs` in PR `#225`).
9. **WSL2 host limits & unverified hardware characteristics:** This x86-64 host (`Linux 6.18.58.1-microsoft-standard-WSL2`, AMD Ryzen 9 9950X3D, 78 GiB RAM, nested `/dev/kvm`) cannot verify non-nested bare-metal KVM, native arm64 (16 KiB pages, 128 B cache lines, Graviton AES/NEON), physical NIC `AF_XDP`/`UDP_SEGMENT`/`UDP_GRO`/`io_uring`, multi-socket NUMA, or real WAN Raft/tunnel RTT. Never extrapolate WSL2 loopback numbers to bare-metal or multi-host claims.
10. **Git / `gh` worktree & squash-merge traps:**
    - `gh pr merge --squash --delete-branch` merges on GitHub then exits non-zero trying to delete a local branch checked out in a worktree; always remove the worktree (`git worktree remove ...`) then `git branch -D ...`.
    - When stacking branch B on branch A and branch A is squash-merged to `main`, `git merge origin/main` in B produces `add/add` conflicts; use `git rebase --onto origin/main <A-tip>` instead.
    - Every crate root, `tests/*.rs`, and `benches/*.rs` in the network swath must start with `#![forbid(unsafe_code)]`; `cargo xtask check` enforces the allowlist. (In `guest_tcp_3col.rs` and `live_guest_4layer_e2e.rs`, `unsafe` appears only inside raw string literals compiled externally as the guest musl ELF.)
    - Always check `cargo tree -p <crate>` when adding external workspace deps to ensure **0 proc-macros** and **0 CMake / `aws-lc`** builds (`tokio` without `macros`, `tokio-rustls` with `default-features = false, features = ["ring", "tls12"]`).
11. **Inter-region AEAD nonces must be unique per sender instance, never derived from ids alone (Issue `#320`):** `(nonce_salt, seq)` built from `worker_id`/`region_id` with `seq` starting at 1 repeated nonces on every restart, on peer re-registration, and between senders sharing a key. Now:
    - Switch: `NonceGenerator::new()` draws a random 32-bit salt and a random starting `seq` below `2^63` per process. Switch receivers keep no replay window, so `seq` needs no order. Two instances reuse a nonce only if their salts match and their `seq` ranges overlap.
    - Edge sender: each `PeerState` draws a random 32-bit salt and starts `seq` at wall-clock nanoseconds, so a restarted edge lands above every `seq` its last run sent. Re-registering a peer keeps salt and `seq`.
    - Edge salt bound: concurrent edges in one region sharing a tx key are separated only by that random salt (busy edges' `seq` ranges overlap). The chance that some pair collides is about `C(E,2) * 2^-32` per set of E concurrently running edges (E=16: ~2.8e-8; E=64: ~4.7e-7). Making it unique by construction needs a membership-assigned edge index in the salt, or per-sender subkeys from key provisioning. Neither exists yet.
    - Edge receiver: replay windows are keyed by `(source region, salt)`, so several edges in a region each get through. At most `MAX_RX_SALTS_PER_REGION` (64) salts have a live window. Beyond that, the least recently accepted salt is evicted into a `retired` map (salt -> highest delivered `seq`, at most `MAX_RETIRED_SALTS_PER_REGION` = 4096 entries). A returning salt only gets `seq` above its retired value, also after it re-enters the live table. A brand-new salt is a new sender instance with nothing delivered, so it needs no bound. When `retired` overflows, its lowest entry is folded into a per-region floor that applies only to salts in neither map.
    - Key changes: re-registration keeps this state unless `rx_key` or `key_id` changes; then it resets, since old-key frames no longer authenticate. That is the recovery when a future-stamped frame (sender clock far ahead) pushed a window ahead.
    - Never re-register a retired `(key_id, rx_key)`: its replay state is gone, so every frame captured under it would be accepted once more. A rollback of a key rotation needs a fresh key.
    - Residual: a sender idle long enough to be evicted from the live table **and** pushed out of `retired` (more than 4096 other salts retired since) is bounded by the floor, and may be rejected until its `seq` passes it.
12. **A Raft proposal that returned `Timeout` or `NotLeader` may still commit:** Retrying it as a new command applies it twice (the `replicated_port_block_raft_failover...` CI flake: `AddressAlreadyRegistered`, `PoolExhausted`; in production a double-leased chunk or a second block for one placement). Every `ReplicatedPortBlockGroup` mutation takes a `RequestId`: choose one per logical operation and reuse it on every retry. `PortBlockStateMachine` keeps, per id, the exact command bytes (without the timestamp) and the reply. A retry with the same bytes gets the original reply. The same id with different bytes gets `AllocatorError::RequestIdReused`. Never key such a table by a checksum: CRC-32 collisions are trivial to construct. The window holds the newest `RECENT_REQUEST_WINDOW` (`4096`) requests and at most `RECENT_REQUEST_BYTES` (1 MiB) of command and reply bytes, always keeping the newest one; it is part of the `RVPB` v2 snapshot. Compatibility is one way: a new binary reads v1 entries and snapshots, but an old binary decodes a v2 entry as a codec error and leaves its state alone (silent divergence) and cannot load a v2 snapshot. Every replica must run the new binary before the first v2 entry is proposed. Any new replicated state machine in the swath needs the same, or commands that are idempotent by construction.

---

## 6. Asked of others

### Cross-swath issues

- **`kernel` — Issue `#13` (plus `#172`, `#221`):** Wire `rvisor_kernel_net::vfs_seam::NetSubsystem` + `/proc/net` + `WardenShmNicPump` into `rvisor-warden` spawn/restore/clone (PR `#183` already landed socket syscalls in `rvisor-kernel-sys`), and expose `rvisor-warden-snapshot` `U1` schema registry hook for `rvisor-kernel-net` `V1->V2->V3` steps.
- **`control` — Issues `#12`, `#105`, `#212` (plus `#216`):**
  - `#12`: Wire `rvisor-worker` spawn/terminate/move hooks to `rvisor-worker-switch` (`register_sandbox`, `SharedMemNicPort` FD passing to `rvisor-warden`, `begin_move_out`/`prepare_move_in`/`attach_moved_sandbox`) and `PlacementRecord::egress_block` assignment via `ReplicatedPortBlockGroup`.
  - `#105`: Expose CLI flag/config in standalone `rvisor-infra-api` binary to populate `ingress_remote_signer: Some(...)` (currently hardcoded `None` -> `503 signer_not_configured` on `POST /v1/internal/ingress/sign`).
  - `#212`: Wire the `@app.server(...)` pool record + `rvisor-infra-autoscaler` polling of `ServiceRouter::signals()` (`ServiceAutoscalerSignals`) + lifecycle of per-service `rvisor-infra-edge service-router` instances.
- **`devex` — Issues `#192`, `#212` (plus `#6`, `#210`):**
  - `#192`: Integrate `crates/rvisor-infra-edge/benches/guest_tcp_3col.rs` (once PR `#191` merges) into `rvisor-bench` / `cargo xtask bench` 3-column scoreboard (`native | runsc | rvisor`).
  - `#212`: Start `rvisor-infra-edge service-router` in local stack (`rvisor local up`) with configurable `service_domain` (e.g. `svc.rvisor.local`) for Python SDK `@app.server(...)` E2E.
  - `#6`: Include gVisor's static socket/TCP/UDP/Unix/Netlink syscall tests in `rvisor-conformance` so network wide-tail work is test-driven.
- **Project owner — Issue `#210` & `design-notes/milestones.md` M6 Decision 1:**
  - Confirm whether `@app.server(...)` is authenticated by default (`DEFAULT_SERVICE_AUTH_REQUIRED = true` in PR `#235`, one-line flip if public-by-default is preferred).
  - Confirm M6 Decision 1: whether sandbox-to-sandbox networking remains IPv6 + DNS names only, or requires per-tenant private IPv4 allocation.
  - Register a dedicated production `service_domain` separate from the API domain when deploying outside local stack/tests (does not block development).

### Hardware requested under Issue `#229`

1. **Two small Linux x86-64 VMs, 4 vCPUs each, same region and private network (filed as Issue `#319`, about 15 min):**
   - **What it verifies (currently NOT verified; WSL2 is loopback-only):** cross-host `RVTN` v2 tunnel RTT and switch -> edge goodput through a real `Switch` and `EdgeUdpNode`, against native UDP/TCP between the same two hosts (`multihost_tunnel`). Optional in the same issue: the same two commands on two arm64 machines once one with a stock kernel exists.
   - **Needs installed:** `build-essential`, `git`, `curl`, the toolchain pinned in `rust-toolchain.toml`; `net.core.rmem_max` / `wmem_max` raised to `4194304` so the 4 MiB buffers are not clamped.
   - **Shape of run:** one command per machine, from a clean checkout (`main` once PR `#318` merges): the switch machine sets `RVISOR_NET_ROLE=switch RVISOR_LISTEN=0.0.0.0:$PORT`, the edge machine `RVISOR_NET_ROLE=edge RVISOR_NET_PEER_ADDR=$SWITCH_IP:$PORT`; either start order; both exit by themselves.
   - **Still to request once built:** 3-node `ReplicatedPortBlockGroup` failover (three 4-vCPU machines), `guest_tcp_3col` Layer 3/4 across a real hop, and remote-signer WAN handshake CPS (`service_router_bench`).
2. **One small native arm64 Linux VM (4 vCPUs, ~10 min):**
   - **What it verifies (currently NOT verified; WSL2 is x86-64):** Native arm64 `t2_tcp_bench`, `tls_split` (NEON/AES-CE), `nic_ring_bench`, `m6_e2e_bench`, and `service_router_bench` on 16 KiB / 4 KiB pages and arm64 cache lines.
   - **One command (already works from clean checkout of `main`):** `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench && cargo bench -p rvisor-kernel-net --bench tls_split && cargo bench -p rvisor-worker-switch --bench nic_ring_bench && cargo bench -p rvisor-infra-edge --bench m6_e2e_bench` (takes ~5 min).
   - **Run once (issue `#373`):** `t2_tcp_bench`, `tls_split`, `nic_ring_bench`, `tunnel_mac_bench`, `l2_wakeup_bench` and `m6_e2e_bench`, five of them at `3cd2f55` on one rented Neoverse-V1 machine (8 vCPUs, 4 KiB pages), one invocation each; `l2_wakeup_bench` exited `101` there (open-file limit) and ran once at `c41fb73` on a second machine of the same shape with the limit raised. All are recorded in the three crates' `BENCHMARKS.md` under "Native arm64 Run". Left: `service_router_bench`, 16 KiB and 64 KiB pages, a second invocation for run-to-run spread, and whether the 25 us RX spin window is worth its CPU (it halved the Layer 2 RTT p50 there; `crates/rvisor-worker-switch/BENCHMARKS.md`).
3. **One bare-metal Linux x86-64 host with non-nested `/dev/kvm` (once quota granted, ~15 min):**
   - **What it verifies (currently NOT verified; WSL2 `/dev/kvm` is nested):** Real bare-metal `KvmPlatform` vs `SeccompTrapPlatform` vs `runsc --platform=systrap --network=sandbox` vs `runsc --platform=kvm --network=sandbox` vs `native Linux (veth mtu 1500)` in the same 3-trial invocation.
   - **One command (once PR `#191` merges to `main`):** `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` (takes ~3 min; requires `rustc 1.100.0`, `x86_64-unknown-linux-musl`, `runsc`, `iproute2`, unprivileged `unshare -Urn`).
