# Benchmarks (`rvisor-kernel-task`, Packages R4 & R6 Task Half)

This file records the reproducible benchmark run settling the R6 signal-locking candidate (`object-model.md` D3.1) and measuring hot task/wait-table paths in `rvisor-kernel-task`.

---

## Authoritative Run (Linux 6.18.58, Commit `4cee072`)

- **Command:** `cargo bench -p rvisor-kernel-task --bench signal_lock`
- **Commit:** `4cee07216b93c3774559ffd3cecbfba1f89ee29c`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release` optimizations)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages, 768 KiB L1d, 16 MiB L2, 96 MiB L3), 78 GiB RAM, Ubuntu Linux `6.18.58.1-microsoft-standard-WSL2`
- **Exit status:** `0`
- **Aggregation:** 5 consecutive timed trials per configuration in one invocation, reporting `median [min .. max]` ns/op (wall-clock elapsed time divided by total operations across all threads).

> **What was NOT verified in this environment:**
> - **arm64 server hardware:** Weakly-ordered arm64 Dekker `SeqCst` fence cost in `TaskWaiter::wake_signal` / `block_on_waiter` and 128-byte arm64 cache-line behaviour were not measured on this `x86_64` host.
> - **Bare-metal Linux:** Numbers were captured under WSL2 (`6.18.58.1-microsoft-standard-WSL2`), not bare-metal Linux.
> - **64-thread scaling:** Benchmarked up to 16 threads (1 physical core per thread on this 16-core / 32-thread host).

### Decisions Settled

| Decision | Selected Choice | Evidence (Linux 6.18.58, `4cee072`) |
|---|---|---|
| **R6 signal locking (`object-model.md` D3.1)** | **Option B: nested `LockLevel::ThreadGroupSignal` (80) -> `LockLevel::SignalHandlers` (90)** (shared `read` on delivery, exclusive `write` on `sigaction`), paired with atomic `sh_ignored` mask on `SignalHandlers` | On shared `CLONE_SIGHAND` groups (100% delivery), Option B is **2.34x–3.37x faster** than Option A's single container lock (`44.6–60.1 ns` vs `140.4–150.0 ns` at 4–16T) because deliveries take `SignalHandlers` shared instead of serializing all sharers. With 1% `sigaction` churn, Option B stays **1.16x–1.49x faster** at 4–16T (`88.4–114.2 ns` vs `127.6–132.3 ns`). On disjoint thread groups at 16T, Option B matches Option A's minimal stub (`22.9 ns` vs `23.3 ns`, **1.02x**) with no `execve` lock-recheck-retry loop. |
| **Standard-signal (`1..=31`) queue representation** | **Bitset fast path (`pending_std` + `std_info_mask`), allocating `SignalQueueItem` only for RT signals (`32..=64`) or non-default `SigInfo`** | Eliminating table slot alloc/free + quiescence limbo churn on default-`SigInfo` standard signals cut 1T delivery from `~593–651 ns` (at commit `b22fd5d`) to `~120–161 ns`, and improved 16T disjoint throughput **14.5x** (`333.3 ns -> 22.9 ns`). |
| **Hot syscall-exit signal check** | **Lock-free `TaskAtomics` / `ThreadGroupAtomics` `pending_summary` + `blocked_mask`** | `has_deliverable_signal` (0 pending) takes **`2.22 ns`** at 1T (`450.9 M ops/s`) and scales to **`0.39 ns`** at 16T (`2.60 B ops/s`), zero locks acquired. |
| **WaitTable deferred wakes** | **Container-guarded `WaitQueue` (`LockLevel::WaitQueue`) + table-backed `DeferredPool<DeferredItem>`** | Single-thread `notify` (1 deferred `Epoll` entry) + unlocked `drain` runs in **`87.38 ns/op`** (`11.44 M ops/s`). |

### Raw Output (`4cee072`, Linux `6.18.58.1-microsoft-standard-WSL2`)

```text
rvisor-kernel-task R4/R6 Benchmarks
Host OS/arch: linux / x86_64, available_parallelism=32
Trials per config: 5 (reporting median [min..max] ns/op wall-time per total ops)

