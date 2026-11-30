# Control Swath Roadmap (`docs/roadmap/control.md`)

**Swath crates:** `rvisor-protocol` (shared contract: `[contract]` PRs, merged by the orchestrator), `rvisor-infra-log`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-autoscaler`, `rvisor-infra-svid`, `rvisor-infra-ami`, `rvisor-worker`.
**Refreshed at:** `origin/main` `808ed8ef` (2026-11-30). `docs/swaths/control.md` is the handbook other swaths read.

---

## Backlog & Phase 2 Status: 100% Complete on `main`

Every pre-Phase-2 control PR (`#409`, `#657`, `#665`, `#683`, `#705`, `#729`) AND every Phase 2 control PR (`#687`, `#794`, `#400`, `#419`, `#402` control halves, `#522`, `#976`, `#1041` live-AWS fixes, `#1092`) has landed on `main`.

### Completed & Merged on `main` (`808ed8ef`)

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
  - `#993` (Closes `#891`): off-loop async snapshot encoding (`StateMachine::begin_async_snapshot`), streaming `RVLS` v2 CRC-32 temp-file write/fsync, `WalWriter::enqueue_prewritten_snapshot` atomic rename + fast WAL rotation.
  - `#1035` (`a6ccbb47`): `rvisor-infra-log::mtls` mTLS 1.3 SVID transport + shard isolation (`#687`, `#799`).
- **Membership (`rvisor-infra-membership`):**
  - `#907`: `RegionStatusEvent` / `RegionState` (`Healthy -> Degraded -> Blackout -> Recovering`) tracker (`#687`, `#799`).
  - `#996`: `MembershipMtlsListener` / `MembershipMtlsConnector` mTLS 1.3 SVID transport + hot leaf rotation (`#687`, `#799`).
  - `#1060` (`bde9b29f`): ops-only `WorkerStatus::Cordoned` distinct from `Draining` across membership, scheduler, and autoscaler (`#687`).
- **Scheduler (`rvisor-infra-scheduler`):**
  - `#893` (Closes `#520`, `#521`, `#523`): exit retry queue, expiring worker exclusions with exponential backoff, and placed-job startup reload / lost-journal reconciliation.
  - `#920` (`5eda5baf`): two-ledger capacity (`guaranteed_free` / `effective_free`), Netfilter-style `HookChain` (`ArcSwap`) + `hook_chain` benchmark, `rvisor-infra-ami` + `rvisor-infra-svid` wiring (`#687`).
  - `#996`: `SchedulerMtlsListener` / `WorkerMtlsConnector` mTLS 1.3 SVID transport + `SvidRotationWorker` (`#687`, `#799`).
  - `#1052` (`96331bfd`): `RegionBlackoutCoordinator` consuming `RegionStatusEvent` & `JobId::region_id` for cross-region failover (`#687`, `#799`).
  - `#1067` (`3915965a`): 5 built-in Netfilter `Hook` constraint placement stages + `build_production_placement_chain` (`#687`, `#794`).
  - `#1039` (`39bd5bbb`, Closes `#522`): scheduler terminal exit on `RefusalReason::Tombstoned` (paired with worker bounded pre-spawn terminate tombstones).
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
  - `#946` (`55e42864`): `GcpIdTokenAttestor` + mTLS 1.3 TCP transport (`MtlsTcpAcceptor`, `MtlsTcpConnector`, `SvidRotationWorker`, `#687`).
  - `#1044` (`6fa6f10f`): `SignedRevocationList`, `RevocationStore` TLS 1.3 verifier integration, and `FederatedTrustBundle` (`#687`, `#799`).
  - `#1047` (`f29b5b13`): `MachineCatalogSnapshot` canonical JSON import/export + arch-bit validator, Ed25519 `SignedAmiBundle`, and `AmiRolloutGate` (`#687`).
  - `#1086` (`faf6288c`): pure-Rust zero-unsafe RFC 5652 BER/DER CMS/PKCS#7 `SignedData` verifier for live AWS EC2 `rsa2048` IID signatures (handling indefinite-length BER & constructed `OCTET STRING`, `MAX_AWS_IID_SIG_LEN = 4096`, `#1041`).
