# Control Swath Roadmap (`docs/roadmap/control.md`)

**Swath crates:** `rvisor-protocol` (shared contract: `[contract]` PRs, merged by the orchestrator), `rvisor-infra-log`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-autoscaler`, `rvisor-infra-svid`, `rvisor-infra-ami`, `rvisor-worker`.
**Refreshed at:** `origin/main` `aee0eee9f` (2026-12-03). `docs/swaths/control.md` is the handbook other swaths read.

---

## Backlog, Phase 2 & Phase 3A Status: 100% Complete on `main`

Every pre-Phase-2 control PR (`#409`, `#657`, `#665`, `#683`, `#705`, `#729`), every Phase 2 control PR (`#687`, `#794`, `#400`, `#419`, `#402` control halves, `#522`, `#976`, `#1041` live-AWS fixes, `#1092`), AND every Phase 3A cross-swath integration PR (`#1129`, `#469` control items 1–2, `#1149`, `#1178`, `#1180`, `#1193`, `#1245`) has landed on `main`.

### Completed & Merged on `main` up to `83f82355`

What merged after that commit is listed under Phase 3B and in the table of work after the scrum, below.

- **Protocol (`rvisor-protocol`, `[contract][control]`):**
  - `#848` (`b3065fb0`, Closes `#695`): `WardenControlMessage::ConsoleResize` forwarding through `rvisor-worker` to `rvisor-warden`.
  - `#913` (`55f4cac0`): `BINARY_VERSION`, `BINARY_VERSION_TAG`, `MIN_VCPU_MILLIS`, `MIN_RAM_MIB`, `MIN_DISK_MIB`, `DEFAULT_ATTACH_TICKET_TTL_MS`, `CreateFlags::SENSITIVE`, and 80-bit `JobId` `region_id` / `local_shard` partitioning (`#687`, `#794`, `#799`).
  - `#1046` (`7b65b0d1`): additive `rvisor_protocol::constraints` (`JobSchedulingConstraints`, `GuestArch`, `GuestOs`, `ResourceRange`, `GpuRequirement`, `LogicalRegion`, `AttachTicketRequest` / `AttachTicketResponse`, `VersionInfo`, `X_RVISOR_BINARY_VERSION_HEADER`, `#794`, `#687`).
  - `#1074` (`7cd68410`, Closes `#419`): additive `AuthenticatedTerminateRequest` (`23`) and `AuthenticatedSnapshotRequest` (`24`) closing unauthenticated `--listen` terminate/snapshot and the `StaleTerm` oracle.
  - `#1081` (`5cc0a88c`, Closes `#400`): `JobCreateRequest.expected_incarnation` (reserved bytes `160..168`, fixed 192 B), `CreateFlags::RESUME_REQUIRE_STOPPED` (`1 << 3`), atomic `ShardLog::append_create` enforcement, and `409 resume_conflict` / `FailedPrecondition` mapping.
- **Shard Log & Multi-Raft (`rvisor-infra-log`):**
  - `#657`: `RaftNode::transfer_leadership` (`#426`).
  - `#911`: snapshot manifest GC roots & owner tracking in WAL + `ShardLog` (`#402` log half).
  - `#935` (`b657b449`): Raft §7 chunked `InstallSnapshot`, `Arc<[u8]>` zero-copy snapshot sharing, streaming `raft.snap`.
  - `#993` (Closes `#891`) + `#1216` (`697cc867`, Closes `#1193`): off-loop async snapshot encoding (`StateMachine::begin_async_snapshot`), streaming `RVLS` v2 CRC-32 temp-file write/fsync, `WalWriter::enqueue_prewritten_snapshot` atomic rename + fast WAL rotation, and race-free unique async temp-file naming + `persisted_snapshot_index` tracking.
  - `#1035` (`a6ccbb47`) + `#1225` (`f3dde926`, Part of `#1180`): `rvisor-infra-log::mtls` mTLS 1.3 SVID transport + shard isolation (`#687`, `#799`) and `RaftPeerMtlsConfig` / `BoundRaftNode::bind_with_mtls` / `RaftConfig::with_peer_mtls` generic Raft peer mTLS 1.3 transport hooks (already consumed by `rvisor-infra-data` and `rvisor-infra-volume`).
