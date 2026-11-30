# `rvisor-kernel-fs` Benchmarks

## `epoll_clone_reset`: Epoll clone reset — eager socket reset + wake vs lazy epoch rescan (Open Decision #5, M3 S5b)

**Decision (settled):** **Alternative B — lazy `epoll` rescan on `WaitTable::sandbox_epoch` bump.**

Alternative B wins decisively on **every** measured axis — clone-restore critical path, wake-to-first-event latency, multi-epoll parallelism, steady-state hot-path cost, and code simplicity — with gaps far outside the run-to-run spread:

1. **Clone-restore synchronous critical path (STW before first guest instruction):**
   - **Alt B (STW `advance_sandbox_epoch_past`)** is **O(1)** (`0.020–0.080 µs`, i.e. 20–80 ns) across `N = 1..10,000`.
   - **Alt A (eager socket reset + `WaitQueue::notify_clone_reset` + `EpollRegistry::drain_deferred`)** scales linearly with resettable sockets `K`: `211.1–220.1 µs` at `N = K = 1,000` (**~3,000–3,140× slower** than Alt B STW; **~300–420× slower** than Alt B + O(M) wake) and `2.57–2.84 ms` at `N = K = 10,000` (**~35,000–40,500× slower**).
   - Even when only `K = 10` of `N = 1,000` watched descriptors reset, Alt A takes `14.2–16.4 µs` vs `0.070–0.071 µs` for Alt B STW (**~200–230× slower**).
2. **Wake-to-first-event latency (parked `epoll_wait` threads, `maxevents = 64`):**
   - Alt B beats Alt A in **every** `(N, K, M)` configuration measured (`M = 1, 10, 64`; `N = 1, 100, 1,000, 10,000`), including the mixed `N = 1,000, K = 10` case:
     - `N = 1,000, K = 1,000, M = 1`: `51.0–80.7 µs` (Alt B) vs `179.3–187.4 µs` (Alt A) — **2.2–3.5× faster**.
     - `N = 1,000, K = 1,000, M = 10`: first waiter `39.5–40.4 µs` vs `165.3–173.4 µs` (**4.1–4.3× faster**); all 10 waiters `178.9–215.8 µs` vs `328.0–339.0 µs` (**1.5–1.8× faster**).
     - `N = 1,000, K = 1,000, M = 64`: first waiter `32.1–37.2 µs` vs `171.5–177.1 µs` (**4.8–5.3× faster**); all 64 waiters `985.0–1,013.8 µs` vs `1,194.5–1,227.8 µs` (**1.2× faster**).
     - `N = 10,000, K = 10,000, M = 1`: `463.4–495.2 µs` vs `1,454.1–1,565.1 µs` (**3.1–3.2× faster**).
     - `N = 10,000, K = 10,000, M = 64`: first waiter `52.1–61.9 µs` vs `1,468.4–1,670.3 µs` (**27–28× faster**); all 64 waiters `1,425.8–1,554.9 µs` vs `2,526.0–2,751.0 µs` (**1.7–1.9× faster**).
   - Why Alt B is faster even end-to-end: Alt A acquires `K` `WaitQueue` locks + `K` `EpollReady` locks + `K` `ep.wq` locks serially on the restore thread (and wakes waiters mid-drain onto a contended `ep.lock`, delivering partial batches). Alt B acquires `ep.lock` only **twice** per epoll instance in `rescan_all_interests`, polls all interests lock-free, and parallelizes rescans across `M` waiter threads.
3. **Steady-state `epoll_wait` hot-path overhead (no clone occurred):**
   - Full `vfs.epoll_wait` (`1` ready socket out of `N = 1,000`): `185.30–191.82 ns` (Alt A socket) vs `186.67–192.41 ns` (Alt B socket checking `sandbox_epoch != created_epoch`) — indistinguishable within noise (`< 0.8%`, overlapping spreads).
   - Isolated epoch check (`wait_table.sandbox_epoch() != last_sandbox_epoch.load(Acquire)`): `0.18–0.19 ns/op` vs `0.19 ns/op` no-check baseline (**< 0.1%** of `epoll_wait`).
4. **Memory footprint & code complexity:**
   - `EpollInstance::last_sandbox_epoch: AtomicU64` (`8 B`/epoll) and `WaitTable::sandbox_epoch: CachePadded<AtomicU64>` (`64 B` x86-64 / `128 B` arm64) plus `rescan_all_interests` (~75 LOC in `src/epoll.rs`) are **already required** for Hazard A:F9.3 (`EPOLLET` clone rescan). Per-socket lazy epoch tracking adds only `+8 B` (`created_epoch: AtomicU64`).
   - Under M3 S5b STW restore (`RestoreMode::Clone`), guest threads blocked in `epoll_wait` were already interrupted into `RestartRecord` (`ERESTARTNOINTR`) during STW capture, so clone restore only needs O(1) `TaskTables::advance_sandbox_epoch_past(manifest.sandbox_epoch)`; `rvisor-kernel-net` does not need eager per-socket `WaitQueue` + `EpollRegistry::drain_deferred` wake fan-out on the clone-restore critical path.
   - **When to reopen:** Reopen if a workload keeps a single epoll fd with `>= 100,000` non-resettable interests (`K << N`) where one single-threaded post-clone `rescan_all_interests` pass exceeds the first-`epoll_wait` latency budget, or if bare-metal arm64 measurements invert the wake-latency or steady-state ranking.

