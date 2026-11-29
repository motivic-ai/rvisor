# rvisor-warden-data benchmarks

## Guest data primitives: native Linux | runsc | rvisor (`guest_data_3col`)

### What it measures

One static musl x86-64 guest (`guest/data_guest.rs`) is built at bench start with
`rustc --target x86_64-unknown-linux-musl -C opt-level=3`, and the same ELF runs in every column.
Each guest run talks to a fresh `rvisor-infra-data` server process: `DataServer` plus an in-memory
`DataService`, the same construction as the `rvisor-infra-data` binary with `--durability memory`.
The bench starts it by re-executing itself as `__data-server <socket>`, on a Unix socket in a
fresh temp dir. The column order changes every trial; "Command" gives the orders the recorded
runs used.

Workloads, with 64 B values and messages and every reply checked by the guest:

- Dict: 2000 iterations of a `DictPut` followed by a `DictGet` of the same key, one request in
  flight, plus 10% warm-up. The p50/p99 per op come from chained `clock_gettime` stamps, so each sample includes
  one guest clock read. "Dict get mean, no clock" is a second loop of 2000 `DictGet`s timed as
  one block.
- Ring: 2000 `RingAppend` frames of 64 messages, with a sliding window of 8 frames in flight,
  then a `RingFetch` of the last batch, checked byte for byte.
- Queue: 1000 rounds of `QueuePut` 64 messages then `QueueGet` 64 (single_reader, auto-ack).
- guest clock_gettime: 1000 back-to-back `Instant::now()` calls. No data file is involved, so this
  row is the platform's trap cost alone.

Columns differ only in transport:

- native Linux: the guest connects to the server's Unix socket directly.
- runsc: the same, through `--host-uds=open`:
  `runsc --root=<fresh tmp> --rootless --network=none --ignore-cgroups --platform=systrap --host-uds=open do -quiet <guest> unix <socket> ...`
- rvisor: the guest opens `/run/rvisor/data`. That file is `rvisor_warden_data::DataFile`, a
  custom `FileOps` kind on a character-device node, and `open(2)` makes one host Unix-socket
  connection to the same server. The socket is non-blocking. A read or write that would block
  parks the task on the description's wait queue, offline for quiescence, the way a pipe does.
  The guest runs under `load_static_elf64` + `run_task_loop_with_services`, with a `Vfs` (MemFs
  root) and an `FdTable` and no network: the `rvisor-warden` binary has no file table yet.
  The rows are:
  - `SeccompTrapPlatform` (like-for-like with runsc systrap);
  - `PtracePlatform`;
  - `KvmPlatform`, labelled nested because KVM here runs nested under WSL2/Hyper-V.

### Command

```
timeout 1200 cargo bench -p rvisor-warden-data --bench guest_data_3col
```

The invocation was run 3 times back to back, for 9 trials per column.

The recorded runs used 3 trials per invocation, with one fixed order rotated by one place per
trial. All three invocations used the same orders: trial 1 was native, runsc, SeccompTrap, read
spin, Ptrace, KVM; trial 2 started at runsc; trial 3 started at SeccompTrap. So Ptrace and KVM
never ran first, and native ran directly before runsc in trials 1 and 3. Since then the bench
runs 5 trials per invocation (one per column). Each invocation draws its base order from a seed
that it prints (`GUEST_3COL_SEED` repeats it), so every column runs first once and the
neighbours change between invocations. That ordering has not been run yet.

### Environment

- Commit `48c2d13`, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, x86-64, Ubuntu 24.04 under WSL2, Linux
  6.18.58.1-microsoft-standard-WSL2. KVM is nested (WSL2/Hyper-V).
- The numbers are of `DataFile` at `48c2d13` and were not re-measured after the review fixes that
  followed. Those fixes change the hot path in two places. A read that fills the caller's buffer
  and clears `POLLIN` now re-registers the socket with epoll: one more host call per such read,
  plus a wake-thread wakeup. A blocking write the socket takes only in part now keeps the tail
  instead of returning a short count. The bench guest reads into the free space of its receive
  buffer (`fill` in `guest/data_guest.rs`), so a read fills that buffer only when more bytes are
  queued than fit. How often that happened in these runs was not counted.
- `runsc version release-20261123.2` (spec 1.2.1), `--platform=systrap`.
- The host was shared and overloaded: other agents were compiling throughout. The 1-minute load
  average was 108.9, 109.7 and 101.2 at the start of each invocation, on 32 hardware threads.

### Results (9 trials at `48c2d13`: median [min-max])

| metric | native Linux | runsc systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us) | 15.3 [14.4-17.0] | 90.1 [78.3-98.3] | 341 [57.6-414] | 74.8 [71.3-81.2] | 88.2 [77.5-91.1] |
| Dict put p99 (us) | 86 [58.2-508] | 3203 [344-5222] | 7736 [492-20228] | 353 [175-5636] | 399 [232-11114] |
| Dict get p50 (us) | 14.2 [13.0-15.9] | 86.5 [76.2-95.9] | 340 [55.1-407] | 72.2 [69.1-79.1] | 84.3 [74.4-88.0] |
| Dict get p99 (us) | 60.6 [48.7-1301] | 3600 [343-6155] | 6886 [466-23282] | 332 [158-6635] | 372 [238-11588] |
| Dict get mean, no clock (us) | 26.5 [14.9-46.4] | 180 [97.4-288] | 117 [45.0-1986] | 84.4 [61.4-458] | 99.0 [66.4-237] |
| Ring append (M msgs/s) | 3.00 [1.72-5.13] | 0.558 [0.267-1.17] | 0.413 [0.127-1.84] | 0.983 [0.226-1.39] | 1.19 [0.552-1.48] |
| Ring append (MiB/s) | 183 [105-313] | 34.1 [16.3-71.4] | 25.2 [7.73-112] | 60.0 [13.8-84.8] | 72.4 [33.7-90.4] |
| Queue put+get (M msgs/s) | 0.728 [0.372-1.59] | 0.212 [0.091-0.349] | 0.103 [0.021-0.387] | 0.305 [0.076-0.455] | 0.282 [0.172-0.364] |
| Queue put+get (MiB/s) | 44.5 [22.7-97.1] | 13.0 [5.56-21.3] | 6.29 [1.30-23.6] | 18.6 [4.66-27.8] | 17.2 [10.5-22.2] |
| guest clock_gettime (ns) | 21 [19-33] | 51975 [18193-74683] | 172128 [3734-502679] | 21610 [14051-147851] | 24339 [12596-59169] |

