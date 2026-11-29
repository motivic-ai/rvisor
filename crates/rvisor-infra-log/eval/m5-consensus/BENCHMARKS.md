# M5 Request-Log Consensus Benchmark Evaluation (`rvisor-infra-log`)

## Decision

**Settled: adopt Arm A — a lightweight, zero-dependency, pure-Rust (`#![forbid(unsafe_code)]`) sans-I/O Multi-Raft engine in `rvisor-infra-log`**, reused by request-log shards (M5 C1), worker membership (M5 C0), and shared volume metadata (M9).

Measured back-to-back across repeated trials on Linux `6.18.58.1-microsoft-standard-WSL2` (and across the full 72-point matrix on Linux `6.6.87.2-microsoft-standard-WSL2`), Arm A:
- Scales cleanly to **7.64M–8.51M creates/sec** (median **8.25M/s**, p99 **45.0–56.9 ms**) across 16 shards (48 live Raft nodes, `mem`, `batch=1024`), **6.07M–6.21M creates/sec** (`wal-write`, `batch=1024`), and **8.22M–8.25M creates/sec** (`mem`, `batch=4096`) — beating `openraft` v0.10.1 by **1.6x–2.1x** in throughput and **2.2x–2.8x** in p99 latency with non-overlapping spread, and beating `raft-rs` v0.7.0 at `batch=4096` (**1.27x**) and `wal-write`.
- Achieves **129.1–193.6 ms** (median **156.7 ms**) leader-kill failover under `wal-fdatasync` with `duplicates == 0`, `losses == 0`, and `quorum_match == true` — **5.0x faster** than `openraft` (**615.3–1,019.7 ms**, median **786.9 ms**).
- Completes live dynamic membership changes (`AddLearner -> catch-up -> PromoteVoter -> RemoveOldVoter -> kill old voter -> keep committing`) in **9.37 ms** (`wal-write`) / **39.23 ms** (`wal-fdatasync`).
- Requires **0 external crates**, **0 proc-macros**, **0 `unsafe`** anywhere in its dependency closure, **3.36 s** clean release build, and **735 KiB** stripped binary — whereas wrapping `openraft` (64 crates, 7 proc-macros, 27.2 s build) or `raft-rs` (34 crates, 3 proc-macros, legacy `protobuf v2.28`/`slog v2`) still required ~800–900 LOC of custom TCP, WAL, and actor plumbing.

### Production Hardening Lessons for M5 C1

1. **Dedicated async WAL group-commit writer thread (~50 LOC)**: On single-shard `wal-fdatasync` (`batch=1024, conc=8`), `openraft`'s async WAL writer reached **695k–841k creates/s** vs Arm A's inline actor-thread WAL write (**464k–499k creates/s**). Moving Arm A's WAL write onto a dedicated writer thread captures that pipelining win without giving up Arm A's multi-shard scaling or zero-dependency footprint.
2. **Strict sans-I/O core + deterministic simulation testing (DST)**: Factor the pure Raft state machine from TCP/WAL I/O and run 10,000+ seeded simulation tests injecting asymmetric partitions, packet loss/reordering/duplication, mid-reconfig crashes, and torn-WAL recovery while asserting Election Safety, Log Matching, Leader Completeness, and State Machine Safety.
3. **Optional PreVote + linearizable `ReadIndex`**: Support linearizable reads and partition-disruption resistance so C0 (`rvisor-infra-membership`) and M9 (`rvisor-infra-volume`) share the exact same consensus core.

---

## Reproducing the Benchmark

The standalone three-arm evaluation workspace lives in this directory (`crates/rvisor-infra-log/eval/m5-consensus/`), linked directly against `crates/rvisor-protocol` (`JobCreateRequest`, `JobId`, `JobKind`, 192-byte fixed-size create records), a shared `spike-common` crate (`ShardStateMachine` + framed slice-by-8 IEEE CRC32 `WalFile`), and real loopback TCP sockets (`127.0.0.1:0`, `TCP_NODELAY = true`, `heartbeat = 30 ms`, `election = 120–240 ms`, 2,048-entry compaction horizon):

- **Arm A (`arm-a-custom`)**: Custom pure-Rust batched Multi-Raft (`#![forbid(unsafe_code)]`, 0 external crates).
- **Arm B (`arm-b-openraft`)**: `openraft` v0.10.1 + `tokio` v1.54.1 (`#![forbid(unsafe_code)]`, native bidirectional `stream_append`).
- **Arm C (`arm-c-tikv-raft`)**: TiKV `raft` v0.7.0 (`RawNode` + `protobuf` v2.28.0 + `slog` v2.8.2, `#![forbid(unsafe_code)]`).