- **Autoscaler (`rvisor-infra-autoscaler`):**
  - `#729`: sans-I/O fleet `AutoscalerCore`, Worker/Job/Attach/Region state machines, singleton lease, `CloudDriver` + `BareMetalReservationDriver` (`#687`).
  - `#895` (`104de074`): deterministic DES fleet autoscaler backtester & benchmark (`#687`).
  - `#951` (`4023d5fd`) + `#1084` (`926b0c95`): AWS EC2 `CreateFleet` instant-mode `CloudDriver` with SigV4 signing + live-AWS Query API (`2016-11-15`) wire-format fixes verified under `#1041` (`TagSpecification.1.*` singular, `<fleetInstanceSet>`, direct `<availabilityZone>`).
  - `#978`: `CloudReconciler`, `SpotNoticeHub`, and `ShadowPolicyRunner` live shadow mode (`#687`).
  - `#1043` (`aaaee32c`): `GcpSpotDriver` (`bulkInsert`), GCP/Azure preemption parsers, and `BurstingCloudRouter` (`#687`).
  - `#1069` (`0581c161`): `AzureSpotDriver` (VMSS Spot + Managed Identity OAuth2) + 3-cloud AWS/GCP/Azure bursting failover tests (`#687`).
  - `#1077` (`42bd35ab`): `RegionBlackoutScaler` + `RegionBlackoutCloudGuard` multi-region spillover (`#687`, `#799`).
- **Worker (`rvisor-worker`):**
  - `#665`: `FamilyRegistrySnapshotHook` wired to durable `FamilyRegistry`.
  - `#683` (`745b93f3`): `rvisor-worker::image_build` runner over `rvisor-image::ImageBuildExecutor`.
  - `#917` (Closes `#519`): Linux x86-64 CPU fingerprint hashes `CpuFeatures::guest_view()`.
  - `#959`: side-by-side `AF_UNIX` `SCM_RIGHTS` live worker upgrade (`Active -> Upgrading -> Active`, `<run_root>/jobs/<job_id>/` layout, atomic rollback, `#687` `U5`).
  - `#963` (Closes `#464`, Part of `#469`): `JobLifecycleHook` seam + `CgroupV2Hook` two-level nested `warden`/`guest` cgroups, `pids.max`, pure-integer PSI (`PsiMetrics`), and `interval_peak_rss`.
  - `#977` (`0e2e7f25`): `[network][control]` `SpawnItem::tenant_id` isolation & `rvisor-worker --egress-uplink host`.
  - `#983` (`7aed3376`, Closes `#331`, `#70`): unprivileged `GpuBrokerManager` inside per-job device cgroups + persisted `GpuScrubManager<FileCleanMarkStore>`.
  - `#1039` (`39bd5bbb`, Closes `#522`): bounded pre-spawn terminate tombstones (`MAX_TERMINATE_TOMBSTONES = 8192`).
  - `#1053` (`63671c41`, Closes `#976`): `arm64_host_info()` + cross-crate `arm64_ami_cpu_caps_mask()` bit-constant lock test.
  - `#1058` (`d18f381b`): generic `CloudMetadataAdapter` (`AwsImdsV2Adapter`, `GcpMetadataAdapter`, `AzureScheduledEventsAdapter`, `MultiCloudMetadataPoller`, `#687`).
  - `#1064` (`b2c26908`): `rvisor-worker::mtls` + replay-guarded `WorkerAttachTicketGuard` (`#687`, `#794`, `#799`).

### Live AWS Hardware Smoke Run (`#1041` — Closed)