- **Membership (`rvisor-infra-membership`):**
  - `#907`: `RegionStatusEvent` / `RegionState` (`Healthy -> Degraded -> Blackout -> Recovering`) tracker (`#687`, `#799`).
  - `#996`: `MembershipMtlsListener` / `MembershipMtlsConnector` mTLS 1.3 SVID transport + hot leaf rotation (`#687`, `#799`).
  - `#1060` (`bde9b29f`): ops-only `WorkerStatus::Cordoned` distinct from `Draining` across membership, scheduler, and autoscaler (`#687`).
  - `#1198` (`3a87c2ac`, Part of `#1149`): `JOIN_GPU_CLASSES_VERSION = 4` GPU class propagation in membership records.
- **Scheduler (`rvisor-infra-scheduler`):**
  - `#893` (Closes `#520`, `#521`, `#523`): exit retry queue, expiring worker exclusions with exponential backoff, and placed-job startup reload / lost-journal reconciliation.
  - `#920` (`5eda5baf`): two-ledger capacity (`guaranteed_free` / `effective_free`), Netfilter-style `HookChain` (`ArcSwap`) + `hook_chain` benchmark, `rvisor-infra-ami` + `rvisor-infra-svid` wiring (`#687`).
  - `#996`: `SchedulerMtlsListener` / `WorkerMtlsConnector` mTLS 1.3 SVID transport + `SvidRotationWorker` (`#687`, `#799`).
  - `#1052` (`96331bfd`): `RegionBlackoutCoordinator` consuming `RegionStatusEvent` & `JobId::region_id` for cross-region failover (`#687`, `#799`).
  - `#1067` (`3915965a`): 5 built-in Netfilter `Hook` constraint placement stages + `build_production_placement_chain` (`#687`, `#794`).
  - `#1039` (`39bd5bbb`, Closes `#522`): scheduler terminal exit on `RefusalReason::Tombstoned` (paired with worker bounded pre-spawn terminate tombstones).
  - `#1198` (`3a87c2ac`, Part of `#1149`): `JOIN_GPU_CLASSES_VERSION = 4` + `GpuClass` worker inventory filtering and placement.
- **API (`rvisor-infra-api`):**
  - `#409` (`038375c6`): `[storage][control]` inline `POST /v1/sandboxes` (`image`, `argv`, `env`, `tty`) + `ColdBootSpec::tty` (`#356`).
  - `#705`: `/v1/workflows` CRUD and durable step-state run API.
  - `#1065` (`d6532c73`): `GET /v1/version`, `X-Rvisor-Binary-Version` response header, `POST /v1/sandboxes/<id>/attach-ticket`, and `#402` API snapshot endpoints (`last_snapshot`, default stop-resume manifest, snapshot delete removing owner record).
  - `#1073` (`85a8101d`): canonical `#794` `JobSchedulingConstraints` wired into `POST /v1/sandboxes`.
  - `#1080` (`39b508bd`): `rvisor-infra-api::mtls` (`ApiMtlsConnector`, `ApiMtlsListener`, Loop 2 hot leaf rotation), completing the 5-service control-plane X.509-SVID mTLS 1.3 mesh (`Log`, `Membership`, `Scheduler`, `Worker`, `Api`).
  - `#1094` (`089299b5`, Closes `#1092`): deterministic `queue_object_id` field matching in `rvisor-infra-api::functions` isolation test.