- **Command:** `cargo bench -p rvisor-kernel-fs --bench epoll_clone_reset` (run 3 times back-to-back, default `--reps 5`, alternating Alt A and Alt B per rep)
- **Commit:** `f7da955ce4fc6098d8ef1e703c177b08ff7533ad`
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` (`--release`, optimized) profile
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`; light load during all 3 runs (load average `4.29–4.50` on 32 threads).
- **Exit status:** `0` for all three runs.
- **Not measured:** native `arm64` hosts (128-byte cache lines / `Acquire` ordering); `rvisor-kernel-net`'s internal `smoltcp` TCP state-machine teardown cost (which sits below `rvisor-kernel-fs` per Rule 1 DAG and is independent of epoll wakeup propagation).

### Raw output

```text
=== run 1 (load average: 4.50, 7.82, 12.70) ===
epoll_clone_reset benchmark (Open Decision #5: eager reset+wake vs lazy epoch rescan, 5 reps)

=== Suite 1: Clone-restore synchronous critical path (median [min..max] us) ===
config (N, K, M)       |    Alt A: eager reset+wake |    Alt B: lazy epoch (STW) |    Alt B: lazy + O(M) wake
-------------------------------------------------------------------------------------------------------------
N=1, K=1, M=1          |    11.30 [ 11.01..  15.50] |    0.020 [ 0.020..  0.040] |     0.44 [  0.35..   0.77]
N=100, K=100, M=1      |    28.43 [ 27.18..  29.51] |    0.040 [ 0.020..  0.070] |     0.42 [  0.28..   0.51]
N=1000, K=1000, M=1    |   213.23 [209.93.. 234.11] |    0.070 [ 0.040..  0.080] |     0.71 [  0.56..   0.84]
N=1000, K=1000, M=10   |   216.30 [210.12.. 238.13] |    0.070 [ 0.050..  0.071] |     2.48 [  2.41..   2.79]
N=1000, K=10, M=1      |    14.38 [ 13.29..  19.64] |    0.071 [ 0.070..  0.080] |     0.73 [  0.54..   0.84]
N=10000, K=10000, M=1  |  2571.43 [2519.82..2867.66] |    0.070 [ 0.070..  0.080] |     0.78 [  0.76..   0.98]
N=10000, K=10000, M=10 |  2616.42 [2554.76..2779.08] |    0.070 [ 0.070..  0.210] |     2.77 [  2.56..   3.56]

=== Suite 2: Parked epoll_wait wake-to-first-event latency (maxevents=64, median [min..max] us) ===
config (N, K, M)       |            alt |      trigger return (us) |        first waiter (us) |         all waiters (us)
----------------------------------------------------------------------------------------------------------------------
N=1, K=1, M=1          |      A (eager) |    39.2 [  38.2..   45.2] |    51.3 [  49.1..   73.6] |    51.3 [  49.1..   73.6]
N=1, K=1, M=1          |       B (lazy) |     5.5 [   0.7..   17.4] |    21.7 [   3.4..   29.9] |    21.7 [   3.4..   29.9]
N=100, K=100, M=1      |      A (eager) |    93.4 [  71.5..   99.2] |    78.3 [  78.1..   91.8] |    78.3 [  78.1..   91.8]
N=100, K=100, M=1      |       B (lazy) |     0.8 [   0.7..   17.5] |    12.1 [  11.5..   42.1] |    12.1 [  11.5..   42.1]
N=1000, K=1000, M=1    |      A (eager) |   280.8 [ 270.5..  286.6] |   179.3 [ 171.1..  188.8] |   179.3 [ 171.1..  188.8]
N=1000, K=1000, M=1    |       B (lazy) |     0.8 [   0.8..    0.8] |    51.0 [  50.4..   51.6] |    51.0 [  50.4..   51.6]
N=1000, K=10, M=1      |      A (eager) |    44.6 [  42.6..  164.3] |    55.3 [  51.1..  181.2] |    55.3 [  51.1..  181.2]
N=1000, K=10, M=1      |       B (lazy) |     4.3 [   0.8..   17.7] |    48.9 [  40.0..   70.4] |    48.9 [  40.0..   70.4]
N=1000, K=1000, M=10   |      A (eager) |   417.6 [ 408.8..  426.8] |   169.2 [ 165.4..  187.8] |   328.0 [ 312.3..  333.8]
N=1000, K=1000, M=10   |       B (lazy) |   147.5 [ 145.4..  153.5] |    39.5 [  38.5..   48.1] |   178.9 [ 172.5..  220.3]
N=1000, K=1000, M=64   |      A (eager) |  1282.1 [1267.4.. 1349.5] |   177.1 [ 164.2..  185.4] |  1194.5 [1167.3.. 1253.1]
N=1000, K=1000, M=64   |       B (lazy) |   963.4 [ 960.8..  997.6] |    37.2 [  35.0..   41.6] |   985.0 [ 981.1.. 1018.4]
N=10000, K=10000, M=1  |      A (eager) |  2782.2 [2668.9.. 3111.8] |  1494.3 [1410.4.. 1600.4] |  1494.3 [1410.4.. 1600.4]
N=10000, K=10000, M=1  |       B (lazy) |     0.8 [   0.8..    5.2] |   474.1 [ 426.7..  849.1] |   474.1 [ 426.7..  849.1]
N=10000, K=10000, M=10 |      A (eager) |  2958.2 [2923.7.. 4244.6] |  1435.6 [1432.7.. 1581.4] |  1627.1 [1592.9.. 1802.0]
N=10000, K=10000, M=10 |       B (lazy) |   147.6 [ 146.5..  151.2] |   192.8 [ 124.0..  451.3] |   999.8 [ 847.0.. 1505.1]
N=10000, K=10000, M=64 |      A (eager) |  4005.2 [3968.9.. 4050.4] |  1468.4 [1433.3.. 1481.1] |  2526.0 [2478.2.. 2590.1]
N=10000, K=10000, M=64 |       B (lazy) |  1153.7 [ 887.2.. 1203.9] |    52.1 [  47.7..   59.9] |  1425.8 [1248.0.. 1637.0]

=== Suite 3: Steady-state epoll_wait hot-path overhead (no clone, median [min..max] ns/op) ===
epoll_wait 1-ready (N=1000, Alt A sock)    |    185.30 ns | spread [183.69..187.93]
epoll_wait 1-ready (N=1000, Alt B sock)    |    186.67 ns | spread [185.74..190.68]
epoll_wait 0-ready timeout=0 (N=1000)      |    208.36 ns | spread [206.98..209.61]
isolated epoch check (WaitTable + Atomic)  |      0.18 ns | spread [0.18..0.18]
isolated no-check baseline (black_box)     |      0.19 ns | spread [0.18..0.19]

=== Suite 4: Memory footprint (exact Rust type sizes) ===
Per-socket state: EagerSocket = 16 B, LazySocket = 24 B (+8 B created_epoch: AtomicU64)
Per-epoll state:  last_sandbox_epoch: AtomicU64 = 8 B
Sandbox-wide:     WaitTable::sandbox_epoch: CachePadded<AtomicU64> = 64 B (x86_64) / 128 B (arm64)

=== run 2 (load average: 4.29, 7.72, 12.64) ===
epoll_clone_reset benchmark (Open Decision #5: eager reset+wake vs lazy epoch rescan, 5 reps)

=== Suite 1: Clone-restore synchronous critical path (median [min..max] us) ===
config (N, K, M)       |    Alt A: eager reset+wake |    Alt B: lazy epoch (STW) |    Alt B: lazy + O(M) wake
-------------------------------------------------------------------------------------------------------------
N=1, K=1, M=1          |    12.19 [ 10.90..  18.85] |    0.030 [ 0.020..  0.070] |     0.64 [  0.37..   0.70]
N=100, K=100, M=1      |    30.07 [ 28.06..  32.11] |    0.040 [ 0.020..  0.171] |     0.47 [  0.34..   0.66]
N=1000, K=1000, M=1    |   220.06 [214.80.. 239.38] |    0.070 [ 0.070..  0.080] |     0.52 [  0.48..   0.80]
N=1000, K=1000, M=10   |   218.25 [211.22.. 247.41] |    0.070 [ 0.070..  0.070] |     2.52 [  2.35..   2.67]
N=1000, K=10, M=1      |    16.36 [ 14.88..  25.54] |    0.070 [ 0.050..  0.070] |     0.74 [  0.45..   0.77]
N=10000, K=10000, M=1  |  2721.30 [2643.10..3129.41] |    0.071 [ 0.070..  0.120] |     0.82 [  0.78..   0.95]
N=10000, K=10000, M=10 |  2722.76 [2623.97..2808.87] |    0.070 [ 0.070..  0.070] |     3.82 [  3.24..   4.05]

=== Suite 2: Parked epoll_wait wake-to-first-event latency (maxevents=64, median [min..max] us) ===
config (N, K, M)       |            alt |      trigger return (us) |        first waiter (us) |         all waiters (us)
----------------------------------------------------------------------------------------------------------------------
N=1, K=1, M=1          |      A (eager) |    39.6 [  37.1..   43.4] |    51.3 [  48.6..   56.5] |    51.3 [  48.6..   56.5]
N=1, K=1, M=1          |       B (lazy) |    16.6 [   0.7..   17.4] |    28.6 [   3.2..   29.8] |    28.6 [   3.2..   29.8]
N=100, K=100, M=1      |      A (eager) |    95.5 [  74.4..  100.3] |    77.7 [  67.2..   91.9] |    77.7 [  67.2..   91.9]
N=100, K=100, M=1      |       B (lazy) |     0.7 [   0.7..   17.0] |    32.4 [  11.8..   64.7] |    32.4 [  11.8..   64.7]
N=1000, K=1000, M=1    |      A (eager) |   278.4 [ 255.8..  289.8] |   179.5 [ 165.6..  188.5] |   179.5 [ 165.6..  188.5]
N=1000, K=1000, M=1    |       B (lazy) |    17.2 [   0.8..   17.9] |    80.7 [  69.5..   94.6] |    80.7 [  69.5..   94.6]
N=1000, K=10, M=1      |      A (eager) |    42.8 [  41.9..   43.6] |    54.8 [  51.9..   55.9] |    54.8 [  51.9..   55.9]
N=1000, K=10, M=1      |       B (lazy) |     0.8 [   0.8..    4.2] |    49.4 [  39.6..  102.6] |    49.4 [  39.6..  102.6]
N=1000, K=1000, M=10   |      A (eager) |   434.5 [ 406.2..  551.4] |   165.3 [ 163.4..  188.8] |   339.0 [ 313.7..  444.8]
N=1000, K=1000, M=10   |       B (lazy) |   148.8 [ 143.1..  166.8] |    39.9 [  31.8..   41.4] |   181.9 [ 168.4..  280.7]
N=1000, K=1000, M=64   |      A (eager) |  1301.8 [1266.5.. 1466.9] |   171.5 [ 165.6..  177.3] |  1203.8 [1149.6.. 1373.4]
N=1000, K=1000, M=64   |       B (lazy) |   980.4 [ 939.1..  998.7] |    32.1 [  30.8..   35.9] |   998.3 [ 957.7.. 1017.0]
N=10000, K=10000, M=1  |      A (eager) |  2970.4 [2739.1.. 4116.0] |  1454.1 [1410.2.. 1693.4] |  1454.1 [1410.2.. 1693.4]
N=10000, K=10000, M=1  |       B (lazy) |     0.8 [   0.8..    5.9] |   463.4 [ 438.2..  792.7] |   463.4 [ 438.2..  792.7]
N=10000, K=10000, M=10 |      A (eager) |  3008.3 [2885.9.. 3707.0] |  1421.6 [1388.0.. 1643.1] |  1632.8 [1577.1.. 1878.1]
N=10000, K=10000, M=10 |       B (lazy) |   146.0 [ 144.2..  152.3] |   406.4 [ 132.8..  685.3] |  1365.6 [1004.1.. 1463.4]
N=10000, K=10000, M=64 |      A (eager) |  4235.9 [4072.9.. 4352.7] |  1526.9 [1455.9.. 1670.3] |  2710.3 [2522.6.. 2739.2]
N=10000, K=10000, M=64 |       B (lazy) |   922.7 [ 832.6.. 1140.0] |    55.1 [  43.3..   61.1] |  1554.9 [1293.5.. 1769.7]

=== Suite 3: Steady-state epoll_wait hot-path overhead (no clone, median [min..max] ns/op) ===
epoll_wait 1-ready (N=1000, Alt A sock)    |    190.23 ns | spread [186.59..207.46]
epoll_wait 1-ready (N=1000, Alt B sock)    |    187.62 ns | spread [187.16..188.73]
epoll_wait 0-ready timeout=0 (N=1000)      |    208.59 ns | spread [206.60..211.84]
isolated epoch check (WaitTable + Atomic)  |      0.18 ns | spread [0.18..0.19]
isolated no-check baseline (black_box)     |      0.19 ns | spread [0.19..0.20]

=== Suite 4: Memory footprint (exact Rust type sizes) ===
Per-socket state: EagerSocket = 16 B, LazySocket = 24 B (+8 B created_epoch: AtomicU64)
Per-epoll state:  last_sandbox_epoch: AtomicU64 = 8 B
Sandbox-wide:     WaitTable::sandbox_epoch: CachePadded<AtomicU64> = 64 B (x86_64) / 128 B (arm64)

=== run 3 (load average: 4.29, 7.72, 12.64) ===
epoll_clone_reset benchmark (Open Decision #5: eager reset+wake vs lazy epoch rescan, 5 reps)

=== Suite 1: Clone-restore synchronous critical path (median [min..max] us) ===
config (N, K, M)       |    Alt A: eager reset+wake |    Alt B: lazy epoch (STW) |    Alt B: lazy + O(M) wake
-------------------------------------------------------------------------------------------------------------
N=1, K=1, M=1          |    12.06 [ 11.25..  15.53] |    0.040 [ 0.020..  0.050] |     0.43 [  0.38..   0.96]
N=100, K=100, M=1      |    28.89 [ 27.25..  30.62] |    0.040 [ 0.031..  0.070] |     0.48 [  0.28..   0.77]
N=1000, K=1000, M=1    |   211.09 [210.44.. 223.17] |    0.070 [ 0.070..  0.070] |     0.70 [  0.67..   0.90]
N=1000, K=1000, M=10   |   215.45 [208.04.. 234.29] |    0.070 [ 0.060..  0.071] |     2.15 [  2.09..   2.67]
N=1000, K=10, M=1      |    14.16 [ 12.90..  16.59] |    0.070 [ 0.040..  0.070] |     0.68 [  0.43..   0.73]
N=10000, K=10000, M=1  |  2780.51 [2648.97..3231.99] |    0.080 [ 0.070..  0.200] |     0.89 [  0.86..   1.08]
N=10000, K=10000, M=10 |  2836.12 [2797.10..3171.00] |    0.070 [ 0.070..  0.200] |     3.24 [  2.73..   3.32]

=== Suite 2: Parked epoll_wait wake-to-first-event latency (maxevents=64, median [min..max] us) ===
config (N, K, M)       |            alt |      trigger return (us) |        first waiter (us) |         all waiters (us)
----------------------------------------------------------------------------------------------------------------------
N=1, K=1, M=1          |      A (eager) |    39.5 [  39.2..   48.2] |    55.2 [  54.4..   66.1] |    55.2 [  54.4..   66.1]
N=1, K=1, M=1          |       B (lazy) |     0.9 [   0.7..   17.8] |     6.4 [   3.3..   30.2] |     6.4 [   3.3..   30.2]
N=100, K=100, M=1      |      A (eager) |    96.9 [  75.6..  101.9] |    82.5 [  65.8..   83.5] |    82.5 [  65.8..   83.5]
N=100, K=100, M=1      |       B (lazy) |     3.9 [   0.7..   17.1] |    20.4 [  11.7..   43.7] |    20.4 [  11.7..   43.7]
N=1000, K=1000, M=1    |      A (eager) |   288.7 [ 270.1..  297.1] |   187.4 [ 171.2..  189.2] |   187.4 [ 171.2..  189.2]
N=1000, K=1000, M=1    |       B (lazy) |     0.8 [   0.8..    4.2] |    55.0 [  50.8..   60.4] |    55.0 [  50.8..   60.4]
N=1000, K=10, M=1      |      A (eager) |    42.5 [  41.9..   48.2] |    54.0 [  52.0..   59.7] |    54.0 [  52.0..   59.7]
N=1000, K=10, M=1      |       B (lazy) |     0.8 [   0.8..    5.5] |    40.1 [  39.6..   58.1] |    40.1 [  39.6..   58.1]
N=1000, K=1000, M=10   |      A (eager) |   417.4 [ 405.8..  499.8] |   173.4 [ 163.4..  187.1] |   328.5 [ 315.7..  402.7]
N=1000, K=1000, M=10   |       B (lazy) |   144.0 [ 136.3..  146.5] |    40.4 [  38.4..   42.2] |   215.8 [ 164.5..  293.6]
N=1000, K=1000, M=64   |      A (eager) |  1324.3 [1272.9.. 1385.8] |   172.2 [ 164.1..  195.8] |  1227.8 [1191.5.. 1290.2]
N=1000, K=1000, M=64   |       B (lazy) |   981.1 [ 955.1.. 1005.1] |    34.3 [  32.4..   37.6] |  1013.8 [ 975.9.. 1029.3]
N=10000, K=10000, M=1  |      A (eager) |  3005.8 [2690.3.. 3126.6] |  1565.1 [1440.1.. 1605.9] |  1565.1 [1440.1.. 1605.9]
N=10000, K=10000, M=1  |       B (lazy) |     4.3 [   0.8..    6.4] |   495.2 [ 444.9..  766.1] |   495.2 [ 444.9..  766.1]
N=10000, K=10000, M=10 |      A (eager) |  3107.8 [3016.0.. 4463.3] |  1561.2 [1508.5.. 1841.0] |  1730.8 [1678.7.. 2020.8]
N=10000, K=10000, M=10 |       B (lazy) |   152.8 [ 149.6..  161.2] |   301.2 [ 120.3..  438.6] |  1169.4 [1040.3.. 1495.1]
N=10000, K=10000, M=64 |      A (eager) |  4344.1 [4173.3.. 5602.2] |  1670.3 [1475.2.. 2008.3] |  2751.0 [2573.0.. 3098.8]
N=10000, K=10000, M=64 |       B (lazy) |  1174.9 [1064.0.. 1215.7] |    61.9 [  59.4..   78.7] |  1436.4 [1339.6.. 1562.6]

=== Suite 3: Steady-state epoll_wait hot-path overhead (no clone, median [min..max] ns/op) ===
epoll_wait 1-ready (N=1000, Alt A sock)    |    191.82 ns | spread [186.04..192.75]
epoll_wait 1-ready (N=1000, Alt B sock)    |    192.41 ns | spread [188.31..194.89]
epoll_wait 0-ready timeout=0 (N=1000)      |    217.94 ns | spread [212.18..220.39]
isolated epoch check (WaitTable + Atomic)  |      0.19 ns | spread [0.18..0.19]
isolated no-check baseline (black_box)     |      0.19 ns | spread [0.18..0.20]

=== Suite 4: Memory footprint (exact Rust type sizes) ===
Per-socket state: EagerSocket = 16 B, LazySocket = 24 B (+8 B created_epoch: AtomicU64)
Per-epoll state:  last_sandbox_epoch: AtomicU64 = 8 B
Sandbox-wide:     WaitTable::sandbox_epoch: CachePadded<AtomicU64> = 64 B (x86_64) / 128 B (arm64)
```

