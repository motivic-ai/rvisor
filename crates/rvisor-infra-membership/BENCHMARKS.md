# `rvisor-infra-membership` Benchmarks

Committed, reproducible `--release` benchmarks for M5 Package C0 (`rvisor-infra-membership`): 1-RTT worker `join` over real `"RVMB"` TCP + 3-node Raft consensus (`WalDurability::InMemory` vs `WalDurability::WriteOnly` in the same run), worker `RenewLease` throughput and latency, atomic `LeaseTerm`-fenced cloud-confirmed fast termination (`mark_cloud_terminated_fenced`) end-to-end through `"RVMB"` TCP `EventHub` subscriber delivery, and 16-subscriber `EventHub` departure fan-out.

## Command

```sh
cargo bench -p rvisor-infra-membership --bench membership_perf
```

Benchmark source: [`benches/membership_perf.rs`](benches/membership_perf.rs).

---

## Run — Linux 6.18.58.1 (3 back-to-back trials)

- **Commit:** `554a81a6640f27d4b1f33ddce12004fb390487e0` (`554a81a`, branch `control-c0-fenced-term-bench`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, LLVM `23.1.5`
- **Build profile:** `bench` (`--release` / optimized)
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads; 768 KiB L1d, 512 KiB L1i, 16 MiB L2, 96 MiB L3), 78 GiB RAM (16 GiB swap), `ext4` root filesystem on virtualized disk
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`#1 SMP PREEMPT_DYNAMIC`, WSL2 VM)

### Summary & Spread Across 3 Trials

#### 1. 1-RTT Worker `join` Latency (`N=200`, Warmup=20, `"RVMB"` TCP + 3-Node Raft Commit)

| Durability | Trial 1 (p50 \| p95 \| p99 \| mean) | Trial 2 (p50 \| p95 \| p99 \| mean) | Trial 3 (p50 \| p95 \| p99 \| mean) | 3-Trial p50 Spread (p99 Spread \| Throughput) |
|---|---:|---:|---:|---:|
| `InMemory` | 428.10 \| 492.92 \| 523.60 \| 429.07 µs | 378.88 \| 453.47 \| 498.02 \| 388.84 µs | 374.78 \| 443.65 \| 484.26 \| 382.93 µs | **374.78–428.10 µs** (p99 484.26–523.60 µs \| 2,322.6–2,602.5 ops/s) |
| `WriteOnly` | 479.70 \| 568.00 \| 638.04 \| 490.27 µs | 428.96 \| 493.09 \| 525.31 \| 437.18 µs | 434.41 \| 498.44 \| 541.64 \| 442.75 µs | **428.96–479.70 µs** (p99 525.31–638.04 µs \| 2,033.2–2,280.9 ops/s) |

#### 2. Worker `RenewLease` Throughput & Latency (`N=500`, Warmup=20, `"RVMB"` TCP + 3-Node Raft Commit)

| Durability | Trial 1 (ops/s \| p50 \| p99) | Trial 2 (ops/s \| p50 \| p99) | Trial 3 (ops/s \| p50 \| p99) | 3-Trial Spread (Throughput \| p50 \| p99) |
|---|---:|---:|---:|---:|
| `InMemory` | 2,682.7/s \| 361.87 \| 491.81 µs | 2,727.2/s \| 357.36 \| 500.31 µs | 2,692.8/s \| 362.14 \| 483.94 µs | **2,682.7–2,727.2 ops/s** (p50 357.36–362.14 µs \| p99 483.94–500.31 µs) |
| `WriteOnly` | 2,343.3/s \| 416.95 \| 529.47 µs | 2,331.0/s \| 420.06 \| 516.57 µs | 2,342.8/s \| 416.94 \| 534.74 µs | **2,331.0–2,343.3 ops/s** (p50 416.94–420.06 µs \| p99 516.57–534.74 µs) |

#### 3. Atomic `mark_cloud_terminated_fenced` End-to-End Latency to TCP `EventHub` Subscriber Receipt (`N=100`, Warmup=10)

| Durability | Metric | Trial 1 (p50 \| p95 \| p99) | Trial 2 (p50 \| p95 \| p99) | Trial 3 (p50 \| p95 \| p99) | 3-Trial p50 Spread (p99 Spread) |
|---|---|---:|---:|---:|---:|
| `InMemory` | E2E (RPC call -> TCP `WorkerDeparted`) | 380.82 \| 451.38 \| 467.86 µs | 380.02 \| 429.01 \| 451.35 µs | 370.09 \| 425.95 \| 454.17 µs | **370.09–380.82 µs** (p99 451.35–467.86 µs) |
| `InMemory` | RPC commit reply only | 393.13 \| — \| 477.04 µs | 392.01 \| — \| 469.83 µs | 382.35 \| — \| 466.98 µs | **382.35–393.13 µs** (p99 466.98–477.04 µs) |
| `WriteOnly` | E2E (RPC call -> TCP `WorkerDeparted`) | 428.97 \| 498.15 \| 519.72 µs | 415.77 \| 476.53 \| 497.01 µs | 428.36 \| 508.49 \| 538.26 µs | **415.77–428.97 µs** (p99 497.01–538.26 µs) |
| `WriteOnly` | RPC commit reply only | 441.21 \| — \| 596.21 µs | 431.69 \| — \| 520.75 µs | 444.91 \| — \| 543.86 µs | **431.69–444.91 µs** (p99 520.75–596.21 µs) |

