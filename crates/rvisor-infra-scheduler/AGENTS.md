# `rvisor-infra-scheduler` — Package N3

## Goal

Implement the `rvisor-infra-scheduler` host v0 (library + binary) for Gate G1:

- **Worker table and one-round-trip `join`:** Until `rvisor-infra-membership` arrives in M5, answer `rvisor_protocol::JoinRequest` directly in **one round trip** with `JoinResponse` (assigning a `WorkerId`, monotonic `LeaseTerm`, `lease_duration_ms`, `fence_margin_ms`, tunnel key, and fleet config) and insert the worker into the scheduler table **immediately** (never waiting for a periodic telemetry tick).
- **Built-in placement stage:** Filter workers by draining state, available capacity, and job tier — **on-demand-tier requests must never be placed on reclaimable workers**. Select a worker, commit a `PlacementRecord` to `rvisor-infra-log`, and push `SpawnBatch` carrying both `LeaderTerm` and `LeaseTerm`.
- **Two per-item spawn answers and refusal retry:** Process `SpawnAdmitReply` and `SpawnReadyEvent` per item without waiting for an entire batch. When a worker returns `SpawnAdmitReply::Refused(_)`, re-place the item onto another eligible worker excluding the refuser.
- **Exit handling:** Accept `ExitReport` frames from workers, deduplicate/commit to the log for the current placement, and reply `WorkerMessage::ExitAck` so the worker can retire the outbox entry. Each worker session has a second thread, the finisher. After decoding, authenticating and preparing an eligible report, the session thread queues it as an ordinary exit of the log (`LogHandle::submit_exit`) and hands the handle to the finisher, which waits for each answer in the order read, applies it (`finish_exit`) and enqueues the ack. The session thread reads on meanwhile, so exits queued while the finisher waits can share a group of the embedded log; nothing is held back to make them share one. The session thread waits until the finisher has finished everything handed over before it decodes a frame that is neither an exit report nor a terminate reply, and after it hands over a report prepared as `Moved`. It waits for a job's earlier report to be finished before it prepares another report of that job, and it takes no further frame while `MAX_EXIT_BATCH` items are unfinished. A terminate reply read while anything is unfinished is handed over too and delivered in its place, after the acks of the exits before it have been enqueued. Other writers, the records produced and the WAL mode determine the sync count. In remote mode each submission is an individual request with the usual I/O retry, made when the report is read. The reader answers the renewals it reaches; a full backlog and an outbound write in flight can still delay them. Runs of acks enqueued while the run before is still the outbound queue's last entry join that entry (`WorkerOutbound::enqueue_all`), so a burst of acks does not fill the queue (`benches/exit_drain.rs`).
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
