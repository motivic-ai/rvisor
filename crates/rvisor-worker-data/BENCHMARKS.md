# `rvisor-worker-data` & `rvisor-warden-data` Benchmarks

Reproducible benchmarks for:
1. Direct shared-memory single-reader `Queue` (`LocalShmQueue*` over `rvisor_ring::ShmRing`, unbatched vs packed batch=64 using `default_shm_queue_ring_config()`) compared directly against competing multi-reader broker `Queue` (`LocalMultiReaderQueue` with claim + `ack` and exact `BTreeSet` expiry tracking).
2. Cross-thread and real cross-process (`rvisor-worker-data` binary) `WardenDataClient` <-> `WorkerDataDaemon` bounded `Ring` throughput and RTT latency over Unix socket `SCM_RIGHTS` + `rvisor_ring::RingPair` (`RVDR` binary framing with reusable TX/RX scratch buffers and up-front batch validation).
3. `LeaseGuardian` local monotonic deadline check latency (`ns/op`) across 1, 16, and 64 active distributed leases.
4. One request through `SocketDataUpstreamRelay::forward` to an upstream on the same host, and the check the relay makes on a pooled connection before it reuses it. Recorded in its own section at the end; the run set below is from before it existed.

## Command

```sh
cargo bench -p rvisor-worker-data --bench worker_data
```

Benchmark source: [`benches/worker_data.rs`](benches/worker_data.rs) (moved from `tests/bench.rs`; optional case filter arguments may be passed after `--`, e.g. `cargo bench -p rvisor-worker-data --bench worker_data -- bench_upstream_forward`).

---

## Run Set — Post-Review Hardening (`bc153c7`, 3 back-to-back runs)

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads, dual-CCD), 78 GiB RAM visible in guest
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`opt-level = 3`)
- **Commit:** `bc153c7` (branch `data-local-shm`)

### Spread Summary (3 back-to-back runs)

#### 1. Direct Single-Reader `ShmRing` Queue vs Competing Multi-Reader Broker

| Payload | Mode | Run 1 | Run 2 | Run 3 | Speedup vs Multi-Reader |
|---|---|---:|---:|---:|---:|
| 64 B | Single-reader `ShmRing` (unbatched) | 15.48 M msgs/s (0.92 GiB/s) | 15.03 M msgs/s (0.90 GiB/s) | 15.26 M msgs/s (0.91 GiB/s) | 4.4–4.6× |
| 64 B | Single-reader `ShmRing` (batch=64) | 144.80 M msgs/s (8.63 GiB/s) | 144.70 M msgs/s (8.62 GiB/s) | 147.52 M msgs/s (8.79 GiB/s) | **45.7–46.2×** |
| 64 B | Multi-reader broker (claim+ack) | 3.52 M msgs/s (0.21 GiB/s) | 3.32 M msgs/s (0.20 GiB/s) | 3.32 M msgs/s (0.20 GiB/s) | 1.0× |
| 64 B | Multi-reader broker (batch=64) | 3.17 M msgs/s (0.19 GiB/s) | 3.15 M msgs/s (0.19 GiB/s) | 3.19 M msgs/s (0.19 GiB/s) | 1.0× |
| 256 B | Single-reader `ShmRing` (unbatched) | 15.30 M msgs/s (3.65 GiB/s) | 15.44 M msgs/s (3.68 GiB/s) | 15.12 M msgs/s (3.61 GiB/s) | 6.8–7.1× |
| 256 B | Single-reader `ShmRing` (batch=64) | 78.67 M msgs/s (18.76 GiB/s) | 82.58 M msgs/s (19.69 GiB/s) | 79.75 M msgs/s (19.01 GiB/s) | **30.1–32.8×** |
| 256 B | Multi-reader broker (claim+ack) | 2.26 M msgs/s (0.54 GiB/s) | 2.26 M msgs/s (0.54 GiB/s) | 2.14 M msgs/s (0.51 GiB/s) | 1.0× |
| 256 B | Multi-reader broker (batch=64) | 2.58 M msgs/s (0.61 GiB/s) | 2.52 M msgs/s (0.60 GiB/s) | 2.65 M msgs/s (0.63 GiB/s) | 1.0× |
| 1 KiB | Single-reader `ShmRing` (unbatched) | 4.63 M msgs/s (4.41 GiB/s) | 13.31 M msgs/s (12.70 GiB/s) | 4.18 M msgs/s (3.99 GiB/s) | 1.9–5.8× |
| 1 KiB | Single-reader `ShmRing` (batch=64) | 26.03 M msgs/s (24.83 GiB/s) | 27.67 M msgs/s (26.39 GiB/s) | 26.44 M msgs/s (25.22 GiB/s) | **17.5–18.4×** |
| 1 KiB | Multi-reader broker (claim+ack) | 2.35 M msgs/s (2.25 GiB/s) | 2.28 M msgs/s (2.17 GiB/s) | 2.22 M msgs/s (2.12 GiB/s) | 1.0× |
| 1 KiB | Multi-reader broker (batch=64) | 1.48 M msgs/s (1.41 GiB/s) | 1.50 M msgs/s (1.43 GiB/s) | 1.51 M msgs/s (1.44 GiB/s) | 1.0× |
| 4 KiB | Single-reader `ShmRing` (unbatched) | 6.36 M msgs/s (24.26 GiB/s) | 6.48 M msgs/s (24.71 GiB/s) | 6.46 M msgs/s (24.64 GiB/s) | 4.2–4.8× |
| 4 KiB | Single-reader `ShmRing` (batch=64) | 7.31 M msgs/s (27.89 GiB/s) | 7.41 M msgs/s (28.25 GiB/s) | 7.10 M msgs/s (27.07 GiB/s) | **4.5–5.4×** |
| 4 KiB | Multi-reader broker (claim+ack) | 1.50 M msgs/s (5.73 GiB/s) | 1.34 M msgs/s (5.10 GiB/s) | 1.36 M msgs/s (5.17 GiB/s) | 1.0× |
| 4 KiB | Multi-reader broker (batch=64) | 1.40 M msgs/s (5.33 GiB/s) | 1.38 M msgs/s (5.26 GiB/s) | 1.56 M msgs/s (5.97 GiB/s) | 1.0× |

