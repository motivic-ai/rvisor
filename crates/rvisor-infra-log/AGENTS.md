# `rvisor-infra-log` — Package N1

## Goal

Implement the single-node shard request log library in `rvisor-infra-log` v0:

- Store fixed-layout, versioned `rvisor_protocol::{JobCreateRequest, PlacementRecord, ExitRecord}` records.
- Assign each accepted `CreateMode::Create` request a globally unique 80-bit `JobId { shard, sequence }` using the shard state machine's own monotonic counter (not a batch index).
- Maintain the idempotency map `RequestId -> JobId` up to each request's deadline: retrying the same `RequestId` before its deadline returns the original `JobId` without creating a second job; retrying after the deadline is refused. A `CreateMode::Resume` record whose `kind` differs from the kind the job was created with is refused.
- Enforce resume uniqueness: a `CreateMode::Resume` request naming an already-live `JobId` in this shard is rejected; resuming a stopped/exited `JobId` succeeds with the same `JobId`.
- Enforce `LeaderTerm` fencing on appends: reject any append carrying a stale `LeaderTerm`.
- Maintain an O(1) placement lookup table (`JobId -> current PlacementRecord`) so API `terminate` calls can route to the hosting worker.
- Deduplicate `ExitRecord` commits by `JobId`, accepting an exit **only** when `(worker_id, attempt, epoch)` matches the job's current placement and recording terminal exit status at most once.

Keep the crate `#![forbid(unsafe_code)]`.

## Needs Merged First

- Step 0 only (ready in Wave 1).

## Acceptance Command

```sh
cargo xtask test rvisor-infra-log acceptance_n1
```

Fill in every test body in `tests/acceptance_n1.rs` against your API, do not drop or weaken any required behaviour, remove `#[ignore]` once passing, and run `cargo xtask check`.

## Known Hazards

- **Counter separation:** Never conflate `LeaderTerm`, `LeaseTerm`, and `PlacementEpoch`; each fences a different stale actor.
- **`JobId` sequence vs log batch index:** When replicated log batching arrives in M5, one consensus entry holds a batch of records. Keep the job sequence as a state-machine counter independent of log/batch index from day one.
- **Compaction and retries:** The `RequestId -> JobId` dedup map must be part of compacted state until each request's deadline, or a retry after compaction creates a duplicate job.
- **Stale exit records:** A delayed exit from a previous attempt or an earlier `PlacementEpoch` must be rejected once a newer placement is active.
- **Zero-copy / minimal overhead:** Measure append and lookup paths; hot-path records are already fixed 192-byte / 64-byte layouts in `rvisor-protocol`.
