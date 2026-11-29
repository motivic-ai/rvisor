# Network Swath Handover Roadmap

Crates owned: `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge` (all strictly `#![forbid(unsafe_code)]` across crate roots, tests, and benches). Base checked: `origin/main` at `93b58e8` + PR `#183`.

---

## 1. State on `main`

Every network-crate test runs permanently in default `cargo test` (`0` ignored across all 3 crates: `138 + 42 + 74 = 254` tests, plus `11` socket syscall tests merged into `rvisor-kernel-sys` via PR `#183`).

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
  - Proof: `cargo test -p rvisor-infra-edge` (`74 passed; 0 failed; 0 ignored`) and `cargo bench -p rvisor-infra-edge --bench service_router_bench` (vs same-run `HAProxy 2.8.32 nbthread 1`: warm H2 p50 `341.6 us` vs `358.2 us`; TLS 1.3 CPS `4,524.3` vs `2,454.0` conns/s/core; 1-conn 8-replica skew `1.08x / 7.01 ms p99` vs pass-through `8.00x / 21.30 ms p99`; 50 ms scale-from-zero TTFB `51.67 ms p50`).

---

## 2. In flight

No broken or uncommitted WIP exists in any network worktree; all branches below are clean and pushed to `origin`.

1. **PR `#191` — branch `net-guest-tcp-3col` (`170b1c7`), worktree `rvisor-worktrees/net-guest-tcp-3col`:**
   - **What:** Live 4-layer x86-64 musl guest TCP E2E test (`crates/rvisor-infra-edge/tests/live_guest_4layer_e2e.rs`), like-for-like 3-column benchmark (`crates/rvisor-infra-edge/benches/guest_tcp_3col.rs`: `native Linux (veth mtu 1500)` | `runsc --platform=systrap --network=sandbox (veth mtu 1500)` | `rvisor` Layer 1–4 cost attribution ladder under unmodified `TcpConfig::default()` + 4 MiB UDP buffers), and recorded 3-trial numbers at `80a056d` in `crates/rvisor-infra-edge/BENCHMARKS.md` §6. Strictly 5 files (`crates/rvisor-infra-edge/{Cargo.toml,BENCHMARKS.md,benches/guest_tcp_3col.rs,tests/live_guest_4layer_e2e.rs}` + `Cargo.lock`), zero files outside `network` swath.
   - **Build / test status:** Passes locally (`cargo xtask check` exit `0`; `cargo test -p rvisor-infra-edge` `76 passed; 0 failed; 0 ignored` on x86-64 Linux; `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` ran 3 trials at `80a056d` with exit `0`). On CI: `Linux (arm64)` **PASS** (`6m9s`); `Linux (x86_64)` passed `rvisor-infra-edge` then hit an unrelated `rvisor-kernel-platform` test flake (`k5_vvar_clone_generation_and_odd_seqlock_torn_read_prevention`), failed-job rerun currently running.
   - **Review status:** Non-author network lead LGTM posted on PR `#191`; **0 open review findings**.
   - **What is left:** Wait for `Linux (x86_64)` rerun green (rerun `--failed` again if it hits another unrelated workspace flake), then `gh pr merge 191 --squash --delete-branch` and remove worktree `rvisor-worktrees/net-guest-tcp-3col`.

2. **PR `#235` — branch `net-service-urls` (`0c94dfa`), worktree `rvisor-worktrees/net-service-urls`:**
   - **What:** Issue `#210` follow-up strictly inside 4 files of `crates/rvisor-infra-edge/` (`src/service_domains.rs`, `src/service_router.rs`, `src/lib.rs`, `tests/service_router_e2e.rs`; `Cargo.toml` unchanged, 0 new deps, files 100% disjoint from PR `#191`): single-constant `DEFAULT_SERVICE_AUTH_REQUIRED = true` + fail-closed `BearerTokens(vec![])`, single-DNS-label `<= 63 B` generated URLs (`format_service_label` / `format_service_fqdn`, `<= 56` prefix + `-{6-hex SHA-256}`) under configurable `service_domain`, `ServiceDomainRegistry` (`PendingProof` TXT constant-time check -> `Verified` -> `DanglingTombstone` anti-takeover 404 on `delete_service`), and multi-cert SNI (`ServiceCertResolver`) + HTTP `:authority`/`Host` anti-domain-fronting enforcement.
   - **Build / test status:** Passes locally (`cargo xtask check` exit `0`; `cargo test -p rvisor-infra-edge` `82 passed; 0 failed; 0 ignored`). On CI: `Linux (arm64)` **PASS**; `Linux (x86_64)` passed all 82 `rvisor-infra-edge` tests then hit unrelated `rvisor-warden` flake tracked in Issue `#227` (`live_x86_64_full_snapshot_pager_lazy_restore_and_blob_profile_warm_preload`).
   - **Review status:** Non-author network lead LGTM posted on PR `#235`; **0 open review findings**.
   - **What is left:** Trigger `gh run rerun 46282377153 --failed`, wait for `Linux (x86_64)` green, then `gh pr merge 235 --squash --delete-branch` and remove worktree `rvisor-worktrees/net-service-urls`.

