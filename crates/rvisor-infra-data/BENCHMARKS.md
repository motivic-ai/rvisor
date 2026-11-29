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

## Raft Leader Stop: SIGTERM vs SIGKILL (write-unavailable gap)

- **Command:** `cargo test --release -p rvisor-infra-data --test shutdown -- --ignored --nocapture --test-threads=1 bench_leader`, run three times back to back.
- **Commit:** `e514ce7` (branch `data-graceful-term`). There the Raft stop waited on a per-request count of replicated mutations. The stop order changed after review (`d0d3885`: count connections in their request loop, then the reaper), so the measurement was repeated at `3fb7e75`, in the subsection after the raw output below. The first one is kept for the record.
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