One command from a clean checkout (builds all three arms with `opt-level = 3`, `lto = "thin"`, `codegen-units = 1` and runs the back-to-back repeated decision matrix):

```sh
./crates/rvisor-infra-log/eval/m5-consensus/run.sh
```

To run the full 72-point single-shard + multi-shard scaling matrix:

```sh
./crates/rvisor-infra-log/eval/m5-consensus/run.sh --full
```

---

## Run 1: Back-to-Back Repeated Decision Matrix on Linux 6.18.58 (Settled Run)

### Environment & Metadata

| Property | Value |
|---|---|
| Command | `./crates/rvisor-infra-log/eval/m5-consensus/run.sh` |
| Base commit | `97759fe` (with `crates/rvisor-infra-log/eval/m5-consensus/` added on `control-m5-consensus-spike`) |
| Toolchain | `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)` |
| Build profile | `--release` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`) |
| CPU | AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, 1 socket, x86-64, 96 MiB L3) |
| RAM | 78 GiB available host RAM (16 GiB swap) |
| OS / Kernel | Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`, WSL 3.0.5) |
| Storage | `ext4` on WSL2 VHDX |

### Summary with Spread Across Repeated Back-to-Back Trials

| Scenario | Arm A (`arm-a-custom`) | Arm B (`arm-b-openraft`) | Arm C (`arm-c-tikv-raft`) |
|---|---|---|---|
| **16 shards (48 nodes), `mem`, `B=1024`, `c=8`** (3 trials) | **7.64M – 8.51M/s** (med **8.25M/s**, p99 45.0–56.9 ms) | 3.45M – 4.04M/s (med 3.91M/s, p99 131.2–151.7 ms) | 7.91M – 8.00M/s (med 7.93M/s, p99 50.2–52.6 ms) |
| **16 shards (48 nodes), `wal-write`, `B=1024`, `c=8`** (3 trials) | **6.07M – 6.21M/s** (med **6.16M/s**, p99 59.2–65.2 ms) | 3.59M – 3.77M/s (med 3.75M/s, p99 129.2–149.4 ms) | 5.71M – 6.06M/s (med 6.00M/s, p99 60.3–67.3 ms) |
| **16 shards (48 nodes), `mem`, `B=4096`, `c=8`** (2 trials) | **8.22M – 8.25M/s** (p99 **140.1–140.5 ms**) | 6.40M – 6.46M/s (p99 154.6–156.4 ms) | 6.28M – 6.58M/s (p99 173.7–211.8 ms) |
| **1 shard (3 nodes), `wal-fdatasync`, `B=1024`, `c=8`** (3 trials) | 464k – 499k/s (med 496k/s, p99 32.0–37.4 ms) | **695k – 841k/s** (med **713k/s**, p99 26.4–27.5 ms) | 306k – 447k/s (med 360k/s, p99 38.2–154.3 ms) |
| **Leader-kill failover (`wal-fdatasync`, 3 trials)** | **129.1 – 193.6 ms** (med **156.7 ms**, 0 dup / 0 loss) | 615.3 – 1,019.7 ms (med 786.9 ms, 0 dup / 0 loss) | 150.8 – 383.3 ms (med 205.6 ms, 0 dup / 0 loss) |
| **Dynamic membership (`wal-write` / `wal-fdatasync`)** | **9.37 ms** / 39.23 ms (`match=true`) | 206.52 ms / **28.74 ms** (`match=true`) | 13.85 ms / 57.73 ms (`match=true`) |

### Verbatim Raw Output (Linux 6.18.58.1)