- **SVID & AMI (`rvisor-infra-svid`, `rvisor-infra-ami`):**
  - `#872` (`618314fb`): X.509-SVID `TwoLoopAuthority`, `AwsIidAttestor`, `BareMetalKeyAttestor`, `StaticTokenAttestor`, `AttachTicketIssuer` / `AttachTicketVerifier`, TLS 1.3 verifiers (`#687`, `#794`, `#799`).
  - `#873` (`372f0a5d`): frozen offline `MachineRegistry`, `VersionRolloutWindow`, `HostHardwareFacts` `Hello` verification (`#687`, `#794`).
  - `#942` (`c170e325`): Linux sysfs/procfs/PCI hardware probe (`collect_linux_host_facts`) + AMI boot hillclimbing evaluator (`evaluate_ami_candidate`, `#687`).
  - `#946` (`55e42864`) + `#1245` (`5a6c8e37`): `GcpIdTokenAttestor` (with strict base64url trailing-bit rejection for EdDSA JWT signatures) + mTLS 1.3 TCP transport (`MtlsTcpAcceptor`, `MtlsTcpConnector`, `SvidRotationWorker`, `#687`).
  - `#1044` (`6fa6f10f`): `SignedRevocationList`, `RevocationStore` TLS 1.3 verifier integration, and `FederatedTrustBundle` (`#687`, `#799`).
  - `#1047` (`f29b5b13`): `MachineCatalogSnapshot` canonical JSON import/export + arch-bit validator, Ed25519 `SignedAmiBundle`, and `AmiRolloutGate` (`#687`).
  - `#1086` (`faf6288c`): pure-Rust zero-unsafe RFC 5652 BER/DER CMS/PKCS#7 `SignedData` verifier for live AWS EC2 `rsa2048` IID signatures (`#1041`).
  - `#1198` (`3a87c2ac`, Part of `#1149`): GPU class mapping and AMI capability wiring.
- **Autoscaler (`rvisor-infra-autoscaler`):**
  - `#729`: sans-I/O fleet `AutoscalerCore`, Worker/Job/Attach/Region state machines, singleton lease, `CloudDriver` + `BareMetalReservationDriver` (`#687`).
  - `#895` (`104de074`): deterministic DES fleet autoscaler backtester & benchmark (`#687`).
  - `#951` (`4023d5fd`) + `#1084` (`926b0c95`): AWS EC2 `CreateFleet` instant-mode `CloudDriver` with SigV4 signing + live-AWS Query API (`2016-11-15`) wire-format fixes verified under `#1041`.
  - `#978`: `CloudReconciler`, `SpotNoticeHub`, and `ShadowPolicyRunner` live shadow mode (`#687`).
  - `#1043` (`aaaee32c`): `GcpSpotDriver` (`bulkInsert`), GCP/Azure preemption parsers, and `BurstingCloudRouter` (`#687`).
  - `#1069` (`0581c161`): `AzureSpotDriver` (VMSS Spot + Managed Identity OAuth2) + 3-cloud AWS/GCP/Azure bursting failover tests (`#687`).
  - `#1077` (`42bd35ab`): `RegionBlackoutScaler` + `RegionBlackoutCloudGuard` multi-region spillover (`#687`, `#799`).
  - `#1198` (`3a87c2ac`, Part of `#1149`): GPU-class-aware autoscaling signals and shape selection.