#### 4. `EventHub` Multi-Subscriber Departure Fan-Out (`S=16` Concurrent Subscribers, `N=200` Broadcasts, Warmup=20)

| Mode | Metric | Trial 1 (p50 \| p95 \| p99) | Trial 2 (p50 \| p95 \| p99) | Trial 3 (p50 \| p95 \| p99) | 3-Trial p50 Spread (p99 Spread) |
|---|---|---:|---:|---:|---:|
| In-process `EventHub` | Per-subscriber receipt (3,200 samples) | 142.47 \| 245.78 \| 265.33 µs | 140.14 \| 246.17 \| 258.18 µs | 139.32 \| 245.72 \| 253.89 µs | **139.32–142.47 µs** (p99 253.89–265.33 µs) |
| In-process `EventHub` | Full 16-sub fan-out completion (`max`/200) | 247.08 \| 278.79 \| 314.43 µs | 248.44 \| 267.37 \| 283.43 µs | 247.64 \| 266.03 \| 287.28 µs | **247.08–248.44 µs** (p99 283.43–314.43 µs) |
| In-process `EventHub` | `EventHub::publish()` call return | 235.91 \| — \| 274.08 µs | 235.93 \| — \| 268.93 µs | 236.08 \| — \| 255.50 µs | **235.91–236.08 µs** (p99 255.50–274.08 µs) |
| 3-node Raft + `"RVMB"` TCP (`WriteOnly`) | Per-subscriber receipt (3,200 samples) | 552.12 \| 666.10 \| 711.18 µs | 560.93 \| 677.17 \| 719.37 µs | 561.82 \| 676.65 \| 719.32 µs | **552.12–561.82 µs** (p99 711.18–719.37 µs) |
| 3-node Raft + `"RVMB"` TCP (`WriteOnly`) | Full 16-sub fan-out completion (`max`/200) | 658.89 \| 722.22 \| 763.68 µs | 670.69 \| 728.75 \| 757.08 µs | 669.41 \| 733.52 \| 781.14 µs | **658.89–670.69 µs** (p99 757.08–781.14 µs) |

---

### Raw Output (Verbatim)

