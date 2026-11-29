# M5 Request-Log Consensus Benchmark Evaluation (Summary)

The reproducible three-arm Raft evaluation harness, one-command runner, verbatim raw outputs, and full tables live in:

- **[`crates/rvisor-infra-log/eval/m5-consensus/BENCHMARKS.md`](../../crates/rvisor-infra-log/eval/m5-consensus/BENCHMARKS.md)** (source of truth)
- Runner: `./crates/rvisor-infra-log/eval/m5-consensus/run.sh` (decision matrix) / `--full` (complete 72-point matrix)

## Settled Decision

**Adopt Arm A (`arm-a-custom`) — a lightweight, zero-dependency, pure-Rust (`#![forbid(unsafe_code)]`) sans-I/O Multi-Raft engine in `rvisor-infra-log`**, shared by request-log shards (M5 C1), worker membership (M5 C0), and shared volume metadata (M9).

## Headline Numbers (Linux `6.18.58.1-microsoft-standard-WSL2`, AMD Ryzen 9 9950X3D, Back-to-Back Repeated Trials)

| Metric | Arm A (`arm-a-custom`) | Arm B (`arm-b-openraft`) | Arm C (`arm-c-tikv-raft`) |
|---|---|---|---|
| 16 shards (48 nodes), `mem`, `B=1024`, `c=8` (3 trials) | **7.64M–8.51M/s** (med **8.25M/s**, p99 45–57 ms) | 3.45M–4.04M/s (med 3.91M/s, p99 131–152 ms) | 7.91M–8.00M/s (med 7.93M/s, p99 50–53 ms) |
| 16 shards (48 nodes), `wal-write`, `B=1024`, `c=8` (3 trials) | **6.07M–6.21M/s** (med **6.16M/s**, p99 59–65 ms) | 3.59M–3.77M/s (med 3.75M/s, p99 129–149 ms) | 5.71M–6.06M/s (med 6.00M/s, p99 60–67 ms) |
| 16 shards (48 nodes), `mem`, `B=4096`, `c=8` (2 trials) | **8.22M–8.25M/s** (p99 **140 ms**) | 6.40M–6.46M/s (p99 155–156 ms) | 6.28M–6.58M/s (p99 174–212 ms) |
| Leader-kill failover (`wal-fdatasync`, 3 trials, 0 dup / 0 loss) | **129.1–193.6 ms** (med **156.7 ms**) | 615.3–1,019.7 ms (med 786.9 ms) | 150.8–383.3 ms (med 205.6 ms) |
| Dynamic membership (`wal-write` / `wal-fdatasync`) | **9.37 ms** / 39.23 ms | 206.52 ms / **28.74 ms** | 13.85 ms / 57.73 ms |
| External crates / proc-macros / clean release build | **0 / 0 / 3.36 s** | 64 / 7 / 27.22 s | 34 / 3 / 9.13 s |

Production M5 C1 will add a dedicated async WAL group-commit writer thread (~50 LOC, capturing Arm B's single-shard `wal-fdatasync` pipelining win), 10,000+ seeded sans-I/O deterministic simulation tests, and optional PreVote + linearizable `ReadIndex` for C0/M9.