The cells are recomputed from the per-trial lines of all three invocations below. Each
invocation's own summary covers only its 3 trials.

### What it decides

At a load average of about 100 to 110 on 32 threads, the spreads decide little:

- **Native Linux against the sandboxed columns.** Spreads are disjoint, with native ahead, on
  these rows only:
  - Dict put p50 and Dict get p50, against every sandboxed column. Each of those samples includes
    one guest clock read, which costs 19-33 ns natively and microseconds in every sandboxed
    column, so these rows partly measure the clock.
  - Dict get mean (no clock), Ring append, and Queue put+get, against runsc and nested KVM.
  - Dict get mean (no clock) and Ring append, against Ptrace.
  - guest clock_gettime, against every sandboxed column.

  Every other native comparison overlaps. That includes every row against rvisor SeccompTrap
  except the two p50 rows and the clock row, and both p99 rows against every column.
- **rvisor against runsc systrap: not decided.** The spreads overlap on every row in every rvisor
  column.
- **Read spin: removed.** A bounded read spin (a blocking read retried the socket for 50 us before
  parking) was measured at `48c2d13` as a sixth column. It overlapped parking at once in every
  row, so it was removed. Its rows are left in the raw output below, as recorded, so the claim can
  be reproduced from that commit.
- **Hypothesis, not measured:** the SeccompTrap column's wide spreads come from the platform's
  own trap hand-off under host overload rather than from the data file. The only evidence here is
  the guest clock row, which involves no data file. It spans 3.7-503 us on SeccompTrap against
  14-148 us on Ptrace in the same runs, and those spreads overlap. Nothing in these runs measures
  the hand-off itself.

These numbers carry no "interim" status, and beyond the rows named above they decide nothing.
To settle the rvisor | runsc comparison, the same command has to be re-run on a quieter host.

### Earlier record: `WriteMode::Forward` over `Coalesce` (at `49cf18b`)

At `49cf18b`, `DataFile` was an `AttrOps` node, its reads blocked in the host `recv`, and it had
two write modes: `Forward`, which writes each guest `write` to the host socket at once, and
`Coalesce`, which buffered guest writes until the next read, poll or close. Across 9 trials under
a load of 33-50, Ring append was 3.57-7.30 M msgs/s for `Forward` and 1.53-2.38 for `Coalesce`,
disjoint in every invocation. Dict get without the clock had medians of 97 us and 137 us, with
spreads that overlapped slightly. `Forward` was kept as the simpler mode. `Coalesce` has since
been removed: with non-blocking I/O, its buffered writes would need the wake thread to flush them.
That run's raw output is in this file at commit `1f8b860`. Its column order was fixed and one
server process grew across all trials, so its rvisor | runsc numbers are superseded by the table
above, not confirmed by it.

### Not measured, and limits

- Scoping. The data file is a transparent pipe to whatever the socket serves. A guest can send any
  `RVDT` opcode, `ListObjects`, `DeleteObject` and the server-to-server sync opcodes included, to
  any namespace. The bench and tests use a private server per run. Before `DataFile::install` is
  wired into a warden that runs untrusted guests, the endpoint behind the socket must be
  per-sandbox and scoped (namespace pinned, opcode allowlist). That is a tracked roadmap step,
  not done here.
- The shared-memory path (`WardenDataClient` over `rvisor_ring::RingPair` to
  `rvisor-worker-data`). The worker daemon speaks `RVDR`, not `RVDT`, and has no
  `rvisor-infra-data` upstream, so the guest cannot reach this server through it. It has no
  runsc counterpart either, so the cell would stay empty.
- The `rvisor-warden` binary. The warden builds its `Kernel` with `vfs: None`, so the rvisor
  column runs in the test harness (`tests/support/guest_harness.rs`).
- A guest vDSO. The harness maps none, so `clock_gettime` traps in every rvisor row, and the
  p50/p99 rows include one clock read per sample.
- A quiet host, bare-metal KVM, `runsc --platform=kvm`, and arm64. The bench is x86-64 Linux only.

### Raw output

Each invocation below is the bench's stdout and stderr from the `=== Guest data` banner on, with
cargo's build lines left out. The first and last host lines are `/proc/loadavg`.

#### Invocation 1