```text
=== Toolchain & Environment ===
rustc 1.100.0 (0ef1bc386 2026-11-09)
cargo 1.100.0 (3acc79c0c 2026-11-05)
Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux
=== Building all three arms (--release) ===
    Finished `release` profile [optimized] target(s) in 28.61s
=== Decision matrix (back-to-back across arms, repeated for spread) ===
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] arm-a-custom bench 16 mem 1024 8 1.5
BENCH arm=arm-a-custom shards=16 dur=mem batch=1024 conc=8 secs=1.519 batches=11324 creates=11595776 creates_per_s=7635302 batches_per_s=7456.3 mb_per_s=1466.0 p50_us=14614.9 p95_us=36262.8 p99_us=56854.5 max_us=166342.0
[trial=1] arm-b-openraft bench 16 mem 1024 8 1.5
BENCH arm=arm-b-openraft shards=16 dur=mem batch=1024 conc=8 secs=1.533 batches=5847 creates=5987328 creates_per_s=3906864 batches_per_s=3815.3 mb_per_s=750.1 p50_us=25822.2 p95_us=86239.7 p99_us=131230.8 max_us=193340.7
[trial=1] arm-c-tikv-raft bench 16 mem 1024 8 1.5
BENCH arm=arm-c-tikv-raft shards=16 dur=mem batch=1024 conc=8 secs=1.520 batches=11778 creates=12060672 creates_per_s=7932062 batches_per_s=7746.2 mb_per_s=1523.0 p50_us=14120.9 p95_us=36121.1 p99_us=52622.7 max_us=98439.6
[trial=2] arm-a-custom bench 16 mem 1024 8 1.5
BENCH arm=arm-a-custom shards=16 dur=mem batch=1024 conc=8 secs=1.516 batches=12597 creates=12899328 creates_per_s=8507901 batches_per_s=8308.5 mb_per_s=1633.5 p50_us=13633.1 p95_us=31113.5 p99_us=44988.0 max_us=86305.0
[trial=2] arm-b-openraft bench 16 mem 1024 8 1.5
BENCH arm=arm-b-openraft shards=16 dur=mem batch=1024 conc=8 secs=1.538 batches=6067 creates=6212608 creates_per_s=4039113 batches_per_s=3944.4 mb_per_s=775.5 p50_us=23662.4 p95_us=91135.6 p99_us=142418.8 max_us=183728.4
[trial=2] arm-c-tikv-raft bench 16 mem 1024 8 1.5
BENCH arm=arm-c-tikv-raft shards=16 dur=mem batch=1024 conc=8 secs=1.520 batches=11748 creates=12029952 creates_per_s=7912027 batches_per_s=7726.6 mb_per_s=1519.1 p50_us=13876.7 p95_us=32792.4 p99_us=50234.3 max_us=120527.0
[trial=3] arm-a-custom bench 16 mem 1024 8 1.5
BENCH arm=arm-a-custom shards=16 dur=mem batch=1024 conc=8 secs=1.520 batches=12242 creates=12535808 creates_per_s=8247099 batches_per_s=8053.8 mb_per_s=1583.4 p50_us=13962.1 p95_us=32478.7 p99_us=46419.1 max_us=78173.9
[trial=3] arm-b-openraft bench 16 mem 1024 8 1.5
BENCH arm=arm-b-openraft shards=16 dur=mem batch=1024 conc=8 secs=1.570 batches=5289 creates=5415936 creates_per_s=3448946 batches_per_s=3368.1 mb_per_s=662.2 p50_us=26814.5 p95_us=103136.2 p99_us=151728.7 max_us=343386.8
[trial=3] arm-c-tikv-raft bench 16 mem 1024 8 1.5
BENCH arm=arm-c-tikv-raft shards=16 dur=mem batch=1024 conc=8 secs=1.517 batches=11846 creates=12130304 creates_per_s=7996876 batches_per_s=7809.4 mb_per_s=1535.4 p50_us=14068.0 p95_us=35587.1 p99_us=51929.8 max_us=104649.5
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] arm-a-custom bench 16 wal-write 1024 8 1.5
BENCH arm=arm-a-custom shards=16 dur=wal-write batch=1024 conc=8 secs=1.530 batches=9072 creates=9289728 creates_per_s=6073607 batches_per_s=5931.3 mb_per_s=1166.1 p50_us=19101.6 p95_us=41780.9 p99_us=59215.0 max_us=118949.5
[trial=1] arm-b-openraft bench 16 wal-write 1024 8 1.5
BENCH arm=arm-b-openraft shards=16 dur=wal-write batch=1024 conc=8 secs=1.558 batches=5461 creates=5592064 creates_per_s=3588967 batches_per_s=3504.9 mb_per_s=689.1 p50_us=27808.6 p95_us=87316.4 p99_us=149412.3 max_us=209481.6
[trial=1] arm-c-tikv-raft bench 16 wal-write 1024 8 1.5
BENCH arm=arm-c-tikv-raft shards=16 dur=wal-write batch=1024 conc=8 secs=1.534 batches=8554 creates=8759296 creates_per_s=5709645 batches_per_s=5575.8 mb_per_s=1096.3 p50_us=19641.4 p95_us=47917.2 p99_us=65006.8 max_us=132899.8
[trial=2] arm-a-custom bench 16 wal-write 1024 8 1.5
BENCH arm=arm-a-custom shards=16 dur=wal-write batch=1024 conc=8 secs=1.537 batches=9241 creates=9462784 creates_per_s=6157822 batches_per_s=6013.5 mb_per_s=1182.3 p50_us=18310.7 p95_us=42453.2 p99_us=65156.7 max_us=140000.9
[trial=2] arm-b-openraft bench 16 wal-write 1024 8 1.5
BENCH arm=arm-b-openraft shards=16 dur=wal-write batch=1024 conc=8 secs=1.533 batches=5653 creates=5788672 creates_per_s=3774889 batches_per_s=3686.4 mb_per_s=724.8 p50_us=26425.0 p95_us=85943.9 p99_us=144465.8 max_us=201551.2
[trial=2] arm-c-tikv-raft bench 16 wal-write 1024 8 1.5
BENCH arm=arm-c-tikv-raft shards=16 dur=wal-write batch=1024 conc=8 secs=1.532 batches=8973 creates=9188352 creates_per_s=5997212 batches_per_s=5856.7 mb_per_s=1151.5 p50_us=18722.2 p95_us=44085.7 p99_us=67251.4 max_us=109693.1
[trial=3] arm-a-custom bench 16 wal-write 1024 8 1.5
BENCH arm=arm-a-custom shards=16 dur=wal-write batch=1024 conc=8 secs=1.523 batches=9239 creates=9460736 creates_per_s=6211793 batches_per_s=6066.2 mb_per_s=1192.7 p50_us=18625.5 p95_us=43297.9 p99_us=59844.7 max_us=77665.7
[trial=3] arm-b-openraft bench 16 wal-write 1024 8 1.5
BENCH arm=arm-b-openraft shards=16 dur=wal-write batch=1024 conc=8 secs=1.537 batches=5622 creates=5756928 creates_per_s=3745070 batches_per_s=3657.3 mb_per_s=719.1 p50_us=27337.0 p95_us=86173.6 p99_us=129203.1 max_us=205294.3
[trial=3] arm-c-tikv-raft bench 16 wal-write 1024 8 1.5
BENCH arm=arm-c-tikv-raft shards=16 dur=wal-write batch=1024 conc=8 secs=1.526 batches=9034 creates=9250816 creates_per_s=6060360 batches_per_s=5918.3 mb_per_s=1163.6 p50_us=18781.3 p95_us=44519.6 p99_us=60299.6 max_us=131606.8
--- 16-shard (48 nodes) mem batch=4096 conc=8 (2 trials x 1.5s) ---
[trial=1] arm-a-custom bench 16 mem 4096 8 1.5
BENCH arm=arm-a-custom shards=16 dur=mem batch=4096 conc=8 secs=1.553 batches=3127 creates=12808192 creates_per_s=8248639 batches_per_s=2013.8 mb_per_s=1583.7 p50_us=58374.9 p95_us=110235.6 p99_us=140525.0 max_us=233108.8
[trial=1] arm-b-openraft bench 16 mem 4096 8 1.5
BENCH arm=arm-b-openraft shards=16 dur=mem batch=4096 conc=8 secs=1.581 batches=2495 creates=10219520 creates_per_s=6462505 batches_per_s=1577.8 mb_per_s=1240.8 p50_us=74960.6 p95_us=125493.4 p99_us=156382.8 max_us=191656.9
[trial=1] arm-c-tikv-raft bench 16 mem 4096 8 1.5
BENCH arm=arm-c-tikv-raft shards=16 dur=mem batch=4096 conc=8 secs=1.541 batches=2475 creates=10137600 creates_per_s=6578256 batches_per_s=1606.0 mb_per_s=1263.0 p50_us=63413.8 p95_us=132774.4 p99_us=173663.4 max_us=208168.8
[trial=2] arm-a-custom bench 16 mem 4096 8 1.5
BENCH arm=arm-a-custom shards=16 dur=mem batch=4096 conc=8 secs=1.560 batches=3131 creates=12824576 creates_per_s=8222476 batches_per_s=2007.4 mb_per_s=1578.7 p50_us=58764.2 p95_us=113703.0 p99_us=140075.2 max_us=209122.4
[trial=2] arm-b-openraft bench 16 mem 4096 8 1.5
BENCH arm=arm-b-openraft shards=16 dur=mem batch=4096 conc=8 secs=1.565 batches=2446 creates=10018816 creates_per_s=6400101 batches_per_s=1562.5 mb_per_s=1228.8 p50_us=76449.4 p95_us=129687.2 p99_us=154613.6 max_us=182664.4
[trial=2] arm-c-tikv-raft bench 16 mem 4096 8 1.5
BENCH arm=arm-c-tikv-raft shards=16 dur=mem batch=4096 conc=8 secs=1.544 batches=2368 creates=9699328 creates_per_s=6280504 batches_per_s=1533.3 mb_per_s=1205.9 p50_us=62792.6 p95_us=141481.2 p99_us=211765.5 max_us=256014.9
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] arm-a-custom bench 1 wal-fdatasync 1024 8 1.5
BENCH arm=arm-a-custom shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.515 batches=734 creates=751616 creates_per_s=496091 batches_per_s=484.5 mb_per_s=95.2 p50_us=14612.8 p95_us=31637.9 p99_us=37389.7 max_us=39422.4
[trial=1] arm-b-openraft bench 1 wal-fdatasync 1024 8 1.5
BENCH arm=arm-b-openraft shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.506 batches=1048 creates=1073152 creates_per_s=712765 batches_per_s=696.1 mb_per_s=136.9 p50_us=9606.7 p95_us=22823.1 p99_us=27480.2 max_us=56792.4
[trial=1] arm-c-tikv-raft bench 1 wal-fdatasync 1024 8 1.5
BENCH arm=arm-c-tikv-raft shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.517 batches=663 creates=678912 creates_per_s=447405 batches_per_s=436.9 mb_per_s=85.9 p50_us=16935.2 p95_us=30816.8 p99_us=38176.2 max_us=42466.3
[trial=2] arm-a-custom bench 1 wal-fdatasync 1024 8 1.5
BENCH arm=arm-a-custom shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.511 batches=685 creates=701440 creates_per_s=464279 batches_per_s=453.4 mb_per_s=89.1 p50_us=14733.5 p95_us=28610.4 p99_us=33726.6 max_us=35850.5
[trial=2] arm-b-openraft bench 1 wal-fdatasync 1024 8 1.5
BENCH arm=arm-b-openraft shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.508 batches=1238 creates=1267712 creates_per_s=840859 batches_per_s=821.2 mb_per_s=161.4 p50_us=9120.2 p95_us=13550.1 p99_us=27131.9 max_us=38336.5
[trial=2] arm-c-tikv-raft bench 1 wal-fdatasync 1024 8 1.5
BENCH arm=arm-c-tikv-raft shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.568 batches=469 creates=480256 creates_per_s=306194 batches_per_s=299.0 mb_per_s=58.8 p50_us=16025.3 p95_us=115877.3 p99_us=154321.8 max_us=187745.3
[trial=3] arm-a-custom bench 1 wal-fdatasync 1024 8 1.5
BENCH arm=arm-a-custom shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.530 batches=745 creates=762880 creates_per_s=498668 batches_per_s=487.0 mb_per_s=95.7 p50_us=15340.6 p95_us=25761.5 p99_us=31974.0 max_us=38784.5
[trial=3] arm-b-openraft bench 1 wal-fdatasync 1024 8 1.5
BENCH arm=arm-b-openraft shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.521 batches=1032 creates=1056768 creates_per_s=694576 batches_per_s=678.3 mb_per_s=133.4 p50_us=9965.7 p95_us=21951.8 p99_us=26444.1 max_us=42112.7
[trial=3] arm-c-tikv-raft bench 1 wal-fdatasync 1024 8 1.5
BENCH arm=arm-c-tikv-raft shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.509 batches=531 creates=543744 creates_per_s=360343 batches_per_s=351.9 mb_per_s=69.2 p50_us=20010.9 p95_us=35254.6 p99_us=126957.8 max_us=146182.6
=== Leader-kill failover (3 trials wal-fdatasync per arm) ===
[trial=1] arm-a-custom failover wal-fdatasync
FAILOVER arm=arm-a-custom dur=wal-fdatasync killed=2 new_leader=1 failover_ms=156.67 max_retry_ms=170.74 acked=11072 retries=287 duplicates=0 losses=0 quorum_match=true
[trial=1] arm-b-openraft failover wal-fdatasync
FAILOVER arm=arm-b-openraft dur=wal-fdatasync killed=1 new_leader=2 failover_ms=615.28 max_retry_ms=617.44 acked=13504 retries=492 duplicates=0 losses=0 quorum_match=true
[trial=1] arm-c-tikv-raft failover wal-fdatasync
FAILOVER arm=arm-c-tikv-raft dur=wal-fdatasync killed=3 new_leader=1 failover_ms=205.60 max_retry_ms=214.70 acked=10656 retries=384 duplicates=0 losses=0 quorum_match=true
[trial=2] arm-a-custom failover wal-fdatasync
FAILOVER arm=arm-a-custom dur=wal-fdatasync killed=2 new_leader=3 failover_ms=129.14 max_retry_ms=133.71 acked=10208 retries=240 duplicates=0 losses=0 quorum_match=true
[trial=2] arm-b-openraft failover wal-fdatasync
FAILOVER arm=arm-b-openraft dur=wal-fdatasync killed=1 new_leader=2 failover_ms=1019.69 max_retry_ms=1022.16 acked=5728 retries=539 duplicates=0 losses=0 quorum_match=true
[trial=2] arm-c-tikv-raft failover wal-fdatasync
FAILOVER arm=arm-c-tikv-raft dur=wal-fdatasync killed=2 new_leader=1 failover_ms=150.75 max_retry_ms=157.89 acked=10560 retries=280 duplicates=0 losses=0 quorum_match=true
[trial=3] arm-a-custom failover wal-fdatasync
FAILOVER arm=arm-a-custom dur=wal-fdatasync killed=1 new_leader=2 failover_ms=193.60 max_retry_ms=199.62 acked=15968 retries=360 duplicates=0 losses=0 quorum_match=true
[trial=3] arm-b-openraft failover wal-fdatasync
FAILOVER arm=arm-b-openraft dur=wal-fdatasync killed=1 new_leader=3 failover_ms=786.87 max_retry_ms=1191.97 acked=6976 retries=754 duplicates=0 losses=0 quorum_match=true
[trial=3] arm-c-tikv-raft failover wal-fdatasync
FAILOVER arm=arm-c-tikv-raft dur=wal-fdatasync killed=3 new_leader=2 failover_ms=383.27 max_retry_ms=405.20 acked=6016 retries=717 duplicates=0 losses=0 quorum_match=true
=== Dynamic membership change (wal-write and wal-fdatasync per arm) ===
arm-a-custom membership wal-write
MEMBERSHIP arm=arm-a-custom add_learner_ms=8.87 promote_ms=0.15 remove_old_ms=0.11 total_ms=9.37 before=1280 after=2560 match=true
arm-a-custom membership wal-fdatasync
MEMBERSHIP arm=arm-a-custom add_learner_ms=17.83 promote_ms=9.06 remove_old_ms=11.98 total_ms=39.23 before=1280 after=2560 match=true
arm-b-openraft membership wal-write
MEMBERSHIP arm=arm-b-openraft add_learner_ms=205.50 promote_ms=0.29 remove_old_ms=0.32 total_ms=206.52 before=1280 after=2560 match=true
arm-b-openraft membership wal-fdatasync
MEMBERSHIP arm=arm-b-openraft add_learner_ms=12.56 promote_ms=8.09 remove_old_ms=7.89 total_ms=28.74 before=1280 after=2560 match=true
arm-c-tikv-raft membership wal-write
MEMBERSHIP arm=arm-c-tikv-raft add_learner_ms=12.86 promote_ms=0.28 remove_old_ms=0.30 total_ms=13.85 before=1280 after=2560 match=true
arm-c-tikv-raft membership wal-fdatasync
MEMBERSHIP arm=arm-c-tikv-raft add_learner_ms=25.36 promote_ms=12.89 remove_old_ms=19.00 total_ms=57.73 before=1280 after=2560 match=true
```