- **Worker (`rvisor-worker`):**
  - `#665`: `FamilyRegistrySnapshotHook` wired to durable `FamilyRegistry`.
  - `#683` (`745b93f3`): `rvisor-worker::image_build` runner over `rvisor-image::ImageBuildExecutor`.
  - `#917` (Closes `#519`): Linux x86-64 CPU fingerprint hashes `CpuFeatures::guest_view()`.
  - `#959`: side-by-side `AF_UNIX` `SCM_RIGHTS` live worker upgrade (`Active -> Upgrading -> Active`, `<run_root>/jobs/<job_id>/` layout, atomic rollback, `#687` `U5`).
  - `#963` (Closes `#464`, Part of `#469`): `JobLifecycleHook` seam + `CgroupV2Hook` two-level nested `warden`/`guest` cgroups, `pids.max`, pure-integer PSI (`PsiMetrics`), and `interval_peak_rss`.
  - `#977` (`0e2e7f25`): `[network][control]` `SpawnItem::tenant_id` isolation & `rvisor-worker --egress-uplink host`.
  - `#983` (`7aed3376`, Closes `#331`, `#70`): unprivileged `GpuBrokerManager` inside per-job device cgroups + persisted `GpuScrubManager<FileCleanMarkStore>`.
  - `#1039` (`39bd5bbb`, Closes `#522`): bounded pre-spawn terminate tombstones (`MAX_TERMINATE_TOMBSTONES = 8192`).
  - `#1053` (`63671c41`, Closes `#976`) + `#1186` (`9cf57a8e`, Closes `#1129`): `arm64_host_info()` + `x86_64_host_info()` and cross-crate `arm64_ami_cpu_caps_mask()` / `x86_64_ami_cpu_caps_mask()` bit-constant lock tests, plus `m5_worker_scale` PID-file-after-bind race fix.
  - `#1058` (`d18f381b`): generic `CloudMetadataAdapter` (`AwsImdsV2Adapter`, `GcpMetadataAdapter`, `AzureScheduledEventsAdapter`, `MultiCloudMetadataPoller`, `#687`).
  - `#1064` (`b2c26908`): `rvisor-worker::mtls` + replay-guarded `WorkerAttachTicketGuard` (`#687`, `#794`, `#799`).
  - `#1188` (`b188e02d`, Part of `#469`): `PagerLifecycleHook` (`--pager-admin-sock <path>`) with `(attempt, epoch)` fencing and real `PagerDaemon` `SO_PEERCRED` verification.
  - `#1251` (`a0e595bf`, Closes `#1149`): GPU Step 11 `HostProbe::gpu_classes` (`JOIN_GPU_CLASSES_VERSION = 4`), confined `GpuBrokerManager` lifecycle & `--gpu-broker-*` CLI flags, persisted `GpuScrubManager<FileCleanMarkStore>` clean marks, and `exposure.gpu_bytes` accounting.
  - `#1278` (`d8005435`, Closes `#1178`): GPU Step 13 spot reclaim `NotCheckpointable` policy/fallback (`drain_for_reclaim`, `SnapshotParts::FULL_GPU`) and `WorkerUpgradeCoordinator` live-upgrade `GpuBrokerManager` / `PersistedGpuScrubAdapter` handover adoption.
  - `#1294` (`84790b69`, Closes `#1180`): `--data-socket` / `--data-worker-socket` (mutually exclusive) + `--data-namespace-prefix` forwarding per-tenant `--data-namespace <prefix>-<tenant_id>` strictly from `SpawnItem::tenant_id`, fail-closed pre-tenant protocol `< 3` guard, disabled idle pool pre-spawning when configured, and strict `JobRuntime::Bare` exclusion.

### Live AWS Hardware Smoke Run (`#1041` — Closed)

