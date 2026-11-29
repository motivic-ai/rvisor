# `rvisor-bench` Benchmarks & Scoreboard Baselines

This document records reproducible optimised (`--release`) baseline measurements for the scoreboards in `crates/rvisor-bench/` (`runtime`, `join --live`, and `drain --sim`). Every command below runs from a clean checkout via `cargo xtask bench ...`, which builds `rvisor-bench` with `--release`.

## Environment & Metadata

- **Measured commit:** `8e3ddfe7241bd8a8151b18e9422b635e19bd4a16` (`devex-bench-scoreboards`)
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

Same static x86-64 ELF probe binary (`noop`, `getpid` loop, anonymous `mmap` + 4 KiB page touch, `hold` idle footprint) executed under `native` and `runsc` in the same invocation on the same host:

| Metric | `native` (host Linux 6.18.58) — 3-run range | `runsc` (`release-20261123.2`, `--platform=systrap`) — 3-run range | `rvisor` |
|---|---|---|---|
| Start-up (p50) | `0.36–0.38 ms` (median `0.38 ms`) | `34.02–35.53 ms` (median `34.96 ms`, ~92× native) | *(empty: `rvisor-warden` R8 not yet landed)* |
| Syscall (`getpid`, 200k iters) | `83.98–85.40 ns/call` (median `85.33 ns/call`) | `2,283.07–2,372.23 ns/call` (median `2,315.73 ns/call`, ~27× native) | *(empty: pending R8)* |
| Page fault (4 KiB anon, 1024 pages) | `1.19–1.22 us/4KiB` (median `1.20 us/4KiB`) | `2.05–2.14 us/4KiB` (median `2.12 us/4KiB`, ~1.77× native) | *(empty: pending R8)* |
| Memory per sandbox (host PSS, full proc tree) | `724–728 KiB` (`1 proc`, `anon=56–60 KiB`, `rss=732–736 KiB`, `guest_rss=728–732 KiB`) | `45,775–50,890 KiB` (~44.7–49.7 MiB, `8 procs`, `anon=13,264–13,364 KiB`, `rss=68,820–69,692 KiB`, `guest_rss=908–2,824 KiB`) | *(empty: pending R8)* |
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
| `shell_to_first_accept` | `0.98–1.04 ms` | `1.01 ms` | Target `< 1,000 ms` (local loopback null-worker; excludes real membership/scheduler persistence & SSH transfer) |
| `start_and_host_probe` | `0.73–0.76 ms` | `0.73 ms` | Process spawn + probe + TCP connect + `JoinRequest` |
| `join_rpc_round_trip` | `0.04–0.04 ms` | `0.04 ms` | Single-RTT `JoinRequest` -> `JoinResponse` |
| `first_spawn_accept` | `0.21–0.23 ms` | `0.23 ms` | `SpawnBatch` push -> `SpawnAdmitReply::Admitted` |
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
| `total_drain_ms` | `0.036 ms` (all 3 runs) | In-memory protocol state machine only — **not** live warden snapshot/migration |

## Measurement & Design Decisions Settled

