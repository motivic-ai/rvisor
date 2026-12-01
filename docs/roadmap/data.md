# Data Swath — Roadmap (Phase 2 & Phase 3 Core Data Plane Complete)

**Owned crates:** `rvisor-lease` (shared), `rvisor-infra-data` (infra), `rvisor-worker-data` (worker), `rvisor-warden-data` (warden). All four carry `#![forbid(unsafe_code)]`. `rvisor-lease` has zero external Rust dependencies beyond workspace crates (`rvisor-protocol`); `rvisor-worker-data` depends on `rustls` and `rustls-pki-types` (plus workspace `rvisor-ring`, `rvisor-lease`, `rvisor-infra-svid`) with zero runtime dependency on `rvisor-infra-data`; `rvisor-warden-data` depends on `mio` (plus workspace `rvisor-ring`, `rvisor-lease`, kernel crates) with zero runtime dependency on `rvisor-infra-data`; `rvisor-infra-data` depends on `crc32c` (unconditional per Decision 11 / PR `#1125`), `rustls`, `rustls-pki-types`, and Unix `signal-hook`.  
**Related docs, with the data crates as of `main` `9781c6f9`:** `docs/swaths/data.md`, `crates/rvisor-infra-data/WIRE_PROTOCOL.md`, `crates/rvisor-infra-data/MULTIHOST.md`, `crates/rvisor-lease/BENCHMARKS.md`, `crates/rvisor-worker-data/BENCHMARKS.md`, `crates/rvisor-warden-data/BENCHMARKS.md`, `crates/rvisor-infra-data/BENCHMARKS.md`, `crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md`.  
**Host verification note:** Local development runs below were executed on `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 on WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`), `rustc 1.100.0 (0ef1bc386 2026-11-09)`, Python `3.12.3`. Real-hardware NVMe and quiet-machine runs were executed on rented AWS EC2 instances by the orchestrator (issues `#255`, `#473`, `#710`, `#972`). `arm64` unit/integration tests (including live stock-Ubuntu Python SDK E2E over `/run/rvisor/data` direct and hybrid `WorkerRelayDataFile` in PRs `#1159` and `#1313`, plus CLI mTLS 1.3 Raft in PR `#1276`) are verified via Blacksmith `Linux (arm64)` CI runners (no local `arm64` benchmarks).

---

## 1. State on `main` (`9781c6f9`)

