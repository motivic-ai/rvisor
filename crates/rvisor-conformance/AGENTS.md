# `rvisor-conformance` — Package I1 (Gate G1 End-to-End Integration)

## Goal

Bring Gate G1 end to end in `rvisor-conformance`:

- Populate a fresh temporary local blob directory with the static musl arm64 `spinloop` fixture (built by `cargo xtask fixtures`) and its cold-boot `Spec` index blob (`B0`).
- Launch the single-node control plane (`rvisor-infra-scheduler` + `rvisor-infra-api` backed by `rvisor-infra-log`) and the `rvisor-worker` bundle (configured with `rvisor-warden`) on fresh ephemeral ports and temporary directories.
- Measure and print the join scoreboard phase breakdown (tracked, not a pass condition).
- Submit a create request through `rvisor-infra-api`, wait until the sandbox is interactive/running, submit a terminate call through `rvisor-infra-api` (delivering `SIGTERM`), and assert:
  1. The guest spinloop catches `SIGTERM`, returns through `rt_sigreturn`, and exits with code `0`.
  2. The `ExitRecord` (exit code `0`) reaches the request log **exactly once**.
  3. The worker and warden hold no leftover extents, table slots, temporary sockets, or lingering child/stub processes.
- Repeat the end-to-end flow with the `spinloop-raw-sigaction` fixture (handler installed via raw `rt_sigaction` with no `SA_RESTORER`) so the Rule H2 signal-return trampoline page is proven end to end.

Keep the crate `#![forbid(unsafe_code)]`.

## Needs Merged First

- Every other G1 package: `A1`, `B0`, `R1`, `R2`, `R3`, `R4`, `R5`, `R6`, `R7a`, `R7b`, `R7c`, `R7d`, `R8`, `N1`, `N2`, `N3`, `N4`.

## Acceptance Command

```sh
cargo xtask linux-test rvisor-conformance acceptance_i1
```

`tests/acceptance_i1.rs` is the black-box Gate G1 end-to-end suite. Do not weaken it; remove `#[ignore]` once passing and run `cargo xtask check`.

## Known Hazards

- **Shared-machine isolation:** Every test run MUST use a unique temporary directory, ephemeral ports (`127.0.0.1:0`), and RAII drop guards that terminate and reap every spawned daemon by tracked `Child` PID (never kill by process name).
- **Both fixtures must pass:** musl's `sigaction` sets `SA_RESTORER` on arm64, so `spinloop` alone does not catch a missing trampoline page; `spinloop-raw-sigaction` does.
- **Exact-once exit verification:** Verify the log records the exit exactly once and does not duplicate it on outbox retries.
- **Linux execution:** Because the warden runs real arm64 Linux guests via `ptrace`, run via `cargo xtask linux-test` on macOS hosts (inside `rvisor-dev:arm64`) or natively on arm64 Linux.
