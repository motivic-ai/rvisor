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
