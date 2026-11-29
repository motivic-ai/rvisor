# `rvisor-bench` Benchmarks & Scoreboard Baselines

This document records reproducible optimised (`--release`) baseline measurements for the scoreboards in `crates/rvisor-bench/` (`runtime`, `join --live`, and `drain --sim`). Every command below runs from a clean checkout via `cargo xtask bench ...`, which builds `rvisor-bench` with `--release`.

## Environment & Metadata

- **First x86-64 `rvisor` column, platform matrix (current):** `f5133cf` (`devex-bench-platform-matrix`, PR #251, on `main` `61f006a` with #217 and #236)
- **Freestanding runtime + `runsc` `unshare -Urm` checkpoint/restore commit:** `35910e6f881c380e8f0193264d979949a39c3be3` (`storage-bench-snapshot-row`, Issue #140)
- **Prior freestanding runtime scoreboard commit:** `8819dc8120e3e7a4db93940c3b43284490d7ce90` (`devex-bench-freestanding-probe`, Issue #200)
- **Prior glibc runtime + `join --live` + `drain --sim` commit:** `1b90afcce5d86dd623c273596eac4ff26148e569` (`devex-bench-scoreboards`)
- **Toolchain & profile:** `rustc 1.100.0` (pinned in `rust-toolchain.toml`), `cargo xtask bench` (`--release` profile); freestanding zero-libc static ELF64 probe (`~9.8 KiB`) compiled on the fly with `gcc 13.3.0` (`-O2 -ffreestanding -static -nostdlib -no-pie -fno-stack-protector -fno-builtin`); prior `1b90afc` runtime runs used glibc 2.39 `-O2 -static`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78.5 GiB RAM, Ubuntu 24.04 under WSL2 (WSL 3.0.5), shared host
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet` for startup/syscall/fault/memory; unprivileged `unshare -Urm` OCI `create`/`start`/`checkpoint`/`restore --background=true --detach` for snapshot/restore)

## Summary Tables

### 0. First x86-64 `rvisor` Column, One Column per Warden Platform (`f5133cf`, 3 Back-to-Back Runs)

Command (same machine and toolchain as below; load average 30-33 on 32 threads from other agents' builds at the start of each run, so read spreads, not single values):

```bash
cargo build --release --bin rvisor-warden
for i in 1 2 3; do
  cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 \
    --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace
done
```

3-run ranges (`/dev/kvm` here is nested virtualisation under WSL2, so the `kvm` column is not representative of bare-metal KVM):

| Metric | `native` | `runsc` `release-20261123.2` systrap | `rvisor` systrap | `rvisor` kvm (nested) | `rvisor` ptrace |
|---|---|---|---|---|---|
| Start-up (p50) | `0.34–0.36 ms` | `59.15–106.31 ms` | `4.84–6.09 ms` | `47.49–72.35 ms` | `4.40–6.81 ms` |
| Syscall (`getpid`) | `95–114 ns` | `3,573–11,823 ns` | `1,942–2,414 ns` | `9,672–13,646 ns` | `14,999–22,844 ns` |
| Page fault (4 KiB anon) | `1.19–1.72 us` | `2.51–3.25 us` | `14.83–248.15 us` | `23.80–40.91 us` | `43.83–136.78 us` |
| Host PSS | `20–24 KiB` | `25,342–50,705 KiB` | `4,514–4,716 KiB` | `4,444–4,565 KiB` | `4,396–4,566 KiB` |
| Snapshot (4 MiB dirty) | n/a | `15.07–29.14 ms` | `23.69–47.75 ms` (stw `8.0–12.6 ms`) | `10.95–28.18 ms` (stw `0.29–0.56 ms`) | `59.19–105.16 ms` (stw `38–93 ms`) |
| Restore | n/a | `42.99–54.45 ms` (background) | `2.62–4.88 ms` (lazy) | `2.72–3.79 ms` (lazy) | `1.88–2.55 ms` (lazy) |

What the spreads settle (gap wider than spread, all three runs):

- `rvisor` start-up (systrap or ptrace) is roughly 9–24x faster than `runsc`, host PSS 5–11x lower, and lazy restore roughly 9–29x faster than `runsc`'s background restore. The direction is settled; the magnitude is not, on this loaded host.
- On x86-64, systrap is the fastest warden platform for syscalls (`1.9–2.4 us` vs `9.7–13.6 us` nested KVM and `15–23 us` ptrace), which supports the warden's `auto` -> SeccompTrap default on this host. Not settled for bare-metal KVM (not available, issue 229).
- Page faults under `rvisor` are 5–80x slower than under `runsc` on every platform: the clearest gap in the table, reported to the kernel and platform swaths.

Not settled: snapshot (`runsc` and `rvisor` ranges overlap), `getpid` against `runsc` (no overlap, but `runsc`'s own spread is 3x). The quiet-machine rerun is §0a.

### 0a. Quiet Rented x86-64 Machine, Same Command (`07a05b5`, 3 Runs, Issue 272)

Run by the orchestrator, unattended, on one rented x86-64 VM: 8 vCPUs (Intel Xeon Platinum 8488C, 4 cores x 2 threads), 32 GiB, network block storage, Ubuntu 24.04, Linux 7.0, nothing else running, unprivileged user, `rustc 1.100.0`, `runsc release-20261123.2` (gVisor package repository), no `/dev/kvm` (so the `kvm` column is empty: `platform operation unsupported`). Command as in §0 with `--rvisor-platforms systrap,ptrace,kvm`, at commit `07a05b55bfd58bc1c59b4a1c85ac2e797cde5bb4`.

| Metric | `native` | `runsc` systrap | `rvisor` systrap | `rvisor` ptrace |
|---|---|---|---|---|
| Start-up (p50) | `0.09 ms` | `18.77–27.29 ms` | `2.60–2.64 ms` | `2.46–2.48 ms` |
| Syscall (`getpid`) | `85–86 ns` | `3,378–3,502 ns` | `1,744–1,808 ns` | `10,787–11,105 ns` |
| Page fault (4 KiB anon) | `0.96–1.24 us` | `1.49–1.65 us` | `9.97–10.42 us` | `35.97–137.22 us` |
| Host PSS | `16–24 KiB` | `47,184–47,592 KiB` | `4,797–4,882 KiB` | `4,770–4,834 KiB` |
| Snapshot (4 MiB dirty) | n/a | `10.88–52.75 ms` | `7.59–7.80 ms` (stw `1.41–1.48 ms`) | `15.12–17.66 ms` (stw `8.3–8.7 ms`) |
| Restore | n/a | `20.74–30.19 ms` (background) | `1.45–1.66 ms` (lazy) | `1.50–1.61 ms` (lazy) |

Settled on this machine (no overlap across the three runs). Most spreads are much tighter than on the shared host; `runsc` snapshot (`10.88–52.75 ms`) and ptrace page faults (`36–137 us`) stay wide, so for those two rows only the direction is settled, not the ratio:

- `rvisor` systrap against `runsc` systrap: start-up 7–10x faster, `getpid` 1.9–2.0x faster, host PSS 9.7–9.9x lower, snapshot 1.4–7x faster, lazy restore 12–21x faster.
- Page faults are 6–7x slower than `runsc` (`~10.2 us` vs `~1.55 us`), the one row where `rvisor` loses (issue 277).
- Systrap is the x86-64 default for a reason: ptrace starts 0.1–0.2 ms sooner but its syscalls are 6x and its faults 3.5–14x slower.

Not measured: KVM (no `/dev/kvm` on the rented VM; nested KVM only on the shared host, §0).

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

## Not Measured Here

- **Bare-metal KVM:** the `rvisor` kvm column in §0 is nested KVM under WSL2; the quiet rented VM in §0a has no `/dev/kvm`; bare metal is not available (issue 229).
- **KVM platform (`runsc --platform=kvm`):** This WSL2 host exposes `/dev/kvm` only via nested virtualisation, which yields unrealistic KVM exit timings.
- **Live control-plane join (`membership_commit`, `scheduler_push`) and live M5 spot drain:** Measured here against an in-process mock / `NullWorkerState`; live N1+N2+N3+N4 join and M5 C6 drain will be recorded once those daemons are wired end-to-end.
- **Native arm64 timings on this host:** This machine is x86-64; native arm64 runtime + live `rvisor-warden` numbers run directly on GitHub Actions `ubuntu-24.04-arm` CI.

## Verbatim Raw Output — Quiet Rented x86-64 Machine (Commit `07a05b5`, Issue 272)

```text
### run 1
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (8 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=ptrace) | rvisor (RVISOR_PLATFORM=kvm) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.09 ms (min=0.09, max=0.14) | 27.29 ms (min=24.06, max=52.71) | 2.64 ms (min=2.50, max=2.83) | 2.46 ms (min=2.37, max=2.49) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Syscall (`getpid`) | 86.12 ns/call | 3377.65 ns/call | 1743.92 ns/call | 10786.88 ns/call | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Page fault (4 KiB anon) | 1.24 us/4KiB (mmap+fault=1.24 us/4KiB) | 1.65 us/4KiB (mmap+fault=1.70 us/4KiB) | 10.35 us/4KiB (mmap+fault=10.37 us/4KiB) | 118.03 us/4KiB (mmap+fault=118.08 us/4KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 47250.00 KiB (procs=8, anon=11124 KiB, rss=65492 KiB, guest_rss=600 KiB) | 4882.00 KiB (procs=2, anon=1636 KiB, rss=6624 KiB) | 4834.00 KiB (procs=2, anon=1636 KiB, rss=6572 KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Snapshot | (no meaning for native host process) | 52.75 ms (min=39.78, max=208.64, pages=1024, ckpt=4159 KiB, unshare -Urm) | 7.69 ms (min=7.39, max=8.01, pages=1024, stw=1.46 ms, data=4112 KiB) | 15.12 ms (min=14.43, max=17.69, pages=1024, stw=8.54 ms, data=4112 KiB) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
| Restore | (no meaning for native host process) | 30.19 ms (min=28.34, max=34.89, background=true, unshare -Urm) | 1.66 ms (min=1.60, max=1.89, lazy) | 1.55 ms (min=1.46, max=1.64, lazy) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
### run 2
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (8 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=ptrace) | rvisor (RVISOR_PLATFORM=kvm) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.09 ms (min=0.08, max=0.14) | 19.89 ms (min=19.53, max=20.64) | 2.60 ms (min=2.50, max=2.77) | 2.48 ms (min=2.36, max=2.58) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Syscall (`getpid`) | 86.46 ns/call | 3431.36 ns/call | 1807.62 ns/call | 10977.94 ns/call | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Page fault (4 KiB anon) | 1.18 us/4KiB (mmap+fault=1.18 us/4KiB) | 1.52 us/4KiB (mmap+fault=1.56 us/4KiB) | 10.42 us/4KiB (mmap+fault=10.44 us/4KiB) | 137.22 us/4KiB (mmap+fault=137.26 us/4KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 47184.00 KiB (procs=8, anon=11504 KiB, rss=65420 KiB, guest_rss=228 KiB) | 4797.00 KiB (procs=2, anon=1636 KiB, rss=6536 KiB) | 4770.00 KiB (procs=2, anon=1636 KiB, rss=6508 KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Snapshot | (no meaning for native host process) | 11.29 ms (min=10.96, max=12.35, pages=1024, ckpt=4159 KiB, unshare -Urm) | 7.59 ms (min=7.31, max=8.05, pages=1024, stw=1.48 ms, data=4112 KiB) | 17.36 ms (min=15.17, max=17.51, pages=1024, stw=8.67 ms, data=4112 KiB) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
| Restore | (no meaning for native host process) | 20.99 ms (min=20.64, max=22.02, background=true, unshare -Urm) | 1.56 ms (min=1.54, max=1.60, lazy) | 1.50 ms (min=1.35, max=1.56, lazy) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
### run 3
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (8 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=ptrace) | rvisor (RVISOR_PLATFORM=kvm) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.09 ms (min=0.08, max=0.26) | 18.77 ms (min=18.14, max=19.81) | 2.60 ms (min=2.49, max=2.77) | 2.48 ms (min=2.26, max=2.57) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Syscall (`getpid`) | 85.39 ns/call | 3502.33 ns/call | 1796.46 ns/call | 11104.78 ns/call | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Page fault (4 KiB anon) | 0.96 us/4KiB (mmap+fault=0.96 us/4KiB) | 1.49 us/4KiB (mmap+fault=1.53 us/4KiB) | 9.97 us/4KiB (mmap+fault=9.99 us/4KiB) | 35.97 us/4KiB (mmap+fault=36.02 us/4KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=8 KiB, rss=16 KiB, guest_rss=12 KiB) | 47592.00 KiB (procs=8, anon=11464 KiB, rss=65964 KiB, guest_rss=1496 KiB) | 4866.00 KiB (procs=2, anon=1636 KiB, rss=6608 KiB) | 4786.00 KiB (procs=2, anon=1636 KiB, rss=6524 KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Snapshot | (no meaning for native host process) | 10.88 ms (min=10.68, max=11.03, pages=1024, ckpt=4159 KiB, unshare -Urm) | 7.80 ms (min=7.48, max=7.98, pages=1024, stw=1.41 ms, data=4112 KiB) | 17.66 ms (min=14.81, max=18.43, pages=1024, stw=8.28 ms, data=4112 KiB) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
| Restore | (no meaning for native host process) | 20.74 ms (min=20.70, max=21.16, background=true, unshare -Urm) | 1.45 ms (min=1.40, max=1.78, lazy) | 1.61 ms (min=1.45, max=1.74, lazy) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
```

## Verbatim Raw Output — First x86-64 `rvisor` Column, Platform Matrix (Commit `f5133cf`)

```text
### run 1 loadavg: 30.13 52.53 36.43 22/1190 464616
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.36 ms (min=0.32, max=0.46) | 106.31 ms (min=52.35, max=1510.59) | 4.84 ms (min=4.05, max=5.28) | 56.12 ms (min=43.87, max=71.32) | 6.81 ms (min=5.28, max=11.86) |
| Syscall (`getpid`) | 114.27 ns/call | 11823.06 ns/call | 1941.91 ns/call | 13428.09 ns/call | 22722.93 ns/call |
| Page fault (4 KiB anon) | 1.72 us/4KiB (mmap+fault=1.73 us/4KiB) | 2.90 us/4KiB (mmap+fault=3.09 us/4KiB) | 24.16 us/4KiB (mmap+fault=24.17 us/4KiB) | 40.91 us/4KiB (mmap+fault=40.95 us/4KiB) | 108.25 us/4KiB (mmap+fault=108.29 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 25513.00 KiB (procs=8, anon=13256 KiB, rss=67004 KiB, guest_rss=108 KiB) | 4716.00 KiB (procs=2, anon=1640 KiB, rss=6512 KiB) | 4444.00 KiB (procs=1, anon=1688 KiB, rss=6244 KiB) | 4566.00 KiB (procs=2, anon=1636 KiB, rss=6328 KiB) |
| Snapshot | (no meaning for native host process) | 17.19 ms (min=17.13, max=19.21, pages=1024, ckpt=4158 KiB, unshare -Urm) | 34.98 ms (min=30.61, max=37.32, pages=1024, stw=8.03 ms, data=4116 KiB) | 28.18 ms (min=19.38, max=30.20, pages=1024, stw=0.56 ms, data=4116 KiB) | 59.26 ms (min=44.44, max=89.17, pages=1024, stw=38.10 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 48.03 ms (min=46.90, max=52.61, background=true, unshare -Urm) | 3.26 ms (min=2.46, max=3.38, lazy) | 3.79 ms (min=3.77, max=5.29, lazy) | 2.55 ms (min=2.34, max=2.99, lazy) |
### run 2 loadavg: 30.94 51.25 36.35 37/1340 484608
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.35 ms (min=0.27, max=0.39) | 59.15 ms (min=47.23, max=63.79) | 6.09 ms (min=5.24, max=8.34) | 47.49 ms (min=39.28, max=63.27) | 4.40 ms (min=4.18, max=4.72) |
| Syscall (`getpid`) | 95.31 ns/call | 3572.71 ns/call | 2200.86 ns/call | 9672.03 ns/call | 14998.56 ns/call |
| Page fault (4 KiB anon) | 1.19 us/4KiB (mmap+fault=1.19 us/4KiB) | 2.51 us/4KiB (mmap+fault=2.73 us/4KiB) | 14.83 us/4KiB (mmap+fault=14.84 us/4KiB) | 23.80 us/4KiB (mmap+fault=23.83 us/4KiB) | 43.83 us/4KiB (mmap+fault=43.86 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 25342.00 KiB (procs=8, anon=13276 KiB, rss=67204 KiB, guest_rss=1912 KiB) | 4715.00 KiB (procs=2, anon=1640 KiB, rss=6512 KiB) | 4565.00 KiB (procs=1, anon=1688 KiB, rss=6360 KiB) | 4396.00 KiB (procs=2, anon=1640 KiB, rss=6192 KiB) |
| Snapshot | (no meaning for native host process) | 15.07 ms (min=15.04, max=16.37, pages=1024, ckpt=4158 KiB, unshare -Urm) | 23.69 ms (min=17.46, max=30.53, pages=1024, stw=8.77 ms, data=4116 KiB) | 10.95 ms (min=10.85, max=13.88, pages=1024, stw=0.29 ms, data=4116 KiB) | 59.19 ms (min=48.14, max=96.60, pages=1024, stw=43.84 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 42.99 ms (min=42.57, max=50.19, background=true, unshare -Urm) | 2.62 ms (min=2.17, max=4.60, lazy) | 2.90 ms (min=2.85, max=13.07, lazy) | 2.53 ms (min=2.18, max=2.98, lazy) |
### run 3 loadavg: 32.94 50.98 36.42 31/1304 494076
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.34 ms (min=0.27, max=0.37) | 60.93 ms (min=54.07, max=92.58) | 5.98 ms (min=5.22, max=6.58) | 72.35 ms (min=51.27, max=115.56) | 5.13 ms (min=4.85, max=5.29) |
| Syscall (`getpid`) | 111.54 ns/call | 5652.16 ns/call | 2413.80 ns/call | 13646.11 ns/call | 22843.84 ns/call |
| Page fault (4 KiB anon) | 1.48 us/4KiB (mmap+fault=1.48 us/4KiB) | 3.25 us/4KiB (mmap+fault=3.43 us/4KiB) | 248.15 us/4KiB (mmap+fault=248.38 us/4KiB) | 33.61 us/4KiB (mmap+fault=33.63 us/4KiB) | 136.78 us/4KiB (mmap+fault=136.81 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50705.00 KiB (procs=8, anon=14408 KiB, rss=69228 KiB, guest_rss=440 KiB) | 4514.00 KiB (procs=2, anon=1640 KiB, rss=6312 KiB) | 4541.00 KiB (procs=1, anon=1688 KiB, rss=6340 KiB) | 4485.00 KiB (procs=2, anon=1640 KiB, rss=6276 KiB) |
| Snapshot | (no meaning for native host process) | 29.14 ms (min=18.65, max=39.11, pages=1024, ckpt=4158 KiB, unshare -Urm) | 47.75 ms (min=29.78, max=55.21, pages=1024, stw=12.56 ms, data=4116 KiB) | 14.06 ms (min=12.57, max=21.26, pages=1024, stw=0.38 ms, data=4116 KiB) | 105.16 ms (min=93.13, max=145.45, pages=1024, stw=92.89 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 54.45 ms (min=50.35, max=62.94, background=true, unshare -Urm) | 4.88 ms (min=2.72, max=5.17, lazy) | 2.72 ms (min=2.70, max=3.17, lazy) | 1.88 ms (min=1.76, max=2.23, lazy) |
```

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

## Runtime scoreboard with the libc-shaped `getpid` row, `SeccompTrapPlatform` patching off vs on (Commit `6edcb41`)

`Syscall (`getpid`, libc-shaped site)` runs `getpid` through `mov $39, %eax; syscall` (`syscall-libc` probe mode), the shape glibc and musl wrappers emit and the one gVisor's systrap and rvisor's `usertrap` patch. The existing `Syscall (`getpid`)` row compiles to `mov %reg,%rax; syscall` (gcc hoists the number out of the loop into a register: `%rdi` before this commit, `%rsi` at it), which neither runtime patches. Recorded by the platform-x86 swath; the decision is in `crates/rvisor-kernel-platform/BENCHMARKS.md` ("syscall-site patching (`usertrap`): off vs on").

- **Machine:** AMD Ryzen 9 9950X3D (16C/32T), Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2`, shared host, 1-minute load 19.0–19.9 during the runs
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `release`; probe built by the bench with `gcc 13.3.0 -O2`
- **runsc:** `release-20261123.2`, `--platform=systrap`
- **Command:** five interleaved pairs, patching off (`RVISOR_SYSTRAP_PATCH=0`) then on:

```sh
cargo build --release --bin rvisor-warden
RVISOR_SYSTRAP_PATCH=0 cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
```

`getpid` ns/call, median (min–max) of five runs per mode. `runsc` and native do not read the switch; their columns are the runs beside each rvisor run.

| Row | native | runsc | rvisor, patching off | rvisor, patching on |
|---|---|---|---|---|
| `getpid` (`mov %rsi,%rax; syscall`) | 86.7 (84.1–93.6) | 2,574.9 (2,478.6–2,729.8) | 1,796.9 (1,616.6–1,945.6) | 1,925.8 (1,839.0–1,998.5) |
| `getpid`, libc-shaped site | 86.8 (84.5–89.9) | 534.4 (456.6–693.3) | 1,724.2 (1,692.2–1,790.0) | **350.3 (319.2–576.7)** |

Per pair (off / on), libc-shaped row: runsc 540.9 / 528.0, 456.6 / 693.3, 508.2 / 551.4, 668.8 / 472.6, 472.3 / 572.5; rvisor 1,708.2 / 350.3, 1,741.1 / 338.1, 1,724.2 / 447.5, 1,790.0 / 576.7, 1,692.2 / 319.2.

### Verbatim raw output, all ten runs

```text
pair 1 off 13:27:26 load: 19.68 24.10 24.50
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.25 ms (min=0.24, max=0.29) | 40.62 ms (min=38.24, max=42.67) | 3.77 ms (min=3.56, max=4.11) |
| Syscall (`getpid`) | 89.70 ns/call | 2622.73 ns/call | 1829.69 ns/call |
| Syscall (`getpid`, libc-shaped site) | 87.27 ns/call | 540.85 ns/call | 1708.19 ns/call |
| Page fault (4 KiB anon) | 1.29 us/4KiB (mmap+fault=1.30 us/4KiB) | 2.29 us/4KiB (mmap+fault=2.46 us/4KiB) | 2.95 us/4KiB (mmap+fault=2.96 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 32646.00 KiB (procs=8, anon=14528 KiB, rss=68676 KiB, guest_rss=1212 KiB) | 4706.00 KiB (procs=2, anon=1672 KiB, rss=6500 KiB) |
| Snapshot | (no meaning for native host process) | 14.63 ms (min=13.21, max=17.29, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.26 ms (min=9.79, max=11.34, pages=1024, stw=0.34 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 37.24 ms (min=36.75, max=38.02, background=true, unshare -Urm) | 1.91 ms (min=1.89, max=2.12, lazy) |
```

```text
pair 1 on 13:27:29 load: 19.87 24.07 24.49
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.26 ms (min=0.23, max=0.33) | 40.79 ms (min=38.54, max=42.07) | 3.83 ms (min=3.56, max=4.24) |
| Syscall (`getpid`) | 89.00 ns/call | 2729.77 ns/call | 1903.10 ns/call |
| Syscall (`getpid`, libc-shaped site) | 86.95 ns/call | 527.96 ns/call | 350.33 ns/call |
| Page fault (4 KiB anon) | 1.37 us/4KiB (mmap+fault=1.38 us/4KiB) | 2.32 us/4KiB (mmap+fault=2.50 us/4KiB) | 2.62 us/4KiB (mmap+fault=2.64 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50398.00 KiB (procs=8, anon=14172 KiB, rss=68820 KiB, guest_rss=984 KiB) | 4748.00 KiB (procs=2, anon=1672 KiB, rss=6540 KiB) |
| Snapshot | (no meaning for native host process) | 14.26 ms (min=14.17, max=14.83, pages=1024, ckpt=4158 KiB, unshare -Urm) | 9.72 ms (min=9.57, max=10.33, pages=1024, stw=0.30 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 38.33 ms (min=36.32, max=38.89, background=true, unshare -Urm) | 1.89 ms (min=1.83, max=1.90, lazy) |
```

```text
pair 2 off 13:27:32 load: 19.87 24.07 24.49
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.24 ms (min=0.23, max=0.27) | 38.20 ms (min=36.95, max=40.46) | 3.82 ms (min=3.48, max=4.13) |
| Syscall (`getpid`) | 85.84 ns/call | 2567.37 ns/call | 1616.59 ns/call |
| Syscall (`getpid`, libc-shaped site) | 86.01 ns/call | 456.62 ns/call | 1741.08 ns/call |
| Page fault (4 KiB anon) | 1.29 us/4KiB (mmap+fault=1.30 us/4KiB) | 2.36 us/4KiB (mmap+fault=2.52 us/4KiB) | 2.52 us/4KiB (mmap+fault=2.52 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 50499.00 KiB (procs=8, anon=14388 KiB, rss=68828 KiB, guest_rss=1508 KiB) | 4643.00 KiB (procs=2, anon=1672 KiB, rss=6432 KiB) |
| Snapshot | (no meaning for native host process) | 17.67 ms (min=16.18, max=18.85, pages=1024, ckpt=4158 KiB, unshare -Urm) | 13.86 ms (min=13.17, max=14.41, pages=1024, stw=0.32 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 41.99 ms (min=40.61, max=45.96, background=true, unshare -Urm) | 3.14 ms (min=1.97, max=3.91, lazy) |
```

```text
pair 2 on 13:27:35 load: 19.40 23.90 24.43
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.24 ms (min=0.22, max=0.35) | 44.73 ms (min=39.72, max=58.20) | 3.78 ms (min=3.58, max=3.99) |
| Syscall (`getpid`) | 85.93 ns/call | 2518.61 ns/call | 1998.48 ns/call |
| Syscall (`getpid`, libc-shaped site) | 84.65 ns/call | 693.33 ns/call | 338.09 ns/call |
| Page fault (4 KiB anon) | 1.19 us/4KiB (mmap+fault=1.19 us/4KiB) | 2.49 us/4KiB (mmap+fault=2.68 us/4KiB) | 2.85 us/4KiB (mmap+fault=2.86 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50255.00 KiB (procs=8, anon=14152 KiB, rss=68560 KiB, guest_rss=200 KiB) | 4726.00 KiB (procs=2, anon=1672 KiB, rss=6520 KiB) |
| Snapshot | (no meaning for native host process) | 102.32 ms (min=68.02, max=114.96, pages=1024, ckpt=4158 KiB, unshare -Urm) | 13.98 ms (min=13.64, max=15.82, pages=1024, stw=0.36 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 80.70 ms (min=70.53, max=147.38, background=true, unshare -Urm) | 2.13 ms (min=2.05, max=2.69, lazy) |
```

```text
pair 3 off 13:27:38 load: 19.40 23.90 24.43
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.29 ms (min=0.25, max=0.34) | 45.00 ms (min=41.71, max=53.65) | 4.49 ms (min=3.96, max=4.95) |
| Syscall (`getpid`) | 89.68 ns/call | 2677.55 ns/call | 1750.65 ns/call |
| Syscall (`getpid`, libc-shaped site) | 89.88 ns/call | 508.24 ns/call | 1724.15 ns/call |
| Page fault (4 KiB anon) | 1.31 us/4KiB (mmap+fault=1.31 us/4KiB) | 2.25 us/4KiB (mmap+fault=2.46 us/4KiB) | 2.72 us/4KiB (mmap+fault=2.73 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 50418.00 KiB (procs=8, anon=14312 KiB, rss=68684 KiB, guest_rss=732 KiB) | 4700.00 KiB (procs=2, anon=1672 KiB, rss=6492 KiB) |
| Snapshot | (no meaning for native host process) | 16.95 ms (min=15.25, max=19.56, pages=1024, ckpt=4158 KiB, unshare -Urm) | 12.27 ms (min=12.16, max=12.69, pages=1024, stw=0.33 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 46.30 ms (min=46.08, max=50.20, background=true, unshare -Urm) | 4.18 ms (min=2.86, max=5.45, lazy) |
```

```text
pair 3 on 13:27:42 load: 19.53 23.85 24.41
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.29 ms (min=0.24, max=0.51) | 43.65 ms (min=41.06, max=48.06) | 3.94 ms (min=3.67, max=4.58) |
| Syscall (`getpid`) | 93.60 ns/call | 2574.63 ns/call | 1839.03 ns/call |
| Syscall (`getpid`, libc-shaped site) | 88.78 ns/call | 551.39 ns/call | 447.45 ns/call |
| Page fault (4 KiB anon) | 1.24 us/4KiB (mmap+fault=1.24 us/4KiB) | 2.36 us/4KiB (mmap+fault=2.92 us/4KiB) | 2.94 us/4KiB (mmap+fault=2.96 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50718.00 KiB (procs=8, anon=14488 KiB, rss=68788 KiB, guest_rss=420 KiB) | 4794.00 KiB (procs=2, anon=1672 KiB, rss=6588 KiB) |
| Snapshot | (no meaning for native host process) | 17.85 ms (min=15.95, max=18.01, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.64 ms (min=11.35, max=12.62, pages=1024, stw=0.34 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 39.31 ms (min=37.17, max=39.55, background=true, unshare -Urm) | 2.47 ms (min=1.97, max=3.54, lazy) |
```

```text
pair 4 off 13:27:44 load: 19.49 23.77 24.38
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.23 ms (min=0.22, max=0.25) | 43.83 ms (min=42.49, max=47.26) | 4.12 ms (min=3.56, max=4.65) |
| Syscall (`getpid`) | 84.52 ns/call | 2614.29 ns/call | 1796.91 ns/call |
| Syscall (`getpid`, libc-shaped site) | 85.31 ns/call | 668.83 ns/call | 1790.04 ns/call |
| Page fault (4 KiB anon) | 1.28 us/4KiB (mmap+fault=1.28 us/4KiB) | 3.07 us/4KiB (mmap+fault=3.29 us/4KiB) | 2.79 us/4KiB (mmap+fault=2.80 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50159.00 KiB (procs=8, anon=14240 KiB, rss=68676 KiB, guest_rss=564 KiB) | 4726.00 KiB (procs=2, anon=1672 KiB, rss=6520 KiB) |
| Snapshot | (no meaning for native host process) | 15.04 ms (min=14.92, max=16.78, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.48 ms (min=9.84, max=11.70, pages=1024, stw=0.32 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 39.79 ms (min=37.38, max=40.01, background=true, unshare -Urm) | 2.11 ms (min=2.07, max=2.12, lazy) |
```

```text
pair 4 on 13:27:48 load: 19.49 23.77 24.38
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.23, max=0.42) | 39.19 ms (min=37.16, max=40.53) | 3.85 ms (min=3.66, max=4.30) |
| Syscall (`getpid`) | 88.76 ns/call | 2575.20 ns/call | 1925.75 ns/call |
| Syscall (`getpid`, libc-shaped site) | 88.89 ns/call | 472.60 ns/call | 576.68 ns/call |
| Page fault (4 KiB anon) | 1.30 us/4KiB (mmap+fault=1.30 us/4KiB) | 2.31 us/4KiB (mmap+fault=2.47 us/4KiB) | 2.60 us/4KiB (mmap+fault=2.61 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50938.00 KiB (procs=8, anon=14380 KiB, rss=68884 KiB, guest_rss=60 KiB) | 4867.00 KiB (procs=2, anon=1672 KiB, rss=6652 KiB) |
| Snapshot | (no meaning for native host process) | 14.18 ms (min=13.36, max=14.23, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.24 ms (min=9.61, max=10.45, pages=1024, stw=0.32 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 39.24 ms (min=35.78, max=40.25, background=true, unshare -Urm) | 1.95 ms (min=1.90, max=2.31, lazy) |
```

```text
pair 5 off 13:27:50 load: 19.05 23.61 24.33
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.24, max=0.29) | 39.42 ms (min=37.48, max=41.34) | 3.72 ms (min=3.49, max=4.10) |
| Syscall (`getpid`) | 84.54 ns/call | 2478.58 ns/call | 1945.61 ns/call |
| Syscall (`getpid`, libc-shaped site) | 86.68 ns/call | 472.27 ns/call | 1692.20 ns/call |
| Page fault (4 KiB anon) | 1.26 us/4KiB (mmap+fault=1.26 us/4KiB) | 2.43 us/4KiB (mmap+fault=2.57 us/4KiB) | 2.56 us/4KiB (mmap+fault=2.58 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50628.00 KiB (procs=8, anon=14452 KiB, rss=69084 KiB, guest_rss=588 KiB) | 4799.00 KiB (procs=2, anon=1672 KiB, rss=6588 KiB) |
| Snapshot | (no meaning for native host process) | 13.56 ms (min=12.89, max=14.36, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.54 ms (min=11.11, max=12.20, pages=1024, stw=0.29 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 36.33 ms (min=35.86, max=39.55, background=true, unshare -Urm) | 1.79 ms (min=1.74, max=1.87, lazy) |
```

```text
pair 5 on 13:27:53 load: 19.05 23.61 24.33
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.26 ms (min=0.23, max=0.37) | 39.28 ms (min=38.38, max=40.08) | 3.83 ms (min=3.41, max=4.29) |
| Syscall (`getpid`) | 84.07 ns/call | 2506.58 ns/call | 1963.21 ns/call |
| Syscall (`getpid`, libc-shaped site) | 84.45 ns/call | 572.46 ns/call | 319.20 ns/call |
| Page fault (4 KiB anon) | 1.24 us/4KiB (mmap+fault=1.24 us/4KiB) | 2.29 us/4KiB (mmap+fault=2.44 us/4KiB) | 3.00 us/4KiB (mmap+fault=3.01 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50875.00 KiB (procs=8, anon=14188 KiB, rss=69076 KiB, guest_rss=28 KiB) | 4752.00 KiB (procs=2, anon=1672 KiB, rss=6540 KiB) |
| Snapshot | (no meaning for native host process) | 13.90 ms (min=13.51, max=14.66, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.20 ms (min=10.07, max=12.14, pages=1024, stw=0.30 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 36.95 ms (min=36.16, max=37.22, background=true, unshare -Urm) | 1.90 ms (min=1.79, max=1.93, lazy) |
```
