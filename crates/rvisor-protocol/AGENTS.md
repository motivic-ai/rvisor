# `rvisor-protocol`

Fixed-layout, versioned wire types, persisted log records, and central binary magic/wire constants shared across rvisor tiers.

Owned by the `control` swath; shared contract crate (changes go through `[contract]` PRs and must list affected swaths at the top of the PR description). Keep the crate `#![forbid(unsafe_code)]`.

## Module Layout

- `src/magic.rs`: Central registry of every 4-byte `RV*` ASCII magic constant across the workspace (`FRAME_MAGIC = "RVSP"`, `DATA_GRANT_MAGIC = "RVDG"`, `RVRP_MAGIC = "RVRP"`, log/membership/data/volume/pager/blob/image/worker magics). `ALL_MAGICS` is tested for uniqueness so magic collisions fail at test time.
- `src/ids.rs`: Strongly typed identifiers (`JobId` with 80-bit `region_id`/`local_shard` wire form and canonical `job-…` text form, `WorkerId` / `worker-…`, `RequestId`, `ProjectId`, `BlobId`, `Digest`, `ShapeClassId`, `PolicyId`), monotonic fencing counters (`FencingToken`, `LeaderTerm`, `LeaseTerm`, `PlacementEpoch`, `Attempt`), and `deterministic_cron_firing_id`.
- `src/records.rs`: Fixed-layout persisted log records (`RECORD_VERSION = 2`) with zero implicit padding: `JobCreateRequest` (256 B), `PlacementRecord` (64 B), `ExitRecord` (64 B), plus `JobKind`, `JobTier`, `JobRuntime` (`Warden`, `Bare`, `Vivid`), `CreateMode`, `CreateFlags`, `ExitReason`, `PreemptionOutcome`, and `canonical_mesh_ids`.
- `src/worker.rs`: Control-plane <-> worker `RVSP` binary protocol (`PROTOCOL_VERSION = 7`): `FrameHeader`, `WorkerMessage`, `JoinRequest`/`JoinResponse`, `SpawnBatch`/`SpawnItem`/`SpawnSource`, `LeaseRenew*`, `Terminate*`, `Snapshot*` (`SnapshotParts`), `Drain*`, `Cancel*`, `ExitReport`, `TelemetryBatch`, `HostProbe`, `GpuClass`, and `AuthenticatedTerminateRequest`/`AuthenticatedSnapshotRequest`.
- `src/runtime.rs`, `src/runtime_exec_handle.rs`, `src/runtime_fs.rs`: Worker <-> runtime control frames (`RuntimeControlMessage`, `RuntimeStartColdBoot`, `RuntimeStartFromManifest`, `RuntimeSnapshot`, `RuntimeSnapshotCommitted`, `RuntimeTerminate`, `RuntimeStatus`, `RuntimeMaintenance*`, `RuntimeExec*`, `RuntimeFs*`, `LifecycleEvent`).
- `src/console.rs`: Console attach/read/resize framing and status types.
- `src/exec.rs`: Live command execution frames (`WorkerExecRequest`/`Response`, `RuntimeExec`/`RuntimeExecResult`) and bounds (`MAX_EXEC_OUTPUT_BYTES`, `MAX_EXEC_TIMEOUT_MS`).
- `src/gpu.rs`: `GpuKind` (16-byte ASCII graphic identifier) and case-insensitive `gpu_model_matches`.
- `src/peer_auth.rs`: HMAC-SHA256 peer authentication tags for direct worker `--listen` RPCs (console, terminate, snapshot).
- `src/constraints.rs`: Canonical scheduling constraints (`JobSchedulingConstraints`, `GpuRequirement`, `ResourceRange`, `GuestArch`, `GuestOs`, `LogicalRegion`), `AttachTicketRequest`/`Response`, and `VersionInfo` shared across API, scheduler, SDK, CLI, edge, and bench.
- `src/data_grant.rs`: Bounded binary `DataGrant` (`RVDG` v2) capability codec binding a job placement, expiry, audience, namespace, SPIFFE holder URI, ephemeral kinds, and up to 64 strictly ascending `(object_id, kind, ops)` entries.
- `src/vivid_agent.rs`: Host-side `Client<R, W>` for the Vivid guest agent (`rvisor-vivid-agent`) speaking `RuntimeControlMessage` frames over any duplex `Read + Write` stream (`hello`, `exec`, `quiesce`, `release`, `notify`).
- `src/wire/`: Canonical cross-crate wire constants (magic, version, header size, payload bounds, opcodes/flags) so producers and consumers cannot drift:
  - `rvdt.rs`: `RVDT` data service protocol (v2).
  - `rvvm.rs`: `RVVM` shared-volume metadata protocol (v6).
  - `rvdr.rs`: `RVDR` worker-local shared-memory data ring protocol (v3).
  - `rvtn.rs`: `RVTN` dataplane UDP tunnel protocol (v2).

## Pre-1.0 Single-Version Policy & Invariants

- **Single current encoding:** Wire frames accept only `PROTOCOL_VERSION = 7` (`is_supported_version`), and persisted log records accept only `RECORD_VERSION = 2` (`MIN_SUPPORTED_RECORD_VERSION = 2`). Frame headers with any other version are rejected with `WireError::UnsupportedVersion` before inspecting the payload.
- **Strict framing:** All decoders bound allocations against `MAX_FRAME_PAYLOAD_LEN` (16 MiB), reject non-zero reserved bytes (`WireError::NonZeroReserved`), and reject trailing unconsumed bytes (`WireError::TrailingBytes`).
- **Counter separation:** Never conflate `LeaderTerm`, `LeaseTerm`, `PlacementEpoch`, `Attempt`, or `FencingToken`; each fences a distinct stale actor.
- **Keep `rvisor-protocol` wire-only:** Put general-purpose helpers (hex, base64, JSON, HTTP, CLI, clock) in `rvisor-common`, not here.

## Verification

```sh
cargo xtask test rvisor-protocol
cargo xtask check
```