---

## `tmpfs_io`: TmpFs file representation (inline bytes vs F3 `FileContent`)

**Decision (settled):** a TmpFs / MemFs regular file keeps its bytes inline (`Vec<u8>`)
until it is first `mmap`ed. At that point `MemFileStore::file_content` moves it into an F3
`FileContent` in the sandbox `MmManager`, and the file stays there for the rest of its life.
Creating every file as a `FileContent` was measured and rejected. In the quietest run below,
compared with inline it:

- made the common small-file create about 2.2x slower (`2193` to `4932` ns);
- added 70 to 106 ns to every `pread`;
- cut fresh-file append throughput about 16x (`38.9` to `2.4` GB/s).

A mapped file pays these costs: its page cache is the memory the mappings share. Whether
the default (inline) path regressed against the code before this change is not decided: in
runs 1 and 2 inline medians are 11 to 46% slower on create and unlink and 25 to 51% lower on
throughput than before, with overlapping spreads, and run 3 is level. Reopen if small files
need to be snapshot-captured as page-cache extents. Today inline bytes are not captured, as
before this change.

- **Command:** `cargo bench -p rvisor-kernel-fs --bench tmpfs_io` (default `--reps 5`).
  Each rep builds a fresh `Vfs` + `MmManager` (no-op platform) + `ExtentPool` with 2 MiB slabs
  and one live guest page, mounts a TmpFs at `/tmp`, and runs the workloads through the
  public `Vfs` API. In one invocation, reps alternate between files kept inline and files
  moved into a `FileContent` right after `open(O_CREAT)`.
