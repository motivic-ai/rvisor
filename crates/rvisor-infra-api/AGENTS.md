# `rvisor-infra-api` — Package N2

## Goal

Implement `rvisor-infra-api` ingest v0 (both library and binary) for Gate G1:

- Accept create (and resume) requests over an HTTP/1.1 or binary API listener (supporting ephemeral port `127.0.0.1:0` in tests), construct a `rvisor_protocol::JobCreateRequest`, append it to `rvisor-infra-log` (`N1`), and return the `JobId` assigned by the log (never invented by the API front).
- Handle idempotent retries cleanly: re-submitting the same `RequestId` returns the identical `JobId`.
- Accept `terminate` requests by `JobId`, look up the current `PlacementRecord` from the log (`N1`), and deliver a `rvisor_protocol::TerminateRequest` (carrying `LeaderTerm`, `LeaseTerm`, `JobId`, `PlacementEpoch`, and `grace_ms`) to the hosting worker.
- Support waiting for sandbox readiness / querying sandbox status (including terminal `ExitRecord` once recorded in the log).

Keep the crate `#![forbid(unsafe_code)]`.

## CLI and Black-Box Endpoint Contract (Used by Black-Box Tests)

```sh
rvisor-infra-api --listen <host:port> --scheduler <host:port> --state-dir <dir>
```

A sandbox is one kind of job (`JobKind::Sandbox`): these routes are the sandbox front door, and what they return and route by is a `JobId`.

A JSON create may request `gpu: {"kind":"l40s","count":1}` for an rvisor sandbox. The count is positive and the kind is 1 to 16 ASCII graphic bytes, matched case-insensitively.

Minimal HTTP/1.1 endpoints (plain text or JSON, zero heavy framework required):

- `POST /v1/sandboxes` — accepts create payload (`request_id` hex, `spec_digest` hex, `image_digest` hex, optional `mode`/`tier`), returns `200`/`201` with `job_id=<job_id>`.
- `POST /v1/sandboxes/<job_id>/terminate` — routes `TerminateRequest` to the placed worker, returns `200` on delivery or `404` if unknown.
- `GET /v1/sandboxes/<job_id>` — returns current state and exit status once exited (`404` if unknown).
- `GET /healthz` — returns `200 ok` once listening.
- When bound to port `0` (`--listen 127.0.0.1:0`), print `listening=<addr>` to stdout (or write to `--addr-file <path>`) so test harnesses discover the ephemeral address cleanly without fixed ports.

## Needs Merged First

- Step 0 (`N1` for full log integration tests; can start in Wave 1 against step-0 stubs).

## Acceptance Command

```sh
cargo xtask test rvisor-infra-api acceptance_n2
```

`tests/acceptance_n2.rs` is a black-box test driving `rvisor-infra-api` over ephemeral loopback ports. Do not weaken it; remove `#[ignore]` once passing and run `cargo xtask check`.

## Known Hazards

- **Never assign `JobId` in the API front:** The shard log's state machine assigns the ID on commit; the API front must route deterministically by request (pure function of request/tenant for creates; `job_id.shard` for resumes) and return the shard-assigned ID.
- **No fixed ports or `/tmp` paths:** Always support `--listen 127.0.0.1:0` and `--state-dir <unique-temp-dir>` so parallel test runs never collide.
- **Terminate routing:** Always look up the current placement (`worker_id`, `epoch`) before sending `TerminateRequest`; return not-found cleanly for unknown sandboxes.
