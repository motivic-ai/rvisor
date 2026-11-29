# Devex Swath Status

Owns: `rvisor` (CLI), `rvisor-sdk`, the Python SDK (`python/`), unified end-to-end suite (`e2e/`), `rvisor-guest`, `rvisor-conformance`, `rvisor-bench`, `xtask`, CI (`.github/workflows/ci.yml`), and `docker/`.

## Status Summary

| Component | Package | Status | Notes |
|---|---|---|---|
| `xtask` + CI + `docker/` | Step 0+ / #8 | Active / Landing | Multi-arch musl fixtures (`arm64` + `x86_64`), strict kernel DAG enforcement in `cargo xtask check`, x86-64 CI fixture verification. |
| `rvisor-sdk` + `rvisor` CLI + Local Stack | I2 | In progress (`devex-sdk-cli`) | Zero-dependency Rust HTTP/1.1 client, CLI commands, and `rvisor local up` (`--mode real` + `--mode sim`). |
| Python SDK + E2E Suite | I3 | In progress (`devex-python-e2e`) | Modal-style `from rvisor import rvisor`, zero external runtime deps, incremental `e2e/` suite (`g1`, `m2`, `m3`, `perf`). |
| `rvisor-conformance` | W4 + I1 | In progress (`devex-conformance`) | Automated static gVisor syscall test builder, tiered catalog (`g1-adjacent`, `vfs-proc`, `threads-readiness-pty`), parallel runner (`native`, `rvisor`, `runsc`), pass matrix. |
| `rvisor-guest` | Guest helper | In progress (`devex-guest`) | Library & CLI for `/run/rvisor` (`events`, `maintenance`, `hold`, `meta`, `snapshot`, `fork`, `lifetime`) and `/sys/fs/cgroup` v2 limits. |
| `rvisor-bench` | N5 + scoreboards | Coordinated with control (#4) | Control swath is delivering N5 (`null-worker`, `loadgen`, real `join` timings) for devex review/merge; devex follows with `drain` scoreboard, baseline diffing, and native-vs-`runsc`-vs-`rvisor` perf harness. |

## What Other Swaths Can Rely On Now

### 1. Multi-Arch Gate Fixtures (`cargo xtask fixtures`)
- `cargo xtask fixtures` builds:
  - `target/fixtures/aarch64-linux-musl/spinloop`
  - `target/fixtures/aarch64-linux-musl/spinloop-raw-sigaction`
  - `target/fixtures/x86_64-linux-musl/spinloop` (automatically when `x86_64-unknown-linux-musl` is installed; mandatory with `--arch x86_64` or `--arch all` and in CI)
- `cargo xtask test` and `cargo xtask linux-test` automatically build fixtures and set `RVISOR_FIXTURES_DIR` (arm64) and `RVISOR_X86_64_FIXTURES_DIR` (x86-64, when built) for `rvisor-kernel-platform`, `rvisor-kernel-sys`, `rvisor-warden`, and `rvisor-conformance`.

### 2. Policy Enforcement (`cargo xtask check`)
- Enforces `#![forbid(unsafe_code)]` across every crate outside the allowlist.
- Enforces Rule 1's full strict top-down kernel tier DAG (`abi -> arch -> core -> table -> frames -> task -> mm -> fs -> net -> sys`) as well as Rule H1 (none of `abi..sys` may depend on `rvisor-kernel-platform`).

### 3. Agreed HTTP API v1 Contract (GitHub Issue #4, with `control`)
- Canonical env vars: `RVISOR_API_URL` (fallback `RVISOR_GATEWAY_URL`, `RVISOR_PLATFORM_GATEWAY_URL`) and optional `RVISOR_API_KEY` (`Authorization: Bearer <key>`).
- Content negotiation: `application/json` (when `Content-Type: application/json`, body starts with `{`, or `Accept: application/json`) alongside step-0 `key=value\n` plain text so existing black-box tests (`acceptance_n2`, `acceptance_n5`, `acceptance_i1`) stay green.
- G1 endpoints:
  - `GET /healthz`
  - `POST /v1/sandboxes` (idempotent on `request_id` / `Idempotency-Key`; create or resume; job tier & preemption outcome; `wait_ready` / `?wait=false`)
  - `GET /v1/sandboxes`
  - `GET /v1/sandboxes/<shard>:<sequence>` (includes `exit` object once terminal with `reason`, `exit_code`, `exited_at_unix_ms`, `exit_count`)
  - `POST /v1/sandboxes/<shard>:<sequence>/terminate`
  - `GET /v1/workers`
- M2/M3 forward-compatible endpoints (`501 Not Implemented` in G1):
  - `POST /v1/sandboxes/<id>/exec`
  - `POST /v1/sandboxes/<id>/snapshot`
  - `POST /v1/sandboxes/<id>/fork`

### 4. Conformance Runner Interface (GitHub Issue #6, with `kernel`)
- `rvisor-conformance --runner rvisor` will support both:
  - Direct standalone execution via `rvisor-warden --run <elf-path> [-- <guest-args...>]`
  - Control-socket + temporary blob directory execution via `rvisor_protocol::WardenControlMessage`
- Priority tiers aligned with the kernel swath:
  - Tier 0 (`g1-adjacent`): `brk`, `mmap`, `mprotect`, `sigaction`, `sigprocmask`, `sigaltstack`, `clock_gettime`, `clock_getres`, `nanosleep`, `getpid`, `write`
  - Tier 1 (`vfs-proc`): `pipe`, `dup`, `open`, `read`, `stat`, `mkdir`, `unlink`, `rename`, `fork`, `exec`, `wait`
  - Tier 2 (`threads-readiness-pty`): `futex`, `tgkill`, `poll`, `ppoll`, `epoll`, `eventfd`, `pty`

## Key Engineering Decisions
- **Zero external Rust dependencies in devex crates:** Keeps compile times minimal, avoids proc-macro `unsafe` risks, and ensures every `[devex]` PR stays cleanly scoped within the swath without touching root `Cargo.toml`.
- **Zero external runtime dependencies in the Python SDK:** Pure Python 3.10+ stdlib (`http.client` + `json`), ensuring instant import latency and effortless execution in CI and minimal dev containers.

## Measurements
- *Populated as each swath benchmark lands (`rvisor-sdk`, `python/`, `rvisor-conformance`, `rvisor-bench`).*