=== BENCH 1: Lock-Free Syscall-Exit Signal Check (has_deliverable_signal, 0 pending) ===
Threads  |  Median (ns)           [Min .. Max] |      M ops/s
1        |         2.22 [    2.19 ..     2.31] |       450.92
4        |         0.67 [    0.61 ..     0.69] |      1484.67
8        |         0.43 [    0.41 ..     0.57] |      2323.78
16       |         0.39 [    0.22 ..     0.39] |      2597.31

=== BENCH 2: Shared CLONE_SIGHAND (100% delivery, 0% sigaction) ===
Threads  |     Option B Nested (ns) |     Option A Single (ns) |      A/B
1        |  119.8 [113.7..124.4] |   55.3 [ 55.0.. 57.5] |    0.46x
4        |   44.6 [ 44.0.. 46.8] |  150.0 [147.1..157.3] |    3.37x
8        |   58.1 [ 49.3.. 68.4] |  146.7 [139.6..150.1] |    2.52x
16       |   60.1 [ 32.7.. 73.0] |  140.4 [ 99.4..153.1] |    2.34x

=== BENCH 3: Shared CLONE_SIGHAND (99% delivery, 1% sigaction) ===
Threads  |     Option B Nested (ns) |     Option A Single (ns) |      A/B
1        |  161.1 [146.5..180.4] |   73.2 [ 65.8.. 96.5] |    0.45x
4        |  114.2 [ 72.4..125.8] |  132.3 [120.5..154.7] |    1.16x
8        |   88.4 [ 78.8..108.1] |  131.8 [108.3..145.5] |    1.49x
16       |   94.4 [ 81.6..117.1] |  127.6 [120.2..135.7] |    1.35x

=== BENCH 4: Disjoint ThreadGroups (independent SignalHandlers, 99% deliv / 1% sigaction) ===
Threads  |     Option B Nested (ns) |     Option A Single (ns) |      A/B
1        |  119.7 [115.6..124.4] |   59.0 [ 57.7.. 62.3] |    0.49x
4        |   89.4 [ 79.8..102.9] |   68.1 [ 55.0.. 70.0] |    0.76x
8        |   43.2 [ 41.0.. 46.4] |   42.3 [ 38.9.. 44.3] |    0.98x
16       |   22.9 [ 18.2.. 24.3] |   23.3 [ 19.3.. 24.7] |    1.02x

=== BENCH 5: WaitTable Notify (1 deferred Epoll entry) + Drain (1T) ===
1T notify+drain: median 87.38 ns/op [85.95 .. 94.42] (11.44 M ops/s)
```


## Native arm64 run (issue 252, commit `7e57eda`)

Machine: Rented arm64 virtual machine, 4 vCPUs (Arm Neoverse-V1, one thread per core), 16 GiB, network block storage, Ubuntu 24.04, kernel 7.0 (cloud-vendor build), not in a container, `vm.unprivileged_userfaultfd=1`, THP `madvise`. Unprivileged user, clean checkout of `main` at `7e57eda`, `rustc 1.100.0`, nothing else running. Run by the orchestrator on request (issue 252).

Command: `timeout 900 cargo bench -p rvisor-kernel-task --bench signal_lock`

What it shows: at 4 threads on a shared `CLONE_SIGHAND` group, Option B (nested locks, the chosen design) is 2.76x-2.80x faster than Option A, and 1.47x on disjoint groups, consistent with x86-64. At 1 thread Option B costs 2.3x more than Option A on this core (about 250 ns vs 108 ns per delivery). The decision stands because signal delivery is not a single-thread hot path, but the single-thread cost of the nested path is worth trimming. Not measured: more than 4 cores.

Raw output (as posted on issue 252; checkout path replaced with `<checkout>`):

```text
   Compiling rvisor-kernel-task v0.1.0 (<checkout>/crates/rvisor-kernel-task)
    Finished `bench` profile [optimized] target(s) in 7.98s
     Running benches/signal_lock.rs (target/release/build/rvisor-kernel-task/a7d922cd56bc1aef/out/signal_lock-a7d922cd56bc1aef)