3. **Branch `lead-network` (`250c079`), worktree `rvisor-worktrees/lead-network`:**
   - **What:** Synced with `origin/main` through PR `#183` + `#225` + `#228` (no unmerged code changes; checked out `net-roadmap-handover` in this worktree to write PR `#239`). `docs/swaths/network.md` on `main` is one pass behind (reflects Pass 2; needs a brief sync once `#191` and `#235` merge).
   - **Other stale local branches (no worktrees, already superseded/merged on `main`):** `net-t3-t4-unix-netlink`, `net-t6-switch`, `net-t7-t10-edge`, `net-t9-tls-eval` (Pass 1 branches already squash-merged in PRs `#41`, `#42`, `#45`, `#48`; safe to delete).

---

## 3. Next steps, in order

Ordered to get real guest workloads running and measured against `runsc` soonest, then down `design-notes/milestones.md` (M6 -> Compute Primitives -> M8 -> M11) in decreasing detail.

1. **Merge PR `#191` and PR `#235`, then sync `docs/swaths/network.md`.**
   - **Touches:** GitHub PRs `#191` (`net-guest-tcp-3col`), `#235` (`net-service-urls`), and `docs/swaths/network.md`.
   - **Done when:** `gh pr checks 191` and `gh pr checks 235` both pass `Linux (x86_64)` and `Linux (arm64)` (rerun `--failed` if unrelated flakes hit), both squash-merged to `main`, worktrees removed, and on `main`: `cargo test -p rvisor-infra-edge` reports `84 passed; 0 failed; 0 ignored` (on x86-64 Linux).
   - **Depends on:** Nothing (both already have non-author lead LGTM and `Linux (arm64)` green).
   - **Size:** small.

2. **Fix `NetStack` concurrent shard-to-`tx_queue` frame reordering under 4+ Gbps bursts.**
   - **Goal:** Eliminate spurious guest-side fast-retransmits (`272` on L1, `118` on L2, `1,568` on L3 Trial 2 in `guest_tcp_3col`) caused when `NetStack::tcp_send` and `NetStack::process_rx_batch` release the TCP shard lock before draining their thread-local `VecTxSink` into `NetStack::tx_queue`.
   - **Touches:** `crates/rvisor-kernel-net/src/stack/mod.rs`, `crates/rvisor-kernel-net/tests/` (add concurrent TX/RX reordering regression test), `crates/rvisor-infra-edge/BENCHMARKS.md` (re-measure `guest_tcp_3col`).
   - **Done when:** `cargo test -p rvisor-kernel-net` passes with the new regression test AND `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` reports `0 / 0` retransmits across all 3 trials on Layers 1, 2, 3, and 4 (currently only Layer 4 is `0 / 0`).
   - **Depends on:** Step 1 (PR `#191`).
   - **Size:** small.

3. **Wire `NetSubsystem` + `WardenShmNicPump` into `rvisor-warden` and `rvisor-worker` for real guest M6 workloads & `rvisor-bench` 3-column scoreboard.**
   - **Goal:** Run an unmodified musl/ubuntu-slim guest binary (`curl`, `apt-get`, and `guest_tcp_bench`) through the real `rvisor-warden` binary + `rvisor-worker --personality switch` + `rvisor-infra-edge` and plug it into `rvisor-bench` (`native | runsc | rvisor`).
   - **Touches:** `crates/rvisor-kernel-net/src/vfs_seam.rs`, `crates/rvisor-worker-switch/src/shm_nic.rs` (only if small glue needed), plus coordination with `kernel` (`crates/rvisor-warden/`, Issue `#13`), `control` (`crates/rvisor-worker/`, Issue `#12`), and `devex` (`crates/rvisor-bench/`, Issue `#192`).
   - **Done when:** `cargo xtask bench` runs the 3-column (`native Linux` | `runsc --platform=systrap --network=sandbox` | `rvisor-warden`) TCP guest workload and a live `rvisor-warden` E2E test passes M6 Demo 1 (`curl` HTTPS through `NetStack` + `Switch` + `Edge`).
   - **Depends on:** Step 1 (PR `#191`), `kernel` M2 rootfs + `rvisor-warden` `NetSubsystem` wiring (Issue `#13`, `#221`), `control` worker-to-switch registration on spawn (Issue `#12`), `devex` `rvisor-bench` hookup (Issue `#192`).
   - **Size:** medium.