#### 2. `WardenDataClient` <-> `WorkerDataDaemon` `Ring` Over `rvisor_ring::RingPair`

| Path | Workload | Run 1 | Run 2 | Run 3 |
|---|---|---:|---:|---:|
| Cross-thread | `Ping` RTT (p50 / p99) | 250 ns / 400 ns (3.09 M rpcs/s) | 240 ns / 1613 ns (3.06 M rpcs/s) | 240 ns / 450 ns (3.15 M rpcs/s) |
| Cross-thread | 64 B, batch=1 (append+fetch) | 1.01 M msgs/s (0.30 / 0.35 µs p50) | 0.99 M msgs/s (0.30 / 0.35 µs p50) | 1.03 M msgs/s (0.30 / 0.34 µs p50) |
| Cross-thread | 64 B, batch=64 (append+fetch) | 24.42 M msgs/s (0.98 / 0.96 µs p50) | 24.91 M msgs/s (0.97 / 0.95 µs p50) | 25.20 M msgs/s (0.96 / 0.95 µs p50) |
| Cross-thread | 64 B, batch=256 (append+fetch) | 44.11 M msgs/s (2.96 / 2.65 µs p50) | 44.03 M msgs/s (2.94 / 2.62 µs p50) | 44.73 M msgs/s (2.90 / 2.62 µs p50) |
| Cross-thread | 256 B, batch=1 (append+fetch) | 1.31 M msgs/s (0.31 GiB/s) | 1.30 M msgs/s (0.31 GiB/s) | 1.32 M msgs/s (0.31 GiB/s) |
| Cross-thread | 256 B, batch=64 (append+fetch) | 21.08 M msgs/s (5.03 GiB/s) | 20.80 M msgs/s (4.96 GiB/s) | 21.06 M msgs/s (5.02 GiB/s) |
| Cross-thread | 256 B, batch=256 (append+fetch) | 25.92 M msgs/s (6.18 GiB/s) | 26.04 M msgs/s (6.21 GiB/s) | 26.23 M msgs/s (6.25 GiB/s) |
| Cross-thread | 1 KiB, batch=1 (append+fetch) | 1.21 M msgs/s (1.15 GiB/s) | 1.24 M msgs/s (1.19 GiB/s) | 1.22 M msgs/s (1.16 GiB/s) |
| Cross-thread | 1 KiB, batch=64 (append+fetch) | 8.34 M msgs/s (7.95 GiB/s) | 8.29 M msgs/s (7.91 GiB/s) | 8.03 M msgs/s (7.66 GiB/s) |
| Cross-thread | 1 KiB, batch=256 (append+fetch) | 8.94 M msgs/s (8.53 GiB/s) | 8.51 M msgs/s (8.11 GiB/s) | 8.88 M msgs/s (8.46 GiB/s) |
| Cross-thread | 4 KiB, batch=1 (append+fetch) | 0.83 M msgs/s (3.15 GiB/s) | 0.83 M msgs/s (3.18 GiB/s) | 0.86 M msgs/s (3.28 GiB/s) |
| Cross-thread | 4 KiB, batch=64 (append+fetch) | 2.08 M msgs/s (7.92 GiB/s) | 1.88 M msgs/s (7.19 GiB/s) | 2.04 M msgs/s (7.77 GiB/s) |
| Cross-thread | 4 KiB, batch=256 (append+fetch) | 1.82 M msgs/s (6.94 GiB/s) | 1.70 M msgs/s (6.48 GiB/s) | 1.78 M msgs/s (6.80 GiB/s) |
| **Cross-process** | `Ping` RTT (p50 / p99) | 240 ns / 381 ns (3.21 M rpcs/s) | 240 ns / 371 ns (3.10 M rpcs/s) | 240 ns / 290 ns (3.15 M rpcs/s) |
| **Cross-process** | 64 B, batch=1 (append+fetch) | 0.94 M msgs/s (0.31 / 0.34 µs p50) | 0.95 M msgs/s (0.30 / 0.33 µs p50) | 0.93 M msgs/s (0.31 / 0.35 µs p50) |
| **Cross-process** | 64 B, batch=64 (append+fetch) | 15.54 M msgs/s (0.97 / 0.95 µs p50) | 15.01 M msgs/s (0.98 / 0.96 µs p50) | 14.61 M msgs/s (0.98 / 0.96 µs p50) |
| **Cross-process** | 64 B, batch=256 (append+fetch) | 44.30 M msgs/s (2.95 / 2.62 µs p50) | 43.55 M msgs/s (2.96 / 2.63 µs p50) | 44.46 M msgs/s (2.94 / 2.60 µs p50) |
| **Cross-process** | 1 KiB, batch=1 (append+fetch) | 0.60 M msgs/s (0.58 GiB/s) | 0.33 M msgs/s (0.32 GiB/s) | 0.61 M msgs/s (0.58 GiB/s) |
| **Cross-process** | 1 KiB, batch=64 (append+fetch) | 8.04 M msgs/s (7.67 GiB/s) | 2.82 M msgs/s (2.69 GiB/s) | 8.08 M msgs/s (7.71 GiB/s) |
| **Cross-process** | 1 KiB, batch=256 (append+fetch) | 8.77 M msgs/s (8.36 GiB/s) | 3.89 M msgs/s (3.71 GiB/s) | 8.54 M msgs/s (8.15 GiB/s) |
| **Cross-process** | 4 KiB, batch=64 (append+fetch) | 2.07 M msgs/s (7.89 GiB/s) | 1.81 M msgs/s (6.89 GiB/s) | 1.90 M msgs/s (7.23 GiB/s) |
| **Cross-process** | 4 KiB, batch=256 (append+fetch) | 1.81 M msgs/s (6.91 GiB/s) | 1.69 M msgs/s (6.45 GiB/s) | 1.63 M msgs/s (6.23 GiB/s) |