rvisor-kernel-task R4/R6 Benchmarks
Host OS/arch: linux / aarch64, available_parallelism=4
Trials per config: 5 (reporting median [min..max] ns/op wall-time per total ops)

=== BENCH 1: Lock-Free Syscall-Exit Signal Check (has_deliverable_signal, 0 pending) ===
Threads  |  Median (ns)           [Min .. Max] |      M ops/s
1        |         6.80 [    6.71 ..     6.88] |       147.11
4        |         0.06 [    0.02 ..     3.31] |     15557.85

=== BENCH 2: Shared CLONE_SIGHAND (100% delivery, 0% sigaction) ===
Threads  |     Option B Nested (ns) |     Option A Single (ns) |      A/B
1        |  252.9 [251.2..253.8] |  108.5 [108.5..109.5] |    0.43x
4        |  138.0 [131.0..146.5] |  386.9 [384.5..389.3] |    2.80x

=== BENCH 3: Shared CLONE_SIGHAND (99% delivery, 1% sigaction) ===
Threads  |     Option B Nested (ns) |     Option A Single (ns) |      A/B
1        |  245.3 [238.9..250.9] |  108.5 [107.1..109.0] |    0.44x
4        |  135.9 [132.4..152.0] |  375.0 [361.3..383.4] |    2.76x

=== BENCH 4: Disjoint ThreadGroups (independent SignalHandlers, 99% deliv / 1% sigaction) ===
Threads  |     Option B Nested (ns) |     Option A Single (ns) |      A/B
1        |  251.7 [238.2..257.3] |  108.9 [107.7..109.6] |    0.43x
4        |   83.3 [ 63.1..119.2] |  122.3 [122.1..126.3] |    1.47x

=== BENCH 5: WaitTable Notify (1 deferred Epoll entry) + Drain (1T) ===
1T notify+drain: median 176.47 ns/op [174.04 .. 177.70] (5.67 M ops/s)
```


---

## G1 Decision 2: Task Model Benchmark — Host OS Thread per Guest Thread vs Green Threads (Commit `6f035a6a`)

This section records the reproducible benchmark settling **G1 Decision 2** (`docs/roadmap/kernel.md`): **1 host OS thread per guest thread** vs **green-thread / state-machine parked tasks on a fixed worker pool (`P = 4`)**, measured in the same invocation on the same machine across `N = 1, 64, 1_000, 10_000` parked guest tasks.

- **Command:** `cargo bench -p rvisor-kernel-task --bench task_model` (3 consecutive runs to capture spread)
- **Commit:** `6f035a6a0441e5490735d827da12bd9da8e06f63`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release` optimizations)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages, 768 KiB L1d, 16 MiB L2, 96 MiB L3), 78 GiB RAM, Ubuntu Linux `6.18.58.1-microsoft-standard-WSL2` (`ulimit -u = 321670`, `kernel.threads-max = 643341`, `vm.max_map_count = 1048576`)
- **Host load average at run start:** Run 1: `15.60 14.45 12.56`; Run 2: `407.47 101.33 41.00`; Run 3: `376.28 99.94 40.88` (note: spawning/tearing down 10,000 OS threads in Bench 1 transiently spikes the 1-minute load average for subsequent back-to-back runs)
- **Exit status:** `0` on all 3 runs

