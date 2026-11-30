# Control Swath Roadmap (`docs/roadmap/control.md`)

**Swath crates:** `rvisor-protocol` (shared contract: `[contract]` PRs, merged by the orchestrator), `rvisor-infra-log`, `rvisor-infra-membership`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-autoscaler`, `rvisor-infra-svid`, `rvisor-infra-ami`, `rvisor-worker`.
**Refreshed at:** `origin/main` `7aed3376` (2026-11-30). `docs/swaths/control.md` is the handbook other swaths read.

---

## Backlog Status: 100% Drained

Every pre-Phase-2 control PR (`#409`, `#657`, `#665`, `#683`, `#705`, `#729`) has landed on `main`:

- `#409` (`038375c6`): `[storage][control]` inline `POST /v1/sandboxes` (`image`, `argv`, `env`, `tty`) + `ColdBootSpec::tty` (`#356`).
- `#657`: `RaftNode::transfer_leadership` (`#426`).
- `#665`: wire `SnapshotCommittedHook` to durable `FamilyRegistry`.
- `#683` (`745b93f3`): `rvisor-worker::image_build` runner over `rvisor-image::ImageBuildExecutor`.
- `#705`: `/v1/workflows` CRUD and durable step-state run API.
- `#729`: sans-I/O fleet `AutoscalerCore`, Worker/Job/Attach/Region state machines, singleton lease, `CloudDriver` + `BareMetalReservationDriver` (`#687`).

---

## Phase 2 State on `main` (`7aed3376`)

### Completed & Merged on `main`

- **Protocol (`rvisor-protocol`):**
  - `#848` (`b3065fb0`, Closes `#695`): `WardenControlMessage::ConsoleResize` forwarding through `rvisor-worker` to `rvisor-warden`.
  - `#913` (`55f4cac0`): `BINARY_VERSION`, `BINARY_VERSION_TAG`, `MIN_VCPU_MILLIS`, `MIN_RAM_MIB`, `MIN_DISK_MIB`, `DEFAULT_ATTACH_TICKET_TTL_MS`, `CreateFlags::SENSITIVE`, and 80-bit `JobId` `region_id` / `local_shard` partitioning (`#687`, `#794`, `#799`).
- **Shard Log & Multi-Raft (`rvisor-infra-log`):**
  - `#911`: snapshot manifest GC roots & owner tracking in WAL + `ShardLog` (`#402` log half).
  - `#935` (`b657b449`): Raft §7 chunked `InstallSnapshot`, `Arc<[u8]>` zero-copy snapshot sharing, streaming `raft.snap` (`#891`).
  - `#993` (Closes `#891`): off-loop async snapshot encoding (`StateMachine::begin_async_snapshot`), streaming `RVLS` v2 CRC-32 temp-file write/fsync, `WalWriter::enqueue_prewritten_snapshot` atomic rename + fast WAL rotation.
- **Membership (`rvisor-infra-membership`):**
  - `#907`: `RegionStatusEvent` / `RegionState` (`Healthy -> Degraded -> Blackout -> Recovering`) tracker (`#687`, `#799`).
  - `#996`: `MembershipMtlsListener` / `MembershipMtlsConnector` mTLS 1.3 SVID transport + hot leaf rotation (`#687`, `#799`).
- **Scheduler (`rvisor-infra-scheduler`):**
  - `#893` (Closes `#520`, `#521`, `#523`): exit retry queue, expiring worker exclusions with exponential backoff, and placed-job startup reload / lost-journal reconciliation.
  - `#920` (`5eda5baf`): two-ledger capacity (`guaranteed_free` / `effective_free`), Netfilter-style `HookChain` (`ArcSwap`) + `hook_chain` benchmark, `rvisor-infra-ami` + `rvisor-infra-svid` wiring (`#687`).
  - `#996`: `SchedulerMtlsListener` / `WorkerMtlsConnector` mTLS 1.3 SVID transport + `SvidRotationWorker` (`#687`, `#799`).