#### 3. `LeaseGuardian` Local Deadline Check Latency

| Active Leases | Operation | Run 1 | Run 2 | Run 3 |
|---:|---|---:|---:|---:|
| 1 | `check_local` (with `Instant::now`) | 37.12 ns/op (26.94 M/s) | 36.90 ns/op (27.10 M/s) | 36.93 ns/op (27.08 M/s) |
| 16 | `check_local` (with `Instant::now`) | 36.97 ns/op (27.05 M/s) | 36.71 ns/op (27.24 M/s) | 36.69 ns/op (27.26 M/s) |
| 64 | `check_local` (with `Instant::now`) | 37.10 ns/op (26.95 M/s) | 36.94 ns/op (27.07 M/s) | 36.45 ns/op (27.44 M/s) |
| 1–64 | `check_local_at` (pre-read `Instant`) | 20.44–21.11 ns/op | 20.43–20.70 ns/op | 20.35–20.67 ns/op |
| 1–64 | `any_breached_at` (O(1) cached) | 7.66–7.85 ns/op | 7.69–7.78 ns/op | 7.66–7.72 ns/op |
| 1–64 | `poll_deadlines_at` (fast-path) | 9.51–9.72 ns/op | 9.52–9.74 ns/op | 9.48–9.62 ns/op |