> **What was NOT verified in this environment:**
> - **arm64 hardware & bare-metal Linux:** Measured on `x86_64` under WSL2 (`6.18.58.1-microsoft-standard-WSL2`), not bare-metal Linux or `aarch64`.
> - **Kernel-side OS thread memory:** `/proc/self/smaps_rollup` measures userspace RSS/PSS only; Linux kernel `task_struct` + 16 KiB kernel stack (~16–24 KiB per OS thread, or ~160–240 MiB at `N = 10,000`) is **in addition** to the measured userspace PSS below.
> - **1:1 OS threads above `N = 255` in `QuiescenceDomain` / `StopTheWorldCoordinator`:** `rvisor-kernel-table` hard-caps `QuiescenceDomain::MAX_REGISTERED_THREADS = 256` (255 guest threads + 1 coordinator thread). In Bench 1 (Memory), `os_thread_64k` and `os_thread_default` at `N = 1,000` and `N = 10,000` park on a condvar without registering a `RegisteredThread` (and both reached `10,000/10,000` threads on this host); in Benches 2–4, `os_thread` is measured up to `N = 255` and reported as `CAPPED` above that.

### 3-Run Spread Summary (`[min .. max]` across Runs 1–3 at `6f035a6a`)

#### 1. Memory per Parked Guest Task (clean child process per config, `/proc/self/smaps_rollup`)

| `N` | `table_only` dPSS (KiB) | `green_pool` (`P=4`) dPSS (KiB) | `os_thread_64k` dPSS (KiB) | `os_thread_default` (2 MiB) dPSS (KiB) | `green_pool` PSS/task | `os_thread_64k` PSS/task | `os_thread_default` dVm (MiB) |
|---:|---:|---:|---:|---:|---:|---:|---:|
| `1` | `2,116..2,134` | `2,169..2,229` | `2,129..2,162` | `2,122..2,133` | `2,169..2,229 KiB` | `2,129..2,162 KiB` | `67.4` |
| `64` | `2,106..2,166` | `2,158..2,221` | `2,858..2,921` | `2,537..2,601` | `33.72..34.70 KiB` | `44.66..45.64 KiB` | `4,226.3` |
| `1,000` | `3,028..3,084` | `3,193..3,312` | `13,486..14,077` | `13,902..13,986` | `3.19..3.31 KiB` | `13.49..14.08 KiB` | `18,338.6` |
| `10,000` | `20,170..20,202` | `20,539..20,589` | `114,973..114,996` | `114,888..114,921` | **`2.05..2.06 KiB`** | **`11.50 KiB`** | **`36,498.7`** (`17,123.7` for `64k`; `283.5` for `green_pool`) |

At `N = 10,000`, `green_pool` adds only `~369–387 KiB` total (`~38 B/task`) above `TaskTables` + `WaitTable` (`table_only`), whereas 1:1 OS threads add `+94.4 MiB` (`+9.44 KiB/task`, **5.6× total user PSS**) regardless of whether stacks are tuned to 64 KiB or left at 2 MiB (because demand-paged stacks fault only touched pages + glibc TCB/TLS; tuning stack size halves VmSize from `36.5 GiB` to `17.1 GiB`, not resident PSS).

#### 2. Round-Trip Wake Latency via `WaitTable` (2,000 samples/run, p50 / p99 in ns)

| `N_parked` | `os_thread (WaitTable)` p50 [p99] (ns) | `green_pool (idle/futex)` p50 [p99] (ns) | `green_pool (warm/nofutex)` p50 [p99] (ns) |
|---:|---:|---:|---:|
| `1` | `3,717..5,310` [`25,819..40,046`] | `29,416..36,099` [`52,359..66,756`] | **`401..451`** [`491..1,022`] |
| `64` | `3,507..5,631` [`28,464..39,404`] | `29,706..33,513` [`57,489..68,279`] | **`361..381`** [`401..1,263`] |
| `1,000` | `CAPPED (256)` | `28,404..31,239` [`54,272..57,659`] | **`360..370`** [`401..1,342`] |
| `10,000` | `CAPPED (256)` | `28,925..29,455` [`50,816..53,110`] | **`361`** [`391..521`] |

#### 3. Quiescence / Per-Syscall Overhead (median of 5 trials/run, ns/op)

