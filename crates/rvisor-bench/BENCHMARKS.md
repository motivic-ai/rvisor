# `rvisor-bench` Benchmarks & Scoreboard Baselines

This document records reproducible optimised (`--release`) baseline measurements for the scoreboards in `crates/rvisor-bench/` (`create`, `runtime`, `join --live`, and `drain --sim`). Every command below runs from a clean checkout via `cargo xtask bench ...`, which builds `rvisor-bench` with `--release`.

## Environment & Metadata

- **Freestanding runtime + `runsc` `unshare -Urm` checkpoint/restore commit (current):** `35910e6f881c380e8f0193264d979949a39c3be3` (`storage-bench-snapshot-row`, Issue #140)
- **Prior freestanding runtime scoreboard commit:** `8819dc8120e3e7a4db93940c3b43284490d7ce90` (`devex-bench-freestanding-probe`, Issue #200)
- **Prior glibc runtime + `join --live` + `drain --sim` commit:** `1b90afcce5d86dd623c273596eac4ff26148e569` (`devex-bench-scoreboards`)
- **Toolchain & profile:** `rustc 1.100.0` (pinned in `rust-toolchain.toml`), `cargo xtask bench` (`--release` profile); freestanding zero-libc static ELF64 probe (`~9.8 KiB`) compiled on the fly with `gcc 13.3.0` (`-O2 -ffreestanding -static -nostdlib -no-pie -fno-stack-protector -fno-builtin`); prior `1b90afc` runtime runs used glibc 2.39 `-O2 -static`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78.5 GiB RAM, Ubuntu 24.04 under WSL2 (WSL 3.0.5), shared host
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet` for startup/syscall/fault/memory; unprivileged `unshare -Urm` OCI `create`/`start`/`checkpoint`/`restore --background=true --detach` for snapshot/restore)

## End-to-end create scoreboard (`cargo xtask bench create`, M5 demo 2)

- **Command:** `cargo xtask bench create` (defaults: `--creates 100 --warmup 5 --trials 3 --pool-size 4 --platform systrap --runsc-platform systrap`). xtask builds `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-worker` and `rvisor-warden` with `--release`, then runs `rvisor-bench create`; one invocation runs all three trials back to back, every column in each trial.
- **Commit:** `fb3591f8b41ec3f9b1fa493872d631a153f0319c`; `rustc 1.100.0`, `--release`; probe compiled by `gcc 13.3.0` as above.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. Shared host: load average 51 at start and 30 at end of the run (other agents compiling).
- **rvisor platform:** `RVISOR_PLATFORM=systrap` (SeccompTrapPlatform). KVM not run: `/dev/kvm` here is nested.
- **runsc:** `release-20261123.2`, `--platform=systrap`, `--rootless --ignore-cgroups --network=none do -quiet`.

What runs: the freestanding static probe from `runtime`, mode `hello` (`write(1, "hello\n")`, `exit_group(0)`). Columns: the binary natively, under `runsc do`, under `rvisor-warden --run`, and created through the real control plane (scheduler with embedded log, API, one worker, real wardens), once with cold warden spawn and once with a 4-warden pre-started pool. Control-plane creates are sequential `POST /v1/sandboxes` with `wait_ready=true` on a fresh loopback connection each; "create returned" is that call's latency on the bench's monotonic clock (decision 3: create returns when the sandbox is interactive). The worker runs with `--inherit-warden-stdout` so the bench sees the guest's `hello` line on the worker's stdout.

Stage breakdown: with `RVISOR_STAGE_TRACE=<file>` set, the API, scheduler and worker append `<stage> <job> <unix_ns>` lines (`rvisor_infra_log::stage_trace`, copied in `rvisor_worker::stage_trace`). Unset, each call site costs one `OnceLock` load. Set, it is one `write(2)` per stage per job. Cross-process alignment: every process stamps `CLOCK_REALTIME` on the same host, and the bench's own stamps (`post`, `create_returned`, `first_output`, `exit_observed`) use the same clock. Each trial prints how far realtime drifted from monotonic over the trial (at most 0.5 us here), so no clock step happened during the run.

### Headline (p50 / p99 ms, n=100 per trial; range is the spread of p50 across 3 trials)

| | native | runsc (systrap) | rvisor `--run` (systrap) | rvisor via control plane, cold | rvisor via control plane, pool=4 |
|---|---|---|---|---|---|
| create returned (interactive) | (no create step) | (no create step) | (no create step) | **18.1 .. 20.4** p50; p99 29.0 .. 42.9 | 14.4 .. 26.9 p50; p99 21.2 .. 308.8 |
| first guest output | 0.21 .. 0.27 | 38.3 .. 40.6 | 3.1 .. 3.9 | 17.7 .. 19.9 (from POST) | 14.0 .. 25.2 |
| exit (process exit / exit committed in log) | 0.31 .. 0.38 | 42.2 .. 45.4 | 4.4 .. 5.3 | 34.4 .. 39.9 | 28.6 .. 54.6 |

The 200 ms target holds with room to spare for cold creates: p99 29–43 ms over 3 trials. A real guest created through the whole control plane prints its first output sooner (p50 18–20 ms from POST) than `runsc do` running the same binary directly (38–41 ms). These are not like-for-like: `runsc do` builds a whole gVisor sandbox from a host rootfs, while rvisor boots a static ELF. The pooled row's p99 tails (309 ms, 127 ms) appear in the log-commit and placement stages as well, not only in warden handoff, which fits host contention. Its p50 range (14–27) overlaps the cold range (18–20), so this run does not show that the pool helps. The recorded run predates the pool hit counters: each control-plane row now prints `pool hits h/n`, from per-job `pool_hit` / `pool_miss` trace stamps taken at worker admission. An interim run after the counters were added (`--creates 30 --warmup 3 --trials 1 --skip-runsc`) reported pool hits 30/30 for pool=4 and 0/30 cold. In that run `worker_recv -> boot_sent` p50 was 3.27 ms pooled against 4.68 ms cold. That is one interim run and decides nothing.

### Where the cold create's ~18–20 ms goes (p50 of per-create deltas, trials 1..3)

| stage | from | p50 delta ms | where |
|---|---|---|---|
| api_accept | post | 4.5 / 4.8 / 4.8 | API accept loop polls a non-blocking listener with a 5 ms sleep (`ACCEPT_POLL_SLEEP`), plus one thread spawn per connection. ~4.5 ms is the worst-case phase of that poll: sequential creates arrive just after the loop starts sleeping. A separate control PR replaces it with a blocking accept |
| create_committed | api_accept | 2.3 / 1.9 / 1.9 | shard log append + durable commit, acked to the API |
| sched_seen | create_committed | ~0 | scheduler long-poll wakes on commit |
| placed | sched_seen | 2.5 / 1.8 / 2.1 | placement decision + placement record commit |
| pushed / worker_recv | placed | 0.15 | SpawnBatch enqueue and loopback transit |
| boot_sent | worker_recv | 6.6 / 5.3 / 5.8 | worker journal persist, warden spawn, control-socket connect, StartColdBoot |
| warden_ready | boot_sent | 3.5 / 3.8 / 3.4 | warden loads the image and boots the guest |
| ready_committed + create_returned | warden_ready | 0.4 | readiness into the log, API long-poll wakes |
| exit path | first_output -> exit_committed | ~17 | warden teardown ~5, warden exit wait ~5.6, worker journal + ExitReport ~4, exit commit ~2 |

The bench's 1 ms `GET /v1/sandboxes/<job>` polling for `exit_observed` runs inside the exit window, between `create_returned` and `exit_committed`, so it competes with the exit path for the API and log. It does not overlap any stage before `create_returned`.

### Decisions and fixes from this run

1. **Fixed (rvisor-worker):** after the warden's `Exited` frame, the worker kept its read end of the control socket open while it waited for the warden process to exit. The warden, meanwhile, waits up to `EXITED_FLUSH_WAIT` (50 ms) for clients to disconnect. Each side waited on the other, and every sandbox exit paid ~60 ms (measured `warden_exited -> exit_recorded` p50 60.7 ms before the fix and 10.2 ms after, then 5.6 ms once `wait_child_with_grace` polled at 1 ms instead of 10 ms). The worker now drops the socket before it waits for the child. This was measured with interim runs during development, at commits before `fb3591f`. Only the raw output below is a committed-code measurement.
2. **Follow-up, control:** `rvisor-infra-api`'s 5 ms accept poll is about a quarter of a cold create (~4.5 ms). Blocking accept with a self-connect wake on shutdown would remove it. Clients that keep the connection open do not pay it.
3. **Follow-up, kernel:** the remaining ~5.6 ms between `warden_exited` and `exit_recorded` matches the warden's 5 ms `EXITED_FLUSH_POLL`. The warden only notices the client disconnect on its next poll.

### Not measured here

- `--platform kvm` for rvisor or runsc: this WSL2 host's `/dev/kvm` is nested, so its timings are not realistic.
- Concurrent creates, multiple workers or shards (this measures sequential single-create latency), and keep-alive API clients.
- Clone/restore-based creates (`SpawnSource::Manifest`): not yet wired through the worker.
- Exec through the warden control endpoint (F9) does not exist yet. "First guest output" is the guest's own console write, observed on the worker's stdout.

### Verbatim raw output (commit `fb3591f`, `cargo xtask bench create`)

```text
=== rvisor end-to-end create scoreboard (M5 demo 2) ===
host: linux/x86_64 (32 CPUs) | guest: static freestanding probe `hello` (write + exit_group) | creates=100 warmup=5 trials=3 | rvisor RVISOR_PLATFORM=systrap | runsc runsc version release-20261123.2 --platform=systrap | pool_size=4

--- trial 1 (realtime-vs-monotonic drift over trial: +0.0 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.21 / 0.27 | 0.31 / 0.41 (process exit) |
| runsc | (no create step) | 39.40 / 59.93 | 43.48 / 63.47 (process exit) |
| rvisor --run | (no create step) | 3.11 / 3.81 | 4.36 / 5.09 (process exit) |
| rvisor plane cold | 20.43 / 42.91 | 19.87 / 42.44 | 39.94 / 72.62 (exit committed) |
| rvisor plane pool=4 | 26.89 / 308.83 | 25.21 / 308.37 | 54.62 / 586.58 (exit committed) |

rvisor plane cold: create p99 42.91 ms vs 200 ms target -> within (n=100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 4.51 / 5.01 | 4.51 / 5.01 |
| create_committed | api_accept | 2.25 / 12.43 | 6.60 / 13.42 |
| sched_seen | create_committed | -0.02 / 0.08 | 6.62 / 13.40 |
| placed | sched_seen | 2.45 / 13.63 | 9.33 / 26.49 |
| pushed | placed | 0.05 / 0.20 | 9.36 / 26.53 |
| worker_recv | pushed | 0.10 / 0.17 | 9.47 / 26.62 |
| boot_sent | worker_recv | 6.60 / 17.15 | 16.25 / 39.15 |
| warden_ready | boot_sent | 3.51 / 5.23 | 20.00 / 42.53 |
| ready_committed | warden_ready | 0.15 / 0.61 | 20.17 / 42.66 |
| create_returned | ready_committed | 0.27 / 0.51 | 20.43 / 42.91 |
| first_output | boot_sent | 3.39 / 5.15 | 19.87 / 42.44 |
| warden_exited | first_output | 5.66 / 17.90 | 26.40 / 53.63 |
| exit_recorded | warden_exited | 5.58 / 6.74 | 31.88 / 59.33 |
| exit_sent | exit_recorded | 5.38 / 15.38 | 37.42 / 67.31 |
| exit_committed | exit_sent | 2.36 / 12.21 | 39.94 / 72.62 |
| exit_observed | exit_committed | 0.34 / 3.60 | 41.34 / 72.84 |

rvisor plane pool=4: create p99 308.83 ms vs 200 ms target -> over (n=100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 4.14 / 8.43 | 4.14 / 8.43 |
| create_committed | api_accept | 3.30 / 95.94 | 7.51 / 96.40 |
| sched_seen | create_committed | -0.01 / 0.50 | 7.55 / 96.41 |
| placed | sched_seen | 3.97 / 163.29 | 11.76 / 272.24 |
| pushed | placed | 0.06 / 4.58 | 11.85 / 272.30 |
| worker_recv | pushed | 0.11 / 2.54 | 12.01 / 272.38 |
| boot_sent | worker_recv | 8.26 / 130.29 | 20.94 / 306.01 |
| warden_ready | boot_sent | 3.37 / 11.15 | 25.30 / 308.44 |
| ready_committed | warden_ready | 0.17 / 6.73 | 26.37 / 308.57 |
| create_returned | ready_committed | 0.31 / 4.76 | 26.89 / 308.83 |
| first_output | boot_sent | 3.25 / 7.58 | 25.21 / 308.37 |
| warden_exited | first_output | 8.78 / 221.95 | 34.93 / 526.75 |
| exit_recorded | warden_exited | 5.69 / 14.60 | 41.64 / 533.50 |
| exit_sent | exit_recorded | 7.85 / 38.40 | 50.18 / 540.78 |
| exit_committed | exit_sent | 3.42 / 227.70 | 54.62 / 586.58 |
| exit_observed | exit_committed | 0.35 / 2.85 | 56.06 / 587.02 |

--- trial 2 (realtime-vs-monotonic drift over trial: -0.5 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.27 / 0.42 | 0.38 / 0.55 (process exit) |
| runsc | (no create step) | 40.60 / 53.42 | 45.41 / 70.13 (process exit) |
| rvisor --run | (no create step) | 3.87 / 6.12 | 5.33 / 8.09 (process exit) |
| rvisor plane cold | 18.13 / 39.90 | 17.70 / 39.55 | 34.80 / 68.35 (exit committed) |
| rvisor plane pool=4 | 14.37 / 21.16 | 13.95 / 20.68 | 28.64 / 37.02 (exit committed) |

rvisor plane cold: create p99 39.90 ms vs 200 ms target -> within (n=100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 4.77 / 7.26 | 4.77 / 7.26 |
| create_committed | api_accept | 1.87 / 8.88 | 6.52 / 13.42 |
| sched_seen | create_committed | 0.01 / 0.96 | 6.58 / 13.47 |
| placed | sched_seen | 1.75 / 6.42 | 8.34 / 15.42 |
| pushed | placed | 0.05 / 0.40 | 8.38 / 15.73 |
| worker_recv | pushed | 0.10 / 0.17 | 8.49 / 15.60 |
| boot_sent | worker_recv | 5.34 / 11.96 | 13.94 / 25.85 |
| warden_ready | boot_sent | 3.84 / 14.52 | 17.77 / 39.43 |
| ready_committed | warden_ready | 0.14 / 0.21 | 17.90 / 39.62 |
| create_returned | ready_committed | 0.28 / 1.52 | 18.13 / 39.90 |
| first_output | boot_sent | 3.76 / 14.64 | 17.70 / 39.55 |
| warden_exited | first_output | 5.16 / 13.53 | 23.47 / 51.26 |
| exit_recorded | warden_exited | 5.63 / 7.18 | 29.12 / 57.56 |
| exit_sent | exit_recorded | 3.97 / 13.68 | 33.11 / 63.50 |
| exit_committed | exit_sent | 1.81 / 7.83 | 34.80 / 68.35 |
| exit_observed | exit_committed | 0.81 / 3.78 | 36.28 / 68.94 |

rvisor plane pool=4: create p99 21.16 ms vs 200 ms target -> within (n=100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 4.84 / 5.10 | 4.84 / 5.10 |
| create_committed | api_accept | 1.65 / 2.91 | 6.44 / 7.44 |
| sched_seen | create_committed | -0.01 / 0.06 | 6.43 / 7.37 |
| placed | sched_seen | 1.52 / 3.30 | 7.97 / 9.68 |
| pushed | placed | 0.04 / 0.29 | 8.02 / 9.74 |
| worker_recv | pushed | 0.10 / 0.22 | 8.11 / 9.84 |
| boot_sent | worker_recv | 3.20 / 7.21 | 11.23 / 16.04 |
| warden_ready | boot_sent | 2.79 / 4.97 | 13.98 / 20.77 |
| ready_committed | warden_ready | 0.12 / 0.27 | 14.09 / 20.93 |
| create_returned | ready_committed | 0.25 / 0.44 | 14.37 / 21.16 |
| first_output | boot_sent | 2.68 / 5.16 | 13.95 / 20.68 |
| warden_exited | first_output | 4.09 / 9.67 | 18.11 / 24.92 |
| exit_recorded | warden_exited | 5.57 / 6.77 | 23.76 / 30.86 |
| exit_sent | exit_recorded | 3.17 / 7.04 | 27.13 / 35.68 |
| exit_committed | exit_sent | 1.49 / 2.91 | 28.64 / 37.02 |
| exit_observed | exit_committed | 1.45 / 4.01 | 30.91 / 37.24 |

--- trial 3 (realtime-vs-monotonic drift over trial: -0.4 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.26 / 0.45 | 0.35 / 0.52 (process exit) |
| runsc | (no create step) | 38.34 / 50.36 | 42.19 / 55.27 (process exit) |
| rvisor --run | (no create step) | 3.41 / 4.96 | 4.76 / 6.45 (process exit) |
| rvisor plane cold | 18.21 / 29.01 | 17.70 / 28.44 | 34.40 / 46.41 (exit committed) |
| rvisor plane pool=4 | 19.58 / 127.23 | 19.02 / 126.85 | 41.65 / 205.79 (exit committed) |

rvisor plane cold: create p99 29.01 ms vs 200 ms target -> within (n=100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 4.84 / 4.94 | 4.84 / 4.94 |
| create_committed | api_accept | 1.87 / 4.92 | 6.46 / 8.92 |
| sched_seen | create_committed | -0.02 / 0.07 | 6.46 / 8.90 |
| placed | sched_seen | 2.11 / 3.81 | 8.57 / 13.31 |
| pushed | placed | 0.04 / 0.17 | 8.61 / 13.37 |
| worker_recv | pushed | 0.10 / 0.14 | 8.72 / 13.48 |
| boot_sent | worker_recv | 5.75 / 13.07 | 14.48 / 24.70 |
| warden_ready | boot_sent | 3.38 / 4.38 | 17.81 / 28.53 |
| ready_committed | warden_ready | 0.12 / 0.25 | 17.97 / 28.73 |
| create_returned | ready_committed | 0.25 / 0.40 | 18.21 / 29.01 |
| first_output | boot_sent | 3.27 / 4.31 | 17.70 / 28.44 |
| warden_exited | first_output | 4.98 / 9.93 | 22.60 / 33.55 |
| exit_recorded | warden_exited | 5.54 / 6.68 | 28.15 / 39.16 |
| exit_sent | exit_recorded | 4.25 / 6.39 | 32.30 / 44.07 |
| exit_committed | exit_sent | 2.01 / 2.97 | 34.40 / 46.41 |
| exit_observed | exit_committed | 0.83 / 3.64 | 35.98 / 46.82 |

rvisor plane pool=4: create p99 127.23 ms vs 200 ms target -> within (n=100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 4.75 / 5.13 | 4.75 / 5.13 |
| create_committed | api_accept | 2.60 / 51.47 | 6.81 / 56.36 |
| sched_seen | create_committed | -0.02 / 0.46 | 6.80 / 56.32 |
| placed | sched_seen | 3.13 / 30.06 | 9.97 / 63.29 |
| pushed | placed | 0.05 / 0.68 | 10.23 / 63.33 |
| worker_recv | pushed | 0.09 / 1.33 | 10.32 / 63.42 |
| boot_sent | worker_recv | 6.07 / 60.94 | 16.57 / 124.36 |
| warden_ready | boot_sent | 2.48 / 10.89 | 19.12 / 126.84 |
| ready_committed | warden_ready | 0.12 / 1.33 | 19.33 / 126.96 |
| create_returned | ready_committed | 0.25 / 1.25 | 19.58 / 127.23 |
| first_output | boot_sent | 2.40 / 11.07 | 19.02 / 126.85 |
| warden_exited | first_output | 6.70 / 32.88 | 26.13 / 164.82 |
| exit_recorded | warden_exited | 5.55 / 15.21 | 31.60 / 171.42 |
| exit_sent | exit_recorded | 6.69 / 35.12 | 38.51 / 200.24 |
| exit_committed | exit_sent | 2.82 / 19.56 | 41.65 / 205.79 |
| exit_observed | exit_committed | 0.48 / 4.24 | 42.23 / 206.17 |

--- spread of p50 across trials (min .. max ms) ---
native: first output 0.21 .. 0.27 | exit 0.31 .. 0.38
runsc: first output 38.34 .. 40.60 | exit 42.19 .. 45.41
rvisor --run: first output 3.11 .. 3.87 | exit 4.36 .. 5.33
rvisor plane cold: create returned 18.13 .. 20.43 | exit 34.40 .. 39.94
rvisor plane pool=4: create returned 14.37 .. 26.89 | exit 28.64 .. 54.62
```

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
