# `rvisor-bench` Benchmarks & Scoreboard Baselines

This document records reproducible optimised (`--release`) baseline measurements for the scoreboards in `crates/rvisor-bench/` (`runtime`, `join --live`, and `drain --sim`). Every command below runs from a clean checkout via `cargo xtask bench ...`, which builds `rvisor-bench` with `--release`.

## Environment & Metadata

- **Measured commit:** `1b90afcce5d86dd623c273596eac4ff26148e569` (`devex-bench-scoreboards`)
- **Toolchain & profile:** `rustc 1.100.0` (pinned in `rust-toolchain.toml`), `cargo xtask bench` (`--release` profile); static C probe compiled on the fly with `gcc 13.3.0` (`-O2 -static`, glibc 2.39)
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78.5 GiB RAM, Ubuntu 24.04 under WSL2 (WSL 3.0.5), shared host
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet`)

## Summary Tables (3 Back-to-Back Runs)

### 1. Three-Column Runtime Scoreboard (`native | runsc | rvisor`)

Command:

```bash
for i in 1 2 3; do
  echo "=== RUNTIME RUN $i ==="
  cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
done
```

Same static x86-64 ELF probe binary (`noop`, `getpid` loop, anonymous `mmap` + `volatile` 4 KiB page touch, `hold` idle footprint) executed under `native` and `runsc` in the same invocation on the same host:

| Metric | `native` (host Linux 6.18.58) — 3-run range | `runsc` (`release-20261123.2`, `--platform=systrap`) — 3-run range | `rvisor` |
|---|---|---|---|
| Start-up (p50) | `0.37–0.38 ms` (median `0.38 ms`) | `34.30–35.39 ms` (median `34.44 ms`, ~91× native) | *(empty: `rvisor-warden` R8 not yet landed)* |
| Syscall (`getpid`, 200k iters) | `85.28–88.49 ns/call` (median `87.49 ns/call`) | `2,187.24–2,238.59 ns/call` (median `2,213.75 ns/call`, ~25× native) | *(empty: pending R8)* |
| Page fault (4 KiB anon, 1024 pages) | `1.16–1.32 us/4KiB` (median `1.22 us/4KiB`) | `2.19–2.30 us/4KiB` (median `2.26 us/4KiB`, ~1.85× native) | *(empty: pending R8)* |
| Memory per sandbox (host PSS, full proc tree) | `724–728 KiB` (`1 proc`, `anon=56–60 KiB`, `rss=732–736 KiB`, `guest_rss=728–732 KiB`) | `49,710–51,062 KiB` (~48.5–49.9 MiB, `8 procs`, `anon=12,992–13,448 KiB`, `rss=68,328–69,808 KiB`, `guest_rss=904–2,848 KiB`) | *(empty: pending R8)* |
| Snapshot | *(no meaning for native host process)* | *(unavailable under rootless `runsc do`; requires full OCI bundle + checkpoint/restore)* | *(empty: pending R8)* |
| Restore | *(no meaning for native host process)* | *(unavailable under rootless `runsc do`; requires full OCI bundle + checkpoint/restore)* | *(empty: pending R8)* |

### 2. Live Loopback Worker Join Scoreboard (`join --live`)

Command:

```bash
for i in 1 2 3; do
  echo "=== JOIN LIVE RUN $i ==="
  cargo xtask bench join --live
done
```

Spawns `rvisor-bench null-worker` as a real child process against an in-process ephemeral `127.0.0.1:0` control-plane mock speaking framed `rvisor-protocol` messages (`JoinRequest` -> `JoinResponse` -> `SpawnBatch` -> `SpawnAdmitReply::Admitted`):

| Metric | 3-run range | Median | Budget / Notes |
|---|---|---|---|
| `shell_to_first_accept` | `0.93–1.37 ms` | `1.03 ms` | Target `< 1,000 ms` (local loopback null-worker; excludes real membership/scheduler persistence & SSH transfer) |
| `start_and_host_probe` | `0.69–1.09 ms` | `0.73 ms` | Process spawn + probe + TCP connect + `JoinRequest` |
| `join_rpc_round_trip` | `0.04–0.04 ms` | `0.04 ms` | Single-RTT `JoinRequest` -> `JoinResponse` |
| `first_spawn_accept` | `0.20–0.26 ms` | `0.24 ms` | `SpawnBatch` push -> `SpawnAdmitReply::Admitted` |
| `shell_to_first_interactive` | *(pending)* | — | Requires real `rvisor-warden` cold-boot ready path (R8) |

### 3. Spot Worker Drain Simulation (`drain --sim --jobs 100`)

Command:

```bash
for i in 1 2 3; do
  echo "=== DRAIN SIM RUN $i ==="
  cargo xtask bench drain --sim --jobs 100