| Configuration | Registered Threads | Syscall `go_offline`+`come_online`+`quiesce` (ns) | `QuiescenceDomain::advance()` scan (ns) |
|---|---:|---:|---:|
| `green_pool (P=4, any N=1..10,000)` | `4` | `4.92..5.00` | **`14.22..14.47`** |
| `os_thread (N=1)` | `1` | `4.92..4.99` | `13.09..13.87` |
| `os_thread (N=64)` | `64` | `4.91..5.06` | `38.51..52.30` (**2.7×–3.6×**) |
| `os_thread (N=255)` | `255` | `5.00..5.64` | **`155.73..179.19`** (**11×–12.4×**) |
| `os_thread (N=1,000 / 10,000)` | `CAPPED (256)` | `N/A` | `N/A` |

`QuiescenceDomain::register() + drop` (paid on every OS-thread spawn/exit; `0` for green tasks): `176.66..184.12 ns/op`.

#### 4. Stop-The-World Pause Time (30 samples/run, p50 / p99 in µs)

| `N_parked` | `os_thread (STWCoordinator)` p50 [p99] (µs) | `green_pool (P=4)` p50 [p99] (µs) | Speedup (`os / green` p50) |
|---:|---:|---:|---:|
| `1` | `101.5..133.2` [`138.1..154.8`] | `269.1..361.0` [`363.4..715.8`] | `0.37×` (4 workers vs 1 thread) |
| `64` | `10,182.2..12,021.0` [`11,660.1..14,940.7`] | **`268.8..318.7`** [`338.6..428.1`] | **`35.8×–44.7×`** |
| `255` | `37,637.5..55,522.3` [`60,051.3..81,153.1`] | **`128.3..340.0`** [`377.3..448.3`] | **`146.6×–300.8×`** |
| `1,000` | `CAPPED (256)` | **`54.8..334.3`** [`73.7..436.4`] | — |
| `10,000` | `CAPPED (256)` | **`99.8..367.8`** [`156.7..651.3`] | — |

### Decision (G1 Decision 2)

1. **Keep 1 host OS thread per guest thread for G1 and current low-thread workloads (`N <= ~64`), behind R4's narrow `WaitTable` / `PrivateOwner<Task>` <-> `ParkedOwner<Task>` boundary.**
   - At `N = 1`, 1:1 OS threads have zero scheduler complexity, slightly lower STW (`101–133 µs` vs `269–361 µs` for a 4-worker pool), and `3.5–5.6 µs` single-waiter wake latency without an idle-pool cold-wake penalty.
   - `PtracePlatform` on `x86_64` has `vcpu_thread_movable == false`, so 1:1 host threads remain required for ptrace-backed vCPUs.
2. **Adopt green-thread / state-machine parked tasks on a fixed worker pool (`P` host threads) as the target scaling architecture once high-concurrency guests or K2 arrive:**
   - **Hard scaling wall for 1:1 OS threads:** `QuiescenceDomain::MAX_REGISTERED_THREADS = 256` caps 1:1 OS threads at 255 guest tasks today. Even if raised, `QuiescenceDomain::advance()` scales linearly with registered threads (`13 ns` at `N=1` -> `156–179 ns` at `N=255` -> `~6 µs` at `N=10,000`), whereas a fixed `P = 4` pool stays constant at `14.2–14.5 ns`.
   - **Stop-the-world pause collapse:** 1:1 OS-thread STW must wake and re-park every blocked OS thread (`10.2–12.0 ms` at `N=64`, `37.6–55.5 ms` at `N=255`). Green-task STW parks only the `P = 4` worker threads and scans `alive_tasks()` (already `OwnershipState::Parked`), staying at **`0.10–0.37 ms` all the way to `N = 10,000`** (**36×–301× faster**).
   - **Memory efficiency:** At `N = 10,000`, green tasks use **`2.05–2.06 KiB/task` PSS** (`20.5 MiB` total, `+38 B/task` over `TaskTables`, `283.5 MiB` VmSize) vs **`11.50 KiB/task` user PSS** (`115 MiB` total, **5.6×** larger, `17.1–36.5 GiB` VmSize) plus ~160–240 MiB of unaccounted Linux kernel stacks for 1:1 OS threads.
   - **Wake latency:** Under active workloads (warm pool), green-task wake via `WaitTable::notify_with_inline_observer` + `resume_owner` runs in **`360–451 ns` p50** (**8×–15× faster** than an OS-thread futex wake). When the entire pool is idle, cold-waking a sleeping worker adds a host futex wake (`28–36 µs` p50), which is acceptable and can be trimmed by skipping `TaskWaiter::wake_event` when a task is green-scheduled.
   - **K2 ring-0 implication:** Platform K2 arrangement `(b)` decouples guest vCPUs from host OS threads and requires green threads by construction. This benchmark confirms `rvisor-kernel-task`'s narrow `WaitTable` + `ParkedOwner<Task>` interface supports green-task scheduling with no changes to the columnar table or syscall model.