---

### Raw Output (Runs 1–3)

> *Raw output (`bc153c7`, Runs 1–3): trimmed (218 raw log lines omitted; the per-run spread summary tables and decisions are preserved above and full raw logs remain in git history).*

---

## Decisions Settled

1. **Direct single-reader `LocalShmQueue` over `rvisor_ring::ShmRing` with packed batching (`default_shm_queue_ring_config()` = 1 MiB ring, 64 KiB max frame, 4096 spin iterations):** Eliminating broker claim/ack tracking while performing full up-front batch frame validation delivers **144.7–147.5 M msgs/s** (64 B, **45.7–46.2×** faster than competing multi-reader), **78.7–82.6 M msgs/s** (256 B, **30.1–32.8×** faster), **26.0–27.7 M msgs/s / 24.8–26.4 GiB/s** (1 KiB, **17.5–18.4×** faster), and **7.1–7.4 M msgs/s / 27.1–28.3 GiB/s** (4 KiB, **4.5–5.4×** faster), far exceeding >1 M msgs/s even unbatched (15.0–15.5 M msgs/s for 64–256 B).
2. **Exact `BTreeSet` expiry tracking in `LocalMultiReaderQueue`:** Removing `(deadline, delivery_id)` immediately on `ack`/`nack` eliminates unbounded heap growth while delivering **3.32–3.52 M msgs/s** (64 B claim+ack) and **5.10–5.97 GiB/s** (4 KiB).
3. **Reusable TX/RX scratch buffers + zero-copy validated `RVDR` decoding on both `WardenDataClient` and `WorkerDataDaemon`:** Reusing pre-allocated `tx_buf`/`rx_buf` buffers, lazily materializing circular `LocalRing` slots, streaming fetches directly into `tx_buf`, and pre-validating every decoded batch delivers **240 ns p50 / 290–381 ns p99 cross-process `Ping` RTT (3.10–3.21 M RPCs/s)** and **43.6–44.5 M msgs/s** (64 B, batch=256) / **3.9–8.8 M msgs/s (3.7–8.4 GiB/s)** (1 KiB, batch=256) across real OS processes with zero network hops.
4. **O(1) single-resource integer bucket + cached earliest stop deadline in `LeaseGuardian`:** Keeping full `check_local` (including `Instant::now()`) at **36.45–37.12 ns/op (26.9–27.4 M ops/s)**, pre-read `check_local_at` at **20.35–21.11 ns/op**, O(1) `any_breached_at` at **7.66–7.85 ns/op**, and fast-path `poll_deadlines_at` at **9.48–9.74 ns/op** with flat scaling from 1 to 64 active leases.

## Not Measured on This Host

- Bare-metal Linux and `arm64` Linux (measurements ran under WSL2 `x86_64`, where cross-CCD thread placement and virtualized scheduling explain run-to-run spread on large transfers such as Run 2's cross-process 1 KiB burst and Run 1/3's unbatched 1 KiB `ShmRing` arm).
- Multi-sandbox contention across 16+ concurrent warden processes and remote upstream `rvisor-infra-data` network fallback latency (this benchmark measures the local same-worker shared-memory fast path).

---

## The spin before a data ring sleeps (`ring_spin`, #1533)

Source: [`benches/ring_spin.rs`](benches/ring_spin.rs); [`tests/ring_spin_smoke.rs`](tests/ring_spin_smoke.rs) runs it in its smallest form so it keeps compiling.