```
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4839560 B)
server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket; a blocking read parks at once, or first retries for 50µs in the "read spin" column)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V
host load average at start: 108.87 84.96 70.82 131/1269 813077

trial 1 order: native Linux -> runsc --platform=systrap -> rvisor SeccompTrap -> rvisor SeccompTrap read spin -> rvisor Ptrace -> rvisor KVM (nested)
  trial 1 | native Linux                       | Dict put p50 (us)=15.188 | Dict put p99 (us)=69.160 | Dict get p50 (us)=13.796 | Dict get p99 (us)=49.043 | Dict get mean, no clock (us)=15.996 | Ring append (M msgs/s)=3.004 | Ring append (MiB/s)=183.350 | Queue put+get (M msgs/s)=1.477 | Queue put+get (MiB/s)=90.150 | guest clock_gettime (ns)=20.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=90.591 | Dict put p99 (us)=344.019 | Dict get p50 (us)=89.308 | Dict get p99 (us)=342.526 | Dict get mean, no clock (us)=100.276 | Ring append (M msgs/s)=1.170 | Ring append (MiB/s)=71.440 | Queue put+get (M msgs/s)=0.335 | Queue put+get (MiB/s)=20.440 | guest clock_gettime (ns)=37669.000
  trial 1 | rvisor SeccompTrap                 | Dict put p50 (us)=57.598 | Dict put p99 (us)=491.616 | Dict get p50 (us)=55.064 | Dict get p99 (us)=465.688 | Dict get mean, no clock (us)=108.335 | Ring append (M msgs/s)=1.563 | Ring append (MiB/s)=95.420 | Queue put+get (M msgs/s)=0.129 | Queue put+get (MiB/s)=7.860 | guest clock_gettime (ns)=3734.000
  trial 1 | rvisor SeccompTrap read spin       | Dict put p50 (us)=130.206 | Dict put p99 (us)=4274.423 | Dict get p50 (us)=117.051 | Dict get p99 (us)=4140.420 | Dict get mean, no clock (us)=213.727 | Ring append (M msgs/s)=1.013 | Ring append (MiB/s)=61.840 | Queue put+get (M msgs/s)=0.250 | Queue put+get (MiB/s)=15.260 | guest clock_gettime (ns)=16702.000
  trial 1 | rvisor Ptrace                      | Dict put p50 (us)=73.529 | Dict put p99 (us)=199.877 | Dict get p50 (us)=72.186 | Dict get p99 (us)=170.362 | Dict get mean, no clock (us)=67.727 | Ring append (M msgs/s)=1.231 | Ring append (MiB/s)=75.150 | Queue put+get (M msgs/s)=0.429 | Queue put+get (MiB/s)=26.200 | guest clock_gettime (ns)=19023.000
  trial 1 | rvisor KVM (nested)                | Dict put p50 (us)=77.547 | Dict put p99 (us)=232.359 | Dict get p50 (us)=74.390 | Dict get p99 (us)=238.489 | Dict get mean, no clock (us)=66.380 | Ring append (M msgs/s)=1.467 | Ring append (MiB/s)=89.570 | Queue put+get (M msgs/s)=0.364 | Queue put+get (MiB/s)=22.250 | guest clock_gettime (ns)=12596.000

trial 2 order: runsc --platform=systrap -> rvisor SeccompTrap -> rvisor SeccompTrap read spin -> rvisor Ptrace -> rvisor KVM (nested) -> native Linux
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=93.998 | Dict put p99 (us)=1200.264 | Dict get p50 (us)=90.030 | Dict get p99 (us)=1208.499 | Dict get mean, no clock (us)=97.411 | Ring append (M msgs/s)=1.085 | Ring append (MiB/s)=66.210 | Queue put+get (M msgs/s)=0.212 | Queue put+get (MiB/s)=12.960 | guest clock_gettime (ns)=41748.000
  trial 2 | rvisor SeccompTrap                 | Dict put p50 (us)=362.364 | Dict put p99 (us)=3162.766 | Dict get p50 (us)=357.554 | Dict get p99 (us)=3316.346 | Dict get mean, no clock (us)=69.487 | Ring append (M msgs/s)=1.248 | Ring append (MiB/s)=76.200 | Queue put+get (M msgs/s)=0.387 | Queue put+get (MiB/s)=23.630 | guest clock_gettime (ns)=181874.000
  trial 2 | rvisor SeccompTrap read spin       | Dict put p50 (us)=387.020 | Dict put p99 (us)=2715.533 | Dict get p50 (us)=386.880 | Dict get p99 (us)=2501.208 | Dict get mean, no clock (us)=196.199 | Ring append (M msgs/s)=0.371 | Ring append (MiB/s)=22.670 | Queue put+get (M msgs/s)=0.132 | Queue put+get (MiB/s)=8.060 | guest clock_gettime (ns)=146895.000
  trial 2 | rvisor Ptrace                      | Dict put p50 (us)=74.059 | Dict put p99 (us)=274.929 | Dict get p50 (us)=72.106 | Dict get p99 (us)=265.240 | Dict get mean, no clock (us)=84.362 | Ring append (M msgs/s)=1.390 | Ring append (MiB/s)=84.830 | Queue put+get (M msgs/s)=0.279 | Queue put+get (MiB/s)=17.030 | guest clock_gettime (ns)=25364.000
  trial 2 | rvisor KVM (nested)                | Dict put p50 (us)=88.757 | Dict put p99 (us)=3471.588 | Dict get p50 (us)=86.213 | Dict get p99 (us)=1143.677 | Dict get mean, no clock (us)=98.956 | Ring append (M msgs/s)=1.211 | Ring append (MiB/s)=73.940 | Queue put+get (M msgs/s)=0.330 | Queue put+get (MiB/s)=20.140 | guest clock_gettime (ns)=21027.000
  trial 2 | native Linux                       | Dict put p50 (us)=15.760 | Dict put p99 (us)=59.272 | Dict get p50 (us)=14.287 | Dict get p99 (us)=50.195 | Dict get mean, no clock (us)=15.928 | Ring append (M msgs/s)=2.898 | Ring append (MiB/s)=176.890 | Queue put+get (M msgs/s)=0.668 | Queue put+get (MiB/s)=40.770 | guest clock_gettime (ns)=19.000

trial 3 order: rvisor SeccompTrap -> rvisor SeccompTrap read spin -> rvisor Ptrace -> rvisor KVM (nested) -> native Linux -> runsc --platform=systrap
  trial 3 | rvisor SeccompTrap                 | Dict put p50 (us)=313.572 | Dict put p99 (us)=10264.729 | Dict get p50 (us)=317.980 | Dict get p99 (us)=6885.569 | Dict get mean, no clock (us)=44.963 | Ring append (M msgs/s)=1.837 | Ring append (MiB/s)=112.120 | Queue put+get (M msgs/s)=0.021 | Queue put+get (MiB/s)=1.300 | guest clock_gettime (ns)=37678.000
  trial 3 | rvisor SeccompTrap read spin       | Dict put p50 (us)=379.536 | Dict put p99 (us)=4325.750 | Dict get p50 (us)=376.831 | Dict get p99 (us)=4596.520 | Dict get mean, no clock (us)=127.070 | Ring append (M msgs/s)=3.023 | Ring append (MiB/s)=184.510 | Queue put+get (M msgs/s)=0.082 | Queue put+get (MiB/s)=5.010 | guest clock_gettime (ns)=69073.000
  trial 3 | rvisor Ptrace                      | Dict put p50 (us)=78.428 | Dict put p99 (us)=352.434 | Dict get p50 (us)=75.823 | Dict get p99 (us)=331.641 | Dict get mean, no clock (us)=68.485 | Ring append (M msgs/s)=0.983 | Ring append (MiB/s)=59.990 | Queue put+get (M msgs/s)=0.381 | Queue put+get (MiB/s)=23.280 | guest clock_gettime (ns)=21092.000
  trial 3 | rvisor KVM (nested)                | Dict put p50 (us)=91.132 | Dict put p99 (us)=323.901 | Dict get p50 (us)=87.986 | Dict get p99 (us)=324.416 | Dict get mean, no clock (us)=86.480 | Ring append (M msgs/s)=1.482 | Ring append (MiB/s)=90.430 | Queue put+get (M msgs/s)=0.330 | Queue put+get (MiB/s)=20.140 | guest clock_gettime (ns)=17375.000
  trial 3 | native Linux                       | Dict put p50 (us)=16.592 | Dict put p99 (us)=134.264 | Dict get p50 (us)=15.089 | Dict get p99 (us)=139.433 | Dict get mean, no clock (us)=14.911 | Ring append (M msgs/s)=4.064 | Ring append (MiB/s)=248.060 | Queue put+get (M msgs/s)=1.496 | Queue put+get (MiB/s)=91.300 | guest clock_gettime (ns)=32.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=90.000 | Dict put p99 (us)=1761.393 | Dict get p50 (us)=86.493 | Dict get p99 (us)=994.646 | Dict get mean, no clock (us)=101.169 | Ring append (M msgs/s)=1.145 | Ring append (MiB/s)=69.900 | Queue put+get (M msgs/s)=0.346 | Queue put+get (MiB/s)=21.130 | guest clock_gettime (ns)=46459.000

=== Summary: median [min-max] over 3 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap | rvisor SeccompTrap read spin | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|---|
| Dict put p50 (us)          | 15.760 [15.188-16.592] | 90.591 [90.000-93.998] | 313.572 [57.598-362.364] | 379.536 [130.206-387.020] | 74.059 [73.529-78.428] | 88.757 [77.547-91.132] |
| Dict put p99 (us)          | 69.160 [59.272-134.264] | 1200.264 [344.019-1761.393] | 3162.766 [491.616-10264.729] | 4274.423 [2715.533-4325.750] | 274.929 [199.877-352.434] | 323.901 [232.359-3471.588] |
| Dict get p50 (us)          | 14.287 [13.796-15.089] | 89.308 [86.493-90.030] | 317.980 [55.064-357.554] | 376.831 [117.051-386.880] | 72.186 [72.106-75.823] | 86.213 [74.390-87.986] |
| Dict get p99 (us)          | 50.195 [49.043-139.433] | 994.646 [342.526-1208.499] | 3316.346 [465.688-6885.569] | 4140.420 [2501.208-4596.520] | 265.240 [170.362-331.641] | 324.416 [238.489-1143.677] |
| Dict get mean, no clock (us) | 15.928 [14.911-15.996] | 100.276 [97.411-101.169] | 69.487 [44.963-108.335] | 196.199 [127.070-213.727] | 68.485 [67.727-84.362] | 86.480 [66.380-98.956] |
| Ring append (M msgs/s)     | 3.004 [2.898-4.064] | 1.145 [1.085-1.170] | 1.563 [1.248-1.837] | 1.013 [0.371-3.023] | 1.231 [0.983-1.390] | 1.467 [1.211-1.482] |
| Ring append (MiB/s)        | 183.350 [176.890-248.060] | 69.900 [66.210-71.440] | 95.420 [76.200-112.120] | 61.840 [22.670-184.510] | 75.150 [59.990-84.830] | 89.570 [73.940-90.430] |
| Queue put+get (M msgs/s)   | 1.477 [0.668-1.496] | 0.335 [0.212-0.346] | 0.129 [0.021-0.387] | 0.132 [0.082-0.250] | 0.381 [0.279-0.429] | 0.330 [0.330-0.364] |
| Queue put+get (MiB/s)      | 90.150 [40.770-91.300] | 20.440 [12.960-21.130] | 7.860 [1.300-23.630] | 8.060 [5.010-15.260] | 23.280 [17.030-26.200] | 20.140 [20.140-22.250] |
| guest clock_gettime (ns)   | 20.000 [19.000-32.000] | 41748.000 [37669.000-46459.000] | 37678.000 [3734.000-181874.000] | 69073.000 [16702.000-146895.000] | 21092.000 [19023.000-25364.000] | 17375.000 [12596.000-21027.000] |
host load average at end: 108.55 87.14 71.99 75/1204 849158
```

