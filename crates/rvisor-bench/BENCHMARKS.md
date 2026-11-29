# `rvisor-bench` Benchmarks & Scoreboard Baselines

This document records reproducible optimised (`--release`) baseline measurements for the scoreboards in `crates/rvisor-bench/` (`create`, `runtime`, `join --live`, and `drain --sim`). Every command below runs from a clean checkout via `cargo xtask bench ...`, which builds `rvisor-bench` with `--release`.

## Environment & Metadata

- **In-sandbox loopback TCP rows:** `2274b13` (`devex-bench-net`, on `main` `d8702f6`)
- **First x86-64 `rvisor` column, platform matrix (current):** `f5133cf` (`devex-bench-platform-matrix`, PR #251, on `main` `61f006a` with #217 and #236)
- **Freestanding runtime + `runsc` `unshare -Urm` checkpoint/restore commit:** `35910e6f881c380e8f0193264d979949a39c3be3` (`storage-bench-snapshot-row`, Issue #140)
- **Prior freestanding runtime scoreboard commit:** `8819dc8120e3e7a4db93940c3b43284490d7ce90` (`devex-bench-freestanding-probe`, Issue #200)
- **Prior glibc runtime + `join --live` + `drain --sim` commit:** `1b90afcce5d86dd623c273596eac4ff26148e569` (`devex-bench-scoreboards`)
- **Toolchain & profile:** `rustc 1.100.0` (pinned in `rust-toolchain.toml`), `cargo xtask bench` (`--release` profile); freestanding zero-libc static ELF64 probe (`~9.8 KiB`) compiled on the fly with `gcc 13.3.0` (`-O2 -ffreestanding -static -nostdlib -no-pie -fno-stack-protector -fno-builtin`); prior `1b90afc` runtime runs used glibc 2.39 `-O2 -static`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78.5 GiB RAM, Ubuntu 24.04 under WSL2 (WSL 3.0.5), shared host
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet` for startup/syscall/fault/memory; unprivileged `unshare -Urm` OCI `create`/`start`/`checkpoint`/`restore --background=true --detach` for snapshot/restore)

## End-to-end create scoreboard (`cargo xtask bench create`, M5 demo 2)

- **Command:** `cargo xtask bench create` (defaults: `--creates 100 --warmup 5 --trials 3 --pool-size 4 --platform systrap --runsc-platform systrap`). xtask builds `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-worker` and `rvisor-warden` with `--release`, then runs `rvisor-bench create`; one invocation runs all three trials back to back, every column in each trial. Each control-plane column also makes one unmeasured create first, which waits out the worker's join.
- **Commit:** `6d1d5065a4b78084e6fbb284252a64793cca10d1` (the raw output below was recorded at this commit, which includes main's blocking API accept); `rustc 1.100.0`, `--release`; probe compiled by `gcc 13.3.0` as above.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. Shared host: load average 40 at start and 29 at end of the run (other agents compiling).
- **rvisor platform:** `RVISOR_PLATFORM=systrap` (SeccompTrapPlatform). KVM not run: `/dev/kvm` here is nested.
- **runsc:** `release-20261123.2`, `--platform=systrap`, `--rootless --ignore-cgroups --network=none do -quiet`.

What runs: the freestanding static probe from `runtime`, mode `hello` (`write(1, "hello\n")`, `exit_group(0)`). Columns: the binary natively, under `runsc do`, under `rvisor-warden --run`, and created through the real control plane (scheduler with embedded log, API, one worker, real wardens), once with cold warden spawn and once with a 4-warden pre-started pool. Control-plane creates are sequential `POST /v1/sandboxes` with `wait_ready=true` on a fresh loopback connection each. "Create returned" is that call's latency on the bench's monotonic clock (decision 3: create returns when the sandbox is interactive). The worker runs with `--inherit-warden-stdout` so the bench sees the guest's `hello` line on the worker's stdout. Each control-plane row prints `pool hits h/n`, from per-job `pool_hit` / `pool_miss` stamps taken at worker admission.

Stage breakdown: with `RVISOR_STAGE_TRACE=<file>` set, the API, scheduler and worker append `<stage> <job> <unix_ns>` lines (`rvisor_infra_log::stage_trace`, copied in `rvisor_worker::stage_trace`). Unset, each call site costs one `OnceLock` load. Set, it is one `write(2)` per stage per job. Cross-process alignment: every process stamps `CLOCK_REALTIME` on the same host, and the bench's own stamps (`post`, `create_returned`, `first_output`, `exit_observed`) use the same clock. Each trial prints how far realtime drifted from monotonic over the trial (at most 0.4 us here), so no clock step happened during the run. A column whose stage traces are missing (for example binaries built without trace support) fails as "not measured" rather than printing empty cells.

### Headline (p50 / p99 ms, n=100 per trial; range is the spread across 3 trials)

| | native | runsc (systrap) | rvisor `--run` (systrap) | rvisor via control plane, cold | rvisor via control plane, pool=4 (100/100 hits) |
|---|---|---|---|---|---|
| create returned (interactive) | (no create step) | (no create step) | (no create step) | **16.7 .. 20.3** p50; p99 25.6 .. 37.1 | 14.8 .. 20.1 p50; p99 50.6 .. 91.5 |
| first guest output (from spawn / from POST) | 0.21 .. 0.27 | 38.4 .. 49.7 | 3.1 .. 4.2 | 16.3 .. 19.8 | 13.9 .. 19.1 |

Exit times, which are not comparable across these columns: process exit for native 0.31 .. 0.33, runsc 42.6 .. 55.5 and `--run` 4.3 .. 5.9. For the control plane the time is from POST until the exit is committed to the log: cold 36.2 .. 43.4, pool 33.4 .. 45.5.

The 200 ms target holds with room to spare for cold creates: p99 26–37 ms over 3 trials. A real guest created through the whole control plane prints its first output sooner (p50 16–20 ms from POST) than `runsc do` running the same binary directly (38–50 ms). These are not like-for-like: `runsc do` builds a whole gVisor sandbox from a host rootfs, while rvisor boots a static ELF. The pool served every create (100/100 hits per trial), but its p50 range (14.8–20.1) overlaps the cold range (16.7–20.3), and the columns run in a fixed order (cold, then pool) under varying host load. Nothing is decided about the pool. At n=100, p99 is the second-largest sample, so the pool's p99 values (51–92 ms) reflect one or two outliers.

### Where the cold create's ~17–20 ms goes (p50 of per-create deltas, trials 1..3)

| stage | from | p50 delta ms | where |
|---|---|---|---|
| api_accept | post | 0.23 / 0.18 / 0.16 | API blocking accept, one thread spawn per connection (main removed the 5 ms accept poll, which cost ~4.5 ms in the first recording) |
| create_committed | api_accept | 2.91 / 2.56 / 2.51 | shard log append + durable commit, acked to the API |
| sched_seen | create_committed | ~0 | scheduler long-poll wakes on commit |
| placed | sched_seen | 3.25 / 2.84 / 2.72 | placement decision + placement record commit |
| pushed + worker_recv | placed | ~0.15 | SpawnBatch enqueue and loopback transit |
| boot_sent | worker_recv | 8.66 / 7.30 / 6.74 | worker journal persist, warden spawn, control-socket connect, StartColdBoot |
| warden_ready | boot_sent | 4.02 / 3.67 / 3.43 | warden loads the image and boots the guest |
| ready_committed + create_returned | warden_ready | ~0.4 | readiness into the log, API long-poll wakes |
| exit path | first_output -> exit_committed | ~20 | warden teardown ~6, warden exit wait ~5.6, worker journal + ExitReport ~5.5, exit commit ~2.6 |

The bench's 1 ms `GET /v1/sandboxes/<job>` polling for `exit_observed` runs inside the exit window, between `create_returned` and `exit_committed`, so it competes with the exit path for the API and log. It does not overlap any stage before `create_returned`.

### Decisions and fixes from this work

1. **Fixed (rvisor-worker):** after the warden's `Exited` frame, the worker kept its read end of the control socket open while it waited for the warden process to exit. The warden, meanwhile, waits up to `EXITED_FLUSH_WAIT` (50 ms) for clients to disconnect. Each side waited on the other, and every sandbox exit paid ~60 ms. The worker now drops the socket before it waits for the child, and polls the child at 1 ms instead of 10 ms. Interim, uncommitted runs measured `warden_exited -> exit_recorded` p50 at 60.7 ms before the fix, 10.2 ms after, and 5.6 ms with the 1 ms poll. The committed run above shows 5.5–5.6 ms. Only the committed run is a measurement; the before numbers are illustration, and the fix is correct by construction.
2. **Follow-up, kernel:** the remaining ~5.6 ms between `warden_exited` and `exit_recorded` matches the warden's 5 ms `EXITED_FLUSH_POLL`. The warden only notices the client disconnect on its next poll.
3. **Largest remaining create stage:** `worker_recv -> boot_sent` (6.7–8.7 ms cold), which covers the worker journal persist plus warden spawn. The pool shortens the spawn part; measuring the split between the two is the next step.

### Not measured here

- `--platform kvm` for rvisor or runsc: this WSL2 host's `/dev/kvm` is nested, so its timings are not realistic.
- Concurrent creates, multiple workers or shards (this measures sequential single-create latency), and keep-alive API clients.
- Clone/restore-based creates (`SpawnSource::Manifest`): not yet wired through the worker.
- Exec through the warden control endpoint (F9) does not exist yet. "First guest output" is the guest's own console write, observed on the worker's stdout.
- Interleaved cold/pool columns. Proc-column exit times are polled at 50 us, so do not read the native column below 0.1 ms.

### Verbatim raw output (commit `6d1d506`, `cargo xtask bench create`)

```text
=== rvisor end-to-end create scoreboard (M5 demo 2) ===
host: linux/x86_64 (32 CPUs) | guest: static freestanding probe `hello` (write + exit_group) | creates=100 warmup=5 (+1 join create per plane) trials=3 | rvisor RVISOR_PLATFORM=systrap | runsc runsc version release-20261123.2 --platform=systrap | pool_size=4

--- trial 1 (realtime-vs-monotonic drift over trial: +0.3 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.21 / 0.37 | 0.31 / 0.44 (process exit) |
| runsc | (no create step) | 41.59 / 79.67 | 47.01 / 103.89 (process exit) |
| rvisor --run | (no create step) | 4.16 / 5.23 | 5.93 / 7.45 (process exit) |
| rvisor plane cold | 20.29 / 32.82 | 19.79 / 32.10 | 43.42 / 57.69 (exit committed) |
| rvisor plane pool=4 | 14.75 / 91.54 | 13.90 / 90.94 | 33.39 / 190.65 (exit committed) |

rvisor plane cold: create p99 32.82 ms vs 200 ms target -> within (n=100, pool hits 0/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.23 / 0.62 | 0.23 / 0.62 |
| create_committed | api_accept | 2.91 / 8.36 | 3.15 / 8.59 |
| sched_seen | create_committed | 0.00 / 0.27 | 3.11 / 8.55 |
| placed | sched_seen | 3.25 / 7.51 | 6.62 / 13.05 |
| pushed | placed | 0.06 / 0.45 | 6.69 / 13.13 |
| worker_recv | pushed | 0.12 / 2.32 | 6.80 / 13.28 |
| boot_sent | worker_recv | 8.66 / 16.16 | 15.86 / 28.35 |
| warden_ready | boot_sent | 4.02 / 5.29 | 19.89 / 32.17 |
| ready_committed | warden_ready | 0.17 / 0.38 | 20.04 / 32.47 |
| create_returned | ready_committed | 0.30 / 0.97 | 20.29 / 32.82 |
| first_output | boot_sent | 3.97 / 5.34 | 19.79 / 32.10 |
| warden_exited | first_output | 7.42 / 12.72 | 27.12 / 41.50 |
| exit_recorded | warden_exited | 5.60 / 6.71 | 32.94 / 47.12 |
| exit_sent | exit_recorded | 6.66 / 13.49 | 40.25 / 55.11 |
| exit_committed | exit_sent | 2.92 / 7.36 | 43.42 / 57.69 |
| exit_observed | exit_committed | 0.27 / 0.58 | 43.65 / 58.18 |

rvisor plane pool=4: create p99 91.54 ms vs 200 ms target -> within (n=100, pool hits 100/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.17 / 0.24 | 0.17 / 0.24 |
| create_committed | api_accept | 2.43 / 25.45 | 2.57 / 25.67 |
| sched_seen | create_committed | -0.01 / 0.05 | 2.56 / 25.62 |
| placed | sched_seen | 2.69 / 29.90 | 5.39 / 52.10 |
| pushed | placed | 0.05 / 1.53 | 5.58 / 52.18 |
| worker_recv | pushed | 0.10 / 2.84 | 5.88 / 52.28 |
| boot_sent | worker_recv | 5.44 / 39.28 | 11.30 / 87.93 |
| warden_ready | boot_sent | 2.72 / 3.46 | 13.98 / 91.02 |
| ready_committed | warden_ready | 0.13 / 1.47 | 14.52 / 91.19 |
| create_returned | ready_committed | 0.23 / 0.31 | 14.75 / 91.54 |
| first_output | boot_sent | 2.64 / 3.26 | 13.90 / 90.94 |
| warden_exited | first_output | 5.69 / 43.43 | 20.02 / 133.55 |
| exit_recorded | warden_exited | 5.57 / 7.94 | 25.88 / 140.22 |
| exit_sent | exit_recorded | 5.50 / 51.01 | 31.17 / 166.38 |
| exit_committed | exit_sent | 2.48 / 26.44 | 33.39 / 190.65 |
| exit_observed | exit_committed | 0.20 / 0.50 | 33.61 / 190.91 |

--- trial 2 (realtime-vs-monotonic drift over trial: -0.4 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.22 / 0.34 | 0.32 / 0.46 (process exit) |
| runsc | (no create step) | 38.36 / 55.69 | 42.64 / 143.59 (process exit) |
| rvisor --run | (no create step) | 3.23 / 3.87 | 4.46 / 5.56 (process exit) |
| rvisor plane cold | 17.85 / 25.59 | 17.01 / 25.04 | 37.75 / 47.10 (exit committed) |
| rvisor plane pool=4 | 20.05 / 55.63 | 19.10 / 50.68 | 45.49 / 117.19 (exit committed) |

rvisor plane cold: create p99 25.59 ms vs 200 ms target -> within (n=100, pool hits 0/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.18 / 0.29 | 0.18 / 0.29 |
| create_committed | api_accept | 2.56 / 4.47 | 2.74 / 4.66 |
| sched_seen | create_committed | -0.02 / 0.05 | 2.70 / 4.70 |
| placed | sched_seen | 2.84 / 6.15 | 5.65 / 8.92 |
| pushed | placed | 0.05 / 1.50 | 5.80 / 8.97 |
| worker_recv | pushed | 0.10 / 3.09 | 6.08 / 10.99 |
| boot_sent | worker_recv | 7.30 / 12.26 | 13.61 / 20.81 |
| warden_ready | boot_sent | 3.67 / 4.33 | 17.04 / 25.13 |
| ready_committed | warden_ready | 0.15 / 1.51 | 17.61 / 25.31 |
| create_returned | ready_committed | 0.24 / 0.39 | 17.85 / 25.59 |
| first_output | boot_sent | 3.57 / 4.23 | 17.01 / 25.04 |
| warden_exited | first_output | 6.03 / 9.72 | 23.28 / 31.05 |
| exit_recorded | warden_exited | 5.59 / 7.74 | 29.35 / 37.64 |
| exit_sent | exit_recorded | 5.63 / 10.39 | 35.23 / 44.07 |
| exit_committed | exit_sent | 2.46 / 4.69 | 37.75 / 47.10 |
| exit_observed | exit_committed | 0.21 / 0.39 | 37.92 / 47.36 |

rvisor plane pool=4: create p99 55.63 ms vs 200 ms target -> within (n=100, pool hits 100/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.21 / 3.11 | 0.21 / 3.11 |
| create_committed | api_accept | 3.45 / 17.31 | 3.61 / 17.58 |
| sched_seen | create_committed | -0.02 / 0.11 | 3.70 / 16.12 |
| placed | sched_seen | 3.37 / 13.08 | 7.40 / 25.81 |
| pushed | placed | 0.06 / 5.66 | 7.87 / 29.72 |
| worker_recv | pushed | 0.12 / 11.70 | 8.99 / 34.68 |
| boot_sent | worker_recv | 6.91 / 22.22 | 16.46 / 45.41 |
| warden_ready | boot_sent | 3.13 / 11.69 | 19.09 / 54.93 |
| ready_committed | warden_ready | 0.18 / 12.64 | 19.65 / 55.38 |
| create_returned | ready_committed | 0.28 / 2.00 | 20.05 / 55.63 |
| first_output | boot_sent | 3.03 / 8.14 | 19.10 / 50.68 |
| warden_exited | first_output | 7.78 / 32.53 | 26.93 / 78.17 |
| exit_recorded | warden_exited | 6.01 / 16.55 | 34.04 / 84.21 |
| exit_sent | exit_recorded | 7.75 / 27.32 | 41.38 / 102.82 |
| exit_committed | exit_sent | 3.04 / 12.57 | 45.49 / 117.19 |
| exit_observed | exit_committed | 0.25 / 1.80 | 45.75 / 117.57 |

--- trial 3 (realtime-vs-monotonic drift over trial: -0.4 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.27 / 4.61 | 0.33 / 5.46 (process exit) |
| runsc | (no create step) | 49.65 / 95.16 | 55.54 / 127.18 (process exit) |
| rvisor --run | (no create step) | 3.08 / 3.40 | 4.26 / 4.69 (process exit) |
| rvisor plane cold | 16.66 / 37.05 | 16.26 / 36.62 | 36.20 / 83.46 (exit committed) |
| rvisor plane pool=4 | 18.55 / 50.62 | 17.68 / 51.63 | 40.30 / 114.59 (exit committed) |

rvisor plane cold: create p99 37.05 ms vs 200 ms target -> within (n=100, pool hits 0/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.16 / 0.28 | 0.16 / 0.28 |
| create_committed | api_accept | 2.51 / 23.41 | 2.67 / 23.59 |
| sched_seen | create_committed | -0.01 / 0.05 | 2.66 / 23.55 |
| placed | sched_seen | 2.72 / 5.68 | 5.55 / 25.95 |
| pushed | placed | 0.04 / 0.19 | 5.61 / 25.99 |
| worker_recv | pushed | 0.09 / 0.13 | 5.70 / 26.07 |
| boot_sent | worker_recv | 6.74 / 12.15 | 12.88 / 33.12 |
| warden_ready | boot_sent | 3.43 / 3.85 | 16.33 / 36.71 |
| ready_committed | warden_ready | 0.11 / 0.19 | 16.44 / 36.82 |
| create_returned | ready_committed | 0.22 / 0.36 | 16.66 / 37.05 |
| first_output | boot_sent | 3.36 / 3.78 | 16.26 / 36.62 |
| warden_exited | first_output | 5.84 / 9.14 | 22.15 / 44.82 |
| exit_recorded | warden_exited | 5.52 / 6.59 | 27.70 / 50.33 |
| exit_sent | exit_recorded | 5.18 / 10.57 | 33.25 / 80.74 |
| exit_committed | exit_sent | 2.58 / 5.66 | 36.20 / 83.46 |
| exit_observed | exit_committed | 0.20 / 0.38 | 36.36 / 83.64 |

rvisor plane pool=4: create p99 50.62 ms vs 200 ms target -> within (n=100, pool hits 100/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.17 / 0.76 | 0.17 / 0.76 |
| create_committed | api_accept | 3.33 / 8.74 | 3.50 / 8.93 |
| sched_seen | create_committed | -0.02 / 0.28 | 3.47 / 9.06 |
| placed | sched_seen | 3.23 / 9.96 | 6.91 / 19.03 |
| pushed | placed | 0.05 / 2.93 | 7.06 / 19.07 |
| worker_recv | pushed | 0.09 / 7.48 | 7.73 / 21.70 |
| boot_sent | worker_recv | 6.61 / 21.04 | 14.41 / 45.47 |
| warden_ready | boot_sent | 2.71 / 5.92 | 17.82 / 50.13 |
| ready_committed | warden_ready | 0.12 / 4.27 | 18.29 / 50.32 |
| create_returned | ready_committed | 0.23 / 0.86 | 18.55 / 50.63 |
| first_output | boot_sent | 2.60 / 9.82 | 17.68 / 51.63 |
| warden_exited | first_output | 6.92 / 16.39 | 24.50 / 59.78 |
| exit_recorded | warden_exited | 5.64 / 10.48 | 30.90 / 65.98 |
| exit_sent | exit_recorded | 6.03 / 22.06 | 37.23 / 92.54 |
| exit_committed | exit_sent | 2.68 / 13.78 | 40.30 / 114.59 |
| exit_observed | exit_committed | 0.21 / 3.52 | 40.48 / 114.83 |

--- spread of p50 across trials (min .. max ms) ---
native: first output 0.21 .. 0.27 | exit 0.31 .. 0.33
runsc: first output 38.36 .. 49.65 | exit 42.64 .. 55.54
rvisor --run: first output 3.08 .. 4.16 | exit 4.26 .. 5.93
rvisor plane cold: create returned 16.66 .. 20.29 | exit 36.20 .. 43.42
rvisor plane pool=4: create returned 14.75 .. 20.05 | exit 33.39 .. 45.49
```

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

### 0b. In-Sandbox Loopback TCP Rows (`2274b13`, 3 Back-to-Back Runs, Roadmap Step 6, Issue 192)

New rows in `cargo xtask bench runtime`. The same freestanding probe binary (`tcp 50 1000 16777216`) runs under every column. It opens one loopback TCP pair inside the sandbox, single-threaded, over nonblocking sockets and `epoll_pwait`. That is the same syscall pattern as the network swath's `guest_tcp_3col` loopback guest (`crates/rvisor-infra-edge/benches/guest_tcp_3col.rs`). The probe reports the p50 and p99 RTT of 1,000 64 B ping-pongs, after 50 warm-up rounds, and the time to move 16 MiB one way in 16 KiB writes. The probe reads the clock with a raw `clock_gettime` syscall (it has no vDSO), so every RTT sample contains one clock syscall, which traps in the `runsc` and `rvisor` columns; the columns stay like-for-like, but the sample is the round trip plus that. `runsc` runs with `--network=none`, which still gives the sandbox its netstack loopback.

Command (machine, toolchain and `runsc` as in §0; `df -h /` showed 79 GiB free; load average 17-19 on 32 threads at the start of each run):

```bash
cargo build --release --bin rvisor-warden
for i in 1 2 3; do
  cat /proc/loadavg
  cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 \
    --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace
done
```

3-run ranges, TCP rows only (the other rows of these runs are in the raw output below):

| Metric | `native` | `runsc` `release-20261123.2` systrap, `--network=none` | `rvisor` systrap / kvm / ptrace (warden on `main` `d8702f6`) |
|---|---|---|---|
| Loopback TCP 64 B RTT p50 | `11.21–13.27 us` (p99 `29–84 us`) | `107.03–134.09 us` (p99 `478–648 us`) | empty: `tcp_error=socket errno=38` |
| Loopback TCP bulk, 16 MiB one way | `13,950–28,676 Mbps` | `475–1,843 Mbps` | empty: `tcp_error=socket errno=38` |

The `rvisor` cells are empty because `rvisor-warden --run` on `main` builds no `NetSubsystem`, so `socket(2)` returns `ENOSYS`. PR #265 (network/kernel, open) adds it. To check the probe against that warden, one extra invocation at the same commit, immediately after the three runs, passed `--warden-bin` a warden built from #265's head `481eb9d`. That warden is not on `main`, so this run is interim and is not a settled result:

| Metric (one run, #265 warden) | `native` | `runsc` systrap | `rvisor` systrap | `rvisor` kvm (nested) | `rvisor` ptrace |
|---|---|---|---|---|---|
| Loopback TCP 64 B RTT p50 | `11.32 us` | `114.60 us` | `16.68 us` | `67.50 us` | `232.80 us` |
| Loopback TCP bulk, 16 MiB | `26,976 Mbps` | `1,665 Mbps` | `6,236 Mbps` | `2,990 Mbps` | `1,533 Mbps` |

Settled by the three runs (no overlap between the ranges):

- In-sandbox loopback RTT under `runsc` is 8–12x native (`107–134 us` against `11–13 us`).
- `runsc` bulk is below native in every run, but its own spread is about 4x (`475–1,843 Mbps`), so only the direction is settled, not the ratio.

Not settled: anything about `rvisor` (the warden on `main` cannot run the rows; the #265 run is a single interim run).

Check at `71c6aad` (this branch merged with `main` `e243abb`, which has the process model, #312, and the file syscalls, #281; #265 is still open): one run of the same command exited 0, and all six `rvisor` TCP cells still read `tcp_error=socket errno=38`. The host was at load average 100 on 32 threads at the start of that run, so its numbers (raw output below) say nothing about speed and are not part of the ranges above. The probe's `tcp` mode at `71c6aad` differs from `2274b13` only in set-up, outside both timed regions: the client socket is no longer polled for writability once it is connected. (The probe also gained a `hello` mode from `main`; the TCP rows do not run it.)

Comparison with the network swath's numbers for the same workload. In the same session, at this commit, `cargo xtask bench net` (one invocation of 3 interleaved trials, load average 16.8 at its start) reported for its loopback workload, as median `[min–max]` (its raw output was not kept and `crates/rvisor-infra-edge/BENCHMARKS.md` does not hold this run, so the table below is a claim, not a measurement; the network swath's own record of this bench is that file):

| Workload 1, in-sandbox loopback (`guest_tcp_3col`, in-process harness, 4 MiB bulk) | 64 B RTT p50 | Bulk |
|---|---|---|
| native Linux | `11.32 us` `[11.29–11.36]` | `9,364.7 Mbps` `[9,237.1–19,445.3]` |
| `runsc --platform=systrap --network=none` | `124.03 us` `[112.84–130.60]` | `161.0 Mbps` `[134.0–161.7]` |
| rvisor `SeccompTrapPlatform` | `19.16 us` `[16.27–20.78]` | `9,033.2 Mbps` `[8,655.6–9,259.6]` |
| rvisor `KvmPlatform` | `67.75 us` `[66.11–68.08]` | `4,195.3 Mbps` `[1,799.9–4,393.4]` |
| rvisor `PtracePlatform` | `209.47 us` `[204.85–227.55]` | `1,078.4 Mbps` `[1,056.0–1,613.6]` |

- **RTT agrees.** Native and `runsc` overlap or nearly overlap between the two harnesses. The interim #265 warden values (`16.68`, `67.50`, `232.80 us`) sit inside or next to the network bench's in-process ranges, and next to its warden rows in issue 192 (systrap `16.51 us`, kvm `67.64 us` as that comment reads after an edit on 2026-11-29; measured on PR #334, which is not on `main`). The probe is C and the network guest is Rust and musl; they use the same socket and epoll calls per round trip, and whether the network guest's clock read also traps was not checked. The difference in guest code does not show at this resolution.
- **Bulk differs, and why is not decided.** This row moves 16 MiB and the network bench moves 4 MiB; `guest_tcp_3col` runs `rvisor` in-process (the guest under a platform backend inside the bench process, not the `rvisor-warden` binary); and native bulk swings 2x between runs in both harnesses. The probe run by hand under `runsc` gave `131`, `132` and `634 Mbps` with 4 MiB and `443`, `454` and `832 Mbps` with 16 MiB. The command of those six runs was not recorded, so they are a claim and not a measurement, and the two sets overlap each other and the 3-run range above (`475–1,843 Mbps`). Read `runsc` bulk as a direction only.
- Workload 2 (sandbox to sandbox through the switch) and Layers 1–4 need a host-side switch and peer. They stay in `guest_tcp_3col`, which `cargo xtask bench net` now runs in one command.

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

### 1b-2. Arm64 `rvisor-warden` on `SeccompTrapPlatform` vs `PtracePlatform` (`2d65b9c`, 5 Alternating Runs, Docker VM)

Both backends come from the same `rvisor-warden` release binary. Each invocation selects one with `RVISOR_PLATFORM`, and the two alternated back to back in one container session at commit `2d65b9c` (`rustc 1.100.0`, `--release`, probe built by `cc` Debian `12.2.0`). Snapshot and restore use `rvisor-warden --run --snapshot-roundtrip` (#236). Machine: Apple M3 Pro host, Linux arm64 in Docker Desktop (`Linux 6.12.54-linuxkit aarch64`, 11 vCPUs, 7.7 GiB RAM, 4 KiB pages, `transparent_hugepage=always`, Docker default seccomp so `Seccomp_filters: 1`, no `runsc`). Other agents share the VM, and one other agent's `rvisor-dev` container was running just before the measurement started. **Never mixed with the tables above** (different machine).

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

This loop selects the backend only at the commit it ran at. Since #251 the bench clears `RVISOR_PLATFORM` for the warden unless `--rvisor-platforms` is given, so from there on the same comparison is one invocation with `--rvisor-platforms systrap,ptrace`.

| Metric | `native` (all 10 runs) | `runsc` | `rvisor` `SeccompTrapPlatform` (5 runs) | `rvisor` `PtracePlatform` (5 runs) |
|---|---|---|---|---|
| Start-up (p50 per run) | `0.14–0.17 ms` | *(empty: `runsc` not installed in the VM)* | `6.97–8.09 ms` (median `7.33 ms`) | `7.05–7.95 ms` (median `7.70 ms`) |
| Syscall (`getpid`, 20,000 iters) | `193.19–195.08 ns/call` | *(empty)* | **`1,237.24–1,439.16 ns/call` (median `1,242.75`)** | `105,988.68–108,021.33 ns/call` (median `107,664.21`) |
| Page fault (256 × 4 KiB anon, touch) | `0.59–2.55 us/4KiB` | *(empty)* | **`7.19–7.72 us/4KiB` (median `7.41`)** | `156.83–164.60 us/4KiB` (median `158.75`) |
| Memory per sandbox (host PSS) | `12–16 KiB` | *(empty)* | `4,286–4,291 KiB` (`procs=2`) | `4,255 KiB` (all 5, `procs=2`) |
| Snapshot (256 dirty pages, p50 per run) | *(no meaning)* | *(empty)* | **`2.58–3.60 ms` (median `3.04`, `stw=0.34–0.40 ms`)** | `21.25–22.37 ms` (median `21.30`, `stw=19.04–19.25 ms`) |
| Restore (lazy, p50 per run) | *(no meaning)* | *(empty)* | `1.26–1.36 ms` (median `1.31`) | `1.07–1.37 ms` (median `1.16`) |

Decided from it: `SeccompTrapPlatform` is the arm64 `rvisor-warden` default (`RVISOR_PLATFORM` unset or `auto`). At the medians, `PtracePlatform` is `~87x` slower on syscalls, `~21x` slower on page faults and `~7x` slower to snapshot (its stop-the-world pause is `~19 ms` against `~0.4 ms`). In all three rows the two ranges are disjoint. Nothing is decided on start-up, memory or restore. Start-up and restore ranges overlap (on restore, `PtracePlatform` has the lower median). The memory difference is `34 KiB` (under 1%).

### 1b-3. Native Arm64 Three-Column Run — `native` | `runsc` | `rvisor-warden` on Both Backends (`ea8ca39`, 5 Alternating Runs, Rented Arm64 VM, Issue 14)

The first arm64 run of the warden end to end with all three columns from one machine. Run by the orchestrator, unattended, from a clean clone at commit `ea8ca395a45bd559183aaf92a7264b698c13eb1f` (the head of PR #269 before it merged `main` again; what `main` added to the warden after that, the process model and the dynamic loader among it, is not in this measurement). Machine: one rented native arm64 VM, 4 vCPUs (Arm Neoverse-V1), 16 GiB, network block storage, Ubuntu 24.04, `Linux 7.0.0-1018-aws aarch64`, not in a container, `Seccomp: 0` and `Seccomp_filters: 0`, nothing else running, unprivileged user. Toolchain: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` for `rvisor-warden` and `rvisor-bench`; the probe was built on the fly by the machine's `cc` (version not recorded). Comparator: `runsc version release-20261123.2` (`spec: 1.2.1`, gVisor's package repository for arm64), `--platform=systrap`. **Never mixed with the tables above or below** (different machines); every ratio in this section is between columns of this one run.

Command (verbatim from the request in issue 14):

```bash
uname -a; nproc; grep Seccomp /proc/self/status; runsc --version; rustc --version
git checkout origin/arm64-warden-systrap && git log --oneline -1
cargo build --release -p rvisor-warden
for i in 1 2 3 4 5; do
  for p in systrap ptrace; do
    echo "=== RUN $i RVISOR_PLATFORM=$p ==="
    RVISOR_PLATFORM=$p timeout 900 cargo xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden
  done
done
```

This loop selects the backend only at the commit it ran at. Since #251 the bench clears `RVISOR_PLATFORM` for the warden unless `--rvisor-platforms` is given, so from there on the same comparison is one invocation with `--rvisor-platforms systrap,ptrace`.

Each invocation measures `native` and `runsc` again next to one `rvisor` backend, so those two columns have 10 samples and each `rvisor` column has 5. Cells are the median with the range across runs in brackets; all 160 measurable cells of the 10 tables were measured (no failure; the only empty cells are the 20 native snapshot and restore cells, which have no meaning).

| Metric | `native` (10 runs) | `runsc` systrap (10 runs) | `rvisor` `SeccompTrapPlatform` (5 runs) | `rvisor` `PtracePlatform` (5 runs) |
|---|---|---|---|---|
| Start-up (p50 per run) | `0.275 ms` (`0.27–0.28`) | `30.42 ms` (`29.82–31.52`) | `4.01 ms` (`3.93–4.13`) | `3.89 ms` (`3.84–3.92`) |
| Syscall (`getpid`, 20,000 iters) | `217.88 ns/call` (`215.70–219.20`) | `3,793.81 ns/call` (`3,475.25–4,221.96`) | `2,457.27 ns/call` (`2,416.99–2,523.36`) | `30,593.20 ns/call` (`28,419.68–32,954.02`) |
| Page fault (256 × 4 KiB anon, touch) | `1.39 us/4KiB` (`1.38–1.48`) | `2.04 us/4KiB` (`1.90–3.81`) | `12.87 us/4KiB` (`12.63–13.03`) | `69.31 us/4KiB` (`46.39–72.13`) |
| Memory per sandbox (host PSS) | `16 KiB` (`12–16`, `procs=1`) | `43,447 KiB` (`43,294–43,996`, `procs=8`) | `4,149 KiB` (`4,149–4,153`, `procs=2`) | `4,125 KiB` (`4,121–4,125`, `procs=2`) |
| Snapshot (256 dirty pages, p50 per run) | *(no meaning for a native host process)* | `17.09 ms` (`16.52–18.47`, `ckpt=1080 KiB`) | `3.12 ms` (`3.11–3.19`, `stw=0.83–0.90 ms`, `data=1032 KiB`) | `7.67 ms` (`7.66–7.73`, `stw=5.35–5.40 ms`, `data=1032 KiB`) |
| Restore (p50 per run) | *(no meaning for a native host process)* | `31.56 ms` (`30.95–32.66`, background) | `1.98 ms` (`1.94–2.03`, lazy) | `1.79 ms` (`1.76–1.83`, lazy) |

What it decides (every range pair named here is disjoint across all runs):

- **`rvisor` on `SeccompTrapPlatform` against `runsc --platform=systrap`, arm64:** start-up `7.2–8.0x` faster, `getpid` `1.4–1.7x` faster, host PSS `10.4–10.6x` lower, snapshot `5.2–5.9x` faster, restore `15–17x` faster (lazy against `runsc`'s background restore). Anonymous page faults are `3.3–6.9x` slower (`12.6–13.0 us` against `1.9–3.8 us`), the one row where `rvisor` loses; the same row loses on x86-64 (§0a, issue 277), so it is not an arm64 platform artefact.
- **Arm64 default backend:** `SeccompTrapPlatform` stays the default on native hardware. `PtracePlatform` is `11–14x` slower per syscall, `3.6–5.7x` slower per page fault and `2.4–2.5x` slower to snapshot (stop-the-world `5.4 ms` against `0.8–0.9 ms`), and its syscalls are `6.7–9.5x` slower than `runsc`'s. `PtracePlatform` does start `0.01–0.29 ms` sooner, restore `0.11–0.27 ms` sooner and use `24–32 KiB` less; none of that outweighs the per-trap cost.
- **Not decided:** the size of the page-fault gap to `runsc` (its own range is 2x wide: the five invocations beside `RVISOR_PLATFORM=systrap` read `1.95–3.81 us`, the five beside `ptrace` `1.90–2.13 us`, same binary both times) and the `PtracePlatform` page-fault figure (one run at `46.39 us`, four at `66.92–72.13 us`).

Not measured in this run: more than one vCPU, a multi-process or dynamically linked guest (the probe is the freestanding 6-syscall static ELF), `runsc --platform=kvm` and an `rvisor` KVM column (no `/dev/kvm` on the VM, and no arm64 `KvmPlatform` yet).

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

6. **Arm64 `rvisor-warden` default backend:** `SeccompTrapPlatform` over `PtracePlatform`, from table 1b-2 (`1,243 ns` vs `107,664 ns` median `getpid`, `7.4 us` vs `158.8 us` median 4 KiB fault, `3.0 ms` vs `21.3 ms` median snapshot, 5 alternating runs each on one machine). Confirmed on native arm64 hardware by table 1b-3 (`2,457 ns` vs `30,593 ns` median `getpid`, `12.9 us` vs `69.3 us` median 4 KiB fault, `3.1 ms` vs `7.7 ms` median snapshot, 5 alternating runs each on one rented machine).

## Not Measured Here

- **Bare-metal KVM:** the `rvisor` kvm column in §0 is nested KVM under WSL2; the quiet rented VM in §0a has no `/dev/kvm`; bare metal is not available (issue 229).
- **KVM platform (`runsc --platform=kvm`):** This WSL2 host exposes `/dev/kvm` only via nested virtualisation, which yields unrealistic KVM exit timings.
- **Live control-plane join (`membership_commit`, `scheduler_push`) and live M5 spot drain:** Measured here against an in-process mock / `NullWorkerState`; live N1+N2+N3+N4 join and M5 C6 drain will be recorded once those daemons are wired end-to-end.
- **`rvisor` loopback TCP on `main`:** the warden on `main` has no `NetSubsystem` (`socket` returns `ENOSYS`) until PR #265; the only `rvisor` TCP numbers here are the one interim run in §0b. The TCP rows are not in the CI scoreboard check yet.
- **Native arm64 timings on this host:** This machine is x86-64; native arm64 runtime + live `rvisor-warden` numbers run directly on GitHub Actions `ubuntu-24.04-arm` CI (§1b), in a Docker VM on an Apple M3 Pro (§1b-2) and on a rented native arm64 VM with `runsc` (§1b-3).

## Verbatim Raw Output — In-Sandbox Loopback TCP Rows (Commit `2274b13`)

Three runs with the warden on `main`, then the extra interim run with PR #265's warden (`481eb9d`). Build warnings on stderr are omitted.

```text
### run 1 loadavg: 17.53 22.97 24.10 3/959 1169293
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.23 ms (min=0.22, max=0.28) | 43.40 ms (min=39.18, max=50.10) | 3.65 ms (min=3.46, max=3.79) | 43.76 ms (min=27.04, max=56.40) | 3.76 ms (min=3.53, max=4.05) |
| Syscall (`getpid`) | 87.20 ns/call | 2557.02 ns/call | 1669.75 ns/call | 8452.61 ns/call | 21607.09 ns/call |
| Page fault (4 KiB anon) | 1.27 us/4KiB (mmap+fault=1.27 us/4KiB) | 2.30 us/4KiB (mmap+fault=2.46 us/4KiB) | 3.39 us/4KiB (mmap+fault=3.40 us/4KiB) | 10.29 us/4KiB (mmap+fault=10.32 us/4KiB) | 3.05 us/4KiB (mmap+fault=3.13 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 49946.00 KiB (procs=8, anon=14084 KiB, rss=68212 KiB, guest_rss=1692 KiB) | 4485.00 KiB (procs=2, anon=1640 KiB, rss=6268 KiB) | 4505.00 KiB (procs=1, anon=1688 KiB, rss=6284 KiB) | 4540.00 KiB (procs=2, anon=1636 KiB, rss=6332 KiB) |
| Snapshot | (no meaning for native host process) | 16.39 ms (min=15.81, max=20.17, pages=1024, ckpt=4158 KiB, unshare -Urm) | 13.97 ms (min=13.27, max=17.52, pages=1024, stw=0.28 ms, data=4120 KiB) | 10.91 ms (min=10.13, max=11.79, pages=1024, stw=0.15 ms, data=4120 KiB) | 12.72 ms (min=11.47, max=13.42, pages=1024, stw=0.81 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 40.06 ms (min=39.51, max=42.00, background=true, unshare -Urm) | 2.35 ms (min=1.87, max=3.77, lazy) | 2.70 ms (min=2.56, max=2.72, lazy) | 1.84 ms (min=1.68, max=2.00, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 11.21 us (p99=29.23 us, n=1000) | 107.03 us (p99=477.76 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 17215.56 Mbps (7.80 ms) | 1842.72 Mbps (72.84 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
exit=0
### run 2 loadavg: 16.84 22.64 23.98 9/986 1171894
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.23 ms (min=0.22, max=0.38) | 49.99 ms (min=44.01, max=53.40) | 4.33 ms (min=4.02, max=5.34) | 48.31 ms (min=39.85, max=103.81) | 4.98 ms (min=4.68, max=5.37) |
| Syscall (`getpid`) | 90.83 ns/call | 2764.18 ns/call | 1642.80 ns/call | 12445.73 ns/call | 19043.82 ns/call |
| Page fault (4 KiB anon) | 1.27 us/4KiB (mmap+fault=1.27 us/4KiB) | 2.39 us/4KiB (mmap+fault=2.58 us/4KiB) | 2.64 us/4KiB (mmap+fault=2.65 us/4KiB) | 15.01 us/4KiB (mmap+fault=15.04 us/4KiB) | 3.81 us/4KiB (mmap+fault=3.92 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 49932.00 KiB (procs=8, anon=14076 KiB, rss=67936 KiB, guest_rss=1128 KiB) | 4467.00 KiB (procs=2, anon=1640 KiB, rss=6260 KiB) | 4545.00 KiB (procs=1, anon=1688 KiB, rss=6344 KiB) | 4486.00 KiB (procs=2, anon=1640 KiB, rss=6240 KiB) |
| Snapshot | (no meaning for native host process) | 17.90 ms (min=17.35, max=20.84, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.89 ms (min=10.86, max=11.02, pages=1024, stw=0.27 ms, data=4120 KiB) | 13.27 ms (min=11.38, max=13.82, pages=1024, stw=0.19 ms, data=4120 KiB) | 14.98 ms (min=14.04, max=15.65, pages=1024, stw=1.00 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 42.99 ms (min=39.72, max=44.13, background=true, unshare -Urm) | 1.94 ms (min=1.71, max=1.97, lazy) | 2.90 ms (min=2.63, max=3.83, lazy) | 2.09 ms (min=1.83, max=2.20, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 11.62 us (p99=36.93 us, n=1000) | 111.81 us (p99=565.38 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 28676.36 Mbps (4.68 ms) | 474.90 Mbps (282.62 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
exit=0
### run 3 loadavg: 18.88 22.81 24.02 14/1003 1176836
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.25 ms (min=0.22, max=0.37) | 46.53 ms (min=44.27, max=49.88) | 4.56 ms (min=4.13, max=5.93) | 44.09 ms (min=28.17, max=52.36) | 4.59 ms (min=4.39, max=4.71) |
| Syscall (`getpid`) | 91.80 ns/call | 3329.57 ns/call | 2063.14 ns/call | 9160.51 ns/call | 23168.80 ns/call |
| Page fault (4 KiB anon) | 1.30 us/4KiB (mmap+fault=1.30 us/4KiB) | 2.43 us/4KiB (mmap+fault=2.62 us/4KiB) | 3.16 us/4KiB (mmap+fault=3.17 us/4KiB) | 11.11 us/4KiB (mmap+fault=11.14 us/4KiB) | 3.26 us/4KiB (mmap+fault=3.40 us/4KiB) |
| Memory per sandbox (host PSS) | 28.00 KiB (procs=1, anon=16 KiB, rss=28 KiB, guest_rss=24 KiB) | 50632.00 KiB (procs=8, anon=14080 KiB, rss=68620 KiB, guest_rss=612 KiB) | 4546.00 KiB (procs=2, anon=1640 KiB, rss=6344 KiB) | 4520.00 KiB (procs=1, anon=1692 KiB, rss=6316 KiB) | 4553.00 KiB (procs=2, anon=1644 KiB, rss=6344 KiB) |
| Snapshot | (no meaning for native host process) | 15.69 ms (min=14.64, max=18.05, pages=1024, ckpt=4158 KiB, unshare -Urm) | 12.11 ms (min=11.75, max=14.42, pages=1024, stw=0.39 ms, data=4120 KiB) | 19.97 ms (min=13.87, max=30.32, pages=1024, stw=0.16 ms, data=4120 KiB) | 17.11 ms (min=15.80, max=18.22, pages=1024, stw=0.93 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 42.95 ms (min=40.57, max=44.03, background=true, unshare -Urm) | 2.18 ms (min=1.89, max=2.60, lazy) | 4.53 ms (min=4.36, max=4.99, lazy) | 2.00 ms (min=1.73, max=3.71, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 13.27 us (p99=84.03 us, n=1000) | 134.09 us (p99=647.82 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 13949.69 Mbps (9.62 ms) | 1644.25 Mbps (81.63 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
exit=0
### extra run (warden from PR #265 head 481eb9d, not on main)
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.26 ms (min=0.23, max=0.38) | 40.48 ms (min=39.51, max=41.58) | 6.88 ms (min=5.96, max=7.42) | 52.07 ms (min=31.48, max=64.46) | 7.81 ms (min=7.44, max=8.74) |
| Syscall (`getpid`) | 87.63 ns/call | 2846.32 ns/call | 1910.96 ns/call | 9499.95 ns/call | 20640.58 ns/call |
| Page fault (4 KiB anon) | 1.32 us/4KiB (mmap+fault=1.32 us/4KiB) | 2.51 us/4KiB (mmap+fault=2.71 us/4KiB) | 3.19 us/4KiB (mmap+fault=3.20 us/4KiB) | 11.01 us/4KiB (mmap+fault=11.04 us/4KiB) | 3.20 us/4KiB (mmap+fault=3.29 us/4KiB) |
| Memory per sandbox (host PSS) | 28.00 KiB (procs=1, anon=16 KiB, rss=28 KiB, guest_rss=24 KiB) | 50661.00 KiB (procs=8, anon=14288 KiB, rss=69120 KiB, guest_rss=108 KiB) | 7874.00 KiB (procs=2, anon=3688 KiB, rss=9672 KiB) | 7900.00 KiB (procs=1, anon=3732 KiB, rss=9696 KiB) | 7689.00 KiB (procs=2, anon=3688 KiB, rss=9488 KiB) |
| Snapshot | (no meaning for native host process) | 17.84 ms (min=17.33, max=40.90, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.12 ms (min=11.10, max=12.66, pages=1024, stw=0.30 ms, data=4120 KiB) | 18.45 ms (min=16.65, max=29.97, pages=1024, stw=0.16 ms, data=4120 KiB) | 25.16 ms (min=15.61, max=26.77, pages=1024, stw=1.06 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 43.90 ms (min=40.12, max=50.68, background=true, unshare -Urm) | 3.20 ms (min=3.05, max=3.77, lazy) | 5.15 ms (min=3.70, max=8.96, lazy) | 3.60 ms (min=2.60, max=5.57, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 11.32 us (p99=33.18 us, n=1000) | 114.60 us (p99=568.58 us, n=1000) | 16.68 us (p99=46.04 us, n=1000) | 67.50 us (p99=116.53 us, n=1000) | 232.80 us (p99=334.85 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 26975.74 Mbps (4.98 ms) | 1665.00 Mbps (80.61 ms) | 6235.90 Mbps (21.52 ms) | 2989.71 Mbps (44.89 ms) | 1532.99 Mbps (87.55 ms) |
exit=0
```

One check run at `71c6aad` (merged with `main` `e243abb`), same command, on a host at load average 100. Not part of the ranges in §0b.

```text
### check run loadavg: 100.25 90.33 61.65 151/1456 3349170
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.33 ms (min=0.30, max=0.50) | 77.48 ms (min=59.88, max=256.91) | 27.58 ms (min=13.97, max=34.95) | 70.46 ms (min=51.36, max=102.59) | 13.12 ms (min=7.97, max=18.09) |
| Syscall (`getpid`) | 111.33 ns/call | 14605.28 ns/call | 6887.98 ns/call | 21329.52 ns/call | 25391.96 ns/call |
| Page fault (4 KiB anon) | 1.38 us/4KiB (mmap+fault=1.38 us/4KiB) | 8.97 us/4KiB (mmap+fault=9.01 us/4KiB) | 5.09 us/4KiB (mmap+fault=5.10 us/4KiB) | 27.73 us/4KiB (mmap+fault=27.78 us/4KiB) | 3.65 us/4KiB (mmap+fault=3.69 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 31965.00 KiB (procs=8, anon=13944 KiB, rss=67436 KiB, guest_rss=1520 KiB) | 5123.00 KiB (procs=2, anon=1776 KiB, rss=6884 KiB) | 5132.00 KiB (procs=1, anon=1792 KiB, rss=6936 KiB) | 5043.00 KiB (procs=2, anon=1744 KiB, rss=6844 KiB) |
| Snapshot | (no meaning for native host process) | 88.19 ms (min=63.82, max=320.80, pages=1024, ckpt=4158 KiB, unshare -Urm) | 67.09 ms (min=28.07, max=207.26, pages=1024, stw=1.08 ms, data=4120 KiB) | 105.36 ms (min=40.55, max=3209.04, pages=1024, stw=0.11 ms, data=4120 KiB) | 36.59 ms (min=27.56, max=83.89, pages=1024, stw=0.55 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 163.95 ms (min=135.05, max=188.50, background=true, unshare -Urm) | 17.98 ms (min=4.11, max=43.36, lazy) | 238.60 ms (min=2.26, max=857.49, lazy) | 8.95 ms (min=2.94, max=10.04, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 12.74 us (p99=42.00 us, n=1000) | 367.27 us (p99=1148.95 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 20710.99 Mbps (6.48 ms) | 1069.36 Mbps (125.51 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
exit=0
```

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

## Verbatim Raw Output — Arm64 `rvisor-warden` `SeccompTrapPlatform` vs `PtracePlatform` (Commit `2d65b9c`, Docker VM)

Cargo build lines and workspace-manifest warnings removed; every scoreboard table is verbatim.

```text
=== RUN 1 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.14, max=0.22) | (runsc not found in PATH) | 8.09 ms (min=6.76, max=9.05) |
| Syscall (`getpid`) | 194.56 ns/call | (runsc not found in PATH) | 1242.75 ns/call |
| Page fault (4 KiB anon) | 1.14 us/4KiB (mmap+fault=1.15 us/4KiB) | (runsc not found in PATH) | 7.19 us/4KiB (mmap+fault=7.22 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4287.00 KiB (procs=2, anon=1616 KiB, rss=5316 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 3.10 ms (min=2.89, max=3.70, pages=256, stw=0.35 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.34 ms (min=1.18, max=1.67, lazy) |

=== RUN 1 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.15, max=0.19) | (runsc not found in PATH) | 7.70 ms (min=6.95, max=8.99) |
| Syscall (`getpid`) | 193.19 ns/call | (runsc not found in PATH) | 107341.27 ns/call |
| Page fault (4 KiB anon) | 1.04 us/4KiB (mmap+fault=1.05 us/4KiB) | (runsc not found in PATH) | 156.83 us/4KiB (mmap+fault=157.72 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1624 KiB, rss=5280 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 21.30 ms (min=21.17, max=21.33, pages=256, stw=19.19 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.18 ms (min=1.08, max=1.22, lazy) |

=== RUN 2 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.14 ms (min=0.13, max=0.16) | (runsc not found in PATH) | 7.33 ms (min=6.61, max=8.27) |
| Syscall (`getpid`) | 194.60 ns/call | (runsc not found in PATH) | 1238.78 ns/call |
| Page fault (4 KiB anon) | 0.62 us/4KiB (mmap+fault=0.63 us/4KiB) | (runsc not found in PATH) | 7.72 us/4KiB (mmap+fault=7.74 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4290.00 KiB (procs=2, anon=1620 KiB, rss=5312 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 2.58 ms (min=2.45, max=3.85, pages=256, stw=0.37 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.26 ms (min=1.19, max=1.58, lazy) |

=== RUN 2 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.13, max=0.19) | (runsc not found in PATH) | 7.95 ms (min=6.77, max=8.26) |
| Syscall (`getpid`) | 194.02 ns/call | (runsc not found in PATH) | 108021.33 ns/call |
| Page fault (4 KiB anon) | 0.59 us/4KiB (mmap+fault=0.60 us/4KiB) | (runsc not found in PATH) | 157.51 us/4KiB (mmap+fault=158.45 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1624 KiB, rss=5280 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 21.28 ms (min=21.27, max=21.55, pages=256, stw=19.25 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.07 ms (min=1.05, max=1.16, lazy) |

=== RUN 3 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.14, max=0.19) | (runsc not found in PATH) | 6.97 ms (min=6.63, max=8.22) |
| Syscall (`getpid`) | 193.32 ns/call | (runsc not found in PATH) | 1257.49 ns/call |
| Page fault (4 KiB anon) | 2.55 us/4KiB (mmap+fault=2.56 us/4KiB) | (runsc not found in PATH) | 7.41 us/4KiB (mmap+fault=7.44 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4291.00 KiB (procs=2, anon=1620 KiB, rss=5320 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 3.60 ms (min=2.79, max=4.71, pages=256, stw=0.40 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.31 ms (min=1.09, max=1.66, lazy) |

=== RUN 3 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.15, max=0.17) | (runsc not found in PATH) | 7.76 ms (min=6.88, max=8.23) |
| Syscall (`getpid`) | 195.08 ns/call | (runsc not found in PATH) | 107664.21 ns/call |
| Page fault (4 KiB anon) | 0.74 us/4KiB (mmap+fault=0.75 us/4KiB) | (runsc not found in PATH) | 164.60 us/4KiB (mmap+fault=165.53 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1620 KiB, rss=5280 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 22.37 ms (min=17.27, max=23.60, pages=256, stw=19.12 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.37 ms (min=1.28, max=1.46, lazy) |

=== RUN 4 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.17 ms (min=0.15, max=0.22) | (runsc not found in PATH) | 8.01 ms (min=7.74, max=8.29) |
| Syscall (`getpid`) | 193.64 ns/call | (runsc not found in PATH) | 1439.16 ns/call |
| Page fault (4 KiB anon) | 0.90 us/4KiB (mmap+fault=0.92 us/4KiB) | (runsc not found in PATH) | 7.24 us/4KiB (mmap+fault=7.28 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4289.00 KiB (procs=2, anon=1620 KiB, rss=5312 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 3.04 ms (min=2.99, max=3.61, pages=256, stw=0.38 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.36 ms (min=1.36, max=1.57, lazy) |

=== RUN 4 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.16 ms (min=0.15, max=0.25) | (runsc not found in PATH) | 7.24 ms (min=6.56, max=8.25) |
| Syscall (`getpid`) | 193.93 ns/call | (runsc not found in PATH) | 105988.68 ns/call |
| Page fault (4 KiB anon) | 0.59 us/4KiB (mmap+fault=0.60 us/4KiB) | (runsc not found in PATH) | 158.75 us/4KiB (mmap+fault=159.62 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1620 KiB, rss=5276 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 21.41 ms (min=21.18, max=21.75, pages=256, stw=19.24 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.16 ms (min=1.07, max=1.25, lazy) |

=== RUN 5 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.16 ms (min=0.13, max=0.22) | (runsc not found in PATH) | 7.16 ms (min=6.93, max=8.15) |
| Syscall (`getpid`) | 193.43 ns/call | (runsc not found in PATH) | 1237.24 ns/call |
| Page fault (4 KiB anon) | 0.61 us/4KiB (mmap+fault=0.62 us/4KiB) | (runsc not found in PATH) | 7.41 us/4KiB (mmap+fault=7.43 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4286.00 KiB (procs=2, anon=1616 KiB, rss=5312 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 2.88 ms (min=2.36, max=4.05, pages=256, stw=0.34 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.27 ms (min=1.24, max=1.57, lazy) |

=== RUN 5 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.16 ms (min=0.15, max=0.17) | (runsc not found in PATH) | 7.05 ms (min=6.89, max=7.77) |
| Syscall (`getpid`) | 194.70 ns/call | (runsc not found in PATH) | 108008.90 ns/call |
| Page fault (4 KiB anon) | 0.59 us/4KiB (mmap+fault=0.60 us/4KiB) | (runsc not found in PATH) | 161.50 us/4KiB (mmap+fault=162.39 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1624 KiB, rss=5280 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 21.25 ms (min=21.10, max=21.28, pages=256, stw=19.04 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.08 ms (min=1.05, max=1.10, lazy) |

```

## Verbatim Raw Output — Native Arm64 Three-Column Run (Commit `ea8ca39`, Rented Arm64 VM, Issue 14)

As posted by the orchestrator in issue 14 (comment `7260962621`, the part before the second branch is checked out), which had already removed cargo's `Compiling` and `Downloaded` lines and colour codes. Removed here as well: the three `unused workspace dependency` manifest warnings cargo repeats before every command. The first eleven lines are the machine header: CPU count and model and memory in GiB (added by the orchestrator), then the output of `uname -a`, `nproc`, `grep Seccomp /proc/self/status`, `runsc --version` and `rustc --version`. The host name field is removed from the `uname -a` line. Every scoreboard table is verbatim.

```text
CPU(s):                                  4
Model name:                              Neoverse-V1
               total        used        free      shared  buff/cache   available
Mem:              15           0          11           0           3          14
Linux 7.0.0-1018-aws #19~24.04.1-Ubuntu SMP PREEMPT Thu Nov 12 17:51:09 UTC 2026 aarch64 aarch64 aarch64 GNU/Linux
4
Seccomp:	0
Seccomp_filters:	0
runsc version release-20261123.2
spec: 1.2.1
rustc 1.100.0 (0ef1bc386 2026-11-09)
ea8ca39 [kernel][platform] Re-measure arm64 warden scoreboard at 2d65b9c with snapshot/restore rows (#236)
=== RUN 1 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.85s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 3.87s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.26, max=0.35) | 30.98 ms (min=28.07, max=31.54) | 4.01 ms (min=3.92, max=4.10) |
| Syscall (`getpid`) | 217.86 ns/call | 3475.25 ns/call | 2505.88 ns/call |
| Page fault (4 KiB anon) | 1.47 us/4KiB (mmap+fault=1.48 us/4KiB) | 2.78 us/4KiB (mmap+fault=3.12 us/4KiB) | 12.63 us/4KiB (mmap+fault=12.70 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | 43434.00 KiB (procs=8, anon=10940 KiB, rss=60692 KiB, guest_rss=308 KiB) | 4153.00 KiB (procs=2, anon=1624 KiB, rss=5500 KiB) |
| Snapshot | (no meaning for native host process) | 18.47 ms (min=18.14, max=20.29, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.11 ms (min=3.08, max=3.15, pages=256, stw=0.83 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 32.66 ms (min=31.85, max=33.97, background=true, unshare -Urm) | 1.99 ms (min=1.95, max=1.99, lazy) |
=== RUN 1 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.26, max=0.29) | 30.30 ms (min=29.70, max=31.16) | 3.84 ms (min=3.63, max=4.05) |
| Syscall (`getpid`) | 215.70 ns/call | 3709.70 ns/call | 28678.52 ns/call |
| Page fault (4 KiB anon) | 1.43 us/4KiB (mmap+fault=1.44 us/4KiB) | 1.90 us/4KiB (mmap+fault=2.13 us/4KiB) | 46.39 us/4KiB (mmap+fault=46.67 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43294.00 KiB (procs=8, anon=10992 KiB, rss=60680 KiB, guest_rss=1492 KiB) | 4125.00 KiB (procs=2, anon=1624 KiB, rss=5468 KiB) |
| Snapshot | (no meaning for native host process) | 17.09 ms (min=16.77, max=17.78, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.71 ms (min=7.71, max=7.80, pages=256, stw=5.35 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.43 ms (min=31.01, max=32.44, background=true, unshare -Urm) | 1.83 ms (min=1.82, max=5.31, lazy) |
=== RUN 2 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.26, max=0.31) | 30.40 ms (min=28.95, max=32.46) | 4.13 ms (min=3.91, max=4.16) |
| Syscall (`getpid`) | 218.33 ns/call | 4195.61 ns/call | 2457.27 ns/call |
| Page fault (4 KiB anon) | 1.39 us/4KiB (mmap+fault=1.40 us/4KiB) | 3.81 us/4KiB (mmap+fault=4.22 us/4KiB) | 12.94 us/4KiB (mmap+fault=12.99 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43460.00 KiB (procs=8, anon=10776 KiB, rss=60840 KiB, guest_rss=1992 KiB) | 4149.00 KiB (procs=2, anon=1620 KiB, rss=5496 KiB) |
| Snapshot | (no meaning for native host process) | 16.52 ms (min=16.41, max=17.77, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.19 ms (min=3.08, max=8.94, pages=256, stw=0.90 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.34 ms (min=31.34, max=33.00, background=true, unshare -Urm) | 1.98 ms (min=1.93, max=2.07, lazy) |
=== RUN 2 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.27, max=0.29) | 30.36 ms (min=29.58, max=31.31) | 3.88 ms (min=3.62, max=4.10) |
| Syscall (`getpid`) | 219.20 ns/call | 3641.26 ns/call | 32954.02 ns/call |
| Page fault (4 KiB anon) | 1.38 us/4KiB (mmap+fault=1.40 us/4KiB) | 1.94 us/4KiB (mmap+fault=2.20 us/4KiB) | 69.31 us/4KiB (mmap+fault=69.57 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43482.00 KiB (procs=8, anon=10928 KiB, rss=60868 KiB, guest_rss=1336 KiB) | 4125.00 KiB (procs=2, anon=1624 KiB, rss=5468 KiB) |
| Snapshot | (no meaning for native host process) | 17.35 ms (min=16.77, max=17.80, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.67 ms (min=7.50, max=7.79, pages=256, stw=5.36 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 30.95 ms (min=30.60, max=33.09, background=true, unshare -Urm) | 1.79 ms (min=1.72, max=1.80, lazy) |
=== RUN 3 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.23, max=0.29) | 30.44 ms (min=29.31, max=31.25) | 3.98 ms (min=3.96, max=4.17) |
| Syscall (`getpid`) | 218.59 ns/call | 4015.74 ns/call | 2416.99 ns/call |
| Page fault (4 KiB anon) | 1.41 us/4KiB (mmap+fault=1.42 us/4KiB) | 3.52 us/4KiB (mmap+fault=3.84 us/4KiB) | 12.87 us/4KiB (mmap+fault=12.97 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43378.00 KiB (procs=8, anon=11012 KiB, rss=60828 KiB, guest_rss=1800 KiB) | 4153.00 KiB (procs=2, anon=1624 KiB, rss=5500 KiB) |
| Snapshot | (no meaning for native host process) | 17.12 ms (min=17.10, max=18.56, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.12 ms (min=3.08, max=3.18, pages=256, stw=0.84 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.05 ms (min=30.47, max=31.86, background=true, unshare -Urm) | 1.98 ms (min=1.95, max=2.04, lazy) |
=== RUN 3 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.25, max=0.31) | 30.58 ms (min=29.76, max=32.14) | 3.89 ms (min=3.74, max=4.05) |
| Syscall (`getpid`) | 216.94 ns/call | 4221.96 ns/call | 30593.20 ns/call |
| Page fault (4 KiB anon) | 1.48 us/4KiB (mmap+fault=1.49 us/4KiB) | 2.03 us/4KiB (mmap+fault=2.31 us/4KiB) | 66.92 us/4KiB (mmap+fault=67.36 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43582.00 KiB (procs=8, anon=11216 KiB, rss=61028 KiB, guest_rss=856 KiB) | 4125.00 KiB (procs=2, anon=1624 KiB, rss=5468 KiB) |
| Snapshot | (no meaning for native host process) | 16.93 ms (min=16.12, max=17.17, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.73 ms (min=7.56, max=7.73, pages=256, stw=5.40 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.03 ms (min=31.02, max=33.23, background=true, unshare -Urm) | 1.76 ms (min=1.72, max=1.77, lazy) |
=== RUN 4 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.27, max=0.31) | 29.82 ms (min=28.75, max=31.38) | 4.04 ms (min=3.88, max=4.09) |
| Syscall (`getpid`) | 217.54 ns/call | 3590.86 ns/call | 2523.36 ns/call |
| Page fault (4 KiB anon) | 1.39 us/4KiB (mmap+fault=1.41 us/4KiB) | 1.95 us/4KiB (mmap+fault=2.19 us/4KiB) | 12.79 us/4KiB (mmap+fault=12.84 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | 43540.00 KiB (procs=8, anon=10804 KiB, rss=60612 KiB, guest_rss=1504 KiB) | 4149.00 KiB (procs=2, anon=1620 KiB, rss=5492 KiB) |
| Snapshot | (no meaning for native host process) | 18.21 ms (min=15.83, max=19.20, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.18 ms (min=3.10, max=3.29, pages=256, stw=0.90 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.77 ms (min=30.74, max=32.55, background=true, unshare -Urm) | 2.03 ms (min=1.94, max=2.06, lazy) |
=== RUN 4 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.20, max=0.29) | 31.52 ms (min=28.74, max=32.49) | 3.91 ms (min=3.86, max=4.24) |
| Syscall (`getpid`) | 216.51 ns/call | 3877.91 ns/call | 32888.57 ns/call |
| Page fault (4 KiB anon) | 1.38 us/4KiB (mmap+fault=1.40 us/4KiB) | 2.13 us/4KiB (mmap+fault=2.40 us/4KiB) | 70.69 us/4KiB (mmap+fault=71.02 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43422.00 KiB (procs=8, anon=11120 KiB, rss=60676 KiB, guest_rss=1452 KiB) | 4121.00 KiB (procs=2, anon=1620 KiB, rss=5464 KiB) |
| Snapshot | (no meaning for native host process) | 16.91 ms (min=16.48, max=17.71, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.66 ms (min=7.52, max=7.72, pages=256, stw=5.36 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.69 ms (min=31.30, max=33.00, background=true, unshare -Urm) | 1.79 ms (min=1.78, max=1.80, lazy) |
=== RUN 5 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.22, max=0.29) | 31.06 ms (min=30.16, max=31.99) | 3.93 ms (min=3.90, max=4.19) |
| Syscall (`getpid`) | 218.76 ns/call | 3601.76 ns/call | 2454.78 ns/call |
| Page fault (4 KiB anon) | 1.39 us/4KiB (mmap+fault=1.40 us/4KiB) | 2.05 us/4KiB (mmap+fault=2.34 us/4KiB) | 13.03 us/4KiB (mmap+fault=13.09 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43344.00 KiB (procs=8, anon=10856 KiB, rss=60792 KiB, guest_rss=1580 KiB) | 4149.00 KiB (procs=2, anon=1620 KiB, rss=5496 KiB) |
| Snapshot | (no meaning for native host process) | 16.95 ms (min=16.82, max=17.28, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.12 ms (min=3.08, max=3.16, pages=256, stw=0.83 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.77 ms (min=31.66, max=32.27, background=true, unshare -Urm) | 1.94 ms (min=1.91, max=2.00, lazy) |
=== RUN 5 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.26, max=0.31) | 30.33 ms (min=30.10, max=33.09) | 3.92 ms (min=3.80, max=4.01) |
| Syscall (`getpid`) | 217.90 ns/call | 4092.99 ns/call | 28419.68 ns/call |
| Page fault (4 KiB anon) | 1.39 us/4KiB (mmap+fault=1.40 us/4KiB) | 2.03 us/4KiB (mmap+fault=2.33 us/4KiB) | 72.13 us/4KiB (mmap+fault=72.51 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | 43996.00 KiB (procs=8, anon=11120 KiB, rss=61576 KiB, guest_rss=1140 KiB) | 4125.00 KiB (procs=2, anon=1624 KiB, rss=5468 KiB) |
| Snapshot | (no meaning for native host process) | 17.09 ms (min=17.04, max=18.10, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.67 ms (min=7.64, max=7.72, pages=256, stw=5.37 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.88 ms (min=31.38, max=32.50, background=true, unshare -Urm) | 1.78 ms (min=1.73, max=1.81, lazy) |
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

`getpid` ns/call, median (min–max). The rvisor cells are over the five runs of their mode. `runsc` and native do not read the switch, so their cells are over all ten runs.

| Row | native | runsc | rvisor, patching off | rvisor, patching on |
|---|---|---|---|---|
| `getpid` (`mov %rsi,%rax; syscall`) | 87.3 (84.1–93.6) | 2,574.9 (2,478.6–2,729.8) | 1,796.9 (1,616.6–1,945.6) | 1,925.8 (1,839.0–1,998.5) |
| `getpid`, libc-shaped site | 86.8 (84.5–89.9) | 534.4 (456.6–693.3) | 1,724.2 (1,692.2–1,790.0) | **350.3 (319.2–576.7)** |

The bold rvisor cell overlaps the `runsc` cell beside it (319–577 against 457–693): the medians differ, the ranges do not separate. The two row shapes hold for the gcc that built the probe here; the devex review of PR #350 found that clang 18.1.3 compiles the old row to `mov $39, %eax; syscall` too (not re-checked by the author), and the bench does not print which compiler it used. On arm64 the two rows are the same instructions and nothing patches them, so a difference between them there is noise.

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