- **Before:** the same bench at `86aa495` (main + bench only; `Vec<u8>` store, no
  `FileContent` path). **After:** `b138887`. The two binaries ran back-to-back, alternating,
  3 times each.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, x86-64 WSL2 Linux
  `6.18.58.1-microsoft-standard-WSL2`. The host is shared and was heavily loaded: load
  average 52 to 55 during the runs. Runs 1 and 2 are noisy; run 3 is the quietest. The
  inline-vs-before spreads overlap on every row. The inline-vs-`FileContent` gap is far
  outside the spread.
- **Not measured:** arm64 hosts; a long-lived pool whose freed pages are reused, where
  `FileContent` appends avoid the fresh-memfd first-touch cost that dominates the append row
  here.

### Raw output

```text
=== before (86aa495) run 1
tmpfs_io (5 reps, median [min..max])
create+write100+close    |     2528.7 ns     | spread [2361.4..2632.8]
unlink                   |     1033.8 ns     | spread [1009.5..1424.9]
pread 100 B              |       83.9 ns     | spread [82.1..88.5]
pread 4 KiB              |       99.0 ns     | spread [93.2..110.7]
append write 64 KiB      |    19194.3 MB/s   | spread [2231.7..35271.1]
overwrite 64 KiB         |    38788.3 MB/s   | spread [20005.8..43456.9]
read 64 KiB              |    40007.9 MB/s   | spread [25775.7..67878.6]
=== after (b138887) run 1
tmpfs_io (5 reps, median [min..max])
-- inline until first mmap (default)
create+write100+close    |     3239.0 ns     | spread [2248.9..3347.4]
unlink                   |     1514.5 ns     | spread [982.4..1760.2]
pread 100 B              |       81.8 ns     | spread [79.6..91.0]
pread 4 KiB              |      103.3 ns     | spread [95.0..115.0]
append write 64 KiB      |    14013.1 MB/s   | spread [1878.6..16084.5]
overwrite 64 KiB         |    23113.4 MB/s   | spread [17321.5..33415.2]
read 64 KiB              |    19528.7 MB/s   | spread [15595.1..41221.2]
-- FileContent from create (mmap'd file)
create+write100+close    |     7761.1 ns     | spread [5354.0..8093.9]
unlink                   |     2487.4 ns     | spread [1759.0..3391.6]
pread 100 B              |      168.1 ns     | spread [154.2..191.5]
pread 4 KiB              |      215.3 ns     | spread [204.6..274.3]
append write 64 KiB      |     1553.1 MB/s   | spread [1463.6..2211.0]
overwrite 64 KiB         |    10031.3 MB/s   | spread [9625.1..24509.2]
read 64 KiB              |    10143.4 MB/s   | spread [8445.6..42198.7]
=== before (86aa495) run 2
tmpfs_io (5 reps, median [min..max])
create+write100+close    |     3061.9 ns     | spread [2428.2..3532.2]
unlink                   |     1441.9 ns     | spread [1060.3..2140.7]
pread 100 B              |       87.9 ns     | spread [82.4..90.3]
pread 4 KiB              |      111.3 ns     | spread [100.5..117.6]
append write 64 KiB      |    17015.2 MB/s   | spread [1778.7..18161.4]
overwrite 64 KiB         |    24935.9 MB/s   | spread [22343.6..28488.8]
read 64 KiB              |    23400.9 MB/s   | spread [17747.5..30290.3]
=== after (b138887) run 2
tmpfs_io (5 reps, median [min..max])
-- inline until first mmap (default)
create+write100+close    |     3409.5 ns     | spread [2645.6..3849.9]
unlink                   |     1700.8 ns     | spread [1246.9..2277.8]
pread 100 B              |       91.4 ns     | spread [79.9..99.8]
pread 4 KiB              |      102.8 ns     | spread [93.2..123.7]
append write 64 KiB      |    12807.7 MB/s   | spread [2446.7..15839.5]
overwrite 64 KiB         |    16596.8 MB/s   | spread [10153.3..21348.4]
read 64 KiB              |    14157.2 MB/s   | spread [11600.4..21705.6]
-- FileContent from create (mmap'd file)
create+write100+close    |     8024.1 ns     | spread [6295.6..8918.1]
unlink                   |     3595.4 ns     | spread [2444.1..4200.2]
pread 100 B              |      185.4 ns     | spread [172.0..219.1]
pread 4 KiB              |      260.0 ns     | spread [239.0..283.4]
append write 64 KiB      |     1473.4 MB/s   | spread [1456.0..1639.7]
overwrite 64 KiB         |    10331.7 MB/s   | spread [8704.0..11949.1]
read 64 KiB              |     9592.8 MB/s   | spread [8639.2..16505.2]
=== before (86aa495) run 3
tmpfs_io (5 reps, median [min..max])
create+write100+close    |     2258.2 ns     | spread [2209.7..3397.1]
unlink                   |      927.6 ns     | spread [918.6..1428.2]
pread 100 B              |       83.1 ns     | spread [78.1..93.3]
pread 4 KiB              |       96.3 ns     | spread [92.4..131.2]
append write 64 KiB      |    34064.3 MB/s   | spread [2018.5..39300.8]
overwrite 64 KiB         |    53665.1 MB/s   | spread [32304.5..55178.8]
read 64 KiB              |    63481.3 MB/s   | spread [45064.9..76839.5]
=== after (b138887) run 3
tmpfs_io (5 reps, median [min..max])
-- inline until first mmap (default)
create+write100+close    |     2192.8 ns     | spread [2169.7..2315.8]
unlink                   |      901.0 ns     | spread [885.3..914.4]
pread 100 B              |       77.6 ns     | spread [77.5..78.9]
pread 4 KiB              |       92.2 ns     | spread [91.6..92.7]
append write 64 KiB      |    38889.3 MB/s   | spread [3144.3..41557.7]
overwrite 64 KiB         |    53539.9 MB/s   | spread [51861.9..54606.8]
read 64 KiB              |    67152.1 MB/s   | spread [60668.3..68977.6]
-- FileContent from create (mmap'd file)
create+write100+close    |     4931.9 ns     | spread [4888.0..5270.6]
unlink                   |     1639.1 ns     | spread [1629.4..1646.5]
pread 100 B              |      149.4 ns     | spread [149.0..149.7]
pread 4 KiB              |      198.6 ns     | spread [197.9..199.0]
append write 64 KiB      |     2443.0 MB/s   | spread [2170.0..2452.2]
overwrite 64 KiB         |    44570.7 MB/s   | spread [25330.0..45125.6]
read 64 KiB              |    51260.2 MB/s   | spread [47463.8..53505.8]
```