4. **Replace pure-Rust per-1,500 B-segment HMAC-SHA256 in `RVTN` v2 with `ring::hmac` + enable GSO (`gso_enabled = true`) / `UDP_SEGMENT` (`L4` throughput hill-climb).**
   - **Goal:** Close the `3.4×` Layer 3 -> Layer 4 bulk throughput drop (`1,357.7 -> 403.6 Mbps` in `guest_tcp_3col`) where pure-Rust SHA-256 HMAC runs per 1,500 B segment.
   - **Touches:** `crates/rvisor-worker-switch/src/tunnel.rs`, `crates/rvisor-worker-switch/Cargo.toml` (add workspace `ring`), `crates/rvisor-infra-edge/src/router.rs`, `crates/rvisor-infra-edge/BENCHMARKS.md`.
   - **Done when:** `cargo test -p rvisor-worker-switch -p rvisor-infra-edge` passes (preserving `canonical_rvtn_wire_format_bit_for_bit_parity`) AND `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` Layer 4 2 MiB echo goodput increases materially above `403.6 Mbps` (target `> 1,200 Mbps` with `0 / 0` retransmits) in a 3-trial run recorded in `BENCHMARKS.md`.
   - **Depends on:** Step 1 (PR `#191`) and Step 2.
   - **Size:** medium.

5. **Cut `+131.91 us` Layer 2 RTT (`WardenShmNicPump` `eventfd` + `Switch` handoff) and optimize in-sandbox loopback MTU.**
   - **Goal:** Reduce `+L2` latency (`61.7%` of L1->L4 added RTT in `guest_tcp_3col`: `67.91 -> 199.82 us`) via adaptive short spin-before-`eventfd` / direct batched wake in `WardenShmNicPump` + switch RX loop, and evaluate 64 KiB `lo` MTU vs 1,500 B `eth0` MTU.
   - **Touches:** `crates/rvisor-worker-switch/src/shm_nic.rs`, `crates/rvisor-worker-switch/src/switch.rs`, `crates/rvisor-kernel-net/src/stack/mod.rs`, `crates/rvisor-infra-edge/BENCHMARKS.md`.
   - **Done when:** `cargo test -p rvisor-worker-switch -p rvisor-infra-edge` passes AND `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` shows a measured median RTT drop beyond 3-trial spread on Layer 2 (`< 150 us` p50) and Layer 4 (`< 230 us` p50, beating `runsc --network=sandbox` `268.14 us` p50 end-to-end).
   - **Depends on:** Step 1 (PR `#191`).
   - **Size:** medium.

6. **Wire `ServiceRouter` + `ServiceDomainRegistry` + `ApiIngressDirectory` end-to-end into `rvisor-infra-api`, `rvisor-infra-autoscaler`, and local stack (`@app.server(...)`).**
   - **Goal:** Run a real `@app.server(...)` service pool end-to-end through `rvisor-infra-api` (with configured `ingress_remote_signer`), `rvisor-infra-edge service-router`, `ServiceAutoscalerSignals`, and `rvisor-infra-autoscaler`.
   - **Touches:** `crates/rvisor-infra-edge/src/service_router.rs`, `crates/rvisor-infra-edge/src/api_client.rs`, `crates/rvisor-infra-edge/src/lib.rs` (CLI wiring for `--api-url`, `--service-domain`, remote signer), plus `control` (`rvisor-infra-api` remote signer flag + pool record, Issues `#105`, `#212`, `#216`) and `devex` (local stack + Python `@app.server`, Issue `#210`).
   - **Done when:** A live cross-process E2E test starts `rvisor-infra-api` (with signing key enabled) + `rvisor-infra-edge service-router` + replicas and passes TLS 1.3 remote-signed HTTPS requests on both the generated `*.<service_domain>` URL and a verified custom domain, plus scale-from-zero hold and bearer auth enforcement.
   - **Depends on:** Step 1 (PR `#235`), `control` enabling `ingress_remote_signer` in `rvisor-infra-api` binary and exposing pool records (Issues `#105`, `#212`, `#216`).
   - **Size:** medium.

