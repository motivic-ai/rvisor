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

The harness for the rented-machine run in [`MULTIHOST.md`](MULTIHOST.md), run here with all three nodes on one host over loopback. It is the WSL2 baseline for that run, not a multi-host number. Nothing is decided from it.

- **Commit:** `8edcafa` (branch `data-raft-multihost`, `data-raft-reads` merged in). Later commits change only docs, or merge `main`.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`. `nats-server` v2.10.7 (Ubuntu package `2.10.7-1ubuntu0.3`).
- **Machine:** x86-64 AMD Ryzen 9 9950X3D (16C/32T), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. `fdatasync` lands on a WSL2 VHDX, not real NVMe. The host was shared with other agents' builds and tests (load average 10.6 at the start, 20.2 at the end, on 32 threads).
- **Command** (one invocation, 3 trials, 5 min 51 s wall time, exit 0):
  ```sh
  cargo test --release -p rvisor-infra-data --test multihost -- --ignored --exact --nocapture multihost_local
  ```
- **What it measures:**
  - Three node agents (the test binary re-run as `multihost_node`) each start a fresh `rvisor-infra-data --node-id N --durability fdatasync` per rvisor cell, or a fresh `nats-server` per NATS cell (`sync_interval: always`, clustered, one file stream with `num_replicas: 3`). The two systems never run at once, and their order alternates per trial.
  - Every client owns one object (rvisor) or one subject of the one stream (NATS), so each side is a single Raft group. Every client talks to the leader, except in `DictGetReplica`, where client `t` uses member `t mod 3`.
  - A call is one durable request: `CounterAdd 1`, a `RingAppend` of `batch` items (NATS: `batch` publishes in flight, then their acks), or a get of one 64 B value. Each cell has a 200 ms warm-up and 2 s measured.
  - `DictGet` is the linearizable read (one `ReadIndex` round). `DictGetStale` sets `FLAG_STALE_OK` on the leader, and NATS `STREAM.MSG.GET` (answered by the stream leader from its own store) sits in that row. `DictGetReplica` is `FLAG_STALE_OK` on whichever member the client is on, against NATS `DIRECT.GET` (`allow_direct: true`, answered by a replica).
  - `redirects` counts `NotLeader` replies. `unknown` counts timeouts and dropped connections after a request was sent; those requests may have applied and are never resent.
- **Failover:**
  - 4 writers alternate a durable `CounterAdd` on one counter with a durable `RingAppend` of a unique payload on one ring. After 1 s a `ReadIndex` read confirms the leader, and that node's agent SIGKILLs its `rvisor-infra-data`.
  - `failover_ms` runs from the kill being reaped to the first acknowledged write sent after it. A trial fails if no writer saw a redirect or an unknown outcome (`disrupted=false`), which would mean the killed node was not leading.
  - The audit reads both objects back. **The ring's per-sequence check is the authoritative loss and duplicate check.** Every acknowledged payload must sit at its acknowledged sequence number, and no payload may be stored twice or be one that was never sent. The counter check only bounds the value between acknowledged adds and acknowledged plus unresolved adds. It can hide a lost add behind an outcome-unknown add that did apply.

### Result (min-max over 3 trials)

| op | size B | batch | clients | system | calls/s | msgs/s | p50 us | p99 us | redirects | unknown | errors |
|---|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|
| CounterAdd | 8 | 1 | 1 | rvisor | 231-484 | 231-484 | 2018-3980 | 2717-11417 | 0 | 0 | 0 |
| CounterAdd | 8 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - |
| CounterAdd | 8 | 1 | 16 | rvisor | 3199-4236 | 3199-4236 | 3769-4466 | 4565-15156 | 0 | 0 | 0 |
| CounterAdd | 8 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - |
| RingAppend | 64 | 1 | 1 | rvisor | 271-519 | 271-519 | 1800-3251 | 3112-9707 | 0 | 0 | 0 |
| RingAppend | 64 | 1 | 1 | nats-js-r3 | 244-416 | 244-416 | 2161-3309 | 6220-10783 | 0 | 0 | 0 |
| RingAppend | 64 | 1 | 16 | rvisor | 1797-2794 | 1797-2794 | 5347-7876 | 12491-21118 | 0 | 0 | 0 |
| RingAppend | 64 | 1 | 16 | nats-js-r3 | 324-388 | 324-388 | 39169-49146 | 75899-110390 | 0 | 0 | 0 |
| RingAppend | 64 | 64 | 1 | rvisor | 184-289 | 11807-18508 | 2302-3505 | 7603-112876 | 0 | 0 | 0 |
| RingAppend | 64 | 64 | 1 | nats-js-r3 | 6-8 | 400-506 | 124529-156929 | 234834-254471 | 0 | 0 | 0 |
| RingAppend | 64 | 64 | 16 | rvisor | 1498-2656 | 95888-169987 | 5359-8489 | 10019-54849 | 0 | 0 | 0 |
| RingAppend | 64 | 64 | 16 | nats-js-r3 | 3-8 | 201-491 | 2198745-7415161 | 2586614-7814615 | 0 | 0 | 0 |
| RingAppend | 1024 | 1 | 1 | rvisor | 232-358 | 232-358 | 2609-3626 | 4967-12539 | 0 | 0 | 0 |
| RingAppend | 1024 | 1 | 1 | nats-js-r3 | 235-345 | 235-345 | 2820-3750 | 4760-9914 | 0 | 0 | 0 |
| RingAppend | 1024 | 1 | 16 | rvisor | 1143-2492 | 1143-2492 | 5556-9264 | 11058-38311 | 0 | 16 | 0 |
| RingAppend | 1024 | 1 | 16 | nats-js-r3 | 39-368 | 39-368 | 41440-185675 | 75494-2330473 | 0 | 0 | 0 |
| RingAppend | 1024 | 64 | 1 | rvisor | 161-295 | 10278-18904 | 2765-5618 | 10034-18350 | 0 | 0 | 0 |
| RingAppend | 1024 | 64 | 1 | nats-js-r3 | 4-7 | 242-436 | 146439-267512 | 165841-332006 | 0 | 0 | 0 |
| RingAppend | 1024 | 64 | 16 | rvisor | 1387-1945 | 88761-124478 | 7911-11177 | 12504-18570 | 0 | 0 | 0 |
| RingAppend | 1024 | 64 | 16 | nats-js-r3 | 5-7 | 328-478 | 2437985-3276038 | 2692381-3939735 | 0 | 0 | 0 |
| DictGet | 64 | 1 | 1 | rvisor | 2242-3810 | 2242-3810 | 200-443 | 525-1188 | 0 | 0 | 0 |
| DictGet | 64 | 1 | 1 | nats-js-r3 | - | - | - | - | - | - | - |
| DictGet | 64 | 1 | 16 | rvisor | 25517-28425 | 25517-28425 | 556-619 | 692-1267 | 0 | 0 | 0 |
| DictGet | 64 | 1 | 16 | nats-js-r3 | - | - | - | - | - | - | - |
| DictGetStale | 64 | 1 | 1 | rvisor | 9882-32570 | 9882-32570 | 19-99 | 136-153 | 0 | 0 | 0 |
| DictGetStale | 64 | 1 | 1 | nats-js-r3 | 4094-4751 | 4094-4751 | 204-236 | 318-375 | 0 | 0 | 0 |
| DictGetStale | 64 | 1 | 16 | rvisor | 170241-365259 | 170241-365259 | 21-111 | 172-198 | 0 | 0 | 0 |
| DictGetStale | 64 | 1 | 16 | nats-js-r3 | 17714-18805 | 17714-18805 | 783-816 | 2237-2489 | 0 | 0 | 0 |
| DictGetReplica | 64 | 1 | 1 | rvisor | 3911-11676 | 3911-11676 | 90-254 | 153-363 | 0 | 0 | 0 |
| DictGetReplica | 64 | 1 | 1 | nats-js-r3 | 2535-2592 | 2535-2592 | 385-394 | 529-596 | 0 | 0 | 0 |
| DictGetReplica | 64 | 1 | 16 | rvisor | 63176-78081 | 63176-78081 | 111-114 | 1208-1278 | 0 | 0 | 0 |
| DictGetReplica | 64 | 1 | 16 | nats-js-r3 | 36589-40911 | 36589-40911 | 339-365 | 1174-1773 | 0 | 0 | 0 |
- CounterAdd on NATS: no NATS atomic add is driven: on 2.10 a KV counter is a read plus a revision-checked write, retried under contention (stream counters arrived in 2.12 and are not driven here).
- DictGet on NATS: NATS has no linearizable read: MSG.GET is answered by the stream leader from its own store without a quorum round (DictGetStale), DIRECT.GET by any replica (DictGetReplica).

| failover trial | killed | new leader | failover ms | acked writes | unknown | losses | duplicates |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 2 | 176.86 | 650 | 4 | 0 | 0 |
| 2 | 1 | 2 | 259.57 | 622 | 4 | 0 | 0 |
| 3 | 1 | 2 | 178.94 | 562 | 4 | 0 | 0 |

### Observed, not settled

- **Durable writes at 16 clients:** rvisor is ahead of NATS by more than the spread in every `RingAppend` cell.
  - Unbatched 64 B: 1797-2794 vs 324-388 msgs/s.
  - Unbatched 1 KiB: 1143-2492 vs 39-368.
  - Batched 64 B: 95888-169987 vs 201-491.
  - Batched 1 KiB: 88761-124478 vs 328-478.
  - At 1 client, unbatched, the spreads overlap (64 B 271-519 vs 244-416, 1 KiB 232-358 vs 235-345).
- **NATS does not group-commit here.** Its msgs/s stays within 39-506 whether 1 or 1024 publishes are in flight. At 1 client a batch of 64 x 64 B takes p50 125-157 ms, against 2.2-3.3 ms for one publish. That fits one fsync per message under `sync_interval: always` on this VHDX. It was not profiled, and real NVMe may move it. NATS's default (a flush every 2 minutes) is not durable per ack, so it is not measured.
- **Leader reads:** `DictGetStale` beats NATS `MSG.GET` outside the spread (1 client 9882-32570 vs 4094-4751 ops/s, 16 clients 170241-365259 vs 17714-18805). The linearizable `DictGet` at 16 clients (25517-28425) is also above NATS's leader read, but they promise different things.
- **Replica reads:** `DictGetReplica` beats NATS `DIRECT.GET` outside the spread (1 client 3911-11676 vs 2535-2592, 16 clients 63176-78081 vs 36589-40911). With 16 clients, rvisor's replica read is below its leader-local read (63176-78081 vs 170241-365259). The cause was not investigated.
- **Unknown outcomes:** no cell had a redirect in this run. In trial 3, rvisor `RingAppend` 1 KiB x 1 at 16 clients had 16 unknown outcomes (timeouts, one per client) during what looks like a host stall. The NATS cell of trial 2 next to it fell to 39 msgs/s with p99 2.3 s. In the earlier run, two cells changed leader (the issue 301 `fdatasync` step-downs).
- **Failover:** 177-260 ms to the next acknowledged write. In 3 trials no acknowledged write was lost and none was applied twice. Every trial killed the confirmed leader and left exactly 4 outcomes unknown, one in flight per writer.
- **Spread:** this run had a higher host load than the earlier one (load average 10.6-20.2 vs 9.0-17.9), and many rvisor write cells sit below it (for example `RingAppend` 64 B x 64 at 16 clients: 95888-169987 here vs 136871-254259 there). Spreads are wide wherever the shared host interfered. Gaps smaller than that are not results.

### Raw output (`8edcafa`)

```text
=== rvisor-infra-data Raft vs NATS JetStream R3, 3 nodes ===
trials=3 warmup_ms=200 run_ms=2000 durability=fdatasync nats-server=v2.10.7 nats_sync_interval=always
[node=1] RTT pings=1000 p50_us=122.1 p99_us=214.5 max_us=271.1
[node=2] RTT pings=1000 p50_us=110.0 p99_us=209.7 max_us=286.5
[node=3] RTT pings=1000 p50_us=107.4 p99_us=212.8 max_us=266.6
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=1 calls/s=484 msgs/s=484 p50_us=2018 p99_us=2717 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=16 calls/s=4236 msgs/s=4236 p50_us=3769 p99_us=4565 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=1 calls/s=519 msgs/s=519 p50_us=1800 p99_us=3112 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 calls/s=416 msgs/s=416 p50_us=2161 p99_us=6526 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=16 calls/s=1797 msgs/s=1797 p50_us=7876 p99_us=19986 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 calls/s=324 msgs/s=324 p50_us=49146 p99_us=94364 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=1 calls/s=184 msgs/s=11807 p50_us=2302 p99_us=112876 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 calls/s=8 msgs/s=506 p50_us=124529 p99_us=238398 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=16 calls/s=2656 msgs/s=169987 p50_us=5359 p99_us=13657 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 calls/s=4 msgs/s=277 p50_us=3553920 p99_us=4757643 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=1 calls/s=257 msgs/s=257 p50_us=3576 p99_us=9257 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 calls/s=235 msgs/s=235 p50_us=3750 p99_us=9833 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=16 calls/s=2492 msgs/s=2492 p50_us=6138 p99_us=11058 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 calls/s=343 msgs/s=343 p50_us=45713 p99_us=82331 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=1 calls/s=295 msgs/s=18904 p50_us=2765 p99_us=14516 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 calls/s=7 msgs/s=436 p50_us=146439 p99_us=165841 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=16 calls/s=1945 msgs/s=124478 p50_us=7911 p99_us=12504 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 calls/s=6 msgs/s=414 p50_us=3050521 p99_us=3092526 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=1 calls/s=2242 msgs/s=2242 p50_us=443 p99_us=568 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=16 calls/s=25517 msgs/s=25517 p50_us=619 p99_us=824 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=1 calls/s=9882 msgs/s=9882 p50_us=99 p99_us=153 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 calls/s=4751 msgs/s=4751 p50_us=204 p99_us=320 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=16 calls/s=170241 msgs/s=170241 p50_us=111 p99_us=198 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 calls/s=18385 msgs/s=18385 p50_us=790 p99_us=2318 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 calls/s=11676 msgs/s=11676 p50_us=90 p99_us=160 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 calls/s=2535 msgs/s=2535 p50_us=394 p99_us=549 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 calls/s=63176 msgs/s=63176 p50_us=114 p99_us=1238 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 calls/s=36589 msgs/s=36589 p50_us=365 p99_us=1773 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=1 calls/s=241 msgs/s=241 p50_us=3637 p99_us=11417 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=16 calls/s=4018 msgs/s=4018 p50_us=3929 p99_us=7725 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 calls/s=334 msgs/s=334 p50_us=2702 p99_us=6220 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=1 calls/s=347 msgs/s=347 p50_us=2603 p99_us=5951 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 calls/s=326 msgs/s=326 p50_us=47985 p99_us=110390 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=16 calls/s=1986 msgs/s=1986 p50_us=7180 p99_us=21118 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 calls/s=6 msgs/s=414 p50_us=152831 p99_us=254471 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=1 calls/s=257 msgs/s=16479 p50_us=3505 p99_us=8656 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 calls/s=3 msgs/s=201 p50_us=7415161 p99_us=7814615 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=16 calls/s=2573 msgs/s=164671 p50_us=6051 p99_us=10019 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 calls/s=245 msgs/s=245 p50_us=3680 p99_us=9914 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=1 calls/s=232 msgs/s=232 p50_us=3626 p99_us=12539 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 calls/s=39 msgs/s=39 p50_us=185675 p99_us=2330473 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=16 calls/s=1627 msgs/s=1627 p50_us=9264 p99_us=21215 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 calls/s=4 msgs/s=242 p50_us=267512 p99_us=332006 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=1 calls/s=161 msgs/s=10278 p50_us=5618 p99_us=18350 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 calls/s=7 msgs/s=478 p50_us=2437985 p99_us=2692381 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=16 calls/s=1387 msgs/s=88761 p50_us=11177 p99_us=18570 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=1 calls/s=2459 msgs/s=2459 p50_us=397 p99_us=525 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=16 calls/s=28425 msgs/s=28425 p50_us=556 p99_us=692 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 calls/s=4643 msgs/s=4643 p50_us=209 p99_us=318 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=1 calls/s=10977 msgs/s=10977 p50_us=87 p99_us=142 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 calls/s=17714 msgs/s=17714 p50_us=816 p99_us=2489 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=16 calls/s=365259 msgs/s=365259 p50_us=21 p99_us=172 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 calls/s=2592 msgs/s=2592 p50_us=385 p99_us=529 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 calls/s=3911 msgs/s=3911 p50_us=254 p99_us=363 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 calls/s=40911 msgs/s=40911 p50_us=339 p99_us=1174 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 calls/s=65750 msgs/s=65750 p50_us=111 p99_us=1208 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=1 calls/s=231 msgs/s=231 p50_us=3980 p99_us=9402 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=16 calls/s=3199 msgs/s=3199 p50_us=4466 p99_us=15156 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=1 calls/s=271 msgs/s=271 p50_us=3251 p99_us=9707 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 calls/s=244 msgs/s=244 p50_us=3309 p99_us=10783 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=16 calls/s=2794 msgs/s=2794 p50_us=5347 p99_us=12491 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 calls/s=388 msgs/s=388 p50_us=39169 p99_us=75899 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=1 calls/s=289 msgs/s=18508 p50_us=2793 p99_us=7603 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 calls/s=6 msgs/s=400 p50_us=156929 p99_us=234834 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=16 calls/s=1498 msgs/s=95888 p50_us=8489 p99_us=54849 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 calls/s=8 msgs/s=491 p50_us=2198745 p99_us=2586614 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=1 calls/s=358 msgs/s=358 p50_us=2609 p99_us=4967 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 calls/s=345 msgs/s=345 p50_us=2820 p99_us=4760 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=16 calls/s=1143 msgs/s=1143 p50_us=5556 p99_us=38311 redirects=0 unknown=16 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 calls/s=368 msgs/s=368 p50_us=41440 p99_us=75494 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=1 calls/s=238 msgs/s=15257 p50_us=3855 p99_us=10034 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 calls/s=6 msgs/s=385 p50_us=167341 p99_us=193151 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=16 calls/s=1723 msgs/s=110253 p50_us=8772 p99_us=15077 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 calls/s=5 msgs/s=328 p50_us=3276038 p99_us=3939735 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=1 calls/s=3810 msgs/s=3810 p50_us=200 p99_us=1188 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=16 calls/s=26142 msgs/s=26142 p50_us=603 p99_us=1267 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=1 calls/s=32570 msgs/s=32570 p50_us=19 p99_us=136 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 calls/s=4094 msgs/s=4094 p50_us=236 p99_us=375 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=16 calls/s=250437 msgs/s=250437 p50_us=38 p99_us=185 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 calls/s=18805 msgs/s=18805 p50_us=783 p99_us=2237 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGetReplica size=64 batch=1 clients=1 calls/s=10752 msgs/s=10752 p50_us=90 p99_us=153 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=1 calls/s=2585 msgs/s=2585 p50_us=386 p99_us=596 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGetReplica size=64 batch=1 clients=16 calls/s=78081 msgs/s=78081 p50_us=112 p99_us=1278 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=DictGetReplica size=64 batch=1 clients=16 calls/s=39695 msgs/s=39695 p50_us=352 p99_us=1360 redirects=0 unknown=0 errors=0
[trial=1] FAILOVER writers=4 killed=1 new_leader=2 failover_ms=176.86 max_ack_gap_ms=174.95 acked=650 unknown=4 redirects=32 errors=0 counter=325 ring_items=327 losses=0 duplicates=0 disrupted=true
[trial=2] FAILOVER writers=4 killed=1 new_leader=2 failover_ms=259.57 max_ack_gap_ms=256.67 acked=622 unknown=4 redirects=44 errors=0 counter=311 ring_items=313 losses=0 duplicates=0 disrupted=true
[trial=3] FAILOVER writers=4 killed=1 new_leader=2 failover_ms=178.94 max_ack_gap_ms=175.25 acked=562 unknown=4 redirects=32 errors=0 counter=282 ring_items=282 losses=0 duplicates=0 disrupted=true
```

### Raw output, earlier run (`5ca00c1`)

Before `DictGetReplica`, the leader probe and `allow_direct` existed. Load average 9.0-17.9. Its cells agree with the run above where both have them.

```text
=== rvisor-infra-data Raft vs NATS JetStream R3, 3 nodes ===
trials=3 warmup_ms=200 run_ms=2000 durability=fdatasync nats-server=v2.10.7 nats_sync_interval=always
[node=1] RTT pings=1000 p50_us=98.6 p99_us=194.6 max_us=236.4
[node=2] RTT pings=1000 p50_us=95.5 p99_us=190.7 max_us=268.4
[node=3] RTT pings=1000 p50_us=97.9 p99_us=195.7 max_us=238.4
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=1 calls/s=354 msgs/s=354 p50_us=2495 p99_us=7731 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=CounterAdd size=8 batch=1 clients=16 calls/s=3004 msgs/s=3004 p50_us=4896 p99_us=12846 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=1 calls/s=474 msgs/s=474 p50_us=1963 p99_us=4320 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 calls/s=366 msgs/s=366 p50_us=2305 p99_us=8639 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=1 clients=16 calls/s=2534 msgs/s=2534 p50_us=5188 p99_us=17732 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 calls/s=448 msgs/s=448 p50_us=33627 p99_us=92807 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=1 calls/s=417 msgs/s=26708 p50_us=2005 p99_us=6318 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 calls/s=8 msgs/s=490 p50_us=125323 p99_us=253112 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=64 batch=64 clients=16 calls/s=2471 msgs/s=158132 p50_us=4440 p99_us=14835 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 calls/s=6 msgs/s=412 p50_us=2630986 p99_us=3140850 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=1 calls/s=486 msgs/s=486 p50_us=1951 p99_us=4473 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 calls/s=453 msgs/s=453 p50_us=1966 p99_us=8083 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=1 clients=16 calls/s=3481 msgs/s=3481 p50_us=4277 p99_us=8422 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 calls/s=412 msgs/s=412 p50_us=35731 p99_us=85068 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=1 calls/s=231 msgs/s=14775 p50_us=3250 p99_us=7653 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 calls/s=4 msgs/s=227 p50_us=299441 p99_us=570938 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=RingAppend size=1024 batch=64 clients=16 calls/s=928 msgs/s=59400 p50_us=11476 p99_us=19673 redirects=224 unknown=21 errors=0
trial=1 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 calls/s=8 msgs/s=496 p50_us=2179014 p99_us=2590708 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=1 calls/s=2448 msgs/s=2448 p50_us=397 p99_us=517 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGet size=64 batch=1 clients=16 calls/s=27902 msgs/s=27902 p50_us=567 p99_us=688 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=1 calls/s=11212 msgs/s=11212 p50_us=86 p99_us=140 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 calls/s=4461 msgs/s=4461 p50_us=217 p99_us=343 redirects=0 unknown=0 errors=0
trial=1 system=rvisor op=DictGetStale size=64 batch=1 clients=16 calls/s=226389 msgs/s=226389 p50_us=58 p99_us=175 redirects=0 unknown=0 errors=0
trial=1 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 calls/s=17301 msgs/s=17301 p50_us=771 p99_us=4257 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=1 calls/s=469 msgs/s=469 p50_us=2011 p99_us=4951 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=CounterAdd size=8 batch=1 clients=16 calls/s=1587 msgs/s=1587 p50_us=4353 p99_us=18738 redirects=458 unknown=27 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 calls/s=343 msgs/s=343 p50_us=2317 p99_us=8774 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=1 calls/s=385 msgs/s=385 p50_us=2069 p99_us=8417 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 calls/s=237 msgs/s=237 p50_us=66199 p99_us=130291 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=1 clients=16 calls/s=3130 msgs/s=3130 p50_us=4608 p99_us=11847 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 calls/s=7 msgs/s=462 p50_us=125894 p99_us=337050 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=1 calls/s=417 msgs/s=26679 p50_us=2071 p99_us=6471 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 calls/s=6 msgs/s=396 p50_us=2665453 p99_us=3001782 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=64 batch=64 clients=16 calls/s=2139 msgs/s=136871 p50_us=6070 p99_us=20723 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 calls/s=317 msgs/s=317 p50_us=2480 p99_us=11033 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=1 calls/s=468 msgs/s=468 p50_us=1787 p99_us=7144 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 calls/s=486 msgs/s=486 p50_us=30730 p99_us=101964 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=1 clients=16 calls/s=3211 msgs/s=3211 p50_us=4212 p99_us=12536 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 calls/s=3 msgs/s=200 p50_us=339505 p99_us=456340 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=1 calls/s=80 msgs/s=5093 p50_us=9717 p99_us=48790 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 calls/s=7 msgs/s=474 p50_us=2039001 p99_us=3152807 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=RingAppend size=1024 batch=64 clients=16 calls/s=1799 msgs/s=115150 p50_us=7411 p99_us=19308 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=1 calls/s=3039 msgs/s=3039 p50_us=368 p99_us=724 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGet size=64 batch=1 clients=16 calls/s=26852 msgs/s=26852 p50_us=562 p99_us=2128 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 calls/s=5290 msgs/s=5290 p50_us=151 p99_us=787 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=1 calls/s=42866 msgs/s=42866 p50_us=20 p99_us=109 redirects=0 unknown=0 errors=0
trial=2 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 calls/s=19547 msgs/s=19547 p50_us=742 p99_us=2193 redirects=0 unknown=0 errors=0
trial=2 system=rvisor op=DictGetStale size=64 batch=1 clients=16 calls/s=161841 msgs/s=161841 p50_us=112 p99_us=180 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=1 calls/s=497 msgs/s=497 p50_us=1892 p99_us=4600 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=CounterAdd size=8 batch=1 clients=16 calls/s=3010 msgs/s=3010 p50_us=4767 p99_us=13219 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=1 calls/s=424 msgs/s=424 p50_us=2087 p99_us=8027 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=1 calls/s=494 msgs/s=494 p50_us=1866 p99_us=6080 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=1 clients=16 calls/s=4189 msgs/s=4189 p50_us=3764 p99_us=4532 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=1 clients=16 calls/s=532 msgs/s=532 p50_us=28568 p99_us=49965 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=1 calls/s=524 msgs/s=33523 p50_us=1793 p99_us=2902 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=1 calls/s=8 msgs/s=543 p50_us=125507 p99_us=137708 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=64 batch=64 clients=16 calls/s=3973 msgs/s=254259 p50_us=3957 p99_us=5450 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=64 batch=64 clients=16 calls/s=9 msgs/s=586 p50_us=1762386 p99_us=1869013 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=1 calls/s=557 msgs/s=557 p50_us=1768 p99_us=2222 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=1 calls/s=476 msgs/s=476 p50_us=2030 p99_us=3552 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=1 clients=16 calls/s=3941 msgs/s=3941 p50_us=3989 p99_us=5807 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=1 clients=16 calls/s=498 msgs/s=498 p50_us=30358 p99_us=78935 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=1 calls/s=400 msgs/s=25609 p50_us=2507 p99_us=4263 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=1 calls/s=7 msgs/s=456 p50_us=143995 p99_us=162934 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=RingAppend size=1024 batch=64 clients=16 calls/s=1666 msgs/s=106612 p50_us=8663 p99_us=21332 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=RingAppend size=1024 batch=64 clients=16 calls/s=5 msgs/s=316 p50_us=3214799 p99_us=3711519 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=1 calls/s=2621 msgs/s=2621 p50_us=372 p99_us=489 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGet size=64 batch=1 clients=16 calls/s=28855 msgs/s=28855 p50_us=550 p99_us=658 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=1 calls/s=12199 msgs/s=12199 p50_us=77 p99_us=142 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=1 calls/s=4478 msgs/s=4478 p50_us=216 p99_us=341 redirects=0 unknown=0 errors=0
trial=3 system=rvisor op=DictGetStale size=64 batch=1 clients=16 calls/s=399553 msgs/s=399553 p50_us=19 p99_us=148 redirects=0 unknown=0 errors=0
trial=3 system=nats-js-r3 op=DictGetStale size=64 batch=1 clients=16 calls/s=17062 msgs/s=17062 p50_us=818 p99_us=2969 redirects=0 unknown=0 errors=0
[trial=1] FAILOVER writers=4 killed=1 new_leader=2 failover_ms=173.98 max_ack_gap_ms=175.33 acked=854 unknown=4 redirects=32 errors=0 counter=427 ring_items=429 losses=0 duplicates=0
[trial=2] FAILOVER writers=4 killed=1 new_leader=3 failover_ms=155.48 max_ack_gap_ms=154.32 acked=940 unknown=4 redirects=32 errors=0 counter=471 ring_items=471 losses=0 duplicates=0
[trial=3] FAILOVER writers=4 killed=2 new_leader=1 failover_ms=243.22 max_ack_gap_ms=236.00 acked=1266 unknown=4 redirects=44 errors=0 counter=634 ring_items=634 losses=0 duplicates=0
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