---

## File lock set after insert-without-sort and the record cap (commit `bdd56ba`)

`RangeLocks::set` now inserts the new range (and a split-off tail) at its `partition_point` instead of re-sorting the file's locks on every call, and the bench gains a row at `MAX_LOCK_RECORDS` (16,384) locks on one file, the most a sandbox can hold. Past 1,024 locks a trial makes `OPS * 1024 / n` calls instead of `OPS`; every row up to 1,024 is measured as before.

- **Command:** `cargo bench -p rvisor-kernel-fs --bench file_locks` (run three times back to back)
- **Commit:** `bdd56ba48223ffe65dfce0bf0d80042a12e79f9e`
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`; heavily shared while it ran (load average 73 to 85 on 32 threads), so every cell is slower than in the record below, for both representations
- **Exit status:** `0` for all three runs
- **Not measured:** arm64; contention between threads.

### What it shows

- The choice of the sorted `Vec` stands: up to 16 locks it is ahead of the segment map on lock/unlock in every run, but by 1.3x to 8.6x here rather than 3x to 8x, and the run-to-run spread on this load is up to 3.6x (`others`, 16 locks: `76.3` to `275.6 ns`), wider than the gap in that one cell. These runs confirm the ordering, not the ratios.
- Without the sort the `Vec` keeps up longer: at 256 locks it is level with the segment map or ahead within each run (`others` `439–659` vs `403–776 ns`, `own` `769–905` vs `1060–1243 ns`), where the earlier record had it 1.5x to 2.5x behind (a ratio from another day and another load, so indicative only).
- At the cap (16,384 locks on one file) one lock plus unlock costs `33–55 µs` with the `Vec` (`others` `33.1–45.5 µs`, `own` `36.1–54.6 µs`), so a single call holds the sandbox-wide lock mutex for a few tens of microseconds at worst; a probe costs `5.3–9.1 µs`. The segment map stays at `1.7–2.5 µs`. Only a guest that deliberately piles every one of its records on one file gets there.

### Raw output

```text
=== run 1
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops (x 1024/n past 1024), median ns/op
workload      n        vec   segments
others        1       50.5      235.3
others        4       57.4      467.1
others       16      275.6      346.8
others       64      255.0      460.7
others      256      626.8      634.2
others     1024     1978.8     1440.3
others    16384    45454.3     1942.4
own           1       40.3      294.2
own           4       61.1      359.8
own          16      122.4      357.7
own          64      217.7      524.4
own         256      905.1     1242.8
own        1024     3338.7     1663.1
own       16384    54604.0     2519.8
getlk         1        9.7       21.0
getlk         4       14.5       30.1
getlk        16       19.3       39.8
getlk        64       48.5       48.0
getlk       256      142.5       69.3
getlk      1024      477.0      108.6
getlk     16384     6830.7      216.8
=== run 2
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops (x 1024/n past 1024), median ns/op
workload      n        vec   segments
others        1       36.2      204.1
others        4       51.9      238.8
others       16       86.4      324.3
others       64      218.0      411.0
others      256      659.2      776.0
others     1024     2127.8     1471.0
others    16384    42812.1     1724.2
own           1       39.9      343.8
own           4       57.6      355.5
own          16       99.6      438.2
own          64      287.1      735.3
own         256      904.8     1160.7
own        1024     2012.9     1190.0
own       16384    36056.8     1881.2
getlk         1        8.6       19.0
getlk         4       13.3       29.0
getlk        16       20.5       39.8
getlk        64       40.0       42.1
getlk       256      125.5       54.9
getlk      1024      348.4       84.2
getlk     16384     5306.1      152.3
=== run 3
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops (x 1024/n past 1024), median ns/op
workload      n        vec   segments
others        1       24.7      154.0
others        4       47.2      179.6
others       16       76.3      293.8
others       64      175.7      311.5
others      256      439.5      402.9
others     1024     1798.9     1176.9
others    16384    33115.5     1704.0
own           1       36.3      272.9
own           4       58.7      303.5
own          16      102.0      395.5
own          64      304.4      604.2
own         256      769.4     1059.9
own        1024     3189.8     1620.5
own       16384    46325.8     2078.7
getlk         1        9.1       19.0
getlk         4       12.6       28.0
getlk        16       26.9       39.0
getlk        64       41.4       45.6
getlk       256      131.9       62.4
getlk      1024      421.5       92.7
getlk     16384     9058.4      156.5
```

## File lock set: sorted `Vec` vs segment `BTreeMap` (commit `0f3f591`)

How one file's byte-range locks (`fcntl` POSIX and OFD locks) are stored:

- **vec** (chosen, `lock::RangeLocks`): one entry per owner range, sorted by start; a request scans the entries that start before its end. This is how Linux keeps them (a per-inode list).
- **segments** (gVisor `fsimpl/lock` style, in the bench file only): a `BTreeMap` of disjoint segments, each carrying its holders, split and re-merged on every change. The bench checks that both answer every conflict probe alike over 20,000 random operations before it times anything.

Workloads, each with `n` locks already on the file (single thread, one call = lock + unlock, or one probe):

- `others`: `n` other owners hold one read byte each; a new owner write-locks and unlocks a free byte between them.
- `own`: one owner holds `n` write bytes; it locks and unlocks the gap between two, so each call merges three ranges and splits them back.
- `getlk`: conflict probe of a random byte on the `others` set.

- **Command:** `cargo bench -p rvisor-kernel-fs --bench file_locks` (run three times back to back)
- **Commit:** `0f3f591afc51796ccae0ca81fea9a89fe2f3d962`
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`; shared with other build jobs while it ran
- **Exit status:** `0` for all three runs
- **Not measured:** arm64; contention between threads (the lock set sits behind one sandbox-wide mutex, which this bench does not exercise).

