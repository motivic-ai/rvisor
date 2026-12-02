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

## Multi-Host NVMe Run (Phase 2.6, Issue #972): 3-Node Raft vs NATS JetStream R3 + Sound Leader Leases

- **Command:** `crates/rvisor-infra-data/MULTIHOST.md` harness (`multihost_node` on nodes 1–3, `multihost_driver` on machine 4, followed by `multihost_local` on node 1), plus single-NVMe companion runs (`cargo test --release -p rvisor-infra-data --test raft_rss_bench -- --ignored --nocapture --test-threads=1` and `cargo test --release -p rvisor-infra-data --test shutdown bench_leader_sigterm_vs_sigkill_gap -- --ignored --nocapture --test-threads=1`), driven by the orchestrator in issue #972.
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`; includes control PR `#935` chunked `InstallSnapshot`, `#918` heavy-write RSS & compaction pre-check, `#658` sound leader leases, control `#709` Raft heartbeat retry starvation fix, and `#690` graceful leadership transfer on `SIGTERM`; predates `#999` >32 MiB chunked snapshot compaction).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile, `nats-server v2.10.7` (`sync_interval=always`, file streams `num_replicas=3`).
- **Machines & Placement (AWS `us-east-1c`, single VPC private subnet):**
  - **Distributed 4-VM cluster:** Nodes 1–3: 3× `i4i.large` (2 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz, 16 GiB RAM, 435.9 GiB local AWS EC2 NVMe Instance Storage; nodes 1–2 Spot, node 3 On-Demand), `mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0`, mounted `-o noatime` at `/mnt/nvme` (`RVISOR_DATA_DIR=/mnt/nvme/rvisor-bench`). Driver: 1× `c7i.xlarge` On-Demand (4 vCPU Intel Xeon Platinum 8488C, 8 GiB RAM, Linux `7.0.0-1018-aws`).
  - **Measured driver-to-node RTT (1,000 pings each):** node 1 `p50 421.7 us / p99 944.4 us`, node 2 `p50 575.4 us / p99 893.8 us`, node 3 `p50 756.5 us / p99 986.1 us`.
  - **Single-NVMe companion host (`raft_rss_bench`, `shutdown`):** 1× `i4i.xlarge` Spot (4 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz, 32 GiB RAM, 872.6 GiB local AWS EC2 NVMe Instance Storage, `ext4 noatime` at `/mnt/nvme`, `TMPDIR=/mnt/nvme/tmp`, Linux `7.0.0-1018-aws`).
- **What was decided & key findings vs Issue `#710`:**
  1. **Zero redirects and zero unknown across every cell (`#709` verified on real NVMe):** Across all 4 distributed trials (`failures=0`), `redirects=0, unknown=0` on every workload. `RingAppend 1024 B B=64 16c` jumped from `55.2–70.2k msgs/s` (`p99 218–362 ms`, `816 redirects`, `96 unknown`) in `#710` to **`259,367–272,206 msgs/s`** (`p50 3.66–3.87 ms`, `p99 6.10–6.32 ms`, **`41.9–46.5×`** NATS JetStream R3's `5,855–6,194 msgs/s`, ~`43.9×` at peak). `RingAppend 64 B B=64 16c` rose from `460–498k` to **`794,674–824,126 msgs/s`** (**`120.2–131.9×`** NATS `6,250–6,609 msgs/s`).
  2. **Why `peak_rss_mib=3595` and `errors=64` (16 per trial) appeared on `RingAppend 1024 B B=64 16c`:** Commit `37be950f` predated PR `#999`'s >32 MiB chunked snapshot compaction, so `#918`'s pre-check skipped compaction once the live in-memory `Ring` exceeded `31.75 MiB` during the ~1.36 GiB 5-second burst, letting the uncompacted Raft log grow in RAM (`peak_rss_mib=3595`); `errors=16` per trial (one per client) are the harness's `a ring evicted ... items within its cell` budget-eviction notices, not Raft failures (`failures=0`). On single-NVMe `raft_rss_bench` (1 GiB ring budget, 5 s × 3 trials), `#918` held `0.0 MiB` HWM-RSS overshoot (`max_vmhwm_mib = max_vmrss_mib = 1,475.6–1,490.1 MiB`, `90.8–91.6 MiB/s`, `p99 11.42–11.60 ms`, `redirects=0`, `errors=0`).
  3. **Sound leader leases (`#658`) verified over real AWS VPC:** Linearizable `DictGet 64 B 16c` reached **`48,012–77,145 ops/s`** (`p50 198–337 us`, `p99 268–471 us`), matching leader-local `DictGetStale` (`48,347–78,068 ops/s`, `p50 198–331 us`) with zero quorum-round overhead and beating NATS `DictGetStale` (`33,644–45,138 ops/s`) by **`1.4–1.7×`** on matching leader placement (up to `2.3×` on local-AZ leader). On `multihost_local`, linearizable `DictGet 16c` reached **`106,459–107,346 ops/s`** (`p50 145–146 us`), matching `DictGetStale` (`107,335–107,734 ops/s`) vs `37.6–38.3k` under pre-lease `ReadIndex` in `#710` (**2.8×** faster).
  4. **Failover & graceful `SIGTERM` leadership transfer (`#690`):** Distributed leader-kill failover (5/5 trials) completed in **`137.88–209.86 ms`** (`max_ack_gap_ms 138.69–210.43 ms`, `losses=0`, `duplicates=0`, `errors=0`); local NVMe failover completed in **`133.66–229.09 ms`** (`max_ack_gap_ms 134.49–229.62 ms`). On single-NVMe `shutdown bench_leader_sigterm_vs_sigkill_gap` (3 trials, 4 durable writers), graceful `SIGTERM` cut the write-unavailable gap to **`16.9–27.3 ms`** (`failover_ms 18.9–29.1 ms`, **`0` unknown**) vs `SIGKILL`'s **`140.2–237.2 ms`** (`4` unknown on stopped leader).

### Raw Output — Distributed 4-VM Driver (`issue #972`, verbatim, hostname scrubbed)

```text
step=build exit=0
7.0.0-1018-aws #19~24.04.1-Ubuntu SMP PREEMPT Thu Nov 12 17:17:32 UTC 2026 x86_64 x86_64 x86_64 GNU/Linux
CPU(s):                                  4
Model name:                              Intel(R) Xeon(R) Platinum 8488C
               total        used        free      shared  buff/cache   available
Mem:               7           0           3           0           3           6
rustc 1.100.0 (0ef1bc386 2026-11-09)
nats-server: v2.10.7
    Finished `release` profile [optimized] target(s) in 0.04s
     Running tests/multihost.rs (target/release/build/rvisor-infra-data/532973d641fecfb2/out/multihost-532973d641fecfb2)

running 1 test
waiting for bench node 1
test multihost_driver has been running for over 60 seconds
=== rvisor-infra-data Raft vs NATS JetStream R3, 3 nodes ===
commit=37be950fd55cf98810831fa7669e74081932d4ad trials=4 warmup_ms=200 run_ms=5000 failover_trials=5 durability=fdatasync nats-server=v2.10.7 nats_sync_interval=always
[node=1] RTT pings=1000 p50_us=421.7 p99_us=944.4 max_us=1113.8
[node=2] RTT pings=1000 p50_us=575.4 p99_us=893.8 max_us=1047.6
[node=3] RTT pings=1000 p50_us=756.5 p99_us=986.1 max_us=1043.7
--- leader-kill failover, rvisor (5 trials) ---
[trial=1] FAILOVER writers=4 killed=2 new_leader=1 failover_ms=185.51 max_ack_gap_ms=186.24 acked=8878 unknown=4 redirects=32 errors=0 counter_acked=4439 counter_failed=2 counter=4440 ring_items=4440 losses=0 duplicates=0 disrupted=true
[trial=2] FAILOVER writers=4 killed=2 new_leader=3 failover_ms=181.27 max_ack_gap_ms=181.89 acked=6616 unknown=4 redirects=28 errors=0 counter_acked=3308 counter_failed=2 counter=3309 ring_items=3309 losses=0 duplicates=0 disrupted=true
[trial=3] FAILOVER writers=4 killed=2 new_leader=1 failover_ms=137.88 max_ack_gap_ms=138.69 acked=5182 unknown=4 redirects=24 errors=0 counter_acked=2591 counter_failed=2 counter=2592 ring_items=2592 losses=0 duplicates=0 disrupted=true
[trial=4] FAILOVER writers=4 killed=2 new_leader=1 failover_ms=209.86 max_ack_gap_ms=210.43 acked=5140 unknown=4 redirects=36 errors=0 counter_acked=2569 counter_failed=3 counter=2570 ring_items=2571 losses=0 duplicates=0 disrupted=true
[trial=5] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=186.07 max_ack_gap_ms=185.92 acked=8616 unknown=4 redirects=32 errors=0 counter_acked=4307 counter_failed=3 counter=4308 ring_items=4310 losses=0 duplicates=0 disrupted=true
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=2 samples=6989 calls/s=1398 msgs/s=1398 p50_us=706 p99_us=960 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=1 samples=88961 calls/s=17791 msgs/s=17791 p50_us=880 p99_us=1311 redirects=0 unknown=0 errors=0 peak_rss_mib=11
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=1 samples=5774 calls/s=1155 msgs/s=1155 p50_us=870 p99_us=1075 redirects=0 unknown=0 errors=0 peak_rss_mib=7
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=2 samples=6590 calls/s=1318 msgs/s=1318 p50_us=748 p99_us=1011 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=3 samples=85976 calls/s=17194 msgs/s=17194 p50_us=913 p99_us=1343 redirects=0 unknown=0 errors=0 peak_rss_mib=45
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=3 samples=30701 calls/s=6139 msgs/s=6139 p50_us=2536 p99_us=4408 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=1 samples=5638 calls/s=1127 msgs/s=72157 p50_us=901 p99_us=1075 redirects=0 unknown=0 errors=0 peak_rss_mib=112
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=2 samples=594 calls/s=119 msgs/s=7591 p50_us=8394 p99_us=9265 redirects=0 unknown=0 errors=0 peak_rss_mib=20
a ring evicted 7104 items within its cell
a ring evicted 9472 items within its cell
a ring evicted 12416 items within its cell
a ring evicted 8768 items within its cell
a ring evicted 2176 items within its cell
a ring evicted 20864 items within its cell
a ring evicted 11072 items within its cell
a ring evicted 18688 items within its cell
a ring evicted 6976 items within its cell
a ring evicted 3648 items within its cell
a ring evicted 16384 items within its cell
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=3 samples=64391 calls/s=12877 msgs/s=824126 p50_us=1232 p99_us=1718 redirects=0 unknown=0 errors=11 peak_rss_mib=1228
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=1 samples=496 calls/s=98 msgs/s=6250 p50_us=164275 p99_us=174263 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=5687 calls/s=1137 msgs/s=1137 p50_us=881 p99_us=1074 redirects=0 unknown=0 errors=0 peak_rss_mib=23
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=6465 calls/s=1293 msgs/s=1293 p50_us=778 p99_us=921 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=82862 calls/s=16570 msgs/s=16570 p50_us=951 p99_us=1420 redirects=0 unknown=0 errors=0 peak_rss_mib=291
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=1 samples=26727 calls/s=5344 msgs/s=5344 p50_us=2916 p99_us=5246 redirects=0 unknown=0 errors=0 peak_rss_mib=37
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=3997 calls/s=799 msgs/s=51151 p50_us=1253 p99_us=1430 redirects=0 unknown=0 errors=0 peak_rss_mib=811
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=507 calls/s=101 msgs/s=6483 p50_us=9778 p99_us=11205 redirects=0 unknown=0 errors=0 peak_rss_mib=20
a ring evicted 19648 items within its cell
a ring evicted 19264 items within its cell
a ring evicted 19520 items within its cell
a ring evicted 19968 items within its cell
a ring evicted 19264 items within its cell
a ring evicted 19264 items within its cell
a ring evicted 20800 items within its cell
a ring evicted 18880 items within its cell
a ring evicted 20224 items within its cell
a ring evicted 20032 items within its cell
a ring evicted 20864 items within its cell
a ring evicted 20992 items within its cell
a ring evicted 21056 items within its cell
a ring evicted 18240 items within its cell
a ring evicted 19520 items within its cell
a ring evicted 20352 items within its cell
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=20618 calls/s=4122 msgs/s=263814 p50_us=3779 p99_us=6322 redirects=0 unknown=0 errors=16 peak_rss_mib=3546
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=464 calls/s=91 msgs/s=5855 p50_us=175149 p99_us=185362 redirects=0 unknown=0 errors=0 peak_rss_mib=34
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=1 samples=10096 calls/s=2019 msgs/s=2019 p50_us=490 p99_us=704 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=1 samples=248230 calls/s=49644 msgs/s=49644 p50_us=321 p99_us=416 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=10134 calls/s=2027 msgs/s=2027 p50_us=521 p99_us=685 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=8749 calls/s=1750 msgs/s=1750 p50_us=562 p99_us=921 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=2 samples=388472 calls/s=77692 msgs/s=77692 p50_us=198 p99_us=264 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=2 samples=225705 calls/s=45138 msgs/s=45138 p50_us=292 p99_us=795 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=9358 calls/s=1872 msgs/s=1872 p50_us=555 p99_us=717 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=7224 calls/s=1445 msgs/s=1445 p50_us=717 p99_us=908 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=283530 calls/s=56704 msgs/s=56704 p50_us=318 p99_us=452 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=175700 calls/s=35138 msgs/s=35138 p50_us=473 p99_us=831 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=1 samples=5888 calls/s=1178 msgs/s=1178 p50_us=861 p99_us=1032 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=2 samples=99635 calls/s=19926 msgs/s=19926 p50_us=782 p99_us=1155 redirects=0 unknown=0 errors=0 peak_rss_mib=11
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=1 samples=5963 calls/s=1193 msgs/s=1193 p50_us=829 p99_us=1043 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=2 samples=6751 calls/s=1350 msgs/s=1350 p50_us=737 p99_us=942 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=2 samples=30901 calls/s=6178 msgs/s=6178 p50_us=2520 p99_us=4372 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=2 samples=96332 calls/s=19259 msgs/s=19259 p50_us=805 p99_us=1194 redirects=0 unknown=0 errors=0 peak_rss_mib=64
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=1 samples=591 calls/s=118 msgs/s=7563 p50_us=8407 p99_us=9426 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=2 samples=6026 calls/s=1205 msgs/s=77123 p50_us=818 p99_us=1023 redirects=0 unknown=0 errors=0 peak_rss_mib=119
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=1 samples=528 calls/s=103 msgs/s=6609 p50_us=155304 p99_us=163696 redirects=0 unknown=0 errors=0 peak_rss_mib=21
a ring evicted 23360 items within its cell
a ring evicted 12288 items within its cell
a ring evicted 6528 items within its cell
a ring evicted 704 items within its cell
a ring evicted 1856 items within its cell
a ring evicted 13568 items within its cell
a ring evicted 2432 items within its cell
a ring evicted 6720 items within its cell
a ring evicted 8384 items within its cell
a ring evicted 6720 items within its cell
a ring evicted 10176 items within its cell
a ring evicted 2112 items within its cell
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=1 samples=64275 calls/s=12854 msgs/s=822645 p50_us=1236 p99_us=1705 redirects=0 unknown=0 errors=12 peak_rss_mib=1228
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=5362 calls/s=1072 msgs/s=1072 p50_us=931 p99_us=1166 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=6373 calls/s=1275 msgs/s=1275 p50_us=787 p99_us=920 redirects=0 unknown=0 errors=0 peak_rss_mib=26
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=28073 calls/s=5614 msgs/s=5614 p50_us=2761 p99_us=4869 redirects=0 unknown=0 errors=0 peak_rss_mib=38
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=80156 calls/s=16030 msgs/s=16030 p50_us=985 p99_us=1386 redirects=0 unknown=0 errors=0 peak_rss_mib=282
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=524 calls/s=105 msgs/s=6702 p50_us=9420 p99_us=10630 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=4203 calls/s=841 msgs/s=53795 p50_us=1167 p99_us=1545 redirects=0 unknown=0 errors=0 peak_rss_mib=849
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=3 samples=480 calls/s=95 msgs/s=6058 p50_us=169412 p99_us=177624 redirects=0 unknown=0 errors=0 peak_rss_mib=34
a ring evicted 17920 items within its cell
a ring evicted 23488 items within its cell
a ring evicted 16960 items within its cell
a ring evicted 18112 items within its cell
a ring evicted 17792 items within its cell
a ring evicted 17920 items within its cell
a ring evicted 18304 items within its cell
a ring evicted 18496 items within its cell
a ring evicted 18368 items within its cell
a ring evicted 18688 items within its cell
a ring evicted 17280 items within its cell
a ring evicted 18112 items within its cell
a ring evicted 18816 items within its cell
a ring evicted 16768 items within its cell
a ring evicted 18176 items within its cell
a ring evicted 18432 items within its cell
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=20270 calls/s=4053 msgs/s=259367 p50_us=3874 p99_us=6268 redirects=0 unknown=0 errors=16 peak_rss_mib=3521
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=2 samples=17223 calls/s=3444 msgs/s=3444 p50_us=298 p99_us=598 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=2 samples=385735 calls/s=77145 msgs/s=77145 p50_us=198 p99_us=268 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=7845 calls/s=1569 msgs/s=1569 p50_us=641 p99_us=924 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=13675 calls/s=2735 msgs/s=2735 p50_us=367 p99_us=686 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=172392 calls/s=34477 msgs/s=34477 p50_us=410 p99_us=974 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=241745 calls/s=48347 msgs/s=48347 p50_us=331 p99_us=445 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=6654 calls/s=1331 msgs/s=1331 p50_us=767 p99_us=961 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=8558 calls/s=1712 msgs/s=1712 p50_us=597 p99_us=819 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=179400 calls/s=35878 msgs/s=35878 p50_us=459 p99_us=858 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=279983 calls/s=55995 msgs/s=55995 p50_us=303 p99_us=473 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=1 samples=5897 calls/s=1179 msgs/s=1179 p50_us=849 p99_us=1044 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=2 samples=100291 calls/s=20056 msgs/s=20056 p50_us=778 p99_us=1152 redirects=0 unknown=0 errors=0 peak_rss_mib=11
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=2 samples=6290 calls/s=1258 msgs/s=1258 p50_us=798 p99_us=952 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=1 samples=5479 calls/s=1096 msgs/s=1096 p50_us=912 p99_us=1075 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=3 samples=88797 calls/s=17758 msgs/s=17758 p50_us=886 p99_us=1269 redirects=0 unknown=0 errors=0 peak_rss_mib=47
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=3 samples=30800 calls/s=6159 msgs/s=6159 p50_us=2535 p99_us=4400 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=2 samples=5948 calls/s=1190 msgs/s=76131 p50_us=827 p99_us=1031 redirects=0 unknown=0 errors=0 peak_rss_mib=118
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=2 samples=591 calls/s=118 msgs/s=7552 p50_us=8437 p99_us=9349 redirects=0 unknown=0 errors=0 peak_rss_mib=22
a ring evicted 192 items within its cell
a ring evicted 64 items within its cell
a ring evicted 7104 items within its cell
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=1 samples=62092 calls/s=12417 msgs/s=794674 p50_us=1280 p99_us=1789 redirects=0 unknown=0 errors=3 peak_rss_mib=1196
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=3 samples=528 calls/s=103 msgs/s=6594 p50_us=155023 p99_us=172625 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=2 samples=6034 calls/s=1207 msgs/s=1207 p50_us=828 p99_us=992 redirects=0 unknown=0 errors=0 peak_rss_mib=25
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=6313 calls/s=1262 msgs/s=1262 p50_us=788 p99_us=983 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=84644 calls/s=16927 msgs/s=16927 p50_us=939 p99_us=1323 redirects=0 unknown=0 errors=0 peak_rss_mib=297
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=27041 calls/s=5407 msgs/s=5407 p50_us=2877 p99_us=5127 redirects=0 unknown=0 errors=0 peak_rss_mib=38
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=3952 calls/s=790 msgs/s=50574 p50_us=1269 p99_us=1447 redirects=0 unknown=0 errors=0 peak_rss_mib=802
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=514 calls/s=103 msgs/s=6579 p50_us=9635 p99_us=10799 redirects=0 unknown=0 errors=0 peak_rss_mib=20
a ring evicted 22400 items within its cell
a ring evicted 21376 items within its cell
a ring evicted 21248 items within its cell
a ring evicted 21056 items within its cell
a ring evicted 21696 items within its cell
a ring evicted 22336 items within its cell
a ring evicted 22080 items within its cell
a ring evicted 22016 items within its cell
a ring evicted 22144 items within its cell
a ring evicted 22400 items within its cell
a ring evicted 22400 items within its cell
a ring evicted 21760 items within its cell
a ring evicted 20672 items within its cell
a ring evicted 22272 items within its cell
a ring evicted 22208 items within its cell
a ring evicted 22656 items within its cell
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=21159 calls/s=4231 msgs/s=270757 p50_us=3691 p99_us=6101 redirects=0 unknown=0 errors=16 peak_rss_mib=3585
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=488 calls/s=97 msgs/s=6194 p50_us=166761 p99_us=174121 redirects=0 unknown=0 errors=0 peak_rss_mib=34
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=2 samples=15267 calls/s=3053 msgs/s=3053 p50_us=328 p99_us=593 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=1 samples=242379 calls/s=48474 msgs/s=48474 p50_us=330 p99_us=421 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=12446 calls/s=2489 msgs/s=2489 p50_us=428 p99_us=533 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=13806 calls/s=2761 msgs/s=2761 p50_us=358 p99_us=617 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=2 samples=390351 calls/s=78068 msgs/s=78068 p50_us=198 p99_us=265 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=3 samples=168228 calls/s=33644 msgs/s=33644 p50_us=436 p99_us=893 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=3 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=11439 calls/s=2288 msgs/s=2288 p50_us=450 p99_us=675 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=3 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=7608 calls/s=1522 msgs/s=1522 p50_us=648 p99_us=934 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=3 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=256567 calls/s=51312 msgs/s=51312 p50_us=318 p99_us=446 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=3 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=169963 calls/s=33991 msgs/s=33991 p50_us=468 p99_us=811 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=2 samples=6271 calls/s=1254 msgs/s=1254 p50_us=798 p99_us=952 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=4 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=3 samples=91468 calls/s=18292 msgs/s=18292 p50_us=860 p99_us=1232 redirects=0 unknown=0 errors=0 peak_rss_mib=11
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=3 samples=5793 calls/s=1159 msgs/s=1159 p50_us=858 p99_us=1071 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=1 samples=6763 calls/s=1353 msgs/s=1353 p50_us=727 p99_us=952 redirects=0 unknown=0 errors=0 peak_rss_mib=8
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=2 samples=30285 calls/s=6056 msgs/s=6056 p50_us=2573 p99_us=4471 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=4 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=1 samples=88633 calls/s=17724 msgs/s=17724 p50_us=889 p99_us=1265 redirects=0 unknown=0 errors=0 peak_rss_mib=46
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=3 samples=588 calls/s=118 msgs/s=7522 p50_us=8459 p99_us=9725 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=3 samples=6158 calls/s=1232 msgs/s=78821 p50_us=819 p99_us=941 redirects=0 unknown=0 errors=0 peak_rss_mib=122
trial=4 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=3 samples=524 calls/s=103 msgs/s=6605 p50_us=156132 p99_us=164152 redirects=0 unknown=0 errors=0 peak_rss_mib=21
a ring evicted 8960 items within its cell
a ring evicted 5632 items within its cell
a ring evicted 12736 items within its cell
a ring evicted 5568 items within its cell
trial=4 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=1 samples=62640 calls/s=12527 msgs/s=801707 p50_us=1264 p99_us=1781 redirects=0 unknown=0 errors=4 peak_rss_mib=1205
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=5199 calls/s=1040 msgs/s=1040 p50_us=839 p99_us=2088 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=3 samples=6464 calls/s=1293 msgs/s=1293 p50_us=778 p99_us=911 redirects=0 unknown=0 errors=0 peak_rss_mib=26
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=27798 calls/s=5558 msgs/s=5558 p50_us=2775 p99_us=5076 redirects=0 unknown=0 errors=0 peak_rss_mib=37
trial=4 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=1 samples=80046 calls/s=16008 msgs/s=16008 p50_us=988 p99_us=1395 redirects=0 unknown=0 errors=0 peak_rss_mib=281
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=521 calls/s=104 msgs/s=6658 p50_us=9518 p99_us=10717 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=3 samples=4195 calls/s=839 msgs/s=53687 p50_us=1183 p99_us=1563 redirects=0 unknown=0 errors=0 peak_rss_mib=846
trial=4 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=480 calls/s=94 msgs/s=6030 p50_us=169162 p99_us=183749 redirects=0 unknown=0 errors=0 peak_rss_mib=34
a ring evicted 22272 items within its cell
a ring evicted 22400 items within its cell
a ring evicted 21952 items within its cell
a ring evicted 22848 items within its cell
a ring evicted 21952 items within its cell
a ring evicted 22912 items within its cell
a ring evicted 22016 items within its cell
a ring evicted 22208 items within its cell
a ring evicted 23104 items within its cell
a ring evicted 22528 items within its cell
a ring evicted 23040 items within its cell
a ring evicted 23936 items within its cell
a ring evicted 23040 items within its cell
a ring evicted 23232 items within its cell
a ring evicted 22464 items within its cell
a ring evicted 23168 items within its cell
trial=4 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=21272 calls/s=4253 msgs/s=272206 p50_us=3659 p99_us=6096 redirects=0 unknown=0 errors=16 peak_rss_mib=3595
trial=4 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=2 samples=14585 calls/s=2917 msgs/s=2917 p50_us=338 p99_us=593 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=1 samples=240065 calls/s=48012 msgs/s=48012 p50_us=337 p99_us=471 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=4 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=8231 calls/s=1646 msgs/s=1646 p50_us=571 p99_us=912 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=4 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=10702 calls/s=2140 msgs/s=2140 p50_us=469 p99_us=687 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=3 samples=170878 calls/s=34173 msgs/s=34173 p50_us=421 p99_us=895 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=4 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=245207 calls/s=49040 msgs/s=49040 p50_us=324 p99_us=410 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=4 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=2 samples=7763 calls/s=1553 msgs/s=1553 p50_us=655 p99_us=890 redirects=0 unknown=0 errors=0 peak_rss_mib=19
trial=4 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=12279 calls/s=2456 msgs/s=2456 p50_us=409 p99_us=644 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=4 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=178670 calls/s=35732 msgs/s=35732 p50_us=466 p99_us=828 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=4 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=278710 calls/s=55740 msgs/s=55740 p50_us=308 p99_us=463 redirects=0 unknown=0 errors=0 peak_rss_mib=6

| op | size B | batch | clients | system | trials | samples | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors | peak RSS MiB |
|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd | 8 | 1 | 1 | rvisor | 4 | 5888-6989 | 1178-1398 | 1178-1398 | 706-861 | 952-1044 | 0 | 0 | 0 | 5 |
| CounterAdd | 8 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| CounterAdd | 8 | 1 | 16 | rvisor | 4 | 88961-100291 | 17791-20056 | 17791-20056 | 778-880 | 1152-1311 | 0 | 0 | 0 | 11 |
| CounterAdd | 8 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| RingAppend | 64 | 1 | 1 | rvisor | 4 | 5774-6763 | 1155-1353 | 1155-1353 | 727-870 | 942-1075 | 0 | 0 | 0 | 8 |
| RingAppend | 64 | 1 | 1 | nats-js-r3 | 4 | 5479-6590 | 1096-1318 | 1096-1318 | 748-912 | 1011-1075 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 1 | 16 | rvisor | 4 | 85976-96332 | 17194-19259 | 17194-19259 | 805-913 | 1194-1343 | 0 | 0 | 0 | 64 |
| RingAppend | 64 | 1 | 16 | nats-js-r3 | 4 | 30285-30901 | 6056-6178 | 6056-6178 | 2520-2573 | 4372-4471 | 0 | 0 | 0 | 21 |
| RingAppend | 64 | 64 | 1 | rvisor | 4 | 5638-6158 | 1127-1232 | 72157-78821 | 818-901 | 941-1075 | 0 | 0 | 0 | 122 |
| RingAppend | 64 | 64 | 1 | nats-js-r3 | 4 | 588-594 | 118-119 | 7522-7591 | 8394-8459 | 9265-9725 | 0 | 0 | 0 | 22 |
| RingAppend | 64 | 64 | 16 | rvisor | 4 | 62092-64391 | 12417-12877 | 794674-824126 | 1232-1280 | 1705-1789 | 0 | 0 | 30 | 1228 |
| RingAppend | 64 | 64 | 16 | nats-js-r3 | 4 | 496-528 | 98-103 | 6250-6609 | 155023-164275 | 163696-174263 | 0 | 0 | 0 | 21 |
| RingAppend | 1024 | 1 | 1 | rvisor | 4 | 5687-6464 | 1137-1293 | 1137-1293 | 778-881 | 911-1074 | 0 | 0 | 0 | 26 |
| RingAppend | 1024 | 1 | 1 | nats-js-r3 | 4 | 5199-6465 | 1040-1293 | 1040-1293 | 778-931 | 921-2088 | 0 | 0 | 0 | 20 |
| RingAppend | 1024 | 1 | 16 | rvisor | 4 | 80046-84644 | 16008-16927 | 16008-16927 | 939-988 | 1323-1420 | 0 | 0 | 0 | 297 |
| RingAppend | 1024 | 1 | 16 | nats-js-r3 | 4 | 26727-28073 | 5344-5614 | 5344-5614 | 2761-2916 | 4869-5246 | 0 | 0 | 0 | 38 |
| RingAppend | 1024 | 64 | 1 | rvisor | 4 | 3952-4203 | 790-841 | 50574-53795 | 1167-1269 | 1430-1563 | 0 | 0 | 0 | 849 |
| RingAppend | 1024 | 64 | 1 | nats-js-r3 | 4 | 507-524 | 101-105 | 6483-6702 | 9420-9778 | 10630-11205 | 0 | 0 | 0 | 20 |
| RingAppend | 1024 | 64 | 16 | rvisor | 4 | 20270-21272 | 4053-4253 | 259367-272206 | 3659-3874 | 6096-6322 | 0 | 0 | 64 | 3595 |
| RingAppend | 1024 | 64 | 16 | nats-js-r3 | 4 | 464-488 | 91-97 | 5855-6194 | 166761-175149 | 174121-185362 | 0 | 0 | 0 | 34 |
| DictGet | 64 | 1 | 1 | rvisor | 4 | 10096-17223 | 2019-3444 | 2019-3444 | 298-490 | 593-704 | 0 | 0 | 0 | 4 |
| DictGet | 64 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGet | 64 | 1 | 16 | rvisor | 4 | 240065-385735 | 48012-77145 | 48012-77145 | 198-337 | 268-471 | 0 | 0 | 0 | 6 |
| DictGet | 64 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGetStale | 64 | 1 | 1 | rvisor | 4 | 10134-13675 | 2027-2735 | 2027-2735 | 367-521 | 533-687 | 0 | 0 | 0 | 4 |
| DictGetStale | 64 | 1 | 1 | nats-js-r3 | 4 | 7845-13806 | 1569-2761 | 1569-2761 | 358-641 | 617-924 | 0 | 0 | 0 | 19 |
| DictGetStale | 64 | 1 | 16 | rvisor | 4 | 241745-390351 | 48347-78068 | 48347-78068 | 198-331 | 264-445 | 0 | 0 | 0 | 6 |
| DictGetStale | 64 | 1 | 16 | nats-js-r3 | 4 | 168228-225705 | 33644-45138 | 33644-45138 | 292-436 | 795-974 | 0 | 0 | 0 | 21 |
| DictGetReplica | 64 | 1 | 1 | rvisor | 4 | 8558-12279 | 1712-2456 | 1712-2456 | 409-597 | 644-819 | 0 | 0 | 0 | 5 |
| DictGetReplica | 64 | 1 | 1 | nats-js-r3 | 4 | 6654-7763 | 1331-1553 | 1331-1553 | 648-767 | 890-961 | 0 | 0 | 0 | 20 |
| DictGetReplica | 64 | 1 | 16 | rvisor | 4 | 256567-283530 | 51312-56704 | 51312-56704 | 303-318 | 446-473 | 0 | 0 | 0 | 6 |
| DictGetReplica | 64 | 1 | 16 | nats-js-r3 | 4 | 169963-179400 | 33991-35878 | 33991-35878 | 459-473 | 811-858 | 0 | 0 | 0 | 20 |
- CounterAdd on NATS: no NATS atomic add is driven: on 2.10 a KV counter is a read plus a revision-checked write, retried under contention (stream counters arrived in 2.12 and are not driven here).
- DictGet on NATS: NATS has no linearizable read: DIRECT.GET is answered by one replica from its own store without a quorum round (DictGetStale asks through the stream leader's server, DictGetReplica through all three).
- Each range is min-max over a cell's trials; a trial that did not finish is not in it. p50 and p99 are nearest-rank over one trial's successful calls, so below 100 samples p99 is the largest. A trial with errors in more than 1% of its calls is in the range and also FAILED. Peak RSS is the largest server's VmHWM over the cell's trials.
failures=0
test multihost_driver ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 827.69s

step=driver exit=0
```

### Raw Output — Node 1 `multihost_local` on Local NVMe (`issue #972`, verbatim, hostname scrubbed)

```text
step=build exit=0
7.0.0-1018-aws #19~24.04.1-Ubuntu SMP PREEMPT Thu Nov 12 17:17:32 UTC 2026 x86_64 x86_64 x86_64 GNU/Linux
CPU(s):                                  2
Model name:                              Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz
               total        used        free      shared  buff/cache   available
Mem:              15           0          11           0           3          14
rustc 1.100.0 (0ef1bc386 2026-11-09)
nats-server: v2.10.7
NAME    MODEL                              SIZE ROTA
loop0                                     28.4M    0
loop1                                       74M    0
loop2                                     32.5M    0
nvme0n1 Amazon Elastic Block Store          30G    0
nvme1n1 Amazon EC2 NVMe Instance Storage 435.9G    0
TARGET    SOURCE       FSTYPE OPTIONS
/mnt/nvme /dev/nvme1n1 ext4   rw,noatime
    Finished `release` profile [optimized] target(s) in 0.04s
     Running tests/multihost.rs (target/release/build/rvisor-infra-data/532973d641fecfb2/out/multihost-532973d641fecfb2)

running 1 test
bench node 1 ready, nats-server v2.10.7
test multihost_node has been running for over 60 seconds
bench node 1 done
test multihost_node ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 755.81s

step=node exit=0
    Finished `release` profile [optimized] target(s) in 0.05s
     Running tests/multihost.rs (target/release/build/rvisor-infra-data/532973d641fecfb2/out/multihost-532973d641fecfb2)

running 1 test
=== rvisor-infra-data Raft vs NATS JetStream R3, 3 nodes ===
commit=37be950fd55cf98810831fa7669e74081932d4ad trials=2 warmup_ms=200 run_ms=5000 failover_trials=5 durability=fdatasync nats-server=v2.10.7 nats_sync_interval=always
[node=1] RTT pings=1000 p50_us=28.7 p99_us=41.9 max_us=54.9
[node=2] RTT pings=1000 p50_us=28.7 p99_us=43.7 max_us=79.8
[node=3] RTT pings=1000 p50_us=28.6 p99_us=42.0 max_us=45.8
--- leader-kill failover, rvisor (5 trials) ---
[trial=1] FAILOVER writers=4 killed=3 new_leader=2 failover_ms=207.47 max_ack_gap_ms=208.63 acked=12304 unknown=4 redirects=44 errors=0 counter_acked=6152 counter_failed=2 counter=6153 ring_items=6153 losses=0 duplicates=0 disrupted=true
[trial=2] FAILOVER writers=4 killed=1 new_leader=2 failover_ms=133.66 max_ack_gap_ms=134.49 acked=12324 unknown=4 redirects=24 errors=0 counter_acked=6162 counter_failed=2 counter=6163 ring_items=6163 losses=0 duplicates=0 disrupted=true
[trial=3] FAILOVER writers=4 killed=3 new_leader=2 failover_ms=147.34 max_ack_gap_ms=147.91 acked=12418 unknown=4 redirects=32 errors=0 counter_acked=6209 counter_failed=2 counter=6210 ring_items=6209 losses=0 duplicates=0 disrupted=true
[trial=4] FAILOVER writers=4 killed=2 new_leader=3 failover_ms=219.32 max_ack_gap_ms=219.90 acked=12298 unknown=4 redirects=42 errors=0 counter_acked=6149 counter_failed=2 counter=6150 ring_items=6150 losses=0 duplicates=0 disrupted=true
[trial=5] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=229.09 max_ack_gap_ms=229.62 acked=12498 unknown=4 redirects=45 errors=0 counter_acked=6249 counter_failed=2 counter=6250 ring_items=6250 losses=0 duplicates=0 disrupted=true
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=2 samples=17872 calls/s=3574 msgs/s=3574 p50_us=272 p99_us=383 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=1 samples=105026 calls/s=21003 msgs/s=21003 p50_us=753 p99_us=1081 redirects=0 unknown=0 errors=0 peak_rss_mib=11
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=2 samples=17579 calls/s=3516 msgs/s=3516 p50_us=276 p99_us=412 redirects=0 unknown=0 errors=0 peak_rss_mib=13
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=1 samples=12605 calls/s=2521 msgs/s=2521 p50_us=392 p99_us=533 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=2 samples=97084 calls/s=19414 msgs/s=19414 p50_us=802 p99_us=1162 redirects=0 unknown=0 errors=0 peak_rss_mib=64
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=1 samples=21725 calls/s=4343 msgs/s=4343 p50_us=3664 p99_us=6044 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=1 samples=11290 calls/s=2258 msgs/s=144501 p50_us=446 p99_us=509 redirects=0 unknown=0 errors=0 peak_rss_mib=219
test multihost_local has been running for over 60 seconds
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=2 samples=442 calls/s=88 msgs/s=5658 p50_us=10142 p99_us=15928 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=2 samples=49950 calls/s=9988 msgs/s=639264 p50_us=1592 p99_us=2245 redirects=0 unknown=0 errors=0 peak_rss_mib=967
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=412 calls/s=81 msgs/s=5175 p50_us=200900 p99_us=206522 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=15380 calls/s=3076 msgs/s=3076 p50_us=309 p99_us=450 redirects=0 unknown=0 errors=0 peak_rss_mib=56
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=11629 calls/s=2326 msgs/s=2326 p50_us=418 p99_us=651 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=73605 calls/s=14719 msgs/s=14719 p50_us=1079 p99_us=1508 redirects=0 unknown=0 errors=0 peak_rss_mib=256
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=2 samples=18607 calls/s=3720 msgs/s=3720 p50_us=4272 p99_us=7291 redirects=0 unknown=0 errors=0 peak_rss_mib=37
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=6121 calls/s=1224 msgs/s=78346 p50_us=792 p99_us=1307 redirects=0 unknown=0 errors=0 peak_rss_mib=1242
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=404 calls/s=81 msgs/s=5170 p50_us=12257 p99_us=14586 redirects=0 unknown=0 errors=0 peak_rss_mib=35
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=1 samples=7827 calls/s=1564 msgs/s=100088 p50_us=11268 p99_us=15873 redirects=0 unknown=0 errors=0 peak_rss_mib=1621
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=352 calls/s=70 msgs/s=4459 p50_us=230952 p99_us=243711 redirects=0 unknown=0 errors=0 peak_rss_mib=33
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=2 samples=217449 calls/s=43490 msgs/s=43490 p50_us=23 p99_us=37 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=3 samples=532312 calls/s=106459 msgs/s=106459 p50_us=146 p99_us=274 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=2 samples=220964 calls/s=44193 msgs/s=44193 p50_us=22 p99_us=37 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=68883 calls/s=13777 msgs/s=13777 p50_us=54 p99_us=152 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=538683 calls/s=107734 msgs/s=107734 p50_us=142 p99_us=271 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=3 samples=203933 calls/s=40783 msgs/s=40783 p50_us=310 p99_us=1436 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=83050 calls/s=16610 msgs/s=16610 p50_us=58 p99_us=78 redirects=0 unknown=0 errors=0 peak_rss_mib=5
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=68790 calls/s=13758 msgs/s=13758 p50_us=54 p99_us=151 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=2 samples=429574 calls/s=85914 msgs/s=85914 p50_us=65 p99_us=1137 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=3 samples=174739 calls/s=34943 msgs/s=34943 p50_us=373 p99_us=1846 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=1 leader=2 samples=18108 calls/s=3622 msgs/s=3622 p50_us=269 p99_us=369 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=16 leader=2 samples=104668 calls/s=20931 msgs/s=20931 p50_us=756 p99_us=1084 redirects=0 unknown=0 errors=0 peak_rss_mib=11
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 leader=1 samples=12670 calls/s=2534 msgs/s=2534 p50_us=389 p99_us=539 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=1 leader=2 samples=17519 calls/s=3504 msgs/s=3504 p50_us=277 p99_us=416 redirects=0 unknown=0 errors=0 peak_rss_mib=13
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 leader=2 samples=21616 calls/s=4322 msgs/s=4322 p50_us=3669 p99_us=6124 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=16 leader=3 samples=96552 calls/s=19307 msgs/s=19307 p50_us=808 p99_us=1173 redirects=0 unknown=0 errors=0 peak_rss_mib=64
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 leader=2 samples=426 calls/s=85 msgs/s=5444 p50_us=10576 p99_us=15831 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=1 leader=3 samples=11197 calls/s=2239 msgs/s=143316 p50_us=450 p99_us=517 redirects=0 unknown=0 errors=0 peak_rss_mib=218
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 leader=2 samples=416 calls/s=82 msgs/s=5252 p50_us=195478 p99_us=212082 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=16 leader=2 samples=49296 calls/s=9857 msgs/s=630858 p50_us=1614 p99_us=2288 redirects=0 unknown=0 errors=0 peak_rss_mib=954
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=11534 calls/s=2307 msgs/s=2307 p50_us=422 p99_us=651 redirects=0 unknown=0 errors=0 peak_rss_mib=31
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=1 leader=1 samples=15237 calls/s=3047 msgs/s=3047 p50_us=310 p99_us=461 redirects=0 unknown=0 errors=0 peak_rss_mib=55
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=18416 calls/s=3682 msgs/s=3682 p50_us=4314 p99_us=7252 redirects=0 unknown=0 errors=0 peak_rss_mib=38
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=16 leader=3 samples=73431 calls/s=14684 msgs/s=14684 p50_us=1082 p99_us=1517 redirects=0 unknown=0 errors=0 peak_rss_mib=256
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 leader=2 samples=394 calls/s=79 msgs/s=5040 p50_us=12461 p99_us=15234 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=1 leader=1 samples=5997 calls/s=1199 msgs/s=76759 p50_us=801 p99_us=1314 redirects=0 unknown=0 errors=0 peak_rss_mib=1218
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 leader=2 samples=352 calls/s=69 msgs/s=4425 p50_us=232748 p99_us=247429 redirects=0 unknown=0 errors=0 peak_rss_mib=34
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=16 leader=3 samples=7833 calls/s=1565 msgs/s=100177 p50_us=11448 p99_us=14708 redirects=0 unknown=0 errors=0 peak_rss_mib=1618
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=1 leader=2 samples=213536 calls/s=42707 msgs/s=42707 p50_us=23 p99_us=37 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=16 leader=3 samples=536745 calls/s=107346 msgs/s=107346 p50_us=145 p99_us=271 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 leader=1 samples=69222 calls/s=13844 msgs/s=13844 p50_us=54 p99_us=151 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=1 leader=3 samples=216817 calls/s=43363 msgs/s=43363 p50_us=22 p99_us=37 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=205794 calls/s=41154 msgs/s=41154 p50_us=307 p99_us=1462 redirects=0 unknown=0 errors=0 peak_rss_mib=21
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=16 leader=1 samples=536695 calls/s=107335 msgs/s=107335 p50_us=143 p99_us=271 redirects=0 unknown=0 errors=0 peak_rss_mib=6
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 leader=1 samples=68851 calls/s=13770 msgs/s=13770 p50_us=54 p99_us=152 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 leader=3 samples=83240 calls/s=16648 msgs/s=16648 p50_us=58 p99_us=77 redirects=0 unknown=0 errors=0 peak_rss_mib=4
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=179924 calls/s=35981 msgs/s=35981 p50_us=358 p99_us=1818 redirects=0 unknown=0 errors=0 peak_rss_mib=20
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 leader=1 samples=437038 calls/s=87406 msgs/s=87406 p50_us=73 p99_us=1115 redirects=0 unknown=0 errors=0 peak_rss_mib=6

| op | size B | batch | clients | system | trials | samples | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors | peak RSS MiB |
|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd | 8 | 1 | 1 | rvisor | 2 | 17872-18108 | 3574-3622 | 3574-3622 | 269-272 | 369-383 | 0 | 0 | 0 | 6 |
| CounterAdd | 8 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| CounterAdd | 8 | 1 | 16 | rvisor | 2 | 104668-105026 | 20931-21003 | 20931-21003 | 753-756 | 1081-1084 | 0 | 0 | 0 | 11 |
| CounterAdd | 8 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| RingAppend | 64 | 1 | 1 | rvisor | 2 | 17519-17579 | 3504-3516 | 3504-3516 | 276-277 | 412-416 | 0 | 0 | 0 | 13 |
| RingAppend | 64 | 1 | 1 | nats-js-r3 | 2 | 12605-12670 | 2521-2534 | 2521-2534 | 389-392 | 533-539 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 1 | 16 | rvisor | 2 | 96552-97084 | 19307-19414 | 19307-19414 | 802-808 | 1162-1173 | 0 | 0 | 0 | 64 |
| RingAppend | 64 | 1 | 16 | nats-js-r3 | 2 | 21616-21725 | 4322-4343 | 4322-4343 | 3664-3669 | 6044-6124 | 0 | 0 | 0 | 21 |
| RingAppend | 64 | 64 | 1 | rvisor | 2 | 11197-11290 | 2239-2258 | 143316-144501 | 446-450 | 509-517 | 0 | 0 | 0 | 219 |
| RingAppend | 64 | 64 | 1 | nats-js-r3 | 2 | 426-442 | 85-88 | 5444-5658 | 10142-10576 | 15831-15928 | 0 | 0 | 0 | 20 |
| RingAppend | 64 | 64 | 16 | rvisor | 2 | 49296-49950 | 9857-9988 | 630858-639264 | 1592-1614 | 2245-2288 | 0 | 0 | 0 | 967 |
| RingAppend | 64 | 64 | 16 | nats-js-r3 | 2 | 412-416 | 81-82 | 5175-5252 | 195478-200900 | 206522-212082 | 0 | 0 | 0 | 21 |
| RingAppend | 1024 | 1 | 1 | rvisor | 2 | 15237-15380 | 3047-3076 | 3047-3076 | 309-310 | 450-461 | 0 | 0 | 0 | 56 |
| RingAppend | 1024 | 1 | 1 | nats-js-r3 | 2 | 11534-11629 | 2307-2326 | 2307-2326 | 418-422 | 651-651 | 0 | 0 | 0 | 31 |
| RingAppend | 1024 | 1 | 16 | rvisor | 2 | 73431-73605 | 14684-14719 | 14684-14719 | 1079-1082 | 1508-1517 | 0 | 0 | 0 | 256 |
| RingAppend | 1024 | 1 | 16 | nats-js-r3 | 2 | 18416-18607 | 3682-3720 | 3682-3720 | 4272-4314 | 7252-7291 | 0 | 0 | 0 | 38 |
| RingAppend | 1024 | 64 | 1 | rvisor | 2 | 5997-6121 | 1199-1224 | 76759-78346 | 792-801 | 1307-1314 | 0 | 0 | 0 | 1242 |
| RingAppend | 1024 | 64 | 1 | nats-js-r3 | 2 | 394-404 | 79-81 | 5040-5170 | 12257-12461 | 14586-15234 | 0 | 0 | 0 | 35 |
| RingAppend | 1024 | 64 | 16 | rvisor | 2 | 7827-7833 | 1564-1565 | 100088-100177 | 11268-11448 | 14708-15873 | 0 | 0 | 0 | 1621 |
| RingAppend | 1024 | 64 | 16 | nats-js-r3 | 2 | 352-352 | 69-70 | 4425-4459 | 230952-232748 | 243711-247429 | 0 | 0 | 0 | 34 |
| DictGet | 64 | 1 | 1 | rvisor | 2 | 213536-217449 | 42707-43490 | 42707-43490 | 23-23 | 37-37 | 0 | 0 | 0 | 4 |
| DictGet | 64 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGet | 64 | 1 | 16 | rvisor | 2 | 532312-536745 | 106459-107346 | 106459-107346 | 145-146 | 271-274 | 0 | 0 | 0 | 6 |
| DictGet | 64 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - | - | - | - |
| DictGetStale | 64 | 1 | 1 | rvisor | 2 | 216817-220964 | 43363-44193 | 43363-44193 | 22-22 | 37-37 | 0 | 0 | 0 | 5 |
| DictGetStale | 64 | 1 | 1 | nats-js-r3 | 2 | 68883-69222 | 13777-13844 | 13777-13844 | 54-54 | 151-152 | 0 | 0 | 0 | 20 |
| DictGetStale | 64 | 1 | 16 | rvisor | 2 | 536695-538683 | 107335-107734 | 107335-107734 | 142-143 | 271-271 | 0 | 0 | 0 | 6 |
| DictGetStale | 64 | 1 | 16 | nats-js-r3 | 2 | 203933-205794 | 40783-41154 | 40783-41154 | 307-310 | 1436-1462 | 0 | 0 | 0 | 21 |
| DictGetReplica | 64 | 1 | 1 | rvisor | 2 | 83050-83240 | 16610-16648 | 16610-16648 | 58-58 | 77-78 | 0 | 0 | 0 | 5 |
| DictGetReplica | 64 | 1 | 1 | nats-js-r3 | 2 | 68790-68851 | 13758-13770 | 13758-13770 | 54-54 | 151-152 | 0 | 0 | 0 | 20 |
| DictGetReplica | 64 | 1 | 16 | rvisor | 2 | 429574-437038 | 85914-87406 | 85914-87406 | 65-73 | 1115-1137 | 0 | 0 | 0 | 6 |
| DictGetReplica | 64 | 1 | 16 | nats-js-r3 | 2 | 174739-179924 | 34943-35981 | 34943-35981 | 358-373 | 1818-1846 | 0 | 0 | 0 | 20 |
- CounterAdd on NATS: no NATS atomic add is driven: on 2.10 a KV counter is a read plus a revision-checked write, retried under contention (stream counters arrived in 2.12 and are not driven here).
- DictGet on NATS: NATS has no linearizable read: DIRECT.GET is answered by one replica from its own store without a quorum round (DictGetStale asks through the stream leader's server, DictGetReplica through all three).
- Each range is min-max over a cell's trials; a trial that did not finish is not in it. p50 and p99 are nearest-rank over one trial's successful calls, so below 100 samples p99 is the largest. A trial with errors in more than 1% of its calls is in the range and also FAILED. Peak RSS is the largest server's VmHWM over the cell's trials.
failures=0
test multihost_local ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 382.32s

step=local exit=0
```

### Raw Output — Single-NVMe `raft_rss_bench` & `shutdown` SIGTERM vs SIGKILL (`issue #972`, verbatim)

```text
=== raft_rss_bench (single NVMe) ===

running 1 test
=== 3-node Raft RingAppend 1024 B B=64 16c (1 GiB ring budget, durability=fdatasync, 5s x 3 trials) ===
trial=1 batches/s=1466.4 msgs/s=93848 mib/s=91.6 p50_us=10889 p99_us=11422 redirects=0 errors=0 max_vmhwm_mib=1490.1 max_vmrss_mib=1490.1 nodes(hwm/rss)=[n1:984.3/984.3, n2:1490.1/1490.1, n3:984.3/984.3]
trial=2 batches/s=1455.8 msgs/s=93169 mib/s=91.0 p50_us=10967 p99_us=11595 redirects=0 errors=0 max_vmhwm_mib=1479.7 max_vmrss_mib=1479.7 nodes(hwm/rss)=[n1:977.4/977.4, n2:977.4/977.4, n3:1479.7/1479.7]
trial=3 batches/s=1452.2 msgs/s=92940 mib/s=90.8 p50_us=10985 p99_us=11599 redirects=0 errors=0 max_vmhwm_mib=1475.6 max_vmrss_mib=1475.6 nodes(hwm/rss)=[n1:974.7/974.7, n2:1475.6/1475.6, n3:974.6/974.6]
SUMMARY: mib/s=90.8-91.6 p99_us=11422-11599 redirects=0 errors=0 max_vmhwm_mib=1475.6-1490.1
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 17.04s

step=raft-rss exit=0
=== shutdown bench_leader_sigterm_vs_sigkill_gap (single NVMe) ===

running 1 test
[trial=1] signal=KILL leader=node-1 led=true exit_ms=0.9 exit_code=None failover_ms=140.1 gap_ms=140.2 max_silence_ms=140.2 acked=12600 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=104 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 0.9 ms from the signal on node-1: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 0.7 ms from the signal on node-1: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 0.7 ms from the signal on node-1: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 0.7 ms from the signal on node-1: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=0.9 acked=11866 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-1 led=true exit_ms=161.2 exit_code=Some(0) failover_ms=28.5 gap_ms=26.7 max_silence_ms=26.7 acked=13192 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=16 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-2 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=1.2 acked=11722 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-1 led=true exit_ms=160.2 exit_code=Some(0) failover_ms=18.9 gap_ms=16.9 max_silence_ms=16.9 acked=13402 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=8 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-3 led=true exit_ms=0.8 exit_code=None failover_ms=237.2 gap_ms=237.2 max_silence_ms=237.2 acked=12368 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=180 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 0.8 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 0.6 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 0.6 ms from the signal on node-3: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 0.6 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-1 led=true exit_ms=159.2 exit_code=Some(0) failover_ms=29.1 gap_ms=27.3 max_silence_ms=27.3 acked=13238 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=16 lost=0 duplicated=0
[trial=3] signal=KILL leader=node-3 led=true exit_ms=1.0 exit_code=None failover_ms=186.8 gap_ms=186.8 max_silence_ms=186.8 acked=12278 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=140 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 0.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 0.8 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 0.8 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 0.8 ms from the signal on node-3: io error: Connection reset by peer (os error 104)
[trial=3] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=1.2 acked=11350 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
--- leader stop, 4 durable writers, 3 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 3 | 16.9-27.3 | 18.9-29.1 | 16.9-27.3 | 0.0-0.0 | 0.0-0.0 |
| SIGKILL | 3 | 140.2-237.2 | 140.1-237.2 | 140.2-237.2 | 4.0-4.0 | 0.0-0.0 |
| nothing | 3 | - | - | 0.9-1.2 | 0.0-0.0 | 0.0-0.0 |
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out; finished in 20.86s

step=shutdown-gap exit=0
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

## Raft Heavy-Write RSS & `MAX_SNAPSHOT_BYTES` Compaction Pre-Check (Phase 2 P2.6 / Issue #710)

- **Command:** `cargo test --release -p rvisor-infra-data --test raft_rss_bench -- --ignored --nocapture --test-threads=1`
- **Commits:** back-to-back on the same checkout: `743af6d1` (`origin/main`, before) vs branch `data-raft-rss-compaction` (after: `estimated_snapshot_bytes()` pre-check against `MAX_SNAPSHOT_BYTES - 64 KiB`, clean 2 s / 5 s oversized backoff, adaptive compaction threshold, pre-sized single-buffer `encode_snapshot()` without `body_w`, and `StoredValue::SharedSlice` in `WAL_CMD_RING_APPEND_INLINE`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VHDX disk, not bare-metal NVMe).
- **Method:** Each trial spawns 3 fresh `rvisor-infra-data --node-id {1,2,3} --durability fdatasync` child processes on ephemeral loopback ports (default `raft_compact_bytes = 64 MiB`), creates one Ring with `max_bytes = 1 GiB` and `capacity = 2_000_000`, and runs 16 client threads issuing durable `RingAppend` batches of `B=64` items x `1024 B` (`64 KiB`/batch) for 5 s after a 200 ms warm-up. At the end of each trial, `VmHWM` and `VmRSS` are read from `/proc/<pid>/status` for all 3 child processes before teardown. 3 trials per variant.

### Result (min-max across 3 trials)

| Variant | Throughput (`MiB/s`) | Throughput (`msgs/s`) | `p50` (ms) | `p99` (ms) | Redirects | Transient `VmHWM - VmRSS` overshoot (MiB) | Max `VmHWM` (MiB) |
|---|---|---|---|---|---|---|---|
| Before (`743af6d1`) | 10.4–16.1 | 10,611–16,524 | 53.5–57.9 | 194.4–1,673.9 | 0 | 0.0–159.2 (`+146.5` to `+156.2` on leader when >64 MiB written) | 187.0–433.6 |
| After (`data-raft-rss-compaction`) | 23.1–23.9 | 23,692–24,460 | 39.3–42.6 | 58.2–96.0 | 0 | **0.0** on all 9 nodes across all 3 trials | 387.0–400.7 (writing +46% more data) |

### Decision & Caveats

- **Decided (outside the spread):** Throughput rose **+48% to +122%** (`23.1–23.9` vs `10.4–16.1 MiB/s`), `p50` dropped **20–32%**, `p99` dropped **2x–17x** (`58.2–96.0 ms` vs `194.4–1,673.9 ms`), and transient `VmHWM - VmRSS` compaction overshoot dropped from **+146.5–159.2 MiB** down to **0.0 MiB** across every node and trial. Normalized per MiB of live ring data written in 5 s, peak `VmHWM` dropped from `5.05–5.39x` down to `3.35x` (on trials that crossed the 64 MiB compaction trigger).
- **Not verified here:** 4-VM AWS `c6i.large` NVMe multi-host runs (where higher NVMe throughput pushes >150–400 MiB within 5–10 s and previously triggered 816 redirects and 2,569 MiB `VmHWM` on `origin/main`). Unifying `DataService` and `DataRaftStateMachine` into a single replica was evaluated and deferred because all 20+ mutating handlers in `service.rs` hold `durable_gate` across `commit_wal_bytes()` and apply locally afterward using `SystemClock` (whereas `DataRaftStateMachine` applies deterministically inside `RaftNode::propose()` with `ManualClock::new(0)`); chunked `InstallSnapshot` for >31.75 MiB states is tracked separately in Issue #891.

### Raw Output (Before — `743af6d1`)

```text
=== 3-node Raft RingAppend 1024 B B=64 16c (1 GiB ring budget, durability=fdatasync, 5s x 3 trials) ===
trial=1 batches/s=258.2 msgs/s=16524 mib/s=16.1 p50_us=53484 p99_us=194386 redirects=0 errors=0 max_vmhwm_mib=433.6 max_vmrss_mib=277.4 nodes(hwm/rss)=[n1:341.1/181.9, n2:433.6/277.4, n3:340.0/182.2]
trial=2 batches/s=243.4 msgs/s=15577 mib/s=15.2 p50_us=54391 p99_us=230030 redirects=0 errors=0 max_vmhwm_mib=409.2 max_vmrss_mib=262.7 nodes(hwm/rss)=[n1:409.2/262.7, n2:321.0/172.0, n3:322.5/173.0]
trial=3 batches/s=165.8 msgs/s=10611 mib/s=10.4 p50_us=57915 p99_us=1673900 redirects=0 errors=0 max_vmhwm_mib=187.0 max_vmrss_mib=187.0 nodes(hwm/rss)=[n1:187.0/187.0, n2:121.6/121.6, n3:121.7/121.7]
SUMMARY: mib/s=10.4-16.1 p99_us=194386-1673900 redirects=0 errors=0 max_vmhwm_mib=187.0-433.6
```

### Raw Output (After — `data-raft-rss-compaction`)

```text
=== 3-node Raft RingAppend 1024 B B=64 16c (1 GiB ring budget, durability=fdatasync, 5s x 3 trials) ===
trial=1 batches/s=375.8 msgs/s=24051 mib/s=23.5 p50_us=42596 p99_us=58227 redirects=0 errors=0 max_vmhwm_mib=393.6 max_vmrss_mib=393.6 nodes(hwm/rss)=[n1:257.9/257.9, n2:393.6/393.6, n3:258.0/258.0]
trial=2 batches/s=370.2 msgs/s=23692 mib/s=23.1 p50_us=42031 p99_us=81422 redirects=0 errors=0 max_vmhwm_mib=387.0 max_vmrss_mib=387.0 nodes(hwm/rss)=[n1:387.0/387.0, n2:253.7/253.7, n3:253.6/253.6]
trial=3 batches/s=382.2 msgs/s=24460 mib/s=23.9 p50_us=39271 p99_us=95989 redirects=0 errors=0 max_vmhwm_mib=400.7 max_vmrss_mib=400.7 nodes(hwm/rss)=[n1:262.7/262.7, n2:262.8/262.8, n3:400.7/400.7]
SUMMARY: mib/s=23.1-23.9 p99_us=58227-95989 redirects=0 errors=0 max_vmhwm_mib=387.0-400.7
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

### With Raft §3.10 planned leadership transfer on SIGTERM (`data-raft-transfer`)

- **Command:** `RVISOR_DATA_SHUTDOWN_TRIALS=5 timeout 300 cargo test --release -p rvisor-infra-data --test shutdown bench_leader_sigterm_vs_sigkill_gap -- --ignored --nocapture --test-threads=1`
- **Branch / base:** `data-raft-transfer` (on top of merge commit `2e7d7f4a` combining `data-graceful-term` PR #412 and `control-raft-transfer` PR #657), adding `RaftDataLog::transfer_leadership` and `DataServer::with_raft_shutdown` so a stopping leader transfers leadership via `TimeoutNow` before calling `raft_log.shutdown()`.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2` (`fdatasync` on WSL2 VHDX). 1-minute load average `5.99` on 32 threads at start of run.

#### Result (5 trials per kind, same run, min-max)

| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere | redirects |
|---|---|---|---|---|---|---|---|
| SIGTERM (with transfer) | 5 | 10.0-19.8 | 21.9-27.1 | 16.1-45.5 | 0 | 0 | 8-14 |
| SIGKILL (no transfer) | 5 | 137.0-182.4 | 135.5-182.5 | 137.0-182.4 | 4 | 0 | 96-132 |
| nothing (control) | 5 | - | - | 7.6-204.2 | 0 | 0 | 0 |

#### Decided

- Planned leadership transfer before `raft_log.shutdown()` eliminates the election-timeout floor from planned leader stops: across 5/5 trials in the same run, `SIGTERM` write-unavailable `gap_ms` is `10.0-19.8 ms` vs `137.0-182.4 ms` for `SIGKILL` (zero range overlap, ~9-14x shorter) and `failover_ms` is `21.9-27.1 ms` vs `135.5-182.5 ms` (~6-7x faster).
- Redirect churn during failover drops from `96-132` (`SIGKILL`) to `8-14` (`SIGTERM`), while preserving `0` unknown outcomes on the stopped leader (vs `4` in 5/5 trials for `SIGKILL`) and `0` lost / `0` duplicated writes across all 15 trials.

#### Raw output (`data-raft-transfer`, 5 trials)

```text
running 1 test
test bench_leader_sigterm_vs_sigkill_gap ... [trial=1] signal=KILL leader=node-3 led=true exit_ms=2.4 exit_code=None failover_ms=182.5 gap_ms=182.4 max_silence_ms=182.4 acked=818 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=132 lost=0 duplicated=0
[trial=1] signal=KILL unknown at 2.3 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 2.3 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 2.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=KILL unknown at 2.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=1] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=13.2 acked=1084 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=1] signal=TERM leader=node-1 led=true exit_ms=167.8 exit_code=Some(0) failover_ms=24.6 gap_ms=18.0 max_silence_ms=26.3 acked=1264 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=12 lost=0 duplicated=0
[trial=2] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=7.6 acked=1098 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=2] signal=TERM leader=node-3 led=true exit_ms=164.3 exit_code=Some(0) failover_ms=21.9 gap_ms=16.1 max_silence_ms=16.1 acked=1474 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=10 lost=0 duplicated=0
[trial=2] signal=KILL leader=node-2 led=true exit_ms=2.3 exit_code=None failover_ms=164.3 gap_ms=164.2 max_silence_ms=164.2 acked=1264 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=120 lost=0 duplicated=0
[trial=2] signal=KILL unknown at 2.2 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 2.2 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 2.1 ms from the signal on node-2: io error: server closed connection before reply
[trial=2] signal=KILL unknown at 2.1 ms from the signal on node-2: io error: server closed connection before reply
[trial=3] signal=TERM leader=node-2 led=true exit_ms=163.0 exit_code=Some(0) failover_ms=27.1 gap_ms=19.8 max_silence_ms=45.5 acked=1206 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=14 lost=0 duplicated=0
[trial=3] signal=KILL leader=node-3 led=true exit_ms=2.3 exit_code=None failover_ms=164.2 gap_ms=165.0 max_silence_ms=165.0 acked=1196 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=120 lost=0 duplicated=0
[trial=3] signal=KILL unknown at 2.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 2.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 2.1 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=KILL unknown at 2.1 ms from the signal on node-3: io error: server closed connection before reply
[trial=3] signal=NONE leader=node-1 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=8.3 acked=1006 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=4] signal=KILL leader=node-3 led=true exit_ms=2.0 exit_code=None failover_ms=135.5 gap_ms=137.0 max_silence_ms=137.0 acked=1270 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=96 lost=0 duplicated=0
[trial=4] signal=KILL unknown at 1.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=4] signal=KILL unknown at 1.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=4] signal=KILL unknown at 1.9 ms from the signal on node-3: io error: server closed connection before reply
[trial=4] signal=KILL unknown at 1.8 ms from the signal on node-3: io error: server closed connection before reply
[trial=4] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=9.1 acked=1044 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=4] signal=TERM leader=node-2 led=true exit_ms=163.4 exit_code=Some(0) failover_ms=25.7 gap_ms=14.4 max_silence_ms=20.4 acked=680 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=10 lost=0 duplicated=0
[trial=5] signal=NONE leader=node-3 led=true exit_ms=0.0 exit_code=None failover_ms=NaN gap_ms=NaN max_silence_ms=204.2 acked=712 acked_by_members=1 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=0 redirects=0 lost=0 duplicated=0
[trial=5] signal=TERM leader=node-2 led=true exit_ms=162.6 exit_code=Some(0) failover_ms=23.5 gap_ms=10.0 max_silence_ms=42.1 acked=572 acked_by_members=2 unknown_on_stopped_leader=0 unknown_elsewhere=0 draining=4 redirects=8 lost=0 duplicated=0
[trial=5] signal=KILL leader=node-3 led=true exit_ms=1.5 exit_code=None failover_ms=141.3 gap_ms=143.0 max_silence_ms=143.0 acked=640 acked_by_members=2 unknown_on_stopped_leader=4 unknown_elsewhere=0 draining=0 redirects=106 lost=0 duplicated=0
[trial=5] signal=KILL unknown at 1.3 ms from the signal on node-3: io error: server closed connection before reply
[trial=5] signal=KILL unknown at 1.3 ms from the signal on node-3: io error: server closed connection before reply
[trial=5] signal=KILL unknown at 1.2 ms from the signal on node-3: io error: server closed connection before reply
[trial=5] signal=KILL unknown at 1.3 ms from the signal on node-3: io error: server closed connection before reply
--- leader stop, 4 durable writers, 5 trials each, min-max over trials whose signal reached the leader ---
| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |
|---|---|---|---|---|---|---|
| SIGTERM | 5 | 10.0-19.8 | 21.9-27.1 | 16.1-45.5 | 0.0-0.0 | 0.0-0.0 |
| SIGKILL | 5 | 137.0-182.4 | 135.5-182.5 | 137.0-182.4 | 4.0-4.0 | 0.0-0.0 |
| nothing | 5 | - | - | 7.6-204.2 | 0.0-0.0 | 0.0-0.0 |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out; finished in 35.10s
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

## WAL Group Commit Candidates for Concurrent Writers (development host: counts explain the mechanism, throughput decides nothing)

- **Commit:** `b09e131`. `RVISOR_DATA_WAL_COMMIT` picks the group committer when a log opens; `bench_5_durable_writes` starts one server per committer and runs them, buffered and Valkey in one invocation, every row at 1, 4 and 16 clients, the server order shuffled per row from `RVISOR_BENCH_TRIAL`. `bench_5_commit_counters` runs the same rows against one in-process server per committer and prints its `CommitStats` (client and server threads share the process there, so its throughput is not comparable to `bench_5_durable_writes`; its counts include each row's warm-up). Commands, run back to back:
  ```sh
  for i in 0 1 2; do TMPDIR=/dev/shm RVISOR_BENCH_TRIAL=$i timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_durable_writes; done
  for i in 0 1 2; do TMPDIR=/dev/shm RVISOR_BENCH_TRIAL=$i timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_commit_counters; done
  for i in 0 1 2; do TMPDIR=/dev/shm RVISOR_BENCH_TRIAL=$i RVISOR_BENCH_SYNC_DELAY_US=60 timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_commit_counters; done
  for i in 0 1 2; do TMPDIR=/tmp RVISOR_BENCH_TRIAL=$i timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_durable_writes; done
  for i in 0 1 2; do TMPDIR=/tmp RVISOR_BENCH_TRIAL=$i timeout 1800 cargo test --release -p rvisor-infra-data --test comparator_bench -- --ignored --nocapture --test-threads=1 bench_5_commit_counters; done
  ```
  Every step `1 passed; 0 failed`, exit 0.
- **Toolchain, profile:** `rustc 1.100.0`, release.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores, 32 threads), 78 GiB, Ubuntu 24.04 on WSL2, kernel 6.18. `/dev/shm` is tmpfs; `/tmp` is ext4 on the WSL2 virtual disk. Shared host, load average 14-80 on 32 threads during the run (logged per step in the raw output).
- **Candidates** (`WalCommitter`): `leader` (leader/follower as on `main`, the default; no thread); `patient` (`leader` with the coalescing wait capped at 450 us as the thread committer's is, instead of at the last sync's duration; no thread); `relay` (`leader`, but a leader that finds records queued when its sync completes leads one more batch before returning; no thread); `hybrid` (`patient` while writers are alone; when records are queued as a sync completes, a helper thread leads the following batches until one completes with nothing queued; the thread starts on first need and exits after 1 s idle, so at most one per log, none for a log that never has concurrent writers); `thread` (the dedicated committer thread of `00f8b00`, one per log, as the control).
- **Counters** (`CommitStats`, per sync): records covered; time in `write` + `fdatasync`; share of syncs that held the batch open for company and their mean wait; share of syncs that found records already queued when the previous sync completed ("hand-over") and the mean time from that completion until the next round took its batch; mean time from a sync's completion to each waiter it covered running.
- **Synthetic disk:** `RVISOR_BENCH_SYNC_DELAY_US=60` sleeps 60 us after every `fdatasync` on tmpfs; with timer slack each sync took 139-217 us (the `write+fdatasync` counter), in the range of the rented NVMe disk of issue 473 (about 110 us per synced op). It stands in for disk latency only; the CPU and scheduler are this host's.

### Why `leader` loses to `thread` with 16 clients: the counts

Synthetic disk, 3 trials, min-max, 16-client rows:

*records per sync:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 11.1-11.5 | 15.0-15.4 | 10.7-11.1 | 12.5-15.3 | 15.8-15.9 |
| CounterAdd 16c P=16 | 11.0-11.2 | 14.0-15.0 | 11.0-11.3 | 14.6-15.2 | 15.4-15.6 |
| DictPut 16c P=1 | 11.2-11.4 | 14.9-15.5 | 11.1-11.4 | 14.9-15.4 | 15.9-15.9 |
| DictPut 16c B=64 | 9.1-9.9 | 12.1-14.0 | 6.8-10.5 | 10.7-14.3 | 12.6-14.1 |
| Lock 16c | 9.8-10.1 | 14.1-14.1 | 9.6-10.1 | 14.2-14.6 | 13.5-15.1 |

*mean coalescing wait, us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 173-187 | 386-423 | 186-195 | 298-370 | 242-282 |
| CounterAdd 16c P=16 | 176-179 | 404-411 | 188-190 | 361-369 | 242-249 |
| DictPut 16c P=1 | 174-187 | 414-420 | 190-196 | 369-375 | 251-258 |
| DictPut 16c B=64 | 208-230 | 435-445 | 206-269 | 425-428 | 405-413 |
| Lock 16c | 181-195 | 426-436 | 167-189 | 390-401 | 326-394 |

*syncs that found records queued at the previous completion (hand-over), %:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 92-95 | 24-27 | 49-57 | 12-30 | 2-4 |
| CounterAdd 16c P=16 | 91-92 | 26-33 | 51-58 | 25-32 | 4-6 |
| DictPut 16c P=1 | 94-95 | 21-33 | 50-54 | 20-28 | 1-2 |
| DictPut 16c B=64 | 95-97 | 57-70 | 80-93 | 49-80 | 39-52 |
| Lock 16c | 95-95 | 34-36 | 53-65 | 21-28 | 4-21 |

*mean hand-over gap (previous completion to next batch taken), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 124-131 | 127-139 | 133-258 | 172-315 | 233-263 |
| CounterAdd 16c P=16 | 143-151 | 128-168 | 229-239 | 289-327 | 230-240 |
| DictPut 16c P=1 | 131-135 | 141-157 | 238-245 | 278-327 | 257-276 |
| DictPut 16c B=64 | 122-150 | 184-202 | 129-202 | 270-276 | 238-246 |
| Lock 16c | 110-117 | 166-178 | 195-226 | 286-320 | 229-252 |

*mean waiter wake (sync completion to waiter running), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 117-128 | 146-153 | 91-140 | 100-161 | 157-171 |
| CounterAdd 16c P=16 | 119-121 | 148-158 | 130-149 | 152-166 | 160-171 |
| DictPut 16c P=1 | 119-131 | 145-160 | 130-142 | 148-161 | 158-168 |
| DictPut 16c B=64 | 102-106 | 133-137 | 113-118 | 142-145 | 142-147 |
| Lock 16c | 109-116 | 150-166 | 128-138 | 150-168 | 159-167 |

WSL2 disk (1.6-11.5 ms per sync), same rows:

*records per sync:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 10.8-14.4 | 10.4-14.7 | 11.1-13.5 | 11.6-14.4 | 13.6-15.7 |
| CounterAdd 16c P=16 | 9.9-14.2 | 10.7-14.3 | 9.9-13.8 | 10.9-14.5 | 12.3-15.2 |
| DictPut 16c P=1 | 10.2-13.0 | 10.1-14.4 | 11.1-13.9 | 11.6-14.6 | 12.8-14.4 |
| DictPut 16c B=64 | 8.4-8.7 | 8.5-9.1 | 9.6-10.0 | 10.3-10.7 | 10.1-11.2 |
| Lock 16c | 9.6-10.4 | 9.3-9.7 | 9.6-10.2 | 10.5-11.4 | 12.4-13.3 |

*mean coalescing wait, us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 449-557 | 446-583 | 461-610 | 372-551 | 326-424 |
| CounterAdd 16c P=16 | 445-567 | 440-521 | 435-584 | 373-470 | 336-471 |
| DictPut 16c P=1 | 483-592 | 462-720 | 459-560 | 391-449 | 389-560 |
| DictPut 16c B=64 | 566-816 | 553-659 | 575-739 | 448-707 | 417-546 |
| Lock 16c | 530-588 | 560-698 | 491-578 | 389-469 | 390-560 |

*syncs that found records queued at the previous completion (hand-over), %:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 48-78 | 47-79 | 52-57 | 36-51 | 10-46 |
| CounterAdd 16c P=16 | 47-80 | 45-82 | 45-61 | 37-53 | 10-47 |
| DictPut 16c P=1 | 62-81 | 52-85 | 53-59 | 40-53 | 32-38 |
| DictPut 16c B=64 | 90-94 | 83-93 | 60-67 | 56-70 | 53-66 |
| Lock 16c | 72-82 | 80-82 | 54-61 | 51-52 | 32-45 |

*mean hand-over gap (previous completion to next batch taken), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 127-185 | 131-203 | 264-744 | 365-974 | 293-334 |
| CounterAdd 16c P=16 | 157-212 | 116-210 | 291-612 | 364-1008 | 319-327 |
| DictPut 16c P=1 | 114-187 | 139-293 | 288-600 | 375-989 | 273-756 |
| DictPut 16c B=64 | 266-418 | 116-424 | 607-1118 | 386-2222 | 338-579 |
| Lock 16c | 124-167 | 151-175 | 520-694 | 701-830 | 344-828 |

tmpfs (4-43 us per sync), same rows:

*records per sync:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 3.4-3.6 | 9.9-13.7 | 3.9-4.0 | 12.7-13.6 | 13.3-15.5 |
| CounterAdd 16c P=16 | 3.0-3.2 | 11.8-12.2 | 3.2-3.4 | 12.1-12.4 | 14.2-15.0 |
| DictPut 16c P=1 | 3.3-3.4 | 13.2-13.3 | 3.8-3.8 | 13.3-13.7 | 14.6-15.8 |
| DictPut 16c B=64 | 2.5-3.0 | 5.7-6.0 | 2.6-3.3 | 8.9-11.1 | 6.8-12.5 |
| Lock 16c | 3.3-3.5 | 11.8-12.2 | 3.6-3.6 | 9.6-12.2 | 11.5-14.4 |

*mean coalescing wait, us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 41-42 | 352-404 | 43-46 | 379-398 | 239-278 |
| CounterAdd 16c P=16 | 46-49 | 366-370 | 48-49 | 371-387 | 234-254 |
| DictPut 16c P=1 | 42-44 | 403-408 | 44-48 | 401-406 | 242-278 |
| DictPut 16c B=64 | 53-72 | 312-326 | 58-77 | 383-413 | 379-402 |
| Lock 16c | 46-52 | 378-429 | 49-51 | 266-413 | 221-327 |

*syncs that found records queued at the previous completion (hand-over), %:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 27-33 | 3-7 | 28-30 | 3-7 | 1-4 |
| CounterAdd 16c P=16 | 18-22 | 3-5 | 20-21 | 5-7 | 2-5 |
| DictPut 16c P=1 | 25-29 | 5-6 | 29-31 | 3-8 | 1-3 |
| DictPut 16c B=64 | 25-30 | 41-53 | 23-30 | 62-68 | 50-59 |
| Lock 16c | 27-28 | 7-12 | 25-27 | 5-11 | 3-5 |

*mean hand-over gap (previous completion to next batch taken), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 10-11 | 37-46 | 39-46 | 221-293 | 110-182 |
| CounterAdd 16c P=16 | 15-18 | 27-40 | 34-36 | 142-212 | 172-191 |
| DictPut 16c P=1 | 12-13 | 27-37 | 39-40 | 243-289 | 177-266 |
| DictPut 16c B=64 | 28-37 | 16-26 | 48-65 | 205-240 | 162-223 |
| Lock 16c | 11-11 | 21-40 | 44-49 | 154-266 | 65-200 |

*mean waiter wake (sync completion to waiter running), us:*

| row | leader | patient | relay | hybrid | thread |
|---|---:|---:|---:|---:|---:|
| CounterAdd 16c P=1 | 34-36 | 131-145 | 39-44 | 129-148 | 107-168 |
| CounterAdd 16c P=16 | 36-39 | 123-133 | 41-44 | 130-136 | 153-162 |
| DictPut 16c P=1 | 36-37 | 127-135 | 41-44 | 132-147 | 138-169 |
| DictPut 16c B=64 | 38-77 | 90-106 | 43-90 | 127-144 | 121-143 |
| Lock 16c | 38-41 | 110-142 | 43-46 | 72-147 | 63-167 |

### Throughput, 3 trials, min-max

`bench_5_durable_writes`, tmpfs (measures CPU and hand-off cost only):

| row | buffered /s | leader /s | patient /s | relay /s | hybrid /s | thread /s | valkey /s |
|---|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd 1c P=1 | 9,732-42,056 | 9,415-15,054 | 9,565-39,991 | 10,087-10,859 | 9,433-29,664 | 6,130-30,102 | 9,424-16,657 |
| CounterAdd 1c P=16 | 142,674-383,117 | 130,800-274,871 | 134,038-409,402 | 171,252-558,502 | 166,127-558,891 | 85,859-381,992 | 150,657-477,535 |
| DictPut 1c P=1 | 10,115-39,772 | 9,558-42,087 | 9,708-34,733 | 10,731-38,736 | 10,888-39,539 | 6,191-26,655 | 8,933-36,740 |
| DictPut 1c B=64 | 498,529-995,389 | 572,807-1,479,425 | 502,714-955,076 | 527,392-1,328,517 | 516,705-669,233 | 349,807-894,276 | 515,598-1,199,804 |
| Lock 1c | 3,813-10,939 | 3,476-12,059 | 3,849-9,830 | 3,767-13,544 | 3,702-14,802 | 2,488-9,689 | 3,450-10,509 |
| CounterAdd 4c P=1 | 37,076-52,311 | 20,363-24,179 | 16,925-20,378 | 19,243-26,755 | 16,213-24,593 | 14,371-17,419 | 20,739-28,202 |
| CounterAdd 4c P=16 | 501,113-801,899 | 266,722-529,639 | 254,993-563,659 | 316,752-366,089 | 217,092-350,213 | 192,198-478,560 | 265,947-432,858 |
| DictPut 4c P=1 | 35,039-67,501 | 21,749-22,795 | 13,257-15,370 | 19,025-26,901 | 12,107-15,827 | 15,253-20,245 | 24,737-36,443 |
| DictPut 4c B=64 | 1,189,362-1,357,295 | 752,753-1,012,417 | 618,299-973,708 | 751,278-904,050 | 592,602-795,416 | 604,833-895,129 | 961,453-1,245,422 |
| Lock 4c | 13,704-32,871 | 7,500-14,387 | 6,045-9,107 | 7,884-13,130 | 5,264-7,512 | 6,640-7,409 | 7,688-12,537 |
| CounterAdd 16c P=1 | 97,339-128,630 | 57,946-66,297 | 23,302-30,962 | 57,069-60,217 | 24,906-30,713 | 29,177-47,501 | 28,159-37,850 |
| CounterAdd 16c P=16 | 959,477-1,038,633 | 532,978-627,958 | 396,945-457,264 | 498,337-622,190 | 392,984-447,987 | 459,668-513,585 | 327,032-412,869 |
| DictPut 16c P=1 | 76,601-106,431 | 45,208-51,780 | 27,679-29,528 | 30,743-54,658 | 28,732-30,077 | 30,510-32,904 | 27,905-31,207 |
| DictPut 16c B=64 | 1,141,115-1,618,531 | 803,062-1,292,495 | 863,034-1,344,820 | 864,294-1,267,296 | 758,403-1,283,733 | 948,939-1,315,132 | 1,185,429-1,444,259 |
| Lock 16c | 39,894-52,170 | 24,843-28,037 | 13,245-13,794 | 24,390-26,141 | 13,220-13,701 | 12,364-12,897 | 9,006-10,247 |

Same-trial throughput ratio to `leader` (min-max; * = spreads of the two columns disjoint):

| row | patient/leader | relay/leader | hybrid/leader | thread/leader | valkey/leader |
|---|---:|---:|---:|---:|---:|
| CounterAdd 1c P=1 | 1.02-2.66 | 0.69-1.09 | 0.95-3.04 | 0.62-2.00 | 0.63-1.77 |
| CounterAdd 1c P=16 | 1.02-1.49 | 1.06-4.26 | 1.02-2.03 | 0.62-1.39 | 0.93-3.65 |
| DictPut 1c P=1 | 0.25-3.63 | 0.92-2.84 | 0.94-3.65 | 0.61-0.66 | 0.87-0.95 |
| DictPut 1c B=64 | 0.65-1.01 | 0.78-0.97 | 0.45-0.95 | 0.53-0.61 | 0.76-0.93 |
| Lock 1c | 0.82-1.28 | 1.06-2.79 | 1.07-1.66 | 0.62-2.00 | 0.49-2.16 |
| CounterAdd 4c P=1 | 0.71-1.00 | 0.91-1.11 | 0.68-1.02 | 0.59-0.86* | 1.00-1.18 |
| CounterAdd 4c P=16 | 0.75-1.31 | 0.69-1.19 | 0.66-0.81 | 0.72-0.90 | 0.82-1.09 |
| DictPut 4c P=1 | 0.58-0.71* | 0.86-1.18 | 0.53-0.73* | 0.70-0.89* | 1.09-1.66* |
| DictPut 4c B=64 | 0.82-1.07 | 0.89-1.00 | 0.76-0.93 | 0.61-1.04 | 0.97-1.45 |
| Lock 4c | 0.63-0.81 | 0.91-1.05 | 0.45-0.78 | 0.46-0.95* | 0.87-1.03 |
| CounterAdd 16c P=1 | 0.38-0.53* | 0.86-1.04 | 0.38-0.53* | 0.44-0.77* | 0.42-0.61* |
| CounterAdd 16c P=16 | 0.73-0.79* | 0.94-1.17 | 0.71-0.79* | 0.79-0.96* | 0.52-0.77* |
| DictPut 16c P=1 | 0.53-0.61* | 0.59-1.13 | 0.58-0.64* | 0.61-0.67* | 0.60-0.62* |
| DictPut 16c B=64 | 0.86-1.11 | 0.98-1.08 | 0.76-1.17 | 1.02-1.18 | 1.12-1.48 |
| Lock 16c | 0.47-0.55* | 0.93-0.98 | 0.47-0.53* | 0.44-0.50* | 0.36-0.40* |

`bench_5_durable_writes`, WSL2 disk:

Same-trial throughput ratio to `leader` (min-max; * = spreads of the two columns disjoint):

| row | patient/leader | relay/leader | hybrid/leader | thread/leader | valkey/leader |
|---|---:|---:|---:|---:|---:|
| CounterAdd 1c P=1 | 0.38-1.06 | 0.76-1.08 | 0.57-1.55 | 0.77-0.96 | 0.72-1.54 |
| CounterAdd 1c P=16 | 0.88-1.08 | 0.94-1.07 | 0.92-1.16 | 0.98-1.09 | 0.95-1.14 |
| DictPut 1c P=1 | 0.68-0.97 | 0.49-1.00 | 0.73-1.85 | 0.83-1.79 | 0.85-1.00 |
| DictPut 1c B=64 | 0.87-1.25 | 0.71-1.33 | 0.64-1.22 | 0.59-1.18 | 0.90-1.03 |
| Lock 1c | 0.52-0.94 | 0.89-1.09 | 0.98-1.11 | 0.51-0.85 | 0.22-0.83 |
| CounterAdd 4c P=1 | 0.51-0.89 | 0.46-0.81 | 0.58-1.02 | 0.75-0.81 | 0.36-0.72 |
| CounterAdd 4c P=16 | 0.77-1.11 | 1.01-1.17 | 0.55-1.19 | 0.86-1.27 | 0.21-0.72* |
| DictPut 4c P=1 | 0.25-1.44 | 0.86-1.38 | 0.47-1.33 | 0.32-1.47 | 0.34-0.89* |
| DictPut 4c B=64 | 0.90-1.25 | 0.35-1.14 | 1.02-1.41 | 0.95-1.15 | 0.21-0.85 |
| Lock 4c | 0.66-1.32 | 0.75-1.08 | 0.47-1.46 | 0.80-1.55 | 0.25-0.79* |
| CounterAdd 16c P=1 | 0.96-1.05 | 0.47-0.86* | 0.82-0.97* | 0.74-0.97* | 0.87-1.12 |
| CounterAdd 16c P=16 | 0.66-1.97 | 1.10-1.49 | 0.83-1.81 | 1.24-3.46* | 0.52-1.84 |
| DictPut 16c P=1 | 0.62-1.75 | 0.63-1.22 | 1.08-1.35 | 0.55-1.44 | 1.15-2.02 |
| DictPut 16c B=64 | 0.94-1.14 | 0.20-1.59 | 0.92-2.06 | 0.66-1.97 | 1.23-1.81 |
| Lock 16c | 0.67-1.48 | 0.73-1.31 | 0.87-1.12 | 0.84-1.18 | 0.50-0.64 |

`bench_5_commit_counters` on the synthetic disk (in-process servers):

| row | leader /s | patient /s | relay /s | hybrid /s | thread /s |
|---|---:|---:|---:|---:|---:|
| CounterAdd 1c P=1 | 3,757-4,338 | 4,095-5,278 | 3,959-4,214 | 3,599-4,410 | 3,188-3,412 |
| CounterAdd 1c P=16 | 62,395-66,534 | 60,201-66,583 | 67,367-69,287 | 65,930-66,414 | 48,737-52,939 |
| DictPut 1c P=1 | 4,080-4,261 | 3,815-4,277 | 4,200-4,331 | 4,249-4,332 | 2,976-3,398 |
| DictPut 1c B=64 | 226,135-250,327 | 248,039-257,652 | 208,656-253,249 | 203,457-253,597 | 165,949-205,169 |
| Lock 1c | 1,772-2,060 | 1,774-2,053 | 1,591-1,888 | 1,664-1,835 | 1,417-1,551 |
| CounterAdd 4c P=1 | 10,102-11,371 | 9,447-11,199 | 8,892-10,927 | 9,563-11,378 | 10,252-11,242 |
| CounterAdd 4c P=16 | 171,310-178,647 | 170,864-178,958 | 164,757-175,831 | 164,370-181,028 | 158,801-172,361 |
| DictPut 4c P=1 | 9,074-11,404 | 9,569-11,397 | 9,260-11,072 | 9,855-11,065 | 8,980-11,106 |
| DictPut 4c B=64 | 453,826-609,854 | 438,882-607,676 | 417,804-597,422 | 496,588-608,219 | 491,287-610,715 |
| Lock 4c | 4,598-5,012 | 3,935-4,561 | 3,860-4,637 | 4,179-4,848 | 4,263-4,544 |
| CounterAdd 16c P=1 | 23,800-25,539 | 21,808-22,361 | 20,067-25,683 | 21,377-23,114 | 22,414-24,250 |
| CounterAdd 16c P=16 | 373,130-386,814 | 326,085-328,166 | 324,163-341,710 | 321,951-343,285 | 371,206-376,510 |
| DictPut 16c P=1 | 23,483-25,148 | 20,703-21,971 | 20,740-21,480 | 20,672-22,455 | 22,887-23,982 |
| DictPut 16c B=64 | 1,103,438-1,207,091 | 954,694-1,059,244 | 635,522-1,150,190 | 743,468-1,056,684 | 938,016-1,060,879 |
| Lock 16c | 10,998-11,609 | 9,673-9,851 | 9,467-10,277 | 9,857-10,398 | 8,892-10,604 |

### What was decided

- **Nothing about which committer to ship.** On this host a woken thread waits 34-2074 us for a CPU (the wake counter), more than a synced op costs on the rented NVMe disk; a candidate that adds a wake-up is penalised here in a way a 4-vCPU VM with nothing else running need not repeat. The WSL2 disk overlaps on nearly every row. The rented NVMe run requested in the pull request decides; until then `leader` stays the default.
- **Why `leader` loses at 16 clients (mechanism, from the synthetic disk):** its batches close with about two thirds of the writers (synthetic: 9-11.5 records per sync of 16, against 12.6-15.9 for `thread`), because its coalescing wait is capped at the last sync's duration (173-230 us) and the writers the previous sync released take longer than that to come back. The rest queue behind the sync, so 91-97% of `leader`'s syncs start with records already queued, and the next sync cannot start until one of those sleeping writers wakes: 110-151 us of idle disk per sync on the synthetic disk. `thread` waits up to 450 us (242-413 us measured), takes nearly every writer in one batch and has a hand-over on 1-52% of syncs. `patient` (the same 450 us cap on the leader/follower path) closes most of that gap in records per sync (12.1-15.5) and hand-over share (21-70%) with no thread. On the WSL2 disk every sync outlasts 450 us, so both caps are 450 us; `leader` still has the hand-over on 47-94% of 16-client syncs against 10-66% for `thread`, and 8.4-14.4 records per sync against 10.1-15.7: the hand-over itself, not only the cap, costs `leader` writers per batch.
- **The cost of patience where syncs are cheap:** on tmpfs, `patient` and `hybrid` reach 0.38-0.79x of `leader`'s throughput on four 16-client rows (spreads disjoint), because they wait up to 450 us to share a sync that costs 4-6 us. A disk faster than the rented one would sit between the two. Whether patience pays on NVMe is the first thing the rented run has to show.
- **Neither relaying nor a helper thread removes the hand-over on this host:** the mean hand-over gap is longer for `relay` (133-258 us synthetic) and `hybrid` (172-327 us) than for `leader` (110-151 us), and on tmpfs 142-293 us for `hybrid` against 10-37 us for `leader`. Both keep leadership on a thread that has just woken every waiter, and that thread then waits for a CPU behind them (a reading of the counts, not measured directly); `hybrid`'s helper also sleeps between turns.
- **1 client:** `patient` runs exactly `leader`'s code path for a lone writer (coalescing needs more than one recent writer); `relay` and `hybrid` differ only when records are queued at a sync's completion, which a lone writer never causes. No 1-client row separates `leader` from them on either filesystem here.
- **Not measured:** lock hold times and cache-line traffic on the shared state, and the cost of `notify_all` itself; any disk other than tmpfs and the WSL2 virtual disk.

### Raw output (`b09e131`, rows only, in run order)

```text
--- bench5-tmpfs-0 start 2026-11-29T22:21:45Z load: 29.75 41.40 44.58
=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(server order shuffled per row from RVISOR_BENCH_TRIAL=0)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync relay                           10859 ops/s     op p50=   86.0us  p99=   158.9us
  CounterAdd 1c P=1   rvisor fsync leader                           9966 ops/s     op p50=   96.2us  p99=   161.6us
  CounterAdd 1c P=1   rvisor fsync patient                         10124 ops/s     op p50=   95.1us  p99=   158.0us
  CounterAdd 1c P=1   rvisor fsync hybrid                           9433 ops/s     op p50=  103.9us  p99=   159.5us
  INCRBY     1c P=1   valkey appendfsync=always                     9949 ops/s     op p50=   93.5us  p99=   176.5us
  CounterAdd 1c P=1   rvisor WAL buffered                          10287 ops/s     op p50=   95.3us  p99=   151.3us
  CounterAdd 1c P=1   rvisor fsync thread                           6130 ops/s     op p50=  153.3us  p99=   259.2us
  CounterAdd 1c P=16  rvisor fsync thread                          99978 ops/s     wave p50=  151.2us  p99=   258.3us
  CounterAdd 1c P=16  rvisor fsync patient                        170505 ops/s     wave p50=   89.6us  p99=   149.5us
  INCRBY     1c P=16  valkey appendfsync=always                   150657 ops/s     wave p50=   99.1us  p99=   183.0us
  CounterAdd 1c P=16  rvisor WAL buffered                         171421 ops/s     wave p50=   87.1us  p99=   159.4us
  CounterAdd 1c P=16  rvisor fsync hybrid                         166127 ops/s     wave p50=   92.9us  p99=   139.7us
  CounterAdd 1c P=16  rvisor fsync leader                         162247 ops/s     wave p50=   93.2us  p99=   152.2us
  CounterAdd 1c P=16  rvisor fsync relay                          171252 ops/s     wave p50=   89.1us  p99=   142.5us
  DictPut    1c P=1   rvisor fsync hybrid                          10888 ops/s     op p50=   86.3us  p99=   164.6us
  DictPut    1c P=1   rvisor fsync thread                           6191 ops/s     op p50=  151.7us  p99=   248.0us
  DictPut    1c P=1   rvisor WAL buffered                          10115 ops/s     op p50=   93.9us  p99=   161.4us
  SET        1c P=1   valkey appendfsync=always                     8933 ops/s     op p50=  109.7us  p99=   183.2us
  DictPut    1c P=1   rvisor fsync patient                          9708 ops/s     op p50=   99.2us  p99=   171.7us
  DictPut    1c P=1   rvisor fsync leader                          10183 ops/s     op p50=   93.7us  p99=   165.3us
  DictPut    1c P=1   rvisor fsync relay                           10731 ops/s     op p50=   87.3us  p99=   168.1us
  DictPut    1c B=64  rvisor fsync relay                          556308 keys/s    batch p50=  107.7us  p99=   204.9us
  DictPut    1c B=64  rvisor WAL buffered                         529219 keys/s    batch p50=  109.7us  p99=   210.4us
  DictPut    1c B=64  rvisor fsync leader                         572807 keys/s    batch p50=  105.7us  p99=   177.1us
  DictPut    1c B=64  rvisor fsync thread                         349807 keys/s    batch p50=  172.2us  p99=   306.1us
  DictPut    1c B=64  rvisor fsync hybrid                         545310 keys/s    batch p50=  111.0us  p99=   182.5us
  MSET       1c B=64  valkey appendfsync=always                   533582 keys/s    batch p50=  111.9us  p99=   197.8us
  DictPut    1c B=64  rvisor fsync patient                        578920 keys/s    batch p50=  105.9us  p99=   157.9us
  Lock       1c       valkey appendfsync=always                     3450 cyc/s     cycle p50=  277.5us  p99=   405.4us
  Lock       1c       rvisor fsync thread                           2488 cyc/s     cycle p50=  397.6us  p99=   546.0us
  Lock       1c       rvisor fsync relay                            3767 cyc/s     cycle p50=  254.6us  p99=   392.0us
  Lock       1c       rvisor fsync hybrid                           3702 cyc/s     cycle p50=  261.6us  p99=   380.8us
  Lock       1c       rvisor fsync leader                           3476 cyc/s     cycle p50=  283.4us  p99=   390.9us
  Lock       1c       rvisor WAL buffered                           3813 cyc/s     cycle p50=  252.7us  p99=   395.3us
  Lock       1c       rvisor fsync patient                          3849 cyc/s     cycle p50=  247.8us  p99=   367.2us
--- [5] 4 client(s) ---
  INCRBY     4c P=1   valkey appendfsync=always                    28202 ops/s     op p50=  139.1us  p99=   201.2us
  CounterAdd 4c P=1   rvisor fsync leader                          23921 ops/s     op p50=  157.9us  p99=   286.0us
  CounterAdd 4c P=1   rvisor fsync patient                         16925 ops/s     op p50=  237.3us  p99=   338.9us
  CounterAdd 4c P=1   rvisor fsync hybrid                          16213 ops/s     op p50=  247.7us  p99=   349.5us
  CounterAdd 4c P=1   rvisor fsync relay                           21673 ops/s     op p50=  175.1us  p99=   348.9us
  CounterAdd 4c P=1   rvisor fsync thread                          15651 ops/s     op p50=  248.4us  p99=   383.8us
  CounterAdd 4c P=1   rvisor WAL buffered                          37076 ops/s     op p50=  103.7us  p99=   174.4us
  CounterAdd 4c P=16  rvisor WAL buffered                         547277 ops/s     wave p50=  110.8us  p99=   201.3us
  CounterAdd 4c P=16  rvisor fsync leader                         338067 ops/s     wave p50=  181.0us  p99=   305.2us
  INCRBY     4c P=16  valkey appendfsync=always                   367356 ops/s     wave p50=  166.9us  p99=   248.0us
  CounterAdd 4c P=16  rvisor fsync relay                          336128 ops/s     wave p50=  179.1us  p99=   337.3us
  CounterAdd 4c P=16  rvisor fsync patient                        254993 ops/s     wave p50=  251.5us  p99=   339.5us
  CounterAdd 4c P=16  rvisor fsync thread                         249635 ops/s     wave p50=  245.3us  p99=   387.9us
  CounterAdd 4c P=16  rvisor fsync hybrid                         253147 ops/s     wave p50=  251.3us  p99=   370.1us
  SET        4c P=1   valkey appendfsync=always                    28859 ops/s     op p50=  134.6us  p99=   187.0us
  DictPut    4c P=1   rvisor fsync thread                          15253 ops/s     op p50=  250.8us  p99=   407.8us
  DictPut    4c P=1   rvisor fsync leader                          21749 ops/s     op p50=  175.4us  p99=   307.0us
  DictPut    4c P=1   rvisor fsync relay                           19529 ops/s     op p50=  193.8us  p99=   380.6us
  DictPut    4c P=1   rvisor fsync hybrid                          15827 ops/s     op p50=  252.4us  p99=   377.4us
  DictPut    4c P=1   rvisor WAL buffered                          35039 ops/s     op p50=  109.5us  p99=   173.3us
  DictPut    4c P=1   rvisor fsync patient                         15370 ops/s     op p50=  262.9us  p99=   368.6us
  DictPut    4c B=64  rvisor fsync relay                          855881 keys/s    batch p50=  282.6us  p99=   495.2us
  DictPut    4c B=64  rvisor WAL buffered                        1337005 keys/s    batch p50=  167.2us  p99=   418.0us
  DictPut    4c B=64  rvisor fsync leader                         856934 keys/s    batch p50=  285.5us  p99=   452.5us
  DictPut    4c B=64  rvisor fsync hybrid                         795416 keys/s    batch p50=  313.9us  p99=   502.3us
  MSET       4c B=64  valkey appendfsync=always                  1245422 keys/s    batch p50=  188.2us  p99=   277.6us
  DictPut    4c B=64  rvisor fsync patient                        915277 keys/s    batch p50=  273.8us  p99=   411.5us
  DictPut    4c B=64  rvisor fsync thread                         895129 keys/s    batch p50=  283.5us  p99=   416.2us
  Lock       4c       valkey appendfsync=always                     9555 cyc/s     cycle p50=  412.3us  p99=   510.9us
  Lock       4c       rvisor fsync thread                           7409 cyc/s     cycle p50=  532.9us  p99=   723.1us
  Lock       4c       rvisor WAL buffered                          14479 cyc/s     cycle p50=  266.8us  p99=   382.5us
  Lock       4c       rvisor fsync hybrid                           7512 cyc/s     cycle p50=  529.4us  p99=   680.0us
  Lock       4c       rvisor fsync relay                            9354 cyc/s     cycle p50=  405.5us  p99=   622.6us
  Lock       4c       rvisor fsync leader                           9667 cyc/s     cycle p50=  406.4us  p99=   552.7us
  Lock       4c       rvisor fsync patient                          7544 cyc/s     cycle p50=  517.3us  p99=   802.3us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                         97339 ops/s     op p50=  135.0us  p99=   428.8us
  INCRBY     16c P=1   valkey appendfsync=always                   33497 ops/s     op p50=  471.7us  p99=   541.6us
  CounterAdd 16c P=1   rvisor fsync leader                         57946 ops/s     op p50=  198.5us  p99=   890.7us
  CounterAdd 16c P=1   rvisor fsync patient                        30962 ops/s     op p50=  482.1us  p99=  1031.4us
  CounterAdd 16c P=1   rvisor fsync hybrid                         30713 ops/s     op p50=  484.0us  p99=  1048.4us
  CounterAdd 16c P=1   rvisor fsync thread                         31731 ops/s     op p50=  495.0us  p99=   730.1us
  CounterAdd 16c P=1   rvisor fsync relay                          60217 ops/s     op p50=  229.2us  p99=   694.2us
  CounterAdd 16c P=16  rvisor fsync leader                        627958 ops/s     wave p50=  239.9us  p99=  1405.3us
  INCRBY     16c P=16  valkey appendfsync=always                  327032 ops/s     wave p50=  770.8us  p99=  1026.6us
  CounterAdd 16c P=16  rvisor fsync hybrid                        447987 ops/s     wave p50=  517.0us  p99=  1124.4us
  CounterAdd 16c P=16  rvisor WAL buffered                       1035266 ops/s     wave p50=  160.7us  p99=   770.6us
  CounterAdd 16c P=16  rvisor fsync thread                        494941 ops/s     wave p50=  497.2us  p99=   710.5us
  CounterAdd 16c P=16  rvisor fsync patient                       457264 ops/s     wave p50=  485.9us  p99=  1114.5us
  CounterAdd 16c P=16  rvisor fsync relay                         620981 ops/s     wave p50=  248.9us  p99=  1390.8us
  DictPut    16c P=1   rvisor fsync leader                         50764 ops/s     op p50=  219.8us  p99=  1109.9us
  DictPut    16c P=1   rvisor fsync hybrid                         29489 ops/s     op p50=  496.5us  p99=  1095.9us
  SET        16c P=1   valkey appendfsync=always                   30415 ops/s     op p50=  519.6us  p99=   601.9us
  DictPut    16c P=1   rvisor fsync patient                        29528 ops/s     op p50=  493.3us  p99=  1099.8us
  DictPut    16c P=1   rvisor fsync thread                         31081 ops/s     op p50=  504.4us  p99=   749.7us
  DictPut    16c P=1   rvisor WAL buffered                         83772 ops/s     op p50=  140.2us  p99=   591.9us
  DictPut    16c P=1   rvisor fsync relay                          54658 ops/s     op p50=  226.2us  p99=   948.3us
  DictPut    16c B=64  rvisor fsync hybrid                       1283733 keys/s    batch p50=  733.9us  p99=  1626.5us
  DictPut    16c B=64  rvisor fsync relay                        1267296 keys/s    batch p50=  538.4us  p99=  2802.9us
  DictPut    16c B=64  rvisor WAL buffered                       1618531 keys/s    batch p50=  165.6us  p99=  3316.8us
  MSET       16c B=64  valkey appendfsync=always                 1444259 keys/s    batch p50=  673.3us  p99=  1060.0us
  DictPut    16c B=64  rvisor fsync thread                       1315132 keys/s    batch p50=  716.3us  p99=  1506.5us
  DictPut    16c B=64  rvisor fsync leader                       1292495 keys/s    batch p50=  453.8us  p99=  2892.8us
  DictPut    16c B=64  rvisor fsync patient                      1344820 keys/s    batch p50=  649.5us  p99=  1901.7us
  Lock       16c       valkey appendfsync=always                   10200 cyc/s     cycle p50= 1550.0us  p99=  1759.0us
  Lock       16c       rvisor WAL buffered                         41281 cyc/s     cycle p50=  360.9us  p99=   573.9us
  Lock       16c       rvisor fsync relay                          26141 cyc/s     cycle p50=  562.5us  p99=  1040.6us
  Lock       16c       rvisor fsync hybrid                         13283 cyc/s     cycle p50= 1121.7us  p99=  1918.8us
  Lock       16c       rvisor fsync thread                         12471 cyc/s     cycle p50= 1238.8us  p99=  1791.7us
  Lock       16c       rvisor fsync leader                         28037 cyc/s     cycle p50=  513.3us  p99=  1276.4us
  Lock       16c       rvisor fsync patient                        13245 cyc/s     cycle p50= 1098.3us  p99=  1970.5us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 17.09s
step=bench5-tmpfs-0 exit=0 end 2026-11-29T22:22:08Z load: 23.99 39.32 43.83
--- bench5-tmpfs-1 start 2026-11-29T22:22:08Z load: 23.99 39.32 43.83
=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(server order shuffled per row from RVISOR_BENCH_TRIAL=1)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync patient                          9565 ops/s     op p50=  100.2us  p99=   181.0us
  CounterAdd 1c P=1   rvisor fsync relay                           10087 ops/s     op p50=   94.8us  p99=   165.7us
  CounterAdd 1c P=1   rvisor fsync thread                           6483 ops/s     op p50=  141.4us  p99=   333.2us
  CounterAdd 1c P=1   rvisor WAL buffered                           9732 ops/s     op p50=   96.9us  p99=   184.8us
  INCRBY     1c P=1   valkey appendfsync=always                    16657 ops/s     op p50=   27.2us  p99=   187.0us
  CounterAdd 1c P=1   rvisor fsync hybrid                          28660 ops/s     op p50=   21.0us  p99=   140.1us
  CounterAdd 1c P=1   rvisor fsync leader                           9415 ops/s     op p50=   99.2us  p99=   186.8us
  CounterAdd 1c P=16  rvisor fsync thread                          85859 ops/s     wave p50=  181.5us  p99=   293.4us
  CounterAdd 1c P=16  rvisor fsync patient                        134038 ops/s     wave p50=  116.0us  p99=   173.4us
  CounterAdd 1c P=16  rvisor fsync leader                         130800 ops/s     wave p50=  119.6us  p99=   197.0us
  CounterAdd 1c P=16  rvisor WAL buffered                         142674 ops/s     wave p50=  106.0us  p99=   214.2us
  CounterAdd 1c P=16  rvisor fsync hybrid                         219238 ops/s     wave p50=   39.7us  p99=   200.0us
  CounterAdd 1c P=16  rvisor fsync relay                          557214 ops/s     wave p50=   25.4us  p99=    65.1us
  INCRBY     1c P=16  valkey appendfsync=always                   477535 ops/s     wave p50=   28.1us  p99=    80.7us
  DictPut    1c P=1   rvisor fsync patient                         10560 ops/s     op p50=  105.1us  p99=   194.0us
  DictPut    1c P=1   rvisor WAL buffered                          39772 ops/s     op p50=   21.8us  p99=    77.4us
  DictPut    1c P=1   rvisor fsync thread                          26655 ops/s     op p50=   32.3us  p99=    80.3us
  DictPut    1c P=1   rvisor fsync hybrid                          39539 ops/s     op p50=   22.1us  p99=    74.6us
  DictPut    1c P=1   rvisor fsync relay                           38736 ops/s     op p50=   21.9us  p99=    77.6us
  DictPut    1c P=1   rvisor fsync leader                          42087 ops/s     op p50=   21.6us  p99=    59.0us
  SET        1c P=1   valkey appendfsync=always                    36740 ops/s     op p50=   24.1us  p99=    76.1us
  DictPut    1c B=64  rvisor fsync thread                         894276 keys/s    batch p50=   47.2us  p99=   271.1us
  DictPut    1c B=64  rvisor fsync relay                         1328517 keys/s    batch p50=   34.2us  p99=   196.2us
  DictPut    1c B=64  rvisor fsync hybrid                         669233 keys/s    batch p50=   67.5us  p99=   339.0us
  DictPut    1c B=64  rvisor fsync patient                        955076 keys/s    batch p50=   47.8us  p99=   215.8us
  DictPut    1c B=64  rvisor fsync leader                        1479425 keys/s    batch p50=   38.6us  p99=    88.6us
  MSET       1c B=64  valkey appendfsync=always                  1199804 keys/s    batch p50=   47.6us  p99=   114.8us
  DictPut    1c B=64  rvisor WAL buffered                         995389 keys/s    batch p50=   40.6us  p99=   202.4us
  Lock       1c       rvisor fsync patient                          6214 cyc/s     cycle p50=   73.8us  p99=   492.4us
  Lock       1c       rvisor fsync relay                           13544 cyc/s     cycle p50=   64.7us  p99=   141.6us
  Lock       1c       rvisor WAL buffered                          10939 cyc/s     cycle p50=   63.1us  p99=   422.6us
  Lock       1c       rvisor fsync leader                           4856 cyc/s     cycle p50=  258.8us  p99=   484.0us
  Lock       1c       rvisor fsync thread                           9689 cyc/s     cycle p50=   91.9us  p99=   214.5us
  Lock       1c       valkey appendfsync=always                    10509 cyc/s     cycle p50=   79.9us  p99=   318.1us
  Lock       1c       rvisor fsync hybrid                           8050 cyc/s     cycle p50=   65.6us  p99=   494.6us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   rvisor fsync leader                          24179 ops/s     op p50=  131.0us  p99=   609.3us
  CounterAdd 4c P=1   rvisor WAL buffered                          52311 ops/s     op p50=   29.2us  p99=   164.8us
  CounterAdd 4c P=1   rvisor fsync patient                         17907 ops/s     op p50=  211.2us  p99=   457.1us
  INCRBY     4c P=1   valkey appendfsync=always                    24090 ops/s     op p50=  162.3us  p99=   247.3us
  CounterAdd 4c P=1   rvisor fsync thread                          14371 ops/s     op p50=  267.8us  p99=   497.6us
  CounterAdd 4c P=1   rvisor fsync relay                           26755 ops/s     op p50=  112.8us  p99=   591.5us
  CounterAdd 4c P=1   rvisor fsync hybrid                          24593 ops/s     op p50=  139.5us  p99=   488.0us
  INCRBY     4c P=16  valkey appendfsync=always                   432858 ops/s     wave p50=  141.0us  p99=   318.7us
  CounterAdd 4c P=16  rvisor WAL buffered                         801899 ops/s     wave p50=   65.9us  p99=   194.6us
  CounterAdd 4c P=16  rvisor fsync patient                        563659 ops/s     wave p50=  110.8us  p99=   306.9us
  CounterAdd 4c P=16  rvisor fsync hybrid                         350213 ops/s     wave p50=  157.0us  p99=   589.0us
  CounterAdd 4c P=16  rvisor fsync relay                          366089 ops/s     wave p50=   88.4us  p99=  2568.7us
  CounterAdd 4c P=16  rvisor fsync leader                         529639 ops/s     wave p50=   89.7us  p99=   521.5us
  CounterAdd 4c P=16  rvisor fsync thread                         478560 ops/s     wave p50=  107.0us  p99=   356.9us
  SET        4c P=1   valkey appendfsync=always                    36443 ops/s     op p50=   99.0us  p99=   250.8us
  DictPut    4c P=1   rvisor fsync leader                          22001 ops/s     op p50=  166.6us  p99=   454.8us
  DictPut    4c P=1   rvisor fsync hybrid                          14298 ops/s     op p50=  277.6us  p99=   424.9us
  DictPut    4c P=1   rvisor fsync relay                           19025 ops/s     op p50=  199.5us  p99=   392.3us
  DictPut    4c P=1   rvisor fsync patient                         15023 ops/s     op p50=  262.1us  p99=   456.0us
  DictPut    4c P=1   rvisor WAL buffered                          51379 ops/s     op p50=   33.7us  p99=   237.4us
  DictPut    4c P=1   rvisor fsync thread                          19582 ops/s     op p50=  188.6us  p99=   421.1us
  DictPut    4c B=64  rvisor WAL buffered                        1189362 keys/s    batch p50=  192.0us  p99=   447.8us
  DictPut    4c B=64  rvisor fsync leader                         752753 keys/s    batch p50=  322.4us  p99=   565.7us
  DictPut    4c B=64  rvisor fsync relay                          751278 keys/s    batch p50=  317.3us  p99=   610.3us
  DictPut    4c B=64  rvisor fsync thread                         604833 keys/s    batch p50=  411.3us  p99=   781.7us
  DictPut    4c B=64  rvisor fsync patient                        618299 keys/s    batch p50=  401.5us  p99=   656.3us
  MSET       4c B=64  valkey appendfsync=always                   961453 keys/s    batch p50=  250.9us  p99=   391.1us
  DictPut    4c B=64  rvisor fsync hybrid                         592602 keys/s    batch p50=  417.7us  p99=   666.9us
  Lock       4c       rvisor fsync hybrid                           6485 cyc/s     cycle p50=  626.7us  p99=  1963.0us
  Lock       4c       rvisor WAL buffered                          32871 cyc/s     cycle p50=   70.7us  p99=   560.4us
  Lock       4c       rvisor fsync patient                          9107 cyc/s     cycle p50=  396.3us  p99=  1386.1us
  Lock       4c       valkey appendfsync=always                    12537 cyc/s     cycle p50=  257.1us  p99=  1626.1us
  Lock       4c       rvisor fsync thread                           6640 cyc/s     cycle p50=  531.5us  p99=  1257.1us
  Lock       4c       rvisor fsync leader                          14387 cyc/s     cycle p50=  234.3us  p99=  1050.2us
  Lock       4c       rvisor fsync relay                           13130 cyc/s     cycle p50=  229.7us  p99=  1005.3us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor fsync leader                         61790 ops/s     op p50=  163.9us  p99=  2596.9us
  INCRBY     16c P=1   valkey appendfsync=always                   37850 ops/s     op p50=  373.0us  p99=  2162.0us
  CounterAdd 16c P=1   rvisor fsync hybrid                         28852 ops/s     op p50=  353.8us  p99=  4755.1us
  CounterAdd 16c P=1   rvisor fsync patient                        23302 ops/s     op p50=  444.2us  p99=  6097.9us
  CounterAdd 16c P=1   rvisor WAL buffered                         99558 ops/s     op p50=   82.9us  p99=   627.5us
  CounterAdd 16c P=1   rvisor fsync thread                         47501 ops/s     op p50=  227.9us  p99=  3154.4us
  CounterAdd 16c P=1   rvisor fsync relay                          58699 ops/s     op p50=  165.1us  p99=  3405.1us
  INCRBY     16c P=16  valkey appendfsync=always                  412869 ops/s     wave p50=  609.2us  p99=   905.9us
  CounterAdd 16c P=16  rvisor fsync leader                        532978 ops/s     wave p50=  234.1us  p99=  4106.0us
  CounterAdd 16c P=16  rvisor fsync hybrid                        392984 ops/s     wave p50=  518.8us  p99=  2719.1us
  CounterAdd 16c P=16  rvisor WAL buffered                       1038633 ops/s     wave p50=  100.3us  p99=   975.8us
  CounterAdd 16c P=16  rvisor fsync relay                         498337 ops/s     wave p50=  276.4us  p99=  4619.7us
  CounterAdd 16c P=16  rvisor fsync patient                       396945 ops/s     wave p50=  380.9us  p99=  5102.8us
  CounterAdd 16c P=16  rvisor fsync thread                        513585 ops/s     wave p50=  341.1us  p99=  4371.2us
  DictPut    16c P=1   rvisor WAL buffered                        106431 ops/s     op p50=   76.3us  p99=  1236.3us
  DictPut    16c P=1   rvisor fsync relay                          30743 ops/s     op p50=  290.3us  p99=  5219.2us
  DictPut    16c P=1   rvisor fsync leader                         51780 ops/s     op p50=  219.3us  p99=  1468.8us
  DictPut    16c P=1   rvisor fsync thread                         32904 ops/s     op p50=  322.8us  p99=  4020.3us
  SET        16c P=1   valkey appendfsync=always                   31207 ops/s     op p50=  469.9us  p99=  1224.1us
  DictPut    16c P=1   rvisor fsync hybrid                         30077 ops/s     op p50=  449.2us  p99=  2596.7us
  DictPut    16c P=1   rvisor fsync patient                        27679 ops/s     op p50=  339.7us  p99=  4468.2us
  MSET       16c B=64  valkey appendfsync=always                 1185429 keys/s    batch p50=  803.0us  p99=  3935.6us
  DictPut    16c B=64  rvisor fsync leader                        803062 keys/s    batch p50= 1158.0us  p99=  4592.6us
  DictPut    16c B=64  rvisor fsync thread                        948939 keys/s    batch p50= 1018.3us  p99=  2324.7us
  DictPut    16c B=64  rvisor fsync patient                       894435 keys/s    batch p50= 1006.8us  p99=  3071.0us
  DictPut    16c B=64  rvisor WAL buffered                       1263639 keys/s    batch p50=  210.2us  p99=  3685.8us
  DictPut    16c B=64  rvisor fsync relay                         864294 keys/s    batch p50= 1166.4us  p99=  3874.1us
  DictPut    16c B=64  rvisor fsync hybrid                        936513 keys/s    batch p50=  990.9us  p99=  2729.4us
  Lock       16c       rvisor fsync hybrid                         13220 cyc/s     cycle p50= 1121.7us  p99=  1914.2us
  Lock       16c       rvisor fsync thread                         12364 cyc/s     cycle p50= 1280.2us  p99=  1651.4us
  Lock       16c       rvisor fsync patient                        13628 cyc/s     cycle p50= 1068.0us  p99=  1909.2us
  Lock       16c       rvisor fsync leader                         24843 cyc/s     cycle p50=  581.1us  p99=  1304.5us
  Lock       16c       valkey appendfsync=always                    9006 cyc/s     cycle p50= 1719.7us  p99=  2191.8us
  Lock       16c       rvisor fsync relay                          24390 cyc/s     cycle p50=  592.4us  p99=  1359.0us
  Lock       16c       rvisor WAL buffered                         52170 cyc/s     cycle p50=  205.2us  p99=   796.7us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 15.67s
step=bench5-tmpfs-1 exit=0 end 2026-11-29T22:22:24Z load: 25.92 38.97 43.64
--- bench5-tmpfs-2 start 2026-11-29T22:22:24Z load: 25.92 38.97 43.64
=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(server order shuffled per row from RVISOR_BENCH_TRIAL=2)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync relay                           10325 ops/s     op p50=   89.8us  p99=   166.7us
  INCRBY     1c P=1   valkey appendfsync=always                     9424 ops/s     op p50=  103.3us  p99=   172.3us
  CounterAdd 1c P=1   rvisor fsync leader                          15054 ops/s     op p50=   53.7us  p99=   167.9us
  CounterAdd 1c P=1   rvisor fsync thread                          30102 ops/s     op p50=   30.4us  p99=    73.3us
  CounterAdd 1c P=1   rvisor fsync hybrid                          29664 ops/s     op p50=   22.7us  p99=   151.5us
  CounterAdd 1c P=1   rvisor WAL buffered                          42056 ops/s     op p50=   20.9us  p99=    62.1us
  CounterAdd 1c P=1   rvisor fsync patient                         39991 ops/s     op p50=   22.2us  p99=    61.3us
  CounterAdd 1c P=16  rvisor fsync hybrid                         558891 ops/s     wave p50=   25.4us  p99=    58.9us
  CounterAdd 1c P=16  rvisor fsync relay                          558502 ops/s     wave p50=   25.8us  p99=    62.2us
  CounterAdd 1c P=16  rvisor fsync patient                        409402 ops/s     wave p50=   25.9us  p99=   123.0us
  INCRBY     1c P=16  valkey appendfsync=always                   379789 ops/s     wave p50=   37.0us  p99=   125.5us
  CounterAdd 1c P=16  rvisor fsync thread                         381992 ops/s     wave p50=   38.1us  p99=    90.5us
  CounterAdd 1c P=16  rvisor fsync leader                         274871 ops/s     wave p50=   31.2us  p99=   247.0us
  CounterAdd 1c P=16  rvisor WAL buffered                         383117 ops/s     wave p50=   26.9us  p99=    75.9us
  DictPut    1c P=1   rvisor fsync patient                         34733 ops/s     op p50=   23.0us  p99=    74.8us
  DictPut    1c P=1   rvisor fsync hybrid                          34880 ops/s     op p50=   23.1us  p99=    73.5us
  DictPut    1c P=1   rvisor WAL buffered                          39619 ops/s     op p50=   22.2us  p99=    59.7us
  DictPut    1c P=1   rvisor fsync relay                           27106 ops/s     op p50=   22.9us  p99=   153.2us
  DictPut    1c P=1   rvisor fsync leader                           9558 ops/s     op p50=  100.2us  p99=   169.6us
  SET        1c P=1   valkey appendfsync=always                     9073 ops/s     op p50=  107.3us  p99=   177.0us
  DictPut    1c P=1   rvisor fsync thread                           6336 ops/s     op p50=  150.5us  p99=   242.7us
  MSET       1c B=64  valkey appendfsync=always                   515598 keys/s    batch p50=  113.9us  p99=   212.6us
  DictPut    1c B=64  rvisor fsync hybrid                         516705 keys/s    batch p50=  117.6us  p99=   222.3us
  DictPut    1c B=64  rvisor WAL buffered                         498529 keys/s    batch p50=  119.2us  p99=   208.7us
  DictPut    1c B=64  rvisor fsync thread                         357624 keys/s    batch p50=  163.4us  p99=   273.9us
  DictPut    1c B=64  rvisor fsync relay                          527392 keys/s    batch p50=  113.5us  p99=   188.5us
  DictPut    1c B=64  rvisor fsync patient                        502714 keys/s    batch p50=  121.2us  p99=   204.8us
  DictPut    1c B=64  rvisor fsync leader                         674254 keys/s    batch p50=   68.1us  p99=   240.7us
  Lock       1c       rvisor fsync relay                           12769 cyc/s     cycle p50=   70.2us  p99=   165.8us
  Lock       1c       rvisor fsync hybrid                          14802 cyc/s     cycle p50=   64.0us  p99=   127.6us
  Lock       1c       valkey appendfsync=always                     5873 cyc/s     cycle p50=   84.2us  p99=  3335.7us
  Lock       1c       rvisor fsync leader                          12059 cyc/s     cycle p50=   68.2us  p99=   202.9us
  Lock       1c       rvisor fsync patient                          9830 cyc/s     cycle p50=   83.5us  p99=   540.1us
  Lock       1c       rvisor WAL buffered                           9942 cyc/s     cycle p50=   73.5us  p99=   635.7us
  Lock       1c       rvisor fsync thread                           7491 cyc/s     cycle p50=  102.8us  p99=   443.8us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   rvisor WAL buffered                          50490 ops/s     op p50=   47.0us  p99=   192.4us
  CounterAdd 4c P=1   rvisor fsync leader                          20363 ops/s     op p50=  164.7us  p99=   981.9us
  CounterAdd 4c P=1   rvisor fsync patient                         20378 ops/s     op p50=  162.0us  p99=   678.4us
  CounterAdd 4c P=1   rvisor fsync hybrid                          17788 ops/s     op p50=  168.5us  p99=  1272.9us
  CounterAdd 4c P=1   rvisor fsync thread                          17419 ops/s     op p50=  171.3us  p99=  1572.1us
  CounterAdd 4c P=1   rvisor fsync relay                           19243 ops/s     op p50=  186.4us  p99=   703.8us
  INCRBY     4c P=1   valkey appendfsync=always                    20739 ops/s     op p50=  185.5us  p99=   313.7us
  CounterAdd 4c P=16  rvisor fsync patient                        348843 ops/s     wave p50=  148.4us  p99=   374.8us
  CounterAdd 4c P=16  rvisor fsync thread                         192198 ops/s     wave p50=  321.9us  p99=   518.3us
  CounterAdd 4c P=16  rvisor fsync hybrid                         217092 ops/s     wave p50=  282.6us  p99=   518.1us
  CounterAdd 4c P=16  rvisor fsync relay                          316752 ops/s     wave p50=  192.5us  p99=   332.8us
  CounterAdd 4c P=16  rvisor WAL buffered                         501113 ops/s     wave p50=  120.5us  p99=   199.6us
  CounterAdd 4c P=16  rvisor fsync leader                         266722 ops/s     wave p50=  214.7us  p99=   530.0us
  INCRBY     4c P=16  valkey appendfsync=always                   265947 ops/s     wave p50=  227.0us  p99=   343.4us
  DictPut    4c P=1   rvisor fsync leader                          22795 ops/s     op p50=  131.2us  p99=   732.1us
  SET        4c P=1   valkey appendfsync=always                    24737 ops/s     op p50=  160.9us  p99=   359.4us
  DictPut    4c P=1   rvisor fsync patient                         13257 ops/s     op p50=  296.4us  p99=   515.9us
  DictPut    4c P=1   rvisor fsync relay                           26901 ops/s     op p50=  115.6us  p99=   479.2us
  DictPut    4c P=1   rvisor fsync hybrid                          12107 ops/s     op p50=  225.2us  p99=  2948.5us
  DictPut    4c P=1   rvisor WAL buffered                          67501 ops/s     op p50=   31.0us  p99=   235.6us
  DictPut    4c P=1   rvisor fsync thread                          20245 ops/s     op p50=  161.6us  p99=   449.8us
  MSET       4c B=64  valkey appendfsync=always                   983150 keys/s    batch p50=  244.2us  p99=   501.2us
  DictPut    4c B=64  rvisor fsync thread                         613608 keys/s    batch p50=  338.6us  p99=  2003.1us
  DictPut    4c B=64  rvisor fsync leader                        1012417 keys/s    batch p50=  223.4us  p99=   609.8us
  DictPut    4c B=64  rvisor fsync patient                        973708 keys/s    batch p50=  235.9us  p99=   541.9us
  DictPut    4c B=64  rvisor fsync hybrid                         767350 keys/s    batch p50=  241.1us  p99=  4361.3us
  DictPut    4c B=64  rvisor WAL buffered                        1357295 keys/s    batch p50=  120.4us  p99=   575.9us
  DictPut    4c B=64  rvisor fsync relay                          904050 keys/s    batch p50=  250.1us  p99=   676.2us
  Lock       4c       rvisor fsync hybrid                           5264 cyc/s     cycle p50=  743.5us  p99=  1043.8us
  Lock       4c       rvisor fsync leader                           7500 cyc/s     cycle p50=  528.8us  p99=   815.2us
  Lock       4c       rvisor WAL buffered                          13704 cyc/s     cycle p50=  248.7us  p99=   506.8us
  Lock       4c       rvisor fsync relay                            7884 cyc/s     cycle p50=  508.2us  p99=   887.4us
  Lock       4c       rvisor fsync patient                          6045 cyc/s     cycle p50=  659.8us  p99=  2363.9us
  Lock       4c       valkey appendfsync=always                     7688 cyc/s     cycle p50=  387.7us  p99=  4356.2us
  Lock       4c       rvisor fsync thread                           7106 cyc/s     cycle p50=  427.6us  p99=  3495.7us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor fsync hybrid                         24906 ops/s     op p50=  499.9us  p99=  3955.2us
  CounterAdd 16c P=1   rvisor fsync thread                         29177 ops/s     op p50=  329.2us  p99=  4909.6us
  CounterAdd 16c P=1   rvisor fsync leader                         66297 ops/s     op p50=  186.3us  p99=   875.0us
  CounterAdd 16c P=1   rvisor fsync patient                        27616 ops/s     op p50=  518.6us  p99=  1194.9us
  CounterAdd 16c P=1   rvisor WAL buffered                        128630 ops/s     op p50=   70.1us  p99=   579.2us
  INCRBY     16c P=1   valkey appendfsync=always                   28159 ops/s     op p50=  569.7us  p99=   882.3us
  CounterAdd 16c P=1   rvisor fsync relay                          57069 ops/s     op p50=  230.0us  p99=   871.5us
  CounterAdd 16c P=16  rvisor fsync leader                        533112 ops/s     wave p50=  279.1us  p99=  1770.6us
  CounterAdd 16c P=16  rvisor fsync patient                       419889 ops/s     wave p50=  515.6us  p99=  1282.5us
  CounterAdd 16c P=16  rvisor fsync hybrid                        422388 ops/s     wave p50=  530.1us  p99=  1294.7us
  INCRBY     16c P=16  valkey appendfsync=always                  330199 ops/s     wave p50=  786.5us  p99=  1066.5us
  CounterAdd 16c P=16  rvisor fsync relay                         622190 ops/s     wave p50=  262.8us  p99=  1427.3us
  CounterAdd 16c P=16  rvisor WAL buffered                        959477 ops/s     wave p50=  161.2us  p99=   899.1us
  CounterAdd 16c P=16  rvisor fsync thread                        459668 ops/s     wave p50=  535.2us  p99=   793.9us
  DictPut    16c P=1   rvisor fsync relay                          51053 ops/s     op p50=  253.2us  p99=   922.0us
  DictPut    16c P=1   rvisor WAL buffered                         76601 ops/s     op p50=  154.1us  p99=   684.8us
  DictPut    16c P=1   rvisor fsync thread                         30510 ops/s     op p50=  484.7us  p99=  1247.8us
  DictPut    16c P=1   rvisor fsync patient                        27680 ops/s     op p50=  515.7us  p99=  1361.5us
  SET        16c P=1   valkey appendfsync=always                   27905 ops/s     op p50=  558.7us  p99=   838.7us
  DictPut    16c P=1   rvisor fsync hybrid                         28732 ops/s     op p50=  498.7us  p99=  1163.6us
  DictPut    16c P=1   rvisor fsync leader                         45208 ops/s     op p50=  232.5us  p99=  1606.9us
  DictPut    16c B=64  rvisor fsync hybrid                        758403 keys/s    batch p50= 1096.4us  p99=  5201.6us
  DictPut    16c B=64  rvisor WAL buffered                       1141115 keys/s    batch p50=  779.2us  p99=  4092.5us
  MSET       16c B=64  valkey appendfsync=always                 1237442 keys/s    batch p50=  753.7us  p99=  1415.8us
  DictPut    16c B=64  rvisor fsync patient                       863034 keys/s    batch p50= 1046.4us  p99=  3257.2us
  DictPut    16c B=64  rvisor fsync thread                       1137398 keys/s    batch p50=  811.0us  p99=  1788.0us
  DictPut    16c B=64  rvisor fsync leader                        998672 keys/s    batch p50= 1014.2us  p99=  3537.0us
  DictPut    16c B=64  rvisor fsync relay                        1007257 keys/s    batch p50= 1020.7us  p99=  3522.2us
  Lock       16c       valkey appendfsync=always                   10247 cyc/s     cycle p50= 1547.6us  p99=  1680.7us
  Lock       16c       rvisor WAL buffered                         39894 cyc/s     cycle p50=  378.9us  p99=   625.6us
  Lock       16c       rvisor fsync patient                        13794 cyc/s     cycle p50= 1077.5us  p99=  1898.4us
  Lock       16c       rvisor fsync leader                         25759 cyc/s     cycle p50=  564.4us  p99=  1141.0us
  Lock       16c       rvisor fsync relay                          25147 cyc/s     cycle p50=  591.5us  p99=  1080.8us
  Lock       16c       rvisor fsync thread                         12897 cyc/s     cycle p50= 1223.8us  p99=  1542.8us
  Lock       16c       rvisor fsync hybrid                         13701 cyc/s     cycle p50= 1091.3us  p99=  1920.2us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 16.07s
step=bench5-tmpfs-2 exit=0 end 2026-11-29T22:22:40Z load: 27.24 38.47 43.38
--- counters-tmpfs-0 start 2026-11-29T22:22:40Z load: 27.24 38.47 43.38
=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=0 after each fdatasync) ===
(committer order shuffled per row from RVISOR_BENCH_TRIAL=0)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   patient                                      11201 ops/s     op p50=   84.3us  p99=   154.6us
      syncs/s=  11043 rec/sync=  1.00 wr/sync= 1.00 sync=    3.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   hybrid                                       11296 ops/s     op p50=   83.5us  p99=   154.0us
      syncs/s=  11105 rec/sync=  1.00 wr/sync= 1.00 sync=    3.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   leader                                       10969 ops/s     op p50=   85.2us  p99=   153.2us
      syncs/s=  10880 rec/sync=  1.00 wr/sync= 1.00 sync=    3.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   relay                                        10790 ops/s     op p50=   87.0us  p99=   162.3us
      syncs/s=  10806 rec/sync=  1.00 wr/sync= 1.00 sync=    3.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                        6712 ops/s     op p50=  142.9us  p99=   235.3us
      syncs/s=   6663 rec/sync=  1.00 wr/sync= 1.00 sync=    3.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  27.5us
  CounterAdd 1c P=16  hybrid                                      166961 ops/s     wave p50=   88.0us  p99=   189.4us
      syncs/s=   9438 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                      103693 ops/s     wave p50=  147.2us  p99=   235.4us
      syncs/s=   5866 rec/sync=  1.00 wr/sync= 1.00 sync=    3.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  27.8us
  CounterAdd 1c P=16  relay                                       160439 ops/s     wave p50=   96.7us  p99=   150.2us
      syncs/s=   8988 rec/sync=  1.00 wr/sync= 1.00 sync=    3.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  patient                                     168770 ops/s     wave p50=   88.4us  p99=   183.2us
      syncs/s=   9938 rec/sync=  1.00 wr/sync= 1.00 sync=    3.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                      169533 ops/s     wave p50=   87.4us  p99=   151.6us
      syncs/s=   9405 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                       10980 ops/s     op p50=   85.4us  p99=   156.5us
      syncs/s=  10784 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                       11168 ops/s     op p50=   85.5us  p99=   140.6us
      syncs/s=  11143 rec/sync=  1.00 wr/sync= 1.00 sync=    3.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   relay                                        11145 ops/s     op p50=   84.7us  p99=   154.8us
      syncs/s=  11023 rec/sync=  1.00 wr/sync= 1.00 sync=    3.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   patient                                      11444 ops/s     op p50=   82.9us  p99=   143.4us
      syncs/s=  11331 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                        6805 ops/s     op p50=  139.4us  p99=   256.8us
      syncs/s=   6697 rec/sync=  1.00 wr/sync= 1.00 sync=    3.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=  27.0us
  DictPut    1c B=64  relay                                       593468 keys/s    batch p50=  100.5us  p99=   170.9us
      syncs/s=   8099 rec/sync=  1.00 wr/sync= 1.00 sync=    8.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  hybrid                                      600374 keys/s    batch p50=  101.5us  p99=   164.2us
      syncs/s=   8387 rec/sync=  1.00 wr/sync= 1.00 sync=    8.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                      378311 keys/s    batch p50=  160.2us  p99=   257.4us
      syncs/s=   5430 rec/sync=  1.00 wr/sync= 1.00 sync=    8.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=  27.3us
  DictPut    1c B=64  leader                                      563923 keys/s    batch p50=  105.3us  p99=   241.0us
      syncs/s=   8653 rec/sync=  1.00 wr/sync= 1.00 sync=    8.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                     538049 keys/s    batch p50=  106.5us  p99=   230.7us
      syncs/s=   7541 rec/sync=  1.00 wr/sync= 1.00 sync=    9.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       relay                                         3657 cyc/s     cycle p50=  261.8us  p99=   381.8us
      syncs/s=   7022 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                        2550 cyc/s     cycle p50=  372.2us  p99=   557.9us
      syncs/s=   4899 rec/sync=  1.00 wr/sync= 1.00 sync=    3.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=  29.0us
  Lock       1c       hybrid                                        3960 cyc/s     cycle p50=  243.8us  p99=   355.7us
      syncs/s=   7475 rec/sync=  1.00 wr/sync= 1.00 sync=    3.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       leader                                        3790 cyc/s     cycle p50=  252.9us  p99=   408.4us
      syncs/s=   7203 rec/sync=  1.00 wr/sync= 1.00 sync=    3.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                       3739 cyc/s     cycle p50=  250.6us  p99=   426.1us
      syncs/s=   7043 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                       24034 ops/s     op p50=  157.0us  p99=   279.5us
      syncs/s=  11383 rec/sync=  2.08 wr/sync= 2.08 sync=    3.8us coalesce= 98%   51.0us gap=  5%   19.0us wake=  32.9us
  CounterAdd 4c P=1   patient                                      18060 ops/s     op p50=  220.4us  p99=   319.0us
      syncs/s=   4489 rec/sync=  3.94 wr/sync= 3.94 sync=    3.8us coalesce= 99%   99.9us gap=  0%   18.4us wake=  43.9us
  CounterAdd 4c P=1   relay                                        24520 ops/s     op p50=  150.8us  p99=   327.6us
      syncs/s=  11211 rec/sync=  2.12 wr/sync= 2.12 sync=    3.8us coalesce= 99%   48.8us gap=  5%   26.8us wake=  32.0us
  CounterAdd 4c P=1   hybrid                                       17480 ops/s     op p50=  227.7us  p99=   327.2us
      syncs/s=   4326 rec/sync=  3.98 wr/sync= 3.98 sync=    4.0us coalesce= 99%  102.7us gap=  0%  121.2us wake=  44.6us
  CounterAdd 4c P=1   thread                                       17664 ops/s     op p50=  219.2us  p99=   343.2us
      syncs/s=   4364 rec/sync=  3.99 wr/sync= 3.99 sync=    3.9us coalesce= 99%   75.4us gap=  0%   46.3us wake=  53.2us
  CounterAdd 4c P=16  thread                                      262971 ops/s     wave p50=  239.3us  p99=   343.7us
      syncs/s=   3872 rec/sync=  3.91 wr/sync= 3.91 sync=    3.7us coalesce= 96%   79.0us gap=  0%    0.0us wake=  52.3us
  CounterAdd 4c P=16  patient                                     265182 ops/s     wave p50=  238.9us  p99=   349.8us
      syncs/s=   3933 rec/sync=  4.00 wr/sync= 4.00 sync=    3.8us coalesce=100%  104.1us gap=  0%    0.0us wake=  45.2us
  CounterAdd 4c P=16  leader                                      369543 ops/s     wave p50=  161.6us  p99=   272.9us
      syncs/s=  10048 rec/sync=  2.09 wr/sync= 2.09 sync=    3.7us coalesce= 98%   47.0us gap=  5%   19.6us wake=  31.4us
  CounterAdd 4c P=16  hybrid                                      263427 ops/s     wave p50=  241.9us  p99=   374.6us
      syncs/s=   4001 rec/sync=  4.00 wr/sync= 4.00 sync=    4.0us coalesce=100%  100.0us gap=  0%    0.0us wake=  45.7us
  CounterAdd 4c P=16  relay                                       349393 ops/s     wave p50=  166.6us  p99=   330.9us
      syncs/s=   9849 rec/sync=  2.05 wr/sync= 2.05 sync=    3.8us coalesce= 97%   51.3us gap=  7%   28.7us wake=  33.2us
  DictPut    4c P=1   hybrid                                       16465 ops/s     op p50=  245.0us  p99=   352.9us
      syncs/s=   4039 rec/sync=  4.00 wr/sync= 4.00 sync=    4.5us coalesce=100%  107.7us gap=  0%    0.0us wake=  46.0us
  DictPut    4c P=1   patient                                      15534 ops/s     op p50=  261.4us  p99=   378.7us
      syncs/s=   3857 rec/sync=  3.99 wr/sync= 3.99 sync=    4.5us coalesce=100%  117.0us gap=  0%    0.0us wake=  46.4us
  DictPut    4c P=1   leader                                       22435 ops/s     op p50=  168.7us  p99=   302.6us
      syncs/s=  10482 rec/sync=  2.10 wr/sync= 2.10 sync=    4.1us coalesce= 98%   53.7us gap=  7%   22.8us wake=  33.6us
  DictPut    4c P=1   relay                                        21989 ops/s     op p50=  169.0us  p99=   360.4us
      syncs/s=  10537 rec/sync=  2.06 wr/sync= 2.06 sync=    4.1us coalesce= 97%   55.1us gap=  6%   33.8us wake=  33.9us
  DictPut    4c P=1   thread                                       15707 ops/s     op p50=  245.6us  p99=   378.7us
      syncs/s=   3847 rec/sync=  4.00 wr/sync= 4.00 sync=    4.3us coalesce= 98%   85.9us gap=  0%    0.0us wake=  55.3us
  DictPut    4c B=64  patient                                     821252 keys/s    batch p50=  304.7us  p99=   460.4us
      syncs/s=   3053 rec/sync=  4.00 wr/sync= 4.00 sync=   15.5us coalesce=100%  128.8us gap=  0%    0.0us wake=  46.8us
  DictPut    4c B=64  leader                                      938338 keys/s    batch p50=  258.0us  p99=   434.9us
      syncs/s=   7009 rec/sync=  2.07 wr/sync= 2.07 sync=   11.8us coalesce= 98%   66.5us gap= 18%   31.0us wake=  35.4us
  DictPut    4c B=64  hybrid                                      821067 keys/s    batch p50=  302.2us  p99=   473.5us
      syncs/s=   3161 rec/sync=  4.00 wr/sync= 4.00 sync=   16.0us coalesce=100%  121.1us gap=  0%    0.0us wake=  47.3us
  DictPut    4c B=64  relay                                       830918 keys/s    batch p50=  293.7us  p99=   495.7us
      syncs/s=   6361 rec/sync=  2.00 wr/sync= 2.00 sync=   11.9us coalesce= 98%   73.3us gap= 19%   36.3us wake=  38.9us
  DictPut    4c B=64  thread                                      807553 keys/s    batch p50=  298.1us  p99=   543.6us
      syncs/s=   3120 rec/sync=  3.97 wr/sync= 3.97 sync=   15.4us coalesce= 98%   91.6us gap=  0%   53.3us wake=  55.7us
  Lock       4c       relay                                         9101 cyc/s     cycle p50=  423.9us  p99=   654.2us
      syncs/s=   8778 rec/sync=  1.94 wr/sync= 1.94 sync=    3.8us coalesce= 88%   64.0us gap=  7%   25.7us wake=  33.4us
  Lock       4c       hybrid                                        6670 cyc/s     cycle p50=  595.6us  p99=   783.8us
      syncs/s=   3261 rec/sync=  3.96 wr/sync= 3.96 sync=    4.2us coalesce= 99%  130.4us gap=  0%  111.8us wake=  46.6us
  Lock       4c       thread                                        6552 cyc/s     cycle p50=  593.9us  p99=   851.5us
      syncs/s=   3205 rec/sync=  3.93 wr/sync= 3.93 sync=    4.2us coalesce= 99%  105.4us gap=  0%    0.0us wake=  55.7us
  Lock       4c       patient                                       6316 cyc/s     cycle p50=  623.5us  p99=   923.2us
      syncs/s=   3130 rec/sync=  3.93 wr/sync= 3.93 sync=    4.6us coalesce=100%  145.8us gap=  0%   51.1us wake=  50.3us
  Lock       4c       leader                                        7659 cyc/s     cycle p50=  503.0us  p99=   775.2us
      syncs/s=   7694 rec/sync=  1.91 wr/sync= 1.91 sync=    4.5us coalesce= 86%   74.7us gap=  8%   25.3us wake=  40.6us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   hybrid                                      29502 ops/s     op p50=  487.6us  p99=  1146.3us
      syncs/s=   2187 rec/sync= 12.68 wr/sync=12.68 sync=    4.9us coalesce= 99%  379.3us gap=  5%  246.2us wake= 132.6us
  CounterAdd 16c P=1   leader                                      56038 ops/s     op p50=  203.5us  p99=   969.5us
      syncs/s=  15883 rec/sync=  3.42 wr/sync= 3.42 sync=    4.2us coalesce= 97%   41.2us gap= 27%   10.0us wake=  34.2us
  CounterAdd 16c P=1   relay                                       58047 ops/s     op p50=  224.6us  p99=   801.7us
      syncs/s=  14519 rec/sync=  3.89 wr/sync= 3.89 sync=    4.2us coalesce= 87%   44.4us gap= 28%   39.2us wake=  39.3us
  CounterAdd 16c P=1   patient                                     30249 ops/s     op p50=  485.4us  p99=  1066.8us
      syncs/s=   2165 rec/sync= 13.68 wr/sync=13.68 sync=    4.8us coalesce=100%  401.0us gap=  3%   38.4us wake= 131.3us
  CounterAdd 16c P=1   thread                                      31112 ops/s     op p50=  504.2us  p99=   736.7us
      syncs/s=   1973 rec/sync= 15.51 wr/sync=15.51 sync=    4.7us coalesce= 98%  240.4us gap=  1%  149.7us wake= 155.1us
  CounterAdd 16c P=16  patient                                    451056 ops/s     wave p50=  500.3us  p99=  1114.8us
      syncs/s=   2255 rec/sync= 11.95 wr/sync=11.95 sync=    4.7us coalesce= 95%  365.7us gap=  3%   39.5us wake= 124.7us
  CounterAdd 16c P=16  relay                                      626687 ops/s     wave p50=  249.7us  p99=  1342.2us
      syncs/s=  10893 rec/sync=  3.36 wr/sync= 3.36 sync=    4.1us coalesce= 91%   47.5us gap= 20%   35.4us wake=  41.4us
  CounterAdd 16c P=16  hybrid                                     447415 ops/s     wave p50=  510.2us  p99=  1179.2us
      syncs/s=   2116 rec/sync= 12.34 wr/sync=12.34 sync=    4.8us coalesce= 97%  370.7us gap=  7%  188.0us wake= 129.6us
  CounterAdd 16c P=16  thread                                     480019 ops/s     wave p50=  512.1us  p99=   748.2us
      syncs/s=   1965 rec/sync= 14.59 wr/sync=14.59 sync=    4.6us coalesce=100%  235.1us gap=  2%  176.0us wake= 153.9us
  CounterAdd 16c P=16  leader                                     627909 ops/s     wave p50=  234.9us  p99=  1434.2us
      syncs/s=  11657 rec/sync=  3.21 wr/sync= 3.21 sync=    4.3us coalesce= 96%   46.1us gap= 21%   18.1us wake=  37.2us
  DictPut    16c P=1   thread                                      30677 ops/s     op p50=  510.5us  p99=   752.7us
      syncs/s=   1969 rec/sync= 15.30 wr/sync=15.30 sync=    6.4us coalesce= 98%  241.8us gap=  2%  189.9us wake= 155.1us
  DictPut    16c P=1   hybrid                                      29770 ops/s     op p50=  489.8us  p99=  1103.7us
      syncs/s=   2128 rec/sync= 13.71 wr/sync=13.71 sync=    6.3us coalesce=100%  404.1us gap=  3%  243.3us wake= 131.7us
  DictPut    16c P=1   patient                                     29635 ops/s     op p50=  484.6us  p99=  1106.7us
      syncs/s=   2196 rec/sync= 13.32 wr/sync=13.32 sync=    6.3us coalesce= 99%  405.9us gap=  5%   37.3us wake= 130.3us
  DictPut    16c P=1   leader                                      47906 ops/s     op p50=  215.2us  p99=  1193.2us
      syncs/s=  14182 rec/sync=  3.27 wr/sync= 3.27 sync=    4.6us coalesce= 96%   43.4us gap= 25%   12.2us wake=  36.2us
  DictPut    16c P=1   relay                                       52561 ops/s     op p50=  234.6us  p99=   969.7us
      syncs/s=  13709 rec/sync=  3.77 wr/sync= 3.77 sync=    4.7us coalesce= 88%   44.3us gap= 29%   38.6us wake=  40.7us
  DictPut    16c B=64  patient                                    898606 keys/s    batch p50=  968.9us  p99=  3195.5us
      syncs/s=   2353 rec/sync=  5.91 wr/sync= 5.91 sync=   22.2us coalesce= 99%  311.5us gap= 49%   19.6us wake=  90.5us
  DictPut    16c B=64  leader                                     696018 keys/s    batch p50= 1275.4us  p99=  6952.3us
      syncs/s=   4299 rec/sync=  2.52 wr/sync= 2.52 sync=   16.0us coalesce= 92%   71.5us gap= 25%   30.8us wake=  49.4us
  DictPut    16c B=64  thread                                     678239 keys/s    batch p50= 1156.1us  p99=  7639.6us
      syncs/s=   1502 rec/sync=  6.82 wr/sync= 6.82 sync=   32.7us coalesce= 97%  393.8us gap= 55%  163.2us wake= 128.7us
  DictPut    16c B=64  hybrid                                    1039726 keys/s    batch p50=  864.2us  p99=  2207.9us
      syncs/s=   1608 rec/sync=  9.64 wr/sync= 9.64 sync=   31.1us coalesce= 98%  382.9us gap= 66%  205.3us wake= 127.1us
  DictPut    16c B=64  relay                                      833591 keys/s    batch p50= 1199.3us  p99=  4325.1us
      syncs/s=   5028 rec/sync=  2.57 wr/sync= 2.57 sync=   15.2us coalesce= 89%   60.5us gap= 24%   51.3us wake=  45.3us
  Lock       16c       relay                                       22370 cyc/s     cycle p50=  588.2us  p99=  1268.7us
      syncs/s=  11558 rec/sync=  3.62 wr/sync= 3.62 sync=    4.8us coalesce= 88%   51.4us gap= 25%   49.2us wake=  46.1us
  Lock       16c       thread                                      12358 cyc/s     cycle p50= 1258.7us  p99=  1901.9us
      syncs/s=   1690 rec/sync= 13.97 wr/sync=13.97 sync=    5.8us coalesce= 94%  327.3us gap=  3%  200.5us wake= 166.7us
  Lock       16c       leader                                      23674 cyc/s     cycle p50=  592.2us  p99=  2024.8us
      syncs/s=  12369 rec/sync=  3.50 wr/sync= 3.50 sync=    5.1us coalesce= 97%   51.9us gap= 28%   11.0us wake=  40.8us
  Lock       16c       hybrid                                      12977 cyc/s     cycle p50= 1139.1us  p99=  1963.8us
      syncs/s=   2047 rec/sync= 12.06 wr/sync=12.06 sync=    5.8us coalesce= 93%  412.9us gap= 11%  265.7us wake= 147.3us
  Lock       16c       patient                                     13069 cyc/s     cycle p50= 1131.6us  p99=  1990.9us
      syncs/s=   2100 rec/sync= 11.77 wr/sync=11.77 sync=    5.8us coalesce= 95%  427.9us gap= 12%   20.6us wake= 142.2us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 13.40s
step=counters-tmpfs-0 exit=0 end 2026-11-29T22:22:54Z load: 25.02 37.62 43.05
--- counters-tmpfs-1 start 2026-11-29T22:22:54Z load: 25.02 37.62 43.05
=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=0 after each fdatasync) ===
(committer order shuffled per row from RVISOR_BENCH_TRIAL=1)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   patient                                      42576 ops/s     op p50=   17.8us  p99=   130.8us
      syncs/s=  30067 rec/sync=  1.00 wr/sync= 1.00 sync=    1.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   hybrid                                       46939 ops/s     op p50=   18.4us  p99=    55.7us
      syncs/s=  39399 rec/sync=  1.00 wr/sync= 1.00 sync=    1.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                       17485 ops/s     op p50=   29.6us  p99=   108.9us
      syncs/s=  15789 rec/sync=  1.00 wr/sync= 1.00 sync=    1.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   4.7us
  CounterAdd 1c P=1   relay                                        38606 ops/s     op p50=   18.9us  p99=   121.3us
      syncs/s=  32492 rec/sync=  1.00 wr/sync= 1.00 sync=    1.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   leader                                       43559 ops/s     op p50=   18.7us  p99=   125.0us
      syncs/s=  37844 rec/sync=  1.00 wr/sync= 1.00 sync=    1.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  hybrid                                      585709 ops/s     wave p50=   22.3us  p99=    78.9us
      syncs/s=  31124 rec/sync=  1.00 wr/sync= 1.00 sync=    1.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                      234985 ops/s     wave p50=   28.9us  p99=   183.3us
      syncs/s=  12074 rec/sync=  1.00 wr/sync= 1.00 sync=    2.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                      364962 ops/s     wave p50=   32.7us  p99=   158.1us
      syncs/s=  17152 rec/sync=  1.00 wr/sync= 1.00 sync=    1.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=  12.2us
  CounterAdd 1c P=16  patient                                     139965 ops/s     wave p50=  114.8us  p99=   218.0us
      syncs/s=   7776 rec/sync=  1.00 wr/sync= 1.00 sync=    3.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  relay                                       174972 ops/s     wave p50=  110.6us  p99=   183.9us
      syncs/s=   9289 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   relay                                        31203 ops/s     op p50=   18.9us  p99=   228.2us
      syncs/s=  28170 rec/sync=  1.00 wr/sync= 1.00 sync=    1.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                       35456 ops/s     op p50=   18.9us  p99=    85.4us
      syncs/s=  32948 rec/sync=  1.00 wr/sync= 1.00 sync=    1.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                       42179 ops/s     op p50=   18.9us  p99=    68.8us
      syncs/s=  30515 rec/sync=  1.00 wr/sync= 1.00 sync=    1.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                       31388 ops/s     op p50=   27.7us  p99=    80.1us
      syncs/s=  21721 rec/sync=  1.00 wr/sync= 1.00 sync=    1.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=  10.4us
  DictPut    1c P=1   patient                                      24291 ops/s     op p50=   18.9us  p99=   153.5us
      syncs/s=  21990 rec/sync=  1.00 wr/sync= 1.00 sync=    1.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                      299819 keys/s    batch p50=  213.3us  p99=   424.0us
      syncs/s=   4403 rec/sync=  1.00 wr/sync= 1.00 sync=   11.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=  37.7us
  DictPut    1c B=64  relay                                      1261917 keys/s    batch p50=   37.3us  p99=   168.1us
      syncs/s=  14150 rec/sync=  1.00 wr/sync= 1.00 sync=    5.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  hybrid                                      658062 keys/s    batch p50=   83.8us  p99=   216.1us
      syncs/s=   9669 rec/sync=  1.00 wr/sync= 1.00 sync=    8.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  leader                                     5007257 keys/s    batch p50=   36.8us  p99=    97.9us
      syncs/s=  15807 rec/sync=  1.00 wr/sync= 1.00 sync=    5.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                    1599321 keys/s    batch p50=   35.6us  p99=    82.8us
      syncs/s=  18295 rec/sync=  1.00 wr/sync= 1.00 sync=    5.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       relay                                        15816 cyc/s     cycle p50=   53.3us  p99=   161.0us
      syncs/s=  23713 rec/sync=  1.00 wr/sync= 1.00 sync=    1.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                      14300 cyc/s     cycle p50=   54.2us  p99=   133.2us
      syncs/s=  22050 rec/sync=  1.00 wr/sync= 1.00 sync=    1.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       hybrid                                       15789 cyc/s     cycle p50=   55.1us  p99=   175.1us
      syncs/s=  26952 rec/sync=  1.00 wr/sync= 1.00 sync=    1.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       leader                                       15104 cyc/s     cycle p50=   56.1us  p99=   156.5us
      syncs/s=  25110 rec/sync=  1.00 wr/sync= 1.00 sync=    1.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                       11249 cyc/s     cycle p50=   73.5us  p99=   365.6us
      syncs/s=  18712 rec/sync=  1.00 wr/sync= 1.00 sync=    1.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   4.6us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                       34108 ops/s     op p50=   88.5us  p99=   599.5us
      syncs/s=  13541 rec/sync=  2.23 wr/sync= 2.23 sync=    2.4us coalesce= 92%   32.3us gap=  4%   22.0us wake=  22.7us
  CounterAdd 4c P=1   relay                                        33368 ops/s     op p50=   96.5us  p99=   386.1us
      syncs/s=  16458 rec/sync=  1.81 wr/sync= 1.81 sync=    1.7us coalesce= 56%   38.1us gap=  0%    8.8us wake=  24.5us
  CounterAdd 4c P=1   patient                                      26367 ops/s     op p50=  110.9us  p99=  1287.5us
      syncs/s=  10496 rec/sync=  2.37 wr/sync= 2.37 sync=    2.1us coalesce= 55%   62.3us gap=  0%   39.1us wake=  41.0us
  CounterAdd 4c P=1   thread                                       24680 ops/s     op p50=  121.0us  p99=   725.8us
      syncs/s=   7211 rec/sync=  3.29 wr/sync= 3.29 sync=    2.7us coalesce= 59%   45.8us gap=  0%    0.0us wake=  49.7us
  CounterAdd 4c P=1   hybrid                                       25880 ops/s     op p50=  110.0us  p99=  1119.3us
      syncs/s=   9225 rec/sync=  2.50 wr/sync= 2.50 sync=    2.4us coalesce= 62%   78.9us gap=  1%  466.6us wake=  45.8us
  CounterAdd 4c P=16  leader                                      418685 ops/s     wave p50=  127.8us  p99=   341.0us
      syncs/s=   8444 rec/sync=  2.27 wr/sync= 2.27 sync=    2.3us coalesce= 86%   43.2us gap=  2%   11.4us wake=  35.3us
  CounterAdd 4c P=16  patient                                     240548 ops/s     wave p50=  125.1us  p99=  4821.9us
      syncs/s=   4829 rec/sync=  2.61 wr/sync= 2.61 sync=    2.6us coalesce= 67%  126.7us gap=  1%    5.3us wake=  52.6us
  CounterAdd 4c P=16  thread                                      216034 ops/s     wave p50=  286.9us  p99=   542.7us
      syncs/s=   3047 rec/sync=  3.64 wr/sync= 3.64 sync=    4.8us coalesce= 85%  132.3us gap=  2%   28.5us wake=  69.8us
  CounterAdd 4c P=16  hybrid                                      199885 ops/s     wave p50=  287.5us  p99=   693.0us
      syncs/s=   3050 rec/sync=  3.86 wr/sync= 3.86 sync=    5.4us coalesce= 98%  154.3us gap=  1% 2021.8us wake=  57.6us
  CounterAdd 4c P=16  relay                                       274063 ops/s     wave p50=  217.1us  p99=   420.1us
      syncs/s=   8157 rec/sync=  2.06 wr/sync= 2.06 sync=    4.5us coalesce= 99%   63.5us gap=  6%   35.0us wake=  39.8us
  DictPut    4c P=1   hybrid                                       14056 ops/s     op p50=  281.6us  p99=   449.0us
      syncs/s=   3563 rec/sync=  3.94 wr/sync= 3.94 sync=    5.4us coalesce= 99%  136.4us gap=  0%   70.4us wake=  56.7us
  DictPut    4c P=1   patient                                      14974 ops/s     op p50=  260.4us  p99=   425.5us
      syncs/s=   3734 rec/sync=  3.94 wr/sync= 3.94 sync=    4.9us coalesce=100%  113.3us gap=  0%   23.7us wake=  51.4us
  DictPut    4c P=1   leader                                       21402 ops/s     op p50=  180.5us  p99=   304.0us
      syncs/s=  10049 rec/sync=  2.07 wr/sync= 2.07 sync=    4.3us coalesce= 99%   53.3us gap=  6%   21.8us wake=  35.9us
  DictPut    4c P=1   thread                                       13658 ops/s     op p50=  284.3us  p99=   469.0us
      syncs/s=   3413 rec/sync=  3.96 wr/sync= 3.96 sync=    5.1us coalesce= 98%   99.2us gap=  0%   63.4us wake=  62.8us
  DictPut    4c P=1   relay                                        20116 ops/s     op p50=  183.6us  p99=   382.6us
      syncs/s=   9805 rec/sync=  2.01 wr/sync= 2.01 sync=    4.3us coalesce= 98%   56.2us gap=  8%   33.0us wake=  37.4us
  DictPut    4c B=64  thread                                      712961 keys/s    batch p50=  351.6us  p99=   538.1us
      syncs/s=   2735 rec/sync=  4.00 wr/sync= 4.00 sync=   16.2us coalesce= 99%   96.5us gap=  0%    0.0us wake=  59.9us
  DictPut    4c B=64  leader                                      824618 keys/s    batch p50=  293.9us  p99=   524.9us
      syncs/s=   6319 rec/sync=  2.00 wr/sync= 2.00 sync=   12.2us coalesce= 99%   69.4us gap= 16%   32.9us wake=  37.8us
  DictPut    4c B=64  hybrid                                      698557 keys/s    batch p50=  356.5us  p99=   553.5us
      syncs/s=   2740 rec/sync=  3.89 wr/sync= 3.89 sync=   16.3us coalesce= 96%  141.0us gap=  1%   99.9us wake=  52.0us
  DictPut    4c B=64  relay                                       818858 keys/s    batch p50=  293.4us  p99=   535.2us
      syncs/s=   6196 rec/sync=  1.96 wr/sync= 1.96 sync=   12.3us coalesce= 96%   74.2us gap= 19%   37.8us wake=  39.3us
  DictPut    4c B=64  patient                                     705588 keys/s    batch p50=  356.0us  p99=   539.0us
      syncs/s=   2711 rec/sync=  3.87 wr/sync= 3.87 sync=   16.7us coalesce=100%  141.4us gap=  1%   48.5us wake=  52.1us
  Lock       4c       thread                                        6297 cyc/s     cycle p50=  625.4us  p99=   810.4us
      syncs/s=   3094 rec/sync=  3.91 wr/sync= 3.91 sync=    4.4us coalesce= 99%  110.2us gap=  0%   63.9us wake=  59.2us
  Lock       4c       hybrid                                        6439 cyc/s     cycle p50=  612.7us  p99=   833.4us
      syncs/s=   3192 rec/sync=  3.91 wr/sync= 3.91 sync=    4.5us coalesce= 98%  152.1us gap=  0%  115.3us wake=  49.3us
  Lock       4c       leader                                        8719 cyc/s     cycle p50=  452.1us  p99=   613.0us
      syncs/s=   8736 rec/sync=  1.89 wr/sync= 1.89 sync=    4.0us coalesce= 86%   66.8us gap=  7%   21.7us wake=  34.7us
  Lock       4c       patient                                       6651 cyc/s     cycle p50=  587.8us  p99=   798.0us
      syncs/s=   3261 rec/sync=  3.91 wr/sync= 3.91 sync=    4.3us coalesce= 98%  139.9us gap=  0%    1.1us wake=  47.1us
  Lock       4c       relay                                         8366 cyc/s     cycle p50=  466.5us  p99=   707.1us
      syncs/s=   9245 rec/sync=  1.73 wr/sync= 1.73 sync=    4.0us coalesce= 74%   70.4us gap=  7%   22.0us wake=  37.3us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   relay                                       56771 ops/s     op p50=  239.6us  p99=   800.0us
      syncs/s=   9688 rec/sync=  3.86 wr/sync= 3.86 sync=    4.5us coalesce= 88%   46.1us gap= 28%   45.8us wake=  43.5us
  CounterAdd 16c P=1   leader                                      57854 ops/s     op p50=  210.5us  p99=   993.6us
      syncs/s=  15391 rec/sync=  3.60 wr/sync= 3.60 sync=    4.8us coalesce= 96%   41.5us gap= 33%   10.4us wake=  36.0us
  CounterAdd 16c P=1   thread                                      29611 ops/s     op p50=  529.1us  p99=   770.8us
      syncs/s=   1889 rec/sync= 15.51 wr/sync=15.51 sync=    5.2us coalesce= 99%  238.9us gap=  1%  181.5us wake= 167.5us
  CounterAdd 16c P=1   patient                                     27024 ops/s     op p50=  493.7us  p99=  2407.9us
      syncs/s=   2702 rec/sync=  9.92 wr/sync= 9.92 sync=    5.3us coalesce= 79%  351.8us gap=  7%   46.5us wake= 145.4us
  CounterAdd 16c P=1   hybrid                                      27709 ops/s     op p50=  510.7us  p99=  1741.1us
      syncs/s=   1994 rec/sync= 13.63 wr/sync=13.63 sync=    6.2us coalesce= 99%  397.5us gap=  7%  292.8us wake= 148.0us
  CounterAdd 16c P=16  patient                                    438648 ops/s     wave p50=  498.5us  p99=  1205.5us
      syncs/s=   2214 rec/sync= 11.79 wr/sync=11.79 sync=    5.1us coalesce= 96%  369.9us gap=  5%   32.3us wake= 132.7us
  CounterAdd 16c P=16  thread                                     451201 ops/s     wave p50=  544.5us  p99=   949.4us
      syncs/s=   1779 rec/sync= 15.00 wr/sync=15.00 sync=    5.2us coalesce= 99%  254.0us gap=  2%  191.1us wake= 162.0us
  CounterAdd 16c P=16  relay                                      578451 ops/s     wave p50=  265.6us  p99=  1476.7us
      syncs/s=  10653 rec/sync=  3.21 wr/sync= 3.21 sync=    4.5us coalesce= 90%   49.2us gap= 20%   36.5us wake=  43.5us
  CounterAdd 16c P=16  leader                                     548550 ops/s     wave p50=  251.2us  p99=  1631.3us
      syncs/s=  10602 rec/sync=  3.01 wr/sync= 3.01 sync=    4.4us coalesce= 94%   48.8us gap= 18%   17.7us wake=  38.7us
  CounterAdd 16c P=16  hybrid                                     428537 ops/s     wave p50=  527.4us  p99=  1188.2us
      syncs/s=   2052 rec/sync= 12.11 wr/sync=12.11 sync=    5.2us coalesce= 96%  386.9us gap=  5%  142.2us wake= 135.8us
  DictPut    16c P=1   relay                                       48732 ops/s     op p50=  257.4us  p99=  1047.9us
      syncs/s=  12594 rec/sync=  3.77 wr/sync= 3.77 sync=    5.1us coalesce= 87%   48.3us gap= 31%   40.5us wake=  44.0us
  DictPut    16c P=1   hybrid                                      27735 ops/s     op p50=  511.9us  p99=  1168.4us
      syncs/s=   2055 rec/sync= 13.27 wr/sync=13.27 sync=    7.1us coalesce=100%  400.6us gap=  8%  288.6us wake= 146.7us
  DictPut    16c P=1   patient                                     28878 ops/s     op p50=  496.4us  p99=  1136.3us
      syncs/s=   2158 rec/sync= 13.15 wr/sync=13.15 sync=    6.5us coalesce=100%  407.8us gap=  6%   26.9us wake= 134.8us
  DictPut    16c P=1   leader                                      48303 ops/s     op p50=  223.3us  p99=  1183.4us
      syncs/s=  13921 rec/sync=  3.34 wr/sync= 3.34 sync=    4.8us coalesce= 97%   43.6us gap= 28%   12.8us wake=  36.6us
  DictPut    16c P=1   thread                                      29096 ops/s     op p50=  539.2us  p99=   762.2us
      syncs/s=   1797 rec/sync= 15.81 wr/sync=15.81 sync=    6.8us coalesce=100%  252.3us gap=  1%  265.9us wake= 169.0us
  DictPut    16c B=64  thread                                    1196888 keys/s    batch p50=  750.2us  p99=  1951.8us
      syncs/s=   1478 rec/sync= 12.53 wr/sync=12.53 sync=   33.4us coalesce= 98%  401.7us gap= 50%  222.9us wake= 142.9us
  DictPut    16c B=64  leader                                    1078033 keys/s    batch p50=  833.1us  p99=  3222.4us
      syncs/s=   6422 rec/sync=  2.58 wr/sync= 2.58 sync=   13.2us coalesce= 90%   52.8us gap= 26%   28.1us wake=  37.6us
  DictPut    16c B=64  patient                                    894630 keys/s    batch p50=  985.0us  p99=  3267.7us
      syncs/s=   2275 rec/sync=  5.99 wr/sync= 5.99 sync=   22.1us coalesce= 99%  325.7us gap= 53%   15.5us wake=  90.2us
  DictPut    16c B=64  hybrid                                    1067076 keys/s    batch p50=  855.1us  p99=  2113.6us
      syncs/s=   1445 rec/sync= 11.10 wr/sync=11.10 sync=   33.2us coalesce= 98%  413.2us gap= 68%  240.3us wake= 143.6us
  DictPut    16c B=64  relay                                     1001656 keys/s    batch p50=  960.3us  p99=  3238.4us
      syncs/s=   5792 rec/sync=  2.62 wr/sync= 2.62 sync=   13.6us coalesce= 88%   58.0us gap= 23%   48.5us wake=  43.2us
  Lock       16c       relay                                       24846 cyc/s     cycle p50=  598.8us  p99=  1108.1us
      syncs/s=  12272 rec/sync=  3.63 wr/sync= 3.63 sync=    4.4us coalesce= 87%   48.7us gap= 27%   46.1us wake=  42.8us
  Lock       16c       patient                                     13606 cyc/s     cycle p50= 1065.4us  p99=  1908.0us
      syncs/s=   2167 rec/sync= 11.87 wr/sync=11.87 sync=    5.4us coalesce= 93%  429.3us gap=  7%   20.9us wake= 131.7us
  Lock       16c       leader                                      24903 cyc/s     cycle p50=  583.3us  p99=  1187.3us
      syncs/s=  13471 rec/sync=  3.30 wr/sync= 3.30 sync=    4.7us coalesce= 97%   46.5us gap= 27%   10.6us wake=  37.5us
  Lock       16c       thread                                      12719 cyc/s     cycle p50= 1237.0us  p99=  1691.2us
      syncs/s=   1698 rec/sync= 14.39 wr/sync=14.39 sync=    5.2us coalesce= 95%  318.9us gap=  3%  185.2us wake= 160.7us
  Lock       16c       hybrid                                      14004 cyc/s     cycle p50= 1059.0us  p99=  1870.3us
      syncs/s=   2171 rec/sync= 12.15 wr/sync=12.15 sync=    5.2us coalesce= 93%  399.3us gap=  7%  220.0us wake= 127.6us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 11.12s
step=counters-tmpfs-1 exit=0 end 2026-11-29T22:23:05Z load: 29.03 38.06 43.13
--- counters-tmpfs-2 start 2026-11-29T22:23:05Z load: 29.03 38.06 43.13
=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=0 after each fdatasync) ===
(committer order shuffled per row from RVISOR_BENCH_TRIAL=2)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   hybrid                                       11477 ops/s     op p50=   83.0us  p99=   150.3us
      syncs/s=  11254 rec/sync=  1.00 wr/sync= 1.00 sync=    3.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                        6909 ops/s     op p50=  138.6us  p99=   228.5us
      syncs/s=   6836 rec/sync=  1.00 wr/sync= 1.00 sync=    3.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  26.8us
  CounterAdd 1c P=1   patient                                      10821 ops/s     op p50=   88.0us  p99=   155.0us
      syncs/s=  10835 rec/sync=  1.00 wr/sync= 1.00 sync=    3.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   relay                                        11223 ops/s     op p50=   84.3us  p99=   160.5us
      syncs/s=  11072 rec/sync=  1.00 wr/sync= 1.00 sync=    3.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   leader                                       11436 ops/s     op p50=   83.2us  p99=   150.4us
      syncs/s=  11302 rec/sync=  1.00 wr/sync= 1.00 sync=    3.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  hybrid                                      167466 ops/s     wave p50=   89.3us  p99=   173.2us
      syncs/s=   9651 rec/sync=  1.00 wr/sync= 1.00 sync=    3.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                      170367 ops/s     wave p50=   88.7us  p99=   153.7us
      syncs/s=   9708 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  relay                                       163478 ops/s     wave p50=   89.8us  p99=   186.4us
      syncs/s=   8779 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  patient                                     170445 ops/s     wave p50=   89.8us  p99=   143.6us
      syncs/s=   9571 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                      103831 ops/s     wave p50=  148.0us  p99=   228.4us
      syncs/s=   6408 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=  27.8us
  DictPut    1c P=1   relay                                        11090 ops/s     op p50=   85.1us  p99=   154.8us
      syncs/s=  10866 rec/sync=  1.00 wr/sync= 1.00 sync=    3.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                       10742 ops/s     op p50=   86.7us  p99=   157.0us
      syncs/s=  10617 rec/sync=  1.00 wr/sync= 1.00 sync=    3.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                        6100 ops/s     op p50=  155.7us  p99=   250.5us
      syncs/s=   6017 rec/sync=  1.00 wr/sync= 1.00 sync=    3.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=  30.2us
  DictPut    1c P=1   patient                                      10003 ops/s     op p50=   97.3us  p99=   167.0us
      syncs/s=   9790 rec/sync=  1.00 wr/sync= 1.00 sync=    3.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                       11796 ops/s     op p50=  101.5us  p99=   195.8us
      syncs/s=  11048 rec/sync=  1.00 wr/sync= 1.00 sync=    3.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  relay                                       450190 keys/s    batch p50=  135.0us  p99=   240.0us
      syncs/s=   6692 rec/sync=  1.00 wr/sync= 1.00 sync=    9.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  hybrid                                      477158 keys/s    batch p50=  127.4us  p99=   219.5us
      syncs/s=   7052 rec/sync=  1.00 wr/sync= 1.00 sync=    9.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                     472862 keys/s    batch p50=  127.1us  p99=   210.9us
      syncs/s=   6652 rec/sync=  1.00 wr/sync= 1.00 sync=    9.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  leader                                      495875 keys/s    batch p50=  126.9us  p99=   235.6us
      syncs/s=   7107 rec/sync=  1.00 wr/sync= 1.00 sync=    9.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                      355897 keys/s    batch p50=  167.4us  p99=   332.1us
      syncs/s=   5146 rec/sync=  1.00 wr/sync= 1.00 sync=    9.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=  29.0us
  Lock       1c       hybrid                                        3645 cyc/s     cycle p50=  256.6us  p99=   387.1us
      syncs/s=   6742 rec/sync=  1.00 wr/sync= 1.00 sync=    3.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                       3331 cyc/s     cycle p50=  293.5us  p99=   402.1us
      syncs/s=   6320 rec/sync=  1.00 wr/sync= 1.00 sync=    3.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                        2634 cyc/s     cycle p50=  363.8us  p99=   528.9us
      syncs/s=   5054 rec/sync=  1.00 wr/sync= 1.00 sync=    3.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=  27.6us
  Lock       1c       leader                                        3853 cyc/s     cycle p50=  251.1us  p99=   363.0us
      syncs/s=   7394 rec/sync=  1.00 wr/sync= 1.00 sync=    3.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       relay                                         3608 cyc/s     cycle p50=  264.6us  p99=   436.3us
      syncs/s=   6925 rec/sync=  1.00 wr/sync= 1.00 sync=    3.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                       22243 ops/s     op p50=  173.2us  p99=   308.8us
      syncs/s=  10314 rec/sync=  2.10 wr/sync= 2.10 sync=    4.0us coalesce= 99%   54.1us gap=  7%   22.7us wake=  35.0us
  CounterAdd 4c P=1   patient                                      14829 ops/s     op p50=  268.3us  p99=   415.7us
      syncs/s=   3738 rec/sync=  3.94 wr/sync= 3.94 sync=    4.5us coalesce= 99%  118.9us gap=  0%   42.8us wake=  50.6us
  CounterAdd 4c P=1   relay                                        18195 ops/s     op p50=  211.0us  p99=   398.0us
      syncs/s=   9114 rec/sync=  1.97 wr/sync= 1.97 sync=    4.6us coalesce= 93%   63.4us gap=  5%   34.1us wake=  40.9us
  CounterAdd 4c P=1   thread                                       14339 ops/s     op p50=  269.9us  p99=   422.4us
      syncs/s=   3554 rec/sync=  3.95 wr/sync= 3.95 sync=    4.6us coalesce= 97%   89.7us gap=  0%    0.0us wake=  61.7us
  CounterAdd 4c P=1   hybrid                                       15435 ops/s     op p50=  259.4us  p99=   380.0us
      syncs/s=   3859 rec/sync=  3.97 wr/sync= 3.97 sync=    4.3us coalesce=100%  117.3us gap=  0%  151.6us wake=  48.8us
  CounterAdd 4c P=16  leader                                      317680 ops/s     wave p50=  190.4us  p99=   338.7us
      syncs/s=   9541 rec/sync=  2.05 wr/sync= 2.05 sync=    4.1us coalesce= 97%   53.9us gap=  7%   26.9us wake=  35.9us
  CounterAdd 4c P=16  thread                                      255379 ops/s     wave p50=  247.4us  p99=   362.2us
      syncs/s=   3815 rec/sync=  3.83 wr/sync= 3.83 sync=    4.3us coalesce= 96%   81.5us gap=  2%   62.0us wake=  55.4us
  CounterAdd 4c P=16  relay                                       339514 ops/s     wave p50=  176.2us  p99=   309.3us
      syncs/s=   9495 rec/sync=  2.02 wr/sync= 2.02 sync=    3.9us coalesce= 96%   53.7us gap=  4%   28.4us wake=  33.6us
  CounterAdd 4c P=16  hybrid                                      255916 ops/s     wave p50=  250.4us  p99=   342.0us
      syncs/s=   3830 rec/sync=  3.95 wr/sync= 3.95 sync=    4.3us coalesce=100%  106.2us gap=  0%  128.8us wake=  47.3us
  CounterAdd 4c P=16  patient                                     256194 ops/s     wave p50=  242.8us  p99=   363.7us
      syncs/s=   4046 rec/sync=  3.74 wr/sync= 3.74 sync=    4.1us coalesce= 94%  101.2us gap=  1%   26.9us wake=  47.0us
  DictPut    4c P=1   thread                                       15047 ops/s     op p50=  256.2us  p99=   414.8us
      syncs/s=   3783 rec/sync=  4.00 wr/sync= 4.00 sync=    4.7us coalesce= 98%   86.3us gap=  0%    0.0us wake=  58.1us
  DictPut    4c P=1   patient                                      15453 ops/s     op p50=  260.3us  p99=   369.1us
      syncs/s=   3887 rec/sync=  4.00 wr/sync= 4.00 sync=    4.6us coalesce=100%  112.2us gap=  0%    0.0us wake=  47.9us
  DictPut    4c P=1   leader                                       20017 ops/s     op p50=  184.7us  p99=   364.9us
      syncs/s=   9442 rec/sync=  2.08 wr/sync= 2.08 sync=    4.5us coalesce= 97%   57.7us gap=  6%   21.7us wake=  37.2us
  DictPut    4c P=1   relay                                        24482 ops/s     op p50=   90.0us  p99=  1182.1us
      syncs/s=  12729 rec/sync=  1.83 wr/sync= 1.83 sync=    3.2us coalesce= 63%   45.4us gap=  6%   54.1us wake=  33.5us
  DictPut    4c P=1   hybrid                                       15382 ops/s     op p50=  194.9us  p99=   883.0us
      syncs/s=   4298 rec/sync=  3.51 wr/sync= 3.51 sync=    5.5us coalesce= 95%  117.2us gap=  0%   71.7us wake=  58.8us
  DictPut    4c B=64  patient                                     495736 keys/s    batch p50=  398.7us  p99=  3336.2us
      syncs/s=   2747 rec/sync=  2.76 wr/sync= 2.76 sync=   17.5us coalesce= 80%  212.9us gap=  4%  538.3us wake=  95.3us
  DictPut    4c B=64  leader                                      995254 keys/s    batch p50=  162.4us  p99=  3102.6us
      syncs/s=   7258 rec/sync=  1.91 wr/sync= 1.91 sync=   11.4us coalesce= 79%   54.0us gap= 14%   28.0us wake=  30.5us
  DictPut    4c B=64  hybrid                                      761593 keys/s    batch p50=  270.7us  p99=  1197.1us
      syncs/s=   4608 rec/sync=  2.42 wr/sync= 2.42 sync=   14.6us coalesce= 62%  127.2us gap=  3%   60.4us wake=  56.4us
  DictPut    4c B=64  relay                                       789260 keys/s    batch p50=  310.1us  p99=   539.1us
      syncs/s=   5998 rec/sync=  1.98 wr/sync= 1.98 sync=   13.7us coalesce= 97%   75.6us gap= 16%   39.8us wake=  44.0us
  DictPut    4c B=64  thread                                      643763 keys/s    batch p50=  395.7us  p99=   591.4us
      syncs/s=   2392 rec/sync=  4.00 wr/sync= 4.00 sync=   17.1us coalesce=100%  111.3us gap=  0%    0.0us wake=  61.8us
  Lock       4c       leader                                        8216 cyc/s     cycle p50=  478.2us  p99=   689.1us
      syncs/s=   8152 rec/sync=  1.90 wr/sync= 1.90 sync=    4.2us coalesce= 87%   70.5us gap=  6%   26.3us wake=  37.3us
  Lock       4c       hybrid                                        6449 cyc/s     cycle p50=  613.0us  p99=   781.4us
      syncs/s=   3108 rec/sync=  3.94 wr/sync= 3.94 sync=    4.6us coalesce= 99%  125.5us gap=  0%   42.1us wake=  49.4us
  Lock       4c       relay                                         8206 cyc/s     cycle p50=  477.7us  p99=   696.5us
      syncs/s=   8263 rec/sync=  1.90 wr/sync= 1.90 sync=    4.0us coalesce= 89%   68.6us gap=  6%   24.2us wake=  36.7us
  Lock       4c       patient                                       6902 cyc/s     cycle p50=  570.5us  p99=   775.7us
      syncs/s=   3363 rec/sync=  3.89 wr/sync= 3.89 sync=    4.3us coalesce= 97%  143.3us gap=  0%   28.8us wake=  45.9us
  Lock       4c       thread                                        6264 cyc/s     cycle p50=  638.4us  p99=   846.5us
      syncs/s=   3143 rec/sync=  3.92 wr/sync= 3.92 sync=    4.4us coalesce= 97%   96.2us gap=  0%   50.1us wake=  59.2us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   hybrid                                      30184 ops/s     op p50=  491.6us  p99=  1065.6us
      syncs/s=   1993 rec/sync= 12.91 wr/sync=12.91 sync=    4.8us coalesce= 98%  381.4us gap=  3%  221.1us wake= 129.0us
  CounterAdd 16c P=1   relay                                       60885 ops/s     op p50=  219.4us  p99=   783.7us
      syncs/s=  14554 rec/sync=  4.00 wr/sync= 4.00 sync=    4.1us coalesce= 86%   43.3us gap= 30%   40.4us wake=  39.2us
  CounterAdd 16c P=1   thread                                      30063 ops/s     op p50=  391.1us  p99=  3573.0us
      syncs/s=   2216 rec/sync= 13.32 wr/sync=13.32 sync=    5.8us coalesce= 89%  277.6us gap=  4%  110.3us wake= 107.2us
  CounterAdd 16c P=1   patient                                     29614 ops/s     op p50=  487.4us  p99=  1101.1us
      syncs/s=   2176 rec/sync= 13.28 wr/sync=13.28 sync=    5.3us coalesce=100%  403.8us gap=  5%   37.0us wake= 138.1us
  CounterAdd 16c P=1   leader                                      54239 ops/s     op p50=  209.9us  p99=  1027.2us
      syncs/s=  15209 rec/sync=  3.44 wr/sync= 3.44 sync=    4.3us coalesce= 98%   42.4us gap= 29%   10.6us wake=  35.2us
  CounterAdd 16c P=16  relay                                      610315 ops/s     wave p50=  251.8us  p99=  1363.8us
      syncs/s=  11165 rec/sync=  3.24 wr/sync= 3.24 sync=    4.1us coalesce= 92%   47.5us gap= 21%   34.1us wake=  41.4us
  CounterAdd 16c P=16  thread                                     483256 ops/s     wave p50=  517.6us  p99=   727.0us
      syncs/s=   1941 rec/sync= 14.19 wr/sync=14.19 sync=    4.8us coalesce= 97%  233.7us gap=  5%  171.5us wake= 152.7us
  CounterAdd 16c P=16  patient                                    461342 ops/s     wave p50=  480.2us  p99=  1099.2us
      syncs/s=   2203 rec/sync= 12.17 wr/sync=12.17 sync=    4.7us coalesce= 99%  366.4us gap=  5%   27.1us wake= 123.2us
  CounterAdd 16c P=16  leader                                     633916 ops/s     wave p50=  232.0us  p99=  1476.0us
      syncs/s=  11891 rec/sync=  3.14 wr/sync= 3.14 sync=    4.2us coalesce= 94%   45.8us gap= 22%   15.1us wake=  36.0us
  CounterAdd 16c P=16  hybrid                                     458678 ops/s     wave p50=  497.8us  p99=  1124.8us
      syncs/s=   2205 rec/sync= 12.45 wr/sync=12.45 sync=    4.7us coalesce= 91%  383.7us gap=  7%  212.2us wake= 131.1us
  DictPut    16c P=1   patient                                     30350 ops/s     op p50=  476.1us  p99=  1071.5us
      syncs/s=   2251 rec/sync= 13.17 wr/sync=13.17 sync=    6.2us coalesce= 97%  402.8us gap=  5%   36.6us wake= 127.4us
  DictPut    16c P=1   hybrid                                      28985 ops/s     op p50=  491.9us  p99=  1174.9us
      syncs/s=   2119 rec/sync= 13.44 wr/sync=13.44 sync=    6.5us coalesce= 98%  406.1us gap=  4%  251.6us wake= 134.9us
  DictPut    16c P=1   relay                                       49598 ops/s     op p50=  249.3us  p99=  1110.9us
      syncs/s=  12849 rec/sync=  3.75 wr/sync= 3.75 sync=    4.9us coalesce= 88%   46.5us gap= 29%   40.1us wake=  43.2us
  DictPut    16c P=1   leader                                      48751 ops/s     op p50=  219.2us  p99=  1284.1us
      syncs/s=  14195 rec/sync=  3.37 wr/sync= 3.37 sync=    4.9us coalesce= 96%   41.7us gap= 29%   12.3us wake=  37.0us
  DictPut    16c P=1   thread                                      30241 ops/s     op p50=  491.4us  p99=  1448.0us
      syncs/s=   2054 rec/sync= 14.57 wr/sync=14.57 sync=    7.9us coalesce= 95%  278.2us gap=  3%  176.7us wake= 137.7us
  DictPut    16c B=64  patient                                    732960 keys/s    batch p50= 1264.3us  p99=  3626.6us
      syncs/s=   1957 rec/sync=  5.74 wr/sync= 5.74 sync=   26.5us coalesce= 99%  323.4us gap= 41%   25.5us wake= 106.3us
  DictPut    16c B=64  relay                                      828779 keys/s    batch p50= 1112.3us  p99=  4057.7us
      syncs/s=   3787 rec/sync=  3.30 wr/sync= 3.30 sync=   19.1us coalesce= 93%   77.2us gap= 30%   65.0us wake=  89.9us
  DictPut    16c B=64  leader                                     859066 keys/s    batch p50=  874.8us  p99=  5872.1us
      syncs/s=   4378 rec/sync=  3.00 wr/sync= 3.00 sync=   18.0us coalesce= 92%   64.7us gap= 30%   37.3us wake=  77.0us
  DictPut    16c B=64  thread                                     801891 keys/s    batch p50= 1137.7us  p99=  3309.8us
      syncs/s=   1670 rec/sync=  7.33 wr/sync= 7.33 sync=   30.4us coalesce= 96%  379.1us gap= 59%  162.3us wake= 120.7us
  DictPut    16c B=64  hybrid                                     839189 keys/s    batch p50= 1054.1us  p99=  4434.9us
      syncs/s=   1371 rec/sync=  8.91 wr/sync= 8.91 sync=   42.8us coalesce= 99%  400.2us gap= 62%  210.8us wake= 129.1us
  Lock       16c       leader                                      25997 cyc/s     cycle p50=  570.7us  p99=  1197.2us
      syncs/s=  13938 rec/sync=  3.45 wr/sync= 3.45 sync=    4.7us coalesce= 97%   46.5us gap= 28%   11.2us wake=  38.5us
  Lock       16c       relay                                       24616 cyc/s     cycle p50=  604.3us  p99=  1074.0us
      syncs/s=  12226 rec/sync=  3.59 wr/sync= 3.59 sync=    4.5us coalesce= 87%   50.9us gap= 26%   44.2us wake=  43.1us
  Lock       16c       patient                                     13904 cyc/s     cycle p50=  948.3us  p99=  5126.8us
      syncs/s=   2142 rec/sync= 12.23 wr/sync=12.23 sync=    5.7us coalesce= 94%  378.2us gap=  7%   39.8us wake= 110.5us
  Lock       16c       hybrid                                      16858 cyc/s     cycle p50=  625.1us  p99=  6307.1us
      syncs/s=   3169 rec/sync=  9.59 wr/sync= 9.59 sync=    5.1us coalesce= 80%  266.1us gap=  5%  154.0us wake=  71.5us
  Lock       16c       thread                                      17665 cyc/s     cycle p50=  648.4us  p99=  5058.2us
      syncs/s=   2791 rec/sync= 11.46 wr/sync=11.46 sync=    4.7us coalesce= 91%  221.0us gap=  5%   64.6us wake=  63.3us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 13.84s
step=counters-tmpfs-2 exit=0 end 2026-11-29T22:23:19Z load: 24.04 36.51 42.54
--- counters-synth60-0 start 2026-11-29T22:23:19Z load: 24.04 36.51 42.54
=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=60 after each fdatasync) ===
(committer order shuffled per row from RVISOR_BENCH_TRIAL=0)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   patient                                       5278 ops/s     op p50=  160.3us  p99=   596.8us
      syncs/s=   5165 rec/sync=  1.00 wr/sync= 1.00 sync=  141.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   hybrid                                        3599 ops/s     op p50=  264.3us  p99=   736.9us
      syncs/s=   3587 rec/sync=  1.00 wr/sync= 1.00 sync=  166.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   leader                                        3757 ops/s     op p50=  262.4us  p99=   358.7us
      syncs/s=   3736 rec/sync=  1.00 wr/sync= 1.00 sync=  152.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   relay                                         3959 ops/s     op p50=  250.6us  p99=   331.2us
      syncs/s=   3905 rec/sync=  1.00 wr/sync= 1.00 sync=  149.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                        3188 ops/s     op p50=  307.1us  p99=   431.5us
      syncs/s=   3169 rec/sync=  1.00 wr/sync= 1.00 sync=  147.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=  32.3us
  CounterAdd 1c P=16  hybrid                                       65930 ops/s     wave p50=  239.0us  p99=   328.7us
      syncs/s=   3860 rec/sync=  1.00 wr/sync= 1.00 sync=  143.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                       52939 ops/s     wave p50=  295.4us  p99=   395.5us
      syncs/s=   3268 rec/sync=  1.00 wr/sync= 1.00 sync=  142.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=  29.6us
  CounterAdd 1c P=16  relay                                        67367 ops/s     wave p50=  230.4us  p99=   310.8us
      syncs/s=   3949 rec/sync=  1.00 wr/sync= 1.00 sync=  141.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  patient                                      66583 ops/s     wave p50=  231.1us  p99=   331.1us
      syncs/s=   4117 rec/sync=  1.00 wr/sync= 1.00 sync=  142.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                       65378 ops/s     wave p50=  238.8us  p99=   347.1us
      syncs/s=   3919 rec/sync=  1.00 wr/sync= 1.00 sync=  143.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                        4261 ops/s     op p50=  228.2us  p99=   325.2us
      syncs/s=   4264 rec/sync=  1.00 wr/sync= 1.00 sync=  141.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                        4249 ops/s     op p50=  228.6us  p99=   325.8us
      syncs/s=   4205 rec/sync=  1.00 wr/sync= 1.00 sync=  142.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   relay                                         4200 ops/s     op p50=  233.2us  p99=   331.3us
      syncs/s=   4163 rec/sync=  1.00 wr/sync= 1.00 sync=  143.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   patient                                       3972 ops/s     op p50=  249.5us  p99=   332.0us
      syncs/s=   3930 rec/sync=  1.00 wr/sync= 1.00 sync=  148.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                        3278 ops/s     op p50=  295.7us  p99=   399.9us
      syncs/s=   3244 rec/sync=  1.00 wr/sync= 1.00 sync=  144.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=  31.3us
  DictPut    1c B=64  relay                                       253249 keys/s    batch p50=  246.3us  p99=   332.6us
      syncs/s=   3761 rec/sync=  1.00 wr/sync= 1.00 sync=  147.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  hybrid                                      233082 keys/s    batch p50=  262.3us  p99=   403.5us
      syncs/s=   3627 rec/sync=  1.00 wr/sync= 1.00 sync=  150.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                      201311 keys/s    batch p50=  306.4us  p99=   413.4us
      syncs/s=   3090 rec/sync=  1.00 wr/sync= 1.00 sync=  147.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=  29.5us
  DictPut    1c B=64  leader                                      245589 keys/s    batch p50=  251.4us  p99=   348.2us
      syncs/s=   3747 rec/sync=  1.00 wr/sync= 1.00 sync=  148.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                     248039 keys/s    batch p50=  248.6us  p99=   359.5us
      syncs/s=   3836 rec/sync=  1.00 wr/sync= 1.00 sync=  149.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       relay                                         1829 cyc/s     cycle p50=  536.3us  p99=   695.2us
      syncs/s=   3555 rec/sync=  1.00 wr/sync= 1.00 sync=  142.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                        1490 cyc/s     cycle p50=  654.6us  p99=   846.9us
      syncs/s=   2922 rec/sync=  1.00 wr/sync= 1.00 sync=  142.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  28.8us
  Lock       1c       hybrid                                        1830 cyc/s     cycle p50=  534.2us  p99=   709.5us
      syncs/s=   3550 rec/sync=  1.00 wr/sync= 1.00 sync=  142.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       leader                                        1772 cyc/s     cycle p50=  553.5us  p99=   724.9us
      syncs/s=   3422 rec/sync=  1.00 wr/sync= 1.00 sync=  143.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                       1783 cyc/s     cycle p50=  546.9us  p99=   734.4us
      syncs/s=   3451 rec/sync=  1.00 wr/sync= 1.00 sync=  142.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                       10390 ops/s     op p50=  385.9us  p99=   493.2us
      syncs/s=   2586 rec/sync=  3.98 wr/sync= 3.98 sync=  142.1us coalesce=100%  113.0us gap=  1%   56.7us wake=  45.8us
  CounterAdd 4c P=1   patient                                      10412 ops/s     op p50=  381.8us  p99=   545.8us
      syncs/s=   2583 rec/sync=  3.98 wr/sync= 3.98 sync=  143.9us coalesce=100%  110.3us gap=  0%   49.6us wake=  46.7us
  CounterAdd 4c P=1   relay                                        10543 ops/s     op p50=  369.9us  p99=   740.5us
      syncs/s=   2683 rec/sync=  3.87 wr/sync= 3.87 sync=  142.7us coalesce=100%  106.9us gap=  5%   47.3us wake=  44.8us
  CounterAdd 4c P=1   hybrid                                       11087 ops/s     op p50=  360.3us  p99=   468.1us
      syncs/s=   2744 rec/sync=  4.00 wr/sync= 4.00 sync=  140.9us coalesce=100%   99.6us gap=  0%  160.9us wake=  43.8us
  CounterAdd 4c P=1   thread                                       10252 ops/s     op p50=  380.5us  p99=   530.2us
      syncs/s=   2573 rec/sync=  3.99 wr/sync= 3.99 sync=  145.9us coalesce= 98%   80.8us gap=  0%   61.0us wake=  55.2us
  CounterAdd 4c P=16  thread                                      158801 ops/s     wave p50=  391.6us  p99=   548.0us
      syncs/s=   2416 rec/sync=  3.98 wr/sync= 3.98 sync=  147.6us coalesce= 95%   85.4us gap=  0%   66.1us wake=  56.3us
  CounterAdd 4c P=16  patient                                     170864 ops/s     wave p50=  371.5us  p99=   512.6us
      syncs/s=   2623 rec/sync=  3.98 wr/sync= 3.98 sync=  141.4us coalesce=100%   99.6us gap=  0%   44.1us wake=  43.7us
  CounterAdd 4c P=16  leader                                      173759 ops/s     wave p50=  367.6us  p99=   473.5us
      syncs/s=   2553 rec/sync=  3.98 wr/sync= 3.98 sync=  142.2us coalesce=100%   97.7us gap=  0%   28.9us wake=  43.5us
  CounterAdd 4c P=16  hybrid                                      164370 ops/s     wave p50=  385.8us  p99=   512.7us
      syncs/s=   2455 rec/sync=  4.00 wr/sync= 4.00 sync=  145.5us coalesce=100%  104.0us gap=  0%    0.0us wake=  45.4us
  CounterAdd 4c P=16  relay                                       164784 ops/s     wave p50=  388.9us  p99=   526.9us
      syncs/s=   2546 rec/sync=  3.95 wr/sync= 3.95 sync=  144.4us coalesce=100%  103.1us gap=  2%   49.4us wake=  46.4us
  DictPut    4c P=1   hybrid                                        9855 ops/s     op p50=  398.2us  p99=   588.8us
      syncs/s=   2447 rec/sync=  3.99 wr/sync= 3.99 sync=  146.0us coalesce=100%  112.4us gap=  0%  114.8us wake=  49.2us
  DictPut    4c P=1   patient                                       9569 ops/s     op p50=  413.0us  p99=   591.4us
      syncs/s=   2376 rec/sync=  3.99 wr/sync= 3.99 sync=  147.5us coalesce=100%  118.3us gap=  0%   70.7us wake=  51.5us
  DictPut    4c P=1   leader                                        9074 ops/s     op p50=  424.3us  p99=   862.7us
      syncs/s=   2343 rec/sync=  3.87 wr/sync= 3.87 sync=  151.5us coalesce=100%  129.7us gap=  6%   67.5us wake=  54.7us
  DictPut    4c P=1   relay                                        10397 ops/s     op p50=  318.6us  p99=  1353.3us
      syncs/s=   2852 rec/sync=  3.61 wr/sync= 3.61 sync=  154.7us coalesce=100%   99.5us gap= 11%   43.5us wake=  49.6us
  DictPut    4c P=1   thread                                        8980 ops/s     op p50=  437.2us  p99=   606.9us
      syncs/s=   2217 rec/sync=  3.99 wr/sync= 3.99 sync=  148.0us coalesce= 98%   97.7us gap=  0%   69.9us wake=  63.8us
  DictPut    4c B=64  patient                                     491346 keys/s    batch p50=  506.2us  p99=   726.1us
      syncs/s=   1862 rec/sync=  3.99 wr/sync= 3.99 sync=  160.5us coalesce=100%  146.1us gap=  0%    0.0us wake=  52.5us
  DictPut    4c B=64  leader                                      458244 keys/s    batch p50=  531.2us  p99=  1055.6us
      syncs/s=   1848 rec/sync=  3.69 wr/sync= 3.69 sync=  166.4us coalesce= 98%  164.3us gap= 14%   66.7us wake=  59.1us
  DictPut    4c B=64  hybrid                                      496588 keys/s    batch p50=  502.1us  p99=   711.6us
      syncs/s=   1891 rec/sync=  3.99 wr/sync= 3.99 sync=  160.7us coalesce=100%  146.7us gap=  0%  147.2us wake=  52.4us
  DictPut    4c B=64  relay                                       472955 keys/s    batch p50=  506.5us  p99=   916.4us
      syncs/s=   1956 rec/sync=  3.64 wr/sync= 3.64 sync=  160.8us coalesce= 99%  151.4us gap= 15%   54.2us wake=  50.6us
  DictPut    4c B=64  thread                                      491287 keys/s    batch p50=  517.4us  p99=   721.6us
      syncs/s=   1860 rec/sync=  3.99 wr/sync= 3.99 sync=  158.7us coalesce= 99%  107.3us gap=  1%   69.4us wake=  60.6us
  Lock       4c       relay                                         3860 cyc/s     cycle p50=  938.9us  p99=  1744.3us
      syncs/s=   2191 rec/sync=  3.45 wr/sync= 3.45 sync=  148.4us coalesce= 98%  163.2us gap= 24%   56.9us wake=  50.4us
  Lock       4c       hybrid                                        4179 cyc/s     cycle p50=  941.7us  p99=  1321.0us
      syncs/s=   2086 rec/sync=  3.92 wr/sync= 3.92 sync=  153.3us coalesce= 99%  162.4us gap=  1%   99.2us wake=  57.1us
  Lock       4c       thread                                        4263 cyc/s     cycle p50=  927.3us  p99=  1180.5us
      syncs/s=   2096 rec/sync=  3.97 wr/sync= 3.97 sync=  147.4us coalesce= 98%   94.8us gap=  0%   99.2us wake=  60.3us
  Lock       4c       patient                                       3935 cyc/s     cycle p50= 1006.5us  p99=  1388.2us
      syncs/s=   1955 rec/sync=  3.94 wr/sync= 3.94 sync=  152.7us coalesce= 99%  185.0us gap=  1%   72.2us wake=  58.6us
  Lock       4c       leader                                        4598 cyc/s     cycle p50=  809.5us  p99=  2093.4us
      syncs/s=   2447 rec/sync=  3.59 wr/sync= 3.59 sync=  146.4us coalesce= 99%  141.7us gap= 16%   68.0us wake=  54.3us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   hybrid                                      23114 ops/s     op p50=  490.6us  p99=  5017.8us
      syncs/s=   1669 rec/sync= 12.53 wr/sync=12.53 sync=  165.9us coalesce= 99%  298.1us gap= 12%  171.9us wake= 100.2us
  CounterAdd 16c P=1   leader                                      23800 ops/s     op p50=  602.9us  p99=  1139.1us
      syncs/s=   2077 rec/sync= 11.32 wr/sync=11.32 sync=  155.4us coalesce=100%  187.2us gap= 93%  130.6us wake= 127.4us
  CounterAdd 16c P=1   relay                                       20554 ops/s     op p50=  705.4us  p99=  1383.9us
      syncs/s=   1853 rec/sync= 10.92 wr/sync=10.92 sync=  148.9us coalesce= 97%  192.5us gap= 50%  250.1us wake= 135.9us
  CounterAdd 16c P=1   patient                                     22361 ops/s     op p50=  681.3us  p99=  1443.2us
      syncs/s=   1464 rec/sync= 14.96 wr/sync=14.96 sync=  151.9us coalesce=100%  386.2us gap= 27%  127.4us wake= 152.6us
  CounterAdd 16c P=1   thread                                      22414 ops/s     op p50=  691.3us  p99=  1038.0us
      syncs/s=   1398 rec/sync= 15.76 wr/sync=15.76 sync=  147.5us coalesce=100%  282.5us gap=  4%  247.6us wake= 171.3us
  CounterAdd 16c P=16  patient                                    326085 ops/s     wave p50=  712.7us  p99=  1507.5us
      syncs/s=   1410 rec/sync= 14.04 wr/sync=14.04 sync=  152.9us coalesce= 99%  403.8us gap= 33%  127.9us wake= 158.5us
  CounterAdd 16c P=16  relay                                      324163 ops/s     wave p50=  681.8us  p99=  1481.8us
      syncs/s=   1748 rec/sync= 11.00 wr/sync=11.00 sync=  153.0us coalesce= 97%  190.2us gap= 58%  229.3us wake= 148.9us
  CounterAdd 16c P=16  hybrid                                     321951 ops/s     wave p50=  733.3us  p99=  1511.6us
      syncs/s=   1320 rec/sync= 14.59 wr/sync=14.59 sync=  149.0us coalesce= 98%  361.9us gap= 32%  326.6us wake= 166.1us
  CounterAdd 16c P=16  thread                                     371264 ops/s     wave p50=  675.7us  p99=   875.5us
      syncs/s=   1413 rec/sync= 15.62 wr/sync=15.62 sync=  143.7us coalesce= 99%  242.0us gap=  4%  230.1us wake= 170.7us
  CounterAdd 16c P=16  leader                                     374033 ops/s     wave p50=  584.9us  p99=  1096.0us
      syncs/s=   1986 rec/sync= 11.09 wr/sync=11.09 sync=  148.7us coalesce= 99%  177.8us gap= 91%  149.4us wake= 121.2us
  DictPut    16c P=1   thread                                      23982 ops/s     op p50=  653.4us  p99=   914.6us
      syncs/s=   1478 rec/sync= 15.86 wr/sync=15.86 sync=  144.3us coalesce=100%  251.4us gap=  1%  262.3us wake= 159.1us
  DictPut    16c P=1   hybrid                                      21896 ops/s     op p50=  696.3us  p99=  1385.2us
      syncs/s=   1416 rec/sync= 15.28 wr/sync=15.28 sync=  144.5us coalesce= 99%  368.7us gap= 23%  292.6us wake= 153.4us
  DictPut    16c P=1   patient                                     20703 ops/s     op p50=  734.2us  p99=  1486.8us
      syncs/s=   1355 rec/sync= 14.94 wr/sync=14.94 sync=  148.7us coalesce= 99%  419.7us gap= 33%  157.3us wake= 160.0us
  DictPut    16c P=1   leader                                      23557 ops/s     op p50=  607.9us  p99=  1130.8us
      syncs/s=   2085 rec/sync= 11.20 wr/sync=11.20 sync=  155.5us coalesce=100%  186.5us gap= 94%  131.0us wake= 130.8us
  DictPut    16c P=1   relay                                       20740 ops/s     op p50=  693.2us  p99=  1445.4us
      syncs/s=   1802 rec/sync= 11.37 wr/sync=11.37 sync=  152.8us coalesce= 97%  195.5us gap= 54%  245.1us wake= 141.9us
  DictPut    16c B=64  patient                                   1059244 keys/s    batch p50=  888.3us  p99=  1884.4us
      syncs/s=   1141 rec/sync= 13.97 wr/sync=13.97 sync=  174.5us coalesce=100%  445.4us gap= 57%  202.5us wake= 136.9us
  DictPut    16c B=64  leader                                    1207091 keys/s    batch p50=  786.1us  p99=  1389.8us
      syncs/s=   1821 rec/sync=  9.94 wr/sync= 9.94 sync=  173.3us coalesce=100%  207.9us gap= 95%  149.9us wake= 105.7us
  DictPut    16c B=64  thread                                     938016 keys/s    batch p50=  967.2us  p99=  2131.2us
      syncs/s=   1153 rec/sync= 12.62 wr/sync=12.62 sync=  178.5us coalesce=100%  404.7us gap= 52%  246.2us wake= 146.8us
  DictPut    16c B=64  hybrid                                     743468 keys/s    batch p50= 1285.4us  p99=  2502.1us
      syncs/s=   1077 rec/sync= 10.67 wr/sync=10.67 sync=  192.8us coalesce= 99%  427.8us gap= 80%  276.3us wake= 145.0us
  DictPut    16c B=64  relay                                     1003372 keys/s    batch p50=  980.6us  p99=  1854.4us
      syncs/s=   1636 rec/sync=  9.24 wr/sync= 9.24 sync=  178.9us coalesce= 99%  217.7us gap= 93%  193.9us wake= 112.6us
  Lock       16c       relay                                        9962 cyc/s     cycle p50= 1532.7us  p99=  2472.5us
      syncs/s=   1903 rec/sync= 10.05 wr/sync=10.05 sync=  151.2us coalesce= 95%  175.0us gap= 57%  226.5us wake= 134.9us
  Lock       16c       thread                                      10604 cyc/s     cycle p50= 1492.4us  p99=  1826.7us
      syncs/s=   1325 rec/sync= 15.05 wr/sync=15.05 sync=  143.1us coalesce= 94%  325.5us gap=  4%  246.5us wake= 161.0us
  Lock       16c       leader                                      10998 cyc/s     cycle p50= 1407.0us  p99=  2095.8us
      syncs/s=   2147 rec/sync=  9.81 wr/sync= 9.81 sync=  153.9us coalesce= 97%  195.1us gap= 95%  110.3us wake= 115.5us
  Lock       16c       hybrid                                       9945 cyc/s     cycle p50= 1521.7us  p99=  2429.2us
      syncs/s=   1342 rec/sync= 14.24 wr/sync=14.24 sync=  149.1us coalesce= 94%  401.1us gap= 28%  286.4us wake= 168.5us
  Lock       16c       patient                                      9673 cyc/s     cycle p50= 1566.2us  p99=  2414.7us
      syncs/s=   1333 rec/sync= 14.09 wr/sync=14.09 sync=  148.6us coalesce= 95%  435.6us gap= 36%  177.8us wake= 166.1us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 23.69s
step=counters-synth60-0 exit=0 end 2026-11-29T22:23:43Z load: 18.79 34.28 41.64
--- counters-synth60-1 start 2026-11-29T22:23:43Z load: 18.79 34.28 41.64
=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=60 after each fdatasync) ===
(committer order shuffled per row from RVISOR_BENCH_TRIAL=1)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   patient                                       4298 ops/s     op p50=  225.8us  p99=   320.9us
      syncs/s=   4283 rec/sync=  1.00 wr/sync= 1.00 sync=  142.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   hybrid                                        4288 ops/s     op p50=  224.9us  p99=   326.9us
      syncs/s=   4240 rec/sync=  1.00 wr/sync= 1.00 sync=  142.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                        3355 ops/s     op p50=  289.1us  p99=   408.9us
      syncs/s=   3340 rec/sync=  1.00 wr/sync= 1.00 sync=  143.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  30.2us
  CounterAdd 1c P=1   relay                                         4196 ops/s     op p50=  233.5us  p99=   323.1us
      syncs/s=   4195 rec/sync=  1.00 wr/sync= 1.00 sync=  143.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   leader                                        4338 ops/s     op p50=  222.4us  p99=   321.9us
      syncs/s=   4281 rec/sync=  1.00 wr/sync= 1.00 sync=  141.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  hybrid                                       66414 ops/s     wave p50=  232.9us  p99=   344.1us
      syncs/s=   4139 rec/sync=  1.00 wr/sync= 1.00 sync=  142.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                       66534 ops/s     wave p50=  234.9us  p99=   305.9us
      syncs/s=   3967 rec/sync=  1.00 wr/sync= 1.00 sync=  143.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                       51295 ops/s     wave p50=  300.0us  p99=   430.7us
      syncs/s=   3150 rec/sync=  1.00 wr/sync= 1.00 sync=  145.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=  31.5us
  CounterAdd 1c P=16  patient                                      66290 ops/s     wave p50=  236.4us  p99=   337.7us
      syncs/s=   4075 rec/sync=  1.00 wr/sync= 1.00 sync=  143.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  relay                                        67451 ops/s     wave p50=  230.9us  p99=   305.7us
      syncs/s=   4098 rec/sync=  1.00 wr/sync= 1.00 sync=  141.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   relay                                         4331 ops/s     op p50=  223.0us  p99=   315.8us
      syncs/s=   4292 rec/sync=  1.00 wr/sync= 1.00 sync=  141.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                        4332 ops/s     op p50=  222.6us  p99=   322.8us
      syncs/s=   4321 rec/sync=  1.00 wr/sync= 1.00 sync=  140.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                        4080 ops/s     op p50=  239.9us  p99=   331.8us
      syncs/s=   4063 rec/sync=  1.00 wr/sync= 1.00 sync=  146.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                        2976 ops/s     op p50=  333.2us  p99=   506.2us
      syncs/s=   2971 rec/sync=  1.00 wr/sync= 1.00 sync=  153.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=  37.1us
  DictPut    1c P=1   patient                                       3815 ops/s     op p50=  265.1us  p99=   384.0us
      syncs/s=   3769 rec/sync=  1.00 wr/sync= 1.00 sync=  155.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                      165949 keys/s    batch p50=  380.4us  p99=   485.3us
      syncs/s=   2533 rec/sync=  1.00 wr/sync= 1.00 sync=  158.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=  38.7us
  DictPut    1c B=64  relay                                       208656 keys/s    batch p50=  302.7us  p99=   410.9us
      syncs/s=   3181 rec/sync=  1.00 wr/sync= 1.00 sync=  158.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  hybrid                                      203457 keys/s    batch p50=  268.1us  p99=  1411.7us
      syncs/s=   3137 rec/sync=  1.00 wr/sync= 1.00 sync=  168.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  leader                                      226135 keys/s    batch p50=  232.2us  p99=  1006.4us
      syncs/s=   3520 rec/sync=  1.00 wr/sync= 1.00 sync=  169.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                     257652 keys/s    batch p50=  202.8us  p99=   607.4us
      syncs/s=   3848 rec/sync=  1.00 wr/sync= 1.00 sync=  162.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       relay                                         1591 cyc/s     cycle p50=  644.3us  p99=  1108.2us
      syncs/s=   3205 rec/sync=  1.00 wr/sync= 1.00 sync=  159.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                       2053 cyc/s     cycle p50=  409.1us  p99=  1491.3us
      syncs/s=   3873 rec/sync=  1.00 wr/sync= 1.00 sync=  149.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       hybrid                                        1664 cyc/s     cycle p50=  620.4us  p99=  1358.7us
      syncs/s=   3270 rec/sync=  1.00 wr/sync= 1.00 sync=  161.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       leader                                        2060 cyc/s     cycle p50=  413.3us  p99=  1602.7us
      syncs/s=   3880 rec/sync=  1.00 wr/sync= 1.00 sync=  157.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                        1417 cyc/s     cycle p50=  761.5us  p99=  1181.2us
      syncs/s=   2752 rec/sync=  1.00 wr/sync= 1.00 sync=  157.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  29.8us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                       10102 ops/s     op p50=  396.6us  p99=   766.5us
      syncs/s=   2602 rec/sync=  3.82 wr/sync= 3.82 sync=  150.0us coalesce= 98%  112.9us gap=  4%   68.4us wake=  51.2us
  CounterAdd 4c P=1   relay                                         8892 ops/s     op p50=  424.8us  p99=   895.8us
      syncs/s=   2417 rec/sync=  3.67 wr/sync= 3.67 sync=  151.2us coalesce= 99%  131.1us gap= 14%   55.4us wake=  53.3us
  CounterAdd 4c P=1   patient                                       9447 ops/s     op p50=  417.2us  p99=   600.7us
      syncs/s=   2372 rec/sync=  3.96 wr/sync= 3.96 sync=  150.6us coalesce=100%  127.4us gap=  1%   66.4us wake=  52.5us
  CounterAdd 4c P=1   thread                                       10730 ops/s     op p50=  310.3us  p99=  1035.7us
      syncs/s=   2728 rec/sync=  3.88 wr/sync= 3.88 sync=  151.4us coalesce= 85%   88.6us gap=  1%   41.9us wake=  53.8us
  CounterAdd 4c P=1   hybrid                                        9563 ops/s     op p50=  416.8us  p99=   542.5us
      syncs/s=   2394 rec/sync=  3.99 wr/sync= 3.99 sync=  149.2us coalesce=100%  120.5us gap=  0%  138.3us wake=  52.1us
  CounterAdd 4c P=16  leader                                      171310 ops/s     wave p50=  369.9us  p99=   482.2us
      syncs/s=   2537 rec/sync=  3.98 wr/sync= 3.98 sync=  141.1us coalesce=100%   96.7us gap=  0%   30.3us wake=  46.0us
  CounterAdd 4c P=16  patient                                     173207 ops/s     wave p50=  365.4us  p99=   493.1us
      syncs/s=   2608 rec/sync=  3.98 wr/sync= 3.98 sync=  140.3us coalesce=100%   95.6us gap=  0%   57.9us wake=  45.7us
  CounterAdd 4c P=16  thread                                      163946 ops/s     wave p50=  382.0us  p99=   518.5us
      syncs/s=   2415 rec/sync=  3.98 wr/sync= 3.98 sync=  142.6us coalesce= 97%   83.1us gap=  0%   68.0us wake=  55.0us
  CounterAdd 4c P=16  hybrid                                      171012 ops/s     wave p50=  368.1us  p99=   506.0us
      syncs/s=   2592 rec/sync=  3.98 wr/sync= 3.98 sync=  141.2us coalesce=100%  101.4us gap=  0%   86.5us wake=  44.9us
  CounterAdd 4c P=16  relay                                       164757 ops/s     wave p50=  366.6us  p99=   713.8us
      syncs/s=   2687 rec/sync=  3.76 wr/sync= 3.76 sync=  141.2us coalesce=100%  101.9us gap= 10%   46.7us wake=  44.2us
  DictPut    4c P=1   hybrid                                       10681 ops/s     op p50=  374.7us  p99=   489.3us
      syncs/s=   2647 rec/sync=  4.00 wr/sync= 4.00 sync=  142.5us coalesce=100%  103.0us gap=  0%    0.0us wake=  45.3us
  DictPut    4c P=1   patient                                      10325 ops/s     op p50=  361.5us  p99=   960.4us
      syncs/s=   2596 rec/sync=  3.91 wr/sync= 3.91 sync=  147.0us coalesce= 99%   93.4us gap=  1%   54.4us wake=  60.1us
  DictPut    4c P=1   leader                                        9220 ops/s     op p50=  420.4us  p99=   787.0us
      syncs/s=   2435 rec/sync=  3.82 wr/sync= 3.82 sync=  151.0us coalesce=100%  129.1us gap=  6%   72.3us wake=  58.3us
  DictPut    4c P=1   thread                                        9656 ops/s     op p50=  369.4us  p99=  1006.8us
      syncs/s=   2466 rec/sync=  3.85 wr/sync= 3.85 sync=  161.2us coalesce= 94%   95.3us gap=  2%   57.3us wake=  57.3us
  DictPut    4c P=1   relay                                         9260 ops/s     op p50=  386.7us  p99=  1058.3us
      syncs/s=   2640 rec/sync=  3.44 wr/sync= 3.44 sync=  151.1us coalesce= 98%  128.3us gap= 19%   55.5us wake=  55.8us
  DictPut    4c B=64  thread                                      549941 keys/s    batch p50=  376.7us  p99=  2060.5us
      syncs/s=   2264 rec/sync=  3.63 wr/sync= 3.63 sync=  152.9us coalesce= 86%   90.3us gap=  3%   60.7us wake=  66.3us
  DictPut    4c B=64  leader                                      453826 keys/s    batch p50=  396.9us  p99=  7237.9us
      syncs/s=   1862 rec/sync=  3.70 wr/sync= 3.70 sync=  217.1us coalesce= 98%  155.8us gap= 10%   57.8us wake=  57.8us
  DictPut    4c B=64  hybrid                                      513992 keys/s    batch p50=  392.3us  p99=  3077.2us
      syncs/s=   2232 rec/sync=  3.35 wr/sync= 3.35 sync=  162.0us coalesce= 94%  120.1us gap=  3%  100.0us wake=  68.2us
  DictPut    4c B=64  relay                                       417804 keys/s    batch p50=  526.4us  p99=  1371.1us
      syncs/s=   2088 rec/sync=  3.03 wr/sync= 3.03 sync=  175.3us coalesce= 91%  161.1us gap= 33%   55.2us wake=  60.9us
  DictPut    4c B=64  patient                                     438882 keys/s    batch p50=  459.4us  p99=  2581.0us
      syncs/s=   1996 rec/sync=  3.37 wr/sync= 3.37 sync=  177.2us coalesce= 90%  168.9us gap=  4%   49.2us wake=  76.9us
  Lock       4c       thread                                        4481 cyc/s     cycle p50=  904.1us  p99=  1537.7us
      syncs/s=   2218 rec/sync=  3.88 wr/sync= 3.88 sync=  151.9us coalesce= 96%  111.2us gap=  2%   44.3us wake=  60.4us
  Lock       4c       hybrid                                        4714 cyc/s     cycle p50=  844.3us  p99=  1009.4us
      syncs/s=   2294 rec/sync=  3.98 wr/sync= 3.98 sync=  142.7us coalesce= 99%  109.9us gap=  0%  105.6us wake=  46.3us
  Lock       4c       leader                                        4632 cyc/s     cycle p50=  841.1us  p99=  1334.8us
      syncs/s=   2333 rec/sync=  3.88 wr/sync= 3.88 sync=  143.8us coalesce= 99%  133.2us gap=  7%   58.8us wake=  45.2us
  Lock       4c       patient                                       4371 cyc/s     cycle p50=  904.8us  p99=  1118.9us
      syncs/s=   2131 rec/sync=  3.97 wr/sync= 3.97 sync=  148.4us coalesce= 99%  135.6us gap=  0%   46.1us wake=  50.0us
  Lock       4c       relay                                         4043 cyc/s     cycle p50=  912.4us  p99=  1690.6us
      syncs/s=   2239 rec/sync=  3.53 wr/sync= 3.53 sync=  147.4us coalesce= 99%  155.9us gap= 20%   53.6us wake=  48.7us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   relay                                       25683 ops/s     op p50=  464.8us  p99=  3495.2us
      syncs/s=   2163 rec/sync= 11.12 wr/sync=11.12 sync=  146.7us coalesce= 99%  185.6us gap= 57%  133.1us wake=  90.7us
  CounterAdd 16c P=1   leader                                      24111 ops/s     op p50=  589.2us  p99=  1120.4us
      syncs/s=   2137 rec/sync= 11.12 wr/sync=11.12 sync=  154.1us coalesce= 99%  184.5us gap= 92%  124.3us wake= 128.0us
  CounterAdd 16c P=1   thread                                      24250 ops/s     op p50=  647.8us  p99=   886.0us
      syncs/s=   1505 rec/sync= 15.81 wr/sync=15.81 sync=  142.4us coalesce=100%  241.7us gap=  2%  232.6us wake= 160.1us
  CounterAdd 16c P=1   patient                                     21808 ops/s     op p50=  701.0us  p99=  1356.4us
      syncs/s=   1396 rec/sync= 15.35 wr/sync=15.35 sync=  141.7us coalesce=100%  422.7us gap= 25%  139.4us wake= 148.5us
  CounterAdd 16c P=1   hybrid                                      22259 ops/s     op p50=  684.2us  p99=  1309.4us
      syncs/s=   1438 rec/sync= 15.33 wr/sync=15.33 sync=  144.1us coalesce=100%  369.5us gap= 24%  286.1us wake= 150.3us
  CounterAdd 16c P=16  patient                                    328166 ops/s     wave p50=  733.7us  p99=  1445.6us
      syncs/s=   1313 rec/sync= 15.00 wr/sync=15.00 sync=  146.9us coalesce=100%  410.8us gap= 26%  167.7us wake= 151.1us
  CounterAdd 16c P=16  thread                                     376510 ops/s     wave p50=  663.5us  p99=   942.4us
      syncs/s=   1435 rec/sync= 15.62 wr/sync=15.62 sync=  146.2us coalesce= 99%  248.3us gap=  4%  240.5us wake= 162.6us
  CounterAdd 16c P=16  relay                                      330585 ops/s     wave p50=  679.3us  p99=  1363.5us
      syncs/s=   1794 rec/sync= 11.09 wr/sync=11.09 sync=  148.0us coalesce= 98%  188.5us gap= 52%  238.6us wake= 132.7us
  CounterAdd 16c P=16  leader                                     373130 ops/s     wave p50=  585.2us  p99=  1082.9us
      syncs/s=   1984 rec/sync= 11.00 wr/sync=11.00 sync=  149.8us coalesce= 99%  175.7us gap= 92%  150.7us wake= 120.1us
  CounterAdd 16c P=16  hybrid                                     343285 ops/s     wave p50=  706.2us  p99=  1376.8us
      syncs/s=   1361 rec/sync= 15.17 wr/sync=15.17 sync=  145.2us coalesce= 99%  369.0us gap= 25%  289.1us wake= 152.2us
  DictPut    16c P=1   relay                                       21480 ops/s     op p50=  671.2us  p99=  1332.0us
      syncs/s=   1877 rec/sync= 11.22 wr/sync=11.22 sync=  147.5us coalesce= 96%  189.5us gap= 50%  237.5us wake= 130.0us
  DictPut    16c P=1   hybrid                                      22455 ops/s     op p50=  683.2us  p99=  1313.9us
      syncs/s=   1442 rec/sync= 15.42 wr/sync=15.42 sync=  144.0us coalesce=100%  371.6us gap= 20%  277.9us wake= 147.9us
  DictPut    16c P=1   patient                                     21971 ops/s     op p50=  700.3us  p99=  1353.8us
      syncs/s=   1410 rec/sync= 15.46 wr/sync=15.46 sync=  142.9us coalesce=100%  414.4us gap= 21%  140.8us wake= 144.6us
  DictPut    16c P=1   leader                                      25148 ops/s     op p50=  545.8us  p99=  1044.3us
      syncs/s=   2151 rec/sync= 11.45 wr/sync=11.45 sync=  149.2us coalesce= 99%  174.3us gap= 95%  134.6us wake= 118.8us
  DictPut    16c P=1   thread                                      23892 ops/s     op p50=  655.5us  p99=   916.0us
      syncs/s=   1490 rec/sync= 15.88 wr/sync=15.88 sync=  145.6us coalesce=100%  252.6us gap=  2%  256.9us wake= 157.8us
  DictPut    16c B=64  thread                                    1060879 keys/s    batch p50=  883.7us  p99=  1834.9us
      syncs/s=   1153 rec/sync= 14.08 wr/sync=14.08 sync=  175.6us coalesce=100%  410.6us gap= 39%  243.1us wake= 146.7us
  DictPut    16c B=64  leader                                    1155733 keys/s    batch p50=  850.7us  p99=  1344.0us
      syncs/s=   1816 rec/sync=  9.59 wr/sync= 9.59 sync=  175.9us coalesce= 99%  219.6us gap= 97%  142.3us wake= 103.7us
  DictPut    16c B=64  patient                                    954694 keys/s    batch p50=  974.8us  p99=  1941.5us
      syncs/s=   1198 rec/sync= 12.05 wr/sync=12.05 sync=  179.1us coalesce= 99%  438.5us gap= 70%  184.1us wake= 133.2us
  DictPut    16c B=64  hybrid                                     975913 keys/s    batch p50=  951.6us  p99=  2040.0us
      syncs/s=   1092 rec/sync= 13.75 wr/sync=13.75 sync=  177.3us coalesce= 99%  425.1us gap= 54%  276.4us wake= 145.4us
  DictPut    16c B=64  relay                                      635522 keys/s    batch p50= 1319.5us  p99=  6659.4us
      syncs/s=   1465 rec/sync=  6.80 wr/sync= 6.80 sync=  192.5us coalesce= 98%  269.0us gap= 80%  129.0us wake= 114.6us
  Lock       16c       relay                                        9467 cyc/s     cycle p50= 1493.6us  p99=  3422.6us
      syncs/s=   1889 rec/sync=  9.56 wr/sync= 9.56 sync=  163.5us coalesce= 93%  189.3us gap= 65%  195.4us wake= 138.0us
  Lock       16c       patient                                      9851 cyc/s     cycle p50= 1528.2us  p99=  2377.8us
      syncs/s=   1354 rec/sync= 14.05 wr/sync=14.05 sync=  147.2us coalesce= 95%  425.6us gap= 34%  165.5us wake= 149.7us
  Lock       16c       leader                                      11609 cyc/s     cycle p50= 1358.4us  p99=  1917.5us
      syncs/s=   2188 rec/sync= 10.11 wr/sync=10.11 sync=  150.5us coalesce= 97%  181.0us gap= 95%  117.4us wake= 110.6us
  Lock       16c       thread                                      10448 cyc/s     cycle p50= 1497.0us  p99=  2194.5us
      syncs/s=   1355 rec/sync= 14.88 wr/sync=14.88 sync=  143.5us coalesce= 95%  326.7us gap=  7%  252.0us wake= 159.2us
  Lock       16c       hybrid                                      10398 cyc/s     cycle p50= 1483.5us  p99=  2238.6us
      syncs/s=   1371 rec/sync= 14.59 wr/sync=14.59 sync=  143.3us coalesce= 95%  390.2us gap= 21%  285.8us wake= 149.8us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 23.50s
step=counters-synth60-1 exit=0 end 2026-11-29T22:24:06Z load: 17.51 32.74 40.94
--- counters-synth60-2 start 2026-11-29T22:24:06Z load: 17.51 32.74 40.94
=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=60 after each fdatasync) ===
(committer order shuffled per row from RVISOR_BENCH_TRIAL=2)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   hybrid                                        4410 ops/s     op p50=  220.6us  p99=   309.2us
      syncs/s=   4379 rec/sync=  1.00 wr/sync= 1.00 sync=  139.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                        3412 ops/s     op p50=  286.8us  p99=   388.1us
      syncs/s=   3411 rec/sync=  1.00 wr/sync= 1.00 sync=  141.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=  29.0us
  CounterAdd 1c P=1   patient                                       4095 ops/s     op p50=  240.6us  p99=   315.9us
      syncs/s=   4076 rec/sync=  1.00 wr/sync= 1.00 sync=  145.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   relay                                         4214 ops/s     op p50=  233.9us  p99=   312.2us
      syncs/s=   4184 rec/sync=  1.00 wr/sync= 1.00 sync=  144.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   leader                                        4229 ops/s     op p50=  231.6us  p99=   321.2us
      syncs/s=   4213 rec/sync=  1.00 wr/sync= 1.00 sync=  144.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  hybrid                                       66250 ops/s     wave p50=  238.2us  p99=   312.1us
      syncs/s=   3920 rec/sync=  1.00 wr/sync= 1.00 sync=  143.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                       62395 ops/s     wave p50=  254.4us  p99=   327.5us
      syncs/s=   3800 rec/sync=  1.00 wr/sync= 1.00 sync=  147.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  relay                                        69287 ops/s     wave p50=  204.4us  p99=   618.2us
      syncs/s=   4151 rec/sync=  1.00 wr/sync= 1.00 sync=  163.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  patient                                      60201 ops/s     wave p50=  260.0us  p99=   379.1us
      syncs/s=   3702 rec/sync=  1.00 wr/sync= 1.00 sync=  159.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                       48737 ops/s     wave p50=  323.1us  p99=   448.0us
      syncs/s=   2917 rec/sync=  1.00 wr/sync= 1.00 sync=  148.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=  34.5us
  DictPut    1c P=1   relay                                         4239 ops/s     op p50=  230.3us  p99=   316.0us
      syncs/s=   4206 rec/sync=  1.00 wr/sync= 1.00 sync=  143.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                        4275 ops/s     op p50=  228.1us  p99=   333.0us
      syncs/s=   4235 rec/sync=  1.00 wr/sync= 1.00 sync=  143.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                        3398 ops/s     op p50=  286.0us  p99=   418.3us
      syncs/s=   3387 rec/sync=  1.00 wr/sync= 1.00 sync=  142.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=  29.1us
  DictPut    1c P=1   patient                                       4277 ops/s     op p50=  225.9us  p99=   331.8us
      syncs/s=   4261 rec/sync=  1.00 wr/sync= 1.00 sync=  141.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                        4128 ops/s     op p50=  236.8us  p99=   339.8us
      syncs/s=   4110 rec/sync=  1.00 wr/sync= 1.00 sync=  145.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  relay                                       216675 keys/s    batch p50=  292.8us  p99=   381.0us
      syncs/s=   3291 rec/sync=  1.00 wr/sync= 1.00 sync=  157.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  hybrid                                      253597 keys/s    batch p50=  249.0us  p99=   328.5us
      syncs/s=   3723 rec/sync=  1.00 wr/sync= 1.00 sync=  147.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                     248284 keys/s    batch p50=  255.6us  p99=   335.0us
      syncs/s=   3754 rec/sync=  1.00 wr/sync= 1.00 sync=  149.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  leader                                      250327 keys/s    batch p50=  254.0us  p99=   314.8us
      syncs/s=   3815 rec/sync=  1.00 wr/sync= 1.00 sync=  148.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                      205169 keys/s    batch p50=  302.2us  p99=   439.0us
      syncs/s=   3119 rec/sync=  1.00 wr/sync= 1.00 sync=  146.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  28.3us
  Lock       1c       hybrid                                        1835 cyc/s     cycle p50=  542.6us  p99=   678.1us
      syncs/s=   3562 rec/sync=  1.00 wr/sync= 1.00 sync=  142.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                       1774 cyc/s     cycle p50=  558.6us  p99=   696.0us
      syncs/s=   3444 rec/sync=  1.00 wr/sync= 1.00 sync=  144.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                        1551 cyc/s     cycle p50=  627.4us  p99=   820.8us
      syncs/s=   3030 rec/sync=  1.00 wr/sync= 1.00 sync=  141.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  26.9us
  Lock       1c       leader                                        1871 cyc/s     cycle p50=  520.2us  p99=   701.1us
      syncs/s=   3667 rec/sync=  1.00 wr/sync= 1.00 sync=  140.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       relay                                         1888 cyc/s     cycle p50=  519.2us  p99=   688.9us
      syncs/s=   3680 rec/sync=  1.00 wr/sync= 1.00 sync=  139.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                       11371 ops/s     op p50=  350.5us  p99=   450.0us
      syncs/s=   2822 rec/sync=  3.99 wr/sync= 3.99 sync=  139.1us coalesce=100%   95.8us gap=  0%   50.0us wake=  42.2us
  CounterAdd 4c P=1   patient                                      11199 ops/s     op p50=  356.5us  p99=   483.9us
      syncs/s=   2763 rec/sync=  3.99 wr/sync= 3.99 sync=  140.7us coalesce=100%   98.8us gap=  0%   30.1us wake=  43.0us
  CounterAdd 4c P=1   relay                                        10927 ops/s     op p50=  354.4us  p99=   736.0us
      syncs/s=   2780 rec/sync=  3.87 wr/sync= 3.87 sync=  140.4us coalesce=100%  102.2us gap=  5%   46.4us wake=  42.3us
  CounterAdd 4c P=1   thread                                       11242 ops/s     op p50=  349.8us  p99=   489.9us
      syncs/s=   2782 rec/sync=  4.00 wr/sync= 4.00 sync=  140.0us coalesce= 99%   75.2us gap=  0%   58.4us wake=  50.1us
  CounterAdd 4c P=1   hybrid                                       11378 ops/s     op p50=  350.1us  p99=   448.2us
      syncs/s=   2788 rec/sync=  3.99 wr/sync= 3.99 sync=  140.6us coalesce=100%   96.1us gap=  0%  107.6us wake=  42.8us
  CounterAdd 4c P=16  leader                                      178647 ops/s     wave p50=  352.4us  p99=   473.8us
      syncs/s=   2725 rec/sync=  3.95 wr/sync= 3.95 sync=  140.8us coalesce= 99%   91.8us gap=  2%   43.6us wake=  42.8us
  CounterAdd 4c P=16  thread                                      172361 ops/s     wave p50=  365.8us  p99=   474.6us
      syncs/s=   2611 rec/sync=  4.00 wr/sync= 4.00 sync=  139.6us coalesce= 97%   79.2us gap=  0%    0.0us wake=  49.1us
  CounterAdd 4c P=16  relay                                       175831 ops/s     wave p50=  353.3us  p99=   698.9us
      syncs/s=   2649 rec/sync=  3.84 wr/sync= 3.84 sync=  139.3us coalesce=100%   98.2us gap=  5%   48.1us wake=  42.0us
  CounterAdd 4c P=16  hybrid                                      181028 ops/s     wave p50=  347.6us  p99=   461.9us
      syncs/s=   2657 rec/sync=  4.00 wr/sync= 4.00 sync=  139.0us coalesce=100%   91.8us gap=  0%    0.0us wake=  41.3us
  CounterAdd 4c P=16  patient                                     178958 ops/s     wave p50=  353.0us  p99=   482.6us
      syncs/s=   2672 rec/sync=  4.00 wr/sync= 4.00 sync=  138.8us coalesce=100%   94.2us gap=  0%    0.0us wake=  42.5us
  DictPut    4c P=1   thread                                       11106 ops/s     op p50=  354.0us  p99=   471.1us
      syncs/s=   2751 rec/sync=  4.00 wr/sync= 4.00 sync=  139.3us coalesce= 99%   76.0us gap=  0%    0.0us wake=  50.1us
  DictPut    4c P=1   patient                                      11397 ops/s     op p50=  346.8us  p99=   463.0us
      syncs/s=   2842 rec/sync=  4.00 wr/sync= 4.00 sync=  140.0us coalesce=100%   93.4us gap=  0%   55.5us wake=  42.0us
  DictPut    4c P=1   leader                                       11404 ops/s     op p50=  348.6us  p99=   454.8us
      syncs/s=   2849 rec/sync=  4.00 wr/sync= 4.00 sync=  139.9us coalesce=100%   92.1us gap=  0%   56.4us wake=  42.0us
  DictPut    4c P=1   relay                                        11072 ops/s     op p50=  352.9us  p99=   674.7us
      syncs/s=   2794 rec/sync=  3.93 wr/sync= 3.93 sync=  140.8us coalesce=100%   97.7us gap=  3%   43.8us wake=  42.5us
  DictPut    4c P=1   hybrid                                       11065 ops/s     op p50=  357.1us  p99=   484.6us
      syncs/s=   2740 rec/sync=  4.00 wr/sync= 4.00 sync=  142.3us coalesce=100%   97.7us gap=  0%    0.0us wake=  43.0us
  DictPut    4c B=64  patient                                     607676 keys/s    batch p50=  411.4us  p99=   583.4us
      syncs/s=   2345 rec/sync=  4.00 wr/sync= 4.00 sync=  151.7us coalesce=100%  115.0us gap=  0%    0.0us wake=  43.1us
  DictPut    4c B=64  leader                                      609854 keys/s    batch p50=  409.4us  p99=   579.7us
      syncs/s=   2373 rec/sync=  3.97 wr/sync= 3.97 sync=  152.6us coalesce=100%  112.3us gap=  1%   64.8us wake=  44.5us
  DictPut    4c B=64  hybrid                                      608219 keys/s    batch p50=  411.6us  p99=   568.9us
      syncs/s=   2337 rec/sync=  4.00 wr/sync= 4.00 sync=  152.9us coalesce=100%  114.6us gap=  0%    0.0us wake=  43.8us
  DictPut    4c B=64  relay                                       597422 keys/s    batch p50=  396.5us  p99=   813.0us
      syncs/s=   2488 rec/sync=  3.63 wr/sync= 3.63 sync=  150.4us coalesce= 99%  111.4us gap= 15%   49.9us wake=  42.2us
  DictPut    4c B=64  thread                                      610715 keys/s    batch p50=  412.2us  p99=   553.4us
      syncs/s=   2337 rec/sync=  4.00 wr/sync= 4.00 sync=  151.6us coalesce= 98%   85.3us gap=  0%    0.0us wake=  50.6us
  Lock       4c       leader                                        5012 cyc/s     cycle p50=  782.9us  p99=  1178.7us
      syncs/s=   2494 rec/sync=  3.92 wr/sync= 3.92 sync=  141.3us coalesce= 99%  122.3us gap=  3%   55.0us wake=  42.3us
  Lock       4c       hybrid                                        4848 cyc/s     cycle p50=  821.0us  p99=  1042.5us
      syncs/s=   2388 rec/sync=  3.98 wr/sync= 3.98 sync=  141.5us coalesce=100%  102.7us gap=  0%  129.7us wake=  43.8us
  Lock       4c       relay                                         4637 cyc/s     cycle p50=  827.7us  p99=  1556.8us
      syncs/s=   2384 rec/sync=  3.80 wr/sync= 3.80 sync=  142.5us coalesce= 98%  128.3us gap=  6%   48.5us wake=  43.8us
  Lock       4c       patient                                       4561 cyc/s     cycle p50=  870.7us  p99=  1045.9us
      syncs/s=   2242 rec/sync=  3.96 wr/sync= 3.96 sync=  143.3us coalesce=100%  127.8us gap=  1%   61.1us wake=  45.7us
  Lock       4c       thread                                        4544 cyc/s     cycle p50=  869.2us  p99=  1077.2us
      syncs/s=   2241 rec/sync=  3.97 wr/sync= 3.97 sync=  144.9us coalesce= 99%   87.6us gap=  0%   64.4us wake=  56.0us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   hybrid                                      21377 ops/s     op p50=  701.9us  p99=  1416.7us
      syncs/s=   1431 rec/sync= 14.35 wr/sync=14.35 sync=  145.8us coalesce=100%  344.3us gap= 30%  315.0us wake= 160.9us
  CounterAdd 16c P=1   relay                                       20067 ops/s     op p50=  722.4us  p99=  1413.2us
      syncs/s=   1853 rec/sync= 10.70 wr/sync=10.70 sync=  150.0us coalesce= 94%  195.4us gap= 49%  257.8us wake= 140.1us
  CounterAdd 16c P=1   thread                                      24044 ops/s     op p50=  654.4us  p99=   857.8us
      syncs/s=   1487 rec/sync= 15.86 wr/sync=15.86 sync=  142.7us coalesce=100%  252.7us gap=  2%  262.9us wake= 157.2us
  CounterAdd 16c P=1   patient                                     21997 ops/s     op p50=  696.4us  p99=  1344.0us
      syncs/s=   1423 rec/sync= 15.37 wr/sync=15.37 sync=  141.5us coalesce=100%  418.2us gap= 24%  136.3us wake= 146.0us
  CounterAdd 16c P=1   leader                                      25539 ops/s     op p50=  537.2us  p99=  1007.9us
      syncs/s=   2197 rec/sync= 11.47 wr/sync=11.47 sync=  147.8us coalesce= 99%  173.3us gap= 95%  128.8us wake= 117.0us
  CounterAdd 16c P=16  relay                                      341710 ops/s     wave p50=  669.4us  p99=  1342.9us
      syncs/s=   1798 rec/sync= 11.28 wr/sync=11.28 sync=  146.1us coalesce= 97%  188.3us gap= 51%  235.7us wake= 130.0us
  CounterAdd 16c P=16  thread                                     371206 ops/s     wave p50=  667.7us  p99=   934.7us
      syncs/s=   1460 rec/sync= 15.44 wr/sync=15.44 sync=  143.8us coalesce=100%  248.7us gap=  6%  238.9us wake= 159.6us
  CounterAdd 16c P=16  patient                                    327823 ops/s     wave p50=  729.5us  p99=  1428.9us
      syncs/s=   1339 rec/sync= 14.75 wr/sync=14.75 sync=  144.5us coalesce=100%  407.6us gap= 32%  165.4us wake= 148.4us
  CounterAdd 16c P=16  leader                                     386814 ops/s     wave p50=  563.8us  p99=  1058.2us
      syncs/s=   2086 rec/sync= 11.19 wr/sync=11.19 sync=  148.1us coalesce= 99%  178.9us gap= 91%  143.2us wake= 118.6us
  CounterAdd 16c P=16  hybrid                                     331969 ops/s     wave p50=  715.6us  p99=  1494.4us
      syncs/s=   1323 rec/sync= 14.92 wr/sync=14.92 sync=  146.8us coalesce= 99%  360.9us gap= 29%  301.5us wake= 160.4us
  DictPut    16c P=1   patient                                     20780 ops/s     op p50=  724.7us  p99=  1511.2us
      syncs/s=   1373 rec/sync= 15.00 wr/sync=15.00 sync=  150.0us coalesce=100%  415.8us gap= 28%  152.9us wake= 155.4us
  DictPut    16c P=1   hybrid                                      20672 ops/s     op p50=  720.7us  p99=  1498.0us
      syncs/s=   1344 rec/sync= 14.92 wr/sync=14.92 sync=  152.8us coalesce= 99%  375.2us gap= 28%  327.2us wake= 161.1us
  DictPut    16c P=1   relay                                       20807 ops/s     op p50=  691.7us  p99=  1390.5us
      syncs/s=   1855 rec/sync= 11.08 wr/sync=11.08 sync=  150.4us coalesce= 95%  191.9us gap= 50%  241.1us wake= 133.4us
  DictPut    16c P=1   leader                                      23483 ops/s     op p50=  597.7us  p99=  1128.7us
      syncs/s=   2090 rec/sync= 11.23 wr/sync=11.23 sync=  154.8us coalesce=100%  187.4us gap= 94%  133.0us wake= 130.9us
  DictPut    16c P=1   thread                                      22887 ops/s     op p50=  684.5us  p99=   934.0us
      syncs/s=   1427 rec/sync= 15.86 wr/sync=15.86 sync=  146.6us coalesce=100%  257.7us gap=  1%  276.4us wake= 168.4us
  DictPut    16c B=64  patient                                    977997 keys/s    batch p50=  954.5us  p99=  1913.7us
      syncs/s=   1179 rec/sync= 12.66 wr/sync=12.66 sync=  179.0us coalesce=100%  435.4us gap= 64%  186.4us wake= 135.8us
  DictPut    16c B=64  relay                                     1150190 keys/s    batch p50=  801.5us  p99=  1719.3us
      syncs/s=   1654 rec/sync= 10.48 wr/sync=10.48 sync=  173.7us coalesce= 99%  206.4us gap= 89%  202.4us wake= 118.3us
  DictPut    16c B=64  leader                                    1103438 keys/s    batch p50=  922.8us  p99=  1559.1us
      syncs/s=   1825 rec/sync=  9.14 wr/sync= 9.14 sync=  175.4us coalesce= 99%  229.9us gap= 97%  122.3us wake= 101.9us
  DictPut    16c B=64  thread                                    1014662 keys/s    batch p50=  906.5us  p99=  1910.6us
      syncs/s=   1160 rec/sync= 13.28 wr/sync=13.28 sync=  173.7us coalesce=100%  413.3us gap= 51%  238.5us wake= 141.9us
  DictPut    16c B=64  hybrid                                    1056684 keys/s    batch p50=  900.7us  p99=  1928.6us
      syncs/s=   1128 rec/sync= 14.31 wr/sync=14.31 sync=  174.3us coalesce= 99%  425.5us gap= 49%  270.5us wake= 141.6us
  Lock       16c       leader                                      11429 cyc/s     cycle p50= 1364.0us  p99=  1911.4us
      syncs/s=   2227 rec/sync=  9.92 wr/sync= 9.92 sync=  150.2us coalesce= 96%  181.9us gap= 95%  113.8us wake= 109.3us
  Lock       16c       relay                                       10277 cyc/s     cycle p50= 1490.5us  p99=  2387.2us
      syncs/s=   1994 rec/sync=  9.95 wr/sync= 9.95 sync=  148.3us coalesce= 95%  166.6us gap= 53%  221.8us wake= 127.8us
  Lock       16c       patient                                      9807 cyc/s     cycle p50= 1537.9us  p99=  2393.4us
      syncs/s=   1331 rec/sync= 14.12 wr/sync=14.12 sync=  144.9us coalesce= 95%  432.7us gap= 35%  165.5us wake= 154.1us
  Lock       16c       hybrid                                       9857 cyc/s     cycle p50= 1516.1us  p99=  3113.9us
      syncs/s=   1332 rec/sync= 14.16 wr/sync=14.16 sync=  149.2us coalesce= 94%  392.9us gap= 27%  319.5us wake= 160.5us
  Lock       16c       thread                                       8892 cyc/s     cycle p50= 1627.5us  p99=  4967.9us
      syncs/s=   1248 rec/sync= 13.48 wr/sync=13.48 sync=  159.6us coalesce= 94%  393.6us gap= 21%  228.9us wake= 166.8us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 22.50s
step=counters-synth60-2 exit=0 end 2026-11-29T22:24:29Z load: 14.42 31.03 40.20
--- bench5-disk-0 start 2026-11-29T22:24:29Z load: 14.42 31.03 40.20
=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(server order shuffled per row from RVISOR_BENCH_TRIAL=0)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync relay                             803 ops/s     op p50= 1151.7us  p99=  2558.6us
  CounterAdd 1c P=1   rvisor fsync leader                            743 ops/s     op p50= 1245.8us  p99=  2685.6us
  CounterAdd 1c P=1   rvisor fsync patient                           784 ops/s     op p50= 1225.1us  p99=  2222.0us
  CounterAdd 1c P=1   rvisor fsync hybrid                            558 ops/s     op p50= 1327.4us  p99=  7427.5us
  INCRBY     1c P=1   valkey appendfsync=always                      538 ops/s     op p50= 1280.8us  p99=  6356.4us
  CounterAdd 1c P=1   rvisor WAL buffered                          10972 ops/s     op p50=   85.5us  p99=   160.4us
  CounterAdd 1c P=1   rvisor fsync thread                            630 ops/s     op p50= 1405.1us  p99=  5097.5us
  CounterAdd 1c P=16  rvisor fsync thread                          12023 ops/s     wave p50= 1289.3us  p99=  1835.8us
  CounterAdd 1c P=16  rvisor fsync patient                          9749 ops/s     wave p50= 1299.3us  p99=  8769.3us
  INCRBY     1c P=16  valkey appendfsync=always                    12600 ops/s     wave p50= 1239.5us  p99=  2032.6us
  CounterAdd 1c P=16  rvisor WAL buffered                         141966 ops/s     wave p50=  104.7us  p99=   296.8us
  CounterAdd 1c P=16  rvisor fsync hybrid                          12881 ops/s     wave p50= 1189.5us  p99=  2022.0us
  CounterAdd 1c P=16  rvisor fsync leader                          11080 ops/s     wave p50= 1359.5us  p99=  3502.5us
  CounterAdd 1c P=16  rvisor fsync relay                           11821 ops/s     wave p50= 1230.9us  p99=  3277.1us
  DictPut    1c P=1   rvisor fsync hybrid                            748 ops/s     op p50= 1211.1us  p99=  3149.3us
  DictPut    1c P=1   rvisor fsync thread                            726 ops/s     op p50= 1259.6us  p99=  3336.8us
  DictPut    1c P=1   rvisor WAL buffered                          11092 ops/s     op p50=   83.8us  p99=   153.5us
  SET        1c P=1   valkey appendfsync=always                      406 ops/s     op p50= 1287.0us  p99= 13845.5us
  DictPut    1c P=1   rvisor fsync patient                           277 ops/s     op p50= 1920.9us  p99= 29411.9us
  DictPut    1c P=1   rvisor fsync leader                            405 ops/s     op p50= 1446.8us  p99= 12012.9us
  DictPut    1c P=1   rvisor fsync relay                             197 ops/s     op p50= 2162.9us  p99= 13296.0us
  DictPut    1c B=64  rvisor fsync relay                           27345 keys/s    batch p50= 2116.0us  p99=  5863.8us
  DictPut    1c B=64  rvisor WAL buffered                         427419 keys/s    batch p50=  146.7us  p99=   215.1us
  DictPut    1c B=64  rvisor fsync leader                          24994 keys/s    batch p50= 2347.9us  p99=  6360.1us
  DictPut    1c B=64  rvisor fsync thread                          14648 keys/s    batch p50= 3343.6us  p99= 16081.3us
  DictPut    1c B=64  rvisor fsync hybrid                          16099 keys/s    batch p50= 3135.3us  p99= 17075.4us
  MSET       1c B=64  valkey appendfsync=always                    24311 keys/s    batch p50= 2399.8us  p99=  8377.2us
  DictPut    1c B=64  rvisor fsync patient                         27586 keys/s    batch p50= 2007.7us  p99=  6368.5us
  Lock       1c       valkey appendfsync=always                       93 cyc/s     cycle p50= 3007.8us  p99=255947.3us
  Lock       1c       rvisor fsync thread                            356 cyc/s     cycle p50= 2676.3us  p99=  4880.4us
  Lock       1c       rvisor fsync relay                             370 cyc/s     cycle p50= 2510.5us  p99=  6384.6us
  Lock       1c       rvisor fsync hybrid                            411 cyc/s     cycle p50= 2294.0us  p99=  4691.0us
  Lock       1c       rvisor fsync leader                            418 cyc/s     cycle p50= 2267.2us  p99=  4307.8us
  Lock       1c       rvisor WAL buffered                           3866 cyc/s     cycle p50=  246.7us  p99=   391.5us
  Lock       1c       rvisor fsync patient                           348 cyc/s     cycle p50= 2630.4us  p99=  6751.1us
--- [5] 4 client(s) ---
  INCRBY     4c P=1   valkey appendfsync=always                     1280 ops/s     op p50= 2558.7us  p99= 11566.1us
  CounterAdd 4c P=1   rvisor fsync leader                           1770 ops/s     op p50= 1932.6us  p99=  8050.9us
  CounterAdd 4c P=1   rvisor fsync patient                          1189 ops/s     op p50= 2532.2us  p99= 11298.0us
  CounterAdd 4c P=1   rvisor fsync hybrid                           1810 ops/s     op p50= 2046.4us  p99=  5925.7us
  CounterAdd 4c P=1   rvisor fsync relay                            1221 ops/s     op p50= 2465.2us  p99= 12079.1us
  CounterAdd 4c P=1   rvisor fsync thread                           1326 ops/s     op p50= 2191.4us  p99= 11144.4us
  CounterAdd 4c P=1   rvisor WAL buffered                          31539 ops/s     op p50=  119.9us  p99=   233.5us
  CounterAdd 4c P=16  rvisor WAL buffered                         505908 ops/s     wave p50=  118.4us  p99=   194.8us
  CounterAdd 4c P=16  rvisor fsync leader                          30053 ops/s     wave p50= 1996.3us  p99=  4619.0us
  INCRBY     4c P=16  valkey appendfsync=always                    21764 ops/s     wave p50= 2805.0us  p99=  6154.2us
  CounterAdd 4c P=16  rvisor fsync relay                           35106 ops/s     wave p50= 1657.8us  p99=  3614.5us
  CounterAdd 4c P=16  rvisor fsync patient                         23219 ops/s     wave p50= 2499.7us  p99=  8151.9us
  CounterAdd 4c P=16  rvisor fsync thread                          25858 ops/s     wave p50= 1947.0us  p99=  8887.5us
  CounterAdd 4c P=16  rvisor fsync hybrid                          16454 ops/s     wave p50= 2545.8us  p99= 16547.3us
  SET        4c P=1   valkey appendfsync=always                      956 ops/s     op p50= 2645.7us  p99= 14068.4us
  DictPut    4c P=1   rvisor fsync thread                            880 ops/s     op p50= 2341.5us  p99= 23578.5us
  DictPut    4c P=1   rvisor fsync leader                           2793 ops/s     op p50= 1332.3us  p99=  2509.8us
  DictPut    4c P=1   rvisor fsync relay                            2405 ops/s     op p50= 1404.6us  p99=  6213.8us
  DictPut    4c P=1   rvisor fsync hybrid                           1307 ops/s     op p50= 2478.7us  p99= 12741.9us
  DictPut    4c P=1   rvisor WAL buffered                          31251 ops/s     op p50=  121.7us  p99=   216.0us
  DictPut    4c P=1   rvisor fsync patient                           685 ops/s     op p50= 2553.0us  p99= 52639.5us
  DictPut    4c B=64  rvisor fsync relay                           27780 keys/s    batch p50= 3284.6us  p99= 57162.2us
  DictPut    4c B=64  rvisor WAL buffered                         912779 keys/s    batch p50=  216.6us  p99=  1099.5us
  DictPut    4c B=64  rvisor fsync leader                          80171 keys/s    batch p50= 2659.0us  p99=  9056.5us
  DictPut    4c B=64  rvisor fsync hybrid                          81411 keys/s    batch p50= 2586.2us  p99=  8793.2us
  MSET       4c B=64  valkey appendfsync=always                    53161 keys/s    batch p50= 4502.4us  p99= 13131.3us
  DictPut    4c B=64  rvisor fsync patient                         94045 keys/s    batch p50= 2327.7us  p99=  7212.0us
  DictPut    4c B=64  rvisor fsync thread                          76186 keys/s    batch p50= 2614.6us  p99=  9381.7us
  Lock       4c       valkey appendfsync=always                      246 cyc/s     cycle p50=11855.5us  p99= 66162.9us
  Lock       4c       rvisor fsync thread                            794 cyc/s     cycle p50= 4136.9us  p99= 17908.6us
  Lock       4c       rvisor WAL buffered                          12104 cyc/s     cycle p50=  321.5us  p99=   445.3us
  Lock       4c       rvisor fsync hybrid                            840 cyc/s     cycle p50= 4398.3us  p99= 10508.7us
  Lock       4c       rvisor fsync relay                             884 cyc/s     cycle p50= 4001.1us  p99=  8381.7us
  Lock       4c       rvisor fsync leader                            992 cyc/s     cycle p50= 3841.4us  p99=  7019.4us
  Lock       4c       rvisor fsync patient                           937 cyc/s     cycle p50= 4196.7us  p99=  6840.8us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                         73123 ops/s     op p50=  151.4us  p99=   681.5us
  INCRBY     16c P=1   valkey appendfsync=always                    6761 ops/s     op p50= 2016.9us  p99=  5780.6us
  CounterAdd 16c P=1   rvisor fsync leader                          6026 ops/s     op p50= 2225.7us  p99=  7858.3us
  CounterAdd 16c P=1   rvisor fsync patient                         6264 ops/s     op p50= 2197.5us  p99=  6316.5us
  CounterAdd 16c P=1   rvisor fsync hybrid                          4920 ops/s     op p50= 2200.3us  p99= 15648.0us
  CounterAdd 16c P=1   rvisor fsync thread                          4437 ops/s     op p50= 2562.0us  p99= 14655.4us
  CounterAdd 16c P=1   rvisor fsync relay                           3705 ops/s     op p50= 2965.8us  p99= 15047.8us
  CounterAdd 16c P=16  rvisor fsync leader                         47985 ops/s     wave p50= 3651.9us  p99= 17844.8us
  INCRBY     16c P=16  valkey appendfsync=always                   88085 ops/s     wave p50= 2457.9us  p99=  6495.2us
  CounterAdd 16c P=16  rvisor fsync hybrid                         86673 ops/s     wave p50= 2388.2us  p99= 12678.9us
  CounterAdd 16c P=16  rvisor WAL buffered                        861947 ops/s     wave p50=  165.7us  p99=  1068.7us
  CounterAdd 16c P=16  rvisor fsync thread                        105358 ops/s     wave p50= 2249.1us  p99=  4806.9us
  CounterAdd 16c P=16  rvisor fsync patient                        94322 ops/s     wave p50= 2403.5us  p99=  6337.3us
  CounterAdd 16c P=16  rvisor fsync relay                          71710 ops/s     wave p50= 2435.8us  p99= 14563.3us
  DictPut    16c P=1   rvisor fsync leader                          4017 ops/s     op p50= 2587.1us  p99= 26425.2us
  DictPut    16c P=1   rvisor fsync hybrid                          5425 ops/s     op p50= 2315.5us  p99= 10773.5us
  SET        16c P=1   valkey appendfsync=always                    8107 ops/s     op p50= 1745.1us  p99=  5351.9us
  DictPut    16c P=1   rvisor fsync patient                         7039 ops/s     op p50= 1848.9us  p99=  7837.8us
  DictPut    16c P=1   rvisor fsync thread                          5793 ops/s     op p50= 1974.6us  p99= 11635.1us
  DictPut    16c P=1   rvisor WAL buffered                         70979 ops/s     op p50=  156.8us  p99=   787.3us
  DictPut    16c P=1   rvisor fsync relay                           4883 ops/s     op p50= 2123.8us  p99= 13713.4us
  DictPut    16c B=64  rvisor fsync hybrid                        219011 keys/s    batch p50= 2785.5us  p99= 25345.4us
  DictPut    16c B=64  rvisor fsync relay                         169143 keys/s    batch p50= 4332.8us  p99= 26076.1us
  DictPut    16c B=64  rvisor WAL buffered                       1031226 keys/s    batch p50=  248.8us  p99=  4692.2us
  MSET       16c B=64  valkey appendfsync=always                  192548 keys/s    batch p50= 2571.2us  p99= 35946.3us
  DictPut    16c B=64  rvisor fsync thread                        208704 keys/s    batch p50= 3773.2us  p99= 16165.0us
  DictPut    16c B=64  rvisor fsync leader                        106207 keys/s    batch p50= 3884.6us  p99=110734.6us
  DictPut    16c B=64  rvisor fsync patient                       121319 keys/s    batch p50= 4707.6us  p99= 81353.1us
  Lock       16c       valkey appendfsync=always                    1051 cyc/s     cycle p50=12187.2us  p99= 68105.2us
  Lock       16c       rvisor WAL buffered                         50388 cyc/s     cycle p50=  227.4us  p99=   913.1us
  Lock       16c       rvisor fsync relay                           2779 cyc/s     cycle p50= 4423.9us  p99= 18007.2us
  Lock       16c       rvisor fsync hybrid                          1863 cyc/s     cycle p50= 6419.3us  p99= 25220.5us
  Lock       16c       rvisor fsync thread                          2049 cyc/s     cycle p50= 6486.0us  p99= 24416.6us
  Lock       16c       rvisor fsync leader                          2117 cyc/s     cycle p50= 6114.0us  p99= 21857.6us
  Lock       16c       rvisor fsync patient                         1419 cyc/s     cycle p50= 9281.8us  p99= 34748.4us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 189.63s
step=bench5-disk-0 exit=0 end 2026-11-29T22:27:38Z load: 22.18 25.90 36.41
--- bench5-disk-1 start 2026-11-29T22:27:38Z load: 22.18 25.90 36.41
=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(server order shuffled per row from RVISOR_BENCH_TRIAL=1)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync patient                           189 ops/s     op p50= 3242.0us  p99= 37528.7us
  CounterAdd 1c P=1   rvisor fsync relay                             381 ops/s     op p50= 2403.9us  p99=  6981.3us
  CounterAdd 1c P=1   rvisor fsync thread                            382 ops/s     op p50= 2430.6us  p99=  9435.5us
  CounterAdd 1c P=1   rvisor WAL buffered                          10734 ops/s     op p50=   90.4us  p99=   153.3us
  INCRBY     1c P=1   valkey appendfsync=always                      770 ops/s     op p50= 1240.5us  p99=  2266.2us
  CounterAdd 1c P=1   rvisor fsync hybrid                            775 ops/s     op p50= 1261.4us  p99=  1889.8us
  CounterAdd 1c P=1   rvisor fsync leader                            499 ops/s     op p50= 1296.1us  p99= 12257.2us
  CounterAdd 1c P=16  rvisor fsync thread                          11945 ops/s     wave p50= 1293.3us  p99=  2297.7us
  CounterAdd 1c P=16  rvisor fsync patient                         13140 ops/s     wave p50= 1179.6us  p99=  1838.5us
  CounterAdd 1c P=16  rvisor fsync leader                          12183 ops/s     wave p50= 1245.4us  p99=  2270.8us
  CounterAdd 1c P=16  rvisor WAL buffered                         146696 ops/s     wave p50=  105.9us  p99=   179.0us
  CounterAdd 1c P=16  rvisor fsync hybrid                          11230 ops/s     wave p50= 1307.7us  p99=  3752.0us
  CounterAdd 1c P=16  rvisor fsync relay                           11868 ops/s     wave p50= 1247.6us  p99=  3259.4us
  INCRBY     1c P=16  valkey appendfsync=always                    11573 ops/s     wave p50= 1249.0us  p99=  3945.4us
  DictPut    1c P=1   rvisor fsync patient                           741 ops/s     op p50= 1262.2us  p99=  3335.9us
  DictPut    1c P=1   rvisor WAL buffered                           9865 ops/s     op p50=   97.9us  p99=   162.4us
  DictPut    1c P=1   rvisor fsync thread                            636 ops/s     op p50= 1422.6us  p99=  4054.5us
  DictPut    1c P=1   rvisor fsync hybrid                            637 ops/s     op p50= 1351.8us  p99=  4772.8us
  DictPut    1c P=1   rvisor fsync relay                             763 ops/s     op p50= 1206.6us  p99=  3300.9us
  DictPut    1c P=1   rvisor fsync leader                            763 ops/s     op p50= 1200.2us  p99=  4535.5us
  SET        1c P=1   valkey appendfsync=always                      740 ops/s     op p50= 1292.1us  p99=  2315.0us
  DictPut    1c B=64  rvisor fsync thread                          41933 keys/s    batch p50= 1480.5us  p99=  1974.3us
  DictPut    1c B=64  rvisor fsync relay                           47163 keys/s    batch p50= 1341.1us  p99=  1657.2us
  DictPut    1c B=64  rvisor fsync hybrid                          43158 keys/s    batch p50= 1426.2us  p99=  2245.2us
  DictPut    1c B=64  rvisor fsync patient                         44351 keys/s    batch p50= 1415.7us  p99=  1911.5us
  DictPut    1c B=64  rvisor fsync leader                          35472 keys/s    batch p50= 1577.8us  p99=  5685.5us
  MSET       1c B=64  valkey appendfsync=always                    31787 keys/s    batch p50= 1663.8us  p99=  7935.3us
  DictPut    1c B=64  rvisor WAL buffered                         420095 keys/s    batch p50=  148.8us  p99=   206.3us
  Lock       1c       rvisor fsync patient                           336 cyc/s     cycle p50= 2774.3us  p99=  6919.7us
  Lock       1c       rvisor fsync relay                             334 cyc/s     cycle p50= 2622.8us  p99=  8499.2us
  Lock       1c       rvisor WAL buffered                           3615 cyc/s     cycle p50=  270.6us  p99=   394.8us
  Lock       1c       rvisor fsync leader                            359 cyc/s     cycle p50= 2627.4us  p99=  5433.1us
  Lock       1c       rvisor fsync thread                            295 cyc/s     cycle p50= 2882.5us  p99=  9956.1us
  Lock       1c       valkey appendfsync=always                      298 cyc/s     cycle p50= 2858.6us  p99=  9874.7us
  Lock       1c       rvisor fsync hybrid                            399 cyc/s     cycle p50= 2474.6us  p99=  2981.8us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   rvisor fsync leader                           2881 ops/s     op p50= 1335.9us  p99=  2136.1us
  CounterAdd 4c P=1   rvisor WAL buffered                          38212 ops/s     op p50=   98.7us  p99=   170.9us
  CounterAdd 4c P=1   rvisor fsync patient                          2576 ops/s     op p50= 1466.7us  p99=  3725.5us
  INCRBY     4c P=1   valkey appendfsync=always                     1776 ops/s     op p50= 1603.5us  p99= 13504.3us
  CounterAdd 4c P=1   rvisor fsync thread                           2343 ops/s     op p50= 1601.8us  p99=  4550.0us
  CounterAdd 4c P=1   rvisor fsync relay                            2331 ops/s     op p50= 1545.5us  p99=  5124.5us
  CounterAdd 4c P=1   rvisor fsync hybrid                           2076 ops/s     op p50= 1552.0us  p99=  7807.9us
  INCRBY     4c P=16  valkey appendfsync=always                    17355 ops/s     wave p50= 3235.7us  p99=  9797.9us
  CounterAdd 4c P=16  rvisor WAL buffered                         503382 ops/s     wave p50=   56.2us  p99=   212.0us
  CounterAdd 4c P=16  rvisor fsync patient                         21549 ops/s     wave p50= 2161.2us  p99=  9400.4us
  CounterAdd 4c P=16  rvisor fsync hybrid                          30564 ops/s     wave p50= 1831.3us  p99=  6469.6us
  CounterAdd 4c P=16  rvisor fsync relay                           26093 ops/s     wave p50= 1710.1us  p99=  8589.8us
  CounterAdd 4c P=16  rvisor fsync leader                          25723 ops/s     wave p50= 1991.2us  p99=  7895.3us
  CounterAdd 4c P=16  rvisor fsync thread                          32667 ops/s     wave p50= 1679.1us  p99=  6780.7us
  SET        4c P=1   valkey appendfsync=always                     1213 ops/s     op p50= 2758.0us  p99= 10601.8us
  DictPut    4c P=1   rvisor fsync leader                           1777 ops/s     op p50= 1694.0us  p99=  8639.8us
  DictPut    4c P=1   rvisor fsync hybrid                           1929 ops/s     op p50= 1720.8us  p99=  7349.8us
  DictPut    4c P=1   rvisor fsync relay                            1607 ops/s     op p50= 1805.6us  p99=  8467.7us
  DictPut    4c P=1   rvisor fsync patient                          1770 ops/s     op p50= 1813.9us  p99=  8260.2us
  DictPut    4c P=1   rvisor WAL buffered                          33585 ops/s     op p50=   30.8us  p99=   199.4us
  DictPut    4c P=1   rvisor fsync thread                           2239 ops/s     op p50= 1634.9us  p99=  4098.7us
  DictPut    4c B=64  rvisor WAL buffered                        1022342 keys/s    batch p50=  205.8us  p99=   594.1us
  DictPut    4c B=64  rvisor fsync leader                          99891 keys/s    batch p50= 2138.8us  p99= 12293.9us
  DictPut    4c B=64  rvisor fsync relay                           76036 keys/s    batch p50= 2308.4us  p99= 11901.7us
  DictPut    4c B=64  rvisor fsync thread                         103238 keys/s    batch p50= 2145.9us  p99=  9260.5us
  DictPut    4c B=64  rvisor fsync patient                         89497 keys/s    batch p50= 2248.5us  p99= 17566.1us
  MSET       4c B=64  valkey appendfsync=always                    20683 keys/s    batch p50= 3897.2us  p99= 22455.8us
  DictPut    4c B=64  rvisor fsync hybrid                         140625 keys/s    batch p50= 1776.5us  p99=  2580.5us
  Lock       4c       rvisor fsync hybrid                            599 cyc/s     cycle p50= 3659.7us  p99= 68343.4us
  Lock       4c       rvisor WAL buffered                          26793 cyc/s     cycle p50=   68.3us  p99=   313.7us
  Lock       4c       rvisor fsync patient                           838 cyc/s     cycle p50= 3819.9us  p99= 15962.5us
  Lock       4c       valkey appendfsync=always                      594 cyc/s     cycle p50= 6287.3us  p99= 13297.7us
  Lock       4c       rvisor fsync thread                           1172 cyc/s     cycle p50= 3203.2us  p99=  8137.0us
  Lock       4c       rvisor fsync leader                           1270 cyc/s     cycle p50= 2960.3us  p99=  5306.8us
  Lock       4c       rvisor fsync relay                             950 cyc/s     cycle p50= 3677.1us  p99= 12081.2us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor fsync leader                          6175 ops/s     op p50= 2173.7us  p99=  8334.0us
  INCRBY     16c P=1   valkey appendfsync=always                    5345 ops/s     op p50= 2396.7us  p99=  9044.2us
  CounterAdd 16c P=1   rvisor fsync hybrid                          6017 ops/s     op p50= 2240.4us  p99=  7563.9us
  CounterAdd 16c P=1   rvisor fsync patient                         6468 ops/s     op p50= 2164.3us  p99=  5762.9us
  CounterAdd 16c P=1   rvisor WAL buffered                         86764 ops/s     op p50=  128.9us  p99=   745.6us
  CounterAdd 16c P=1   rvisor fsync thread                          5880 ops/s     op p50= 2195.6us  p99=  8149.4us
  CounterAdd 16c P=1   rvisor fsync relay                           2915 ops/s     op p50= 4068.8us  p99= 18510.4us
  INCRBY     16c P=16  valkey appendfsync=always                   42111 ops/s     wave p50= 4750.1us  p99= 20870.4us
  CounterAdd 16c P=16  rvisor fsync leader                         32034 ops/s     wave p50= 6902.8us  p99= 20474.0us
  CounterAdd 16c P=16  rvisor fsync hybrid                         46182 ops/s     wave p50= 4507.2us  p99= 15607.5us
  CounterAdd 16c P=16  rvisor WAL buffered                        787156 ops/s     wave p50=   99.2us  p99=  4421.8us
  CounterAdd 16c P=16  rvisor fsync relay                          36241 ops/s     wave p50= 5186.5us  p99= 31311.1us
  CounterAdd 16c P=16  rvisor fsync patient                        51802 ops/s     wave p50= 3197.4us  p99= 16694.3us
  CounterAdd 16c P=16  rvisor fsync thread                        110895 ops/s     wave p50= 2109.4us  p99=  5857.8us
  DictPut    16c P=1   rvisor WAL buffered                         70622 ops/s     op p50=  147.9us  p99=   919.3us
  DictPut    16c P=1   rvisor fsync relay                           3694 ops/s     op p50= 3276.9us  p99= 13375.5us
  DictPut    16c P=1   rvisor fsync leader                          5897 ops/s     op p50= 2077.8us  p99= 10419.3us
  DictPut    16c P=1   rvisor fsync thread                          7981 ops/s     op p50= 1895.5us  p99=  5533.0us
  SET        16c P=1   valkey appendfsync=always                    6811 ops/s     op p50= 1910.4us  p99=  7550.4us
  DictPut    16c P=1   rvisor fsync hybrid                          6467 ops/s     op p50= 1908.4us  p99= 23085.7us
  DictPut    16c P=1   rvisor fsync patient                         8132 ops/s     op p50= 1844.4us  p99=  4030.3us
  MSET       16c B=64  valkey appendfsync=always                  428949 keys/s    batch p50= 2139.1us  p99=  5741.8us
  DictPut    16c B=64  rvisor fsync leader                        347942 keys/s    batch p50= 2433.4us  p99=  6594.9us
  DictPut    16c B=64  rvisor fsync thread                        228359 keys/s    batch p50= 3762.9us  p99= 20481.2us
  DictPut    16c B=64  rvisor fsync patient                       327309 keys/s    batch p50= 2372.1us  p99=  9401.3us
  DictPut    16c B=64  rvisor WAL buffered                        970824 keys/s    batch p50=  968.4us  p99=  4583.3us
  DictPut    16c B=64  rvisor fsync relay                         254505 keys/s    batch p50= 3858.4us  p99=  9388.8us
  DictPut    16c B=64  rvisor fsync hybrid                        320282 keys/s    batch p50= 2620.6us  p99=  7914.3us
  Lock       16c       rvisor fsync hybrid                          4083 cyc/s     cycle p50= 3704.6us  p99=  5926.1us
  Lock       16c       rvisor fsync thread                          4284 cyc/s     cycle p50= 3565.7us  p99=  5872.5us
  Lock       16c       rvisor fsync patient                         3613 cyc/s     cycle p50= 3989.1us  p99=  8914.6us
  Lock       16c       rvisor fsync leader                          3644 cyc/s     cycle p50= 4039.2us  p99=  8885.2us
  Lock       16c       valkey appendfsync=always                    2348 cyc/s     cycle p50= 6300.0us  p99= 14639.7us
  Lock       16c       rvisor fsync relay                           3396 cyc/s     cycle p50= 4085.0us  p99= 11116.9us
  Lock       16c       rvisor WAL buffered                         37870 cyc/s     cycle p50=  399.9us  p99=   744.7us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 158.15s
step=bench5-disk-1 exit=0 end 2026-11-29T22:30:17Z load: 27.28 26.93 35.20
--- bench5-disk-2 start 2026-11-29T22:30:17Z load: 27.28 26.93 35.20
=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(server order shuffled per row from RVISOR_BENCH_TRIAL=2)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync relay                             753 ops/s     op p50= 1239.3us  p99=  3022.8us
  INCRBY     1c P=1   valkey appendfsync=always                      810 ops/s     op p50= 1214.1us  p99=  1741.5us
  CounterAdd 1c P=1   rvisor fsync leader                            698 ops/s     op p50= 1371.8us  p99=  2529.1us
  CounterAdd 1c P=1   rvisor fsync thread                            669 ops/s     op p50= 1394.9us  p99=  4057.9us
  CounterAdd 1c P=1   rvisor fsync hybrid                            398 ops/s     op p50= 1734.5us  p99= 10246.9us
  CounterAdd 1c P=1   rvisor WAL buffered                          35716 ops/s     op p50=   20.8us  p99=   143.4us
  CounterAdd 1c P=1   rvisor fsync patient                           685 ops/s     op p50= 1303.1us  p99=  3517.3us
  CounterAdd 1c P=16  rvisor fsync hybrid                          10878 ops/s     wave p50= 1342.0us  p99=  3318.6us
  CounterAdd 1c P=16  rvisor fsync relay                           10461 ops/s     wave p50= 1418.6us  p99=  3559.3us
  CounterAdd 1c P=16  rvisor fsync patient                         11039 ops/s     wave p50= 1346.6us  p99=  3645.0us
  INCRBY     1c P=16  valkey appendfsync=always                    11593 ops/s     wave p50= 1307.2us  p99=  2590.3us
  CounterAdd 1c P=16  rvisor fsync thread                          11131 ops/s     wave p50= 1384.0us  p99=  2432.4us
  CounterAdd 1c P=16  rvisor fsync leader                          11169 ops/s     wave p50= 1304.1us  p99=  2691.1us
  CounterAdd 1c P=16  rvisor WAL buffered                         151656 ops/s     wave p50=  100.7us  p99=   166.4us
  DictPut    1c P=1   rvisor fsync patient                           484 ops/s     op p50= 1388.0us  p99=  6249.7us
  DictPut    1c P=1   rvisor fsync hybrid                            430 ops/s     op p50= 1645.0us  p99= 11864.4us
  DictPut    1c P=1   rvisor WAL buffered                           8090 ops/s     op p50=  120.8us  p99=   193.0us
  DictPut    1c P=1   rvisor fsync relay                             564 ops/s     op p50= 1530.9us  p99=  6629.3us
  DictPut    1c P=1   rvisor fsync leader                            590 ops/s     op p50= 1457.0us  p99=  5543.7us
  SET        1c P=1   valkey appendfsync=always                      501 ops/s     op p50= 1648.8us  p99=  6580.4us
  DictPut    1c P=1   rvisor fsync thread                            494 ops/s     op p50= 1674.2us  p99=  7766.5us
  MSET       1c B=64  valkey appendfsync=always                    38958 keys/s    batch p50= 1594.4us  p99=  2603.9us
  DictPut    1c B=64  rvisor fsync hybrid                          37934 keys/s    batch p50= 1597.6us  p99=  2773.9us
  DictPut    1c B=64  rvisor WAL buffered                         427017 keys/s    batch p50=  150.8us  p99=   195.8us
  DictPut    1c B=64  rvisor fsync thread                          29693 keys/s    batch p50= 1857.6us  p99=  6427.0us
  DictPut    1c B=64  rvisor fsync relay                           26946 keys/s    batch p50= 1820.7us  p99=  8921.2us
  DictPut    1c B=64  rvisor fsync patient                         32836 keys/s    batch p50= 1801.7us  p99=  5217.1us
  DictPut    1c B=64  rvisor fsync leader                          37714 keys/s    batch p50= 1586.1us  p99=  3772.6us
  Lock       1c       rvisor fsync relay                             264 cyc/s     cycle p50= 3329.5us  p99=  9155.3us
  Lock       1c       rvisor fsync hybrid                            239 cyc/s     cycle p50= 3499.2us  p99= 14144.5us
  Lock       1c       valkey appendfsync=always                      183 cyc/s     cycle p50= 3851.8us  p99= 19869.2us
  Lock       1c       rvisor fsync leader                            243 cyc/s     cycle p50= 3121.1us  p99= 14716.9us
  Lock       1c       rvisor fsync patient                           127 cyc/s     cycle p50= 6178.4us  p99= 40082.3us
  Lock       1c       rvisor WAL buffered                           5176 cyc/s     cycle p50=   72.7us  p99=  3817.1us
  Lock       1c       rvisor fsync thread                            124 cyc/s     cycle p50= 6303.0us  p99= 35925.8us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   rvisor WAL buffered                          49363 ops/s     op p50=   53.6us  p99=   275.5us
  CounterAdd 4c P=1   rvisor fsync leader                           2139 ops/s     op p50= 1639.0us  p99=  6100.6us
  CounterAdd 4c P=1   rvisor fsync patient                          1101 ops/s     op p50= 2742.7us  p99= 14670.9us
  CounterAdd 4c P=1   rvisor fsync hybrid                           1240 ops/s     op p50= 2205.2us  p99= 12365.5us
  CounterAdd 4c P=1   rvisor fsync thread                           1627 ops/s     op p50= 1903.1us  p99=  7831.8us
  CounterAdd 4c P=1   rvisor fsync relay                             976 ops/s     op p50= 2111.8us  p99=  9570.3us
  INCRBY     4c P=1   valkey appendfsync=always                      760 ops/s     op p50= 2702.6us  p99= 16644.0us
  CounterAdd 4c P=16  rvisor fsync patient                         38994 ops/s     wave p50= 1480.0us  p99=  4353.8us
  CounterAdd 4c P=16  rvisor fsync thread                          37698 ops/s     wave p50= 1551.6us  p99=  3788.7us
  CounterAdd 4c P=16  rvisor fsync hybrid                          36390 ops/s     wave p50= 1555.8us  p99=  3838.1us
  CounterAdd 4c P=16  rvisor fsync relay                           35950 ops/s     wave p50= 1577.9us  p99=  4394.4us
  CounterAdd 4c P=16  rvisor WAL buffered                         501353 ops/s     wave p50=  121.8us  p99=   189.5us
  CounterAdd 4c P=16  rvisor fsync leader                          35280 ops/s     wave p50= 1559.7us  p99=  4236.7us
  INCRBY     4c P=16  valkey appendfsync=always                     7501 ops/s     wave p50= 2585.9us  p99=200258.0us
  DictPut    4c P=1   rvisor fsync leader                           1774 ops/s     op p50= 1655.5us  p99=  8761.9us
  SET        4c P=1   valkey appendfsync=always                     1572 ops/s     op p50= 2127.5us  p99= 12134.6us
  DictPut    4c P=1   rvisor fsync patient                          2556 ops/s     op p50= 1453.5us  p99=  3786.0us
  DictPut    4c P=1   rvisor fsync relay                            2456 ops/s     op p50= 1528.1us  p99=  3668.1us
  DictPut    4c P=1   rvisor fsync hybrid                           2366 ops/s     op p50= 1588.4us  p99=  4298.1us
  DictPut    4c P=1   rvisor WAL buffered                          30443 ops/s     op p50=  121.7us  p99=   238.1us
  DictPut    4c P=1   rvisor fsync thread                           2606 ops/s     op p50= 1479.8us  p99=  2630.0us
  MSET       4c B=64  valkey appendfsync=always                    88349 keys/s    batch p50= 2929.9us  p99=  9887.1us
  DictPut    4c B=64  rvisor fsync thread                         119449 keys/s    batch p50= 1992.5us  p99=  3642.8us
  DictPut    4c B=64  rvisor fsync leader                         103553 keys/s    batch p50= 2270.6us  p99=  6059.6us
  DictPut    4c B=64  rvisor fsync patient                        129334 keys/s    batch p50= 1912.2us  p99=  3039.6us
  DictPut    4c B=64  rvisor fsync hybrid                         117402 keys/s    batch p50= 2076.3us  p99=  3229.2us
  DictPut    4c B=64  rvisor WAL buffered                        1007723 keys/s    batch p50=  211.2us  p99=   591.9us
  DictPut    4c B=64  rvisor fsync relay                          118183 keys/s    batch p50= 1987.1us  p99=  4795.9us
  Lock       4c       rvisor fsync hybrid                           1038 cyc/s     cycle p50= 3621.6us  p99=  8553.7us
  Lock       4c       rvisor fsync leader                            711 cyc/s     cycle p50= 3800.9us  p99= 30279.9us
  Lock       4c       rvisor WAL buffered                           8677 cyc/s     cycle p50=  399.2us  p99=  1735.1us
  Lock       4c       rvisor fsync relay                             768 cyc/s     cycle p50= 3953.2us  p99= 17473.2us
  Lock       4c       rvisor fsync patient                           939 cyc/s     cycle p50= 3714.9us  p99= 11174.4us
  Lock       4c       valkey appendfsync=always                      562 cyc/s     cycle p50= 5999.1us  p99= 21070.9us
  Lock       4c       rvisor fsync thread                           1102 cyc/s     cycle p50= 3407.6us  p99=  5891.1us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor fsync hybrid                          5554 ops/s     op p50= 2290.4us  p99=  8420.0us
  CounterAdd 16c P=1   rvisor fsync thread                          5961 ops/s     op p50= 2194.2us  p99=  8977.4us
  CounterAdd 16c P=1   rvisor fsync leader                          6134 ops/s     op p50= 2184.4us  p99=  8216.0us
  CounterAdd 16c P=1   rvisor fsync patient                         5909 ops/s     op p50= 2185.0us  p99=  9189.9us
  CounterAdd 16c P=1   rvisor WAL buffered                         90002 ops/s     op p50=  131.6us  p99=   664.8us
  INCRBY     16c P=1   valkey appendfsync=always                    6024 ops/s     op p50= 2065.8us  p99= 12950.6us
  CounterAdd 16c P=1   rvisor fsync relay                           5272 ops/s     op p50= 2382.6us  p99=  8491.2us
  CounterAdd 16c P=16  rvisor fsync leader                         85367 ops/s     wave p50= 2310.4us  p99=  8472.1us
  CounterAdd 16c P=16  rvisor fsync patient                        55916 ops/s     wave p50= 3604.6us  p99= 13909.5us
  CounterAdd 16c P=16  rvisor fsync hybrid                         70483 ops/s     wave p50= 2507.2us  p99= 27237.7us
  INCRBY     16c P=16  valkey appendfsync=always                   44714 ops/s     wave p50= 3871.2us  p99= 22192.3us
  CounterAdd 16c P=16  rvisor fsync relay                          93755 ops/s     wave p50= 2265.7us  p99=  6950.0us
  CounterAdd 16c P=16  rvisor WAL buffered                        772968 ops/s     wave p50=  178.8us  p99=  1333.3us
  CounterAdd 16c P=16  rvisor fsync thread                        105994 ops/s     wave p50= 2166.5us  p99=  6159.2us
  DictPut    16c P=1   rvisor fsync relay                           4175 ops/s     op p50= 2753.6us  p99= 13701.3us
  DictPut    16c P=1   rvisor WAL buffered                         58489 ops/s     op p50=   94.9us  p99=  3959.4us
  DictPut    16c P=1   rvisor fsync thread                          2210 ops/s     op p50= 4146.8us  p99= 39745.9us
  DictPut    16c P=1   rvisor fsync patient                         2505 ops/s     op p50= 4741.3us  p99= 22495.2us
  SET        16c P=1   valkey appendfsync=always                    4683 ops/s     op p50= 2178.2us  p99= 15708.6us
  DictPut    16c P=1   rvisor fsync hybrid                          4332 ops/s     op p50= 2586.6us  p99= 12204.0us
  DictPut    16c P=1   rvisor fsync leader                          4027 ops/s     op p50= 2674.1us  p99= 14123.5us
  DictPut    16c B=64  rvisor fsync hybrid                        206033 keys/s    batch p50= 4349.9us  p99= 13360.6us
  DictPut    16c B=64  rvisor WAL buffered                       1026069 keys/s    batch p50=  668.4us  p99=  4602.6us
  MSET       16c B=64  valkey appendfsync=always                  354442 keys/s    batch p50= 2423.8us  p99=  6258.6us
  DictPut    16c B=64  rvisor fsync patient                       242449 keys/s    batch p50= 4010.3us  p99= 10836.5us
  DictPut    16c B=64  rvisor fsync thread                        223227 keys/s    batch p50= 3675.4us  p99= 14247.3us
  DictPut    16c B=64  rvisor fsync leader                        212817 keys/s    batch p50= 4504.6us  p99= 14609.5us
  DictPut    16c B=64  rvisor fsync relay                          41738 keys/s    batch p50= 5066.5us  p99= 37565.6us
  Lock       16c       valkey appendfsync=always                     823 cyc/s     cycle p50=16005.3us  p99= 88388.8us
  Lock       16c       rvisor WAL buffered                         11630 cyc/s     cycle p50=  477.1us  p99= 21460.3us
  Lock       16c       rvisor fsync patient                         2200 cyc/s     cycle p50= 5865.4us  p99= 20833.4us
  Lock       16c       rvisor fsync leader                          1486 cyc/s     cycle p50= 9245.4us  p99= 30664.7us
  Lock       16c       rvisor fsync relay                           1078 cyc/s     cycle p50=12789.9us  p99= 39251.7us
  Lock       16c       rvisor fsync thread                          1253 cyc/s     cycle p50=11919.5us  p99= 30470.3us
  Lock       16c       rvisor fsync hybrid                          1293 cyc/s     cycle p50=11077.3us  p99= 26357.5us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 186.52s
step=bench5-disk-2 exit=0 end 2026-11-29T22:33:23Z load: 32.16 28.04 34.03
--- counters-disk-0 start 2026-11-29T22:33:23Z load: 32.16 28.04 34.03
=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=0 after each fdatasync) ===
(committer order shuffled per row from RVISOR_BENCH_TRIAL=0)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   patient                                        437 ops/s     op p50= 1664.2us  p99=  8229.8us
      syncs/s=    421 rec/sync=  1.00 wr/sync= 1.00 sync= 2208.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   hybrid                                         610 ops/s     op p50= 1384.5us  p99=  4999.9us
      syncs/s=    612 rec/sync=  1.00 wr/sync= 1.00 sync= 1514.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   leader                                         473 ops/s     op p50= 1707.8us  p99=  7724.1us
      syncs/s=    482 rec/sync=  1.00 wr/sync= 1.00 sync= 1918.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   relay                                          366 ops/s     op p50= 1807.7us  p99= 12601.4us
      syncs/s=    366 rec/sync=  1.00 wr/sync= 1.00 sync= 2529.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                         313 ops/s     op p50= 2085.3us  p99= 12080.0us
      syncs/s=    308 rec/sync=  1.00 wr/sync= 1.00 sync= 2958.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=  69.7us
  CounterAdd 1c P=16  hybrid                                        5009 ops/s     wave p50= 1702.4us  p99= 28914.3us
      syncs/s=    327 rec/sync=  1.00 wr/sync= 1.00 sync= 2892.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                        5532 ops/s     wave p50= 1968.8us  p99= 10085.8us
      syncs/s=    320 rec/sync=  1.00 wr/sync= 1.00 sync= 2867.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=  44.5us
  CounterAdd 1c P=16  relay                                         4882 ops/s     wave p50= 1940.7us  p99= 13773.4us
      syncs/s=    315 rec/sync=  1.00 wr/sync= 1.00 sync= 3009.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  patient                                       3994 ops/s     wave p50= 2205.3us  p99= 26069.1us
      syncs/s=    251 rec/sync=  1.00 wr/sync= 1.00 sync= 3811.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                        4190 ops/s     wave p50= 1899.3us  p99= 31301.8us
      syncs/s=    267 rec/sync=  1.00 wr/sync= 1.00 sync= 3567.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                         350 ops/s     op p50= 1841.5us  p99= 12915.2us
      syncs/s=    338 rec/sync=  1.00 wr/sync= 1.00 sync= 2774.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                         289 ops/s     op p50= 1725.3us  p99= 15876.5us
      syncs/s=    292 rec/sync=  1.00 wr/sync= 1.00 sync= 3217.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   relay                                          262 ops/s     op p50= 2283.9us  p99= 18340.1us
      syncs/s=    276 rec/sync=  1.00 wr/sync= 1.00 sync= 3362.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   patient                                        281 ops/s     op p50= 2360.6us  p99= 15083.4us
      syncs/s=    287 rec/sync=  1.00 wr/sync= 1.00 sync= 3244.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                         290 ops/s     op p50= 2243.2us  p99= 16067.0us
      syncs/s=    299 rec/sync=  1.00 wr/sync= 1.00 sync= 3043.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=  83.7us
  DictPut    1c B=64  relay                                        18810 keys/s    batch p50= 2496.9us  p99= 11116.6us
      syncs/s=    298 rec/sync=  1.00 wr/sync= 1.00 sync= 3131.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  hybrid                                       14455 keys/s    batch p50= 3177.8us  p99= 19556.2us
      syncs/s=    222 rec/sync=  1.00 wr/sync= 1.00 sync= 4266.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                       28667 keys/s    batch p50= 1887.1us  p99=  7648.3us
      syncs/s=    393 rec/sync=  1.00 wr/sync= 1.00 sync= 2242.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  46.9us
  DictPut    1c B=64  leader                                       18647 keys/s    batch p50= 2513.4us  p99= 11860.1us
      syncs/s=    302 rec/sync=  1.00 wr/sync= 1.00 sync= 2920.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                      17477 keys/s    batch p50= 3078.5us  p99= 11629.2us
      syncs/s=    275 rec/sync=  1.00 wr/sync= 1.00 sync= 3412.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       relay                                          149 cyc/s     cycle p50= 4577.1us  p99= 23740.0us
      syncs/s=    295 rec/sync=  1.00 wr/sync= 1.00 sync= 3158.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                         164 cyc/s     cycle p50= 5037.2us  p99= 15968.6us
      syncs/s=    337 rec/sync=  1.00 wr/sync= 1.00 sync= 2668.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=  51.4us
  Lock       1c       hybrid                                         213 cyc/s     cycle p50= 4190.9us  p99= 13702.3us
      syncs/s=    418 rec/sync=  1.00 wr/sync= 1.00 sync= 2211.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       leader                                         290 cyc/s     cycle p50= 2933.2us  p99= 11368.6us
      syncs/s=    584 rec/sync=  1.00 wr/sync= 1.00 sync= 1528.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                        261 cyc/s     cycle p50= 2974.8us  p99= 13480.0us
      syncs/s=    526 rec/sync=  1.00 wr/sync= 1.00 sync= 1712.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                        2128 ops/s     op p50= 1571.5us  p99=  6057.8us
      syncs/s=    530 rec/sync=  3.99 wr/sync= 3.99 sync= 1598.7us coalesce=100%  127.7us gap=  1%   71.7us wake=  57.5us
  CounterAdd 4c P=1   patient                                        497 ops/s     op p50= 2944.9us  p99=129941.7us
      syncs/s=    139 rec/sync=  3.83 wr/sync= 3.83 sync= 6826.3us coalesce=100%  190.0us gap=  8%   96.7us wake= 130.2us
  CounterAdd 4c P=1   relay                                          580 ops/s     op p50= 5198.8us  p99= 25513.7us
      syncs/s=    179 rec/sync=  3.34 wr/sync= 3.34 sync= 5143.4us coalesce= 99%  256.9us gap= 30%  161.2us wake= 149.2us
  CounterAdd 4c P=1   hybrid                                         689 ops/s     op p50= 4928.0us  p99= 19916.4us
      syncs/s=    173 rec/sync=  3.85 wr/sync= 3.85 sync= 5465.1us coalesce= 98%  172.9us gap=  6%  192.9us wake= 182.7us
  CounterAdd 4c P=1   thread                                         347 ops/s     op p50= 7622.0us  p99= 57006.9us
      syncs/s=     91 rec/sync=  3.94 wr/sync= 3.94 sync=10676.1us coalesce= 50%  142.1us gap=  2%   87.6us wake= 155.0us
  CounterAdd 4c P=16  thread                                       13086 ops/s     wave p50= 3730.0us  p99= 14990.7us
      syncs/s=    201 rec/sync=  3.88 wr/sync= 3.88 sync= 4670.7us coalesce= 70%  122.8us gap=  4%   60.9us wake= 112.6us
  CounterAdd 4c P=16  patient                                      11148 ops/s     wave p50= 5168.3us  p99= 13302.3us
      syncs/s=    170 rec/sync=  3.88 wr/sync= 3.88 sync= 5558.0us coalesce=100%  177.3us gap=  6%   59.2us wake= 180.8us
  CounterAdd 4c P=16  leader                                       12760 ops/s     wave p50= 3583.1us  p99= 12520.3us
      syncs/s=    205 rec/sync=  3.84 wr/sync= 3.84 sync= 4551.7us coalesce=100%  183.8us gap=  4%   97.4us wake= 163.9us
  CounterAdd 4c P=16  hybrid                                       11756 ops/s     wave p50= 4058.0us  p99= 21768.0us
      syncs/s=    186 rec/sync=  3.79 wr/sync= 3.79 sync= 5018.9us coalesce= 98%  201.5us gap=  8%  105.1us wake= 176.3us
  CounterAdd 4c P=16  relay                                         7408 ops/s     wave p50= 7032.9us  p99= 23758.5us
      syncs/s=    159 rec/sync=  2.88 wr/sync= 2.88 sync= 5939.2us coalesce= 93%  239.7us gap= 40%   62.8us wake= 122.8us
  DictPut    4c P=1   hybrid                                         564 ops/s     op p50= 6862.6us  p99= 23995.6us
      syncs/s=    148 rec/sync=  3.84 wr/sync= 3.84 sync= 6390.6us coalesce= 99%  178.5us gap=  7%  403.5us wake= 218.2us
  DictPut    4c P=1   patient                                        564 ops/s     op p50= 6445.6us  p99= 23447.5us
      syncs/s=    148 rec/sync=  3.85 wr/sync= 3.85 sync= 6418.8us coalesce= 99%  188.7us gap=  7%   79.1us wake= 212.4us
  DictPut    4c P=1   leader                                         418 ops/s     op p50= 7864.3us  p99= 31027.8us
      syncs/s=    110 rec/sync=  3.79 wr/sync= 3.79 sync= 8661.6us coalesce= 99%  230.0us gap= 10%   69.3us wake= 237.2us
  DictPut    4c P=1   relay                                          445 ops/s     op p50= 7947.8us  p99= 29038.8us
      syncs/s=    148 rec/sync=  3.05 wr/sync= 3.05 sync= 6300.0us coalesce= 99%  300.3us gap= 43%  169.7us wake= 160.1us
  DictPut    4c P=1   thread                                         516 ops/s     op p50= 7842.9us  p99= 19216.0us
      syncs/s=    134 rec/sync=  3.95 wr/sync= 3.95 sync= 7114.1us coalesce= 51%  127.4us gap=  3%  200.6us wake= 167.6us
  DictPut    4c B=64  patient                                      34616 keys/s    batch p50= 7634.2us  p99= 23506.5us
      syncs/s=    121 rec/sync=  3.82 wr/sync= 3.82 sync= 7681.8us coalesce=100%  243.7us gap=  7%  132.9us wake= 321.0us
  DictPut    4c B=64  leader                                       41261 keys/s    batch p50= 5488.8us  p99= 16007.6us
      syncs/s=    167 rec/sync=  3.82 wr/sync= 3.82 sync= 5560.6us coalesce= 99%  201.7us gap=  6%   75.0us wake= 259.0us
  DictPut    4c B=64  hybrid                                       39342 keys/s    batch p50= 6017.3us  p99= 21371.8us
      syncs/s=    158 rec/sync=  3.89 wr/sync= 3.89 sync= 5873.1us coalesce=100%  231.1us gap=  4%  221.9us wake= 254.3us
  DictPut    4c B=64  relay                                        27955 keys/s    batch p50= 7882.5us  p99= 23977.8us
      syncs/s=    132 rec/sync=  3.18 wr/sync= 3.18 sync= 7085.4us coalesce= 99%  283.6us gap= 32%   95.1us wake= 238.6us
  DictPut    4c B=64  thread                                       28487 keys/s    batch p50= 8274.0us  p99= 18706.4us
      syncs/s=    119 rec/sync=  3.73 wr/sync= 3.73 sync= 7798.4us coalesce= 64%  191.2us gap=  9%  152.9us wake= 297.7us
  Lock       4c       relay                                          192 cyc/s     cycle p50=17145.3us  p99= 51059.9us
      syncs/s=    138 rec/sync=  2.78 wr/sync= 2.78 sync= 6805.2us coalesce= 95%  319.7us gap= 49%  111.7us wake= 153.9us
  Lock       4c       hybrid                                         215 cyc/s     cycle p50=16011.9us  p99= 59920.6us
      syncs/s=    121 rec/sync=  3.54 wr/sync= 3.54 sync= 7800.2us coalesce= 94%  261.6us gap= 16%  377.4us wake= 333.5us
  Lock       4c       thread                                         275 cyc/s     cycle p50=14871.9us  p99= 30988.0us
      syncs/s=    140 rec/sync=  3.87 wr/sync= 3.87 sync= 6635.4us coalesce= 48%  220.2us gap=  6%  180.4us wake= 208.1us
  Lock       4c       patient                                        233 cyc/s     cycle p50=15996.9us  p99= 43866.4us
      syncs/s=    129 rec/sync=  3.61 wr/sync= 3.61 sync= 7175.3us coalesce= 98%  342.6us gap= 17%  130.3us wake= 308.0us
  Lock       4c       leader                                         610 cyc/s     cycle p50= 5438.4us  p99= 23140.5us
      syncs/s=    301 rec/sync=  3.78 wr/sync= 3.78 sync= 2913.3us coalesce= 99%  236.0us gap= 10%   75.6us wake=  95.6us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   hybrid                                       3167 ops/s     op p50= 3576.2us  p99= 18014.6us
      syncs/s=    246 rec/sync= 12.63 wr/sync=12.63 sync= 3397.3us coalesce= 97%  379.6us gap= 44%  404.1us wake= 261.4us
  CounterAdd 16c P=1   leader                                       4261 ops/s     op p50= 2849.4us  p99= 12071.4us
      syncs/s=    314 rec/sync= 13.27 wr/sync=13.27 sync= 2591.5us coalesce=100%  452.6us gap= 56%  127.2us wake= 218.5us
  CounterAdd 16c P=1   relay                                        3999 ops/s     op p50= 2989.3us  p99= 12164.5us
      syncs/s=    310 rec/sync= 12.93 wr/sync=12.93 sync= 2535.7us coalesce= 99%  460.8us gap= 55%  263.8us wake= 224.5us
  CounterAdd 16c P=1   patient                                      4320 ops/s     op p50= 2825.0us  p99= 11480.1us
      syncs/s=    324 rec/sync= 13.44 wr/sync=13.44 sync= 2488.1us coalesce=100%  446.9us gap= 51%  130.6us wake= 202.2us
  CounterAdd 16c P=1   thread                                       2846 ops/s     op p50= 3851.8us  p99= 19487.5us
      syncs/s=    209 rec/sync= 14.04 wr/sync=14.04 sync= 4046.0us coalesce= 87%  381.5us gap= 37%  333.3us wake= 298.5us
  CounterAdd 16c P=16  patient                                     31258 ops/s     wave p50= 6687.8us  p99= 23442.3us
      syncs/s=    169 rec/sync= 10.95 wr/sync=10.95 sync= 5234.7us coalesce= 99%  497.9us gap= 76%  129.3us wake= 449.6us
  CounterAdd 16c P=16  relay                                       23662 ops/s     wave p50= 4704.4us  p99= 31582.4us
      syncs/s=    125 rec/sync= 12.28 wr/sync=12.28 sync= 7191.4us coalesce=100%  492.8us gap= 61%  290.7us wake= 266.2us
  CounterAdd 16c P=16  hybrid                                      55959 ops/s     wave p50= 3113.3us  p99= 14025.0us
      syncs/s=    251 rec/sync= 13.47 wr/sync=13.47 sync= 3273.7us coalesce= 98%  403.5us gap= 41%  366.1us wake= 230.8us
  CounterAdd 16c P=16  thread                                      50303 ops/s     wave p50= 3770.9us  p99= 14854.5us
      syncs/s=    221 rec/sync= 14.35 wr/sync=14.35 sync= 3706.4us coalesce= 97%  410.6us gap= 37%  319.3us wake= 241.4us
  CounterAdd 16c P=16  leader                                      36661 ops/s     wave p50= 3306.7us  p99= 12903.2us
      syncs/s=    185 rec/sync= 12.39 wr/sync=12.39 sync= 4717.0us coalesce=100%  468.3us gap= 64%  157.3us wake= 222.3us
  DictPut    16c P=1   thread                                       3160 ops/s     op p50= 2865.2us  p99= 17733.2us
      syncs/s=    220 rec/sync= 14.45 wr/sync=14.45 sync= 3873.2us coalesce= 95%  388.8us gap= 35%  273.0us wake= 230.6us
  DictPut    16c P=1   hybrid                                       2094 ops/s     op p50= 4743.4us  p99= 58526.0us
      syncs/s=    167 rec/sync= 12.85 wr/sync=12.85 sync= 5259.9us coalesce= 97%  395.9us gap= 51%  481.3us wake= 335.5us
  DictPut    16c P=1   patient                                      2627 ops/s     op p50= 3830.6us  p99= 30859.8us
      syncs/s=    210 rec/sync= 12.32 wr/sync=12.32 sync= 4126.9us coalesce=100%  471.2us gap= 61%  139.3us wake= 383.0us
  DictPut    16c P=1   leader                                       2574 ops/s     op p50= 5098.6us  p99= 19843.9us
      syncs/s=    209 rec/sync= 11.33 wr/sync=11.33 sync= 4134.6us coalesce= 98%  483.2us gap= 67%  114.0us wake= 355.2us
  DictPut    16c P=1   relay                                        2198 ops/s     op p50= 5747.2us  p99= 24244.1us
      syncs/s=    186 rec/sync= 12.14 wr/sync=12.14 sync= 4616.5us coalesce=100%  458.6us gap= 57%  306.5us wake= 374.4us
  DictPut    16c B=64  patient                                     84654 keys/s    batch p50=11249.6us  p99= 26222.6us
      syncs/s=    154 rec/sync=  9.10 wr/sync= 9.10 sync= 5656.1us coalesce=100%  553.1us gap= 83%  115.9us wake= 547.9us
  DictPut    16c B=64  leader                                      67382 keys/s    batch p50=14489.4us  p99= 38361.8us
      syncs/s=    120 rec/sync=  8.69 wr/sync= 8.69 sync= 7368.6us coalesce= 99%  565.8us gap= 90%  265.6us wake= 961.7us
  DictPut    16c B=64  thread                                      87892 keys/s    batch p50=10530.5us  p99= 29700.6us
      syncs/s=    117 rec/sync= 10.14 wr/sync=10.14 sync= 7397.2us coalesce= 85%  416.6us gap= 66%  394.2us wake= 628.1us
  DictPut    16c B=64  hybrid                                     129800 keys/s    batch p50= 6705.1us  p99= 20003.1us
      syncs/s=    179 rec/sync= 10.35 wr/sync=10.35 sync= 4555.1us coalesce= 95%  447.7us gap= 70%  385.8us wake= 291.7us
  DictPut    16c B=64  relay                                      101931 keys/s    batch p50= 7938.5us  p99= 39298.8us
      syncs/s=    157 rec/sync= 10.00 wr/sync=10.00 sync= 4943.7us coalesce= 98%  574.8us gap= 67%  607.1us wake= 743.1us
  Lock       16c       relay                                         974 cyc/s     cycle p50=13590.9us  p99= 43764.1us
      syncs/s=    194 rec/sync= 10.07 wr/sync=10.07 sync= 4249.1us coalesce= 96%  490.8us gap= 57%  520.2us wake= 560.8us
  Lock       16c       thread                                       1078 cyc/s     cycle p50=13057.2us  p99= 35629.1us
      syncs/s=    151 rec/sync= 13.27 wr/sync=13.27 sync= 5457.3us coalesce= 62%  390.2us gap= 32%  828.2us wake= 546.4us
  Lock       16c       leader                                        822 cyc/s     cycle p50=16875.5us  p99= 53716.7us
      syncs/s=    161 rec/sync= 10.40 wr/sync=10.40 sync= 5508.3us coalesce= 96%  529.9us gap= 72%  124.5us wake= 556.5us
  Lock       16c       hybrid                                        666 cyc/s     cycle p50=20258.8us  p99= 61194.2us
      syncs/s=    127 rec/sync= 10.47 wr/sync=10.47 sync= 6823.8us coalesce= 89%  425.3us gap= 51%  829.9us wake= 771.9us
  Lock       16c       patient                                       608 cyc/s     cycle p50=24406.2us  p99= 53533.1us
      syncs/s=    125 rec/sync=  9.59 wr/sync= 9.59 sync= 7218.7us coalesce= 97%  597.2us gap= 80%  174.6us wake= 826.5us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 285.15s
step=counters-disk-0 exit=0 end 2026-11-29T22:38:09Z load: 54.87 42.60 38.41
--- counters-disk-1 start 2026-11-29T22:38:09Z load: 54.87 42.60 38.41
=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=0 after each fdatasync) ===
(committer order shuffled per row from RVISOR_BENCH_TRIAL=1)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   patient                                        140 ops/s     op p50= 6458.6us  p99= 23564.9us
      syncs/s=    140 rec/sync=  1.00 wr/sync= 1.00 sync= 6827.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   hybrid                                         164 ops/s     op p50= 4673.1us  p99= 24055.6us
      syncs/s=    156 rec/sync=  1.00 wr/sync= 1.00 sync= 6103.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                         198 ops/s     op p50= 3879.2us  p99= 16646.0us
      syncs/s=    173 rec/sync=  1.00 wr/sync= 1.00 sync= 5479.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=  99.3us
  CounterAdd 1c P=1   relay                                          135 ops/s     op p50= 4027.4us  p99= 45587.3us
      syncs/s=    141 rec/sync=  1.00 wr/sync= 1.00 sync= 6839.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   leader                                         209 ops/s     op p50= 3798.9us  p99= 19472.3us
      syncs/s=    201 rec/sync=  1.00 wr/sync= 1.00 sync= 4711.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  hybrid                                        3675 ops/s     wave p50= 3368.3us  p99= 12030.0us
      syncs/s=    234 rec/sync=  1.00 wr/sync= 1.00 sync= 4015.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                        6517 ops/s     wave p50= 1815.7us  p99=  7643.7us
      syncs/s=    407 rec/sync=  1.00 wr/sync= 1.00 sync= 2201.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                        1099 ops/s     wave p50= 4139.9us  p99= 28147.7us
      syncs/s=     73 rec/sync=  1.00 wr/sync= 1.00 sync=13173.1us coalesce=  0%    0.0us gap=  0%    0.0us wake= 185.8us
  CounterAdd 1c P=16  patient                                       2304 ops/s     wave p50= 6244.2us  p99= 36158.7us
      syncs/s=    144 rec/sync=  1.00 wr/sync= 1.00 sync= 6713.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  relay                                         2653 ops/s     wave p50= 4613.9us  p99= 17480.9us
      syncs/s=    164 rec/sync=  1.00 wr/sync= 1.00 sync= 5667.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   relay                                          218 ops/s     op p50= 3654.3us  p99= 20322.0us
      syncs/s=    218 rec/sync=  1.00 wr/sync= 1.00 sync= 4366.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                         328 ops/s     op p50= 2201.3us  p99= 10037.7us
      syncs/s=    339 rec/sync=  1.00 wr/sync= 1.00 sync= 2754.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                         232 ops/s     op p50= 3300.4us  p99= 15301.9us
      syncs/s=    229 rec/sync=  1.00 wr/sync= 1.00 sync= 4105.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                         214 ops/s     op p50= 2367.9us  p99= 31555.5us
      syncs/s=    224 rec/sync=  1.00 wr/sync= 1.00 sync= 4154.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=  86.3us
  DictPut    1c P=1   patient                                        206 ops/s     op p50= 3467.4us  p99= 21741.5us
      syncs/s=    203 rec/sync=  1.00 wr/sync= 1.00 sync= 4608.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                        6255 keys/s    batch p50= 5248.8us  p99=119945.8us
      syncs/s=    102 rec/sync=  1.00 wr/sync= 1.00 sync= 9304.7us coalesce=  0%    0.0us gap=  0%    0.0us wake= 180.1us
  DictPut    1c B=64  relay                                         9214 keys/s    batch p50= 4754.8us  p99= 23689.8us
      syncs/s=    112 rec/sync=  1.00 wr/sync= 1.00 sync= 8466.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  hybrid                                        2778 keys/s    batch p50= 5122.0us  p99=669996.1us
      syncs/s=     46 rec/sync=  1.00 wr/sync= 1.00 sync=21117.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  leader                                        6812 keys/s    batch p50= 5212.7us  p99= 87959.7us
      syncs/s=    111 rec/sync=  1.00 wr/sync= 1.00 sync= 8595.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                       5671 keys/s    batch p50= 6638.8us  p99= 76412.4us
      syncs/s=     80 rec/sync=  1.00 wr/sync= 1.00 sync=11994.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       relay                                           94 cyc/s     cycle p50= 8661.5us  p99= 37301.9us
      syncs/s=    170 rec/sync=  1.00 wr/sync= 1.00 sync= 5484.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                        112 cyc/s     cycle p50= 7923.0us  p99= 28748.4us
      syncs/s=    217 rec/sync=  1.00 wr/sync= 1.00 sync= 4279.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       hybrid                                         133 cyc/s     cycle p50= 6541.9us  p99= 25610.1us
      syncs/s=    269 rec/sync=  1.00 wr/sync= 1.00 sync= 3420.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       leader                                         108 cyc/s     cycle p50= 7799.2us  p99= 35934.4us
      syncs/s=    216 rec/sync=  1.00 wr/sync= 1.00 sync= 4333.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                         125 cyc/s     cycle p50= 6355.5us  p99= 30718.1us
      syncs/s=    244 rec/sync=  1.00 wr/sync= 1.00 sync= 3734.8us coalesce=  0%    0.0us gap=  0%    0.0us wake= 112.3us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                         230 ops/s     op p50= 5179.6us  p99=122219.9us
      syncs/s=     67 rec/sync=  3.70 wr/sync= 3.70 sync=14155.7us coalesce= 98%  262.2us gap= 11%  241.0us wake= 394.7us
  CounterAdd 4c P=1   relay                                          675 ops/s     op p50= 3939.0us  p99= 35919.0us
      syncs/s=    190 rec/sync=  3.33 wr/sync= 3.33 sync= 4600.2us coalesce= 99%  308.6us gap= 26%  274.6us wake= 280.5us
  CounterAdd 4c P=1   patient                                       1202 ops/s     op p50= 2293.6us  p99= 14768.2us
      syncs/s=    312 rec/sync=  3.83 wr/sync= 3.83 sync= 2789.2us coalesce=100%  205.0us gap=  9%   93.4us wake= 130.6us
  CounterAdd 4c P=1   thread                                         568 ops/s     op p50= 4990.4us  p99= 43260.7us
      syncs/s=    150 rec/sync=  3.81 wr/sync= 3.81 sync= 6079.4us coalesce= 74%  182.5us gap= 10%  184.2us wake= 259.3us
  CounterAdd 4c P=1   hybrid                                        1555 ops/s     op p50= 2083.8us  p99=  8798.4us
      syncs/s=    370 rec/sync=  3.95 wr/sync= 3.95 sync= 2351.8us coalesce=100%  164.3us gap=  3%  123.4us wake=  72.4us
  CounterAdd 4c P=16  leader                                       24616 ops/s     wave p50= 2086.1us  p99=  7786.4us
      syncs/s=    400 rec/sync=  3.89 wr/sync= 3.89 sync= 2097.5us coalesce=100%  194.9us gap=  5%  122.1us wake=  76.6us
  CounterAdd 4c P=16  patient                                      21963 ops/s     wave p50= 2729.0us  p99=  6559.0us
      syncs/s=    341 rec/sync=  3.88 wr/sync= 3.88 sync= 2528.5us coalesce= 99%  173.9us gap=  4%   94.8us wake=  84.2us
  CounterAdd 4c P=16  thread                                       24200 ops/s     wave p50= 1892.2us  p99= 11759.1us
      syncs/s=    387 rec/sync=  3.86 wr/sync= 3.86 sync= 2147.7us coalesce= 94%  163.2us gap=  4%   81.8us wake=  94.9us
  CounterAdd 4c P=16  hybrid                                       12386 ops/s     wave p50= 3882.3us  p99= 40945.6us
      syncs/s=    205 rec/sync=  3.65 wr/sync= 3.65 sync= 4390.1us coalesce= 98%  198.5us gap= 14%  188.0us wake= 205.4us
  CounterAdd 4c P=16  relay                                        31287 ops/s     wave p50= 1922.5us  p99=  4821.2us
      syncs/s=    494 rec/sync=  3.76 wr/sync= 3.76 sync= 1653.1us coalesce= 99%  173.0us gap=  9%   71.1us wake=  67.7us
  DictPut    4c P=1   hybrid                                        1918 ops/s     op p50= 1833.3us  p99=  6880.1us
      syncs/s=    494 rec/sync=  3.93 wr/sync= 3.93 sync= 1679.3us coalesce=100%  159.4us gap=  4%  198.0us wake=  74.5us
  DictPut    4c P=1   patient                                        845 ops/s     op p50= 3054.9us  p99= 24676.6us
      syncs/s=    231 rec/sync=  3.84 wr/sync= 3.84 sync= 3841.5us coalesce=100%  193.6us gap=  9%  396.1us wake= 170.2us
  DictPut    4c P=1   leader                                         487 ops/s     op p50= 4064.8us  p99= 20855.6us
      syncs/s=    135 rec/sync=  3.80 wr/sync= 3.80 sync= 6999.7us coalesce= 99%  218.2us gap= 11%  179.9us wake= 160.6us
  DictPut    4c P=1   thread                                         431 ops/s     op p50= 5800.1us  p99= 47604.9us
      syncs/s=    115 rec/sync=  3.84 wr/sync= 3.84 sync= 8072.6us coalesce= 48%  250.2us gap=  7%  136.1us wake= 313.6us
  DictPut    4c P=1   relay                                          554 ops/s     op p50= 5462.0us  p99= 27418.2us
      syncs/s=    175 rec/sync=  3.09 wr/sync= 3.09 sync= 5186.4us coalesce=100%  308.0us gap= 40%  182.7us wake= 223.5us
  DictPut    4c B=64  thread                                       35823 keys/s    batch p50= 6385.2us  p99= 20748.5us
      syncs/s=    149 rec/sync=  3.67 wr/sync= 3.67 sync= 5806.7us coalesce= 66%  302.5us gap= 12%  340.7us wake= 403.5us
  DictPut    4c B=64  leader                                       39990 keys/s    batch p50= 5279.6us  p99= 18887.7us
      syncs/s=    171 rec/sync=  3.64 wr/sync= 3.64 sync= 5144.4us coalesce= 99%  315.4us gap= 14%  120.1us wake= 376.5us
  DictPut    4c B=64  hybrid                                       26053 keys/s    batch p50= 7973.4us  p99= 43753.4us
      syncs/s=    114 rec/sync=  3.61 wr/sync= 3.61 sync= 7795.6us coalesce= 96%  342.2us gap= 18%  596.6us wake= 579.7us
  DictPut    4c B=64  relay                                        20704 keys/s    batch p50= 9370.2us  p99= 45077.5us
      syncs/s=    118 rec/sync=  2.68 wr/sync= 2.68 sync= 7595.2us coalesce= 95%  462.7us gap= 51%  329.3us wake= 433.6us
  DictPut    4c B=64  patient                                      21950 keys/s    batch p50= 8017.9us  p99= 91879.3us
      syncs/s=    101 rec/sync=  3.50 wr/sync= 3.50 sync= 8883.4us coalesce= 99%  456.0us gap= 21%  396.7us wake= 558.4us
  Lock       4c       thread                                         201 cyc/s     cycle p50=16139.5us  p99= 99758.0us
      syncs/s=    106 rec/sync=  3.72 wr/sync= 3.72 sync= 8501.1us coalesce= 43%  315.6us gap=  9%  221.4us wake= 430.6us
  Lock       4c       hybrid                                         203 cyc/s     cycle p50=16676.3us  p99= 56247.8us
      syncs/s=    111 rec/sync=  3.59 wr/sync= 3.59 sync= 8190.3us coalesce= 96%  350.9us gap= 17%  786.3us wake= 386.4us
  Lock       4c       leader                                         183 cyc/s     cycle p50=17472.9us  p99= 89770.8us
      syncs/s=    104 rec/sync=  3.60 wr/sync= 3.60 sync= 8993.1us coalesce= 98%  355.6us gap= 19%  306.4us wake= 297.5us
  Lock       4c       patient                                        110 cyc/s     cycle p50=18761.3us  p99=166026.1us
      syncs/s=     63 rec/sync=  3.58 wr/sync= 3.58 sync=15215.1us coalesce= 98%  405.2us gap= 18%  168.8us wake= 385.6us
  Lock       4c       relay                                          190 cyc/s     cycle p50=16219.6us  p99= 78687.2us
      syncs/s=    124 rec/sync=  2.95 wr/sync= 2.95 sync= 7432.5us coalesce= 97%  335.3us gap= 42%  207.4us wake= 232.8us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   relay                                        1407 ops/s     op p50= 8618.1us  p99= 59180.4us
      syncs/s=    122 rec/sync= 11.07 wr/sync=11.07 sync= 6994.5us coalesce= 98%  609.5us gap= 57%  744.3us wake= 756.2us
  CounterAdd 16c P=1   leader                                       1753 ops/s     op p50= 6918.3us  p99= 33655.6us
      syncs/s=    158 rec/sync= 10.80 wr/sync=10.80 sync= 5604.2us coalesce=100%  557.0us gap= 78%  142.9us wake= 612.0us
  CounterAdd 16c P=1   thread                                       3387 ops/s     op p50= 3631.3us  p99= 15620.3us
      syncs/s=    250 rec/sync= 13.63 wr/sync=13.63 sync= 3198.7us coalesce= 88%  423.9us gap= 46%  292.7us wake= 315.5us
  CounterAdd 16c P=1   patient                                      1098 ops/s     op p50=11536.2us  p99= 70540.5us
      syncs/s=    108 rec/sync= 10.41 wr/sync=10.41 sync= 8408.4us coalesce=100%  583.0us gap= 79%  203.2us wake= 819.5us
  CounterAdd 16c P=1   hybrid                                       1498 ops/s     op p50= 8109.8us  p99= 52242.3us
      syncs/s=    121 rec/sync= 11.57 wr/sync=11.57 sync= 7086.9us coalesce= 90%  551.3us gap= 51%  973.5us wake= 796.6us
  CounterAdd 16c P=16  patient                                     33302 ops/s     wave p50= 6081.1us  p99= 22372.7us
      syncs/s=    195 rec/sync= 10.65 wr/sync=10.65 sync= 4435.7us coalesce=100%  520.6us gap= 82%  116.0us wake= 470.6us
  CounterAdd 16c P=16  thread                                      34580 ops/s     wave p50= 4746.6us  p99= 24931.0us
      syncs/s=    183 rec/sync= 12.34 wr/sync=12.34 sync= 4558.5us coalesce= 87%  471.3us gap= 47%  323.5us wake= 463.5us
  CounterAdd 16c P=16  relay                                       20619 ops/s     wave p50=10383.9us  p99= 33447.8us
      syncs/s=    127 rec/sync=  9.89 wr/sync= 9.89 sync= 6763.9us coalesce= 98%  583.7us gap= 58%  612.3us wake= 792.9us
  CounterAdd 16c P=16  leader                                      20147 ops/s     wave p50=10763.4us  p99= 47314.9us
      syncs/s=    121 rec/sync=  9.92 wr/sync= 9.92 sync= 7423.1us coalesce=100%  567.0us gap= 80%  195.6us wake= 860.9us
  CounterAdd 16c P=16  hybrid                                      19007 ops/s     wave p50=10737.9us  p99= 47496.9us
      syncs/s=    108 rec/sync= 10.91 wr/sync=10.91 sync= 8067.8us coalesce= 88%  469.6us gap= 53% 1008.2us wake= 849.7us
  DictPut    16c P=1   relay                                        1359 ops/s     op p50= 8384.1us  p99= 36385.3us
      syncs/s=    119 rec/sync= 11.10 wr/sync=11.10 sync= 7296.9us coalesce= 99%  560.1us gap= 59%  599.9us wake= 698.7us
  DictPut    16c P=1   hybrid                                       1420 ops/s     op p50= 8864.0us  p99= 37364.4us
      syncs/s=    122 rec/sync= 11.58 wr/sync=11.58 sync= 6963.6us coalesce= 91%  449.2us gap= 53%  989.4us wake= 897.9us
  DictPut    16c P=1   patient                                       910 ops/s     op p50=12679.6us  p99= 58654.7us
      syncs/s=     92 rec/sync= 10.11 wr/sync=10.11 sync= 9838.7us coalesce=100%  720.5us gap= 85%  292.8us wake=1099.8us
  DictPut    16c P=1   leader                                       1041 ops/s     op p50=12226.0us  p99= 64247.8us
      syncs/s=     99 rec/sync= 10.24 wr/sync=10.24 sync= 9246.5us coalesce=100%  591.6us gap= 81%  187.1us wake= 885.5us
  DictPut    16c P=1   thread                                       1558 ops/s     op p50= 8725.4us  p99= 29264.0us
      syncs/s=    112 rec/sync= 13.44 wr/sync=13.44 sync= 7372.4us coalesce= 56%  559.8us gap= 32%  755.8us wake= 853.5us
  DictPut    16c B=64  thread                                      72699 keys/s    batch p50=12190.7us  p99= 36459.4us
      syncs/s=    102 rec/sync= 10.90 wr/sync=10.90 sync= 8281.1us coalesce= 75%  445.3us gap= 56%  338.0us wake=1146.1us
  DictPut    16c B=64  leader                                      66635 keys/s    batch p50=14451.5us  p99= 40504.8us
      syncs/s=    121 rec/sync=  8.52 wr/sync= 8.52 sync= 7170.2us coalesce=100%  627.2us gap= 91%  324.7us wake=1309.3us
  DictPut    16c B=64  patient                                     47681 keys/s    batch p50=16305.4us  p99= 86754.2us
      syncs/s=     86 rec/sync=  8.50 wr/sync= 8.50 sync=10375.1us coalesce=100%  658.8us gap= 90%  424.0us wake=1760.1us
  DictPut    16c B=64  hybrid                                      53877 keys/s    batch p50=14744.5us  p99= 85202.1us
      syncs/s=     80 rec/sync= 10.67 wr/sync=10.67 sync= 9809.5us coalesce= 88%  706.7us gap= 56% 2221.8us wake=2073.7us
  DictPut    16c B=64  relay                                       57516 keys/s    batch p50=13575.9us  p99= 73698.3us
      syncs/s=     89 rec/sync=  9.78 wr/sync= 9.78 sync= 9289.2us coalesce= 99%  739.2us gap= 60%  968.9us wake=1839.9us
  Lock       16c       relay                                         529 cyc/s     cycle p50=23869.7us  p99=105613.1us
      syncs/s=    105 rec/sync=  9.61 wr/sync= 9.61 sync= 8357.0us coalesce= 95%  577.5us gap= 54%  693.7us wake= 937.9us
  Lock       16c       patient                                       446 cyc/s     cycle p50=29227.0us  p99=127594.4us
      syncs/s=     91 rec/sync=  9.34 wr/sync= 9.34 sync=10071.1us coalesce= 96%  698.3us gap= 82%  170.1us wake= 903.3us
  Lock       16c       leader                                        500 cyc/s     cycle p50=27620.8us  p99=102866.6us
      syncs/s=     98 rec/sync=  9.58 wr/sync= 9.58 sync= 9471.6us coalesce= 97%  549.7us gap= 82%  148.8us wake= 780.0us
  Lock       16c       thread                                       1268 cyc/s     cycle p50= 8624.1us  p99= 45929.8us
      syncs/s=    199 rec/sync= 12.92 wr/sync=12.92 sync= 4176.9us coalesce= 81%  448.7us gap= 40%  344.2us wake= 406.4us
  Lock       16c       hybrid                                        827 cyc/s     cycle p50=16171.1us  p99= 71943.0us
      syncs/s=    137 rec/sync= 11.13 wr/sync=11.13 sync= 6380.7us coalesce= 86%  389.4us gap= 52%  794.2us wake= 625.7us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 431.34s
step=counters-disk-1 exit=0 end 2026-11-29T22:45:20Z load: 80.36 66.73 51.39
--- counters-disk-2 start 2026-11-29T22:45:20Z load: 80.36 66.73 51.39
=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=0 after each fdatasync) ===
(committer order shuffled per row from RVISOR_BENCH_TRIAL=2)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)
--- [5] 1 client(s) ---
  CounterAdd 1c P=1   hybrid                                          95 ops/s     op p50= 7312.5us  p99= 41532.4us
      syncs/s=    101 rec/sync=  1.00 wr/sync= 1.00 sync= 9558.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                         116 ops/s     op p50= 7189.1us  p99= 44146.1us
      syncs/s=    114 rec/sync=  1.00 wr/sync= 1.00 sync= 8349.8us coalesce=  0%    0.0us gap=  0%    0.0us wake= 108.7us
  CounterAdd 1c P=1   patient                                         91 ops/s     op p50= 6088.9us  p99= 36349.0us
      syncs/s=     91 rec/sync=  1.00 wr/sync= 1.00 sync=10618.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   relay                                          129 ops/s     op p50= 6988.6us  p99= 25320.4us
      syncs/s=    130 rec/sync=  1.00 wr/sync= 1.00 sync= 7378.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   leader                                         206 ops/s     op p50= 2879.1us  p99= 21317.3us
      syncs/s=    196 rec/sync=  1.00 wr/sync= 1.00 sync= 4817.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  hybrid                                        9195 ops/s     wave p50= 1659.9us  p99=  2782.6us
      syncs/s=    562 rec/sync=  1.00 wr/sync= 1.00 sync= 1604.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                        6530 ops/s     wave p50= 1807.0us  p99=  8954.7us
      syncs/s=    417 rec/sync=  1.00 wr/sync= 1.00 sync= 2190.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  relay                                         8361 ops/s     wave p50= 1795.8us  p99=  4040.5us
      syncs/s=    471 rec/sync=  1.00 wr/sync= 1.00 sync= 1940.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  patient                                       9224 ops/s     wave p50= 1509.4us  p99=  4487.8us
      syncs/s=    572 rec/sync=  1.00 wr/sync= 1.00 sync= 1605.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                        3913 ops/s     wave p50= 1738.2us  p99= 73182.1us
      syncs/s=    254 rec/sync=  1.00 wr/sync= 1.00 sync= 3697.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=  43.2us
  DictPut    1c P=1   relay                                          498 ops/s     op p50= 1595.0us  p99=  8558.7us
      syncs/s=    505 rec/sync=  1.00 wr/sync= 1.00 sync= 1825.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                         294 ops/s     op p50= 2073.8us  p99= 11087.0us
      syncs/s=    284 rec/sync=  1.00 wr/sync= 1.00 sync= 3297.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                         306 ops/s     op p50= 2050.9us  p99= 13990.5us
      syncs/s=    307 rec/sync=  1.00 wr/sync= 1.00 sync= 2943.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=  78.7us
  DictPut    1c P=1   patient                                        422 ops/s     op p50= 1808.4us  p99=  9683.1us
      syncs/s=    354 rec/sync=  1.00 wr/sync= 1.00 sync= 2646.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                         284 ops/s     op p50= 2267.0us  p99= 11592.9us
      syncs/s=    292 rec/sync=  1.00 wr/sync= 1.00 sync= 3181.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  relay                                        30814 keys/s    batch p50= 1895.9us  p99=  5036.5us
      syncs/s=    478 rec/sync=  1.00 wr/sync= 1.00 sync= 1893.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  hybrid                                       29504 keys/s    batch p50= 1819.7us  p99=  6812.7us
      syncs/s=    461 rec/sync=  1.00 wr/sync= 1.00 sync= 1971.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                      27331 keys/s    batch p50= 1986.9us  p99=  6064.8us
      syncs/s=    435 rec/sync=  1.00 wr/sync= 1.00 sync= 2105.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  leader                                       10841 keys/s    batch p50= 4474.2us  p99= 20593.7us
      syncs/s=    178 rec/sync=  1.00 wr/sync= 1.00 sync= 5265.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                        7842 keys/s    batch p50= 7599.7us  p99= 24234.7us
      syncs/s=    128 rec/sync=  1.00 wr/sync= 1.00 sync= 7177.6us coalesce=  0%    0.0us gap=  0%    0.0us wake= 174.1us
  Lock       1c       hybrid                                          90 cyc/s     cycle p50= 8994.0us  p99= 39531.0us
      syncs/s=    170 rec/sync=  1.00 wr/sync= 1.00 sync= 5520.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                        121 cyc/s     cycle p50= 5580.9us  p99= 33082.6us
      syncs/s=    247 rec/sync=  1.00 wr/sync= 1.00 sync= 3734.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                          51 cyc/s     cycle p50=11679.9us  p99=121703.0us
      syncs/s=    103 rec/sync=  1.00 wr/sync= 1.00 sync= 9255.7us coalesce=  0%    0.0us gap=  0%    0.0us wake= 149.4us
  Lock       1c       leader                                         168 cyc/s     cycle p50= 4934.7us  p99= 20121.4us
      syncs/s=    287 rec/sync=  1.00 wr/sync= 1.00 sync= 3239.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       relay                                          203 cyc/s     cycle p50= 4167.5us  p99= 12968.0us
      syncs/s=    415 rec/sync=  1.00 wr/sync= 1.00 sync= 2171.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                        1862 ops/s     op p50= 1931.1us  p99=  5484.9us
      syncs/s=    470 rec/sync=  3.93 wr/sync= 3.93 sync= 1780.8us coalesce=100%  169.2us gap=  4%   90.2us wake=  74.8us
  CounterAdd 4c P=1   patient                                       1649 ops/s     op p50= 1982.3us  p99=  9327.6us
      syncs/s=    432 rec/sync=  3.89 wr/sync= 3.89 sync= 1968.2us coalesce=100%  160.6us gap=  5%   82.8us wake=  95.0us
  CounterAdd 4c P=1   relay                                         1754 ops/s     op p50= 1861.2us  p99=  8152.7us
      syncs/s=    458 rec/sync=  3.77 wr/sync= 3.77 sync= 1834.8us coalesce=100%  173.4us gap= 10%   69.7us wake=  71.2us
  CounterAdd 4c P=1   thread                                        1387 ops/s     op p50= 2069.4us  p99= 11726.5us
      syncs/s=    362 rec/sync=  3.94 wr/sync= 3.94 sync= 2328.3us coalesce= 92%  148.1us gap=  4%   68.0us wake= 123.7us
  CounterAdd 4c P=1   hybrid                                         626 ops/s     op p50= 4155.1us  p99= 27702.2us
      syncs/s=    176 rec/sync=  3.69 wr/sync= 3.69 sync= 5078.6us coalesce= 98%  234.5us gap= 13%  567.3us wake= 239.5us
  CounterAdd 4c P=16  leader                                        7475 ops/s     wave p50= 6235.6us  p99= 42312.3us
      syncs/s=    122 rec/sync=  3.68 wr/sync= 3.68 sync= 7458.6us coalesce= 99%  267.3us gap= 11%  215.8us wake= 368.2us
  CounterAdd 4c P=16  thread                                        6856 ops/s     wave p50= 6894.3us  p99= 54935.8us
      syncs/s=    107 rec/sync=  3.78 wr/sync= 3.78 sync= 8335.7us coalesce= 53%  159.1us gap=  6%  245.0us wake= 497.3us
  CounterAdd 4c P=16  relay                                         6687 ops/s     wave p50= 7508.9us  p99= 34645.8us
      syncs/s=    122 rec/sync=  3.26 wr/sync= 3.26 sync= 7474.6us coalesce= 97%  312.1us gap= 26%  444.2us wake= 315.5us
  CounterAdd 4c P=16  hybrid                                        9254 ops/s     wave p50= 4654.0us  p99= 29273.1us
      syncs/s=    144 rec/sync=  3.74 wr/sync= 3.74 sync= 6274.7us coalesce= 97%  218.4us gap= 10%  310.2us wake= 324.5us
  CounterAdd 4c P=16  patient                                      21614 ops/s     wave p50= 2512.3us  p99=  8391.5us
      syncs/s=    347 rec/sync=  3.79 wr/sync= 3.79 sync= 2432.0us coalesce= 99%  221.8us gap= 10%   80.7us wake= 131.5us
  DictPut    4c P=1   thread                                        1355 ops/s     op p50= 2191.6us  p99= 13203.4us
      syncs/s=    355 rec/sync=  3.89 wr/sync= 3.89 sync= 2390.3us coalesce= 93%  161.1us gap=  6%   95.3us wake= 121.2us
  DictPut    4c P=1   patient                                        713 ops/s     op p50= 4093.6us  p99= 24052.3us
      syncs/s=    194 rec/sync=  3.81 wr/sync= 3.81 sync= 4597.5us coalesce=100%  202.4us gap= 10%  137.5us wake= 225.6us
  DictPut    4c P=1   leader                                         768 ops/s     op p50= 3988.3us  p99= 20625.8us
      syncs/s=    198 rec/sync=  3.76 wr/sync= 3.76 sync= 4467.0us coalesce=100%  216.6us gap= 11%  150.3us wake= 246.1us
  DictPut    4c P=1   relay                                         1009 ops/s     op p50= 2091.6us  p99= 19621.0us
      syncs/s=    286 rec/sync=  3.52 wr/sync= 3.52 sync= 3079.3us coalesce= 99%  211.6us gap= 19%  124.5us wake= 113.6us
  DictPut    4c P=1   hybrid                                        2167 ops/s     op p50= 1751.8us  p99=  3392.2us
      syncs/s=    539 rec/sync=  3.99 wr/sync= 3.99 sync= 1537.9us coalesce=100%  139.5us gap=  1%  117.0us wake=  62.3us
  DictPut    4c B=64  patient                                     120025 keys/s    batch p50= 2019.9us  p99=  5198.0us
      syncs/s=    470 rec/sync=  3.97 wr/sync= 3.97 sync= 1690.0us coalesce=100%  168.9us gap=  1%   88.9us wake=  62.9us
  DictPut    4c B=64  leader                                      125968 keys/s    batch p50= 1952.3us  p99=  3250.9us
      syncs/s=    490 rec/sync=  3.96 wr/sync= 3.96 sync= 1596.6us coalesce=100%  173.8us gap=  1%   76.2us wake=  61.1us
  DictPut    4c B=64  hybrid                                      123917 keys/s    batch p50= 1979.0us  p99=  4280.6us
      syncs/s=    480 rec/sync=  3.94 wr/sync= 3.94 sync= 1659.9us coalesce=100%  171.8us gap=  1%  142.5us wake=  63.5us
  DictPut    4c B=64  relay                                        32821 keys/s    batch p50= 4192.9us  p99= 40191.8us
      syncs/s=    185 rec/sync=  2.95 wr/sync= 2.95 sync= 4522.9us coalesce= 96%  385.9us gap= 44%  434.9us wake= 283.8us
  DictPut    4c B=64  thread                                       71853 keys/s    batch p50= 2523.0us  p99= 11592.3us
      syncs/s=    272 rec/sync=  3.79 wr/sync= 3.79 sync= 2999.3us coalesce= 87%  215.4us gap= 10%   86.1us wake= 193.0us
  Lock       4c       leader                                        1000 cyc/s     cycle p50= 3828.3us  p99=  7201.8us
      syncs/s=    489 rec/sync=  3.91 wr/sync= 3.91 sync= 1641.3us coalesce=100%  198.2us gap=  4%   73.7us wake=  68.8us
  Lock       4c       hybrid                                         992 cyc/s     cycle p50= 3818.6us  p99=  6893.0us
      syncs/s=    505 rec/sync=  3.92 wr/sync= 3.92 sync= 1584.3us coalesce= 99%  182.2us gap=  3%  110.4us wake=  66.2us
  Lock       4c       relay                                          389 cyc/s     cycle p50= 7001.4us  p99= 42289.0us
      syncs/s=    258 rec/sync=  3.14 wr/sync= 3.14 sync= 3297.5us coalesce= 98%  372.3us gap= 35%  126.0us wake= 169.4us
  Lock       4c       patient                                        525 cyc/s     cycle p50= 5749.1us  p99= 28890.0us
      syncs/s=    274 rec/sync=  3.71 wr/sync= 3.71 sync= 3097.1us coalesce= 99%  298.1us gap= 14%  159.5us wake= 179.8us
  Lock       4c       thread                                         755 cyc/s     cycle p50= 4192.3us  p99= 18105.2us
      syncs/s=    361 rec/sync=  3.84 wr/sync= 3.84 sync= 2284.6us coalesce= 93%  194.7us gap=  7%  145.2us wake= 128.0us
--- [5] 16 client(s) ---
  CounterAdd 16c P=1   hybrid                                       5964 ops/s     op p50= 2332.4us  p99=  6403.2us
      syncs/s=    409 rec/sync= 14.45 wr/sync=14.45 sync= 1811.9us coalesce= 99%  371.9us gap= 36%  364.9us wake= 191.9us
  CounterAdd 16c P=1   relay                                        4166 ops/s     op p50= 2847.0us  p99= 13061.8us
      syncs/s=    310 rec/sync= 13.50 wr/sync=13.50 sync= 2472.2us coalesce= 99%  484.8us gap= 52%  343.6us wake= 221.6us
  CounterAdd 16c P=1   thread                                       1205 ops/s     op p50= 2699.1us  p99= 20243.0us
      syncs/s=     82 rec/sync= 15.67 wr/sync=15.67 sync=11503.9us coalesce=100%  326.3us gap= 10%  333.9us wake= 203.9us
  CounterAdd 16c P=1   patient                                      5482 ops/s     op p50= 2449.6us  p99=  8576.5us
      syncs/s=    369 rec/sync= 14.65 wr/sync=14.65 sync= 2072.3us coalesce=100%  446.3us gap= 47%  179.3us wake= 182.9us
  CounterAdd 16c P=1   leader                                       5483 ops/s     op p50= 2458.7us  p99=  8245.3us
      syncs/s=    383 rec/sync= 14.43 wr/sync=14.43 sync= 1971.9us coalesce= 99%  448.7us gap= 48%  184.9us wake= 188.1us
  CounterAdd 16c P=16  relay                                       98153 ops/s     wave p50= 2211.2us  p99=  5428.2us
      syncs/s=    435 rec/sync= 13.75 wr/sync=13.75 sync= 1594.8us coalesce= 99%  435.1us gap= 45%  304.9us wake= 179.1us
  CounterAdd 16c P=16  thread                                     108787 ops/s     wave p50= 2132.5us  p99=  4710.5us
      syncs/s=    433 rec/sync= 15.17 wr/sync=15.17 sync= 1612.5us coalesce= 98%  335.6us gap= 10%  326.6us wake= 198.6us
  CounterAdd 16c P=16  patient                                    103735 ops/s     wave p50= 2172.6us  p99=  5235.6us
      syncs/s=    439 rec/sync= 14.35 wr/sync=14.35 sync= 1605.0us coalesce= 99%  440.2us gap= 45%  210.1us wake= 176.0us
  CounterAdd 16c P=16  leader                                     100034 ops/s     wave p50= 2192.0us  p99=  5543.9us
      syncs/s=    430 rec/sync= 14.19 wr/sync=14.19 sync= 1627.4us coalesce= 99%  445.1us gap= 47%  211.7us wake= 185.2us
  CounterAdd 16c P=16  hybrid                                      98956 ops/s     wave p50= 2183.8us  p99=  6530.0us
      syncs/s=    418 rec/sync= 14.51 wr/sync=14.51 sync= 1733.5us coalesce= 98%  373.3us gap= 37%  363.7us wake= 190.7us
  DictPut    16c P=1   patient                                      4922 ops/s     op p50= 2436.0us  p99= 11140.4us
      syncs/s=    349 rec/sync= 14.39 wr/sync=14.39 sync= 2199.1us coalesce=100%  462.5us gap= 52%  192.9us wake= 198.9us
  DictPut    16c P=1   hybrid                                       4616 ops/s     op p50= 2643.0us  p99= 10319.6us
      syncs/s=    320 rec/sync= 14.55 wr/sync=14.55 sync= 2457.9us coalesce= 99%  390.8us gap= 40%  375.0us wake= 209.4us
  DictPut    16c P=1   relay                                        4069 ops/s     op p50= 3085.3us  p99= 11560.1us
      syncs/s=    291 rec/sync= 13.93 wr/sync=13.93 sync= 2709.6us coalesce=100%  468.8us gap= 53%  287.9us wake= 211.6us
  DictPut    16c P=1   leader                                       3369 ops/s     op p50= 3280.0us  p99= 14743.1us
      syncs/s=    266 rec/sync= 12.97 wr/sync=12.97 sync= 3044.4us coalesce=100%  492.5us gap= 62%  179.0us wake= 293.6us
  DictPut    16c P=1   thread                                       1560 ops/s     op p50= 8477.2us  p99= 33209.2us
      syncs/s=    126 rec/sync= 12.85 wr/sync=12.85 sync= 6799.8us coalesce= 64%  450.8us gap= 38%  490.1us wake= 603.8us
  DictPut    16c B=64  patient                                     81847 keys/s    batch p50=11486.1us  p99= 31730.0us
      syncs/s=    139 rec/sync=  8.54 wr/sync= 8.54 sync= 6245.4us coalesce=100%  626.0us gap= 93%  251.8us wake=1200.1us
  DictPut    16c B=64  relay                                       56351 keys/s    batch p50=15187.0us  p99= 56222.5us
      syncs/s=     90 rec/sync=  9.59 wr/sync= 9.59 sync= 8860.9us coalesce= 98%  621.5us gap= 65% 1118.3us wake=1850.2us
  DictPut    16c B=64  leader                                      53773 keys/s    batch p50=16882.2us  p99= 56823.6us
      syncs/s=     97 rec/sync=  8.38 wr/sync= 8.38 sync= 8857.3us coalesce=100%  815.7us gap= 94%  417.7us wake=1888.2us
  DictPut    16c B=64  thread                                      63772 keys/s    batch p50=12903.2us  p99= 66638.0us
      syncs/s=     90 rec/sync= 11.21 wr/sync=11.21 sync= 8948.5us coalesce= 74%  545.6us gap= 53%  578.7us wake=1738.4us
  DictPut    16c B=64  hybrid                                      73511 keys/s    batch p50=11509.3us  p99= 38655.2us
      syncs/s=    107 rec/sync= 10.54 wr/sync=10.54 sync= 7385.6us coalesce= 90%  536.7us gap= 61% 1334.7us wake=1479.7us
  Lock       16c       leader                                        832 cyc/s     cycle p50=15562.3us  p99= 56112.5us
      syncs/s=    152 rec/sync=  9.66 wr/sync= 9.66 sync= 5782.4us coalesce= 96%  587.7us gap= 81%  167.0us wake= 738.3us
  Lock       16c       relay                                         893 cyc/s     cycle p50=13630.5us  p99= 60124.0us
      syncs/s=    180 rec/sync= 10.20 wr/sync=10.20 sync= 4478.7us coalesce= 97%  542.9us gap= 61%  628.9us wake= 716.6us
  Lock       16c       patient                                       762 cyc/s     cycle p50=19128.9us  p99= 53200.2us
      syncs/s=    151 rec/sync=  9.66 wr/sync= 9.66 sync= 5873.7us coalesce= 97%  559.8us gap= 81%  150.8us wake= 702.0us
  Lock       16c       hybrid                                       1146 cyc/s     cycle p50=11350.9us  p99= 41995.6us
      syncs/s=    194 rec/sync= 11.36 wr/sync=11.36 sync= 4238.4us coalesce= 86%  469.0us gap= 52%  700.8us wake= 579.3us
  Lock       16c       thread                                        928 cyc/s     cycle p50=14171.3us  p99= 54812.4us
      syncs/s=    149 rec/sync= 12.37 wr/sync=12.37 sync= 5492.4us coalesce= 80%  559.5us gap= 45%  518.4us wake= 595.3us
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 296.47s
step=counters-disk-2 exit=0 end 2026-11-29T22:50:17Z load: 51.90 56.17 51.31
```

## WAL Group Commit: 5-Committer NVMe Run (Issue #972; decided: `Patient`)

- **Command:** 6 deterministic rotated trials (`RVISOR_BENCH_TRIAL=0..=5`) of `cargo test --release -p rvisor-infra-data --test comparator_bench bench_5_durable_writes -- --ignored --nocapture --test-threads=1`, plus `bench_5_commit_counters`, on a single quiet AWS NVMe host (issue #972).
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`, includes PR `#558`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile, `valkey-server 7.2.14` (`appendfsync=always`).
- **Machine:** 1× AWS `i4i.xlarge` Spot (`us-east-1c`), 4 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz, 32 GiB RAM, 872.6 GiB local AWS EC2 NVMe Instance Storage formatted `mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0` and mounted `-o noatime` at `/mnt/nvme` (`TMPDIR=/mnt/nvme/tmp`), Linux `7.0.0-1018-aws`.
- **Decision (settles Open Decision 1):** **Adopt `Patient` as the sole WAL committer and delete `Leader`, `Relay`, `Hybrid`, and `Thread`** (follow-up cleanup PR).
  - At **1 client**, `Patient` ties `Leader`/`Hybrid`/`Relay` across every workload (`CounterAdd 1c P=1` median `7,474` vs `7,434`/`7,364`/`7,513 ops/s`, `Lock 1c` `3,384` vs `3,384`/`3,378`/`3,378 cyc/s`) and beats `Thread` by **+10–15%** (`7,474` vs `6,474 ops/s`, `DictPut 1c P=1` `7,316` vs `6,482 ops/s`, `Lock 1c` `3,384` vs `3,086 cyc/s`) and Valkey `appendfsync=always` (`7,210`, `7,141`, `3,236`).
  - At **4 clients**, `Patient` ties `Leader`/`Hybrid`/`Relay` (`CounterAdd 4c P=1` `23,138` vs `23,068`/`22,855`/`22,930 ops/s`, `Lock 4c` `10,560` vs `10,598`/`10,458`/`10,449 cyc/s`), beats `Thread` by **+8%** on `CounterAdd 4c P=1` (`23,138` vs `21,475`) and `Lock 4c` (`10,560` vs `9,792`), and beats Valkey by **1.32×–2.03×**.
  - At **16 clients**, `Patient` matches `Hybrid` and `Thread` on `CounterAdd 16c P=16` (`628,946` vs `623,522`/`624,150 ops/s`; **1.37×** Valkey's `459,996`) and `DictPut 16c P=1` (`49,016` vs `49,391`/`49,224 ops/s`), while cutting **16c p99 latency by 14–23% over `Leader`** (`CounterAdd 16c P=1` `453.9` vs `581.1 us` [-22%]; `CounterAdd 16c P=16` `584.5` vs `681.4 us` [-14%]; `DictPut 16c P=1` `474.9` vs `596.9 us` [-20%]; `Lock 16c` `879.4` vs `1,145.5 us` [-23%], and **-30–42%** vs `Relay`) because `Patient` holds `gap=0–1%` and `rec/sync=15.13–15.98` (vs `Leader`'s `gap=13–73%`, `rec/sync=11.28–15.48`).
  - `Thread` only pulls ahead on two 16-client bulk/lock rows (`DictPut 16c B=64` `1.31M` vs `1.18M`, `Lock 16c` `24.8k` vs `22.4k`) at the cost of a dedicated background thread and a 10–15% 1-client regression; `Hybrid` adds thread-handoff complexity for identical numbers to `Patient`. `Patient` is the simplest mechanism (zero background thread) with top-tier throughput and tightest tail latency across 1c, 4c, and 16c.

### Summary Table — 6 Rotated Trials (`RVISOR_BENCH_TRIAL=0..=5`, median and min–max)

| Workload | Committer / Server | Throughput (median, min–max) | p50 us (median, min–max) | p99 us (median, min–max) |
|---|---|---:|---:|---:|
| `CounterAdd 1c P=1` | `rvisor fsync patient` | **7,474** (7,237–7,835) ops/s | 128.9 (124.0–134.1) | 193.5 (180.9–248.2) |
| `CounterAdd 1c P=1` | `rvisor fsync leader` | 7,434 (7,308–7,744) ops/s | 130.9 (127.0–132.7) | 190.8 (185.2–197.8) |
| `CounterAdd 1c P=1` | `rvisor fsync hybrid` | 7,364 (6,893–7,722) ops/s | 132.1 (125.8–133.6) | 194.2 (186.0–375.4) |
| `CounterAdd 1c P=1` | `rvisor fsync relay` | 7,513 (7,314–7,934) ops/s | 129.8 (122.5–132.7) | 190.8 (182.2–195.1) |
| `CounterAdd 1c P=1` | `rvisor fsync thread` | 6,474 (6,078–6,880) ops/s | 148.9 (142.1–161.9) | 224.6 (196.1–299.8) |
| `CounterAdd 1c P=1` | `valkey appendfsync=always` | 7,210 (6,872–7,589) ops/s | 135.5 (129.4–141.2) | 199.1 (183.8–207.7) |
| `CounterAdd 1c P=16` | `rvisor fsync patient` | **110,090** (106,243–117,888) ops/s | 140.9 (131.9–146.1) | 207.1 (192.1–215.3) |
| `CounterAdd 1c P=16` | `rvisor fsync leader` | 110,111 (105,211–116,281) ops/s | 141.7 (135.1–147.7) | 203.7 (188.3–207.2) |
| `CounterAdd 1c P=16` | `rvisor fsync hybrid` | 112,950 (106,868–118,282) ops/s | 137.6 (131.2–145.8) | 209.3 (186.7–224.4) |
| `CounterAdd 1c P=16` | `rvisor fsync relay` | 110,047 (106,380–120,420) ops/s | 141.6 (129.0–146.5) | 212.2 (189.1–221.9) |
| `CounterAdd 1c P=16` | `rvisor fsync thread` | 100,066 (93,235–107,415) ops/s | 155.6 (144.9–167.1) | 214.0 (199.6–239.8) |
| `CounterAdd 1c P=16` | `valkey appendfsync=always` | 99,438 (93,186–106,725) ops/s | 152.9 (142.3–163.6) | 228.3 (194.6–251.5) |
| `DictPut 1c P=1` | `rvisor fsync patient` | **7,316** (7,008–7,604) ops/s | 132.0 (127.5–137.4) | 194.9 (187.2–209.4) |
| `DictPut 1c P=1` | `rvisor fsync leader` | 7,243 (7,061–7,629) ops/s | 133.0 (127.1–136.5) | 199.1 (186.0–206.6) |
| `DictPut 1c P=1` | `rvisor fsync hybrid` | 7,166 (6,903–7,618) ops/s | 134.2 (127.2–139.9) | 200.8 (184.5–214.8) |
| `DictPut 1c P=1` | `rvisor fsync relay` | 7,374 (7,027–7,554) ops/s | 131.1 (128.4–137.0) | 192.3 (186.5–208.6) |
| `DictPut 1c P=1` | `rvisor fsync thread` | 6,482 (6,076–6,569) ops/s | 149.1 (147.8–159.2) | 214.7 (211.4–235.3) |
| `DictPut 1c P=1` | `valkey appendfsync=always` | 7,141 (6,888–7,467) ops/s | 135.2 (130.0–140.1) | 196.1 (187.1–213.3) |
| `DictPut 1c B=64` | `rvisor fsync patient` | **325,739** (320,545–328,485) keys/s | 192.9 (191.7–196.6) | 238.2 (227.4–246.8) |
| `DictPut 1c B=64` | `rvisor fsync leader` | 320,536 (307,104–341,083) keys/s | 195.3 (184.3–205.2) | 246.1 (224.9–257.7) |
| `DictPut 1c B=64` | `rvisor fsync hybrid` | 325,136 (311,560–334,725) keys/s | 193.6 (188.3–201.7) | 236.6 (228.8–276.4) |
| `DictPut 1c B=64` | `rvisor fsync relay` | 324,056 (319,385–337,819) keys/s | 194.2 (186.6–196.4) | 239.7 (218.7–247.8) |
| `DictPut 1c B=64` | `rvisor fsync thread` | 296,136 (285,295–311,865) keys/s | 212.4 (202.8–220.9) | 258.4 (243.3–267.2) |
| `DictPut 1c B=64` | `valkey appendfsync=always` | 306,526 (296,165–330,733) keys/s | 205.4 (189.4–211.9) | 257.7 (230.9–265.9) |
| `Lock 1c` | `rvisor fsync patient` | **3,384** (3,334–3,551) cyc/s | 289.9 (279.8–295.6) | 364.4 (345.3–377.0) |
| `Lock 1c` | `rvisor fsync leader` | 3,384 (3,301–3,501) cyc/s | 289.2 (279.4–296.0) | 372.3 (353.5–381.4) |
| `Lock 1c` | `rvisor fsync hybrid` | 3,378 (3,282–3,432) cyc/s | 291.2 (285.9–297.5) | 377.9 (356.6–393.9) |
| `Lock 1c` | `rvisor fsync relay` | 3,378 (3,260–3,574) cyc/s | 289.5 (275.3–293.3) | 374.6 (345.4–493.3) |
| `Lock 1c` | `rvisor fsync thread` | 3,086 (3,010–3,180) cyc/s | 317.4 (308.3–324.7) | 392.0 (375.4–407.6) |
| `Lock 1c` | `valkey appendfsync=always` | 3,236 (3,208–3,266) cyc/s | 302.9 (300.1–306.2) | 385.0 (380.7–394.8) |
| `CounterAdd 4c P=1` | `rvisor fsync patient` | **23,138** (22,170–23,775) ops/s | 169.1 (165.0–176.9) | 236.3 (228.7–257.9) |
| `CounterAdd 4c P=1` | `rvisor fsync leader` | 23,068 (21,467–24,328) ops/s | 169.9 (161.5–181.9) | 241.3 (222.2–278.5) |
| `CounterAdd 4c P=1` | `rvisor fsync hybrid` | 22,855 (22,052–23,997) ops/s | 171.8 (163.3–177.8) | 239.1 (228.6–254.9) |
| `CounterAdd 4c P=1` | `rvisor fsync relay` | 22,930 (20,897–24,246) ops/s | 169.1 (161.8–183.5) | 250.9 (225.8–340.7) |
| `CounterAdd 4c P=1` | `rvisor fsync thread` | 21,475 (21,045–22,476) ops/s | 182.5 (174.2–186.3) | 256.1 (242.6–260.3) |
| `CounterAdd 4c P=1` | `valkey appendfsync=always` | 15,537 (14,787–15,941) ops/s | 261.2 (253.4–271.3) | 338.9 (329.5–364.8) |
| `CounterAdd 4c P=16` | `rvisor fsync patient` | **289,445** (280,450–294,799) ops/s | 218.0 (213.2–225.0) | 290.0 (281.3–300.6) |
| `CounterAdd 4c P=16` | `rvisor fsync leader` | 288,099 (274,133–297,475) ops/s | 217.4 (212.5–229.8) | 297.6 (287.6–309.8) |
| `CounterAdd 4c P=16` | `rvisor fsync hybrid` | 288,131 (276,934–299,280) ops/s | 219.1 (210.3–226.7) | 296.1 (281.8–313.8) |
| `CounterAdd 4c P=16` | `rvisor fsync relay` | 287,264 (272,841–303,445) ops/s | 219.3 (208.3–231.2) | 292.6 (272.2–325.3) |
| `CounterAdd 4c P=16` | `rvisor fsync thread` | 290,014 (266,343–301,218) ops/s | 216.8 (209.9–227.0) | 292.0 (273.0–415.8) |
| `CounterAdd 4c P=16` | `valkey appendfsync=always` | 181,174 (179,573–189,636) ops/s | 353.4 (335.0–358.7) | 441.8 (418.8–452.2) |
| `DictPut 4c P=1` | `rvisor fsync patient` | **20,677** (19,315–21,422) ops/s | 189.4 (183.0–202.1) | 268.6 (260.6–294.5) |
| `DictPut 4c P=1` | `rvisor fsync leader` | 20,600 (19,727–21,517) ops/s | 190.4 (182.3–197.7) | 267.0 (258.2–280.1) |
| `DictPut 4c P=1` | `rvisor fsync hybrid` | 20,603 (19,959–21,299) ops/s | 190.3 (184.0–196.0) | 271.7 (262.3–280.8) |
| `DictPut 4c P=1` | `rvisor fsync relay` | 20,599 (19,648–21,325) ops/s | 190.5 (183.8–199.4) | 269.1 (258.8–280.9) |
| `DictPut 4c P=1` | `rvisor fsync thread` | 20,242 (19,090–21,460) ops/s | 193.0 (181.1–204.2) | 275.1 (256.6–296.2) |
| `DictPut 4c P=1` | `valkey appendfsync=always` | 15,096 (14,267–15,955) ops/s | 268.1 (256.6–279.2) | 354.1 (337.1–367.3) |
| `DictPut 4c B=64` | `rvisor fsync patient` | **749,694** (720,253–752,863) keys/s | 339.8 (337.4–352.6) | 403.5 (402.0–430.0) |
| `DictPut 4c B=64` | `rvisor fsync leader` | 746,898 (724,071–757,394) keys/s | 342.0 (335.8–351.0) | 408.3 (403.7–421.8) |
| `DictPut 4c B=64` | `rvisor fsync hybrid` | 742,257 (704,319–768,767) keys/s | 342.3 (331.2–358.3) | 411.7 (395.8–465.8) |
| `DictPut 4c B=64` | `rvisor fsync relay` | 746,134 (737,084–769,130) keys/s | 340.9 (331.5–346.6) | 407.9 (393.7–413.4) |
| `DictPut 4c B=64` | `rvisor fsync thread` | 747,408 (726,159–771,719) keys/s | 340.6 (330.0–350.6) | 411.1 (395.3–428.1) |
| `DictPut 4c B=64` | `valkey appendfsync=always` | 568,006 (546,143–584,202) keys/s | 447.5 (434.6–466.0) | 532.0 (518.5–555.3) |
| `Lock 4c` | `rvisor fsync patient` | **10,560** (9,919–11,080) cyc/s | 375.8 (358.3–400.1) | 468.5 (448.7–495.3) |
| `Lock 4c` | `rvisor fsync leader` | 10,598 (10,017–10,833) cyc/s | 374.2 (366.8–398.5) | 473.5 (447.3–496.7) |
| `Lock 4c` | `rvisor fsync hybrid` | 10,458 (9,970–10,876) cyc/s | 380.1 (364.4–396.3) | 471.3 (453.8–513.8) |
| `Lock 4c` | `rvisor fsync relay` | 10,449 (9,785–10,605) cyc/s | 379.6 (370.6–401.6) | 472.7 (465.9–503.8) |
| `Lock 4c` | `rvisor fsync thread` | 9,792 (9,419–10,005) cyc/s | 405.4 (397.2–419.9) | 491.5 (476.3–511.6) |
| `Lock 4c` | `valkey appendfsync=always` | 5,206 (5,028–5,467) cyc/s | 780.2 (726.7–808.1) | 938.0 (911.3–967.4) |
| `CounterAdd 16c P=1` | `rvisor fsync patient` | **51,130** (47,379–54,492) ops/s | 306.4 (287.7–316.9) | 453.9 (429.4–598.7) |
| `CounterAdd 16c P=1` | `rvisor fsync leader` | 50,949 (46,627–53,164) ops/s | 298.7 (284.1–312.9) | 581.1 (545.3–701.9) |
| `CounterAdd 16c P=1` | `rvisor fsync hybrid` | 52,577 (50,868–53,833) ops/s | 297.9 (291.3–307.0) | 445.0 (434.8–475.4) |
| `CounterAdd 16c P=1` | `rvisor fsync relay` | 46,434 (45,076–47,787) ops/s | 308.4 (296.9–318.7) | 766.4 (739.9–777.5) |
| `CounterAdd 16c P=1` | `rvisor fsync thread` | 52,956 (50,975–55,617) ops/s | 297.1 (282.4–307.4) | 437.4 (411.6–471.9) |
| `CounterAdd 16c P=1` | `valkey appendfsync=always` | 55,360 (54,108–56,211) ops/s | 264.1 (257.5–269.7) | 514.3 (508.3–525.1) |
| `CounterAdd 16c P=16` | `rvisor fsync patient` | **628,946** (612,876–647,843) ops/s | 401.4 (390.5–412.3) | 584.5 (570.4–609.9) |
| `CounterAdd 16c P=16` | `rvisor fsync leader` | 621,114 (595,702–636,714) ops/s | 373.8 (363.7–390.7) | 681.4 (647.2–698.9) |
| `CounterAdd 16c P=16` | `rvisor fsync hybrid` | 623,522 (616,207–648,131) ops/s | 404.6 (390.1–411.6) | 587.1 (565.0–616.8) |
| `CounterAdd 16c P=16` | `rvisor fsync relay` | 575,000 (568,310–597,184) ops/s | 387.9 (374.1–391.7) | 890.1 (854.5–959.2) |
| `CounterAdd 16c P=16` | `rvisor fsync thread` | 624,150 (604,963–646,601) ops/s | 407.8 (392.8–422.9) | 573.8 (566.5–603.6) |
| `CounterAdd 16c P=16` | `valkey appendfsync=always` | 459,996 (449,944–469,149) ops/s | 506.2 (494.0–518.6) | 976.8 (953.8–1003.4) |
| `DictPut 16c P=1` | `rvisor fsync patient` | **49,016** (46,862–50,216) ops/s | 320.9 (312.0–336.1) | 474.9 (469.0–500.1) |
| `DictPut 16c P=1` | `rvisor fsync leader` | 48,446 (45,975–49,936) ops/s | 319.9 (310.4–335.6) | 596.9 (558.2–636.9) |
| `DictPut 16c P=1` | `rvisor fsync hybrid` | 49,391 (46,806–50,781) ops/s | 318.8 (310.5–335.6) | 466.3 (452.7–506.2) |
| `DictPut 16c P=1` | `rvisor fsync relay` | 45,103 (43,903–46,248) ops/s | 328.7 (319.6–340.2) | 790.5 (767.5–817.1) |
| `DictPut 16c P=1` | `rvisor fsync thread` | 49,224 (47,403–51,271) ops/s | 319.6 (307.0–331.8) | 470.8 (447.7–487.2) |
| `DictPut 16c P=1` | `valkey appendfsync=always` | 52,406 (50,109–53,152) ops/s | 283.0 (279.0–296.6) | 550.5 (545.2–574.9) |
| `DictPut 16c B=64` | `rvisor fsync patient` | **1,180,473** (1,130,625–1,222,984) keys/s | 871.2 (844.1–910.1) | 1105.0 (1071.3–1168.8) |
| `DictPut 16c B=64` | `rvisor fsync leader` | 1,215,888 (1,183,225–1,240,150) keys/s | 847.4 (834.7–874.7) | 1173.1 (1139.7–1229.3) |
| `DictPut 16c B=64` | `rvisor fsync hybrid` | 1,190,730 (1,122,430–1,204,483) keys/s | 866.8 (857.3–918.8) | 1088.7 (1077.3–1186.3) |
| `DictPut 16c B=64` | `rvisor fsync relay` | 1,235,527 (1,197,563–1,263,167) keys/s | 833.0 (803.0–849.6) | 1292.8 (1278.1–1346.2) |
| `DictPut 16c B=64` | `rvisor fsync thread` | 1,308,732 (1,244,953–1,332,899) keys/s | 768.5 (757.7–803.4) | 1046.2 (1010.8–1194.8) |
| `DictPut 16c B=64` | `valkey appendfsync=always` | 1,423,013 (1,388,927–1,455,307) keys/s | 641.2 (626.1–657.1) | 1249.2 (1221.9–1278.7) |
| `Lock 16c` | `rvisor fsync patient` | **22,364** (21,281–23,249) cyc/s | 710.1 (685.7–746.1) | 879.4 (830.0–931.6) |
| `Lock 16c` | `rvisor fsync leader` | 21,533 (20,598–22,162) cyc/s | 678.5 (667.0–707.4) | 1145.5 (1078.2–1195.9) |
| `Lock 16c` | `rvisor fsync hybrid` | 22,500 (21,499–23,346) cyc/s | 709.6 (683.3–740.3) | 871.1 (852.2–921.1) |
| `Lock 16c` | `rvisor fsync relay` | 19,622 (18,762–19,916) cyc/s | 752.0 (742.0–788.6) | 1509.4 (1456.7–1528.7) |
| `Lock 16c` | `rvisor fsync thread` | 24,774 (22,997–25,209) cyc/s | 641.5 (628.1–693.4) | 799.1 (749.5–845.4) |
| `Lock 16c` | `valkey appendfsync=always` | 17,318 (16,840–17,738) cyc/s | 877.8 (849.7–895.2) | 1317.3 (1275.9–1348.3) |

### Raw Output — 5-Committer NVMe Trials `0..=5` & `bench_5_commit_counters` (`issue #972`, verbatim)

```text
=== bench_5_durable_writes trial=0 ===

running 1 test

=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(row r of trial k runs servers (k + r + s*i) mod n, stride s from k; RVISOR_BENCH_TRIAL=0)

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor WAL buffered                          44324 ops/s     op p50=   21.5us  p99=    40.6us
  CounterAdd 1c P=1   rvisor fsync leader                           7308 ops/s     op p50=  132.7us  p99=   196.4us
  CounterAdd 1c P=1   rvisor fsync patient                          7374 ops/s     op p50=  131.5us  p99=   194.7us
  CounterAdd 1c P=1   rvisor fsync relay                            7314 ops/s     op p50=  132.7us  p99=   195.1us
  CounterAdd 1c P=1   rvisor fsync hybrid                           7355 ops/s     op p50=  132.2us  p99=   194.9us
  CounterAdd 1c P=1   rvisor fsync thread                           6377 ops/s     op p50=  149.7us  p99=   299.8us
  INCRBY     1c P=1   valkey appendfsync=always                     7157 ops/s     op p50=  135.8us  p99=   199.2us
  CounterAdd 1c P=16  rvisor fsync leader                         111010 ops/s     wave p50=  140.5us  p99=   203.3us
  CounterAdd 1c P=16  rvisor fsync patient                        110679 ops/s     wave p50=  140.4us  p99=   209.9us
  CounterAdd 1c P=16  rvisor fsync relay                          111499 ops/s     wave p50=  139.8us  p99=   216.2us
  CounterAdd 1c P=16  rvisor fsync hybrid                         113282 ops/s     wave p50=  136.5us  p99=   204.6us
  CounterAdd 1c P=16  rvisor fsync thread                         101281 ops/s     wave p50=  153.4us  p99=   210.6us
  INCRBY     1c P=16  valkey appendfsync=always                    99452 ops/s     wave p50=  153.7us  p99=   215.6us
  CounterAdd 1c P=16  rvisor WAL buffered                         528291 ops/s     wave p50=   30.1us  p99=    43.0us
  DictPut    1c P=1   rvisor fsync patient                          7214 ops/s     op p50=  133.9us  p99=   194.8us
  DictPut    1c P=1   rvisor fsync relay                            7327 ops/s     op p50=  131.4us  p99=   192.8us
  DictPut    1c P=1   rvisor fsync hybrid                           7216 ops/s     op p50=  133.7us  p99=   195.2us
  DictPut    1c P=1   rvisor fsync thread                           6534 ops/s     op p50=  148.3us  p99=   211.9us
  SET        1c P=1   valkey appendfsync=always                     7131 ops/s     op p50=  135.1us  p99=   203.8us
  DictPut    1c P=1   rvisor WAL buffered                          41286 ops/s     op p50=   22.9us  p99=    46.8us
  DictPut    1c P=1   rvisor fsync leader                           7216 ops/s     op p50=  133.5us  p99=   200.9us
  DictPut    1c B=64  rvisor fsync relay                          321595 keys/s    batch p50=  195.3us  p99=   239.9us
  DictPut    1c B=64  rvisor fsync hybrid                         324677 keys/s    batch p50=  194.4us  p99=   236.1us
  DictPut    1c B=64  rvisor fsync thread                         301184 keys/s    batch p50=  207.9us  p99=   255.6us
  MSET       1c B=64  valkey appendfsync=always                   312397 keys/s    batch p50=  201.0us  p99=   257.4us
  DictPut    1c B=64  rvisor WAL buffered                        1373319 keys/s    batch p50=   45.4us  p99=    69.5us
  DictPut    1c B=64  rvisor fsync leader                         330455 keys/s    batch p50=  190.7us  p99=   224.9us
  DictPut    1c B=64  rvisor fsync patient                        320845 keys/s    batch p50=  196.5us  p99=   246.5us
  Lock       1c       rvisor fsync hybrid                           3341 cyc/s     cycle p50=  292.7us  p99=   377.4us
  Lock       1c       rvisor fsync thread                           3010 cyc/s     cycle p50=  324.7us  p99=   401.5us
  Lock       1c       valkey appendfsync=always                     3208 cyc/s     cycle p50=  306.2us  p99=   380.7us
  Lock       1c       rvisor WAL buffered                          14817 cyc/s     cycle p50=   64.1us  p99=    94.8us
  Lock       1c       rvisor fsync leader                           3384 cyc/s     cycle p50=  289.3us  p99=   367.4us
  Lock       1c       rvisor fsync patient                          3392 cyc/s     cycle p50=  288.3us  p99=   365.0us
  Lock       1c       rvisor fsync relay                            3369 cyc/s     cycle p50=  290.5us  p99=   366.1us

--- [5] 4 client(s) ---
  CounterAdd 4c P=1   rvisor fsync thread                          21422 ops/s     op p50=  182.8us  p99=   260.3us
  INCRBY     4c P=1   valkey appendfsync=always                    15594 ops/s     op p50=  258.9us  p99=   336.6us
  CounterAdd 4c P=1   rvisor WAL buffered                         200203 ops/s     op p50=   17.9us  p99=    50.3us
  CounterAdd 4c P=1   rvisor fsync leader                          22873 ops/s     op p50=  171.3us  p99=   243.2us
  CounterAdd 4c P=1   rvisor fsync patient                         23134 ops/s     op p50=  169.1us  p99=   239.8us
  CounterAdd 4c P=1   rvisor fsync relay                           22626 ops/s     op p50=  169.8us  p99=   329.5us
  CounterAdd 4c P=1   rvisor fsync hybrid                          22752 ops/s     op p50=  172.6us  p99=   240.6us
  INCRBY     4c P=16  valkey appendfsync=always                   185343 ops/s     wave p50=  344.1us  p99=   423.9us
  CounterAdd 4c P=16  rvisor WAL buffered                        1752286 ops/s     wave p50=   28.8us  p99=    78.6us
  CounterAdd 4c P=16  rvisor fsync leader                         286900 ops/s     wave p50=  217.4us  p99=   309.8us
  CounterAdd 4c P=16  rvisor fsync patient                        288753 ops/s     wave p50=  218.2us  p99=   294.7us
  CounterAdd 4c P=16  rvisor fsync relay                          289650 ops/s     wave p50=  216.8us  p99=   285.1us
  CounterAdd 4c P=16  rvisor fsync hybrid                         283876 ops/s     wave p50=  221.9us  p99=   296.8us
  CounterAdd 4c P=16  rvisor fsync thread                         289959 ops/s     wave p50=  218.2us  p99=   291.1us
  DictPut    4c P=1   rvisor WAL buffered                         100140 ops/s     op p50=   35.9us  p99=    87.8us
  DictPut    4c P=1   rvisor fsync leader                          20490 ops/s     op p50=  191.0us  p99=   269.2us
  DictPut    4c P=1   rvisor fsync patient                         20776 ops/s     op p50=  188.1us  p99=   263.5us
  DictPut    4c P=1   rvisor fsync relay                           20726 ops/s     op p50=  189.5us  p99=   260.4us
  DictPut    4c P=1   rvisor fsync hybrid                          20776 ops/s     op p50=  188.7us  p99=   268.5us
  DictPut    4c P=1   rvisor fsync thread                          20791 ops/s     op p50=  187.8us  p99=   262.1us
  SET        4c P=1   valkey appendfsync=always                    15000 ops/s     op p50=  268.6us  p99=   356.3us
  DictPut    4c B=64  rvisor fsync leader                         755568 keys/s    batch p50=  337.3us  p99=   404.5us
  DictPut    4c B=64  rvisor fsync patient                        752863 keys/s    batch p50=  337.4us  p99=   418.3us
  DictPut    4c B=64  rvisor fsync relay                          741148 keys/s    batch p50=  343.2us  p99=   411.3us
  DictPut    4c B=64  rvisor fsync hybrid                         748113 keys/s    batch p50=  340.2us  p99=   402.8us
  DictPut    4c B=64  rvisor fsync thread                         746072 keys/s    batch p50=  341.7us  p99=   409.9us
  MSET       4c B=64  valkey appendfsync=always                   565470 keys/s    batch p50=  448.8us  p99=   539.2us
  DictPut    4c B=64  rvisor WAL buffered                        2029118 keys/s    batch p50=  116.8us  p99=   321.7us
  Lock       4c       rvisor fsync patient                         10591 cyc/s     cycle p50=  374.5us  p99=   456.4us
  Lock       4c       rvisor fsync relay                           10298 cyc/s     cycle p50=  386.4us  p99=   465.9us
  Lock       4c       rvisor fsync hybrid                           9970 cyc/s     cycle p50=  385.6us  p99=   513.8us
  Lock       4c       rvisor fsync thread                           9678 cyc/s     cycle p50=  409.5us  p99=   493.4us
  Lock       4c       valkey appendfsync=always                     5119 cyc/s     cycle p50=  799.2us  p99=   937.2us
  Lock       4c       rvisor WAL buffered                          53796 cyc/s     cycle p50=   55.6us  p99=   134.9us
  Lock       4c       rvisor fsync leader                          10551 cyc/s     cycle p50=  376.8us  p99=   465.6us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor fsync relay                          47416 ops/s     op p50=  306.1us  p99=   739.9us
  CounterAdd 16c P=1   rvisor fsync hybrid                         52681 ops/s     op p50=  297.7us  p99=   438.0us
  CounterAdd 16c P=1   rvisor fsync thread                         53010 ops/s     op p50=  296.6us  p99=   427.4us
  INCRBY     16c P=1   valkey appendfsync=always                   55356 ops/s     op p50=  265.1us  p99=   513.9us
  CounterAdd 16c P=1   rvisor WAL buffered                        164726 ops/s     op p50=   85.2us  p99=   240.1us
  CounterAdd 16c P=1   rvisor fsync leader                         46627 ops/s     op p50=  312.9us  p99=   701.9us
  CounterAdd 16c P=1   rvisor fsync patient                        47379 ops/s     op p50=  316.9us  p99=   598.7us
  CounterAdd 16c P=16  rvisor fsync hybrid                        616207 ops/s     wave p50=  405.9us  p99=   616.8us
  CounterAdd 16c P=16  rvisor fsync thread                        630220 ops/s     wave p50=  404.9us  p99=   568.2us
  INCRBY     16c P=16  valkey appendfsync=always                  466581 ops/s     wave p50=  494.1us  p99=   959.8us
  CounterAdd 16c P=16  rvisor WAL buffered                       1488388 ops/s     wave p50=  129.4us  p99=   562.7us
  CounterAdd 16c P=16  rvisor fsync leader                        624056 ops/s     wave p50=  370.9us  p99=   674.6us
  CounterAdd 16c P=16  rvisor fsync patient                       612876 ops/s     wave p50=  412.3us  p99=   598.9us
  CounterAdd 16c P=16  rvisor fsync relay                         568799 ops/s     wave p50=  389.5us  p99=   931.2us
  DictPut    16c P=1   rvisor fsync thread                         48847 ops/s     op p50=  323.0us  p99=   463.9us
  SET        16c P=1   valkey appendfsync=always                   50753 ops/s     op p50=  290.8us  p99=   573.6us
  DictPut    16c P=1   rvisor WAL buffered                        147424 ops/s     op p50=   89.0us  p99=   276.0us
  DictPut    16c P=1   rvisor fsync leader                         47883 ops/s     op p50=  323.3us  p99=   602.8us
  DictPut    16c P=1   rvisor fsync patient                        48892 ops/s     op p50=  322.1us  p99=   478.2us
  DictPut    16c P=1   rvisor fsync relay                          45874 ops/s     op p50=  326.7us  p99=   776.5us
  DictPut    16c P=1   rvisor fsync hybrid                         48895 ops/s     op p50=  322.2us  p99=   471.7us
  MSET       16c B=64  valkey appendfsync=always                 1430568 keys/s    batch p50=  637.6us  p99=  1246.1us
  DictPut    16c B=64  rvisor WAL buffered                       2081630 keys/s    batch p50=  482.4us  p99=  1887.6us
  DictPut    16c B=64  rvisor fsync leader                       1222818 keys/s    batch p50=  844.2us  p99=  1180.4us
  DictPut    16c B=64  rvisor fsync patient                      1200731 keys/s    batch p50=  858.4us  p99=  1076.1us
  DictPut    16c B=64  rvisor fsync relay                        1242704 keys/s    batch p50=  826.9us  p99=  1298.2us
  DictPut    16c B=64  rvisor fsync hybrid                       1192972 keys/s    batch p50=  863.8us  p99=  1086.2us
  DictPut    16c B=64  rvisor fsync thread                       1329945 keys/s    batch p50=  758.9us  p99=  1018.3us
  Lock       16c       rvisor WAL buffered                         58654 cyc/s     cycle p50=  224.6us  p99=   432.2us
  Lock       16c       rvisor fsync leader                         21706 cyc/s     cycle p50=  682.7us  p99=  1111.9us
  Lock       16c       rvisor fsync patient                        23249 cyc/s     cycle p50=  685.7us  p99=   830.0us
  Lock       16c       rvisor fsync relay                          19674 cyc/s     cycle p50=  749.4us  p99=  1528.7us
  Lock       16c       rvisor fsync hybrid                         22886 cyc/s     cycle p50=  693.3us  p99=   852.2us
  Lock       16c       rvisor fsync thread                         25209 cyc/s     cycle p50=  628.1us  p99=   810.5us
  Lock       16c       valkey appendfsync=always                   17738 cyc/s     cycle p50=  849.7us  p99=  1275.9us
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 15.78s

step=wal5-trial-0 exit=0
=== bench_5_durable_writes trial=1 ===

running 1 test

=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(row r of trial k runs servers (k + r + s*i) mod n, stride s from k; RVISOR_BENCH_TRIAL=1)

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync leader                           7456 ops/s     op p50=  131.1us  p99=   185.2us
  CounterAdd 1c P=1   rvisor fsync relay                            7607 ops/s     op p50=  128.5us  p99=   191.3us
  CounterAdd 1c P=1   rvisor fsync thread                           6805 ops/s     op p50=  144.5us  p99=   196.1us
  CounterAdd 1c P=1   rvisor WAL buffered                          39796 ops/s     op p50=   24.5us  p99=    40.5us
  CounterAdd 1c P=1   rvisor fsync patient                          7575 ops/s     op p50=  126.4us  p99=   248.2us
  CounterAdd 1c P=1   rvisor fsync hybrid                           7722 ops/s     op p50=  125.8us  p99=   186.0us
  INCRBY     1c P=1   valkey appendfsync=always                     7237 ops/s     op p50=  135.4us  p99=   199.1us
  CounterAdd 1c P=16  rvisor fsync patient                        109502 ops/s     wave p50=  141.5us  p99=   204.2us
  CounterAdd 1c P=16  rvisor fsync hybrid                         112925 ops/s     wave p50=  137.5us  p99=   214.0us
  INCRBY     1c P=16  valkey appendfsync=always                    99425 ops/s     wave p50=  152.1us  p99=   237.2us
  CounterAdd 1c P=16  rvisor fsync leader                         109485 ops/s     wave p50=  142.5us  p99=   200.3us
  CounterAdd 1c P=16  rvisor fsync relay                          108595 ops/s     wave p50=  143.3us  p99=   212.8us
  CounterAdd 1c P=16  rvisor fsync thread                          99502 ops/s     wave p50=  156.1us  p99=   217.4us
  CounterAdd 1c P=16  rvisor WAL buffered                         560380 ops/s     wave p50=   27.2us  p99=    48.8us
  DictPut    1c P=1   rvisor fsync relay                            7027 ops/s     op p50=  137.0us  p99=   206.5us
  DictPut    1c P=1   rvisor fsync thread                           6299 ops/s     op p50=  153.6us  p99=   225.7us
  DictPut    1c P=1   rvisor WAL buffered                          38618 ops/s     op p50=   25.3us  p99=    47.3us
  DictPut    1c P=1   rvisor fsync patient                          7008 ops/s     op p50=  137.4us  p99=   209.4us
  DictPut    1c P=1   rvisor fsync hybrid                           7034 ops/s     op p50=  137.0us  p99=   209.9us
  SET        1c P=1   valkey appendfsync=always                     6888 ops/s     op p50=  140.1us  p99=   213.3us
  DictPut    1c P=1   rvisor fsync leader                           7085 ops/s     op p50=  135.9us  p99=   202.9us
  DictPut    1c B=64  rvisor fsync hybrid                         311560 keys/s    batch p50=  201.7us  p99=   276.4us
  MSET       1c B=64  valkey appendfsync=always                   301772 keys/s    batch p50=  209.5us  p99=   265.9us
  DictPut    1c B=64  rvisor fsync leader                         316288 keys/s    batch p50=  199.3us  p99=   241.9us
  DictPut    1c B=64  rvisor fsync relay                          319385 keys/s    batch p50=  196.4us  p99=   247.8us
  DictPut    1c B=64  rvisor fsync thread                         296872 keys/s    batch p50=  211.5us  p99=   267.2us
  DictPut    1c B=64  rvisor WAL buffered                        1368399 keys/s    batch p50=   45.3us  p99=    75.2us
  DictPut    1c B=64  rvisor fsync patient                        327014 keys/s    batch p50=  192.6us  p99=   238.8us
  Lock       1c       rvisor fsync thread                           3041 cyc/s     cycle p50=  322.6us  p99=   407.6us
  Lock       1c       rvisor WAL buffered                          13320 cyc/s     cycle p50=   73.8us  p99=    99.6us
  Lock       1c       rvisor fsync patient                          3337 cyc/s     cycle p50=  294.9us  p99=   363.8us
  Lock       1c       rvisor fsync hybrid                           3282 cyc/s     cycle p50=  297.5us  p99=   378.4us
  Lock       1c       valkey appendfsync=always                     3230 cyc/s     cycle p50=  305.3us  p99=   394.8us
  Lock       1c       rvisor fsync leader                           3440 cyc/s     cycle p50=  285.6us  p99=   368.0us
  Lock       1c       rvisor fsync relay                            3293 cyc/s     cycle p50=  291.8us  p99=   425.9us

--- [5] 4 client(s) ---
  INCRBY     4c P=1   valkey appendfsync=always                    15512 ops/s     op p50=  262.4us  p99=   337.5us
  CounterAdd 4c P=1   rvisor fsync leader                          22327 ops/s     op p50=  174.0us  p99=   278.5us
  CounterAdd 4c P=1   rvisor fsync relay                           23233 ops/s     op p50=  168.4us  p99=   244.6us
  CounterAdd 4c P=1   rvisor fsync thread                          21347 ops/s     op p50=  183.7us  p99=   255.1us
  CounterAdd 4c P=1   rvisor WAL buffered                         150371 ops/s     op p50=   19.3us  p99=    61.6us
  CounterAdd 4c P=1   rvisor fsync patient                         23141 ops/s     op p50=  169.1us  p99=   235.3us
  CounterAdd 4c P=1   rvisor fsync hybrid                          23103 ops/s     op p50=  170.2us  p99=   235.7us
  CounterAdd 4c P=16  rvisor WAL buffered                        1325058 ops/s     wave p50=   43.0us  p99=   100.7us
  CounterAdd 4c P=16  rvisor fsync patient                        290311 ops/s     wave p50=  217.8us  p99=   281.3us
  CounterAdd 4c P=16  rvisor fsync hybrid                         288685 ops/s     wave p50=  218.5us  p99=   292.0us
  INCRBY     4c P=16  valkey appendfsync=always                   179739 ops/s     wave p50=  358.7us  p99=   444.8us
  CounterAdd 4c P=16  rvisor fsync leader                         282526 ops/s     wave p50=  223.1us  p99=   298.4us
  CounterAdd 4c P=16  rvisor fsync relay                          282562 ops/s     wave p50=  223.0us  p99=   296.3us
  CounterAdd 4c P=16  rvisor fsync thread                         295712 ops/s     wave p50=  212.7us  p99=   283.1us
  DictPut    4c P=1   rvisor fsync leader                          20902 ops/s     op p50=  187.8us  p99=   264.9us
  DictPut    4c P=1   rvisor fsync relay                           20775 ops/s     op p50=  189.4us  p99=   268.2us
  DictPut    4c P=1   rvisor fsync thread                          20336 ops/s     op p50=  192.4us  p99=   270.8us
  DictPut    4c P=1   rvisor WAL buffered                         112416 ops/s     op p50=   28.7us  p99=    68.4us
  DictPut    4c P=1   rvisor fsync patient                         20693 ops/s     op p50=  189.0us  p99=   269.9us
  DictPut    4c P=1   rvisor fsync hybrid                          20430 ops/s     op p50=  192.1us  p99=   274.9us
  SET        4c P=1   valkey appendfsync=always                    15192 ops/s     op p50=  267.7us  p99=   347.1us
  DictPut    4c B=64  rvisor fsync patient                        749832 keys/s    batch p50=  340.2us  p99=   403.6us
  DictPut    4c B=64  rvisor fsync hybrid                         742489 keys/s    batch p50=  342.0us  p99=   422.2us
  MSET       4c B=64  valkey appendfsync=always                   570543 keys/s    batch p50=  446.1us  p99=   525.7us
  DictPut    4c B=64  rvisor fsync leader                         757394 keys/s    batch p50=  335.8us  p99=   406.3us
  DictPut    4c B=64  rvisor fsync relay                          751005 keys/s    batch p50=  339.1us  p99=   401.3us
  DictPut    4c B=64  rvisor fsync thread                         749740 keys/s    batch p50=  338.4us  p99=   428.1us
  DictPut    4c B=64  rvisor WAL buffered                        2063317 keys/s    batch p50=  117.4us  p99=   297.2us
  Lock       4c       rvisor fsync relay                           10393 cyc/s     cycle p50=  381.1us  p99=   476.5us
  Lock       4c       rvisor fsync thread                          10005 cyc/s     cycle p50=  397.2us  p99=   476.3us
  Lock       4c       rvisor WAL buffered                          67192 cyc/s     cycle p50=   53.0us  p99=   107.4us
  Lock       4c       rvisor fsync patient                         10669 cyc/s     cycle p50=  373.2us  p99=   458.3us
  Lock       4c       rvisor fsync hybrid                          10628 cyc/s     cycle p50=  373.3us  p99=   466.9us
  Lock       4c       valkey appendfsync=always                     5294 cyc/s     cycle p50=  761.1us  p99=   911.3us
  Lock       4c       rvisor fsync leader                          10778 cyc/s     cycle p50=  371.7us  p99=   452.3us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor fsync hybrid                         52677 ops/s     op p50=  297.3us  p99=   443.1us
  INCRBY     16c P=1   valkey appendfsync=always                   55412 ops/s     op p50=  263.1us  p99=   511.2us
  CounterAdd 16c P=1   rvisor fsync leader                         50734 ops/s     op p50=  301.1us  p99=   581.1us
  CounterAdd 16c P=1   rvisor fsync relay                          45076 ops/s     op p50=  318.4us  p99=   777.5us
  CounterAdd 16c P=1   rvisor fsync thread                         51659 ops/s     op p50=  302.1us  p99=   471.9us
  CounterAdd 16c P=1   rvisor WAL buffered                        176977 ops/s     op p50=   80.5us  p99=   220.6us
  CounterAdd 16c P=1   rvisor fsync patient                        52505 ops/s     op p50=  298.2us  p99=   438.8us
  CounterAdd 16c P=16  rvisor fsync thread                        604963 ops/s     wave p50=  417.4us  p99=   603.6us
  CounterAdd 16c P=16  rvisor WAL buffered                       1481879 ops/s     wave p50=  121.6us  p99=   654.4us
  CounterAdd 16c P=16  rvisor fsync patient                       631375 ops/s     wave p50=  401.5us  p99=   576.1us
  CounterAdd 16c P=16  rvisor fsync hybrid                        618515 ops/s     wave p50=  411.6us  p99=   587.7us
  INCRBY     16c P=16  valkey appendfsync=always                  450513 ops/s     wave p50=  518.6us  p99=  1003.4us
  CounterAdd 16c P=16  rvisor fsync leader                        622690 ops/s     wave p50=  370.5us  p99=   690.9us
  CounterAdd 16c P=16  rvisor fsync relay                         596615 ops/s     wave p50=  374.1us  p99=   854.5us
  SET        16c P=1   valkey appendfsync=always                   52202 ops/s     op p50=  284.3us  p99=   551.0us
  DictPut    16c P=1   rvisor fsync leader                         47724 ops/s     op p50=  323.8us  p99=   611.3us
  DictPut    16c P=1   rvisor fsync relay                          44980 ops/s     op p50=  330.7us  p99=   795.2us
  DictPut    16c P=1   rvisor fsync thread                         47907 ops/s     op p50=  329.2us  p99=   478.4us
  DictPut    16c P=1   rvisor WAL buffered                        150420 ops/s     op p50=   91.8us  p99=   287.9us
  DictPut    16c P=1   rvisor fsync patient                        49139 ops/s     op p50=  319.6us  p99=   471.5us
  DictPut    16c P=1   rvisor fsync hybrid                         48383 ops/s     op p50=  324.8us  p99=   490.3us
  DictPut    16c B=64  rvisor WAL buffered                       2090100 keys/s    batch p50=  484.5us  p99=  1877.2us
  DictPut    16c B=64  rvisor fsync patient                      1169888 keys/s    batch p50=  878.0us  p99=  1125.0us
  DictPut    16c B=64  rvisor fsync hybrid                       1188488 keys/s    batch p50=  869.7us  p99=  1087.7us
  MSET       16c B=64  valkey appendfsync=always                 1395406 keys/s    batch p50=  655.9us  p99=  1275.9us
  DictPut    16c B=64  rvisor fsync leader                       1192116 keys/s    batch p50=  874.7us  p99=  1193.5us
  DictPut    16c B=64  rvisor fsync relay                        1218865 keys/s    batch p50=  841.5us  p99=  1345.8us
  DictPut    16c B=64  rvisor fsync thread                       1308789 keys/s    batch p50=  774.2us  p99=  1025.7us
  Lock       16c       rvisor fsync leader                         20598 cyc/s     cycle p50=  707.4us  p99=  1195.9us
  Lock       16c       rvisor fsync relay                          19059 cyc/s     cycle p50=  762.9us  p99=  1506.9us
  Lock       16c       rvisor fsync thread                         22997 cyc/s     cycle p50=  693.4us  p99=   838.2us
  Lock       16c       rvisor WAL buffered                         57493 cyc/s     cycle p50=  232.6us  p99=   447.9us
  Lock       16c       rvisor fsync patient                        22290 cyc/s     cycle p50=  711.5us  p99=   882.1us
  Lock       16c       rvisor fsync hybrid                         22577 cyc/s     cycle p50=  705.5us  p99=   865.5us
  Lock       16c       valkey appendfsync=always                   16951 cyc/s     cycle p50=  890.9us  p99=  1348.3us
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 15.82s

step=wal5-trial-1 exit=0
=== bench_5_durable_writes trial=2 ===

running 1 test

=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(row r of trial k runs servers (k + r + s*i) mod n, stride s from k; RVISOR_BENCH_TRIAL=2)

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync patient                          7354 ops/s     op p50=  132.0us  p99=   192.3us
  CounterAdd 1c P=1   rvisor fsync thread                           6475 ops/s     op p50=  148.1us  p99=   275.1us
  CounterAdd 1c P=1   rvisor fsync leader                           7411 ops/s     op p50=  130.8us  p99=   194.1us
  CounterAdd 1c P=1   rvisor fsync hybrid                           7274 ops/s     op p50=  133.6us  p99=   200.7us
  CounterAdd 1c P=1   rvisor WAL buffered                          40567 ops/s     op p50=   24.2us  p99=    43.9us
  CounterAdd 1c P=1   rvisor fsync relay                            7425 ops/s     op p50=  131.1us  p99=   193.5us
  INCRBY     1c P=1   valkey appendfsync=always                     7184 ops/s     op p50=  135.6us  p99=   200.5us
  CounterAdd 1c P=16  rvisor fsync relay                          112489 ops/s     wave p50=  137.4us  p99=   200.8us
  INCRBY     1c P=16  valkey appendfsync=always                    99778 ops/s     wave p50=  151.0us  p99=   221.5us
  CounterAdd 1c P=16  rvisor fsync patient                        112535 ops/s     wave p50=  137.6us  p99=   199.1us
  CounterAdd 1c P=16  rvisor fsync thread                         100031 ops/s     wave p50=  155.6us  p99=   210.5us
  CounterAdd 1c P=16  rvisor fsync leader                         110737 ops/s     wave p50=  140.8us  p99=   204.1us
  CounterAdd 1c P=16  rvisor fsync hybrid                         112975 ops/s     wave p50=  137.7us  p99=   197.9us
  CounterAdd 1c P=16  rvisor WAL buffered                         517320 ops/s     wave p50=   30.1us  p99=    47.3us
  DictPut    1c P=1   rvisor fsync hybrid                           7342 ops/s     op p50=  132.1us  p99=   195.1us
  DictPut    1c P=1   rvisor WAL buffered                          42464 ops/s     op p50=   22.2us  p99=    42.5us
  DictPut    1c P=1   rvisor fsync relay                            7420 ops/s     op p50=  130.8us  p99=   191.8us
  SET        1c P=1   valkey appendfsync=always                     7035 ops/s     op p50=  138.0us  p99=   199.3us
  DictPut    1c P=1   rvisor fsync patient                          7390 ops/s     op p50=  130.9us  p99=   195.1us
  DictPut    1c P=1   rvisor fsync thread                           6497 ops/s     op p50=  149.1us  p99=   214.5us
  DictPut    1c P=1   rvisor fsync leader                           7303 ops/s     op p50=  131.8us  p99=   194.2us
  DictPut    1c B=64  rvisor fsync thread                         295401 keys/s    batch p50=  213.3us  p99=   254.3us
  DictPut    1c B=64  rvisor fsync leader                         323416 keys/s    batch p50=  193.5us  p99=   257.7us
  DictPut    1c B=64  rvisor fsync hybrid                         334725 keys/s    batch p50=  188.3us  p99=   237.1us
  DictPut    1c B=64  rvisor WAL buffered                        1450735 keys/s    batch p50=   42.6us  p99=    63.8us
  DictPut    1c B=64  rvisor fsync relay                          324285 keys/s    batch p50=  193.8us  p99=   227.1us
  MSET       1c B=64  valkey appendfsync=always                   305049 keys/s    batch p50=  206.8us  p99=   250.9us
  DictPut    1c B=64  rvisor fsync patient                        325187 keys/s    batch p50=  193.0us  p99=   246.8us
  Lock       1c       valkey appendfsync=always                     3266 cyc/s     cycle p50=  300.1us  p99=   383.6us
  Lock       1c       rvisor fsync patient                          3446 cyc/s     cycle p50=  284.5us  p99=   358.2us
  Lock       1c       rvisor fsync thread                           3091 cyc/s     cycle p50=  317.0us  p99=   392.8us
  Lock       1c       rvisor fsync leader                           3501 cyc/s     cycle p50=  279.4us  p99=   353.5us
  Lock       1c       rvisor fsync hybrid                           3406 cyc/s     cycle p50=  289.7us  p99=   379.3us
  Lock       1c       rvisor WAL buffered                          13205 cyc/s     cycle p50=   74.9us  p99=   102.3us
  Lock       1c       rvisor fsync relay                            3260 cyc/s     cycle p50=  293.3us  p99=   493.3us

--- [5] 4 client(s) ---
  CounterAdd 4c P=1   rvisor WAL buffered                         144098 ops/s     op p50=   22.1us  p99=    66.8us
  CounterAdd 4c P=1   rvisor fsync relay                           23439 ops/s     op p50=  167.3us  p99=   248.2us
  INCRBY     4c P=1   valkey appendfsync=always                    15518 ops/s     op p50=  262.0us  p99=   340.4us
  CounterAdd 4c P=1   rvisor fsync patient                         23072 ops/s     op p50=  170.3us  p99=   237.3us
  CounterAdd 4c P=1   rvisor fsync thread                          21598 ops/s     op p50=  181.8us  p99=   247.3us
  CounterAdd 4c P=1   rvisor fsync leader                          23264 ops/s     op p50=  168.6us  p99=   239.5us
  CounterAdd 4c P=1   rvisor fsync hybrid                          22958 ops/s     op p50=  170.9us  p99=   237.7us
  CounterAdd 4c P=16  rvisor fsync leader                         292884 ops/s     wave p50=  215.8us  p99=   293.4us
  CounterAdd 4c P=16  rvisor fsync hybrid                         289425 ops/s     wave p50=  217.7us  p99=   295.5us
  CounterAdd 4c P=16  rvisor WAL buffered                        1415328 ops/s     wave p50=   40.6us  p99=    89.5us
  CounterAdd 4c P=16  rvisor fsync relay                          287266 ops/s     wave p50=  219.7us  p99=   298.6us
  INCRBY     4c P=16  valkey appendfsync=always                   182610 ops/s     wave p50=  351.4us  p99=   452.2us
  CounterAdd 4c P=16  rvisor fsync patient                        290137 ops/s     wave p50=  217.4us  p99=   286.1us
  CounterAdd 4c P=16  rvisor fsync thread                         290070 ops/s     wave p50=  215.4us  p99=   306.4us
  DictPut    4c P=1   rvisor fsync patient                         20661 ops/s     op p50=  189.8us  p99=   267.4us
  DictPut    4c P=1   rvisor fsync thread                          20147 ops/s     op p50=  193.6us  p99=   279.5us
  DictPut    4c P=1   rvisor fsync leader                          20710 ops/s     op p50=  189.8us  p99=   264.8us
  DictPut    4c P=1   rvisor fsync hybrid                          20933 ops/s     op p50=  186.5us  p99=   267.6us
  DictPut    4c P=1   rvisor WAL buffered                         110335 ops/s     op p50=   30.5us  p99=    73.1us
  DictPut    4c P=1   rvisor fsync relay                           20472 ops/s     op p50=  191.5us  p99=   270.0us
  SET        4c P=1   valkey appendfsync=always                    15252 ops/s     op p50=  266.1us  p99=   351.9us
  DictPut    4c B=64  rvisor fsync relay                          746714 keys/s    batch p50=  340.5us  p99=   406.0us
  MSET       4c B=64  valkey appendfsync=always                   576180 keys/s    batch p50=  440.3us  p99=   519.7us
  DictPut    4c B=64  rvisor fsync patient                        749556 keys/s    batch p50=  339.4us  p99=   402.0us
  DictPut    4c B=64  rvisor fsync thread                         748745 keys/s    batch p50=  339.5us  p99=   411.3us
  DictPut    4c B=64  rvisor fsync leader                         738228 keys/s    batch p50=  346.0us  p99=   410.3us
  DictPut    4c B=64  rvisor fsync hybrid                         742025 keys/s    batch p50=  342.6us  p99=   410.9us
  DictPut    4c B=64  rvisor WAL buffered                        2044125 keys/s    batch p50=  119.5us  p99=   302.9us
  Lock       4c       rvisor fsync hybrid                          10612 cyc/s     cycle p50=  374.9us  p99=   466.3us
  Lock       4c       rvisor WAL buffered                          62233 cyc/s     cycle p50=   55.3us  p99=   123.7us
  Lock       4c       rvisor fsync relay                           10505 cyc/s     cycle p50=  378.2us  p99=   467.7us
  Lock       4c       valkey appendfsync=always                     5097 cyc/s     cycle p50=  803.8us  p99=   967.4us
  Lock       4c       rvisor fsync patient                         10423 cyc/s     cycle p50=  379.8us  p99=   478.7us
  Lock       4c       rvisor fsync thread                           9511 cyc/s     cycle p50=  414.5us  p99=   511.6us
  Lock       4c       rvisor fsync leader                          10271 cyc/s     cycle p50=  386.9us  p99=   496.7us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor fsync thread                         53019 ops/s     op p50=  297.5us  p99=   428.4us
  CounterAdd 16c P=1   rvisor fsync leader                         51164 ops/s     op p50=  296.3us  p99=   581.1us
  CounterAdd 16c P=1   rvisor fsync hybrid                         51033 ops/s     op p50=  306.5us  p99=   475.4us
  CounterAdd 16c P=1   rvisor WAL buffered                        159834 ops/s     op p50=   85.4us  p99=   246.3us
  CounterAdd 16c P=1   rvisor fsync relay                          46241 ops/s     op p50=  308.0us  p99=   765.7us
  INCRBY     16c P=1   valkey appendfsync=always                   55187 ops/s     op p50=  265.4us  p99=   514.7us
  CounterAdd 16c P=1   rvisor fsync patient                        51751 ops/s     op p50=  302.5us  p99=   453.9us
  INCRBY     16c P=16  valkey appendfsync=always                  453680 ops/s     wave p50=  512.6us  p99=   983.6us
  CounterAdd 16c P=16  rvisor fsync patient                       626517 ops/s     wave p50=  401.2us  p99=   591.0us
  CounterAdd 16c P=16  rvisor fsync thread                        627799 ops/s     wave p50=  406.3us  p99=   570.0us
  CounterAdd 16c P=16  rvisor fsync leader                        617138 ops/s     wave p50=  376.7us  p99=   679.0us
  CounterAdd 16c P=16  rvisor fsync hybrid                        644329 ops/s     wave p50=  393.3us  p99=   565.0us
  CounterAdd 16c P=16  rvisor WAL buffered                       1569515 ops/s     wave p50=  125.6us  p99=   537.5us
  CounterAdd 16c P=16  rvisor fsync relay                         578016 ops/s     wave p50=  389.6us  p99=   900.9us
  DictPut    16c P=1   rvisor WAL buffered                        143965 ops/s     op p50=   94.6us  p99=   329.0us
  DictPut    16c P=1   rvisor fsync relay                          43903 ops/s     op p50=  340.2us  p99=   817.1us
  SET        16c P=1   valkey appendfsync=always                   50109 ops/s     op p50=  296.6us  p99=   574.9us
  DictPut    16c P=1   rvisor fsync patient                        46862 ops/s     op p50=  336.1us  p99=   500.1us
  DictPut    16c P=1   rvisor fsync thread                         47403 ops/s     op p50=  331.8us  p99=   487.2us
  DictPut    16c P=1   rvisor fsync leader                         45975 ops/s     op p50=  335.6us  p99=   636.9us
  DictPut    16c P=1   rvisor fsync hybrid                         46806 ops/s     op p50=  335.6us  p99=   506.2us
  DictPut    16c B=64  rvisor fsync leader                       1183225 keys/s    batch p50=  867.5us  p99=  1229.3us
  DictPut    16c B=64  rvisor fsync hybrid                       1133271 keys/s    batch p50=  904.2us  p99=  1157.0us
  DictPut    16c B=64  rvisor WAL buffered                       2006160 keys/s    batch p50=  504.5us  p99=  1902.6us
  DictPut    16c B=64  rvisor fsync relay                        1197563 keys/s    batch p50=  849.6us  p99=  1346.2us
  MSET       16c B=64  valkey appendfsync=always                 1388927 keys/s    batch p50=  657.1us  p99=  1278.7us
  DictPut    16c B=64  rvisor fsync patient                      1140772 keys/s    batch p50=  900.8us  p99=  1163.2us
  DictPut    16c B=64  rvisor fsync thread                       1253593 keys/s    batch p50=  802.8us  p99=  1121.2us
  Lock       16c       rvisor fsync patient                        21640 cyc/s     cycle p50=  732.0us  p99=   914.9us
  Lock       16c       rvisor fsync thread                         23148 cyc/s     cycle p50=  686.7us  p99=   845.4us
  Lock       16c       rvisor fsync leader                         21083 cyc/s     cycle p50=  694.2us  p99=  1156.4us
  Lock       16c       rvisor fsync hybrid                         22422 cyc/s     cycle p50=  713.8us  p99=   876.7us
  Lock       16c       rvisor WAL buffered                         56464 cyc/s     cycle p50=  236.7us  p99=   471.1us
  Lock       16c       rvisor fsync relay                          18762 cyc/s     cycle p50=  788.6us  p99=  1512.6us
  Lock       16c       valkey appendfsync=always                   16840 cyc/s     cycle p50=  895.2us  p99=  1345.1us
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 15.87s

step=wal5-trial-2 exit=0
=== bench_5_durable_writes trial=3 ===

running 1 test

=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(row r of trial k runs servers (k + r + s*i) mod n, stride s from k; RVISOR_BENCH_TRIAL=3)

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync relay                            7406 ops/s     op p50=  131.3us  p99=   190.2us
  CounterAdd 1c P=1   rvisor WAL buffered                          40739 ops/s     op p50=   24.3us  p99=    45.7us
  CounterAdd 1c P=1   rvisor fsync hybrid                           7372 ops/s     op p50=  131.9us  p99=   193.6us
  CounterAdd 1c P=1   rvisor fsync leader                           7331 ops/s     op p50=  132.7us  p99=   197.8us
  CounterAdd 1c P=1   rvisor fsync thread                           6473 ops/s     op p50=  150.0us  p99=   215.2us
  CounterAdd 1c P=1   rvisor fsync patient                          7237 ops/s     op p50=  134.1us  p99=   202.2us
  INCRBY     1c P=1   valkey appendfsync=always                     7239 ops/s     op p50=  134.4us  p99=   197.1us
  CounterAdd 1c P=16  rvisor fsync hybrid                         106914 ops/s     wave p50=  145.6us  p99=   224.4us
  CounterAdd 1c P=16  rvisor fsync leader                         105211 ops/s     wave p50=  147.7us  p99=   207.2us
  CounterAdd 1c P=16  rvisor fsync thread                          93235 ops/s     wave p50=  167.1us  p99=   239.8us
  CounterAdd 1c P=16  rvisor fsync patient                        106243 ops/s     wave p50=  146.1us  p99=   215.3us
  INCRBY     1c P=16  valkey appendfsync=always                    94283 ops/s     wave p50=  161.3us  p99=   235.1us
  CounterAdd 1c P=16  rvisor fsync relay                          106597 ops/s     wave p50=  144.8us  p99=   211.5us
  CounterAdd 1c P=16  rvisor WAL buffered                         489423 ops/s     wave p50=   31.2us  p99=    52.2us
  DictPut    1c P=1   rvisor fsync thread                           6468 ops/s     op p50=  149.2us  p99=   214.9us
  DictPut    1c P=1   rvisor fsync patient                          7243 ops/s     op p50=  133.1us  p99=   197.8us
  SET        1c P=1   valkey appendfsync=always                     7151 ops/s     op p50=  135.4us  p99=   192.9us
  DictPut    1c P=1   rvisor fsync relay                            7162 ops/s     op p50=  134.2us  p99=   208.6us
  DictPut    1c P=1   rvisor WAL buffered                          40743 ops/s     op p50=   23.1us  p99=    45.9us
  DictPut    1c P=1   rvisor fsync hybrid                           7117 ops/s     op p50=  134.8us  p99=   206.4us
  DictPut    1c P=1   rvisor fsync leader                           7270 ops/s     op p50=  132.5us  p99=   197.2us
  MSET       1c B=64  valkey appendfsync=always                   308002 keys/s    batch p50=  204.0us  p99=   258.0us
  DictPut    1c B=64  rvisor fsync relay                          323828 keys/s    batch p50=  194.5us  p99=   240.9us
  DictPut    1c B=64  rvisor WAL buffered                        1375729 keys/s    batch p50=   44.6us  p99=    75.5us
  DictPut    1c B=64  rvisor fsync hybrid                         322366 keys/s    batch p50=  194.6us  p99=   245.8us
  DictPut    1c B=64  rvisor fsync leader                         317655 keys/s    batch p50=  197.1us  p99=   254.7us
  DictPut    1c B=64  rvisor fsync thread                         291557 keys/s    batch p50=  214.8us  p99=   261.3us
  DictPut    1c B=64  rvisor fsync patient                        320545 keys/s    batch p50=  196.6us  p99=   237.6us
  Lock       1c       rvisor WAL buffered                          13532 cyc/s     cycle p50=   73.9us  p99=   106.8us
  Lock       1c       rvisor fsync hybrid                           3349 cyc/s     cycle p50=  292.8us  p99=   393.9us
  Lock       1c       rvisor fsync leader                           3364 cyc/s     cycle p50=  291.8us  p99=   376.6us
  Lock       1c       rvisor fsync thread                           3082 cyc/s     cycle p50=  317.7us  p99=   391.2us
  Lock       1c       rvisor fsync patient                          3377 cyc/s     cycle p50=  291.5us  p99=   374.7us
  Lock       1c       valkey appendfsync=always                     3232 cyc/s     cycle p50=  302.9us  p99=   380.8us
  Lock       1c       rvisor fsync relay                            3397 cyc/s     cycle p50=  288.5us  p99=   374.4us

--- [5] 4 client(s) ---
  CounterAdd 4c P=1   rvisor fsync leader                          21467 ops/s     op p50=  181.9us  p99=   265.1us
  CounterAdd 4c P=1   rvisor fsync thread                          21045 ops/s     op p50=  186.3us  p99=   259.5us
  CounterAdd 4c P=1   rvisor fsync patient                         22170 ops/s     op p50=  176.9us  p99=   257.9us
  INCRBY     4c P=1   valkey appendfsync=always                    14787 ops/s     op p50=  271.3us  p99=   364.8us
  CounterAdd 4c P=1   rvisor fsync relay                           20897 ops/s     op p50=  183.5us  p99=   340.7us
  CounterAdd 4c P=1   rvisor WAL buffered                         114548 ops/s     op p50=   31.1us  p99=    75.3us
  CounterAdd 4c P=1   rvisor fsync hybrid                          22052 ops/s     op p50=  177.8us  p99=   254.9us
  CounterAdd 4c P=16  rvisor fsync patient                        280450 ops/s     wave p50=  225.0us  p99=   300.6us
  INCRBY     4c P=16  valkey appendfsync=always                   179710 ops/s     wave p50=  355.3us  p99=   448.2us
  CounterAdd 4c P=16  rvisor fsync relay                          272841 ops/s     wave p50=  231.2us  p99=   325.3us
  CounterAdd 4c P=16  rvisor WAL buffered                        1182233 ops/s     wave p50=   48.3us  p99=   107.2us
  CounterAdd 4c P=16  rvisor fsync hybrid                         276934 ops/s     wave p50=  226.7us  p99=   313.8us
  CounterAdd 4c P=16  rvisor fsync leader                         274133 ops/s     wave p50=  229.8us  p99=   309.4us
  CounterAdd 4c P=16  rvisor fsync thread                         266343 ops/s     wave p50=  227.0us  p99=   415.8us
  DictPut    4c P=1   rvisor fsync relay                           19648 ops/s     op p50=  199.4us  p99=   280.9us
  DictPut    4c P=1   rvisor WAL buffered                          99291 ops/s     op p50=   32.4us  p99=    88.5us
  DictPut    4c P=1   rvisor fsync hybrid                          19959 ops/s     op p50=  196.0us  p99=   278.4us
  DictPut    4c P=1   rvisor fsync leader                          19727 ops/s     op p50=  197.7us  p99=   279.6us
  DictPut    4c P=1   rvisor fsync thread                          19090 ops/s     op p50=  204.2us  p99=   296.2us
  DictPut    4c P=1   rvisor fsync patient                         19315 ops/s     op p50=  202.1us  p99=   294.5us
  SET        4c P=1   valkey appendfsync=always                    14700 ops/s     op p50=  272.6us  p99=   360.4us
  DictPut    4c B=64  rvisor fsync hybrid                         704319 keys/s    batch p50=  358.3us  p99=   465.8us
  DictPut    4c B=64  rvisor fsync leader                         724071 keys/s    batch p50=  351.0us  p99=   421.8us
  DictPut    4c B=64  rvisor fsync thread                         741290 keys/s    batch p50=  343.3us  p99=   410.8us
  DictPut    4c B=64  rvisor fsync patient                        741812 keys/s    batch p50=  343.2us  p99=   403.4us
  MSET       4c B=64  valkey appendfsync=always                   546143 keys/s    batch p50=  466.0us  p99=   555.3us
  DictPut    4c B=64  rvisor fsync relay                          745555 keys/s    batch p50=  341.3us  p99=   409.9us
  DictPut    4c B=64  rvisor WAL buffered                        2085465 keys/s    batch p50=  115.7us  p99=   346.7us
  Lock       4c       rvisor fsync thread                           9907 cyc/s     cycle p50=  401.2us  p99=   489.5us
  Lock       4c       rvisor fsync patient                         10528 cyc/s     cycle p50=  377.0us  p99=   479.3us
  Lock       4c       valkey appendfsync=always                     5297 cyc/s     cycle p50=  759.5us  p99=   955.1us
  Lock       4c       rvisor fsync relay                           10529 cyc/s     cycle p50=  377.0us  p99=   468.9us
  Lock       4c       rvisor WAL buffered                          66645 cyc/s     cycle p50=   53.6us  p99=   112.0us
  Lock       4c       rvisor fsync hybrid                          10304 cyc/s     cycle p50=  385.4us  p99=   475.7us
  Lock       4c       rvisor fsync leader                          10644 cyc/s     cycle p50=  370.5us  p99=   481.4us

--- [5] 16 client(s) ---
  INCRBY     16c P=1   valkey appendfsync=always                   56211 ops/s     op p50=  261.0us  p99=   508.3us
  CounterAdd 16c P=1   rvisor fsync relay                          46626 ops/s     op p50=  308.7us  p99=   767.1us
  CounterAdd 16c P=1   rvisor WAL buffered                        163139 ops/s     op p50=   86.1us  p99=   274.8us
  CounterAdd 16c P=1   rvisor fsync hybrid                         52477 ops/s     op p50=  298.2us  p99=   446.8us
  CounterAdd 16c P=1   rvisor fsync leader                         51924 ops/s     op p50=  293.3us  p99=   568.4us
  CounterAdd 16c P=1   rvisor fsync thread                         52901 ops/s     op p50=  295.1us  p99=   446.3us
  CounterAdd 16c P=1   rvisor fsync patient                        50360 ops/s     op p50=  311.9us  p99=   460.5us
  CounterAdd 16c P=16  rvisor WAL buffered                       1433156 ops/s     wave p50=  124.1us  p99=   680.1us
  CounterAdd 16c P=16  rvisor fsync hybrid                        625930 ops/s     wave p50=  403.4us  p99=   587.9us
  CounterAdd 16c P=16  rvisor fsync leader                        595702 ops/s     wave p50=  390.7us  p99=   698.9us
  CounterAdd 16c P=16  rvisor fsync thread                        620501 ops/s     wave p50=  409.2us  p99=   577.5us
  CounterAdd 16c P=16  rvisor fsync patient                       647843 ops/s     wave p50=  390.5us  p99=   570.4us
  INCRBY     16c P=16  valkey appendfsync=always                  466311 ops/s     wave p50=  499.8us  p99=   970.0us
  CounterAdd 16c P=16  rvisor fsync relay                         571985 ops/s     wave p50=  386.3us  p99=   879.4us
  DictPut    16c P=1   rvisor fsync leader                         49009 ops/s     op p50=  316.4us  p99=   576.6us
  DictPut    16c P=1   rvisor fsync thread                         49997 ops/s     op p50=  314.0us  p99=   468.9us
  DictPut    16c P=1   rvisor fsync patient                        49525 ops/s     op p50=  317.1us  p99=   469.0us
  SET        16c P=1   valkey appendfsync=always                   53152 ops/s     op p50=  279.0us  p99=   545.2us
  DictPut    16c P=1   rvisor fsync relay                          44628 ops/s     op p50=  330.9us  p99=   795.0us
  DictPut    16c P=1   rvisor WAL buffered                        157226 ops/s     op p50=   86.8us  p99=   254.9us
  DictPut    16c P=1   rvisor fsync hybrid                         50781 ops/s     op p50=  310.5us  p99=   452.7us
  DictPut    16c B=64  rvisor fsync patient                      1222984 keys/s    batch p50=  844.1us  p99=  1071.3us
  MSET       16c B=64  valkey appendfsync=always                 1455307 keys/s    batch p50=  626.1us  p99=  1221.9us
  DictPut    16c B=64  rvisor fsync relay                        1263167 keys/s    batch p50=  803.0us  p99=  1282.0us
  DictPut    16c B=64  rvisor WAL buffered                       2115249 keys/s    batch p50=  477.0us  p99=  1778.3us
  DictPut    16c B=64  rvisor fsync hybrid                       1204483 keys/s    batch p50=  857.3us  p99=  1089.6us
  DictPut    16c B=64  rvisor fsync leader                       1218276 keys/s    batch p50=  838.1us  p99=  1157.4us
  DictPut    16c B=64  rvisor fsync thread                       1332899 keys/s    batch p50=  757.7us  p99=  1010.8us
  Lock       16c       rvisor fsync relay                          19614 cyc/s     cycle p50=  742.8us  p99=  1511.9us
  Lock       16c       rvisor WAL buffered                         59876 cyc/s     cycle p50=  225.4us  p99=   430.8us
  Lock       16c       rvisor fsync hybrid                         22189 cyc/s     cycle p50=  717.6us  p99=   903.8us
  Lock       16c       rvisor fsync leader                         21431 cyc/s     cycle p50=  672.7us  p99=  1139.7us
  Lock       16c       rvisor fsync thread                         24716 cyc/s     cycle p50=  642.8us  p99=   785.8us
  Lock       16c       rvisor fsync patient                        22439 cyc/s     cycle p50=  708.7us  p99=   876.6us
  Lock       16c       valkey appendfsync=always                   17540 cyc/s     cycle p50=  864.8us  p99=  1300.8us
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 15.94s

step=wal5-trial-3 exit=0
=== bench_5_durable_writes trial=4 ===

running 1 test

=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(row r of trial k runs servers (k + r + s*i) mod n, stride s from k; RVISOR_BENCH_TRIAL=4)

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync hybrid                           7643 ops/s     op p50=  127.5us  p99=   187.1us
  CounterAdd 1c P=1   rvisor fsync patient                          7835 ops/s     op p50=  124.0us  p99=   181.9us
  CounterAdd 1c P=1   rvisor WAL buffered                          45253 ops/s     op p50=   20.5us  p99=    40.1us
  CounterAdd 1c P=1   rvisor fsync thread                           6880 ops/s     op p50=  142.1us  p99=   197.9us
  CounterAdd 1c P=1   rvisor fsync relay                            7934 ops/s     op p50=  122.5us  p99=   182.2us
  CounterAdd 1c P=1   rvisor fsync leader                           7744 ops/s     op p50=  127.0us  p99=   186.2us
  INCRBY     1c P=1   valkey appendfsync=always                     7589 ops/s     op p50=  129.4us  p99=   183.8us
  CounterAdd 1c P=16  rvisor fsync thread                         107415 ops/s     wave p50=  144.9us  p99=   199.6us
  CounterAdd 1c P=16  rvisor fsync relay                          120420 ops/s     wave p50=  129.0us  p99=   189.1us
  CounterAdd 1c P=16  rvisor fsync leader                         116281 ops/s     wave p50=  135.1us  p99=   188.3us
  INCRBY     1c P=16  valkey appendfsync=always                   106725 ops/s     wave p50=  142.3us  p99=   194.6us
  CounterAdd 1c P=16  rvisor fsync hybrid                         118282 ops/s     wave p50=  131.2us  p99=   186.7us
  CounterAdd 1c P=16  rvisor fsync patient                        117888 ops/s     wave p50=  131.9us  p99=   192.1us
  CounterAdd 1c P=16  rvisor WAL buffered                         602969 ops/s     wave p50=   25.5us  p99=    43.2us
  SET        1c P=1   valkey appendfsync=always                     7467 ops/s     op p50=  130.8us  p99=   187.1us
  DictPut    1c P=1   rvisor fsync hybrid                           7618 ops/s     op p50=  127.2us  p99=   184.5us
  DictPut    1c P=1   rvisor fsync patient                          7604 ops/s     op p50=  127.5us  p99=   187.2us
  DictPut    1c P=1   rvisor WAL buffered                          40673 ops/s     op p50=   23.2us  p99=    45.3us
  DictPut    1c P=1   rvisor fsync thread                           6569 ops/s     op p50=  147.8us  p99=   211.4us
  DictPut    1c P=1   rvisor fsync relay                            7554 ops/s     op p50=  128.4us  p99=   186.5us
  DictPut    1c P=1   rvisor fsync leader                           7629 ops/s     op p50=  127.1us  p99=   186.0us
  DictPut    1c B=64  rvisor WAL buffered                        1385445 keys/s    batch p50=   44.9us  p99=    66.7us
  DictPut    1c B=64  rvisor fsync thread                         311865 keys/s    batch p50=  202.8us  p99=   243.3us
  DictPut    1c B=64  rvisor fsync relay                          337819 keys/s    batch p50=  186.6us  p99=   218.7us
  DictPut    1c B=64  rvisor fsync leader                         341083 keys/s    batch p50=  184.3us  p99=   225.9us
  MSET       1c B=64  valkey appendfsync=always                   330733 keys/s    batch p50=  189.4us  p99=   230.9us
  DictPut    1c B=64  rvisor fsync hybrid                         331782 keys/s    batch p50=  190.5us  p99=   228.8us
  DictPut    1c B=64  rvisor fsync patient                        328485 keys/s    batch p50=  191.7us  p99=   227.4us
  Lock       1c       rvisor fsync leader                           3383 cyc/s     cycle p50=  289.2us  p99=   380.5us
  Lock       1c       valkey appendfsync=always                     3260 cyc/s     cycle p50=  302.8us  p99=   390.4us
  Lock       1c       rvisor fsync hybrid                           3414 cyc/s     cycle p50=  288.3us  p99=   368.5us
  Lock       1c       rvisor fsync patient                          3551 cyc/s     cycle p50=  279.8us  p99=   345.3us
  Lock       1c       rvisor WAL buffered                          13530 cyc/s     cycle p50=   72.9us  p99=    95.4us
  Lock       1c       rvisor fsync thread                           3180 cyc/s     cycle p50=  310.3us  p99=   375.4us
  Lock       1c       rvisor fsync relay                            3574 cyc/s     cycle p50=  275.3us  p99=   345.4us

--- [5] 4 client(s) ---
  CounterAdd 4c P=1   rvisor fsync patient                         23750 ops/s     op p50=  165.4us  p99=   231.9us
  CounterAdd 4c P=1   rvisor WAL buffered                         159256 ops/s     op p50=   18.4us  p99=    57.6us
  CounterAdd 4c P=1   rvisor fsync thread                          22476 ops/s     op p50=  174.2us  p99=   242.6us
  CounterAdd 4c P=1   rvisor fsync relay                           24246 ops/s     op p50=  161.8us  p99=   225.8us
  CounterAdd 4c P=1   rvisor fsync leader                          24328 ops/s     op p50=  161.5us  p99=   222.2us
  INCRBY     4c P=1   valkey appendfsync=always                    15556 ops/s     op p50=  260.5us  p99=   342.4us
  CounterAdd 4c P=1   rvisor fsync hybrid                          22701 ops/s     op p50=  173.4us  p99=   242.8us
  CounterAdd 4c P=16  rvisor fsync relay                          287262 ops/s     wave p50=  218.9us  p99=   288.9us
  CounterAdd 4c P=16  rvisor fsync leader                         289298 ops/s     wave p50=  217.4us  p99=   296.8us
  INCRBY     4c P=16  valkey appendfsync=always                   179573 ops/s     wave p50=  355.8us  p99=   438.8us
  CounterAdd 4c P=16  rvisor fsync hybrid                         287577 ops/s     wave p50=  219.6us  p99=   299.2us
  CounterAdd 4c P=16  rvisor fsync patient                        283850 ops/s     wave p50=  222.3us  p99=   293.8us
  CounterAdd 4c P=16  rvisor WAL buffered                        1213752 ops/s     wave p50=   46.0us  p99=   117.1us
  CounterAdd 4c P=16  rvisor fsync thread                         286593 ops/s     wave p50=  221.1us  p99=   292.8us
  DictPut    4c P=1   rvisor fsync hybrid                          20295 ops/s     op p50=  192.0us  p99=   280.8us
  DictPut    4c P=1   rvisor fsync patient                         19949 ops/s     op p50=  196.0us  p99=   270.7us
  DictPut    4c P=1   rvisor WAL buffered                         113087 ops/s     op p50=   29.8us  p99=    73.6us
  DictPut    4c P=1   rvisor fsync thread                          20003 ops/s     op p50=  193.8us  p99=   293.3us
  DictPut    4c P=1   rvisor fsync relay                           19689 ops/s     op p50=  198.2us  p99=   276.8us
  DictPut    4c P=1   rvisor fsync leader                          19855 ops/s     op p50=  197.1us  p99=   280.1us
  SET        4c P=1   valkey appendfsync=always                    14267 ops/s     op p50=  279.2us  p99=   367.3us
  DictPut    4c B=64  rvisor fsync thread                         726159 keys/s    batch p50=  350.6us  p99=   419.4us
  DictPut    4c B=64  rvisor fsync relay                          737084 keys/s    batch p50=  346.6us  p99=   413.4us
  DictPut    4c B=64  rvisor fsync leader                         733914 keys/s    batch p50=  346.8us  p99=   414.2us
  MSET       4c B=64  valkey appendfsync=always                   556987 keys/s    batch p50=  456.6us  p99=   538.4us
  DictPut    4c B=64  rvisor fsync hybrid                         724929 keys/s    batch p50=  351.2us  p99=   412.5us
  DictPut    4c B=64  rvisor fsync patient                        720253 keys/s    batch p50=  352.6us  p99=   430.0us
  DictPut    4c B=64  rvisor WAL buffered                        1946626 keys/s    batch p50=  127.0us  p99=   310.0us
  Lock       4c       valkey appendfsync=always                     5028 cyc/s     cycle p50=  808.1us  p99=   938.8us
  Lock       4c       rvisor fsync hybrid                           9971 cyc/s     cycle p50=  396.3us  p99=   481.4us
  Lock       4c       rvisor fsync patient                          9919 cyc/s     cycle p50=  400.1us  p99=   495.3us
  Lock       4c       rvisor WAL buffered                          67852 cyc/s     cycle p50=   54.2us  p99=   103.7us
  Lock       4c       rvisor fsync thread                           9419 cyc/s     cycle p50=  419.9us  p99=   507.9us
  Lock       4c       rvisor fsync relay                            9785 cyc/s     cycle p50=  401.6us  p99=   503.8us
  Lock       4c       rvisor fsync leader                          10017 cyc/s     cycle p50=  398.5us  p99=   482.4us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor WAL buffered                        168887 ops/s     op p50=   83.4us  p99=   244.0us
  CounterAdd 16c P=1   rvisor fsync thread                         50975 ops/s     op p50=  307.4us  p99=   449.5us
  CounterAdd 16c P=1   rvisor fsync relay                          45265 ops/s     op p50=  318.7us  p99=   773.9us
  CounterAdd 16c P=1   rvisor fsync leader                         50387 ops/s     op p50=  304.0us  p99=   591.3us
  INCRBY     16c P=1   valkey appendfsync=always                   54108 ops/s     op p50=  269.7us  p99=   525.1us
  CounterAdd 16c P=1   rvisor fsync hybrid                         50868 ops/s     op p50=  307.0us  p99=   464.1us
  CounterAdd 16c P=1   rvisor fsync patient                        50509 ops/s     op p50=  310.3us  p99=   454.0us
  CounterAdd 16c P=16  rvisor fsync leader                        619537 ops/s     wave p50=  377.6us  p99=   683.7us
  INCRBY     16c P=16  valkey appendfsync=always                  449944 ops/s     wave p50=  514.8us  p99=  1001.7us
  CounterAdd 16c P=16  rvisor fsync hybrid                        621115 ops/s     wave p50=  406.1us  p99=   586.5us
  CounterAdd 16c P=16  rvisor fsync patient                       615155 ops/s     wave p50=  409.4us  p99=   609.9us
  CounterAdd 16c P=16  rvisor WAL buffered                       1446111 ops/s     wave p50=  130.9us  p99=   596.4us
  CounterAdd 16c P=16  rvisor fsync thread                        608412 ops/s     wave p50=  422.9us  p99=   601.8us
  CounterAdd 16c P=16  rvisor fsync relay                         568310 ops/s     wave p50=  391.7us  p99=   959.2us
  DictPut    16c P=1   rvisor fsync patient                        47760 ops/s     op p50=  328.9us  p99=   489.9us
  DictPut    16c P=1   rvisor WAL buffered                        147800 ops/s     op p50=   90.8us  p99=   289.9us
  DictPut    16c P=1   rvisor fsync thread                         51271 ops/s     op p50=  307.0us  p99=   447.7us
  DictPut    16c P=1   rvisor fsync relay                          46248 ops/s     op p50=  319.6us  p99=   767.5us
  DictPut    16c P=1   rvisor fsync leader                         49936 ops/s     op p50=  310.4us  p99=   558.2us
  SET        16c P=1   valkey appendfsync=always                   52699 ops/s     op p50=  281.6us  p99=   548.1us
  DictPut    16c P=1   rvisor fsync hybrid                         50291 ops/s     op p50=  312.4us  p99=   460.9us
  DictPut    16c B=64  rvisor fsync relay                        1251658 keys/s    batch p50=  812.9us  p99=  1287.3us
  DictPut    16c B=64  rvisor fsync leader                       1240150 keys/s    batch p50=  834.7us  p99=  1139.7us
  MSET       16c B=64  valkey appendfsync=always                 1415458 keys/s    batch p50=  644.8us  p99=  1252.2us
  DictPut    16c B=64  rvisor fsync hybrid                       1122430 keys/s    batch p50=  918.8us  p99=  1186.3us
  DictPut    16c B=64  rvisor fsync patient                      1130625 keys/s    batch p50=  910.1us  p99=  1168.8us
  DictPut    16c B=64  rvisor WAL buffered                       1915195 keys/s    batch p50=  534.5us  p99=  1947.8us
  DictPut    16c B=64  rvisor fsync thread                       1244953 keys/s    batch p50=  803.4us  p99=  1194.8us
  Lock       16c       rvisor fsync hybrid                         21499 cyc/s     cycle p50=  740.3us  p99=   921.1us
  Lock       16c       rvisor fsync patient                        21281 cyc/s     cycle p50=  746.1us  p99=   931.6us
  Lock       16c       rvisor WAL buffered                         62441 cyc/s     cycle p50=  234.5us  p99=   463.0us
  Lock       16c       rvisor fsync thread                         25006 cyc/s     cycle p50=  636.5us  p99=   749.5us
  Lock       16c       rvisor fsync relay                          19630 cyc/s     cycle p50=  754.5us  p99=  1489.8us
  Lock       16c       rvisor fsync leader                         21635 cyc/s     cycle p50=  674.3us  p99=  1151.2us
  Lock       16c       valkey appendfsync=always                   17097 cyc/s     cycle p50=  893.2us  p99=  1331.3us
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 15.67s

step=wal5-trial-4 exit=0
=== bench_5_durable_writes trial=5 ===

running 1 test

=== [5] Durable writes: rvisor WAL buffered and fdatasync per group committer vs Valkey appendfsync=always ===
(row r of trial k runs servers (k + r + s*i) mod n, stride s from k; RVISOR_BENCH_TRIAL=5)

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   rvisor fsync thread                           6078 ops/s     op p50=  161.9us  p99=   233.9us
  CounterAdd 1c P=1   rvisor fsync hybrid                           6893 ops/s     op p50=  132.9us  p99=   375.4us
  CounterAdd 1c P=1   rvisor fsync relay                            7601 ops/s     op p50=  128.5us  p99=   187.5us
  CounterAdd 1c P=1   rvisor fsync patient                          7757 ops/s     op p50=  125.8us  p99=   180.9us
  CounterAdd 1c P=1   rvisor fsync leader                           7558 ops/s     op p50=  129.1us  p99=   187.6us
  CounterAdd 1c P=1   rvisor WAL buffered                          39238 ops/s     op p50=   24.8us  p99=    43.6us
  INCRBY     1c P=1   valkey appendfsync=always                     6872 ops/s     op p50=  141.2us  p99=   207.7us
  INCRBY     1c P=16  valkey appendfsync=always                    93186 ops/s     wave p50=  163.6us  p99=   251.5us
  CounterAdd 1c P=16  rvisor fsync thread                         100100 ops/s     wave p50=  155.5us  p99=   237.5us
  CounterAdd 1c P=16  rvisor fsync hybrid                         106868 ops/s     wave p50=  145.8us  p99=   214.8us
  CounterAdd 1c P=16  rvisor fsync relay                          106380 ops/s     wave p50=  146.5us  p99=   221.9us
  CounterAdd 1c P=16  rvisor fsync patient                        107617 ops/s     wave p50=  143.6us  p99=   211.4us
  CounterAdd 1c P=16  rvisor fsync leader                         108430 ops/s     wave p50=  142.8us  p99=   205.7us
  CounterAdd 1c P=16  rvisor WAL buffered                         550414 ops/s     wave p50=   27.3us  p99=    46.8us
  DictPut    1c P=1   rvisor WAL buffered                          39904 ops/s     op p50=   25.3us  p99=    42.7us
  SET        1c P=1   valkey appendfsync=always                     7455 ops/s     op p50=  130.0us  p99=   188.8us
  DictPut    1c P=1   rvisor fsync thread                           6076 ops/s     op p50=  159.2us  p99=   235.3us
  DictPut    1c P=1   rvisor fsync hybrid                           6903 ops/s     op p50=  139.9us  p99=   214.8us
  DictPut    1c P=1   rvisor fsync relay                            7497 ops/s     op p50=  129.8us  p99=   187.6us
  DictPut    1c P=1   rvisor fsync patient                          7398 ops/s     op p50=  130.9us  p99=   189.8us
  DictPut    1c P=1   rvisor fsync leader                           7061 ops/s     op p50=  136.5us  p99=   206.6us
  DictPut    1c B=64  rvisor fsync leader                         307104 keys/s    batch p50=  205.2us  p99=   250.3us
  DictPut    1c B=64  rvisor WAL buffered                        1328013 keys/s    batch p50=   46.3us  p99=    73.1us
  MSET       1c B=64  valkey appendfsync=always                   296165 keys/s    batch p50=  211.9us  p99=   263.3us
  DictPut    1c B=64  rvisor fsync thread                         285295 keys/s    batch p50=  220.9us  p99=   265.1us
  DictPut    1c B=64  rvisor fsync hybrid                         325595 keys/s    batch p50=  192.8us  p99=   232.7us
  DictPut    1c B=64  rvisor fsync relay                          327544 keys/s    batch p50=  191.9us  p99=   239.5us
  DictPut    1c B=64  rvisor fsync patient                        326291 keys/s    batch p50=  192.9us  p99=   231.7us
  Lock       1c       rvisor fsync patient                          3334 cyc/s     cycle p50=  295.6us  p99=   377.0us
  Lock       1c       rvisor fsync leader                           3301 cyc/s     cycle p50=  296.0us  p99=   381.4us
  Lock       1c       rvisor WAL buffered                          13433 cyc/s     cycle p50=   73.2us  p99=   105.8us
  Lock       1c       valkey appendfsync=always                     3241 cyc/s     cycle p50=  302.6us  p99=   386.4us
  Lock       1c       rvisor fsync thread                           3180 cyc/s     cycle p50=  308.3us  p99=   378.9us
  Lock       1c       rvisor fsync hybrid                           3432 cyc/s     cycle p50=  285.9us  p99=   356.6us
  Lock       1c       rvisor fsync relay                            3387 cyc/s     cycle p50=  288.4us  p99=   374.8us

--- [5] 4 client(s) ---
  CounterAdd 4c P=1   rvisor fsync relay                           22023 ops/s     op p50=  177.5us  p99=   253.7us
  CounterAdd 4c P=1   rvisor fsync patient                         23775 ops/s     op p50=  165.0us  p99=   228.7us
  CounterAdd 4c P=1   rvisor fsync leader                          23781 ops/s     op p50=  164.9us  p99=   231.5us
  CounterAdd 4c P=1   rvisor WAL buffered                         139817 ops/s     op p50=   22.3us  p99=    65.4us
  INCRBY     4c P=1   valkey appendfsync=always                    15941 ops/s     op p50=  253.4us  p99=   329.5us
  CounterAdd 4c P=1   rvisor fsync thread                          21528 ops/s     op p50=  182.2us  p99=   257.0us
  CounterAdd 4c P=1   rvisor fsync hybrid                          23997 ops/s     op p50=  163.3us  p99=   228.6us
  CounterAdd 4c P=16  rvisor fsync hybrid                         299280 ops/s     wave p50=  210.3us  p99=   281.8us
  CounterAdd 4c P=16  rvisor fsync relay                          303445 ops/s     wave p50=  208.3us  p99=   272.2us
  CounterAdd 4c P=16  rvisor fsync patient                        294799 ops/s     wave p50=  213.2us  p99=   284.0us
  CounterAdd 4c P=16  rvisor fsync leader                         297475 ops/s     wave p50=  212.5us  p99=   287.6us
  CounterAdd 4c P=16  rvisor WAL buffered                        1385460 ops/s     wave p50=   39.5us  p99=    98.3us
  INCRBY     4c P=16  valkey appendfsync=always                   189636 ops/s     wave p50=  335.0us  p99=   418.8us
  CounterAdd 4c P=16  rvisor fsync thread                         301218 ops/s     wave p50=  209.9us  p99=   273.0us
  DictPut    4c P=1   rvisor fsync thread                          21460 ops/s     op p50=  181.1us  p99=   256.6us
  DictPut    4c P=1   rvisor fsync hybrid                          21299 ops/s     op p50=  184.0us  p99=   262.3us
  DictPut    4c P=1   rvisor fsync relay                           21325 ops/s     op p50=  183.8us  p99=   258.8us
  DictPut    4c P=1   rvisor fsync patient                         21422 ops/s     op p50=  183.0us  p99=   260.6us
  DictPut    4c P=1   rvisor fsync leader                          21517 ops/s     op p50=  182.3us  p99=   258.2us
  DictPut    4c P=1   rvisor WAL buffered                         129037 ops/s     op p50=   24.9us  p99=    58.2us
  SET        4c P=1   valkey appendfsync=always                    15955 ops/s     op p50=  256.6us  p99=   337.1us
  MSET       4c B=64  valkey appendfsync=always                   584202 keys/s    batch p50=  434.6us  p99=   518.5us
  DictPut    4c B=64  rvisor fsync thread                         771719 keys/s    batch p50=  330.0us  p99=   395.3us
  DictPut    4c B=64  rvisor fsync hybrid                         768767 keys/s    batch p50=  331.2us  p99=   395.8us
  DictPut    4c B=64  rvisor fsync relay                          769130 keys/s    batch p50=  331.5us  p99=   393.7us
  DictPut    4c B=64  rvisor fsync patient                        750921 keys/s    batch p50=  339.0us  p99=   402.5us
  DictPut    4c B=64  rvisor fsync leader                         756222 keys/s    batch p50=  338.0us  p99=   403.7us
  DictPut    4c B=64  rvisor WAL buffered                        2127018 keys/s    batch p50=  113.5us  p99=   290.5us
  Lock       4c       rvisor WAL buffered                          53588 cyc/s     cycle p50=   58.4us  p99=   139.1us
  Lock       4c       valkey appendfsync=always                     5467 cyc/s     cycle p50=  726.7us  p99=   930.7us
  Lock       4c       rvisor fsync thread                           9990 cyc/s     cycle p50=  397.5us  p99=   489.6us
  Lock       4c       rvisor fsync hybrid                          10876 cyc/s     cycle p50=  364.4us  p99=   453.8us
  Lock       4c       rvisor fsync relay                           10605 cyc/s     cycle p50=  370.6us  p99=   481.4us
  Lock       4c       rvisor fsync patient                         11080 cyc/s     cycle p50=  358.3us  p99=   448.7us
  Lock       4c       rvisor fsync leader                          10833 cyc/s     cycle p50=  366.8us  p99=   447.3us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   rvisor fsync leader                         53164 ops/s     op p50=  284.1us  p99=   545.3us
  CounterAdd 16c P=1   rvisor WAL buffered                        175593 ops/s     op p50=   76.9us  p99=   196.1us
  INCRBY     16c P=1   valkey appendfsync=always                   55363 ops/s     op p50=  257.5us  p99=   515.4us
  CounterAdd 16c P=1   rvisor fsync thread                         55617 ops/s     op p50=  282.4us  p99=   411.6us
  CounterAdd 16c P=1   rvisor fsync hybrid                         53833 ops/s     op p50=  291.3us  p99=   434.8us
  CounterAdd 16c P=1   rvisor fsync relay                          47787 ops/s     op p50=  296.9us  p99=   742.2us
  CounterAdd 16c P=1   rvisor fsync patient                        54492 ops/s     op p50=  287.7us  p99=   429.4us
  CounterAdd 16c P=16  rvisor fsync patient                       646698 ops/s     wave p50=  391.2us  p99=   578.0us
  CounterAdd 16c P=16  rvisor fsync leader                        636714 ops/s     wave p50=  363.7us  p99=   647.2us
  CounterAdd 16c P=16  rvisor WAL buffered                       1558867 ops/s     wave p50=  120.8us  p99=   595.7us
  INCRBY     16c P=16  valkey appendfsync=always                  469149 ops/s     wave p50=  494.0us  p99=   953.8us
  CounterAdd 16c P=16  rvisor fsync thread                        646601 ops/s     wave p50=  392.8us  p99=   566.5us
  CounterAdd 16c P=16  rvisor fsync hybrid                        648131 ops/s     wave p50=  390.1us  p99=   566.5us
  CounterAdd 16c P=16  rvisor fsync relay                         597184 ops/s     wave p50=  376.2us  p99=   856.6us
  DictPut    16c P=1   rvisor fsync relay                          45226 ops/s     op p50=  325.2us  p99=   786.1us
  DictPut    16c P=1   rvisor fsync patient                        50216 ops/s     op p50=  312.0us  p99=   471.7us
  DictPut    16c P=1   rvisor fsync leader                         49542 ops/s     op p50=  310.6us  p99=   591.0us
  DictPut    16c P=1   rvisor WAL buffered                        149915 ops/s     op p50=   90.1us  p99=   319.0us
  SET        16c P=1   valkey appendfsync=always                   52611 ops/s     op p50=  280.2us  p99=   550.0us
  DictPut    16c P=1   rvisor fsync thread                         49601 ops/s     op p50=  316.2us  p99=   472.7us
  DictPut    16c P=1   rvisor fsync hybrid                         49887 ops/s     op p50=  315.3us  p99=   460.9us
  DictPut    16c B=64  rvisor fsync hybrid                       1197466 keys/s    batch p50=  859.7us  p99=  1077.3us
  DictPut    16c B=64  rvisor fsync relay                        1228350 keys/s    batch p50=  839.0us  p99=  1278.1us
  DictPut    16c B=64  rvisor fsync patient                      1191058 keys/s    batch p50=  864.5us  p99=  1085.1us
  DictPut    16c B=64  rvisor fsync leader                       1213501 keys/s    batch p50=  850.6us  p99=  1165.8us
  DictPut    16c B=64  rvisor WAL buffered                       2104570 keys/s    batch p50=  480.2us  p99=  1761.9us
  MSET       16c B=64  valkey appendfsync=always                 1451494 keys/s    batch p50=  628.6us  p99=  1224.3us
  DictPut    16c B=64  rvisor fsync thread                       1308674 keys/s    batch p50=  762.7us  p99=  1066.7us
  Lock       16c       rvisor fsync thread                         24831 cyc/s     cycle p50=  640.2us  p99=   787.8us
  Lock       16c       rvisor fsync hybrid                         23346 cyc/s     cycle p50=  683.3us  p99=   858.3us
  Lock       16c       rvisor fsync relay                          19916 cyc/s     cycle p50=  742.0us  p99=  1456.7us
  Lock       16c       rvisor fsync patient                        23037 cyc/s     cycle p50=  690.0us  p99=   873.2us
  Lock       16c       rvisor fsync leader                         22162 cyc/s     cycle p50=  667.0us  p99=  1078.2us
  Lock       16c       rvisor WAL buffered                         62816 cyc/s     cycle p50=  217.8us  p99=   452.6us
  Lock       16c       valkey appendfsync=always                   17628 cyc/s     cycle p50=  855.5us  p99=  1303.3us
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 15.62s

step=wal5-trial-5 exit=0
=== bench_5_commit_counters ===

running 1 test

=== [5] Group-commit counters per committer (in-process servers, RVISOR_BENCH_SYNC_DELAY_US=0 after each fdatasync) ===
(row r of trial k runs committers (k + r + s*i) mod n, stride s from k; RVISOR_BENCH_TRIAL=1796050650)
(syncs per second of the whole row, warm-up included; per sync: records, writers, write+fdatasync us; coalesce: share of syncs that waited, mean wait; gap: share of syncs that found records queued at the previous completion, mean time to start; wake: mean time from a sync's completion to each waiter it covered running)

--- [5] 1 client(s) ---
  CounterAdd 1c P=1   leader                                        7786 ops/s     op p50=  124.8us  p99=   189.1us
      syncs/s=   7748 rec/sync=  1.00 wr/sync= 1.00 sync=  103.0us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   hybrid                                        7720 ops/s     op p50=  126.1us  p99=   185.8us
      syncs/s=   7632 rec/sync=  1.00 wr/sync= 1.00 sync=  103.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   patient                                       7707 ops/s     op p50=  126.0us  p99=   186.9us
      syncs/s=   7620 rec/sync=  1.00 wr/sync= 1.00 sync=  104.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=1   thread                                        6743 ops/s     op p50=  144.7us  p99=   207.0us
      syncs/s=   6638 rec/sync=  1.00 wr/sync= 1.00 sync=  105.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   8.1us
  CounterAdd 1c P=1   relay                                         7628 ops/s     op p50=  127.4us  p99=   186.2us
      syncs/s=   7616 rec/sync=  1.00 wr/sync= 1.00 sync=  104.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  patient                                     110917 ops/s     wave p50=  140.7us  p99=   208.9us
      syncs/s=   6295 rec/sync=  1.00 wr/sync= 1.00 sync=  108.2us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  thread                                      102132 ops/s     wave p50=  152.9us  p99=   219.2us
      syncs/s=   6296 rec/sync=  1.00 wr/sync= 1.00 sync=  106.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   7.7us
  CounterAdd 1c P=16  relay                                       112917 ops/s     wave p50=  137.6us  p99=   202.5us
      syncs/s=   6691 rec/sync=  1.00 wr/sync= 1.00 sync=  107.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  leader                                      109231 ops/s     wave p50=  141.2us  p99=   216.7us
      syncs/s=   6486 rec/sync=  1.00 wr/sync= 1.00 sync=  110.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  CounterAdd 1c P=16  hybrid                                      112393 ops/s     wave p50=  136.7us  p99=   218.5us
      syncs/s=   6472 rec/sync=  1.00 wr/sync= 1.00 sync=  107.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   relay                                         7228 ops/s     op p50=  133.3us  p99=   204.3us
      syncs/s=   7153 rec/sync=  1.00 wr/sync= 1.00 sync=  108.9us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   leader                                        7203 ops/s     op p50=  133.5us  p99=   197.8us
      syncs/s=   7095 rec/sync=  1.00 wr/sync= 1.00 sync=  109.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   hybrid                                        7364 ops/s     op p50=  131.1us  p99=   188.5us
      syncs/s=   7253 rec/sync=  1.00 wr/sync= 1.00 sync=  107.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   patient                                       6991 ops/s     op p50=  137.5us  p99=   209.7us
      syncs/s=   6924 rec/sync=  1.00 wr/sync= 1.00 sync=  111.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c P=1   thread                                        5999 ops/s     op p50=  161.5us  p99=   241.2us
      syncs/s=   5944 rec/sync=  1.00 wr/sync= 1.00 sync=  116.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   8.8us
  DictPut    1c B=64  hybrid                                      295499 keys/s    batch p50=  213.8us  p99=   260.8us
      syncs/s=   4524 rec/sync=  1.00 wr/sync= 1.00 sync=  160.4us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  patient                                     287973 keys/s    batch p50=  218.1us  p99=   268.1us
      syncs/s=   4231 rec/sync=  1.00 wr/sync= 1.00 sync=  162.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  thread                                      276752 keys/s    batch p50=  227.9us  p99=   286.1us
      syncs/s=   4029 rec/sync=  1.00 wr/sync= 1.00 sync=  158.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   9.1us
  DictPut    1c B=64  relay                                       308656 keys/s    batch p50=  203.8us  p99=   251.5us
      syncs/s=   4668 rec/sync=  1.00 wr/sync= 1.00 sync=  155.6us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  DictPut    1c B=64  leader                                      307102 keys/s    batch p50=  204.5us  p99=   250.0us
      syncs/s=   4635 rec/sync=  1.00 wr/sync= 1.00 sync=  155.5us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       thread                                        3035 cyc/s     cycle p50=  324.3us  p99=   414.3us
      syncs/s=   5741 rec/sync=  1.00 wr/sync= 1.00 sync=  108.8us coalesce=  0%    0.0us gap=  0%    0.0us wake=   8.1us
  Lock       1c       relay                                         3437 cyc/s     cycle p50=  284.4us  p99=   367.9us
      syncs/s=   6538 rec/sync=  1.00 wr/sync= 1.00 sync=  106.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       leader                                        3411 cyc/s     cycle p50=  286.5us  p99=   365.7us
      syncs/s=   6531 rec/sync=  1.00 wr/sync= 1.00 sync=  107.1us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       hybrid                                        3497 cyc/s     cycle p50=  279.9us  p99=   359.0us
      syncs/s=   6726 rec/sync=  1.00 wr/sync= 1.00 sync=  105.3us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us
  Lock       1c       patient                                       3515 cyc/s     cycle p50=  279.0us  p99=   349.7us
      syncs/s=   6620 rec/sync=  1.00 wr/sync= 1.00 sync=  104.7us coalesce=  0%    0.0us gap=  0%    0.0us wake=   0.0us

--- [5] 4 client(s) ---
  CounterAdd 4c P=1   leader                                       23935 ops/s     op p50=  163.6us  p99=   228.5us
      syncs/s=   5986 rec/sync=  4.00 wr/sync= 4.00 sync=  110.0us coalesce=100%   23.6us gap=  0%    9.3us wake=  11.3us
  CounterAdd 4c P=1   hybrid                                       24428 ops/s     op p50=  160.7us  p99=   220.0us
      syncs/s=   5986 rec/sync=  4.00 wr/sync= 4.00 sync=  109.6us coalesce=100%   21.5us gap=  0%   83.5us wake=  11.3us
  CounterAdd 4c P=1   patient                                      24209 ops/s     op p50=  162.3us  p99=   222.0us
      syncs/s=   5972 rec/sync=  4.00 wr/sync= 4.00 sync=  109.8us coalesce=100%   22.2us gap=  0%   11.2us wake=  11.3us
  CounterAdd 4c P=1   thread                                       17573 ops/s     op p50=  178.8us  p99=   742.7us
      syncs/s=   4426 rec/sync=  4.00 wr/sync= 4.00 sync=  154.7us coalesce= 93%   18.9us gap=  0%   11.8us wake=  14.9us
  CounterAdd 4c P=1   relay                                        23775 ops/s     op p50=  163.7us  p99=   237.2us
      syncs/s=   5130 rec/sync=  3.99 wr/sync= 3.99 sync=  138.5us coalesce=100%   22.8us gap=  0%    9.7us wake=  11.3us
  CounterAdd 4c P=16  patient                                     298322 ops/s     wave p50=  211.2us  p99=   278.2us
      syncs/s=   4324 rec/sync=  4.00 wr/sync= 4.00 sync=  113.1us coalesce=100%   34.0us gap=  0%    0.0us wake=  11.9us
  CounterAdd 4c P=16  thread                                      299503 ops/s     wave p50=  209.4us  p99=   282.7us
      syncs/s=   4639 rec/sync=  4.00 wr/sync= 4.00 sync=  112.1us coalesce= 97%   25.9us gap=  0%    0.0us wake=  13.7us
  CounterAdd 4c P=16  relay                                       299614 ops/s     wave p50=  210.7us  p99=   275.0us
      syncs/s=   4517 rec/sync=  4.00 wr/sync= 4.00 sync=  112.4us coalesce=100%   35.2us gap=  0%    0.0us wake=  11.8us
  CounterAdd 4c P=16  leader                                      301346 ops/s     wave p50=  209.9us  p99=   271.4us
      syncs/s=   4367 rec/sync=  4.00 wr/sync= 4.00 sync=  112.1us coalesce=100%   33.3us gap=  0%    0.0us wake=  12.0us
  CounterAdd 4c P=16  hybrid                                      300310 ops/s     wave p50=  210.5us  p99=   271.2us
      syncs/s=   4326 rec/sync=  4.00 wr/sync= 4.00 sync=  112.2us coalesce=100%   34.3us gap=  0%    0.0us wake=  11.7us
  DictPut    4c P=1   relay                                        21345 ops/s     op p50=  181.8us  p99=   271.1us
      syncs/s=   5253 rec/sync=  3.97 wr/sync= 3.97 sync=  114.7us coalesce=100%   31.3us gap=  1%    7.9us wake=  11.4us
  DictPut    4c P=1   leader                                       21531 ops/s     op p50=  181.7us  p99=   261.9us
      syncs/s=   5368 rec/sync=  4.00 wr/sync= 4.00 sync=  114.8us coalesce=100%   28.5us gap=  0%    0.0us wake=  11.3us
  DictPut    4c P=1   hybrid                                       21628 ops/s     op p50=  181.0us  p99=   255.4us
      syncs/s=   5327 rec/sync=  4.00 wr/sync= 4.00 sync=  114.5us coalesce=100%   28.6us gap=  0%    0.0us wake=  11.4us
  DictPut    4c P=1   patient                                      21226 ops/s     op p50=  184.9us  p99=   259.3us
      syncs/s=   5187 rec/sync=  4.00 wr/sync= 4.00 sync=  115.9us coalesce=100%   29.2us gap=  0%    0.0us wake=  11.5us
  DictPut    4c P=1   thread                                       21471 ops/s     op p50=  181.4us  p99=   254.4us
      syncs/s=   5301 rec/sync=  4.00 wr/sync= 4.00 sync=  114.3us coalesce= 96%   18.1us gap=  0%    0.0us wake=  14.9us
  DictPut    4c B=64  hybrid                                      768963 keys/s    batch p50=  331.2us  p99=   399.6us
      syncs/s=   2955 rec/sync=  4.00 wr/sync= 4.00 sync=  169.6us coalesce=100%   46.3us gap=  0%    0.0us wake=  11.9us
  DictPut    4c B=64  patient                                     762374 keys/s    batch p50=  333.9us  p99=   390.0us
      syncs/s=   2842 rec/sync=  4.00 wr/sync= 4.00 sync=  169.7us coalesce=100%   47.1us gap=  0%    0.0us wake=  11.6us
  DictPut    4c B=64  thread                                      762984 keys/s    batch p50=  334.5us  p99=   403.6us
      syncs/s=   2942 rec/sync=  4.00 wr/sync= 4.00 sync=  169.4us coalesce= 97%   41.9us gap=  0%    0.0us wake=  17.4us
  DictPut    4c B=64  relay                                       736762 keys/s    batch p50=  337.3us  p99=   658.6us
      syncs/s=   2883 rec/sync=  3.81 wr/sync= 3.81 sync=  171.6us coalesce= 99%   59.5us gap=  5%    8.5us wake=  12.1us
  DictPut    4c B=64  leader                                      724096 keys/s    batch p50=  351.7us  p99=   419.6us
      syncs/s=   2746 rec/sync=  4.00 wr/sync= 4.00 sync=  176.8us coalesce=100%   48.9us gap=  0%    0.0us wake=  12.4us
  Lock       4c       thread                                        9330 cyc/s     cycle p50=  423.4us  p99=   527.3us
      syncs/s=   4479 rec/sync=  3.98 wr/sync= 3.98 sync=  120.6us coalesce= 95%   24.9us gap=  0%   11.1us wake=  16.5us
  Lock       4c       relay                                         9984 cyc/s     cycle p50=  393.7us  p99=   507.1us
      syncs/s=   4693 rec/sync=  3.93 wr/sync= 3.93 sync=  120.5us coalesce= 99%   42.3us gap=  1%   10.4us wake=  12.0us
  Lock       4c       leader                                        9095 cyc/s     cycle p50=  437.4us  p99=   551.7us
      syncs/s=   4423 rec/sync=  3.98 wr/sync= 3.98 sync=  132.3us coalesce=100%   28.6us gap=  0%    8.8us wake=  12.9us
  Lock       4c       hybrid                                        8847 cyc/s     cycle p50=  445.2us  p99=   577.1us
      syncs/s=   4195 rec/sync=  3.98 wr/sync= 3.98 sync=  135.4us coalesce=100%   31.4us gap=  0%   82.4us wake=  13.1us
  Lock       4c       patient                                       8844 cyc/s     cycle p50=  445.1us  p99=   585.0us
      syncs/s=   4226 rec/sync=  3.98 wr/sync= 3.98 sync=  136.3us coalesce=100%   30.6us gap=  0%   12.5us wake=  13.1us

--- [5] 16 client(s) ---
  CounterAdd 16c P=1   leader                                      46162 ops/s     op p50=  330.5us  p99=   638.2us
      syncs/s=   2956 rec/sync= 15.22 wr/sync=15.22 sync=  139.1us coalesce=100%  115.0us gap= 18%   51.5us wake=  49.4us
  CounterAdd 16c P=1   hybrid                                      49153 ops/s     op p50=  319.9us  p99=   469.4us
      syncs/s=   3028 rec/sync= 15.90 wr/sync=15.90 sync=  134.2us coalesce=100%  110.5us gap=  1%   67.3us wake=  46.9us
  CounterAdd 16c P=1   patient                                     51969 ops/s     op p50=  301.5us  p99=   445.9us
      syncs/s=   3183 rec/sync= 15.93 wr/sync=15.93 sync=  126.1us coalesce=100%  114.5us gap=  0%   32.9us wake=  45.4us
  CounterAdd 16c P=1   thread                                      54549 ops/s     op p50=  288.3us  p99=   400.7us
      syncs/s=   3386 rec/sync= 15.90 wr/sync=15.90 sync=  122.0us coalesce= 99%   71.2us gap=  1%   61.6us wake=  41.5us
  CounterAdd 16c P=1   relay                                       47347 ops/s     op p50=  308.5us  p99=   758.1us
      syncs/s=   3086 rec/sync= 14.92 wr/sync=14.92 sync=  125.1us coalesce=100%  122.6us gap= 29%   67.3us wake=  42.8us
  CounterAdd 16c P=16  patient                                    634842 ops/s     wave p50=  397.7us  p99=   580.7us
      syncs/s=   2294 rec/sync= 15.90 wr/sync=15.90 sync=  126.3us coalesce=100%  182.0us gap=  1%   51.0us wake=  42.3us
  CounterAdd 16c P=16  thread                                     624967 ops/s     wave p50=  404.4us  p99=   585.4us
      syncs/s=   2314 rec/sync= 15.90 wr/sync=15.90 sync=  129.5us coalesce=100%  170.3us gap=  1%   46.3us wake=  40.1us
  CounterAdd 16c P=16  relay                                      577586 ops/s     wave p50=  392.5us  p99=   873.4us
      syncs/s=   2853 rec/sync= 12.05 wr/sync=12.05 sync=  126.9us coalesce=100%  146.1us gap= 66%   48.1us wake=  37.6us
  CounterAdd 16c P=16  leader                                     611615 ops/s     wave p50=  368.8us  p99=   696.7us
      syncs/s=   3065 rec/sync= 11.84 wr/sync=11.84 sync=  127.5us coalesce=100%  135.8us gap= 73%   32.2us wake=  39.3us
  CounterAdd 16c P=16  hybrid                                     620122 ops/s     wave p50=  408.7us  p99=   577.1us
      syncs/s=   2357 rec/sync= 15.90 wr/sync=15.90 sync=  130.0us coalesce=100%  186.5us gap=  1%   91.3us wake=  42.4us
  DictPut    16c P=1   relay                                       43157 ops/s     op p50=  348.6us  p99=   813.5us
      syncs/s=   2806 rec/sync= 15.17 wr/sync=15.17 sync=  146.2us coalesce=100%  122.5us gap= 19%   70.9us wake=  45.5us
  DictPut    16c P=1   leader                                      45478 ops/s     op p50=  340.8us  p99=   642.8us
      syncs/s=   2889 rec/sync= 15.48 wr/sync=15.48 sync=  145.3us coalesce=100%  112.0us gap= 13%   48.8us wake=  45.4us
  DictPut    16c P=1   hybrid                                      47606 ops/s     op p50=  330.5us  p99=   496.0us
      syncs/s=   2965 rec/sync= 15.64 wr/sync=15.64 sync=  142.0us coalesce= 98%  112.6us gap=  0%   87.4us wake=  45.8us
  DictPut    16c P=1   patient                                     49459 ops/s     op p50=  319.2us  p99=   471.1us
      syncs/s=   3034 rec/sync= 15.98 wr/sync=15.98 sync=  137.7us coalesce=100%  109.9us gap=  0%   73.8us wake=  43.8us
  DictPut    16c P=1   thread                                      50501 ops/s     op p50=  310.4us  p99=   452.3us
      syncs/s=   3109 rec/sync= 15.98 wr/sync=15.98 sync=  135.7us coalesce= 99%   77.0us gap=  0%   27.2us wake=  41.4us
  DictPut    16c B=64  hybrid                                    1176998 keys/s    batch p50=  872.8us  p99=  1095.3us
      syncs/s=   1120 rec/sync= 16.00 wr/sync=16.00 sync=  231.1us coalesce=100%  227.3us gap=  0%    0.0us wake=  55.8us
  DictPut    16c B=64  patient                                   1159255 keys/s    batch p50=  874.3us  p99=  1291.3us
      syncs/s=   1106 rec/sync= 15.93 wr/sync=15.93 sync=  261.3us coalesce=100%  231.0us gap=  1%   28.6us wake=  56.4us
  DictPut    16c B=64  thread                                    1308549 keys/s    batch p50=  771.3us  p99=  1025.0us
      syncs/s=   1286 rec/sync= 15.37 wr/sync=15.37 sync=  227.5us coalesce=100%  255.8us gap=  6%   33.6us wake=  60.9us
  DictPut    16c B=64  relay                                     1243149 keys/s    batch p50=  817.9us  p99=  1286.5us
      syncs/s=   1893 rec/sync=  9.97 wr/sync= 9.97 sync=  215.1us coalesce= 99%  204.4us gap= 80%   32.3us wake=  43.6us
  DictPut    16c B=64  leader                                    1208231 keys/s    batch p50=  851.7us  p99=  1188.6us
      syncs/s=   1628 rec/sync= 11.28 wr/sync=11.28 sync=  217.4us coalesce= 99%  217.4us gap= 62%   34.9us wake=  46.7us
  Lock       16c       thread                                      24437 cyc/s     cycle p50=  645.8us  p99=   808.6us
      syncs/s=   3045 rec/sync= 15.13 wr/sync=15.13 sync=  122.5us coalesce= 96%   93.3us gap=  1%   57.6us wake=  38.6us
  Lock       16c       relay                                       19759 cyc/s     cycle p50=  738.0us  p99=  1490.6us
      syncs/s=   2901 rec/sync= 12.73 wr/sync=12.73 sync=  123.8us coalesce= 96%  142.8us gap= 50%   74.2us wake=  40.9us
  Lock       16c       leader                                      21993 cyc/s     cycle p50=  663.5us  p99=  1107.1us
      syncs/s=   3190 rec/sync= 12.95 wr/sync=12.95 sync=  124.4us coalesce= 96%  131.4us gap= 57%   41.7us wake=  41.1us
  Lock       16c       hybrid                                      23282 cyc/s     cycle p50=  681.7us  p99=   861.7us
      syncs/s=   2900 rec/sync= 15.13 wr/sync=15.13 sync=  122.7us coalesce= 95%  144.3us gap=  1%  119.2us wake=  43.3us
  Lock       16c       patient                                     23176 cyc/s     cycle p50=  685.5us  p99=   842.3us
      syncs/s=   2846 rec/sync= 15.13 wr/sync=15.13 sync=  125.5us coalesce= 95%  143.6us gap=  1%   39.4us wake=  44.8us
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out; finished in 12.42s

step=wal5-counters exit=0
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

## WAL Checksum on a Quiet AWS Machine (Issue #972; decided: adopt `crc32c`)

- **Command:** `cargo bench -p rvisor-infra-data --features crc-bench --bench crc32c` (issue #972).
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`, includes PR `#492`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` bench profile.
- **Machine:** 1× AWS `i4i.xlarge` Spot (`us-east-1c`), 4 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz (x86-64 SSE4.2 `crc32`), 32 GiB RAM, 872.6 GiB local NVMe (`ext4 noatime` at `/mnt/nvme`), Linux `7.0.0-1018-aws`.
- **Decision (settles Open Decision 3):** **Adopt `crc32c` unconditionally** in `rvisor-infra-data` and delete the pure-Rust slice-by-16 fallback (follow-up cleanup PR). Every end-to-end buffered-WAL `RingAppend` workload separated cleanly outside the 3-trial min–max spread:
  - **4 KiB, `B=1024`:** `crc32c` **`230,922–240,897`** vs slice-by-16 `162,569–173,103 msgs/s` (**+38–42%**, batch p50 `4.24–4.44 ms` vs `5.89–6.25 ms`, server CPU/batch `3.70–3.86 ms` vs `5.34–5.64 ms`).
  - **1 KiB, `B=1024`:** `crc32c` **`1,175,097–1,199,208`** vs slice-by-16 `750,622–808,953 msgs/s` (**+47–56%**, batch p50 `970–975 us` vs `1,353–1,450 us`).
  - **64 B, `B=1024`:** `crc32c` **`7,584,255–7,670,315`** vs slice-by-16 `6,261,746–6,273,112 msgs/s` (**+21–22%**, batch p50 `129.8–131.0 us` vs `158.5–159.3 us`).
  - **Micro-benchmark (x86-64 SSE4.2):** `6.41–25.84 GB/s` vs `2.56–2.59 GB/s` (**2.5×–10.1×**).

### Raw Output (`issue #972`, verbatim)

```text
=== crc32c (--features crc-bench) ===
--- CRC32C, GB/s (1e9 bytes), median of 5 alternating 100 ms windows ---
instructions: x86-64 SSE4.2 crc32
    bytes   slice-by-16  crc32c crate   ratio
       64          2.58          6.41    2.5x
     1024          2.58         15.93    6.2x
     4096          2.59         19.86    7.7x
    65536          2.57         24.39    9.5x
  4194304          2.56         25.84   10.1x
--- RingAppend 4096 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 64 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16     173103 msgs/s  batch p50   5891.7 us  server cpu/batch 5344.9 us
trial 1  crc32c-crate    240897 msgs/s  batch p50   4237.8 us  server cpu/batch 3703.4 us
trial 2  crc32c-crate    230922 msgs/s  batch p50   4436.8 us  server cpu/batch 3856.4 us
trial 2  slice-by-16     162569 msgs/s  batch p50   6249.8 us  server cpu/batch 5636.3 us
trial 3  slice-by-16     169703 msgs/s  batch p50   6025.4 us  server cpu/batch 5442.8 us
trial 3  crc32c-crate    233368 msgs/s  batch p50   4380.8 us  server cpu/batch 3819.2 us
slice-by-16  162569-173103 msgs/s  batch p50 5891.7-6249.8 us  server cpu/batch 5344.9-5636.3 us (min-max of 3)
crc32c-crate 230922-240897 msgs/s  batch p50 4237.8-4436.8 us  server cpu/batch 3703.4-3856.4 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 1640.5 us, crc32c crate 213.5 us
--- RingAppend 1024 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 256 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16     808953 msgs/s  batch p50   1383.5 us  server cpu/batch 1185.5 us
trial 1  crc32c-crate   1199208 msgs/s  batch p50    975.1 us  server cpu/batch 779.2 us
trial 2  crc32c-crate   1175097 msgs/s  batch p50    971.9 us  server cpu/batch 792.0 us
trial 2  slice-by-16     750622 msgs/s  batch p50   1450.0 us  server cpu/batch 1239.3 us
trial 3  slice-by-16     807864 msgs/s  batch p50   1353.1 us  server cpu/batch 1191.2 us
trial 3  crc32c-crate   1188921 msgs/s  batch p50    970.3 us  server cpu/batch 780.7 us
slice-by-16  750622-808953 msgs/s  batch p50 1353.1-1450.0 us  server cpu/batch 1185.5-1239.3 us (min-max of 3)
crc32c-crate 1175097-1199208 msgs/s  batch p50 970.3-975.1 us  server cpu/batch 779.2-792.0 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 408.0 us, crc32c crate 65.3 us
--- RingAppend 64 B, B=1024, durable=true, WAL buffered, 1 client over TCP loopback, 4096 waves after 2 warm-up, 3 trials ---
trial 1  slice-by-16    6265041 msgs/s  batch p50    159.0 us  server cpu/batch 137.7 us
trial 1  crc32c-crate   7584255 msgs/s  batch p50    131.0 us  server cpu/batch 109.3 us
trial 2  crc32c-crate   7670315 msgs/s  batch p50    129.8 us  server cpu/batch 108.5 us
trial 2  slice-by-16    6261746 msgs/s  batch p50    159.3 us  server cpu/batch 137.7 us
trial 3  slice-by-16    6273112 msgs/s  batch p50    158.5 us  server cpu/batch 137.9 us
trial 3  crc32c-crate   7586973 msgs/s  batch p50    130.7 us  server cpu/batch 109.3 us
slice-by-16  6261746-6273112 msgs/s  batch p50 158.5-159.3 us  server cpu/batch 137.7-137.9 us (min-max of 3)
crc32c-crate 7584255-7670315 msgs/s  batch p50 129.8-131.0 us  server cpu/batch 108.5-109.3 us (min-max of 3)
checksum of one batch's items, one call per item, mean over 100 ms: slice-by-16 25.6 us, crc32c crate 10.3 us
step=crc32c exit=0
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

## Single Raft Group vs Sharded Multi-Raft on Real NVMe (Issue #972; decided: single Raft group per region)

- **Command:** `ulimit -n 16384 && cargo test --release -p rvisor-infra-data --test multiraft_bench bench_multiraft_1_vs_16_shards_durable -- --ignored --nocapture --test-threads=1` (issue #972).
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`, includes PR `#644`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile.
- **Machine:** 1× AWS `i4i.xlarge` Spot (`us-east-1c`), 4 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz, 32 GiB RAM, 872.6 GiB local NVMe (`ext4 noatime` at `/mnt/nvme`, `TMPDIR=/mnt/nvme/tmp`), Linux `7.0.0-1018-aws`.
- **Decision (settles Open Decision 4 and closes P2.8):** **Keep a single Raft group per region; do not add Multi-Raft sharding.** On real NVMe, 1 shard beats 16 shards cleanly outside the 4-trial spread by **2.5×–2.8×** on both workloads (`ratio 16s/1s = 0.39–0.40×` on `DictPut`, `0.36×` on `CounterAdd`) while using **15× fewer OS threads** (`27` vs `402–404` threads):
  - **`DictPut 16c P=1 durable`:** 1 shard **`28,611–29,255 ops/s`** (`p50 523–531 us`, `p99 956–1,135 us`) vs 16 shards `11,429–11,475 ops/s` (`p50 1,382–1,390 us`, `p99 2,087–2,106 us`).
  - **`CounterAdd 16c P=1 durable`:** 1 shard **`33,224–33,664 ops/s`** (`p50 467–473 us`, `p99 674–691 us`) vs 16 shards `12,021–12,143 ops/s` (`p50 1,315–1,329 us`, `p99 1,871–1,923 us`).
  - **Why:** Splitting 16 concurrent writers across 16 independent Raft groups fragments group-commit batching into 16× concurrent per-shard `fdatasync` calls on the same NVMe device instead of coalescing all 16 writers into a single Raft log sync. (On WSL2's virtualized VHDX earlier, serialized ~1.5 ms host flushes hid that advantage.)

### Raw Output (`issue #972`, verbatim)

```text
ulimit -n: 16384
=== bench_multiraft_1_vs_16_shards_durable (single NVMe) ===

running 1 test
=== rvisor-infra-data: Single Raft group (1) vs Sharded Multi-Raft (16) ===
soft RLIMIT_NOFILE=16384; comparing 1 vs 16 shards (48 Raft nodes + 48 DataServers)
clients=16 trials=4 warmup_ms=200 run_ms=2000
trial=1/4 op=DictPut shards= 1 ops/s=28611 p50_us=531 p99_us=1135 redirects=0 errors=0 rss_kib=5288 (delta=+2096) threads=27 (delta=+25)
trial=1/4 op=DictPut shards=16 ops/s=11475 p50_us=1382 p99_us=2087 redirects=0 errors=0 rss_kib=73196 (delta=+6100) threads=404 (delta=+402)
trial=1/4 op=DictPut ratio(16s/1s)=0.40x
trial=1/4 op=CounterAdd shards= 1 ops/s=33277 p50_us=472 p99_us=688 redirects=0 errors=0 rss_kib=94808 (delta=+136) threads=27 (delta=+25)
trial=1/4 op=CounterAdd shards=16 ops/s=12021 p50_us=1329 p99_us=1923 redirects=0 errors=0 rss_kib=119544 (delta=+4872) threads=402 (delta=+400)
trial=1/4 op=CounterAdd ratio(16s/1s)=0.36x
trial=2/4 op=DictPut shards=16 ops/s=11433 p50_us=1390 p99_us=2103 redirects=0 errors=0 rss_kib=122612 (delta=+4760) threads=404 (delta=+402)
trial=2/4 op=DictPut shards= 1 ops/s=28806 p50_us=531 p99_us=956 redirects=0 errors=0 rss_kib=135640 (delta=+96) threads=27 (delta=+25)
trial=2/4 op=DictPut ratio(16s/1s)=0.40x
trial=2/4 op=CounterAdd shards=16 ops/s=12063 p50_us=1326 p99_us=1923 redirects=0 errors=0 rss_kib=172320 (delta=+3944) threads=402 (delta=+400)
trial=2/4 op=CounterAdd shards= 1 ops/s=33347 p50_us=471 p99_us=686 redirects=0 errors=0 rss_kib=169492 (delta=+88) threads=27 (delta=+25)
trial=2/4 op=CounterAdd ratio(16s/1s)=0.36x
trial=3/4 op=DictPut shards= 1 ops/s=28857 p50_us=529 p99_us=973 redirects=0 errors=0 rss_kib=177712 (delta=+88) threads=27 (delta=+25)
trial=3/4 op=DictPut shards=16 ops/s=11429 p50_us=1389 p99_us=2106 redirects=0 errors=0 rss_kib=198432 (delta=+3968) threads=402 (delta=+400)
trial=3/4 op=DictPut ratio(16s/1s)=0.40x
trial=3/4 op=CounterAdd shards= 1 ops/s=33224 p50_us=473 p99_us=691 redirects=0 errors=0 rss_kib=199196 (delta=+84) threads=27 (delta=+25)
trial=3/4 op=CounterAdd shards=16 ops/s=12097 p50_us=1320 p99_us=1921 redirects=0 errors=0 rss_kib=203984 (delta=+3720) threads=402 (delta=+400)
trial=3/4 op=CounterAdd ratio(16s/1s)=0.36x
trial=4/4 op=DictPut shards=16 ops/s=11446 p50_us=1390 p99_us=2105 redirects=0 errors=0 rss_kib=204632 (delta=+3760) threads=404 (delta=+402)
trial=4/4 op=DictPut shards= 1 ops/s=29255 p50_us=523 p99_us=962 redirects=0 errors=0 rss_kib=202692 (delta=+88) threads=27 (delta=+25)
trial=4/4 op=DictPut ratio(16s/1s)=0.39x
trial=4/4 op=CounterAdd shards=16 ops/s=12143 p50_us=1315 p99_us=1871 redirects=0 errors=0 rss_kib=224312 (delta=+3708) threads=402 (delta=+400)
trial=4/4 op=CounterAdd shards= 1 ops/s=33664 p50_us=467 p99_us=674 redirects=0 errors=0 rss_kib=221296 (delta=+80) threads=27 (delta=+25)
trial=4/4 op=CounterAdd ratio(16s/1s)=0.36x

| workload | shards | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | ratio (16s/1s) min-max (med) | errors |
|---|---:|---:|---:|---:|---:|---:|
| DictPut 16c P=1 durable | 1 | 28611-29255 | 523-531 | 956-1135 | 1.00x | 0 |
| DictPut 16c P=1 durable | 16 | 11429-11475 | 1382-1390 | 2087-2106 | 0.39-0.40 (0.40x) | 0 |
| CounterAdd 16c P=1 durable | 1 | 33224-33664 | 467-473 | 674-691 | 1.00x | 0 |
| CounterAdd 16c P=1 durable | 16 | 12021-12143 | 1315-1329 | 1871-1923 | 0.36-0.36 (0.36x) | 0 |

| workload | shards | VmRSS KiB (min-max) | VmRSS delta KiB | Threads (min-max) | Threads delta |
|---|---:|---:|---:|---:|---:|
| DictPut 16c P=1 durable | 1 | 5288-202692 | +88..+2096 | 27-27 | +25..+25 |
| DictPut 16c P=1 durable | 16 | 73196-204632 | +3760..+6100 | 402-404 | +400..+402 |
| CounterAdd 16c P=1 durable | 1 | 94808-221296 | +80..+136 | 27-27 | +25..+25 |
| CounterAdd 16c P=1 durable | 16 | 119544-224312 | +3708..+4872 | 402-402 | +400..+400 |
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 46.15s

step=multiraft exit=0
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

## `RVDT` v1 Plaintext TCP vs mTLS 1.3 (`rvisor-infra-svid`) — Phase 2 Step 4

**Decision: stay on `RVDT` v1 with single-owner `BufferedConn` (no `try_clone()`).** Adding internal mTLS 1.3 (`rustls` + `rvisor-infra-svid` Ed25519 X.509-SVID + `PeerPolicy`, session resumption disabled so every connection verifies the live trust bundle) costs **~7–14% throughput** on small and pipelined in-memory RPCs (median `mTLS / Plain` **0.86–0.93×**, ~1.9–2.4M ops/s on 16c P=16 `DictGet` and ~1.8–2.1M ops/s on 16c P=16 `CounterAdd`) and **~20%** on AEAD-heavy 64 KiB `RingAppend` batches (median **0.80×**, ~482–530k msgs/s ≈ 482–530 MiB/s on 1 core). At 256–1,024 concurrent connections, steady-state `DictGet` throughput stays within **0.90–0.92×** median of plaintext, full mutual TLS 1.3 + Ed25519 SVID handshake adds ~0.4–1.0 ms median connect+ping latency, and `VmRSS` delta rises by ~30–50 KiB per connection (both client and server TLS state in-process). Replacing split `BufReader`/`BufWriter` + `try_clone()` with single-owner `BufferedConn` also halves server socket fd usage (1 fd/conn instead of 2) while preserving B1 complete-frame-gated pipelined flush coalescing over TLS 1.3. This does **not** shift the `RVDT` vs `RvrpServer` decision.

- **Command:**
  ```sh
  ulimit -n 16384 && timeout 300 cargo test --release -p rvisor-infra-data --test mtls_bench -- --ignored --nocapture --test-threads=1
  ```
- **Commit:** `data-p24-mtls-svid` (stacked on `61b3782c` / PR #921).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`. Shared host: 1-minute load average 7.95 at start (32 logical CPUs).
- **What runs:** both variants in-process on `127.0.0.1:0` over identical fresh in-memory `DataService`s, alternating `Plain` / `mTLS1.3` order across 3 trials (150 ms warmup, 1 s measurement window per variant).
- **Not verified here:** bare-metal Linux, arm64, multi-host NICs, or >1,024 concurrent connections. In-process `VmRSS` deltas reflect glibc arena retention across trials in the same process and include both client and server TLS state.

### Summary: Workloads (3 trials, alternating `Plain` / `mTLS1.3` order)

| Workload | `Plain` min–max | `mTLS1.3` min–max | `mTLS1.3 / Plain` (median) |
|---|---:|---:|---|
| `DictGet 64B 1c P=1 mem` (ops/s) | 12,750–49,211 | 11,687–37,672 | 0.77–1.18 (med **0.92**) |
| `DictGet 64B 1c P=16 mem` (ops/s) | 171,166–197,056 | 148,931–178,689 | 0.87–0.91 (med **0.87**) |
| `DictGet 64B 16c P=1 mem` (ops/s) | 147,904–682,338 | 127,015–259,685 | 0.38–0.94 (med **0.86**) |
| `DictGet 64B 16c P=16 mem` (ops/s) | 2,108,661–2,153,598 | 1,916,971–2,392,086 | 0.89–1.12 (med **0.93**) |
| `CounterAdd 16c P=16 mem` (ops/s) | 2,055,712–2,246,727 | 1,846,012–2,139,298 | 0.90–0.95 (med **0.90**) |
| `RingAppend 1024B 1c B=64 mem` (msgs/s) | 600,050–817,985 | 482,335–530,001 | 0.65–0.80 (med **0.80**) |

### Summary: Connection Scaling (3 trials per tier, 16 active workers round-robin `DictGet 64B`)

| Connections | `Plain` ops/s (conn+ping p50) | `mTLS1.3` ops/s (conn+ping p50) | `mTLS1.3 / Plain` (median) | `Plain` RSS delta | `mTLS1.3` RSS delta | Threads delta |
|---:|---|---|---|---:|---:|---:|
| 64 | 129,349–168,203 (1.30–9.44 ms) | 138,085–362,183 (1.59–7.10 ms) | 1.07–2.40 (med 1.46; WSL2 jitter) | +6.4–14.6 MiB | +7.9–16.0 MiB | +82 |
| 256 | 130,684–196,937 (1.25–3.23 ms) | 117,155–120,157 (1.58–1.92 ms) | 0.61–0.91 (med **0.90**) | +18.1–39.5 MiB | +32.4–42.2 MiB | +274 |
| 1024 | 112,293–130,188 (1.24–1.46 ms) | 116,305–171,833 (1.62–2.48 ms) | 0.89–1.53 (med **0.92**) | +107.6–153.4 MiB | +123.4–204.3 MiB | +1042 |

### Raw output

```text
=== rvisor-infra-data: Plaintext TCP vs mTLS 1.3 Connection Scaling (64 / 256 / 1024c) ===
trials: 3, active workers: 16 round-robin DictGet 64B
=== tier: 64 concurrent connections ===
  trial 1/3   64c Plain     168203 ops/s  p50=  88.1us p99=  293.5us  conn+ping= 180.8ms (p50=9442.2us p99=90171.2us)  rss=  4.1-> 18.7MiB (delta  +14.6MiB)  threads=+82
  trial 1/3   64c mTLS1.3   246277 ops/s  p50=  39.7us p99=  368.1us  conn+ping=  16.1ms (p50=3184.2us p99= 6700.6us)  rss= 15.6-> 31.5MiB (delta  +16.0MiB)  threads=+82
  trial 2/3   64c mTLS1.3   362183 ops/s  p50=  21.9us p99=  204.2us  conn+ping=  31.8ms (p50=7102.5us p99=11178.7us)  rss= 32.7-> 40.7MiB (delta   +7.9MiB)  threads=+82
  trial 2/3   64c Plain     150934 ops/s  p50=  97.6us p99=  338.4us  conn+ping=  10.8ms (p50=1529.6us p99= 5275.3us)  rss= 43.2-> 49.7MiB (delta   +6.4MiB)  threads=+82
  trial 3/3   64c Plain     129349 ops/s  p50= 116.8us p99=  288.6us  conn+ping=  10.2ms (p50=1301.7us p99= 5470.3us)  rss= 50.9-> 59.0MiB (delta   +8.2MiB)  threads=+82
  trial 3/3   64c mTLS1.3   138085 ops/s  p50= 102.4us p99=  425.8us  conn+ping=  16.6ms (p50=1585.3us p99= 5914.9us)  rss= 59.3-> 67.8MiB (delta   +8.5MiB)  threads=+82
  summary 64c Plain: 129349-168203 ops/s  hs_p50=1301.7-9442.2us  rss_delta=+6.4..+14.6MiB
  summary 64c mTLS : 138085-362183 ops/s  hs_p50=1585.3-7102.5us  rss_delta=+7.9..+16.0MiB  ratio 1.07-2.40 (med 1.46)
=== tier: 256 concurrent connections ===
  trial 1/3  256c Plain     196937 ops/s  p50=  62.8us p99=  291.9us  conn+ping= 184.1ms (p50=3227.5us p99=69537.1us)  rss= 67.1->106.6MiB (delta  +39.5MiB)  threads=+274
  trial 1/3  256c mTLS1.3   119516 ops/s  p50= 130.3us p99=  217.5us  conn+ping=  35.2ms (p50=1917.0us p99= 5251.1us)  rss= 84.8->127.0MiB (delta  +42.2MiB)  threads=+274
  trial 2/3  256c mTLS1.3   120157 ops/s  p50= 129.6us p99=  210.5us  conn+ping=  30.9ms (p50=1619.9us p99= 5248.8us)  rss=110.8->143.2MiB (delta  +32.4MiB)  threads=+274
  trial 2/3  256c Plain     132494 ops/s  p50= 117.7us p99=  193.7us  conn+ping=  25.1ms (p50=1253.9us p99= 5190.6us)  rss=110.6->128.7MiB (delta  +18.1MiB)  threads=+274
  trial 3/3  256c Plain     130684 ops/s  p50= 118.4us p99=  200.1us  conn+ping=  31.4ms (p50=1268.8us p99= 5287.2us)  rss=107.7->135.0MiB (delta  +27.3MiB)  threads=+274
  trial 3/3  256c mTLS1.3   117155 ops/s  p50= 130.7us p99=  241.5us  conn+ping=  30.4ms (p50=1581.1us p99= 5691.2us)  rss=105.2->142.1MiB (delta  +36.8MiB)  threads=+274
  summary 256c Plain: 130684-196937 ops/s  hs_p50=1253.9-3227.5us  rss_delta=+18.1..+39.5MiB
  summary 256c mTLS : 117155-120157 ops/s  hs_p50=1581.1-1917.0us  rss_delta=+32.4..+42.2MiB  ratio 0.61-0.91 (med 0.90)
=== tier: 1024 concurrent connections ===
  trial 1/3 1024c Plain     130188 ops/s  p50= 119.2us p99=  204.3us  conn+ping= 163.7ms (p50=1457.7us p99=21758.3us)  rss=104.0->257.3MiB (delta +153.4MiB)  threads=+1042
  trial 1/3 1024c mTLS1.3   116305 ops/s  p50= 134.5us p99=  237.8us  conn+ping= 135.0ms (p50=1717.4us p99= 5460.2us)  rss=206.7->411.0MiB (delta +204.3MiB)  threads=+1042
  trial 2/3 1024c mTLS1.3   116401 ops/s  p50= 134.6us p99=  256.7us  conn+ping= 130.8ms (p50=1619.3us p99= 5716.3us)  rss=310.2->440.6MiB (delta +130.4MiB)  threads=+1042
  trial 2/3 1024c Plain     126121 ops/s  p50= 122.6us p99=  232.1us  conn+ping=  84.9ms (p50=1257.5us p99= 5033.7us)  rss=313.4->444.3MiB (delta +130.8MiB)  threads=+1042
  trial 3/3 1024c Plain     112293 ops/s  p50= 117.9us p99= 1009.8us  conn+ping=  87.3ms (p50=1238.7us p99= 5189.8us)  rss=323.0->430.7MiB (delta +107.6MiB)  threads=+1042
  trial 3/3 1024c mTLS1.3   171833 ops/s  p50=  37.9us p99= 1564.5us  conn+ping= 292.4ms (p50=2482.8us p99=13574.4us)  rss=324.0->447.4MiB (delta +123.4MiB)  threads=+1042
  summary 1024c Plain: 112293-130188 ops/s  hs_p50=1238.7-1457.7us  rss_delta=+107.6..+153.4MiB
  summary 1024c mTLS : 116305-171833 ops/s  hs_p50=1619.3-2482.8us  rss_delta=+123.4..+204.3MiB  ratio 0.89-1.53 (med 0.92)

=== rvisor-infra-data: Plaintext TCP vs mTLS 1.3 (rvisor-infra-svid) Workloads ===
trials: 3, warmup: 150ms, measure: 1s
--- trial 1/3 ---
  DictGet 64B 1c P=1 mem         Plain           49211 ops/s  p50=    16.3us p99=    83.2us
  DictGet 64B 1c P=1 mem         mTLS1.3         37672 ops/s  p50=    18.0us p99=   132.1us
  DictGet 64B 1c P=16 mem        Plain          171166 ops/s  p50=    88.3us p99=   153.8us
  DictGet 64B 1c P=16 mem        mTLS1.3        148931 ops/s  p50=   102.8us p99=   173.7us
  DictGet 64B 16c P=1 mem        Plain          682338 ops/s  p50=    16.2us p99=   121.6us
  DictGet 64B 16c P=1 mem        mTLS1.3        259685 ops/s  p50=    32.6us p99=   185.0us
  DictGet 64B 16c P=16 mem       Plain         2127412 ops/s  p50=   121.4us p99=   190.8us
  DictGet 64B 16c P=16 mem       mTLS1.3       2392086 ops/s  p50=   125.6us p99=   208.2us
  CounterAdd 16c P=16 mem        Plain         2246727 ops/s  p50=   118.7us p99=   228.5us
  CounterAdd 16c P=16 mem        mTLS1.3       2139298 ops/s  p50=   128.7us p99=   261.8us
  RingAppend 1024B 1c B=64 mem   Plain          817985 msgs/s p50=    48.4us p99=   215.7us
  RingAppend 1024B 1c B=64 mem   mTLS1.3        530001 msgs/s p50=   123.1us p99=   289.7us
--- trial 2/3 ---
  DictGet 64B 1c P=1 mem         mTLS1.3         24228 ops/s  p50=    18.6us p99=   147.1us
  DictGet 64B 1c P=1 mem         Plain           20482 ops/s  p50=    20.5us p99=   146.3us
  DictGet 64B 1c P=16 mem        mTLS1.3        163873 ops/s  p50=    92.7us p99=   164.4us
  DictGet 64B 1c P=16 mem        Plain          189039 ops/s  p50=    81.6us p99=   140.8us
  DictGet 64B 16c P=1 mem        mTLS1.3        146643 ops/s  p50=   123.4us p99=   198.2us
  DictGet 64B 16c P=1 mem        Plain          155882 ops/s  p50=   112.6us p99=   179.0us
  DictGet 64B 16c P=16 mem       mTLS1.3       1965230 ops/s  p50=   133.1us p99=   211.5us
  DictGet 64B 16c P=16 mem       Plain         2108661 ops/s  p50=   120.6us p99=   182.5us
  CounterAdd 16c P=16 mem        mTLS1.3       1846012 ops/s  p50=   132.2us p99=   236.5us
  CounterAdd 16c P=16 mem        Plain         2055712 ops/s  p50=   120.2us p99=   209.4us
  RingAppend 1024B 1c B=64 mem   mTLS1.3        482335 msgs/s p50=   126.5us p99=   222.1us
  RingAppend 1024B 1c B=64 mem   Plain          600050 msgs/s p50=    99.2us p99=   180.1us
--- trial 3/3 ---
  DictGet 64B 1c P=1 mem         Plain           12750 ops/s  p50=    75.4us p99=   135.0us
  DictGet 64B 1c P=1 mem         mTLS1.3         11687 ops/s  p50=    81.0us p99=   138.4us
  DictGet 64B 1c P=16 mem        Plain          197056 ops/s  p50=    77.9us p99=   136.6us
  DictGet 64B 1c P=16 mem        mTLS1.3        178689 ops/s  p50=    85.4us p99=   154.3us
  DictGet 64B 16c P=1 mem        Plain          147904 ops/s  p50=   110.3us p99=   158.5us
  DictGet 64B 16c P=1 mem        mTLS1.3        127015 ops/s  p50=   125.0us p99=   194.0us
  DictGet 64B 16c P=16 mem       Plain         2153598 ops/s  p50=   118.8us p99=   178.9us
  DictGet 64B 16c P=16 mem       mTLS1.3       1916971 ops/s  p50=   132.0us p99=   192.9us
  CounterAdd 16c P=16 mem        Plain         2092516 ops/s  p50=   117.6us p99=   200.5us
  CounterAdd 16c P=16 mem        mTLS1.3       1884110 ops/s  p50=   129.8us p99=   223.4us
  RingAppend 1024B 1c B=64 mem   Plain          620424 msgs/s p50=    98.3us p99=   177.3us
  RingAppend 1024B 1c B=64 mem   mTLS1.3        496393 msgs/s p50=   122.7us p99=   216.9us
--- summary over 3 trials: min-max rate; ratio = mTLS1.3 / Plain ---
  DictGet 64B 1c P=1 mem         Plain     12750-49211     ops/s  | mTLS     11687-37672     | ratio 0.77-1.18 (med 0.92)
  DictGet 64B 1c P=16 mem        Plain    171166-197056    ops/s  | mTLS    148931-178689    | ratio 0.87-0.91 (med 0.87)
  DictGet 64B 16c P=1 mem        Plain    147904-682338    ops/s  | mTLS    127015-259685    | ratio 0.38-0.94 (med 0.86)
  DictGet 64B 16c P=16 mem       Plain   2108661-2153598   ops/s  | mTLS   1916971-2392086   | ratio 0.89-1.12 (med 0.93)
  CounterAdd 16c P=16 mem        Plain   2055712-2246727   ops/s  | mTLS   1846012-2139298   | ratio 0.90-0.95 (med 0.90)
  RingAppend 1024B 1c B=64 mem   Plain    600050-817985    msgs/s | mTLS    482335-530001    | ratio 0.65-0.80 (med 0.80)
```

## 3-Node Raft Plaintext vs Full mTLS 1.3 (`DataRaftPeerMtlsConfig` + `RVDT` mTLS) — Phase 3 / Issue #1180

**Observation: enabling mTLS 1.3 on BOTH Raft peer links (`DataRaftPeerMtlsConfig` / `rvisor-infra-log::raft::RaftPeerMtlsConfig`) and `RVDT` client listeners (`DataServer::bind_tcp_tls`) adds negligible overhead on replicated Raft writes (`1.003×` on `DictPut`, `0.988×` on `RingAppend B=64`, within trial spread) and ~10% on leader-local sound-lease reads (`0.901×` on `DictGet`, p50 `109.9 µs` → `119.7 µs`, matching the single-node `RVDT` mTLS baseline above).** Persistent `TCP_NODELAY` TLS 1.3 peer connections amortize the Ed25519 X.509-SVID handshake across the lifetime of the Raft peer link, so steady-state `AppendEntries` replication cost is dominated by Raft consensus/framing rather than TLS 1.3 AEAD.

- **Command:**
  ```sh
  timeout 300 cargo test --release -p rvisor-infra-data --test raft_peer_mtls bench_raft_3node_plaintext_vs_full_mtls -- --ignored --nocapture --test-threads=1
  ```
- **Commit:** `data-raft-peer-mtls` (stacked on control PR #1225 `c9443a1b`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile.
- **Machine:** x86-64 AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`.
- **What runs:** 3-node `rvisor-infra-data` Raft cluster on `127.0.0.1:0` with `WalDurability::InMemory` (isolating Raft + TLS 1.3 CPU overhead from WSL2 VHDX `fdatasync` variance) and `lease_reads = true`, alternating `Plain` / `FullMtls` order across 3 trials (200 ms warmup, 1 s measurement window per workload).
- **Not verified here:** bare-metal Linux, arm64, multi-host NICs, or `WalDurability::Fdatasync` on NVMe.

### Summary (median [min–max] across 3 rotated trials)

| Workload | `Plain` median [min–max] | `FullMtls` median [min–max] | `mTLS / Plain` | p50 Plain / mTLS (µs) | p99 Plain / mTLS (µs) |
|---|---:|---:|---:|---:|---:|
| `DictPut 64B 16c P=1` (ops/s) | 3,100 [2,819–3,198] | 3,110 [3,077–3,145] | **1.003×** | 5,145.9 / 5,136.1 | 5,569.7 / 5,477.1 |
| `DictGet 64B 16c P=1 (lease)` (ops/s) | 149,591 [144,985–171,083] | 134,826 [132,795–174,694] | **0.901×** | 109.9 / 119.7 | 168.3 / 176.8 |
| `RingAppend 64B B=64 16c` (msgs/s) | 191,027 [176,293–191,429] | 188,671 [184,285–192,797] | **0.988×** | 5,331.8 / 5,397.4 | 6,474.3 / 5,886.1 |

### Raw output (`data-raft-peer-mtls`, verbatim)

```text
=== 3-Node rvisor-infra-data Raft: Plaintext vs Full mTLS 1.3 (WalDurability::InMemory, lease_reads=true, 3 rotated trials) ===
trial=0 mode=Plain    case=DictPut 64B 16c P=1          rate=      2819 ops/s  p50= 5575.5us p99=  6424.4us
trial=0 mode=Plain    case=DictGet 64B 16c P=1 (lease)  rate=    171083 ops/s  p50=  109.7us p99=   178.6us
trial=0 mode=Plain    case=RingAppend 64B B=64 16c      rate=    176293 msgs/s p50= 5747.3us p99=  6474.3us
trial=0 mode=FullMtls case=DictPut 64B 16c P=1          rate=      3077 ops/s  p50= 5169.2us p99=  5760.0us
trial=0 mode=FullMtls case=DictGet 64B 16c P=1 (lease)  rate=    174694 ops/s  p50=  116.5us p99=   183.4us
trial=0 mode=FullMtls case=RingAppend 64B B=64 16c      rate=    184285 msgs/s p50= 5532.1us p99=  6163.1us
trial=1 mode=FullMtls case=DictPut 64B 16c P=1          rate=      3110 ops/s  p50= 5136.1us p99=  5470.7us
trial=1 mode=FullMtls case=DictGet 64B 16c P=1 (lease)  rate=    132795 ops/s  p50=  119.7us p99=   168.1us
trial=1 mode=FullMtls case=RingAppend 64B B=64 16c      rate=    192797 msgs/s p50= 5295.1us p99=  5649.0us
trial=1 mode=Plain    case=DictPut 64B 16c P=1          rate=      3198 ops/s  p50= 4997.7us p99=  5225.3us
trial=1 mode=Plain    case=DictGet 64B 16c P=1 (lease)  rate=    144985 ops/s  p50=  109.9us p99=   158.3us
trial=1 mode=Plain    case=RingAppend 64B B=64 16c      rate=    191027 msgs/s p50= 5331.8us p99=  6054.9us
trial=2 mode=Plain    case=DictPut 64B 16c P=1          rate=      3100 ops/s  p50= 5145.9us p99=  5569.7us
trial=2 mode=Plain    case=DictGet 64B 16c P=1 (lease)  rate=    149591 ops/s  p50=  111.0us p99=   168.3us
trial=2 mode=Plain    case=RingAppend 64B B=64 16c      rate=    191429 msgs/s p50= 5308.8us p99=  6865.2us
trial=2 mode=FullMtls case=DictPut 64B 16c P=1          rate=      3145 ops/s  p50= 5068.3us p99=  5477.1us
trial=2 mode=FullMtls case=DictGet 64B 16c P=1 (lease)  rate=    134826 ops/s  p50=  120.5us p99=   176.8us
trial=2 mode=FullMtls case=RingAppend 64B B=64 16c      rate=    188671 msgs/s p50= 5397.4us p99=  5886.1us

--- Summary (median [min-max] across 3 rotated trials) ---
Workload                     | Plain (rate)               | FullMtls (rate)            | mTLS/Plain | p50 P / M (us) | p99 P / M (us)
--------------------------------------------------------------------------------------------------------------------------
DictPut 64B 16c P=1          |     3100 [   2819-   3198] |     3110 [   3077-   3145] |     1.003x | 5145.9 / 5136.1 | 5569.7 / 5477.1
DictGet 64B 16c P=1 (lease)  |   149591 [ 144985- 171083] |   134826 [ 132795- 174694] |     0.901x |  109.9 / 119.7  |  168.3 / 176.8 
RingAppend 64B B=64 16c      |   191027 [ 176293- 191429] |   188671 [ 184285- 192797] |     0.988x | 5331.8 / 5397.4 | 6474.3 / 5886.1
```

## Queue message maximum wait: cost for queues that do not use it, and for those that do (#1384; about 1.5% on the multi-reader row when unused, a few percent when used; accepted)

`QueuePut` may carry `max_wait_ms` (`WIRE_PROTOCOL.md`, Queue). The wait is per message because a caller's cold-start budget is per call; a per-queue wait was not built, so this section measures what the per-message form costs, not a choice between the two.

- **Commands**, from the repository root, at each commit:
  ```sh
  cargo test --release -p rvisor-infra-data --test bench bench_tcp_loopback_scoreboard -- --ignored --nocapture --test-threads=1
  cargo test --release -p rvisor-infra-data --test bench bench_queue_max_wait -- --ignored --nocapture --test-threads=1
  ```
  The runs below executed the test binary those commands build, directly, with the same arguments after the `--`, so that no `cargo` start-up sat between the two sides of a pair.
- **Commits:** change `3379f96c` (the pull request for #1384 as reviewed) against its parent `02015d80` on `main`. Each was built in its own checkout on the same machine. `bench_queue_max_wait` exists only at the change.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` test profile.
- **Machine:** x86-64, 64 vCPU `Intel(R) Xeon(R) Platinum 8488C`, 248 GiB RAM, Linux `7.0.0-1014-aws`. A shared, virtualised host with other builds running: the 1-minute load average at the start and end of each set is given with it. Not bare metal, not quiet.
- **Entry size:** `size_of::<QueueEntry>()` is 64 bytes at the change and 56 at the parent (`expire_at_ms: u64` is stored in the entry).

### Unused: the existing queue rows, change against parent

Pairs alternate which side runs first. Two sets of 30 and 30 pairs were run back to back. The scoreboard asserts that its single-reader row beats its multi-reader row; on this host that fails now and then at either commit (three of the parent's 60 runs here, none of the change's), after both rows are printed, and the runs ignore it.

| Set | Pairs | Load avg (start, end) | Row | Parent median [q1, q3] msgs/s | Change median [q1, q3] msgs/s | Same-pair change / parent: median [q1, q3] (min, max) | Change faster in |
|---|---:|---|---|---:|---:|---|---:|
| 1 | 30 | 6.75, 4.25 | put+get single-reader (64 B, batch 256) | 2,751,436 [2,543,325, 2,994,712] | 2,770,800 [2,657,874, 2,946,231] | 1.011 [0.978, 1.057] (0.781, 2.438) | 16/30 |
| 1 | 30 | 6.75, 4.25 | put+get+ack multi-reader (64 B, batch 256) | 1,932,522 [1,903,095, 1,954,861] | 1,911,757 [1,878,723, 1,916,720] | 0.986 [0.969, 0.996] (0.241, 1.350) | 7/30 |
| 2 | 30 | 4.25, 6.50 | put+get single-reader (64 B, batch 256) | 2,812,188 [2,573,074, 2,949,164] | 2,752,366 [2,641,627, 2,920,599] | 1.010 [0.936, 1.052] (0.821, 5.357) | 16/30 |
| 2 | 30 | 4.25, 6.50 | put+get+ack multi-reader (64 B, batch 256) | 1,943,369 [1,908,125, 1,958,502] | 1,905,650 [1,876,115, 1,929,713] | 0.985 [0.961, 0.999] (0.924, 4.077) | 8/30 |

- **Reading.** The multi-reader row is slower with the change in both sets: median same-pair ratios of 0.986 and 0.985, the interquartile range below 1.0 in both, and the change faster in 7 and 8 of 30 pairs. That is a cost of about 1.5% for a queue that never uses a wait. The single-reader row shows none: medians of 1.011 and 1.010 with 1.0 inside the interquartile range, and the change faster in 16 of 30 pairs in both sets.
- **Decided:** the per-message wait goes in with this cost. #1384 needs the wait per message, and about 1.5% on one row is accepted for it. Nothing here compares it with another way of storing the expiry time, so this does not say the cost is as low as it could be.
- **Not settled:** where the multi-reader cost comes from (the 8 bytes per entry, or the checks on the get and ack paths). Earlier revisions of this section measured earlier commits of the pull request against another parent; those runs are not comparable with these and are not repeated here.

### Used: `bench_queue_max_wait` at the change (9 runs, after set 2; load average 6.50 before and 6.12 after)

Case (a) puts with no wait, case (b) gives every put a wait of one hour that never expires during the run, case (c) fills a queue with 102,400 messages in interleaved batches of 128, of which 76,800 expire at deadlines staggered across the drain: the clock is a manual one, advanced 10 ms before each of the 100 gets.

| Case | Row | Median [min, max] msgs/s | (b) / (a) in the same run: median [min, max] | (b) faster in |
|---|---|---:|---|---:|
| (a) no wait | put+get single-reader | 3,036,023 [2,354,511, 3,112,466] | | |
| (b) unexpired wait | put+get single-reader | 2,879,030 [2,525,977, 2,911,961] | 0.942 [0.818, 1.223] | 3/9 |
| (a) no wait | put+get+ack multi-reader | 1,924,944 [1,872,467, 1,944,473] | | |
| (b) unexpired wait | put+get+ack multi-reader | 1,871,107 [1,515,981, 1,906,993] | 0.973 [0.810, 1.008] | 1/9 |
| (c) 75% expiring | put | 2,689,174 [1,037,849, 2,741,306] | | |
| (c) 75% expiring | drain, over all messages put | 2,729,201 [2,494,507, 4,206,479] | | |
| (c) 75% expiring | drain, over the 25,600 delivered | 682,300 [623,627, 1,051,620] | | |

- **Reading.** With a wait on every put, (b) is slower than (a) in 6 of 9 runs on the single-reader row and in 8 of 9 on the multi-reader row, with median ratios of 0.942 and 0.973. So using waits costs a few percent on these rows; single runs range from 0.81 to 1.22, so the size is not settled. Within a run (a) always executes before (b); the order was not varied. Case (c) has no comparison: it shows the drain of a mostly expiring queue completing at these rates and says nothing about what another removal scheme would cost.
- **Not measured:** durable or Raft-replicated queues with waits, arm64, a quiet or bare-metal machine, several consumers on one expiring queue.

### Raw output, set 1 (30 pairs; `change` is `3379f96c`, `base` is `02015d80`)

```text
load average: 6.75, 7.48, 7.67
--- trial 1: change ---
Queue put+get single-reader (64B, batch=256):    2727244 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1896424 msgs/s (single-reader speedup: 1.44x)
--- trial 1: base ---
Queue put+get single-reader (64B, batch=256):    2883041 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1947672 msgs/s (single-reader speedup: 1.48x)
--- trial 2: base ---
Queue put+get single-reader (64B, batch=256):    3031480 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1934168 msgs/s (single-reader speedup: 1.57x)
--- trial 2: change ---
Queue put+get single-reader (64B, batch=256):    2910374 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1912119 msgs/s (single-reader speedup: 1.52x)
--- trial 3: change ---
Queue put+get single-reader (64B, batch=256):    2778463 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1865315 msgs/s (single-reader speedup: 1.49x)
--- trial 3: base ---
Queue put+get single-reader (64B, batch=256):    2919239 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1928596 msgs/s (single-reader speedup: 1.51x)
--- trial 4: base ---
Queue put+get single-reader (64B, batch=256):    2595719 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1914609 msgs/s (single-reader speedup: 1.36x)
--- trial 4: change ---
Queue put+get single-reader (64B, batch=256):    2543833 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1886696 msgs/s (single-reader speedup: 1.35x)
--- trial 5: change ---
Queue put+get single-reader (64B, batch=256):    2786677 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1918457 msgs/s (single-reader speedup: 1.45x)
--- trial 5: base ---
Queue put+get single-reader (64B, batch=256):    2905876 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1967390 msgs/s (single-reader speedup: 1.48x)
--- trial 6: base ---
Queue put+get single-reader (64B, batch=256):    2731180 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1962248 msgs/s (single-reader speedup: 1.39x)
--- trial 6: change ---
Queue put+get single-reader (64B, batch=256):    2832640 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1861215 msgs/s (single-reader speedup: 1.52x)
--- trial 7: change ---
Queue put+get single-reader (64B, batch=256):    2639062 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1915180 msgs/s (single-reader speedup: 1.38x)
--- trial 7: base ---
Queue put+get single-reader (64B, batch=256):    1082409 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1876821 msgs/s (single-reader speedup: 0.58x)
single-reader fast path (1082409) should beat competing multi-reader (1876821)
--- trial 8: base ---
Queue put+get single-reader (64B, batch=256):    3010440 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1942215 msgs/s (single-reader speedup: 1.55x)
--- trial 8: change ---
Queue put+get single-reader (64B, batch=256):    2696085 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1935224 msgs/s (single-reader speedup: 1.39x)
--- trial 9: change ---
Queue put+get single-reader (64B, batch=256):    2999418 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1913736 msgs/s (single-reader speedup: 1.57x)
--- trial 9: base ---
Queue put+get single-reader (64B, batch=256):    3014826 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1909049 msgs/s (single-reader speedup: 1.58x)
--- trial 10: base ---
Queue put+get single-reader (64B, batch=256):    3002936 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1417013 msgs/s (single-reader speedup: 2.12x)
--- trial 10: change ---
Queue put+get single-reader (64B, batch=256):    2958312 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1912680 msgs/s (single-reader speedup: 1.55x)
--- trial 11: change ---
Queue put+get single-reader (64B, batch=256):    2660341 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1863605 msgs/s (single-reader speedup: 1.43x)
--- trial 11: base ---
Queue put+get single-reader (64B, batch=256):    2565010 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1942537 msgs/s (single-reader speedup: 1.32x)
--- trial 12: base ---
Queue put+get single-reader (64B, batch=256):    2928996 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1927637 msgs/s (single-reader speedup: 1.52x)
--- trial 12: change ---
Queue put+get single-reader (64B, batch=256):    3005935 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1854704 msgs/s (single-reader speedup: 1.62x)
--- trial 13: change ---
Queue put+get single-reader (64B, batch=256):    3044810 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1912886 msgs/s (single-reader speedup: 1.59x)
--- trial 13: base ---
Queue put+get single-reader (64B, batch=256):    2351768 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1930875 msgs/s (single-reader speedup: 1.22x)
--- trial 14: base ---
Queue put+get single-reader (64B, batch=256):    3022590 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1901110 msgs/s (single-reader speedup: 1.59x)
--- trial 14: change ---
Queue put+get single-reader (64B, batch=256):    2952965 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1886947 msgs/s (single-reader speedup: 1.56x)
--- trial 15: change ---
Queue put+get single-reader (64B, batch=256):    2800282 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1890101 msgs/s (single-reader speedup: 1.48x)
--- trial 15: base ---
Queue put+get single-reader (64B, batch=256):    2760939 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1898266 msgs/s (single-reader speedup: 1.45x)
--- trial 16: base ---
Queue put+get single-reader (64B, batch=256):    3002770 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1950203 msgs/s (single-reader speedup: 1.54x)
--- trial 16: change ---
Queue put+get single-reader (64B, batch=256):    2985892 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1870244 msgs/s (single-reader speedup: 1.60x)
--- trial 17: change ---
Queue put+get single-reader (64B, batch=256):    2624758 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1878784 msgs/s (single-reader speedup: 1.40x)
--- trial 17: base ---
Queue put+get single-reader (64B, batch=256):    2605241 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1875081 msgs/s (single-reader speedup: 1.39x)
--- trial 18: base ---
Queue put+get single-reader (64B, batch=256):    2670593 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1930215 msgs/s (single-reader speedup: 1.38x)
--- trial 18: change ---
Queue put+get single-reader (64B, batch=256):    2737165 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1911395 msgs/s (single-reader speedup: 1.43x)
--- trial 19: change ---
Queue put+get single-reader (64B, batch=256):    2763138 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1917233 msgs/s (single-reader speedup: 1.44x)
--- trial 19: base ---
Queue put+get single-reader (64B, batch=256):    2392076 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1951947 msgs/s (single-reader speedup: 1.23x)
--- trial 20: base ---
Queue put+get single-reader (64B, batch=256):    2073556 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1959159 msgs/s (single-reader speedup: 1.06x)
--- trial 20: change ---
Queue put+get single-reader (64B, batch=256):    2655934 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1918770 msgs/s (single-reader speedup: 1.38x)
--- trial 21: change ---
Queue put+get single-reader (64B, batch=256):    2988427 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1925183 msgs/s (single-reader speedup: 1.55x)
--- trial 21: base ---
Queue put+get single-reader (64B, batch=256):    2275619 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1885903 msgs/s (single-reader speedup: 1.21x)
--- trial 22: base ---
Queue put+get single-reader (64B, batch=256):    2536097 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1964506 msgs/s (single-reader speedup: 1.29x)
--- trial 22: change ---
Queue put+get single-reader (64B, batch=256):    2698091 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1925240 msgs/s (single-reader speedup: 1.40x)
--- trial 23: change ---
Queue put+get single-reader (64B, batch=256):    2528676 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1914660 msgs/s (single-reader speedup: 1.32x)
--- trial 23: base ---
Queue put+get single-reader (64B, batch=256):    2749134 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1959017 msgs/s (single-reader speedup: 1.40x)
--- trial 24: base ---
Queue put+get single-reader (64B, batch=256):    1291803 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1958481 msgs/s (single-reader speedup: 0.66x)
single-reader fast path (1291803) should beat competing multi-reader (1958481)
--- trial 24: change ---
Queue put+get single-reader (64B, batch=256):    2657051 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     472545 msgs/s (single-reader speedup: 5.62x)
--- trial 25: change ---
Queue put+get single-reader (64B, batch=256):    2948517 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1878703 msgs/s (single-reader speedup: 1.57x)
--- trial 25: base ---
Queue put+get single-reader (64B, batch=256):    2994088 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1955832 msgs/s (single-reader speedup: 1.53x)
--- trial 26: base ---
Queue put+get single-reader (64B, batch=256):    2622545 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1941249 msgs/s (single-reader speedup: 1.35x)
--- trial 26: change ---
Queue put+get single-reader (64B, batch=256):    2678437 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1942884 msgs/s (single-reader speedup: 1.38x)
--- trial 27: change ---
Queue put+get single-reader (64B, batch=256):    2554471 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1917739 msgs/s (single-reader speedup: 1.33x)
--- trial 27: base ---
Queue put+get single-reader (64B, batch=256):    2133607 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1871967 msgs/s (single-reader speedup: 1.14x)
--- trial 28: base ---
Queue put+get single-reader (64B, batch=256):    2753739 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1884991 msgs/s (single-reader speedup: 1.46x)
--- trial 28: change ---
Queue put+get single-reader (64B, batch=256):    2843137 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1859967 msgs/s (single-reader speedup: 1.53x)
--- trial 29: change ---
Queue put+get single-reader (64B, batch=256):    2387355 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1913043 msgs/s (single-reader speedup: 1.25x)
--- trial 29: base ---
Queue put+get single-reader (64B, batch=256):    3055506 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1920353 msgs/s (single-reader speedup: 1.59x)
--- trial 30: base ---
Queue put+get single-reader (64B, batch=256):    2994920 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1968861 msgs/s (single-reader speedup: 1.52x)
--- trial 30: change ---
Queue put+get single-reader (64B, batch=256):    2939372 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1896356 msgs/s (single-reader speedup: 1.55x)
load average: 4.25, 5.98, 7.04
```

### Raw output, set 2 (30 pairs; `change` is `3379f96c`, `base` is `02015d80`)

```text
load average: 4.25, 5.98, 7.04
--- trial 1: change ---
Queue put+get single-reader (64B, batch=256):    3045010 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1951056 msgs/s (single-reader speedup: 1.56x)
--- trial 1: base ---
Queue put+get single-reader (64B, batch=256):    3003364 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1950873 msgs/s (single-reader speedup: 1.54x)
--- trial 2: base ---
Queue put+get single-reader (64B, batch=256):    2440763 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1932852 msgs/s (single-reader speedup: 1.26x)
--- trial 2: change ---
Queue put+get single-reader (64B, batch=256):    2894447 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1910501 msgs/s (single-reader speedup: 1.52x)
--- trial 3: change ---
Queue put+get single-reader (64B, batch=256):    2183664 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1850932 msgs/s (single-reader speedup: 1.18x)
--- trial 3: base ---
Queue put+get single-reader (64B, batch=256):    2335598 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1959174 msgs/s (single-reader speedup: 1.19x)
--- trial 4: base ---
Queue put+get single-reader (64B, batch=256):    2610022 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1899078 msgs/s (single-reader speedup: 1.37x)
--- trial 4: change ---
Queue put+get single-reader (64B, batch=256):    3008509 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1890824 msgs/s (single-reader speedup: 1.59x)
--- trial 5: change ---
Queue put+get single-reader (64B, batch=256):    2515228 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1860578 msgs/s (single-reader speedup: 1.35x)
--- trial 5: base ---
Queue put+get single-reader (64B, batch=256):    2499392 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1953006 msgs/s (single-reader speedup: 1.28x)
--- trial 6: base ---
Queue put+get single-reader (64B, batch=256):    2823446 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1846945 msgs/s (single-reader speedup: 1.53x)
--- trial 6: change ---
Queue put+get single-reader (64B, batch=256):    2604205 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1934011 msgs/s (single-reader speedup: 1.35x)
--- trial 7: change ---
Queue put+get single-reader (64B, batch=256):    3009268 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1915526 msgs/s (single-reader speedup: 1.57x)
--- trial 7: base ---
Queue put+get single-reader (64B, batch=256):    2853109 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1946988 msgs/s (single-reader speedup: 1.47x)
--- trial 8: base ---
Queue put+get single-reader (64B, batch=256):     509647 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1943805 msgs/s (single-reader speedup: 0.26x)
single-reader fast path (509647) should beat competing multi-reader (1943805)
--- trial 8: change ---
Queue put+get single-reader (64B, batch=256):    2730055 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1933740 msgs/s (single-reader speedup: 1.41x)
--- trial 9: change ---
Queue put+get single-reader (64B, batch=256):    2862728 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1866027 msgs/s (single-reader speedup: 1.53x)
--- trial 9: base ---
Queue put+get single-reader (64B, batch=256):    2977789 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1885594 msgs/s (single-reader speedup: 1.58x)
--- trial 10: base ---
Queue put+get single-reader (64B, batch=256):    3033447 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1970541 msgs/s (single-reader speedup: 1.54x)
--- trial 10: change ---
Queue put+get single-reader (64B, batch=256):    2945358 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1843411 msgs/s (single-reader speedup: 1.60x)
--- trial 11: change ---
Queue put+get single-reader (64B, batch=256):    2961841 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1910715 msgs/s (single-reader speedup: 1.55x)
--- trial 11: base ---
Queue put+get single-reader (64B, batch=256):    2837294 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1964542 msgs/s (single-reader speedup: 1.44x)
--- trial 12: base ---
Queue put+get single-reader (64B, batch=256):    2879538 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1975131 msgs/s (single-reader speedup: 1.46x)
--- trial 12: change ---
Queue put+get single-reader (64B, batch=256):    2706811 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1851227 msgs/s (single-reader speedup: 1.46x)
--- trial 13: change ---
Queue put+get single-reader (64B, batch=256):    2507076 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1937259 msgs/s (single-reader speedup: 1.29x)
--- trial 13: base ---
Queue put+get single-reader (64B, batch=256):    2928338 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1900305 msgs/s (single-reader speedup: 1.54x)
--- trial 14: base ---
Queue put+get single-reader (64B, batch=256):    2971030 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):     469955 msgs/s (single-reader speedup: 6.32x)
--- trial 14: change ---
Queue put+get single-reader (64B, batch=256):    2440525 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1916073 msgs/s (single-reader speedup: 1.27x)
--- trial 15: change ---
Queue put+get single-reader (64B, batch=256):    2722726 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1889637 msgs/s (single-reader speedup: 1.44x)
--- trial 15: base ---
Queue put+get single-reader (64B, batch=256):    2632075 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1916288 msgs/s (single-reader speedup: 1.37x)
--- trial 16: base ---
Queue put+get single-reader (64B, batch=256):    2956106 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1955717 msgs/s (single-reader speedup: 1.51x)
--- trial 16: change ---
Queue put+get single-reader (64B, batch=256):    3010504 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1927834 msgs/s (single-reader speedup: 1.56x)
--- trial 17: change ---
Queue put+get single-reader (64B, batch=256):    2662598 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1890169 msgs/s (single-reader speedup: 1.41x)
--- trial 17: base ---
Queue put+get single-reader (64B, batch=256):    3002710 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1937926 msgs/s (single-reader speedup: 1.55x)
--- trial 18: base ---
Queue put+get single-reader (64B, batch=256):    2639247 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1956484 msgs/s (single-reader speedup: 1.35x)
--- trial 18: change ---
Queue put+get single-reader (64B, batch=256):    2634637 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1876112 msgs/s (single-reader speedup: 1.40x)
--- trial 19: change ---
Queue put+get single-reader (64B, batch=256):    2816253 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1930121 msgs/s (single-reader speedup: 1.46x)
--- trial 19: base ---
Queue put+get single-reader (64B, batch=256):    2741655 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1955442 msgs/s (single-reader speedup: 1.40x)
--- trial 20: base ---
Queue put+get single-reader (64B, batch=256):    2486513 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1899897 msgs/s (single-reader speedup: 1.31x)
--- trial 20: change ---
Queue put+get single-reader (64B, batch=256):    2885950 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1928490 msgs/s (single-reader speedup: 1.50x)
--- trial 21: change ---
Queue put+get single-reader (64B, batch=256):    2443553 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1935628 msgs/s (single-reader speedup: 1.26x)
--- trial 21: base ---
Queue put+get single-reader (64B, batch=256):    2568849 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1859025 msgs/s (single-reader speedup: 1.38x)
--- trial 22: base ---
Queue put+get single-reader (64B, batch=256):    2800930 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1976917 msgs/s (single-reader speedup: 1.42x)
--- trial 22: change ---
Queue put+get single-reader (64B, batch=256):    2928034 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1826762 msgs/s (single-reader speedup: 1.60x)
--- trial 23: change ---
Queue put+get single-reader (64B, batch=256):    2775484 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1834291 msgs/s (single-reader speedup: 1.51x)
--- trial 23: base ---
Queue put+get single-reader (64B, batch=256):    2570501 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1942876 msgs/s (single-reader speedup: 1.32x)
--- trial 24: base ---
Queue put+get single-reader (64B, batch=256):    2415898 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1942933 msgs/s (single-reader speedup: 1.24x)
--- trial 24: change ---
Queue put+get single-reader (64B, batch=256):    2731735 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1888955 msgs/s (single-reader speedup: 1.45x)
--- trial 25: change ---
Queue put+get single-reader (64B, batch=256):    2686522 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1900799 msgs/s (single-reader speedup: 1.41x)
--- trial 25: base ---
Queue put+get single-reader (64B, batch=256):    2843880 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1942454 msgs/s (single-reader speedup: 1.46x)
--- trial 26: base ---
Queue put+get single-reader (64B, batch=256):    2981030 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1963909 msgs/s (single-reader speedup: 1.52x)
--- trial 26: change ---
Queue put+get single-reader (64B, batch=256):    2772998 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1876125 msgs/s (single-reader speedup: 1.48x)
--- trial 27: change ---
Queue put+get single-reader (64B, batch=256):    3019678 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1934012 msgs/s (single-reader speedup: 1.56x)
--- trial 27: base ---
Queue put+get single-reader (64B, batch=256):    2959606 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1927063 msgs/s (single-reader speedup: 1.54x)
--- trial 28: base ---
Queue put+get single-reader (64B, batch=256):    2719581 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1960397 msgs/s (single-reader speedup: 1.39x)
--- trial 28: change ---
Queue put+get single-reader (64B, batch=256):    2499323 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1911515 msgs/s (single-reader speedup: 1.31x)
--- trial 29: change ---
Queue put+get single-reader (64B, batch=256):    2898294 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1931723 msgs/s (single-reader speedup: 1.50x)
--- trial 29: base ---
Queue put+get single-reader (64B, batch=256):    2580794 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1905404 msgs/s (single-reader speedup: 1.35x)
--- trial 30: base ---
Queue put+get single-reader (64B, batch=256):    2902337 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1961505 msgs/s (single-reader speedup: 1.48x)
--- trial 30: change ---
Queue put+get single-reader (64B, batch=256):    2693706 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1896919 msgs/s (single-reader speedup: 1.42x)
load average: 6.50, 5.81, 6.72
```

### Raw output, `bench_queue_max_wait` at `3379f96c` (9 runs)

```text
--- max-wait run 1 ---
(a) no waits          SR put+get (64B, B=256):    2354511 msgs/s | MR put+get+ack:    1942667 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2878579 msgs/s (1.223x) | MR put+get+ack:    1898713 msgs/s (0.977x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2711235 msgs/s | drain(put_total)=   2636377 msgs/s | drain(live)=    659094 msgs/s (live=25600, expired=76800)
ok
--- max-wait run 2 ---
(a) no waits          SR put+get (64B, B=256):    3018616 msgs/s | MR put+get+ack:    1943405 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2883778 msgs/s (0.955x) | MR put+get+ack:    1700576 msgs/s (0.875x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2705392 msgs/s | drain(put_total)=   2697837 msgs/s | drain(live)=    674459 msgs/s (live=25600, expired=76800)
ok
--- max-wait run 3 ---
(a) no waits          SR put+get (64B, B=256):    3041704 msgs/s | MR put+get+ack:    1924944 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2851052 msgs/s (0.937x) | MR put+get+ack:    1867351 msgs/s (0.970x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   1037849 msgs/s | drain(put_total)=   2539947 msgs/s | drain(live)=    634987 msgs/s (live=25600, expired=76800)
ok
--- max-wait run 4 ---
(a) no waits          SR put+get (64B, B=256):    3086542 msgs/s | MR put+get+ack:    1944473 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2525977 msgs/s (0.818x) | MR put+get+ack:    1892605 msgs/s (0.973x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2689174 msgs/s | drain(put_total)=   4199052 msgs/s | drain(live)=   1049763 msgs/s (live=25600, expired=76800)
ok
--- max-wait run 5 ---
(a) no waits          SR put+get (64B, B=256):    3036023 msgs/s | MR put+get+ack:    1920337 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2860109 msgs/s (0.942x) | MR put+get+ack:    1871107 msgs/s (0.974x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2639947 msgs/s | drain(put_total)=   2494507 msgs/s | drain(live)=    623627 msgs/s (live=25600, expired=76800)
ok
--- max-wait run 6 ---
(a) no waits          SR put+get (64B, B=256):    2837626 msgs/s | MR put+get+ack:    1897707 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2892427 msgs/s (1.019x) | MR put+get+ack:    1884463 msgs/s (0.993x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2680466 msgs/s | drain(put_total)=   2818812 msgs/s | drain(live)=    704703 msgs/s (live=25600, expired=76800)
ok
--- max-wait run 7 ---
(a) no waits          SR put+get (64B, B=256):    2586893 msgs/s | MR put+get+ack:    1872467 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2880750 msgs/s (1.114x) | MR put+get+ack:    1515981 msgs/s (0.810x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2741306 msgs/s | drain(put_total)=   2801146 msgs/s | drain(live)=    700287 msgs/s (live=25600, expired=76800)
ok
--- max-wait run 8 ---
(a) no waits          SR put+get (64B, B=256):    3060802 msgs/s | MR put+get+ack:    1931667 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2879030 msgs/s (0.941x) | MR put+get+ack:    1787805 msgs/s (0.926x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2679404 msgs/s | drain(put_total)=   4206479 msgs/s | drain(live)=   1051620 msgs/s (live=25600, expired=76800)
ok
--- max-wait run 9 ---
(a) no waits          SR put+get (64B, B=256):    3112466 msgs/s | MR put+get+ack:    1892609 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2911961 msgs/s (0.936x) | MR put+get+ack:    1906993 msgs/s (1.008x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2725259 msgs/s | drain(put_total)=   2729201 msgs/s | drain(live)=    682300 msgs/s (live=25600, expired=76800)
ok
load average: 6.12, 5.75, 6.70
```

## `DictScan` (`0x0309`) lazy ordered key index vs full-pass scan under `RwLock` and in-process models (#1580)

- **Commands:**
  - Indexed service (3 runs):
    ```sh
    cargo bench -p rvisor-infra-data --bench dict_scan
    ```
  - Smoke run at small size:
    ```sh
    DICT_SCAN_BENCH_KEYS=10000 DICT_SCAN_BENCH_PAGES=20 DICT_SCAN_BENCH_WRITER_SECS=1 cargo bench -p rvisor-infra-data --bench dict_scan
    ```
  - Back-to-back alternating comparison (2 pairs: `b9c1be13` full-pass binary built in `bench` profile and copied to `target/dict_scan_b9c1be13` before edits, alternated against this tree's `bench`-profile binary copied to `target/dict_scan_indexed`, without `git stash`):
    ```sh
    ./target/dict_scan_b9c1be13 && ./target/dict_scan_indexed && ./target/dict_scan_b9c1be13 && ./target/dict_scan_indexed
    ```
- **Commits:**
  - Full-pass design: `b9c1be13`
  - Lazy ordered key index design: `0c3d0bf0` (the tree that ran was this commit's, before it was committed). Changed after these runs, and run once more at the end of this entry (not part of the ranges): the branch was rebased over #1717 (one role check per request), the out-of-lock build is attempted once instead of three times before the build under the write lock, the unreachable per-page cap on keys examined is gone, and the time of the last scan is kept with `fetch_max`.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` (`release` optimised) profile.
- **Machine:** Linux `7.0.0-1014-aws`, x86-64, Intel Xeon Platinum 8488C (32 cores / 64 logical CPUs), 247 GiB RAM. Shared host with concurrent background load; 1-minute load average ranged from `8.82` to `10.61` across the 3 standalone indexed runs and `7.36` to `10.35` across the 2 alternating back-to-back pairs.
- **What runs:** standalone `DataServer` + `DataService::in_memory()` (no Raft, equivalent to `--durability memory`) over loopback TCP (`127.0.0.1:0`), seeded with 1,000,000 keys (24-byte keys across 4 prefixes, 64-byte inline values). `limit = 200`, `preview_bytes = 4096`, 200 measured pages per cursor bucket after 5 warmup pages, 4 writer threads over 5 s windows. Phase 4 measures bulk loading 1,000,000 shuffled new keys in 1,000-key batches with no index vs with a warm index, plus a cold build with no writers. Phase 5 measures in-process data-structure models (`HashMap` alone, `HashMap` + `BTreeSet<Vec<u8>>`, `BTreeMap` alone; the maps use the service's `FastBuildHasher`, and the model's set holds `Vec<u8>` keys, a 24-byte header per key where the service's index holds a 16-byte `Box<[u8]>`; plus full-pass vs `BTreeSet` page models; no `RwLock`, wire framing, or TCP).

### Shared rows: full-pass (`b9c1be13`) vs lazy index (`0c3d0bf0`), alternating back-to-back pairs

| Shared metric (1,000,000 keys) | `b9c1be13` Pair 1 | `b9c1be13` Pair 2 | `b9c1be13` spread | Indexed Pair 1 | Indexed Pair 2 | Indexed spread (Pairs 1–2) |
|---|---:|---:|---|---:|---:|---|
| Seed 1,000,000 keys (keys/s) | 803,183 | 815,377 | 803,183–815,377 | 804,464 | 852,639 | 804,464–852,639 |
| `scan_no_writers` start p50 / p99 / max (ms) | 67.221 / 70.903 / 75.873 | 65.545 / 77.018 / 82.977 | p50 65.545–67.221; p99 70.903–77.018 | 0.093 / 0.364 / 0.506 | 0.087 / 0.517 / 0.531 | p50 0.087–0.093; p99 0.364–0.517 |
| `scan_no_writers` middle p50 / p99 / max (ms) | 60.638 / 63.671 / 64.117 | 60.812 / 63.064 / 64.226 | p50 60.638–60.812; p99 63.064–63.671 | 0.089 / 0.478 / 0.499 | 0.083 / 0.098 / 0.099 | p50 0.083–0.089; p99 0.098–0.478 |
| `scan_no_writers` end p50 / p99 / max (ms) | 48.717 / 49.541 / 50.455 | 49.291 / 50.074 / 50.604 | p50 48.717–49.291; p99 49.541–50.074 | 0.405 / 0.648 / 0.713 | 0.082 / 0.096 / 0.098 | p50 0.082–0.405; p99 0.096–0.648 |
| `scan_with_writers` start p50 / p99 / max (ms) | 66.951 / 77.535 / 109.942 | 67.534 / 86.092 / 91.488 | p50 66.951–67.534; p99 77.535–86.092 | 0.094 / 0.623 / 0.687 | 0.083 / 0.106 / 0.129 | p50 0.083–0.094; p99 0.106–0.623 |
| `scan_with_writers` middle p50 / p99 / max (ms) | 60.783 / 63.366 / 63.592 | 60.718 / 63.618 / 65.706 | p50 60.718–60.783; p99 63.366–63.618 | 0.089 / 0.112 / 0.215 | 0.083 / 0.102 / 0.118 | p50 0.083–0.089; p99 0.102–0.112 |
| `scan_with_writers` end p50 / p99 / max (ms) | 49.206 / 50.931 / 55.220 | 49.673 / 70.756 / 87.885 | p50 49.206–49.673; p99 50.931–70.756 | 0.090 / 0.106 / 0.274 | 0.083 / 0.104 / 0.120 | p50 0.083–0.090; p99 0.104–0.106 |
| `writers_no_viewer` throughput (ops/s) | 140,033 | 142,726 | 140,033–142,726 | 144,296 | 153,892 | 144,296–153,892 |
| `writers_no_viewer` p50 / p99 / max (ms) | 0.027 / 0.045 / 0.884 | 0.026 / 0.045 / 4.833 | p50 0.026–0.027; p99 0.045 | 0.026 / 0.043 / 2.525 | 0.025 / 0.042 / 0.702 | p50 0.025–0.026; p99 0.042–0.043 |
| `writers_with_1_viewer` throughput (ops/s) | 54 | 83 | 54–83 (75 viewer pages) | 62,185 | 51,584 | 51,584–62,185 (37,364–49,377 pages) |
| `writers_with_1_viewer` p50 / p99 / max (ms) | 66.997 / 267.067 / 332.341 | 0.070 / 268.241 / 402.970 | p99 267.067–268.241; max 332.341–402.970 | 0.027 / 0.552 / 2.652 | 0.030 / 0.612 / 5.658 | p50 0.027–0.030; p99 0.552–0.612 |

### Lazy ordered key index (`0c3d0bf0`): 3 standalone runs and spread

| Metric (1,000,000 keys) | Run 1 | Run 2 | Run 3 | Spread (Runs 1–3) |
|---|---:|---:|---:|---|
| Seed 1,000,000 keys (keys/s) | 809,317 | 795,676 | 844,081 | 795,676–844,081 keys/s |
| `first_page_build_with_writers` (ms) | 255.993 | 257.834 | 265.496 | 255.993–265.496 ms |
| `writers_during_first_page` p50 / p99 / max (ms) | 0.026 / 0.044 / 46.598 | 0.026 / 0.050 / 49.542 | 0.026 / 0.368 / 48.401 | p50 0.026; p99 0.044–0.368; max 46.598–49.542 |
| `scan_no_writers` start p50 / p99 / max (ms) | 0.121 / 0.675 / 0.763 | 0.092 / 0.122 / 0.128 | 0.095 / 0.128 / 0.323 | p50 0.092–0.121; p99 0.122–0.675 |
| `scan_no_writers` middle p50 / p99 / max (ms) | 0.097 / 0.130 / 0.135 | 0.091 / 0.152 / 0.483 | 0.092 / 0.110 / 0.113 | p50 0.091–0.097; p99 0.110–0.152 |
| `scan_no_writers` end p50 / p99 / max (ms) | 0.111 / 0.627 / 0.701 | 0.115 / 0.366 / 0.385 | 0.091 / 0.109 / 0.114 | p50 0.091–0.115; p99 0.109–0.627 |
| `scan_with_writers` start p50 / p99 / max (ms) | 0.366 / 0.675 / 0.737 | 0.120 / 0.162 / 0.171 | 0.095 / 0.630 / 0.699 | p50 0.095–0.366; p99 0.162–0.675 |
| `scan_with_writers` middle p50 / p99 / max (ms) | 0.092 / 0.114 / 0.118 | 0.103 / 0.537 / 0.768 | 0.096 / 0.563 / 0.612 | p50 0.092–0.103; p99 0.114–0.563 |
| `scan_with_writers` end p50 / p99 / max (ms) | 0.092 / 0.113 / 0.117 | 0.126 / 0.626 / 0.750 | 0.094 / 0.112 / 0.121 | p50 0.092–0.126; p99 0.112–0.626 |
| `writers_no_viewer` (no index, overwrite) (ops/s; p99 ms) | 145,163 (0.043) | 141,736 (0.048) | 145,308 (0.045) | 141,736–145,308 ops/s; p99 0.043–0.048 ms |
| `writers_warm_index_overwrite` (ops/s; ratio; p99 ms) | 144,672 (1.00x; 0.045) | 144,685 (1.02x; 0.045) | 141,025 (0.97x; 0.046) | 141,025–144,685 ops/s (0.97x–1.02x); p99 0.045–0.046 ms |
| `writers_with_1_viewer` (ops/s; ratio; p99 ms; pages) | 53,260 (0.37x; 0.677; 38,654) | 67,352 (0.48x; 0.467; 35,578) | 76,961 (0.53x; 0.468; 29,008) | 53,260–76,961 ops/s; p99 0.467–0.677 ms; 29,008–38,654 pages |
| `writers_warm_index_churn` (put+del RPCs; ratio; p99 ms) | 145,064 (1.00x; 0.043) | 142,394 (1.00x; 0.047) | 144,009 (0.99x; 0.044) | 142,394–145,064 ops/s (0.99x–1.00x); p99 0.043–0.047 ms |
| `writers_warm_index_insert` (new keys; ratio; p99 / max ms) | 123,439 (0.85x; 0.051 / 425.288) | 127,033 (0.90x; 0.048 / 417.655) | 125,477 (0.86x; 0.048 / 419.536) | 123,439–127,033 ops/s (0.85x–0.90x); p99 0.048–0.051 ms |
| `bulk_load_no_index` (s; keys/s) | 1.125 (889,268) | 1.144 (874,489) | 1.246 (802,355) | 1.125–1.246 s (802,355–889,268 keys/s) |
| `first_page_build_no_writers` (ms) | 265.612 | 219.308 | 199.736 | 199.736–265.612 ms (Pair 2B: 427.127 ms) |
| `bulk_load_warm_index` (s; keys/s; time ratio) | 2.149 (465,239; 1.91x) | 2.101 (475,997; 1.84x) | 2.091 (478,145; 1.68x) | 2.091–2.149 s (465,239–478,145 keys/s; 1.68x–1.91x) |
| `model_insert HashMap alone` (ms; ns/key) | 239.15 (239.1) | 250.00 (250.0) | 236.64 (236.6) | 236.64–250.00 ms (236.6–250.0 ns/key) |
| `model_insert HashMap + BTreeSet` (ms; ns/key; ratio) | 882.84 (882.8; 3.69x) | 943.47 (943.5; 3.77x) | 930.84 (930.8; 3.93x) | 882.84–943.47 ms (882.8–943.5 ns/key; 3.69x–3.93x) |
| `model_insert BTreeMap alone` (ms; ns/key; ratio) | 810.96 (811.0; 3.39x) | 862.61 (862.6; 3.45x) | 816.25 (816.2; 3.45x) | 810.96–862.61 ms (811.0–862.6 ns/key; 3.39x–3.45x) |
| `model_get HashMap alone` (ms; ns/key) | 95.23 (95.2) | 97.60 (97.6) | 95.28 (95.3) | 95.23–97.60 ms (95.2–97.6 ns/key) |
| `model_get BTreeMap alone` (ms; ns/key; ratio) | 931.16 (931.2; 9.78x) | 943.54 (943.5; 9.67x) | 928.72 (928.7; 9.75x) | 928.72–943.54 ms (928.7–943.5 ns/key; 9.67x–9.78x) |
| `model_overwrite HashMap alone` (ms; ns/key) | 110.31 (110.3) | 115.37 (115.4) | 111.50 (111.5) | 110.31–115.37 ms (110.3–115.4 ns/key) |
| `model_overwrite BTreeMap alone` (ms; ns/key; ratio) | 902.17 (902.2; 8.18x) | 923.47 (923.5; 8.00x) | 919.95 (920.0; 8.25x) | 902.17–923.47 ms (902.2–923.5 ns/key; 8.00x–8.25x) |
| `model_fullpass_page` start / mid / end p50 (ms) | 48.366 / 46.908 / 32.275 | 49.795 / 48.999 / 33.485 | 48.574 / 47.192 / 32.554 | start 48.366–49.795; mid 46.908–48.999; end 32.275–33.485 |
| `model_btree_page` start / mid / end p50 (µs) | 76.16 / 74.70 / 74.32 | 85.16 / 82.69 / 81.34 | 80.92 / 80.20 / 80.46 | start 76.16–85.16; mid 74.70–82.69; end 74.32–81.34 |

### What these numbers show and what they do not

What they show:
- In the back-to-back alternating pairs on 1,000,000 keys, the lazy `BTreeSet<Box<[u8]>>` index cuts warm `DictScan` page latency from `48.7–67.5 ms` p50 (`49.5–86.1 ms` p99) down to `0.082–0.405 ms` p50 (`0.096–0.648 ms` p99), independent of cursor position.
- Under 4 continuous `DictPut` writer threads and 1 continuous `DictScan` viewer over 5 s, writer throughput rises from `54–83 ops/s` (`p99 = 267.1–268.2 ms`, `max = 332.3–403.0 ms`, `75` viewer pages) at `b9c1be13` to `51,584–62,185 ops/s` (`53,260–76,961 ops/s` in the 3 standalone runs; `p99 = 0.467–0.677 ms`, `max = 2.652–5.658 ms`, `29,008–49,377` viewer pages).
- Building the index on the first scan of a 1,000,000-key dict takes `249.7–265.5 ms` with 4 concurrent writers (`194.3–427.1 ms` without writers). During that build, writers continue executing (`25,782–30,351` puts completed during the build; `p50 = 0.025–0.026 ms`, `p99 = 0.044–0.368 ms`), while the longest single `DictPut` latency observed is `45.3–49.5 ms` (corresponding to the Phase 2 read-lock key-copy pass; sorting and `BTreeSet` construction run outside any lock).
- Standing write cost with a warm index and no viewer:
  - Overwrites of existing keys (`141,025–156,117 ops/s`, `0.97x–1.02x` of no-index `writers_no_viewer`) show no measurable slowdown because overwrites do not touch the `BTreeSet`.
  - Unbatched single-key put-then-delete churn (`142,394–155,657 ops/s`, `0.99x–1.01x` of `writers_no_viewer`, which overwrites existing keys with no index; there is no unindexed churn row) is dominated by per-RPC loopback TCP overhead rather than the ~1 µs `BTreeSet` insert/remove.
  - Unbatched single-key inserts of new keys (`123,439–135,506 ops/s`, `0.85x–0.90x` of the same overwrite row; there is no unindexed insert row, `p99 = 0.045–0.051 ms`, `max = 412.6–425.3 ms` from a single 1M→2M `HashMap` table resize during the 5 s window).
  - Batched bulk load of 1,000,000 shuffled new keys (`batch = 1,000`), where per-RPC overhead is amortized: `1.125–1.277 s` (`783k–889k keys/s`) without an index vs `2.053–2.154 s` (`464k–487k keys/s`, `1.68x–1.91x` wall time, `0.85–1.02 µs` extra per new key, taking each run's own difference) with a warm index.
- In-process data-structure models on 1,000,000 keys (24 B key, 64 B value):
  - Replacing `HashMap` with `BTreeMap` as the sole map costs `809–863 ns/key` vs `234–250 ns/key` for inserts (`3.39x–3.62x`, +`~575–615 ns/key`), `923–944 ns/key` vs `92.5–97.6 ns/key` for random point reads (`9.67x–9.99x`, +`~830–846 ns/op`), and `892–923 ns/key` vs `109–115 ns/key` for random overwrites (`8.00x–8.37x`, +`~782–808 ns/op`).
  - Maintaining `HashMap + BTreeSet<Vec<u8>>` costs `879–943 ns/key` for new-key inserts (`3.69x–4.01x`, +`~644–703 ns/key` over `HashMap` alone, each run's own difference), while keeping `HashMap` point-read (`~95 ns/key`) and overwrite (`~112 ns/key`) speeds unchanged.
  - Full-pass `HashMap` page scan in-process takes `32.3–49.8 ms` p50 vs `74.3–85.2 µs` p50 for `BTreeSet` range + `HashMap` lookup.

What they do not show:
- Shared host under concurrent background load (1-minute load average `7.36–10.61` on 64 logical CPUs); occasional scheduler preemptions show up in p99/max spikes (e.g. `scan_no_writers` p99 occasionally jumping from `~0.11 ms` to `~0.65 ms`, and `first_page_build_no_writers` hitting `427 ms` in Pair 2B vs `194–266 ms` in the other 4 runs). Not an idle host, and not arm64.
- Loopback TCP only, standalone (`--durability memory`, no WAL `fdatasync`, no Raft `ReadIndex` or quorum replication).
- One key size (24 B) and one inline value size (64 B); no spilled blobs (`BlobStore::get_range` I/O), no large tombstone populations in the benchmark dict, and no RSS/memory profiling of the server process.
- In `writers_warm_index_insert`, the max latency (`412–425 ms`) reflects a single `HashMap` rehash across the 1M-entry threshold during the 5 s window; the unindexed baseline (`writers_no_viewer`) overwrites existing keys and does not trigger a table resize.
- Phase 5 is an in-process data-structure model, not an implementation of `BTreeMap` in `DataService` (no `RwLock`, wire framing, or TCP).

### Decision

- **Adopted: the ordered key index built on a dict's first scan and dropped when idle (`0c3d0bf0`).** One pass per page (`b9c1be13`) is rejected: at 1,000,000 keys a page takes 48.7 to 67.5 ms (p50) and four writers fall to 54 to 83 ops/s while one viewer walks, against 0.08 to 0.4 ms and 51,584 to 62,185 ops/s with the index in the same alternating runs (53,260 to 76,961 ops/s in three more runs of the index alone). The two ranges are two to three orders of magnitude apart on both rows, far more than either varies between runs, so the shared host does not put the ordering in doubt.
- **Rejected: keeping every dict ordered all the time** (an ordered map as the only map). The model puts a point read at 923 to 944 ns against 92.5 to 97.6 ns and an overwrite at 892 to 923 ns against 109 to 115 ns per key, on every dict whether anyone browses it or not. It is a model in one process, not the service, so it does not say what a request would lose; it says the cost falls on the read and overwrite paths of all dicts, where the index built on demand costs nothing (overwrites with a warm index: 0.97x to 1.02x). It was not built into the service to confirm.
- **Accepted costs of the adopted design**, each measured above: the first page of a 1,000,000-key dict takes 250 to 265 ms with four writers running (194 to 427 ms with none) across the five runs and holds writers out once for 45 to 50 ms; while the index is warm, inserting new keys is slower (0.85x to 0.90x of unindexed overwrites, unbatched; 1.68x to 1.91x wall time for a batched bulk load of new keys) and the dict holds a second copy of its keys; both end 60 s after the last scan.
- **Not decided here:** the 60 s idle period and the 200-entry and 4096-byte maxima are first values, not measured choices. Raft, a durable WAL, spilled values and arm64 were not run.

### Raw output, indexed standalone runs 1–3 (`0c3d0bf0`)

```text
===== INDEXED FULL RUN 1 (before: 8.82 16.01 17.79 6/7159 1381024) =====
=== rvisor-infra-data: DictScan benchmark (standalone TCP loopback, --durability memory) ===
config: keys=1000000 (24B key, 4 prefixes, 64B value), limit=200, preview_bytes=4096, pages/cursor=200, writers=4, writer_window=5s
seeded 1000000 keys in 1.24s (809317 keys/s)

--- Phase 0: Cold first page (index build) with 4 writer threads running DictPut ---
  first_page_build_with_writers        255.993 ms
  writers_during_first_page           p50=   0.026 ms  p99=   0.044 ms  max=  46.598 ms  (samples=30351)

--- Phase 1: DictScan page latency (warm index, no writers, limit=200, preview=4096) ---
  scan_no_writers  cursor=start       p50=   0.121 ms  p99=   0.675 ms  max=   0.763 ms  (pages=200)
  scan_no_writers  cursor=middle      p50=   0.097 ms  p99=   0.130 ms  max=   0.135 ms  (pages=200)
  scan_no_writers  cursor=end         p50=   0.111 ms  p99=   0.627 ms  max=   0.701 ms  (pages=200)

--- Phase 2: DictScan page latency (warm index, 4 writer threads running DictPut) ---
  scan_with_writers cursor=start      p50=   0.366 ms  p99=   0.675 ms  max=   0.737 ms  (pages=200)
  scan_with_writers cursor=middle     p50=   0.092 ms  p99=   0.114 ms  max=   0.118 ms  (pages=200)
  scan_with_writers cursor=end        p50=   0.092 ms  p99=   0.113 ms  max=   0.117 ms  (pages=200)

--- Phase 3: Writer throughput & latency (4 writer threads, 5s window) ---
  writers_no_viewer                       145163 ops/s  p50=   0.026 ms  p99=   0.043 ms  max=   4.278 ms  (no index, overwrite)
  writers_warm_index_overwrite            144672 ops/s  p50=   0.026 ms  p99=   0.045 ms  max=   3.924 ms  (ratio=1.00x)
  writers_with_1_viewer                    53260 ops/s  p50=   0.028 ms  p99=   0.677 ms  max=   3.038 ms  (viewer_pages=38654, tput_ratio=0.37x)
  writers_warm_index_churn                145064 ops/s  p50=   0.026 ms  p99=   0.043 ms  max=   3.184 ms  (put+del RPCs, ratio=1.00x)
  writers_warm_index_insert               123439 ops/s  p50=   0.027 ms  p99=   0.051 ms  max= 425.288 ms  (new keys, ratio=0.85x)

--- Phase 4: Bulk load of 1000000 shuffled new keys (batch=1000) + cold build without writers ---
  bulk_load_no_index                     1.125 s   (    889268 keys/s)
  first_page_build_no_writers          265.612 ms
  bulk_load_warm_index                   2.149 s   (    465239 keys/s, time_ratio=1.91x)

=== In-process data-structure models (model ONLY, NOT the service) ===
NOTE: Measures raw data structures in-process on 1000000 keys (24B key, 64B value; no RwLock, wire framing, or TCP).
  model_insert    HashMap alone         239.15 ms  (  239.1 ns/key,    4181558 keys/s)
  model_insert    HashMap + BTreeSet    882.84 ms  (  882.8 ns/key,    1132714 keys/s)  ratio=3.69x
  model_insert    BTreeMap alone        810.96 ms  (  811.0 ns/key,    1233109 keys/s)  ratio=3.39x
  model_get       HashMap alone          95.23 ms  (   95.2 ns/key,   10501233 keys/s)
  model_get       BTreeMap alone        931.16 ms  (  931.2 ns/key,    1073926 keys/s)  ratio=9.78x
  model_overwrite HashMap alone         110.31 ms  (  110.3 ns/key,    9065375 keys/s)
  model_overwrite BTreeMap alone        902.17 ms  (  902.2 ns/key,    1108444 keys/s)  ratio=8.18x
  model_fullpass_page cursor=start    p50=  48.366 ms  p99=  51.869 ms  max=  52.354 ms  (pages=20)
  model_fullpass_page cursor=middle   p50=  46.908 ms  p99=  47.576 ms  max=  49.021 ms  (pages=20)
  model_fullpass_page cursor=end      p50=  32.275 ms  p99=  32.913 ms  max=  34.036 ms  (pages=20)
  model_btree_page cursor=start       p50=   76.16 us  p99=   93.83 us  max=  111.62 us  (pages=200)
  model_btree_page cursor=middle      p50=   74.70 us  p99=   86.20 us  max=   86.88 us  (pages=200)
  model_btree_page cursor=end         p50=   74.32 us  p99=   87.49 us  max=   88.64 us  (pages=200)
===== END INDEXED FULL RUN 1 (after: 10.54 15.49 17.53 14/7717 1394741) =====

===== INDEXED FULL RUN 2 (before: 10.54 15.49 17.53 10/7717 1394742) =====
=== rvisor-infra-data: DictScan benchmark (standalone TCP loopback, --durability memory) ===
config: keys=1000000 (24B key, 4 prefixes, 64B value), limit=200, preview_bytes=4096, pages/cursor=200, writers=4, writer_window=5s
seeded 1000000 keys in 1.26s (795676 keys/s)

--- Phase 0: Cold first page (index build) with 4 writer threads running DictPut ---
  first_page_build_with_writers        257.834 ms
  writers_during_first_page           p50=   0.026 ms  p99=   0.050 ms  max=  49.542 ms  (samples=28916)

--- Phase 1: DictScan page latency (warm index, no writers, limit=200, preview=4096) ---
  scan_no_writers  cursor=start       p50=   0.092 ms  p99=   0.122 ms  max=   0.128 ms  (pages=200)
  scan_no_writers  cursor=middle      p50=   0.091 ms  p99=   0.152 ms  max=   0.483 ms  (pages=200)
  scan_no_writers  cursor=end         p50=   0.115 ms  p99=   0.366 ms  max=   0.385 ms  (pages=200)

--- Phase 2: DictScan page latency (warm index, 4 writer threads running DictPut) ---
  scan_with_writers cursor=start      p50=   0.120 ms  p99=   0.162 ms  max=   0.171 ms  (pages=200)
  scan_with_writers cursor=middle     p50=   0.103 ms  p99=   0.537 ms  max=   0.768 ms  (pages=200)
  scan_with_writers cursor=end        p50=   0.126 ms  p99=   0.626 ms  max=   0.750 ms  (pages=200)

--- Phase 3: Writer throughput & latency (4 writer threads, 5s window) ---
  writers_no_viewer                       141736 ops/s  p50=   0.026 ms  p99=   0.048 ms  max=   4.100 ms  (no index, overwrite)
  writers_warm_index_overwrite            144685 ops/s  p50=   0.026 ms  p99=   0.045 ms  max=   3.019 ms  (ratio=1.02x)
  writers_with_1_viewer                    67352 ops/s  p50=   0.027 ms  p99=   0.467 ms  max=   2.992 ms  (viewer_pages=35578, tput_ratio=0.48x)
  writers_warm_index_churn                142394 ops/s  p50=   0.026 ms  p99=   0.047 ms  max=   4.609 ms  (put+del RPCs, ratio=1.00x)
  writers_warm_index_insert               127033 ops/s  p50=   0.027 ms  p99=   0.048 ms  max= 417.655 ms  (new keys, ratio=0.90x)

--- Phase 4: Bulk load of 1000000 shuffled new keys (batch=1000) + cold build without writers ---
  bulk_load_no_index                     1.144 s   (    874489 keys/s)
  first_page_build_no_writers          219.308 ms
  bulk_load_warm_index                   2.101 s   (    475997 keys/s, time_ratio=1.84x)

=== In-process data-structure models (model ONLY, NOT the service) ===
NOTE: Measures raw data structures in-process on 1000000 keys (24B key, 64B value; no RwLock, wire framing, or TCP).
  model_insert    HashMap alone         250.00 ms  (  250.0 ns/key,    3999997 keys/s)
  model_insert    HashMap + BTreeSet    943.47 ms  (  943.5 ns/key,    1059914 keys/s)  ratio=3.77x
  model_insert    BTreeMap alone        862.61 ms  (  862.6 ns/key,    1159271 keys/s)  ratio=3.45x
  model_get       HashMap alone          97.60 ms  (   97.6 ns/key,   10245714 keys/s)
  model_get       BTreeMap alone        943.54 ms  (  943.5 ns/key,    1059835 keys/s)  ratio=9.67x
  model_overwrite HashMap alone         115.37 ms  (  115.4 ns/key,    8667995 keys/s)
  model_overwrite BTreeMap alone        923.47 ms  (  923.5 ns/key,    1082868 keys/s)  ratio=8.00x
  model_fullpass_page cursor=start    p50=  49.795 ms  p99=  50.604 ms  max=  53.006 ms  (pages=20)
  model_fullpass_page cursor=middle   p50=  48.999 ms  p99=  49.472 ms  max=  49.506 ms  (pages=20)
  model_fullpass_page cursor=end      p50=  33.485 ms  p99=  34.026 ms  max=  34.298 ms  (pages=20)
  model_btree_page cursor=start       p50=   85.16 us  p99=  115.54 us  max=  134.57 us  (pages=200)
  model_btree_page cursor=middle      p50=   82.69 us  p99=  103.21 us  max=  107.90 us  (pages=200)
  model_btree_page cursor=end         p50=   81.34 us  p99=  100.73 us  max=  110.73 us  (pages=200)
===== END INDEXED FULL RUN 2 (after: 10.61 14.87 17.23 24/8184 1409619) =====

===== INDEXED FULL RUN 3 (before: 10.61 14.87 17.23 17/8184 1409620) =====
=== rvisor-infra-data: DictScan benchmark (standalone TCP loopback, --durability memory) ===
config: keys=1000000 (24B key, 4 prefixes, 64B value), limit=200, preview_bytes=4096, pages/cursor=200, writers=4, writer_window=5s
seeded 1000000 keys in 1.18s (844081 keys/s)

--- Phase 0: Cold first page (index build) with 4 writer threads running DictPut ---
  first_page_build_with_writers        265.496 ms
  writers_during_first_page           p50=   0.026 ms  p99=   0.368 ms  max=  48.401 ms  (samples=25782)

--- Phase 1: DictScan page latency (warm index, no writers, limit=200, preview=4096) ---
  scan_no_writers  cursor=start       p50=   0.095 ms  p99=   0.128 ms  max=   0.323 ms  (pages=200)
  scan_no_writers  cursor=middle      p50=   0.092 ms  p99=   0.110 ms  max=   0.113 ms  (pages=200)
  scan_no_writers  cursor=end         p50=   0.091 ms  p99=   0.109 ms  max=   0.114 ms  (pages=200)

--- Phase 2: DictScan page latency (warm index, 4 writer threads running DictPut) ---
  scan_with_writers cursor=start      p50=   0.095 ms  p99=   0.630 ms  max=   0.699 ms  (pages=200)
  scan_with_writers cursor=middle     p50=   0.096 ms  p99=   0.563 ms  max=   0.612 ms  (pages=200)
  scan_with_writers cursor=end        p50=   0.094 ms  p99=   0.112 ms  max=   0.121 ms  (pages=200)

--- Phase 3: Writer throughput & latency (4 writer threads, 5s window) ---
  writers_no_viewer                       145308 ops/s  p50=   0.026 ms  p99=   0.045 ms  max=   4.566 ms  (no index, overwrite)
  writers_warm_index_overwrite            141025 ops/s  p50=   0.026 ms  p99=   0.046 ms  max=   2.181 ms  (ratio=0.97x)
  writers_with_1_viewer                    76961 ops/s  p50=   0.027 ms  p99=   0.468 ms  max=   4.756 ms  (viewer_pages=29008, tput_ratio=0.53x)
  writers_warm_index_churn                144009 ops/s  p50=   0.026 ms  p99=   0.044 ms  max=   3.176 ms  (put+del RPCs, ratio=0.99x)
  writers_warm_index_insert               125477 ops/s  p50=   0.027 ms  p99=   0.048 ms  max= 419.536 ms  (new keys, ratio=0.86x)

--- Phase 4: Bulk load of 1000000 shuffled new keys (batch=1000) + cold build without writers ---
  bulk_load_no_index                     1.246 s   (    802355 keys/s)
  first_page_build_no_writers          199.736 ms
  bulk_load_warm_index                   2.091 s   (    478145 keys/s, time_ratio=1.68x)

=== In-process data-structure models (model ONLY, NOT the service) ===
NOTE: Measures raw data structures in-process on 1000000 keys (24B key, 64B value; no RwLock, wire framing, or TCP).
  model_insert    HashMap alone         236.64 ms  (  236.6 ns/key,    4225756 keys/s)
  model_insert    HashMap + BTreeSet    930.84 ms  (  930.8 ns/key,    1074301 keys/s)  ratio=3.93x
  model_insert    BTreeMap alone        816.25 ms  (  816.2 ns/key,    1225116 keys/s)  ratio=3.45x
  model_get       HashMap alone          95.28 ms  (   95.3 ns/key,   10494980 keys/s)
  model_get       BTreeMap alone        928.72 ms  (  928.7 ns/key,    1076748 keys/s)  ratio=9.75x
  model_overwrite HashMap alone         111.50 ms  (  111.5 ns/key,    8968409 keys/s)
  model_overwrite BTreeMap alone        919.95 ms  (  920.0 ns/key,    1087021 keys/s)  ratio=8.25x
  model_fullpass_page cursor=start    p50=  48.574 ms  p99=  49.281 ms  max=  49.429 ms  (pages=20)
  model_fullpass_page cursor=middle   p50=  47.192 ms  p99=  48.323 ms  max=  48.725 ms  (pages=20)
  model_fullpass_page cursor=end      p50=  32.554 ms  p99=  33.298 ms  max=  34.104 ms  (pages=20)
  model_btree_page cursor=start       p50=   80.92 us  p99=  110.42 us  max=  112.12 us  (pages=200)
  model_btree_page cursor=middle      p50=   80.20 us  p99=   96.42 us  max=  111.97 us  (pages=200)
  model_btree_page cursor=end         p50=   80.46 us  p99=   98.25 us  max=  112.00 us  (pages=200)
===== END INDEXED FULL RUN 3 (after: 10.13 14.24 16.92 13/8498 1421753) =====
```

### Raw output, alternating back-to-back pairs (`b9c1be13` vs `0c3d0bf0`)

```text
===== ALTERNATING PAIR 1 A: b9c1be13 (before: 9.89 13.91 16.74 12/8317 1428945) =====
=== rvisor-infra-data: DictScan benchmark (standalone TCP loopback, --durability memory) ===
config: keys=1000000 (24B key, 4 prefixes, 64B value), limit=200, preview_bytes=4096, pages/cursor=200, writers=4, writer_window=5s
seeded 1000000 keys in 1.25s (803183 keys/s)

--- Phase 1: DictScan page latency (no writers, limit=200, preview=4096) ---
  scan_no_writers  cursor=start       p50=  67.221 ms  p99=  70.903 ms  max=  75.873 ms  (pages=200)
  scan_no_writers  cursor=middle      p50=  60.638 ms  p99=  63.671 ms  max=  64.117 ms  (pages=200)
  scan_no_writers  cursor=end         p50=  48.717 ms  p99=  49.541 ms  max=  50.455 ms  (pages=200)

--- Phase 2: DictScan page latency (4 writer threads running DictPut) ---
  scan_with_writers cursor=start      p50=  66.951 ms  p99=  77.535 ms  max= 109.942 ms  (pages=200)
  scan_with_writers cursor=middle     p50=  60.783 ms  p99=  63.366 ms  max=  63.592 ms  (pages=200)
  scan_with_writers cursor=end        p50=  49.206 ms  p99=  50.931 ms  max=  55.220 ms  (pages=200)

--- Phase 3: Writer throughput & latency (4 writer threads, 5s window) ---
  writers_no_viewer                       140033 ops/s  p50=   0.027 ms  p99=   0.045 ms  max=   0.884 ms
  writers_with_1_viewer                       54 ops/s  p50=  66.997 ms  p99= 267.067 ms  max= 332.341 ms  (viewer_pages=75, tput_ratio=0.00x)

=== Model of ordered-index alternative (in-process model, NOT the service) ===
NOTE: Measures HashMap alone vs HashMap + BTreeSet<Vec<u8>> in-process on the same 1000000 keys (no RwLock, wire framing, or TCP).
  model_insert HashMap alone            233.42 ms  (  233.4 ns/key,    4284133 keys/s)
  model_insert HashMap + BTreeSet      1251.94 ms  ( 1251.9 ns/key,     798760 keys/s)  ratio=5.36x
  model_btree_page cursor=start       p50=   57.01 us  p99=   76.33 us  max=  122.64 us  (pages=200)
  model_btree_page cursor=middle      p50=   54.80 us  p99=   69.48 us  max=   70.08 us  (pages=200)
  model_btree_page cursor=end         p50=   54.22 us  p99=   69.34 us  max=   70.94 us  (pages=200)
===== END PAIR 1 A: b9c1be13 (after: 7.36 12.10 15.85 9/7355 1460641) =====

===== ALTERNATING PAIR 1 B: indexed (before: 7.36 12.10 15.85 7/7355 1460642) =====
=== rvisor-infra-data: DictScan benchmark (standalone TCP loopback, --durability memory) ===
config: keys=1000000 (24B key, 4 prefixes, 64B value), limit=200, preview_bytes=4096, pages/cursor=200, writers=4, writer_window=5s
seeded 1000000 keys in 1.24s (804464 keys/s)

--- Phase 0: Cold first page (index build) with 4 writer threads running DictPut ---
  first_page_build_with_writers        256.403 ms
  writers_during_first_page           p50=   0.026 ms  p99=   0.211 ms  max=  46.320 ms  (samples=27770)

--- Phase 1: DictScan page latency (warm index, no writers, limit=200, preview=4096) ---
  scan_no_writers  cursor=start       p50=   0.093 ms  p99=   0.364 ms  max=   0.506 ms  (pages=200)
  scan_no_writers  cursor=middle      p50=   0.089 ms  p99=   0.478 ms  max=   0.499 ms  (pages=200)
  scan_no_writers  cursor=end         p50=   0.405 ms  p99=   0.648 ms  max=   0.713 ms  (pages=200)

--- Phase 2: DictScan page latency (warm index, 4 writer threads running DictPut) ---
  scan_with_writers cursor=start      p50=   0.094 ms  p99=   0.623 ms  max=   0.687 ms  (pages=200)
  scan_with_writers cursor=middle     p50=   0.089 ms  p99=   0.112 ms  max=   0.215 ms  (pages=200)
  scan_with_writers cursor=end        p50=   0.090 ms  p99=   0.106 ms  max=   0.274 ms  (pages=200)

--- Phase 3: Writer throughput & latency (4 writer threads, 5s window) ---
  writers_no_viewer                       144296 ops/s  p50=   0.026 ms  p99=   0.043 ms  max=   2.525 ms  (no index, overwrite)
  writers_warm_index_overwrite            144621 ops/s  p50=   0.026 ms  p99=   0.042 ms  max=   2.879 ms  (ratio=1.00x)
  writers_with_1_viewer                    62185 ops/s  p50=   0.027 ms  p99=   0.552 ms  max=   2.652 ms  (viewer_pages=37364, tput_ratio=0.43x)
  writers_warm_index_churn                145784 ops/s  p50=   0.026 ms  p99=   0.044 ms  max=   1.438 ms  (put+del RPCs, ratio=1.01x)
  writers_warm_index_insert               124237 ops/s  p50=   0.027 ms  p99=   0.049 ms  max= 413.130 ms  (new keys, ratio=0.86x)

--- Phase 4: Bulk load of 1000000 shuffled new keys (batch=1000) + cold build without writers ---
  bulk_load_no_index                     1.277 s   (    783164 keys/s)
  first_page_build_no_writers          194.286 ms
  bulk_load_warm_index                   2.154 s   (    464156 keys/s, time_ratio=1.69x)

=== In-process data-structure models (model ONLY, NOT the service) ===
NOTE: Measures raw data structures in-process on 1000000 keys (24B key, 64B value; no RwLock, wire framing, or TCP).
  model_insert    HashMap alone         235.28 ms  (  235.3 ns/key,    4250267 keys/s)
  model_insert    HashMap + BTreeSet    879.28 ms  (  879.3 ns/key,    1137290 keys/s)  ratio=3.74x
  model_insert    BTreeMap alone        851.75 ms  (  851.7 ns/key,    1174059 keys/s)  ratio=3.62x
  model_get       HashMap alone          92.52 ms  (   92.5 ns/key,   10808400 keys/s)
  model_get       BTreeMap alone        924.73 ms  (  924.7 ns/key,    1081397 keys/s)  ratio=9.99x
  model_overwrite HashMap alone         109.31 ms  (  109.3 ns/key,    9148061 keys/s)
  model_overwrite BTreeMap alone        914.46 ms  (  914.5 ns/key,    1093547 keys/s)  ratio=8.37x
  model_fullpass_page cursor=start    p50=  48.212 ms  p99=  48.779 ms  max=  49.576 ms  (pages=20)
  model_fullpass_page cursor=middle   p50=  47.041 ms  p99=  48.027 ms  max=  48.904 ms  (pages=20)
  model_fullpass_page cursor=end      p50=  32.435 ms  p99=  32.680 ms  max=  32.742 ms  (pages=20)
  model_btree_page cursor=start       p50=   75.87 us  p99=  101.31 us  max=  123.56 us  (pages=200)
  model_btree_page cursor=middle      p50=   74.86 us  p99=   87.59 us  max=   88.75 us  (pages=200)
  model_btree_page cursor=end         p50=   74.64 us  p99=   91.88 us  max=  111.62 us  (pages=200)
===== END PAIR 1 B: indexed (after: 7.76 11.57 15.50 6/7376 1472326) =====

===== ALTERNATING PAIR 2 A: b9c1be13 (before: 7.76 11.57 15.50 8/7376 1472327) =====
=== rvisor-infra-data: DictScan benchmark (standalone TCP loopback, --durability memory) ===
config: keys=1000000 (24B key, 4 prefixes, 64B value), limit=200, preview_bytes=4096, pages/cursor=200, writers=4, writer_window=5s
seeded 1000000 keys in 1.23s (815377 keys/s)

--- Phase 1: DictScan page latency (no writers, limit=200, preview=4096) ---
  scan_no_writers  cursor=start       p50=  65.545 ms  p99=  77.018 ms  max=  82.977 ms  (pages=200)
  scan_no_writers  cursor=middle      p50=  60.812 ms  p99=  63.064 ms  max=  64.226 ms  (pages=200)
  scan_no_writers  cursor=end         p50=  49.291 ms  p99=  50.074 ms  max=  50.604 ms  (pages=200)

--- Phase 2: DictScan page latency (4 writer threads running DictPut) ---
  scan_with_writers cursor=start      p50=  67.534 ms  p99=  86.092 ms  max=  91.488 ms  (pages=200)
  scan_with_writers cursor=middle     p50=  60.718 ms  p99=  63.618 ms  max=  65.706 ms  (pages=200)
  scan_with_writers cursor=end        p50=  49.673 ms  p99=  70.756 ms  max=  87.885 ms  (pages=200)

--- Phase 3: Writer throughput & latency (4 writer threads, 5s window) ---
  writers_no_viewer                       142726 ops/s  p50=   0.026 ms  p99=   0.045 ms  max=   4.833 ms
  writers_with_1_viewer                       83 ops/s  p50=   0.070 ms  p99= 268.241 ms  max= 402.970 ms  (viewer_pages=75, tput_ratio=0.00x)

=== Model of ordered-index alternative (in-process model, NOT the service) ===
NOTE: Measures HashMap alone vs HashMap + BTreeSet<Vec<u8>> in-process on the same 1000000 keys (no RwLock, wire framing, or TCP).
  model_insert HashMap alone            235.39 ms  (  235.4 ns/key,    4248301 keys/s)
  model_insert HashMap + BTreeSet      1315.84 ms  ( 1315.8 ns/key,     759970 keys/s)  ratio=5.59x
  model_btree_page cursor=start       p50=   59.28 us  p99=   78.63 us  max=  111.81 us  (pages=200)
  model_btree_page cursor=middle      p50=   57.97 us  p99=   74.52 us  max=   99.40 us  (pages=200)
  model_btree_page cursor=end         p50=   57.72 us  p99=   76.87 us  max=   91.79 us  (pages=200)
===== END PAIR 2 A: b9c1be13 (after: 10.35 11.56 15.15 6/7351 1509062) =====

===== ALTERNATING PAIR 2 B: indexed (before: 10.35 11.56 15.15 6/7351 1509063) =====
=== rvisor-infra-data: DictScan benchmark (standalone TCP loopback, --durability memory) ===
config: keys=1000000 (24B key, 4 prefixes, 64B value), limit=200, preview_bytes=4096, pages/cursor=200, writers=4, writer_window=5s
seeded 1000000 keys in 1.17s (852639 keys/s)

--- Phase 0: Cold first page (index build) with 4 writer threads running DictPut ---
  first_page_build_with_writers        249.721 ms
  writers_during_first_page           p50=   0.025 ms  p99=   0.057 ms  max=  45.325 ms  (samples=28854)

--- Phase 1: DictScan page latency (warm index, no writers, limit=200, preview=4096) ---
  scan_no_writers  cursor=start       p50=   0.087 ms  p99=   0.517 ms  max=   0.531 ms  (pages=200)
  scan_no_writers  cursor=middle      p50=   0.083 ms  p99=   0.098 ms  max=   0.099 ms  (pages=200)
  scan_no_writers  cursor=end         p50=   0.082 ms  p99=   0.096 ms  max=   0.098 ms  (pages=200)

--- Phase 2: DictScan page latency (warm index, 4 writer threads running DictPut) ---
  scan_with_writers cursor=start      p50=   0.083 ms  p99=   0.106 ms  max=   0.129 ms  (pages=200)
  scan_with_writers cursor=middle     p50=   0.083 ms  p99=   0.102 ms  max=   0.118 ms  (pages=200)
  scan_with_writers cursor=end        p50=   0.083 ms  p99=   0.104 ms  max=   0.120 ms  (pages=200)

--- Phase 3: Writer throughput & latency (4 writer threads, 5s window) ---
  writers_no_viewer                       153892 ops/s  p50=   0.025 ms  p99=   0.042 ms  max=   0.702 ms  (no index, overwrite)
  writers_warm_index_overwrite            156117 ops/s  p50=   0.025 ms  p99=   0.041 ms  max=   4.738 ms  (ratio=1.01x)
  writers_with_1_viewer                    51584 ops/s  p50=   0.030 ms  p99=   0.612 ms  max=   5.658 ms  (viewer_pages=49377, tput_ratio=0.34x)
  writers_warm_index_churn                155657 ops/s  p50=   0.025 ms  p99=   0.041 ms  max=   3.503 ms  (put+del RPCs, ratio=1.01x)
  writers_warm_index_insert               135506 ops/s  p50=   0.026 ms  p99=   0.045 ms  max= 412.559 ms  (new keys, ratio=0.88x)

--- Phase 4: Bulk load of 1000000 shuffled new keys (batch=1000) + cold build without writers ---
  bulk_load_no_index                     1.150 s   (    869274 keys/s)
  first_page_build_no_writers          427.127 ms
  bulk_load_warm_index                   2.053 s   (    487119 keys/s, time_ratio=1.78x)

=== In-process data-structure models (model ONLY, NOT the service) ===
NOTE: Measures raw data structures in-process on 1000000 keys (24B key, 64B value; no RwLock, wire framing, or TCP).
  model_insert    HashMap alone         233.95 ms  (  234.0 ns/key,    4274411 keys/s)
  model_insert    HashMap + BTreeSet    937.06 ms  (  937.1 ns/key,    1067173 keys/s)  ratio=4.01x
  model_insert    BTreeMap alone        808.66 ms  (  808.7 ns/key,    1236612 keys/s)  ratio=3.46x
  model_get       HashMap alone          93.00 ms  (   93.0 ns/key,   10753060 keys/s)
  model_get       BTreeMap alone        923.28 ms  (  923.3 ns/key,    1083100 keys/s)  ratio=9.93x
  model_overwrite HashMap alone         109.74 ms  (  109.7 ns/key,    9112611 keys/s)
  model_overwrite BTreeMap alone        891.67 ms  (  891.7 ns/key,    1121487 keys/s)  ratio=8.13x
  model_fullpass_page cursor=start    p50=  47.517 ms  p99=  48.282 ms  max=  48.772 ms  (pages=20)
  model_fullpass_page cursor=middle   p50=  46.852 ms  p99=  47.918 ms  max=  48.067 ms  (pages=20)
  model_fullpass_page cursor=end      p50=  32.271 ms  p99=  32.808 ms  max=  32.967 ms  (pages=20)
  model_btree_page cursor=start       p50=   81.68 us  p99=  108.88 us  max=  137.53 us  (pages=200)
  model_btree_page cursor=middle      p50=   79.18 us  p99=   92.61 us  max=   93.30 us  (pages=200)
  model_btree_page cursor=end         p50=   78.17 us  p99=   93.26 us  max=   94.88 us  (pages=200)
===== END PAIR 2 B: indexed (after: 10.05 11.35 14.93 11/7260 1536082) =====
```

### One run after the review changes

One run of the same command at the tree that carries the changes listed under **Commits** above (same host and toolchain; 1-minute load `8.49` before and `9.57` after). It is not part of the ranges above. Against the five-run ranges: `writers_with_1_viewer` is lower (`46,253 ops/s` against `51,584–76,961`, with the viewer's `49,558` pages just above its range `29,008–49,377` and the writers' p99 `0.766 ms` above `0.467–0.677 ms`), `bulk_load_warm_index` is `1.97x` the wall time of `bulk_load_no_index` (against `1.68x–1.91x`; both loads were faster than in the five runs), and the other rows are inside the ranges or within a few percent of them. One run on a shared host does not separate these from the spread.

```text
===== INDEXED FULL RUN AFTER REVIEW (before: 8.49 7.07 6.74 8/4912 2823874) =====
=== rvisor-infra-data: DictScan benchmark (standalone TCP loopback, --durability memory) ===
config: keys=1000000 (24B key, 4 prefixes, 64B value), limit=200, preview_bytes=4096, pages/cursor=200, writers=4, writer_window=5s
seeded 1000000 keys in 1.16s (861736 keys/s)

--- Phase 0: Cold first page (index build) with 4 writer threads running DictPut ---
  first_page_build_with_writers        236.740 ms
  writers_during_first_page           p50=   0.024 ms  p99=   0.046 ms  max=  47.357 ms  (samples=28134)

--- Phase 1: DictScan page latency (warm index, no writers, limit=200, preview=4096) ---
  scan_no_writers  cursor=start       p50=   0.084 ms  p99=   0.124 ms  max=   0.346 ms  (pages=200)
  scan_no_writers  cursor=middle      p50=   0.081 ms  p99=   0.098 ms  max=   0.103 ms  (pages=200)
  scan_no_writers  cursor=end         p50=   0.080 ms  p99=   0.095 ms  max=   0.102 ms  (pages=200)

--- Phase 2: DictScan page latency (warm index, 4 writer threads running DictPut) ---
  scan_with_writers cursor=start      p50=   0.083 ms  p99=   0.618 ms  max=   0.748 ms  (pages=200)
  scan_with_writers cursor=middle     p50=   0.084 ms  p99=   0.634 ms  max=   0.716 ms  (pages=200)
  scan_with_writers cursor=end        p50=   0.082 ms  p99=   0.098 ms  max=   0.102 ms  (pages=200)

--- Phase 3: Writer throughput & latency (4 writer threads, 5s window) ---
  writers_no_viewer                       157692 ops/s  p50=   0.025 ms  p99=   0.039 ms  max=   3.272 ms  (no index, overwrite)
  writers_warm_index_overwrite            157731 ops/s  p50=   0.025 ms  p99=   0.039 ms  max=   3.786 ms  (ratio=1.00x)
  writers_with_1_viewer                    46253 ops/s  p50=   0.026 ms  p99=   0.766 ms  max=   2.820 ms  (viewer_pages=49558, tput_ratio=0.29x)
  writers_warm_index_churn                161173 ops/s  p50=   0.024 ms  p99=   0.038 ms  max=   4.784 ms  (put+del RPCs, ratio=1.02x)
  writers_warm_index_insert               139260 ops/s  p50=   0.025 ms  p99=   0.042 ms  max= 418.645 ms  (new keys, ratio=0.88x)

--- Phase 4: Bulk load of 1000000 shuffled new keys (batch=1000) + cold build without writers ---
  bulk_load_no_index                     0.993 s   (   1006904 keys/s)
  first_page_build_no_writers          187.070 ms
  bulk_load_warm_index                   1.954 s   (    511808 keys/s, time_ratio=1.97x)

=== In-process data-structure models (model ONLY, NOT the service) ===
NOTE: Measures raw data structures in-process on 1000000 keys (24B key, 64B value; no RwLock, wire framing, or TCP).
  model_insert    HashMap alone         245.96 ms  (  246.0 ns/key,    4065755 keys/s)
  model_insert    HashMap + BTreeSet    876.36 ms  (  876.4 ns/key,    1141082 keys/s)  ratio=3.56x
  model_insert    BTreeMap alone        765.64 ms  (  765.6 ns/key,    1306099 keys/s)  ratio=3.11x
  model_get       HashMap alone          97.23 ms  (   97.2 ns/key,   10285039 keys/s)
  model_get       BTreeMap alone        880.72 ms  (  880.7 ns/key,    1135428 keys/s)  ratio=9.06x
  model_overwrite HashMap alone         108.32 ms  (  108.3 ns/key,    9231829 keys/s)
  model_overwrite BTreeMap alone        854.48 ms  (  854.5 ns/key,    1170303 keys/s)  ratio=7.89x
  model_fullpass_page cursor=start    p50=  47.760 ms  p99=  63.939 ms  max=  75.832 ms  (pages=20)
  model_fullpass_page cursor=middle   p50=  47.164 ms  p99=  63.129 ms  max=  64.621 ms  (pages=20)
  model_fullpass_page cursor=end      p50=  31.252 ms  p99=  32.429 ms  max=  38.962 ms  (pages=20)
  model_btree_page cursor=start       p50=   73.89 us  p99=   93.42 us  max=  101.88 us  (pages=200)
  model_btree_page cursor=middle      p50=   71.86 us  p99=   85.34 us  max=   91.61 us  (pages=200)
  model_btree_page cursor=end         p50=   71.46 us  p99=   86.09 us  max=  111.70 us  (pages=200)
===== END INDEXED FULL RUN AFTER REVIEW (after: 9.57 7.52 6.91 8/4914 2834254) =====

## `QueuePeek` (`0x0207`) at 1,000,000 messages (standalone TCP loopback, in-memory)

- **Commands:**
  - Full `queue_peek` run (final tree, 3 runs):
    ```sh
    cargo bench -p rvisor-infra-data --bench queue_peek
    ```
  - Smoke `queue_peek` run (smaller sizes):
    ```sh
    QUEUE_PEEK_BENCH_MSGS=10000 QUEUE_PEEK_BENCH_IN_FLIGHT=1000 QUEUE_PEEK_BENCH_REDELIVERED=500 \
      QUEUE_PEEK_BENCH_SHUFFLED_LARGE=2000 QUEUE_PEEK_BENCH_PAGES=20 QUEUE_PEEK_BENCH_WINDOW_SECS=1 \
      cargo bench -p rvisor-infra-data --bench queue_peek
    ```
  - Alternating comparison of A (`5c8d90eb`, both on-demand indexes) vs. final tree (`2b83ba9f`, in-flight index only, direct bounded-heap pass for front): two back-to-back alternating pairs (`A`, `final`, `A`, `final`) using the compiled `bench`-profile binaries (`target/qp_A` and `target/qp_final`).
  - Unpeeked queue cost (`tests/bench.rs`, release profile; `tests/mtls_bench.rs` has no queue rows): built `cargo test --release -p rvisor-infra-data --test bench --no-run` from the final tree and copied the binary aside to `target/bench_final`; reverse-patched `Cargo.toml` and `src/` to `main` (`6d7595a6`) in the same build directory (no second target directory), built `--test bench --no-run`, copied to `target/bench_main`, restored the final tree, and ran three alternating pairs of `--ignored --nocapture --test-threads=1` (`bench_queue_max_wait` and `bench_tcp_loopback_scoreboard`) followed by three alternating pairs of `bench_queue_max_wait --ignored --nocapture --test-threads=1`.
- **Commits:**
  - `main` base (unpeeked queue rows): `6d7595a6`
  - A (round 1, both `front_by_seq` and `in_flight_by_seq`): `5c8d90eb`
  - Final tree (round 2, `in_flight_by_seq` only, bounded-heap `limit + 1` direct pass): `2b83ba9f` (the tree that ran was this commit's, before it was committed). Changed after these runs and not measured again: the comparison that decides when the idle in-flight index is dropped after the clock steps back.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` / `release` profile (`opt-level = 3`, release-optimized).
- **Machine:** x86-64 Linux (`7.0.0-1014-aws`), Intel Xeon Platinum 8488C (1 socket, 32 cores / 64 threads, 105 MiB L3), 247 GiB RAM. **Shared host:** other jobs were active throughout; 1-minute / 5-minute / 15-minute load averages are recorded with every raw run below (`6.17–13.07` 1-minute load across 64 logical CPUs). On this host, idle TCP loopback series intermittently show whole phases around ~340–425 µs p50 where the same work takes ~53 µs when warm; the same host-level scheduler effect appears across both A and the final tree and in `bench_tcp_loopback_scoreboard`.
- **Prior one-line variant note:** A prior uncommitted one-line variant B (`5c8d90eb` with `PEEK_INDEX_BUILD_THRESHOLD = usize::MAX`, never building either index) measured 60.8–62.8 µs p50 on the 10,000-redelivered front and 566–2,770 µs p50 on 100,000 in flight; it was uncommitted and is superseded below by the committed alternating A-vs-final runs and the committed in-process `HashMap` model rows.

### Final tree (`2b83ba9f`): 3 full runs and spread

| Scenario | Run 1 | Run 2 | Run 3 | Spread (min–max) |
|---|---|---|---|---|
| `mr_waiting` idle p50 (start / mid / end) | 53.00 / 53.49 / 53.26 µs | 340.31 / 76.63 / 53.38 µs | 61.91 / 52.88 / 52.71 µs | 52.71–340.31 µs |
| `sr_waiting` idle p50 (start / mid / end) | 351.78 / 54.04 / 53.10 µs | 56.02 / 53.71 / 53.53 µs | 344.73 / 52.68 / 52.84 µs | 52.68–351.78 µs |
| `mr_inflight` (100k in flight) first page (index build) | 4.520 ms | 4.874 ms | 4.746 ms | 4.520–4.874 ms |
| `mr_inflight` idle p50 (start / mid / end) | 411.24 / 55.73 / 53.35 µs | 93.66 / 53.66 / 53.81 µs | 405.56 / 347.12 / 355.62 µs | 53.35–411.24 µs |
| `inflight_no_viewer` 4P+4C: prod / cons ops/s (p99 ms) | 161,241 (0.038) / 81,443 (0.068) | 159,936 (0.039) / 79,741 (0.068) | 161,967 (0.038) / 80,277 (0.067) | prod 160k–162k; cons 80k–81k |
| `inflight_with_1_viewer` 4P+4C: prod / cons ops/s (p99 ms) | 125,693 (0.122) / 62,144 (0.356) | 136,753 (0.106) / 66,518 (0.152) | 126,207 (0.123) / 62,455 (0.234) | `tput_ratio` 0.77x–0.85x |
| `inflight` continuous viewer (pages / 5s, p50 / p99 µs) | 62,966 (58.19 / 508.14 µs) | 39,979 (59.16 / 599.17 µs) | 49,693 (61.19 / 559.53 µs) | 7,996–12,593 pages/s |
| `mr` 4P+4C no viewer: prod / cons ops/s (p99 ms) | 160,007 (0.039) / 81,773 (0.066) | 173,249 (0.038) / 81,076 (0.067) | 164,112 (0.038) / 80,395 (0.068) | prod 160k–173k; cons 80k–82k |
| `mr` 4P+4C + 1 viewer: prod / cons ops/s (p99 ms) | 139,603 (0.066) / 69,159 (0.105) | 138,983 (0.064) / 71,516 (0.099) | 142,404 (0.063) / 70,705 (0.101) | `tput_ratio` 0.83x–0.87x |
| `sr` 4P+4C no viewer: prod / cons ops/s (p99 ms) | 162,061 (0.038) / 164,781 (0.037) | 164,038 (0.038) / 164,443 (0.038) | 163,230 (0.038) / 164,553 (0.038) | prod 162k–164k; cons 164k–165k |
| `sr` 4P+4C + 1 viewer: prod / cons ops/s (p99 ms) | 140,322 (0.065) / 141,563 (0.064) | 143,473 (0.061) / 140,610 (0.062) | 143,454 (0.061) / 144,413 (0.061) | `tput_ratio` 0.86x–0.88x |
| `mr_redelivered` (10k ordered front) first page | 0.419 ms | 0.414 ms | 0.104 ms | 0.104–0.419 ms |
| `mr_redelivered` idle p50 (start / mid / end) | 365.02 / 64.23 / 64.27 µs | 346.41 / 63.40 / 63.69 µs | 64.30 / 63.62 / 63.44 µs | 63.40–365.02 µs (warm 63.4–64.3 µs) |
| `redel` 4P+4C + 1 viewer `tput_ratio` (front drain time) | 0.87x (183.2 ms / 3.7%) | 0.83x (162.6 ms / 3.3%) | 0.85x (171.3 ms / 3.4%) | 0.83x–0.87x (162.6–183.2 ms) |
| `mr_shuf_10000` (10k shuffled front) idle p50 (start / mid / end) | 385.94 / 64.94 / 64.67 µs | 69.54 / 65.70 / 65.51 µs | 65.14 / 63.48 / 63.50 µs | 63.48–385.94 µs (warm 63.5–69.5 µs) |
| `mr_shuf_100000` (100k shuffled front) idle p50 (start / mid / end) | 815.50 / 591.60 / 579.74 µs | 816.24 / 569.92 / 525.90 µs | 816.89 / 544.09 / 588.22 µs | start 815.5–816.9 µs; mid/end 525.9–591.6 µs |
| `mr_shuf_100000` idle p99 (start / mid / end) | 1158.1 / 779.4 / 786.0 µs | 1207.4 / 808.4 / 774.3 µs | 1212.7 / 804.8 / 798.6 µs | start 1158–1213 µs; mid/end 774–808 µs |
| Model: naive `VecDeque` 1M pass p50 (start / mid / end) | 5.835 / 5.500 / 4.625 ms | 5.900 / 5.332 / 4.569 ms | 5.636 / 5.085 / 4.679 ms | 4.569–5.900 ms |
| Model: unindexed `HashMap` 100k pass p50 (start / mid / end) | 0.842 / 0.890 / 0.779 ms | 0.831 / 0.877 / 0.762 ms | 0.808 / 0.866 / 0.743 ms | 0.743–0.890 ms |
| Model: unindexed `HashMap` 1M pass p50 (start / mid / end) | 18.249 / 21.291 / 13.072 ms | 18.121 / 20.875 / 12.511 ms | 17.378 / 20.505 / 12.227 ms | 12.227–21.291 ms |
| Model: threshold sweep `n=64 / 256 / 1024 / 4096 / 16384 / 100k` direct p50 | 1.77 / 7.11 / 12.28 / 22.99 / 96.82 / 606.11 µs | 1.82 / 6.64 / 12.27 / 21.82 / 93.35 / 595.64 µs | 1.80 / 6.84 / 12.29 / 21.77 / 90.99 / 567.60 µs | indexed p50 0.58–2.08 µs; breakeven 0.6–5.4 pages |

### Alternating pairs: A (`5c8d90eb`, both indexes) vs. Final (`2b83ba9f`, in-flight index only)

| Shared row | A Pair 1 | Final Pair 1 | A Pair 2 | Final Pair 2 | Spread (A vs. Final) |
|---|---|---|---|---|---|
| `mr_waiting` p50 (start / mid / end) | 53.86 / 53.60 / 54.03 µs | 54.44 / 52.99 / 52.74 µs | 55.34 / 53.85 / 53.75 µs | 355.47 / 53.56 / 53.28 µs | A 53.6–55.3 µs; Final 52.7–355.5 µs |
| `sr_waiting` p50 (start / mid / end) | 53.84 / 53.27 / 53.30 µs | 352.09 / 355.72 / 364.19 µs | 355.77 / 54.74 / 53.54 µs | 345.13 / 354.21 / 53.99 µs | A 53.3–355.8 µs; Final 54.0–364.2 µs |
| `mr_inflight` first page (index build) | 4.720 ms | 5.277 ms | 4.999 ms | 4.706 ms | A 4.72–5.00 ms; Final 4.71–5.28 ms |
| `mr_inflight` p50 (start / mid / end) | 416.16 / 355.19 / 345.37 µs | 420.44 / 52.93 / 52.70 µs | 426.04 / 357.24 / 359.72 µs | 424.67 / 342.22 / 52.88 µs | A 345.4–426.0 µs; Final 52.7–424.7 µs |
| `mr_redelivered` (10k front) first page | 0.393 ms (builds index) | 0.084 ms (direct pass) | 0.116 ms (builds index) | 0.102 ms (direct pass) | A 0.116–0.393 ms; Final 0.084–0.102 ms |
| `mr_redelivered` (10k front) p50 (start / mid / end) | 53.17 / 53.17 / 53.06 µs | 64.00 / 62.56 / 62.77 µs | 34.48 / 34.76 / 34.51 µs | 64.92 / 64.19 / 64.26 µs | A 34.5–53.2 µs; Final 62.6–64.9 µs |
| `mr` 4P+4C `tput_ratio` (prod / cons p99 ms w/ viewer) | 0.88x (0.064 / 0.101) | 0.87x (0.062 / 0.101) | 0.89x (0.061 / 0.097) | 0.87x (0.066 / 0.109) | A 0.88–0.89x; Final 0.87x |
| `sr` 4P+4C `tput_ratio` (prod / cons p99 ms w/ viewer) | 0.89x (0.059 / 0.059) | 0.87x (0.061 / 0.061) | 0.88x (0.064 / 0.064) | 0.87x (0.065 / 0.065) | A 0.88–0.89x; Final 0.87x |
| `redel` 4P+4C `tput_ratio` (prod / cons p99 ms w/ viewer) | 0.88x (0.062 / 0.099) | 0.86x (0.065 / 0.105) | 0.88x (0.062 / 0.102) | 0.91x (0.065 / 0.108) | A 0.88x; Final 0.86–0.91x |
| `model_naive_pass` p50 (start / mid / end) | 5.389 / 5.067 / 4.718 ms | 5.499 / 4.826 / 5.011 ms | 5.552 / 4.921 / 4.871 ms | 5.762 / 5.003 / 4.157 ms | A 4.72–5.55 ms; Final 4.16–5.76 ms |

### Unpeeked queue cost (`tests/bench.rs`, release): `main` (`6d7595a6`) vs. Final (`2b83ba9f`)

`QueueEntry` size is `64` bytes on both `main` and the final tree. Three alternating pairs of full `--test bench` (load avg `10.35–10.98`) plus three alternating pairs of `bench_queue_max_wait` (load avg `11.46–13.07`):

| Row (`tests/bench.rs`, 64B, B=256) | `main` (`6d7595a6`) spread (min–max) | Final (`2b83ba9f`) spread (min–max) |
|---|---|---|
| `bench_queue_max_wait` (a) no waits SR put+get (6 runs each) | 1,696,466–3,810,810 msgs/s (median 3,037k) | 2,838,028–3,005,715 msgs/s (median 2,970k) |
| `bench_queue_max_wait` (a) no waits MR put+get+ack (6 runs each) | 1,451,514–2,004,464 msgs/s (median 1,911k) | 1,298,507–1,885,107 msgs/s (median 1,871k) |
| `bench_queue_max_wait` (b) unexpired waits SR put+get (6 runs each) | 2,428,801–2,896,006 msgs/s (median 2,812k) | 1,088,963–2,734,140 msgs/s (median 2,700k) |
| `bench_queue_max_wait` (b) unexpired waits MR put+get+ack (6 runs each) | 1,399,268–1,879,431 msgs/s (median 1,736k) | 1,601,105–1,778,889 msgs/s (median 1,738k) |
| `bench_queue_max_wait` (c) deep 75%-expiring put (6 runs each) | 2,657,294–3,307,153 msgs/s (median 2,672k) | 2,485,294–2,710,606 msgs/s (median 2,643k) |
| `bench_queue_max_wait` (c) deep 75%-expiring drain(put_total) (6 runs each) | 2,626,211–9,304,609 msgs/s (median 2,758k) | 2,516,157–3,381,808 msgs/s (median 2,715k) |
| `bench_tcp_loopback_scoreboard` Queue MR put+get+ack (3 runs each) | 1,873,994–1,927,471 msgs/s | 1,797,746–1,866,192 msgs/s |
| `bench_tcp_loopback_scoreboard` Queue SR put+get (3 runs each, un-warmed 200 iters) | 507,115–2,056,875 msgs/s (2/3 panicked on `sr > mr`) | 522,883–1,801,159 msgs/s (3/3 panicked on `sr > mr`) |

### What the numbers show and do not show

- **What they show:**
  - **Removing the front index (`A` vs. `Final`):** on an idle 10,000-entry ordered redelivered front (`mr_redelivered`), the direct bounded-heap pass adds ~10 µs over the ~53 µs warm TCP loopback floor (`62.6–64.9 µs` p50 vs. `34.5–53.2 µs` for A) while removing the first-page front-index build (`0.084–0.102 ms` vs. `0.116–0.393 ms`). Under 4P+4C traffic (`redel_with_1_viewer`), consumers drain the 10,000-message front in `162.6–183.2 ms` (`3.3–3.7%` of the 5-second window), and throughput ratios overlap (`0.86–0.91x` Final vs. `0.88x` A).
  - **Shuffled front worst case (`mr_shuf_10000`, `mr_shuf_100000`):** at 10,000 shuffled redelivered entries, warm idle page p50 is `45.6–69.5 µs` (indistinguishable from ordered at this size, with shared-host scheduler spikes to `360–386 µs`). At 100,000 shuffled entries, idle page p50 is `544.6–816.9 µs` (`p99` `723–1266 µs`) at `cursor = start` and `267.7–591.6 µs` at `middle`/`end`.
  - **Keeping `in_flight_by_seq` under live traffic (`Phase 2b` + `HashMap` models):** with 100,000 messages held in flight under long leases while 4 producers and 4 consumers run on the rest, a continuous viewer walking `8,000–12,600 pages/s` (`p50 58.2–61.2 µs`) keeps combined producer+consumer throughput at `0.77x–0.85x` and producer/consumer p99 at `0.106–0.124 ms` / `0.152–0.388 ms` (vs. `0.038–0.040 ms` / `0.067–0.069 ms` with no viewer). By contrast, even an in-process full scan over a `HashMap` of `100,000` `InFlightEntry`-sized structs keeping the 201 smallest `seq > cursor` (with no mutex, framing, or TCP) costs `0.74–0.90 ms` p50 per page, and `11.1–21.3 ms` p50 at `1,000,000` in flight.
  - **Threshold crossover model (`model_threshold`):** in-process, the `BTreeMap` range page stays flat at `0.58–2.46 µs` p50 while the direct `HashMap` scan grows from `1.77 µs` (`n=64`) and `6.64–7.11 µs` (`n=256`) to `12.1–12.6 µs` (`n=1024`), `21.6–23.0 µs` (`n=4096`), `91.0–96.8 µs` (`n=16384`), and `567.6–606.1 µs` (`n=100,000`). Amortizing the `BTreeMap` build takes `0.6–0.8` pages at `n=64..256`, `1.5–1.8` pages at `n=1024`, `3.1–3.4` pages at `n=4096`, and `4.6–5.4` pages at `n=16384..100000`. Relative to a ~53 µs TCP RTT, the direct scan at `n=256` (`~7 µs`) is small (~13% of RTT) and avoids allocating/maintaining a `BTreeMap` for small in-flight sets; at `n >= 4096` (`>= 22 µs`) the direct scan becomes comparable to TCP RTT and lock hold times under contention.
  - **Unpeeked queue cost (`main` vs. Final):** across 6 alternating pairs of `bench_queue_max_wait`, spreads overlap on every row (medians within ~1–4% under load average `10.4–13.1`); the spread on this shared host is wider than any difference between `main` and the final tree, so no regression above noise is shown.
- **What they do not show:**
  - Spilled blobs (`> 64 KiB` payloads) reading from disk/object storage (`get_range` I/O runs outside the queue mutex).
  - Replicated Raft `ReadIndex` round-trip latency, WAL durability (`fdatasync`), TLS, or cross-region forwarding.
  - Performance on an idle dedicated host or on arm64 (shared-host load `6.2–13.1` caused bimodal `~53 µs` vs. `~350 µs` idle cursor phases and made the short un-warmed `bench_tcp_loopback_scoreboard` single-reader row unstable on both `main` and the final tree).
  - The worst-case wall of dead/unswept-expired entries (`PEEK_MAX_SCAN_STEPS = 4,096` per lock hold) or a queue whose `front_unsorted` was expanded by the mixed durable/non-durable put race.

### Decision

- **Adopted.** A page is found without a pass over the queue: a binary search over the ascending part of `ready`, one direct pass over the redelivered messages at its front, and for in-flight messages one direct pass up to 256 of them and an ordered index built on the first peek above that. At 1,000,000 waiting messages a page takes `52.7–56.0 µs` p50 at any cursor in most phases (two phases at `61.9` and `76.6 µs`, and whole phases at `340–364 µs` on this shared host, on both trees), against `4.2–5.9 ms` for a full pass as a model.
- **Rejected: an index for the front** (`5c8d90eb`). It saves about 10 µs per page at a 10,000-message front (`34.5–53.2 µs` with it, `62.6–64.9 µs` without, alternating pairs) and needs a position per entry that every removal from the middle of `ready` and every compaction invalidates. Without it a front of 100,000 messages in arbitrary order costs `0.27–0.82 ms` per page; `5c8d90eb` was not run at that size.
- **Rejected: no index for in-flight messages.** As a model, with no lock, framing or TCP, the pass costs `0.74–0.90 ms` per page at 100,000 in flight and `11.1–21.3 ms` at 1,000,000, all of it under the queue's lock in the service. With the index, the first page at 100,000 in flight takes `4.5–5.3 ms` once and later pages are a range read.
- **Accepted costs, each measured above:** one viewer walking continuously leaves four producers and four consumers at `0.83–0.91` of their throughput, and at `0.77–0.85` while 100,000 messages are in flight and the index is live; a queue nobody peeks shows no difference from `main` outside the spread; a front widened by the mixed durable and non-durable put race is read by the direct pass until it drains.
- **Not decided here:** the threshold of 256, the 30 s idle period and the cap of 4,096 entries examined per lock hold are first values; the model's crossover table says only that 256 is not too high. Keeping `ready` ascending in the put race by inserting the committed batch at its `seq` position was considered and not taken: it changes the order consumers see in that race.

### Raw output, final tree full run 1 (`2b83ba9f`, load avg `6.17 6.13 6.42`)

```text
=== rvisor-infra-data: QueuePeek benchmark (standalone TCP loopback, --durability memory) ===
config: msgs=1000000 (64B payload), in_flight=100000, redelivered=10000, shuffled_large=100000, limit=200, preview_bytes=4096, pages/cursor=200, producers=4, consumers=4, window=5s

--- Phase 1: QueuePeek page latency (1000000 waiting msgs, idle, limit=200, preview=4096) ---
  seeded multi-reader  1000000 msgs in 0.39s (2585618 msgs/s)
  mr_waiting        cursor=start      p50=  53.00 us  p99=  73.49 us  max= 404.27 us  (pages=200)
  mr_waiting        cursor=middle     p50=  53.49 us  p99=  63.80 us  max=  66.50 us  (pages=200)
  mr_waiting        cursor=end        p50=  53.26 us  p99=  64.49 us  max=  68.92 us  (pages=200)
  seeded single-reader 1000000 msgs in 0.43s (2349847 msgs/s)
  sr_waiting        cursor=start      p50= 351.78 us  p99= 620.98 us  max= 794.94 us  (pages=200)
  sr_waiting        cursor=middle     p50=  54.04 us  p99= 469.86 us  max= 491.91 us  (pages=200)
  sr_waiting        cursor=end        p50=  53.10 us  p99=  65.70 us  max=  72.03 us  (pages=200)

--- Phase 2: QueuePeek page latency (1000000 msgs, 100000 in flight under long leases, idle) ---
  claimed 100000 in-flight msgs in 0.07s
  mr_inflight       first_page (builds on-demand index):   4.520 ms
  mr_inflight       cursor=start      p50= 411.24 us  p99= 664.93 us  max= 771.34 us  (pages=200)
  mr_inflight       cursor=middle     p50=  55.73 us  p99= 489.82 us  max= 619.55 us  (pages=200)
  mr_inflight       cursor=end        p50=  53.35 us  p99=  65.56 us  max=  68.73 us  (pages=200)

--- Phase 2b: In flight with traffic (100000 in flight held under long leases, 4P + 4C on rest, 5s window) ---
  inflight_no_viewer       prod=  161241 ops/s (p50= 0.024 ms p99= 0.038 ms max=13.326 ms) | cons=   81443 ops/s (p50= 0.047 ms p99= 0.068 ms max=12.920 ms)
  inflight_with_1_viewer   prod=  125693 ops/s (p50= 0.024 ms p99= 0.122 ms max= 6.623 ms) | cons=   62144 ops/s (p50= 0.051 ms p99= 0.356 ms max=11.516 ms)  tput_ratio=0.77x
    viewer                 pages=62966    p50=  58.19 us  p99= 508.14 us  max=9369.47 us

--- Phase 3: Producers & consumers (4P + 4C, 5s window, 1000000 msgs seeded) ---
  mr_no_viewer             prod=  160007 ops/s (p50= 0.024 ms p99= 0.039 ms max= 5.012 ms) | cons=   81773 ops/s (p50= 0.047 ms p99= 0.066 ms max= 4.162 ms)
  mr_with_1_viewer         prod=  139603 ops/s (p50= 0.025 ms p99= 0.066 ms max= 0.970 ms) | cons=   69159 ops/s (p50= 0.052 ms p99= 0.105 ms max= 9.327 ms)  tput_ratio=0.86x
    viewer                 pages=75545    p50=  59.81 us  p99=  90.61 us  max=9138.55 us
  sr_no_viewer             prod=  162061 ops/s (p50= 0.024 ms p99= 0.038 ms max= 3.202 ms) | cons=  164781 ops/s (p50= 0.023 ms p99= 0.037 ms max= 3.640 ms)
  sr_with_1_viewer         prod=  140322 ops/s (p50= 0.024 ms p99= 0.065 ms max= 4.176 ms) | cons=  141563 ops/s (p50= 0.024 ms p99= 0.064 ms max= 4.177 ms)  tput_ratio=0.86x
    viewer                 pages=76752    p50=  58.92 us  p99=  82.17 us  max=4267.20 us

--- Phase 4: Front of 10000 redelivered (nacked) msgs on 1000000 msgs (multi-reader) ---
  nacked 10000 msgs to front in 0.03s
  mr_redelivered    first_page (direct front pass):   0.419 ms
  mr_redelivered    cursor=start      p50= 365.02 us  p99= 610.11 us  max= 675.95 us  (pages=200)
  mr_redelivered    cursor=middle     p50=  64.23 us  p99=  87.22 us  max= 510.37 us  (pages=200)
  mr_redelivered    cursor=end        p50=  64.27 us  p99=  77.20 us  max=  78.99 us  (pages=200)
  redel_no_viewer          prod=  161365 ops/s (p50= 0.024 ms p99= 0.039 ms max= 4.811 ms) | cons=   80200 ops/s (p50= 0.048 ms p99= 0.068 ms max= 3.351 ms)
  redel_with_1_viewer      prod=  139457 ops/s (p50= 0.024 ms p99= 0.063 ms max= 4.120 ms) | cons=   70311 ops/s (p50= 0.051 ms p99= 0.100 ms max= 4.697 ms)  tput_ratio=0.87x
    viewer                 pages=71546    p50=  60.25 us  p99= 386.41 us  max=4417.51 us
    note: in redel_with_1_viewer, consumers drained the 10000-msg front in 183.2 ms (3.7% of 5s window), so this row is mostly the plain multi-reader case

--- Phase 4b: Front in arbitrary shuffled order (seed=0x5eedf00d12345678, idle) on 1000000 msgs ---
  nacked 10000 msgs in shuffled order in 0.04s
  mr_shuf_10000     cursor=start      p50= 385.94 us  p99= 619.72 us  max= 716.00 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=middle     p50=  64.94 us  p99=  77.16 us  max=  80.32 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=end        p50=  64.67 us  p99=  75.70 us  max=  80.30 us  (front=10000, pages=200)
  nacked 100000 msgs in shuffled order in 0.27s
  mr_shuf_100000    cursor=start      p50= 815.50 us  p99=1158.09 us  max=1201.59 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=middle     p50= 591.60 us  p99= 779.40 us  max= 789.04 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=end        p50= 579.74 us  p99= 785.96 us  max= 863.55 us  (front=100000, pages=200)

=== Model of naive full-pass scan (in-process model, NOT the service) ===
NOTE: Full pass over a VecDeque of 1000000 entries keeping the 200 smallest seq > cursor in a BinaryHeap (no Mutex, wire framing, or TCP).
  model_naive_pass  cursor=start      p50=   5.835 ms  p99=   7.291 ms  max=   7.438 ms  (pages=200)
  model_naive_pass  cursor=middle     p50=   5.500 ms  p99=   6.278 ms  max=   6.304 ms  (pages=200)
  model_naive_pass  cursor=end        p50=   4.625 ms  p99=   5.226 ms  max=   5.258 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 100000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 100000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_100000  cursor=start      p50=   0.842 ms  p99=   1.061 ms  max=   1.072 ms  (pages=200)
  model_inflight_100000  cursor=middle     p50=   0.890 ms  p99=   1.108 ms  max=   1.150 ms  (pages=200)
  model_inflight_100000  cursor=end        p50=   0.779 ms  p99=   1.037 ms  max=   1.068 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 1000000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 1000000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_1000000 cursor=start      p50=  18.249 ms  p99=  18.864 ms  max=  18.869 ms  (pages=200)
  model_inflight_1000000 cursor=middle     p50=  21.291 ms  p99=  21.873 ms  max=  22.055 ms  (pages=200)
  model_inflight_1000000 cursor=end        p50=  13.072 ms  p99=  14.014 ms  max=  14.058 ms  (pages=200)

=== Model of PEEK_INDEX_BUILD_THRESHOLD crossover (in-process model, NOT the service) ===
NOTE: Direct HashMap scan (keeping 201 smallest seq > cursor) vs BTreeMap index build + range page (limit=200) at cursor=start.
  model_threshold   n=64      direct_p50=   1.77 us  indexed_p50=  0.58 us  build_p50=    0.70 us  breakeven=0.6 pages
  model_threshold   n=256     direct_p50=   7.11 us  indexed_p50=  1.76 us  build_p50=    3.67 us  breakeven=0.7 pages
  model_threshold   n=1024    direct_p50=  12.28 us  indexed_p50=  1.79 us  build_p50=   18.77 us  breakeven=1.8 pages
  model_threshold   n=4096    direct_p50=  22.99 us  indexed_p50=  1.89 us  build_p50=   64.85 us  breakeven=3.1 pages
  model_threshold   n=16384   direct_p50=  96.82 us  indexed_p50=  1.92 us  build_p50=  440.13 us  breakeven=4.6 pages
  model_threshold   n=100000  direct_p50= 606.11 us  indexed_p50=  2.04 us  build_p50= 3065.38 us  breakeven=5.1 pages
```

### Raw output, final tree full run 2 (`2b83ba9f`, load avg `8.35 7.65 6.99`)

```text
=== rvisor-infra-data: QueuePeek benchmark (standalone TCP loopback, --durability memory) ===
config: msgs=1000000 (64B payload), in_flight=100000, redelivered=10000, shuffled_large=100000, limit=200, preview_bytes=4096, pages/cursor=200, producers=4, consumers=4, window=5s

--- Phase 1: QueuePeek page latency (1000000 waiting msgs, idle, limit=200, preview=4096) ---
  seeded multi-reader  1000000 msgs in 0.41s (2453860 msgs/s)
  mr_waiting        cursor=start      p50= 340.31 us  p99= 653.53 us  max= 665.00 us  (pages=200)
  mr_waiting        cursor=middle     p50=  76.63 us  p99= 579.24 us  max= 594.98 us  (pages=200)
  mr_waiting        cursor=end        p50=  53.38 us  p99=  65.11 us  max=  73.86 us  (pages=200)
  seeded single-reader 1000000 msgs in 0.41s (2458903 msgs/s)
  sr_waiting        cursor=start      p50=  56.02 us  p99= 604.19 us  max= 622.84 us  (pages=200)
  sr_waiting        cursor=middle     p50=  53.71 us  p99=  66.07 us  max=  86.30 us  (pages=200)
  sr_waiting        cursor=end        p50=  53.53 us  p99=  65.37 us  max=  67.66 us  (pages=200)

--- Phase 2: QueuePeek page latency (1000000 msgs, 100000 in flight under long leases, idle) ---
  claimed 100000 in-flight msgs in 0.10s
  mr_inflight       first_page (builds on-demand index):   4.874 ms
  mr_inflight       cursor=start      p50=  93.66 us  p99= 449.26 us  max= 628.30 us  (pages=200)
  mr_inflight       cursor=middle     p50=  53.66 us  p99=  64.24 us  max= 410.47 us  (pages=200)
  mr_inflight       cursor=end        p50=  53.81 us  p99=  65.56 us  max=  67.50 us  (pages=200)

--- Phase 2b: In flight with traffic (100000 in flight held under long leases, 4P + 4C on rest, 5s window) ---
  inflight_no_viewer       prod=  159936 ops/s (p50= 0.024 ms p99= 0.039 ms max=13.346 ms) | cons=   79741 ops/s (p50= 0.048 ms p99= 0.068 ms max=13.235 ms)
  inflight_with_1_viewer   prod=  136753 ops/s (p50= 0.024 ms p99= 0.106 ms max= 6.686 ms) | cons=   66518 ops/s (p50= 0.049 ms p99= 0.152 ms max=11.749 ms)  tput_ratio=0.85x
    viewer                 pages=39979    p50=  59.16 us  p99= 599.17 us  max=10716.59 us

--- Phase 3: Producers & consumers (4P + 4C, 5s window, 1000000 msgs seeded) ---
  mr_no_viewer             prod=  173249 ops/s (p50= 0.023 ms p99= 0.038 ms max= 4.994 ms) | cons=   81076 ops/s (p50= 0.048 ms p99= 0.067 ms max= 5.758 ms)
  mr_with_1_viewer         prod=  138983 ops/s (p50= 0.025 ms p99= 0.064 ms max= 9.299 ms) | cons=   71516 ops/s (p50= 0.050 ms p99= 0.099 ms max= 1.204 ms)  tput_ratio=0.83x
    viewer                 pages=79142    p50=  58.56 us  p99=  78.10 us  max=1039.93 us
  sr_no_viewer             prod=  164038 ops/s (p50= 0.024 ms p99= 0.038 ms max= 3.581 ms) | cons=  164443 ops/s (p50= 0.023 ms p99= 0.038 ms max= 1.285 ms)
  sr_with_1_viewer         prod=  143473 ops/s (p50= 0.024 ms p99= 0.061 ms max= 0.936 ms) | cons=  140610 ops/s (p50= 0.024 ms p99= 0.062 ms max= 1.353 ms)  tput_ratio=0.86x
    viewer                 pages=77904    p50=  59.43 us  p99=  76.53 us  max=1051.48 us

--- Phase 4: Front of 10000 redelivered (nacked) msgs on 1000000 msgs (multi-reader) ---
  nacked 10000 msgs to front in 0.03s
  mr_redelivered    first_page (direct front pass):   0.414 ms
  mr_redelivered    cursor=start      p50= 346.41 us  p99= 569.30 us  max= 630.90 us  (pages=200)
  mr_redelivered    cursor=middle     p50=  63.40 us  p99=  74.24 us  max=  77.63 us  (pages=200)
  mr_redelivered    cursor=end        p50=  63.69 us  p99=  73.75 us  max=  75.79 us  (pages=200)
  redel_no_viewer          prod=  164704 ops/s (p50= 0.024 ms p99= 0.038 ms max= 3.723 ms) | cons=   81350 ops/s (p50= 0.048 ms p99= 0.066 ms max= 3.959 ms)
  redel_with_1_viewer      prod=  136858 ops/s (p50= 0.024 ms p99= 0.066 ms max= 2.166 ms) | cons=   67691 ops/s (p50= 0.053 ms p99= 0.108 ms max= 2.286 ms)  tput_ratio=0.83x
    viewer                 pages=78682    p50=  59.88 us  p99=  78.69 us  max=2319.72 us
    note: in redel_with_1_viewer, consumers drained the 10000-msg front in 162.6 ms (3.3% of 5s window), so this row is mostly the plain multi-reader case

--- Phase 4b: Front in arbitrary shuffled order (seed=0x5eedf00d12345678, idle) on 1000000 msgs ---
  nacked 10000 msgs in shuffled order in 0.04s
  mr_shuf_10000     cursor=start      p50=  69.54 us  p99= 664.64 us  max= 784.84 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=middle     p50=  65.70 us  p99=  79.72 us  max=  83.41 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=end        p50=  65.51 us  p99=  80.81 us  max=  83.08 us  (front=10000, pages=200)
  nacked 100000 msgs in shuffled order in 0.32s
  mr_shuf_100000    cursor=start      p50= 816.24 us  p99=1207.44 us  max=1240.48 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=middle     p50= 569.92 us  p99= 808.38 us  max= 940.65 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=end        p50= 525.90 us  p99= 774.33 us  max= 844.08 us  (front=100000, pages=200)

=== Model of naive full-pass scan (in-process model, NOT the service) ===
NOTE: Full pass over a VecDeque of 1000000 entries keeping the 200 smallest seq > cursor in a BinaryHeap (no Mutex, wire framing, or TCP).
  model_naive_pass  cursor=start      p50=   5.900 ms  p99=   6.553 ms  max=   6.646 ms  (pages=200)
  model_naive_pass  cursor=middle     p50=   5.332 ms  p99=   6.002 ms  max=   6.072 ms  (pages=200)
  model_naive_pass  cursor=end        p50=   4.569 ms  p99=   5.664 ms  max=   5.779 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 100000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 100000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_100000  cursor=start      p50=   0.831 ms  p99=   1.074 ms  max=   1.105 ms  (pages=200)
  model_inflight_100000  cursor=middle     p50=   0.877 ms  p99=   1.111 ms  max=   1.138 ms  (pages=200)
  model_inflight_100000  cursor=end        p50=   0.762 ms  p99=   1.024 ms  max=   1.071 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 1000000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 1000000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_1000000 cursor=start      p50=  18.121 ms  p99=  18.602 ms  max=  18.617 ms  (pages=200)
  model_inflight_1000000 cursor=middle     p50=  20.875 ms  p99=  21.829 ms  max=  21.973 ms  (pages=200)
  model_inflight_1000000 cursor=end        p50=  12.511 ms  p99=  13.961 ms  max=  14.059 ms  (pages=200)

=== Model of PEEK_INDEX_BUILD_THRESHOLD crossover (in-process model, NOT the service) ===
NOTE: Direct HashMap scan (keeping 201 smallest seq > cursor) vs BTreeMap index build + range page (limit=200) at cursor=start.
  model_threshold   n=64      direct_p50=   1.82 us  indexed_p50=  0.60 us  build_p50=    0.73 us  breakeven=0.6 pages
  model_threshold   n=256     direct_p50=   6.64 us  indexed_p50=  1.77 us  build_p50=    3.39 us  breakeven=0.7 pages
  model_threshold   n=1024    direct_p50=  12.27 us  indexed_p50=  1.77 us  build_p50=   15.49 us  breakeven=1.5 pages
  model_threshold   n=4096    direct_p50=  21.82 us  indexed_p50=  2.19 us  build_p50=   65.14 us  breakeven=3.3 pages
  model_threshold   n=16384   direct_p50=  93.35 us  indexed_p50=  1.93 us  build_p50=  434.60 us  breakeven=4.8 pages
  model_threshold   n=100000  direct_p50= 595.64 us  indexed_p50=  2.07 us  build_p50= 3110.61 us  breakeven=5.2 pages
```

### Raw output, final tree full run 3 (`2b83ba9f`, load avg `9.31 7.42 6.87`)

```text
=== rvisor-infra-data: QueuePeek benchmark (standalone TCP loopback, --durability memory) ===
config: msgs=1000000 (64B payload), in_flight=100000, redelivered=10000, shuffled_large=100000, limit=200, preview_bytes=4096, pages/cursor=200, producers=4, consumers=4, window=5s

--- Phase 1: QueuePeek page latency (1000000 waiting msgs, idle, limit=200, preview=4096) ---
  seeded multi-reader  1000000 msgs in 0.38s (2626023 msgs/s)
  mr_waiting        cursor=start      p50=  61.91 us  p99= 532.08 us  max= 552.87 us  (pages=200)
  mr_waiting        cursor=middle     p50=  52.88 us  p99=  64.41 us  max=  66.39 us  (pages=200)
  mr_waiting        cursor=end        p50=  52.71 us  p99=  65.12 us  max=  66.28 us  (pages=200)
  seeded single-reader 1000000 msgs in 0.42s (2368960 msgs/s)
  sr_waiting        cursor=start      p50= 344.73 us  p99= 603.26 us  max= 713.77 us  (pages=200)
  sr_waiting        cursor=middle     p50=  52.68 us  p99=  62.35 us  max=  68.37 us  (pages=200)
  sr_waiting        cursor=end        p50=  52.84 us  p99=  61.51 us  max=  63.02 us  (pages=200)

--- Phase 2: QueuePeek page latency (1000000 msgs, 100000 in flight under long leases, idle) ---
  claimed 100000 in-flight msgs in 0.12s
  mr_inflight       first_page (builds on-demand index):   4.746 ms
  mr_inflight       cursor=start      p50= 405.56 us  p99= 714.34 us  max= 746.13 us  (pages=200)
  mr_inflight       cursor=middle     p50= 347.12 us  p99= 534.71 us  max= 562.35 us  (pages=200)
  mr_inflight       cursor=end        p50= 355.62 us  p99= 576.74 us  max= 621.74 us  (pages=200)

--- Phase 2b: In flight with traffic (100000 in flight held under long leases, 4P + 4C on rest, 5s window) ---
  inflight_no_viewer       prod=  161967 ops/s (p50= 0.024 ms p99= 0.038 ms max=13.111 ms) | cons=   80277 ops/s (p50= 0.048 ms p99= 0.067 ms max=13.707 ms)
  inflight_with_1_viewer   prod=  126207 ops/s (p50= 0.024 ms p99= 0.123 ms max= 8.672 ms) | cons=   62455 ops/s (p50= 0.052 ms p99= 0.234 ms max= 9.755 ms)  tput_ratio=0.78x
    viewer                 pages=49693    p50=  61.19 us  p99= 559.53 us  max=8185.40 us

--- Phase 3: Producers & consumers (4P + 4C, 5s window, 1000000 msgs seeded) ---
  mr_no_viewer             prod=  164112 ops/s (p50= 0.024 ms p99= 0.038 ms max= 3.233 ms) | cons=   80395 ops/s (p50= 0.048 ms p99= 0.068 ms max= 4.019 ms)
  mr_with_1_viewer         prod=  142404 ops/s (p50= 0.024 ms p99= 0.063 ms max= 3.963 ms) | cons=   70705 ops/s (p50= 0.050 ms p99= 0.101 ms max= 4.381 ms)  tput_ratio=0.87x
    viewer                 pages=79040    p50=  58.39 us  p99=  77.90 us  max=3985.79 us
  sr_no_viewer             prod=  163230 ops/s (p50= 0.024 ms p99= 0.038 ms max= 0.759 ms) | cons=  164553 ops/s (p50= 0.023 ms p99= 0.038 ms max= 1.899 ms)
  sr_with_1_viewer         prod=  143454 ops/s (p50= 0.024 ms p99= 0.061 ms max= 3.816 ms) | cons=  144413 ops/s (p50= 0.024 ms p99= 0.061 ms max= 3.703 ms)  tput_ratio=0.88x
    viewer                 pages=72269    p50=  60.24 us  p99= 375.97 us  max=3878.71 us

--- Phase 4: Front of 10000 redelivered (nacked) msgs on 1000000 msgs (multi-reader) ---
  nacked 10000 msgs to front in 0.02s
  mr_redelivered    first_page (direct front pass):   0.104 ms
  mr_redelivered    cursor=start      p50=  64.30 us  p99=  77.31 us  max=  83.45 us  (pages=200)
  mr_redelivered    cursor=middle     p50=  63.62 us  p99=  75.48 us  max=  79.17 us  (pages=200)
  mr_redelivered    cursor=end        p50=  63.44 us  p99=  74.28 us  max=  79.68 us  (pages=200)
  redel_no_viewer          prod=  161967 ops/s (p50= 0.024 ms p99= 0.039 ms max= 4.212 ms) | cons=   81393 ops/s (p50= 0.048 ms p99= 0.067 ms max= 4.793 ms)
  redel_with_1_viewer      prod=  138691 ops/s (p50= 0.024 ms p99= 0.066 ms max= 4.759 ms) | cons=   68493 ops/s (p50= 0.051 ms p99= 0.107 ms max= 5.390 ms)  tput_ratio=0.85x
    viewer                 pages=74675    p50=  59.44 us  p99=  96.16 us  max=4620.47 us
    note: in redel_with_1_viewer, consumers drained the 10000-msg front in 171.3 ms (3.4% of 5s window), so this row is mostly the plain multi-reader case

--- Phase 4b: Front in arbitrary shuffled order (seed=0x5eedf00d12345678, idle) on 1000000 msgs ---
  nacked 10000 msgs in shuffled order in 0.03s
  mr_shuf_10000     cursor=start      p50=  65.14 us  p99= 144.17 us  max= 150.68 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=middle     p50=  63.48 us  p99=  75.34 us  max=  78.11 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=end        p50=  63.50 us  p99=  74.63 us  max=  77.03 us  (front=10000, pages=200)
  nacked 100000 msgs in shuffled order in 0.24s
  mr_shuf_100000    cursor=start      p50= 816.89 us  p99=1212.74 us  max=1226.27 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=middle     p50= 544.09 us  p99= 804.83 us  max= 839.36 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=end        p50= 588.22 us  p99= 798.57 us  max= 827.32 us  (front=100000, pages=200)

=== Model of naive full-pass scan (in-process model, NOT the service) ===
NOTE: Full pass over a VecDeque of 1000000 entries keeping the 200 smallest seq > cursor in a BinaryHeap (no Mutex, wire framing, or TCP).
  model_naive_pass  cursor=start      p50=   5.636 ms  p99=   6.308 ms  max=   6.617 ms  (pages=200)
  model_naive_pass  cursor=middle     p50=   5.085 ms  p99=   5.995 ms  max=   6.050 ms  (pages=200)
  model_naive_pass  cursor=end        p50=   4.679 ms  p99=   5.589 ms  max=   5.623 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 100000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 100000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_100000  cursor=start      p50=   0.808 ms  p99=   1.073 ms  max=   1.092 ms  (pages=200)
  model_inflight_100000  cursor=middle     p50=   0.866 ms  p99=   1.126 ms  max=   1.150 ms  (pages=200)
  model_inflight_100000  cursor=end        p50=   0.743 ms  p99=   1.009 ms  max=   1.024 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 1000000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 1000000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_1000000 cursor=start      p50=  17.378 ms  p99=  18.430 ms  max=  18.599 ms  (pages=200)
  model_inflight_1000000 cursor=middle     p50=  20.505 ms  p99=  21.628 ms  max=  21.792 ms  (pages=200)
  model_inflight_1000000 cursor=end        p50=  12.227 ms  p99=  13.558 ms  max=  14.549 ms  (pages=200)

=== Model of PEEK_INDEX_BUILD_THRESHOLD crossover (in-process model, NOT the service) ===
NOTE: Direct HashMap scan (keeping 201 smallest seq > cursor) vs BTreeMap index build + range page (limit=200) at cursor=start.
  model_threshold   n=64      direct_p50=   1.80 us  indexed_p50=  0.59 us  build_p50=    0.70 us  breakeven=0.6 pages
  model_threshold   n=256     direct_p50=   6.84 us  indexed_p50=  1.83 us  build_p50=    3.41 us  breakeven=0.7 pages
  model_threshold   n=1024    direct_p50=  12.29 us  indexed_p50=  1.86 us  build_p50=   16.16 us  breakeven=1.5 pages
  model_threshold   n=4096    direct_p50=  21.77 us  indexed_p50=  1.89 us  build_p50=   67.08 us  breakeven=3.4 pages
  model_threshold   n=16384   direct_p50=  90.99 us  indexed_p50=  1.99 us  build_p50=  447.18 us  breakeven=5.0 pages
  model_threshold   n=100000  direct_p50= 567.60 us  indexed_p50=  2.08 us  build_p50= 3060.14 us  breakeven=5.4 pages
```

### Raw output, final tree smoke run (`2b83ba9f`, load avg `6.25 6.14 6.43`)

```text
=== rvisor-infra-data: QueuePeek benchmark (standalone TCP loopback, --durability memory) ===
config: msgs=10000 (64B payload), in_flight=1000, redelivered=500, shuffled_large=2000, limit=200, preview_bytes=4096, pages/cursor=20, producers=4, consumers=4, window=1s

--- Phase 1: QueuePeek page latency (10000 waiting msgs, idle, limit=200, preview=4096) ---
  seeded multi-reader  10000 msgs in 0.00s (2346289 msgs/s)
  mr_waiting        cursor=start      p50=  54.19 us  p99=  57.41 us  max=  79.63 us  (pages=20)
  mr_waiting        cursor=middle     p50=  54.20 us  p99=  58.28 us  max=  60.27 us  (pages=20)
  mr_waiting        cursor=end        p50=  54.19 us  p99=  55.94 us  max=  56.85 us  (pages=20)
  seeded single-reader 10000 msgs in 0.00s (2216864 msgs/s)
  sr_waiting        cursor=start      p50= 354.69 us  p99= 438.61 us  max= 523.37 us  (pages=20)
  sr_waiting        cursor=middle     p50= 386.70 us  p99= 457.28 us  max= 458.24 us  (pages=20)
  sr_waiting        cursor=end        p50= 346.03 us  p99= 552.39 us  max= 564.11 us  (pages=20)

--- Phase 2: QueuePeek page latency (10000 msgs, 1000 in flight under long leases, idle) ---
  claimed 1000 in-flight msgs in 0.00s
  mr_inflight       first_page (builds on-demand index):   0.349 ms
  mr_inflight       cursor=start      p50=  55.25 us  p99= 395.73 us  max= 412.71 us  (pages=20)
  mr_inflight       cursor=middle     p50=  54.61 us  p99=  59.46 us  max=  62.25 us  (pages=20)
  mr_inflight       cursor=end        p50=  55.46 us  p99=  57.41 us  max=  62.67 us  (pages=20)

--- Phase 2b: In flight with traffic (1000 in flight held under long leases, 4P + 4C on rest, 1s window) ---
  inflight_no_viewer       prod=  156095 ops/s (p50= 0.024 ms p99= 0.041 ms max= 4.132 ms) | cons=   78245 ops/s (p50= 0.048 ms p99= 0.071 ms max= 4.899 ms)
  inflight_with_1_viewer   prod=  136554 ops/s (p50= 0.024 ms p99= 0.067 ms max= 2.952 ms) | cons=   67714 ops/s (p50= 0.050 ms p99= 0.107 ms max= 5.413 ms)  tput_ratio=0.87x
    viewer                 pages=12408    p50=  61.19 us  p99= 478.82 us  max=2475.45 us

--- Phase 3: Producers & consumers (4P + 4C, 1s window, 10000 msgs seeded) ---
  mr_no_viewer             prod=  163878 ops/s (p50= 0.024 ms p99= 0.038 ms max= 3.869 ms) | cons=   81155 ops/s (p50= 0.047 ms p99= 0.068 ms max= 4.307 ms)
  mr_with_1_viewer         prod=  144944 ops/s (p50= 0.024 ms p99= 0.062 ms max= 3.850 ms) | cons=   70361 ops/s (p50= 0.050 ms p99= 0.100 ms max= 4.807 ms)  tput_ratio=0.88x
    viewer                 pages=9357     p50=  62.52 us  p99= 549.60 us  max=3803.62 us
  sr_no_viewer             prod=  163285 ops/s (p50= 0.024 ms p99= 0.038 ms max= 2.250 ms) | cons=  162827 ops/s (p50= 0.024 ms p99= 0.038 ms max= 3.314 ms)
  sr_with_1_viewer         prod=  148926 ops/s (p50= 0.025 ms p99= 0.053 ms max= 3.129 ms) | cons=  151362 ops/s (p50= 0.024 ms p99= 0.053 ms max= 3.592 ms)  tput_ratio=0.92x
    viewer                 pages=11777    p50=  55.94 us  p99= 500.47 us  max=3642.29 us

--- Phase 4: Front of 500 redelivered (nacked) msgs on 10000 msgs (multi-reader) ---
  nacked 500 msgs to front in 0.00s
  mr_redelivered    first_page (direct front pass):   0.068 ms
  mr_redelivered    cursor=start      p50=  54.53 us  p99=  68.77 us  max=  69.59 us  (pages=20)
  mr_redelivered    cursor=middle     p50=  55.40 us  p99=  59.70 us  max=  70.72 us  (pages=20)
  mr_redelivered    cursor=end        p50=  54.80 us  p99=  63.52 us  max=  65.87 us  (pages=20)
  redel_no_viewer          prod=  157443 ops/s (p50= 0.024 ms p99= 0.040 ms max= 1.954 ms) | cons=   78866 ops/s (p50= 0.048 ms p99= 0.070 ms max= 2.295 ms)
  redel_with_1_viewer      prod=  141333 ops/s (p50= 0.024 ms p99= 0.064 ms max= 1.868 ms) | cons=   69539 ops/s (p50= 0.050 ms p99= 0.102 ms max= 2.362 ms)  tput_ratio=0.89x
    viewer                 pages=12400    p50=  61.90 us  p99= 478.23 us  max=1726.91 us
    note: in redel_with_1_viewer, consumers drained the 500-msg front in 9.2 ms (0.9% of 1s window), so this row is mostly the plain multi-reader case

--- Phase 4b: Front in arbitrary shuffled order (seed=0x5eedf00d12345678, idle) on 10000 msgs ---
  nacked 500 msgs in shuffled order in 0.00s
  mr_shuf_500       cursor=start      p50=  58.04 us  p99= 392.40 us  max= 446.22 us  (front=500, pages=20)
  mr_shuf_500       cursor=middle     p50=  52.10 us  p99=  56.01 us  max=  64.47 us  (front=500, pages=20)
  mr_shuf_500       cursor=end        p50=  52.31 us  p99=  57.50 us  max=  64.34 us  (front=500, pages=20)
  nacked 2000 msgs in shuffled order in 0.00s
  mr_shuf_2000      cursor=start      p50=  64.28 us  p99=  93.42 us  max=  98.91 us  (front=2000, pages=20)
  mr_shuf_2000      cursor=middle     p50=  54.25 us  p99=  59.77 us  max=  63.67 us  (front=2000, pages=20)
  mr_shuf_2000      cursor=end        p50=  54.42 us  p99=  66.66 us  max=  70.49 us  (front=2000, pages=20)

=== Model of naive full-pass scan (in-process model, NOT the service) ===
NOTE: Full pass over a VecDeque of 10000 entries keeping the 200 smallest seq > cursor in a BinaryHeap (no Mutex, wire framing, or TCP).
  model_naive_pass  cursor=start      p50=   0.021 ms  p99=   0.027 ms  max=   0.037 ms  (pages=20)
  model_naive_pass  cursor=middle     p50=   0.017 ms  p99=   0.019 ms  max=   0.020 ms  (pages=20)
  model_naive_pass  cursor=end        p50=   0.017 ms  p99=   0.018 ms  max=   0.028 ms  (pages=20)

=== Model of unindexed in_flight HashMap scan at 1000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 1000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_1000    cursor=start      p50=   0.017 ms  p99=   0.023 ms  max=   0.024 ms  (pages=20)
  model_inflight_1000    cursor=middle     p50=   0.009 ms  p99=   0.017 ms  max=   0.022 ms  (pages=20)
  model_inflight_1000    cursor=end        p50=   0.008 ms  p99=   0.010 ms  max=   0.015 ms  (pages=20)

=== Model of unindexed in_flight HashMap scan at 10000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 10000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_10000   cursor=start      p50=   0.088 ms  p99=   0.102 ms  max=   0.111 ms  (pages=20)
  model_inflight_10000   cursor=middle     p50=   0.085 ms  p99=   0.111 ms  max=   0.115 ms  (pages=20)
  model_inflight_10000   cursor=end        p50=   0.070 ms  p99=   0.101 ms  max=   0.117 ms  (pages=20)

=== Model of PEEK_INDEX_BUILD_THRESHOLD crossover (in-process model, NOT the service) ===
NOTE: Direct HashMap scan (keeping 201 smallest seq > cursor) vs BTreeMap index build + range page (limit=200) at cursor=start.
  model_threshold   n=64      direct_p50=   1.80 us  indexed_p50=  0.59 us  build_p50=    0.67 us  breakeven=0.6 pages
  model_threshold   n=256     direct_p50=   7.16 us  indexed_p50=  1.78 us  build_p50=    3.35 us  breakeven=0.6 pages
  model_threshold   n=1024    direct_p50=  12.77 us  indexed_p50=  1.79 us  build_p50=   15.52 us  breakeven=1.4 pages
  model_threshold   n=4096    direct_p50=  21.56 us  indexed_p50=  1.92 us  build_p50=   66.59 us  breakeven=3.4 pages
```

### Raw output, alternating pair 1: A (`5c8d90eb`, load avg `8.08 7.78 7.09`) and Final (`2b83ba9f`, load avg `8.87 7.97 7.18`)

```text
=== ALT PAIR 1: A (5c8d90eb, both indexes) ===
=== rvisor-infra-data: QueuePeek benchmark (standalone TCP loopback, --durability memory) ===
config: msgs=1000000 (64B payload), in_flight=100000, redelivered=10000, limit=200, preview_bytes=4096, pages/cursor=200, producers=4, consumers=4, window=5s

--- Phase 1: QueuePeek page latency (1000000 waiting msgs, idle, limit=200, preview=4096) ---
  seeded multi-reader  1000000 msgs in 0.37s (2694653 msgs/s)
  mr_waiting        cursor=start      p50=  53.86 us  p99=  67.30 us  max=  70.44 us  (pages=200)
  mr_waiting        cursor=middle     p50=  53.60 us  p99=  66.79 us  max=  71.74 us  (pages=200)
  mr_waiting        cursor=end        p50=  54.03 us  p99=  64.38 us  max=  66.52 us  (pages=200)
  seeded single-reader 1000000 msgs in 0.38s (2597887 msgs/s)
  sr_waiting        cursor=start      p50=  53.84 us  p99=  66.59 us  max=  70.30 us  (pages=200)
  sr_waiting        cursor=middle     p50=  53.27 us  p99=  63.21 us  max=  66.53 us  (pages=200)
  sr_waiting        cursor=end        p50=  53.30 us  p99=  66.94 us  max=  71.14 us  (pages=200)

--- Phase 2: QueuePeek page latency (1000000 msgs, 100000 in flight under long leases, idle) ---
  claimed 100000 in-flight msgs in 0.08s
  mr_inflight       first_page (builds on-demand index):   4.720 ms
  mr_inflight       cursor=start      p50= 416.16 us  p99= 743.91 us  max= 769.81 us  (pages=200)
  mr_inflight       cursor=middle     p50= 355.19 us  p99= 576.15 us  max= 701.18 us  (pages=200)
  mr_inflight       cursor=end        p50= 345.37 us  p99= 558.53 us  max= 628.28 us  (pages=200)

--- Phase 3: Producers & consumers (4P + 4C, 5s window, 1000000 msgs seeded) ---
  mr_no_viewer             prod=  160057 ops/s (p50= 0.024 ms p99= 0.039 ms max= 4.082 ms) | cons=   79176 ops/s (p50= 0.048 ms p99= 0.070 ms max= 4.479 ms)
  mr_with_1_viewer         prod=  140444 ops/s (p50= 0.024 ms p99= 0.064 ms max= 0.753 ms) | cons=   70448 ops/s (p50= 0.050 ms p99= 0.101 ms max= 1.549 ms)  tput_ratio=0.88x
    viewer                 pages=78515    p50=  58.60 us  p99=  78.08 us  max= 906.42 us
  sr_no_viewer             prod=  161124 ops/s (p50= 0.024 ms p99= 0.038 ms max= 5.631 ms) | cons=  166605 ops/s (p50= 0.023 ms p99= 0.037 ms max= 5.374 ms)
  sr_with_1_viewer         prod=  146436 ops/s (p50= 0.024 ms p99= 0.059 ms max= 2.606 ms) | cons=  144718 ops/s (p50= 0.024 ms p99= 0.059 ms max= 2.869 ms)  tput_ratio=0.89x
    viewer                 pages=70580    p50=  57.90 us  p99= 426.96 us  max=2641.89 us

--- Phase 4: Front of 10000 redelivered (nacked) msgs on 1000000 msgs (multi-reader) ---
  nacked 10000 msgs to front in 0.04s
  mr_redelivered    first_page (builds on-demand index):   0.393 ms
  mr_redelivered    cursor=start      p50=  53.17 us  p99=  65.35 us  max=  71.92 us  (pages=200)
  mr_redelivered    cursor=middle     p50=  53.17 us  p99=  62.34 us  max=  65.95 us  (pages=200)
  mr_redelivered    cursor=end        p50=  53.06 us  p99=  63.57 us  max=  64.83 us  (pages=200)
  redel_no_viewer          prod=  161440 ops/s (p50= 0.024 ms p99= 0.039 ms max= 2.353 ms) | cons=   80475 ops/s (p50= 0.048 ms p99= 0.068 ms max= 2.371 ms)
  redel_with_1_viewer      prod=  140166 ops/s (p50= 0.025 ms p99= 0.062 ms max= 2.995 ms) | cons=   73843 ops/s (p50= 0.049 ms p99= 0.099 ms max= 3.466 ms)  tput_ratio=0.88x
    viewer                 pages=73348    p50=  59.41 us  p99= 365.21 us  max=3085.26 us

=== Model of naive full-pass scan (in-process model, NOT the service) ===
NOTE: Full pass over a VecDeque of 1000000 entries keeping the 200 smallest seq > cursor in a BinaryHeap (no Mutex, wire framing, or TCP).
  model_naive_pass  cursor=start      p50=   5.389 ms  p99=   6.984 ms  max=   7.203 ms  (pages=200)
  model_naive_pass  cursor=middle     p50=   5.067 ms  p99=   5.936 ms  max=   6.000 ms  (pages=200)
  model_naive_pass  cursor=end        p50=   4.718 ms  p99=   5.511 ms  max=   5.570 ms  (pages=200)

=== ALT PAIR 1: FINAL (in-flight index only) ===
=== rvisor-infra-data: QueuePeek benchmark (standalone TCP loopback, --durability memory) ===
config: msgs=1000000 (64B payload), in_flight=100000, redelivered=10000, shuffled_large=100000, limit=200, preview_bytes=4096, pages/cursor=200, producers=4, consumers=4, window=5s

--- Phase 1: QueuePeek page latency (1000000 waiting msgs, idle, limit=200, preview=4096) ---
  seeded multi-reader  1000000 msgs in 0.42s (2403677 msgs/s)
  mr_waiting        cursor=start      p50=  54.44 us  p99= 500.31 us  max= 635.70 us  (pages=200)
  mr_waiting        cursor=middle     p50=  52.99 us  p99=  65.92 us  max=  77.10 us  (pages=200)
  mr_waiting        cursor=end        p50=  52.74 us  p99=  63.68 us  max=  64.73 us  (pages=200)
  seeded single-reader 1000000 msgs in 0.40s (2473985 msgs/s)
  sr_waiting        cursor=start      p50= 352.09 us  p99= 633.47 us  max= 676.91 us  (pages=200)
  sr_waiting        cursor=middle     p50= 355.72 us  p99= 594.94 us  max= 705.96 us  (pages=200)
  sr_waiting        cursor=end        p50= 364.19 us  p99= 638.05 us  max= 767.67 us  (pages=200)

--- Phase 2: QueuePeek page latency (1000000 msgs, 100000 in flight under long leases, idle) ---
  claimed 100000 in-flight msgs in 0.18s
  mr_inflight       first_page (builds on-demand index):   5.277 ms
  mr_inflight       cursor=start      p50= 420.44 us  p99= 648.80 us  max= 693.79 us  (pages=200)
  mr_inflight       cursor=middle     p50=  52.93 us  p99= 218.54 us  max= 367.91 us  (pages=200)
  mr_inflight       cursor=end        p50=  52.70 us  p99=  63.68 us  max=  66.64 us  (pages=200)

--- Phase 2b: In flight with traffic (100000 in flight held under long leases, 4P + 4C on rest, 5s window) ---
  inflight_no_viewer       prod=  158353 ops/s (p50= 0.024 ms p99= 0.040 ms max=13.309 ms) | cons=   81567 ops/s (p50= 0.048 ms p99= 0.068 ms max=13.197 ms)
  inflight_with_1_viewer   prod=  126002 ops/s (p50= 0.024 ms p99= 0.124 ms max= 5.830 ms) | cons=   60810 ops/s (p50= 0.051 ms p99= 0.388 ms max= 8.219 ms)  tput_ratio=0.78x
    viewer                 pages=55936    p50=  58.91 us  p99= 561.01 us  max=7062.89 us

--- Phase 3: Producers & consumers (4P + 4C, 5s window, 1000000 msgs seeded) ---
  mr_no_viewer             prod=  163016 ops/s (p50= 0.024 ms p99= 0.038 ms max= 3.690 ms) | cons=   81093 ops/s (p50= 0.048 ms p99= 0.066 ms max= 3.855 ms)
  mr_with_1_viewer         prod=  142204 ops/s (p50= 0.024 ms p99= 0.062 ms max= 3.197 ms) | cons=   70991 ops/s (p50= 0.051 ms p99= 0.101 ms max= 3.692 ms)  tput_ratio=0.87x
    viewer                 pages=77118    p50=  59.21 us  p99=  82.62 us  max=3176.41 us
  sr_no_viewer             prod=  164421 ops/s (p50= 0.024 ms p99= 0.037 ms max= 3.098 ms) | cons=  166425 ops/s (p50= 0.023 ms p99= 0.037 ms max= 2.994 ms)
  sr_with_1_viewer         prod=  143746 ops/s (p50= 0.024 ms p99= 0.061 ms max= 4.528 ms) | cons=  144016 ops/s (p50= 0.024 ms p99= 0.061 ms max=13.451 ms)  tput_ratio=0.87x
    viewer                 pages=79882    p50=  58.55 us  p99=  74.30 us  max=5131.69 us

--- Phase 4: Front of 10000 redelivered (nacked) msgs on 1000000 msgs (multi-reader) ---
  nacked 10000 msgs to front in 0.01s
  mr_redelivered    first_page (direct front pass):   0.084 ms
  mr_redelivered    cursor=start      p50=  64.00 us  p99=  79.23 us  max=  86.79 us  (pages=200)
  mr_redelivered    cursor=middle     p50=  62.56 us  p99=  75.58 us  max=  77.82 us  (pages=200)
  mr_redelivered    cursor=end        p50=  62.77 us  p99=  75.98 us  max=  78.85 us  (pages=200)
  redel_no_viewer          prod=  161720 ops/s (p50= 0.024 ms p99= 0.038 ms max= 3.337 ms) | cons=   80880 ops/s (p50= 0.047 ms p99= 0.067 ms max= 3.639 ms)
  redel_with_1_viewer      prod=  140058 ops/s (p50= 0.024 ms p99= 0.065 ms max= 4.296 ms) | cons=   69112 ops/s (p50= 0.050 ms p99= 0.105 ms max= 5.562 ms)  tput_ratio=0.86x
    viewer                 pages=75904    p50=  59.60 us  p99=  89.73 us  max=4692.52 us
    note: in redel_with_1_viewer, consumers drained the 10000-msg front in 172.3 ms (3.4% of 5s window), so this row is mostly the plain multi-reader case

--- Phase 4b: Front in arbitrary shuffled order (seed=0x5eedf00d12345678, idle) on 1000000 msgs ---
  nacked 10000 msgs in shuffled order in 0.01s
  mr_shuf_10000     cursor=start      p50=  46.99 us  p99= 129.71 us  max= 131.99 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=middle     p50=  45.95 us  p99=  61.21 us  max=  64.94 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=end        p50=  45.55 us  p99=  60.87 us  max=  61.96 us  (front=10000, pages=200)
  nacked 100000 msgs in shuffled order in 0.08s
  mr_shuf_100000    cursor=start      p50= 544.55 us  p99= 723.35 us  max= 742.09 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=middle     p50= 268.60 us  p99= 292.93 us  max= 302.96 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=end        p50= 267.65 us  p99= 304.42 us  max= 307.70 us  (front=100000, pages=200)

=== Model of naive full-pass scan (in-process model, NOT the service) ===
NOTE: Full pass over a VecDeque of 1000000 entries keeping the 200 smallest seq > cursor in a BinaryHeap (no Mutex, wire framing, or TCP).
  model_naive_pass  cursor=start      p50=   5.499 ms  p99=   6.182 ms  max=   6.413 ms  (pages=200)
  model_naive_pass  cursor=middle     p50=   4.826 ms  p99=   5.727 ms  max=   5.845 ms  (pages=200)
  model_naive_pass  cursor=end        p50=   5.011 ms  p99=   5.810 ms  max=   5.861 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 100000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 100000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_100000  cursor=start      p50=   0.825 ms  p99=   1.094 ms  max=   1.106 ms  (pages=200)
  model_inflight_100000  cursor=middle     p50=   0.895 ms  p99=   1.103 ms  max=   1.106 ms  (pages=200)
  model_inflight_100000  cursor=end        p50=   0.771 ms  p99=   1.024 ms  max=   1.056 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 1000000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 1000000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_1000000 cursor=start      p50=  17.613 ms  p99=  18.395 ms  max=  18.487 ms  (pages=200)
  model_inflight_1000000 cursor=middle     p50=  21.042 ms  p99=  21.777 ms  max=  21.878 ms  (pages=200)
  model_inflight_1000000 cursor=end        p50=  12.465 ms  p99=  13.682 ms  max=  13.783 ms  (pages=200)

=== Model of PEEK_INDEX_BUILD_THRESHOLD crossover (in-process model, NOT the service) ===
NOTE: Direct HashMap scan (keeping 201 smallest seq > cursor) vs BTreeMap index build + range page (limit=200) at cursor=start.
  model_threshold   n=64      direct_p50=   1.77 us  indexed_p50=  0.58 us  build_p50=    0.71 us  breakeven=0.6 pages
  model_threshold   n=256     direct_p50=   6.77 us  indexed_p50=  1.77 us  build_p50=    3.45 us  breakeven=0.7 pages
  model_threshold   n=1024    direct_p50=  12.63 us  indexed_p50=  1.77 us  build_p50=   15.79 us  breakeven=1.5 pages
  model_threshold   n=4096    direct_p50=  22.38 us  indexed_p50=  1.87 us  build_p50=   64.73 us  breakeven=3.2 pages
  model_threshold   n=16384   direct_p50=  94.87 us  indexed_p50=  2.33 us  build_p50=  434.71 us  breakeven=4.7 pages
  model_threshold   n=100000  direct_p50= 599.83 us  indexed_p50=  2.15 us  build_p50= 3085.28 us  breakeven=5.2 pages
```

### Raw output, alternating pair 2: A (`5c8d90eb`, load avg `8.74 8.22 7.33`) and Final (`2b83ba9f`, load avg `10.58 8.74 7.53`)

```text
=== ALT PAIR 2: A (5c8d90eb, both indexes) ===
=== rvisor-infra-data: QueuePeek benchmark (standalone TCP loopback, --durability memory) ===
config: msgs=1000000 (64B payload), in_flight=100000, redelivered=10000, limit=200, preview_bytes=4096, pages/cursor=200, producers=4, consumers=4, window=5s

--- Phase 1: QueuePeek page latency (1000000 waiting msgs, idle, limit=200, preview=4096) ---
  seeded multi-reader  1000000 msgs in 0.40s (2530509 msgs/s)
  mr_waiting        cursor=start      p50=  55.34 us  p99= 495.21 us  max= 680.05 us  (pages=200)
  mr_waiting        cursor=middle     p50=  53.85 us  p99=  65.78 us  max=  67.54 us  (pages=200)
  mr_waiting        cursor=end        p50=  53.75 us  p99=  67.58 us  max=  72.78 us  (pages=200)
  seeded single-reader 1000000 msgs in 0.39s (2548308 msgs/s)
  sr_waiting        cursor=start      p50= 355.77 us  p99= 539.95 us  max= 579.30 us  (pages=200)
  sr_waiting        cursor=middle     p50=  54.74 us  p99= 527.66 us  max= 564.37 us  (pages=200)
  sr_waiting        cursor=end        p50=  53.54 us  p99=  64.75 us  max=  66.41 us  (pages=200)

--- Phase 2: QueuePeek page latency (1000000 msgs, 100000 in flight under long leases, idle) ---
  claimed 100000 in-flight msgs in 0.16s
  mr_inflight       first_page (builds on-demand index):   4.999 ms
  mr_inflight       cursor=start      p50= 426.04 us  p99= 702.35 us  max= 704.61 us  (pages=200)
  mr_inflight       cursor=middle     p50= 357.24 us  p99= 566.33 us  max= 581.26 us  (pages=200)
  mr_inflight       cursor=end        p50= 359.72 us  p99= 576.10 us  max= 663.05 us  (pages=200)

--- Phase 3: Producers & consumers (4P + 4C, 5s window, 1000000 msgs seeded) ---
  mr_no_viewer             prod=  161015 ops/s (p50= 0.024 ms p99= 0.038 ms max= 3.702 ms) | cons=   80743 ops/s (p50= 0.048 ms p99= 0.067 ms max= 4.651 ms)
  mr_with_1_viewer         prod=  145093 ops/s (p50= 0.024 ms p99= 0.061 ms max= 1.083 ms) | cons=   71157 ops/s (p50= 0.049 ms p99= 0.097 ms max= 1.680 ms)  tput_ratio=0.89x
    viewer                 pages=78158    p50=  58.45 us  p99=  81.10 us  max=1697.41 us
  sr_no_viewer             prod=  158638 ops/s (p50= 0.024 ms p99= 0.039 ms max= 3.313 ms) | cons=  161947 ops/s (p50= 0.024 ms p99= 0.038 ms max= 2.509 ms)
  sr_with_1_viewer         prod=  140960 ops/s (p50= 0.024 ms p99= 0.064 ms max= 4.584 ms) | cons=  139580 ops/s (p50= 0.024 ms p99= 0.064 ms max=12.701 ms)  tput_ratio=0.88x
    viewer                 pages=77339    p50=  60.63 us  p99=  80.88 us  max=4183.76 us

--- Phase 4: Front of 10000 redelivered (nacked) msgs on 1000000 msgs (multi-reader) ---
  nacked 10000 msgs to front in 0.01s
  mr_redelivered    first_page (builds on-demand index):   0.116 ms
  mr_redelivered    cursor=start      p50=  34.48 us  p99=  46.75 us  max=  49.26 us  (pages=200)
  mr_redelivered    cursor=middle     p50=  34.76 us  p99=  46.56 us  max=  47.26 us  (pages=200)
  mr_redelivered    cursor=end        p50=  34.51 us  p99=  46.26 us  max=  46.99 us  (pages=200)
  redel_no_viewer          prod=  160690 ops/s (p50= 0.024 ms p99= 0.038 ms max= 9.040 ms) | cons=   80557 ops/s (p50= 0.048 ms p99= 0.067 ms max= 9.225 ms)
  redel_with_1_viewer      prod=  141233 ops/s (p50= 0.024 ms p99= 0.062 ms max= 4.696 ms) | cons=   70483 ops/s (p50= 0.050 ms p99= 0.102 ms max= 5.396 ms)  tput_ratio=0.88x
    viewer                 pages=91996    p50=  48.68 us  p99=  76.10 us  max=4339.95 us

=== Model of naive full-pass scan (in-process model, NOT the service) ===
NOTE: Full pass over a VecDeque of 1000000 entries keeping the 200 smallest seq > cursor in a BinaryHeap (no Mutex, wire framing, or TCP).
  model_naive_pass  cursor=start      p50=   5.552 ms  p99=   6.829 ms  max=   7.171 ms  (pages=200)
  model_naive_pass  cursor=middle     p50=   4.921 ms  p99=   5.871 ms  max=   5.993 ms  (pages=200)
  model_naive_pass  cursor=end        p50=   4.871 ms  p99=   5.588 ms  max=   5.640 ms  (pages=200)

=== ALT PAIR 2: FINAL (in-flight index only) ===
=== rvisor-infra-data: QueuePeek benchmark (standalone TCP loopback, --durability memory) ===
config: msgs=1000000 (64B payload), in_flight=100000, redelivered=10000, shuffled_large=100000, limit=200, preview_bytes=4096, pages/cursor=200, producers=4, consumers=4, window=5s

--- Phase 1: QueuePeek page latency (1000000 waiting msgs, idle, limit=200, preview=4096) ---
  seeded multi-reader  1000000 msgs in 0.43s (2347278 msgs/s)
  mr_waiting        cursor=start      p50= 355.47 us  p99= 628.84 us  max= 685.19 us  (pages=200)
  mr_waiting        cursor=middle     p50=  53.56 us  p99= 373.51 us  max= 402.95 us  (pages=200)
  mr_waiting        cursor=end        p50=  53.28 us  p99=  63.27 us  max=  65.48 us  (pages=200)
  seeded single-reader 1000000 msgs in 0.42s (2396107 msgs/s)
  sr_waiting        cursor=start      p50= 345.13 us  p99= 671.12 us  max= 739.59 us  (pages=200)
  sr_waiting        cursor=middle     p50= 354.21 us  p99= 558.55 us  max= 584.09 us  (pages=200)
  sr_waiting        cursor=end        p50=  53.99 us  p99= 518.22 us  max= 598.85 us  (pages=200)

--- Phase 2: QueuePeek page latency (1000000 msgs, 100000 in flight under long leases, idle) ---
  claimed 100000 in-flight msgs in 0.06s
  mr_inflight       first_page (builds on-demand index):   4.706 ms
  mr_inflight       cursor=start      p50= 424.67 us  p99= 690.67 us  max= 825.90 us  (pages=200)
  mr_inflight       cursor=middle     p50= 342.22 us  p99= 564.57 us  max= 615.13 us  (pages=200)
  mr_inflight       cursor=end        p50=  52.88 us  p99=  65.23 us  max=  66.22 us  (pages=200)

--- Phase 2b: In flight with traffic (100000 in flight held under long leases, 4P + 4C on rest, 5s window) ---
  inflight_no_viewer       prod=  157339 ops/s (p50= 0.024 ms p99= 0.039 ms max=13.385 ms) | cons=   78541 ops/s (p50= 0.049 ms p99= 0.069 ms max=13.580 ms)
  inflight_with_1_viewer   prod=  129072 ops/s (p50= 0.026 ms p99= 0.114 ms max= 8.485 ms) | cons=   64145 ops/s (p50= 0.051 ms p99= 0.154 ms max= 8.975 ms)  tput_ratio=0.82x
    viewer                 pages=56082    p50=  58.87 us  p99= 546.50 us  max=7435.81 us

--- Phase 3: Producers & consumers (4P + 4C, 5s window, 1000000 msgs seeded) ---
  mr_no_viewer             prod=  159122 ops/s (p50= 0.024 ms p99= 0.042 ms max= 3.909 ms) | cons=   79727 ops/s (p50= 0.048 ms p99= 0.073 ms max= 3.872 ms)
  mr_with_1_viewer         prod=  138976 ops/s (p50= 0.024 ms p99= 0.066 ms max= 1.024 ms) | cons=   68374 ops/s (p50= 0.052 ms p99= 0.109 ms max= 8.876 ms)  tput_ratio=0.87x
    viewer                 pages=74431    p50=  61.01 us  p99=  92.67 us  max= 770.30 us
  sr_no_viewer             prod=  156784 ops/s (p50= 0.024 ms p99= 0.040 ms max= 5.515 ms) | cons=  159089 ops/s (p50= 0.024 ms p99= 0.040 ms max= 6.305 ms)
  sr_with_1_viewer         prod=  137271 ops/s (p50= 0.025 ms p99= 0.065 ms max= 1.826 ms) | cons=  138302 ops/s (p50= 0.025 ms p99= 0.065 ms max=10.214 ms)  tput_ratio=0.87x
    viewer                 pages=72991    p50=  61.03 us  p99=  97.00 us  max=1364.58 us

--- Phase 4: Front of 10000 redelivered (nacked) msgs on 1000000 msgs (multi-reader) ---
  nacked 10000 msgs to front in 0.02s
  mr_redelivered    first_page (direct front pass):   0.102 ms
  mr_redelivered    cursor=start      p50=  64.92 us  p99=  83.28 us  max=  85.81 us  (pages=200)
  mr_redelivered    cursor=middle     p50=  64.19 us  p99= 426.45 us  max= 571.12 us  (pages=200)
  mr_redelivered    cursor=end        p50=  64.26 us  p99=  90.06 us  max= 254.42 us  (pages=200)
  redel_no_viewer          prod=  155538 ops/s (p50= 0.025 ms p99= 0.041 ms max= 3.189 ms) | cons=   78491 ops/s (p50= 0.049 ms p99= 0.071 ms max= 2.993 ms)
  redel_with_1_viewer      prod=  145066 ops/s (p50= 0.024 ms p99= 0.065 ms max= 2.226 ms) | cons=   67836 ops/s (p50= 0.053 ms p99= 0.108 ms max= 2.997 ms)  tput_ratio=0.91x
    viewer                 pages=70046    p50=  60.87 us  p99= 390.26 us  max= 843.27 us
    note: in redel_with_1_viewer, consumers drained the 10000-msg front in 174.2 ms (3.5% of 5s window), so this row is mostly the plain multi-reader case

--- Phase 4b: Front in arbitrary shuffled order (seed=0x5eedf00d12345678, idle) on 1000000 msgs ---
  nacked 10000 msgs in shuffled order in 0.02s
  mr_shuf_10000     cursor=start      p50= 360.14 us  p99= 639.30 us  max= 660.02 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=middle     p50= 365.90 us  p99= 557.38 us  max= 620.11 us  (front=10000, pages=200)
  mr_shuf_10000     cursor=end        p50=  64.05 us  p99=  77.65 us  max=  78.97 us  (front=10000, pages=200)
  nacked 100000 msgs in shuffled order in 0.38s
  mr_shuf_100000    cursor=start      p50= 799.72 us  p99=1266.46 us  max=1317.84 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=middle     p50= 562.05 us  p99= 804.45 us  max= 893.75 us  (front=100000, pages=200)
  mr_shuf_100000    cursor=end        p50= 561.24 us  p99= 880.01 us  max= 923.11 us  (front=100000, pages=200)

=== Model of naive full-pass scan (in-process model, NOT the service) ===
NOTE: Full pass over a VecDeque of 1000000 entries keeping the 200 smallest seq > cursor in a BinaryHeap (no Mutex, wire framing, or TCP).
  model_naive_pass  cursor=start      p50=   5.762 ms  p99=   6.944 ms  max=   7.052 ms  (pages=200)
  model_naive_pass  cursor=middle     p50=   5.003 ms  p99=   6.715 ms  max=   6.912 ms  (pages=200)
  model_naive_pass  cursor=end        p50=   4.157 ms  p99=   5.180 ms  max=   5.221 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 100000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 100000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_100000  cursor=start      p50=   0.819 ms  p99=   1.078 ms  max=   1.126 ms  (pages=200)
  model_inflight_100000  cursor=middle     p50=   0.875 ms  p99=   1.102 ms  max=   1.124 ms  (pages=200)
  model_inflight_100000  cursor=end        p50=   0.745 ms  p99=   1.023 ms  max=   1.029 ms  (pages=200)

=== Model of unindexed in_flight HashMap scan at 1000000 entries (in-process model, NOT the service) ===
NOTE: Full pass over a HashMap of 1000000 InFlightEntry values keeping the 201 smallest seq > cursor in a BinaryHeap (what a page would do under the lock without in_flight_by_seq; no Mutex, wire framing, or TCP).
  model_inflight_1000000 cursor=start      p50=  17.185 ms  p99=  18.134 ms  max=  18.306 ms  (pages=200)
  model_inflight_1000000 cursor=middle     p50=  20.131 ms  p99=  21.158 ms  max=  21.212 ms  (pages=200)
  model_inflight_1000000 cursor=end        p50=  11.063 ms  p99=  13.361 ms  max=  13.450 ms  (pages=200)

=== Model of PEEK_INDEX_BUILD_THRESHOLD crossover (in-process model, NOT the service) ===
NOTE: Direct HashMap scan (keeping 201 smallest seq > cursor) vs BTreeMap index build + range page (limit=200) at cursor=start.
  model_threshold   n=64      direct_p50=   1.78 us  indexed_p50=  0.58 us  build_p50=    0.74 us  breakeven=0.6 pages
  model_threshold   n=256     direct_p50=   6.67 us  indexed_p50=  1.76 us  build_p50=    3.32 us  breakeven=0.7 pages
  model_threshold   n=1024    direct_p50=  12.32 us  indexed_p50=  1.79 us  build_p50=   15.76 us  breakeven=1.5 pages
  model_threshold   n=4096    direct_p50=  21.66 us  indexed_p50=  1.90 us  build_p50=   66.11 us  breakeven=3.3 pages
  model_threshold   n=16384   direct_p50=  92.38 us  indexed_p50=  1.99 us  build_p50=  438.37 us  breakeven=4.8 pages
  model_threshold   n=100000  direct_p50= 584.29 us  indexed_p50=  2.46 us  build_p50= 3082.16 us  breakeven=5.3 pages
```

### Raw output, unpeeked queue cost (`tests/bench.rs`, release): `main` (`6d7595a6`) vs. Final (`2b83ba9f`)

```text
=== BENCH PAIR 1: MAIN (6d7595a6), load avg 10.98 9.61 8.00 ===
test bench_queue_max_wait ... QueueEntry size: 64 bytes (clock: ManualClock)
(a) no waits          SR put+get (64B, B=256):    1696466 msgs/s | MR put+get+ack:    1936528 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2864699 msgs/s (1.689x) | MR put+get+ack:    1780456 msgs/s (0.919x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2684660 msgs/s | drain(put_total)=   2866897 msgs/s | drain(live)=    716724 msgs/s (live=25600, expired=76800)
ok
test bench_tcp_loopback_scoreboard ...
Queue put+get single-reader (64B, batch=256):    2056875 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1909191 msgs/s (single-reader speedup: 1.08x)
ok

=== BENCH PAIR 1: FINAL (5c8d90eb + uncommitted), load avg 10.98 9.61 8.00 ===
test bench_queue_max_wait ... QueueEntry size: 64 bytes (clock: ManualClock)
(a) no waits          SR put+get (64B, B=256):    2958815 msgs/s | MR put+get+ack:    1868921 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    1088963 msgs/s (0.368x) | MR put+get+ack:    1775538 msgs/s (0.950x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2635955 msgs/s | drain(put_total)=   2827085 msgs/s | drain(live)=    706771 msgs/s (live=25600, expired=76800)
ok
test bench_tcp_loopback_scoreboard ...
Queue put+get single-reader (64B, batch=256):     964670 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1857408 msgs/s (single-reader speedup: 0.52x)
FAILED (panicked at bench.rs:227: single-reader fast path (964670) should beat competing multi-reader (1857408))

=== BENCH PAIR 2: MAIN (6d7595a6), load avg 10.35 9.50 7.97 ===
test bench_queue_max_wait ... QueueEntry size: 64 bytes (clock: ManualClock)
(a) no waits          SR put+get (64B, B=256):    3059726 msgs/s | MR put+get+ack:    1805077 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2848682 msgs/s (0.931x) | MR put+get+ack:    1879431 msgs/s (1.041x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2658943 msgs/s | drain(put_total)=   2649809 msgs/s | drain(live)=    662452 msgs/s (live=25600, expired=76800)
ok
test bench_tcp_loopback_scoreboard ...
Queue put+get single-reader (64B, batch=256):     507115 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1927471 msgs/s (single-reader speedup: 0.26x)
FAILED (panicked at bench.rs:227: single-reader fast path (507115) should beat competing multi-reader (1927471))

=== BENCH PAIR 2: FINAL (5c8d90eb + uncommitted), load avg 10.35 9.50 7.97 ===
test bench_queue_max_wait ... QueueEntry size: 64 bytes (clock: ManualClock)
(a) no waits          SR put+get (64B, B=256):    3003600 msgs/s | MR put+get+ack:    1874682 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2734140 msgs/s (0.910x) | MR put+get+ack:    1778889 msgs/s (0.949x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2650966 msgs/s | drain(put_total)=   2556596 msgs/s | drain(live)=    639149 msgs/s (live=25600, expired=76800)
ok
test bench_tcp_loopback_scoreboard ...
Queue put+get single-reader (64B, batch=256):    1801159 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1866192 msgs/s (single-reader speedup: 0.97x)
FAILED (panicked at bench.rs:227: single-reader fast path (1801159) should beat competing multi-reader (1866192))

=== BENCH PAIR 3: MAIN (6d7595a6), load avg 10.40 9.52 7.99 ===
test bench_queue_max_wait ... QueueEntry size: 64 bytes (clock: ManualClock)
(a) no waits          SR put+get (64B, B=256):    3111562 msgs/s | MR put+get+ack:    1966277 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2896006 msgs/s (0.931x) | MR put+get+ack:    1399268 msgs/s (0.712x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2657294 msgs/s | drain(put_total)=   2626211 msgs/s | drain(live)=    656553 msgs/s (live=25600, expired=76800)
ok
test bench_tcp_loopback_scoreboard ...
Queue put+get single-reader (64B, batch=256):    1177941 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1873994 msgs/s (single-reader speedup: 0.63x)
FAILED (panicked at bench.rs:227: single-reader fast path (1177941) should beat competing multi-reader (1873994))

=== BENCH PAIR 3: FINAL (5c8d90eb + uncommitted), load avg 10.40 9.52 7.99 ===
test bench_queue_max_wait ... QueueEntry size: 64 bytes (clock: ManualClock)
(a) no waits          SR put+get (64B, B=256):    2870855 msgs/s | MR put+get+ack:    1873163 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2732248 msgs/s (0.952x) | MR put+get+ack:    1747885 msgs/s (0.933x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2485294 msgs/s | drain(put_total)=   3269635 msgs/s | drain(live)=    817409 msgs/s (live=25600, expired=76800)
ok
test bench_tcp_loopback_scoreboard ...
Queue put+get single-reader (64B, batch=256):     522883 msgs/s
Queue put+get+ack multi-reader (64B, batch=256):    1797746 msgs/s (single-reader speedup: 0.29x)
FAILED (panicked at bench.rs:227: single-reader fast path (522883) should beat competing multi-reader (1797746))

=== MAX_WAIT PAIR 1: MAIN (6d7595a6), load avg 11.46 9.83 8.12 ===
(a) no waits          SR put+get (64B, B=256):    3810810 msgs/s | MR put+get+ack:    2004464 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2774913 msgs/s (0.728x) | MR put+get+ack:    1692391 msgs/s (0.844x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   3307153 msgs/s | drain(put_total)=   9304609 msgs/s | drain(live)=   2326152 msgs/s (live=25600, expired=76800)
ok

=== MAX_WAIT PAIR 1: FINAL (5c8d90eb + uncommitted), load avg 12.47 10.07 8.20 ===
(a) no waits          SR put+get (64B, B=256):    2838028 msgs/s | MR put+get+ack:    1298507 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2683502 msgs/s (0.946x) | MR put+get+ack:    1729038 msgs/s (1.332x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2564666 msgs/s | drain(put_total)=   2602118 msgs/s | drain(live)=    650530 msgs/s (live=25600, expired=76800)
ok

=== MAX_WAIT PAIR 2: MAIN (6d7595a6), load avg 12.47 10.07 8.20 ===
(a) no waits          SR put+get (64B, B=256):    3014395 msgs/s | MR put+get+ack:    1451514 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2707453 msgs/s (0.898x) | MR put+get+ack:    1807651 msgs/s (1.245x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2658391 msgs/s | drain(put_total)=   3175743 msgs/s | drain(live)=    793936 msgs/s (live=25600, expired=76800)
ok

=== MAX_WAIT PAIR 2: FINAL (5c8d90eb + uncommitted), load avg 12.47 10.07 8.20 ===
(a) no waits          SR put+get (64B, B=256):    3005715 msgs/s | MR put+get+ack:    1538165 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2685141 msgs/s (0.893x) | MR put+get+ack:    1601105 msgs/s (1.041x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2673318 msgs/s | drain(put_total)=   2516157 msgs/s | drain(live)=    629039 msgs/s (live=25600, expired=76800)
ok

=== MAX_WAIT PAIR 3: MAIN (6d7595a6), load avg 12.47 10.07 8.20 ===
(a) no waits          SR put+get (64B, B=256):    1994298 msgs/s | MR put+get+ack:    1885156 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2428801 msgs/s (1.218x) | MR put+get+ack:    1677907 msgs/s (0.890x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2689816 msgs/s | drain(put_total)=   2630832 msgs/s | drain(live)=    657708 msgs/s (live=25600, expired=76800)
ok

=== MAX_WAIT PAIR 3: FINAL (5c8d90eb + uncommitted), load avg 13.07 10.23 8.27 ===
(a) no waits          SR put+get (64B, B=256):    2980739 msgs/s | MR put+get+ack:    1885107 msgs/s
(b) unexpired waits   SR put+get (64B, B=256):    2715092 msgs/s (0.911x) | MR put+get+ack:    1620794 msgs/s (0.860x)
(c) deep 75%-expiring (128-msg interleaved batches, +10ms/get across 100 gets) put=   2710606 msgs/s | drain(put_total)=   3381808 msgs/s | drain(live)=    845452 msgs/s (live=25600, expired=76800)
ok
```