#### Invocation 2

```
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4839560 B)
server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket; a blocking read parks at once, or first retries for 50µs in the "read spin" column)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V
host load average at start: 109.71 87.73 72.27 121/1379 852732

trial 1 order: native Linux -> runsc --platform=systrap -> rvisor SeccompTrap -> rvisor SeccompTrap read spin -> rvisor Ptrace -> rvisor KVM (nested)
  trial 1 | native Linux                       | Dict put p50 (us)=15.318 | Dict put p99 (us)=508.449 | Dict get p50 (us)=14.197 | Dict get p99 (us)=365.129 | Dict get mean, no clock (us)=32.479 | Ring append (M msgs/s)=3.342 | Ring append (MiB/s)=204.000 | Queue put+get (M msgs/s)=0.728 | Queue put+get (MiB/s)=44.460 | guest clock_gettime (ns)=21.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=86.353 | Dict put p99 (us)=3203.162 | Dict get p50 (us)=82.326 | Dict get p99 (us)=3600.281 | Dict get mean, no clock (us)=180.087 | Ring append (M msgs/s)=0.558 | Ring append (MiB/s)=34.060 | Queue put+get (M msgs/s)=0.161 | Queue put+get (MiB/s)=9.820 | guest clock_gettime (ns)=59180.000
  trial 1 | rvisor SeccompTrap                 | Dict put p50 (us)=59.702 | Dict put p99 (us)=3119.414 | Dict get p50 (us)=56.927 | Dict get p99 (us)=4037.607 | Dict get mean, no clock (us)=116.832 | Ring append (M msgs/s)=0.413 | Ring append (MiB/s)=25.190 | Queue put+get (M msgs/s)=0.104 | Queue put+get (MiB/s)=6.330 | guest clock_gettime (ns)=172769.000
  trial 1 | rvisor SeccompTrap read spin       | Dict put p50 (us)=386.219 | Dict put p99 (us)=5272.341 | Dict get p50 (us)=383.854 | Dict get p99 (us)=4672.866 | Dict get mean, no clock (us)=449.547 | Ring append (M msgs/s)=0.520 | Ring append (MiB/s)=31.760 | Queue put+get (M msgs/s)=0.048 | Queue put+get (MiB/s)=2.930 | guest clock_gettime (ns)=133793.000
  trial 1 | rvisor Ptrace                      | Dict put p50 (us)=75.352 | Dict put p99 (us)=1334.297 | Dict get p50 (us)=72.998 | Dict get p99 (us)=540.600 | Dict get mean, no clock (us)=130.388 | Ring append (M msgs/s)=0.474 | Ring append (MiB/s)=28.930 | Queue put+get (M msgs/s)=0.188 | Queue put+get (MiB/s)=11.470 | guest clock_gettime (ns)=53738.000
  trial 1 | rvisor KVM (nested)                | Dict put p50 (us)=86.293 | Dict put p99 (us)=3743.604 | Dict get p50 (us)=83.608 | Dict get p99 (us)=3749.724 | Dict get mean, no clock (us)=236.888 | Ring append (M msgs/s)=0.552 | Ring append (MiB/s)=33.700 | Queue put+get (M msgs/s)=0.242 | Queue put+get (MiB/s)=14.790 | guest clock_gettime (ns)=24339.000

trial 2 order: runsc --platform=systrap -> rvisor SeccompTrap -> rvisor SeccompTrap read spin -> rvisor Ptrace -> rvisor KVM (nested) -> native Linux
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=88.487 | Dict put p99 (us)=5222.212 | Dict get p50 (us)=83.067 | Dict get p99 (us)=6154.730 | Dict get mean, no clock (us)=213.133 | Ring append (M msgs/s)=0.435 | Ring append (MiB/s)=26.580 | Queue put+get (M msgs/s)=0.220 | Queue put+get (MiB/s)=13.440 | guest clock_gettime (ns)=72136.000
  trial 2 | rvisor SeccompTrap                 | Dict put p50 (us)=68.469 | Dict put p99 (us)=19902.503 | Dict get p50 (us)=64.371 | Dict get p99 (us)=19490.602 | Dict get mean, no clock (us)=1062.737 | Ring append (M msgs/s)=0.155 | Ring append (MiB/s)=9.480 | Queue put+get (M msgs/s)=0.077 | Queue put+get (MiB/s)=4.720 | guest clock_gettime (ns)=172128.000
  trial 2 | rvisor SeccompTrap read spin       | Dict put p50 (us)=384.766 | Dict put p99 (us)=5038.645 | Dict get p50 (us)=379.035 | Dict get p99 (us)=4963.574 | Dict get mean, no clock (us)=394.433 | Ring append (M msgs/s)=0.385 | Ring append (MiB/s)=23.480 | Queue put+get (M msgs/s)=0.104 | Queue put+get (MiB/s)=6.360 | guest clock_gettime (ns)=197105.000
  trial 2 | rvisor Ptrace                      | Dict put p50 (us)=71.285 | Dict put p99 (us)=369.828 | Dict get p50 (us)=69.121 | Dict get p99 (us)=229.553 | Dict get mean, no clock (us)=115.981 | Ring append (M msgs/s)=0.564 | Ring append (MiB/s)=34.430 | Queue put+get (M msgs/s)=0.454 | Queue put+get (MiB/s)=27.690 | guest clock_gettime (ns)=21610.000
  trial 2 | rvisor KVM (nested)                | Dict put p50 (us)=85.852 | Dict put p99 (us)=11114.356 | Dict get p50 (us)=82.265 | Dict get p99 (us)=11588.340 | Dict get mean, no clock (us)=103.594 | Ring append (M msgs/s)=1.139 | Ring append (MiB/s)=69.510 | Queue put+get (M msgs/s)=0.172 | Queue put+get (MiB/s)=10.520 | guest clock_gettime (ns)=25024.000
  trial 2 | native Linux                       | Dict put p50 (us)=14.428 | Dict put p99 (us)=58.200 | Dict get p50 (us)=13.035 | Dict get p99 (us)=48.672 | Dict get mean, no clock (us)=15.233 | Ring append (M msgs/s)=4.514 | Ring append (MiB/s)=275.520 | Queue put+get (M msgs/s)=1.592 | Queue put+get (MiB/s)=97.140 | guest clock_gettime (ns)=33.000

trial 3 order: rvisor SeccompTrap -> rvisor SeccompTrap read spin -> rvisor Ptrace -> rvisor KVM (nested) -> native Linux -> runsc --platform=systrap
  trial 3 | rvisor SeccompTrap                 | Dict put p50 (us)=340.713 | Dict put p99 (us)=20227.567 | Dict get p50 (us)=340.012 | Dict get p99 (us)=23282.451 | Dict get mean, no clock (us)=171.174 | Ring append (M msgs/s)=0.348 | Ring append (MiB/s)=21.240 | Queue put+get (M msgs/s)=0.079 | Queue put+get (MiB/s)=4.820 | guest clock_gettime (ns)=502679.000
  trial 3 | rvisor SeccompTrap read spin       | Dict put p50 (us)=220.596 | Dict put p99 (us)=3588.639 | Dict get p50 (us)=213.483 | Dict get p99 (us)=3131.457 | Dict get mean, no clock (us)=345.165 | Ring append (M msgs/s)=0.210 | Ring append (MiB/s)=12.840 | Queue put+get (M msgs/s)=0.058 | Queue put+get (MiB/s)=3.570 | guest clock_gettime (ns)=3747.000
  trial 3 | rvisor Ptrace                      | Dict put p50 (us)=74.831 | Dict put p99 (us)=1824.861 | Dict get p50 (us)=71.155 | Dict get p99 (us)=528.477 | Dict get mean, no clock (us)=92.543 | Ring append (M msgs/s)=0.845 | Ring append (MiB/s)=51.550 | Queue put+get (M msgs/s)=0.199 | Queue put+get (MiB/s)=12.130 | guest clock_gettime (ns)=147851.000
  trial 3 | rvisor KVM (nested)                | Dict put p50 (us)=88.517 | Dict put p99 (us)=2978.378 | Dict get p50 (us)=85.220 | Dict get p99 (us)=1320.271 | Dict get mean, no clock (us)=86.844 | Ring append (M msgs/s)=0.747 | Ring append (MiB/s)=45.600 | Queue put+get (M msgs/s)=0.233 | Queue put+get (MiB/s)=14.230 | guest clock_gettime (ns)=42465.000
  trial 3 | native Linux                       | Dict put p50 (us)=17.002 | Dict put p99 (us)=157.848 | Dict get p50 (us)=15.900 | Dict get p99 (us)=1300.503 | Dict get mean, no clock (us)=46.448 | Ring append (M msgs/s)=1.973 | Ring append (MiB/s)=120.430 | Queue put+get (M msgs/s)=0.507 | Queue put+get (MiB/s)=30.950 | guest clock_gettime (ns)=19.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=98.325 | Dict put p99 (us)=1821.767 | Dict get p50 (us)=95.861 | Dict get p99 (us)=1677.114 | Dict get mean, no clock (us)=209.551 | Ring append (M msgs/s)=0.508 | Ring append (MiB/s)=31.000 | Queue put+get (M msgs/s)=0.349 | Queue put+get (MiB/s)=21.280 | guest clock_gettime (ns)=51975.000

=== Summary: median [min-max] over 3 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap | rvisor SeccompTrap read spin | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|---|
| Dict put p50 (us)          | 15.318 [14.428-17.002] | 88.487 [86.353-98.325] | 68.469 [59.702-340.713] | 384.766 [220.596-386.219] | 74.831 [71.285-75.352] | 86.293 [85.852-88.517] |
| Dict put p99 (us)          | 157.848 [58.200-508.449] | 3203.162 [1821.767-5222.212] | 19902.503 [3119.414-20227.567] | 5038.645 [3588.639-5272.341] | 1334.297 [369.828-1824.861] | 3743.604 [2978.378-11114.356] |
| Dict get p50 (us)          | 14.197 [13.035-15.900] | 83.067 [82.326-95.861] | 64.371 [56.927-340.012] | 379.035 [213.483-383.854] | 71.155 [69.121-72.998] | 83.608 [82.265-85.220] |
| Dict get p99 (us)          | 365.129 [48.672-1300.503] | 3600.281 [1677.114-6154.730] | 19490.602 [4037.607-23282.451] | 4672.866 [3131.457-4963.574] | 528.477 [229.553-540.600] | 3749.724 [1320.271-11588.340] |
| Dict get mean, no clock (us) | 32.479 [15.233-46.448] | 209.551 [180.087-213.133] | 171.174 [116.832-1062.737] | 394.433 [345.165-449.547] | 115.981 [92.543-130.388] | 103.594 [86.844-236.888] |
| Ring append (M msgs/s)     | 3.342 [1.973-4.514] | 0.508 [0.435-0.558] | 0.348 [0.155-0.413] | 0.385 [0.210-0.520] | 0.564 [0.474-0.845] | 0.747 [0.552-1.139] |
| Ring append (MiB/s)        | 204.000 [120.430-275.520] | 31.000 [26.580-34.060] | 21.240 [9.480-25.190] | 23.480 [12.840-31.760] | 34.430 [28.930-51.550] | 45.600 [33.700-69.510] |
| Queue put+get (M msgs/s)   | 0.728 [0.507-1.592] | 0.220 [0.161-0.349] | 0.079 [0.077-0.104] | 0.058 [0.048-0.104] | 0.199 [0.188-0.454] | 0.233 [0.172-0.242] |
| Queue put+get (MiB/s)      | 44.460 [30.950-97.140] | 13.440 [9.820-21.280] | 4.820 [4.720-6.330] | 3.570 [2.930-6.360] | 12.130 [11.470-27.690] | 14.230 [10.520-14.790] |
| guest clock_gettime (ns)   | 21.000 [19.000-33.000] | 59180.000 [51975.000-72136.000] | 172769.000 [172128.000-502679.000] | 133793.000 [3747.000-197105.000] | 53738.000 [21610.000-147851.000] | 25024.000 [24339.000-42465.000] |
host load average at end: 101.21 88.99 73.52 48/991 905208
```