1. **Host-side process-tree PSS vs guest-only `/proc/self/status` `VmRSS`:** Measuring guest-only `VmRSS` reported `908–2,824 KiB` for `runsc` while hiding ~46–50 MiB of host sentry/gofer/systrap memory, whereas summing raw `VmRSS` across `runsc`'s 8 processes double-counted ~18–23 MiB of shared executable pages (`68,820–69,692 KiB`). Reading `/proc/<pid>/smaps_rollup` `Pss:` strictly for our spawned process tree reports the true proportional single-sandbox host footprint (`45.8–50.9 MiB` for `runsc` vs `724–728 KiB` native), while also reporting `RssAnon` (`~13.3 MiB` for `runsc` vs `56–60 KiB` native) to show marginal per-sandbox private RAM at density.
2. **Sub-millisecond child wait polling (`run_cmd_capture`):** A naive `1 ms` `try_wait()` sleep quantized native `0.36–0.38 ms` startup latency into `1 ms` buckets (~250% error). Switching to threaded stdout/stderr draining plus fast initial backoff (`yield_now()` -> `50 µs` -> `250 µs` -> `1 ms`) eliminated both pipe-deadlock risk and startup timing quantization while keeping CPU usage negligible on longer `runsc` invocations.
3. **Always `--release` via `cargo xtask bench`:** Enforced in `crates/xtask` (PR #31) so every scoreboard measurement runs optimised code by default.

## Not Measured Here

- **`rvisor` column (`rvisor-warden`):** `rvisor-warden` (Package R8) is not yet landed; once ready, run `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` to populate the third column in the same invocation alongside `native` and `runsc`.
- **`runsc` snapshot / restore:** Rootless `runsc do` does not expose `checkpoint`/`restore`; measuring `runsc` checkpoint/restore requires a full OCI bundle lifecycle and image store (tracked for M4 once rvisor snapshot/restore lands).
- **KVM platform (`runsc --platform=kvm`):** This WSL2 host exposes `/dev/kvm` only via nested virtualisation, which yields unrealistic KVM exit timings.
- **Live control-plane join (`membership_commit`, `scheduler_push`) and live M5 spot drain:** Measured here against an in-process mock / `NullWorkerState`; live N1+N2+N3+N4 join and M5 C6 drain will be recorded once those daemons are wired end-to-end.
- **Native arm64 timings:** This machine is x86-64; native arm64 runtime and `runsc` numbers must be measured directly on an arm64 Linux host.

## Raw Output (Commit `8e3ddfe7241bd8a8151b18e9422b635e19bd4a16`)

```text
=== RUNTIME RUN 1 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: static-elf-probe (noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.36 ms (min=0.35, max=0.41) | 34.96 ms (min=32.93, max=37.02) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Syscall (`getpid`) | 85.33 ns/call | 2315.73 ns/call | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Page fault (4 KiB anon) | 1.20 us/4KiB | 2.12 us/4KiB | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Memory per sandbox (host PSS) | 724.00 KiB (procs=1, anon=56 KiB, rss=732 KiB, guest_rss=728 KiB) | 50890.00 KiB (procs=8, anon=13352 KiB, rss=69692 KiB, guest_rss=2824 KiB) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |

=== RUNTIME RUN 2 ===
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.38 ms (min=0.35, max=0.70) | 34.02 ms (min=33.83, max=36.19) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Syscall (`getpid`) | 83.98 ns/call | 2372.23 ns/call | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Page fault (4 KiB anon) | 1.22 us/4KiB | 2.14 us/4KiB | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Memory per sandbox (host PSS) | 724.00 KiB (procs=1, anon=56 KiB, rss=732 KiB, guest_rss=728 KiB) | 45775.00 KiB (procs=8, anon=13264 KiB, rss=68820 KiB, guest_rss=908 KiB) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |

=== RUNTIME RUN 3 ===
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.38 ms (min=0.35, max=0.68) | 35.53 ms (min=34.02, max=36.49) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Syscall (`getpid`) | 85.40 ns/call | 2283.07 ns/call | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Page fault (4 KiB anon) | 1.19 us/4KiB | 2.05 us/4KiB | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Memory per sandbox (host PSS) | 728.00 KiB (procs=1, anon=60 KiB, rss=736 KiB, guest_rss=732 KiB) | 47877.00 KiB (procs=8, anon=13364 KiB, rss=69528 KiB, guest_rss=2004 KiB) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |

=== JOIN LIVE RUN 1 ===
shell_to_first_accept : 0.98 ms (start_and_host_probe=0.73 ms, join_rpc_round_trip=0.04 ms, first_spawn_accept=0.21 ms)
=== JOIN LIVE RUN 2 ===
shell_to_first_accept : 1.04 ms (start_and_host_probe=0.76 ms, join_rpc_round_trip=0.04 ms, first_spawn_accept=0.23 ms)
=== JOIN LIVE RUN 3 ===
shell_to_first_accept : 1.01 ms (start_and_host_probe=0.73 ms, join_rpc_round_trip=0.04 ms, first_spawn_accept=0.23 ms)

=== DRAIN SIM RUN 1..3 (identical across all 3 runs) ===
total_jobs: 100 | unaccounted_jobs: 0 (PASS) | graceful_moves: 34 | graceful_stops: 33 | graceful_terminates: 33 | hard_kills: 0
drain_p50_ms: 0.000 ms | drain_p95_ms: 0.001 ms | drain_p99_ms: 0.002 ms | drain_max_ms: 0.004 ms | total_drain_ms: 0.036 ms
```