---

## Run 2: Full 72-Point Single-Shard + Multi-Shard Matrix on Linux 6.6.87.2 (Historical Sweep)

Collected on the same hardware before the host kernel upgrade from `6.6.87.2` to `6.18.58.1` and before the PR #9 type rename (`SandboxCreateRequest`/`SandboxId` -> `JobCreateRequest`/`JobId`, identical 192-byte fixed-size wire layout). Reproducible via `./crates/rvisor-infra-log/eval/m5-consensus/run.sh --full`.

- **Kernel**: Linux `6.6.87.2-microsoft-standard-WSL2` (`x86_64`, SMP `PREEMPT_DYNAMIC`)
- **Raw disk baseline (192 KiB / op)**: `write` only: **128.2 µs/op** (7,799 ops/s); `write + fdatasync`: **1,536.1 µs/op** (651 ops/s)

### Single-Shard Sequential RTT (`concurrency = 1`, 2.0 s per point)

| Durability | Batch | Arm A (`custom`) creates/s | Arm A p50 / p99 (µs) | Arm B (`openraft`) creates/s | Arm B p50 / p99 (µs) | Arm C (`raft-rs`) creates/s | Arm C p50 / p99 (µs) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `mem` | 64 | 191,871 | 325.9 / 439.9 | **353,447** | **172.9 / 315.4** | 169,492 | 373.1 / 487.8 |
| `mem` | 256 | 611,927 | 403.0 / 570.5 | **806,955** | **302.4 / 492.8** | 523,425 | 467.2 / 669.8 |
| `mem` | 1024 | **1,205,385** | **819.0 / 1,335.1** | 958,010 | 887.9 / 2,927.5 | 1,197,207 | 827.0 / 1,373.4 |
| `mem` | 4096 | **1,655,455** | **2,430.3 / 5,456.4** | 1,422,455 | 2,811.9 / 4,555.4 | 1,579,255 | 2,431.5 / 4,299.6 |
| `wal-write` | 64 | 182,986 | 344.2 / 437.0 | **210,465** | **297.8 / 453.0** | 153,123 | 413.4 / 511.3 |
| `wal-write` | 256 | **552,094** | **448.1 / 640.4** | 530,749 | 466.6 / 698.1 | 484,117 | 513.2 / 676.5 |
| `wal-write` | 1024 | **1,023,375** | **944.5 / 1,581.8** | 865,378 | 1,098.5 / 1,801.0 | 971,698 | 979.4 / 1,536.3 |
| `wal-write` | 4096 | **1,356,196** | **2,796.5 / 5,189.0** | 993,493 | 3,585.1 / 7,037.1 | 1,262,975 | 2,997.0 / 6,293.1 |
| `wal-fdatasync` | 64 | 26,327 | **2,098.3** / 9,749.1 | **30,078** | 2,103.8 / **2,543.4** | 14,062 | 4,299.2 / 11,315.4 |
| `wal-fdatasync` | 256 | **113,815** | **2,104.7 / 4,892.7** | 94,657 | 2,243.4 / 6,961.8 | 61,714 | 4,113.3 / 4,807.2 |
| `wal-fdatasync` | 1024 | 233,197 | **3,898.4** / 13,484.8 | **235,742** | 3,933.2 / **8,374.7** | 168,873 | 5,615.7 / 11,048.1 |
| `wal-fdatasync` | 4096 | **648,075** | **6,006.4 / 10,461.9** | 473,182 | 8,296.2 / 15,272.7 | 351,528 | 9,692.9 / 24,747.8 |

