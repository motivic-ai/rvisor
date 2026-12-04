# `rvisor-infra-log`

Request-log shard state machine, WAL/snapshot persistence, Multi-Raft consensus engine, and `"RVSC"` TCP/mTLS client/server RPC for the regional control plane.

Keep the crate `#![forbid(unsafe_code)]`.

## Module Layout

- `src/log/`: Single-node shard request-log state machine (`ShardLog`)
  - `mod.rs`: Public types (`JobEntry`, `JobState`, `ShardCapabilities`, `ShardLogConfig`, `CURRENT_SHARD_SM_VERSION`, `route_shard`, `validate_exit_result_for`) and `ShardLog` initialization/recovery.
  - `queries.rs`: O(1) placement, job, dedup, manifest-owner, and `live_job_roots` read accessors.
  - `mutations.rs`: Create/resume, placement, two-phase move, exit, manifest-owner, and WAL apply/replay paths.
  - `snapshot.rs`: Compaction and snapshot encode/decode (`RVSS` format).
  - `staged.rs`: `StagedBatch` group-commit overlay and pure record validators.
  - `tests.rs`: Inline unit tests.
- `src/server/`: Shared log server, group-commit coordinator, Raft-backed service, TCP/mTLS listener, and RPC client
  - `mod.rs`: Public types (`ReadyReport`, `PendingCreatesBatch`, `JobReadyStatus`, `JobQueryStatus`, `JobLocation`) and re-exports.
  - `shared.rs`: `SharedShardLog` group-commit batching, solo writes, WAL poisoning, and slow-write diagnostics.
  - `shared_queries.rs`: Readiness long-poll, job/worker queries, and manifest-owner operations on `SharedShardLog`.
  - `handler.rs`: `"RVSC"` `ControlMessage` dispatch and readiness helpers.
  - `raft_server.rs`: `ReplicatedLogService` bridging `"RVSC"` RPCs onto `ReplicatedShardLog`.
  - `listener.rs`: `LogServer` TCP/mTLS accept loop and `handle_control_stream` / `handle_control_stream_mtls`.
  - `client.rs`: `LogClient` synchronous TCP/mTLS client and `probe_shard_capabilities`.
  - `tests/`: Group-commit, diagnostics, and replicated-service unit tests.
- `src/raft/`: Pure-Rust Multi-Raft consensus engine
  - `core/`: Sans-I/O `RaftCore` state machine (`mod.rs`, `election.rs`, `replication.rs`, `snapshot.rs`, `membership.rs`, `tests/`).
  - `wire.rs`: `RVRF` v3 wire framing (streaming/chunked `InstallSnapshot` only).
  - `transport.rs`: Persistent `TCP_NODELAY` peer transport with optional SPIFFE mTLS 1.3.
  - `wal.rs`: Async group-commit WAL writer (`RVLW`) and atomic snapshot persistence (`RVLS`).
  - `node.rs`: Generic reusable `RaftNode<S>` and `ReplicatedLog` trait.
  - `shard.rs`: `ShardStateMachine` (`RVSL` snapshot magic) and `ReplicatedShardLog`.
- `src/rpc.rs`: `"RVSC"` control-plane RPC framing and message definitions.
- `src/wal.rs`: Single-node WAL and snapshot storage.
- `src/mtls.rs`: SPIFFE mTLS 1.3 peer verification and rotating SVID configuration.
- `src/main.rs`: Standalone `rvisor-infra-log` daemon (`--flag=value`, `-V`/`--version`, `-h`/`--help`, explicit `--state-dir` and `--sync-mode`).

## Single-Version Encoding (Pre-1.0)

`rvisor-infra-log` keeps one current encoding per wire and snapshot format and rejects unsupported versions:
- Shard state machine runs exclusively at `CURRENT_SHARD_SM_VERSION` (`SHARD_SM_VERSION_V2 = 2`); `ShardStateMachine` snapshots use magic `"RVSL"` (distinct from `rvisor-warden-snapshot`'s `"RVSM"`) and reject any version other than `CURRENT_SHARD_SM_VERSION`.
- Raft peer transport speaks `RVRF` v3 frames only (no legacy `"RVCP"` capability probe and no legacy single-chunk `InstallSnapshot` opcodes).

## Core Invariants & Known Hazards

- **Counter separation:** Never conflate `LeaderTerm`, `LeaseTerm`, and `PlacementEpoch`; each fences a different stale actor.
- **`JobId` sequence vs log batch index:** One consensus entry holds a batch of records; `JobId { shard, sequence }` is allocated from the state machine's own monotonic counter, independent of log/batch index.
- **Compaction and retries:** The `RequestId -> JobId` dedup map is part of compacted state until each request's deadline, so retries before deadline return the original `JobId` and retries after deadline are refused.
- **Resume & exit fencing:** `CreateMode::Resume` rejects already-live jobs, terminal (non-stopped) jobs, and kind mismatches. `ExitRecord` commits are accepted only when `(worker_id, attempt, epoch)` matches the current placement and terminal exit status is recorded at most once.

## Stopped State Machine & Leadership Transfer

When a Raft member's state machine reports `stopped_at() == Some(n)`, it continues to replicate and acknowledge log entries so it still counts toward the commit quorum, but it cannot apply entries at or beyond `n`, refuses proposals/reads/compaction with `RaftError::StateMachineStopped(n)`, and holds no leader lease:

- **Automatic leadership transfer:** A leader with `stopped_at.is_some()` automatically initiates Raft §3.10 leadership transfer (`TimeoutNow`) to a voter that has **proven healthy in the current term** — specifically, a voter that has answered an `AppendEntries` in the current term with `stopped == false` and has not since reported `stopped == true`. If the chosen voter is lagging, the leader replicates missing entries first and sends `TimeoutNow` once caught up.
- **Bounded non-ping-pong rule:** A stopped leader never transfers blindly to a voter whose current-term health is unknown (such as immediately after winning an election), and attempts at most one automatic transfer per voter per term. If an automatic transfer target reports `stopped == true` or does not take over within `max(election_timeout_max_ms, 2 * heartbeat_interval_ms)`, the leader aborts that transfer and tries another proven-healthy, untried voter if one exists. Stopped followers also ignore stale in-flight `TimeoutNow` RPCs. Two stopped members can therefore never ping-pong leadership or storm `TimeoutNow`.
- **All voters stopped:** If every voter stops at the same entry (or no other voter is healthy and reachable), the group has no member that can serve. The stopped leader keeps leadership in the same term without ping-ponging so the log continues to commit and a restarted or snapshot-restored member finds an intact log.