```text
--- Trial 1 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/membership_perf.rs (target/release/build/rvisor-infra-membership/ac1f1ae0510d695f/out/membership_perf-ac1f1ae0510d695f)
=== rvisor-infra-membership M5 C0 release performance benchmark ===
Topology: 3-node loopback TCP Raft cluster + RVMB TCP RPC/EventHub (ephemeral 127.0.0.1:0)

[1] 1-RTT Worker join latency (RVMB TCP + 3-node Raft commit, warmup=20)
  InMemory   (N=200): p50= 428.10 us | p95= 492.92 us | p99= 523.60 us | mean= 429.07 us |   2322.6 ops/s
  WriteOnly  (N=200): p50= 479.70 us | p95= 568.00 us | p99= 638.04 us | mean= 490.27 us |   2033.2 ops/s

[2] Worker RenewLease throughput & latency (RVMB TCP + 3-node Raft commit, warmup=20)
  InMemory   (N=500):   2682.7 ops/s | p50= 361.87 us | p95= 437.04 us | p99= 491.81 us | mean= 372.68 us
  WriteOnly  (N=500):   2343.3 ops/s | p50= 416.95 us | p95= 492.59 us | p99= 529.47 us | mean= 426.68 us

[3] Atomic mark_cloud_terminated_fenced e2e latency to TCP EventHub subscriber (warmup=10)
  InMemory   e2e (N=100): p50= 380.82 us | p95= 451.38 us | p99= 467.86 us | mean= 387.43 us  (rpc commit p50= 393.13 us | p99= 477.04 us)
  WriteOnly  e2e (N=100): p50= 428.97 us | p95= 498.15 us | p99= 519.72 us | mean= 440.18 us  (rpc commit p50= 441.21 us | p99= 596.21 us)

[4] EventHub multi-subscriber departure fan-out (S=16 subscribers, N=200 broadcasts, warmup=20)
  in-proc EventHub (S=16, N=200): per-sub p50=142.47 us | p95=245.78 us | p99=265.33 us | mean=139.64 us
    full-16-sub fanout: p50=247.08 us | p95=278.79 us | p99=314.43 us | mean=251.67 us  (publish() p50=235.91 us | p99=274.08 us)
  3-node Raft+TCP  (S=16, N=200, WriteOnly): per-sub p50=552.12 us | p95=666.10 us | p99=711.18 us | mean=550.75 us
    full-16-sub fanout: p50=658.89 us | p95=722.22 us | p99=763.68 us | mean=667.27 us
--- Trial 2 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/membership_perf.rs (target/release/build/rvisor-infra-membership/ac1f1ae0510d695f/out/membership_perf-ac1f1ae0510d695f)
=== rvisor-infra-membership M5 C0 release performance benchmark ===
Topology: 3-node loopback TCP Raft cluster + RVMB TCP RPC/EventHub (ephemeral 127.0.0.1:0)

[1] 1-RTT Worker join latency (RVMB TCP + 3-node Raft commit, warmup=20)
  InMemory   (N=200): p50= 378.88 us | p95= 453.47 us | p99= 498.02 us | mean= 388.84 us |   2563.2 ops/s
  WriteOnly  (N=200): p50= 428.96 us | p95= 493.09 us | p99= 525.31 us | mean= 437.18 us |   2280.9 ops/s

[2] Worker RenewLease throughput & latency (RVMB TCP + 3-node Raft commit, warmup=20)
  InMemory   (N=500):   2727.2 ops/s | p50= 357.36 us | p95= 426.93 us | p99= 500.31 us | mean= 366.60 us
  WriteOnly  (N=500):   2331.0 ops/s | p50= 420.06 us | p95= 487.23 us | p99= 516.57 us | mean= 428.94 us

[3] Atomic mark_cloud_terminated_fenced e2e latency to TCP EventHub subscriber (warmup=10)
  InMemory   e2e (N=100): p50= 380.02 us | p95= 429.01 us | p99= 451.35 us | mean= 384.47 us  (rpc commit p50= 392.01 us | p99= 469.83 us)
  WriteOnly  e2e (N=100): p50= 415.77 us | p95= 476.53 us | p99= 497.01 us | mean= 423.39 us  (rpc commit p50= 431.69 us | p99= 520.75 us)

[4] EventHub multi-subscriber departure fan-out (S=16 subscribers, N=200 broadcasts, warmup=20)
  in-proc EventHub (S=16, N=200): per-sub p50=140.14 us | p95=246.17 us | p99=258.18 us | mean=137.99 us
    full-16-sub fanout: p50=248.44 us | p95=267.37 us | p99=283.43 us | mean=249.91 us  (publish() p50=235.93 us | p99=268.93 us)
  3-node Raft+TCP  (S=16, N=200, WriteOnly): per-sub p50=560.93 us | p95=677.17 us | p99=719.37 us | mean=561.26 us
    full-16-sub fanout: p50=670.69 us | p95=728.75 us | p99=757.08 us | mean=677.90 us
--- Trial 3 ---
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/membership_perf.rs (target/release/build/rvisor-infra-membership/ac1f1ae0510d695f/out/membership_perf-ac1f1ae0510d695f)
=== rvisor-infra-membership M5 C0 release performance benchmark ===
Topology: 3-node loopback TCP Raft cluster + RVMB TCP RPC/EventHub (ephemeral 127.0.0.1:0)

[1] 1-RTT Worker join latency (RVMB TCP + 3-node Raft commit, warmup=20)
  InMemory   (N=200): p50= 374.78 us | p95= 443.65 us | p99= 484.26 us | mean= 382.93 us |   2602.5 ops/s
  WriteOnly  (N=200): p50= 434.41 us | p95= 498.44 us | p99= 541.64 us | mean= 442.75 us |   2251.9 ops/s

[2] Worker RenewLease throughput & latency (RVMB TCP + 3-node Raft commit, warmup=20)
  InMemory   (N=500):   2692.8 ops/s | p50= 362.14 us | p95= 429.30 us | p99= 483.94 us | mean= 371.29 us
  WriteOnly  (N=500):   2342.8 ops/s | p50= 416.94 us | p95= 487.33 us | p99= 534.74 us | mean= 426.74 us

[3] Atomic mark_cloud_terminated_fenced e2e latency to TCP EventHub subscriber (warmup=10)
  InMemory   e2e (N=100): p50= 370.09 us | p95= 425.95 us | p99= 454.17 us | mean= 375.76 us  (rpc commit p50= 382.35 us | p99= 466.98 us)
  WriteOnly  e2e (N=100): p50= 428.36 us | p95= 508.49 us | p99= 538.26 us | mean= 438.31 us  (rpc commit p50= 444.91 us | p99= 543.86 us)

[4] EventHub multi-subscriber departure fan-out (S=16 subscribers, N=200 broadcasts, warmup=20)
  in-proc EventHub (S=16, N=200): per-sub p50=139.32 us | p95=245.72 us | p99=253.89 us | mean=138.63 us
    full-16-sub fanout: p50=247.64 us | p95=266.03 us | p99=287.28 us | mean=248.52 us  (publish() p50=236.08 us | p99=255.50 us)
  3-node Raft+TCP  (S=16, N=200, WriteOnly): per-sub p50=561.82 us | p95=676.65 us | p99=719.32 us | mean=560.55 us
    full-16-sub fanout: p50=669.41 us | p95=733.52 us | p99=781.14 us | mean=676.97 us
```

