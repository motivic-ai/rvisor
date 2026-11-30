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