#### Invocation 3

```
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4839560 B)
server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket; a blocking read parks at once, or first retries for 50µs in the "read spin" column)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V
host load average at start: 101.21 88.99 73.52 58/1032 909191

trial 1 order: native Linux -> runsc --platform=systrap -> rvisor SeccompTrap -> rvisor SeccompTrap read spin -> rvisor Ptrace -> rvisor KVM (nested)
  trial 1 | native Linux                       | Dict put p50 (us)=14.828 | Dict put p99 (us)=68.159 | Dict get p50 (us)=13.115 | Dict get p99 (us)=58.700 | Dict get mean, no clock (us)=26.461 | Ring append (M msgs/s)=5.127 | Ring append (MiB/s)=312.930 | Queue put+get (M msgs/s)=1.496 | Queue put+get (MiB/s)=91.330 | guest clock_gettime (ns)=21.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=90.120 | Dict put p99 (us)=4945.098 | Dict get p50 (us)=85.992 | Dict get p99 (us)=4511.911 | Dict get mean, no clock (us)=281.012 | Ring append (M msgs/s)=0.292 | Ring append (MiB/s)=17.830 | Queue put+get (M msgs/s)=0.091 | Queue put+get (MiB/s)=5.560 | guest clock_gettime (ns)=74683.000
  trial 1 | rvisor SeccompTrap                 | Dict put p50 (us)=414.071 | Dict put p99 (us)=19362.966 | Dict get p50 (us)=407.228 | Dict get p99 (us)=15986.065 | Dict get mean, no clock (us)=1985.563 | Ring append (M msgs/s)=0.357 | Ring append (MiB/s)=21.820 | Queue put+get (M msgs/s)=0.103 | Queue put+get (MiB/s)=6.290 | guest clock_gettime (ns)=169873.000
  trial 1 | rvisor SeccompTrap read spin       | Dict put p50 (us)=363.886 | Dict put p99 (us)=23404.127 | Dict get p50 (us)=360.831 | Dict get p99 (us)=27905.826 | Dict get mean, no clock (us)=103.033 | Ring append (M msgs/s)=3.449 | Ring append (MiB/s)=210.510 | Queue put+get (M msgs/s)=0.263 | Queue put+get (MiB/s)=16.070 | guest clock_gettime (ns)=352937.000
  trial 1 | rvisor Ptrace                      | Dict put p50 (us)=76.034 | Dict put p99 (us)=5635.887 | Dict get p50 (us)=73.028 | Dict get p99 (us)=6635.446 | Dict get mean, no clock (us)=458.416 | Ring append (M msgs/s)=0.226 | Ring append (MiB/s)=13.790 | Queue put+get (M msgs/s)=0.076 | Queue put+get (MiB/s)=4.660 | guest clock_gettime (ns)=52561.000
  trial 1 | rvisor KVM (nested)                | Dict put p50 (us)=88.166 | Dict put p99 (us)=381.680 | Dict get p50 (us)=84.269 | Dict get p99 (us)=357.875 | Dict get mean, no clock (us)=82.951 | Ring append (M msgs/s)=1.186 | Ring append (MiB/s)=72.370 | Queue put+get (M msgs/s)=0.250 | Queue put+get (MiB/s)=15.250 | guest clock_gettime (ns)=59169.000

trial 2 order: runsc --platform=systrap -> rvisor SeccompTrap -> rvisor SeccompTrap read spin -> rvisor Ptrace -> rvisor KVM (nested) -> native Linux
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=93.807 | Dict put p99 (us)=4530.766 | Dict get p50 (us)=90.942 | Dict get p99 (us)=5548.496 | Dict get mean, no clock (us)=287.975 | Ring append (M msgs/s)=0.267 | Ring append (MiB/s)=16.290 | Queue put+get (M msgs/s)=0.176 | Queue put+get (MiB/s)=10.760 | guest clock_gettime (ns)=18193.000
  trial 2 | rvisor SeccompTrap                 | Dict put p50 (us)=393.131 | Dict put p99 (us)=4706.578 | Dict get p50 (us)=390.898 | Dict get p99 (us)=5985.857 | Dict get mean, no clock (us)=63.371 | Ring append (M msgs/s)=1.046 | Ring append (MiB/s)=63.860 | Queue put+get (M msgs/s)=0.252 | Queue put+get (MiB/s)=15.400 | guest clock_gettime (ns)=123658.000
  trial 2 | rvisor SeccompTrap read spin       | Dict put p50 (us)=57.899 | Dict put p99 (us)=5037.152 | Dict get p50 (us)=53.531 | Dict get p99 (us)=5577.621 | Dict get mean, no clock (us)=127.622 | Ring append (M msgs/s)=1.124 | Ring append (MiB/s)=68.620 | Queue put+get (M msgs/s)=0.146 | Queue put+get (MiB/s)=8.910 | guest clock_gettime (ns)=191916.000
  trial 2 | rvisor Ptrace                      | Dict put p50 (us)=81.213 | Dict put p99 (us)=352.795 | Dict get p50 (us)=79.119 | Dict get p99 (us)=439.940 | Dict get mean, no clock (us)=72.414 | Ring append (M msgs/s)=1.200 | Ring append (MiB/s)=73.230 | Queue put+get (M msgs/s)=0.305 | Queue put+get (MiB/s)=18.630 | guest clock_gettime (ns)=20675.000
  trial 2 | rvisor KVM (nested)                | Dict put p50 (us)=89.780 | Dict put p99 (us)=399.203 | Dict get p50 (us)=86.543 | Dict get p99 (us)=372.312 | Dict get mean, no clock (us)=103.927 | Ring append (M msgs/s)=1.277 | Ring append (MiB/s)=77.960 | Queue put+get (M msgs/s)=0.282 | Queue put+get (MiB/s)=17.230 | guest clock_gettime (ns)=30569.000
  trial 2 | native Linux                       | Dict put p50 (us)=15.128 | Dict put p99 (us)=85.982 | Dict get p50 (us)=13.626 | Dict get p99 (us)=60.554 | Dict get mean, no clock (us)=42.457 | Ring append (M msgs/s)=2.021 | Ring append (MiB/s)=123.350 | Queue put+get (M msgs/s)=0.564 | Queue put+get (MiB/s)=34.430 | guest clock_gettime (ns)=24.000

trial 3 order: rvisor SeccompTrap -> rvisor SeccompTrap read spin -> rvisor Ptrace -> rvisor KVM (nested) -> native Linux -> runsc --platform=systrap
  trial 3 | rvisor SeccompTrap                 | Dict put p50 (us)=405.695 | Dict put p99 (us)=7736.423 | Dict get p50 (us)=399.774 | Dict get p99 (us)=6977.282 | Dict get mean, no clock (us)=428.649 | Ring append (M msgs/s)=0.127 | Ring append (MiB/s)=7.730 | Queue put+get (M msgs/s)=0.029 | Queue put+get (MiB/s)=1.750 | guest clock_gettime (ns)=174620.000
  trial 3 | rvisor SeccompTrap read spin       | Dict put p50 (us)=197.032 | Dict put p99 (us)=7212.355 | Dict get p50 (us)=187.062 | Dict get p99 (us)=6680.221 | Dict get mean, no clock (us)=337.524 | Ring append (M msgs/s)=0.370 | Ring append (MiB/s)=22.560 | Queue put+get (M msgs/s)=0.082 | Queue put+get (MiB/s)=5.000 | guest clock_gettime (ns)=154620.000
  trial 3 | rvisor Ptrace                      | Dict put p50 (us)=71.736 | Dict put p99 (us)=175.476 | Dict get p50 (us)=69.782 | Dict get p99 (us)=157.637 | Dict get mean, no clock (us)=61.407 | Ring append (M msgs/s)=1.327 | Ring append (MiB/s)=81.010 | Queue put+get (M msgs/s)=0.455 | Queue put+get (MiB/s)=27.800 | guest clock_gettime (ns)=14051.000
  trial 3 | rvisor KVM (nested)                | Dict put p50 (us)=86.904 | Dict put p99 (us)=381.179 | Dict get p50 (us)=83.377 | Dict get p99 (us)=319.252 | Dict get mean, no clock (us)=100.554 | Ring append (M msgs/s)=1.061 | Ring append (MiB/s)=64.770 | Queue put+get (M msgs/s)=0.290 | Queue put+get (MiB/s)=17.670 | guest clock_gettime (ns)=15787.000
  trial 3 | native Linux                       | Dict put p50 (us)=16.190 | Dict put p99 (us)=225.526 | Dict get p50 (us)=14.838 | Dict get p99 (us)=69.111 | Dict get mean, no clock (us)=42.989 | Ring append (M msgs/s)=1.719 | Ring append (MiB/s)=104.910 | Queue put+get (M msgs/s)=0.372 | Queue put+get (MiB/s)=22.680 | guest clock_gettime (ns)=19.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=78.268 | Dict put p99 (us)=3918.061 | Dict get p50 (us)=76.174 | Dict get p99 (us)=5086.945 | Dict get mean, no clock (us)=142.100 | Ring append (M msgs/s)=0.700 | Ring append (MiB/s)=42.710 | Queue put+get (M msgs/s)=0.144 | Queue put+get (MiB/s)=8.790 | guest clock_gettime (ns)=52240.000

=== Summary: median [min-max] over 3 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap | rvisor SeccompTrap read spin | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|---|
| Dict put p50 (us)          | 15.128 [14.828-16.190] | 90.120 [78.268-93.807] | 405.695 [393.131-414.071] | 197.032 [57.899-363.886] | 76.034 [71.736-81.213] | 88.166 [86.904-89.780] |
| Dict put p99 (us)          | 85.982 [68.159-225.526] | 4530.766 [3918.061-4945.098] | 7736.423 [4706.578-19362.966] | 7212.355 [5037.152-23404.127] | 352.795 [175.476-5635.887] | 381.680 [381.179-399.203] |
| Dict get p50 (us)          | 13.626 [13.115-14.838] | 85.992 [76.174-90.942] | 399.774 [390.898-407.228] | 187.062 [53.531-360.831] | 73.028 [69.782-79.119] | 84.269 [83.377-86.543] |
| Dict get p99 (us)          | 60.554 [58.700-69.111] | 5086.945 [4511.911-5548.496] | 6977.282 [5985.857-15986.065] | 6680.221 [5577.621-27905.826] | 439.940 [157.637-6635.446] | 357.875 [319.252-372.312] |
| Dict get mean, no clock (us) | 42.457 [26.461-42.989] | 281.012 [142.100-287.975] | 428.649 [63.371-1985.563] | 127.622 [103.033-337.524] | 72.414 [61.407-458.416] | 100.554 [82.951-103.927] |
| Ring append (M msgs/s)     | 2.021 [1.719-5.127] | 0.292 [0.267-0.700] | 0.357 [0.127-1.046] | 1.124 [0.370-3.449] | 1.200 [0.226-1.327] | 1.186 [1.061-1.277] |
| Ring append (MiB/s)        | 123.350 [104.910-312.930] | 17.830 [16.290-42.710] | 21.820 [7.730-63.860] | 68.620 [22.560-210.510] | 73.230 [13.790-81.010] | 72.370 [64.770-77.960] |
| Queue put+get (M msgs/s)   | 0.564 [0.372-1.496] | 0.144 [0.091-0.176] | 0.103 [0.029-0.252] | 0.146 [0.082-0.263] | 0.305 [0.076-0.455] | 0.282 [0.250-0.290] |
| Queue put+get (MiB/s)      | 34.430 [22.680-91.330] | 8.790 [5.560-10.760] | 6.290 [1.750-15.400] | 8.910 [5.000-16.070] | 18.630 [4.660-27.800] | 17.230 [15.250-17.670] |
| guest clock_gettime (ns)   | 21.000 [19.000-24.000] | 52240.000 [18193.000-74683.000] | 169873.000 [123658.000-174620.000] | 191916.000 [154620.000-352937.000] | 20675.000 [14051.000-52561.000] | 30569.000 [15787.000-59169.000] |
host load average at end: 101.32 91.33 75.22 120/1245 983249
```