### Core crates, Phase 1, Phase 2 & Phase 3 Data Plane (all merged on `main`)
- **Swath registration & crate scaffolding (PR #108):** 4 `#![forbid(unsafe_code)]` crates wired into workspace `Cargo.toml` and root `AGENTS.md`.
- **`rvisor-lease` — generalized lease/lock engine (PR #132):** `LeaseEngine`, `Clock`/`SystemClock`/`ManualClock`, monotonic `FencingToken`, `LeaseMode::{Exclusive, Reentrant, Shared}`, `LeaseCheckOk`/`LeaseCheckError::{Expired, Taken, NotHeld}`, token-fenced recall progress, leader-change grace, `RVLC`/`RVLS` binary WAL/snapshot codecs, `VolumeLeaseAdapter`.
  - Benchmarks (`0b70e0a`, `crates/rvisor-lease/BENCHMARKS.md`): `36.23 M ops/s` (`p50 130 ns`) at 1 resource; `33.61 M ops/s` at 10k resources; `RLock` depth=8 `42.11 M ops/s`; `RWLock` 16 readers `12.61 M ops/s`; WAL codec+apply `9.67 M cmds/s`.
- **`rvisor-worker-data` & `rvisor-warden-data` — hybrid local shared-memory fast path, regional Raft upstream relay, scoped `/run/rvisor/data`, warden integration & live Ubuntu Python E2E (PR #136, #182, #285, #596, #606, #632, #646, #670, #950, #988, #1159, #1275, #1313):**
  - Direct single-reader `ShmRing` Queue (`144.70–147.52 M msgs/s` 64 B, 45.7–46.2× competing broker), competing multi-reader broker (`LocalMultiReaderQueue`), `LocalRing`, `WorkerDataDaemon` + `run_data_relay_main` (`rvisor-worker --personality data`, PR #182), `WardenDataClient` over `SCM_RIGHTS` + `rvisor_ring::RingPair` (`240 ns` p50 `Ping` RTT, `43.55–44.46 M msgs/s` 64 B), `LeaseGuardian` (`7.66–7.85 ns/op`), `DataSessionSnapshot`.
  - **PR #285 (`data-guest-3col`):** Guest data character device `/run/rvisor/data` (`DataFile`) and 3-column guest benchmark (`cargo bench -p rvisor-warden-data --bench guest_data_3col`), verified on a quiet AWS x86-64 machine in issue `#972`.
  - **PR #606 / #632 / #646 / #670 / #950:** `DataScope` namespace pinning, guest opcode allowlist, per-sandbox `object_id`/`session_id` isolation (`#606`); `DataFile` snapshot/clone connection detachment and warden handover lock continuity (`#632`); `LeaseGuardian` automatic expiry stop wired into scoped `/run/rvisor/data` (`#646`); same-worker `RingPair` fast path via `WorkerRelayDataFile` (`#670`); `WorkerDataDaemon` upgrade/restart continuity and `WorkerRelayDataFile` reconnect recovery (`#950`, P2.7).
  - **PR #596 (`c3df7f72`, closes `#300`) & PR #988 (`9d728ce8`, P2.2):** `GuestFs::add_custom_node` + `rvisor-warden` `--data-socket`, `--data-worker-socket`, `--data-namespace`, `LeaseGuardian` expiry stop, M3 clone detachment, M8 blue-green handover lock continuity, and `guest_data_3col` `WorkerRelay` column.
  - **PR #1159 (`0085c25d`, P2.3):** Stock Ubuntu `/usr/bin/python3` (`Python 3.12.3`) running the real Python SDK (`python/src/rvisor/data.py` + `data_client.py`) inside live `rvisor-warden` over `/run/rvisor/data` (`S_ISCHR` auto-detect, `RVISOR_DATA_URL` unset) covering `Ring`, `Queue` (`QueueStatsV2`), `Dict`, `Counter`, `Lock`, ephemeral session cleanup on exit, multi-tenant namespace isolation (`StatusCode.UNAUTHORIZED`), and `WorkerDataDaemon` shm relay (`ubuntu_python_e2e.rs`, passing on both `x86_64` and `arm64` CI), plus the committed 3-column (+ `worker-relay`) Python SDK scoreboard (`benches/python_data_3col.rs`, `crates/rvisor-warden-data/BENCHMARKS.md`): `rvisor --platform=systrap` beats `runsc --platform=systrap` by **1.83×–2.25×** across all 6 primitives (disjoint spreads), and `rvisor worker-relay` beats `runsc` by **3.74×–3.77×** (`503.7k` Ring / `85.2k` Queue msgs/s) and exceeds native Linux over Unix sockets at median (overlapping spreads).
  - **PR #1275 (`4ecc53af`, Phase 3):** `SocketDataUpstreamRelay` in `rvisor-worker-data` — multi-endpoint `RVDT` v1 failover (SSRF-guarded `NotLeader` redirect, `Draining` failover, strict non-idempotent write safety excluding cursor-advancing `RingFetch` `0x0102`, bounded connection pool with stale-endpoint eviction, `rvisor-infra-svid` mTLS 1.3 with `shard` verification) + fail-closed `--data-addr` and `--tls-{cert,key,trust-bundle,trust-domain,region,shard,server-name}` CLI flags, maintaining zero runtime dependency on `rvisor-infra-data`.
  - **PR #1313 (`3e67bf19`, Phase 3):** Transparent upstream fallback with full `DataScope` (namespace pinning, guest opcode allowlist, per-sandbox `object_id`/`session_id` ownership, M3 `detach_for_clone` grant wipe) and `LeaseGuardian` enforcement inside `WorkerRelayDataFile` — local ephemeral named `Regional` `Ring`/`Queue` stay on zero-hop `rvisor-ring` shared memory while `Dict`, `Counter`, `Lock`/`RLock`/`RWLock`, `Future`, sessions, durable/global/unnamed `Ring`/`Queue`, and stats forward through `WardenDataClient::upstream_relay` -> `WorkerDataDaemon` -> `SocketDataUpstreamRelay` -> `rvisor-infra-data`; verified with 3-node mTLS 1.3 Raft failover (`worker_relay_upstream.rs`) and stock-Ubuntu Python SDK inside live `rvisor-warden --platform systrap --data-worker-socket <relay.sock>` across all primitives + cross-namespace isolation (`ubuntu_python_e2e.rs`, passing on `x86_64` and `arm64` CI).
- **`rvisor-infra-data` — replicated data primitives service & binary (PR #138..#1293):**
  - All 7 primitives (`Ring`, `Queue` with `single_reader` fast path + multi-reader visibility/ack/nack + `QueueStatsV2` `0x0206` oldest queued age in PR #421, `Dict` with `DictCas`/`DictTx`, `Counter` with global bounds/CAS, `Lock`/`RLock`/`RWLock` on `rvisor-lease`, `Future` with read/write capabilities & fanout), named vs session-ephemeral catalog, `rvisor-blob` >64 KiB spilling + `DataService::live_blob_roots()` / `Opcode::BlobRoots` (`0x000A`, PR #460; consumed by `rvisor-infra-registry`'s `DataServiceLiveRootSource`).
  - Raft regional replication (`rvisor_infra_log::raft`, PR #248/#296/#329/#412/#613/#637/#658/#664/#690/#918/#999/#1137/#1256/#1276/#1293): `--node-id`, `--raft-listen`, `--raft-addr-file`, `--raft-peer`, `--raft-compact-bytes` automatic log compaction on leaders and followers (`#613`), live full-cluster region evacuation `{1,2,3} -> {4,5,6}` with monotonic fencing (`#637`), **sound leader leases enabled by default** (`#658`), bounded graceful `SIGTERM` drain (`#412`) + leadership transfer before stop (`#690`, `16.9–27.3 ms` gap, `0` unknown on NVMe in `#972`), 3-node bare-job Raft supervision under `rvisor-worker` (`#664`), heavy-write RSS & `MAX_SNAPSHOT_BYTES` compaction pre-check (`#918`, `0.0 MiB` HWM-RSS overshoot on `raft_rss_bench` in `#972`), **>32 MiB chunked Raft `InstallSnapshot` & `RVDS` v2 byte estimation** (`#999`, `f27878fb`), **off-loop async Raft snapshots (`#993`) with zero-copy `StoredValue::Inline(Arc<[u8]>)` + `FrozenDataSnapshot` point-in-time freeze** (`#1137`, `152059c5`), and `arm64` lagging-follower auto-compaction test race fix (`#1293`, `32d1f757`).
  - Multi-region fencing & full end-to-end internal mTLS 1.3: `(JobId, PlacementEpoch)` session/lease fencing + `RegionHealth` blackout/recovery tests (P2.5, PR `#923`); internal mTLS 1.3 (`rustls` + `rvisor-infra-svid` Ed25519 X.509-SVID + single-owner `BufferedConn`, P2.4, PR `#964`, `0.86–0.93×` plaintext on small/pipelined RPCs); **Raft inter-peer mTLS 1.3** via `DataRaftPeerMtlsConfig` (strict `shard == "data"`, zero-downtime `RotatingSvidStore` leaf rotation, PR `#1256` `84cdc548`, closing `#1253`, `0.988×–1.003×` on Raft writes and `0.901×` on lease reads); and **CLI PEM mTLS 1.3 across all 3 transports (`RVDT`, Raft peers, `--remote-region`) + early-registered live `SIGHUP` certificate/trust-bundle hot-rotation** (`DataNodeMtlsConfig`, `DataPeerShardServerVerifier`, `load_svid_from_pem_files`, `--tls-*` flags, PR `#1276` `14e50411`, `tests/cli_raft_mtls.rs`).
  - Durability, WAL & hardware verification: failed WAL sync truncate-or-`OutcomeUnknown` semantics (`#585`), Multi-Raft 1-vs-16 shard benchmark (`#644`), **Phase 2.6 AWS NVMe & quiet-machine hardware runs (issue `#972`, recorded in PR `#1078`)** settling all four engineering Open Decisions (Decisions 9–12 below), and **sole `Patient` WAL committer + unconditional hardware `crc32c` adoption** (`#1125`, `a61aa37c`, `-1,611` net LOC).
- **Cross-swath integrations merged on `main`:**
  - `devex`: Python SDK data primitives + `rvisor local up` + `e2e/run_e2e.py --tier data` (PR #144, #168), Python `DrainingError` (PR #570), Python `QueueStatsV2` (`0x0206`) & `file:///run/rvisor/data` character-device transport with `S_ISCHR` auto-default (PR #631), and **`rvisor local up` bridging `rvisor-infra-data` Unix socket into real `rvisor-worker` + `test -c /run/rvisor/data` E2E verification (PR `#1312` `32394fd2`, closing `#1181`)**, and `rvisor local up --data-relay` with a hardened `DataUnixBridge` (PR `#1335`).
  - `control`: `rvisor-worker --personality data` (PR #182), `JobRuntime::Bare` (PR #327), Raft follow-ups & sound leader leases (PR #434), `PoolAutoscaler` `QueueSignalPoller` reading `QueueStatsV2` (PR #611), `RaftNode::transfer_leadership` (PR #657), Raft heartbeat retry starvation fix (PR #709), Raft §7 chunked `InstallSnapshot` + `Arc<[u8]>` zero-copy snapshots (PR #935), **`rvisor-infra-log::raft` peer mTLS 1.3 hooks (PR `#1225` `f3dde926`)**, **`rvisor-worker` `--data-socket`/`--data-worker-socket`/`--data-namespace-prefix` forwarding to `rvisor-warden` (PR `#1294` `84790b69`, closing `#1180`)**, and canonical `rvisor_infra_svid::pem` loader/reloader (PR `#1314` `a82d3790`).
  - `storage`: atomic `LocalDirStore` conditional delete (PR #572), `rvisor-infra-registry` `DataServiceLiveRootSource` + `--data-addr` GC pinning for spilled data blobs (PR #586), and **SVID mTLS 1.3 wired into `DataServiceLiveRootSource` + CLI (PR `#1299` `aa4fe388`)**.

---

## 2. In Flight

Work started from the roadmap scrum (`#1362`, start notice `#1363`). Nothing in this section was on `main` at the commit named above. Pull requests and issues move faster than this file: the numbers are given so their live state can be looked up, and this section says what each one is for, not where it stands.

- **Relay SVID rotation on the canonical loader** (`#1396`): `rvisor-worker-data` drops its crate-local PEM loader for `rvisor_infra_svid::pem` and reloads its leaf and trust bundle on `SIGHUP` and on `--tls-reload-interval-ms`.
- **The same consolidation for `rvisor-infra-data`** (`#1449`): canonical loader, a signal-driven `SIGHUP` reloader in place of the 25 ms poll, `--tls-reload-interval-ms`, and the Raft-peer role, region and shard check kept ahead of any store update.
- **A serialized canonical reloader** (`#1414`, asked of control and accepted): one mutex across a reload, change detection, one spawner for `SIGHUP` plus interval, and a validation callback. When it is on `main`, both data crates drop their local fingerprint and guard code.
- **Comparable primitive workloads and a history checker** (`#1439`): one Python workload definition over a thin adapter interface, a checker for loss, duplication and stale fencing tokens, and a three-node leader-kill test. Devex writes the Modal adapter and the open-loop fleet driver against the interface settled in `#1368`. Cross-worker saturation rows in `BENCHMARKS.md` follow from fleet runs.
- **One input `Queue` per Function revision** (`#1369`; control's implementation is `#1408`): the name is `fnq:<qualified_name>@<revision>`, the deploying client creates the queue, control's autoscaler deletes a drained non-current revision's queue, and pool status passes the `QueueStatsV2` sample through. No data wire change.
- **A maximum wait on a queue message** (`#1384`, not started): a put may carry a relative wait after which the message is never delivered, leaves `queued` and `oldest_queued_age_ms`, and is counted in a new `total_expired`. Additive `RVDT` opcodes (a new put form and `QueueStatsV3`). Per-message versus per-queue wait is decided by measurement.
- **Defects found while building the workloads**, each tracked as an issue addressed to data: ring reader cursors are leader-local and restart from the earliest entry after a leader change (`#1440`); a `LockAcquire` wait that expires returns the ambiguous `Timeout` status although nothing was granted (`#1441`); the connection-scaling bench in `mtls_bench` hangs instead of failing, which keeps `cargo xtask test rvisor-infra-data` from finishing (`#1451`).

Gated, not started:

- **Per-job data grant.** `DataScope` built from a signed grant issued by control (`rvisor-infra-svid`). Waits on control's daemon mTLS work and an owner-approved claim set; the claim set needs `namespace`.
- **Paginated `ListObjects`.** `0x0008` returns a whole namespace in one frame. A cursor variant waits on the owner's decision to list data objects in the dashboard inventory.

---

## 3. Phase 2 & Phase 3 Roadmap — Complete (and Follow-Ups)

Following the hardware findings from issues `#710` and `#972`, **every Phase 2 item and every Phase 3 data-plane integration item is complete on `main`**:

### Phase 2 (Complete)
- **P2.1 — Existing open-PR backlog drain:** **Complete** (`#412`, `#558`, `#596`, `#632`, `#646`, `#664`, `#670`, `#690` all merged; `#300` closed).
- **P2.2 — Full in-sandbox warden integration (`rvisor-warden` M3/M8 + scoping + `LeaseGuardian` + `WorkerRelayDataFile`):** **Complete** (`#596` `c3df7f72` + `#988` `9d728ce8`).
- **P2.3 — Real Ubuntu guest E2E with Python SDK over `/run/rvisor/data` + 3-column Python scoreboard:** **Complete** (`#1159` `0085c25d`, `ubuntu_python_e2e.rs` passing on `x86_64` and `arm64` CI; `python_data_3col` scoreboard in `crates/rvisor-warden-data/BENCHMARKS.md`).
- **P2.4 — Internal mTLS 1.3 (`rvisor-infra-svid`) on `rvisor-infra-data` links:** **Complete** (`#964` `650cd26f`).
- **P2.5 — Multi-region cell isolation, region blackout fencing & epoch-fenced failover:** **Complete** (`#923` `44d84bf1`).
- **P2.6 — Real-hardware NVMe verification runs (`#972`) & Raft heavy-write RSS/snapshot fixes:** **Complete** (`#918` `108e919e`, `#1078` `f6bfaf20`, `#999` `f27878fb`, `#1125` `a61aa37c`, `#1137` `152059c5`).
- **P2.7 — `rvisor-worker` side-by-side upgrade (`U5`) + `rvisor-worker-data` restart continuity:** **Complete** (`#950` `fe7288ce`).
- **P2.8 — Multi-Raft sharding (`rvisor-infra-data`):** **Closed in favor of single Raft group per region** (Decision 12: 1 shard beat 16 shards by `2.5×–2.8×` on real NVMe in `#972`).

### Phase 3 Data Plane Wave (Complete)
- **P3.1 — Raft inter-peer mTLS 1.3 (`#1253`, part of `#1180`):** **Complete** (control `#1225` `f3dde926` + data `#1256` `84cdc548`).
- **P3.2 — `rvisor-worker-data` multi-endpoint `RVDT` v1 upstream failover & SVID mTLS 1.3 CLI (`SocketDataUpstreamRelay`):** **Complete** (`#1275` `4ecc53af`).
- **P3.3 — `rvisor-infra-data` CLI SVID mTLS 1.3 across all 3 transports + live `SIGHUP` rotation:** **Complete** (`#1276` `14e50411`, plus `arm64` compaction test fix `#1293` `32d1f757`).
- **P3.4 — Hybrid local-shm + regional-Raft fallback inside `WorkerRelayDataFile` with `DataScope`, `LeaseGuardian` & live Ubuntu Python SDK E2E:** **Complete** (`#1313` `3e67bf19`).
- **P3.5 — Real-worker & `rvisor local up` `/run/rvisor/data` plumbing (`#1180` & `#1181`):** **Complete** (control `#1294` `84790b69` + devex `#1312` `32394fd2`).

### Post-Phase 3 Follow-Ups
1. **Consolidation onto canonical `rvisor_infra_svid::pem` (`#1314`) + periodic PEM reload (`--tls-reload-interval-ms`) & worker-relay live SVID hot-rotation (in flight, section 2):**
   - `rvisor-infra-data` already supports live `SIGHUP` cert + trust-bundle hot-rotation (`#1276`); deduplicating its PEM loader onto `rvisor_infra_svid::pem` and adding `SIGHUP`/interval hot-rotation to `rvisor-worker-data`'s upstream mTLS client is in flight.
2. **Optional post-`#999`/`#1137`/`#1125`/`#1256` AWS NVMe verification run:**
   - Re-run the 4-VM AWS NVMe `RingAppend 1024 B B=64 16c` heavy-write burst to measure peak RSS and tail latency with chunked >32 MiB off-loop async snapshots (`#999` + `#1137`), sole `Patient` + `crc32c` WAL (`#1125`), and full 3-transport mTLS 1.3 (`#1256` + `#1276`) active over real AWS NICs.

---

## 4. Decisions

### Made

1. **`rvisor-lease` internal indexing: per-instance randomized `FastMap` + dense `Vec` + `ActiveHolders::Single`/`Multi` + lazy deduplicating `BinaryHeap`.**
   - **Settled by:** `crates/rvisor-lease/BENCHMARKS.md` (`0b70e0a`): `8.32 M` vs `4.50 M` (`StdHash+BTreeSet`, 1.85×) vs `3.25 M` (`BTreeMap+BTreeSet`, 2.56×) cycles/s at 10k resources, and `0.49 ms` vs `1.05 ms` (2.14×) 10k bulk `tick()` reap.
   - **Reopen if:** Ordered lease-key range scans become required or adversarial HashDoS profiling reveals collisions.

2. **Lease engine sharing boundary: `rvisor-infra-data` adopts `rvisor_lease::LeaseEngine`; `rvisor-infra-volume` keeps its native integer-keyed state machine + recall heap.**
   - **Settled by:** `crates/rvisor-infra-volume/BENCHMARKS.md` (PR #178, `e1a10b3`): native + recall heap achieved `47.9 ns/cyc` vs `617.9 ns` (`VolumeLeaseAdapter`) / `96.2 ns` (raw `LeaseEngine`). `rvisor-infra-data` adopted `LeaseEngine` in Wave 3 (`632cc57`, -106 net LOC).
   - **Reopen if:** `rvisor-lease` adds a generic integer-keyed engine matching `47.9 ns/cyc` and `3–6 ns` hot checks without adapter sidecars.

3. **Keep all 4 data crates `#![forbid(unsafe_code)]` (encapsulating shared-memory `unsafe` in `rvisor-ring`) and use direct `ShmRing` for single-reader `Queue`.**
   - **Settled by:** `crates/rvisor-worker-data/BENCHMARKS.md` (`bc153c7`): single-reader `ShmRing` Queue (`batch=64`) reaches `144.70–147.52 M msgs/s` (64 B, 45.7–46.2× competing broker) and `27.07–28.25 GiB/s` (4 KiB); cross-process `RingPair` hits `43.55–44.46 M msgs/s` (64 B, `batch=256`) and `240 ns` p50 `Ping` RTT.
   - **Reopen if:** Multi-reader overwriting same-machine `Ring` requires >44 M msgs/s without relay mediation.

4. **Keep `RVDT` v1 as the served protocol (with single-owner `BufferedConn` for mTLS 1.3); `RvrpServer` stays un-adopted.**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` (PR #315 `794bc90`, PR #512 `68dd5580`, PR #635 `a6c18ddc`, PR #964 `650cd26f`, PR #1256 `84cdc548`): `RvrpServer` loses 12/12 same-trial pairs across 64–1,024 connections (`RVRP/RVDT` median `0.91`/`0.89`/`0.86`); mTLS 1.3 on `RVDT` keeps median `0.86–0.93×` plaintext on small/pipelined RPCs (`0.90–0.92×` at 256–1,024 conns) while halving server socket fd usage; and full 3-node Raft mTLS 1.3 (client + peer) adds no measurable cost on Raft writes (`0.988×–1.003×`, within trial spread) and ~10% on leader-local lease reads (`0.901×`).
   - **Reopen if:** `rvisor-rpc` replaces per-connection OS threads with a true N-to-M reactor.

5. **Pipelined durable burst coalescing + disk-backed WAL without duplicate RAM clones (`OutcomeUnknown` hardening, PR #585).**
   - **Settled by:** `crates/rvisor-infra-data/COMPARATOR_BENCHMARKS.md` (`222bcdf`): `CounterAdd 16c P=16 WAL fdatasync` jumped **25.75×** (`127.0–158.4k` vs Valkey `106.9–119.9k`); `Lock 16c fdatasync` **1.47×** Valkey; `RingAppend 4 KiB B=256 WAL buf` **1.46×** NATS JS File.

6. **Multi-threaded per-connection server + per-object `RwLock` + zero-copy `Arc<Vec<u8>>` batch spans.**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` (`f387bf0`, PR #635) and `COMPARATOR_BENCHMARKS.md` (`222bcdf`): multi-connection in-memory `Dict`/`Counter`/`BoundedCounter` run 1.21×–5.70× Valkey and beat `RvrpServer` 12/12 up to 1,024 connections.
   - **Reopen if:** >1,024 concurrent connections per node show thread-per-connection RSS/scheduler limits.

7. **Regional replication is `rvisor_infra_log::raft` only (confirmed on real AWS NVMe, issues `#710` & `#972`).**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("Multi-Host NVMe Run (Phase 2.6, Issue #972)" at `37be950f`): on 3× `i4i.large` NVMe nodes + 1× `c7i.xlarge` driver (`us-east-1c`, 4 trials, `failures=0`), 3-node Raft ran with **`redirects=0, unknown=0`** across every cell, beating NATS JetStream R3 by **`41.9–46.5×`** on `RingAppend 1024 B B=64 16c` (`259.4–272.2k` vs `5.86–6.19k msgs/s`, `p99 6.10–6.32 ms`) and **`120.2–131.9×`** on `RingAppend 64 B B=64 16c` (`794.7–824.1k` vs `6.25–6.61k msgs/s`), with `137.88–209.86 ms` `SIGKILL` failover (`0` loss/dup/errors) and `16.9–27.3 ms` `SIGTERM` graceful leadership-transfer gap (`0` unknown).

8. **Linearizable Raft reads use sound leader leases by default, falling back to `ReadIndex` when a lease is absent/expired (PR `#658`, verified on AWS VPC in issue `#972`).**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("Multi-Host NVMe Run (Phase 2.6, Issue #972)" at `37be950f`): over real AWS VPC, linearizable `DictGet 16c` hit **`48,012–77,145 ops/s`** (`p50 198–337 us`), matching leader-local `DictGetStale` (`48,347–78,068 ops/s`, `p50 198–331 us`) and beating NATS `DictGetStale` (`33,644–45,138 ops/s`) by **`1.4–1.7×`** on matching placement; on `multihost_local` it hit **`106.5–107.3k ops/s`** (**2.8×** faster than pre-lease `ReadIndex` `37.6–38.3k` in `#710`).

9. **WAL group commit: `Patient` adopted as the sole WAL committer (`Leader`, `Relay`, `Hybrid`, `Thread` deleted in PR `#1125`).**
   - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("WAL Group Commit: 5-Committer NVMe Run (Issue #972; decided: `Patient`)", `37be950f`, 6 rotated trials on `i4i.xlarge` NVMe): `Patient` ties `Leader`/`Hybrid` at 1c (`7,474` vs `7,434`/`7,364 ops/s`) and 4c (`23,138` vs `23,068`/`22,855`), beats `Thread` by **+10–15%** at 1c (`7,474` vs `6,474`) and **+8%** at 4c (`23,138` vs `21,475`), matches `Hybrid`/`Thread` at 16c (`CounterAdd 16c P=16` `628.9k` vs `623.5k`/`624.2k`, `1.37×` Valkey) while cutting **16c p99 by 14–23% over `Leader`** (`453.9` vs `581.1 us` on `CounterAdd 16c P=1`, `879.4` vs `1,145.5 us` on `Lock 16c`), with zero background thread.

10. **In-sandbox `/run/rvisor/data` (`DataFile` & `WorkerRelayDataFile`) beats `runsc --platform=systrap` across both Rust guest binaries (quiet AWS x86-64, `#972`) and stock Ubuntu Python SDK (`#1159`).**
    - **Settled by:** `crates/rvisor-warden-data/BENCHMARKS.md`:
      - Quiet AWS x86-64 `guest_data_3col` (`#972`, `37be950f`, 5 rotated trials, `runsc release-20261123.2`): `rvisor SeccompTrap` beats `runsc --platform=systrap` on `Ring append` (**`6.274`** vs `4.560 M msgs/s`, `1.38×`), `Dict put p99` (**`66.6`** vs `112.5 us`, -41%), `Dict get p99` (**`61.2`** vs `104.4 us`, -41%), `Queue put+get` (**`0.694`** vs `0.666 M msgs/s`), and `guest clock_gettime` (**`2,695`** vs `5,544 ns`, `2.06×`).
      - Live stock Ubuntu Python SDK `python_data_3col` (`#1159`, `0085c25d`, 3 rotated trials, `runsc release-20261123.2`): `rvisor --platform=systrap` beats `runsc --platform=systrap` by **1.83×–2.25×** across all 6 primitives with disjoint spreads (`Dict put` `5,195.4` vs `2,529.3 ops/s`, p99 `319.5` vs `687.5 us`; `Ring append B=64` `302.8k` vs `134.8k msgs/s`; `Queue put+get+ack` `49.5k` vs `22.6k msgs/s`), and `rvisor worker-relay` (`--data-worker-socket` shm) beats `runsc` by **3.74×–3.77×** (`503.7k` / `85.2k msgs/s`) while exceeding native Linux over Unix sockets at median (overlapping spreads).

11. **WAL checksum: `crc32c` adopted unconditionally (slice-by-16 fallback and `--features crc-bench` deleted in PR `#1125`).**
    - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("WAL Checksum on a Quiet AWS Machine (Issue #972; decided: adopt `crc32c`)", `37be950f`, `i4i.xlarge` SSE4.2): `crc32c` wins outside the 3-trial spread on every buffered-WAL `RingAppend` size — **+38–42%** at 4 KiB (`230.9–240.9k` vs `162.6–173.1k msgs/s`), **+47–56%** at 1 KiB (`1.175–1.199M` vs `750.6–809.0k`), and **+21–22%** at 64 B (`7.584–7.670M` vs `6.262–6.273M`); micro-bench **2.5×–10.1×**.

12. **Regional Raft topology: keep a single Raft group per region; do not add Multi-Raft sharding (closes P2.8).**
    - **Settled by:** `crates/rvisor-infra-data/BENCHMARKS.md` ("Single Raft Group vs Sharded Multi-Raft on Real NVMe (Issue #972; decided: single Raft group per region)", `37be950f`, `i4i.xlarge` NVMe, 4 trials): 1 shard beats 16 shards cleanly outside the spread by **2.5×–2.8×** (`DictPut 16c P=1` **`28,611–29,255`** vs `11,429–11,475 ops/s`; `CounterAdd 16c P=1` **`33,224–33,664`** vs `12,021–12,143 ops/s`) with **15× fewer OS threads** (`27` vs `402–404`), because 16 Raft groups fragment group-commit batching into 16× concurrent `fdatasync`s on the NVMe device.
    - **Reopen if:** Multi-disk NVMe striping per node with dedicated Raft WAL devices per shard becomes a real deployment shape and shows a clear speedup outside the spread.

13. **Hybrid `WorkerRelayDataFile` split + zero runtime dependency on `rvisor-infra-data` (PRs `#1275` & `#1313`).**
    - **Settled by:** `rvisor-worker-data` and `rvisor-warden-data` keep zero runtime dependency on `rvisor-infra-data` (speaking raw `RVDT` v1 frames over `SocketDataUpstreamRelay` + `WardenDataClient::upstream_relay`); local ephemeral named `Regional` `Ring`/`Queue` stay on zero-hop `rvisor-ring` shared memory (high-bit `LOCAL_OBJECT_ID_BASE`) while regional/stateful primitives forward transparently with full `DataScope` and `LeaseGuardian` enforcement.

### Open

1. **Product/SDK surface questions (`consistency='regional'|'global'` naming; whether `RWLock` is a permanent SDK commitment):**
   - **Settle by:** Owner confirmation (no engineering blocker).
2. **Whether data objects (Dict, Queue, Ring, ...) appear in the dashboard inventory:**
   - **Settle by:** Owner confirmation. A yes starts the cursor-paginated `ListObjects` variant.

---

## 5. Traps

1. **Shell command-line hazard — NEVER put backticks inside double-quoted strings (`gh ... --body "..."`):** Bash executes backticked tokens inside double quotes as command substitution. On Linux, `x86_64` is a real command (`setarch` alias) that with no arguments starts an interactive shell and hangs forever waiting on stdin. Always pass PR/issue/comment/commit bodies via `--body-file - <<'EOF'` (single-quoted heredoc delimiter) or `--body-file <path>`, and pass this rule to every subagent.
2. **Trunk Merge Queue & `BENCHMARKS.md` collision discipline:** Queue ready non-contract PRs with `gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"` (never `gh pr merge`, never `[skip ci]`). Never append multiple concurrent `rvisor-infra-data` PRs to the end of `BENCHMARKS.md`; splice each section topically beside related sections and verify balanced triple-backtick fences. Never commit hostnames (strip `uname -a` hostnames before committing). Note that `gh pr edit --base main` does NOT trigger `pull_request` CI—push a commit/amend afterwards to trigger `pull_request.synchronize`.
3. **Always set timeouts and RAII cleanup on tests/benches/servers:** Wrap cargo test/bench/e2e runs with `timeout 180s` or `timeout 300s`. Every test must use unique temp dirs (PID + atomic counter, removed on `Drop`), ephemeral port `0` (`127.0.0.1:0`) or temp Unix sockets, and RAII `ChildGuard`s. Never run `pkill`/`killall` on this shared host.
4. **Host & comparator environment quirks (`x86_64` WSL2):**
   - `valkey-server 7.2.14` and `nats-server 2.10.7` are installed on the host (system services stopped/disabled); `comparator_bench` spawns ephemeral instances on port `0`.
   - WSL2 virtualized VHDX `fdatasync` adds ~1.0–1.5 ms baseline with occasional host-flush p99 spikes; dual-CCD AMD Ryzen 9 9950X3D scheduling can also cause multi-10% swings on cross-process shared-memory benchmarks. Always run >= 3 back-to-back trials with `--test-threads=1` and report min–max spread.
   - NATS JetStream rejects `ack_policy: "none"` on `workqueue` retention streams (`err_code 10098`), so 1-reader `Queue` benchmarks compare against both NATS JS `Limits` (`ack_policy=none`) and `WorkQueue` (`ack_policy=explicit`).
5. **Recurring critic findings across `data` PRs (check these first on every review):**
   - **Pipelined flush deadlock (B1):** Only skip `writer.flush()` when a *complete* next frame (header + full payload) is already in `BufReader::buffer()` (`has_complete_buffered_frame`). Flush buffered replies before any blocking/long-poll/durable wait.
   - **Pre-allocation frame bounds (B2):** Check `magic`, `payload_len <= MAX_DATA_FRAME_LEN`, and `count * min_elem_bytes <= remaining` *before* allocating buffers or resizing `Vec`s.
   - **WAL-before-mutate & `OutcomeUnknown` (B3/B4):** Persist and sync WAL records before mutating state or waking waiters; on sync failure either truncate back to `synced_len` cleanly or poison and report `OutcomeUnknown` (`DataError::Timeout`).
   - **Lease/expiry invariants:** Guard `BinaryHeap` against unbounded stale entries via deduplicating compaction; never resurrect an already-expired lease in `announce_pause`; make `on_leader_change` idempotent per term.
   - **Non-idempotent RPC retries:** Never retry `CounterAdd`, `RingAppend`, `QueuePut`, `LockAcquire`, or cursor-advancing `RingFetch` (`0x0102`) after bytes were written to a peer socket (`#1275`); evict stale pooled connections to failed/draining endpoints immediately.
   - **Early signal registration & RAII thread guards:** Register `SIGHUP` right beside `SIGTERM`/`SIGINT` before Raft startup and wrap reloader threads in RAII guards with dedicated stop flags (`#1276`).
   - **Test socket TOCTOU & Python client caching:** Wire mutual 2-region test peers via unique temp Unix sockets (never reserve-drop-rebind a TCP port). In `python/src/rvisor/data_client.py`, key cached clients by canonical URL (`tcp://host:port` vs `host:port`).
   - **CI `arm64` 4-vCPU debug timeouts & compaction races:** Large >32 MiB debug Raft snapshot tests should use generous election/proposal timeouts (`default_timeout = 30s`, `election_timeout = 2.5–4s`) and re-apply cluster `configure` closures on `restart_node`; lagging-follower `InstallSnapshot` tests must wait for all non-partitioned voters to compact and publish `snapshot_index()` before healing (`#1293`).
6. **Git squash-merge + doc accuracy traps:**
   - Do not delete remote branches whose commits are cited in `BENCHMARKS.md` (`data-guest-3col`, `data-rvrp-hook`, `data-raft-multihost`, `data-wave3-lease-raft-hillclimb`).
   - Always quote `MiB/s` verbatim from `BENCHMARKS.md` and verify exact exported type names against source before committing docs.
   - `Cargo.toml` emits a benign `unused workspace dependency rvisor-infra-data` warning (not a `clippy -D warnings` error); touching root `Cargo.toml` requires a `[contract]` PR.

---

## 6. Asked of Others

Open:
- **The owner (open product questions):** the SDK word for cross-region consistency (`consistency='regional' | 'global'`), and whether `RWLock` stays a top-level SDK commitment.
- **The owner:** whether data objects appear in the dashboard inventory.
- **devex (`#1368`):** the parity workload adapter contract. Devex closes it when its Modal adapter passes `dict_rw` and `queue_mpmc` against the checker. `#1367`, devex's crossing issue for the same interface, is closed in its favour.
- **control (`#1369`):** answered (monotonic revision number per function; the client creates the queue, control deletes it). Control's implementation is `#1408`.
- **control (`#1414`):** accepted. Serialize `PemSvidReloader`, add change detection, one `SIGHUP`-plus-interval spawner and a validation callback. Nothing in data waits on it.
- **control, devex (`#1384`, addressed to data and devex):** data answered both data questions there. What data still owes is the maximum wait on a queue message, listed in section 2.

Answered and closed:
- **kernel:** issue #300 closed by `[contract][data][kernel]` PR #596 (`c3df7f72`, `GuestFs::add_custom_node` + `--data-socket`) and PR #988 (`9d728ce8`, full M3/M8 + `--data-namespace` + `--data-worker-socket`); platform vDSO in PR #297.
- **control:** PR #327 (`JobRuntime::Bare`, merged); issue #301 / PR #434 (Raft follow-ups + sound leader lease, merged & adopted in PR #658); issue #577 (data ack); issue #538 / PR #611 (`QueueSignalPoller` reading `QueueStatsV2`, merged); issue #426 / PR #657 (`RaftNode::transfer_leadership`, merged & adopted in PR #690); issue #702 / PR #709 (Raft heartbeat retry starvation fix, merged); issue #891 / PR #935 (Raft §7 chunked `InstallSnapshot` + `Arc<[u8]>` zero-copy snapshots, merged & adopted in `#999` & `#1137`); C9 `rvisor-infra-svid` (adopted in PR `#964`); **issue #1180 closed by PR `#1225` (`f3dde926`, `rvisor-infra-log::raft` peer mTLS 1.3 hooks, adopted in `#1256` closing `#1253`) and PR `#1294` (`84790b69`, `rvisor-worker` `--data-socket`/`--data-worker-socket`/`--data-namespace-prefix` forwarding to `rvisor-warden`)**; canonical `rvisor_infra_svid::pem` loader/reloader in PR `#1314` (`a82d3790`).
- **devex:** issue #321 / PR #425 (`rvisor-rpc` flush hook, merged); issue #427 / PR #570 (Python `DrainingError`, merged); issues #616 & #618 / PR #631 (Python `QueueStatsV2` & `file:///run/rvisor/data` with `S_ISCHR` auto-default, merged & verified live in `#1159` & `#1313`); **issue #1181 closed by PR `#1312` (`32394fd2`, `rvisor local up` bridging `rvisor-infra-data` Unix socket into real `rvisor-worker` + `test -c /run/rvisor/data` E2E)**.
- **storage:** PR #234 (`CompositeLiveRootSource`, merged); issue #484 / PR #572 (atomic `LocalDirStore` conditional delete, merged); issue #463 / PR #586 (`rvisor-infra-registry` `DataServiceLiveRootSource` + `--data-addr`, merged); **PR `#1299` (`aa4fe388`, SVID mTLS 1.3 wired into `rvisor-infra-registry` `DataServiceLiveRootSource` + CLI)**.

Hardware, through the orchestrator (issue #229; bare metal is not to be had):
1. **Done:** single-node NVMe comparator (issue `#255`, recorded in `COMPARATOR_BENCHMARKS.md`); single-node NVMe leader/follower vs committer thread (issue `#473`, recorded in PR `#504`); 4-VM AWS NVMe 3-node Raft vs NATS JetStream R3 (issue `#710`, recorded in `crates/rvisor-infra-data/BENCHMARKS.md`); Phase 2.6 AWS NVMe & quiet-machine suite (issue `#972`, recorded verbatim in `crates/rvisor-infra-data/BENCHMARKS.md` and `crates/rvisor-warden-data/BENCHMARKS.md`).
2. **Not available:** a bare-metal KVM host. Any KVM row on this host or a rented VM is nested and labelled so (EC2 `i4i.xlarge` had no `/dev/kvm`, so the KVM column in `#972` `guest_data_3col` is empty).