7. **Run multi-host real-network benchmarks & 3-node Raft failover on rented Linux VMs (Issue `#229`).**
   - **Goal:** Replace single-host WSL2 loopback-only numbers for cross-worker `RVTN` v2 tunnels, edge-to-worker RTT, 3-node `ReplicatedPortBlockGroup` WAN failover, and `runsc --network=sandbox` vs `rvisor` on real multi-machine Linux (and bare-metal KVM once available).
   - **Touches:** `crates/rvisor-infra-edge/benches/` (env-var peer addresses for multi-host mode), `crates/rvisor-infra-edge/BENCHMARKS.md`, `crates/rvisor-worker-switch/BENCHMARKS.md`.
   - **Done when:** Multi-host commands run cleanly from env-supplied peer addresses on rented machines via Issue `#229`, and raw 3-trial outputs + hardware descriptions are committed to `BENCHMARKS.md`.
   - **Depends on:** Step 4, Step 5, and orchestrator hardware request under Issue `#229`.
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
   - **Settled on CPU by:** `crates/rvisor-infra-edge/BENCHMARKS.md` (`## 8. Where the Service Auth Check Sits`), `cargo bench -p rvisor-infra-edge --bench auth_wake_bench`, six trials at `e40e240`: an idle router uses `0 us` CPU and `0` context switches per minute; refusing a stranger on a new TLS 1.3 connection costs `0.36–0.48 ms` router CPU, against `3.3–4.1 ms` (`systrap`) / `4.8–7.5 ms` (`kvm`) for the floor of a wake (bare `rvisor-warden` boot + teardown, no TLS); `0` of `127,200` refusals reached the scale-from-zero hook. CPU break-even is `0` strangers per minute.
   - **Interim on memory:** the router holds `2,783–2,872 KiB` PSS (`2,082–2,154 KiB` over an empty process). The measured wake floor uses less memory-time than that below `10,156–20,683` strangers/min (`systrap`) or `452–909` (`kvm`) in every trial, so at low stranger rates the measured numbers favour the wake on memory; the choice accepts about `2 MiB` PSS per authenticated server. The floor excludes warden TLS, placement, image and linger, so the real break-even is lower.
   - **Measurement that settles memory:** a full refused wake's memory-time, with TLS terminated and the token checked in the warden, from placement through the replica's linger until scale-down (once a replica scale-down window exists), in the same run as this router.
   - **What would reopen it:** That measurement showing a full refused wake still cheaper in memory-time than a standing router at the stranger rates servers actually see, or routers shared across servers changing the per-server cost.

### Open

1. **Cross-worker `RVTN` v2 tunnel transport & MAC algorithm at 10–25 Gbps (HMAC-SHA256 `ring::hmac` + `UDP_SEGMENT`/`UDP_GRO` vs `io_uring` vs `AF_XDP`):**
   - **Question:** How much of the `-954.1 Mbps` Layer 3 -> Layer 4 drop (`guest_tcp_3col`) is recovered by `ring::hmac` + GSO vs needing `UDP_SEGMENT`/`UDP_GRO` or `io_uring`?
   - **Measurement that settles it:** Same-run 3-trial `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` (Layer 4) and 2-host real-NIC UDP tunnel benchmark (Issue `#229`) comparing pure-Rust HMAC vs `ring::hmac` vs `ring::hmac` + GSO/`UDP_SEGMENT`.
2. **`WardenShmNicPump` wakeup strategy (pure blocking `eventfd` vs adaptive short busy-poll spin before `eventfd`):**
   - **Question:** Can adaptive spin cut `+131.91 us` Layer 2 RTT (`guest_tcp_3col`) without burning idle host CPU across 100+ idle sandboxes per worker?
   - **Measurement that settles it:** Same-run `guest_tcp_3col` Layer 2 p50/p99 RTT paired with idle CPU% measurement across 100 idle sandboxes on one worker.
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
7. **`rvisor-kernel-net` `stack/mod.rs` shard-to-`tx_queue` reordering race at 4+ Gbps:** `NetStack::tcp_send` (vCPU thread) and `NetStack::process_rx_batch` (NIC RX thread) stage frames in thread-local `VecTxSink`s and release the TCP shard lock before pushing into `NetStack::tx_queue`, causing ACK-triggered segments to overtake earlier `tcp_send` segments and trigger spurious guest fast-retransmits on high-rate L1/L2/L3 (Step 2 above).
8. **Standalone `rvisor-infra-api` binary quirks (Issue `#105`):**
   - Takes `--api-key` and `--ingress-signer-token`, and currently hardcodes `ingress_remote_signer: None` (`POST /v1/internal/ingress/sign` returns `503 signer_not_configured` until `control` wires a signer key flag).
   - `bounded_consistent_hash` expects `"key": "default"` (not `"source"`), `certs/fetch` expects server-returned `hostname`/`tenant_id`/`cert_id`, and `403 forbidden` must fail closed without poisoning the negative cache (all fixed in `api_client.rs` in PR `#225`).