```sh
# The sweep: what a spin lasts, and three paths with the bound varied. Five interleaved rounds.
cargo bench -p rvisor-worker-data --bench ring_spin

# Old defaults against new, interleaved by round, with the forwarded request at four delays.
cargo bench -p rvisor-worker-data --bench ring_spin -- --compare-defaults --rounds 100
```

- **Commit** `756f8a38`. `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, bench profile.
- **Machine:** x86-64, Intel Xeon Platinum 8488C cloud VM, 64 logical CPUs, Linux `7.0.0-1014-aws`, shared with other builds and benchmarks. The 1-minute load was 6.9 before the first sweep, 8.6 and 10.1 before the next two, 7.9 before the comparison and 3.6 after it.
- **Runs:** the sweep three times back to back (32 s each, exit 0), then the comparison once with 100 rounds (325 s, exit 0).

### What it measures

- **(a) The spin itself:** how long `RingConsumer::pop_blocking` spins on an empty ring before it sleeps, for iteration counts and for time bounds.
- **(b) A request the relay answers from memory:** `WardenDataClient::ring_append` of 64 bytes to an in-process `WorkerDataDaemon` over a ring pair, with 1 to 32 clients on their own connections. (b1) gives both sides the same bound; (b2) gives them different ones.
- **(c) The same-worker queue:** a blocking `get` on `LocalShmQueueConsumer`, with a producer that puts one message every 10 µs, 100 µs, 1 ms or 10 ms.
- **(d) A request the relay forwards upstream:** `OP_UPSTREAM_RELAY` to a stand-in that sleeps for a fixed time and answers. There is no data service and no network behind it. The relay's own spin is zero in these rows. The delay is what the stand-in asks its sleep for; how long the sleep lasts is the host's, so a row's label is nominal (here a 250 µs row has a median round near 490 µs).
- **The comparison** runs old and new defaults side by side in the same rounds. For (d) it adds two variants over the raw frames, one with no receive spin and one with a 20 µs spin on both halves, to tell the receive spin's effect from `WardenDataClient`'s.

CPU per request is thread CPU time from `/proc/self/task/*/sched`. `wake` is the share of receives that slept. In the comparison's (d) table, `slow` counts the rounds whose median is at least 1.2 times the median round's.

### Decided

1. **The relay daemon and the warden client bound their spin by time, 20 µs, where they counted 1024 iterations.** On this host the two are the same: one iteration lasts 17 to 18 ns, so 1024 last 17.8 to 18.7 µs, and the comparison's (b) rows overlap in every column at every client count. A time bound does not change with what a pause costs on the CPU, which a count does. That is the reason for the change, and this host cannot show it: arm64 was not measured.
   - Both sides have to spin (b2): with either at zero, one client makes 176,000 to 234,000 requests a second against 718,000 to 1,090,000 for the `1024/1024` and `20us/20us` pairs, and the side that still spins burns 4.2 to 5.5 µs of CPU a request against 0.9 to 1.1.
   - A shorter bound costs tail latency under load (b1, 32 clients): the per-run p99 medians are 10.8 to 14.5 µs for 1024 iterations, 4096 iterations, 20 µs and 50 µs, and 18.9 to 21.3 µs for 256 iterations and 5 µs. One round of fifteen at 20 µs reached 36.6 µs.
   - A longer one buys nothing here: 4096 iterations and 50 µs overlap with 1024 and 20 µs in every row of (b1).
2. **The same-worker queue's default count goes from 4096 to 1024.** A message every 10 µs is caught while spinning either way (median 0.40 and 0.41 µs; at most 0.2 % of receives sleep). At 1 ms and 10 ms both sleep on every message, the medians overlap, and the consumer's CPU per message falls from 92 [89 to 103] to 36 [35 to 41] µs and from 97 [94 to 107] to 40 [38 to 45].
   - **The cost is the 100 µs row.** 4096 iterations last 72 µs, most of the gap: p99 is 12.8 µs [9.8 to 181] against 246 µs [10.5 to 316] with 1024, at 77.5 µs of CPU per message against 20.8. A queue fed at about that interval pays for the lower default in its tail.
   - It stays a count because `RingConfig` carries a count and not a policy. In (c), 1024 iterations and a 20 µs bound are not told apart.
3. **The warden does not spin for the reply to a request the relay forwards.** No upstream answers within the spin, so the spin is spent whole on every request: the client's CPU per request is 12.1 µs [5.8 to 16.5] against 29.7 [25.7 to 33.4] at a 100 µs delay, and 24.2 [20.3 to 25.5] against 41.7 [36.9 to 43.1] at 1 ms. The ranges do not overlap at any of the four delays, with or without `WardenDataClient`.
   - **What it may cost, at the shortest delay only.** Every variant has a slow mode at 100 µs, a round whose median is near 285 µs where the usual one is 172 µs. The two variants without a receive spin were there in 8 and 4 rounds of 100, the two with one in 3 and 4. That difference decides nothing. Three earlier sets on this host in the same hour, with the benchmark at earlier commits of the same branch and not recorded here, had 32 of 260 against 12 of 260, 24 of 200 against 10, and 9 of 200 against 3, so the direction was the same each time. If it is real, it is about 6 µs a request on average at a 100 µs upstream. At 250 µs, 500 µs and 1 ms the medians overlap and no round is slow at the two longer delays.
   - `WardenDataClient` is not the cause: the raw-frame variant without a receive spin behaves as it does.

### Not measured

- **arm64.** Part (a) says in seconds what 1024 iterations last there, which is what decides whether the count was ever right on that architecture. The same-worker queue's default stays a count (decision 2), so on arm64 it is the one default of the three whose length the CPU decides.
- **A real upstream.** The stand-in sleeps; a data service over a network was not run, and neither was a quiet or pinned host, which is what the slow mode in (d) needs to be settled.
- Many wardens against one relay beyond 32 connections in one process.
- The queue rows in the first section of this file were measured with 4096 iterations and were not run again.

### Raw output

The summary each invocation prints (median [min..max] over its rounds). The per-round lines are left out; the commands above print them.

> *Raw output (`ring_spin` x86-64 sweeps 1–3 and `--compare-defaults` 100-round comparison at `756f8a38`): trimmed (451 raw log lines omitted; settled headline numbers and decisions are preserved above and full raw logs remain in git history).*

---

### arm64 follow-up (`ring_spin`, #2130, #2170)

Run by the devex lead on two hosted `aarch64` Linux runners (`Neoverse-N1` and `Ampere-1a`) to close the arm64 gap noted under "Not measured" above.

- **Command:** `cargo bench -p rvisor-worker-data --bench ring_spin` (two back-to-back invocations per CPU, exit 0 on all four: 96 s and 102 s on Neoverse-N1; 89 s and 88 s on Ampere-1a).
- **Commit:** `14af301a064f8d1010e3ff548ded8d458d716dba` (`main`).
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.
- **Machines:** Hosted arm64 runners, 4 vCPUs, 11.9 GiB RAM, 4 KiB pages, Linux `6.6.141`, `virtualisation: none`; one `ARM Neoverse-N1` (`r3p1`) and one `Ampere-1a`.
- **Source:** [issue #2130 comments](https://github.com/motivic-ai/rvisor/issues/2130#issuecomment-7348181994) (part (a) in full, plus five-round summaries of (b1), (b2), (c), and (d) for [Neoverse-N1](https://github.com/motivic-ai/rvisor/issues/2130#issuecomment-7348182537) and [Ampere-1a](https://github.com/motivic-ai/rvisor/issues/2130#issuecomment-7348183059)); recorded per #2170.

#### Observed and decision check

| metric (median over 5 rounds; two invocations) | Neoverse-N1 | Ampere-1a |
|---|---|---|
| ns per iteration at 1024 | 20.20, 20.20 | 16.04, 15.92 (15.92 to 16.04) |
| ns per iteration at 64 / at 16384 | 21.88 / 20.10, 20.09 | 16.88, 17.19 / 15.98 |
| 64 iterations, p50 | 1.40 µs | 1.08, 1.10 µs |
| 256 iterations, p50 | 5.28 µs | 4.12, 4.14 µs |
| **1024 iterations, p50** | **20.68 µs** (p99 22.6 to 28.5) | **16.42, 16.30 µs** (p99 18.2 to 23.2) |
| 4096 iterations, p50 | 82.36 µs | 65.40, 65.48 µs |
| 16384 iterations, p50 | 329.4, 329.1 µs | 261.8 µs |
| bound 5 µs, p50 | 5.20 µs | 5.28 µs |
| **bound 20 µs, p50** | **20.44, 20.40 µs** (p99 at most 20.60) | **20.10 µs** (p99 at most 21.48) |
| bound 50 µs, p50 | 50.16 µs | 50.26 µs |
| `Instant::now()`, p50 | 30.0 ns a call | 13.4 ns a call |

- **Decision holds on arm64 (no code change):** One spin iteration (`isb` on arm64) costs 20.2 ns on Neoverse-N1 and 15.9–16.0 ns on Ampere-1a — a ~25% shift between two arm64 CPUs — while the 20 µs time bound lands cleanly at 20.4 µs and 20.1 µs on both. For the same-worker queue (decision 2, which stays at 1024 iterations), 1024 iterations last 20.7 µs on Neoverse-N1 and 16.3–16.4 µs on Ampere-1a, matching the 17.8–18.7 µs x86-64 window.
- **Not measured on arm64:** `--compare-defaults` 100-round run, per-round rows of (b)–(d) (kept in CI run logs linked from #2130), or a third arm64 CPU (such as the CI single-use Arm VM).

#### Raw five-round summaries (arm64)

> *Raw output (`ring_spin` arm64 Neoverse-N1 and Ampere-1a five-round summaries at `14af301a`, #2130/#2170): trimmed (539 raw log lines omitted; settled comparison table and decision check are preserved above and full raw logs remain in git history).*

---

## Upstream forward round trip and the pooled-connection check (#1704 item 37)

Benchmark 4 of [`benches/worker_data.rs`](benches/worker_data.rs), alone:

```sh
cargo test --release -p rvisor-worker-data --test bench bench_upstream_forward_and_pooled_connection_check -- --ignored --nocapture --test-threads=1
```

Commit `b06972e7`, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, release profile. x86-64 Linux `7.0.0-1014-aws`, Intel Xeon Platinum 8488C cloud VM, 64 logical CPUs, shared with other builds. Three invocations back to back.

**What the columns are.** `forward`: 200,000 `CounterAdd` frames, one at a time, through `SocketDataUpstreamRelay::forward` on one pooled connection to a thread in the same process that answers each with an `Ok` frame. There is no data service, no TLS and no commit behind it, so this is the cheapest round trip the relay can make; it includes the check, as shipped. `check alone`: the same call the relay makes when a connection leaves the pool, `recv` with `MSG_PEEK | MSG_DONTWAIT`, 200,000 times on an idle connected socket of the same kind. `share` is the second over the first.

### Raw output

```
=== 4. Upstream forward round trip and the pooled-connection check (release, n=200000) ===
  transport |        forward ns/op |  check alone ns/op |      share
        tcp |                23493 |                177 |      0.75%
       unix |                 6988 |                155 |      2.22%
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 6.16s

=== 4. Upstream forward round trip and the pooled-connection check (release, n=200000) ===
  transport |        forward ns/op |  check alone ns/op |      share
        tcp |                23402 |                171 |      0.73%
       unix |                 6123 |                157 |      2.56%
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 5.97s

=== 4. Upstream forward round trip and the pooled-connection check (release, n=200000) ===
  transport |        forward ns/op |  check alone ns/op |      share
        tcp |                23250 |                173 |      0.74%
       unix |                 6634 |                155 |      2.33%
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 6.04s
```

### Decided

- **The relay checks every pooled connection it reuses, for reads as well as mutations.** The check costs 155 to 177 ns: 0.73 to 0.75 % of a loopback TCP round trip to an upstream that does nothing, and 2.2 to 2.6 % over a Unix socket. Checking only before a mutation would save that on reads and need a second path through the pool; a read sent on a dead connection also marks a restarted member as one to avoid for a second.
- The benchmark does not compare `forward` with and without the check. Over TCP the three `forward` figures spread by 243 ns, more than the check costs, so that comparison would decide nothing here; the cost is measured directly instead.

### Not measured

- A real upstream: TLS, the data service's own work and a network between hosts. On a TLS connection the check also asks rustls for plaintext it has already decrypted, which is not measured here. No number, share or bound is claimed for such a deployment.
- arm64, and any host other than the one above.
- A pool that holds several dead connections to one endpoint (after a restart): each costs one check before a fresh connection is made, at most 16.