Verified live AWS EC2 `CreateFleet`, `DescribeInstances`, `TerminateInstances`, `CloudReconciler`, `ImdsClient`, and `collect_linux_host_facts` (`missing_caps = 0x0` bit-for-bit on both `c7g.large` Graviton3 arm64 and `c7i.large` Sapphire Rapids x86-64). Both real AWS wire-format gaps uncovered during the smoke run are now fixed on `main` (`#1084` EC2 Query API XML/params, `#1086` BER CMS/PKCS#7 IID verifier).

---

## Next Phase 3 Steps (Cross-Swath Integrations)

1. **x86-64 `Hello` host facts & `x86_64_ami_cpu_caps_mask()` bit-lock (`#1129`, in progress):**
   - Mirror `#1053` for Linux x86-64 using `rvisor_kernel_platform::x86_64_host_info()` and `x86_64_ami_cpu_caps_mask()` (`#1042`), plus fix the PID-file-after-bind test race in `rvisor-worker/tests/m5_worker_scale.rs`.
   - Verify: `cargo xtask test rvisor-worker x86_64_ami_caps_lock` + `m5_worker_scale`.
2. **Worker pager registration lifecycle hook (`#469`, in progress):**
   - Implement `PagerLifecycleHook` over `JobLifecycleHook` (`--pager-admin-sock <path>`) calling `PagerAdminClient::register` (`expected_peer_uid` / `expected_peer_pid`) on `after_spawn` and `unregister_sandbox` on `on_exit_committed`, strictly gated by `(attempt, epoch)` and verified against a real `PagerDaemon` with `SO_PEERCRED`.
   - Verify: `cargo xtask test rvisor-worker pager_lifecycle_469`.
3. **GPU Step 11: worker `HostProbe::gpu_classes`, confined broker lifecycle, `exposure.gpu_bytes`, and control-plane GPU-class placement (`#1149`):**
   - Populate `HostProbe::gpu_classes` in `rvisor-worker/src/probe.rs` (`JOIN_GPU_CLASSES_VERSION = 4`), wire `GpuScrubManager<FileCleanMarkStore>` + confined `GpuBrokerManager` + `exposure.gpu_bytes` / `is_checkpointable`, and wire `JOIN_GPU_CLASSES_VERSION` + `GpuClass` filtering across scheduler, membership, autoscaler, and AMI.
   - Verify: `cargo xtask test rvisor-worker`, `rvisor-infra-scheduler`, `rvisor-infra-membership`, `rvisor-infra-autoscaler`.
4. **GPU Step 13: spot reclaim `NotCheckpointable` policy/fallback & live-upgrade `GpuBrokerManager` handover (`#1178`):**
   - Default non-checkpointable GPU sandboxes (MIG/UVM/graphics) to `PreemptionOutcome::Terminate` on reclaimable workers, handle pre-lock `NotCheckpointable` refusals cleanly in the drain loop, and adopt live `PersistedGpuBrokerRecord`s across `WorkerUpgradeCoordinator` blue->green cutover.
   - Verify: `cargo xtask test rvisor-worker`.

---

## Cross-Swath Coordination

- **devex (`#794` closed, `#216` closed, `#1121`):** All `#794` wire schemas and API/worker/scheduler endpoints are merged on `main`; filed `#1121` for the `e2e/run_e2e.py` `rpc.http_rvrp_consistency` TOCTOU flake.
- **network (`#12` closed, `#799`):** All control-side `#799` items are merged on `main`; control-lead sign-off posted on `#1100` (`StandbySwitch` U5 handover, queued in Trunk) and `#1175` (M6 Demo 1 `SystemUpstreamResolver` in `worker/src/net.rs`).
- **platform (`#976` closed, `#1129`):** arm64 `Hello` bit-lock landed in `#1053`; x86-64 `Hello` bit-lock (`#1129`) in flight now.
- **storage (`#161` closed, `#402` complete, `#469`):** Both control halves (`#911`, `#1065`) and storage's `#402` GC test (`#1062`) are merged on `main`; `#469` `PagerLifecycleHook` in flight now.
- **gpu (`#331`/`#70` closed, `#1149`, `#1178`):** Step 11 (`#1149`) and Step 13 (`#1178`) queued next right behind `#1129` and `#469`.
- **data (`#113` closed):** All data-service seams merged on `main` (and data has wired both `#935` chunked `InstallSnapshot` and `#993` async snapshots).