done
```

Drives `NullWorkerState` directly in-process across 100 spot jobs (34 `Move`, 33 `Stop`, 33 `Terminate`), verifying `DrainRequest` + per-job `TerminateRequest` -> `ExitReport` -> `ExitAck`:

| Metric | 3-run range | Notes |
|---|---|---|
| `unaccounted_jobs` | `0` (all 3 runs) | Primary invariant (`PASS`, `active_count() == 0 && pending_exits_count() == 0`) |
| `drain_p50_ms` / `p95` / `p99` / `max` | `0.000` / `0.001` / `0.002` / `0.004 ms` | Identical across all 3 runs |
| `total_drain_ms` | `0.036–0.037 ms` | In-memory protocol state machine only — **not** live warden snapshot/migration |

## Measurement & Design Decisions Settled

1. **Host-side process-tree PSS vs guest-only `/proc/self/status` `VmRSS`:** Measuring guest-only `VmRSS` reported `904–2,848 KiB` for `runsc` while hiding ~49–50 MiB of host sentry/gofer/systrap memory, whereas summing raw `VmRSS` across `runsc`'s 8 processes double-counted ~18.6 MiB of shared executable pages (`68,328–69,808 KiB`). Reading `/proc/<pid>/smaps_rollup` `Pss:` strictly for our spawned process tree reports the true proportional single-sandbox host footprint (`48.5–49.9 MiB` for `runsc` vs `724–728 KiB` native), while also reporting `RssAnon` (`~13.0–13.1 MiB` for `runsc` vs `56–60 KiB` native) to show marginal per-sandbox private RAM at density.
2. **Sub-millisecond child wait & accept polling:** A naive `1–2 ms` polling sleep quantized native `0.37–0.38 ms` startup latency and `0.93–1.03 ms` loopback join latency into multi-millisecond buckets. Using threaded stdout/stderr draining plus fast initial backoff (`yield_now()` -> `50 µs` -> `250 µs` -> `1 ms`) in both `run_cmd_capture` and `join --live`'s non-blocking mock listener eliminated both quantization error and shutdown/accept deadlocks.
3. **Always `--release` via `cargo xtask bench`:** Enforced in `crates/xtask` (PR #31) so every scoreboard measurement runs optimised code by default.

## Not Measured Here

- **`rvisor` column (`rvisor-warden`):** `rvisor-warden` (Package R8) is not yet landed; once ready, run `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` to populate the third column in the same invocation alongside `native` and `runsc`.
- **`runsc` snapshot / restore:** Rootless `runsc do` does not expose `checkpoint`/`restore`; measuring `runsc` checkpoint/restore requires a full OCI bundle lifecycle and image store (tracked for M4 once rvisor snapshot/restore lands).
- **KVM platform (`runsc --platform=kvm`):** This WSL2 host exposes `/dev/kvm` only via nested virtualisation, which yields unrealistic KVM exit timings.
- **Live control-plane join (`membership_commit`, `scheduler_push`) and live M5 spot drain:** Measured here against an in-process mock / `NullWorkerState`; live N1+N2+N3+N4 join and M5 C6 drain will be recorded once those daemons are wired end-to-end.
- **Native arm64 timings:** This machine is x86-64; native arm64 runtime and `runsc` numbers must be measured directly on an arm64 Linux host.

## Verbatim Raw Output (Commit `1b90afcce5d86dd623c273596eac4ff26148e569`)

```text
=== RUNTIME RUN 1 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: static-elf-probe (noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.37 ms (min=0.36, max=0.44) | 35.39 ms (min=34.28, max=36.28) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Syscall (`getpid`) | 85.28 ns/call | 2187.24 ns/call | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Page fault (4 KiB anon) | 1.32 us/4KiB | 2.19 us/4KiB | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Memory per sandbox (host PSS) | 724.00 KiB (procs=1, anon=56 KiB, rss=732 KiB, guest_rss=728 KiB) | 51062.00 KiB (procs=8, anon=13448 KiB, rss=69808 KiB, guest_rss=2848 KiB) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |

=== RUNTIME RUN 2 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: static-elf-probe (noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.38 ms (min=0.36, max=0.50) | 34.30 ms (min=33.45, max=35.54) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Syscall (`getpid`) | 87.49 ns/call | 2238.59 ns/call | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Page fault (4 KiB anon) | 1.16 us/4KiB | 2.30 us/4KiB | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Memory per sandbox (host PSS) | 728.00 KiB (procs=1, anon=60 KiB, rss=736 KiB, guest_rss=732 KiB) | 49710.00 KiB (procs=8, anon=12992 KiB, rss=68328 KiB, guest_rss=2204 KiB) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |

=== RUNTIME RUN 3 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: static-elf-probe (noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.38 ms (min=0.36, max=0.83) | 34.44 ms (min=33.22, max=36.83) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Syscall (`getpid`) | 88.49 ns/call | 2213.75 ns/call | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Page fault (4 KiB anon) | 1.22 us/4KiB | 2.26 us/4KiB | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Memory per sandbox (host PSS) | 724.00 KiB (procs=1, anon=56 KiB, rss=732 KiB, guest_rss=728 KiB) | 49968.00 KiB (procs=8, anon=13000 KiB, rss=68580 KiB, guest_rss=904 KiB) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |

=== JOIN LIVE RUN 1 ===
=== rvisor join scoreboard ===
target: local | host: linux/x86_64 (32 CPUs)

Headline metrics:
  download_time               : skipped (local binary)
  shell_to_first_accept       : 1.37 ms  (target: < 1000 ms)
  shell_to_first_interactive  : pending (null-worker mode (requires rvisor-warden cold-boot ready path (R8)))

Phase breakdown:
  1. bundle_transfer            : skipped (local binary)  -- Download or stream single static worker bundle
  2. start_and_host_probe       : 1.09 ms  -- Start null-worker process, probe host, and deliver JoinRequest
  3. join_rpc_round_trip        : 0.04 ms  -- Single-round-trip join RPC (JoinRequest -> JoinResponse)
  4. membership_commit          : skipped (in-process mock control plane)  -- Commit worker record in membership/control plane
  5. scheduler_push             : skipped (in-process mock control plane)  -- Push joined worker immediately to scheduler worker table
  6. first_spawn_accept         : 0.24 ms  -- Receive first SpawnBatch push and reply SpawnAdmitReply::Admitted
  7. first_job_interactive      : pending (null-worker mode (requires rvisor-warden R8))  -- Emit SpawnReadyEvent::Ready (warden control socket accepting exec)

=== JOIN LIVE RUN 2 ===
=== rvisor join scoreboard ===
target: local | host: linux/x86_64 (32 CPUs)

Headline metrics:
  download_time               : skipped (local binary)
  shell_to_first_accept       : 0.93 ms  (target: < 1000 ms)
  shell_to_first_interactive  : pending (null-worker mode (requires rvisor-warden cold-boot ready path (R8)))

Phase breakdown:
  1. bundle_transfer            : skipped (local binary)  -- Download or stream single static worker bundle
  2. start_and_host_probe       : 0.69 ms  -- Start null-worker process, probe host, and deliver JoinRequest
  3. join_rpc_round_trip        : 0.04 ms  -- Single-round-trip join RPC (JoinRequest -> JoinResponse)
  4. membership_commit          : skipped (in-process mock control plane)  -- Commit worker record in membership/control plane
  5. scheduler_push             : skipped (in-process mock control plane)  -- Push joined worker immediately to scheduler worker table
  6. first_spawn_accept         : 0.20 ms  -- Receive first SpawnBatch push and reply SpawnAdmitReply::Admitted
  7. first_job_interactive      : pending (null-worker mode (requires rvisor-warden R8))  -- Emit SpawnReadyEvent::Ready (warden control socket accepting exec)

=== JOIN LIVE RUN 3 ===
=== rvisor join scoreboard ===
target: local | host: linux/x86_64 (32 CPUs)

Headline metrics:
  download_time               : skipped (local binary)
  shell_to_first_accept       : 1.03 ms  (target: < 1000 ms)
  shell_to_first_interactive  : pending (null-worker mode (requires rvisor-warden cold-boot ready path (R8)))

Phase breakdown:
  1. bundle_transfer            : skipped (local binary)  -- Download or stream single static worker bundle
  2. start_and_host_probe       : 0.73 ms  -- Start null-worker process, probe host, and deliver JoinRequest
  3. join_rpc_round_trip        : 0.04 ms  -- Single-round-trip join RPC (JoinRequest -> JoinResponse)
  4. membership_commit          : skipped (in-process mock control plane)  -- Commit worker record in membership/control plane
  5. scheduler_push             : skipped (in-process mock control plane)  -- Push joined worker immediately to scheduler worker table
  6. first_spawn_accept         : 0.26 ms  -- Receive first SpawnBatch push and reply SpawnAdmitReply::Admitted
  7. first_job_interactive      : pending (null-worker mode (requires rvisor-warden R8))  -- Emit SpawnReadyEvent::Ready (warden control socket accepting exec)

=== DRAIN SIM RUN 1 ===
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: sim (NullWorkerState protocol drain — NOT live warden migration) | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 100
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 34
  graceful_stops      : 33
  graceful_terminates : 33
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 0.000 ms
  drain_p95_ms        : 0.001 ms
  drain_p99_ms        : 0.002 ms
  drain_max_ms        : 0.004 ms
  total_drain_ms      : 0.036 ms  (within 30000 ms notice: true)

=== DRAIN SIM RUN 2 ===
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: sim (NullWorkerState protocol drain — NOT live warden migration) | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 100
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 34
  graceful_stops      : 33
  graceful_terminates : 33
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 0.000 ms
  drain_p95_ms        : 0.001 ms
  drain_p99_ms        : 0.002 ms
  drain_max_ms        : 0.004 ms
  total_drain_ms      : 0.037 ms  (within 30000 ms notice: true)

=== DRAIN SIM RUN 3 ===
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: sim (NullWorkerState protocol drain — NOT live warden migration) | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 100
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 34
  graceful_stops      : 33
  graceful_terminates : 33
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 0.000 ms
  drain_p95_ms        : 0.001 ms
  drain_p99_ms        : 0.002 ms
  drain_max_ms        : 0.004 ms
  total_drain_ms      : 0.036 ms  (within 30000 ms notice: true)
```