Verified live AWS EC2 `CreateFleet`, `DescribeInstances`, `TerminateInstances`, `CloudReconciler`, `ImdsClient`, and `collect_linux_host_facts` (`missing_caps = 0x0` bit-for-bit on both `c7g.large` Graviton3 arm64 and `c7i.large` Sapphire Rapids x86-64). Both real AWS wire-format gaps uncovered during the smoke run are fixed on `main` (`#1084` EC2 Query API XML/params, `#1086` BER CMS/PKCS#7 IID verifier).

---

## Phase 3B: production binaries and the SVID mTLS mesh

Phase 3B wires the library machinery into the runnable binaries. Done on `main`:

- **3B.1** `rvisor-infra-svid::pem` (`#1314`): `load_svid_from_pem_files`, `PemSvidReloader`, an atomic writer, Unix `spawn_sighup_reloader[_with_hook]`.
- **3B.2** `rvisor-infra-autoscaler` daemon CLI (`#1318`): `--driver static|aws-fleet|gcp|azure|burst`, `--shadow`, status and spot-notice listeners, `--max-ticks`.
- **3B.3, TLS half** (`#1327`, `#1328`): `rvisor-infra-membership` and `rvisor-infra-log` binaries take `--tls-cert`, `--tls-key`, `--tls-trust-bundle`, `--tls-trust-domain`, `--tls-region` (the log also accepts an optional `--tls-shard`), fail closed on a partial set of the five, and rotate on `SIGHUP`.
- **`PemSvidReloader` hardening** (`#1493`, closes `#1414`): reloads are serialized, a reload happens only on change, one spawner serves `SIGHUP` and the interval, and a validation callback runs before either store is touched.

Still to do, one pull request each:

1. **`rvisor-infra-log` multi-node Raft flags** (`--raft-node-id`, `--raft-listen`, repeatable `--raft-peer`) over `BoundRaftNode::bind_with_mtls`, sharing the rotating SVID and trust-bundle stores with the RPC listener, with a black-box three-process leader-kill test — open and independently approved as `#2723` (waiting on CI/merge). Verify: `cargo xtask test rvisor-infra-log`.
2. **3B.4 scheduler**: `--tls-*` and `SIGHUP` into `SchedulerMtlsListener`, and `LogClient::connect_with_mtls` for a remote `--log` — in progress (`control/scheduler-mtls-cli`). Verify: `cargo xtask test rvisor-infra-scheduler`.
3. **3B.4 worker**: `--tls-*` and `SIGHUP` into `WorkerMtlsConnector` and `WorkerMtlsListener`, plus `--upgrade-handover-sock`, with a live `log <-> scheduler <-> worker` rotation test. Verify: `cargo xtask test rvisor-worker`.
4. **3B.5 API**: `--tls-*` and `SIGHUP` for `ApiMtlsConnector` to the log shards and the worker RPCs. These flags are the SVID mesh and must not reuse `--rpc-tls-*`, which is the public `RVRP` edge. Verify: `cargo xtask test rvisor-infra-api`.

Until 3B.4 and 3B.5 land, a worker's `--listen` port is protected only by the `peer_auth` MAC.

---

## Work after the #1362 scrum

The owner's standing rule for this period (root `AGENTS.md`, `#1430`): one current encoding per protocol and stored format, both ends updated together, no compatibility path without a named consumer.

| Lane | What control owes | Where |
|---|---|---|
| Image build admission | Merged: `SpawnSource::ImageBuild` and a result blob on `ExitReport` (`#1405`); the result kept with the exit and exposed as a GC root in the shard log (`#1464`); scheduler admission and worker dispatch to `ImageBuildJobRunner` reporting storage's build receipt (`#1599`); structured submission on `POST /v1/image-builds`, polling by job id, and provisional streamed context upload (`#1659`). Remaining: wiring storage's step sandbox (`#1454`) into `ImageBuildJobRunner` so `RUN` steps run; project and environment checks on context and named cache (`#1379`); transport and cache defaults | `#1366`, `#1477` |
| Function pools & workflows | Merged: one queue per revision with rollback (`#1408`); replicas as `JobKind::Function` jobs with a scale route, pool status and `max_concurrency` (`#1505`); the autoscaler daemon posts decisions and retires drained revisions (`#1574`); Function definitions persisted in `rvisor-infra-data` so they survive API restarts and are shared across API processes (`#1700`); cold admission `POST /v1/functions/<name>/admissions` with `Retry-After` on `queue_full` / `replica_spawn_exhausted` (`#1905`, `#2062`); workflow step `job_id` and runner claim route (`#2006`); `POST /v1/sandboxes/<id>/fork` (`#2046`, with devex). Remaining: Server pools on the same pool record (`#1375`) | `#1384`, `#1369`, `#1555`, `#1375` |
| Access | Merged: `environment_id` in `JobCreateRequest` v2 (`#1921`). Remaining: organization/project/environment grants per user, resource and action, and the tenant rename series | `#1379` |
| Dashboard reads | Merged: cursor and watermark paging of the job list (`#1442`); group commit in the embedded shard log so reads do not wait on per-record sync (`#1767`); bounded CPU and memory series per job attempt with true interval peak RSS in the worker (`#1727`); slow log-write timing (`#2028`, `#2095`, `#2143`). Remaining: range read pushed into the shard log (a page still reads every job), retention for exited jobs, project-scoped routes, and `ListSandboxes` tier/limits above 256 jobs (`#2418`) | `#1364`, `#1379`, `#1543`, `#1588`, `#2418` |
| Network | Merged: `"wait": false` on ingress wake, long-poll on directory version, and directory epoch (`#1530`, `#1705`); service-scoped replica pool state (`#1862`); job home network = `JobId::private_network_id` across protocol, log, scheduler, API and worker (`#2157`, `#2189`, `#2215`, `#2250`, `#2160`); `mesh_ids` in `JobCreateRequest` v2 (`#1921`); worker `--net-edge` (`#2366`); bounded read of spec options and `net_policy` before NIC attach (`#1869`); job-owned tunnels (`#1616`). Follow-ons (owner direction, 2026-12-04): Console SSO tunnel-auth callback/exchange for browser previews (tunnel-scoped `HttpOnly` cookie, no URL-param tokens); `protocol` field (`http` \| `tls` \| `tcp`) on tunnel records for L4 SNI-passthrough / raw TCP modes; replicated `IngressDirectory` + push invalidation / event-driven exit cleanup for multi-API production scale | `#1374`, `#1375`, `#1378`, `#1478`, `#1479` |
| Cross-host dataplane | Merged: one tunnel key per scheduler (`#1519`), `tunnel_addr` in `JoinRequest` (`#1921`), `GET /v1/internal/locations/<job_id>` with shard-verified worker lookup and admin/signer/scoped-router credentials (`#2236`, `#2269`, `#2353`, `#2373`). Open follow-up: worker credential for locations (`#2352`) | `#1421`, `#1557`, `#2352` |
| Worker frame codec & text IDs | Merged: `RECORD_VERSION = 2` (`#1921`), canonical fixed-width `job-…` and `worker-…` text IDs across protocol, log, scheduler, worker, API, SDKs and CLI (`#1930`, `#2048`, `#2083`, `#2103`, `#2106`), `PROTOCOL_VERSION = 6` (`#2117`), `DataGrant` v2 with `holder` (`#1844`, `#2123`), `RVRP` resume/restore/exit updates (`#2039`, `#2282`), fork manifest claim `CreateFlags` bit 4 + `origin_request_id` (`#2100`). Remaining: remove legacy per-feature version constants and negotiated-version branches (`#1430`) | `#1430`, `#1856` |
| Live exec | Merged: `WorkerMessage::Exec*`, `WardenControlMessage::Exec*`, and `POST /v1/sandboxes/<id>/exec` for `rvisor` sandboxes (`#1350`) and `vivid` image jobs (`#2692`). Follow-ups: shared budget for long-held API requests, and per-job share of the replay cache | `#1350` |
| Usage metering | Merged: `attribution_id` on create, `placed_at_unix_ms` on placement, and `cpu_usec_total` / `mem_byte_ms_total` on exit (`#1921`). Remaining: cumulative usage points from the worker with a local spool, allocation intervals written by the log, and a benchmark with failure runs before rollup code | `#1571` |
| GPU scheduling & scrubbing | Merged: exact GPU class constraint hook (`#1896`), worker GPU scrubbing via configured command with `--gpu-every-job` interim switch (`#2383`), and scrub thread querying the driver for scrubbable slots before each pass (`#2548`). In progress: `[contract]` GPU request (`#2663`, Piece 3 of `#2306`: `gpu_count` + `gpu_kind` on create/spawn, worker kind enforcement, `PROTOCOL_VERSION = 7`, removal of `--gpu-every-job`). Open follow-ups: `#2480` | `#2306`, `#2480` |
| Vivid | Merged: reserved `JobRuntime::Vivid = 2` (`#1923`, `#1968`); `PROTOCOL_VERSION = 6` runtime on `SpawnItem` + `HostProbe` Vivid capability bits (`#2117`); worker `--vivid-monitor-bin` probe and per-job monitor supervision (`#2154`); scheduler Vivid placement (`#2164`); autoscaler Vivid drain outcome = `Terminate` (`#2182`); worker image lower cache via `rvisor_image::ensure_root_lower`, per-job upper and `--vivid-initrd` (`#2493`); monitor `--agent` and Vivid exec routing (`#2692`); API Vivid admission with named refusals (`#2241`); `rvisor-infra-ami` host `/dev/userfaultfd` files and `HostFeatures::VIVID_USERFAULTFD` (`#1994`). Remaining: KVM + `userfaultfd` cold-boot proof (`#1917`), two-job shared-lower/private-upper proof (`#2427`), and `#2241` mutation N1–N5 / `#2252` follow-ups | `#1381`, `#1911`, `#1917`, `#2252`, `#2427` |
| Reliability, Raft & scheduler under load | Merged: incarnation-checked stop and manifest-on-exit (`#1631`, `#1782`, `#2121`, `#2188`, `#2289`), stopped-only/manifest-required/tenant-checked resume (`#2128`, `#2337`, `#2396`), Raft async-snapshot compaction wait (`#1687`), zero-filled extent WAL (`#2025`, `#2139`), multi-voter SM startup (`#2165`), stale-term read/lease rejection (`#2386`), stopped-SM exclusion (`#2356`), §3.10 stopped-leader auto-transfer (`#2706`, closes `#2575`), durable write `Timeout` preservation (`#2035`), exclusive worker journal lock unlocked on drop (`#2012`, `#2516`, `#2618`), scheduler renewal-stall/backlog visibility (`#2226`, `#2394`), decoupled worker reader with a byte-bounded session backlog (`4 GiB / max_connections`, `16 MiB` at default `256`, `#2430`), dedicated per-session exit-drain thread (`#2488`), and worker per-entry exit outbox exponential backoff (`#2707`, closes `#2455`). Open follow-ups: Raft `#2392`/`#2412`/`#2433`, log `#2317`/`#2348`/`#2505`, scheduler `#2440`, worker `#2551`/`#2552`/`#2576`/`#2586`, API `#2329`/`#2398` | `#2198`, `#2266`, `#2455`, `#2575` |

Known worker test flakes (`#1409` fixed in `#1492`; `#1831`/`#1841` fixed; `#2553`/`#2603` fixed in `#2618`) are resolved; `#2196` (one test that failed once under load) remains open for tracking.

---

## Cross-Swath Coordination

- **devex (`#794`, `#216`, `#1181`, `#2198`, `#2455`):** All `#794` wire schemas and API/worker/scheduler endpoints are on `main`; `#2488` (scheduler exit-drain thread, `#2198`) and `#2707` (worker exit outbox backoff, `#2455`) are on `main`; `#1994` (`rvisor machines` Vivid host feature bit) is on `main`.
- **network (`#12`, `#799`, `#2160`, `#2366`, `#2631`, `#2632`, `#2634`):** Home-network `JobId::private_network_id` (`#2215`, `#2160`), `GET /v1/internal/locations/<job_id>` (`#2236`, `#2269`, `#2353`, `#2373`), and `--net-edge` (`#2366`) are on `main`; `#2632` and `#2634` answered and closed; `#1869` (worker spec `net_policy` read) is open; `#2586` waits for switch handover wiring into `run`.
- **platform (`#976`, `#1129`, `#1911`, `#1917`, `#2427`):** Both arm64 (`#1053`) and x86-64 (`#1186`) `Hello` bit-locks are closed on `main`; all Vivid control-plane PRs (`#1923`, `#1968`, `#1994`, `#2117`, `#2154`, `#2164`, `#2182`, `#2241`, `#2493`, `#2692`) are on `main`, unblocking the KVM + `userfaultfd` proofs for `#1917` and `#2427`.
- **storage (`#161`, `#402`, `#469`, `#1378`, `#2444`):** `#402` complete; `#469` Items 1–2 (`PagerLifecycleHook` + `SO_PEERCRED`) landed in `#1188` (waiting on warden pager ring-socket flag for Item 3); `#2493` uses `rvisor_image::ensure_root_lower` (`#2444` closed) and `#2675` relaxed the LRU `mtime` assertion.
- **gpu (`#331`, `#70`, `#1149`, `#1178`, `#2306`, `#2504`):** Step 11 (`#1198` + `#1251`), Step 13 (`#1278`), configured scrub command (`#2383`), and driver scrub-slot query (`#2548`, closes `#2504`) are on `main`; Piece 3 (`#2663`, `[contract]`) is open for orchestrator queue.
- **data (`#113`, `#1180`, `#1193`, `#2266`, `#2575`):** `#1193` (`#1216`), `#1180` (`#1225` + `#1294`), `#1700` (Function store in `rvisor-infra-data`), `#2035` (`Timeout` preservation), `#2103` (text IDs), and `#2706` (Raft §3.10 stopped-leader auto-transfer, closes `#2575` for `#2266`) are on `main`.