3. **When to reopen:** Implement the green-thread worker pool in `rvisor-warden` / `rvisor-kernel-task` when either (a) a real workload requires `> 64` concurrent parked guest threads (mandatory above `255`), (b) live snapshot STW latency on multi-threaded guests (`N >= 64`) exceeds budget, or (c) K2 ring-0 / movable-vCPU multiplexing lands. Re-run on bare-metal Linux and native `arm64` when hardware is available to verify `SeqCst` fence and futex wake scaling.

### Raw Output (Run 1 of 3 at `6f035a6a`, Linux `6.18.58.1-microsoft-standard-WSL2`)

```text
rvisor-kernel-task G1 Decision 2 Benchmark: Host OS Thread vs Green Threads
Host OS/arch: linux / x86_64, available_parallelism=32, loadavg=[15.60 14.45 12.56 6/1460 2568343]
Green worker pool size: P=4, OS minimal stack: 64 KiB, QuiescenceDomain::MAX_REGISTERED_THREADS=256

=== BENCH 1: Memory per Parked Guest Task (clean child process, /proc/self/smaps_rollup) ===
Mode               |  Target |  Actual |  dRSS (KiB) |  dPSS (KiB) |    PSS/task |  dVm (MiB) | Threads | Notes
----------------------------------------------------------------------------------------------------------------------
table_only         |       1 |       1 |        2180 |        2134 |  2134.00 KiB |        1.3 |       1 | none
green_pool         |       1 |       1 |        2356 |        2198 |  2198.00 KiB |      265.4 |       5 | none
os_thread_64k      |       1 |       1 |        2320 |        2162 |  2162.00 KiB |       65.4 |       2 | none
os_thread_default  |       1 |       1 |        2256 |        2122 |  2122.00 KiB |       67.4 |       2 | none
----------------------------------------------------------------------------------------------------------------------
table_only         |      64 |      64 |        2116 |        2106 |    32.91 KiB |        1.3 |       1 | none
green_pool         |      64 |      64 |        2364 |        2192 |    34.25 KiB |      265.4 |       5 | none
os_thread_64k      |      64 |      64 |        3016 |        2858 |    44.66 KiB |     4102.3 |      65 | none
os_thread_default  |      64 |      64 |        3016 |        2537 |    39.64 KiB |     4226.3 |      65 | none
----------------------------------------------------------------------------------------------------------------------
table_only         |    1000 |    1000 |        3632 |        3084 |     3.08 KiB |        2.7 |       1 | none
green_pool         |    1000 |    1000 |        3888 |        3211 |     3.21 KiB |      266.9 |       5 | none
os_thread_64k      |    1000 |    1000 |       14160 |       13486 |    13.49 KiB |    16401.1 |    1001 | QuiescenceDomain capped at MAX_REGISTERED_THREADS=256; threads parked on condvar without RegisteredThread
os_thread_default  |    1000 |    1000 |       14156 |       13986 |    13.99 KiB |    18338.6 |    1001 | QuiescenceDomain capped at MAX_REGISTERED_THREADS=256; threads parked on condvar without RegisteredThread
----------------------------------------------------------------------------------------------------------------------
table_only         |   10000 |   10000 |       20244 |       20202 |     2.02 KiB |       19.0 |       1 | none
green_pool         |   10000 |   10000 |       20748 |       20589 |     2.06 KiB |      283.5 |       5 | none
os_thread_64k      |   10000 |   10000 |      115108 |      114975 |    11.50 KiB |    17123.7 |   10001 | QuiescenceDomain capped at MAX_REGISTERED_THREADS=256; threads parked on condvar without RegisteredThread
os_thread_default  |   10000 |   10000 |      115024 |      114895 |    11.49 KiB |    36498.7 |   10001 | QuiescenceDomain capped at MAX_REGISTERED_THREADS=256; threads parked on condvar without RegisteredThread
----------------------------------------------------------------------------------------------------------------------

=== BENCH 2: Round-Trip Wake Latency via WaitTable (2000 samples, 200 warmup) ===
Model                    | N_parked |   p50 (ns) |   p95 (ns) |   p99 (ns) |   min (ns) |   max (ns)
--------------------------------------------------------------------------------------------------
os_thread (WaitTable)    |        1 |       3717 |      14888 |      25819 |       1974 |      39705
green_pool (idle/futex)  |        1 |      29986 |      37250 |      52359 |       4318 |     104598
green_pool (warm/nofutex) |        1 |        431 |        460 |       1022 |        370 |      54343
--------------------------------------------------------------------------------------------------
os_thread (WaitTable)    |       64 |       4087 |      14919 |      29315 |        651 |     137259
green_pool (idle/futex)  |       64 |      33513 |      41979 |      68279 |       6032 |     113415
green_pool (warm/nofutex) |       64 |        361 |        391 |        401 |        310 |      13395
--------------------------------------------------------------------------------------------------
green_pool (idle/futex)  |     1000 |      29206 |      36629 |      54323 |       4478 |     745153
green_pool (warm/nofutex) |     1000 |        360 |        410 |       1342 |        311 |      33303
--------------------------------------------------------------------------------------------------
green_pool (idle/futex)  |    10000 |      28925 |      36659 |      53110 |       3336 |      74111
green_pool (warm/nofutex) |    10000 |        361 |        390 |        521 |        320 |      36208
--------------------------------------------------------------------------------------------------
Note: os_thread WaitTable wake at N=1,000 / 10,000 is blocked by QuiescenceDomain::MAX_REGISTERED_THREADS=256.

=== BENCH 3: Quiescence / Per-Syscall Overhead (median of 5 trials) ===
Configuration                      | RegThreads | SyscallCycle(ns) | advance() scan(ns)
----------------------------------------------------------------------------------------
green_pool (P=4, any N=1..10k)     |          4 |             4.93 |              14.22
os_thread (N=1 registered)         |          1 |             4.92 |              13.22
os_thread (N=64 registered)        |         64 |             5.06 |              38.77
os_thread (N=255 registered)       |        255 |             5.08 |             155.73
os_thread (N=1,000 / 10,000)       |     CAPPED |    N/A (cap=256) |      N/A (cap=256)
QuiescenceDomain::register()+drop (paid per OS thread spawn/exit; 0 for green tasks): 177.82 ns/op

=== BENCH 4: Stop-The-World Pause Time (30 samples, 5 warmup) ===
Model                          | N_parked |   p50 (us) |   p95 (us) |   p99 (us) |   min (us) |   max (us)
--------------------------------------------------------------------------------------------------------
os_thread (STWCoordinator)     |        1 |      101.5 |      124.1 |      138.1 |       34.0 |      167.9
green_pool (P=4)               |        1 |      304.0 |      370.5 |      374.2 |      150.4 |      401.8
--------------------------------------------------------------------------------------------------------
os_thread (STWCoordinator)     |       64 |    10182.2 |    11559.7 |    11660.1 |     5590.4 |    12051.0
green_pool (P=4)               |       64 |      270.4 |      331.7 |      338.6 |      191.5 |      339.3
--------------------------------------------------------------------------------------------------------
os_thread (STWCoordinator)     |      255 |    55522.3 |    77260.1 |    81153.1 |    31260.7 |    81155.6
green_pool (P=4)               |      255 |      340.0 |      435.7 |      448.3 |      169.2 |      472.5
--------------------------------------------------------------------------------------------------------
os_thread (STWCoordinator)     |     1000 |     CAPPED |     CAPPED |     CAPPED |     CAPPED |     CAPPED
green_pool (P=4)               |     1000 |      334.3 |      424.5 |      436.4 |      264.4 |      461.3
--------------------------------------------------------------------------------------------------------
os_thread (STWCoordinator)     |    10000 |     CAPPED |     CAPPED |     CAPPED |     CAPPED |     CAPPED
green_pool (P=4)               |    10000 |      367.8 |      590.4 |      651.3 |      204.8 |      798.1
--------------------------------------------------------------------------------------------------------
Note: os_thread STWCoordinator caps at N=255 (QuiescenceDomain::MAX_REGISTERED_THREADS=256, minus 1 caller slot).
```