- **SVID & AMI (`rvisor-infra-svid`, `rvisor-infra-ami`):**
  - `#872` (`618314fb`): X.509-SVID `TwoLoopAuthority`, `AwsIidAttestor`, `BareMetalKeyAttestor`, `StaticTokenAttestor`, `AttachTicketIssuer` / `AttachTicketVerifier`, TLS 1.3 verifiers (`#687`, `#794`, `#799`).
  - `#873` (`372f0a5d`): frozen offline `MachineRegistry`, `VersionRolloutWindow`, `HostHardwareFacts` `Hello` verification (`#687`, `#794`).
  - `#942` (`c170e325`): Linux sysfs/procfs/PCI hardware probe (`collect_linux_host_facts`) + AMI boot hillclimbing evaluator (`evaluate_ami_candidate`, `#687`).
  - `#946` (`55e42864`): `GcpIdTokenAttestor` + mTLS 1.3 TCP transport (`MtlsTcpAcceptor`, `MtlsTcpConnector`, `SvidRotationWorker`, `#687`).
- **Autoscaler (`rvisor-infra-autoscaler`):**
  - `#895` (`104de074`): deterministic DES fleet autoscaler backtester & benchmark (`#687` §7).
  - `#951` (`4023d5fd`): AWS EC2 `CreateFleet` instant-mode `CloudDriver` with SigV4 signing (`#687`).
  - `#978`: `CloudReconciler` (startup adoption, grace window, blast-radius-capped orphan termination, `LeaseTerm`-fenced ghost cleanup), `SpotNoticeHub` (IMDSv2 + EventBridge dedup), and `ShadowPolicyRunner` live shadow mode (`#687`).
- **Worker (`rvisor-worker`):**
  - `#917` (Closes `#519`): Linux x86-64 CPU fingerprint hashes `CpuFeatures::guest_view()`.
  - `#959`: side-by-side `AF_UNIX` `SCM_RIGHTS` live worker upgrade (`Active -> Upgrading -> Active`, deterministic `<run_root>/jobs/<job_id>/` layout, atomic rollback, `#687` `U5`).
  - `#963` (Closes `#464`, Part of `#469`, `#687`): `JobLifecycleHook` seam + `CgroupV2Hook` two-level nested `warden`/`guest` cgroups, `pids.max`, pure-integer PSI (`PsiMetrics`), and `interval_peak_rss`.
  - `#983` (`7aed3376`, Closes `#331`, `#70`): unprivileged `GpuBrokerManager` inside per-job device cgroups + persisted `GpuScrubManager<FileCleanMarkStore>`.

### Open / In Flight (Queued in Trunk or Running CI)

| PR | Branch | Scope |
|---|---|---|
| `#1035` | `control-svid-mtls-log` | `rvisor-infra-log::mtls` mTLS 1.3 SVID transport + shard isolation (`#687`, `#799`) — queued in Trunk |
| `#1039` | `control-worker-terminate-tombstone-522` | Worker bounded pre-spawn terminate tombstones + scheduler terminal exit on `RefusalReason::Tombstoned` (`Closes #522`) |
| `#1043` | `control-autoscaler-bursting-gcp` | `GcpSpotDriver` (`bulkInsert`), GCP/Azure preemption parsers, and `BurstingCloudRouter` (`#687` §3/§4) — queued in Trunk |
| `#1044` | `control-svid-revocation-federation` | `SignedRevocationList`, `RevocationStore` TLS 1.3 verifier integration, and `FederatedTrustBundle` (`#687` §1, `#799`) |
| `#1046` | `control-protocol-constraints-794` | `[contract][control]` additive `rvisor_protocol::constraints` (`JobSchedulingConstraints`, `AttachTicketRequest`/`Response`, `VersionInfo`, `#794`) |
| `#1047` | `control-ami-signed-manifest-catalog` | `MachineCatalogSnapshot` canonical JSON import/export + arch-bit validator, Ed25519 `SignedAmiBundle`, `AmiRolloutGate` (`#687` §2) |
| `#1052` | `control-scheduler-region-blackout` | `RegionBlackoutCoordinator` consuming `RegionStatusEvent` & `JobId::region_id` for cross-region failover (`#687`, `#799`) |
| `#1053` | `control-worker-arm64-host-info-976` | Wire `arm64_host_info()` + cross-crate `arm64_ami_cpu_caps_mask()` bit-lock test (`Closes #976`) |
| WIP | `control-membership-cordon-vs-drain` | Ops-only `WorkerStatus::Cordoned` (distinct from `Draining`) across membership, scheduler bridge, and autoscaler adapter (`#687`) |
| WIP | `control-worker-multicloud-metadata` | Generic `CloudMetadataAdapter` (`AwsImdsV2Adapter`, `GcpMetadataAdapter`, `AzureScheduledEventsAdapter`) in `rvisor-worker::imds` (`#687`) |

