# `rvisor-infra-scheduler` — Package N3

The built-in `gpu` stage subtracts active GPU placements and earlier decisions in the batch from matching advertised slots. A reservation counts against every selector that could share a card with it.


## Goal

Implement the `rvisor-infra-scheduler` host v0 (library + binary) for Gate G1:

- **Worker table and one-round-trip `join`:** Until `rvisor-infra-membership` arrives in M5, answer `rvisor_protocol::JoinRequest` directly in **one round trip** with `JoinResponse` (assigning a `WorkerId`, monotonic `LeaseTerm`, `lease_duration_ms`, `fence_margin_ms`, tunnel key, and fleet config) and insert the worker into the scheduler table **immediately** (never waiting for a periodic telemetry tick).
- **Built-in placement stage:** Filter workers by draining state, available capacity, and job tier — **on-demand-tier requests must never be placed on reclaimable workers**. Select a worker, commit a `PlacementRecord` to `rvisor-infra-log`, and push `SpawnBatch` carrying both `LeaderTerm` and `LeaseTerm`.
- **Two per-item spawn answers and refusal retry:** Process `SpawnAdmitReply` and `SpawnReadyEvent` per item without waiting for an entire batch. When a worker returns `SpawnAdmitReply::Refused(_)`, re-place the item onto another eligible worker excluding the refuser.
- **Exit handling:** Accept `ExitReport` frames from workers, deduplicate/commit to the log for the current placement, and reply `WorkerMessage::ExitAck` so the worker can retire the outbox entry. Each worker session starts a scoped finisher thread (`Builder::spawn_scoped`); if thread creation fails, the session logs a diagnostic, shuts down the outbound socket, and retires the worker. The session authenticates a report's worker ID and prepares the exit. An eligible embedded write enters the log's group queue (`LogHandle::submit_exit`). In remote mode submission attempts an individual RPC with the usual retry. The finisher consumes submitted answers in input order and applies them (`finish_exit`). It attempts acks for recorded, duplicate, nonterminal-move and stale-placement answers. The producer may read other jobs while a wait runs, subject to the session fences: it waits until the finisher has finished everything handed over before decoding a frame that is neither an exit report nor a terminate reply, and after handing over a report prepared as `Moved`; it takes no further frame while `MAX_EXIT_BATCH` items are unfinished. Each submitted exit claims its job in `exits_in_flight` until `finish_exit` finishes applying its answer (or the pipeline tears down), fencing concurrent same-job exits across sessions, poller retries and creates, placement of pending/batch jobs, `cancel_placement` and `terminate_job` callers, `SpawnAdmitReply`, and worker rejoin/departure reconciliation. A terminate reply goes to the finisher when work remains. Delivery to a surviving slot follows attempts to enqueue earlier eligible acks. Other writers, the records produced and the WAL mode determine the sync count. The reader handles renewals it reaches. A full backlog or a large in-flight write can delay their replies. Consecutive ack calls (`WorkerOutbound::enqueue_all`) can extend a queued tail run across takes while its existing length is below 64 KiB (`MAX_RUN_BYTES`). The queue limits entries to 256; a burst can occupy several entries or encounter overflow (`benches/exit_drain.rs`).
- **Terminate forwarding:** Expose placement/worker address lookup (or forward terminate) for `rvisor-infra-api`.

Keep the crate `#![forbid(unsafe_code)]`.

## CLI Contract (Used by Black-Box Tests)

```sh
rvisor-infra-scheduler --listen <host:port> --state-dir <dir> [--addr-file <path>]
```

Speaks framed `rvisor_protocol::WorkerMessage` over TCP on `--listen` (when `--listen 127.0.0.1:0`, writes the bound address to `--addr-file` if supplied and prints `listening=<addr>` on stdout).

## Needs Merged First

- Step 0 only (ready in Wave 1).

## Acceptance Command

```sh
cargo xtask test rvisor-infra-scheduler acceptance_n3
```

`tests/acceptance_n3.rs` is a black-box protocol test connecting mock workers over ephemeral loopback ports. Do not weaken it; remove `#[ignore]` once passing and run `cargo xtask check`.

## Known Hazards

- **Join latency budget:** Pushing newly joined workers into the active worker table immediately on `join` is essential to the sub-second join target; never wait for periodic heartbeats/telemetry before placing onto a fresh worker.
- **Monotonic leases only:** Lease durations are monotonic milliseconds, never wall-clock timestamps (waiting for clock sync breaks fast spot joins).
- **Strict job-tier filter:** On-demand-tier jobs accept zero rollback risk and must never be placed on workers with `probe.reclaimable == true`.
- **No head-of-line blocking in batches:** Handle per-item `SpawnAdmitReply` and `SpawnReadyEvent` asynchronously as they arrive; one slow job in a batch must not stall readiness for the rest.
- **Safe re-placement:** Never re-place a job whose first worker did not refuse it unless a `CancelRequest` returned `CancelStatus::Cancelled` or the worker's lease expired.
- **Lease renewal:** The scheduler answers `LeaseRenewRequest` itself (issue #393). Renewals are answered on the session's read thread and do not wait behind the log appends other worker frames cause (`benches/lease_renew.rs`), as long as those frames, queued as their wire bytes, fit the connection's share of `SESSION_BACKLOG_TOTAL_BYTES` (4 GiB over `max_connections`: 16 MiB at the default 256); past that the read thread blocks and renewals queue again. The bench's burst stays below the bound. A session's lease is read from `session_leases`, which outlives the connection, never from a copy taken at placement time.