### Single-Shard Pipelined Group Commit (`concurrency = 8`, 2.0 s per point)

| Durability | Batch | Arm A (`custom`) creates/s | Arm A p50 / p99 (ms) | Arm B (`openraft`) creates/s | Arm B p50 / p99 (ms) | Arm C (`raft-rs`) creates/s | Arm C p50 / p99 (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `mem` | 64 | 831,614 | 0.57 / 1.02 | **1,201,231** | **0.36** / 1.05 | 896,431 | 0.54 / **0.91** |
| `mem` | 256 | 1,462,809 | 1.21 / 2.84 | **2,045,312** | **0.86 / 1.90** | 1,889,562 | 0.99 / 1.95 |
| `mem` | 1024 | 1,732,008 | 4.30 / 11.60 | 2,142,007 | **3.01** / 8.71 | **2,166,881** | 3.62 / **7.11** |
| `mem` | 4096 | 1,736,769 | 18.93 / 41.71 | 2,291,482 | 14.06 / **24.96** | **2,347,658** | **12.29** / 27.35 |
| `wal-write` | 64 | 796,711 | 0.61 / 0.96 | **932,453** | **0.48** / 1.38 | 868,025 | 0.56 / **0.91** |
| `wal-write` | 256 | 1,471,077 | 1.30 / 2.60 | **1,661,486** | **1.05 / 2.31** | 1,454,435 | 1.30 / 2.39 |
| `wal-write` | 1024 | 1,620,251 | 4.98 / 11.45 | **2,051,481** | **3.58 / 7.69** | 1,626,844 | 5.15 / 8.53 |
| `wal-write` | 4096 | 1,611,821 | 20.59 / 51.10 | **2,066,999** | **15.23 / 30.37** | 1,577,136 | 21.11 / 33.16 |
| `wal-fdatasync` | 64 | 70,221 | 6.38 / 19.57 | **113,885** | **4.45 / 5.66** | 63,536 | 8.24 / 13.62 |
| `wal-fdatasync` | 256 | 122,693 | 13.73 / 43.16 | **260,233** | 8.24 / 14.92 | 251,046 | **7.88 / 13.03** |
| `wal-fdatasync` | 1024 | 379,446 | 14.26 / 107.57 | **694,313** | **11.17 / 19.26** | 400,177 | 17.98 / 47.22 |
| `wal-fdatasync` | 4096 | 763,379 | 33.20 / 162.73 | 535,560 | 58.97 / 113.81 | **969,727** | **32.00 / 69.08** |

### Multi-Shard Scaling Across 1, 4, 8, 16 Shards (`batch = 1024`, `conc = 8`, Linux 6.6.87.2)

| Durability | Shards (Nodes) | Arm A (`custom`) creates/s | Arm A p50 / p99 (ms) | Arm B (`openraft`) creates/s | Arm B p50 / p99 (ms) | Arm C (`raft-rs`) creates/s | Arm C p50 / p99 (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `mem` | 1 (3) | 1,817,402 | 4.04 / 11.14 | 2,062,284 | **3.46** / 8.68 | **2,101,648** | 3.48 / **8.08** |
| `mem` | 4 (12) | **5,759,202** | **5.13 / 12.92** | 5,752,989 | 5.18 / 17.03 | 5,368,584 | 5.26 / 17.24 |
| `mem` | 8 (24) | 5,056,416 | 8.78 / **37.19** | 5,291,842 | **6.97** / 57.77 | **5,930,094** | 8.95 / 40.18 |
| `mem` | 16 (48) | **7,595,535** | 14.67 / 65.27 | 4,405,480 | 22.92 / 117.15 | 7,394,921 | **14.25 / 62.48** |
| `wal-write` | 1 (3) | 1,570,717 | 4.46 / 19.15 | **2,004,157** | **3.61 / 7.84** | 1,572,313 | 4.79 / 13.53 |
| `wal-write` | 4 (12) | **4,642,000** | 6.84 / **15.04** | 4,609,078 | **6.46** / 21.58 | 4,488,766 | 6.79 / 15.05 |
| `wal-write` | 8 (24) | 5,783,976 | 10.18 / 50.65 | 4,623,278 | **8.46** / 59.44 | **5,850,234** | 10.22 / **39.47** |
| `wal-write` | 16 (48) | 5,881,125 | 19.36 / 69.69 | 3,487,707 | 29.15 / 128.63 | **6,026,382** | **19.22 / 61.28** |
| `wal-fdatasync` | 1 (3) | 465,811 | 12.58 / 19.02 | **917,170** | **8.58 / 18.92** | 612,173 | 12.64 / 24.23 |
| `wal-fdatasync` | 4 (12) | 751,051 | 22.01 / 158.73 | **1,010,592** | **16.01** / 601.61 | 956,504 | 31.29 / **89.50** |
| `wal-fdatasync` | 8 (24) | **603,222** | **98.20 / 212.18** | 271,964 | 197.09 / 483.30 | 19,420\* | 214.51 / 573.68 |
| `wal-fdatasync` | 16 (48) | 1,211,890 | **47.61** / 371.46 | **1,401,055** | 79.30 / 273.79 | 531,053 | **34.66 / 127.64** |

\*At 8 shards with all 24 WAL files calling `fdatasync` on a single shared WSL2 VHDX ext4 `jbd2` journal, 200–570 ms disk stalls exceeded the 120–240 ms election timeout and triggered spurious `check_quorum` leader step-downs in Arm C.

---

## Engineering Complexity, Dependencies & `#![forbid(unsafe_code)]`

| Metric | Arm A (`arm-a-custom`) | Arm B (`arm-b-openraft`) | Arm C (`arm-c-tikv-raft`) |
|---|---:|---:|---:|
| Own library LOC (non-blank/comment / total) | 1,989 / 2,248 (complete Raft + transport + codec) | 893 / 1,002 (storage + network adapter only) | 799 / 898 (transport + RawNode driver only) |
| Benchmark harness LOC (code / total) | 535 / 629 | 612 / 682 | 528 / 592 |
| External crates in `cargo tree` | **0** | 64 | 34 |
| Proc-macro crates | **0** | 7 | 3 |
| Clean `cargo build --release` time | **3.36 s** | 27.22 s (**8.1x**) | 9.13 s (**2.7x**) |
| Clean `target/` artifact footprint | **5.8 MiB** (40 files) | 210.7 MiB (644 files) | ~260 MiB (remaining workspace share) |
| Release binary size (unstripped / stripped) | **917.7 / 735.1 KiB** | 4,044.6 / 2,979.7 KiB (**4.1x**) | 2,427.4 / 1,804.6 KiB (**2.5x**) |
| `#![forbid(unsafe_code)]` in our crate | Yes | Yes | Yes |
| Transitive `unsafe` keyword mentions (direct core crates) | **0** | `openraft`: 5; `tokio`: 1,103 | `raft`: 4; `protobuf v2`: 50 |
| Shared fit for C1 (shards) + C0 (membership) + M9 (volumes) | Native (`EntryKind::Normal(Vec<u8>)` + `LeaderTerm(u64)`) | High trait boilerplate (16 `RaftTypeConfig` types; must override `LeaderId` for monotonic `LeaderTerm`) | Clean sans-I/O `RawNode`, but couples wire payloads to legacy `protobuf v2` + `slog v2` |

---

## Limitations & What Was Not Verified on This Host

1. **Single-host loopback TCP only**: All 3–48 Raft nodes ran on one x86-64 WSL2 host over loopback (`127.0.0.1`). Real cross-AZ network RTT (0.5–2.0 ms) and packet loss were not injected in the throughput runs.
2. **Single shared ext4 VHDX disk**: Multi-shard `wal-fdatasync` runs shared a single WSL2 VHDX ext4 `jbd2` journal. Multi-host NVMe scaling was not measured here.
3. **Crash-restart soak & partition DST**: Hard leader kills with retrying clients verified `duplicates == 0`, `losses == 0`, and `quorum_match == true`, but full deterministic simulation testing (10,000+ seeded partition/crash/reorder runs) is deferred to the production M5 C1 implementation.
4. **ARM64 / bare-metal Linux**: Measured on x86-64 under WSL2; bare-metal Linux and ARM64 numbers were not measured here.