9. **WSL2 host limits & unverified hardware characteristics:** This x86-64 host (`Linux 6.18.58.1-microsoft-standard-WSL2`, AMD Ryzen 9 9950X3D, 78 GiB RAM, nested `/dev/kvm`) cannot verify non-nested bare-metal KVM, native arm64 (16 KiB pages, 128 B cache lines, Graviton AES/NEON), physical NIC `AF_XDP`/`UDP_SEGMENT`/`UDP_GRO`/`io_uring`, multi-socket NUMA, or real WAN Raft/tunnel RTT. Never extrapolate WSL2 loopback numbers to bare-metal or multi-host claims.
10. **Git / `gh` worktree & squash-merge traps:**
    - `gh pr merge --squash --delete-branch` merges on GitHub then exits non-zero trying to delete a local branch checked out in a worktree; always remove the worktree (`git worktree remove ...`) then `git branch -D ...`.
    - When stacking branch B on branch A and branch A is squash-merged to `main`, `git merge origin/main` in B produces `add/add` conflicts; use `git rebase --onto origin/main <A-tip>` instead.
    - Every crate root, `tests/*.rs`, and `benches/*.rs` in the network swath must start with `#![forbid(unsafe_code)]`; `cargo xtask check` enforces the allowlist. (In `guest_tcp_3col.rs` and `live_guest_4layer_e2e.rs`, `unsafe` appears only inside raw string literals compiled externally as the guest musl ELF.)
    - Always check `cargo tree -p <crate>` when adding external workspace deps to ensure **0 proc-macros** and **0 CMake / `aws-lc`** builds (`tokio` without `macros`, `tokio-rustls` with `default-features = false, features = ["ring", "tls12"]`).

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

### Hardware requested under Issue `#229` (not yet filed on a `[to:orchestrator]` hardware issue — next agent should file once Step 7's env-var peer-address flag is added)

1. **Three small Linux x86-64 VMs (4 vCPUs each, real private network between them, ~15 min total):**
   - **What it verifies (currently NOT verified; WSL2 is loopback-only):** Real cross-host `RVTN` v2 UDP tunnel throughput/RTT (`rvisor-worker-switch` <-> `rvisor-infra-edge` + `guest_tcp_3col` Layer 3/4), 3-node real-network Multi-Raft `ReplicatedPortBlockGroup` failover latency, and remote-signer WAN handshake CPS (`service_router_bench` over a real hop).
   - **Needs installed:** Rust toolchain (`1.100.0`), `musl-tools` / `x86_64-linux-musl` target, `iproute2`, `runsc`, Docker (`haproxy:2.8-alpine` for `service_router_bench`).
   - **Shape of run:** Add env-var peer addresses (`RVISOR_NET_PEER_ADDR`, `RVISOR_EDGE_ADDR`, `RVISOR_SIGNER_URL`) in Step 7 so the orchestrator can run one command per host with zero hardcoded IPs/hostnames.
2. **One small native arm64 Linux VM (4 vCPUs, ~10 min):**
   - **What it verifies (currently NOT verified; WSL2 is x86-64):** Native arm64 `t2_tcp_bench`, `tls_split` (NEON/AES-CE), `nic_ring_bench`, `m6_e2e_bench`, and `service_router_bench` on 16 KiB / 4 KiB pages and arm64 cache lines.
   - **One command (already works from clean checkout of `main`):** `cargo bench -p rvisor-kernel-net --bench t2_tcp_bench && cargo bench -p rvisor-kernel-net --bench tls_split && cargo bench -p rvisor-worker-switch --bench nic_ring_bench && cargo bench -p rvisor-infra-edge --bench m6_e2e_bench` (takes ~5 min).
3. **One bare-metal Linux x86-64 host with non-nested `/dev/kvm` (once quota granted, ~15 min):**
   - **What it verifies (currently NOT verified; WSL2 `/dev/kvm` is nested):** Real bare-metal `KvmPlatform` vs `SeccompTrapPlatform` vs `runsc --platform=systrap --network=sandbox` vs `runsc --platform=kvm --network=sandbox` vs `native Linux (veth mtu 1500)` in the same 3-trial invocation.
   - **One command (once PR `#191` merges to `main`):** `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col` (takes ~3 min; requires `rustc 1.100.0`, `x86_64-unknown-linux-musl`, `runsc`, `iproute2`, unprivileged `unshare -Urn`).
