# `rvisor-conformance` — Gate G1 Integration & Syscall Conformance Harness

`rvisor-conformance` (`#![forbid(unsafe_code)]`) verifies end-to-end sandbox correctness and tracks gVisor syscall conformance across `native | runsc | rvisor` (`cargo xtask conform [args...]`).

## Coverage

- **Gate G1 end-to-end integration (`tests/acceptance_i1.rs`):** Populates an isolated local blob store with the static musl `spinloop` and `spinloop-raw-sigaction` fixtures (`cargo xtask fixtures`), launches the single-node control plane (`rvisor-infra-log`, `rvisor-infra-scheduler`, `rvisor-infra-api`) and `rvisor-worker` + `rvisor-warden`, and verifies create, interactive ready, `SIGTERM` delivery through the Rule H2 signal-return trampoline page, exact-once `ExitRecord` delivery, and zero leaked resources/processes.
- **Snapshot compatibility (`tests/snapshot_compat_u2.rs`):** Exercises snapshot/restore compatibility invariants across upgrades.
- **gVisor syscall conformance harness (`src/` + `tests/harness.rs`):** Runs gVisor's syscall test binaries across `native`, `runsc`, and `rvisor`, classifies failures/triages, and writes reproducible reports under `crates/rvisor-conformance/benchmarks/`.

## Commands

```sh
# Run unit and integration tests (Linux natively, or inside rvisor-dev:arm64 on macOS)
cargo xtask linux-test rvisor-conformance

# Run the conformance CLI harness
cargo xtask conform --help
```

## Isolation & Verification Rules

- Every test run MUST use a unique temporary directory, ephemeral ports (`127.0.0.1:0`), and RAII drop guards that terminate and reap every spawned child process by PID (never kill by process name).
- Both `spinloop` and `spinloop-raw-sigaction` must pass on Linux (both `x86_64` and `arm64`): musl's `sigaction` sets `SA_RESTORER`, whereas `spinloop-raw-sigaction` proves the fixed Rule H2 signal-return trampoline page end to end.
