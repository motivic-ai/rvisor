# `rvisor-bench` Benchmarks & Scoreboard Baselines

This document records reproducible optimised (`--release`) baseline measurements for the scoreboards in `crates/rvisor-bench/` (`runtime`, `join --live`, and `drain --sim`). Every command below runs from a clean checkout via `cargo xtask bench ...`, which builds `rvisor-bench` with `--release`.

## Environment & Metadata

- **Freestanding runtime + `runsc` `unshare -Urm` checkpoint/restore commit (current):** `35910e6f881c380e8f0193264d979949a39c3be3` (`storage-bench-snapshot-row`, Issue #140)
- **Prior freestanding runtime scoreboard commit:** `8819dc8120e3e7a4db93940c3b43284490d7ce90` (`devex-bench-freestanding-probe`, Issue #200)
- **Prior glibc runtime + `join --live` + `drain --sim` commit:** `1b90afcce5d86dd623c273596eac4ff26148e569` (`devex-bench-scoreboards`)
- **Toolchain & profile:** `rustc 1.100.0` (pinned in `rust-toolchain.toml`), `cargo xtask bench` (`--release` profile); freestanding zero-libc static ELF64 probe (`~9.8 KiB`) compiled on the fly with `gcc 13.3.0` (`-O2 -ffreestanding -static -nostdlib -no-pie -fno-stack-protector -fno-builtin`); prior `1b90afc` runtime runs used glibc 2.39 `-O2 -static`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78.5 GiB RAM, Ubuntu 24.04 under WSL2 (WSL 3.0.5), shared host
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet` for startup/syscall/fault/memory; unprivileged `unshare -Urm` OCI `create`/`start`/`checkpoint`/`restore --background=true --detach` for snapshot/restore)

## Summary Tables

### 1. Three-Column Runtime Scoreboard — Freestanding Probe + `runsc` OCI Checkpoint/Restore (`35910e6`, 3 Back-to-Back Runs, Issue #140)

Command:

```bash
for i in 1 2 3; do
  echo "=== RUNTIME RUN $i ==="
  cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
done
```

Same freestanding zero-libc static x86-64 ELF probe binary (`noop`, `getpid` loop, anonymous `mmap` + 1024-page touch, `hold` idle footprint, and `snapshot 1024` dirtying 4 MiB = 1,024 guaranteed non-zero pages before checkpoint/restore) executed under `native` and `runsc` in the same invocation on the same shared host (note: Run 3 experienced a shared-host background compile contention spike on `runsc` checkpoint; full 3-run spread reported):

| Metric | `native` (host Linux 6.18.58) — 3-run range | `runsc` (`release-20261123.2`, `--platform=systrap`) — 3-run range | `rvisor` |
|---|---|---|---|
| Start-up (p50) | `0.21–0.32 ms` (median `0.24 ms`) | `34.32–54.19 ms` (median `37.66 ms`) | *(not supplied in this run; pass `--warden-bin target/release/rvisor-warden` once #217 + `--snapshot-roundtrip` land)* |
| Syscall (`getpid`, 200k iters) | `82.91–102.26 ns/call` (median `83.79 ns/call`) | `2,321.62–2,632.18 ns/call` (median `2,380.66 ns/call`) | *(not supplied)* |
| Page fault (4 KiB anon, 1024 pages) | `1.20–1.59 us/4KiB` (median `1.21 us/4KiB`) | `2.22–2.33 us/4KiB` (median `2.25 us/4KiB`, `mmap+fault=2.37–2.47`) | *(not supplied)* |
| Memory per sandbox (host PSS, full proc tree) | `20.00–24.00 KiB` (median `24.00 KiB`) | `30,876–48,129 KiB` (median `44,770 KiB`, `8 procs`) | *(not supplied)* |
| Snapshot (`1024` dirty pages = 4 MiB) | *(no meaning for native host process)* | **`14.13–592.64 ms` (median `15.99 ms`**, `ckpt=4,158 KiB`, unprivileged `unshare -Urm`) | *(not supplied; wired to `--snapshot-roundtrip` CLI)* |
| Restore (`--background=true`) | *(no meaning for native host process)* | **`36.54–49.99 ms` (median `45.61 ms`**, `background=true`, unprivileged `unshare -Urm`) | *(not supplied; wired to `--snapshot-roundtrip` CLI)* |

### 1a. Prior Freestanding 6-Syscall Static ELF Baseline (`8819dc8`, 3 Back-to-Back Runs, Issue #200)

Command:

```bash
for i in 1 2 3; do
  echo "=== RUNTIME RUN $i ==="
  cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
done
```

Same `~9.8 KiB` freestanding zero-libc static x86-64 ELF probe binary (`noop`, `getpid` loop after 500-iter warmup, anonymous `mmap` + `volatile` 4 KiB page touch reporting both touch-only and `mmap+fault`, `hold` idle footprint) executed under `native` and `runsc` in the same invocation on the same host (uses only Gate-G1 syscalls so the exact same probe pattern runs under `rvisor-warden --run` on Linux `aarch64` CI and x86-64 once #172 / PR #187 lands):

| Metric | `native` (host Linux 6.18.58) — 3-run range | `runsc` (`release-20261123.2`, `--platform=systrap`) — 3-run range | `rvisor` |
|---|---|---|---|
| Start-up (p50) | `0.20–0.21 ms` (median `0.20 ms`) | `31.68–32.15 ms` (median `31.86 ms`, ~159× native) | *(empty on x86-64: pending x86-64 `rvisor-warden` #172 / PR #187; live on `aarch64` CI)* |
| Syscall (`getpid`, 200k iters) | `76.90–81.89 ns/call` (median `77.49 ns/call`) | `2,124.35–2,154.02 ns/call` (median `2,142.49 ns/call`, ~27.6× native) | *(empty on x86-64: pending #172)* |
| Page fault (4 KiB anon, 1024 pages) | `1.07–1.22 us/4KiB` (median `1.17 us/4KiB`, `mmap+fault=1.07–1.22`) | `2.04–2.14 us/4KiB` (median `2.09 us/4KiB`, `mmap+fault=2.17–2.26`) | *(empty on x86-64: pending #172)* |
| Memory per sandbox (host PSS, full proc tree) | `20.00 KiB` (all 3 runs; `1 proc`, `anon=12 KiB`, `rss=20 KiB`, `guest_rss=16 KiB`) | `44,454–49,922 KiB` (~43.4–48.8 MiB, median `48,790 KiB`, `8 procs`, `anon=12,816–13,696 KiB`, `rss=66,672–68,024 KiB`, `guest_rss=444–1,248 KiB`) | *(empty on x86-64: pending #172)* |
| Snapshot | *(no meaning for native host process)* | *(unavailable under rootless `runsc do`; requires full OCI bundle + checkpoint/restore)* | *(empty: pending warden snapshot CLI)* |
| Restore | *(no meaning for native host process)* | *(unavailable under rootless `runsc do`; requires full OCI bundle + checkpoint/restore)* | *(empty: pending warden restore CLI)* |

### 1b. Live Arm64 `rvisor-warden` Runtime Scoreboard (`0ce646b`, Single CI Run on `ubuntu-24.04-arm`)

Measured directly on a separate arm64 Linux host (GitHub Actions `ubuntu-24.04-arm`, `linux/aarch64`, 4 CPUs, CI run `46275996415`, commit `0ce646b`, `rustc 1.100.0`, `--release`, `rvisor-warden` `PtracePlatform`). **Never mixed with the x86-64 table above** (different machine/arch, and `runsc` is not installed on the runner):

Command:

```bash
cargo build --release --bin rvisor-warden
cargo xtask bench runtime \
  --startup-iters 3 \
  --syscall-iters 2000 \
  --pagefault-pages 64 \
  --warden-bin target/release/rvisor-warden
```

| Metric | `native` (`ubuntu-24.04-arm`, 4 CPUs) | `runsc` | `rvisor` (`rvisor-warden --run`, arm64 `PtracePlatform`) |
|---|---|---|---|
| Start-up (p50) | `0.31 ms` (`min=0.31, max=0.33`) | *(empty: `runsc` not found in PATH)* | **`3.64 ms`** (`min=3.59, max=3.92`) |
| Syscall (`getpid`, 2,000 iters) | `195.01 ns/call` | *(empty: `runsc` not found in PATH)* | `50,529.84 ns/call` (ptrace baseline; arm64 `SeccompTrapPlatform` tracked in PR #77) |
| Page fault (64 × 4 KiB anon) | `1.21 us/4KiB` (`mmap+fault=1.28`) | *(empty: `runsc` not found in PATH)* | `100.29 us/4KiB` (`mmap+fault=101.90`) |
| Memory per sandbox (host PSS) | `20.00 KiB` (`1 proc`, `anon=16 KiB`, `guest_rss=16 KiB`) | *(empty: `runsc` not found in PATH)* | **`3,465.00 KiB`** (~3.38 MiB; `2 procs`, `anon=1,608 KiB`, `rss=4,812 KiB`) |
| Snapshot | *(no meaning for native host process)* | *(empty: `runsc` not found in PATH)* | *(warden snapshot CLI not wired in `--run` mode)* |
| Restore | *(no meaning for native host process)* | *(empty: `runsc` not found in PATH)* | *(warden restore CLI not wired in `--run` mode)* |

### 1b-2. Arm64 `rvisor-warden` on `SeccompTrapPlatform` vs `PtracePlatform` (`3359e01`, 5 Alternating Runs, Docker VM)

Both backends from the same `rvisor-warden` release binary, selected per invocation with `RVISOR_PLATFORM`, alternated back to back in one container session at commit `3359e01` (`rustc 1.100.0`, `--release`, probe built by `cc` Debian `12.2.0`). Machine: Apple M3 Pro host, Linux arm64 in Docker Desktop (`Linux 6.12.54-linuxkit aarch64`, 11 vCPUs, 7.7 GiB RAM, 4 KiB pages, `transparent_hugepage=always`, Docker default seccomp so `Seccomp_filters: 1`, no `runsc`). The VM is shared with other agents' builds; no other containers of ours ran during the measurement. **Never mixed with the tables above** (different machine).

Command (inside `rvisor-dev:arm64`, `CARGO_TARGET_DIR=target/linux-arm64`):

```bash
cargo build --release --bin rvisor-warden
for i in 1 2 3 4 5; do
  for p in systrap ptrace; do
    echo "=== RUN $i RVISOR_PLATFORM=$p ==="
    RVISOR_PLATFORM=$p cargo xtask bench runtime --startup-iters 5 --syscall-iters 20000 \
      --pagefault-pages 256 --warden-bin target/linux-arm64/release/rvisor-warden
  done
done
```

| Metric | `native` (all 10 runs) | `runsc` | `rvisor` `SeccompTrapPlatform` (5 runs) | `rvisor` `PtracePlatform` (5 runs) |
|---|---|---|---|---|
| Start-up (p50 per run) | `0.15–0.20 ms` | *(empty: `runsc` not installed in the VM)* | `8.01–8.95 ms` (median `8.12 ms`) | `8.03–11.78 ms` (median `9.10 ms`) |
| Syscall (`getpid`, 20,000 iters) | `193.22–217.85 ns/call` | *(empty)* | **`1,252.48–1,363.78 ns/call` (median `1,287.37`)** | `108,014.91–113,442.32 ns/call` (median `111,010.13`) |
| Page fault (256 × 4 KiB anon, touch) | `0.96–2.03 us/4KiB` | *(empty)* | **`8.03–17.81 us/4KiB` (median `8.89`)** | `152.14–164.51 us/4KiB` (median `155.86`) |
| Memory per sandbox (host PSS) | `12–16 KiB` | *(empty)* | `4,124–4,126 KiB` (`procs=2`) | `4,097–4,100 KiB` (`procs=2`) |
| Snapshot / Restore | *(no meaning)* | *(empty)* | *(empty: `rvisor-warden` has no `--snapshot-roundtrip` CLI)* | *(empty: same)* |

Decided from it: `SeccompTrapPlatform` is the arm64 `rvisor-warden` default (`RVISOR_PLATFORM` unset or `auto`). The syscall gap (`~86x` at the medians) and page-fault gap (`~17.5x`) are far wider than either spread. Start-up and memory ranges overlap or differ by under 1%, so nothing is decided on those rows.

### 1c. Historical Baseline — Prior glibc Static Probe (`1b90afc`)

Earlier 3-run baseline using the glibc 2.39 `-O2 -static` probe (~750 KiB binary, prior to Issue #200):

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
4. **Freestanding zero-libc multi-arch probe (Issue #200):** Switching `rvisor-bench runtime` from a `~750 KiB` glibc static probe to a `~9.8 KiB` freestanding zero-libc static ELF (`x86_64` + `aarch64`) using only Gate-G1 syscalls removed glibc CRT startup noise (dropping native start-up from `0.38 ms` -> `0.20 ms`, native PSS from `724 KiB` -> `20 KiB`, and `runsc` start-up from `34.44 ms` -> `31.86 ms`), enabled direct execution on Gate-G1 `rvisor-warden --run` (verified live on `Linux (arm64)` CI), and separated touch-only `page_fault_us` from `mmap+fault` in line with PR #195.
5. **Unprivileged `runsc` OCI checkpoint/restore via `unshare -Urm` (Issue #140):** `runsc release-20261123.2` explicitly rejects `--rootless` on `create`/`restore` (`Rootless mode not supported with "create"`), and `unshare -Ur` alone fails mount setup. Running standard OCI `runsc --platform=systrap --ignore-cgroups --network=none create/start/checkpoint/restore` inside a single unprivileged `unshare -Urm` user+mount namespace with file-redirected stdio (so daemonized sentry/gofer processes do not hold open parent pipe descriptors) and an `EXIT` trap (`runsc delete -force`) measures real `runsc` checkpoint (`15.99 ms` median for 1,024 guaranteed non-zero dirty pages = `4,158 KiB` checkpoint) and lazy background restore (`45.61 ms` median) with zero root privileges or host configuration changes.

6. **Arm64 `rvisor-warden` default backend:** `SeccompTrapPlatform` over `PtracePlatform`, from table 1b-2 (`1,287 ns` vs `111,010 ns` median `getpid`, `8.9 us` vs `155.9 us` median 4 KiB fault, 5 alternating runs each on one machine).

## Not Measured Here

- **x86-64 `rvisor` column (`rvisor-warden`):** `rvisor-warden` on `main` awaits PR #217 (x86-64 `--run` support) and `--snapshot-roundtrip` CLI wiring; once both land, run `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` to populate all six rows of the `rvisor` column in the same invocation alongside `native` and `runsc`.
- **KVM platform (`runsc --platform=kvm`):** This WSL2 host exposes `/dev/kvm` only via nested virtualisation, which yields unrealistic KVM exit timings.
- **Live control-plane join (`membership_commit`, `scheduler_push`) and live M5 spot drain:** Measured here against an in-process mock / `NullWorkerState`; live N1+N2+N3+N4 join and M5 C6 drain will be recorded once those daemons are wired end-to-end.
- **Native arm64 timings on this host:** This machine is x86-64; native arm64 runtime + live `rvisor-warden` numbers run directly on GitHub Actions `ubuntu-24.04-arm` CI.

## Verbatim Raw Output — Freestanding Runtime + `runsc` OCI Checkpoint/Restore (Commit `35910e6f881c380e8f0193264d979949a39c3be3`)

```text
=== RUNTIME RUN 1 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.21 ms (min=0.20, max=0.24) | 37.66 ms (min=35.39, max=42.14) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 82.91 ns/call | 2380.66 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.20 us/4KiB (mmap+fault=1.21 us/4KiB) | 2.25 us/4KiB (mmap+fault=2.42 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 30876.00 KiB (procs=8, anon=12976 KiB, rss=66388 KiB, guest_rss=432 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | 15.99 ms (min=15.67, max=32.51, pages=1024, ckpt=4158 KiB, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | 45.61 ms (min=33.57, max=57.57, background=true, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |

=== RUNTIME RUN 2 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.32 ms (min=0.23, max=0.35) | 54.19 ms (min=39.15, max=86.25) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 102.26 ns/call | 2632.18 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.59 us/4KiB (mmap+fault=1.59 us/4KiB) | 2.22 us/4KiB (mmap+fault=2.37 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 48129.00 KiB (procs=8, anon=12928 KiB, rss=66352 KiB, guest_rss=1432 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | 14.13 ms (min=12.72, max=16.01, pages=1024, ckpt=4158 KiB, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | 36.54 ms (min=32.76, max=49.81, background=true, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |

=== RUNTIME RUN 3 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.24 ms (min=0.21, max=0.27) | 34.32 ms (min=32.34, max=35.39) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 83.79 ns/call | 2321.62 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.21 us/4KiB (mmap+fault=1.22 us/4KiB) | 2.33 us/4KiB (mmap+fault=2.47 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 44770.00 KiB (procs=8, anon=13420 KiB, rss=67016 KiB, guest_rss=992 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | 592.64 ms (min=13.35, max=908.26, pages=1024, ckpt=4158 KiB, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | 49.99 ms (min=33.01, max=58.69, background=true, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
```

## Verbatim Raw Output — Prior Freestanding Runtime Scoreboard (Commit `8819dc8120e3e7a4db93940c3b43284490d7ce90`)

```text
=== RUNTIME RUN 1 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.20 ms (min=0.20, max=0.25) | 32.15 ms (min=31.19, max=48.57) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 81.89 ns/call | 2124.35 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.22 us/4KiB (mmap+fault=1.22 us/4KiB) | 2.04 us/4KiB (mmap+fault=2.17 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 49922.00 KiB (procs=8, anon=13696 KiB, rss=68024 KiB, guest_rss=904 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |

=== RUNTIME RUN 2 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.20 ms (min=0.19, max=0.21) | 31.68 ms (min=30.77, max=33.15) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 77.49 ns/call | 2142.49 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.07 us/4KiB (mmap+fault=1.07 us/4KiB) | 2.14 us/4KiB (mmap+fault=2.26 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 44454.00 KiB (procs=8, anon=12816 KiB, rss=66672 KiB, guest_rss=1248 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |

=== RUNTIME RUN 3 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.21 ms (min=0.20, max=0.24) | 31.86 ms (min=29.81, max=32.15) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 76.90 ns/call | 2154.02 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.17 us/4KiB (mmap+fault=1.18 us/4KiB) | 2.09 us/4KiB (mmap+fault=2.21 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 48790.00 KiB (procs=8, anon=13104 KiB, rss=66720 KiB, guest_rss=444 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
```

## Verbatim Raw Output — Live Arm64 `rvisor-warden` Runtime Scoreboard (Commit `0ce646b`, CI Run `46275996415`)

```text
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=3 | syscall_iters=2000 | pagefault_pages=64

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.31 ms (min=0.31, max=0.33) | (runsc not found in PATH) | 3.64 ms (min=3.59, max=3.92) |
| Syscall (`getpid`) | 195.01 ns/call | (runsc not found in PATH) | 50529.84 ns/call |
| Page fault (4 KiB anon) | 1.21 us/4KiB (mmap+fault=1.28 us/4KiB) | (runsc not found in PATH) | 100.29 us/4KiB (mmap+fault=101.90 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=16 KiB, rss=20 KiB, guest_rss=16 KiB) | (runsc not found in PATH) | 3465.00 KiB (procs=2, anon=1608 KiB, rss=4812 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI not wired in --run mode) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden restore CLI not wired in --run mode) |
```

## Verbatim Raw Output — Arm64 `rvisor-warden` `SeccompTrapPlatform` vs `PtracePlatform` (Commit `3359e01`, Docker VM)

Cargo build lines and workspace-manifest warnings removed; every scoreboard table is verbatim.

```text
=== RUN 1 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.19 ms (min=0.16, max=0.23) | (runsc not found in PATH) | 8.95 ms (min=7.89, max=10.04) |
| Syscall (`getpid`) | 201.71 ns/call | (runsc not found in PATH) | 1268.89 ns/call |
| Page fault (4 KiB anon) | 1.13 us/4KiB (mmap+fault=1.14 us/4KiB) | (runsc not found in PATH) | 8.03 us/4KiB (mmap+fault=8.05 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4126.00 KiB (procs=2, anon=1616 KiB, rss=5152 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

=== RUN 1 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.20 ms (min=0.17, max=0.27) | (runsc not found in PATH) | 8.97 ms (min=7.94, max=10.11) |
| Syscall (`getpid`) | 196.85 ns/call | (runsc not found in PATH) | 108014.91 ns/call |
| Page fault (4 KiB anon) | 1.01 us/4KiB (mmap+fault=1.02 us/4KiB) | (runsc not found in PATH) | 152.14 us/4KiB (mmap+fault=153.09 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4100.00 KiB (procs=2, anon=1620 KiB, rss=5124 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

=== RUN 2 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.17 ms (min=0.17, max=1.09) | (runsc not found in PATH) | 8.12 ms (min=7.98, max=9.91) |
| Syscall (`getpid`) | 193.95 ns/call | (runsc not found in PATH) | 1287.37 ns/call |
| Page fault (4 KiB anon) | 0.97 us/4KiB (mmap+fault=0.98 us/4KiB) | (runsc not found in PATH) | 8.61 us/4KiB (mmap+fault=8.63 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4124.00 KiB (procs=2, anon=1616 KiB, rss=5152 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

=== RUN 2 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.18 ms (min=0.15, max=0.18) | (runsc not found in PATH) | 11.78 ms (min=9.97, max=13.05) |
| Syscall (`getpid`) | 193.79 ns/call | (runsc not found in PATH) | 108799.47 ns/call |
| Page fault (4 KiB anon) | 1.28 us/4KiB (mmap+fault=1.29 us/4KiB) | (runsc not found in PATH) | 155.54 us/4KiB (mmap+fault=156.41 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4097.00 KiB (procs=2, anon=1616 KiB, rss=5120 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

=== RUN 3 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.16 ms (min=0.15, max=0.29) | (runsc not found in PATH) | 8.82 ms (min=8.04, max=10.13) |
| Syscall (`getpid`) | 217.85 ns/call | (runsc not found in PATH) | 1363.78 ns/call |
| Page fault (4 KiB anon) | 1.17 us/4KiB (mmap+fault=1.18 us/4KiB) | (runsc not found in PATH) | 9.71 us/4KiB (mmap+fault=9.74 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4124.00 KiB (procs=2, anon=1616 KiB, rss=5152 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

=== RUN 3 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.19 ms (min=0.15, max=1.25) | (runsc not found in PATH) | 8.03 ms (min=7.83, max=9.00) |
| Syscall (`getpid`) | 193.22 ns/call | (runsc not found in PATH) | 113442.32 ns/call |
| Page fault (4 KiB anon) | 2.03 us/4KiB (mmap+fault=2.04 us/4KiB) | (runsc not found in PATH) | 164.51 us/4KiB (mmap+fault=165.39 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4100.00 KiB (procs=2, anon=1620 KiB, rss=5124 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

=== RUN 4 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.18 ms (min=0.16, max=0.22) | (runsc not found in PATH) | 8.01 ms (min=7.85, max=9.17) |
| Syscall (`getpid`) | 204.89 ns/call | (runsc not found in PATH) | 1290.38 ns/call |
| Page fault (4 KiB anon) | 1.29 us/4KiB (mmap+fault=1.30 us/4KiB) | (runsc not found in PATH) | 17.81 us/4KiB (mmap+fault=17.83 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4126.00 KiB (procs=2, anon=1616 KiB, rss=5152 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

=== RUN 4 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.18 ms (min=0.15, max=0.20) | (runsc not found in PATH) | 9.10 ms (min=7.83, max=10.03) |
| Syscall (`getpid`) | 194.67 ns/call | (runsc not found in PATH) | 111010.13 ns/call |
| Page fault (4 KiB anon) | 0.96 us/4KiB (mmap+fault=0.96 us/4KiB) | (runsc not found in PATH) | 155.86 us/4KiB (mmap+fault=156.72 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4100.00 KiB (procs=2, anon=1620 KiB, rss=5124 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

=== RUN 5 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.16 ms (min=0.15, max=0.17) | (runsc not found in PATH) | 8.11 ms (min=6.81, max=9.03) |
| Syscall (`getpid`) | 193.27 ns/call | (runsc not found in PATH) | 1252.48 ns/call |
| Page fault (4 KiB anon) | 1.08 us/4KiB (mmap+fault=1.09 us/4KiB) | (runsc not found in PATH) | 8.89 us/4KiB (mmap+fault=8.97 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4124.00 KiB (procs=2, anon=1616 KiB, rss=5152 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

=== RUN 5 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.14, max=0.18) | (runsc not found in PATH) | 9.10 ms (min=8.97, max=10.81) |
| Syscall (`getpid`) | 193.53 ns/call | (runsc not found in PATH) | 111425.84 ns/call |
| Page fault (4 KiB anon) | 1.13 us/4KiB (mmap+fault=1.14 us/4KiB) | (runsc not found in PATH) | 163.06 us/4KiB (mmap+fault=163.98 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4100.00 KiB (procs=2, anon=1620 KiB, rss=5124 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI unavailable (exited with exit status: 2: rvisor-warden: unexpected argument `--snapshot-roundtrip`)) |

```

## Verbatim Raw Output — Historical Baseline (Commit `1b90afcce5d86dd623c273596eac4ff26148e569`)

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
