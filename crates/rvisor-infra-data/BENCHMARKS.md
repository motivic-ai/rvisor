# `rvisor-infra-data` Benchmarks

## `RVDT` v1 server vs `RVRP` v2 (`rvisor_rpc::RvrpServer`) — roadmap decision 4

**Decision: stay on `RVDT` v1.** `RvrpServer` with the PR #231 hooks was not shown level with the
current server on any row of this bench: long-poll wakeups lose in all 12 same-trial pairs, and three
more rows lose in 11 of 12 by small margins. The gate for moving is "level on every row" of this
command. The `RVRP` handler (`src/rpc.rs`, `DataRpcServer`) stays in the crate, tested by
`tests/rvrp.rs`, so it can be re-measured; issue #321 asks `rvisor-rpc` for the hook that removes the
parked-path hops.

- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test rvrp_bench -- --ignored --nocapture --test-threads=1
  ```
  (`RVRP_BENCH_TRIALS=<n>` and `RVRP_BENCH_CASE=<substring>` narrow a run. Builds after `2a70125` print
  their commit; the two logs below predate that.)
- **Commit:** `794bc906d1e0814937b86afd2416412acb38d48f` (branch `data-rvrp`: PR #248 at `fbdce1a` merged with PR #231 at `b42017a`). The logs do not record it. How I know: `794bc90` was committed at 12:19:17 and the bench was built in the same command. Both runs then printed `Finished ... in 0.03s` with no `Compiling` line, so cargo found the sources unchanged. They ended at 12:20:31 and 12:21:33, and the next commit, which carried the next source change, is 12:24:34.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` goes to the WSL2 VHDX, not real NVMe. Shared host: other agents were building and benchmarking; 1-minute load average 15–25 at the start and end of the recorded runs (32 logical CPUs).
- **What runs:** both servers in-process over identical fresh `DataService`s (in-memory, or `LocalWalDataLog` `WalFdatasyncGroupCommit` for the durable cases) on `127.0.0.1:0`. Both clients have the same shape (blocking socket, `BufWriter` pipelining, one reused receive buffer), so the difference is server runtime + framing. Each trial runs every variant back to back and rotates their order; 6 trials per run, two runs back to back.
  - `RVDT`: the current `DataServer` (thread per connection, complete-frame-gated pipelined flush, in-connection durable bursts).
  - `RVRP`: `RvrpServer` + `DataRpcHandler`. Hot calls run inline in `handle_unary_async`. Calls that may block (durable, long-poll, lock, future, catalog) are parked and run in order on one worker thread per connection, which coalesces consecutive durable writes into one group-commit wait (`dispatch_durable_burst`) and finishes the responders.
  - `RVRP-inline` (durable cases only): same, but burst-eligible durable writes run inline on the event loop, blocking it for their own group-commit wait (no parking, no hop, no burst).

### Summary (run A = first log, run B = second; ratio = variant / `RVDT` within the same trial, median = mean of the middle two of 6)

| Workload | `RVDT` rate, both runs | `RVRP` / `RVDT`, run A | `RVRP` / `RVDT`, run B | `RVRP` below `RVDT` | Reading |
|---|---:|---|---|---:|---|
| `DictGet` 64 B, 16c, B=64, mem (keys/s) | 8.46–23.05 M | 0.52–1.29 (med 0.91) | 0.78–1.83 (med 0.93) | 9/12 | spread far wider than the gap: undecided |
| `DictGet` 64 B, 1c, P=1, mem (ops/s) | 10,960–40,881 | 0.91–0.97 (med 0.92) | 0.87–1.05 (med 0.96) | 11/12 | probable small loss (lost all 6 of run A) |
| `RingAppend` 64 B, 1c, B=1024, pipe=8, mem (msgs/s) | 14.94–19.73 M | 0.88–1.00 (med 0.94) | 0.90–1.01 (med 0.99) | 11/12 | probable small loss (never ahead in run A) |
| `CounterAdd` 16c, P=16, WAL `fdatasync` (ops/s) | 77,698–143,090 | 0.77–1.30 (med 0.83) | 0.53–0.91 (med 0.85) | 11/12 | not shown level: 0.53–1.30 against a gap of about 0.15 |
| `CounterAdd` 16c, P=1, WAL `fdatasync` (ops/s) | 3,046–8,862 | 0.83–0.99 (med 0.89) | 0.60–1.22 (med 1.04) | 9/12 | undecided |
| `RingFetch` long-poll wake, 1c (wakes/s) | 5,033–7,555 | 0.84–0.96 (med 0.86) | 0.71–0.93 (med 0.84) | **12/12** | **loss** |
| `CounterAdd` 16c, P=16, `RVRP-inline` | | 0.04–0.08 (med 0.07) | 0.05–0.09 (med 0.06) | 12/12 | no burst without parking |
| `CounterAdd` 16c, P=1, `RVRP-inline` | | 0.73–1.02 (med 0.93) | 1.00–1.56 (med 1.09) | 6/12 | undecided |

The printed `median` in the raw output below is the upper middle value (`ratios[len / 2]`), a bug fixed after these runs. The medians in this table are recomputed from the per-trial rates in the raw output.

Reading it:

- **Long-poll wake is the solid loss:** `RVRP` is behind in all 12 trials, p50 wake latency 157.9–200.6 µs vs `RVDT` 80.5–181.6 µs. The waiting worker thread finishes the parked responder, which wakes the event loop to write the reply. That is one cross-thread hop the `RVDT` connection thread, which writes its own reply, does not pay.
- **`CounterAdd` P=16 durable is not shown level.** `RVRP` is behind in 11 of 12 trials, medians 0.83 / 0.85, but the per-trial ratios span 0.53–1.30, so the size of the gap is not settled. The likely cost is the parked path's two hops per wave (event loop → worker, worker → event loop).
- **Parking cannot be skipped with today's hooks.** `RVRP-inline` loses the burst and falls to 0.04–0.09× at P=16. A burst needs the whole read chunk before committing, and `rvisor-rpc` runs `flush_durable_batch` only when a durable call in the chunk returned `Ready`. Issue #321 asks for that hook to run for parked durable calls too.
- **Not explained:** one earlier run (commit `c6931dc`, before the harness was made panic-safe) hung in `CounterAdd` P=16 on the `RVRP` side: all 16 client threads had exited and the harness waited on its barrier, so some client failed but its message was lost. A later 42-trial soak of that case and the 12 trials here did not reproduce it; the soak output was not kept. Treat it as open.
- **Not verified here:** bare-metal NVMe `fdatasync`, an idle host, arm64, TLS, Unix sockets (TCP loopback only), more than 16 connections.

### Raw output, run A (`794bc90`, first)

```text
=== rvisor-infra-data: RVDT v1 DataServer vs RVRP v2 RvrpServer (same run) ===
--- trial 1/6 ---
  DictGet 64B 16c B=64 mem               RVDT            18992769 keys/s  p50=    23.5us p99=    183.8us
  DictGet 64B 16c B=64 mem               RVRP             9864919 keys/s  p50=    25.2us p99=    231.3us
  DictGet 64B 1c P=1 mem                 RVDT               11168 ops/s   p50=    86.5us p99=    139.1us
  DictGet 64B 1c P=1 mem                 RVRP               10236 ops/s   p50=    93.8us p99=    153.8us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            17842853 msgs/s  p50=   426.3us p99=    765.1us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            15968706 msgs/s  p50=   495.7us p99=    659.6us
  CounterAdd 16c P=16 fdatasync          RVDT              125256 ops/s   p50=  1876.5us p99=   5812.5us
  CounterAdd 16c P=16 fdatasync          RVRP              105982 ops/s   p50=  2119.8us p99=   4845.8us
  CounterAdd 16c P=16 fdatasync          RVRP-inline        10403 ops/s   p50= 24389.2us p99=  39697.6us
  CounterAdd 16c P=1 fdatasync           RVDT                8806 ops/s   p50=  1730.3us p99=   2757.3us
  CounterAdd 16c P=1 fdatasync           RVRP                7371 ops/s   p50=  1867.5us p99=   7582.6us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         8539 ops/s   p50=  1749.7us p99=   3690.3us
  RingFetch long-poll wake 1c            RVDT                5033 wakes/s p50=   181.6us p99=    537.5us
  RingFetch long-poll wake 1c            RVRP                4768 wakes/s p50=   200.6us p99=    409.2us
--- trial 2/6 ---
  DictGet 64B 16c B=64 mem               RVRP            12436112 keys/s  p50=    35.8us p99=    196.3us
  DictGet 64B 16c B=64 mem               RVDT             9673231 keys/s  p50=   116.2us p99=    189.8us
  DictGet 64B 1c P=1 mem                 RVRP               13446 ops/s   p50=    88.7us p99=    161.1us
  DictGet 64B 1c P=1 mem                 RVDT               13901 ops/s   p50=    81.6us p99=    144.1us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            18506960 msgs/s  p50=   410.8us p99=    803.1us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            19491504 msgs/s  p50=   408.2us p99=    609.1us
  CounterAdd 16c P=16 fdatasync          RVRP               97922 ops/s   p50=  1977.8us p99=   8649.6us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         9029 ops/s   p50= 27982.7us p99=  37446.6us
  CounterAdd 16c P=16 fdatasync          RVDT              127909 ops/s   p50=  1671.1us p99=   5742.2us
  CounterAdd 16c P=1 fdatasync           RVRP                6716 ops/s   p50=  1904.2us p99=  10519.1us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         7091 ops/s   p50=  1758.1us p99=   8939.9us
  CounterAdd 16c P=1 fdatasync           RVDT                8046 ops/s   p50=  1636.0us p99=   5102.9us
  RingFetch long-poll wake 1c            RVRP                5602 wakes/s p50=   173.6us p99=    259.2us
  RingFetch long-poll wake 1c            RVDT                6599 wakes/s p50=   148.5us p99=    220.8us
--- trial 3/6 ---
  DictGet 64B 16c B=64 mem               RVDT             8573873 keys/s  p50=   118.1us p99=    180.0us
  DictGet 64B 16c B=64 mem               RVRP             7741758 keys/s  p50=   130.0us p99=    200.8us
  DictGet 64B 1c P=1 mem                 RVDT               11587 ops/s   p50=    83.5us p99=    141.5us
  DictGet 64B 1c P=1 mem                 RVRP               10582 ops/s   p50=    89.9us p99=    155.9us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            14937487 msgs/s  p50=   506.4us p99=    955.8us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            13990172 msgs/s  p50=   552.9us p99=    941.4us
  CounterAdd 16c P=16 fdatasync          RVRP-inline        10219 ops/s   p50= 24795.2us p99=  32365.3us
  CounterAdd 16c P=16 fdatasync          RVDT              130883 ops/s   p50=  1764.3us p99=   6396.4us
  CounterAdd 16c P=16 fdatasync          RVRP              103222 ops/s   p50=  2038.4us p99=   8439.3us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         8412 ops/s   p50=  1817.5us p99=   2914.8us
  CounterAdd 16c P=1 fdatasync           RVDT                8448 ops/s   p50=  1801.2us p99=   3980.3us
  CounterAdd 16c P=1 fdatasync           RVRP                8350 ops/s   p50=  1820.6us p99=   3532.0us
  RingFetch long-poll wake 1c            RVDT                5802 wakes/s p50=   170.8us p99=    263.1us
  RingFetch long-poll wake 1c            RVRP                5543 wakes/s p50=   172.0us p99=    276.6us
--- trial 4/6 ---
  DictGet 64B 16c B=64 mem               RVRP            11647542 keys/s  p50=    68.1us p99=    209.6us
  DictGet 64B 16c B=64 mem               RVDT            13096644 keys/s  p50=    27.8us p99=    174.7us
  DictGet 64B 1c P=1 mem                 RVRP               10103 ops/s   p50=    94.2us p99=    159.4us
  DictGet 64B 1c P=1 mem                 RVDT               10960 ops/s   p50=    89.5us p99=    146.3us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            19075672 msgs/s  p50=   409.2us p99=    717.5us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            19107320 msgs/s  p50=   412.8us p99=    821.3us
  CounterAdd 16c P=16 fdatasync          RVDT              126888 ops/s   p50=  1956.7us p99=   2663.8us
  CounterAdd 16c P=16 fdatasync          RVRP              110664 ops/s   p50=  2077.5us p99=   4274.1us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         8057 ops/s   p50= 30042.2us p99=  52610.0us
  CounterAdd 16c P=1 fdatasync           RVDT                8179 ops/s   p50=  1897.8us p99=   3045.3us
  CounterAdd 16c P=1 fdatasync           RVRP                7892 ops/s   p50=  1959.4us p99=   3521.3us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         5986 ops/s   p50=  2604.6us p99=   4865.8us
  RingFetch long-poll wake 1c            RVRP                5779 wakes/s p50=   166.9us p99=    261.4us
  RingFetch long-poll wake 1c            RVDT                6751 wakes/s p50=   145.7us p99=    214.2us
--- trial 5/6 ---
  DictGet 64B 16c B=64 mem               RVDT             9316687 keys/s  p50=   118.6us p99=    193.5us
  DictGet 64B 16c B=64 mem               RVRP             9514158 keys/s  p50=   112.4us p99=    204.1us
  DictGet 64B 1c P=1 mem                 RVDT               11931 ops/s   p50=    80.5us p99=    136.2us
  DictGet 64B 1c P=1 mem                 RVRP               11018 ops/s   p50=    87.5us p99=    148.4us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            19728007 msgs/s  p50=   395.0us p99=    635.9us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            19074557 msgs/s  p50=   405.6us p99=    684.9us
  CounterAdd 16c P=16 fdatasync          RVRP              106114 ops/s   p50=  2113.7us p99=   5776.2us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         9079 ops/s   p50= 27881.5us p99=  31926.0us
  CounterAdd 16c P=16 fdatasync          RVDT              130355 ops/s   p50=  1884.4us p99=   2711.5us
  CounterAdd 16c P=1 fdatasync           RVRP                7825 ops/s   p50=  1914.6us p99=   3695.2us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         8461 ops/s   p50=  1835.5us p99=   2953.7us
  CounterAdd 16c P=1 fdatasync           RVDT                8305 ops/s   p50=  1836.3us p99=   2912.7us
  RingFetch long-poll wake 1c            RVDT                6804 wakes/s p50=   139.7us p99=    242.6us
  RingFetch long-poll wake 1c            RVRP                5716 wakes/s p50=   166.2us p99=    297.0us
--- trial 6/6 ---
  DictGet 64B 16c B=64 mem               RVRP             7810456 keys/s  p50=   127.6us p99=    196.3us
  DictGet 64B 16c B=64 mem               RVDT             8473242 keys/s  p50=   119.9us p99=    188.8us
  DictGet 64B 1c P=1 mem                 RVRP               10652 ops/s   p50=    90.0us p99=    153.6us
  DictGet 64B 1c P=1 mem                 RVDT               11153 ops/s   p50=    86.6us p99=    137.6us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            15448675 msgs/s  p50=   500.6us p99=   1007.7us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            17636451 msgs/s  p50=   446.0us p99=    684.9us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         4128 ops/s   p50= 42478.4us p99= 147109.3us
  CounterAdd 16c P=16 fdatasync          RVDT               97163 ops/s   p50=  2547.4us p99=   4164.7us
  CounterAdd 16c P=16 fdatasync          RVRP              126560 ops/s   p50=  1833.9us p99=   3539.1us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         6924 ops/s   p50=  1641.4us p99=   6211.1us
  CounterAdd 16c P=1 fdatasync           RVDT                8862 ops/s   p50=  1736.5us p99=   3078.5us
  CounterAdd 16c P=1 fdatasync           RVRP                7418 ops/s   p50=  1991.3us p99=   4366.7us
  RingFetch long-poll wake 1c            RVRP                5125 wakes/s p50=   189.8us p99=    301.2us
  RingFetch long-poll wake 1c            RVDT                5879 wakes/s p50=   168.5us p99=    256.0us
--- summary over 6 trials: min-max rate; ratio = variant/RVDT within each trial ---
  DictGet 64B 16c B=64 mem               RVDT            8473242-18992769    keys/s
  DictGet 64B 16c B=64 mem               RVRP            7741758-12436112    keys/s  ratio 0.52-1.29 (median 0.92)
  DictGet 64B 1c P=1 mem                 RVDT              10960-13901       ops/s
  DictGet 64B 1c P=1 mem                 RVRP              10103-13446       ops/s   ratio 0.91-0.97 (median 0.92)
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT           14937487-19728007    msgs/s
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP           13990172-19075672    msgs/s  ratio 0.88-1.00 (median 0.95)
  CounterAdd 16c P=16 fdatasync          RVDT              97163-130883      ops/s
  CounterAdd 16c P=16 fdatasync          RVRP              97922-126560      ops/s   ratio 0.77-1.30 (median 0.85)
  CounterAdd 16c P=16 fdatasync          RVRP-inline        4128-10403       ops/s   ratio 0.04-0.08 (median 0.07)
  CounterAdd 16c P=1 fdatasync           RVDT               8046-8862        ops/s
  CounterAdd 16c P=1 fdatasync           RVRP               6716-8350        ops/s   ratio 0.83-0.99 (median 0.94)
  CounterAdd 16c P=1 fdatasync           RVRP-inline        5986-8539        ops/s   ratio 0.73-1.02 (median 0.97)
  RingFetch long-poll wake 1c            RVDT               5033-6804        wakes/s
  RingFetch long-poll wake 1c            RVRP               4768-5779        wakes/s ratio 0.84-0.96 (median 0.87)
```

### Raw output, run B (`794bc90`, back to back)

```text
=== rvisor-infra-data: RVDT v1 DataServer vs RVRP v2 RvrpServer (same run) ===
--- trial 1/6 ---
  DictGet 64B 16c B=64 mem               RVDT            23046423 keys/s  p50=    19.1us p99=    131.0us
  DictGet 64B 16c B=64 mem               RVRP            17948451 keys/s  p50=    20.7us p99=    146.1us
  DictGet 64B 1c P=1 mem                 RVDT               12180 ops/s   p50=    85.0us p99=    146.4us
  DictGet 64B 1c P=1 mem                 RVRP               10578 ops/s   p50=    90.2us p99=    158.1us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            19183256 msgs/s  p50=   408.5us p99=    792.4us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            19180085 msgs/s  p50=   402.9us p99=    789.6us
  CounterAdd 16c P=16 fdatasync          RVDT              143090 ops/s   p50=  1707.6us p99=   2661.8us
  CounterAdd 16c P=16 fdatasync          RVRP              129827 ops/s   p50=  1777.6us p99=   3716.9us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         7346 ops/s   p50= 25673.8us p99=  54771.8us
  CounterAdd 16c P=1 fdatasync           RVDT                7560 ops/s   p50=  2032.8us p99=   3534.5us
  CounterAdd 16c P=1 fdatasync           RVRP                7539 ops/s   p50=  1963.3us p99=   5014.6us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         8250 ops/s   p50=  1890.2us p99=   3218.5us
  RingFetch long-poll wake 1c            RVDT                7027 wakes/s p50=   139.9us p99=    219.0us
  RingFetch long-poll wake 1c            RVRP                5785 wakes/s p50=   166.3us p99=    267.1us
--- trial 2/6 ---
  DictGet 64B 16c B=64 mem               RVRP             7910086 keys/s  p50=   127.0us p99=    190.7us
  DictGet 64B 16c B=64 mem               RVDT             8492926 keys/s  p50=   118.7us p99=    181.9us
  DictGet 64B 1c P=1 mem                 RVRP               10940 ops/s   p50=    87.6us p99=    145.7us
  DictGet 64B 1c P=1 mem                 RVDT               11061 ops/s   p50=    86.5us p99=    139.5us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            18849293 msgs/s  p50=   414.5us p99=    661.7us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            18925897 msgs/s  p50=   420.4us p99=    809.3us
  CounterAdd 16c P=16 fdatasync          RVRP              109477 ops/s   p50=  2130.2us p99=   4294.6us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         8693 ops/s   p50= 28884.1us p99=  34376.4us
  CounterAdd 16c P=16 fdatasync          RVDT              133636 ops/s   p50=  1830.0us p99=   2392.7us
  CounterAdd 16c P=1 fdatasync           RVRP                7995 ops/s   p50=  1933.2us p99=   3521.9us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         8012 ops/s   p50=  1963.5us p99=   2541.7us
  CounterAdd 16c P=1 fdatasync           RVDT                7328 ops/s   p50=  1885.9us p99=   5433.2us
  RingFetch long-poll wake 1c            RVRP                5923 wakes/s p50=   157.9us p99=    284.6us
  RingFetch long-poll wake 1c            RVDT                6802 wakes/s p50=   140.6us p99=    228.3us
--- trial 3/6 ---
  DictGet 64B 16c B=64 mem               RVDT             8771439 keys/s  p50=   115.7us p99=    172.5us
  DictGet 64B 16c B=64 mem               RVRP             8149259 keys/s  p50=   125.4us p99=    207.6us
  DictGet 64B 1c P=1 mem                 RVDT               10967 ops/s   p50=    86.8us p99=    141.8us
  DictGet 64B 1c P=1 mem                 RVRP               10704 ops/s   p50=    90.1us p99=    150.2us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            18814075 msgs/s  p50=   408.3us p99=    722.9us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            18611777 msgs/s  p50=   416.2us p99=    737.1us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         4337 ops/s   p50= 57513.7us p99=  96831.8us
  CounterAdd 16c P=16 fdatasync          RVDT               89160 ops/s   p50=  2361.9us p99=   8541.4us
  CounterAdd 16c P=16 fdatasync          RVRP               47643 ops/s   p50=  3659.6us p99=  15032.1us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         4751 ops/s   p50=  2506.7us p99=  13907.5us
  CounterAdd 16c P=1 fdatasync           RVDT                3046 ops/s   p50=  3719.3us p99=  16961.5us
  CounterAdd 16c P=1 fdatasync           RVRP                3593 ops/s   p50=  3051.4us p99=  17523.6us
  RingFetch long-poll wake 1c            RVDT                7555 wakes/s p50=    80.5us p99=    627.4us
  RingFetch long-poll wake 1c            RVRP                5344 wakes/s p50=   196.2us p99=    352.6us
--- trial 4/6 ---
  DictGet 64B 16c B=64 mem               RVRP            20781874 keys/s  p50=    21.2us p99=    179.2us
  DictGet 64B 16c B=64 mem               RVDT            11351831 keys/s  p50=    20.6us p99=    150.8us
  DictGet 64B 1c P=1 mem                 RVRP               42883 ops/s   p50=    18.3us p99=    109.1us
  DictGet 64B 1c P=1 mem                 RVDT               40881 ops/s   p50=    16.7us p99=    127.9us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            16204378 msgs/s  p50=   454.1us p99=    969.4us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            16082347 msgs/s  p50=   477.8us p99=    816.8us
  CounterAdd 16c P=16 fdatasync          RVDT               77698 ops/s   p50=  2595.4us p99=   7498.2us
  CounterAdd 16c P=16 fdatasync          RVRP               63462 ops/s   p50=  3014.5us p99=  11161.2us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         7036 ops/s   p50= 34599.8us p99=  60030.2us
  CounterAdd 16c P=1 fdatasync           RVDT                7478 ops/s   p50=  2074.9us p99=   4835.5us
  CounterAdd 16c P=1 fdatasync           RVRP                4474 ops/s   p50=  2383.5us p99=  20882.5us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         7767 ops/s   p50=  1978.1us p99=   3521.9us
  RingFetch long-poll wake 1c            RVRP                5393 wakes/s p50=   180.1us p99=    270.4us
  RingFetch long-poll wake 1c            RVDT                5812 wakes/s p50=   171.6us p99=    234.3us
--- trial 5/6 ---
  DictGet 64B 16c B=64 mem               RVDT            18493450 keys/s  p50=    19.5us p99=    151.1us
  DictGet 64B 16c B=64 mem               RVRP            16648869 keys/s  p50=    20.5us p99=    140.4us
  DictGet 64B 1c P=1 mem                 RVDT               11403 ops/s   p50=    84.3us p99=    139.5us
  DictGet 64B 1c P=1 mem                 RVRP               10314 ops/s   p50=    93.1us p99=    162.5us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            19155469 msgs/s  p50=   410.5us p99=    616.5us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            17313949 msgs/s  p50=   441.7us p99=    911.0us
  CounterAdd 16c P=16 fdatasync          RVRP              104660 ops/s   p50=  2181.0us p99=   4553.7us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         5642 ops/s   p50= 37812.7us p99=  70703.3us
  CounterAdd 16c P=16 fdatasync          RVDT              118386 ops/s   p50=  2094.1us p99=   2912.7us
  CounterAdd 16c P=1 fdatasync           RVRP                6250 ops/s   p50=  2127.7us p99=   8360.4us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         8081 ops/s   p50=  1856.0us p99=   3000.4us
  CounterAdd 16c P=1 fdatasync           RVDT                8088 ops/s   p50=  1876.0us p99=   2663.5us
  RingFetch long-poll wake 1c            RVDT                6797 wakes/s p50=   144.2us p99=    216.6us
  RingFetch long-poll wake 1c            RVRP                5790 wakes/s p50=   166.6us p99=    260.9us
--- trial 6/6 ---
  DictGet 64B 16c B=64 mem               RVRP             7816272 keys/s  p50=   127.4us p99=    198.2us
  DictGet 64B 16c B=64 mem               RVDT             8459934 keys/s  p50=   119.2us p99=    182.5us
  DictGet 64B 1c P=1 mem                 RVRP               11034 ops/s   p50=    87.1us p99=    148.6us
  DictGet 64B 1c P=1 mem                 RVDT               11672 ops/s   p50=    82.4us p99=    140.8us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP            18108538 msgs/s  p50=   420.5us p99=    813.7us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT            18568910 msgs/s  p50=   412.3us p99=    952.9us
  CounterAdd 16c P=16 fdatasync          RVRP-inline         7831 ops/s   p50= 31837.9us p99=  41465.5us
  CounterAdd 16c P=16 fdatasync          RVDT              105372 ops/s   p50=  2187.9us p99=   4781.1us
  CounterAdd 16c P=16 fdatasync          RVRP               94921 ops/s   p50=  2323.7us p99=   5407.3us
  CounterAdd 16c P=1 fdatasync           RVRP-inline         6122 ops/s   p50=  2237.5us p99=   8016.5us
  CounterAdd 16c P=1 fdatasync           RVDT                5296 ops/s   p50=  2351.8us p99=  10138.7us
  CounterAdd 16c P=1 fdatasync           RVRP                6458 ops/s   p50=  2164.0us p99=   5401.0us
  RingFetch long-poll wake 1c            RVRP                5589 wakes/s p50=   171.5us p99=    269.8us
  RingFetch long-poll wake 1c            RVDT                6707 wakes/s p50=   145.4us p99=    212.7us
--- summary over 6 trials: min-max rate; ratio = variant/RVDT within each trial ---
  DictGet 64B 16c B=64 mem               RVDT            8459934-23046423    keys/s
  DictGet 64B 16c B=64 mem               RVRP            7816272-20781874    keys/s  ratio 0.78-1.83 (median 0.93)
  DictGet 64B 1c P=1 mem                 RVDT              10967-40881       ops/s
  DictGet 64B 1c P=1 mem                 RVRP              10314-42883       ops/s   ratio 0.87-1.05 (median 0.98)
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT           16082347-19183256    msgs/s
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP           16204378-19180085    msgs/s  ratio 0.90-1.01 (median 1.00)
  CounterAdd 16c P=16 fdatasync          RVDT              77698-143090      ops/s
  CounterAdd 16c P=16 fdatasync          RVRP              47643-129827      ops/s   ratio 0.53-0.91 (median 0.88)
  CounterAdd 16c P=16 fdatasync          RVRP-inline        4337-8693        ops/s   ratio 0.05-0.09 (median 0.07)
  CounterAdd 16c P=1 fdatasync           RVDT               3046-8088        ops/s
  CounterAdd 16c P=1 fdatasync           RVRP               3593-7995        ops/s   ratio 0.60-1.22 (median 1.09)
  CounterAdd 16c P=1 fdatasync           RVRP-inline        4751-8250        ops/s   ratio 1.00-1.56 (median 1.09)
  RingFetch long-poll wake 1c            RVDT               5812-7555        wakes/s
  RingFetch long-poll wake 1c            RVRP               5344-5923        wakes/s ratio 0.71-0.93 (median 0.85)
```

## Environment

- **Commit:** `222bcdfa7e2574645fad32706144f04cc676b11d`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (`opt-level = 3`)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64, 96 MiB L3), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2` (virtualized WSL2 guest; shared host)
- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1
  ```

## Summary (3 back-to-back runs over TCP loopback `127.0.0.1`)

| Benchmark | Min | Max | Notes |
|---|---:|---:|---|
| Ring append (`durable=false`, 64 B, batch=1024, pipe=8) | 17,072,725 msgs/s | 18,230,646 msgs/s | 1,042.0–1,112.7 MiB/s (>17× the 1M msgs/s target) |
| Ring fetch (`durable=false`, 64 B) | 11,584,070 msgs/s | 13,466,804 msgs/s | 2,097,152 msgs fetched per run |
| Ring append (`durable=false`, 1024 B, batch=256, pipe=8) | 1,588,822 msgs/s | 1,742,817 msgs/s | 1,551.6–1,702.0 MiB/s |
| Ring fetch (`durable=false`, 1024 B) | 1,442,715 msgs/s | 1,660,511 msgs/s | 2,097,152 msgs fetched per run |
| Queue put+get single-reader (64 B, batch=256) | 1,382,388 msgs/s | 1,455,145 msgs/s | Zero claim-map / visibility-timer overhead |
| Queue put+get+ack multi-reader (64 B, batch=256) | 878,743 msgs/s | 953,890 msgs/s | Single-reader fast path is **1.53×–1.57×** faster |
| Dict put (`durable=false`, 64 B, batch=64) | 642,352 keys/s | 750,653 keys/s | Keyed wyhash-style `FastBuildHasher` + per-object `RwLock` |
| Dict get (`durable=false`, 64 B, batch=64) | 742,340 keys/s | 796,677 keys/s | Zero-copy inline wire encoding with pre-write frame-bound checks |
| Dict put (`durable=true` WAL `fdatasync`, 64 B, batch=64) | 22,567 keys/s | 52,965 keys/s | Single client, synchronous WSL2 VHDX `fdatasync` |
| Counter add (`durable=false`, unary 1-RTT) | 13,550 ops/s | 13,802 ops/s | Single-thread sequential loopback RTT |
| Counter add (`durable=true` WAL `fdatasync`, 1-thread) | 699 ops/s | 891 ops/s | Serialized by 1 `fdatasync` per RTT (zero coalescing delay for 1c) |
| Counter add (`durable=true` WAL `fdatasync`, 16-thread group-commit) | 5,237 ops/s | 6,583 ops/s | **6.80×–9.42×** coalescing speedup over 1-thread (up from 4.78×–5.79× prior baseline) |
| Lock acquire+release (`InMemory` log) | 6,561 cycles/s | 6,746 cycles/s | Backed by `rvisor-lease::LeaseEngine`; commits through `DataLog` before mutating grants |
| Lock acquire+release (WAL `fdatasync`) | 360 cycles/s | 455 cycles/s | 2 `fdatasync`s per acquire+release cycle |
| Future create+resolve+await (`InMemory` log) | 4,171 ops/s | 4,210 ops/s | 3 unary RPCs + 2 durable log commits per cycle |
| Future create+resolve+await (WAL `fdatasync`) | 356 ops/s | 451 ops/s | 2 `fdatasync`s per create+resolve cycle |

## Decisions Verified

1. **Zero-copy shared-batch frame ingestion (`Arc<Vec<u8>>` spans) + complete-frame-gated pipelined `BufReader`/`BufWriter` flushing** clears the >1,000,000 msgs/s TCP loopback target for `Ring` by >17× (17,072,725–18,230,646 msgs/s at 64 B, 1,588,822–1,742,817 msgs/s at 1 KiB) with `#![forbid(unsafe_code)]`, zero new external dependencies, and zero partial-frame flush stalls.
2. **Queue `single_reader` fast path** consistently outperforms competing multi-reader (`put + get + ack`) by **1.53×–1.57×** across all 3 runs, well outside measurement spread.
3. **Split-mutex disjoint-wave group-commit `fdatasync` + monotonic `sync_tok` one-shot `DurableApplyQueue` drain** lifts 16-thread durable `CounterAdd` coalescing from `4,186–5,039 ops/s` (`4.78×–5.79×`) to **5,237–6,583 ops/s** (**6.80×–9.42×** over 1-thread) while preserving strict WAL-before-mutate durability and exact WAL-index apply ordering.
4. **`rvisor-lease::LeaseEngine` delegation in `LockObject`** maintains **6,561–6,746 cycles/s** (`InMemory`) and **360–455 cycles/s** (`WAL fdatasync`), matching or slightly improving on the prior custom lock implementation (`6,466–6,575` / `420–451 cycles/s`).

## Caveats / Not Verified Here

- Measured inside a virtualized WSL2 guest on a shared host (VHDX `fdatasync` latency exhibits occasional multi-ms host flush jitter, e.g. Run 1 single-writer `Dict put WAL fdatasync` `22.6k` vs Runs 2–3 `48.5–53.0k`); bare-metal Linux NVMe `fdatasync` latencies, cross-AZ network RTTs, and `arm64` hardware were not measured here.
- Head-to-head comparator measurements against `valkey-server` 7.2.14 and `nats-server` 2.10.7 on this same commit are recorded in [`COMPARATOR_BENCHMARKS.md`](COMPARATOR_BENCHMARKS.md).

## Regional Replication: Hand-Rolled `ReplicateLogBatch` vs Raft (decided: Raft)

- **Commit:** `7aab07c84c1499ac1d831f2180fd9885a1f7a4e8` (both paths present; the hand-rolled half of the bench was removed with the path in the next commit)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a WSL2 VHDX, not real NVMe. The host was shared with other build and test jobs (load average 56-105 on 32 threads during the runs).
- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test replication_bench -- --ignored --nocapture --test-threads=1
  ```
- **Reproduce:** the comparison bench exists only at that commit, which stays reachable from PR #296 (`refs/pull/296/head`) and the kept `data-raft-cli` branch:
  ```sh
  git fetch origin refs/pull/296/head && git checkout 7aab07c84c1499ac1d831f2180fd9885a1f7a4e8
  ```
  then run the command above. At later commits the same command runs only the Raft cells ("Raft Leader Reads" below).
- **What it measures:** 3 in-process nodes on loopback TCP, every node `fdatasync` (hand-rolled: `LocalWalDataLog` `fdatasync` group commit on leader and followers, leader `--peer`s both followers; Raft: `RaftNode` `WalDurability::Fdatasync`, default timeouts). Each client thread owns one object and issues one durable op at a time (`CounterAdd 1`, or `RingAppend` of one 64 B item) for 2 s after 200 ms warm-up. A fresh group per cell; 3 trials in one invocation, path order alternating per trial. `redirects` counts `NotLeader` replies (a Raft leader change during the cell).

### Result (min-max over 3 trials)

| op | clients | path | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---|---:|---:|---:|---:|
| CounterAdd | 1 | HandRolled | 169-236 | 3194-5198 | 11976-109767 | 0 |
| CounterAdd | 1 | Raft | 4-254 | 2668-136644 | 15030-921835 | 0 |
| CounterAdd | 16 | HandRolled | 149-256 | 49237-74011 | 393895-512709 | 0 |
| CounterAdd | 16 | Raft | 1485-2425 | 5465-8522 | 25325-196876 | 0 |
| RingAppend | 1 | HandRolled | 69-230 | 3505-8057 | 11088-105768 | 0 |
| RingAppend | 1 | Raft | 207-351 | 2427-4072 | 8837-44240 | 0 |
| RingAppend | 16 | HandRolled | 61-244 | 35295-101788 | 148035-3014188 | 0 |
| RingAppend | 16 | Raft | 360-2120 | 5771-6696 | 23899-826949 | 0 |

- **16 clients:** Raft wins outside the spread on both ops. `CounterAdd` 1485-2425 vs 149-256 ops/s (lowest Raft trial 5.8x the highest hand-rolled), p50 5.5-8.5 ms vs 49-74 ms. `RingAppend` 360-2120 vs 61-244 ops/s, p50 5.8-6.7 ms vs 35-102 ms. Likely cause (not profiled): Raft group-commits concurrent proposals into one `fdatasync` per node per round, while the hand-rolled replicator ships and syncs batches peer by peer.
- **1 client:** the spreads overlap (`CounterAdd` 169-236 vs 4-254 ops/s, `RingAppend` 69-230 vs 207-351 ops/s). Nothing is decided there.
- **Decision:** the hand-rolled path does not win anything by more than the spread, so it was removed (its `--peer` flag, `QuorumReplicator`, opcode `0x0703 ReplicateLogBatch`, `DataLog::append_replicated`, `DataServiceConfig::{peers, quorum_timeout}`, and its tests). Raft also gives what the hand-rolled path never had: leader election and failover (`tests/raft_integration.rs::raft_cli_three_process_leader_kill_failover`). Cross-region CRDT sync and `Global` home-leader forwarding (`--remote-region`) are unaffected.

### Observed, not settled

- **Raft leader changes under `fdatasync` stalls.** Two Raft cells changed leader mid-run (trial 1 `RingAppend 16`: 1454 redirects, p99 827 ms; trial 2 `CounterAdd 1`: 64 redirects, 4 ops/s). A follower withholds its `AppendEntries` reply, heartbeats included, while the entries it covers are still being written to its WAL (`rvisor-infra-log` `raft/core.rs`), and the leader steps down when no quorum has answered within `check_quorum_timeout_ms` (default 480 ms). WSL2 VHDX `fdatasync` stalls of that length are visible in the p99 columns of both paths. Whether real NVMe shows this is not measured here.
- **Hand-rolled path under the same stalls.** A second invocation at the same commit (raw output below) recorded hand-rolled `CounterAdd 16` at 0 ops/s with all 16 clients hitting `regional quorum not reached` (3 s `quorum_timeout`). The next cell then failed object creation the same way and the bench hung on its start barrier (a bench bug, fixed by creating objects before the barrier). It is reported as an incomplete run, not as a data point.
- Earlier invocations at `98f2ab5`, `590ea2a` and `ab84d26` aborted on bench bugs (no leader-change handling, missing client-address hints) and are not used.

### Raw output, run used above (`7aab07c`)

```text
trial=1 path=HandRolled op=CounterAdd clients=1 ops/s=169 p50_us=5198 p99_us=15546 redirects=0 errors=0
trial=1 path=HandRolled op=CounterAdd clients=16 ops/s=149 p50_us=74011 p99_us=512709 redirects=0 errors=0
trial=1 path=HandRolled op=RingAppend clients=1 ops/s=230 p50_us=3782 p99_us=11481 redirects=0 errors=0
trial=1 path=HandRolled op=RingAppend clients=16 ops/s=244 p50_us=56675 p99_us=328478 redirects=0 errors=0
trial=1 path=Raft op=CounterAdd clients=1 ops/s=254 p50_us=2668 p99_us=15030 redirects=0 errors=0
trial=1 path=Raft op=CounterAdd clients=16 ops/s=1485 p50_us=5840 p99_us=196876 redirects=0 errors=0
trial=1 path=Raft op=RingAppend clients=1 ops/s=211 p50_us=3365 p99_us=44240 redirects=0 errors=0
trial=1 path=Raft op=RingAppend clients=16 ops/s=360 p50_us=6696 p99_us=826949 redirects=1454 errors=0
trial=2 path=Raft op=CounterAdd clients=1 ops/s=4 p50_us=136644 p99_us=921835 redirects=64 errors=0
trial=2 path=Raft op=CounterAdd clients=16 ops/s=2425 p50_us=5465 p99_us=25325 redirects=0 errors=0
trial=2 path=Raft op=RingAppend clients=1 ops/s=351 p50_us=2427 p99_us=8837 redirects=0 errors=0
trial=2 path=Raft op=RingAppend clients=16 ops/s=2120 p50_us=5771 p99_us=35882 redirects=0 errors=0
trial=2 path=HandRolled op=CounterAdd clients=1 ops/s=186 p50_us=3194 p99_us=109767 redirects=0 errors=0
trial=2 path=HandRolled op=CounterAdd clients=16 ops/s=244 p50_us=54739 p99_us=393895 redirects=0 errors=0
trial=2 path=HandRolled op=RingAppend clients=1 ops/s=215 p50_us=3505 p99_us=11088 redirects=0 errors=0
trial=2 path=HandRolled op=RingAppend clients=16 ops/s=61 p50_us=35295 p99_us=3014188 redirects=0 errors=0
trial=3 path=HandRolled op=CounterAdd clients=1 ops/s=236 p50_us=3687 p99_us=11976 redirects=0 errors=0
trial=3 path=HandRolled op=CounterAdd clients=16 ops/s=256 p50_us=49237 p99_us=483689 redirects=0 errors=0
trial=3 path=HandRolled op=RingAppend clients=1 ops/s=69 p50_us=8057 p99_us=105768 redirects=0 errors=0
trial=3 path=HandRolled op=RingAppend clients=16 ops/s=156 p50_us=101788 p99_us=148035 redirects=0 errors=0
trial=3 path=Raft op=CounterAdd clients=1 ops/s=194 p50_us=4009 p99_us=16149 redirects=0 errors=0
trial=3 path=Raft op=CounterAdd clients=16 ops/s=1506 p50_us=8522 p99_us=27579 redirects=0 errors=0
trial=3 path=Raft op=RingAppend clients=1 ops/s=207 p50_us=4072 p99_us=12873 redirects=0 errors=0
trial=3 path=Raft op=RingAppend clients=16 ops/s=2041 p50_us=6136 p99_us=23899 redirects=0 errors=0
```

### Raw output, incomplete second run (`7aab07c`, hung in trial 2)

```text
trial=1 path=HandRolled op=CounterAdd clients=1 ops/s=11 p50_us=51319 p99_us=466109 redirects=0 errors=0
trial=1 path=HandRolled op=CounterAdd clients=16 ops/s=125 p50_us=65754 p99_us=1564162 redirects=0 errors=0
trial=1 path=HandRolled op=RingAppend clients=1 ops/s=47 p50_us=7760 p99_us=538861 redirects=0 errors=0
trial=1 path=HandRolled op=RingAppend clients=16 ops/s=268 p50_us=55072 p99_us=157952 redirects=0 errors=0
trial=1 path=Raft op=CounterAdd clients=1 ops/s=318 p50_us=2643 p99_us=9620 redirects=0 errors=0
trial=1 path=Raft op=CounterAdd clients=16 ops/s=640 p50_us=6321 p99_us=374294 redirects=0 errors=0
trial=1 path=Raft op=RingAppend clients=1 ops/s=176 p50_us=4060 p99_us=15518 redirects=0 errors=0
trial=1 path=Raft op=RingAppend clients=16 ops/s=330 p50_us=15886 p99_us=458299 redirects=0 errors=0
trial=2 path=Raft op=CounterAdd clients=1 ops/s=114 p50_us=6730 p99_us=20675 redirects=0 errors=0
trial=2 path=Raft op=CounterAdd clients=16 ops/s=1343 p50_us=11229 p99_us=30259 redirects=0 errors=0
trial=2 path=Raft op=RingAppend clients=1 ops/s=150 p50_us=6418 p99_us=15910 redirects=0 errors=0
trial=2 path=Raft op=RingAppend clients=16 ops/s=1318 p50_us=11153 p99_us=37079 redirects=0 errors=0
trial=2 path=HandRolled op=CounterAdd clients=1 ops/s=161 p50_us=5084 p99_us=16550 redirects=0 errors=0
trial=2 path=HandRolled op=CounterAdd clients=16 ops/s=0 p50_us=0 p99_us=0 redirects=0 errors=16
trial=2 path=HandRolled op=RingAppend clients=1 ops/s=9 p50_us=110214 p99_us=270305 redirects=0 errors=0
```

## Raft Leader Reads: ReadIndex vs Leader-Local (decided: ReadIndex unless `FLAG_STALE_OK`)

- **Commit:** `41c1f3627077224abb31e26ee0759e3abdd7a3f5`
- **Toolchain, machine:** as in the previous section. Load average 14-18 on 32 threads during the run.
- **Command:** the `replication_bench` command above.
- **What it measures:** the same 3-node `fdatasync` Raft group and client loop. `CounterGet` is a non-stale leader read and pays one `ReadIndex` round. `CounterGetStale` sets `FLAG_STALE_OK`, so the leader answers from its applied state without asking anyone, which is what every leader read did before this commit. The two read cells are the alternatives being compared. The write cells are listed only for context.

| op | clients | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---:|---:|---:|---:|
| CounterAdd | 1 | 284-488 | 1939-2743 | 4900-14637 | 0 |
| CounterAdd | 16 | 3130-3849 | 3970-4648 | 8530-10815 | 0 |
| RingAppend | 1 | 211-553 | 1756-3445 | 2831-12241 | 0 |
| RingAppend | 16 | 2530-4225 | 3706-4996 | 5033-20392 | 0 |
| CounterGet | 1 | 2396-2579 | 374-442 | 558-663 | 0 |
| CounterGet | 16 | 25907-29305 | 541-619 | 643-1402 | 0 |
| CounterGetStale | 1 | 9908-11707 | 83-99 | 145-156 | 0 |
| CounterGetStale | 16 | 268670-721276 | 16-30 | 109-173 | 0 |

- **Cost:** `ReadIndex` is outside the spread at both client counts. p50 goes from 83-99 to 374-442 us with 1 client, and throughput falls from 268670-721276 to 25907-29305 ops/s with 16 clients.
- **Decision:** this is a correctness choice, not a speed one. The leader-local read is unsound: a deposed leader keeps `is_leader()` until `check_quorum_timeout_ms` (480 ms default) runs out, while a new leader can be elected after `election_timeout_min_ms`. A sound leader lease is not available from the data side, because `rvisor-infra-log` dates a peer's ack from when it arrives, not from when the heartbeat was sent, and does not check the lease when serving. So non-stale reads pay `ReadIndex`. `FLAG_STALE_OK` keeps the leader-local path for callers that accept stale reads.
- A run on the same tree just before this commit gave the same picture (`CounterGet` 16 clients 26709-28025 ops/s, `CounterGetStale` 182525-274393 ops/s). Its raw output is not kept.

```text
trial=1 op=CounterAdd clients=1 ops/s=284 p50_us=2743 p99_us=14637 redirects=0 errors=0
trial=1 op=CounterAdd clients=16 ops/s=3387 p50_us=4531 p99_us=9528 redirects=0 errors=0
trial=1 op=RingAppend clients=1 ops/s=445 p50_us=2150 p99_us=5396 redirects=0 errors=0
trial=1 op=RingAppend clients=16 ops/s=3041 p50_us=4801 p99_us=11890 redirects=0 errors=0
trial=1 op=CounterGet clients=1 ops/s=2500 p50_us=442 p99_us=663 redirects=0 errors=0
trial=1 op=CounterGet clients=16 ops/s=25907 p50_us=619 p99_us=1148 redirects=0 errors=0
trial=1 op=CounterGetStale clients=1 ops/s=9908 p50_us=99 p99_us=155 redirects=0 errors=0
trial=1 op=CounterGetStale clients=16 ops/s=636448 p50_us=17 p99_us=124 redirects=0 errors=0
trial=2 op=CounterAdd clients=1 ops/s=353 p50_us=2338 p99_us=10401 redirects=0 errors=0
trial=2 op=CounterAdd clients=16 ops/s=3130 p50_us=4648 p99_us=10815 redirects=0 errors=0
trial=2 op=RingAppend clients=1 ops/s=211 p50_us=3445 p99_us=12241 redirects=0 errors=0
trial=2 op=RingAppend clients=16 ops/s=2530 p50_us=4996 p99_us=20392 redirects=0 errors=0
trial=2 op=CounterGet clients=1 ops/s=2396 p50_us=408 p99_us=600 redirects=0 errors=0
trial=2 op=CounterGet clients=16 ops/s=29305 p50_us=541 p99_us=643 redirects=0 errors=0
trial=2 op=CounterGetStale clients=1 ops/s=11424 p50_us=83 p99_us=145 redirects=0 errors=0
trial=2 op=CounterGetStale clients=16 ops/s=268670 p50_us=30 p99_us=173 redirects=0 errors=0
trial=3 op=CounterAdd clients=1 ops/s=488 p50_us=1939 p99_us=4900 redirects=0 errors=0
trial=3 op=CounterAdd clients=16 ops/s=3849 p50_us=3970 p99_us=8530 redirects=0 errors=0
trial=3 op=RingAppend clients=1 ops/s=553 p50_us=1756 p99_us=2831 redirects=0 errors=0
trial=3 op=RingAppend clients=16 ops/s=4225 p50_us=3706 p99_us=5033 redirects=0 errors=0
trial=3 op=CounterGet clients=1 ops/s=2579 p50_us=374 p99_us=558 redirects=0 errors=0
trial=3 op=CounterGet clients=16 ops/s=26208 p50_us=578 p99_us=1402 redirects=0 errors=0
trial=3 op=CounterGetStale clients=1 ops/s=11707 p50_us=83 p99_us=156 redirects=0 errors=0
trial=3 op=CounterGetStale clients=16 ops/s=721276 p50_us=16 p99_us=109 redirects=0 errors=0
```

## Raft Leader Reads: Coalesced vs Per-Read ReadIndex (decided: per-read, coalescer removed)

- **Commit:** `7eed393eca8fdb2cfc2d66d642de548420ed86b1`. The commit after it removed the coalescer. It stays reachable from PR #329 (`refs/pull/329/head`) and the kept `data-raft-reads` branch:
  ```sh
  git fetch origin refs/pull/329/head && git checkout 7eed393eca8fdb2cfc2d66d642de548420ed86b1
  ```
  then run the `replication_bench` command above.
- **Toolchain, machine:** as in the sections above. Load average 23-34 on 32 threads during the run.
- **What it measures:** the same group and loop as above.
  - `CounterGet`: `RaftDataLog` shares one `ReadIndex` round among concurrent reads. A read waits for the first round that starts after it arrives, and only one round runs at a time.
  - `CounterGetUncoalesced`: `with_read_coalescing(false)`, one round per read (what ships).
  - `CounterGetStale`: the leader-local read.

| op | clients | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---:|---:|---:|---:|
| CounterAdd | 1 | 153-204 | 1937-3633 | 4350-67578 | 2 |
| CounterAdd | 16 | 2188-2903 | 4880-7199 | 13893-17268 | 0 |
| RingAppend | 1 | 156-167 | 2325-5652 | 16826-27411 | 0 |
| RingAppend | 16 | 1762-2770 | 4374-7888 | 16705-23577 | 0 |
| CounterGet (coalesced) | 1 | 1947-6042 | 140-511 | 425-2643 | 0 |
| CounterGet (coalesced) | 16 | 11006-16590 | 720-1453 | 2512-6512 | 0 |
| CounterGetUncoalesced | 1 | 2132-5813 | 142-461 | 521-620 | 0 |
| CounterGetUncoalesced | 16 | 24650-25839 | 561-637 | 891-2517 | 0 |
| CounterGetStale | 1 | 9727-28190 | 17-100 | 137-166 | 0 |
| CounterGetStale | 16 | 196420-580339 | 17-104 | 130-182 | 0 |

- **16 clients:** coalescing loses outside the spread. 11006-16590 vs 24650-25839 ops/s, p50 720-1453 vs 561-637 us. A coalesced read waits for the rest of the round in flight and then for a full round of its own. Per-read rounds already overlap: the 1-client p50 is 142-461 us and the 16-client p50 is 561-637 us, so the leader is far from saturated by them.
- **1 client:** the spreads overlap, as expected with no concurrency.
- **Decision:** the coalescer was removed (fewer cycles and less code). With 16 closed-loop clients and one round per read, linearizable reads are bounded near 16 / round latency, about 25k ops/s here. Batching on the data side cannot recover the gap to `CounterGetStale`. That needs either a sound leader lease or cheaper rounds inside `rvisor-infra-log`.
- The two `CounterAdd 1` errors were leader changes during the cell (22 and 169 redirects), the `fdatasync`-stall step-down described above.

```text
trial=1 op=CounterAdd clients=1 ops/s=153 p50_us=3633 p99_us=67578 redirects=0 errors=0
trial=1 op=CounterAdd clients=16 ops/s=2903 p50_us=4934 p99_us=13893 redirects=0 errors=0
trial=1 op=RingAppend clients=1 ops/s=156 p50_us=3343 p99_us=18732 redirects=0 errors=0
trial=1 op=RingAppend clients=16 ops/s=1762 p50_us=7888 p99_us=23577 redirects=0 errors=0
trial=1 op=CounterGet clients=1 ops/s=1947 p50_us=511 p99_us=668 redirects=0 errors=0
trial=1 op=CounterGet clients=16 ops/s=11027 p50_us=1431 p99_us=2736 redirects=0 errors=0
trial=1 op=CounterGetUncoalesced clients=1 ops/s=2132 p50_us=461 p99_us=618 redirects=0 errors=0
trial=1 op=CounterGetUncoalesced clients=16 ops/s=25114 p50_us=628 p99_us=1299 redirects=0 errors=0
trial=1 op=CounterGetStale clients=1 ops/s=9727 p50_us=100 p99_us=166 redirects=0 errors=0
trial=1 op=CounterGetStale clients=16 ops/s=196420 p50_us=104 p99_us=182 redirects=0 errors=0
trial=2 op=CounterAdd clients=1 ops/s=204 p50_us=2311 p99_us=25850 redirects=22 errors=1
trial=2 op=CounterAdd clients=16 ops/s=2895 p50_us=4880 p99_us=16086 redirects=0 errors=0
trial=2 op=RingAppend clients=1 ops/s=167 p50_us=5652 p99_us=16826 redirects=0 errors=0
trial=2 op=RingAppend clients=16 ops/s=2357 p50_us=5142 p99_us=20247 redirects=0 errors=0
trial=2 op=CounterGet clients=1 ops/s=6042 p50_us=140 p99_us=425 redirects=0 errors=0
trial=2 op=CounterGet clients=16 ops/s=16590 p50_us=720 p99_us=6512 redirects=0 errors=0
trial=2 op=CounterGetUncoalesced clients=1 ops/s=5813 p50_us=142 p99_us=521 redirects=0 errors=0
trial=2 op=CounterGetUncoalesced clients=16 ops/s=25839 p50_us=561 p99_us=2517 redirects=0 errors=0
trial=2 op=CounterGetStale clients=1 ops/s=28190 p50_us=17 p99_us=137 redirects=0 errors=0
trial=2 op=CounterGetStale clients=16 ops/s=579998 p50_us=17 p99_us=131 redirects=0 errors=0
trial=3 op=CounterAdd clients=1 ops/s=192 p50_us=1937 p99_us=4350 redirects=169 errors=1
trial=3 op=CounterAdd clients=16 ops/s=2188 p50_us=7199 p99_us=17268 redirects=0 errors=0
trial=3 op=RingAppend clients=1 ops/s=165 p50_us=2325 p99_us=27411 redirects=0 errors=0
trial=3 op=RingAppend clients=16 ops/s=2770 p50_us=4374 p99_us=16705 redirects=0 errors=0
trial=3 op=CounterGet clients=1 ops/s=3155 p50_us=199 p99_us=2643 redirects=0 errors=0
trial=3 op=CounterGet clients=16 ops/s=11006 p50_us=1453 p99_us=2512 redirects=0 errors=0
trial=3 op=CounterGetUncoalesced clients=1 ops/s=2172 p50_us=454 p99_us=620 redirects=0 errors=0
trial=3 op=CounterGetUncoalesced clients=16 ops/s=24650 p50_us=637 p99_us=891 redirects=0 errors=0
trial=3 op=CounterGetStale clients=1 ops/s=10176 p50_us=94 p99_us=161 redirects=0 errors=0
trial=3 op=CounterGetStale clients=16 ops/s=580339 p50_us=17 p99_us=130 redirects=0 errors=0
```

## Multi-Host Harness: Loopback Baseline (Raft vs NATS JetStream R3)

The harness for the rented-machine run in [`MULTIHOST.md`](MULTIHOST.md), run here with all three nodes on one host over loopback. It is the WSL2 baseline for that run, not a multi-host number. It decides only that the harness runs end to end on this host with its defaults: every cell ran, no failover trial failed, and the driver and the three agents exited 0. No comparison is decided from it.

- **Commit:** `7a7b14e` (branch `data-raft-multihost`: the third review's harness changes, on a merge of `main` that includes #461). Later commits change only docs, comments, rustfmt (`32f01a9`), or merges of `main`.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`. `nats-server` v2.10.7 (Ubuntu package `2.10.7-1ubuntu0.3`).
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a WSL2 VHDX, not real NVMe. The host was shared with other agents' builds and tests: `uptime` gave a 1-minute load average of 41.40 at the start and 38.40 at the end, on 32 threads.
- **Command** (one invocation, exit 0; wall time 14 min 8 s from `time`, at the end of the raw output):
  ```sh
  timeout 2400 cargo test --release -p rvisor-infra-data --test multihost -- --ignored --exact --nocapture multihost_local
  ```
- **Settable durations, at their defaults** (none of the variables was set): `RVISOR_BENCH_RUN_MS=5000` (5 s measured per cell, after a 200 ms warm-up), `RVISOR_BENCH_TRIALS=4`, `RVISOR_BENCH_FAILOVER_TRIALS=5`. Failover writers run 1 s before the kill and 1 s after the first write that follows it.
- **What it measures:**
  - Three node agents (the test binary re-run as `multihost_node`) each start a fresh `rvisor-infra-data --node-id N --durability fdatasync` per rvisor cell, or a fresh `nats-server` per NATS cell (`sync_interval: always`, clustered, one file stream with `num_replicas: 3`), in an emptied cell directory. The two systems never run at once, and their order alternates per trial.
  - Every client owns one object (rvisor) or one subject of the one stream (NATS), so each side is a single Raft group. Every client talks to the leader, except in `DictGetReplica`, where client `t` uses member `t mod 3` and must still be on it at the end of the cell.
  - A call is one durable request: `CounterAdd 1`, a `RingAppend` of `batch` items (NATS: `batch` publishes in flight, then their acks), or a get of one 64 B value. The rvisor rings of a cell share 1 GiB of payload per member (64 MiB each at 16 clients, one item per 256 B); at NVMe rates a high-rate ring cell may evict (each evicting ring logs on stderr and adds 1 to `errors`, which does not fail a cell under the 1% error rule), whereas the NATS ring stream has no limit.
  - `DictGet` is the linearizable read (one `ReadIndex` round). `DictGetStale` sets `FLAG_STALE_OK` on the leader, against NATS `DIRECT.GET` sent through the stream leader's server. `DictGetReplica` is `FLAG_STALE_OK` on whichever member the client is on, against NATS `DIRECT.GET` with the clients spread over the three servers. NATS has `allow_direct: true`, and a `DIRECT.GET` is answered by one replica from its own store.
  - `samples` is the number of successful calls in a trial's measured window. p50 and p99 are nearest-rank over them, so below 100 samples p99 is the slowest call. `redirects` counts `NotLeader` replies. `unknown` counts timeouts and dropped connections after a request was sent; those requests may have applied and are never resent.
  - `peak RSS MiB` is the largest `VmHWM` of a server in the cell, read from `/proc` just before the agent stops it, maximum over the trials.
  - A cell or failover trial that panics, loses a server, has no successful call, or has errors in more than 1% of its calls is printed as `FAILED` and fails the run at the end; so does a node built from another commit (`RVISOR_BENCH_COMMIT`, unset here and so `unknown` on all four). None did (`failures=0`).
- **Failover** (run first):
  - 4 writers alternate a durable `CounterAdd` on one counter with a durable `RingAppend` of a unique payload on one ring. After 1 s a `ReadIndex` read confirms the leader, and that node's agent SIGKILLs its `rvisor-infra-data`.
  - `failover_ms` runs from the kill being reaped to the first acknowledgement of a write sent after it, so it includes that write's latency. `max_ack_gap_ms` is the longest stretch without any acknowledgement in the trial. A trial fails if no writer saw a redirect or an unknown outcome (`disrupted=false`), which would mean the killed node was not leading.
  - The audit reads both objects back. **The ring's per-sequence check is the authoritative loss and duplicate check.** Every acknowledged payload must sit at its acknowledged sequence number, and no payload may be stored twice or be one that was never sent. The counter check only bounds the value between `counter_acked` and `counter_acked + counter_failed`. It can hide a lost add behind an outcome-unknown add that did apply.

### Result (min-max over 4 trials)

| op | size B | batch | clients | system | trials | samples | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors | peak RSS MiB |
|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd | 8 | 1 | 1 | rvisor | 4 | 545-1834 | 109-367 | 109-367 | 2465-8002 | 7659-35960 | 0 | 0 | 0 | 4 |
| CounterAdd | 8 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| CounterAdd | 8 | 1 | 16 | rvisor | 4 | 4952-16789 | 988-3355 | 988-3355 | 4683-15435 | 11417-42766 | 0 | 0 | 0 | 10 |
| CounterAdd | 8 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| RingAppend | 64 | 1 | 1 | rvisor | 4 | 676-1307 | 135-261 | 135-261 | 2553-7227 | 11419-37456 | 129 | 1 | 0 | 5 |
| RingAppend | 64 | 1 | 1 | nats-js-r3 | 4 | 521-1510 | 104-302 | 104-302 | 2373-5959 | 8300-99734 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 1 | 16 | rvisor | 4 | 6461-16691 | 1289-3337 | 1289-3337 | 4520-11442 | 9789-35741 | 0 | 0 | 0 | 16 |
| RingAppend | 64 | 1 | 16 | nats-js-r3 | 4 | 810-1699 | 160-339 | 160-339 | 43338-98919 | 91301-212013 | 0 | 0 | 0 | 22 |
| RingAppend | 64 | 64 | 1 | rvisor | 4 | 809-1734 | 162-341 | 10351-21838 | 2482-5002 | 8407-19201 | 0 | 0 | 0 | 39 |
| RingAppend | 64 | 64 | 1 | nats-js-r3 | 4 | 11-22 | 2-4 | 141-280 | 194433-356110 | 462515-1697074 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 64 | 16 | rvisor | 4 | 4992-10804 | 997-2160 | 63833-138231 | 6229-10968 | 18321-49311 | 401 | 7 | 0 | 227 |
| RingAppend | 64 | 64 | 16 | nats-js-r3 | 4 | 16-32 | 2-5 | 129-351 | 2891184-7965280 | 3703436-9195725 | 0 | 0 | 0 | 22 |
| RingAppend | 1024 | 1 | 1 | rvisor | 4 | 733-1594 | 147-318 | 147-318 | 2351-3933 | 10218-20579 | 154 | 1 | 0 | 9 |
| RingAppend | 1024 | 1 | 1 | nats-js-r3 | 4 | 376-1841 | 73-368 | 73-368 | 2467-7777 | 5101-159885 | 0 | 0 | 0 | 20 |
| RingAppend | 1024 | 1 | 16 | rvisor | 4 | 9033-11557 | 1806-2307 | 1806-2307 | 5670-6868 | 14925-44988 | 0 | 0 | 0 | 47 |
| RingAppend | 1024 | 1 | 16 | nats-js-r3 | 4 | 650-1394 | 128-278 | 128-278 | 51877-118463 | 143836-401075 | 0 | 0 | 0 | 22 |
| RingAppend | 1024 | 64 | 1 | rvisor | 4 | 507-1073 | 101-215 | 6483-13733 | 3971-8091 | 12052-49088 | 0 | 0 | 0 | 226 |
| RingAppend | 1024 | 64 | 1 | nats-js-r3 | 4 | 4-27 | 1-5 | 46-342 | 162899-743422 | 435057-3232339 | 0 | 0 | 0 | 22 |
| RingAppend | 1024 | 64 | 16 | rvisor | 4 | 2910-5146 | 553-1028 | 35378-65789 | 8082-23806 | 69955-150570 | 5211 | 38 | 0 | 1112 |
| RingAppend | 1024 | 64 | 16 | nats-js-r3 | 4 | 16-32 | 2-6 | 133-359 | 2857009-7868010 | 3267462-9839222 | 0 | 0 | 0 | 31 |
| DictGet | 64 | 1 | 1 | rvisor | 4 | 10984-13600 | 2197-2720 | 2197-2720 | 312-480 | 644-1130 | 0 | 0 | 0 | 4 |
| DictGet | 64 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGet | 64 | 1 | 16 | rvisor | 4 | 118706-126711 | 23738-25342 | 23738-25342 | 567-641 | 980-3236 | 0 | 0 | 0 | 9 |
| DictGet | 64 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGetStale | 64 | 1 | 1 | rvisor | 4 | 117881-159991 | 23576-31998 | 23576-31998 | 20-23 | 142-170 | 0 | 0 | 0 | 4 |
| DictGetStale | 64 | 1 | 1 | nats-js-r3 | 4 | 25814-44658 | 5163-8928 | 5163-8928 | 65-169 | 517-617 | 0 | 0 | 0 | 21 |
| DictGetStale | 64 | 1 | 16 | rvisor | 4 | 1036609-2234798 | 207227-446955 | 207227-446955 | 21-25 | 138-888 | 0 | 0 | 0 | 8 |
| DictGetStale | 64 | 1 | 16 | nats-js-r3 | 4 | 74211-125037 | 14836-25004 | 14836-25004 | 416-500 | 2361-9348 | 0 | 0 | 0 | 24 |
| DictGetReplica | 64 | 1 | 1 | rvisor | 4 | 16225-159215 | 3245-31843 | 3245-31843 | 21-328 | 140-511 | 0 | 0 | 0 | 4 |
| DictGetReplica | 64 | 1 | 1 | nats-js-r3 | 4 | 13232-23533 | 2646-4707 | 2646-4707 | 141-412 | 584-1019 | 0 | 0 | 0 | 21 |
| DictGetReplica | 64 | 1 | 16 | rvisor | 4 | 355089-1126499 | 71012-225296 | 71012-225296 | 21-56 | 804-3631 | 0 | 0 | 0 | 5 |
| DictGetReplica | 64 | 1 | 16 | nats-js-r3 | 4 | 48413-179099 | 9680-35818 | 9680-35818 | 402-675 | 1478-12396 | 0 | 0 | 0 | 22 |
- CounterAdd on NATS: no NATS atomic add is driven: on 2.10 a KV counter is a read plus a revision-checked write, retried under contention (stream counters arrived in 2.12 and are not driven here).
- DictGet on NATS: NATS has no linearizable read: DIRECT.GET is answered by one replica from its own store without a quorum round (DictGetStale asks through the stream leader's server, DictGetReplica through all three).
- Each range is min-max over a cell's trials; a trial that did not finish is not in it. p50 and p99 are nearest-rank over one trial's successful calls, so below 100 samples p99 is the largest. A trial with errors in more than 1% of its calls is in the range and also FAILED. Peak RSS is the largest server's VmHWM over the cell's trials.

| failover trial | killed | new leader | failover ms | max ack gap ms | acked writes | unknown | counter acked / failed / value | ring items | losses | duplicates |
|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|
| 1 | 1 | 3 | 89.34 | 2557.41 | 386 | 4 | 192 / 3 / 193 | 195 | 0 | 0 |
| 2 | 2 | 1 | 290.79 | 295.10 | 564 | 4 | 281 / 3 / 282 | 284 | 0 | 0 |
| 3 | 1 | 3 | 235.39 | 233.73 | 618 | 4 | 309 / 2 / 310 | 310 | 0 | 0 |
| 4 | 1 | 3 | 142.70 | 142.86 | 820 | 4 | 409 / 3 / 410 | 412 | 0 | 0 |
| 5 | 1 | 2 | 167.39 | 166.24 | 884 | 4 | 443 / 1 / 444 | 442 | 0 | 0 |

### Observed, not settled

- **The harness ran end to end:** 112 cells, 5 failover trials, `failures=0`, exit 0. Every failover trial killed the confirmed leader and lost or duplicated nothing; `failover_ms` 89-291. In trial 1 the longest gap between acknowledgements (2557 ms) was not the failover one: `failover_ms` was 89. That trial's line does not show where the gap fell; it was not investigated.
- **Memory:** the rvisor `RingAppend` 1 KiB x 64 cell at 16 clients peaked at 1112 MiB RSS in one server, writing 35378-65789 msgs/s; no other cell passed 227 MiB, and no NATS server passed 31 MiB. Where the memory went (rings, Raft log, buffers) was not profiled. This is what sized the 16 GiB per node in `MULTIHOST.md`.
- **Nothing is compared.** The host was shared, several rvisor write cells changed leader during the run (5211 redirects over the four trials of `RingAppend` 1 KiB x 64 at 16 clients), and spreads within one cell reach 10x (`DictGetReplica` at 1 client, rvisor: 3245-31843 calls/s).
- Earlier runs of this harness on this host (`351d545`, `8edcafa`, `5ca00c1`) are in this file's history at `05d4c73` and `b752a44`.

### Raw output (`7a7b14e`)

```text
=== rvisor-infra-data Raft vs NATS JetStream R3, 3 nodes ===
commit=unknown trials=4 warmup_ms=200 run_ms=5000 failover_trials=5 durability=fdatasync nats-server=v2.10.7 nats_sync_interval=always
[node=1] RTT pings=1000 p50_us=118.8 p99_us=199.6 max_us=632.7
[node=2] RTT pings=1000 p50_us=117.9 p99_us=183.5 max_us=251.9
[node=3] RTT pings=1000 p50_us=119.1 p99_us=197.1 max_us=451.8
--- leader-kill failover, rvisor (5 trials) ---
[trial=1] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=89.34 max_ack_gap_ms=2557.41 acked=386 unknown=4 redirects=12 errors=0 counter_acked=192 counter_failed=3 counter=193 ring_items=195 losses=0 duplicates=0 disrupted=true
[trial=2] FAILOVER writers=4 killed=2 new_leader=1 failover_ms=290.79 max_ack_gap_ms=295.10 acked=564 unknown=4 redirects=56 errors=0 counter_acked=281 counter_failed=3 counter=282 ring_items=284 losses=0 duplicates=0 disrupted=true
[trial=3] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=235.39 max_ack_gap_ms=233.73 acked=618 unknown=4 redirects=44 errors=0 counter_acked=309 counter_failed=2 counter=310 ring_items=310 losses=0 duplicates=0 disrupted=true
[trial=4] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=142.70 max_ack_gap_ms=142.86 acked=820 unknown=4 redirects=28 errors=0 counter_acked=409 counter_failed=3 counter=410 ring_items=412 losses=0 duplicates=0 disrupted=true
[trial=5] FAILOVER writers=4 killed=1 new_leader=2 failover_ms=167.39 max_ack_gap_ms=166.24 acked=884 unknown=4 redirects=30 errors=0 counter_acked=443 counter_failed=1 counter=444 ring_items=442 losses=0 duplicates=0 disrupted=true
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=3 samples=1834 calls/s=367 msgs/s=367 p50_us=2465 p99_us=7659 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=1 samples=16789 calls/s=3355 msgs/s=3355 p50_us=4683 p99_us=11417 redirects=0 unknown=0 errors=0 peak_rss_mib=10
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=1 samples=861 calls/s=172 msgs/s=172 p50_us=2553 p99_us=11419 redirects=129 unknown=1 errors=0 peak_rss_mib=4
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=1 samples=1118 calls/s=224 msgs/s=224 p50_us=2373 p99_us=14435 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=1 samples=16691 calls/s=3337 msgs/s=3337 p50_us=4520 p99_us=10662 redirects=0 unknown=0 errors=0 peak_rss_mib=16
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=3 samples=1699 calls/s=339 msgs/s=339 p50_us=43338 p99_us=100556 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=3 samples=1734 calls/s=341 msgs/s=21838 p50_us=2482 p99_us=8407 redirects=0 unknown=0 errors=0 peak_rss_mib=39
test multihost_local has been running for over 60 seconds
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=3 samples=17 calls/s=3 msgs/s=212 p50_us=215289 p99_us=905176 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=1 samples=4992 calls/s=997 msgs/s=63833 p50_us=10307 p99_us=49311 redirects=401 unknown=7 errors=0 peak_rss_mib=112
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=1 samples=32 calls/s=5 msgs/s=351 p50_us=2891184 p99_us=3703436 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=1346 calls/s=259 msgs/s=259 p50_us=2532 p99_us=10218 redirects=154 unknown=1 errors=0 peak_rss_mib=9
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=1841 calls/s=368 msgs/s=368 p50_us=2603 p99_us=5101 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=1 samples=11068 calls/s=2211 msgs/s=2211 p50_us=5670 p99_us=23915 redirects=0 unknown=0 errors=0 peak_rss_mib=46
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=650 calls/s=128 msgs/s=128 p50_us=118463 p99_us=401075 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=558 calls/s=112 msgs/s=7141 p50_us=8045 p99_us=28036 redirects=0 unknown=0 errors=0 peak_rss_mib=118
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=14 calls/s=3 msgs/s=169 p50_us=404136 p99_us=542601 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=2998 calls/s=553 msgs/s=35378 p50_us=23806 p99_us=69955 redirects=4101 unknown=16 errors=0 peak_rss_mib=859
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=3 samples=32 calls/s=5 msgs/s=331 p50_us=2857009 p99_us=4787011 redirects=0 unknown=0 errors=0 peak_rss_mib=27
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=1 samples=11334 calls/s=2267 msgs/s=2267 p50_us=480 p99_us=961 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=1 samples=118706 calls/s=23738 msgs/s=23738 p50_us=616 p99_us=3236 redirects=0 unknown=0 errors=0 peak_rss_mib=9
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=159991 calls/s=31998 msgs/s=31998 p50_us=21 p99_us=146 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=44658 calls/s=8928 msgs/s=8928 p50_us=65 p99_us=517 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=2 samples=1036609 calls/s=207227 msgs/s=207227 p50_us=23 p99_us=888 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=104889 calls/s=20973 msgs/s=20973 p50_us=466 p99_us=5356 redirects=0 unknown=0 errors=0 peak_rss_mib=24
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=143740 calls/s=28748 msgs/s=28748 p50_us=21 p99_us=140 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=23533 calls/s=4707 msgs/s=4707 p50_us=141 p99_us=1019 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=355089 calls/s=71012 msgs/s=71012 p50_us=56 p99_us=3631 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=3 samples=48413 calls/s=9680 msgs/s=9680 p50_us=675 p99_us=12396 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=1 samples=545 calls/s=109 msgs/s=109 p50_us=8002 p99_us=35960 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=1 samples=4952 calls/s=988 msgs/s=988 p50_us=15435 p99_us=42766 redirects=0 unknown=0 errors=0 peak_rss_mib=9
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=1 samples=521 calls/s=104 msgs/s=104 p50_us=5959 p99_us=99734 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=1 samples=676 calls/s=135 msgs/s=135 p50_us=7227 p99_us=22344 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=3 samples=887 calls/s=177 msgs/s=177 p50_us=84875 p99_us=212013 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=1 samples=9759 calls/s=1951 msgs/s=1951 p50_us=6749 p99_us=26534 redirects=0 unknown=0 errors=0 peak_rss_mib=13
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=1 samples=11 calls/s=2 msgs/s=141 p50_us=356110 p99_us=1697074 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=2 samples=868 calls/s=174 msgs/s=11110 p50_us=4476 p99_us=12431 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=16 calls/s=2 msgs/s=129 p50_us=7965280 p99_us=9195725 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=1 samples=6306 calls/s=1261 msgs/s=80672 p50_us=10968 p99_us=44115 redirects=0 unknown=0 errors=0 peak_rss_mib=134
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=376 calls/s=73 msgs/s=73 p50_us=7777 p99_us=159885 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=2 samples=733 calls/s=147 msgs/s=147 p50_us=3933 p99_us=20579 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=1035 calls/s=205 msgs/s=205 p50_us=75628 p99_us=157870 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=9033 calls/s=1806 msgs/s=1806 p50_us=6868 p99_us=44988 redirects=0 unknown=0 errors=0 peak_rss_mib=39
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=17 calls/s=3 msgs/s=208 p50_us=283413 p99_us=435057 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=507 calls/s=101 msgs/s=6483 p50_us=8091 p99_us=49088 redirects=0 unknown=0 errors=0 peak_rss_mib=108
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=16 calls/s=2 msgs/s=133 p50_us=7868010 p99_us=9839222 redirects=0 unknown=0 errors=0 peak_rss_mib=31
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=2910 calls/s=581 msgs/s=37183 p50_us=19166 p99_us=150570 redirects=0 unknown=0 errors=0 peak_rss_mib=610
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=2 samples=12444 calls/s=2489 msgs/s=2489 p50_us=455 p99_us=849 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=1 samples=126711 calls/s=25342 msgs/s=25342 p50_us=612 p99_us=1039 redirects=0 unknown=0 errors=0 peak_rss_mib=9
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=27310 calls/s=5462 msgs/s=5462 p50_us=146 p99_us=593 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=117881 calls/s=23576 msgs/s=23576 p50_us=20 p99_us=158 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=3 samples=125037 calls/s=25004 msgs/s=25004 p50_us=500 p99_us=2361 redirects=0 unknown=0 errors=0 peak_rss_mib=23
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=2216051 calls/s=443085 msgs/s=443085 p50_us=21 p99_us=149 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=15797 calls/s=3159 msgs/s=3159 p50_us=355 p99_us=644 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=159215 calls/s=31843 msgs/s=31843 p50_us=21 p99_us=148 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=117392 calls/s=23450 msgs/s=23450 p50_us=424 p99_us=4901 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=910229 calls/s=182045 msgs/s=182045 p50_us=24 p99_us=960 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=3 samples=1256 calls/s=250 msgs/s=250 p50_us=3255 p99_us=10257 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=1 samples=10610 calls/s=2119 msgs/s=2119 p50_us=6792 p99_us=18180 redirects=0 unknown=0 errors=0 peak_rss_mib=10
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=1 samples=783 calls/s=157 msgs/s=157 p50_us=4372 p99_us=37456 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=2 samples=1510 calls/s=302 msgs/s=302 p50_us=2986 p99_us=8300 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=1 samples=13901 calls/s=2779 msgs/s=2779 p50_us=5715 p99_us=9789 redirects=0 unknown=0 errors=0 peak_rss_mib=15
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=2 samples=1516 calls/s=302 msgs/s=302 p50_us=51020 p99_us=91301 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=1 samples=1179 calls/s=236 msgs/s=15081 p50_us=3401 p99_us=11744 redirects=0 unknown=0 errors=0 peak_rss_mib=28
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=2 samples=22 calls/s=4 msgs/s=280 p50_us=194433 p99_us=462515 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=1 samples=10804 calls/s=2160 msgs/s=138231 p50_us=6229 p99_us=18321 redirects=0 unknown=0 errors=0 peak_rss_mib=227
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=24 calls/s=3 msgs/s=187 p50_us=5730568 p99_us=6668182 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=2 samples=1261 calls/s=252 msgs/s=252 p50_us=2978 p99_us=12071 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=1086 calls/s=217 msgs/s=217 p50_us=3546 p99_us=17934 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=1 samples=11557 calls/s=2307 msgs/s=2307 p50_us=6357 p99_us=14925 redirects=0 unknown=0 errors=0 peak_rss_mib=47
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=788 calls/s=157 msgs/s=157 p50_us=103294 p99_us=192057 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=546 calls/s=105 msgs/s=6747 p50_us=7879 p99_us=27038 redirects=0 unknown=0 errors=0 peak_rss_mib=115
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=4 calls/s=1 msgs/s=46 p50_us=743422 p99_us=3232339 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=3651 calls/s=683 msgs/s=43719 p50_us=17607 p99_us=95406 redirects=74 unknown=2 errors=0 peak_rss_mib=1051
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=32 calls/s=5 msgs/s=318 p50_us=3286920 p99_us=3582089 redirects=0 unknown=0 errors=0 peak_rss_mib=27
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=1 samples=13600 calls/s=2720 msgs/s=2720 p50_us=312 p99_us=1130 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=1 samples=120098 calls/s=24018 msgs/s=24018 p50_us=567 p99_us=3141 redirects=0 unknown=0 errors=0 peak_rss_mib=9
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=132221 calls/s=26444 msgs/s=26444 p50_us=23 p99_us=170 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=27516 calls/s=5503 msgs/s=5503 p50_us=160 p99_us=611 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=1439003 calls/s=287799 msgs/s=287799 p50_us=25 p99_us=342 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=108844 calls/s=21766 msgs/s=21766 p50_us=467 p99_us=4369 redirects=0 unknown=0 errors=0 peak_rss_mib=23
trial=3 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=16225 calls/s=3245 msgs/s=3245 p50_us=328 p99_us=511 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=15774 calls/s=3155 msgs/s=3155 p50_us=239 p99_us=710 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=3 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=1126499 calls/s=225296 msgs/s=225296 p50_us=23 p99_us=804 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=3 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=3 samples=113366 calls/s=22668 msgs/s=22668 p50_us=420 p99_us=5453 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=4 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=1 samples=797 calls/s=159 msgs/s=159 p50_us=5792 p99_us=20496 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=1 samples=8281 calls/s=1655 msgs/s=1655 p50_us=8570 p99_us=25828 redirects=0 unknown=0 errors=0 peak_rss_mib=9
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=3 samples=1287 calls/s=252 msgs/s=252 p50_us=2912 p99_us=10101 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=1 samples=1307 calls/s=261 msgs/s=261 p50_us=2754 p99_us=11977 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=1 samples=810 calls/s=160 msgs/s=160 p50_us=98919 p99_us=162621 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=4 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=1 samples=6461 calls/s=1289 msgs/s=1289 p50_us=11442 p99_us=35741 redirects=0 unknown=0 errors=0 peak_rss_mib=12
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=2 samples=16 calls/s=3 msgs/s=189 p50_us=320413 p99_us=502917 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=4 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=1 samples=809 calls/s=162 msgs/s=10351 p50_us=5002 p99_us=19201 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=32 calls/s=3 msgs/s=208 p50_us=4573179 p99_us=6846824 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=4 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=1 samples=9702 calls/s=1939 msgs/s=124103 p50_us=6277 p99_us=23329 redirects=0 unknown=0 errors=0 peak_rss_mib=201
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=1750 calls/s=350 msgs/s=350 p50_us=2467 p99_us=8497 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=2 samples=1594 calls/s=318 msgs/s=318 p50_us=2351 p99_us=10707 redirects=0 unknown=0 errors=0 peak_rss_mib=9
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=1 samples=1394 calls/s=278 msgs/s=278 p50_us=51877 p99_us=143836 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=4 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=10426 calls/s=2083 msgs/s=2083 p50_us=5839 p99_us=21820 redirects=0 unknown=0 errors=0 peak_rss_mib=43
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=27 calls/s=5 msgs/s=342 p50_us=162899 p99_us=613538 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=4 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=1073 calls/s=215 msgs/s=13733 p50_us=3971 p99_us=12052 redirects=0 unknown=0 errors=0 peak_rss_mib=226
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=32 calls/s=6 msgs/s=359 p50_us=2876706 p99_us=3267462 redirects=0 unknown=0 errors=0 peak_rss_mib=27
trial=4 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=3 samples=5146 calls/s=1028 msgs/s=65789 p50_us=8082 p99_us=121759 redirects=1036 unknown=20 errors=0 peak_rss_mib=1112
trial=4 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=1 samples=10984 calls/s=2197 msgs/s=2197 p50_us=454 p99_us=644 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=1 samples=123883 calls/s=24775 msgs/s=24775 p50_us=641 p99_us=980 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=4 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=25814 calls/s=5163 msgs/s=5163 p50_us=169 p99_us=617 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=4 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=154595 calls/s=30919 msgs/s=30919 p50_us=20 p99_us=142 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=3 samples=74211 calls/s=14836 msgs/s=14836 p50_us=416 p99_us=9348 redirects=0 unknown=0 errors=0 peak_rss_mib=24
trial=4 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=2234798 calls/s=446955 msgs/s=446955 p50_us=21 p99_us=138 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=4 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=13232 calls/s=2646 msgs/s=2646 p50_us=412 p99_us=584 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=21656 calls/s=4331 msgs/s=4331 p50_us=219 p99_us=349 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=179099 calls/s=35818 msgs/s=35818 p50_us=402 p99_us=1478 redirects=0 unknown=0 errors=0 peak_rss_mib=22
trial=4 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=1056927 calls/s=211384 msgs/s=211384 p50_us=21 p99_us=984 redirects=0 unknown=0 errors=0 peak_rss_mib=5

| op | size B | batch | clients | system | trials | samples | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors | peak RSS MiB |
|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd | 8 | 1 | 1 | rvisor | 4 | 545-1834 | 109-367 | 109-367 | 2465-8002 | 7659-35960 | 0 | 0 | 0 | 4 |
| CounterAdd | 8 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| CounterAdd | 8 | 1 | 16 | rvisor | 4 | 4952-16789 | 988-3355 | 988-3355 | 4683-15435 | 11417-42766 | 0 | 0 | 0 | 10 |
| CounterAdd | 8 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| RingAppend | 64 | 1 | 1 | rvisor | 4 | 676-1307 | 135-261 | 135-261 | 2553-7227 | 11419-37456 | 129 | 1 | 0 | 5 |
| RingAppend | 64 | 1 | 1 | nats-js-r3 | 4 | 521-1510 | 104-302 | 104-302 | 2373-5959 | 8300-99734 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 1 | 16 | rvisor | 4 | 6461-16691 | 1289-3337 | 1289-3337 | 4520-11442 | 9789-35741 | 0 | 0 | 0 | 16 |
| RingAppend | 64 | 1 | 16 | nats-js-r3 | 4 | 810-1699 | 160-339 | 160-339 | 43338-98919 | 91301-212013 | 0 | 0 | 0 | 22 |
| RingAppend | 64 | 64 | 1 | rvisor | 4 | 809-1734 | 162-341 | 10351-21838 | 2482-5002 | 8407-19201 | 0 | 0 | 0 | 39 |
| RingAppend | 64 | 64 | 1 | nats-js-r3 | 4 | 11-22 | 2-4 | 141-280 | 194433-356110 | 462515-1697074 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 64 | 16 | rvisor | 4 | 4992-10804 | 997-2160 | 63833-138231 | 6229-10968 | 18321-49311 | 401 | 7 | 0 | 227 |
| RingAppend | 64 | 64 | 16 | nats-js-r3 | 4 | 16-32 | 2-5 | 129-351 | 2891184-7965280 | 3703436-9195725 | 0 | 0 | 0 | 22 |
| RingAppend | 1024 | 1 | 1 | rvisor | 4 | 733-1594 | 147-318 | 147-318 | 2351-3933 | 10218-20579 | 154 | 1 | 0 | 9 |
| RingAppend | 1024 | 1 | 1 | nats-js-r3 | 4 | 376-1841 | 73-368 | 73-368 | 2467-7777 | 5101-159885 | 0 | 0 | 0 | 20 |
| RingAppend | 1024 | 1 | 16 | rvisor | 4 | 9033-11557 | 1806-2307 | 1806-2307 | 5670-6868 | 14925-44988 | 0 | 0 | 0 | 47 |
| RingAppend | 1024 | 1 | 16 | nats-js-r3 | 4 | 650-1394 | 128-278 | 128-278 | 51877-118463 | 143836-401075 | 0 | 0 | 0 | 22 |
| RingAppend | 1024 | 64 | 1 | rvisor | 4 | 507-1073 | 101-215 | 6483-13733 | 3971-8091 | 12052-49088 | 0 | 0 | 0 | 226 |
| RingAppend | 1024 | 64 | 1 | nats-js-r3 | 4 | 4-27 | 1-5 | 46-342 | 162899-743422 | 435057-3232339 | 0 | 0 | 0 | 22 |
| RingAppend | 1024 | 64 | 16 | rvisor | 4 | 2910-5146 | 553-1028 | 35378-65789 | 8082-23806 | 69955-150570 | 5211 | 38 | 0 | 1112 |
| RingAppend | 1024 | 64 | 16 | nats-js-r3 | 4 | 16-32 | 2-6 | 133-359 | 2857009-7868010 | 3267462-9839222 | 0 | 0 | 0 | 31 |
| DictGet | 64 | 1 | 1 | rvisor | 4 | 10984-13600 | 2197-2720 | 2197-2720 | 312-480 | 644-1130 | 0 | 0 | 0 | 4 |
| DictGet | 64 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGet | 64 | 1 | 16 | rvisor | 4 | 118706-126711 | 23738-25342 | 23738-25342 | 567-641 | 980-3236 | 0 | 0 | 0 | 9 |
| DictGet | 64 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGetStale | 64 | 1 | 1 | rvisor | 4 | 117881-159991 | 23576-31998 | 23576-31998 | 20-23 | 142-170 | 0 | 0 | 0 | 4 |
| DictGetStale | 64 | 1 | 1 | nats-js-r3 | 4 | 25814-44658 | 5163-8928 | 5163-8928 | 65-169 | 517-617 | 0 | 0 | 0 | 21 |
| DictGetStale | 64 | 1 | 16 | rvisor | 4 | 1036609-2234798 | 207227-446955 | 207227-446955 | 21-25 | 138-888 | 0 | 0 | 0 | 8 |
| DictGetStale | 64 | 1 | 16 | nats-js-r3 | 4 | 74211-125037 | 14836-25004 | 14836-25004 | 416-500 | 2361-9348 | 0 | 0 | 0 | 24 |
| DictGetReplica | 64 | 1 | 1 | rvisor | 4 | 16225-159215 | 3245-31843 | 3245-31843 | 21-328 | 140-511 | 0 | 0 | 0 | 4 |
| DictGetReplica | 64 | 1 | 1 | nats-js-r3 | 4 | 13232-23533 | 2646-4707 | 2646-4707 | 141-412 | 584-1019 | 0 | 0 | 0 | 21 |
| DictGetReplica | 64 | 1 | 16 | rvisor | 4 | 355089-1126499 | 71012-225296 | 71012-225296 | 21-56 | 804-3631 | 0 | 0 | 0 | 5 |
| DictGetReplica | 64 | 1 | 16 | nats-js-r3 | 4 | 48413-179099 | 9680-35818 | 9680-35818 | 402-675 | 1478-12396 | 0 | 0 | 0 | 22 |
- CounterAdd on NATS: no NATS atomic add is driven: on 2.10 a KV counter is a read plus a revision-checked write, retried under contention (stream counters arrived in 2.12 and are not driven here).
- DictGet on NATS: NATS has no linearizable read: DIRECT.GET is answered by one replica from its own store without a quorum round (DictGetStale asks through the stream leader's server, DictGetReplica through all three).
- Each range is min-max over a cell's trials; a trial that did not finish is not in it. p50 and p99 are nearest-rank over one trial's successful calls, so below 100 samples p99 is the largest. A trial with errors in more than 1% of its calls is in the range and also FAILED. Peak RSS is the largest server's VmHWM over the cell's trials.
failures=0
test multihost_local ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 848.42s


real	14m8.524s
user	3m2.848s
sys	12m2.203s
```

## Multi-Host NVMe Run: 3-Node Raft vs NATS JetStream R3 (Issue #710)

- **Command:** `crates/rvisor-infra-data/MULTIHOST.md` harness (`multihost_node` on nodes 1–3, `multihost_driver` on machine 4, followed by `multihost_local` on node 1) in `--release` profile, driven by the orchestrator in issue #710.
- **Commit:** `b091ee226e2e4abcc4681cb9a6b03507672fca6b` (`main` at PR #367's squash merge; already includes control PR #434 and PR #613 with default 64 MiB `--raft-compact-bytes`, and predates control PR #709 Raft heartbeat retry starvation fix and PR #658 sound leader leases).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile, `nats-server v2.10.7` (`sync_interval=always`).
- **Machines & Placement (AWS `us-east-1c`, single VPC private subnet):**
  - **Nodes 1–3:** 3× `i4i.large` spot (2 vCPU, 16 GiB RAM, Intel Xeon Platinum 8375C, 468 GB AWS Nitro NVMe instance store each), formatted `mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 /dev/nvme1n1` and mounted `ext4` with `-o noatime` at `/mnt/nvme`.
  - **Driver (machine 4):** 1× `c7i.xlarge` on-demand (4 vCPU, 8 GiB RAM, Intel Xeon Platinum 8488C, Linux `7.0.0-1018-aws`).
  - **Measured driver-to-node RTT (1,000 pings each):** node 1 `p50 241.2 us / p99 525.8 us`, node 2 `p50 686.3 us / p99 1015.4 us`, node 3 `p50 510.0 us / p99 725.8 us`.
- **What was decided & engineering findings:**
  1. **Decision 7 (Raft stays the sole regional replication path) confirmed on real disks and real NICs:** Across 4 distributed trials (5 s each, `failures=0`), 3-node `rvisor-infra-data` Raft beats 3-node NATS JetStream R3 outside the spread on every multi-client write and read row:
     - `RingAppend 64 B B=1 16c`: `15,530–18,414` vs `5,882–6,084 msgs/s` (**2.55–3.13×**; p50 `851–1,013 us` vs `2,548–2,660 us`).
     - `RingAppend 64 B B=64 16c`: `460,194–498,125` vs `6,395–6,504 msgs/s` (**70.8–77.9×**; p50 `1.34–1.37 ms` vs `157.5–160.7 ms`).
     - `RingAppend 1024 B B=1 16c`: `12,637–14,129` vs `5,236–5,390 msgs/s` (**2.34–2.70×**; p50 `976–1,163 us` vs `2,867–2,978 us`).
     - `RingAppend 1024 B B=64 16c`: `55,198–70,229` vs `5,731–5,834 msgs/s` (**9.46–12.25×**; p50 `4.25–4.82 ms` vs `175.5–179.2 ms`).
     - `DictGetStale 64 B 16c`: `48,847–69,194` vs `31,831–40,808 ops/s` (**1.20–2.17×**); `DictGetReplica 64 B 16c`: `53,147–57,871` vs `28,761–33,202 ops/s` (**1.60–2.01×**).
     - At 1 client `B=1` (`64 B` and `1024 B`), rvisor and NATS spreads overlap (`1,032–1,393` vs `943–1,289` and `1,116–1,308` vs `1,002–1,287`), because single-op latency is dominated by the inter-host RTT + NVMe sync floor. At 1 client `B=64`, rvisor leads by **7.1–10.6×** (`64 B`) and **4.0–5.0×** (`1024 B`).
  2. **Leader-kill failover (5 trials, 4 concurrent writers):** `failover_ms = 131.88–212.57 ms` (`max_ack_gap_ms = 131.94–213.20 ms`), **0 losses, 0 duplicates, 0 errors** across all 5 trials (`disrupted=true`).
  3. **Actionable Phase 2 finding (heavy-write RSS & redirects/unknown):** Commit `b091ee22` already ran with default 64 MiB `--raft-compact-bytes` (`#613`) and control `#434`, yet `RingAppend 1024 B B=64 16c` still reached **2,569 MiB peak RSS** and saw **816 redirects / 96 unknown / 218–362 ms p99** (and `RingAppend 1024 B B=64 1c` saw `15` redirects in trial 4). The 2,569 MiB RSS root cause is still unexplained (candidates: in-memory Ring retention/allocation growth or compaction lag under ~70k × 1 KiB/s sustained bursts), and the redirects/unknown predated control `#709` (Raft heartbeat retry starvation fix; hypothesis: heartbeat retry starvation or heavy-batch fsync stalls causing leadership churn, though the raw output does not log election events). Diagnosing/bounding the RSS spike and re-running `MULTIHOST.md` on `main` (which now adds `#709` and `#658` sound leader leases) are tracked in `docs/roadmap/data.md` Phase 2 (P2.6(1)).

### Raw Output — Distributed 4-VM Driver (`issue #710`, verbatim)

```text
7.0.0-1018-aws
CPU(s):                                  4
Model name:                              Intel(R) Xeon(R) Platinum 8488C
               total        used        free      shared  buff/cache   available
Mem:               7           0           3           0           3           6
rustc 1.100.0 (0ef1bc386 2026-11-09)
nats-server: v2.10.7
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:50:1
   |
50 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
   | ^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
warning: workspace (manifest) generated 1 warning
    Finished `release` profile [optimized] target(s) in 0.03s
     Running tests/multihost.rs (target/release/build/rvisor-infra-data/a84abf0aa9f63e47/out/multihost-a84abf0aa9f63e47)

running 1 test
waiting for bench node 1
waiting for bench node 2
test multihost_driver has been running for over 60 seconds
waiting for bench node 3
=== rvisor-infra-data Raft vs NATS JetStream R3, 3 nodes ===
commit=b091ee226e2e4abcc4681cb9a6b03507672fca6b trials=4 warmup_ms=200 run_ms=5000 failover_trials=5 durability=fdatasync nats-server=v2.10.7 nats_sync_interval=always
[node=1] RTT pings=1000 p50_us=241.2 p99_us=525.8 max_us=731.2
[node=2] RTT pings=1000 p50_us=686.3 p99_us=1015.4 max_us=1077.9
[node=3] RTT pings=1000 p50_us=510.0 p99_us=725.8 max_us=807.6
--- leader-kill failover, rvisor (5 trials) ---
[trial=1] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=184.90 max_ack_gap_ms=185.09 acked=8162 unknown=4 redirects=32 errors=0 counter_acked=4081 counter_failed=2 counter=4082 ring_items=4082 losses=0 duplicates=0 disrupted=true
[trial=2] FAILOVER writers=4 killed=3 new_leader=1 failover_ms=131.88 max_ack_gap_ms=131.94 acked=8746 unknown=4 redirects=20 errors=0 counter_acked=4373 counter_failed=2 counter=4374 ring_items=4374 losses=0 duplicates=0 disrupted=true
[trial=3] FAILOVER writers=4 killed=3 new_leader=1 failover_ms=207.83 max_ack_gap_ms=207.58 acked=8464 unknown=4 redirects=32 errors=0 counter_acked=4233 counter_failed=1 counter=4234 ring_items=4232 losses=0 duplicates=0 disrupted=true
[trial=4] FAILOVER writers=4 killed=1 new_leader=2 failover_ms=182.60 max_ack_gap_ms=182.36 acked=7832 unknown=4 redirects=28 errors=0 counter_acked=3915 counter_failed=3 counter=3916 ring_items=3917 losses=0 duplicates=0 disrupted=true
[trial=5] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=212.57 max_ack_gap_ms=213.20 acked=8170 unknown=4 redirects=36 errors=0 counter_acked=4085 counter_failed=2 counter=4086 ring_items=4086 losses=0 duplicates=0 disrupted=true
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=2 samples=5113 calls/s=1023 msgs/s=1023 p50_us=972 p99_us=1178 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=1 samples=90481 calls/s=18094 msgs/s=18094 p50_us=870 p99_us=1257 redirects=0 unknown=0 errors=0 peak_rss_mib=13
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=3 samples=5162 calls/s=1032 msgs/s=1032 p50_us=1013 p99_us=1226 redirects=0 unknown=0 errors=0 peak_rss_mib=7
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=1 samples=6414 calls/s=1283 msgs/s=1283 p50_us=786 p99_us=1013 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=1 samples=88342 calls/s=17667 msgs/s=17667 p50_us=891 p99_us=1274 redirects=0 unknown=0 errors=0 peak_rss_mib=49
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=1 samples=30424 calls/s=6084 msgs/s=6084 p50_us=2548 p99_us=4471 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=3 samples=5780 calls/s=1156 msgs/s=73979 p50_us=843 p99_us=1115 redirects=0 unknown=0 errors=0 peak_rss_mib=119
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=1 samples=581 calls/s=116 msgs/s=7426 p50_us=8553 p99_us=10058 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=2 samples=39602 calls/s=7783 msgs/s=498125 p50_us=1340 p99_us=1966 redirects=0 unknown=0 errors=0 peak_rss_mib=1050
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=512 calls/s=100 msgs/s=6395 p50_us=160744 p99_us=170369 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=5840 calls/s=1168 msgs/s=1168 p50_us=851 p99_us=1085 redirects=0 unknown=0 errors=0 peak_rss_mib=24
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=6435 calls/s=1287 msgs/s=1287 p50_us=764 p99_us=1034 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=67324 calls/s=13463 msgs/s=13463 p50_us=1063 p99_us=1496 redirects=0 unknown=0 errors=0 peak_rss_mib=317
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=1 samples=26957 calls/s=5390 msgs/s=5390 p50_us=2867 p99_us=5390 redirects=0 unknown=0 errors=0 peak_rss_mib=38
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=2375 calls/s=457 msgs/s=29271 p50_us=1321 p99_us=1614 redirects=0 unknown=0 errors=0 peak_rss_mib=817
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=491 calls/s=98 msgs/s=6277 p50_us=10103 p99_us=11249 redirects=0 unknown=0 errors=0 peak_rss_mib=29
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=3 samples=5741 calls/s=982 msgs/s=62876 p50_us=4815 p99_us=297976 redirects=384 unknown=32 errors=0 peak_rss_mib=2135
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=449 calls/s=90 msgs/s=5731 p50_us=178962 p99_us=193635 redirects=0 unknown=0 errors=0 peak_rss_mib=34
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=3 samples=8408 calls/s=1681 msgs/s=1681 p50_us=585 p99_us=828 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=3 samples=124045 calls/s=24808 msgs/s=24808 p50_us=621 p99_us=983 redirects=0 unknown=0 errors=0 peak_rss_mib=9
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=13512 calls/s=2702 msgs/s=2702 p50_us=362 p99_us=634 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=9792 calls/s=1958 msgs/s=1958 p50_us=452 p99_us=921 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=3 samples=289299 calls/s=57858 msgs/s=57858 p50_us=275 p99_us=363 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=2 samples=160842 calls/s=32166 msgs/s=32166 p50_us=421 p99_us=1076 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=13776 calls/s=2755 msgs/s=2755 p50_us=370 p99_us=594 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=8859 calls/s=1772 msgs/s=1772 p50_us=581 p99_us=880 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=3 samples=265747 calls/s=53147 msgs/s=53147 p50_us=295 p99_us=422 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=143813 calls/s=28761 msgs/s=28761 p50_us=576 p99_us=1015 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=2 samples=4713 calls/s=943 msgs/s=943 p50_us=1054 p99_us=1238 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=3 samples=87839 calls/s=17566 msgs/s=17566 p50_us=898 p99_us=1280 redirects=0 unknown=0 errors=0 peak_rss_mib=13
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=2 samples=4717 calls/s=943 msgs/s=943 p50_us=1054 p99_us=1239 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=3 samples=6388 calls/s=1278 msgs/s=1278 p50_us=779 p99_us=974 redirects=0 unknown=0 errors=0 peak_rss_mib=7
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=1 samples=29918 calls/s=5982 msgs/s=5982 p50_us=2596 p99_us=4598 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=1 samples=92076 calls/s=18414 msgs/s=18414 p50_us=851 p99_us=1238 redirects=0 unknown=0 errors=0 peak_rss_mib=50
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=1 samples=585 calls/s=117 msgs/s=7485 p50_us=8428 p99_us=10563 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=1 samples=6170 calls/s=1234 msgs/s=78966 p50_us=797 p99_us=1035 redirects=0 unknown=0 errors=0 peak_rss_mib=128
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=512 calls/s=102 msgs/s=6504 p50_us=157507 p99_us=166613 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=2 samples=39303 calls/s=7706 msgs/s=493160 p50_us=1363 p99_us=1939 redirects=0 unknown=0 errors=0 peak_rss_mib=1054
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=2 samples=5009 calls/s=1002 msgs/s=1002 p50_us=987 p99_us=1226 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=6432 calls/s=1286 msgs/s=1286 p50_us=766 p99_us=1001 redirects=0 unknown=0 errors=0 peak_rss_mib=26
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=26754 calls/s=5350 msgs/s=5350 p50_us=2908 p99_us=5162 redirects=0 unknown=0 errors=0 peak_rss_mib=28
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=63193 calls/s=12637 msgs/s=12637 p50_us=1163 p99_us=1592 redirects=0 unknown=0 errors=0 peak_rss_mib=297
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=510 calls/s=102 msgs/s=6520 p50_us=9758 p99_us=10873 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=2515 calls/s=486 msgs/s=31121 p50_us=1276 p99_us=1545 redirects=0 unknown=0 errors=0 peak_rss_mib=864
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=464 calls/s=91 msgs/s=5834 p50_us=175533 p99_us=185964 redirects=0 unknown=0 errors=0 peak_rss_mib=34
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=5833 calls/s=862 msgs/s=55198 p50_us=4278 p99_us=218260 redirects=160 unknown=32 errors=0 peak_rss_mib=2569
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=2 samples=6795 calls/s=1359 msgs/s=1359 p50_us=727 p99_us=962 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=1 samples=135682 calls/s=27134 msgs/s=27134 p50_us=567 p99_us=913 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=7808 calls/s=1562 msgs/s=1562 p50_us=593 p99_us=1024 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=13276 calls/s=2655 msgs/s=2655 p50_us=358 p99_us=638 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=204051 calls/s=40808 msgs/s=40808 p50_us=318 p99_us=879 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=2 samples=244241 calls/s=48847 msgs/s=48847 p50_us=325 p99_us=490 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=8071 calls/s=1614 msgs/s=1614 p50_us=639 p99_us=888 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=10926 calls/s=2185 msgs/s=2185 p50_us=471 p99_us=676 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=3 samples=161456 calls/s=32290 msgs/s=32290 p50_us=492 p99_us=937 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=289361 calls/s=57871 msgs/s=57871 p50_us=248 p99_us=496 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=3 samples=6486 calls/s=1297 msgs/s=1297 p50_us=756 p99_us=993 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=2 samples=80138 calls/s=16026 msgs/s=16026 p50_us=983 p99_us=1362 redirects=0 unknown=0 errors=0 peak_rss_mib=13
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=1 samples=6967 calls/s=1393 msgs/s=1393 p50_us=705 p99_us=921 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=2 samples=5157 calls/s=1031 msgs/s=1031 p50_us=972 p99_us=1197 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=2 samples=77765 calls/s=15551 msgs/s=15551 p50_us=1006 p99_us=1414 redirects=0 unknown=0 errors=0 peak_rss_mib=45
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=3 samples=29690 calls/s=5936 msgs/s=5936 p50_us=2629 p99_us=4552 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=2 samples=4129 calls/s=826 msgs/s=52847 p50_us=1206 p99_us=1414 redirects=0 unknown=0 errors=0 peak_rss_mib=87
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=1 samples=582 calls/s=116 msgs/s=7446 p50_us=8538 p99_us=9906 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=2 samples=39561 calls/s=7782 msgs/s=498060 p50_us=1351 p99_us=1902 redirects=0 unknown=0 errors=0 peak_rss_mib=1049
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=512 calls/s=101 msgs/s=6470 p50_us=158531 p99_us=168253 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=6541 calls/s=1308 msgs/s=1308 p50_us=777 p99_us=962 redirects=0 unknown=0 errors=0 peak_rss_mib=26
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=6223 calls/s=1244 msgs/s=1244 p50_us=797 p99_us=1004 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=70411 calls/s=14040 msgs/s=14040 p50_us=1005 p99_us=1418 redirects=0 unknown=0 errors=0 peak_rss_mib=344
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=26789 calls/s=5356 msgs/s=5356 p50_us=2897 p99_us=5063 redirects=0 unknown=0 errors=0 peak_rss_mib=38
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=2416 calls/s=468 msgs/s=29950 p50_us=1383 p99_us=1771 redirects=0 unknown=0 errors=0 peak_rss_mib=830
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=507 calls/s=101 msgs/s=6479 p50_us=9726 p99_us=11839 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=5933 calls/s=1088 msgs/s=69632 p50_us=4245 p99_us=288301 redirects=224 unknown=16 errors=0 peak_rss_mib=2187
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=3 samples=453 calls/s=90 msgs/s=5771 p50_us=179246 p99_us=188204 redirects=0 unknown=0 errors=0 peak_rss_mib=33
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=1 samples=8025 calls/s=1605 msgs/s=1605 p50_us=635 p99_us=828 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=2 samples=102338 calls/s=20466 msgs/s=20466 p50_us=766 p99_us=1146 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=14299 calls/s=2860 msgs/s=2860 p50_us=343 p99_us=625 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=10048 calls/s=2009 msgs/s=2009 p50_us=449 p99_us=983 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=3 samples=283070 calls/s=56612 msgs/s=56612 p50_us=287 p99_us=353 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=2 samples=159164 calls/s=31831 msgs/s=31831 p50_us=424 p99_us=1093 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=3 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=10803 calls/s=2161 msgs/s=2161 p50_us=472 p99_us=676 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=10130 calls/s=2026 msgs/s=2026 p50_us=489 p99_us=883 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=265774 calls/s=53153 msgs/s=53153 p50_us=296 p99_us=446 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=3 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=3 samples=152200 calls/s=30439 msgs/s=30439 p50_us=517 p99_us=984 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=1 samples=6413 calls/s=1282 msgs/s=1282 p50_us=790 p99_us=952 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=4 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=2 samples=78734 calls/s=15745 msgs/s=15745 p50_us=1005 p99_us=1401 redirects=0 unknown=0 errors=0 peak_rss_mib=13
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=1 samples=6448 calls/s=1289 msgs/s=1289 p50_us=757 p99_us=1013 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=3 samples=6522 calls/s=1304 msgs/s=1304 p50_us=757 p99_us=985 redirects=0 unknown=0 errors=0 peak_rss_mib=7
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=2 samples=29418 calls/s=5882 msgs/s=5882 p50_us=2660 p99_us=4534 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=4 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=2 samples=77660 calls/s=15530 msgs/s=15530 p50_us=1013 p99_us=1423 redirects=0 unknown=0 errors=0 peak_rss_mib=45
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=3 samples=581 calls/s=116 msgs/s=7433 p50_us=8569 p99_us=9523 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=2 samples=5040 calls/s=1008 msgs/s=64501 p50_us=982 p99_us=1168 redirects=0 unknown=0 errors=0 peak_rss_mib=105
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=512 calls/s=100 msgs/s=6409 p50_us=160152 p99_us=170169 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=2 samples=36682 calls/s=7191 msgs/s=460194 p50_us=1370 p99_us=1902 redirects=0 unknown=0 errors=0 peak_rss_mib=978
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=6299 calls/s=1260 msgs/s=1260 p50_us=792 p99_us=963 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=2 samples=5580 calls/s=1116 msgs/s=1116 p50_us=900 p99_us=1116 redirects=0 unknown=0 errors=0 peak_rss_mib=23
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=26186 calls/s=5236 msgs/s=5236 p50_us=2978 p99_us=5232 redirects=0 unknown=0 errors=0 peak_rss_mib=37
trial=4 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=1 samples=70651 calls/s=14129 msgs/s=14129 p50_us=976 p99_us=1387 redirects=0 unknown=0 errors=0 peak_rss_mib=338
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=512 calls/s=102 msgs/s=6550 p50_us=9684 p99_us=10819 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=2028 calls/s=406 msgs/s=25954 p50_us=1400 p99_us=1687 redirects=15 unknown=0 errors=0 peak_rss_mib=779
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=462 calls/s=90 msgs/s=5764 p50_us=178354 p99_us=187789 redirects=0 unknown=0 errors=0 peak_rss_mib=34
trial=4 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=5913 calls/s=1097 msgs/s=70229 p50_us=4586 p99_us=361631 redirects=48 unknown=16 errors=0 peak_rss_mib=2236
trial=4 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=1 samples=9177 calls/s=1835 msgs/s=1835 p50_us=553 p99_us=746 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=3 samples=121410 calls/s=24281 msgs/s=24281 p50_us=634 p99_us=1009 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=4 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=9906 calls/s=1981 msgs/s=1981 p50_us=491 p99_us=871 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=10017 calls/s=2003 msgs/s=2003 p50_us=512 p99_us=682 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=3 samples=164849 calls/s=32968 msgs/s=32968 p50_us=389 p99_us=1038 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=345978 calls/s=69194 msgs/s=69194 p50_us=239 p99_us=296 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=4 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=9012 calls/s=1802 msgs/s=1802 p50_us=560 p99_us=851 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=4 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=11534 calls/s=2307 msgs/s=2307 p50_us=427 p99_us=674 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=166020 calls/s=33202 msgs/s=33202 p50_us=504 p99_us=966 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=268049 calls/s=53608 msgs/s=53608 p50_us=298 p99_us=425 redirects=0 unknown=0 errors=0 peak_rss_mib=6

| op | size B | batch | clients | system | trials | samples | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors | peak RSS MiB |
|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd | 8 | 1 | 1 | rvisor | 4 | 4713-6486 | 943-1297 | 943-1297 | 756-1054 | 952-1238 | 0 | 0 | 0 | 5 |
| CounterAdd | 8 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| CounterAdd | 8 | 1 | 16 | rvisor | 4 | 78734-90481 | 15745-18094 | 15745-18094 | 870-1005 | 1257-1401 | 0 | 0 | 0 | 13 |
| CounterAdd | 8 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| RingAppend | 64 | 1 | 1 | rvisor | 4 | 5162-6967 | 1032-1393 | 1032-1393 | 705-1013 | 921-1226 | 0 | 0 | 0 | 8 |
| RingAppend | 64 | 1 | 1 | nats-js-r3 | 4 | 4717-6448 | 943-1289 | 943-1289 | 757-1054 | 1013-1239 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 1 | 16 | rvisor | 4 | 77660-92076 | 15530-18414 | 15530-18414 | 851-1013 | 1238-1423 | 0 | 0 | 0 | 50 |
| RingAppend | 64 | 1 | 16 | nats-js-r3 | 4 | 29418-30424 | 5882-6084 | 5882-6084 | 2548-2660 | 4471-4598 | 0 | 0 | 0 | 21 |
| RingAppend | 64 | 64 | 1 | rvisor | 4 | 4129-6170 | 826-1234 | 52847-78966 | 797-1206 | 1035-1414 | 0 | 0 | 0 | 128 |
| RingAppend | 64 | 64 | 1 | nats-js-r3 | 4 | 581-585 | 116-117 | 7426-7485 | 8428-8569 | 9523-10563 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 64 | 16 | rvisor | 4 | 36682-39602 | 7191-7783 | 460194-498125 | 1340-1370 | 1902-1966 | 0 | 0 | 0 | 1054 |
| RingAppend | 64 | 64 | 16 | nats-js-r3 | 4 | 512-512 | 100-102 | 6395-6504 | 157507-160744 | 166613-170369 | 0 | 0 | 0 | 21 |
| RingAppend | 1024 | 1 | 1 | rvisor | 4 | 5580-6541 | 1116-1308 | 1116-1308 | 766-900 | 962-1116 | 0 | 0 | 0 | 26 |
| RingAppend | 1024 | 1 | 1 | nats-js-r3 | 4 | 5009-6435 | 1002-1287 | 1002-1287 | 764-987 | 963-1226 | 0 | 0 | 0 | 20 |
| RingAppend | 1024 | 1 | 16 | rvisor | 4 | 63193-70651 | 12637-14129 | 12637-14129 | 976-1163 | 1387-1592 | 0 | 0 | 0 | 344 |
| RingAppend | 1024 | 1 | 16 | nats-js-r3 | 4 | 26186-26957 | 5236-5390 | 5236-5390 | 2867-2978 | 5063-5390 | 0 | 0 | 0 | 38 |
| RingAppend | 1024 | 64 | 1 | rvisor | 4 | 2028-2515 | 406-486 | 25954-31121 | 1276-1400 | 1545-1771 | 15 | 0 | 0 | 864 |
| RingAppend | 1024 | 64 | 1 | nats-js-r3 | 4 | 491-512 | 98-102 | 6277-6550 | 9684-10103 | 10819-11839 | 0 | 0 | 0 | 29 |
| RingAppend | 1024 | 64 | 16 | rvisor | 4 | 5741-5933 | 862-1097 | 55198-70229 | 4245-4815 | 218260-361631 | 816 | 96 | 0 | 2569 |
| RingAppend | 1024 | 64 | 16 | nats-js-r3 | 4 | 449-464 | 90-91 | 5731-5834 | 175533-179246 | 185964-193635 | 0 | 0 | 0 | 34 |
| DictGet | 64 | 1 | 1 | rvisor | 4 | 6795-9177 | 1359-1835 | 1359-1835 | 553-727 | 746-962 | 0 | 0 | 0 | 4 |
| DictGet | 64 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGet | 64 | 1 | 16 | rvisor | 4 | 102338-135682 | 20466-27134 | 20466-27134 | 567-766 | 913-1146 | 0 | 0 | 0 | 9 |
| DictGet | 64 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGetStale | 64 | 1 | 1 | rvisor | 4 | 10017-14299 | 2003-2860 | 2003-2860 | 343-512 | 625-682 | 0 | 0 | 0 | 4 |
| DictGetStale | 64 | 1 | 1 | nats-js-r3 | 4 | 7808-10048 | 1562-2009 | 1562-2009 | 449-593 | 871-1024 | 0 | 0 | 0 | 20 |
| DictGetStale | 64 | 1 | 16 | rvisor | 4 | 244241-345978 | 48847-69194 | 48847-69194 | 239-325 | 296-490 | 0 | 0 | 0 | 8 |
| DictGetStale | 64 | 1 | 16 | nats-js-r3 | 4 | 159164-204051 | 31831-40808 | 31831-40808 | 318-424 | 879-1093 | 0 | 0 | 0 | 21 |
| DictGetReplica | 64 | 1 | 1 | rvisor | 4 | 10803-13776 | 2161-2755 | 2161-2755 | 370-472 | 594-676 | 0 | 0 | 0 | 4 |
| DictGetReplica | 64 | 1 | 1 | nats-js-r3 | 4 | 8071-10130 | 1614-2026 | 1614-2026 | 489-639 | 851-888 | 0 | 0 | 0 | 20 |
| DictGetReplica | 64 | 1 | 16 | rvisor | 4 | 265747-289361 | 53147-57871 | 53147-57871 | 248-298 | 422-496 | 0 | 0 | 0 | 6 |
| DictGetReplica | 64 | 1 | 16 | nats-js-r3 | 4 | 143813-166020 | 28761-33202 | 28761-33202 | 492-576 | 937-1015 | 0 | 0 | 0 | 20 |
- CounterAdd on NATS: no NATS atomic add is driven: on 2.10 a KV counter is a read plus a revision-checked write, retried under contention (stream counters arrived in 2.12 and are not driven here).
- DictGet on NATS: NATS has no linearizable read: DIRECT.GET is answered by one replica from its own store without a quorum round (DictGetStale asks through the stream leader's server, DictGetReplica through all three).
- Each range is min-max over a cell's trials; a trial that did not finish is not in it. p50 and p99 are nearest-rank over one trial's successful calls, so below 100 samples p99 is the largest. A trial with errors in more than 1% of its calls is in the range and also FAILED. Peak RSS is the largest server's VmHWM over the cell's trials.
failures=0
test multihost_driver ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 832.76s

step=driver exit=0
```

### Raw Output — Same-Host NVMe Loopback on Node 1 (`issue #710`, environment + `multihost_local` output)

```text
rustc 1.100.0 (0ef1bc386 2026-11-09)
nats-server: v2.10.7
NAME    MODEL                              SIZE ROTA
loop0                                     28.4M    0
loop1                                       74M    0
loop2                                     32.5M    0
nvme1n1 Amazon EC2 NVMe Instance Storage 435.9G    0
nvme0n1 Amazon Elastic Block Store          16G    0
TARGET    SOURCE       FSTYPE OPTIONS
/mnt/nvme /dev/nvme1n1 ext4   rw,noatime
[... 32 lines omitted: cargo build warnings and node 1's multihost_node run output ...]
running 1 test
=== rvisor-infra-data Raft vs NATS JetStream R3, 3 nodes ===
commit=b091ee226e2e4abcc4681cb9a6b03507672fca6b trials=2 warmup_ms=200 run_ms=5000 failover_trials=5 durability=fdatasync nats-server=v2.10.7 nats_sync_interval=always
[node=1] RTT pings=1000 p50_us=28.7 p99_us=42.2 max_us=50.2
[node=2] RTT pings=1000 p50_us=28.8 p99_us=41.9 max_us=59.7
[node=3] RTT pings=1000 p50_us=28.6 p99_us=42.2 max_us=85.7
--- leader-kill failover, rvisor (5 trials) ---
[trial=1] FAILOVER writers=4 killed=2 new_leader=1 failover_ms=184.42 max_ack_gap_ms=184.74 acked=12336 unknown=4 redirects=32 errors=0 counter_acked=6168 counter_failed=2 counter=6169 ring_items=6169 losses=0 duplicates=0 disrupted=true
[trial=2] FAILOVER writers=4 killed=3 new_leader=1 failover_ms=154.09 max_ack_gap_ms=154.44 acked=12300 unknown=4 redirects=24 errors=0 counter_acked=6150 counter_failed=2 counter=6151 ring_items=6151 losses=0 duplicates=0 disrupted=true
[trial=3] FAILOVER writers=4 killed=2 new_leader=1 failover_ms=203.21 max_ack_gap_ms=203.86 acked=12322 unknown=4 redirects=36 errors=0 counter_acked=6161 counter_failed=2 counter=6162 ring_items=6162 losses=0 duplicates=0 disrupted=true
[trial=4] FAILOVER writers=4 killed=2 new_leader=3 failover_ms=169.22 max_ack_gap_ms=170.03 acked=12156 unknown=4 redirects=32 errors=0 counter_acked=6079 counter_failed=1 counter=6080 ring_items=6078 losses=0 duplicates=0 disrupted=true
[trial=5] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=179.35 max_ack_gap_ms=179.71 acked=12266 unknown=4 redirects=32 errors=0 counter_acked=6133 counter_failed=2 counter=6134 ring_items=6133 losses=0 duplicates=0 disrupted=true
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=2 samples=18176 calls/s=3635 msgs/s=3635 p50_us=268 p99_us=380 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=2 samples=105994 calls/s=21196 msgs/s=21196 p50_us=747 p99_us=1068 redirects=0 unknown=0 errors=0 peak_rss_mib=14
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=2 samples=17544 calls/s=3509 msgs/s=3509 p50_us=275 p99_us=417 redirects=0 unknown=0 errors=0 peak_rss_mib=13
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=3 samples=12811 calls/s=2562 msgs/s=2562 p50_us=384 p99_us=544 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=3 samples=97143 calls/s=19427 msgs/s=19427 p50_us=796 p99_us=1179 redirects=0 unknown=0 errors=0 peak_rss_mib=75
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=3 samples=21905 calls/s=4379 msgs/s=4379 p50_us=3600 p99_us=6241 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=2 samples=11181 calls/s=2236 msgs/s=143105 p50_us=450 p99_us=524 redirects=0 unknown=0 errors=0 peak_rss_mib=227
test multihost_local has been running for over 60 seconds
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=2 samples=441 calls/s=88 msgs/s=5642 p50_us=10161 p99_us=15820 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=2 samples=26796 calls/s=5078 msgs/s=324980 p50_us=1580 p99_us=3518 redirects=0 unknown=0 errors=0 peak_rss_mib=717
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=422 calls/s=84 msgs/s=5365 p50_us=191536 p99_us=213304 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=15344 calls/s=3069 msgs/s=3069 p50_us=307 p99_us=458 redirects=0 unknown=0 errors=0 peak_rss_mib=55
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=2 samples=11992 calls/s=2398 msgs/s=2398 p50_us=404 p99_us=668 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=64314 calls/s=12573 msgs/s=12573 p50_us=1060 p99_us=1632 redirects=0 unknown=0 errors=0 peak_rss_mib=311
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=18620 calls/s=3723 msgs/s=3723 p50_us=4261 p99_us=7406 redirects=0 unknown=0 errors=0 peak_rss_mib=36
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=2179 calls/s=436 msgs/s=27886 p50_us=811 p99_us=2701 redirects=0 unknown=0 errors=0 peak_rss_mib=760
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=400 calls/s=80 msgs/s=5108 p50_us=12279 p99_us=15415 redirects=0 unknown=0 errors=0 peak_rss_mib=35
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=3 samples=3381 calls/s=599 msgs/s=38307 p50_us=7635 p99_us=416658 redirects=296 unknown=55 errors=0 peak_rss_mib=1173
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=368 calls/s=71 msgs/s=4566 p50_us=225456 p99_us=242797 redirects=0 unknown=0 errors=0 peak_rss_mib=34
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=3 samples=48373 calls/s=9674 msgs/s=9674 p50_us=102 p99_us=130 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=2 samples=191581 calls/s=38313 msgs/s=38313 p50_us=413 p99_us=602 redirects=0 unknown=0 errors=0 peak_rss_mib=9
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=215679 calls/s=43136 msgs/s=43136 p50_us=23 p99_us=37 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=69691 calls/s=13938 msgs/s=13938 p50_us=53 p99_us=151 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=2 samples=551436 calls/s=110282 msgs/s=110282 p50_us=136 p99_us=264 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=3 samples=201324 calls/s=40260 msgs/s=40260 p50_us=306 p99_us=1508 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=215193 calls/s=43039 msgs/s=43039 p50_us=23 p99_us=37 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=46755 calls/s=9351 msgs/s=9351 p50_us=116 p99_us=157 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=437542 calls/s=87507 msgs/s=87507 p50_us=63 p99_us=1196 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=3 samples=176967 calls/s=35389 msgs/s=35389 p50_us=371 p99_us=1769 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=3 samples=17946 calls/s=3589 msgs/s=3589 p50_us=269 p99_us=405 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=1 samples=105775 calls/s=21153 msgs/s=21153 p50_us=745 p99_us=1089 redirects=0 unknown=0 errors=0 peak_rss_mib=14
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=2 samples=12699 calls/s=2540 msgs/s=2540 p50_us=388 p99_us=530 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=1 samples=17615 calls/s=3523 msgs/s=3523 p50_us=276 p99_us=416 redirects=0 unknown=0 errors=0 peak_rss_mib=13
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=1 samples=21871 calls/s=4372 msgs/s=4372 p50_us=3642 p99_us=6015 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=1 samples=97446 calls/s=19487 msgs/s=19487 p50_us=792 p99_us=1188 redirects=0 unknown=0 errors=0 peak_rss_mib=74
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=3 samples=450 calls/s=90 msgs/s=5744 p50_us=10222 p99_us=15749 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=3 samples=11196 calls/s=2239 msgs/s=143306 p50_us=448 p99_us=522 redirects=0 unknown=0 errors=0 peak_rss_mib=228
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=1 samples=416 calls/s=81 msgs/s=5165 p50_us=198774 p99_us=217146 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=2 samples=26407 calls/s=5272 msgs/s=337384 p50_us=1662 p99_us=3239 redirects=224 unknown=22 errors=0 peak_rss_mib=880
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=11550 calls/s=2310 msgs/s=2310 p50_us=420 p99_us=680 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=15136 calls/s=3027 msgs/s=3027 p50_us=308 p99_us=472 redirects=0 unknown=0 errors=0 peak_rss_mib=55
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=18788 calls/s=3756 msgs/s=3756 p50_us=4186 p99_us=7497 redirects=0 unknown=0 errors=0 peak_rss_mib=28
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=64217 calls/s=12842 msgs/s=12842 p50_us=1065 p99_us=1559 redirects=0 unknown=0 errors=0 peak_rss_mib=294
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=400 calls/s=80 msgs/s=5112 p50_us=12416 p99_us=14386 redirects=0 unknown=0 errors=0 peak_rss_mib=32
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=2467 calls/s=464 msgs/s=29685 p50_us=880 p99_us=4136 redirects=13 unknown=1 errors=0 peak_rss_mib=879
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=352 calls/s=69 msgs/s=4406 p50_us=232846 p99_us=250698 redirects=0 unknown=0 errors=0 peak_rss_mib=34
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=3156 calls/s=631 msgs/s=40371 p50_us=7558 p99_us=617793 redirects=32 unknown=15 errors=0 peak_rss_mib=946
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=1 samples=48903 calls/s=9780 msgs/s=9780 p50_us=101 p99_us=129 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=2 samples=187789 calls/s=37555 msgs/s=37555 p50_us=422 p99_us=612 redirects=0 unknown=0 errors=0 peak_rss_mib=9
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=69096 calls/s=13819 msgs/s=13819 p50_us=54 p99_us=152 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=214501 calls/s=42900 msgs/s=42900 p50_us=23 p99_us=37 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=203068 calls/s=40610 msgs/s=40610 p50_us=315 p99_us=1462 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=547446 calls/s=109485 msgs/s=109485 p50_us=138 p99_us=268 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=46705 calls/s=9341 msgs/s=9341 p50_us=116 p99_us=157 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=82611 calls/s=16522 msgs/s=16522 p50_us=59 p99_us=78 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=174283 calls/s=34853 msgs/s=34853 p50_us=378 p99_us=1802 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=442728 calls/s=88544 msgs/s=88544 p50_us=73 p99_us=1085 redirects=0 unknown=0 errors=0 peak_rss_mib=5

| op | size B | batch | clients | system | trials | samples | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors | peak RSS MiB |
|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd | 8 | 1 | 1 | rvisor | 2 | 17946-18176 | 3589-3635 | 3589-3635 | 268-269 | 380-405 | 0 | 0 | 0 | 6 |
| CounterAdd | 8 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| CounterAdd | 8 | 1 | 16 | rvisor | 2 | 105775-105994 | 21153-21196 | 21153-21196 | 745-747 | 1068-1089 | 0 | 0 | 0 | 14 |
| CounterAdd | 8 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| RingAppend | 64 | 1 | 1 | rvisor | 2 | 17544-17615 | 3509-3523 | 3509-3523 | 275-276 | 416-417 | 0 | 0 | 0 | 13 |
| RingAppend | 64 | 1 | 1 | nats-js-r3 | 2 | 12699-12811 | 2540-2562 | 2540-2562 | 384-388 | 530-544 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 1 | 16 | rvisor | 2 | 97143-97446 | 19427-19487 | 19427-19487 | 792-796 | 1179-1188 | 0 | 0 | 0 | 75 |
| RingAppend | 64 | 1 | 16 | nats-js-r3 | 2 | 21871-21905 | 4372-4379 | 4372-4379 | 3600-3642 | 6015-6241 | 0 | 0 | 0 | 21 |
| RingAppend | 64 | 64 | 1 | rvisor | 2 | 11181-11196 | 2236-2239 | 143105-143306 | 448-450 | 522-524 | 0 | 0 | 0 | 228 |
| RingAppend | 64 | 64 | 1 | nats-js-r3 | 2 | 441-450 | 88-90 | 5642-5744 | 10161-10222 | 15749-15820 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 64 | 16 | rvisor | 2 | 26407-26796 | 5078-5272 | 324980-337384 | 1580-1662 | 3239-3518 | 224 | 22 | 0 | 880 |
| RingAppend | 64 | 64 | 16 | nats-js-r3 | 2 | 416-422 | 81-84 | 5165-5365 | 191536-198774 | 213304-217146 | 0 | 0 | 0 | 21 |
| RingAppend | 1024 | 1 | 1 | rvisor | 2 | 15136-15344 | 3027-3069 | 3027-3069 | 307-308 | 458-472 | 0 | 0 | 0 | 55 |
| RingAppend | 1024 | 1 | 1 | nats-js-r3 | 2 | 11550-11992 | 2310-2398 | 2310-2398 | 404-420 | 668-680 | 0 | 0 | 0 | 20 |
| RingAppend | 1024 | 1 | 16 | rvisor | 2 | 64217-64314 | 12573-12842 | 12573-12842 | 1060-1065 | 1559-1632 | 0 | 0 | 0 | 311 |
| RingAppend | 1024 | 1 | 16 | nats-js-r3 | 2 | 18620-18788 | 3723-3756 | 3723-3756 | 4186-4261 | 7406-7497 | 0 | 0 | 0 | 36 |
| RingAppend | 1024 | 64 | 1 | rvisor | 2 | 2179-2467 | 436-464 | 27886-29685 | 811-880 | 2701-4136 | 13 | 1 | 0 | 879 |
| RingAppend | 1024 | 64 | 1 | nats-js-r3 | 2 | 400-400 | 80-80 | 5108-5112 | 12279-12416 | 14386-15415 | 0 | 0 | 0 | 35 |
| RingAppend | 1024 | 64 | 16 | rvisor | 2 | 3156-3381 | 599-631 | 38307-40371 | 7558-7635 | 416658-617793 | 328 | 70 | 0 | 1173 |
| RingAppend | 1024 | 64 | 16 | nats-js-r3 | 2 | 352-368 | 69-71 | 4406-4566 | 225456-232846 | 242797-250698 | 0 | 0 | 0 | 34 |
| DictGet | 64 | 1 | 1 | rvisor | 2 | 48373-48903 | 9674-9780 | 9674-9780 | 101-102 | 129-130 | 0 | 0 | 0 | 4 |
| DictGet | 64 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGet | 64 | 1 | 16 | rvisor | 2 | 187789-191581 | 37555-38313 | 37555-38313 | 413-422 | 602-612 | 0 | 0 | 0 | 9 |
| DictGet | 64 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGetStale | 64 | 1 | 1 | rvisor | 2 | 214501-215679 | 42900-43136 | 42900-43136 | 23-23 | 37-37 | 0 | 0 | 0 | 4 |
| DictGetStale | 64 | 1 | 1 | nats-js-r3 | 2 | 69096-69691 | 13819-13938 | 13819-13938 | 53-54 | 151-152 | 0 | 0 | 0 | 20 |
| DictGetStale | 64 | 1 | 16 | rvisor | 2 | 547446-551436 | 109485-110282 | 109485-110282 | 136-138 | 264-268 | 0 | 0 | 0 | 8 |
| DictGetStale | 64 | 1 | 16 | nats-js-r3 | 2 | 201324-203068 | 40260-40610 | 40260-40610 | 306-315 | 1462-1508 | 0 | 0 | 0 | 21 |
| DictGetReplica | 64 | 1 | 1 | rvisor | 2 | 82611-215193 | 16522-43039 | 16522-43039 | 23-59 | 37-78 | 0 | 0 | 0 | 4 |
| DictGetReplica | 64 | 1 | 1 | nats-js-r3 | 2 | 46705-46755 | 9341-9351 | 9341-9351 | 116-116 | 157-157 | 0 | 0 | 0 | 20 |
| DictGetReplica | 64 | 1 | 16 | rvisor | 2 | 437542-442728 | 87507-88544 | 87507-88544 | 63-73 | 1085-1196 | 0 | 0 | 0 | 6 |
| DictGetReplica | 64 | 1 | 16 | nats-js-r3 | 2 | 174283-176967 | 34853-35389 | 34853-35389 | 371-378 | 1769-1802 | 0 | 0 | 0 | 20 |
- CounterAdd on NATS: no NATS atomic add is driven: on 2.10 a KV counter is a read plus a revision-checked write, retried under contention (stream counters arrived in 2.12 and are not driven here).
- DictGet on NATS: NATS has no linearizable read: DIRECT.GET is answered by one replica from its own store without a quorum round (DictGetStale asks through the stream leader's server, DictGetReplica through all three).
- Each range is min-max over a cell's trials; a trial that did not finish is not in it. p50 and p99 are nearest-rank over one trial's successful calls, so below 100 samples p99 is the largest. A trial with errors in more than 1% of its calls is in the range and also FAILED. Peak RSS is the largest server's VmHWM over the cell's trials.
failures=0
test multihost_local ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 384.26s

step=local exit=0
```

## Raft Leader Reads: Sound Leader Lease vs ReadIndex (decided: sound leader leases enabled by default)

- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test replication_bench bench_3node_raft_leader_reads_lease_vs_read_index -- --ignored --nocapture --test-threads=1
  ```
- **Commit:** `af27095ca0953e2ee220edf33f0224429bdf36f2` (branch `data-raft-lease`, stacked on control PR #434 `control-raft-followups`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. Shared host: 1-minute load average 16.76 at start, 26.25 at end (32 logical CPUs).
- **What it measures:** 3-node `WalDurability::Fdatasync` Raft cluster over TCP loopback (`127.0.0.1:0`), 5 trials, 2 s per cell after 200 ms warmup, alternating mode order on every trial (odd trials: `ReadIndex` then `LeaderLease`; even trials: `LeaderLease` then `ReadIndex`) within the same invocation. Both modes serve linearizable reads (`FLAG_STALE_OK` unset) on 64 B `DictGet` and `CounterGet` with 1 and 16 closed-loop clients:
  - `ReadIndex`: `RaftConfig::lease_reads = false`; every linearizable read pays a `ReadIndex` quorum heartbeat round.
  - `LeaderLease`: `RaftConfig::lease_reads = true`, `lease_margin_ms = 30` (default `heartbeat_interval_ms = 30`, `election_timeout_min_ms = 120`); `RaftDataLog::linearize_barrier()` checks `ReplicatedLog::has_lease()` (lock-free atomic deadline check) and falls back to `ReadIndex` whenever the lease is inactive or expired.

| op | clients | mode | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | speedup vs ReadIndex (min-max, med) | errors |
|---|---:|---|---:|---:|---:|---:|---:|
| DictGet | 1 | ReadIndex | 2339-2509 | 336-412 | 500-2772 | 1.00x | 0 |
| DictGet | 1 | LeaderLease | 10546-17371 | 23-90 | 145-178 | 4.51x-7.33x (4.75x) | 0 |
| DictGet | 16 | ReadIndex | 25309-29481 | 537-619 | 644-2499 | 1.00x | 0 |
| DictGet | 16 | LeaderLease | 152902-691144 | 16-113 | 109-179 | 5.19x-27.30x (21.43x) | 0 |
| CounterGet | 1 | ReadIndex | 2085-2865 | 332-479 | 671-1449 | 1.00x | 0 |
| CounterGet | 1 | LeaderLease | 10587-31062 | 16-91 | 145-154 | 3.69x-13.97x (5.56x) | 0 |
| CounterGet | 16 | ReadIndex | 25971-29276 | 556-582 | 665-2220 | 1.00x | 0 |
| CounterGet | 16 | LeaderLease | 144592-721942 | 16-113 | 94-194 | 5.07x-27.80x (6.19x) | 0 |

- **Decision:** enable sound leader leases by default in `rvisor-infra-data` Raft mode (with `--no-raft-lease-reads` and `--raft-lease-margin-ms` overrides in `main.rs`, and automatic `ReadIndex` fallback in `RaftDataLog::linearize_barrier()` when `has_lease()` is false). Every row is decisively outside the spread across all 5 alternating trials with 0 errors and 0 redirects: 1-client linearizable read throughput improves by 3.69x-13.97x (p50 down from 332-479 us to 16-91 us), and 16-client throughput improves by 5.07x-27.80x (up to 691k-722k ops/s, matching leader-local `CounterGetStale` while preserving linearizability).
- **Not verified here:** bare-metal Linux (non-WSL2), idle host, arm64, or cross-host network latency (where avoiding a quorum RTT per read will widen the advantage further).

```text
trial=1/5 op=DictGet clients=1 mode=ReadIndex ops/s=2509 p50_us=388 p99_us=500 redirects=0 errors=0
trial=1/5 op=DictGet clients=1 mode=LeaderLease ops/s=12514 p50_us=80 p99_us=150 redirects=0 errors=0
trial=1/5 op=DictGet clients=16 mode=ReadIndex ops/s=25309 p50_us=619 p99_us=1755 redirects=0 errors=0
trial=1/5 op=DictGet clients=16 mode=LeaderLease ops/s=677408 p50_us=16 p99_us=117 redirects=0 errors=0
trial=1/5 op=CounterGet clients=1 mode=ReadIndex ops/s=2865 p50_us=332 p99_us=1145 redirects=0 errors=0
trial=1/5 op=CounterGet clients=1 mode=LeaderLease ops/s=10587 p50_us=91 p99_us=154 redirects=0 errors=0
trial=1/5 op=CounterGet clients=16 mode=ReadIndex ops/s=27028 p50_us=582 p99_us=995 redirects=0 errors=0
trial=1/5 op=CounterGet clients=16 mode=LeaderLease ops/s=167325 p50_us=111 p99_us=179 redirects=0 errors=0
trial=2/5 op=DictGet clients=1 mode=LeaderLease ops/s=11307 p50_us=85 p99_us=145 redirects=0 errors=0
trial=2/5 op=DictGet clients=1 mode=ReadIndex ops/s=2458 p50_us=392 p99_us=567 redirects=0 errors=0
trial=2/5 op=DictGet clients=16 mode=LeaderLease ops/s=152902 p50_us=113 p99_us=178 redirects=0 errors=0
trial=2/5 op=DictGet clients=16 mode=ReadIndex ops/s=29481 p50_us=537 p99_us=644 redirects=0 errors=0
trial=2/5 op=CounterGet clients=1 mode=LeaderLease ops/s=14398 p50_us=78 p99_us=148 redirects=0 errors=0
trial=2/5 op=CounterGet clients=1 mode=ReadIndex ops/s=2587 p50_us=366 p99_us=1449 redirects=0 errors=0
trial=2/5 op=CounterGet clients=16 mode=LeaderLease ops/s=243301 p50_us=38 p99_us=177 redirects=0 errors=0
trial=2/5 op=CounterGet clients=16 mode=ReadIndex ops/s=29276 p50_us=578 p99_us=946 redirects=0 errors=0
trial=3/5 op=DictGet clients=1 mode=ReadIndex ops/s=2339 p50_us=412 p99_us=582 redirects=0 errors=0
trial=3/5 op=DictGet clients=1 mode=LeaderLease ops/s=10546 p50_us=90 p99_us=158 redirects=0 errors=0
trial=3/5 op=DictGet clients=16 mode=ReadIndex ops/s=25317 p50_us=619 p99_us=1262 redirects=0 errors=0
trial=3/5 op=DictGet clients=16 mode=LeaderLease ops/s=691144 p50_us=16 p99_us=109 redirects=0 errors=0
trial=3/5 op=CounterGet clients=1 mode=ReadIndex ops/s=2224 p50_us=479 p99_us=874 redirects=0 errors=0
trial=3/5 op=CounterGet clients=1 mode=LeaderLease ops/s=31062 p50_us=16 p99_us=149 redirects=0 errors=0
trial=3/5 op=CounterGet clients=16 mode=ReadIndex ops/s=25971 p50_us=580 p99_us=2220 redirects=0 errors=0
trial=3/5 op=CounterGet clients=16 mode=LeaderLease ops/s=721942 p50_us=16 p99_us=94 redirects=0 errors=0
trial=4/5 op=DictGet clients=1 mode=LeaderLease ops/s=11368 p50_us=88 p99_us=161 redirects=0 errors=0
trial=4/5 op=DictGet clients=1 mode=ReadIndex ops/s=2394 p50_us=336 p99_us=2772 redirects=0 errors=0
trial=4/5 op=DictGet clients=16 mode=LeaderLease ops/s=322739 p50_us=19 p99_us=179 redirects=0 errors=0
trial=4/5 op=DictGet clients=16 mode=ReadIndex ops/s=28213 p50_us=562 p99_us=685 redirects=0 errors=0
trial=4/5 op=CounterGet clients=1 mode=LeaderLease ops/s=11190 p50_us=85 p99_us=150 redirects=0 errors=0
trial=4/5 op=CounterGet clients=1 mode=ReadIndex ops/s=2293 p50_us=406 p99_us=682 redirects=0 errors=0
trial=4/5 op=CounterGet clients=16 mode=LeaderLease ops/s=168697 p50_us=111 p99_us=194 redirects=0 errors=0
trial=4/5 op=CounterGet clients=16 mode=ReadIndex ops/s=27506 p50_us=575 p99_us=715 redirects=0 errors=0
trial=5/5 op=DictGet clients=1 mode=ReadIndex ops/s=2370 p50_us=407 p99_us=712 redirects=0 errors=0
trial=5/5 op=DictGet clients=1 mode=LeaderLease ops/s=17371 p50_us=23 p99_us=178 redirects=0 errors=0
trial=5/5 op=DictGet clients=16 mode=ReadIndex ops/s=27493 p50_us=537 p99_us=2499 redirects=0 errors=0
trial=5/5 op=DictGet clients=16 mode=LeaderLease ops/s=589134 p50_us=16 p99_us=120 redirects=0 errors=0
trial=5/5 op=CounterGet clients=1 mode=ReadIndex ops/s=2085 p50_us=467 p99_us=671 redirects=0 errors=0
trial=5/5 op=CounterGet clients=1 mode=LeaderLease ops/s=17147 p50_us=76 p99_us=145 redirects=0 errors=0
trial=5/5 op=CounterGet clients=16 mode=ReadIndex ops/s=28527 p50_us=556 p99_us=665 redirects=0 errors=0
trial=5/5 op=CounterGet clients=16 mode=LeaderLease ops/s=144592 p50_us=113 p99_us=178 redirects=0 errors=0
```

## Raw Output

```text
=== RUN 1 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   17280571 msgs/s (1054.7 MiB/s) in 0.038s
Ring fetch  (durable=false, 64B):   11584070 msgs/s (2097152 msgs in 0.181s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1588822 msgs/s (1551.6 MiB/s) in 0.103s
Ring fetch  (durable=false, 1024B):    1442715 msgs/s (2097152 msgs in 1.454s)
Queue put+get single-reader (64B, batch=256):    1382388 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     878743 msgs/s (single-reader speedup: 1.57x)
Dict put (durable=false, 64B, batch=64):     642352 keys/s
Dict get (durable=false, 64B, batch=64):     742340 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      22567 keys/s
Counter add (durable=false, unary RTT):      13550 ops/s
Counter add (durable=true fdatasync, unary RTT):        699 ops/s
Lock acq+rel (InMemory log):       6561 cycles/s
Lock acq+rel (WAL fdatasync):        360 cycles/s
Future create+resolve+await (InMemory log):       4210 ops/s
Future create+resolve+await (WAL fdatasync):        356 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       6583 ops/s (9.42x over 1-thread)
=== RUN 2 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   17072725 msgs/s (1042.0 MiB/s) in 0.038s
Ring fetch  (durable=false, 64B):   13351314 msgs/s (2097152 msgs in 0.157s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1742817 msgs/s (1702.0 MiB/s) in 0.094s
Ring fetch  (durable=false, 1024B):    1660511 msgs/s (2097152 msgs in 1.263s)
Queue put+get single-reader (64B, batch=256):    1440868 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     918756 msgs/s (single-reader speedup: 1.57x)
Dict put (durable=false, 64B, batch=64):     728920 keys/s
Dict get (durable=false, 64B, batch=64):     796677 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      52965 keys/s
Counter add (durable=false, unary RTT):      13653 ops/s
Counter add (durable=true fdatasync, unary RTT):        891 ops/s
Lock acq+rel (InMemory log):       6746 cycles/s
Lock acq+rel (WAL fdatasync):        455 cycles/s
Future create+resolve+await (InMemory log):       4180 ops/s
Future create+resolve+await (WAL fdatasync):        451 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       6308 ops/s (7.08x over 1-thread)
=== RUN 3 ===
=== rvisor-infra-data TCP loopback microbenchmarks ===
Ring append (durable=false, 64B, batch=1024, pipe=8):   18230646 msgs/s (1112.7 MiB/s) in 0.036s
Ring fetch  (durable=false, 64B):   13466804 msgs/s (2097152 msgs in 0.156s)
Ring append (durable=false, 1024B, batch=256, pipe=8):    1681152 msgs/s (1641.8 MiB/s) in 0.097s
Ring fetch  (durable=false, 1024B):    1646348 msgs/s (2097152 msgs in 1.274s)
Queue put+get single-reader (64B, batch=256):    1455145 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     953890 msgs/s (single-reader speedup: 1.53x)
Dict put (durable=false, 64B, batch=64):     750653 keys/s
Dict get (durable=false, 64B, batch=64):     789095 keys/s
Dict put (durable=true fdatasync, 64B, batch=64):      48484 keys/s
Counter add (durable=false, unary RTT):      13802 ops/s
Counter add (durable=true fdatasync, unary RTT):        770 ops/s
Lock acq+rel (InMemory log):       6656 cycles/s
Lock acq+rel (WAL fdatasync):        454 cycles/s
Future create+resolve+await (InMemory log):       4171 ops/s
Future create+resolve+await (WAL fdatasync):        443 ops/s
Counter add (durable=true fdatasync, 16-thread group-commit):       5237 ops/s (6.80x over 1-thread)
```

## Raft Leader Stop: SIGTERM vs SIGKILL (write-unavailable gap)

- **Command:** `cargo test --release -p rvisor-infra-data --test shutdown -- --ignored --nocapture --test-threads=1 bench_leader`, run three times back to back.
- **Commit:** `e514ce7` (branch `data-graceful-term`). There the Raft stop waited on a per-request count of replicated mutations. The stop order changed after review (`d0d3885`: count connections in their request loop, then the reaper), so the measurement was repeated at `3fb7e75`, and again at `61ed502` after the stop moved to per-connection dispatch flags. Both are in the subsections after the raw output below; the latest is the one that describes the code. The first two are kept for the record.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a WSL2 VHDX, not real NVMe. Shared host: 1-minute load average 70-108 on 32 threads during the runs.
- **Method:** every trial starts a fresh three-process cluster (`--durability fdatasync`, default election timeout 120-240 ms with PreVote) and runs four clients that alternate a durable `CounterAdd` and a one-item durable `RingAppend`, follow `NotLeader` hints, and leave a member that answers `Draining` for one second. Each trial sends one signal to the leader: SIGTERM, SIGKILL, or nothing (the control, same load for the same time). `gap_ms` is the silence, across all clients, that ends at the first write acknowledged by another member after the signal; `failover_ms` runs from the signal to that write; `max_silence_ms` is the longest silence in the trial. An unknown outcome is a write whose answer was neither an acknowledgement nor a clean refusal (`NotLeader`, `Draining`). After each trial the counter and the ring are read back: `lost` and `duplicated` were 0 in every trial. The order of the three kinds rotates from trial to trial.

### Result (min-max over 3 trials per kind, per run)

| run | leader gets | gap_ms | failover_ms | unknown outcomes on the stopped leader | unknown on other members |
|---|---|---|---|---|---|
| 1 | SIGTERM | 144.0-212.7 | 189.9-244.3 | 0 | 0 |
| 1 | SIGKILL | 195.6-860.8 | 195.2-629.8 | 4 | 0-1 |
| 1 | nothing | - | - | 0 | 0-1 |
| 2 | SIGTERM | 177.5-280.1 | 192.9-335.4 | 0 | 0-2 |
| 2 | SIGKILL | 160.3-202.9 | 159.1-195.2 | 4 | 0-2 |
| 2 | nothing | - | - | 0 | 0 |
| 3 | SIGTERM | 161.7-198.0 | 200.5-248.1 | 0 | 0 |
| 3 | SIGKILL | 154.6-202.0 | 155.0-183.7 | 4 | 0 |
| 3 | nothing | - | - | 0 | 0 |

### Decided

- SIGTERM ends every request the leader had taken with an answer: 0 unknown outcomes on the stopped leader in 9 of 9 trials, against 4 in 9 of 9 for SIGKILL (one per client, the request in flight: "server closed connection before reply").
- The gap is not shortened. The SIGTERM and SIGKILL ranges overlap in every run, so nothing is decided about which is shorter. Both are bounded below by the followers' election timeout, because `rvisor_infra_log::raft` has no leadership transfer: a stopping leader stops its node and the group waits out the timeout as it does after a crash. SIGTERM's `failover_ms` includes the drain before the Raft node stops (the leader exits 164-206 ms after the signal, most of it waiting for idle connections to go quiet; the Raft node stops before that).
- The unknown outcomes on other members (0-2 per run, in the SIGTERM, SIGKILL and control rows alike, at times up to 2.4 s before or 2 s after the signal) are `proposal outcome unknown: not leader`: a leader deposed under a slow `fdatasync` (issue 301), not the shutdown.
- The first SIGKILL trial of run 1 was the first cluster of the run and saw a 7.5 s silence with 2581 redirects; the host was loaded and that trial says nothing about either signal.

### Raw output

#### Run 1

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-2 led=true exit_ms=523.9 exit_code=None failover_ms=629.8 gap_ms=860.8 max_silence_ms=7555.5 acked=97 acked_by_members=3 unknown_on_stopped_leader=4 unknown_elsewhere=1 draining=0 redirects=2581 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 524.4 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 524.3 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 524.0 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 1487.9 ms from the signal on node-1: timeout: proposal outcome unknown: not leader (term=4, hint=None)
[trial=1] signal=KILL unknown at 524.1 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=48.7 acked=244 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-3 led=true exit_ms=171.6 exit_code=Some(0) failover_ms=189.9 gap_ms=144.0 max_silence_ms=144.0 acked=418 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=52 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-2 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=44.2 acked=284 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-3 led=true exit_ms=191.9 exit_code=Some(0) failover_ms=232.7 gap_ms=178.1 max_silence_ms=178.1 acked=326 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=64 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-3 led=true exit_ms=4.3 exit_code=None failover_ms=195.2 gap_ms=195.6 max_silence_ms=195.6 acked=274 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=77 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 4.1 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 3.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 4.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 4.4 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-1 led=true exit_ms=164.1 exit_code=Some(0) failover_ms=244.3 gap_ms=212.7 max_silence_ms=212.7 acked=282 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=92 lost=0 duplicated=0
[trial=3] signal=KILL leader=node-3 led=true exit_ms=1.7 exit_code=None failover_ms=267.5 gap_ms=268.5 max_silence_ms=268.5 acked=244 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=106 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 1.7 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 1.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 1.4 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 1.4 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=292.6 acked=237 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=1 draining=0 redirects=2 lost=0 duplicated=0
[trial=3] signal=NONE unknown at 2046.1 ms from the signal on node-3: timeout: proposal outcome unknown: not leader (term=1, hint=None)
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 144.0-212.7 | 189.9-244.3 | 144.0-212.7 | 0.0-0.0 | 0.0-0.0 |
| SIGKILL | 3 | 195.6-860.8 | 195.2-629.8 | 195.6-7555.5 | 4.0-4.0 | 0.0-1.0 |
| nothing | 3 | - | - | 44.2-292.6 | 0.0-0.0 | 0.0-1.0 |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 42.69s
```

#### Run 2

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-2 led=true exit_ms=10.8 exit_code=None failover_ms=159.1 gap_ms=160.3 max_silence_ms=160.3 acked=366 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=54 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 10.2 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 10.5 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 10.3 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 10.8 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=47.2 acked=358 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-2 led=true exit_ms=165.3 exit_code=Some(0) failover_ms=192.9 gap_ms=177.5 max_silence_ms=177.5 acked=400 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=92 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=18.2 acked=380 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-1 led=true exit_ms=165.0 exit_code=Some(0) failover_ms=225.7 gap_ms=189.6 max_silence_ms=189.6 acked=302 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=98 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-1 led=true exit_ms=43.8 exit_code=None failover_ms=191.0 gap_ms=202.9 max_silence_ms=202.9 acked=238 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=57 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 43.3 ms from the signal on node-1: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 43.4 ms from the signal on node-1: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 43.5 ms from the signal on node-1: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 63.1 ms from the signal on node-1: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-3 led=true exit_ms=172.8 exit_code=Some(0) failover_ms=335.4 gap_ms=280.1 max_silence_ms=280.1 acked=158 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=2 draining=4 redirects=172 lost=0 duplicated=0
[trial=3] signal=TERM unknown at 2031.2 ms from the signal on node-1: timeout: proposal outcome unknown: not leader (term=2, hint=None)
[trial=3] signal=TERM unknown at 2031.3 ms from the signal on node-1: timeout: proposal outcome unknown: not leader (term=2, hint=None)
[trial=3] signal=KILL leader=node-2 led=true exit_ms=6.7 exit_code=None failover_ms=195.2 gap_ms=195.6 max_silence_ms=195.6 acked=340 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=2 draining=0 redirects=973 lost=0 duplicated=0
[trial=3] signal=KILL unknown at -2375.7 ms from the signal on node-2: timeout: proposal outcome unknown: not leader (term=1, hint=None)
[trial=3] signal=KILL unknown at 6.4 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=KILL unknown at -2375.8 ms from the signal on node-2: timeout: proposal outcome unknown: not leader (term=1, hint=None)
[trial=3] signal=KILL unknown at 6.2 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 5.7 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 6.1 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=44.3 acked=328 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 177.5-280.1 | 192.9-335.4 | 177.5-280.1 | 0.0-0.0 | 0.0-2.0 |
| SIGKILL | 3 | 160.3-202.9 | 159.1-195.2 | 160.3-202.9 | 4.0-4.0 | 0.0-2.0 |
| nothing | 3 | - | - | 18.2-47.2 | 0.0-0.0 | 0.0-0.0 |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 32.09s
```

#### Run 3

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-3 led=true exit_ms=4.3 exit_code=None failover_ms=183.7 gap_ms=183.5 max_silence_ms=183.5 acked=324 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=86 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 3.8 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 4.0 ms from the signal on node-3: io error: Connection reset by peer (os error 104)
[trial=1] signal=KILL unknown at 3.0 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 3.5 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=33.0 acked=246 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-3 led=true exit_ms=165.9 exit_code=Some(0) failover_ms=248.1 gap_ms=180.3 max_silence_ms=180.3 acked=246 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=88 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=132.2 acked=240 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-3 led=true exit_ms=170.2 exit_code=Some(0) failover_ms=200.5 gap_ms=161.7 max_silence_ms=161.7 acked=348 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=54 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-3 led=true exit_ms=15.0 exit_code=None failover_ms=155.0 gap_ms=154.6 max_silence_ms=462.4 acked=242 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=55 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 12.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 11.6 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 12.0 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 11.8 ms from the signal on node-3: io error: Connection reset by peer (os error 104)
[trial=3] signal=TERM leader=node-2 led=true exit_ms=206.0 exit_code=Some(0) failover_ms=240.4 gap_ms=198.0 max_silence_ms=198.0 acked=344 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=66 lost=0 duplicated=0
[trial=3] signal=KILL leader=node-3 led=true exit_ms=28.0 exit_code=None failover_ms=182.5 gap_ms=202.0 max_silence_ms=202.0 acked=304 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=41 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 26.4 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 26.7 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 26.0 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 27.1 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=117.3 acked=180 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 161.7-198.0 | 200.5-248.1 | 161.7-198.0 | 0.0-0.0 | 0.0-0.0 |
| SIGKILL | 3 | 154.6-202.0 | 155.0-183.7 | 183.5-462.4 | 4.0-4.0 | 0.0-0.0 |
| nothing | 3 | - | - | 33.0-132.2 | 0.0-0.0 | 0.0-0.0 |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 37.55s
```

### Re-run at `3fb7e75` (stop after every connection leaves its request loop)

- **Command, toolchain, machine, method:** as above, three runs back to back. The host was busier: 1-minute load average 125-181 on 32 threads.
- **What changed:** a Raft member now stops its node once every connection has left its request loop and the reaper has stopped. An idle connection notices the stop within its 100 ms read timeout, so the Raft stop can come up to 100 ms later than at `e514ce7`. The process still exits 164-171 ms after SIGTERM.

| run | leader gets | gap_ms | failover_ms | unknown outcomes on the stopped leader | unknown on other members |
|---|---|---|---|---|---|
| 1 | SIGTERM | 263.1-291.2 | 294.9-328.0 | 0 | 0-2 |
| 1 | SIGKILL | 171.0-299.7 | 168.9-294.2 | 4 | 0 |
| 1 | nothing | - | - | 0 | 0 |
| 2 | SIGTERM | 211.7-466.3 | 248.9-483.6 | 0 | 0-3 |
| 2 | SIGKILL | 171.5-373.5 | 171.3-367.8 | 4 | 0-2 |
| 2 | nothing | - | - | 0 | 0 |
| 3 | SIGTERM | 213.6-265.6 | 250.6-303.3 | 0 | 0 |
| 3 | SIGKILL | 179.8-419.1 | 176.3-345.0 | 4 | 0 |
| 3 | nothing | - | - | 0 | 0 |

- Unknown outcomes on the stopped leader: 0 in 9 of 9 SIGTERM trials and 4 in 9 of 9 SIGKILL trials, as at `e514ce7`.
- Gap: the SIGTERM and SIGKILL ranges overlap in every run, so again nothing is decided. In each run the lowest SIGTERM gap (212-263 ms) is above the lowest SIGKILL gap (171-180 ms). That is the direction the extra wait predicts, but the spread is wider than the difference, so it is an observation and not a measured cost.
- The unknown outcomes on other members (`proposal outcome unknown: not leader`, 0.9-1.8 s after the signal, after SIGTERM and after SIGKILL) come from the new leader being deposed under slow `fdatasync` (issue 301). This time the control trials saw none.

#### Run 1 at `3fb7e75`

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-2 led=true exit_ms=3.2 exit_code=None failover_ms=192.6 gap_ms=199.6 max_silence_ms=199.6 acked=272 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=59 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 5.1 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 4.7 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 4.8 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 6.3 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=48.4 acked=320 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-3 led=true exit_ms=168.6 exit_code=Some(0) failover_ms=315.7 gap_ms=284.7 max_silence_ms=284.7 acked=300 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=108 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=56.4 acked=300 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-3 led=true exit_ms=165.9 exit_code=Some(0) failover_ms=328.0 gap_ms=291.2 max_silence_ms=463.7 acked=260 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=166 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-3 led=true exit_ms=7.0 exit_code=None failover_ms=294.2 gap_ms=299.7 max_silence_ms=299.7 acked=270 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=111 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 6.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 6.5 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 6.7 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 6.4 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-3 led=true exit_ms=167.0 exit_code=Some(0) failover_ms=294.9 gap_ms=263.1 max_silence_ms=263.1 acked=99 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=2 draining=4 redirects=383 lost=0 duplicated=0
[trial=3] signal=TERM unknown at 907.8 ms from the signal on node-2: timeout: proposal outcome unknown: not leader (term=2, hint=None)
[trial=3] signal=TERM unknown at 907.5 ms from the signal on node-2: timeout: proposal outcome unknown: not leader (term=2, hint=None)
[trial=3] signal=KILL leader=node-1 led=true exit_ms=5.7 exit_code=None failover_ms=168.9 gap_ms=171.0 max_silence_ms=171.0 acked=250 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=80 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 2.7 ms from the signal on node-1: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 2.1 ms from the signal on node-1: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 2.9 ms from the signal on node-1: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 2.4 ms from the signal on node-1: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=79.4 acked=276 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 263.1-291.2 | 294.9-328.0 | 263.1-463.7 | 0.0-0.0 | 0.0-2.0 |
| SIGKILL | 3 | 171.0-299.7 | 168.9-294.2 | 171.0-299.7 | 4.0-4.0 | 0.0-0.0 |
| nothing | 3 | - | - | 48.4-79.4 | 0.0-0.0 | 0.0-0.0 |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 27.12s
```

#### Run 2 at `3fb7e75`

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-3 led=true exit_ms=4.0 exit_code=None failover_ms=208.6 gap_ms=216.1 max_silence_ms=216.1 acked=244 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=88 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 4.0 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 4.3 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 4.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 4.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=38.6 acked=314 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-3 led=true exit_ms=167.5 exit_code=Some(0) failover_ms=248.9 gap_ms=211.7 max_silence_ms=211.7 acked=232 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=126 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-2 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=70.4 acked=316 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-2 led=true exit_ms=169.0 exit_code=Some(0) failover_ms=366.3 gap_ms=347.1 max_silence_ms=347.1 acked=280 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=182 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-2 led=true exit_ms=5.2 exit_code=None failover_ms=367.8 gap_ms=373.5 max_silence_ms=373.5 acked=274 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=130 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 4.5 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 4.7 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 4.8 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 4.3 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-1 led=true exit_ms=170.9 exit_code=Some(0) failover_ms=483.6 gap_ms=466.3 max_silence_ms=466.3 acked=234 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=3 draining=4 redirects=267 lost=0 duplicated=0
[trial=3] signal=TERM unknown at 1755.2 ms from the signal on node-3: timeout: proposal outcome unknown: not leader (term=3, hint=None)
[trial=3] signal=TERM unknown at 1754.9 ms from the signal on node-3: timeout: proposal outcome unknown: not leader (term=3, hint=None)
[trial=3] signal=TERM unknown at 1754.4 ms from the signal on node-3: timeout: proposal outcome unknown: not leader (term=3, hint=None)
[trial=3] signal=KILL leader=node-2 led=true exit_ms=9.5 exit_code=None failover_ms=171.3 gap_ms=171.5 max_silence_ms=171.5 acked=177 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=2 draining=0 redirects=153 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 8.9 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 8.7 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 1063.9 ms from the signal on node-3: timeout: proposal outcome unknown: not leader (term=2, hint=None)
[trial=3] signal=KILL unknown at 9.2 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 1063.7 ms from the signal on node-3: timeout: proposal outcome unknown: not leader (term=2, hint=None)
[trial=3] signal=KILL unknown at 8.3 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=49.5 acked=282 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 211.7-466.3 | 248.9-483.6 | 211.7-466.3 | 0.0-0.0 | 0.0-3.0 |
| SIGKILL | 3 | 171.5-373.5 | 171.3-367.8 | 171.5-373.5 | 4.0-4.0 | 0.0-2.0 |
| nothing | 3 | - | - | 38.6-70.4 | 0.0-0.0 | 0.0-0.0 |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 29.06s
```

#### Run 3 at `3fb7e75`

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-3 led=true exit_ms=4.7 exit_code=None failover_ms=176.3 gap_ms=179.8 max_silence_ms=179.8 acked=314 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=68 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 5.0 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 4.8 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 4.5 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 4.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=32.2 acked=292 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-3 led=true exit_ms=168.0 exit_code=Some(0) failover_ms=250.6 gap_ms=228.4 max_silence_ms=228.4 acked=266 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=128 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=88.4 acked=246 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-2 led=true exit_ms=164.2 exit_code=Some(0) failover_ms=278.6 gap_ms=213.6 max_silence_ms=216.0 acked=232 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=118 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-2 led=true exit_ms=7.3 exit_code=None failover_ms=213.0 gap_ms=213.3 max_silence_ms=213.3 acked=252 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=82 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 7.7 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 7.4 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 7.8 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 7.5 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-3 led=true exit_ms=168.6 exit_code=Some(0) failover_ms=303.3 gap_ms=265.6 max_silence_ms=321.1 acked=238 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=152 lost=0 duplicated=0
[trial=3] signal=KILL leader=node-3 led=true exit_ms=314.0 exit_code=None failover_ms=345.0 gap_ms=419.1 max_silence_ms=419.1 acked=256 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=10 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 313.4 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 313.5 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 313.7 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 313.6 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=61.1 acked=308 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 213.6-265.6 | 250.6-303.3 | 216.0-321.1 | 0.0-0.0 | 0.0-0.0 |
| SIGKILL | 3 | 179.8-419.1 | 176.3-345.0 | 179.8-419.1 | 4.0-4.0 | 0.0-0.0 |
| nothing | 3 | - | - | 32.2-88.4 | 0.0-0.0 | 0.0-0.0 |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 22.30s
```

### Re-run at `61ed502` (stop once no connection is dispatching)

- **Command, toolchain, machine, method:** as above, three runs back to back. 1-minute load average 32-45 on 32 threads.
- **What changed since `3fb7e75`:** each connection in Raft mode raises its own flag around a dispatch, and the Raft stop waits for those flags and for the reaper. It no longer waits for idle connections. A connection blocked writing to a client that does not read no longer holds the stop either; `tests/shutdown.rs` `raft_leader_stop_is_not_held_by_a_client_that_does_not_read` covers that. The listener closes at the start of the drain. The process exits 161-171 ms after SIGTERM.

| run | leader gets | gap_ms | failover_ms | unknown outcomes on the stopped leader | unknown on other members |
|---|---|---|---|---|---|
| 1 | SIGTERM | 128.1-1482.1 | 134.6-1497.1 | 0 | 0 |
| 1 | SIGKILL | 140.8-221.2 | 140.9-220.4 | 4 | 0 |
| 1 | nothing | - | - | 0 | 0 |
| 2 | SIGTERM | 144.0-164.2 | 151.5-188.6 | 0 | 0 |
| 2 | SIGKILL | 142.8-229.8 | 142.4-228.6 | 4 | 0 |
| 2 | nothing | - | - | 0 | 0 |
| 3 | SIGTERM | 166.3-270.4 | 176.1-279.3 | 0 | 0 |
| 3 | SIGKILL | 171.5-246.8 | 171.1-245.0 | 4 | 0 |
| 3 | nothing | - | - | 0 | 0 |

- Unknown outcomes on the stopped leader: 0 in 9 of 9 SIGTERM trials and 4 in 9 of 9 SIGKILL trials, as in the two earlier measurements.
- Gap: the ranges overlap in every run, so nothing is decided. One SIGTERM trial (run 1, trial 3) took 1497 ms to fail over, with 1140 redirects. That is the sign of an election that took several rounds; the other eight SIGTERM trials took 135-279 ms. The earlier measurements had a SIGKILL trial like it (630 ms at `e514ce7`), so this one trial says nothing about the signal.
- Issue 426 (leadership transfer, accepted by control) is what would shorten the gap after SIGTERM.

#### Run 1 at `61ed502`

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-1 led=true exit_ms=2.8 exit_code=None failover_ms=140.9 gap_ms=140.8 max_silence_ms=140.8 acked=870 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=100 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 2.7 ms from the signal on node-1: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 2.7 ms from the signal on node-1: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 2.7 ms from the signal on node-1: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 2.7 ms from the signal on node-1: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=18.5 acked=986 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-1 led=true exit_ms=167.2 exit_code=Some(0) failover_ms=198.9 gap_ms=185.8 max_silence_ms=185.8 acked=794 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=274 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=52.9 acked=850 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-1 led=true exit_ms=165.6 exit_code=Some(0) failover_ms=134.6 gap_ms=128.1 max_silence_ms=128.1 acked=930 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=180 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-2 led=true exit_ms=2.2 exit_code=None failover_ms=160.3 gap_ms=161.4 max_silence_ms=161.4 acked=872 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=107 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 2.2 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 2.1 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 2.0 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 2.0 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-1 led=true exit_ms=165.0 exit_code=Some(0) failover_ms=1497.1 gap_ms=1482.1 max_silence_ms=1482.1 acked=934 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=1140 lost=0 duplicated=0
[trial=3] signal=KILL leader=node-2 led=true exit_ms=1.1 exit_code=None failover_ms=220.4 gap_ms=221.2 max_silence_ms=221.2 acked=1104 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=115 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 1.0 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 0.9 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 0.9 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 0.9 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=7.5 acked=826 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 128.1-1482.1 | 134.6-1497.1 | 128.1-1482.1 | 0.0-0.0 | 0.0-0.0 |
| SIGKILL | 3 | 140.8-221.2 | 140.9-220.4 | 140.8-221.2 | 4.0-4.0 | 0.0-0.0 |
| nothing | 3 | - | - | 7.5-52.9 | 0.0-0.0 | 0.0-0.0 |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 22.82s
```

#### Run 2 at `61ed502`

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-2 led=true exit_ms=2.1 exit_code=None failover_ms=142.4 gap_ms=142.8 max_silence_ms=142.8 acked=986 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=100 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 2.0 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 2.0 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 1.9 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 1.9 ms from the signal on node-2: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=12.9 acked=672 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-2 led=true exit_ms=170.7 exit_code=Some(0) failover_ms=188.6 gap_ms=164.2 max_silence_ms=164.2 acked=424 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=98 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=14.6 acked=470 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-3 led=true exit_ms=162.8 exit_code=Some(0) failover_ms=151.5 gap_ms=144.0 max_silence_ms=144.0 acked=1066 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=138 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-3 led=true exit_ms=1.5 exit_code=None failover_ms=228.6 gap_ms=229.8 max_silence_ms=229.8 acked=762 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=139 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 1.7 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 1.5 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 1.4 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 1.7 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-2 led=true exit_ms=168.3 exit_code=Some(0) failover_ms=163.1 gap_ms=156.2 max_silence_ms=156.2 acked=658 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=108 lost=0 duplicated=0
[trial=3] signal=KILL leader=node-3 led=true exit_ms=4.0 exit_code=None failover_ms=175.2 gap_ms=177.6 max_silence_ms=177.6 acked=726 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=121 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 4.0 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 3.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 3.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 3.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=7.8 acked=866 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 144.0-164.2 | 151.5-188.6 | 144.0-164.2 | 0.0-0.0 | 0.0-0.0 |
| SIGKILL | 3 | 142.8-229.8 | 142.4-228.6 | 142.8-229.8 | 4.0-4.0 | 0.0-0.0 |
| nothing | 3 | - | - | 7.8-14.6 | 0.0-0.0 | 0.0-0.0 |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 21.22s
```

#### Run 3 at `61ed502`

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-3 led=true exit_ms=1.1 exit_code=None failover_ms=171.1 gap_ms=171.5 max_silence_ms=171.5 acked=928 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=124 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 1.0 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 1.0 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 0.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 0.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=10.6 acked=752 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-2 led=true exit_ms=161.1 exit_code=Some(0) failover_ms=279.3 gap_ms=270.4 max_silence_ms=270.4 acked=638 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=196 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-2 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=23.2 acked=556 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-2 led=true exit_ms=166.2 exit_code=Some(0) failover_ms=253.6 gap_ms=241.8 max_silence_ms=241.8 acked=608 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=120 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-2 led=true exit_ms=7.1 exit_code=None failover_ms=172.8 gap_ms=176.2 max_silence_ms=176.2 acked=508 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=58 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 6.8 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 6.4 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 7.9 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 8.1 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-3 led=true exit_ms=168.1 exit_code=Some(0) failover_ms=176.1 gap_ms=166.3 max_silence_ms=166.3 acked=646 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=160 lost=0 duplicated=0
[trial=3] signal=KILL leader=node-3 led=true exit_ms=1.9 exit_code=None failover_ms=245.0 gap_ms=246.8 max_silence_ms=246.8 acked=740 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=176 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 1.7 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 1.5 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 1.6 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 1.6 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-2 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=16.0 acked=736 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 166.3-270.4 | 176.1-279.3 | 166.3-270.4 | 0.0-0.0 | 0.0-0.0 |
| SIGKILL | 3 | 171.5-246.8 | 171.1-245.0 | 171.5-246.8 | 4.0-4.0 | 0.0-0.0 |
| nothing | 3 | - | - | 10.6-23.2 | 0.0-0.0 | 0.0-0.0 |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 21.61s
```

## WAL Group Commit: Thread Committer vs Leader/Follower (tmpfs: leader/follower; WSL2 disk: nothing decided)

- **Commit:** `00f8b00`, the last commit where both committers are selectable (`RVISOR_DATA_WAL_COMMITTER=thread` picks the old dedicated committer thread; unset is leader/follower). The commit after it removed the thread committer. It stays reachable from the `data-commit-inline` branch and its pull request head. Run from a detached worktree at that commit (`git worktree add --detach <dir> 00f8b00`):
  ```sh
  for i in 1 2 3; do TMPDIR=/dev/shm timeout 900 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5; done
  for i in 1 2 3; do TMPDIR=/tmp timeout 900 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5; done
  ```
  `TMPDIR` holds every server's state directory and Valkey's AOF, so it picks the filesystem. Each trial `1 passed; 0 failed`.
- **Toolchain, profile:** `rustc 1.100.0`, release.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores, 32 threads), 78 GiB, Ubuntu 24.04 on WSL2, kernel 6.18. `/dev/shm` is tmpfs; `/tmp` is ext4 on the WSL2 virtual disk. Shared host: load average 110-119 on 32 threads during the run. Valkey 7.2.14, `appendfsync=always`.
- **What it measures:** `bench_5`, every durable write row of the comparator bench, four servers in one process run: `rvisor WAL buffered` (no sync), `rvisor fsync thread`, `rvisor fsync leader`, Valkey. Both committers carry the `DictPut` change of `00f8b00`, so the columns differ only in the committer. tmpfs makes `fdatasync` nearly free, so the tmpfs rows measure the CPU and thread hand-off cost of each committer, not disk latency.

### tmpfs, 3 trials, min-max

| row | buffered /s | thread /s | leader /s | Valkey /s | thread p50 us | leader p50 us | leader/thread (same trial) | throughput; p50 |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| CounterAdd 1c P=1 | 7,168-35,189 | 9,739-27,589 | 13,314-31,224 | 14,644-29,666 | 32.5-35.2 | 23.0-23.9 | 0.87x-1.45x | overlap; p50 leader lower, disjoint |
| CounterAdd 1c P=16 | 305,273-382,899 | 242,484-359,725 | 205,453-477,826 | 136,318-263,621 | 36.3-39.1 | 26.7-27.7 | 0.85x-1.54x | overlap; p50 leader lower, disjoint |
| DictPut 1c P=1 | 24,738-35,856 | 9,209-16,878 | 26,136-39,928 | 16,777-28,320 | 34.6-36.0 | 22.2-23.4 | 1.83x-3.17x | leader ahead, disjoint; p50 leader lower, disjoint |
| DictPut 1c B=64 | 781,474-1,161,507 | 403,186-1,096,755 | 553,401-1,192,279 | 351,437-1,016,970 | 49.8-65.9 | 41.2-42.6 | 1.09x-1.82x | overlap; p50 leader lower, disjoint |
| Lock 1c | 6,204-11,708 | 1,595-9,948 | 9,744-12,172 | 2,943-6,850 | 84.1-102.2 | 64.9-69.8 | 0.98x-7.63x | overlap; p50 leader lower, disjoint |
| CounterAdd 16c P=1 | 51,228-114,201 | 22,403-31,528 | 26,982-33,189 | 20,148-23,540 | 304.4-597.4 | 216.1-289.4 | 1.02x-1.21x | overlap; p50 leader lower, disjoint |
| CounterAdd 16c P=16 | 688,697-1,009,686 | 249,022-392,831 | 253,416-490,157 | 80,000-293,299 | 346.5-532.5 | 221.9-350.5 | 1.02x-1.48x | overlap; p50 overlap |
| DictPut 16c P=1 | 32,372-83,647 | 13,547-35,830 | 24,293-38,266 | 29,415-34,212 | 261.0-643.0 | 220.8-334.5 | 1.07x-2.40x | overlap; p50 overlap |
| DictPut 16c B=64 | 1,023,082-1,130,326 | 418,809-546,174 | 645,222-706,738 | 620,334-1,115,558 | 1059.9-1207.0 | 645.5-1006.6 | 1.25x-1.69x | leader ahead, disjoint; p50 leader lower, disjoint |
| Lock 16c | 21,161-27,585 | 7,834-10,258 | 16,237-20,816 | 8,853-11,293 | 742.3-1050.3 | 439.9-559.7 | 2.03x-2.07x | leader ahead, disjoint; p50 leader lower, disjoint |

### WSL2 disk (ext4 on the virtual disk), 3 trials, min-max

| row | buffered /s | thread /s | leader /s | Valkey /s | thread p50 us | leader p50 us | leader/thread (same trial) | throughput; p50 |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| CounterAdd 1c P=1 | 25,043-37,537 | 142-349 | 116-278 | 84-259 | 1906.8-6424.9 | 2616.0-4660.6 | 0.33x-1.96x | overlap; p50 overlap |
| CounterAdd 1c P=16 | 271,980-541,936 | 1,536-2,943 | 1,992-3,564 | 294-3,603 | 4293.2-6461.9 | 3429.6-6216.2 | 1.01x-1.30x | overlap; p50 overlap |
| DictPut 1c P=1 | 20,449-34,090 | 100-161 | 76-157 | 86-166 | 5304.0-7714.8 | 4402.9-6207.8 | 0.47x-1.32x | overlap; p50 overlap |
| DictPut 1c B=64 | 468,740-1,281,428 | 10,295-17,848 | 6,948-21,101 | 6,793-14,660 | 2580.3-5323.8 | 2178.5-6640.1 | 0.53x-1.35x | overlap; p50 overlap |
| Lock 1c | 1,689-12,323 | 30-131 | 82-131 | 31-143 | 6426.0-12092.9 | 6297.7-8320.8 | 0.82x-2.73x | overlap; p50 overlap |
| CounterAdd 16c P=1 | 65,103-92,583 | 718-4,812 | 922-3,971 | 510-3,714 | 2586.7-6928.9 | 3023.5-10001.0 | 0.83x-1.28x | overlap; p50 overlap |
| CounterAdd 16c P=16 | 511,312-829,599 | 4,320-33,569 | 25,736-33,385 | 34,448-39,482 | 5333.4-7580.6 | 4640.0-8228.4 | 0.91x-5.96x | overlap; p50 overlap |
| DictPut 16c P=1 | 49,416-82,143 | 579-2,033 | 1,488-2,802 | 1,888-4,056 | 3688.9-8453.9 | 4775.4-7898.3 | 0.94x-2.57x | overlap; p50 overlap |
| DictPut 16c B=64 | 505,515-1,143,995 | 62,263-116,262 | 23,464-116,837 | 54,215-98,273 | 6964.0-11951.0 | 8013.8-12016.9 | 0.38x-1.50x | overlap; p50 overlap |
| Lock 16c | 4,019-38,441 | 190-1,352 | 266-951 | 143-999 | 10393.9-21091.0 | 15634.6-32608.3 | 0.57x-1.40x | overlap; p50 overlap |

### What was decided

- **tmpfs (hand-off cost):** leader/follower has the lower p50 with disjoint spreads on 8 of 10 rows (1-client rows: 22-24 vs 33-36 us for CounterAdd and DictPut P=1, 65-70 vs 84-102 us for Lock); on `CounterAdd 16c P=16` and `DictPut 16c P=1` the p50 spreads overlap. Throughput spreads are disjoint in its favour on `DictPut 1c P=1` (1.83-3.17x), `DictPut 16c B=64` (1.25-1.69x) and `Lock 16c` (2.03-2.07x) and overlap on the other rows; the throughput mean is dominated by load-induced tails on this host. No row has the thread committer ahead outside the spread. This supports dropping the thread committer, as `2b42313` did.
- **WSL2 disk:** a synced op cost 1.9-7.7 ms at p50 on the 1-client P=1 rows during this run (one `fdatasync` each, slowed by the shared disk), and every row overlaps on both throughput and p50. Nothing is decided on this disk, in either direction.
- **Not measured here:** a real NVMe disk, where `fdatasync` is 50-150 us and the hand-off saved on tmpfs is a visible share of an op. The 1-client gap to Valkey found in "Rented NVMe run" (`COMPARATOR_BENCHMARKS.md`) needs that machine to re-measure.
- The leader/follower code at `00f8b00` predates two fixes on the branch (`085ec9b`: count writers, not enqueue calls, when deciding to wait for company; `96cbfbf`: read the thread id before taking the lock). By reading the code neither should move these rows (each `bench_5` client touches one object per burst, so enqueue calls and writers count the same); that is not measured, and the numbers above are for `00f8b00`, not the branch head.

### Raw output (`00f8b00`, six trials back to back, rows only)

```text
--- tmpfs trial 1 (start 2026-11-29T20:21:36Z)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                           7168 ops/s     op p50=   24.2us  p99=  5716.8us
  CounterAdd 1c P=1   rvisor fsync thread                           9739 ops/s     op p50=   35.2us  p99=  1494.0us
  CounterAdd 1c P=1   rvisor fsync leader                          13314 ops/s     op p50=   23.9us  p99=  1724.0us
  INCRBY     1c P=1   valkey appendfsync=always                    14644 ops/s     op p50=   24.8us  p99=  1110.5us
  CounterAdd 1c P=16  rvisor WAL buffered                         382899 ops/s     wave p50=   25.8us  p99=   112.6us
  CounterAdd 1c P=16  rvisor fsync thread                         242484 ops/s     wave p50=   36.3us  p99=   819.4us
  CounterAdd 1c P=16  rvisor fsync leader                         205453 ops/s     wave p50=   26.7us  p99=  1444.7us
  INCRBY     1c P=16  valkey appendfsync=always                   136318 ops/s     wave p50=   40.4us  p99=   652.3us
  DictPut    1c P=1   rvisor WAL buffered                          24738 ops/s     op p50=   23.0us  p99=    90.0us
  DictPut    1c P=1   rvisor fsync thread                          16878 ops/s     op p50=   35.0us  p99=   229.4us
  DictPut    1c P=1   rvisor fsync leader                          39928 ops/s     op p50=   22.4us  p99=    66.7us
  SET        1c P=1   valkey appendfsync=always                    16777 ops/s     op p50=   25.5us  p99=   625.3us
  DictPut    1c B=64  rvisor WAL buffered                        1161141 keys/s    batch p50=   39.0us  p99=   352.3us
  DictPut    1c B=64  rvisor fsync thread                         497076 keys/s    batch p50=   53.9us  p99=  2822.9us
  DictPut    1c B=64  rvisor fsync leader                         553401 keys/s    batch p50=   41.2us  p99=  1373.8us
  MSET       1c B=64  valkey appendfsync=always                   351437 keys/s    batch p50=   52.1us  p99=  3546.4us
  Lock       1c       rvisor WAL buffered                           6478 cyc/s     cycle p50=   74.9us  p99=  3985.2us
  Lock       1c       rvisor fsync thread                           4276 cyc/s     cycle p50=   92.7us  p99=  3300.3us
  Lock       1c       rvisor fsync leader                          11242 cyc/s     cycle p50=   64.9us  p99=   175.7us
  Lock       1c       valkey appendfsync=always                     6850 cyc/s     cycle p50=   80.1us  p99=  3058.5us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                         51228 ops/s     op p50=  123.6us  p99=  4012.4us
  CounterAdd 16c P=1   rvisor fsync thread                         22403 ops/s     op p50=  597.4us  p99=  2648.1us
  CounterAdd 16c P=1   rvisor fsync leader                         26982 ops/s     op p50=  216.1us  p99=  7527.7us
  INCRBY     16c P=1   valkey appendfsync=always                   23540 ops/s     op p50=  248.8us  p99=  7343.1us
  CounterAdd 16c P=16  rvisor WAL buffered                        688697 ops/s     wave p50=  101.5us  p99=  3281.5us
  CounterAdd 16c P=16  rvisor fsync thread                        249022 ops/s     wave p50=  532.5us  p99=  7253.6us
  CounterAdd 16c P=16  rvisor fsync leader                        253416 ops/s     wave p50=  282.3us  p99= 12889.3us
  INCRBY     16c P=16  valkey appendfsync=always                   80000 ops/s     wave p50=  567.8us  p99= 21822.6us
  DictPut    16c P=1   rvisor WAL buffered                         32372 ops/s     op p50=  147.6us  p99=  7267.4us
  DictPut    16c P=1   rvisor fsync thread                         13547 ops/s     op p50=  643.0us  p99=  9248.1us
  DictPut    16c P=1   rvisor fsync leader                         32546 ops/s     op p50=  259.5us  p99=  5310.8us
  SET        16c P=1   valkey appendfsync=always                   32444 ops/s     op p50=  430.3us  p99=  2143.4us
  DictPut    16c B=64  rvisor WAL buffered                       1023082 keys/s    batch p50=  315.9us  p99=  6925.6us
  DictPut    16c B=64  rvisor fsync thread                        418809 keys/s    batch p50= 1115.1us  p99= 20815.1us
  DictPut    16c B=64  rvisor fsync leader                        706738 keys/s    batch p50=  645.5us  p99= 13545.2us
  MSET       16c B=64  valkey appendfsync=always                 1115558 keys/s    batch p50=  766.1us  p99=  3586.2us
  Lock       16c       rvisor WAL buffered                         25273 cyc/s     cycle p50=  205.8us  p99=  3912.0us
  Lock       16c       rvisor fsync thread                          7834 cyc/s     cycle p50= 1034.7us  p99= 13115.0us
  Lock       16c       rvisor fsync leader                         16237 cyc/s     cycle p50=  559.7us  p99=  6179.5us
  Lock       16c       valkey appendfsync=always                   11293 cyc/s     cycle p50= 1294.2us  p99=  4975.2us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 9.81s
--- tmpfs trial 2 (start 2026-11-29T20:21:46Z)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          35189 ops/s     op p50=   22.0us  p99=   126.1us
  CounterAdd 1c P=1   rvisor fsync thread                          21529 ops/s     op p50=   32.5us  p99=   131.6us
  CounterAdd 1c P=1   rvisor fsync leader                          31224 ops/s     op p50=   23.0us  p99=    81.1us
  INCRBY     1c P=1   valkey appendfsync=always                    29666 ops/s     op p50=   24.5us  p99=   203.8us
  CounterAdd 1c P=16  rvisor WAL buffered                         314232 ops/s     wave p50=   26.8us  p99=   677.6us
  CounterAdd 1c P=16  rvisor fsync thread                         359725 ops/s     wave p50=   39.1us  p99=   152.3us
  CounterAdd 1c P=16  rvisor fsync leader                         367421 ops/s     wave p50=   27.0us  p99=   145.1us
  INCRBY     1c P=16  valkey appendfsync=always                   263621 ops/s     wave p50=   39.5us  p99=   163.7us
  DictPut    1c P=1   rvisor WAL buffered                          26294 ops/s     op p50=   23.2us  p99=   109.6us
  DictPut    1c P=1   rvisor fsync thread                           9209 ops/s     op p50=   34.6us  p99=  2401.2us
  DictPut    1c P=1   rvisor fsync leader                          29151 ops/s     op p50=   22.2us  p99=    72.7us
  SET        1c P=1   valkey appendfsync=always                    28320 ops/s     op p50=   24.5us  p99=   119.1us
  DictPut    1c B=64  rvisor WAL buffered                         781474 keys/s    batch p50=   40.1us  p99=  1339.3us
  DictPut    1c B=64  rvisor fsync thread                        1096755 keys/s    batch p50=   49.8us  p99=   163.7us
  DictPut    1c B=64  rvisor fsync leader                        1192279 keys/s    batch p50=   41.3us  p99=   260.7us
  MSET       1c B=64  valkey appendfsync=always                  1016970 keys/s    batch p50=   47.6us  p99=   307.8us
  Lock       1c       rvisor WAL buffered                          11708 cyc/s     cycle p50=   64.3us  p99=   253.5us
  Lock       1c       rvisor fsync thread                           9948 cyc/s     cycle p50=   84.1us  p99=   266.9us
  Lock       1c       rvisor fsync leader                           9744 cyc/s     cycle p50=   69.8us  p99=   229.7us
  Lock       1c       valkey appendfsync=always                     4649 cyc/s     cycle p50=   86.3us  p99=  3769.0us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                        114201 ops/s     op p50=   64.7us  p99=  1783.2us
  CounterAdd 16c P=1   rvisor fsync thread                         31528 ops/s     op p50=  304.4us  p99=  4759.8us
  CounterAdd 16c P=1   rvisor fsync leader                         32290 ops/s     op p50=  289.4us  p99=  4371.6us
  INCRBY     16c P=1   valkey appendfsync=always                   20794 ops/s     op p50=  297.6us  p99=  7763.4us
  CounterAdd 16c P=16  rvisor WAL buffered                        849506 ops/s     wave p50=   89.9us  p99=  3604.1us
  CounterAdd 16c P=16  rvisor fsync thread                        250486 ops/s     wave p50=  504.0us  p99=  7988.3us
  CounterAdd 16c P=16  rvisor fsync leader                        370615 ops/s     wave p50=  350.5us  p99=  5050.3us
  INCRBY     16c P=16  valkey appendfsync=always                  282970 ops/s     wave p50=  568.1us  p99=  6176.2us
  DictPut    16c P=1   rvisor WAL buffered                         58710 ops/s     op p50=   96.2us  p99=  3276.9us
  DictPut    16c P=1   rvisor fsync thread                         20951 ops/s     op p50=  398.4us  p99=  5758.7us
  DictPut    16c P=1   rvisor fsync leader                         24293 ops/s     op p50=  334.5us  p99=  6004.5us
  SET        16c P=1   valkey appendfsync=always                   29415 ops/s     op p50=  399.7us  p99=  6336.2us
  DictPut    16c B=64  rvisor WAL buffered                       1130326 keys/s    batch p50=  219.8us  p99=  7804.2us
  DictPut    16c B=64  rvisor fsync thread                        546174 keys/s    batch p50= 1207.0us  p99= 10925.0us
  DictPut    16c B=64  rvisor fsync leader                        683942 keys/s    batch p50=  824.0us  p99=  9953.8us
  MSET       16c B=64  valkey appendfsync=always                  620334 keys/s    batch p50=  854.0us  p99= 10872.4us
  Lock       16c       rvisor WAL buffered                         27585 cyc/s     cycle p50=  197.6us  p99=  5549.8us
  Lock       16c       rvisor fsync thread                          8438 cyc/s     cycle p50= 1050.3us  p99= 10896.3us
  Lock       16c       rvisor fsync leader                         17139 cyc/s     cycle p50=  446.4us  p99=  7486.4us
  Lock       16c       valkey appendfsync=always                    8853 cyc/s     cycle p50= 1306.0us  p99=  8060.4us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 7.25s
--- tmpfs trial 3 (start 2026-11-29T20:21:54Z)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          34353 ops/s     op p50=   23.1us  p99=   110.7us
  CounterAdd 1c P=1   rvisor fsync thread                          27589 ops/s     op p50=   33.0us  p99=    80.7us
  CounterAdd 1c P=1   rvisor fsync leader                          23987 ops/s     op p50=   23.1us  p99=    75.0us
  INCRBY     1c P=1   valkey appendfsync=always                    15994 ops/s     op p50=   26.2us  p99=   236.3us
  CounterAdd 1c P=16  rvisor WAL buffered                         305273 ops/s     wave p50=   29.6us  p99=   140.4us
  CounterAdd 1c P=16  rvisor fsync thread                         310352 ops/s     wave p50=   36.8us  p99=   113.1us
  CounterAdd 1c P=16  rvisor fsync leader                         477826 ops/s     wave p50=   27.7us  p99=   111.2us
  INCRBY     1c P=16  valkey appendfsync=always                   164807 ops/s     wave p50=   43.1us  p99=  1721.9us
  DictPut    1c P=1   rvisor WAL buffered                          35856 ops/s     op p50=   22.9us  p99=    86.8us
  DictPut    1c P=1   rvisor fsync thread                          14280 ops/s     op p50=   36.0us  p99=   781.4us
  DictPut    1c P=1   rvisor fsync leader                          26136 ops/s     op p50=   23.4us  p99=    87.5us
  SET        1c P=1   valkey appendfsync=always                    21749 ops/s     op p50=   25.9us  p99=   100.2us
  DictPut    1c B=64  rvisor WAL buffered                        1161507 keys/s    batch p50=   45.1us  p99=   222.1us
  DictPut    1c B=64  rvisor fsync thread                         403186 keys/s    batch p50=   65.9us  p99=  4897.4us
  DictPut    1c B=64  rvisor fsync leader                         734067 keys/s    batch p50=   42.6us  p99=   541.6us
  MSET       1c B=64  valkey appendfsync=always                   701959 keys/s    batch p50=   48.7us  p99=   891.6us
  Lock       1c       rvisor WAL buffered                           6204 cyc/s     cycle p50=   70.9us  p99=  2733.2us
  Lock       1c       rvisor fsync thread                           1595 cyc/s     cycle p50=  102.2us  p99= 11943.6us
  Lock       1c       rvisor fsync leader                          12172 cyc/s     cycle p50=   66.8us  p99=   186.0us
  Lock       1c       valkey appendfsync=always                     2943 cyc/s     cycle p50=   84.9us  p99=  6153.2us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                         56046 ops/s     op p50=   75.4us  p99=  3607.1us
  CounterAdd 16c P=1   rvisor fsync thread                         27394 ops/s     op p50=  398.0us  p99=  4958.5us
  CounterAdd 16c P=1   rvisor fsync leader                         33189 ops/s     op p50=  238.3us  p99=  6201.4us
  INCRBY     16c P=1   valkey appendfsync=always                   20148 ops/s     op p50=  354.8us  p99=  9004.2us
  CounterAdd 16c P=16  rvisor WAL buffered                       1009686 ops/s     wave p50=   99.1us  p99=  2407.5us
  CounterAdd 16c P=16  rvisor fsync thread                        392831 ops/s     wave p50=  346.5us  p99=  5644.1us
  CounterAdd 16c P=16  rvisor fsync leader                        490157 ops/s     wave p50=  221.9us  p99=  5957.5us
  INCRBY     16c P=16  valkey appendfsync=always                  293299 ops/s     wave p50=  532.6us  p99=  6526.6us
  DictPut    16c P=1   rvisor WAL buffered                         83647 ops/s     op p50=   85.4us  p99=  3574.8us
  DictPut    16c P=1   rvisor fsync thread                         35830 ops/s     op p50=  261.0us  p99=  4433.2us
  DictPut    16c P=1   rvisor fsync leader                         38266 ops/s     op p50=  220.8us  p99=  4479.3us
  SET        16c P=1   valkey appendfsync=always                   34212 ops/s     op p50=  423.2us  p99=  1299.6us
  DictPut    16c B=64  rvisor WAL buffered                       1067233 keys/s    batch p50=  304.9us  p99=  6936.3us
  DictPut    16c B=64  rvisor fsync thread                        511672 keys/s    batch p50= 1059.9us  p99= 14189.4us
  DictPut    16c B=64  rvisor fsync leader                        645222 keys/s    batch p50= 1006.6us  p99= 10746.6us
  MSET       16c B=64  valkey appendfsync=always                  832625 keys/s    batch p50=  832.0us  p99=  7753.4us
  Lock       16c       rvisor WAL buffered                         21161 cyc/s     cycle p50=  194.5us  p99=  6912.7us
  Lock       16c       rvisor fsync thread                         10258 cyc/s     cycle p50=  742.3us  p99=  9502.8us
  Lock       16c       rvisor fsync leader                         20816 cyc/s     cycle p50=  439.9us  p99=  5101.5us
  Lock       16c       valkey appendfsync=always                   10077 cyc/s     cycle p50= 1346.2us  p99=  6500.0us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 7.73s
--- disk trial 1 (start 2026-11-29T20:22:02Z)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          25043 ops/s     op p50=   23.6us  p99=   222.7us
  CounterAdd 1c P=1   rvisor fsync thread                            193 ops/s     op p50= 3968.8us  p99= 19312.2us
  CounterAdd 1c P=1   rvisor fsync leader                            187 ops/s     op p50= 4024.9us  p99= 21595.2us
  INCRBY     1c P=1   valkey appendfsync=always                       84 ops/s     op p50= 6164.0us  p99= 63754.6us
  CounterAdd 1c P=16  rvisor WAL buffered                         479130 ops/s     wave p50=   27.0us  p99=    99.2us
  CounterAdd 1c P=16  rvisor fsync thread                           2428 ops/s     wave p50= 6461.9us  p99= 13914.0us
  CounterAdd 1c P=16  rvisor fsync leader                           2452 ops/s     wave p50= 5879.3us  p99= 23188.0us
  INCRBY     1c P=16  valkey appendfsync=always                      294 ops/s     wave p50= 8170.1us  p99=716144.5us
  DictPut    1c P=1   rvisor WAL buffered                          20449 ops/s     op p50=   27.3us  p99=   338.8us
  DictPut    1c P=1   rvisor fsync thread                            100 ops/s     op p50= 7714.8us  p99= 60624.6us
  DictPut    1c P=1   rvisor fsync leader                            132 ops/s     op p50= 4402.9us  p99= 51113.1us
  SET        1c P=1   valkey appendfsync=always                      166 ops/s     op p50= 4027.8us  p99= 39847.8us
  DictPut    1c B=64  rvisor WAL buffered                         468740 keys/s    batch p50=   44.8us  p99=  3073.9us
  DictPut    1c B=64  rvisor fsync thread                          13153 keys/s    batch p50= 4012.3us  p99= 15305.8us
  DictPut    1c B=64  rvisor fsync leader                           6948 keys/s    batch p50= 6640.1us  p99= 47925.5us
  MSET       1c B=64  valkey appendfsync=always                     6793 keys/s    batch p50= 7045.5us  p99= 51690.8us
  Lock       1c       rvisor WAL buffered                           1689 cyc/s     cycle p50=  127.6us  p99=  7864.4us
  Lock       1c       rvisor fsync thread                             30 cyc/s     cycle p50=12092.9us  p99=184339.3us
  Lock       1c       rvisor fsync leader                             82 cyc/s     cycle p50= 8131.4us  p99= 79310.6us
  Lock       1c       valkey appendfsync=always                       86 cyc/s     cycle p50= 8674.2us  p99= 39377.3us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                         73165 ops/s     op p50=   72.8us  p99=  3181.6us
  CounterAdd 16c P=1   rvisor fsync thread                          1724 ops/s     op p50= 5539.0us  p99= 53914.5us
  CounterAdd 16c P=1   rvisor fsync leader                          1986 ops/s     op p50= 5991.5us  p99= 28415.0us
  INCRBY     16c P=1   valkey appendfsync=always                    2116 ops/s     op p50= 4841.1us  p99= 39270.6us
  CounterAdd 16c P=16  rvisor WAL buffered                        540236 ops/s     wave p50=   80.5us  p99=  5351.0us
  CounterAdd 16c P=16  rvisor fsync thread                         33392 ops/s     wave p50= 5333.4us  p99= 55793.3us
  CounterAdd 16c P=16  rvisor fsync leader                         30325 ops/s     wave p50= 7529.6us  p99= 25024.8us
  INCRBY     16c P=16  valkey appendfsync=always                   39482 ops/s     wave p50= 4763.2us  p99= 33533.2us
  DictPut    16c P=1   rvisor WAL buffered                         57383 ops/s     op p50=  136.4us  p99=  3168.8us
  DictPut    16c P=1   rvisor fsync thread                           579 ops/s     op p50= 8453.9us  p99=436597.4us
  DictPut    16c P=1   rvisor fsync leader                          1488 ops/s     op p50= 7898.3us  p99= 48537.1us
  SET        16c P=1   valkey appendfsync=always                    1941 ops/s     op p50= 6876.5us  p99= 35470.7us
  DictPut    16c B=64  rvisor WAL buffered                        999300 keys/s    batch p50=  333.2us  p99=  7736.7us
  DictPut    16c B=64  rvisor fsync thread                         77869 keys/s    batch p50= 9584.3us  p99= 56204.0us
  DictPut    16c B=64  rvisor fsync leader                        116837 keys/s    batch p50= 8013.8us  p99= 18217.7us
  MSET       16c B=64  valkey appendfsync=always                   98273 keys/s    batch p50= 8063.7us  p99= 65963.2us
  Lock       16c       rvisor WAL buffered                         38441 cyc/s     cycle p50=  173.6us  p99=  4077.9us
  Lock       16c       rvisor fsync thread                          1352 cyc/s     cycle p50=10393.9us  p99= 29340.1us
  Lock       16c       rvisor fsync leader                           951 cyc/s     cycle p50=15634.6us  p99= 44215.5us
  Lock       16c       valkey appendfsync=always                     999 cyc/s     cycle p50=14747.2us  p99= 45329.6us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 230.41s
--- disk trial 2 (start 2026-11-29T20:25:52Z)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          34564 ops/s     op p50=   23.5us  p99=    67.5us
  CounterAdd 1c P=1   rvisor fsync thread                            349 ops/s     op p50= 1906.8us  p99= 11173.1us
  CounterAdd 1c P=1   rvisor fsync leader                            116 ops/s     op p50= 4660.6us  p99= 38626.7us
  INCRBY     1c P=1   valkey appendfsync=always                      145 ops/s     op p50= 4989.6us  p99= 40462.1us
  CounterAdd 1c P=16  rvisor WAL buffered                         271980 ops/s     wave p50=   29.6us  p99=    89.2us
  CounterAdd 1c P=16  rvisor fsync thread                           1536 ops/s     wave p50= 5093.1us  p99= 84483.1us
  CounterAdd 1c P=16  rvisor fsync leader                           1992 ops/s     wave p50= 6216.2us  p99= 35810.3us
  INCRBY     1c P=16  valkey appendfsync=always                     2384 ops/s     wave p50= 4014.0us  p99= 21898.8us
  DictPut    1c P=1   rvisor WAL buffered                          30614 ops/s     op p50=   23.2us  p99=   141.7us
  DictPut    1c P=1   rvisor fsync thread                            123 ops/s     op p50= 6599.3us  p99= 39049.8us
  DictPut    1c P=1   rvisor fsync leader                            157 ops/s     op p50= 5300.4us  p99= 25655.5us
  SET        1c P=1   valkey appendfsync=always                       86 ops/s     op p50= 4915.9us  p99= 44855.5us
  DictPut    1c B=64  rvisor WAL buffered                        1281428 keys/s    batch p50=   43.3us  p99=   112.1us
  DictPut    1c B=64  rvisor fsync thread                          10295 keys/s    batch p50= 5323.8us  p99= 25997.0us
  DictPut    1c B=64  rvisor fsync leader                          13940 keys/s    batch p50= 3751.6us  p99= 12973.0us
  MSET       1c B=64  valkey appendfsync=always                    13442 keys/s    batch p50= 3829.0us  p99= 12531.4us
  Lock       1c       rvisor WAL buffered                          10958 cyc/s     cycle p50=   74.2us  p99=   250.7us
  Lock       1c       rvisor fsync thread                            131 cyc/s     cycle p50= 6426.0us  p99= 18208.7us
  Lock       1c       rvisor fsync leader                            131 cyc/s     cycle p50= 6297.7us  p99= 19585.6us
  Lock       1c       valkey appendfsync=always                      143 cyc/s     cycle p50= 5774.8us  p99= 18194.3us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                         92583 ops/s     op p50=  117.2us  p99=   798.1us
  CounterAdd 16c P=1   rvisor fsync thread                          4812 ops/s     op p50= 2586.7us  p99=  9251.7us
  CounterAdd 16c P=1   rvisor fsync leader                          3971 ops/s     op p50= 3023.5us  p99=  9460.4us
  INCRBY     16c P=1   valkey appendfsync=always                    3714 ops/s     op p50= 2905.8us  p99= 16090.2us
  CounterAdd 16c P=16  rvisor WAL buffered                        829599 ops/s     wave p50=  181.7us  p99=  1061.9us
  CounterAdd 16c P=16  rvisor fsync thread                         33569 ops/s     wave p50= 5948.6us  p99= 23655.6us
  CounterAdd 16c P=16  rvisor fsync leader                         33385 ops/s     wave p50= 4640.0us  p99= 22037.7us
  INCRBY     16c P=16  valkey appendfsync=always                   34448 ops/s     wave p50= 5767.6us  p99= 28342.3us
  DictPut    16c P=1   rvisor WAL buffered                         82143 ops/s     op p50=  108.9us  p99=  1018.1us
  DictPut    16c P=1   rvisor fsync thread                          2031 ops/s     op p50= 3688.9us  p99= 17984.3us
  DictPut    16c P=1   rvisor fsync leader                          2802 ops/s     op p50= 4775.4us  p99= 17761.1us
  SET        16c P=1   valkey appendfsync=always                    4056 ops/s     op p50= 3167.6us  p99= 11790.0us
  DictPut    16c B=64  rvisor WAL buffered                       1143995 keys/s    batch p50=  524.0us  p99=  4117.0us
  DictPut    16c B=64  rvisor fsync thread                        116262 keys/s    batch p50= 6964.0us  p99= 28460.5us
  DictPut    16c B=64  rvisor fsync leader                         94432 keys/s    batch p50= 9376.5us  p99= 34808.5us
  MSET       16c B=64  valkey appendfsync=always                   97763 keys/s    batch p50= 7863.3us  p99= 48533.6us
  Lock       16c       rvisor WAL buffered                         20855 cyc/s     cycle p50=  278.7us  p99=  8911.7us
  Lock       16c       rvisor fsync thread                           578 cyc/s     cycle p50=21091.0us  p99=207856.4us
  Lock       16c       rvisor fsync leader                           330 cyc/s     cycle p50=32608.3us  p99=290056.6us
  Lock       16c       valkey appendfsync=always                     808 cyc/s     cycle p50=16889.5us  p99= 51874.6us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 168.85s
--- disk trial 3 (start 2026-11-29T20:28:41Z)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          37537 ops/s     op p50=   21.5us  p99=   108.2us
  CounterAdd 1c P=1   rvisor fsync thread                            142 ops/s     op p50= 6424.9us  p99= 27020.0us
  CounterAdd 1c P=1   rvisor fsync leader                            278 ops/s     op p50= 2616.0us  p99= 12907.9us
  INCRBY     1c P=1   valkey appendfsync=always                      259 ops/s     op p50= 3476.8us  p99= 12924.8us
  CounterAdd 1c P=16  rvisor WAL buffered                         541936 ops/s     wave p50=   26.6us  p99=   127.7us
  CounterAdd 1c P=16  rvisor fsync thread                           2943 ops/s     wave p50= 4293.2us  p99= 20284.6us
  CounterAdd 1c P=16  rvisor fsync leader                           3564 ops/s     wave p50= 3429.6us  p99= 23301.1us
  INCRBY     1c P=16  valkey appendfsync=always                     3603 ops/s     wave p50= 3602.7us  p99= 12010.9us
  DictPut    1c P=1   rvisor WAL buffered                          34090 ops/s     op p50=   23.6us  p99=    92.9us
  DictPut    1c P=1   rvisor fsync thread                            161 ops/s     op p50= 5304.0us  p99= 24100.8us
  DictPut    1c P=1   rvisor fsync leader                             76 ops/s     op p50= 6207.8us  p99= 88295.2us
  SET        1c P=1   valkey appendfsync=always                      154 ops/s     op p50= 5035.8us  p99= 22876.9us
  DictPut    1c B=64  rvisor WAL buffered                        1131093 keys/s    batch p50=   47.6us  p99=    99.7us
  DictPut    1c B=64  rvisor fsync thread                          17848 keys/s    batch p50= 2580.3us  p99= 16066.8us
  DictPut    1c B=64  rvisor fsync leader                          21101 keys/s    batch p50= 2178.5us  p99=  8983.0us
  MSET       1c B=64  valkey appendfsync=always                    14660 keys/s    batch p50= 3596.8us  p99= 14292.4us
  Lock       1c       rvisor WAL buffered                          12323 cyc/s     cycle p50=   70.7us  p99=   173.3us
  Lock       1c       rvisor fsync thread                            116 cyc/s     cycle p50= 6847.9us  p99= 23309.4us
  Lock       1c       rvisor fsync leader                             95 cyc/s     cycle p50= 8320.8us  p99= 56379.7us
  Lock       1c       valkey appendfsync=always                       31 cyc/s     cycle p50= 9334.0us  p99=400783.8us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                         65103 ops/s     op p50=  109.1us  p99=  2456.1us
  CounterAdd 16c P=1   rvisor fsync thread                           718 ops/s     op p50= 6928.9us  p99=243211.8us
  CounterAdd 16c P=1   rvisor fsync leader                           922 ops/s     op p50=10001.0us  p99=139780.0us
  INCRBY     16c P=1   valkey appendfsync=always                     510 ops/s     op p50= 7134.7us  p99=565008.5us
  CounterAdd 16c P=16  rvisor WAL buffered                        511312 ops/s     wave p50=  135.4us  p99=  6496.2us
  CounterAdd 16c P=16  rvisor fsync thread                          4320 ops/s     wave p50= 7580.6us  p99=1026736.8us
  CounterAdd 16c P=16  rvisor fsync leader                         25736 ops/s     wave p50= 8228.4us  p99= 35245.5us
  INCRBY     16c P=16  valkey appendfsync=always                   35007 ops/s     wave p50= 6353.6us  p99= 20665.6us
  DictPut    16c P=1   rvisor WAL buffered                         49416 ops/s     op p50=  158.0us  p99=  4463.9us
  DictPut    16c P=1   rvisor fsync thread                          2033 ops/s     op p50= 7241.6us  p99= 23861.4us
  DictPut    16c P=1   rvisor fsync leader                          1914 ops/s     op p50= 7130.8us  p99= 25580.4us
  SET        16c P=1   valkey appendfsync=always                    1888 ops/s     op p50= 6206.7us  p99= 49259.6us
  DictPut    16c B=64  rvisor WAL buffered                        505515 keys/s    batch p50=  628.0us  p99= 12909.3us
  DictPut    16c B=64  rvisor fsync thread                         62263 keys/s    batch p50=11951.0us  p99= 73785.9us
  DictPut    16c B=64  rvisor fsync leader                         23464 keys/s    batch p50=12016.9us  p99=391528.8us
  MSET       16c B=64  valkey appendfsync=always                   54215 keys/s    batch p50= 8288.4us  p99=190000.0us
  Lock       16c       rvisor WAL buffered                          4019 cyc/s     cycle p50=  235.1us  p99=156247.1us
  Lock       16c       rvisor fsync thread                           190 cyc/s     cycle p50=16371.4us  p99=1347964.0us
  Lock       16c       rvisor fsync leader                           266 cyc/s     cycle p50=23351.0us  p99=340828.3us
  Lock       16c       valkey appendfsync=always                     143 cyc/s     cycle p50=34464.9us  p99=2676831.5us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 257.75s
```

## WAL Group Commit on a Rented NVMe Disk: Thread Committer vs Leader/Follower (issue 473: leader ahead at 1 client, thread ahead at 16 clients; which committer `main` carries is not decided)

- **Commit:** `00f8b00`, the commit where both committers are selectable (see the section above). The orchestrator ran, from a clean checkout:
  ```sh
  git checkout -q 00f8b00
  for i in 1 2 3; do timeout 900 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5; echo "step=committers-$i exit=$?"; done
  ```
  with `TMPDIR` on the NVMe, so every server's state directory and Valkey's AOF are on it. Each trial `1 passed; 0 failed`, every step exit 0. It ran right after the three comparator trials at `bf6e6b7` recorded in `COMPARATOR_BENCHMARKS.md`, "Rented NVMe run after the group-commit change".
- **Toolchain, profile:** `rustc 1.100.0`, release.
- **Machine:** one rented x86-64 virtual machine, 4 vCPUs (Intel Xeon Platinum 8375C), 15 GiB, one local NVMe disk of 220.7 GiB (instance storage, non-rotational; ext4, `noatime`), Ubuntu 24.04.5, kernel `7.0.0-1018-aws`. Nothing else ran on it. Valkey 7.2.14, `appendfsync=always`.
- **Run order:** this run predates the order rotation. At `00f8b00` every row runs buffered, thread, leader, Valkey in that fixed order, so the thread committer always runs directly before leader/follower and leader/follower directly before Valkey. `bench_5_durable_writes` now runs row `r` of trial `t` in order `k = t + r` (`t` is `RVISOR_BENCH_TRIAL`): the servers rotated by `k % n`, in reverse direction on alternate blocks of `n`. With `n = 3` servers on `main`, 3 consecutive trials balance which server runs first in every row, and 6 consecutive trials also balance which server directly precedes which (all 6 orders once per row); 3 trials cannot balance both. With `RVISOR_BENCH_TRIAL` unset, `t` comes from the clock and is printed with the output, but trials started seconds apart get arbitrary rather than consecutive `t`, so a multi-trial run must set it: `for i in 1 2 3; do RVISOR_BENCH_TRIAL=$i timeout 900 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5; done`. That code has not been run on any machine yet.

### NVMe, 3 trials, min-max

| row | buffered /s | thread /s | leader /s | Valkey /s | thread p50 us | leader p50 us | Valkey p50 us | leader/thread (same trial) | throughput; p50 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| CounterAdd 1c P=1 | 47,396-47,931 | 6,668-6,778 | 7,152-7,420 | 7,077-7,315 | 144.6-147.3 | 132.3-137.6 | 135.0-141.7 | 1.07x-1.11x | leader ahead, disjoint; p50 leader lower, disjoint |
| CounterAdd 1c P=16 | 524,811-574,577 | 102,155-103,940 | 111,752-112,792 | 100,564-103,175 | 150.6-153.0 | 138.8-140.4 | 148.0-152.1 | 1.08x-1.10x | leader ahead, disjoint; p50 leader lower, disjoint |
| DictPut 1c P=1 | 44,240-46,618 | 6,475-6,591 | 7,112-7,465 | 6,946-7,240 | 147.2-152.7 | 130.4-138.0 | 134.6-142.6 | 1.08x-1.14x | leader ahead, disjoint; p50 leader lower, disjoint |
| DictPut 1c B=64 | 1,390,023-1,529,320 | 301,442-303,807 | 323,296-325,593 | 311,637-327,314 | 207.6-209.8 | 194.5-196.6 | 193.3-205.0 | 1.07x-1.08x | leader ahead, disjoint; p50 leader lower, disjoint |
| Lock 1c | 13,811-16,028 | 3,001-3,168 | 3,416-3,479 | 3,272-3,328 | 310.9-330.3 | 283.0-288.8 | 294.6-301.3 | 1.09x-1.14x | leader ahead, disjoint; p50 leader lower, disjoint |
| CounterAdd 16c P=1 | 180,909-193,117 | 54,826-55,420 | 52,216-53,171 | 56,195-56,298 | 283.2-286.5 | 290.0-294.1 | 260.3-261.0 | 0.95x-0.96x | thread ahead, disjoint; p50 thread lower, disjoint |
| CounterAdd 16c P=16 | 1,533,429-1,651,433 | 639,866-649,257 | 618,208-637,222 | 472,193-475,943 | 389.7-398.1 | 364.1-368.8 | 486.6-490.4 | 0.95x-1.00x | thread ahead, disjoint; p50 leader lower, disjoint |
| DictPut 16c P=1 | 161,176-168,815 | 50,705-51,940 | 48,554-49,218 | 51,813-52,485 | 303.0-311.0 | 315.2-316.0 | 281.8-284.3 | 0.93x-0.97x | thread ahead, disjoint; p50 thread lower, disjoint |
| DictPut 16c B=64 | 2,169,809-2,189,891 | 1,271,470-1,296,539 | 1,172,575-1,189,189 | 1,392,755-1,423,769 | 777.9-785.3 | 867.7-877.7 | 641.6-654.0 | 0.92x-0.93x | thread ahead, disjoint; p50 thread lower, disjoint |
| Lock 16c | 57,841-66,115 | 24,446-24,841 | 21,255-21,825 | 17,062-17,211 | 641.1-650.6 | 674.8-691.7 | 874.6-882.1 | 0.86x-0.88x | thread ahead, disjoint; p50 thread lower, disjoint |

Against Valkey in the same trials (throughput ratio):

| row | leader/Valkey | thread/Valkey |
|---|---:|---:|
| CounterAdd 1c P=1 | 0.99x-1.04x | 0.92x-0.96x |
| CounterAdd 1c P=16 | 1.08x-1.12x | 1.00x-1.03x |
| DictPut 1c P=1 | 0.99x-1.07x | 0.89x-0.95x |
| DictPut 1c B=64 | 0.99x-1.04x | 0.93x-0.97x |
| Lock 1c | 1.04x-1.05x | 0.92x-0.95x |
| CounterAdd 16c P=1 | 0.93x-0.94x | 0.97x-0.99x |
| CounterAdd 16c P=16 | 1.30x-1.35x | 1.35x-1.37x |
| DictPut 16c P=1 | 0.93x-0.95x | 0.97x-1.00x |
| DictPut 16c B=64 | 0.84x-0.84x | 0.90x-0.91x |
| Lock 16c | 1.24x-1.27x | 1.43x-1.44x |

### What was decided

- **Which committer `main` should carry: nothing is decided.** On NVMe, leader/follower gains 7-14% throughput at 1 client. At 16 clients it costs 3-14% throughput on four of the five rows (0-5% on `CounterAdd 16c P=16`) and has 1.18-1.50x the p99 on four of the five (not `DictPut 16c B=64`). `main` carries leader/follower as an interim trade. The candidates for concurrent writers are being built on branch `data-commit-hybrid` for another rented run.
- **Thread committer against leader/follower on a real disk, row by row:** neither wins everywhere. With 1 client, leader/follower is ahead on all 5 rows with disjoint spreads on throughput (1.07-1.14x in the same trial) and p50 (9-42 us lower in the same trial); its same-trial p99 is lower on 4 of the 5 (`CounterAdd 1c P=16`: 0.95-1.01x). With 16 clients, the thread committer is ahead on all 5 rows with disjoint throughput spreads (leader/thread 0.86-1.00x), with the lower p50 on 4 of them (all but `CounterAdd 16c P=16`) and the lower p99 on 4 of them (all but `DictPut 16c B=64`, 0.74-1.08x; on the other four the leader's p99 is 1.18-1.50x the thread's in the same trial, for example `Lock 16c` 1101.5-1156.0 against 767.9-772.0 us). This is the first disk on which the 16-client rows separate; on tmpfs (above) no row had the thread committer ahead, and on the WSL2 disk every row overlapped.
- **The two 16-client rows the review of PR 461 flagged on the WSL2 disk** (`Lock 16c`, `CounterAdd 16c P=1`) lean the same way here and are now disjoint: `Lock 16c` leader/thread 0.86-0.88x, p50 674.8-691.7 against 641.1-650.6 us; `CounterAdd 16c P=1` 0.95-0.96x, p50 290.0-294.1 against 283.2-286.5 us.
- **Against Valkey `appendfsync=always`:** the single-client gap is closed by leader/follower (every 1-client row 0.99x or better; the thread committer is behind Valkey at 0.89-0.97x on four of the five). The 64-key `DictPut` batch row at 16 clients is not: leader 0.84x of Valkey, thread 0.90-0.91x. At 16 clients with one op in flight, leader/follower is 5-7% behind Valkey on `CounterAdd` and `DictPut`, where the thread committer is at 0.97-1.00x.
- **Caveats, run order:** every row ran in the same fixed order: thread directly before leader, leader directly before Valkey (and, in the comparator trials at `bf6e6b7`, rvisor before Valkey in every section). So both the thread/leader readings and the against-Valkey readings rest on an unbalanced order. On this idle machine the thread and leader spreads at 16 clients are 1-3% wide and the gaps 3-14% on four rows (0-5% on `CounterAdd 16c P=16`); a drift that large in one direction is not ruled out by this run, and the rotation above is for the next one. Two facts from this run are evidence against a pure order effect, not proof: the sign flips between the 1-client rows (leader ahead) and the 16-client rows (thread ahead) under the same order, which a drift in one direction by position would not produce; and the leader-only `[5]` rows at `bf6e6b7`, where the fsync server follows the buffered one rather than the thread committer, overlap this run's leader column on all 10 rows, which suggests that following the thread committer did not move the leader numbers (it says nothing about the thread column).
- **Caveats, code:** the leader/follower code at `00f8b00` predates `085ec9b` and `96cbfbf`; the leader-only `bench_5` rows at `bf6e6b7`, run on the same machine just before (in `COMPARATOR_BENCHMARKS.md`), overlap this run's leader column on every row (for example `Lock 16c` 21,599-21,897, `DictPut 16c B=64` 1,169,102-1,177,953 keys/s): no measurable change from those two commits. The spreads overlap, and these were two binaries run one after the other, not one run.

### Raw output (`00f8b00`, three trials back to back)

Copied from issue 473. The orchestrator removed cargo's unused-dependency warnings and `Compiling` lines; the six `Finished` lines are omitted here.

```text
00f8b009 [data] DictPut: no per-key clone or second hash lookup on insert
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/966ecc0639f9abaa/out/comparator_bench-966ecc0639f9abaa)

running 1 test
test bench_5_durable_committers ... 
=== [5] Durable writes: buffered, thread committer, leader committer, Valkey ===

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          47396 ops/s     op p50=   20.5us  p99=    37.1us
  CounterAdd 1c P=1   rvisor fsync thread                           6712 ops/s     op p50=  146.5us  p99=   177.3us
  CounterAdd 1c P=1   rvisor fsync leader                           7420 ops/s     op p50=  132.3us  p99=   167.6us
  INCRBY     1c P=1   valkey appendfsync=always                     7315 ops/s     op p50=  135.0us  p99=   164.2us
  CounterAdd 1c P=16  rvisor WAL buffered                         574577 ops/s     wave p50=   25.7us  p99=    44.8us
  CounterAdd 1c P=16  rvisor fsync thread                         102155 ops/s     wave p50=  153.0us  p99=   191.1us
  CounterAdd 1c P=16  rvisor fsync leader                         112792 ops/s     wave p50=  138.8us  p99=   180.6us
  INCRBY     1c P=16  valkey appendfsync=always                   100564 ops/s     wave p50=  152.1us  p99=   209.1us
  DictPut    1c P=1   rvisor WAL buffered                          46618 ops/s     op p50=   20.8us  p99=    38.4us
  DictPut    1c P=1   rvisor fsync thread                           6591 ops/s     op p50=  147.2us  p99=   208.6us
  DictPut    1c P=1   rvisor fsync leader                           7112 ops/s     op p50=  138.0us  p99=   184.1us
  SET        1c P=1   valkey appendfsync=always                     6946 ops/s     op p50=  142.6us  p99=   186.1us
  DictPut    1c B=64  rvisor WAL buffered                        1390023 keys/s    batch p50=   44.6us  p99=    68.0us
  DictPut    1c B=64  rvisor fsync thread                         301442 keys/s    batch p50=  209.8us  p99=   243.1us
  DictPut    1c B=64  rvisor fsync leader                         324704 keys/s    batch p50=  196.6us  p99=   225.8us
  MSET       1c B=64  valkey appendfsync=always                   316425 keys/s    batch p50=  200.4us  p99=   227.1us
  Lock       1c       rvisor WAL buffered                          14355 cyc/s     cycle p50=   72.1us  p99=    94.1us
  Lock       1c       rvisor fsync thread                           3168 cyc/s     cycle p50=  310.9us  p99=   363.6us
  Lock       1c       rvisor fsync leader                           3465 cyc/s     cycle p50=  283.6us  p99=   332.9us
  Lock       1c       valkey appendfsync=always                     3328 cyc/s     cycle p50=  294.6us  p99=   345.5us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                        193117 ops/s     op p50=   76.4us  p99=   192.9us
  CounterAdd 16c P=1   rvisor fsync thread                         54826 ops/s     op p50=  286.5us  p99=   409.0us
  CounterAdd 16c P=1   rvisor fsync leader                         52216 ops/s     op p50=  294.1us  p99=   528.7us
  INCRBY     16c P=1   valkey appendfsync=always                   56260 ops/s     op p50=  260.3us  p99=   511.7us
  CounterAdd 16c P=16  rvisor WAL buffered                       1651433 ops/s     wave p50=  117.8us  p99=   462.3us
  CounterAdd 16c P=16  rvisor fsync thread                        647965 ops/s     wave p50=  393.4us  p99=   550.3us
  CounterAdd 16c P=16  rvisor fsync leader                        622551 ops/s     wave p50=  364.1us  p99=   674.5us
  INCRBY     16c P=16  valkey appendfsync=always                  472193 ops/s     wave p50=  490.4us  p99=   951.7us
  DictPut    16c P=1   rvisor WAL buffered                        163401 ops/s     op p50=   85.2us  p99=   264.0us
  DictPut    16c P=1   rvisor fsync thread                         50705 ops/s     op p50=  311.0us  p99=   454.9us
  DictPut    16c P=1   rvisor fsync leader                         49218 ops/s     op p50=  315.2us  p99=   587.0us
  SET        16c P=1   valkey appendfsync=always                   52074 ops/s     op p50=  284.1us  p99=   554.9us
  DictPut    16c B=64  rvisor WAL buffered                       2186988 keys/s    batch p50=  454.8us  p99=  1790.8us
  DictPut    16c B=64  rvisor fsync thread                       1278402 keys/s    batch p50=  785.3us  p99=  1073.1us
  DictPut    16c B=64  rvisor fsync leader                       1188733 keys/s    batch p50=  867.7us  p99=  1141.5us
  MSET       16c B=64  valkey appendfsync=always                 1412887 keys/s    batch p50=  646.6us  p99=  1260.6us
  Lock       16c       rvisor WAL buffered                         63274 cyc/s     cycle p50=  220.6us  p99=   419.9us
  Lock       16c       rvisor fsync thread                         24841 cyc/s     cycle p50=  641.1us  p99=   771.6us
  Lock       16c       rvisor fsync leader                         21825 cyc/s     cycle p50=  674.8us  p99=  1101.5us
  Lock       16c       valkey appendfsync=always                   17211 cyc/s     cycle p50=  874.6us  p99=  1335.8us
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 5.72s

step=committers-1 exit=0
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/966ecc0639f9abaa/out/comparator_bench-966ecc0639f9abaa)

running 1 test
test bench_5_durable_committers ... 
=== [5] Durable writes: buffered, thread committer, leader committer, Valkey ===

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          47931 ops/s     op p50=   20.3us  p99=    36.3us
  CounterAdd 1c P=1   rvisor fsync thread                           6778 ops/s     op p50=  144.6us  p99=   181.1us
  CounterAdd 1c P=1   rvisor fsync leader                           7363 ops/s     op p50=  133.1us  p99=   167.8us
  INCRBY     1c P=1   valkey appendfsync=always                     7077 ops/s     op p50=  141.7us  p99=   170.0us
  CounterAdd 1c P=16  rvisor WAL buffered                         528227 ops/s     wave p50=   29.6us  p99=    45.9us
  CounterAdd 1c P=16  rvisor fsync thread                         102735 ops/s     wave p50=  152.6us  p99=   195.5us
  CounterAdd 1c P=16  rvisor fsync leader                         111931 ops/s     wave p50=  140.4us  p99=   192.6us
  INCRBY     1c P=16  valkey appendfsync=always                   103175 ops/s     wave p50=  148.0us  p99=   198.2us
  DictPut    1c P=1   rvisor WAL buffered                          44240 ops/s     op p50=   20.9us  p99=    39.2us
  DictPut    1c P=1   rvisor fsync thread                           6574 ops/s     op p50=  148.1us  p99=   194.5us
  DictPut    1c P=1   rvisor fsync leader                           7465 ops/s     op p50=  130.4us  p99=   176.1us
  SET        1c P=1   valkey appendfsync=always                     6978 ops/s     op p50=  142.4us  p99=   186.6us
  DictPut    1c B=64  rvisor WAL buffered                        1398840 keys/s    batch p50=   44.4us  p99=    66.3us
  DictPut    1c B=64  rvisor fsync thread                         303807 keys/s    batch p50=  207.6us  p99=   238.5us
  DictPut    1c B=64  rvisor fsync leader                         325593 keys/s    batch p50=  194.5us  p99=   224.9us
  MSET       1c B=64  valkey appendfsync=always                   327314 keys/s    batch p50=  193.3us  p99=   220.0us
  Lock       1c       rvisor WAL buffered                          16028 cyc/s     cycle p50=   60.9us  p99=    80.3us
  Lock       1c       rvisor fsync thread                           3063 cyc/s     cycle p50=  322.7us  p99=   375.6us
  Lock       1c       rvisor fsync leader                           3479 cyc/s     cycle p50=  283.0us  p99=   332.7us
  Lock       1c       valkey appendfsync=always                     3310 cyc/s     cycle p50=  295.2us  p99=   353.3us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                        186984 ops/s     op p50=   72.0us  p99=   187.9us
  CounterAdd 16c P=1   rvisor fsync thread                         55399 ops/s     op p50=  283.2us  p99=   403.3us
  CounterAdd 16c P=1   rvisor fsync leader                         52501 ops/s     op p50=  291.9us  p99=   544.1us
  INCRBY     16c P=1   valkey appendfsync=always                   56195 ops/s     op p50=  261.0us  p99=   507.7us
  CounterAdd 16c P=16  rvisor WAL buffered                       1533429 ops/s     wave p50=  116.2us  p99=   585.7us
  CounterAdd 16c P=16  rvisor fsync thread                        649257 ops/s     wave p50=  389.7us  p99=   576.2us
  CounterAdd 16c P=16  rvisor fsync leader                        618208 ops/s     wave p50=  368.8us  p99=   677.4us
  INCRBY     16c P=16  valkey appendfsync=always                  475943 ops/s     wave p50=  486.8us  p99=   940.8us
  DictPut    16c P=1   rvisor WAL buffered                        168815 ops/s     op p50=   81.0us  p99=   242.9us
  DictPut    16c P=1   rvisor fsync thread                         51940 ops/s     op p50=  303.7us  p99=   447.9us
  DictPut    16c P=1   rvisor fsync leader                         49015 ops/s     op p50=  316.0us  p99=   567.5us
  SET        16c P=1   valkey appendfsync=always                   52485 ops/s     op p50=  281.8us  p99=   551.0us
  DictPut    16c B=64  rvisor WAL buffered                       2189891 keys/s    batch p50=  460.9us  p99=  1771.4us
  DictPut    16c B=64  rvisor fsync thread                       1296539 keys/s    batch p50=  777.9us  p99=  1032.4us
  DictPut    16c B=64  rvisor fsync leader                       1189189 keys/s    batch p50=  869.0us  p99=  1118.1us
  MSET       16c B=64  valkey appendfsync=always                 1423769 keys/s    batch p50=  641.6us  p99=  1256.9us
  Lock       16c       rvisor WAL buffered                         66115 cyc/s     cycle p50=  209.5us  p99=   416.4us
  Lock       16c       rvisor fsync thread                         24697 cyc/s     cycle p50=  644.8us  p99=   767.9us
  Lock       16c       rvisor fsync leader                         21255 cyc/s     cycle p50=  691.7us  p99=  1129.8us
  Lock       16c       valkey appendfsync=always                   17162 cyc/s     cycle p50=  881.6us  p99=  1326.7us
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 5.71s

step=committers-2 exit=0
     Running tests/comparator_bench.rs (target/release/build/rvisor-infra-data/966ecc0639f9abaa/out/comparator_bench-966ecc0639f9abaa)

running 1 test
test bench_5_durable_committers ... 
=== [5] Durable writes: buffered, thread committer, leader committer, Valkey ===

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          47488 ops/s     op p50=   20.5us  p99=    35.2us
  CounterAdd 1c P=1   rvisor fsync thread                           6668 ops/s     op p50=  147.3us  p99=   175.2us
  CounterAdd 1c P=1   rvisor fsync leader                           7152 ops/s     op p50=  137.6us  p99=   167.9us
  INCRBY     1c P=1   valkey appendfsync=always                     7211 ops/s     op p50=  137.8us  p99=   166.2us
  CounterAdd 1c P=16  rvisor WAL buffered                         524811 ops/s     wave p50=   29.7us  p99=    45.4us
  CounterAdd 1c P=16  rvisor fsync thread                         103940 ops/s     wave p50=  150.6us  p99=   195.0us
  CounterAdd 1c P=16  rvisor fsync leader                         111752 ops/s     wave p50=  140.0us  p99=   197.3us
  INCRBY     1c P=16  valkey appendfsync=always                   101387 ops/s     wave p50=  150.8us  p99=   211.0us
  DictPut    1c P=1   rvisor WAL buffered                          46236 ops/s     op p50=   20.9us  p99=    37.5us
  DictPut    1c P=1   rvisor fsync thread                           6475 ops/s     op p50=  152.7us  p99=   196.2us
  DictPut    1c P=1   rvisor fsync leader                           7202 ops/s     op p50=  137.4us  p99=   185.7us
  SET        1c P=1   valkey appendfsync=always                     7240 ops/s     op p50=  134.6us  p99=   183.5us
  DictPut    1c B=64  rvisor WAL buffered                        1529320 keys/s    batch p50=   40.6us  p99=    61.3us
  DictPut    1c B=64  rvisor fsync thread                         303303 keys/s    batch p50=  208.1us  p99=   241.0us
  DictPut    1c B=64  rvisor fsync leader                         323296 keys/s    batch p50=  195.9us  p99=   224.8us
  MSET       1c B=64  valkey appendfsync=always                   311637 keys/s    batch p50=  205.0us  p99=   237.9us
  Lock       1c       rvisor WAL buffered                          13811 cyc/s     cycle p50=   72.3us  p99=    95.1us
  Lock       1c       rvisor fsync thread                           3001 cyc/s     cycle p50=  330.3us  p99=   390.8us
  Lock       1c       rvisor fsync leader                           3416 cyc/s     cycle p50=  288.8us  p99=   347.7us
  Lock       1c       valkey appendfsync=always                     3272 cyc/s     cycle p50=  301.3us  p99=   355.5us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                        180909 ops/s     op p50=   76.6us  p99=   219.8us
  CounterAdd 16c P=1   rvisor fsync thread                         55420 ops/s     op p50=  284.8us  p99=   396.7us
  CounterAdd 16c P=1   rvisor fsync leader                         53171 ops/s     op p50=  290.0us  p99=   522.7us
  INCRBY     16c P=1   valkey appendfsync=always                   56298 ops/s     op p50=  260.7us  p99=   501.2us
  CounterAdd 16c P=16  rvisor WAL buffered                       1591581 ops/s     wave p50=  111.9us  p99=   616.5us
  CounterAdd 16c P=16  rvisor fsync thread                        639866 ops/s     wave p50=  398.1us  p99=   561.0us
  CounterAdd 16c P=16  rvisor fsync leader                        637222 ops/s     wave p50=  364.7us  p99=   660.8us
  INCRBY     16c P=16  valkey appendfsync=always                  472613 ops/s     wave p50=  486.6us  p99=   944.5us
  DictPut    16c P=1   rvisor WAL buffered                        161176 ops/s     op p50=   83.0us  p99=   272.9us
  DictPut    16c P=1   rvisor fsync thread                         51940 ops/s     op p50=  303.0us  p99=   451.7us
  DictPut    16c P=1   rvisor fsync leader                         48554 ops/s     op p50=  316.0us  p99=   617.2us
  SET        16c P=1   valkey appendfsync=always                   51813 ops/s     op p50=  284.3us  p99=   553.4us
  DictPut    16c B=64  rvisor WAL buffered                       2169809 keys/s    batch p50=  465.7us  p99=  1795.1us
  DictPut    16c B=64  rvisor fsync thread                       1271470 keys/s    batch p50=  780.0us  p99=  1540.1us
  DictPut    16c B=64  rvisor fsync leader                       1172575 keys/s    batch p50=  877.7us  p99=  1134.1us
  MSET       16c B=64  valkey appendfsync=always                 1392755 keys/s    batch p50=  654.0us  p99=  1285.0us
  Lock       16c       rvisor WAL buffered                         57841 cyc/s     cycle p50=  229.2us  p99=   478.9us
  Lock       16c       rvisor fsync thread                         24446 cyc/s     cycle p50=  650.6us  p99=   772.0us
  Lock       16c       rvisor fsync leader                         21302 cyc/s     cycle p50=  687.6us  p99=  1156.0us
  Lock       16c       valkey appendfsync=always                   17062 cyc/s     cycle p50=  882.1us  p99=  1336.4us
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 5.74s

step=committers-3 exit=0
```

## Queue put stamp for `QueueStatsV2` (before/after, no regression visible; nothing decided)

`QueueStatsV2` needs the time each queued message was put. Each `QueueEntry` keeps the low 32 bits
of `Clock::now_ms` at put, in the 4 bytes of padding after `attempts` (`size_of::<QueueEntry>()` is
unchanged, asserted by a unit test). A put batch reads the clock once. This measures whether that
read and store show on the Queue rows of the TCP loopback scoreboard.

- Command (one binary per side, built from a clean checkout of each commit, then run alternately,
  8 trials each):
  `cargo test --release -p rvisor-infra-data --test bench -- --ignored --nocapture --test-threads=1`
- Before: `c468eec` (`main`). After: `ba711de` (this change; later commits on the branch touch
  only tests and docs).
- Toolchain: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `release` profile.
- Machine: AMD Ryzen 9 9950X3D (16 cores, 32 threads), Ubuntu 24.04 on WSL2, Linux 6.18. The host
  was shared: load average 71-96 during the run.

| Row (64 B, batch 256) | before min-max (median) | after min-max (median) |
|---|---|---|
| Queue put+get single-reader | 1.68-3.77 M msgs/s (3.32) | 0.85-3.91 M msgs/s (3.54) |
| Queue put+get+ack multi-reader | 1.21-2.48 M msgs/s (1.95) | 0.52-2.22 M msgs/s (1.84) |

Decided: nothing. The spread on each side is wider than any gap between them, so a regression
smaller than that spread can be neither seen nor excluded on this host. The put stamp is kept on
cost grounds: zero bytes per message and one read per put batch of the clock the multi-reader `QueueGet`
already reads for its visibility deadline. An earlier run of 5 trials each at load 106-116 spread
wider still (single-reader 0.52-3.91 M msgs/s across both sides; 2 of its 10 trials stopped at the
scoreboard's Ring threshold assertion before reaching the Queue rows). Before trial 3
below exited 101 because its multi-reader row beat its single-reader row, which the scoreboard
asserts against; its rows are printed before the assertion and are included.

### Raw Output (Queue rows of each trial)

```text
=== before-c468eec trial 1 ===
Queue put+get single-reader (64B, batch=256):    3492220 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1786220 msgs/s (single-reader speedup: 1.96x)
exit 0
=== after-ba711de trial 1 ===
Queue put+get single-reader (64B, batch=256):    3757803 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1973772 msgs/s (single-reader speedup: 1.90x)
exit 0
=== before-c468eec trial 2 ===
Queue put+get single-reader (64B, batch=256):    3766739 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    2004721 msgs/s (single-reader speedup: 1.88x)
exit 0
=== after-ba711de trial 2 ===
Queue put+get single-reader (64B, batch=256):     851485 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     523712 msgs/s (single-reader speedup: 1.63x)
exit 0
=== before-c468eec trial 3 ===
Queue put+get single-reader (64B, batch=256):    1676247 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    2478059 msgs/s (single-reader speedup: 0.68x)
exit 101
=== after-ba711de trial 3 ===
Queue put+get single-reader (64B, batch=256):    3643635 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1505865 msgs/s (single-reader speedup: 2.42x)
exit 0
=== before-c468eec trial 4 ===
Queue put+get single-reader (64B, batch=256):    3281914 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1974541 msgs/s (single-reader speedup: 1.66x)
exit 0
=== after-ba711de trial 4 ===
Queue put+get single-reader (64B, batch=256):    3908812 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    2224313 msgs/s (single-reader speedup: 1.76x)
exit 0
=== before-c468eec trial 5 ===
Queue put+get single-reader (64B, batch=256):    3182607 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1933492 msgs/s (single-reader speedup: 1.65x)
exit 0
=== after-ba711de trial 5 ===
Queue put+get single-reader (64B, batch=256):    2319653 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1815101 msgs/s (single-reader speedup: 1.28x)
exit 0
=== before-c468eec trial 6 ===
Queue put+get single-reader (64B, batch=256):    3722278 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    2078312 msgs/s (single-reader speedup: 1.79x)
exit 0
=== after-ba711de trial 6 ===
Queue put+get single-reader (64B, batch=256):    3672365 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1861279 msgs/s (single-reader speedup: 1.97x)
exit 0
=== before-c468eec trial 7 ===
Queue put+get single-reader (64B, batch=256):    2117401 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1208142 msgs/s (single-reader speedup: 1.75x)
exit 0
=== after-ba711de trial 7 ===
Queue put+get single-reader (64B, batch=256):    2743334 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1734156 msgs/s (single-reader speedup: 1.58x)
exit 0
=== before-c468eec trial 8 ===
Queue put+get single-reader (64B, batch=256):    3361182 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1726227 msgs/s (single-reader speedup: 1.95x)
exit 0
=== after-ba711de trial 8 ===
Queue put+get single-reader (64B, batch=256):    3440397 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1972802 msgs/s (single-reader speedup: 1.74x)
exit 0
```

### Clock read under the queue lock (1a598e1c vs its parent 40b008ac; no cost visible)

A review found that reading the clock before taking the queue lock lets two concurrent puts land in
queue order with their stamps in the opposite order, so the age could be short by the time between
the read and the lock. `1a598e1c` reads the clock inside `put_batch`/`commit_put_batch` under the
lock. Same command, machine and toolchain as above, binaries built from `40b008ac` (the branch after
merging `main` at `2a775768`) and `1a598e1c`, run alternately, 8 trials each, load average 23-36.

| Row (64 B, batch 256) | `40b008ac` min-max (median) | `1a598e1c` min-max (median) |
|---|---|---|
| Queue put+get single-reader | 0.87-1.80 M msgs/s (1.08) | 1.00-1.22 M msgs/s (1.12) |
| Queue put+get+ack multi-reader | 0.56-2.24 M msgs/s (0.67) | 0.57-0.77 M msgs/s (0.70) |

Decided: the read stays under the lock. The spreads overlap and the medians do not put it lower,
so no cost is visible at this batch size; per request it is one clock read inside the critical
section. `40b008ac` trial 5 exited 101 on the scoreboard's single-reader-beats-multi-reader
assertion after printing its rows, which are included.

```text
=== merge-40b008ac trial 1 ===
Queue put+get single-reader (64B, batch=256):    1169040 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     860387 msgs/s (single-reader speedup: 1.36x)
exit 0
=== lock-1a598e1c trial 1 ===
Queue put+get single-reader (64B, batch=256):    1043282 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     572739 msgs/s (single-reader speedup: 1.82x)
exit 0
=== merge-40b008ac trial 2 ===
Queue put+get single-reader (64B, batch=256):     868780 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     556843 msgs/s (single-reader speedup: 1.56x)
exit 0
=== lock-1a598e1c trial 2 ===
Queue put+get single-reader (64B, batch=256):     997742 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     608418 msgs/s (single-reader speedup: 1.64x)
exit 0
=== merge-40b008ac trial 3 ===
Queue put+get single-reader (64B, batch=256):    1011973 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     630885 msgs/s (single-reader speedup: 1.60x)
exit 0
=== lock-1a598e1c trial 3 ===
Queue put+get single-reader (64B, batch=256):    1123294 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     699942 msgs/s (single-reader speedup: 1.60x)
exit 0
=== merge-40b008ac trial 4 ===
Queue put+get single-reader (64B, batch=256):     977295 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     563298 msgs/s (single-reader speedup: 1.73x)
exit 0
=== lock-1a598e1c trial 4 ===
Queue put+get single-reader (64B, batch=256):    1122433 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     706397 msgs/s (single-reader speedup: 1.59x)
exit 0
=== merge-40b008ac trial 5 ===
Queue put+get single-reader (64B, batch=256):    1801975 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    2237318 msgs/s (single-reader speedup: 0.81x)
exit 101
=== lock-1a598e1c trial 5 ===
Queue put+get single-reader (64B, batch=256):    1214453 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     774919 msgs/s (single-reader speedup: 1.57x)
exit 0
=== merge-40b008ac trial 6 ===
Queue put+get single-reader (64B, batch=256):    1089188 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     690395 msgs/s (single-reader speedup: 1.58x)
exit 0
=== lock-1a598e1c trial 6 ===
Queue put+get single-reader (64B, batch=256):    1145879 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     749290 msgs/s (single-reader speedup: 1.53x)
exit 0
=== merge-40b008ac trial 7 ===
Queue put+get single-reader (64B, batch=256):    1067533 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     651255 msgs/s (single-reader speedup: 1.64x)
exit 0
=== lock-1a598e1c trial 7 ===
Queue put+get single-reader (64B, batch=256):    1035166 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     670493 msgs/s (single-reader speedup: 1.54x)
exit 0
=== merge-40b008ac trial 8 ===
Queue put+get single-reader (64B, batch=256):    1180141 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     745968 msgs/s (single-reader speedup: 1.58x)
exit 0
=== lock-1a598e1c trial 8 ===
Queue put+get single-reader (64B, batch=256):    1221923 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     769702 msgs/s (single-reader speedup: 1.59x)
exit 0
```

## WAL Checksum: Slice-by-16 vs the `crc32c` Crate (not settled; waits for a quiet machine)

- **Commit:** `64ac0c3a888391b9ee809169b56002f00f7bec3b`
- **Toolchain, profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (inherits `release`, `opt-level = 3`), `--features crc-bench`.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86_64, SSE4.2), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2` (virtualized WSL2 guest, shared host). Load average 36-44 on 32 threads during the three runs.
- **Command** (three back-to-back invocations, 16 s each):
  ```sh
  cargo bench -p rvisor-infra-data --features crc-bench --bench crc32c
  ```
- **The two implementations:**
  - `slice-by-16`: `util::crc32c_slice16`, what ships.
  - `crc32c-crate`: `crc32c::crc32c_append` from `crc32c` 0.6.9, which uses SSE4.2 `crc32` on this CPU after run-time detection (arm64: `crc32c` when `crc` is detected; otherwise its own software fallback).
  - The off-by-default `crc-bench` feature makes `crc32c` an optional dependency and makes `util::crc32c_update` choose between the two from `RVISOR_DATA_CRC32C` (`slice-by-16`, the default, or `crc32c-crate`), read once on first use. Without the feature, `crc32c_update` is a re-export of `crc32c_slice16`: no dispatch and no dependency.
- **What it measures:**
  - Part 1: both functions on the same buffer, five alternating 100 ms windows each, median.
  - Part 2: the server binary of the same build, started once per implementation per trial in rotating order, `--durability buffered`, state under `TMPDIR`. One client over TCP loopback appends `B=1024` batches with `durable=true`: the comparator's `RingAppend 4 KiB B=1024 WAL buf` row, and the same at 1 KiB and 64 B. Each trial moves 256 MiB of items (64 batches at 4 KiB, 256 at 1 KiB, 4096 at 64 B) after 2 warm-up batches.
  - `server cpu/batch` is the server's on-CPU time over the timed batches (sum of `/proc/<pid>/task/*/schedstat`) divided by the batch count.
  - `checksum of one batch's items` times one call per item over the batch in-process, for scale.

### Part 1, GB/s (1e9 bytes), min-max of the 3 runs

| bytes | slice-by-16 | `crc32c` crate | ratio within a run |
|---:|---:|---:|---:|
| 64 | 2.72-2.79 | 9.71-10.11 | 3.5-3.6x |
| 1 KiB | 2.72-2.78 | 22.40-22.93 | 8.1-8.3x |
| 4 KiB | 2.67-2.75 | 26.71-28.58 | 10.0-10.4x |
| 64 KiB | 2.51-2.79 | 30.65-35.60 | 12.1-12.8x |
| 4 MiB | 2.60-2.74 | 32.65-34.72 | 12.6-12.7x |

### Part 2, `RingAppend B=1024 WAL buf`, min-max of the 3 trials within each run

| run | items | implementation | msgs/s | batch p50 us | server cpu/batch us | one batch's checksum us |
|---|---|---|---:|---:|---:|---:|
| 1 | 4 KiB | slice-by-16 | 103433-142361 | 7339.3-9089.2 | 6204.0-8484.2 | 1629.8 |
| 1 | 4 KiB | crc32c-crate | 137182-206395 | 4636.7-6073.2 | 4324.1-5339.9 | 165.9 |
| 2 | 4 KiB | slice-by-16 | 139339-163234 | 5935.4-7403.1 | 5603.5-6781.2 | 1830.6 |
| 2 | 4 KiB | crc32c-crate | 129097-256361 | 3909.1-8412.3 | 3593.2-6414.5 | 175.5 |
| 3 | 4 KiB | slice-by-16 | 118363-216475 | 4704.5-8258.0 | 4387.8-7790.4 | 1507.5 |
| 3 | 4 KiB | crc32c-crate | 213865-293440 | 3505.5-4692.3 | 3186.7-4027.8 | 150.2 |
| 1 | 1 KiB | slice-by-16 | 708001-738439 | 1371.0-1420.9 | 1193.1-1226.8 | 397.1 |
| 1 | 1 KiB | crc32c-crate | 890952-972579 | 1048.0-1218.0 | 849.6-928.6 | 54.6 |
| 2 | 1 KiB | slice-by-16 | 380353-800844 | 1299.4-1860.5 | 1100.4-1651.5 | 404.4 |
| 2 | 1 KiB | crc32c-crate | 929619-999126 | 1010.8-1093.6 | 822.8-881.1 | 53.1 |
| 3 | 1 KiB | slice-by-16 | 819470-923715 | 1115.5-1198.7 | 953.5-1099.5 | 386.7 |
| 3 | 1 KiB | crc32c-crate | 1076609-1137585 | 900.7-950.9 | 733.4-781.9 | 45.7 |
| 1 | 64 B | slice-by-16 | 4154166-5437467 | 162.0-242.6 | 138.8-171.8 | 23.5 |
| 1 | 64 B | crc32c-crate | 4500512-6106117 | 138.5-221.7 | 121.1-150.8 | 6.6 |
| 2 | 64 B | slice-by-16 | 3907814-4238145 | 238.2-254.7 | 168.0-180.1 | 23.9 |
| 2 | 64 B | crc32c-crate | 4448823-4974275 | 186.9-232.7 | 136.9-155.5 | 7.9 |
| 3 | 64 B | slice-by-16 | 4430980-4683729 | 214.1-225.4 | 151.8-160.6 | 23.7 |
| 3 | 64 B | crc32c-crate | 4556484-5025339 | 199.4-220.0 | 136.0-151.0 | 8.6 |

- **Spread against gap, within each run:**
  - **1 KiB:** `crc32c-crate` is outside the spread on msgs/s, batch p50 and server CPU in all three runs.
  - **4 KiB (the comparator row):** msgs/s overlaps in all three runs. Batch p50 and server CPU are outside the spread in runs 1 and 3, and overlap in run 2.
  - **64 B:** msgs/s, p50 and CPU are outside the spread in run 2 only. CPU is barely outside in run 3 (151.0 against 151.8 us). Everything else overlaps.
- **Decision:** not settled; the WAL stays on slice-by-16 for now.
  - On this host the 1 KiB end-to-end row is ahead for the `crc32c` crate, with disjoint spreads on msgs/s, p50 and CPU in all three runs.
  - The 4 KiB row, the one the question is about, overlaps on msgs/s.
  - The production decision waits for two things: a re-run of the command on a quiet machine, and a choice of where the `unsafe` lives (see below).
  - The one-batch checksum (1507.5-1830.6 us of slice-by-16 against 150.2-175.5 us at 4 KiB) is the right size to explain the 4 KiB p50 and CPU gaps.
- **Earlier runs:** six runs at load average 100-190 (commits `6d74aecb183bc40ccfd84c00b99fce3ab4af19a2` and `56109b3c917f9e72fb81c73eb0e9777a8d86efd6`, the 4 KiB row only, with server builds swapped by hand) overlapped on every end-to-end metric. They are superseded by this section and their raw output is not reproduced.
- **Where hardware CRC32C could live (rustc 1.100.0, checked with the compiler):**
  - A safe `#[target_feature(enable = "sse4.2")]` function may call `_mm_crc32_u64` without `unsafe`.
  - Calling that function from any function without the feature is `E0133` (needs `unsafe`). That holds after `is_x86_feature_detected!`, and also when the whole build has `-C target-feature=+sse4.2` or `-C target-cpu=x86-64-v2`. rustc: "the sse4.2 target feature being enabled in the build configuration does not remove the requirement to list it in `#[target_feature]`".
  - Such a function does not coerce to a safe `fn` pointer, and `main` may not carry `#[target_feature]`.
  - The same holds on arm64 for `crc` and `__crc32cd`.
  - The workspace sets no `target-cpu` or `rustflags`. `x86_64-unknown-linux-gnu` enables only `fxsr`, `sse` and `sse2`, and the arm64 Linux targets only `neon`.
  - No other dependency computes CRC32C (`crc32fast` is CRC-32/IEEE), and no crate on the unsafe allowlist does.
  - So first-party hardware CRC32C needs one `unsafe` call and belongs in an allowlisted crate. The other route is the `crc32c` crate as a reviewed dependency, with its `unsafe` inside it.
- **Not run:** arm64 and macOS. `crc32c` was type-checked for `aarch64-unknown-linux-musl` here; its build script turned on its arm64 instruction path. `rvisor-infra-data` itself was not built for arm64 here: `ring` needs a cross C compiler that this host lacks.
- **Not built by CI:** CI builds and tests the default configuration only. `crc-bench` is a short-lived measurement switch: the quiet-machine run will either promote the crate path to the default or delete the feature. Check it by hand with these two commands. Both exited 0 on this host at the commit that added this line:
  ```sh
  cargo clippy -p rvisor-infra-data --features crc-bench --all-targets -- -D warnings
  timeout 900 cargo test -p rvisor-infra-data --features crc-bench
  ```
  The test run reported 61 passed and 10 ignored; the 2 ignored beyond the default 8 are the child halves of the cross-implementation test, which runs them itself.

```text
=== RUN 1 ===
--- CRC32C, GB/s (1e9 bytes), median of 5 alternating 100 ms windows ---
instructions: x86-64 SSE4.2 crc32
    bytes   slice-by-16  crc32c crate   ratio
       64          2.72          9.82    3.6x
     1024          2.72         22.40    8.2x
     4096          2.67         26.71   10.0x
    65536          2.51         30.65   12.2x
  4194304          2.60         32.65   12.6x
--- RingAppend 4096 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 64 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16     103433 msgs/s  batch p50   9089.2 us  server cpu/batch 8484.2 us
trial 1  crc32c-crate    203218 msgs/s  batch p50   4946.6 us  server cpu/batch 4324.1 us
trial 2  crc32c-crate    206395 msgs/s  batch p50   4636.7 us  server cpu/batch 4329.0 us
trial 2  slice-by-16     142361 msgs/s  batch p50   7339.3 us  server cpu/batch 6301.7 us
trial 3  slice-by-16     129410 msgs/s  batch p50   8035.7 us  server cpu/batch 6204.0 us
trial 3  crc32c-crate    137182 msgs/s  batch p50   6073.2 us  server cpu/batch 5339.9 us
slice-by-16  103433-142361 msgs/s  batch p50 7339.3-9089.2 us  server cpu/batch 6204.0-8484.2 us (min-max of 3)
crc32c-crate 137182-206395 msgs/s  batch p50 4636.7-6073.2 us  server cpu/batch 4324.1-5339.9 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 1629.8 us, crc32c crate 165.9 us
--- RingAppend 1024 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 256 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16     738439 msgs/s  batch p50   1371.0 us  server cpu/batch 1193.1 us
trial 1  crc32c-crate    972579 msgs/s  batch p50   1048.0 us  server cpu/batch 857.5 us
trial 2  crc32c-crate    942262 msgs/s  batch p50   1153.8 us  server cpu/batch 849.6 us
trial 2  slice-by-16     723919 msgs/s  batch p50   1420.9 us  server cpu/batch 1195.0 us
trial 3  slice-by-16     708001 msgs/s  batch p50   1406.6 us  server cpu/batch 1226.8 us
trial 3  crc32c-crate    890952 msgs/s  batch p50   1218.0 us  server cpu/batch 928.6 us
slice-by-16  708001-738439 msgs/s  batch p50 1371.0-1420.9 us  server cpu/batch 1193.1-1226.8 us (min-max of 3)
crc32c-crate 890952-972579 msgs/s  batch p50 1048.0-1218.0 us  server cpu/batch 849.6-928.6 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 397.1 us, crc32c crate 54.6 us
--- RingAppend 64 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 4096 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16    5437467 msgs/s  batch p50    162.0 us  server cpu/batch 138.8 us
trial 1  crc32c-crate   6106117 msgs/s  batch p50    138.5 us  server cpu/batch 121.1 us
trial 2  crc32c-crate   4912560 msgs/s  batch p50    220.1 us  server cpu/batch 144.0 us
trial 2  slice-by-16    5384593 msgs/s  batch p50    163.4 us  server cpu/batch 144.5 us
trial 3  slice-by-16    4154166 msgs/s  batch p50    242.6 us  server cpu/batch 171.8 us
trial 3  crc32c-crate   4500512 msgs/s  batch p50    221.7 us  server cpu/batch 150.8 us
slice-by-16  4154166-5437467 msgs/s  batch p50 162.0-242.6 us  server cpu/batch 138.8-171.8 us (min-max of 3)
crc32c-crate 4500512-6106117 msgs/s  batch p50 138.5-221.7 us  server cpu/batch 121.1-150.8 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 23.5 us, crc32c crate 6.6 us
=== RUN 2 ===
--- CRC32C, GB/s (1e9 bytes), median of 5 alternating 100 ms windows ---
instructions: x86-64 SSE4.2 crc32
    bytes   slice-by-16  crc32c crate   ratio
       64          2.77          9.71    3.5x
     1024          2.78         22.93    8.3x
     4096          2.75         28.58   10.4x
    65536          2.79         35.60   12.8x
  4194304          2.74         34.72   12.7x
--- RingAppend 4096 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 64 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16     139339 msgs/s  batch p50   7403.1 us  server cpu/batch 6781.2 us
trial 1  crc32c-crate    256361 msgs/s  batch p50   3909.1 us  server cpu/batch 3593.2 us
trial 2  crc32c-crate    233874 msgs/s  batch p50   4265.9 us  server cpu/batch 3844.9 us
trial 2  slice-by-16     160264 msgs/s  batch p50   6075.7 us  server cpu/batch 5611.5 us
trial 3  slice-by-16     163234 msgs/s  batch p50   5935.4 us  server cpu/batch 5603.5 us
trial 3  crc32c-crate    129097 msgs/s  batch p50   8412.3 us  server cpu/batch 6414.5 us
slice-by-16  139339-163234 msgs/s  batch p50 5935.4-7403.1 us  server cpu/batch 5603.5-6781.2 us (min-max of 3)
crc32c-crate 129097-256361 msgs/s  batch p50 3909.1-8412.3 us  server cpu/batch 3593.2-6414.5 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 1830.6 us, crc32c crate 175.5 us
--- RingAppend 1024 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 256 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16     615647 msgs/s  batch p50   1585.7 us  server cpu/batch 1403.7 us
trial 1  crc32c-crate    929619 msgs/s  batch p50   1093.6 us  server cpu/batch 881.1 us
trial 2  crc32c-crate    958508 msgs/s  batch p50   1038.4 us  server cpu/batch 846.4 us
trial 2  slice-by-16     380353 msgs/s  batch p50   1860.5 us  server cpu/batch 1651.5 us
trial 3  slice-by-16     800844 msgs/s  batch p50   1299.4 us  server cpu/batch 1100.4 us
trial 3  crc32c-crate    999126 msgs/s  batch p50   1010.8 us  server cpu/batch 822.8 us
slice-by-16  380353-800844 msgs/s  batch p50 1299.4-1860.5 us  server cpu/batch 1100.4-1651.5 us (min-max of 3)
crc32c-crate 929619-999126 msgs/s  batch p50 1010.8-1093.6 us  server cpu/batch 822.8-881.1 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 404.4 us, crc32c crate 53.1 us
--- RingAppend 64 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 4096 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16    3907814 msgs/s  batch p50    254.7 us  server cpu/batch 180.1 us
trial 1  crc32c-crate   4974275 msgs/s  batch p50    186.9 us  server cpu/batch 136.9 us
trial 2  crc32c-crate   4448823 msgs/s  batch p50    232.7 us  server cpu/batch 155.5 us
trial 2  slice-by-16    4229066 msgs/s  batch p50    243.3 us  server cpu/batch 168.1 us
trial 3  slice-by-16    4238145 msgs/s  batch p50    238.2 us  server cpu/batch 168.0 us
trial 3  crc32c-crate   4588767 msgs/s  batch p50    217.7 us  server cpu/batch 148.1 us
slice-by-16  3907814-4238145 msgs/s  batch p50 238.2-254.7 us  server cpu/batch 168.0-180.1 us (min-max of 3)
crc32c-crate 4448823-4974275 msgs/s  batch p50 186.9-232.7 us  server cpu/batch 136.9-155.5 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 23.9 us, crc32c crate 7.9 us
=== RUN 3 ===
--- CRC32C, GB/s (1e9 bytes), median of 5 alternating 100 ms windows ---
instructions: x86-64 SSE4.2 crc32
    bytes   slice-by-16  crc32c crate   ratio
       64          2.79         10.11    3.6x
     1024          2.78         22.49    8.1x
     4096          2.71         27.35   10.1x
    65536          2.75         33.33   12.1x
  4194304          2.71         34.06   12.6x
--- RingAppend 4096 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 64 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16     118363 msgs/s  batch p50   8258.0 us  server cpu/batch 7790.4 us
trial 1  crc32c-crate    213865 msgs/s  batch p50   4692.3 us  server cpu/batch 4027.8 us
trial 2  crc32c-crate    293440 msgs/s  batch p50   3505.5 us  server cpu/batch 3186.7 us
trial 2  slice-by-16     181499 msgs/s  batch p50   5345.7 us  server cpu/batch 5296.9 us
trial 3  slice-by-16     216475 msgs/s  batch p50   4704.5 us  server cpu/batch 4387.8 us
trial 3  crc32c-crate    269765 msgs/s  batch p50   3722.4 us  server cpu/batch 3431.2 us
slice-by-16  118363-216475 msgs/s  batch p50 4704.5-8258.0 us  server cpu/batch 4387.8-7790.4 us (min-max of 3)
crc32c-crate 213865-293440 msgs/s  batch p50 3505.5-4692.3 us  server cpu/batch 3186.7-4027.8 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 1507.5 us, crc32c crate 150.2 us
--- RingAppend 1024 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 256 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16     819470 msgs/s  batch p50   1198.7 us  server cpu/batch 1099.5 us
trial 1  crc32c-crate   1076609 msgs/s  batch p50    930.4 us  server cpu/batch 781.9 us
trial 2  crc32c-crate   1092654 msgs/s  batch p50    950.9 us  server cpu/batch 752.6 us
trial 2  slice-by-16     878906 msgs/s  batch p50   1192.4 us  server cpu/batch 1010.7 us
trial 3  slice-by-16     923715 msgs/s  batch p50   1115.5 us  server cpu/batch 953.5 us
trial 3  crc32c-crate   1137585 msgs/s  batch p50    900.7 us  server cpu/batch 733.4 us
slice-by-16  819470-923715 msgs/s  batch p50 1115.5-1198.7 us  server cpu/batch 953.5-1099.5 us (min-max of 3)
crc32c-crate 1076609-1137585 msgs/s  batch p50 900.7-950.9 us  server cpu/batch 733.4-781.9 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 386.7 us, crc32c crate 45.7 us
--- RingAppend 64 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 4096 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16    4430980 msgs/s  batch p50    225.4 us  server cpu/batch 160.6 us
trial 1  crc32c-crate   4616438 msgs/s  batch p50    214.1 us  server cpu/batch 148.6 us
trial 2  crc32c-crate   4556484 msgs/s  batch p50    220.0 us  server cpu/batch 151.0 us
trial 2  slice-by-16    4496129 msgs/s  batch p50    220.8 us  server cpu/batch 157.7 us
trial 3  slice-by-16    4683729 msgs/s  batch p50    214.1 us  server cpu/batch 151.8 us
trial 3  crc32c-crate   5025339 msgs/s  batch p50    199.4 us  server cpu/batch 136.0 us
slice-by-16  4430980-4683729 msgs/s  batch p50 214.1-225.4 us  server cpu/batch 151.8-160.6 us (min-max of 3)
crc32c-crate 4556484-5025339 msgs/s  batch p50 199.4-220.0 us  server cpu/batch 136.0-151.0 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 23.7 us, crc32c crate 8.6 us
```

## `RVDT` v1 vs `RVRP` v2 after the parked-durable flush hook (PR #425) — roadmap decision 4, re-measured

**Outcome: stay on `RVDT` v1.** No row was shown level. The long-poll wake leans behind in 28 of 36
same-trial pairs (11 of 12 in the two full runs), and every other row is undecided: balanced or
lopsided pair counts with spreads wider than any gap. The gate is "level on every row", so the decision
follows directly. The readings use the vocabulary of the section above: "loss" for 12 of 12 behind,
"probable small loss" for 11 of 12, "undecided" where the pairs show no direction against the spread.

- **Command:**
  ```sh
  cargo test --release -p rvisor-infra-data --test rvrp_bench -- --ignored --nocapture --test-threads=1
  ```
  run twice back to back (runs A and B, 6 trials each). Runs C and D repeat the long-poll row alone,
  12 trials each: `RVRP_BENCH_CASE=RingFetch RVRP_BENCH_TRIALS=12` with the same command.
- **Commit:** `6164b6547575c88b4c21474c07e03c1a7491a568` (branch `data-rvrp-hook`, clean tree; each log prints it).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` goes to the WSL2 VHDX, not real NVMe. Shared host: 1-minute load average 42–58 during the four runs (32 logical CPUs), so absolute rates swing by 2–3× between trials and only same-trial pairs are read.
- **What runs:** as in the section above (same clients, same workloads, variant order rotated per trial), with these variants:
  - `RVDT`: the current `DataServer`.
  - `RVRP`: `RvrpServer` + `DataRpcHandler`. Burst-eligible writes flagged `FLAG_DURABLE` on the wire park on the connection thread and are committed together in `flush_durable_batch` at the end of their read chunk (one `dispatch_durable_burst`, one `fdatasync` at best; the 64-write and 4 MiB caps, chunk cuts and one-by-one fallback writes add more), finished there with no thread hop. Any other call on the connection commits them first. Long-poll and other blocking calls still park on the per-connection worker.
  - `RVRP-worker` (durable rows): wire-durable writes park on the worker, the shape the earlier section measured (two hops per wave). It runs in the same trials, so it is the only before/after comparison in this record.
  - `RVRP-inl-fetch` (long-poll row): `RingFetch` runs inline on the connection's event loop, its wait included, so the connection thread wakes from the ring's condition variable itself, as an `RVDT` connection thread does.
  - `RVRP-inline` is dropped: with the hook, a burst no longer needs the event loop blocked per call.
- One change to the parked path besides the hook: the worker now counts a call off its queue before finishing the responder, not after. Before, a client could see the reply, send its next call, and find the finished call still counted as queued, which sent that call to the worker too. `RVRP-worker` carries this change, so it is not byte-for-byte the code of the earlier section.

### Summary (ratio = variant / `RVDT` in the same trial; median = mean of the middle two of 6; "behind" counts pairs in runs A and B)

| Workload | other day: `RVRP` / `RVDT`, `794bc90` | `RVRP-worker` / `RVDT`, A ; B | `RVRP` / `RVDT`, run A | `RVRP` / `RVDT`, run B | `RVRP` behind | Reading |
|---|---|---|---|---|---:|---|
| `DictGet` 64 B, 16c, B=64, mem | med 0.91 / 0.93, behind 9/12 | | 0.60–1.16 (med 0.91) | 0.50–1.12 (med 0.79) | 10/12 | undecided, leaning behind (spread 0.50–1.16; path not touched by this change) |
| `DictGet` 64 B, 1c, P=1, mem | med 0.92 / 0.96, behind 11/12 | | 0.69–1.08 (med 0.98) | 0.72–2.49 (med 0.99) | 6/12 | undecided (spread 0.69–2.49) |
| `RingAppend` 64 B, 1c, B=1024, pipe=8, mem | med 0.94 / 0.99, behind 11/12 | | 0.55–1.09 (med 0.99) | 0.91–1.12 (med 0.96) | 7/12 | undecided (spread 0.55–1.12) |
| `CounterAdd` 16c, P=16, WAL `fdatasync` | med 0.83 / 0.85, behind 11/12 | med 0.74 ; 0.96, behind 10/12 | 0.41–1.25 (med 0.98) | 0.67–1.23 (med 0.82) | 7/12 | undecided (spread 0.41–1.25) |
| `CounterAdd` 16c, P=1, WAL `fdatasync` | med 0.89 / 1.04, behind 9/12 | med 0.89 ; 0.84, behind 8/12 | 0.45–1.91 (med 0.98) | 0.57–1.34 (med 1.00) | 5/12 | undecided (spread 0.45–1.91) |
| `RingFetch` long-poll wake, 1c | med 0.86 / 0.84, behind 12/12 | | 0.42–0.85 (med 0.63) | 0.46–1.14 (med 0.77) | **11/12** (28/36 over A–D) | **probable small loss** |
| `RingFetch` long-poll wake, `RVRP-inl-fetch` | | | 0.68–1.19 (med 0.95) | 0.59–1.79 (med 0.87) | 8/12 (24/36 over A–D) | undecided, leaning behind |

`CounterAdd P=1` run B prints `ahead 4/6`: one trial's two rates are equal at the printed precision and `RVRP` is ahead unrounded.

The "other day" column is the record above, taken at load average 15–25 against 42–58 here. `DictGet 1c P=1` and `RingAppend` moved from 11/12 behind to 6–7/12 with their code path unchanged, so cross-day noise is as large as anything this change could have moved, and that column does not read as before/after. The `RVRP-worker` column, from the same trials, does.

Same-trial pairs between the `RVRP` variants (from the per-trial rates in the raw output):

| Pair | run A | run B | run C | run D |
|---|---|---|---|---|
| `CounterAdd P=16`: `RVRP` (hook) / `RVRP-worker` | ahead 6/6, med 1.20 (1.10–1.33) | ahead 3/6, med 1.06 (0.69–1.30) | | |
| `CounterAdd P=1`: `RVRP` (hook) / `RVRP-worker` | ahead 3/6, med 1.05 (0.79–1.46) | ahead 5/6, med 1.12 (0.69–1.41) | | |
| long-poll: `RVRP-inl-fetch` / `RVRP` | ahead 6/6, med 1.58 (1.02–1.95) | ahead 6/6, med 1.23 (1.00–1.57) | ahead 7/12, med 1.21 (0.66–1.83) | ahead 7/12, med 1.32 (0.56–2.22) |
| long-poll: `RVRP` / `RVDT` | ahead 0/6 | ahead 1/6 | ahead 3/12, med 0.82 (0.51–1.39) | ahead 4/12, med 0.70 (0.38–1.79) |
| long-poll: `RVRP-inl-fetch` / `RVDT` | ahead 3/6 | ahead 1/6 | ahead 4/12, med 0.93 (0.55–1.46) | ahead 4/12, med 0.88 (0.33–2.35) |

Reading it:

- **Hook against the worker shape, same trials:** the hook path was ahead in 9 of 12 `P=16` pairs (0.69–1.33) and 8 of 12 `P=1` pairs (0.69–1.46). Undecided, leaning ahead. Against `RVDT` both durable rows are undecided (behind 7/12 and 5/12, spreads 0.41–1.25 and 0.45–1.91).
- **Long-poll wake, probable small loss:** `RVRP` is behind `RVDT` in 11 of 12 pairs in runs A and B and 28 of 36 over all four runs; p50 wake 75.0–241.8 µs against `RVDT` 54.4–188.1 µs (runs A and B). The path: the parked `RingFetch` waits on the per-connection worker thread; the appender's connection thread notifies the ring; the worker wakes (hop 1), finishes the responder, which queues the reply and wakes the event loop through its `mio` waker (hop 2); the event loop writes the socket. When the append lands before the fetch has reached the worker, the event-loop-to-worker handoff (hop 0) is on the measured path too. `RVDT` pays one wake: its connection thread waits on the ring itself and writes its own reply.
- **Inline fetch:** `RVRP-inl-fetch` (no worker, the event loop waits) was ahead of parked `RVRP` in 26 of 36 pairs (12 of 12 in runs A and B), and behind `RVDT` in 24 of 36 (medians 0.87–0.95; p50 58.8–197.7 µs): undecided against `RVDT`, leaning behind. Where the rest of the gap goes was not located; nothing here separates the event loop's own per-wake cost from noise at this load.
- **Not explained:** why `DictGet 16c B=64` leans behind (10/12); this change does not touch the inline hot path except for one empty-vector check per call.
- **Not verified here:** bare-metal NVMe `fdatasync`, an idle host, arm64, TLS, Unix sockets (TCP loopback only), more than 16 connections, and `rvisor-rpc`'s unshipped direct-socket-write experiment (issue #321, ask 2) on this row.

### Raw output, run A (`6164b65`, first)

```text
=== rvisor-infra-data: RVDT v1 DataServer vs RVRP v2 RvrpServer (same run) ===
commit: 6164b6547575c88b4c21474c07e03c1a7491a568
--- trial 1/6 ---
  DictGet 64B 16c B=64 mem               RVDT               14960691 keys/s  p50=    26.8us p99=    169.9us
  DictGet 64B 16c B=64 mem               RVRP               11707735 keys/s  p50=    55.3us p99=    264.2us
  DictGet 64B 1c P=1 mem                 RVDT                  37320 ops/s   p50=    19.8us p99=    138.1us
  DictGet 64B 1c P=1 mem                 RVRP                  34572 ops/s   p50=    22.1us p99=    142.3us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               13132052 msgs/s  p50=   606.2us p99=    949.4us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               13510220 msgs/s  p50=   560.0us p99=   1112.2us
  CounterAdd 16c P=16 fdatasync          RVDT                  65403 ops/s   p50=  2794.9us p99=  10362.7us
  CounterAdd 16c P=16 fdatasync          RVRP                  70773 ops/s   p50=  2820.6us p99=   8559.5us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           55534 ops/s   p50=  3498.4us p99=  12262.2us
  CounterAdd 16c P=1 fdatasync           RVDT                   4463 ops/s   p50=  2859.1us p99=  10297.9us
  CounterAdd 16c P=1 fdatasync           RVRP                   5383 ops/s   p50=  2318.4us p99=   7040.9us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            4581 ops/s   p50=  2471.4us p99=   9998.6us
  RingFetch long-poll wake 1c            RVDT                   8943 wakes/s p50=    84.8us p99=    286.0us
  RingFetch long-poll wake 1c            RVRP                   4721 wakes/s p50=   193.5us p99=    740.8us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         9226 wakes/s p50=    78.4us p99=    412.5us
--- trial 2/6 ---
  DictGet 64B 16c B=64 mem               RVRP                7981812 keys/s  p50=    57.1us p99=    362.2us
  DictGet 64B 16c B=64 mem               RVDT                8767270 keys/s  p50=    48.6us p99=    339.7us
  DictGet 64B 1c P=1 mem                 RVRP                  41860 ops/s   p50=    21.1us p99=     63.6us
  DictGet 64B 1c P=1 mem                 RVDT                  38861 ops/s   p50=    20.8us p99=     61.9us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP                6932413 msgs/s  p50=   586.4us p99=  11573.1us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               12684241 msgs/s  p50=   578.7us p99=   1190.7us
  CounterAdd 16c P=16 fdatasync          RVRP                  32988 ops/s   p50=  6403.8us p99=  20247.1us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           29789 ops/s   p50=  7934.3us p99=  18665.7us
  CounterAdd 16c P=16 fdatasync          RVDT                  26394 ops/s   p50=  7728.5us p99=  24036.2us
  CounterAdd 16c P=1 fdatasync           RVRP                   2189 ops/s   p50=  5785.3us p99=  21129.3us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            2354 ops/s   p50=  5761.8us p99=  20740.8us
  CounterAdd 16c P=1 fdatasync           RVDT                   4236 ops/s   p50=  2851.1us p99=  11103.9us
  RingFetch long-poll wake 1c            RVRP                   5841 wakes/s p50=   115.6us p99=    964.8us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        10893 wakes/s p50=    69.5us p99=    462.5us
  RingFetch long-poll wake 1c            RVDT                  13973 wakes/s p50=    61.5us p99=    161.5us
--- trial 3/6 ---
  DictGet 64B 16c B=64 mem               RVDT                6017939 keys/s  p50=    82.6us p99=    511.7us
  DictGet 64B 16c B=64 mem               RVRP                6972570 keys/s  p50=    60.8us p99=    513.4us
  DictGet 64B 1c P=1 mem                 RVDT                  36050 ops/s   p50=    19.6us p99=    108.0us
  DictGet 64B 1c P=1 mem                 RVRP                  38498 ops/s   p50=    21.4us p99=     92.4us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               14802520 msgs/s  p50=   530.5us p99=    861.5us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               12148737 msgs/s  p50=   642.1us p99=   1289.4us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           62379 ops/s   p50=  2778.8us p99=  11378.7us
  CounterAdd 16c P=16 fdatasync          RVDT                  80838 ops/s   p50=  2315.0us p99=   7453.0us
  CounterAdd 16c P=16 fdatasync          RVRP                  82569 ops/s   p50=  2429.7us p99=   7669.7us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            1703 ops/s   p50=  3822.1us p99=  14624.9us
  CounterAdd 16c P=1 fdatasync           RVDT                   2235 ops/s   p50=  5384.5us p99=  26413.3us
  CounterAdd 16c P=1 fdatasync           RVRP                   2483 ops/s   p50=  4406.7us p99=  17329.5us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         9825 wakes/s p50=    72.3us p99=    319.7us
  RingFetch long-poll wake 1c            RVDT                  14478 wakes/s p50=    61.7us p99=    182.2us
  RingFetch long-poll wake 1c            RVRP                   7035 wakes/s p50=   118.9us p99=    335.6us
--- trial 4/6 ---
  DictGet 64B 16c B=64 mem               RVRP                8594521 keys/s  p50=    51.9us p99=    320.3us
  DictGet 64B 16c B=64 mem               RVDT               14427634 keys/s  p50=    28.2us p99=    162.7us
  DictGet 64B 1c P=1 mem                 RVRP                  36137 ops/s   p50=    22.1us p99=    143.8us
  DictGet 64B 1c P=1 mem                 RVDT                  40697 ops/s   p50=    19.4us p99=     62.8us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               13834713 msgs/s  p50=   537.7us p99=   1167.0us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               13604862 msgs/s  p50=   563.4us p99=   1065.7us
  CounterAdd 16c P=16 fdatasync          RVDT                  50759 ops/s   p50=  3879.6us p99=  14454.9us
  CounterAdd 16c P=16 fdatasync          RVRP                  20866 ops/s   p50=  8191.7us p99=  98227.2us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           18568 ops/s   p50=  8188.7us p99= 168266.4us
  CounterAdd 16c P=1 fdatasync           RVDT                   2470 ops/s   p50=  4629.3us p99=  30300.8us
  CounterAdd 16c P=1 fdatasync           RVRP                   4710 ops/s   p50=  2623.3us p99=  10018.7us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            4026 ops/s   p50=  2934.0us p99=  10246.5us
  RingFetch long-poll wake 1c            RVDT                  10839 wakes/s p50=    65.3us p99=    310.0us
  RingFetch long-poll wake 1c            RVRP                   8018 wakes/s p50=    85.9us p99=    597.9us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        12903 wakes/s p50=    69.0us p99=    151.0us
--- trial 5/6 ---
  DictGet 64B 16c B=64 mem               RVDT                9793838 keys/s  p50=    51.7us p99=    265.4us
  DictGet 64B 16c B=64 mem               RVRP                8943537 keys/s  p50=    40.3us p99=    269.5us
  DictGet 64B 1c P=1 mem                 RVDT                  36015 ops/s   p50=    20.1us p99=    142.8us
  DictGet 64B 1c P=1 mem                 RVRP                  37438 ops/s   p50=    21.6us p99=    114.0us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               12665808 msgs/s  p50=   528.5us p99=   3315.5us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               12257301 msgs/s  p50=   523.8us p99=   4083.6us
  CounterAdd 16c P=16 fdatasync          RVRP                  28248 ops/s   p50=  6539.8us p99=  40824.3us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           25629 ops/s   p50=  6889.2us p99=  70984.5us
  CounterAdd 16c P=16 fdatasync          RVDT                  39723 ops/s   p50=  5579.3us p99=  15015.7us
  CounterAdd 16c P=1 fdatasync           RVRP                   2863 ops/s   p50=  4173.9us p99=  17375.1us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            3626 ops/s   p50=  3810.8us p99=  12286.7us
  CounterAdd 16c P=1 fdatasync           RVDT                   6354 ops/s   p50=  2209.5us p99=   4951.9us
  RingFetch long-poll wake 1c            RVRP                   5015 wakes/s p50=   175.5us p99=    622.5us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         7729 wakes/s p50=    92.9us p99=    413.3us
  RingFetch long-poll wake 1c            RVDT                   6692 wakes/s p50=   126.8us p99=    370.0us
--- trial 6/6 ---
  DictGet 64B 16c B=64 mem               RVRP                7938450 keys/s  p50=    71.5us p99=    358.8us
  DictGet 64B 16c B=64 mem               RVDT                8344160 keys/s  p50=    36.1us p99=    283.1us
  DictGet 64B 1c P=1 mem                 RVRP                  15553 ops/s   p50=    24.4us p99=    188.4us
  DictGet 64B 1c P=1 mem                 RVDT                  22646 ops/s   p50=    19.6us p99=    166.2us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               18477591 msgs/s  p50=   429.7us p99=    682.1us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               16937987 msgs/s  p50=   453.0us p99=   1055.9us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           41893 ops/s   p50=  5182.7us p99=  12129.4us
  CounterAdd 16c P=16 fdatasync          RVDT                  59533 ops/s   p50=  3920.2us p99=   8906.2us
  CounterAdd 16c P=16 fdatasync          RVRP                  55611 ops/s   p50=  3794.2us p99=  11506.1us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            3216 ops/s   p50=  4109.0us p99=  13734.2us
  CounterAdd 16c P=1 fdatasync           RVDT                   2954 ops/s   p50=  4126.0us p99=  16843.4us
  CounterAdd 16c P=1 fdatasync           RVRP                   2535 ops/s   p50=  4244.6us p99=  27883.3us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        11678 wakes/s p50=    58.8us p99=    260.8us
  RingFetch long-poll wake 1c            RVDT                  13447 wakes/s p50=    54.4us p99=    252.7us
  RingFetch long-poll wake 1c            RVRP                  11442 wakes/s p50=    75.0us p99=    218.6us
--- summary over 6 trials: min-max rate; ratio = variant/RVDT within each trial; ahead = trials where the variant beat RVDT ---
  DictGet 64B 16c B=64 mem               RVDT               6017939-14960691    keys/s  
  DictGet 64B 16c B=64 mem               RVRP               6972570-11707735    keys/s  ratio 0.60-1.16 (median 0.91) ahead 1/6
  DictGet 64B 1c P=1 mem                 RVDT                 22646-40697       ops/s   
  DictGet 64B 1c P=1 mem                 RVRP                 15553-41860       ops/s   ratio 0.69-1.08 (median 0.98) ahead 3/6
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT              12665808-16937987    msgs/s  
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               6932413-18477591    msgs/s  ratio 0.55-1.09 (median 0.99) ahead 3/6
  CounterAdd 16c P=16 fdatasync          RVDT                 26394-80838       ops/s   
  CounterAdd 16c P=16 fdatasync          RVRP                 20866-82569       ops/s   ratio 0.41-1.25 (median 0.98) ahead 3/6
  CounterAdd 16c P=16 fdatasync          RVRP-worker          18568-62379       ops/s   ratio 0.37-1.13 (median 0.74) ahead 1/6
  CounterAdd 16c P=1 fdatasync           RVDT                  2235-6354        ops/s   
  CounterAdd 16c P=1 fdatasync           RVRP                  2189-5383        ops/s   ratio 0.45-1.91 (median 0.98) ahead 3/6
  CounterAdd 16c P=1 fdatasync           RVRP-worker           1703-4581        ops/s   ratio 0.56-1.63 (median 0.89) ahead 3/6
  RingFetch long-poll wake 1c            RVDT                  6692-14478       wakes/s 
  RingFetch long-poll wake 1c            RVRP                  4721-11442       wakes/s ratio 0.42-0.85 (median 0.63) ahead 0/6
  RingFetch long-poll wake 1c            RVRP-inl-fetch        7729-12903       wakes/s ratio 0.68-1.19 (median 0.95) ahead 3/6
```

### Raw output, run B (`6164b65`, back to back)

```text
=== rvisor-infra-data: RVDT v1 DataServer vs RVRP v2 RvrpServer (same run) ===
commit: 6164b6547575c88b4c21474c07e03c1a7491a568
--- trial 1/6 ---
  DictGet 64B 16c B=64 mem               RVDT               13873098 keys/s  p50=    24.3us p99=    134.5us
  DictGet 64B 16c B=64 mem               RVRP               12471208 keys/s  p50=    43.2us p99=    162.8us
  DictGet 64B 1c P=1 mem                 RVDT                  52751 ops/s   p50=    16.9us p99=     49.4us
  DictGet 64B 1c P=1 mem                 RVRP                  37876 ops/s   p50=    21.2us p99=    138.2us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               12908486 msgs/s  p50=   520.2us p99=   3472.0us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               14405217 msgs/s  p50=   524.5us p99=    987.3us
  CounterAdd 16c P=16 fdatasync          RVDT                  50604 ops/s   p50=  4020.5us p99=  31663.2us
  CounterAdd 16c P=16 fdatasync          RVRP                  43930 ops/s   p50=  4760.2us p99=  16569.4us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           52013 ops/s   p50=  3598.2us p99=  10972.7us
  CounterAdd 16c P=1 fdatasync           RVDT                   3133 ops/s   p50=  4090.1us p99=  15950.3us
  CounterAdd 16c P=1 fdatasync           RVRP                   4213 ops/s   p50=  2485.9us p99=  12517.6us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            4122 ops/s   p50=  3343.8us p99=  10035.0us
  RingFetch long-poll wake 1c            RVDT                  14994 wakes/s p50=    60.7us p99=    143.2us
  RingFetch long-poll wake 1c            RVRP                   6913 wakes/s p50=    96.3us p99=    528.6us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         8914 wakes/s p50=    83.8us p99=    391.1us
--- trial 2/6 ---
  DictGet 64B 16c B=64 mem               RVRP                9488894 keys/s  p50=    51.3us p99=    292.3us
  DictGet 64B 16c B=64 mem               RVDT               14086557 keys/s  p50=    36.4us p99=    163.0us
  DictGet 64B 1c P=1 mem                 RVRP                  43331 ops/s   p50=    20.4us p99=     63.3us
  DictGet 64B 1c P=1 mem                 RVDT                  47667 ops/s   p50=    19.3us p99=     55.2us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               15171095 msgs/s  p50=   495.4us p99=    896.6us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               15485466 msgs/s  p50=   506.9us p99=    883.0us
  CounterAdd 16c P=16 fdatasync          RVRP                  67017 ops/s   p50=  2879.3us p99=  13018.3us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           51689 ops/s   p50=  4314.4us p99=  10529.7us
  CounterAdd 16c P=16 fdatasync          RVDT                  54556 ops/s   p50=  3224.2us p99=  11850.2us
  CounterAdd 16c P=1 fdatasync           RVRP                   4181 ops/s   p50=  2809.6us p99=  12760.4us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            3101 ops/s   p50=  4374.7us p99=  14400.4us
  CounterAdd 16c P=1 fdatasync           RVDT                   4152 ops/s   p50=  2753.3us p99=  11086.3us
  RingFetch long-poll wake 1c            RVRP                   9724 wakes/s p50=    78.7us p99=    209.5us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        10868 wakes/s p50=    66.7us p99=    260.4us
  RingFetch long-poll wake 1c            RVDT                  14101 wakes/s p50=    61.1us p99=    146.7us
--- trial 3/6 ---
  DictGet 64B 16c B=64 mem               RVDT                7646294 keys/s  p50=    50.7us p99=    332.6us
  DictGet 64B 16c B=64 mem               RVRP                8566512 keys/s  p50=    54.4us p99=    235.3us
  DictGet 64B 1c P=1 mem                 RVDT                  42881 ops/s   p50=    19.8us p99=     63.1us
  DictGet 64B 1c P=1 mem                 RVRP                  39354 ops/s   p50=    21.4us p99=     65.4us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               13765369 msgs/s  p50=   556.4us p99=   1527.2us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               12911189 msgs/s  p50=   603.4us p99=    960.4us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           43003 ops/s   p50=  4832.0us p99=  15747.5us
  CounterAdd 16c P=16 fdatasync          RVDT                  68295 ops/s   p50=  2463.9us p99=  11376.9us
  CounterAdd 16c P=16 fdatasync          RVRP                  52172 ops/s   p50=  2235.7us p99=  88908.9us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            3014 ops/s   p50=  3704.8us p99=  15636.5us
  CounterAdd 16c P=1 fdatasync           RVDT                   4720 ops/s   p50=  2338.8us p99=   7916.9us
  CounterAdd 16c P=1 fdatasync           RVRP                   3375 ops/s   p50=  4095.6us p99=  12097.9us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         9185 wakes/s p50=    76.4us p99=    266.1us
  RingFetch long-poll wake 1c            RVDT                  11562 wakes/s p50=    65.6us p99=    276.9us
  RingFetch long-poll wake 1c            RVRP                   9149 wakes/s p50=    85.6us p99=    305.5us
--- trial 4/6 ---
  DictGet 64B 16c B=64 mem               RVRP                8314656 keys/s  p50=    55.3us p99=    301.4us
  DictGet 64B 16c B=64 mem               RVDT               14382225 keys/s  p50=    26.8us p99=    138.4us
  DictGet 64B 1c P=1 mem                 RVRP                  34578 ops/s   p50=    22.0us p99=    153.9us
  DictGet 64B 1c P=1 mem                 RVDT                  13897 ops/s   p50=    24.6us p99=    183.6us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               12216610 msgs/s  p50=   652.9us p99=    903.9us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               13440997 msgs/s  p50=   584.5us p99=    952.6us
  CounterAdd 16c P=16 fdatasync          RVDT                  34621 ops/s   p50=  5503.1us p99=  21817.0us
  CounterAdd 16c P=16 fdatasync          RVRP                  23320 ops/s   p50=  9430.9us p99=  27521.4us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           33708 ops/s   p50=  6903.7us p99=  17109.5us
  CounterAdd 16c P=1 fdatasync           RVDT                   3808 ops/s   p50=  3507.7us p99=  12227.0us
  CounterAdd 16c P=1 fdatasync           RVRP                   2182 ops/s   p50=  5492.7us p99=  26775.8us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            3145 ops/s   p50=  4232.5us p99=  16306.6us
  RingFetch long-poll wake 1c            RVDT                   6355 wakes/s p50=   158.8us p99=    408.3us
  RingFetch long-poll wake 1c            RVRP                   7248 wakes/s p50=   105.1us p99=    419.3us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        11404 wakes/s p50=    70.5us p99=    258.6us
--- trial 5/6 ---
  DictGet 64B 16c B=64 mem               RVDT               13348988 keys/s  p50=    29.5us p99=    188.4us
  DictGet 64B 16c B=64 mem               RVRP                6656314 keys/s  p50=    66.7us p99=    425.9us
  DictGet 64B 1c P=1 mem                 RVDT                  39039 ops/s   p50=    19.7us p99=    138.6us
  DictGet 64B 1c P=1 mem                 RVRP                  41203 ops/s   p50=    20.7us p99=     67.4us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               14440802 msgs/s  p50=   533.8us p99=    873.7us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               14986714 msgs/s  p50=   530.0us p99=   1064.3us
  CounterAdd 16c P=16 fdatasync          RVRP                  59906 ops/s   p50=  3635.1us p99=  10284.2us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           66345 ops/s   p50=  2815.7us p99=   9127.8us
  CounterAdd 16c P=16 fdatasync          RVDT                  81276 ops/s   p50=  2469.0us p99=   6642.2us
  CounterAdd 16c P=1 fdatasync           RVRP                   4785 ops/s   p50=  2595.5us p99=   8592.5us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            3396 ops/s   p50=  3995.3us p99=  13098.0us
  CounterAdd 16c P=1 fdatasync           RVDT                   3976 ops/s   p50=  3134.3us p99=  11995.2us
  RingFetch long-poll wake 1c            RVRP                   3913 wakes/s p50=   241.8us p99=    488.8us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         4985 wakes/s p50=   197.7us p99=    305.6us
  RingFetch long-poll wake 1c            RVDT                   5269 wakes/s p50=   188.1us p99=    277.7us
--- trial 6/6 ---
  DictGet 64B 16c B=64 mem               RVRP               17942298 keys/s  p50=    26.1us p99=    117.9us
  DictGet 64B 16c B=64 mem               RVDT               18799674 keys/s  p50=    21.2us p99=    188.0us
  DictGet 64B 1c P=1 mem                 RVRP                  16198 ops/s   p50=    22.7us p99=    180.2us
  DictGet 64B 1c P=1 mem                 RVDT                   9316 ops/s   p50=   106.5us p99=    161.3us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP               15321267 msgs/s  p50=   511.3us p99=    902.8us
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT               16155381 msgs/s  p50=   496.0us p99=    837.6us
  CounterAdd 16c P=16 fdatasync          RVRP-worker           96968 ops/s   p50=  2067.6us p99=   7420.8us
  CounterAdd 16c P=16 fdatasync          RVDT                  99977 ops/s   p50=  1934.1us p99=   9657.6us
  CounterAdd 16c P=16 fdatasync          RVRP                 119873 ops/s   p50=  1878.5us p99=   5600.6us
  CounterAdd 16c P=1 fdatasync           RVRP-worker            6814 ops/s   p50=  2065.5us p99=   5370.3us
  CounterAdd 16c P=1 fdatasync           RVDT                   7599 ops/s   p50=  1900.7us p99=   4311.8us
  CounterAdd 16c P=1 fdatasync           RVRP                   7599 ops/s   p50=  1925.3us p99=   4483.3us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         5228 wakes/s p50=   191.4us p99=    269.5us
  RingFetch long-poll wake 1c            RVDT                   5370 wakes/s p50=   186.0us p99=    252.0us
  RingFetch long-poll wake 1c            RVRP                   4384 wakes/s p50=   222.9us p99=    316.9us
--- summary over 6 trials: min-max rate; ratio = variant/RVDT within each trial; ahead = trials where the variant beat RVDT ---
  DictGet 64B 16c B=64 mem               RVDT               7646294-18799674    keys/s  
  DictGet 64B 16c B=64 mem               RVRP               6656314-17942298    keys/s  ratio 0.50-1.12 (median 0.79) ahead 1/6
  DictGet 64B 1c P=1 mem                 RVDT                  9316-52751       ops/s   
  DictGet 64B 1c P=1 mem                 RVRP                 16198-43331       ops/s   ratio 0.72-2.49 (median 0.99) ahead 3/6
  RingAppend 64B 1c B=1024 pipe=8 mem    RVDT              12908486-16155381    msgs/s  
  RingAppend 64B 1c B=1024 pipe=8 mem    RVRP              12216610-15321267    msgs/s  ratio 0.91-1.12 (median 0.96) ahead 2/6
  CounterAdd 16c P=16 fdatasync          RVDT                 34621-99977       ops/s   
  CounterAdd 16c P=16 fdatasync          RVRP                 23320-119873      ops/s   ratio 0.67-1.23 (median 0.82) ahead 2/6
  CounterAdd 16c P=16 fdatasync          RVRP-worker          33708-96968       ops/s   ratio 0.63-1.03 (median 0.96) ahead 1/6
  CounterAdd 16c P=1 fdatasync           RVDT                  3133-7599        ops/s   
  CounterAdd 16c P=1 fdatasync           RVRP                  2182-7599        ops/s   ratio 0.57-1.34 (median 1.00) ahead 4/6
  CounterAdd 16c P=1 fdatasync           RVRP-worker           3014-6814        ops/s   ratio 0.64-1.32 (median 0.84) ahead 1/6
  RingFetch long-poll wake 1c            RVDT                  5269-14994       wakes/s 
  RingFetch long-poll wake 1c            RVRP                  3913-9724        wakes/s ratio 0.46-1.14 (median 0.77) ahead 1/6
  RingFetch long-poll wake 1c            RVRP-inl-fetch        4985-11404       wakes/s ratio 0.59-1.79 (median 0.87) ahead 1/6
```

### Raw output, run C (`6164b65`, `RVRP_BENCH_CASE=RingFetch RVRP_BENCH_TRIALS=12`)

```text
=== rvisor-infra-data: RVDT v1 DataServer vs RVRP v2 RvrpServer (same run) ===
commit: 6164b6547575c88b4c21474c07e03c1a7491a568
--- trial 1/12 ---
  RingFetch long-poll wake 1c            RVDT                   9197 wakes/s p50=    64.7us p99=    408.0us
  RingFetch long-poll wake 1c            RVRP                  10700 wakes/s p50=    73.5us p99=    352.3us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         9660 wakes/s p50=    57.6us p99=    565.9us
--- trial 2/12 ---
  RingFetch long-poll wake 1c            RVRP                   7482 wakes/s p50=    82.0us p99=    698.6us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        11296 wakes/s p50=    64.4us p99=    409.9us
  RingFetch long-poll wake 1c            RVDT                   7741 wakes/s p50=    64.7us p99=    487.6us
--- trial 3/12 ---
  RingFetch long-poll wake 1c            RVRP-inl-fetch         7024 wakes/s p50=    75.9us p99=    616.4us
  RingFetch long-poll wake 1c            RVDT                   7535 wakes/s p50=   103.7us p99=    353.5us
  RingFetch long-poll wake 1c            RVRP                   5924 wakes/s p50=    83.6us p99=   1111.0us
--- trial 4/12 ---
  RingFetch long-poll wake 1c            RVDT                  10622 wakes/s p50=    59.0us p99=    484.3us
  RingFetch long-poll wake 1c            RVRP                   5898 wakes/s p50=   120.1us p99=    475.5us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         9557 wakes/s p50=    70.5us p99=    306.0us
--- trial 5/12 ---
  RingFetch long-poll wake 1c            RVRP                   6979 wakes/s p50=    80.6us p99=   1560.6us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        12780 wakes/s p50=    65.2us p99=    255.8us
  RingFetch long-poll wake 1c            RVDT                  13754 wakes/s p50=    56.5us p99=    236.3us
--- trial 6/12 ---
  RingFetch long-poll wake 1c            RVRP-inl-fetch         5168 wakes/s p50=   194.1us p99=    380.4us
  RingFetch long-poll wake 1c            RVDT                   5513 wakes/s p50=   186.8us p99=    314.9us
  RingFetch long-poll wake 1c            RVRP                   6546 wakes/s p50=   121.3us p99=    403.1us
--- trial 7/12 ---
  RingFetch long-poll wake 1c            RVDT                  10333 wakes/s p50=    55.9us p99=    763.4us
  RingFetch long-poll wake 1c            RVRP                   8822 wakes/s p50=    74.9us p99=    596.5us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         7422 wakes/s p50=    93.8us p99=    462.4us
--- trial 8/12 ---
  RingFetch long-poll wake 1c            RVRP                   5151 wakes/s p50=   195.6us p99=    583.7us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         8402 wakes/s p50=    76.2us p99=    296.7us
  RingFetch long-poll wake 1c            RVDT                   6563 wakes/s p50=   176.9us p99=    313.4us
--- trial 9/12 ---
  RingFetch long-poll wake 1c            RVRP-inl-fetch         7277 wakes/s p50=   134.1us p99=    396.7us
  RingFetch long-poll wake 1c            RVDT                  13174 wakes/s p50=    56.0us p99=    300.1us
  RingFetch long-poll wake 1c            RVRP                  10060 wakes/s p50=    74.8us p99=    271.6us
--- trial 10/12 ---
  RingFetch long-poll wake 1c            RVDT                  14180 wakes/s p50=    57.2us p99=    277.5us
  RingFetch long-poll wake 1c            RVRP                  10856 wakes/s p50=    76.2us p99=    303.6us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        13931 wakes/s p50=    63.5us p99=    160.3us
--- trial 11/12 ---
  RingFetch long-poll wake 1c            RVRP                   9623 wakes/s p50=    77.6us p99=    422.3us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        11806 wakes/s p50=    61.7us p99=    329.6us
  RingFetch long-poll wake 1c            RVDT                  10395 wakes/s p50=    57.0us p99=    577.8us
--- trial 12/12 ---
  RingFetch long-poll wake 1c            RVRP-inl-fetch         7042 wakes/s p50=    63.4us p99=   2555.8us
  RingFetch long-poll wake 1c            RVDT                   7698 wakes/s p50=    59.0us p99=   2135.2us
  RingFetch long-poll wake 1c            RVRP                  10715 wakes/s p50=    74.7us p99=    270.3us
--- summary over 12 trials: min-max rate; ratio = variant/RVDT within each trial; ahead = trials where the variant beat RVDT ---
  RingFetch long-poll wake 1c            RVDT                  5513-14180       wakes/s 
  RingFetch long-poll wake 1c            RVRP                  5151-10856       wakes/s ratio 0.51-1.39 (median 0.82) ahead 3/12
  RingFetch long-poll wake 1c            RVRP-inl-fetch        5168-13931       wakes/s ratio 0.55-1.46 (median 0.93) ahead 4/12
```

### Raw output, run D (`6164b65`, `RVRP_BENCH_CASE=RingFetch RVRP_BENCH_TRIALS=12`, back to back)

```text
=== rvisor-infra-data: RVDT v1 DataServer vs RVRP v2 RvrpServer (same run) ===
commit: 6164b6547575c88b4c21474c07e03c1a7491a568
--- trial 1/12 ---
  RingFetch long-poll wake 1c            RVDT                   5106 wakes/s p50=    58.9us p99=   4684.7us
  RingFetch long-poll wake 1c            RVRP                   6723 wakes/s p50=    97.2us p99=    894.8us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        12022 wakes/s p50=    67.2us p99=    233.7us
--- trial 2/12 ---
  RingFetch long-poll wake 1c            RVRP                   8923 wakes/s p50=    82.1us p99=    437.0us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         7829 wakes/s p50=    86.5us p99=    407.4us
  RingFetch long-poll wake 1c            RVDT                   4980 wakes/s p50=   199.4us p99=    325.5us
--- trial 3/12 ---
  RingFetch long-poll wake 1c            RVRP-inl-fetch         5026 wakes/s p50=   208.5us p99=    349.5us
  RingFetch long-poll wake 1c            RVDT                  15415 wakes/s p50=    57.1us p99=    205.4us
  RingFetch long-poll wake 1c            RVRP                   9047 wakes/s p50=    77.1us p99=    483.2us
--- trial 4/12 ---
  RingFetch long-poll wake 1c            RVDT                  15002 wakes/s p50=    56.4us p99=    168.0us
  RingFetch long-poll wake 1c            RVRP                  11440 wakes/s p50=    76.2us p99=    240.8us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         9122 wakes/s p50=    64.0us p99=   1057.8us
--- trial 5/12 ---
  RingFetch long-poll wake 1c            RVRP                   8344 wakes/s p50=    80.4us p99=    481.6us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        12612 wakes/s p50=    64.2us p99=    180.1us
  RingFetch long-poll wake 1c            RVDT                  14731 wakes/s p50=    57.6us p99=    225.5us
--- trial 6/12 ---
  RingFetch long-poll wake 1c            RVRP-inl-fetch        11441 wakes/s p50=    64.1us p99=    402.5us
  RingFetch long-poll wake 1c            RVDT                  14220 wakes/s p50=    55.6us p99=    240.2us
  RingFetch long-poll wake 1c            RVRP                   7217 wakes/s p50=    81.4us p99=    429.9us
--- trial 7/12 ---
  RingFetch long-poll wake 1c            RVDT                   5916 wakes/s p50=   183.5us p99=    380.9us
  RingFetch long-poll wake 1c            RVRP                   7088 wakes/s p50=    77.8us p99=   2512.2us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         6722 wakes/s p50=   158.3us p99=    342.1us
--- trial 8/12 ---
  RingFetch long-poll wake 1c            RVRP                   5935 wakes/s p50=   171.1us p99=    440.0us
  RingFetch long-poll wake 1c            RVRP-inl-fetch        13194 wakes/s p50=    64.6us p99=    229.8us
  RingFetch long-poll wake 1c            RVDT                  15491 wakes/s p50=    56.4us p99=    194.4us
--- trial 9/12 ---
  RingFetch long-poll wake 1c            RVRP-inl-fetch        12340 wakes/s p50=    64.2us p99=    303.3us
  RingFetch long-poll wake 1c            RVDT                  12922 wakes/s p50=    57.1us p99=    382.3us
  RingFetch long-poll wake 1c            RVRP                   9565 wakes/s p50=    76.8us p99=    514.5us
--- trial 10/12 ---
  RingFetch long-poll wake 1c            RVDT                  14443 wakes/s p50=    57.7us p99=    248.3us
  RingFetch long-poll wake 1c            RVRP                   7861 wakes/s p50=    82.9us p99=    376.7us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         5414 wakes/s p50=   195.3us p99=    402.4us
--- trial 11/12 ---
  RingFetch long-poll wake 1c            RVRP                   4320 wakes/s p50=   223.5us p99=    351.8us
  RingFetch long-poll wake 1c            RVRP-inl-fetch         5905 wakes/s p50=   181.4us p99=    338.1us
  RingFetch long-poll wake 1c            RVDT                   6561 wakes/s p50=   161.8us p99=    308.8us
--- trial 12/12 ---
  RingFetch long-poll wake 1c            RVRP-inl-fetch        14047 wakes/s p50=    57.9us p99=    184.8us
  RingFetch long-poll wake 1c            RVDT                   9004 wakes/s p50=    63.8us p99=    301.7us
  RingFetch long-poll wake 1c            RVRP                  10423 wakes/s p50=    75.8us p99=    263.9us
--- summary over 12 trials: min-max rate; ratio = variant/RVDT within each trial; ahead = trials where the variant beat RVDT ---
  RingFetch long-poll wake 1c            RVDT                  4980-15491       wakes/s 
  RingFetch long-poll wake 1c            RVRP                  4320-11440       wakes/s ratio 0.38-1.79 (median 0.70) ahead 4/12
  RingFetch long-poll wake 1c            RVRP-inl-fetch        5026-14047       wakes/s ratio 0.33-2.35 (median 0.88) ahead 4/12
```

## Single Raft Group vs Sharded Multi-Raft (1 vs 16 Shards) — roadmap open decision 5

- **Commit:** `7dc3e1b7942cc079278f0fd0f0e9e970b2288213`
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`opt-level = 3`)
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a single shared WSL2 VHDX, not real NVMe. Shared host; 1-minute load average `6.93` at start and `16.11` at end (32 logical CPUs).
- **Command:**
  ```sh
  ulimit -n 16384 && cargo test --release -p rvisor-infra-data --test multiraft_bench bench_multiraft_1_vs_16_shards_durable -- --ignored --nocapture --test-threads=1
  ```
- **What it measures:** 1 three-node Raft group vs 16 independent three-node Raft groups (48 Raft nodes + 48 `DataServer` TCP listeners in-process on `127.0.0.1:0`), every node running `WalDurability::Fdatasync` in a fresh temp directory per cell. Sixteen concurrent client threads each own one object (`shard = client_id % shards`) and issue durable `P=1` writes (`DictPut` with distinct 16 B keys + 64 B values, and `CounterAdd 1`) for 2 s after 200 ms warm-up. Four trials in one invocation, alternating `(1, 16)` on odd trials and `(16, 1)` on even trials.

### Summary (4 trials, min-max; ratio = 16-shard / 1-shard within the same trial)

| workload | shards | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | ratio (16s/1s) min-max (med) | errors |
|---|---:|---:|---:|---:|---:|---:|
| DictPut 16c P=1 durable | 1 | 2196-3772 | 4103-5960 | 6774-20196 | 1.00x | 0 |
| DictPut 16c P=1 durable | 16 | 3839-4315 | 3589-3656 | 5646-10328 | 1.12-1.84 (1.56x) | 0 |
| CounterAdd 16c P=1 durable | 1 | 3160-4791 | 3444-4353 | 5288-16073 | 1.00x | 0 |
| CounterAdd 16c P=1 durable | 16 | 3855-4370 | 3595-3654 | 5554-9186 | 0.91-1.22 (1.14x) | 0 |

### Process footprint (`/proc/self/status` sampled before and after starting each topology)

| workload | shards | VmRSS KiB (min-max) | VmRSS delta KiB | Threads (min-max) | Threads delta |
|---|---:|---:|---:|---:|---:|
| DictPut 16c P=1 durable | 1 | 4924-145648 | +76..+1752 | 27-29 | +25..+27 |
| DictPut 16c P=1 durable | 16 | 22772-136532 | +3760..+7836 | 402-410 | +400..+408 |
| CounterAdd 16c P=1 durable | 1 | 41792-158140 | +64..+132 | 27-29 | +25..+27 |
| CounterAdd 16c P=1 durable | 16 | 57504-158776 | +3756..+5340 | 402-406 | +400..+404 |

### Reading it (not yet settled for multi-host production)

- **`DictPut 16c P=1 durable`:** 16 shards wins in all 4 trials outside the spread (`3839-4315` vs `2196-3772 ops/s`, same-trial ratio `1.12x-1.84x`, median `1.56x`), with lower and tighter latency (`p50 3.59-3.66 ms` vs `4.10-5.96 ms`, `p99 5.65-10.33 ms` vs `6.77-20.20 ms`).
- **`CounterAdd 16c P=1 durable`:** spreads overlap (`3855-4370` vs `3160-4791 ops/s`, same-trial ratio `0.91x-1.22x`, median `1.14x`, 3/4 trials >= 1.10x and trial 4 at 0.91x). Nothing is decided here on this host.
- **Why scaling is sub-linear on this host:** in 1-shard mode, Raft group-commits up to 16 concurrent client proposals into one 3-node `fdatasync` round; in 16-shard mode, each shard has 1 client (`P=1`), issuing up to 16 independent 3-node `fdatasync` rounds concurrently against the **same single WSL2 VHDX**. Zero redirects and zero errors occurred across all 16 cells.
- **Resource cost:** each 3-node Raft group + `DataServer`s adds ~25 threads (`+25..+27` for 1 shard vs `+400..+408` for 16 shards) and ~3.8–7.8 MiB startup RSS for 16 shards (cumulative `VmRSS` grows across sequential cells as the allocator retains freed arenas). Running 16 in-process shards requires raising the default soft `RLIMIT_NOFILE=1024` (e.g., `ulimit -n 16384`).
- **Not verified here:** a rented 3-host NVMe cluster with independent local NVMe devices and real cross-host network RTT is required to make the final Roadmap Open Decision 5 call on single Raft group vs sharded Multi-Raft.

### Raw output (`7dc3e1b7`)

```text
=== rvisor-infra-data: Single Raft group (1) vs Sharded Multi-Raft (16) ===
soft RLIMIT_NOFILE=16384; comparing 1 vs 16 shards (48 Raft nodes + 48 DataServers)
clients=16 trials=4 warmup_ms=200 run_ms=2000
trial=1/4 op=DictPut shards= 1 ops/s=2196 p50_us=5842 p99_us=20196 redirects=0 errors=0 rss_kib=4924 (delta=+1752) threads=27 (delta=+25)
trial=1/4 op=DictPut shards=16 ops/s=4049 p50_us=3589 p99_us=9567 redirects=0 errors=0 rss_kib=22772 (delta=+7836) threads=410 (delta=+408)
trial=1/4 op=DictPut ratio(16s/1s)=1.84x
trial=1/4 op=CounterAdd shards= 1 ops/s=3160 p50_us=4353 p99_us=16073 redirects=0 errors=0 rss_kib=41792 (delta=+132) threads=27 (delta=+25)
trial=1/4 op=CounterAdd shards=16 ops/s=3855 p50_us=3654 p99_us=9186 redirects=0 errors=0 rss_kib=57504 (delta=+5340) threads=404 (delta=+402)
trial=1/4 op=CounterAdd ratio(16s/1s)=1.22x
trial=2/4 op=DictPut shards=16 ops/s=4230 p50_us=3653 p99_us=5999 redirects=0 errors=0 rss_kib=63576 (delta=+4764) threads=404 (delta=+402)
trial=2/4 op=DictPut shards= 1 ops/s=3772 p50_us=4103 p99_us=6774 redirects=0 errors=0 rss_kib=77976 (delta=+120) threads=29 (delta=+27)
trial=2/4 op=DictPut ratio(16s/1s)=1.12x
trial=2/4 op=CounterAdd shards=16 ops/s=4178 p50_us=3644 p99_us=6355 redirects=0 errors=0 rss_kib=94348 (delta=+4536) threads=404 (delta=+402)
trial=2/4 op=CounterAdd shards= 1 ops/s=3781 p50_us=3890 p99_us=9112 redirects=0 errors=0 rss_kib=95340 (delta=+124) threads=29 (delta=+27)
trial=2/4 op=CounterAdd ratio(16s/1s)=1.10x
trial=3/4 op=DictPut shards= 1 ops/s=2705 p50_us=5020 p99_us=15263 redirects=0 errors=0 rss_kib=101140 (delta=+76) threads=27 (delta=+25)
trial=3/4 op=DictPut shards=16 ops/s=3839 p50_us=3656 p99_us=10328 redirects=0 errors=0 rss_kib=115140 (delta=+4224) threads=402 (delta=+400)
trial=3/4 op=DictPut ratio(16s/1s)=1.42x
trial=3/4 op=CounterAdd shards= 1 ops/s=3539 p50_us=3935 p99_us=13318 redirects=0 errors=0 rss_kib=124992 (delta=+100) threads=27 (delta=+25)
trial=3/4 op=CounterAdd shards=16 ops/s=4163 p50_us=3595 p99_us=9128 redirects=0 errors=0 rss_kib=132840 (delta=+3828) threads=402 (delta=+400)
trial=3/4 op=CounterAdd ratio(16s/1s)=1.18x
trial=4/4 op=DictPut shards=16 ops/s=4315 p50_us=3599 p99_us=5646 redirects=0 errors=0 rss_kib=136532 (delta=+3760) threads=402 (delta=+400)
trial=4/4 op=DictPut shards= 1 ops/s=2529 p50_us=5960 p99_us=12650 redirects=0 errors=0 rss_kib=145648 (delta=+80) threads=27 (delta=+25)
trial=4/4 op=DictPut ratio(16s/1s)=1.71x
trial=4/4 op=CounterAdd shards=16 ops/s=4370 p50_us=3599 p99_us=5554 redirects=0 errors=0 rss_kib=158776 (delta=+3756) threads=406 (delta=+404)
trial=4/4 op=CounterAdd shards= 1 ops/s=4791 p50_us=3444 p99_us=5288 redirects=0 errors=0 rss_kib=158140 (delta=+64) threads=27 (delta=+25)
trial=4/4 op=CounterAdd ratio(16s/1s)=0.91x
```

## `RVDT` v1 vs `RVRP` v2: 64–1024 Connection Scaling & Long-Poll Wake Diagnosis (Open Decision 4 + Step 7)

**Decision: stay on `RVDT` v1; keep the direct `AsyncRingWaiter` optimization in `src/rpc.rs`.**
1. **High-fanout scaling (64 / 256 / 1024 connections):** Both `DataServer` (`RVDT`) and `RvrpServer` (`RVRP`) spawn `N + 2` OS threads (`+66`, `+258`, `+1026`), because `RvrpServer` currently runs one `rvrpc-srv-conn` thread + one `mio::Poll` (epoll fd + eventfd waker = 3 server fds/conn vs `RVDT`'s 2 server fds/conn) per accepted connection rather than a shared N-to-M reactor. `RVDT` wins **12 of 12** same-trial pairs across 64, 256, and 1024 connections (median `RVRP / RVDT` 0.91 at 64c, 0.89 at 256c, 0.86 at 1024c; 10–18 µs lower p50). `RVRP` uses ~86 MiB less `VmRSS` at 1024 connections (+159.1–161.1 MiB vs `RVDT` +246.0–249.0 MiB, peak ~204–206 MiB vs ~291–293 MiB) because `RVDT`'s `handle_connection` allocates 256 KiB `BufReader` + 256 KiB `BufWriter` per connection vs `RvrpServer`'s 64 KiB `read_buf` + 64 KiB `OutBuf` + 16 KiB `reply_slab`.
2. **Long-poll `RingFetch` wake diagnosis + `AsyncRingWaiter` fix:** Fine-grained stage timestamps located both parts of the PR #512 gap:
   - **Worker-hop cost (~38 µs in `parked-sync`):** Previously (`RVRP-wk-fetch`), `RingFetch` always parked on a per-connection `ConnWorker` thread, paying `RingObject::cv` -> worker wake (32.4 µs) **plus** `UnaryResponder::finish` / `eventfd` `waker.wake()` (19.4 µs) -> `epoll_wait` -> `drive_write` (65.8 µs). In the back-to-back `racing` benchmark shape, only 82/1500 fetches even parked in `RingObject::cv` because the event-loop-to-worker handoff lost the race to `RingAppend`, yet every call still paid the worker-to-event-loop wake.
   - **Fix inside `rvisor-infra-data` (`AsyncRingWaiter` + `AsyncGate`):** `DataRpcHandler` now checks `RingObject::try_fetch_or_register_waiter` inline (returning `Ready` immediately when data is present) and otherwise registers an `AsyncRingWaiter` directly on `RingObject` without spawning a `ConnWorker`. `RingObject::append_batch` encodes ready inline entries and completes the `UnaryResponder` directly on the producer thread (`notify->woke` drops from 32.4 µs to 0.1 µs). Across 12 same-trial pairs (2 × 6 trials), `RVRP` beats `RVRP-wk-fetch` **12/12** (median ratio vs `RVDT` rises from **0.86 / 0.83** to **0.96 / 0.95**), matching blocking `RVRP-inl-fetch` (**0.97 / 0.94**) while staying non-blocking, cancellable (`CancelStream` and `FRAME_CANCEL`), and preserving per-connection arrival order (`AsyncGate`).
   - **Irreducible remaining `RvrpServer` cost (~4–5%, ~5–10 µs):** `RVRP` still trails `RVDT` in 10 of 12 same-trial pairs (median 0.95–0.96). Stage timestamps attribute this to `rvisor-rpc::RvrpServer`: +4.1–4.3 µs on inbound `send -> app_in` (`epoll_wait` + `drive_read_bounded` issuing `read` + extra `read(WouldBlock)` vs `RVDT`'s single blocking `read()`) and +1–5 µs on outbound wake+write (`eventfd` `waker.wake()` + `epoll_wait` + `shared.inner` mutex locks + `reply_slab`/`OutBuf` copy vs `RVDT`'s `Condvar` wake + direct `write()`).

- **Commands:**
  ```sh
  ulimit -n 16384
  RVRP_BENCH_TRIALS=4 cargo test --release -p rvisor-infra-data --test rvrp_bench rvdt_vs_rvrp_fanout_scaling -- --ignored --nocapture --test-threads=1
  cargo test --release -p rvisor-infra-data --test rvrp_bench rvdt_vs_rvrp_longpoll_stages -- --ignored --nocapture --test-threads=1
  RVRP_BENCH_CASE=RingFetch RVRP_BENCH_TRIALS=6 cargo test --release -p rvisor-infra-data --test rvrp_bench rvdt_vs_rvrp_same_run -- --ignored --nocapture --test-threads=1
  ```
  (The third command was run twice back to back, runs A and B.)
- **Commit:** `641d4cdcd26e0cd2d242e638e3878c7410236602` (branch `data-rvrp-fanout`, clean tree; printed in each log).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. Shared host: 1-minute load average 12.40 (start), 10.71 (mid), 9.67 (end) on 32 logical CPUs.
- **Not verified here:** bare-metal Linux, arm64, TLS, Unix sockets, or >1024 connections. In-process `VmRSS` deltas reflect glibc arena retention across trials in the same process (first trial delta is higher than later trials; both before->peak and delta are reported).

### Summary: High-Fanout Connection Scaling (4 trials per tier, alternating `RVDT`/`RVRP` order)

| Connections | `RVDT` ops/s (p50 µs) | `RVRP` ops/s (p50 µs) | `RVRP / RVDT` (ahead) | `RVDT` RSS delta / peak | `RVRP` RSS delta / peak | Threads delta (`RVDT` / `RVRP`) |
|---:|---|---|---|---:|---:|---:|
| 64 | 132,224–134,243 (115.4–116.3) | 115,006–122,978 (126.3–128.9) | 0.86–0.93, med 0.91 (0/4) | +8.4–18.8 / 22.0–25.9 MiB | +8.4–9.8 / 23.0–25.6 MiB | +66 / +66 |
| 256 | 132,012–141,897 (111.8–117.4) | 115,363–123,234 (124.8–131.6) | 0.82–0.92, med 0.89 (0/4) | +33.8–59.4 / 76.6–79.4 MiB | +33.8–38.7 / 78.1–79.3 MiB | +258 / +258 |
| 1024 | 124,778–143,742 (112.0–120.0) | 106,778–116,251 (131.2–135.1) | 0.81–0.87, med 0.86 (0/4) | +246.0–249.0 / 290.3–293.2 MiB | +159.1–161.1 / 204.0–206.1 MiB | +1026 / +1026 |

### Summary: Long-Poll `RingFetch` Stage Breakdown (`parked-sync`, 1500/1500 parked, p50 / p99 µs)

| Variant | `send->app_in` | `app_in->notify` | `notify->woke` | `woke->enc` | `enc->disp` | `disp->recv` | Total (`send->cons_recv`) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `RVDT` | 47.2 / 91.9 | 0.3 / 4.7 | 32.3 / 67.1 | 1.2 / 2.6 | 31.9 / 52.8 | 16.3 / 47.2 | **131.6 / 217.9** |
| `RVRP` (direct `AsyncRingWaiter`) | 51.5 / 93.4 | 0.3 / 0.4 | **0.1 / 0.4** | 0.3 / 0.6 | 18.9 / 39.4 | 63.4 / 102.4 | **137.1 / 208.8** |
| `RVRP-wk-fetch` (before: `ConnWorker`) | 52.8 / 89.9 | 0.2 / 0.4 | 32.4 / 60.0 | 1.4 / 2.7 | 19.4 / 38.0 | 65.8 / 118.9 | **174.9 / 264.5** |
| `RVRP-inl-fetch` (blocking event loop) | 51.3 / 82.4 | 0.3 / 4.7 | 32.2 / 57.4 | 1.3 / 2.7 | 0.1 / 0.5 | 48.9 / 77.9 | **136.2 / 191.4** |

### Summary: Long-Poll `RingFetch` Same-Run Before vs After (2 × 6 trials = 12 trials)

| Variant | Run A wakes/s (`ratio` vs `RVDT`, ahead) | Run B wakes/s (`ratio` vs `RVDT`, ahead) | Combined ahead vs `RVDT` | `RVRP` ahead vs `RVRP-wk-fetch` |
|---|---|---|---|---|
| `RVDT` | 6,010–6,900 | 5,464–7,734 | — | — |
| `RVRP` (direct `AsyncRingWaiter`) | 6,030–6,304 (0.89–1.00, med **0.96**, 1/6) | 5,758–6,104 (0.74–1.08, med **0.95**, 1/6) | 2/12 | **12/12** |
| `RVRP-wk-fetch` (before) | 5,166–5,793 (0.77–0.89, med 0.86, 0/6) | 4,955–5,470 (0.70–0.97, med 0.83, 0/6) | 0/12 | — |
| `RVRP-inl-fetch` (blocking) | 5,817–6,558 (0.88–1.01, med 0.97, 1/6) | 5,395–6,250 (0.81–1.00, med 0.94, 0/6) | 1/12 | — |

### Raw output (`641d4cdc`)

```text
=== rvisor-infra-data: Open Decision 4 — High-Fanout Connection Scaling (RVDT vs RVRP) ===
commit: 641d4cdcd26e0cd2d242e638e3878c7410236602
RLIMIT_NOFILE (soft): 16384, trials: 4
=== tier: 64 concurrent connections (16 active workers round-robin DictGet 64B) ===
  trial 1/4   64c RVDT      134243 ops/s  p50=  115.4us p99=   204.1us  rss=  3.2-> 22.0MiB (delta +18.8MiB)  threads=+66
  trial 1/4   64c RVRP      121121 ops/s  p50=  126.5us p99=   229.7us  rss= 13.2-> 23.0MiB (delta  +9.8MiB)  threads=+66
  trial 2/4   64c RVRP      122978 ops/s  p50=  126.3us p99=   208.6us  rss= 14.8-> 23.2MiB (delta  +8.4MiB)  threads=+66
  trial 2/4   64c RVDT      132224 ops/s  p50=  116.1us p99=   230.7us  rss= 15.1-> 24.7MiB (delta  +9.6MiB)  threads=+66
  trial 3/4   64c RVDT      134144 ops/s  p50=  115.8us p99=   235.5us  rss= 15.3-> 24.6MiB (delta  +9.3MiB)  threads=+66
  trial 3/4   64c RVRP      115006 ops/s  p50=  128.9us p99=   291.0us  rss= 15.9-> 25.3MiB (delta  +9.4MiB)  threads=+66
  trial 4/4   64c RVRP      120277 ops/s  p50=  127.3us p99=   229.4us  rss= 17.2-> 25.6MiB (delta  +8.4MiB)  threads=+66
  trial 4/4   64c RVDT      132370 ops/s  p50=  116.3us p99=   199.9us  rss= 17.5-> 25.9MiB (delta  +8.4MiB)  threads=+66
  summary 64c RVDT: 132224-134243 ops/s  p50=115.4-116.3us  rss_delta=8.4-18.8MiB  threads=+66
  summary 64c RVRP: 115006-122978 ops/s  p50=126.3-128.9us  rss_delta=8.4-9.8MiB  threads=+66  ratio 0.86-0.93 (med 0.91) ahead 0/4
=== tier: 256 concurrent connections (16 active workers round-robin DictGet 64B) ===
  trial 1/4  256c RVDT      141897 ops/s  p50=  111.8us p99=   276.6us  rss= 17.2-> 76.6MiB (delta +59.4MiB)  threads=+258
  trial 1/4  256c RVRP      123234 ops/s  p50=  124.8us p99=   215.3us  rss= 39.4-> 78.1MiB (delta +38.7MiB)  threads=+258
  trial 2/4  256c RVRP      115363 ops/s  p50=  131.6us p99=   256.8us  rss= 44.4-> 78.4MiB (delta +34.0MiB)  threads=+258
  trial 2/4  256c RVDT      141238 ops/s  p50=  113.3us p99=   271.7us  rss= 44.7-> 78.8MiB (delta +34.1MiB)  threads=+258
  trial 3/4  256c RVDT      132012 ops/s  p50=  117.4us p99=   207.4us  rss= 40.6-> 77.4MiB (delta +36.9MiB)  threads=+258
  trial 3/4  256c RVRP      121750 ops/s  p50=  125.8us p99=   225.8us  rss= 40.6-> 79.2MiB (delta +38.6MiB)  threads=+258
  trial 4/4  256c RVRP      121875 ops/s  p50=  126.5us p99=   223.0us  rss= 45.5-> 79.3MiB (delta +33.8MiB)  threads=+258
  trial 4/4  256c RVDT      134775 ops/s  p50=  115.1us p99=   204.0us  rss= 45.5-> 79.4MiB (delta +33.8MiB)  threads=+258
  summary 256c RVDT: 132012-141897 ops/s  p50=111.8-117.4us  rss_delta=33.8-59.4MiB  threads=+258
  summary 256c RVRP: 115363-123234 ops/s  p50=124.8-131.6us  rss_delta=33.8-38.7MiB  threads=+258  ratio 0.82-0.92 (med 0.89) ahead 0/4
=== tier: 1024 concurrent connections (16 active workers round-robin DictGet 64B) ===
  trial 1/4 1024c RVDT      124778 ops/s  p50=  120.0us p99=   245.2us  rss= 41.3->290.3MiB (delta +249.0MiB)  threads=+1026
  trial 1/4 1024c RVRP      106778 ops/s  p50=  135.1us p99=   312.1us  rss= 42.9->204.0MiB (delta +161.1MiB)  threads=+1026
  trial 2/4 1024c RVRP      114930 ops/s  p50=  131.3us p99=   259.0us  rss= 45.9->205.0MiB (delta +159.1MiB)  threads=+1026
  trial 2/4 1024c RVDT      131895 ops/s  p50=  116.7us p99=   203.1us  rss= 46.8->292.8MiB (delta +246.0MiB)  threads=+1026
  trial 3/4 1024c RVDT      143742 ops/s  p50=  112.0us p99=   285.7us  rss= 44.4->291.4MiB (delta +247.0MiB)  threads=+1026
  trial 3/4 1024c RVRP      116251 ops/s  p50=  131.2us p99=   258.0us  rss= 44.9->206.0MiB (delta +161.1MiB)  threads=+1026
  trial 4/4 1024c RVRP      115545 ops/s  p50=  131.8us p99=   231.9us  rss= 46.5->206.1MiB (delta +159.6MiB)  threads=+1026
  trial 4/4 1024c RVDT      135232 ops/s  p50=  117.2us p99=   231.6us  rss= 46.9->293.2MiB (delta +246.4MiB)  threads=+1026
  summary 1024c RVDT: 124778-143742 ops/s  p50=112.0-120.0us  rss_delta=246.0-249.0MiB  threads=+1026
  summary 1024c RVRP: 106778-116251 ops/s  p50=131.2-135.1us  rss_delta=159.1-161.1MiB  threads=+1026  ratio 0.81-0.87 (med 0.86) ahead 0/4

=== rvisor-infra-data: Step 7 — Long-Poll RingFetch Wake Stage Breakdown ===
commit: 641d4cdcd26e0cd2d242e638e3878c7410236602
--- mode: parked-sync (1500 cycles) ---
  [parked-sync] RVDT           parked=1500/1500  total p50= 131.6us p99=  217.9us
      send->app_in= 47.2/  91.9  app_in->notify= 0.3/  4.7  notify->woke= 32.3/  67.1  woke->enc= 1.2/  2.6  enc->disp= 31.9/  52.8  disp->recv= 16.3/  47.2  (notify->prod_recv= 65.1/ 117.8) [p50/p99 us]
  [parked-sync] RVRP           parked=1500/1500  total p50= 137.1us p99=  208.8us
      send->app_in= 51.5/  93.4  app_in->notify= 0.3/  0.4  notify->woke=  0.1/   0.4  woke->enc= 0.3/  0.6  enc->disp= 18.9/  39.4  disp->recv= 63.4/ 102.4  (notify->prod_recv= 68.1/ 111.1) [p50/p99 us]
  [parked-sync] RVRP-wk-fetch  parked=1500/1500  total p50= 174.9us p99=  264.5us
      send->app_in= 52.8/  89.9  app_in->notify= 0.2/  0.4  notify->woke= 32.4/  60.0  woke->enc= 1.4/  2.7  enc->disp= 19.4/  38.0  disp->recv= 65.8/ 118.9  (notify->prod_recv= 66.3/ 105.0) [p50/p99 us]
  [parked-sync] RVRP-inl-fetch parked=1500/1500  total p50= 136.2us p99=  191.4us
      send->app_in= 51.3/  82.4  app_in->notify= 0.3/  4.7  notify->woke= 32.2/  57.4  woke->enc= 1.3/  2.7  enc->disp=  0.1/   0.5  disp->recv= 48.9/  77.9  (notify->prod_recv= 65.6/ 101.0) [p50/p99 us]
--- mode: racing (1500 cycles) ---
  [racing     ] RVDT           parked=1397/1500  total p50= 129.1us p99=  190.1us
      send->app_in= 49.3/  77.5  app_in->notify= 0.2/  2.2  notify->woke= 31.5/  59.8  woke->enc= 1.2/  2.4  enc->disp= 31.4/  58.7  disp->recv= 14.3/  41.0  (notify->prod_recv= 63.1/ 106.0) [p50/p99 us]
  [racing     ] RVRP           parked=1422/1500  total p50= 143.7us p99=  208.7us
      send->app_in= 58.0/  90.4  app_in->notify= 0.3/  1.0  notify->woke=  0.1/   0.3  woke->enc= 0.5/  0.9  enc->disp= 20.3/  38.6  disp->recv= 63.3/ 102.7  (notify->prod_recv= 71.2/ 114.7) [p50/p99 us]
  [racing     ] RVRP-wk-fetch  parked=  82/1500  total p50= 167.8us p99=  289.5us
      send->app_in= 59.0/ 101.6  app_in->notify= 0.3/  0.6  notify->woke= 35.0/  98.1  woke->enc= 1.4/  2.6  enc->disp= 20.7/  37.3  disp->recv= 65.9/ 122.0  (notify->prod_recv= 51.1/  93.0) [p50/p99 us]
  [racing     ] RVRP-inl-fetch parked=1421/1500  total p50= 145.7us p99=  214.0us
      send->app_in= 58.4/  99.1  app_in->notify= 0.2/  4.6  notify->woke= 34.2/  62.9  woke->enc= 1.4/  2.4  enc->disp=  0.1/   0.5  disp->recv= 51.5/  89.0  (notify->prod_recv= 68.6/ 110.1) [p50/p99 us]

=== Run A: RingFetch long-poll wake 1c (6 trials) ===
commit: 641d4cdcd26e0cd2d242e638e3878c7410236602
  RingFetch long-poll wake 1c            RVDT                  6010-6900        wakes/s
  RingFetch long-poll wake 1c            RVRP                  6030-6304        wakes/s ratio 0.89-1.00 (median 0.96) ahead 1/6
  RingFetch long-poll wake 1c            RVRP-wk-fetch         5166-5793        wakes/s ratio 0.77-0.89 (median 0.86) ahead 0/6
  RingFetch long-poll wake 1c            RVRP-inl-fetch        5817-6558        wakes/s ratio 0.88-1.01 (median 0.97) ahead 1/6

=== Run B: RingFetch long-poll wake 1c (6 trials, back to back) ===
commit: 641d4cdcd26e0cd2d242e638e3878c7410236602
  RingFetch long-poll wake 1c            RVDT                  5464-7734        wakes/s
  RingFetch long-poll wake 1c            RVRP                  5758-6104        wakes/s ratio 0.74-1.08 (median 0.95) ahead 1/6
  RingFetch long-poll wake 1c            RVRP-wk-fetch         4955-5470        wakes/s ratio 0.70-0.97 (median 0.83) ahead 0/6
  RingFetch long-poll wake 1c            RVRP-inl-fetch        5395-6250        wakes/s ratio 0.81-1.00 (median 0.94) ahead 0/6
```