---

## `set_blocked_mask` with the retarget check (issue 2218, commit `6d91ef16`)

What a mask change pays for offering a group-pending signal it has just blocked to the group's other sleepers (`TaskTables::set_blocked_mask` calling `retarget_group_pending`): when at least one bit is newly blocked, a `SeqCst` fence, the lookup of the task's thread group and one load of the group's pending summary. With nothing pending for the group that is all; the walk of the group's threads under the signal lock runs only when a newly blocked bit is pending, and is not measured here.

- **Command:** `cargo bench -p rvisor-kernel-task --bench signal_lock` (BENCH 6), three invocations back to back
- **Commit:** `6d91ef1659aa4393bab311f158ef88ee406ac7b3`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile
- **Machine:** shared virtual machine, Intel Xeon 6975P-C, 192 vCPUs, `x86_64`, Ubuntu 24.04, Linux `7.0.0-1017-aws`; other builds and tests were running on it (load average about 15)
- **Exit status:** `0`, three times
- **Aggregation:** 5 timed trials of 2,000,000 calls per case in one invocation, `median [min .. max]` ns per call; both cases in the same binary and the same invocation

| Case | Run 1 | Run 2 | Run 3 |
|---|---|---|---|
| same mask twice (no bit newly blocked) | 2.02 [2.01 .. 2.02] | 2.02 [2.01 .. 2.02] | 2.02 [2.00 .. 2.02] |
| block, unblock (every other call newly blocks) | 5.11 [5.11 .. 5.15] | 5.08 [5.07 .. 5.08] | 5.08 [5.07 .. 5.09] |

**Decided:** the check stays unconditional on a newly blocked bit, with no gate for a group of one thread. The alternating case costs 3.06 to 3.09 ns per call more than the same-mask case across the three runs; no case moved by more than 0.08 ns within or between runs. Half of its calls newly block, so a call that newly blocks pays about 6 ns for the check if the unblocking half costs what the same-mask call does; that split is inferred, not measured separately.

> **Not measured:** arm64, where the fence is a different instruction; a mask change with a newly blocked bit pending for the group (the lock and the walk); this code before the change, since the same-mask case is the baseline in the same binary.

### Raw Output (run 1 of 3 at `6d91ef16`, BENCH 6; BENCH 1 to 5 ran in the same invocation and are not re-recorded)

```text
rvisor-kernel-task R4/R6 Benchmarks
Host OS/arch: linux / x86_64, available_parallelism=192
Trials per config: 5 (reporting median [min..max] ns/op wall-time per total ops)

=== BENCH 6: set_blocked_mask (1T, 0 pending, two masks alternating) ===
same mask twice (no bit newly blocked)           | median 2.02 ns/op [2.01 .. 2.02]
block, unblock (every other call newly blocks)   | median 5.11 ns/op [5.11 .. 5.15]
```
