# `rvisor-worker` — Package N4

## Goal

Implement `rvisor-worker` v0, shipped as the single static bundle executable (exposing `worker`, `pager`, `switch`, and `gpuio` personalities) for Gate G1:

- **One-round-trip `join`:** Probe the host (architecture, CPU/memory, kernel version, KVM availability, reclaimability) and send `rvisor_protocol::JoinRequest`, completing join in one round trip on `JoinResponse`. Keep cache warm-up and background tasks strictly off the join critical path.
- **Batched `spawn` with two per-item answers:** Enforce fencing against both `LeaderTerm` and `LeaseTerm`, check tombstones and draining state, check capacity, reply `SpawnAdmitReply` immediately per item (never waiting for other items in the batch), launch `rvisor-warden` (connecting to the warden's control socket), and emit `SpawnReadyEvent` per item once the warden reports `Ready` (or `Failed`).
- **Idempotency and `cancel`:** Keep `(request_id, attempt)` idempotent until the request deadline. Answer `CancelRequest` with `Cancelled`, `Running`, or `Exited`, recording a tombstone on cancellation so delayed `SpawnBatch` pushes for the same `(request_id, attempt)` are refused with `RefusalReason::Tombstoned`.
- **`terminate` and `drain`:** Route `TerminateRequest` to the hosting warden (respecting `LeaderTerm`/`LeaseTerm`/`PlacementEpoch`), and on `DrainRequest` cordon immediately (refusing new spawns with `RefusalReason::Draining`) and flush the exit outbox.
- **Restart-surviving journal and re-attach:** Persist tombstones, highest seen `LeaderTerm`, active job metadata, and the undelivered exit outbox in `--journal-dir` (memory-backed/tmpfs-safe atomic files are enough — survives worker process restart, not host reboot). On restart, reload the journal, re-attach to live warden control sockets, read any warden exit journals written while the worker was down, and keep delivering exit outbox entries until `ExitAck`.
- **Single-bundle personality dispatch:** Support running as `--personality worker|pager|switch|gpuio` (or via `argv[0]` basename) so one static executable carries all host daemons.

Keep the crate `#![forbid(unsafe_code)]`.

## CLI Contract (Used by Black-Box Tests)

```sh
rvisor-worker \
  [--personality <worker|pager|switch|gpuio|data|bare>] \
  --control-plane <host:port> \
  --listen <host:port> \
  --blob-dir <dir> \
  --journal-dir <dir> \
  [--warden-bin <path>]
```

## Needs Merged First

- Step 0 (`B0` for reading/validating the local blob directory; can start in Wave 1).

## Acceptance Command

```sh
cargo xtask test rvisor-worker acceptance_n4
```

(Also verify building a static arm64 Linux binary via `cargo xtask linux-test rvisor-worker acceptance_n4`.) `tests/acceptance_n4.rs` is a black-box test driving `rvisor-worker` against a mock `rvisor-protocol` control plane. Do not weaken it; remove `#[ignore]` once passing and run `cargo xtask check`.

## Known Hazards

- **Stale pushes on jobs the worker never hosted:** A worker holds no `PlacementEpoch` for a job it has never seen, so delayed pushes can only be stopped by checking `LeaderTerm`, `LeaseTerm`, and `(request_id, attempt)` tombstones.
- **Two independent answers per batch item:** Never wait for all items in a `SpawnBatch` to admit or become ready before replying; answer each item immediately as its admission and readiness complete.
- **Worker process restarts:** Tombstones, highest leader terms, and undelivered exits must survive a worker process restart without losing exits or admitting a previously cancelled `(request_id, attempt)`.
- **Lease deadline and fence margin:** Track the lease on a monotonic clock (never wall clock) and pass each warden its fenced deadline (`lease_duration_ms - fence_margin_ms`).
- **Fast join path:** Do not block `join` on DNS lookups, clock synchronization, huge-page setup, or cache pre-warming.

## Bare runtime (`JobRuntime::Bare`, `SpawnSource::Bare`)

- A bare job runs under `rvisor-worker --personality bare` (`src/bare.rs`) in place of a warden. It speaks the warden control protocol, so spawn, `RenewLease`, terminate, re-attach after a worker restart and the exit journal are the warden paths unchanged. Do not add a second supervision path in `supervisor.rs`.
- The job's executable is the data-class image of its cold-boot spec, copied into the job directory `<journal-dir>/s-<tag>.d/` (also its cwd, environment cleared to the spec's), which is removed once the exit is journalled.
- The job is started through `--personality bare --exec`, which sets `PR_SET_PDEATHSIG(SIGKILL)` before `exec`: when the worker SIGKILLs the supervisor (self-fence, hard-kill deadline), the job dies with it. If the worker itself dies, the supervisor's own lease fence kills the job.
- The job leads its own process group. TERM and KILL go to the group, and the group is killed when the leader exits (before it is reaped). PDEATHSIG reaches only the leader, so when the supervisor itself is SIGKILLed, descendants of the job survive: a bare service must not leave long-lived helpers behind.
- `cpu_millis` and `memory_mib` are counted against worker capacity but not enforced on a bare job (no rlimit or cgroup).
- The worker journal (v3) records each active job's runtime; v2 journals load as all `rvisor`.
- Inbound `--listen` peers are unauthenticated and may only send `TerminateRequest`; every other control message is accepted only on the outbound control-plane session.