---

## Next Phase 2 Steps (Now Unblocked by `#409`, `#907`, `#911`, `#913`)

1. **`rvisor-infra-api` Phase 2 endpoints (`#794`, `#799`, `#402` API half):**
   - `GET /v1/version` + `X-Rvisor-Binary-Version` response header on API replies (`#794`).
   - `POST /v1/sandboxes/<id>/attach-ticket` backed by `rvisor-infra-svid::AttachTicketIssuer` (`#794`, `#799`).
   - `#402` API half: surface `last_snapshot` on `GET /v1/sandboxes/<id>`, default stop-resume manifest, and call `remove_manifest_owner` on snapshot deletion.
   - Parse and validate `JobSchedulingConstraints` (defaults `0.125` vCPU, `256` MiB RAM, `10240` MiB disk, `sensitive` non-bursting) on `POST /v1/sandboxes` once `#1046` merges.
   - Verify: `cargo xtask test rvisor-infra-api`.
2. **`[contract][control]` `#419` Authenticate `--listen` `TerminateRequest` & `SnapshotRequest`:**
   - Extend `TerminateRequest` and `SnapshotRequest` with backward-compatible trailing `PeerAuth` MAC in `rvisor-protocol`, sign in `rvisor-infra-api`, and verify in `rvisor-worker::peer_auth` (closing the unauthenticated `--listen` terminate and `StaleTerm` oracle).
   - Verify: `cargo xtask test rvisor-protocol`, `rvisor-worker`, `rvisor-infra-api`.
3. **`[contract][control]` `#400` Resume precondition:**
   - Carry expected incarnation / stop-placement precondition in `JobCreateRequest` reserved bytes (`147..152` / `160..192`), check in `ShardLog::append_create` behind shard capability gating, and populate from `resume_target` in `rvisor-infra-api`.
   - Verify: `cargo xtask test rvisor-protocol`, `rvisor-infra-log`, `rvisor-infra-api`.
4. **Worker direct-attach ticket verification + SVID mTLS (`#794`, `#799`, `#687`):**
   - Wire `rvisor-infra-svid::AttachTicketVerifier` and mTLS 1.3 listener/connector into `rvisor-worker` and `rvisor-infra-api` so `rvisor shell` can connect directly to workers with edge fallback.
   - Verify: `cargo xtask test rvisor-worker` + `rvisor-infra-api`.
5. **Console follow-ups (`#539`–`#542`):**
   - Descriptor budget accounting for console pipes (`#539`), bare job console policy (`#540`), `kill_on_close` epoch fencing (`#541`), and per-tenant exited-console byte budget (`#542`).
6. **Rented AWS hardware smoke run (`#1041` under `#229`):**
   - Live `t4g.nano`/`t3.nano` `CreateFleet` instant-mode smoke test (`#951`/`#978`), live IMDSv2 + `AwsIidAttestor` (`#872`), and real EC2 sysfs/PCI verification (`#942`).

---

## Cross-Swath Coordination

- **devex (`#794`):** `#913` merged; `#1046` (`[contract][control]` `rvisor_protocol::constraints`) open & reviewed; API endpoints next now that `#409` landed.
- **network (`#799`):** `#907`, `#913`, `#996` merged; `#1035`, `#1044`, `#1046`, `#1052` open/queued; direct-attach ticket API & worker verification next.
- **platform-arm64 (`#976`):** `#1053` (`Closes #976`) wires `arm64_host_info()` + cross-crate `arm64_ami_cpu_caps_mask()` bit-lock test.
- **storage (`#469`, `#402`):** `#963` landed `JobLifecycleHook` seam (`#469`); `#911` landed `ShardLog` snapshot GC roots (`#402` log half); API half of `#402` next now that `#409` landed.
- **gpu (`#331`, `#70`, `#363`):** `#983` merged (`Closes #331`, `#70`).
