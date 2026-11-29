# `rvisor-warden-gpuio`

Per-sandbox GPU device broker binary and library holding host device descriptors, a fixed-address
shared parameter arena, latched edge-triggered readiness, and a bounded blocking-ioctl worker pool
across zero-downtime warden upgrades.

`unsafe` is permitted in this crate (repo rule 4) to isolate Linux syscalls, `mmap`, shared-memory
atomics, and `SCM_RIGHTS` control-message handling behind a safe Rust API.

## Platform Support (Linux vs. non-Linux hosts)

The device broker runtime is **Linux-only** because it depends on Linux kernel primitives that do
not exist on macOS (`memfd_create` with `MFD_ALLOW_SEALING` / `F_ADD_SEALS`, `MAP_FIXED_NOREPLACE`,
cross-process `SYS_futex`, `eventfd`, `epoll`, `MSG_CMSG_CLOEXEC`, `O_TMPFILE`, and Linux `ioctl`
request widths).

To keep `cargo xtask check` (`cargo check --workspace --all-targets` and `cargo clippy --workspace
--all-targets -- -D warnings`) green on macOS development hosts:

- **Portable across Unix hosts (including macOS arm64):**
  - `protocol` — versioned little-endian wire framing, request/response codec, protocol version
    negotiation (`N` and `N - 1`), and protocol constants/types.
  - `error` — `BrokerError`, `BrokerErrorCode`, and `Result`.
  - `cli` — `BrokerConfig`, `CliOptions`, `USAGE`, `parse_cli_args`, `run_broker`, and
    `run_broker_cli` (used by both the standalone `rvisor-warden-gpuio` binary and
    `rvisor-worker --personality gpuio`). On non-Linux hosts, `parse_cli_args` and `--help` /
    usage validation run normally, while `run_broker` returns `BrokerError::Os` with `ENOSYS` and
    `run_broker_cli` exits with status `1` after printing an unsupported-OS diagnostic.
- **Linux-only (`#[cfg(target_os = "linux")]`):**
  - `arena` — size-sealed `memfd` fixed-address shared parameter arena (`SharedArena`, `ArenaLease`).
  - `ring` — per-epoch lock-free Vyukov submission ring + 64-bit completion bitmap + cross-process
    `SYS_futex` wakeup (`IoctlRing`, `IoctlJobRequest`).
  - `poll` — generation-tokened edge-triggered `epoll` poll monitor (`PollMonitor`).
  - `server` — multi-threaded broker server, bounded ioctl worker pool, `IoctlExecutor`,
    `RealIoctlExecutor`, and two-phase `Standby`/`CommitActive` upgrade state (`BrokerServer`,
    `BrokerShutdownHandle`).
  - `client` — warden-side broker client (`BrokerClient`).
  - `sys` and `uds` — internal Linux syscall and `SCM_RIGHTS` UDS helpers.
  - `tests/broker_acceptance.rs` — multi-process acceptance suite (`#![cfg(target_os = "linux")]`).
  - `examples/ipc_bench` — cross-process IPC transport benchmark (`examples/ipc_bench/linux.rs`;
    non-Linux stub exits `1`).
  - `examples/dxg_bench` — live `/dev/dxg` direct vs. broker benchmark (`examples/dxg_bench/linux.rs`;
    non-Linux stub exits `1`).
  - `examples/native_gpu_probe` — native NVIDIA confirmation probe (broker hop on a real RM control,
    cross-process device-fd `mmap`, UVM process binding; `--self-test` runs without a GPU). It
    reads NVIDIA struct layouts from `rvisor-warden-gpu::abi` through a Linux-only
    dev-dependency; that dev-dependency cycle (`rvisor-warden-gpu` depends on this crate) is
    intended and only affects examples and tests. Driven by
    `crates/rvisor-warden-gpu/tools/native_gpu_probe.sh`; see that crate's `BENCHMARKS.md`.

## Commands

```sh
# Workspace lint, format, and rule check (must stay green on both Linux and macOS):
cargo xtask check

# Full unit + multi-process acceptance suite (Linux):
cargo xtask test rvisor-warden-gpuio

# Cross-process IPC transport benchmark (Linux, see BENCHMARKS.md):
cargo run --release -p rvisor-warden-gpuio --example ipc_bench

# Native NVIDIA probe self-test (no GPU needed) and the full probe report:
cargo run --release -p rvisor-warden-gpuio --example native_gpu_probe -- --self-test
crates/rvisor-warden-gpu/tools/native_gpu_probe.sh --self-test
```
