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
- **Decision:** not settled. The 4 KiB msgs/s spreads overlap on this shared host, and the row the question is about is the 4 KiB one, so the WAL stays on slice-by-16 for now. The command is to be re-run on a quiet machine, and that run decides. The 1 KiB row is the one consistent result here. The one-batch checksum (1507.5-1830.6 us of slice-by-16 against 150.2-175.5 us at 4 KiB) is the right size to explain the 4 KiB p50 and CPU gaps.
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