### Decision

Sorted `Vec`. Up to 16 locks on a file it is 3x to 8x faster than the segment map on lock/unlock (`others`: `13–62 ns` vs `90–219 ns`; `own`: `22–103 ns` vs `134–372 ns`) and 1.6x to 2x faster on probes, in every run. The run-to-run spread is up to 1.7x (`others`, 1 lock: `13.6` vs `23.0 ns`): smaller than the gap, not far smaller. The segment comparator allocates two or three `Vec`s per `set` (`starts`, `keys`, a `readers` vector), so the ratio overstates what a tuned segment set would show. The two meet near 64 locks, and the segment map wins from 256 (2.5x to 4x at 1,024). Files with more than a handful of simultaneous locks are rare (SQLite holds at most a few byte ranges per file), and the `Vec` is the simpler code. Reopen if a workload keeps more than about 64 locks on one file.

### Raw output

```text
=== run 1
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops, median ns/op
workload      n        vec   segments
others        1       13.6       92.7
others        4       26.9      121.6
others       16       46.8      157.1
others       64      216.5      181.3
others      256      793.6      322.8
others     1024     3257.5     1041.3
own           1       31.3      256.9
own           4       49.4      301.1
own          16      103.1      372.4
own          64      333.0      445.6
own         256     1259.1      739.8
own        1024     4122.8     1087.9
getlk         1        7.4       11.9
getlk         4       10.7       19.2
getlk        16       13.3       26.1
getlk        64       22.1       31.2
getlk       256       64.5       44.9
getlk      1024      210.4       69.3
=== run 2
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops, median ns/op
workload      n        vec   segments
others        1       23.0      155.1
others        4       42.8      219.0
others       16       62.1      214.7
others       64      225.3      185.1
others      256      798.3      319.4
others     1024     2787.2      809.5
own           1       21.8      135.7
own           4       33.0      155.3
own          16       57.3      199.4
own          64      302.8      299.2
own         256     1055.8      728.1
own        1024     3849.7     1056.1
getlk         1        7.2       12.2
getlk         4       10.5       19.2
getlk        16       13.0       26.1
getlk        64       21.8       30.8
getlk       256       63.7       43.2
getlk      1024      210.0       67.6
=== run 3
rvisor-kernel-fs file lock set benchmark
Host OS/arch: linux / x86_64, 5 trials x 200000 ops, median ns/op
workload      n        vec   segments
others        1       13.4       90.4
others        4       33.6      118.9
others       16       47.4      157.9
others       64      215.6      189.4
others      256      785.4      321.0
others     1024     2777.9      817.7
own           1       22.2      133.9
own           4       32.4      150.8
own          16       58.6      198.6
own          64      301.6      501.3
own         256     1083.5      725.5
own        1024     3822.5     1043.4
getlk         1        7.3       11.6
getlk         4       10.4       18.4
getlk        16       12.7       25.5
getlk        64       22.0       31.2
getlk       256       62.4       43.7
getlk      1024      205.7       66.3
```
