# `rvisor-bench` — Scoreboards, Benchmarks, Null Worker, and Load Generator

`rvisor-bench` (`#![forbid(unsafe_code)]`) is the repository's unified benchmark, scoreboard, and control-plane load-generation binary (`cargo xtask bench <name> [args...]`, run in `--release`).

## Subcommands

- `list` — List available benchmarks and scoreboards.
- `join` — Worker join latency scoreboard (`--local`, `--ssh`, `--live`, `--json`, `--save`, `--compare`).
- `drain` — Spot worker drain scoreboard (`--sim`, `--live`, `--worker`, `--jobs`, `--notice-ms`, `--with-gpu`).
- `runtime` — 3-column (`native | runsc | rvisor`) runtime scoreboard (startup, syscall, page-fault, TCP RTT/bulk, memory footprint).
- `workloads` — Real-workload rows (`busybox`, `glibc`, `bash` prompt) in the same 3 columns.
- `snapshot` — 3-column snapshot size-scaling, multi-clone PSS density, `--verify-scan`, and `mincore(2)` pre-restore page-residency scoreboard.
- `gpu` — 3-column GPU scoreboard (`native | runsc --nvproxy | rvisor-warden`, plus `--self-test`).
- `gpu-snapshot` — GPU snapshot, UUID-remap clone, UVM refusal, and handover scoreboard.
- `gpu-parity` — GPU checkpoint pause & verified restore parity scoreboard (`--restore-fault`, `--clone`).
- `create` — End-to-end control-plane create/terminate scoreboard.
- `cutover` — Hermetic live-worker upgrade cutover benchmark (`SCM_RIGHTS` vs `execve+memfd`).
- `null-worker` — Protocol-faithful `WorkerMessage` null worker enforcing `LeaderTerm`, `LeaseTerm`, capacity limits, draining, and `(request_id, attempt)` tombstones.
- `loadgen` — Concurrent control-plane create/retry/terminate load generator with exact-once duplicate/loss accounting and latency percentiles.
- `chatter` — Paced, self-describing stdout log stream generator.

Companion Python comparison harnesses live in subdirectories under `crates/rvisor-bench/` (`context_upload/`, `dashboard_load/`, `idle-footprint/`, `parity/`, `root_lifecycle/`, `runtime_workloads/`, `sdk_lifecycle/`, and `serial_create/`).

## Testing & Benchmark Discipline

- Run unit and black-box tests (`acceptance_n5` and scoreboard unit suites):
  ```sh
  cargo xtask test rvisor-bench
  ```
- Follow the `Benchmarks` and `Truthful Reporting` sections in root `AGENTS.md`: record exact command, commit SHA, toolchain/profile, machine hardware (never hostnames), and raw summary tables in `crates/rvisor-bench/BENCHMARKS.md`.
- Every test must use fresh temporary directories, ephemeral ports (`127.0.0.1:0`), and explicit RAII child process cleanup.