---

## Engineering Takeaways

1. **Sub-millisecond 1-RTT worker join over real 3-node Raft (`InMemory` vs `WriteOnly`):**
   - A full `"RVMB"` TCP worker `join` (including `/dev/urandom` 32-byte tunnel-key generation, protocol negotiation, 3-node Raft quorum replication, and state-machine apply) completes in **374.78–428.10 µs p50** (`484.26–523.60 µs` p99) with `InMemory` and **428.96–479.70 µs p50** (`525.31–638.04 µs` p99) with `WalDurability::WriteOnly` — well inside sub-millisecond loopback budgets and orders of magnitude faster than waiting for periodic telemetry intervals.
   - Comparing `InMemory` vs `WriteOnly` within the same invocation shows `WriteOnly` WAL writes add a consistent **~50–60 µs** per 3-node Raft commit across all 3 trials (non-overlapping spread).
2. **Sequential `RenewLease` headroom covers large fleets:**
   - Even from a single sequential client connection (no Raft batching), `RenewLease` sustains **2,682.7–2,727.2 ops/s** (`InMemory`, p50 **357.36–362.14 µs**) and **2,331.0–2,343.3 ops/s** (`WriteOnly`, p50 **416.94–420.06 µs**). At a 10 s lease-renewal cadence (one-third of the 30 s default monotonic lease TTL), single-client sequential throughput alone already exceeds the renewal rate of >23,000 live workers, before accounting for concurrent multi-worker Raft proposal coalescing.
3. **Atomic `mark_cloud_terminated_fenced` eliminates the TOCTOU round-trip and delivers sub-millisecond evictions:**
   - Moving `expected_lease_term` validation inside `MembershipStateMachine::apply_command` eliminates the extra linearizable `list_workers(false)` RPC round-trip previously needed by `rvisor-infra-autoscaler` while closing the concurrent-rejoin / leader-failover TOCTOU window completely.
   - Because `EventHub::publish` runs synchronously during Raft apply on the leader, TCP subscribers receive `MembershipEvent::WorkerDeparted` in **370.09–380.82 µs p50** (`InMemory`) / **415.77–428.97 µs p50** (`WriteOnly`, p99 **497.01–538.26 µs**) — slightly ahead of the caller's own `"RVMB"` RPC reply (**431.69–444.91 µs p50** `WriteOnly`) and bypassing the 30 s default monotonic lease TTL by >65,000×.
4. **16-subscriber `EventHub` fan-out completes under 0.7 ms end-to-end:**
   - In-process `EventHub` broadcast to 16 parked `EventSubscription` threads delivers at **139.32–142.47 µs** per-subscriber p50 and completes all 16 deliveries in **247.08–248.44 µs p50** (`283.43–314.43 µs` p99), dominated by the 16 sequential `Condvar::notify_one()` (`futex`) wakeups (~15 µs/wakeup on WSL2; `publish()` returns in **235.91–236.08 µs p50**).
   - End-to-end across a 3-node `WriteOnly` Raft commit plus 16 concurrent `"RVMB"` TCP `RemoteEventStream` connections, all 16 subscribers (scheduler shards, switches, and edges) receive `WorkerDeparted` within **658.89–670.69 µs p50** (**757.08–781.14 µs p99**).

## Not Measured on This Host

- **Cross-host / cross-AZ WAN RTT:** All 3 Raft replicas, RPC clients, and TCP event subscribers ran on loopback (`127.0.0.1`), so production cross-AZ quorum latency will add one inter-AZ network RTT on top of the loopback Raft commit cost.
- **Bare-metal Linux NVMe `WalDurability::Fdatasync` latency:** This benchmark compares `InMemory` vs `WriteOnly` on an `ext4` virtual disk inside WSL2 (where per-call `fdatasync` jitter is dominated by host disk virtualization rather than bare-metal NVMe; see `crates/rvisor-infra-log/BENCHMARKS.md` for coalesced `Fdatasync` group-commit measurements on this host).
- **Multi-client concurrent join/renewal bursts and 64-thread Linux bare-metal scaling:** All RPC timing loops measure single-client sequential latency/throughput on a 16-core/32-thread `x86_64` WSL2 VM.
- **Native `arm64` Linux execution and cache-line behavior.**
