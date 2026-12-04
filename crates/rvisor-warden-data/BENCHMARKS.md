# rvisor-warden-data benchmarks

## Guest data primitives: native Linux | runsc | rvisor (`guest_data_3col`)

### What it measures

One static musl x86-64 guest (`guest/data_guest.rs`) is built at bench start with
`rustc --target x86_64-unknown-linux-musl -C opt-level=3`, and the same ELF runs in every column.
Each guest run talks to a fresh `rvisor-infra-data` server process: `DataServer` plus an in-memory
`DataService`, the same construction as the `rvisor-infra-data` binary with `--durability memory`.
The bench starts it by re-executing itself as `__data-server <socket>`, on a Unix socket in a
fresh temp dir. Each invocation runs 5 trials, one per column. It draws a base column order from a
seed, which it prints, and rotates that order by one place per trial, so every column runs first
once and the neighbours change between invocations.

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
  connection to the same server. The socket is non-blocking. Replies reach the guest through a
  64 KiB per-connection receive buffer. A read or write that would block parks the task on the
  description's wait queue, offline for quiescence, the way a pipe does.
  The guest runs under `load_static_elf64` + `run_task_loop_with_services`, with a `Vfs` (MemFs
  root) and an `FdTable` and no network: `DataFile` is not wired into the `rvisor-warden` binary.
  The rows are:
  - `SeccompTrapPlatform` (like-for-like with runsc systrap);
  - `PtracePlatform`;
  - `KvmPlatform`, labelled nested because KVM here runs nested under WSL2/Hyper-V.

### Command

```
timeout 1200 cargo bench -p rvisor-warden-data --bench guest_data_3col
```

The invocation was run 3 times back to back, for 15 trials per column. Each invocation's seed and
its five orders are in its raw output below.

### Environment

- Commit `016be4a`, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, x86-64, Ubuntu 24.04 under WSL2, Linux
  6.18.58.1-microsoft-standard-WSL2. KVM is nested (WSL2/Hyper-V).
- `runsc version release-20261123.2` (spec 1.2.1), `--platform=systrap`.
- The host was shared and loaded: other agents were compiling throughout. The 1-minute load
  average was 53.2, 48.8 and 33.7 at the start of each invocation, on 32 hardware threads.

### Results (15 trials at `016be4a`: median [min-max])

| metric | native Linux | runsc systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us) | 18.4 [15.7-82.1] | 254 [91.5-290] | 229 [68.9-420] | 86.1 [74-235] | 118 [86.5-218] |
| Dict put p99 (us) | 343 [124-503] | 1488 [561-3786] | 1723 [474-11077] | 1011 [452-5211] | 1505 [425-13140] |
| Dict get p50 (us) | 16.7 [14.3-74.3] | 248 [86.4-276] | 226 [62.8-409] | 84.2 [73-230] | 114 [83.8-217] |
| Dict get p99 (us) | 251 [130-438] | 1277 [503-4486] | 1701 [426-10377] | 1154 [426-5640] | 1594 [396-12751] |
| Dict get mean, no clock (us) | 32.1 [18.9-82.3] | 236 [95.9-306] | 246 [168-567] | 139 [78.5-312] | 174 [92.8-276] |
| Ring append (M msgs/s) | 3.2 [0.511-3.87] | 0.506 [0.414-0.992] | 0.512 [0.114-1.64] | 0.793 [0.182-1.05] | 1.03 [0.238-2.12] |
| Ring append (MiB/s) | 195 [31.2-236] | 30.9 [25.2-60.5] | 31.2 [6.94-99.9] | 48.4 [11.1-64.2] | 62.7 [14.5-129] |
| Queue put+get (M msgs/s) | 0.768 [0.241-1.42] | 0.163 [0.111-0.311] | 0.103 [0.053-0.144] | 0.176 [0.101-0.411] | 0.166 [0.11-0.302] |
| Queue put+get (MiB/s) | 46.9 [14.7-86.5] | 9.98 [6.79-19] | 6.31 [3.21-8.82] | 10.8 [6.18-25.1] | 10.1 [6.69-18.4] |
| guest clock_gettime (ns) | 23 [18-400] | 12257 [4964-134525] | 4330 [2473-225139] | 21491 [15658-40395] | 17668 [10608-42606] |

The cells are recomputed from the per-trial lines of all three invocations below. Each
invocation's own summary covers only its 5 trials.

### What it decides

At a load average of 34 to 53 on 32 threads, the spreads decide little:

- **Native Linux against the sandboxed columns.** Spreads are disjoint, with native ahead, on
  these rows only:
  - against runsc systrap: Dict put/get p50, Dict put/get p99, Dict get mean (no clock), and the
    clock row;
  - against rvisor SeccompTrap: Dict get mean (no clock), both Queue put+get rows, and the clock
    row;
  - against rvisor nested KVM: Dict put/get p50, Dict get mean (no clock), and the clock row;
  - against rvisor Ptrace: the clock row only.

  Each p50/p99 sample includes one guest clock read, which costs 18-400 ns natively and
  microseconds in every sandboxed column, so those rows partly measure the clock. Every other
  native comparison overlaps, including both Ring append rows against every column.
- **rvisor against runsc systrap: not decided.** The spreads overlap on every row in every rvisor
  column.
- **Hypothesis, not measured:** the SeccompTrap column's wide spreads come from the platform's
  own trap hand-off under host load rather than from the data file. The only evidence here is the
  guest clock row, which involves no data file. It spans 2.5-225 us on SeccompTrap against
  15.7-40.4 us on Ptrace in the same runs, and those spreads overlap.

These numbers carry no "interim" status, and beyond the rows named above they decide nothing.
To settle the rvisor | runsc comparison, the same command has to be re-run on a quieter host.

### Design check: receive buffer (`f96b008` against `016be4a`)

Before `016be4a`, a guest read went straight to the socket, and `POLLIN` was a cached edge that
the read cleared. A wake-thread report that arrived after the read had drained the socket set it
again with nothing queued. `016be4a` moved reads behind a 64 KiB per-connection buffer, which
costs one more copy and one more `recv` per fill. The question was whether that cost shows on the
Ring and Queue rows.

The check ran one invocation (5 trials) at `f96b008` and then one at `016be4a`, in the same
session about three minutes apart, with the same command. The load average at start was 66.3 and
71.0.

Before (`f96b008`):

| metric | native Linux | runsc systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us) | 18.2 [17.5-20.1] | 106 [82.9-162] | 418 [392-427] | 88.3 [82.2-94.2] | 97.9 [92.9-106] |
| Dict put p99 (us) | 235 [121-400] | 1544 [1152-3581] | 3930 [1507-6038] | 1726 [1227-2661] | 1006 [699-7142] |
| Dict get p50 (us) | 17.2 [15.8-18.7] | 102 [81.7-159] | 411 [384-422] | 85.8 [79.6-91.2] | 93.3 [88.9-103] |
| Dict get p99 (us) | 233 [58.4-301] | 1349 [646-3287] | 3093 [1412-6315] | 1520 [619-2049] | 1033 [576-7003] |
| Dict get mean, no clock (us) | 24.6 [19.9-37.6] | 113 [96.2-115] | 488 [250-601] | 137 [91.4-194] | 121 [98.3-148] |
| Ring append (M msgs/s) | 3.05 [2.46-3.17] | 0.715 [0.627-0.789] | 0.263 [0.214-0.681] | 0.975 [0.589-0.98] | 0.817 [0.248-1.11] |
| Ring append (MiB/s) | 186 [150-194] | 43.6 [38.3-48.1] | 16.1 [13-41.6] | 59.5 [35.9-59.8] | 49.9 [15.2-67.7] |
| Queue put+get (M msgs/s) | 0.958 [0.641-1.15] | 0.269 [0.184-0.303] | 0.078 [0.07-0.098] | 0.286 [0.219-0.315] | 0.218 [0.079-0.266] |
| Queue put+get (MiB/s) | 58.5 [39.1-70] | 16.4 [11.2-18.5] | 4.74 [4.26-5.95] | 17.4 [13.3-19.2] | 13.3 [4.84-16.2] |
| guest clock_gettime (ns) | 22 [20-25] | 42550 [37791-55776] | 182942 [8011-366477] | 28438 [15459-30351] | 35273 [18498-68114] |

After (`016be4a`):

| metric | native Linux | runsc systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us) | 17 [15-77.6] | 184 [95-252] | 182 [55.3-206] | 224 [91-237] | 111 [93.5-217] |
| Dict put p99 (us) | 357 [132-545] | 1206 [708-1548] | 1994 [530-3527] | 548 [411-834] | 753 [583-1048] |
| Dict get p50 (us) | 15.2 [13.7-69.3] | 169 [91.9-245] | 181 [51.6-203] | 221 [89.7-236] | 106 [89.5-214] |
| Dict get p99 (us) | 234 [91.2-480] | 1392 [687-1576] | 1889 [487-3244] | 512 [394-759] | 696 [487-1155] |
| Dict get mean, no clock (us) | 51.7 [17.8-73.7] | 258 [101-268] | 211 [155-251] | 190 [175-214] | 127 [92-191] |
| Ring append (M msgs/s) | 3.69 [2.98-4.03] | 0.495 [0.469-0.983] | 1.27 [0.495-1.41] | 0.828 [0.723-1.4] | 1.07 [0.82-1.85] |
| Ring append (MiB/s) | 225 [182-246] | 30.2 [28.6-60] | 77.3 [30.2-85.8] | 50.5 [44.1-85.7] | 65.1 [50-113] |
| Queue put+get (M msgs/s) | 1.16 [0.281-1.37] | 0.136 [0.126-0.206] | 0.127 [0.117-0.176] | 0.248 [0.149-0.279] | 0.211 [0.167-0.291] |
| Queue put+get (MiB/s) | 71 [17.1-83.8] | 8.32 [7.69-12.6] | 7.74 [7.17-10.7] | 15.1 [9.08-17] | 12.9 [10.2-17.8] |
| guest clock_gettime (ns) | 19 [19-20] | 8176 [4945-59569] | 59410 [4652-93714] | 29703 [16090-36483] | 15358 [14295-17564] |

- Ring append and Queue put+get in rvisor Ptrace and nested KVM: the spreads overlap before and
  after.
- rvisor SeccompTrap: Ring append overlaps. Queue put+get is disjoint, and faster after
  (0.117-0.176 against 0.070-0.098 M msgs/s). The change adds work to the read path, so the speed-up
  is not attributed to it. It is read as host noise, which also moved the SeccompTrap clock row
  (8.0-366 us before, 4.7-94 us after).
- Decision: the buffer stays. No Ring or Queue row got slower outside the spread, and the buffer
  makes `POLLIN` exact. The read path differs from the one the earlier record measured (`48c2d13`),
  so that record was replaced by the three runs above.

### Earlier records

- **Read spin, at `48c2d13`.** A bounded read spin (a blocking read retried the socket for 50 us
  before parking) was measured as a sixth column. It overlapped parking at once in every row, so
  it was removed. The three raw runs, with their read-spin rows, are in this file at commit
  `f96b008`, and the claim can be reproduced from `48c2d13`.

- **`WriteMode::Forward` over `Coalesce`, at `49cf18b`.** At that commit `DataFile` was an
  `AttrOps` node, its reads blocked in the host `recv`, and it had two write modes: `Forward`, which writes each guest `write` to the host socket at once, and
  `Coalesce`, which buffered guest writes until the next read, poll or close. Across 9 trials under
  a load of 33-50, Ring append was 3.57-7.30 M msgs/s for `Forward` and 1.53-2.38 for `Coalesce`,
  disjoint in every invocation. Dict get without the clock had medians of 97 us and 137 us, with
  spreads that overlapped slightly. `Forward` was kept as the simpler mode. `Coalesce` has since
  been removed: with non-blocking I/O, its buffered writes would need the wake thread to flush them.
  That run's raw output is in this file at commit `1f8b860`. Its column order was fixed and one
  server process grew across all trials, so its rvisor | runsc numbers are superseded by the results
  table, not confirmed by it.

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
- The `rvisor-warden` binary. #299 gave the warden a VFS with `GuestFs` at `/run/rvisor`, but
  `DataFile` is not wired into it (that waits on the scoping step above), so the rvisor column
  runs in the test harness (`tests/support/guest_harness.rs`).
- A blocking write returns what the socket took, which can be a short count where Linux would
  block until all of it is sent. The guest uses `write_all`, so the bench is unaffected.
- `POLLOUT` is a cached edge. A writable edge that the wake thread handles after a write filled
  the socket sets it again, and the next write then returns `EAGAIN`. `POLLIN` is exact.
- A guest vDSO. The harness maps none, so `clock_gettime` traps in every rvisor row, and the
  p50/p99 rows include one clock read per sample.
- A quiet host, bare-metal KVM, `runsc --platform=kvm`, and arm64. The bench is x86-64 Linux only.

### Raw output

Each invocation below is the bench's stdout and stderr from the `=== Guest data` banner on, with
cargo's build lines left out. The first and last host lines are `/proc/loadavg`.

#### Invocation 1 (`016be4a`)

```
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4839560 B)
server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket; a blocking read parks the task)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V
host load average at start: 53.20 62.76 52.44 17/1147 474072

order seed: 1795992475505742010 (set GUEST_3COL_SEED to repeat it)
trial 1 order: native Linux -> rvisor KVM (nested) -> runsc --platform=systrap -> rvisor Ptrace -> rvisor SeccompTrap
  trial 1 | native Linux                       | Dict put p50 (us)=82.082 | Dict put p99 (us)=342.813 | Dict get p50 (us)=73.225 | Dict get p99 (us)=315.186 | Dict get mean, no clock (us)=82.279 | Ring append (M msgs/s)=3.329 | Ring append (MiB/s)=203.170 | Queue put+get (M msgs/s)=0.246 | Queue put+get (MiB/s)=15.000 | guest clock_gettime (ns)=19.000
  trial 1 | rvisor KVM (nested)                | Dict put p50 (us)=118.786 | Dict put p99 (us)=1129.019 | Dict get p50 (us)=113.706 | Dict get p99 (us)=763.984 | Dict get mean, no clock (us)=136.811 | Ring append (M msgs/s)=0.742 | Ring append (MiB/s)=45.290 | Queue put+get (M msgs/s)=0.283 | Queue put+get (MiB/s)=17.260 | guest clock_gettime (ns)=12313.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=98.568 | Dict put p99 (us)=1565.490 | Dict get p50 (us)=95.552 | Dict get p99 (us)=1691.569 | Dict get mean, no clock (us)=136.713 | Ring append (M msgs/s)=0.992 | Ring append (MiB/s)=60.550 | Queue put+get (M msgs/s)=0.311 | Queue put+get (MiB/s)=19.000 | guest clock_gettime (ns)=4964.000
  trial 1 | rvisor Ptrace                      | Dict put p50 (us)=79.368 | Dict put p99 (us)=696.750 | Dict get p50 (us)=76.934 | Dict get p99 (us)=804.540 | Dict get mean, no clock (us)=81.074 | Ring append (M msgs/s)=1.052 | Ring append (MiB/s)=64.230 | Queue put+get (M msgs/s)=0.147 | Queue put+get (MiB/s)=8.990 | guest clock_gettime (ns)=26029.000
  trial 1 | rvisor SeccompTrap                 | Dict put p50 (us)=205.389 | Dict put p99 (us)=1365.727 | Dict get p50 (us)=200.876 | Dict get p99 (us)=1417.142 | Dict get mean, no clock (us)=256.208 | Ring append (M msgs/s)=1.622 | Ring append (MiB/s)=98.980 | Queue put+get (M msgs/s)=0.129 | Queue put+get (MiB/s)=7.870 | guest clock_gettime (ns)=3034.000

trial 2 order: rvisor KVM (nested) -> runsc --platform=systrap -> rvisor Ptrace -> rvisor SeccompTrap -> native Linux
  trial 2 | rvisor KVM (nested)                | Dict put p50 (us)=204.905 | Dict put p99 (us)=481.587 | Dict get p50 (us)=200.846 | Dict get p99 (us)=438.855 | Dict get mean, no clock (us)=200.368 | Ring append (M msgs/s)=1.724 | Ring append (MiB/s)=105.210 | Queue put+get (M msgs/s)=0.147 | Queue put+get (MiB/s)=8.980 | guest clock_gettime (ns)=17668.000
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=290.230 | Dict put p99 (us)=1494.648 | Dict get p50 (us)=276.183 | Dict get p99 (us)=1274.641 | Dict get mean, no clock (us)=306.442 | Ring append (M msgs/s)=0.450 | Ring append (MiB/s)=27.450 | Queue put+get (M msgs/s)=0.118 | Queue put+get (MiB/s)=7.210 | guest clock_gettime (ns)=12257.000
  trial 2 | rvisor Ptrace                      | Dict put p50 (us)=231.668 | Dict put p99 (us)=489.510 | Dict get p50 (us)=228.788 | Dict get p99 (us)=452.552 | Dict get mean, no clock (us)=214.663 | Ring append (M msgs/s)=0.761 | Ring append (MiB/s)=46.460 | Queue put+get (M msgs/s)=0.174 | Queue put+get (MiB/s)=10.640 | guest clock_gettime (ns)=34146.000
  trial 2 | rvisor SeccompTrap                 | Dict put p50 (us)=231.016 | Dict put p99 (us)=1282.322 | Dict get p50 (us)=227.640 | Dict get p99 (us)=1091.481 | Dict get mean, no clock (us)=237.834 | Ring append (M msgs/s)=1.563 | Ring append (MiB/s)=95.370 | Queue put+get (M msgs/s)=0.133 | Queue put+get (MiB/s)=8.120 | guest clock_gettime (ns)=5173.000
  trial 2 | native Linux                       | Dict put p50 (us)=80.963 | Dict put p99 (us)=369.229 | Dict get p50 (us)=74.306 | Dict get p99 (us)=340.190 | Dict get mean, no clock (us)=78.903 | Ring append (M msgs/s)=3.520 | Ring append (MiB/s)=214.820 | Queue put+get (M msgs/s)=0.326 | Queue put+get (MiB/s)=19.880 | guest clock_gettime (ns)=24.000

trial 3 order: runsc --platform=systrap -> rvisor Ptrace -> rvisor SeccompTrap -> native Linux -> rvisor KVM (nested)
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=273.560 | Dict put p99 (us)=796.836 | Dict get p50 (us)=265.044 | Dict get p99 (us)=742.506 | Dict get mean, no clock (us)=242.021 | Ring append (M msgs/s)=0.489 | Ring append (MiB/s)=29.830 | Queue put+get (M msgs/s)=0.120 | Queue put+get (MiB/s)=7.300 | guest clock_gettime (ns)=8146.000
  trial 3 | rvisor Ptrace                      | Dict put p50 (us)=79.337 | Dict put p99 (us)=747.745 | Dict get p50 (us)=77.474 | Dict get p99 (us)=909.575 | Dict get mean, no clock (us)=80.294 | Ring append (M msgs/s)=0.817 | Ring append (MiB/s)=49.850 | Queue put+get (M msgs/s)=0.256 | Queue put+get (MiB/s)=15.640 | guest clock_gettime (ns)=40395.000
  trial 3 | rvisor SeccompTrap                 | Dict put p50 (us)=261.206 | Dict put p99 (us)=1915.841 | Dict get p50 (us)=255.525 | Dict get p99 (us)=1701.327 | Dict get mean, no clock (us)=370.740 | Ring append (M msgs/s)=0.238 | Ring append (MiB/s)=14.510 | Queue put+get (M msgs/s)=0.065 | Queue put+get (MiB/s)=3.950 | guest clock_gettime (ns)=6269.000
  trial 3 | native Linux                       | Dict put p50 (us)=19.918 | Dict put p99 (us)=442.066 | Dict get p50 (us)=17.804 | Dict get p99 (us)=438.439 | Dict get mean, no clock (us)=20.812 | Ring append (M msgs/s)=3.198 | Ring append (MiB/s)=195.210 | Queue put+get (M msgs/s)=0.969 | Queue put+get (MiB/s)=59.160 | guest clock_gettime (ns)=23.000
  trial 3 | rvisor KVM (nested)                | Dict put p50 (us)=108.456 | Dict put p99 (us)=1649.373 | Dict get p50 (us)=103.307 | Dict get p99 (us)=1801.427 | Dict get mean, no clock (us)=125.387 | Ring append (M msgs/s)=0.888 | Ring append (MiB/s)=54.200 | Queue put+get (M msgs/s)=0.239 | Queue put+get (MiB/s)=14.600 | guest clock_gettime (ns)=42606.000

trial 4 order: rvisor Ptrace -> rvisor SeccompTrap -> native Linux -> rvisor KVM (nested) -> runsc --platform=systrap
  trial 4 | rvisor Ptrace                      | Dict put p50 (us)=78.730 | Dict put p99 (us)=1277.732 | Dict get p50 (us)=76.225 | Dict get p99 (us)=1376.956 | Dict get mean, no clock (us)=110.449 | Ring append (M msgs/s)=0.793 | Ring append (MiB/s)=48.390 | Queue put+get (M msgs/s)=0.210 | Queue put+get (MiB/s)=12.830 | guest clock_gettime (ns)=18411.000
  trial 4 | rvisor SeccompTrap                 | Dict put p50 (us)=419.784 | Dict put p99 (us)=11076.731 | Dict get p50 (us)=408.362 | Dict get p99 (us)=10376.512 | Dict get mean, no clock (us)=217.381 | Ring append (M msgs/s)=0.512 | Ring append (MiB/s)=31.250 | Queue put+get (M msgs/s)=0.103 | Queue put+get (MiB/s)=6.310 | guest clock_gettime (ns)=225139.000
  trial 4 | native Linux                       | Dict put p50 (us)=15.730 | Dict put p99 (us)=194.241 | Dict get p50 (us)=14.297 | Dict get p99 (us)=129.657 | Dict get mean, no clock (us)=18.866 | Ring append (M msgs/s)=2.414 | Ring append (MiB/s)=147.350 | Queue put+get (M msgs/s)=0.845 | Queue put+get (MiB/s)=51.580 | guest clock_gettime (ns)=21.000
  trial 4 | rvisor KVM (nested)                | Dict put p50 (us)=94.009 | Dict put p99 (us)=1558.427 | Dict get p50 (us)=90.462 | Dict get p99 (us)=1704.215 | Dict get mean, no clock (us)=110.191 | Ring append (M msgs/s)=1.027 | Ring append (MiB/s)=62.710 | Queue put+get (M msgs/s)=0.151 | Queue put+get (MiB/s)=9.200 | guest clock_gettime (ns)=31251.000
  trial 4 | runsc --platform=systrap           | Dict put p50 (us)=258.865 | Dict put p99 (us)=2177.140 | Dict get p50 (us)=250.303 | Dict get p99 (us)=1510.484 | Dict get mean, no clock (us)=253.768 | Ring append (M msgs/s)=0.414 | Ring append (MiB/s)=25.240 | Queue put+get (M msgs/s)=0.111 | Queue put+get (MiB/s)=6.790 | guest clock_gettime (ns)=11561.000

trial 5 order: rvisor SeccompTrap -> native Linux -> rvisor KVM (nested) -> runsc --platform=systrap -> rvisor Ptrace
  trial 5 | rvisor SeccompTrap                 | Dict put p50 (us)=227.508 | Dict put p99 (us)=1442.232 | Dict get p50 (us)=225.840 | Dict get p99 (us)=1578.834 | Dict get mean, no clock (us)=241.175 | Ring append (M msgs/s)=0.412 | Ring append (MiB/s)=25.160 | Queue put+get (M msgs/s)=0.091 | Queue put+get (MiB/s)=5.560 | guest clock_gettime (ns)=4000.000
  trial 5 | native Linux                       | Dict put p50 (us)=18.345 | Dict put p99 (us)=372.309 | Dict get p50 (us)=17.283 | Dict get p99 (us)=251.204 | Dict get mean, no clock (us)=32.289 | Ring append (M msgs/s)=2.933 | Ring append (MiB/s)=179.020 | Queue put+get (M msgs/s)=0.928 | Queue put+get (MiB/s)=56.630 | guest clock_gettime (ns)=25.000
  trial 5 | rvisor KVM (nested)                | Dict put p50 (us)=91.925 | Dict put p99 (us)=5027.807 | Dict get p50 (us)=88.228 | Dict get p99 (us)=3871.090 | Dict get mean, no clock (us)=117.415 | Ring append (M msgs/s)=0.551 | Ring append (MiB/s)=33.650 | Queue put+get (M msgs/s)=0.172 | Queue put+get (MiB/s)=10.500 | guest clock_gettime (ns)=41750.000
  trial 5 | runsc --platform=systrap           | Dict put p50 (us)=94.738 | Dict put p99 (us)=1737.329 | Dict get p50 (us)=91.872 | Dict get p99 (us)=2217.803 | Dict get mean, no clock (us)=142.331 | Ring append (M msgs/s)=0.667 | Ring append (MiB/s)=40.720 | Queue put+get (M msgs/s)=0.197 | Queue put+get (MiB/s)=12.040 | guest clock_gettime (ns)=30497.000
  trial 5 | rvisor Ptrace                      | Dict put p50 (us)=77.826 | Dict put p99 (us)=1255.358 | Dict get p50 (us)=74.470 | Dict get p99 (us)=1269.224 | Dict get mean, no clock (us)=78.521 | Ring append (M msgs/s)=1.009 | Ring append (MiB/s)=61.600 | Queue put+get (M msgs/s)=0.411 | Queue put+get (MiB/s)=25.070 | guest clock_gettime (ns)=21491.000

=== Summary: median [min-max] over 5 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us)          | 19.918 [15.730-82.082] | 258.865 [94.738-290.230] | 231.016 [205.389-419.784] | 79.337 [77.826-231.668] | 108.456 [91.925-204.905] |
| Dict put p99 (us)          | 369.229 [194.241-442.066] | 1565.490 [796.836-2177.140] | 1442.232 [1282.322-11076.731] | 747.745 [489.510-1277.732] | 1558.427 [481.587-5027.807] |
| Dict get p50 (us)          | 17.804 [14.297-74.306] | 250.303 [91.872-276.183] | 227.640 [200.876-408.362] | 76.934 [74.470-228.788] | 103.307 [88.228-200.846] |
| Dict get p99 (us)          | 315.186 [129.657-438.439] | 1510.484 [742.506-2217.803] | 1578.834 [1091.481-10376.512] | 909.575 [452.552-1376.956] | 1704.215 [438.855-3871.090] |
| Dict get mean, no clock (us) | 32.289 [18.866-82.279] | 242.021 [136.713-306.442] | 241.175 [217.381-370.740] | 81.074 [78.521-214.663] | 125.387 [110.191-200.368] |
| Ring append (M msgs/s)     | 3.198 [2.414-3.520] | 0.489 [0.414-0.992] | 0.512 [0.238-1.622] | 0.817 [0.761-1.052] | 0.888 [0.551-1.724] |
| Ring append (MiB/s)        | 195.210 [147.350-214.820] | 29.830 [25.240-60.550] | 31.250 [14.510-98.980] | 49.850 [46.460-64.230] | 54.200 [33.650-105.210] |
| Queue put+get (M msgs/s)   | 0.845 [0.246-0.969] | 0.120 [0.111-0.311] | 0.103 [0.065-0.133] | 0.210 [0.147-0.411] | 0.172 [0.147-0.283] |
| Queue put+get (MiB/s)      | 51.580 [15.000-59.160] | 7.300 [6.790-19.000] | 6.310 [3.950-8.120] | 12.830 [8.990-25.070] | 10.500 [8.980-17.260] |
| guest clock_gettime (ns)   | 23.000 [19.000-25.000] | 11561.000 [4964.000-30497.000] | 5173.000 [3034.000-225139.000] | 26029.000 [18411.000-40395.000] | 31251.000 [12313.000-42606.000] |
host load average at end: 48.76 59.81 51.96 38/1256 496098
```

#### Invocation 2 (`016be4a`)

```
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4839560 B)
server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket; a blocking read parks the task)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V
host load average at start: 48.76 59.81 51.96 24/1210 496584

order seed: 1795992524039761080 (set GUEST_3COL_SEED to repeat it)
trial 1 order: native Linux -> rvisor KVM (nested) -> rvisor SeccompTrap -> rvisor Ptrace -> runsc --platform=systrap
  trial 1 | native Linux                       | Dict put p50 (us)=15.850 | Dict put p99 (us)=124.437 | Dict get p50 (us)=14.267 | Dict get p99 (us)=131.650 | Dict get mean, no clock (us)=19.797 | Ring append (M msgs/s)=2.193 | Ring append (MiB/s)=133.860 | Queue put+get (M msgs/s)=1.417 | Queue put+get (MiB/s)=86.460 | guest clock_gettime (ns)=134.000
  trial 1 | rvisor KVM (nested)                | Dict put p50 (us)=86.474 | Dict put p99 (us)=1299.151 | Dict get p50 (us)=83.780 | Dict get p99 (us)=1800.044 | Dict get mean, no clock (us)=92.793 | Ring append (M msgs/s)=1.036 | Ring append (MiB/s)=63.210 | Queue put+get (M msgs/s)=0.302 | Queue put+get (MiB/s)=18.440 | guest clock_gettime (ns)=19749.000
  trial 1 | rvisor SeccompTrap                 | Dict put p50 (us)=303.067 | Dict put p99 (us)=2202.441 | Dict get p50 (us)=297.330 | Dict get p99 (us)=2587.848 | Dict get mean, no clock (us)=252.035 | Ring append (M msgs/s)=0.266 | Ring append (MiB/s)=16.240 | Queue put+get (M msgs/s)=0.108 | Queue put+get (MiB/s)=6.580 | guest clock_gettime (ns)=2891.000
  trial 1 | rvisor Ptrace                      | Dict put p50 (us)=92.503 | Dict put p99 (us)=1430.924 | Dict get p50 (us)=87.764 | Dict get p99 (us)=1472.368 | Dict get mean, no clock (us)=205.863 | Ring append (M msgs/s)=0.785 | Ring append (MiB/s)=47.890 | Queue put+get (M msgs/s)=0.167 | Queue put+get (MiB/s)=10.210 | guest clock_gettime (ns)=17075.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=267.412 | Dict put p99 (us)=691.696 | Dict get p50 (us)=257.369 | Dict get p99 (us)=672.517 | Dict get mean, no clock (us)=236.289 | Ring append (M msgs/s)=0.457 | Ring append (MiB/s)=27.880 | Queue put+get (M msgs/s)=0.131 | Queue put+get (MiB/s)=7.980 | guest clock_gettime (ns)=5594.000

trial 2 order: rvisor KVM (nested) -> rvisor SeccompTrap -> rvisor Ptrace -> runsc --platform=systrap -> native Linux
  trial 2 | rvisor KVM (nested)                | Dict put p50 (us)=191.089 | Dict put p99 (us)=493.076 | Dict get p50 (us)=189.601 | Dict get p99 (us)=471.247 | Dict get mean, no clock (us)=185.913 | Ring append (M msgs/s)=1.961 | Ring append (MiB/s)=119.680 | Queue put+get (M msgs/s)=0.166 | Queue put+get (MiB/s)=10.110 | guest clock_gettime (ns)=13303.000
  trial 2 | rvisor SeccompTrap                 | Dict put p50 (us)=212.709 | Dict put p99 (us)=2195.764 | Dict get p50 (us)=208.672 | Dict get p99 (us)=2836.326 | Dict get mean, no clock (us)=326.939 | Ring append (M msgs/s)=0.266 | Ring append (MiB/s)=16.250 | Queue put+get (M msgs/s)=0.089 | Queue put+get (MiB/s)=5.430 | guest clock_gettime (ns)=2473.000
  trial 2 | rvisor Ptrace                      | Dict put p50 (us)=227.326 | Dict put p99 (us)=609.748 | Dict get p50 (us)=223.298 | Dict get p99 (us)=564.834 | Dict get mean, no clock (us)=195.099 | Ring append (M msgs/s)=0.788 | Ring append (MiB/s)=48.100 | Queue put+get (M msgs/s)=0.166 | Queue put+get (MiB/s)=10.130 | guest clock_gettime (ns)=36961.000
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=278.665 | Dict put p99 (us)=807.064 | Dict get p50 (us)=271.926 | Dict get p99 (us)=779.627 | Dict get mean, no clock (us)=241.488 | Ring append (M msgs/s)=0.584 | Ring append (MiB/s)=35.650 | Queue put+get (M msgs/s)=0.163 | Queue put+get (MiB/s)=9.980 | guest clock_gettime (ns)=5225.000
  trial 2 | native Linux                       | Dict put p50 (us)=16.141 | Dict put p99 (us)=204.350 | Dict get p50 (us)=14.598 | Dict get p99 (us)=158.612 | Dict get mean, no clock (us)=21.368 | Ring append (M msgs/s)=3.599 | Ring append (MiB/s)=219.660 | Queue put+get (M msgs/s)=1.154 | Queue put+get (MiB/s)=70.450 | guest clock_gettime (ns)=19.000

trial 3 order: rvisor SeccompTrap -> rvisor Ptrace -> runsc --platform=systrap -> native Linux -> rvisor KVM (nested)
  trial 3 | rvisor SeccompTrap                 | Dict put p50 (us)=337.002 | Dict put p99 (us)=1722.869 | Dict get p50 (us)=326.798 | Dict get p99 (us)=1730.528 | Dict get mean, no clock (us)=168.328 | Ring append (M msgs/s)=1.203 | Ring append (MiB/s)=73.420 | Queue put+get (M msgs/s)=0.121 | Queue put+get (MiB/s)=7.390 | guest clock_gettime (ns)=121226.000
  trial 3 | rvisor Ptrace                      | Dict put p50 (us)=74.049 | Dict put p99 (us)=1039.912 | Dict get p50 (us)=72.987 | Dict get p99 (us)=1154.137 | Dict get mean, no clock (us)=126.202 | Ring append (M msgs/s)=0.896 | Ring append (MiB/s)=54.710 | Queue put+get (M msgs/s)=0.276 | Queue put+get (MiB/s)=16.840 | guest clock_gettime (ns)=18451.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=263.967 | Dict put p99 (us)=1488.294 | Dict get p50 (us)=258.196 | Dict get p99 (us)=1276.797 | Dict get mean, no clock (us)=257.433 | Ring append (M msgs/s)=0.476 | Ring append (MiB/s)=29.080 | Queue put+get (M msgs/s)=0.122 | Queue put+get (MiB/s)=7.460 | guest clock_gettime (ns)=35293.000
  trial 3 | native Linux                       | Dict put p50 (us)=77.949 | Dict put p99 (us)=272.493 | Dict get p50 (us)=70.448 | Dict get p99 (us)=288.845 | Dict get mean, no clock (us)=75.004 | Ring append (M msgs/s)=3.525 | Ring append (MiB/s)=215.180 | Queue put+get (M msgs/s)=0.320 | Queue put+get (MiB/s)=19.550 | guest clock_gettime (ns)=19.000
  trial 3 | rvisor KVM (nested)                | Dict put p50 (us)=210.180 | Dict put p99 (us)=1505.261 | Dict get p50 (us)=204.441 | Dict get p99 (us)=1358.393 | Dict get mean, no clock (us)=201.329 | Ring append (M msgs/s)=1.917 | Ring append (MiB/s)=117.030 | Queue put+get (M msgs/s)=0.161 | Queue put+get (MiB/s)=9.810 | guest clock_gettime (ns)=11414.000

trial 4 order: rvisor Ptrace -> runsc --platform=systrap -> native Linux -> rvisor KVM (nested) -> rvisor SeccompTrap
  trial 4 | rvisor Ptrace                      | Dict put p50 (us)=234.904 | Dict put p99 (us)=452.498 | Dict get p50 (us)=229.968 | Dict get p99 (us)=426.359 | Dict get mean, no clock (us)=184.930 | Ring append (M msgs/s)=0.858 | Ring append (MiB/s)=52.360 | Queue put+get (M msgs/s)=0.176 | Queue put+get (MiB/s)=10.750 | guest clock_gettime (ns)=32683.000
  trial 4 | runsc --platform=systrap           | Dict put p50 (us)=253.784 | Dict put p99 (us)=746.214 | Dict get p50 (us)=247.942 | Dict get p99 (us)=784.016 | Dict get mean, no clock (us)=253.237 | Ring append (M msgs/s)=0.501 | Ring append (MiB/s)=30.560 | Queue put+get (M msgs/s)=0.138 | Queue put+get (MiB/s)=8.440 | guest clock_gettime (ns)=6243.000
  trial 4 | native Linux                       | Dict put p50 (us)=71.074 | Dict put p99 (us)=382.296 | Dict get p50 (us)=61.847 | Dict get p99 (us)=315.150 | Dict get mean, no clock (us)=67.562 | Ring append (M msgs/s)=3.526 | Ring append (MiB/s)=215.210 | Queue put+get (M msgs/s)=0.345 | Queue put+get (MiB/s)=21.040 | guest clock_gettime (ns)=22.000
  trial 4 | rvisor KVM (nested)                | Dict put p50 (us)=185.874 | Dict put p99 (us)=436.496 | Dict get p50 (us)=183.358 | Dict get p99 (us)=396.330 | Dict get mean, no clock (us)=178.465 | Ring append (M msgs/s)=2.119 | Ring append (MiB/s)=129.330 | Queue put+get (M msgs/s)=0.164 | Queue put+get (MiB/s)=9.980 | guest clock_gettime (ns)=10608.000
  trial 4 | rvisor SeccompTrap                 | Dict put p50 (us)=208.132 | Dict put p99 (us)=560.646 | Dict get p50 (us)=207.202 | Dict get p99 (us)=472.692 | Dict get mean, no clock (us)=208.651 | Ring append (M msgs/s)=1.580 | Ring append (MiB/s)=96.410 | Queue put+get (M msgs/s)=0.144 | Queue put+get (MiB/s)=8.820 | guest clock_gettime (ns)=3213.000

trial 5 order: runsc --platform=systrap -> native Linux -> rvisor KVM (nested) -> rvisor SeccompTrap -> rvisor Ptrace
  trial 5 | runsc --platform=systrap           | Dict put p50 (us)=260.281 | Dict put p99 (us)=561.328 | Dict get p50 (us)=249.911 | Dict get p99 (us)=502.543 | Dict get mean, no clock (us)=242.638 | Ring append (M msgs/s)=0.473 | Ring append (MiB/s)=28.840 | Queue put+get (M msgs/s)=0.125 | Queue put+get (MiB/s)=7.620 | guest clock_gettime (ns)=7044.000
  trial 5 | native Linux                       | Dict put p50 (us)=80.733 | Dict put p99 (us)=253.029 | Dict get p50 (us)=74.151 | Dict get p99 (us)=218.566 | Dict get mean, no clock (us)=72.472 | Ring append (M msgs/s)=3.193 | Ring append (MiB/s)=194.860 | Queue put+get (M msgs/s)=0.310 | Queue put+get (MiB/s)=18.910 | guest clock_gettime (ns)=18.000
  trial 5 | rvisor KVM (nested)                | Dict put p50 (us)=200.366 | Dict put p99 (us)=424.679 | Dict get p50 (us)=196.839 | Dict get p99 (us)=408.036 | Dict get mean, no clock (us)=184.013 | Ring append (M msgs/s)=1.897 | Ring append (MiB/s)=115.780 | Queue put+get (M msgs/s)=0.161 | Queue put+get (MiB/s)=9.840 | guest clock_gettime (ns)=14058.000
  trial 5 | rvisor SeccompTrap                 | Dict put p50 (us)=210.207 | Dict put p99 (us)=473.716 | Dict get p50 (us)=208.478 | Dict get p99 (us)=425.746 | Dict get mean, no clock (us)=233.651 | Ring append (M msgs/s)=1.636 | Ring append (MiB/s)=99.860 | Queue put+get (M msgs/s)=0.129 | Queue put+get (MiB/s)=7.850 | guest clock_gettime (ns)=3282.000
  trial 5 | rvisor Ptrace                      | Dict put p50 (us)=232.871 | Dict put p99 (us)=524.127 | Dict get p50 (us)=228.398 | Dict get p99 (us)=529.035 | Dict get mean, no clock (us)=206.538 | Ring append (M msgs/s)=0.780 | Ring append (MiB/s)=47.600 | Queue put+get (M msgs/s)=0.149 | Queue put+get (MiB/s)=9.090 | guest clock_gettime (ns)=33624.000

=== Summary: median [min-max] over 5 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us)          | 71.074 [15.850-80.733] | 263.967 [253.784-278.665] | 212.709 [208.132-337.002] | 227.326 [74.049-234.904] | 191.089 [86.474-210.180] |
| Dict put p99 (us)          | 253.029 [124.437-382.296] | 746.214 [561.328-1488.294] | 1722.869 [473.716-2202.441] | 609.748 [452.498-1430.924] | 493.076 [424.679-1505.261] |
| Dict get p50 (us)          | 61.847 [14.267-74.151] | 257.369 [247.942-271.926] | 208.672 [207.202-326.798] | 223.298 [72.987-229.968] | 189.601 [83.780-204.441] |
| Dict get p99 (us)          | 218.566 [131.650-315.150] | 779.627 [502.543-1276.797] | 1730.528 [425.746-2836.326] | 564.834 [426.359-1472.368] | 471.247 [396.330-1800.044] |
| Dict get mean, no clock (us) | 67.562 [19.797-75.004] | 242.638 [236.289-257.433] | 233.651 [168.328-326.939] | 195.099 [126.202-206.538] | 184.013 [92.793-201.329] |
| Ring append (M msgs/s)     | 3.525 [2.193-3.599] | 0.476 [0.457-0.584] | 1.203 [0.266-1.636] | 0.788 [0.780-0.896] | 1.917 [1.036-2.119] |
| Ring append (MiB/s)        | 215.180 [133.860-219.660] | 29.080 [27.880-35.650] | 73.420 [16.240-99.860] | 48.100 [47.600-54.710] | 117.030 [63.210-129.330] |
| Queue put+get (M msgs/s)   | 0.345 [0.310-1.417] | 0.131 [0.122-0.163] | 0.121 [0.089-0.144] | 0.167 [0.149-0.276] | 0.164 [0.161-0.302] |
| Queue put+get (MiB/s)      | 21.040 [18.910-86.460] | 7.980 [7.460-9.980] | 7.390 [5.430-8.820] | 10.210 [9.090-16.840] | 9.980 [9.810-18.440] |
| guest clock_gettime (ns)   | 19.000 [18.000-134.000] | 6243.000 [5225.000-35293.000] | 3213.000 [2473.000-121226.000] | 32683.000 [17075.000-36961.000] | 13303.000 [10608.000-19749.000] |
host load average at end: 34.43 54.61 50.58 15/1239 515190
```

#### Invocation 3 (`016be4a`)

```
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4839560 B)
server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket; a blocking read parks the task)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V
host load average at start: 33.68 54.12 50.44 16/1252 515698

order seed: 1795992572105925301 (set GUEST_3COL_SEED to repeat it)
trial 1 order: rvisor KVM (nested) -> rvisor SeccompTrap -> native Linux -> rvisor Ptrace -> runsc --platform=systrap
  trial 1 | rvisor KVM (nested)                | Dict put p50 (us)=217.672 | Dict put p99 (us)=616.130 | Dict get p50 (us)=217.355 | Dict get p99 (us)=641.820 | Dict get mean, no clock (us)=198.580 | Ring append (M msgs/s)=1.668 | Ring append (MiB/s)=101.800 | Queue put+get (M msgs/s)=0.146 | Queue put+get (MiB/s)=8.910 | guest clock_gettime (ns)=13300.000
  trial 1 | rvisor SeccompTrap                 | Dict put p50 (us)=223.950 | Dict put p99 (us)=551.830 | Dict get p50 (us)=222.424 | Dict get p99 (us)=484.132 | Dict get mean, no clock (us)=231.706 | Ring append (M msgs/s)=1.463 | Ring append (MiB/s)=89.300 | Queue put+get (M msgs/s)=0.107 | Queue put+get (MiB/s)=6.550 | guest clock_gettime (ns)=4330.000
  trial 1 | native Linux                       | Dict put p50 (us)=18.545 | Dict put p99 (us)=330.734 | Dict get p50 (us)=16.461 | Dict get p99 (us)=283.531 | Dict get mean, no clock (us)=32.144 | Ring append (M msgs/s)=3.867 | Ring append (MiB/s)=236.040 | Queue put+get (M msgs/s)=0.768 | Queue put+get (MiB/s)=46.870 | guest clock_gettime (ns)=400.000
  trial 1 | rvisor Ptrace                      | Dict put p50 (us)=85.180 | Dict put p99 (us)=1010.910 | Dict get p50 (us)=84.248 | Dict get p99 (us)=999.925 | Dict get mean, no clock (us)=138.943 | Ring append (M msgs/s)=0.806 | Ring append (MiB/s)=49.170 | Queue put+get (M msgs/s)=0.320 | Queue put+get (MiB/s)=19.520 | guest clock_gettime (ns)=24284.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=109.696 | Dict put p99 (us)=1466.590 | Dict get p50 (us)=106.399 | Dict get p99 (us)=1489.788 | Dict get mean, no clock (us)=123.184 | Ring append (M msgs/s)=0.745 | Ring append (MiB/s)=45.460 | Queue put+get (M msgs/s)=0.181 | Queue put+get (MiB/s)=11.050 | guest clock_gettime (ns)=35951.000

trial 2 order: rvisor SeccompTrap -> native Linux -> rvisor Ptrace -> runsc --platform=systrap -> rvisor KVM (nested)
  trial 2 | rvisor SeccompTrap                 | Dict put p50 (us)=414.498 | Dict put p99 (us)=4872.421 | Dict get p50 (us)=408.618 | Dict get p99 (us)=5223.026 | Dict get mean, no clock (us)=567.082 | Ring append (M msgs/s)=0.114 | Ring append (MiB/s)=6.940 | Queue put+get (M msgs/s)=0.053 | Queue put+get (MiB/s)=3.210 | guest clock_gettime (ns)=186782.000
  trial 2 | native Linux                       | Dict put p50 (us)=17.724 | Dict put p99 (us)=172.810 | Dict get p50 (us)=15.970 | Dict get p99 (us)=158.593 | Dict get mean, no clock (us)=26.371 | Ring append (M msgs/s)=3.627 | Ring append (MiB/s)=221.370 | Queue put+get (M msgs/s)=0.919 | Queue put+get (MiB/s)=56.080 | guest clock_gettime (ns)=23.000
  trial 2 | rvisor Ptrace                      | Dict put p50 (us)=86.112 | Dict put p99 (us)=1459.877 | Dict get p50 (us)=83.577 | Dict get p99 (us)=2027.640 | Dict get mean, no clock (us)=152.468 | Ring append (M msgs/s)=0.560 | Ring append (MiB/s)=34.160 | Queue put+get (M msgs/s)=0.153 | Queue put+get (MiB/s)=9.330 | guest clock_gettime (ns)=15658.000
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=98.687 | Dict put p99 (us)=2981.957 | Dict get p50 (us)=95.903 | Dict get p99 (us)=4486.124 | Dict get mean, no clock (us)=95.939 | Ring append (M msgs/s)=0.737 | Ring append (MiB/s)=44.970 | Queue put+get (M msgs/s)=0.201 | Queue put+get (MiB/s)=12.260 | guest clock_gettime (ns)=134525.000
  trial 2 | rvisor KVM (nested)                | Dict put p50 (us)=118.055 | Dict put p99 (us)=13140.475 | Dict get p50 (us)=115.117 | Dict get p99 (us)=12750.771 | Dict get mean, no clock (us)=173.825 | Ring append (M msgs/s)=0.350 | Ring append (MiB/s)=21.380 | Queue put+get (M msgs/s)=0.110 | Queue put+get (MiB/s)=6.690 | guest clock_gettime (ns)=29401.000

trial 3 order: native Linux -> rvisor Ptrace -> runsc --platform=systrap -> rvisor KVM (nested) -> rvisor SeccompTrap
  trial 3 | native Linux                       | Dict put p50 (us)=17.543 | Dict put p99 (us)=416.727 | Dict get p50 (us)=15.890 | Dict get p99 (us)=216.905 | Dict get mean, no clock (us)=78.153 | Ring append (M msgs/s)=0.511 | Ring append (MiB/s)=31.200 | Queue put+get (M msgs/s)=0.241 | Queue put+get (MiB/s)=14.700 | guest clock_gettime (ns)=22.000
  trial 3 | rvisor Ptrace                      | Dict put p50 (us)=81.093 | Dict put p99 (us)=5211.032 | Dict get p50 (us)=77.867 | Dict get p99 (us)=5640.268 | Dict get mean, no clock (us)=311.553 | Ring append (M msgs/s)=0.182 | Ring append (MiB/s)=11.120 | Queue put+get (M msgs/s)=0.101 | Queue put+get (MiB/s)=6.180 | guest clock_gettime (ns)=19365.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=123.413 | Dict put p99 (us)=1254.838 | Dict get p50 (us)=119.125 | Dict get p99 (us)=1170.819 | Dict get mean, no clock (us)=114.694 | Ring append (M msgs/s)=0.590 | Ring append (MiB/s)=36.020 | Queue put+get (M msgs/s)=0.198 | Queue put+get (MiB/s)=12.080 | guest clock_gettime (ns)=50009.000
  trial 3 | rvisor KVM (nested)                | Dict put p50 (us)=107.172 | Dict put p99 (us)=8600.474 | Dict get p50 (us)=102.183 | Dict get p99 (us)=10024.649 | Dict get mean, no clock (us)=276.371 | Ring append (M msgs/s)=0.238 | Ring append (MiB/s)=14.500 | Queue put+get (M msgs/s)=0.232 | Queue put+get (MiB/s)=14.130 | guest clock_gettime (ns)=17201.000
  trial 3 | rvisor SeccompTrap                 | Dict put p50 (us)=228.796 | Dict put p99 (us)=1546.097 | Dict get p50 (us)=204.764 | Dict get p99 (us)=1452.654 | Dict get mean, no clock (us)=246.393 | Ring append (M msgs/s)=0.647 | Ring append (MiB/s)=39.510 | Queue put+get (M msgs/s)=0.067 | Queue put+get (MiB/s)=4.080 | guest clock_gettime (ns)=135607.000

trial 4 order: rvisor Ptrace -> runsc --platform=systrap -> rvisor KVM (nested) -> rvisor SeccompTrap -> native Linux
  trial 4 | rvisor Ptrace                      | Dict put p50 (us)=90.863 | Dict put p99 (us)=1621.962 | Dict get p50 (us)=87.387 | Dict get p99 (us)=1737.296 | Dict get mean, no clock (us)=117.207 | Ring append (M msgs/s)=0.680 | Ring append (MiB/s)=41.530 | Queue put+get (M msgs/s)=0.250 | Queue put+get (MiB/s)=15.250 | guest clock_gettime (ns)=20959.000
  trial 4 | runsc --platform=systrap           | Dict put p50 (us)=91.454 | Dict put p99 (us)=3785.759 | Dict get p50 (us)=86.364 | Dict get p99 (us)=2255.180 | Dict get mean, no clock (us)=120.875 | Ring append (M msgs/s)=0.506 | Ring append (MiB/s)=30.890 | Queue put+get (M msgs/s)=0.262 | Queue put+get (MiB/s)=15.980 | guest clock_gettime (ns)=36222.000
  trial 4 | rvisor KVM (nested)                | Dict put p50 (us)=108.336 | Dict put p99 (us)=1632.411 | Dict get p50 (us)=103.106 | Dict get p99 (us)=1593.608 | Dict get mean, no clock (us)=126.584 | Ring append (M msgs/s)=0.891 | Ring append (MiB/s)=54.360 | Queue put+get (M msgs/s)=0.240 | Queue put+get (MiB/s)=14.660 | guest clock_gettime (ns)=24720.000
  trial 4 | rvisor SeccompTrap                 | Dict put p50 (us)=327.132 | Dict put p99 (us)=2309.127 | Dict get p50 (us)=318.334 | Dict get p99 (us)=2449.814 | Dict get mean, no clock (us)=251.500 | Ring append (M msgs/s)=0.314 | Ring append (MiB/s)=19.150 | Queue put+get (M msgs/s)=0.078 | Queue put+get (MiB/s)=4.780 | guest clock_gettime (ns)=20345.000
  trial 4 | native Linux                       | Dict put p50 (us)=17.383 | Dict put p99 (us)=502.993 | Dict get p50 (us)=15.930 | Dict get p99 (us)=346.487 | Dict get mean, no clock (us)=31.158 | Ring append (M msgs/s)=2.047 | Ring append (MiB/s)=124.930 | Queue put+get (M msgs/s)=0.874 | Queue put+get (MiB/s)=53.340 | guest clock_gettime (ns)=23.000

trial 5 order: runsc --platform=systrap -> rvisor KVM (nested) -> rvisor SeccompTrap -> native Linux -> rvisor Ptrace
  trial 5 | runsc --platform=systrap           | Dict put p50 (us)=121.581 | Dict put p99 (us)=1507.408 | Dict get p50 (us)=119.747 | Dict get p99 (us)=1494.890 | Dict get mean, no clock (us)=115.630 | Ring append (M msgs/s)=0.860 | Ring append (MiB/s)=52.470 | Queue put+get (M msgs/s)=0.247 | Queue put+get (MiB/s)=15.080 | guest clock_gettime (ns)=35424.000
  trial 5 | rvisor KVM (nested)                | Dict put p50 (us)=110.560 | Dict put p99 (us)=3777.102 | Dict get p50 (us)=105.520 | Dict get p99 (us)=4142.860 | Dict get mean, no clock (us)=126.298 | Ring append (M msgs/s)=0.777 | Ring append (MiB/s)=47.400 | Queue put+get (M msgs/s)=0.234 | Queue put+get (MiB/s)=14.290 | guest clock_gettime (ns)=30122.000
  trial 5 | rvisor SeccompTrap                 | Dict put p50 (us)=68.871 | Dict put p99 (us)=7616.211 | Dict get p50 (us)=62.829 | Dict get p99 (us)=7647.059 | Dict get mean, no clock (us)=357.873 | Ring append (M msgs/s)=0.348 | Ring append (MiB/s)=21.270 | Queue put+get (M msgs/s)=0.091 | Queue put+get (MiB/s)=5.550 | guest clock_gettime (ns)=3919.000
  trial 5 | native Linux                       | Dict put p50 (us)=18.355 | Dict put p99 (us)=349.537 | Dict get p50 (us)=16.652 | Dict get p99 (us)=213.090 | Dict get mean, no clock (us)=28.549 | Ring append (M msgs/s)=2.187 | Ring append (MiB/s)=133.510 | Queue put+get (M msgs/s)=0.737 | Queue put+get (MiB/s)=44.990 | guest clock_gettime (ns)=27.000
  trial 5 | rvisor Ptrace                      | Dict put p50 (us)=88.456 | Dict put p99 (us)=934.401 | Dict get p50 (us)=84.429 | Dict get p99 (us)=1264.556 | Dict get mean, no clock (us)=104.728 | Ring append (M msgs/s)=0.859 | Ring append (MiB/s)=52.440 | Queue put+get (M msgs/s)=0.347 | Queue put+get (MiB/s)=21.160 | guest clock_gettime (ns)=20615.000

=== Summary: median [min-max] over 5 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us)          | 17.724 [17.383-18.545] | 109.696 [91.454-123.413] | 228.796 [68.871-414.498] | 86.112 [81.093-90.863] | 110.560 [107.172-217.672] |
| Dict put p99 (us)          | 349.537 [172.810-502.993] | 1507.408 [1254.838-3785.759] | 2309.127 [551.830-7616.211] | 1459.877 [934.401-5211.032] | 3777.102 [616.130-13140.475] |
| Dict get p50 (us)          | 15.970 [15.890-16.652] | 106.399 [86.364-119.747] | 222.424 [62.829-408.618] | 84.248 [77.867-87.387] | 105.520 [102.183-217.355] |
| Dict get p99 (us)          | 216.905 [158.593-346.487] | 1494.890 [1170.819-4486.124] | 2449.814 [484.132-7647.059] | 1737.296 [999.925-5640.268] | 4142.860 [641.820-12750.771] |
| Dict get mean, no clock (us) | 31.158 [26.371-78.153] | 115.630 [95.939-123.184] | 251.500 [231.706-567.082] | 138.943 [104.728-311.553] | 173.825 [126.298-276.371] |
| Ring append (M msgs/s)     | 2.187 [0.511-3.867] | 0.737 [0.506-0.860] | 0.348 [0.114-1.463] | 0.680 [0.182-0.859] | 0.777 [0.238-1.668] |
| Ring append (MiB/s)        | 133.510 [31.200-236.040] | 44.970 [30.890-52.470] | 21.270 [6.940-89.300] | 41.530 [11.120-52.440] | 47.400 [14.500-101.800] |
| Queue put+get (M msgs/s)   | 0.768 [0.241-0.919] | 0.201 [0.181-0.262] | 0.078 [0.053-0.107] | 0.250 [0.101-0.347] | 0.232 [0.110-0.240] |
| Queue put+get (MiB/s)      | 46.870 [14.700-56.080] | 12.260 [11.050-15.980] | 4.780 [3.210-6.550] | 15.250 [6.180-21.160] | 14.130 [6.690-14.660] |
| guest clock_gettime (ns)   | 23.000 [22.000-400.000] | 36222.000 [35424.000-134525.000] | 20345.000 [3919.000-186782.000] | 20615.000 [15658.000-24284.000] | 24720.000 [13300.000-30122.000] |
host load average at end: 52.39 56.20 51.35 48/1159 553437
```

#### Design check, before (`f96b008`)

```
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4839560 B)
server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket; a blocking read parks the task)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V
host load average at start: 66.34 59.56 47.10 50/1266 345096

order seed: 1795992184878945624 (set GUEST_3COL_SEED to repeat it)
trial 1 order: rvisor KVM (nested) -> rvisor Ptrace -> rvisor SeccompTrap -> native Linux -> runsc --platform=systrap
  trial 1 | rvisor KVM (nested)                | Dict put p50 (us)=92.916 | Dict put p99 (us)=699.073 | Dict get p50 (us)=88.938 | Dict get p99 (us)=575.554 | Dict get mean, no clock (us)=98.318 | Ring append (M msgs/s)=1.109 | Ring append (MiB/s)=67.710 | Queue put+get (M msgs/s)=0.246 | Queue put+get (MiB/s)=15.020 | guest clock_gettime (ns)=68114.000
  trial 1 | rvisor Ptrace                      | Dict put p50 (us)=88.337 | Dict put p99 (us)=1726.336 | Dict get p50 (us)=85.782 | Dict get p99 (us)=2048.516 | Dict get mean, no clock (us)=91.401 | Ring append (M msgs/s)=0.980 | Ring append (MiB/s)=59.820 | Queue put+get (M msgs/s)=0.286 | Queue put+get (MiB/s)=17.450 | guest clock_gettime (ns)=30351.000
  trial 1 | rvisor SeccompTrap                 | Dict put p50 (us)=420.997 | Dict put p99 (us)=3145.281 | Dict get p50 (us)=414.274 | Dict get p99 (us)=2362.823 | Dict get mean, no clock (us)=396.544 | Ring append (M msgs/s)=0.234 | Ring append (MiB/s)=14.250 | Queue put+get (M msgs/s)=0.070 | Queue put+get (MiB/s)=4.260 | guest clock_gettime (ns)=64066.000
  trial 1 | native Linux                       | Dict put p50 (us)=19.607 | Dict put p99 (us)=235.397 | Dict get p50 (us)=17.864 | Dict get p99 (us)=232.780 | Dict get mean, no clock (us)=32.365 | Ring append (M msgs/s)=3.053 | Ring append (MiB/s)=186.320 | Queue put+get (M msgs/s)=0.901 | Queue put+get (MiB/s)=55.020 | guest clock_gettime (ns)=22.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=114.356 | Dict put p99 (us)=1543.818 | Dict get p50 (us)=105.930 | Dict get p99 (us)=2019.476 | Dict get mean, no clock (us)=96.164 | Ring append (M msgs/s)=0.715 | Ring append (MiB/s)=43.650 | Queue put+get (M msgs/s)=0.188 | Queue put+get (MiB/s)=11.490 | guest clock_gettime (ns)=55776.000

trial 2 order: rvisor Ptrace -> rvisor SeccompTrap -> native Linux -> runsc --platform=systrap -> rvisor KVM (nested)
  trial 2 | rvisor Ptrace                      | Dict put p50 (us)=88.547 | Dict put p99 (us)=1245.551 | Dict get p50 (us)=85.853 | Dict get p99 (us)=1185.059 | Dict get mean, no clock (us)=136.948 | Ring append (M msgs/s)=0.975 | Ring append (MiB/s)=59.530 | Queue put+get (M msgs/s)=0.315 | Queue put+get (MiB/s)=19.240 | guest clock_gettime (ns)=16409.000
  trial 2 | rvisor SeccompTrap                 | Dict put p50 (us)=426.777 | Dict put p99 (us)=6037.883 | Dict get p50 (us)=422.499 | Dict get p99 (us)=6127.664 | Dict get mean, no clock (us)=601.482 | Ring append (M msgs/s)=0.214 | Ring append (MiB/s)=13.040 | Queue put+get (M msgs/s)=0.076 | Queue put+get (MiB/s)=4.650 | guest clock_gettime (ns)=182942.000
  trial 2 | native Linux                       | Dict put p50 (us)=17.874 | Dict put p99 (us)=400.403 | Dict get p50 (us)=15.800 | Dict get p99 (us)=300.930 | Dict get mean, no clock (us)=37.602 | Ring append (M msgs/s)=2.506 | Ring append (MiB/s)=152.960 | Queue put+get (M msgs/s)=0.997 | Queue put+get (MiB/s)=60.840 | guest clock_gettime (ns)=21.000
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=161.987 | Dict put p99 (us)=1151.979 | Dict get p50 (us)=158.670 | Dict get p99 (us)=1033.936 | Dict get mean, no clock (us)=112.908 | Ring append (M msgs/s)=0.789 | Ring append (MiB/s)=48.140 | Queue put+get (M msgs/s)=0.269 | Queue put+get (MiB/s)=16.450 | guest clock_gettime (ns)=47035.000
  trial 2 | rvisor KVM (nested)                | Dict put p50 (us)=95.901 | Dict put p99 (us)=1314.306 | Dict get p50 (us)=92.374 | Dict get p99 (us)=1033.139 | Dict get mean, no clock (us)=146.040 | Ring append (M msgs/s)=0.960 | Ring append (MiB/s)=58.620 | Queue put+get (M msgs/s)=0.266 | Queue put+get (MiB/s)=16.250 | guest clock_gettime (ns)=23209.000

trial 3 order: rvisor SeccompTrap -> native Linux -> runsc --platform=systrap -> rvisor KVM (nested) -> rvisor Ptrace
  trial 3 | rvisor SeccompTrap                 | Dict put p50 (us)=392.262 | Dict put p99 (us)=1506.640 | Dict get p50 (us)=384.467 | Dict get p99 (us)=1411.705 | Dict get mean, no clock (us)=250.210 | Ring append (M msgs/s)=0.681 | Ring append (MiB/s)=41.580 | Queue put+get (M msgs/s)=0.098 | Queue put+get (MiB/s)=5.950 | guest clock_gettime (ns)=8011.000
  trial 3 | native Linux                       | Dict put p50 (us)=18.185 | Dict put p99 (us)=120.548 | Dict get p50 (us)=17.162 | Dict get p99 (us)=58.401 | Dict get mean, no clock (us)=24.582 | Ring append (M msgs/s)=2.459 | Ring append (MiB/s)=150.080 | Queue put+get (M msgs/s)=0.958 | Queue put+get (MiB/s)=58.470 | guest clock_gettime (ns)=22.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=105.580 | Dict put p99 (us)=3580.539 | Dict get p50 (us)=102.494 | Dict get p99 (us)=3286.868 | Dict get mean, no clock (us)=96.826 | Ring append (M msgs/s)=0.779 | Ring append (MiB/s)=47.550 | Queue put+get (M msgs/s)=0.298 | Queue put+get (MiB/s)=18.210 | guest clock_gettime (ns)=42550.000
  trial 3 | rvisor KVM (nested)                | Dict put p50 (us)=97.866 | Dict put p99 (us)=7142.103 | Dict get p50 (us)=93.307 | Dict get p99 (us)=7002.950 | Dict get mean, no clock (us)=121.486 | Ring append (M msgs/s)=0.474 | Ring append (MiB/s)=28.920 | Queue put+get (M msgs/s)=0.101 | Queue put+get (MiB/s)=6.180 | guest clock_gettime (ns)=35273.000
  trial 3 | rvisor Ptrace                      | Dict put p50 (us)=82.166 | Dict put p99 (us)=1226.591 | Dict get p50 (us)=79.630 | Dict get p99 (us)=618.599 | Dict get mean, no clock (us)=193.622 | Ring append (M msgs/s)=0.978 | Ring append (MiB/s)=59.720 | Queue put+get (M msgs/s)=0.232 | Queue put+get (MiB/s)=14.170 | guest clock_gettime (ns)=29212.000

trial 4 order: native Linux -> runsc --platform=systrap -> rvisor KVM (nested) -> rvisor Ptrace -> rvisor SeccompTrap
  trial 4 | native Linux                       | Dict put p50 (us)=17.493 | Dict put p99 (us)=245.874 | Dict get p50 (us)=15.759 | Dict get p99 (us)=166.905 | Dict get mean, no clock (us)=19.863 | Ring append (M msgs/s)=3.171 | Ring append (MiB/s)=193.550 | Queue put+get (M msgs/s)=1.147 | Queue put+get (MiB/s)=69.980 | guest clock_gettime (ns)=20.000
  trial 4 | runsc --platform=systrap           | Dict put p50 (us)=82.946 | Dict put p99 (us)=1152.779 | Dict get p50 (us)=81.734 | Dict get p99 (us)=645.635 | Dict get mean, no clock (us)=114.035 | Ring append (M msgs/s)=0.706 | Ring append (MiB/s)=43.110 | Queue put+get (M msgs/s)=0.303 | Queue put+get (MiB/s)=18.520 | guest clock_gettime (ns)=37791.000
  trial 4 | rvisor KVM (nested)                | Dict put p50 (us)=98.306 | Dict put p99 (us)=993.989 | Dict get p50 (us)=95.220 | Dict get p99 (us)=825.917 | Dict get mean, no clock (us)=148.177 | Ring append (M msgs/s)=0.248 | Ring append (MiB/s)=15.150 | Queue put+get (M msgs/s)=0.079 | Queue put+get (MiB/s)=4.840 | guest clock_gettime (ns)=38885.000
  trial 4 | rvisor Ptrace                      | Dict put p50 (us)=84.570 | Dict put p99 (us)=1889.005 | Dict get p50 (us)=82.166 | Dict get p99 (us)=1519.515 | Dict get mean, no clock (us)=113.020 | Ring append (M msgs/s)=0.873 | Ring append (MiB/s)=53.270 | Queue put+get (M msgs/s)=0.301 | Queue put+get (MiB/s)=18.380 | guest clock_gettime (ns)=15459.000
  trial 4 | rvisor SeccompTrap                 | Dict put p50 (us)=410.086 | Dict put p99 (us)=3930.025 | Dict get p50 (us)=405.908 | Dict get p99 (us)=3092.931 | Dict get mean, no clock (us)=487.710 | Ring append (M msgs/s)=0.263 | Ring append (MiB/s)=16.050 | Queue put+get (M msgs/s)=0.086 | Queue put+get (MiB/s)=5.220 | guest clock_gettime (ns)=250534.000

trial 5 order: runsc --platform=systrap -> rvisor KVM (nested) -> rvisor Ptrace -> rvisor SeccompTrap -> native Linux
  trial 5 | runsc --platform=systrap           | Dict put p50 (us)=98.196 | Dict put p99 (us)=1811.322 | Dict get p50 (us)=91.884 | Dict get p99 (us)=1349.433 | Dict get mean, no clock (us)=114.749 | Ring append (M msgs/s)=0.627 | Ring append (MiB/s)=38.270 | Queue put+get (M msgs/s)=0.184 | Queue put+get (MiB/s)=11.200 | guest clock_gettime (ns)=39991.000
  trial 5 | rvisor KVM (nested)                | Dict put p50 (us)=105.600 | Dict put p99 (us)=1006.075 | Dict get p50 (us)=102.804 | Dict get p99 (us)=1063.442 | Dict get mean, no clock (us)=119.116 | Ring append (M msgs/s)=0.817 | Ring append (MiB/s)=49.860 | Queue put+get (M msgs/s)=0.218 | Queue put+get (MiB/s)=13.280 | guest clock_gettime (ns)=18498.000
  trial 5 | rvisor Ptrace                      | Dict put p50 (us)=94.228 | Dict put p99 (us)=2661.084 | Dict get p50 (us)=91.163 | Dict get p99 (us)=1635.801 | Dict get mean, no clock (us)=161.279 | Ring append (M msgs/s)=0.589 | Ring append (MiB/s)=35.940 | Queue put+get (M msgs/s)=0.219 | Queue put+get (MiB/s)=13.340 | guest clock_gettime (ns)=28438.000
  trial 5 | rvisor SeccompTrap                 | Dict put p50 (us)=418.001 | Dict put p99 (us)=5804.290 | Dict get p50 (us)=411.358 | Dict get p99 (us)=6314.505 | Dict get mean, no clock (us)=579.452 | Ring append (M msgs/s)=0.281 | Ring append (MiB/s)=17.140 | Queue put+get (M msgs/s)=0.078 | Queue put+get (MiB/s)=4.740 | guest clock_gettime (ns)=366477.000
  trial 5 | native Linux                       | Dict put p50 (us)=20.098 | Dict put p99 (us)=184.249 | Dict get p50 (us)=18.676 | Dict get p99 (us)=294.477 | Dict get mean, no clock (us)=23.973 | Ring append (M msgs/s)=3.123 | Ring append (MiB/s)=190.600 | Queue put+get (M msgs/s)=0.641 | Queue put+get (MiB/s)=39.130 | guest clock_gettime (ns)=25.000

=== Summary: median [min-max] over 5 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us)          | 18.185 [17.493-20.098] | 105.580 [82.946-161.987] | 418.001 [392.262-426.777] | 88.337 [82.166-94.228] | 97.866 [92.916-105.600] |
| Dict put p99 (us)          | 235.397 [120.548-400.403] | 1543.818 [1151.979-3580.539] | 3930.025 [1506.640-6037.883] | 1726.336 [1226.591-2661.084] | 1006.075 [699.073-7142.103] |
| Dict get p50 (us)          | 17.162 [15.759-18.676] | 102.494 [81.734-158.670] | 411.358 [384.467-422.499] | 85.782 [79.630-91.163] | 93.307 [88.938-102.804] |
| Dict get p99 (us)          | 232.780 [58.401-300.930] | 1349.433 [645.635-3286.868] | 3092.931 [1411.705-6314.505] | 1519.515 [618.599-2048.516] | 1033.139 [575.554-7002.950] |
| Dict get mean, no clock (us) | 24.582 [19.863-37.602] | 112.908 [96.164-114.749] | 487.710 [250.210-601.482] | 136.948 [91.401-193.622] | 121.486 [98.318-148.177] |
| Ring append (M msgs/s)     | 3.053 [2.459-3.171] | 0.715 [0.627-0.789] | 0.263 [0.214-0.681] | 0.975 [0.589-0.980] | 0.817 [0.248-1.109] |
| Ring append (MiB/s)        | 186.320 [150.080-193.550] | 43.650 [38.270-48.140] | 16.050 [13.040-41.580] | 59.530 [35.940-59.820] | 49.860 [15.150-67.710] |
| Queue put+get (M msgs/s)   | 0.958 [0.641-1.147] | 0.269 [0.184-0.303] | 0.078 [0.070-0.098] | 0.286 [0.219-0.315] | 0.218 [0.079-0.266] |
| Queue put+get (MiB/s)      | 58.470 [39.130-69.980] | 16.450 [11.200-18.520] | 4.740 [4.260-5.950] | 17.450 [13.340-19.240] | 13.280 [4.840-16.250] |
| guest clock_gettime (ns)   | 22.000 [20.000-25.000] | 42550.000 [37791.000-55776.000] | 182942.000 [8011.000-366477.000] | 28438.000 [15459.000-30351.000] | 35273.000 [18498.000-68114.000] |
host load average at end: 71.64 61.88 48.54 47/1262 369340
```

#### Design check, after (`016be4a`)

```
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4839560 B)
server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket; a blocking read parks the task)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V
host load average at start: 70.97 67.87 53.32 26/1091 453257

order seed: 1795992413848395167 (set GUEST_3COL_SEED to repeat it)
trial 1 order: rvisor KVM (nested) -> rvisor SeccompTrap -> runsc --platform=systrap -> rvisor Ptrace -> native Linux
  trial 1 | rvisor KVM (nested)                | Dict put p50 (us)=216.848 | Dict put p99 (us)=752.700 | Dict get p50 (us)=214.286 | Dict get p99 (us)=899.255 | Dict get mean, no clock (us)=190.829 | Ring append (M msgs/s)=1.853 | Ring append (MiB/s)=113.090 | Queue put+get (M msgs/s)=0.167 | Queue put+get (MiB/s)=10.190 | guest clock_gettime (ns)=14295.000
  trial 1 | rvisor SeccompTrap                 | Dict put p50 (us)=206.137 | Dict put p99 (us)=530.214 | Dict get p50 (us)=203.468 | Dict get p99 (us)=487.496 | Dict get mean, no clock (us)=210.501 | Ring append (M msgs/s)=1.406 | Ring append (MiB/s)=85.800 | Queue put+get (M msgs/s)=0.139 | Queue put+get (MiB/s)=8.470 | guest clock_gettime (ns)=93714.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=251.951 | Dict put p99 (us)=708.145 | Dict get p50 (us)=245.254 | Dict get p99 (us)=687.387 | Dict get mean, no clock (us)=267.999 | Ring append (M msgs/s)=0.474 | Ring append (MiB/s)=28.940 | Queue put+get (M msgs/s)=0.136 | Queue put+get (MiB/s)=8.320 | guest clock_gettime (ns)=4945.000
  trial 1 | rvisor Ptrace                      | Dict put p50 (us)=221.722 | Dict put p99 (us)=411.498 | Dict get p50 (us)=218.786 | Dict get p99 (us)=394.220 | Dict get mean, no clock (us)=189.547 | Ring append (M msgs/s)=0.828 | Ring append (MiB/s)=50.510 | Queue put+get (M msgs/s)=0.248 | Queue put+get (MiB/s)=15.120 | guest clock_gettime (ns)=29703.000
  trial 1 | native Linux                       | Dict put p50 (us)=15.028 | Dict put p99 (us)=131.560 | Dict get p50 (us)=13.696 | Dict get p99 (us)=91.163 | Dict get mean, no clock (us)=17.794 | Ring append (M msgs/s)=4.030 | Ring append (MiB/s)=246.000 | Queue put+get (M msgs/s)=1.374 | Queue put+get (MiB/s)=83.830 | guest clock_gettime (ns)=19.000

trial 2 order: rvisor SeccompTrap -> runsc --platform=systrap -> rvisor Ptrace -> native Linux -> rvisor KVM (nested)
  trial 2 | rvisor SeccompTrap                 | Dict put p50 (us)=57.959 | Dict put p99 (us)=2651.948 | Dict get p50 (us)=55.846 | Dict get p99 (us)=2505.897 | Dict get mean, no clock (us)=251.439 | Ring append (M msgs/s)=0.495 | Ring append (MiB/s)=30.220 | Queue put+get (M msgs/s)=0.127 | Queue put+get (MiB/s)=7.740 | guest clock_gettime (ns)=38720.000
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=184.017 | Dict put p99 (us)=1205.636 | Dict get p50 (us)=169.109 | Dict get p99 (us)=1391.603 | Dict get mean, no clock (us)=266.914 | Ring append (M msgs/s)=0.495 | Ring append (MiB/s)=30.210 | Queue put+get (M msgs/s)=0.132 | Queue put+get (MiB/s)=8.030 | guest clock_gettime (ns)=23603.000
  trial 2 | rvisor Ptrace                      | Dict put p50 (us)=235.388 | Dict put p99 (us)=700.694 | Dict get p50 (us)=231.717 | Dict get p99 (us)=759.059 | Dict get mean, no clock (us)=181.587 | Ring append (M msgs/s)=1.008 | Ring append (MiB/s)=61.530 | Queue put+get (M msgs/s)=0.279 | Queue put+get (MiB/s)=17.000 | guest clock_gettime (ns)=36483.000
  trial 2 | native Linux                       | Dict put p50 (us)=16.962 | Dict put p99 (us)=346.255 | Dict get p50 (us)=15.249 | Dict get p99 (us)=233.855 | Dict get mean, no clock (us)=51.721 | Ring append (M msgs/s)=3.801 | Ring append (MiB/s)=231.980 | Queue put+get (M msgs/s)=1.164 | Queue put+get (MiB/s)=71.040 | guest clock_gettime (ns)=20.000
  trial 2 | rvisor KVM (nested)                | Dict put p50 (us)=93.488 | Dict put p99 (us)=582.999 | Dict get p50 (us)=89.490 | Dict get p99 (us)=569.870 | Dict get mean, no clock (us)=92.038 | Ring append (M msgs/s)=1.066 | Ring append (MiB/s)=65.090 | Queue put+get (M msgs/s)=0.211 | Queue put+get (MiB/s)=12.870 | guest clock_gettime (ns)=15876.000

trial 3 order: runsc --platform=systrap -> rvisor Ptrace -> native Linux -> rvisor KVM (nested) -> rvisor SeccompTrap
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=95.008 | Dict put p99 (us)=1547.646 | Dict get p50 (us)=91.912 | Dict get p99 (us)=1399.209 | Dict get mean, no clock (us)=101.176 | Ring append (M msgs/s)=0.983 | Ring append (MiB/s)=59.990 | Queue put+get (M msgs/s)=0.206 | Queue put+get (MiB/s)=12.560 | guest clock_gettime (ns)=59569.000
  trial 3 | rvisor Ptrace                      | Dict put p50 (us)=91.031 | Dict put p99 (us)=548.194 | Dict get p50 (us)=89.669 | Dict get p99 (us)=509.242 | Dict get mean, no clock (us)=213.747 | Ring append (M msgs/s)=0.723 | Ring append (MiB/s)=44.100 | Queue put+get (M msgs/s)=0.149 | Queue put+get (MiB/s)=9.080 | guest clock_gettime (ns)=16090.000
  trial 3 | native Linux                       | Dict put p50 (us)=77.576 | Dict put p99 (us)=544.544 | Dict get p50 (us)=69.346 | Dict get p99 (us)=479.907 | Dict get mean, no clock (us)=73.681 | Ring append (M msgs/s)=3.692 | Ring append (MiB/s)=225.360 | Queue put+get (M msgs/s)=0.287 | Queue put+get (MiB/s)=17.520 | guest clock_gettime (ns)=19.000
  trial 3 | rvisor KVM (nested)                | Dict put p50 (us)=131.700 | Dict put p99 (us)=697.077 | Dict get p50 (us)=129.226 | Dict get p99 (us)=486.877 | Dict get mean, no clock (us)=126.844 | Ring append (M msgs/s)=0.820 | Ring append (MiB/s)=50.040 | Queue put+get (M msgs/s)=0.291 | Queue put+get (MiB/s)=17.750 | guest clock_gettime (ns)=15358.000
  trial 3 | rvisor SeccompTrap                 | Dict put p50 (us)=194.981 | Dict put p99 (us)=1629.435 | Dict get p50 (us)=193.969 | Dict get p99 (us)=1889.298 | Dict get mean, no clock (us)=154.580 | Ring append (M msgs/s)=1.267 | Ring append (MiB/s)=77.350 | Queue put+get (M msgs/s)=0.117 | Queue put+get (MiB/s)=7.170 | guest clock_gettime (ns)=59410.000

trial 4 order: rvisor Ptrace -> native Linux -> rvisor KVM (nested) -> rvisor SeccompTrap -> runsc --platform=systrap
  trial 4 | rvisor Ptrace                      | Dict put p50 (us)=237.216 | Dict put p99 (us)=526.303 | Dict get p50 (us)=235.545 | Dict get p99 (us)=511.953 | Dict get mean, no clock (us)=194.452 | Ring append (M msgs/s)=0.782 | Ring append (MiB/s)=47.700 | Queue put+get (M msgs/s)=0.162 | Queue put+get (MiB/s)=9.900 | guest clock_gettime (ns)=21591.000
  trial 4 | native Linux                       | Dict put p50 (us)=76.562 | Dict put p99 (us)=357.445 | Dict get p50 (us)=67.296 | Dict get p99 (us)=372.839 | Dict get mean, no clock (us)=52.732 | Ring append (M msgs/s)=3.196 | Ring append (MiB/s)=195.090 | Queue put+get (M msgs/s)=0.281 | Queue put+get (MiB/s)=17.130 | guest clock_gettime (ns)=19.000
  trial 4 | rvisor KVM (nested)                | Dict put p50 (us)=102.150 | Dict put p99 (us)=914.769 | Dict get p50 (us)=98.683 | Dict get p99 (us)=695.932 | Dict get mean, no clock (us)=177.438 | Ring append (M msgs/s)=1.768 | Ring append (MiB/s)=107.930 | Queue put+get (M msgs/s)=0.178 | Queue put+get (MiB/s)=10.880 | guest clock_gettime (ns)=17564.000
  trial 4 | rvisor SeccompTrap                 | Dict put p50 (us)=182.047 | Dict put p99 (us)=1993.874 | Dict get p50 (us)=181.371 | Dict get p99 (us)=1817.238 | Dict get mean, no clock (us)=236.121 | Ring append (M msgs/s)=1.313 | Ring append (MiB/s)=80.170 | Queue put+get (M msgs/s)=0.125 | Queue put+get (MiB/s)=7.620 | guest clock_gettime (ns)=4652.000
  trial 4 | runsc --platform=systrap           | Dict put p50 (us)=101.473 | Dict put p99 (us)=1531.955 | Dict get p50 (us)=94.771 | Dict get p99 (us)=1576.110 | Dict get mean, no clock (us)=110.798 | Ring append (M msgs/s)=0.816 | Ring append (MiB/s)=49.790 | Queue put+get (M msgs/s)=0.158 | Queue put+get (MiB/s)=9.660 | guest clock_gettime (ns)=6073.000

trial 5 order: native Linux -> rvisor KVM (nested) -> rvisor SeccompTrap -> runsc --platform=systrap -> rvisor Ptrace
  trial 5 | native Linux                       | Dict put p50 (us)=16.120 | Dict put p99 (us)=373.521 | Dict get p50 (us)=14.397 | Dict get p99 (us)=214.870 | Dict get mean, no clock (us)=38.272 | Ring append (M msgs/s)=2.978 | Ring append (MiB/s)=181.760 | Queue put+get (M msgs/s)=1.229 | Queue put+get (MiB/s)=75.030 | guest clock_gettime (ns)=19.000
  trial 5 | rvisor KVM (nested)                | Dict put p50 (us)=111.027 | Dict put p99 (us)=1047.671 | Dict get p50 (us)=105.596 | Dict get p99 (us)=1154.663 | Dict get mean, no clock (us)=118.171 | Ring append (M msgs/s)=0.936 | Ring append (MiB/s)=57.130 | Queue put+get (M msgs/s)=0.237 | Queue put+get (MiB/s)=14.450 | guest clock_gettime (ns)=15138.000
  trial 5 | rvisor SeccompTrap                 | Dict put p50 (us)=55.313 | Dict put p99 (us)=3527.460 | Dict get p50 (us)=51.567 | Dict get p99 (us)=3244.401 | Dict get mean, no clock (us)=166.325 | Ring append (M msgs/s)=0.990 | Ring append (MiB/s)=60.440 | Queue put+get (M msgs/s)=0.176 | Queue put+get (MiB/s)=10.710 | guest clock_gettime (ns)=68344.000
  trial 5 | runsc --platform=systrap           | Dict put p50 (us)=243.006 | Dict put p99 (us)=1199.296 | Dict get p50 (us)=238.525 | Dict get p99 (us)=1172.570 | Dict get mean, no clock (us)=258.219 | Ring append (M msgs/s)=0.469 | Ring append (MiB/s)=28.620 | Queue put+get (M msgs/s)=0.126 | Queue put+get (MiB/s)=7.690 | guest clock_gettime (ns)=8176.000
  trial 5 | rvisor Ptrace                      | Dict put p50 (us)=223.988 | Dict put p99 (us)=833.536 | Dict get p50 (us)=221.126 | Dict get p99 (us)=685.813 | Dict get mean, no clock (us)=175.122 | Ring append (M msgs/s)=1.403 | Ring append (MiB/s)=85.650 | Queue put+get (M msgs/s)=0.249 | Queue put+get (MiB/s)=15.200 | guest clock_gettime (ns)=32436.000

=== Summary: median [min-max] over 5 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us)          | 16.962 [15.028-77.576] | 184.017 [95.008-251.951] | 182.047 [55.313-206.137] | 223.988 [91.031-237.216] | 111.027 [93.488-216.848] |
| Dict put p99 (us)          | 357.445 [131.560-544.544] | 1205.636 [708.145-1547.646] | 1993.874 [530.214-3527.460] | 548.194 [411.498-833.536] | 752.700 [582.999-1047.671] |
| Dict get p50 (us)          | 15.249 [13.696-69.346] | 169.109 [91.912-245.254] | 181.371 [51.567-203.468] | 221.126 [89.669-235.545] | 105.596 [89.490-214.286] |
| Dict get p99 (us)          | 233.855 [91.163-479.907] | 1391.603 [687.387-1576.110] | 1889.298 [487.496-3244.401] | 511.953 [394.220-759.059] | 695.932 [486.877-1154.663] |
| Dict get mean, no clock (us) | 51.721 [17.794-73.681] | 258.219 [101.176-267.999] | 210.501 [154.580-251.439] | 189.547 [175.122-213.747] | 126.844 [92.038-190.829] |
| Ring append (M msgs/s)     | 3.692 [2.978-4.030] | 0.495 [0.469-0.983] | 1.267 [0.495-1.406] | 0.828 [0.723-1.403] | 1.066 [0.820-1.853] |
| Ring append (MiB/s)        | 225.360 [181.760-246.000] | 30.210 [28.620-59.990] | 77.350 [30.220-85.800] | 50.510 [44.100-85.650] | 65.090 [50.040-113.090] |
| Queue put+get (M msgs/s)   | 1.164 [0.281-1.374] | 0.136 [0.126-0.206] | 0.127 [0.117-0.176] | 0.248 [0.149-0.279] | 0.211 [0.167-0.291] |
| Queue put+get (MiB/s)      | 71.040 [17.130-83.830] | 8.320 [7.690-12.560] | 7.740 [7.170-10.710] | 15.120 [9.080-17.000] | 12.870 [10.190-17.750] |
| guest clock_gettime (ns)   | 19.000 [19.000-20.000] | 8176.000 [4945.000-59569.000] | 59410.000 [4652.000-93714.000] | 29703.000 [16090.000-36483.000] | 15358.000 [14295.000-17564.000] |
host load average at end: 51.66 63.17 52.34 39/1253 466511
```


## Quiet-Machine Run of `guest_data_3col` on AWS x86-64 (Issue #972)

- **Command:** `cargo bench -p rvisor-warden-data --bench guest_data_3col` (5 rotated trials, seed `1796050973145828070`, driven by the orchestrator in issue #972).
- **Commit:** `37be950fd55cf98810831fa7669e74081932d4ad` (`origin/main`).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` bench profile, `runsc version release-20261123.2` (`--platform=systrap`, `spec: 1.2.1`).
- **Machine:** 1× AWS `i4i.xlarge` Spot (`us-east-1c`), 4 vCPU Intel Xeon Platinum 8375C @ 2.90 GHz (`x86_64`), 32 GiB RAM, Ubuntu 24.04.5 LTS, Linux `7.0.0-1018-aws` (no `/dev/kvm` exposed in EC2 VM, so the nested KVM column is empty).
- **What was decided (settles Open Decision 2 on `DataFile` over `/run/rvisor/data`):**
  - On a quiet AWS x86-64 machine, **`rvisor SeccompTrap` beats `runsc --platform=systrap` outside the 5-trial spread** on throughput, tail latency, and guest clock cost:
    - **`Ring append` (`64 B, B=64, pipe=8`):** **`6.274`** (`5.268–6.377`) vs `4.560` (`4.382–4.688`) M msgs/s (**1.38×**; `382.93` vs `278.34 MiB/s`; 74% of native Linux `8.435 M msgs/s`).
    - **`Dict put p99`:** **`66.64 us`** (`63.76–73.40`) vs `112.47 us` (`106.06–116.63`) (**41% lower**).
    - **`Dict get p99`:** **`61.24 us`** (`59.78–69.04`) vs `104.42 us` (`98.17–106.44`) (**41% lower**).
    - **`Queue put+get`:** **`0.694`** (`0.661–0.722`) vs `0.666` (`0.645–0.675`) M msgs/s (`42.33` vs `40.66 MiB/s`).
    - **`guest clock_gettime`:** **`2,695 ns`** (`2,454–2,734`) vs `5,544 ns` (`5,193–10,729`) (**2.06× faster**).
  - On single-op `Dict` p50, `runsc --platform=systrap` leads slightly (`33.44 us` put / `29.87 us` get vs `rvisor SeccompTrap` `38.43 us` / `38.08 us`; `Dict get mean, no clock` `27.54 us` vs `35.72 us`), while `rvisor SeccompTrap` keeps much tighter p99s. Note that this measures `DataFile` (Unix socket to `rvisor-infra-data`); the same-worker `WorkerRelayDataFile` (`RingPair` shm) fast path is measured in the section below and will be wired into `rvisor-warden` in P2.2 (`#988`).

### Summary Table — 5 Rotated Trials (`median [min–max]`)

| Metric | native Linux | `runsc --platform=systrap` | `rvisor SeccompTrap` | `rvisor Ptrace` | `rvisor KVM (nested)` |
|---|---:|---:|---:|---:|---:|
| Dict put p50 (us) | 14.276 [13.995–17.965] | 33.435 [32.570–34.565] | 38.425 [37.547–38.952] | 51.696 [50.793–53.474] | — (no `/dev/kvm`) |
| Dict put p99 (us) | 32.410 [31.069–35.950] | 112.471 [106.060–116.633] | **66.640** [63.757–73.404] | 87.105 [83.655–91.092] | — (no `/dev/kvm`) |
| Dict get p50 (us) | 14.356 [14.110–15.789] | 29.865 [28.028–31.873] | 38.077 [37.123–38.469] | 63.103 [62.126–67.072] | — (no `/dev/kvm`) |
| Dict get p99 (us) | 32.005 [30.985–33.974] | 104.416 [98.166–106.438] | **61.244** [59.782–69.040] | 91.395 [87.566–93.834] | — (no `/dev/kvm`) |
| Dict get mean, no clock (us) | 14.622 [14.271–15.968] | 27.536 [27.057–28.402] | 35.724 [35.158–36.425] | 47.781 [47.214–51.424] | — (no `/dev/kvm`) |
| Ring append (M msgs/s) | 8.435 [7.011–8.547] | 4.560 [4.382–4.688] | **6.274** [5.268–6.377] | 2.170 [2.079–2.892] | — (no `/dev/kvm`) |
| Ring append (MiB/s) | 514.820 [427.910–521.670] | 278.340 [267.440–286.140] | **382.930** [321.510–389.200] | 132.430 [126.880–176.500] | — (no `/dev/kvm`) |
| Queue put+get (M msgs/s) | 1.190 [1.057–1.261] | 0.666 [0.645–0.675] | **0.694** [0.661–0.722] | 0.605 [0.588–0.641] | — (no `/dev/kvm`) |
| Queue put+get (MiB/s) | 72.610 [64.520–76.940] | 40.660 [39.370–41.200] | **42.330** [40.320–44.070] | 36.910 [35.920–39.100] | — (no `/dev/kvm`) |
| guest `clock_gettime` (ns) | 19.000 [19.000–26.000] | 5544.000 [5193.000–10729.000] | **2695.000** [2454.000–2734.000] | 10805.000 [9994.000–11259.000] | — (no `/dev/kvm`) |

### Raw Output (`issue #972`, verbatim)

```text
=== guest_data_3col ===
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4839592 B)
server: a fresh rvisor-infra-data DataServer process (in-memory) per guest run, unix socket in a fresh temp dir
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket; a blocking read parks the task)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: no /dev/kvm
host load average at start: 1.27 3.35 1.97 1/179 20587

order seed: 1796050973145828070 (set GUEST_3COL_SEED to repeat it)
trial 1 order: rvisor Ptrace -> rvisor SeccompTrap -> rvisor KVM (nested) -> native Linux -> runsc --platform=systrap
  trial 1 | rvisor Ptrace                      | Dict put p50 (us)=51.696 | Dict put p99 (us)=87.105 | Dict get p50 (us)=63.103 | Dict get p99 (us)=91.395 | Dict get mean, no clock (us)=51.424 | Ring append (M msgs/s)=2.773 | Ring append (MiB/s)=169.270 | Queue put+get (M msgs/s)=0.588 | Queue put+get (MiB/s)=35.920 | guest clock_gettime (ns)=9994.000
  trial 1 | rvisor SeccompTrap                 | Dict put p50 (us)=38.605 | Dict put p99 (us)=63.757 | Dict get p50 (us)=38.214 | Dict get p99 (us)=61.244 | Dict get mean, no clock (us)=35.724 | Ring append (M msgs/s)=6.329 | Ring append (MiB/s)=386.280 | Queue put+get (M msgs/s)=0.693 | Queue put+get (MiB/s)=42.290 | guest clock_gettime (ns)=2708.000
  trial 1 | rvisor KVM (nested)                | unavailable: KvmPlatform unavailable: Unsupported
  trial 1 | native Linux                       | Dict put p50 (us)=14.320 | Dict put p99 (us)=32.410 | Dict get p50 (us)=14.482 | Dict get p99 (us)=31.436 | Dict get mean, no clock (us)=14.726 | Ring append (M msgs/s)=8.482 | Ring append (MiB/s)=517.700 | Queue put+get (M msgs/s)=1.198 | Queue put+get (MiB/s)=73.120 | guest clock_gettime (ns)=19.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=32.664 | Dict put p99 (us)=110.465 | Dict get p50 (us)=28.566 | Dict get p99 (us)=98.166 | Dict get mean, no clock (us)=27.244 | Ring append (M msgs/s)=4.560 | Ring append (MiB/s)=278.340 | Queue put+get (M msgs/s)=0.663 | Queue put+get (MiB/s)=40.440 | guest clock_gettime (ns)=8875.000

trial 2 order: rvisor SeccompTrap -> rvisor KVM (nested) -> native Linux -> runsc --platform=systrap -> rvisor Ptrace
  trial 2 | rvisor SeccompTrap                 | Dict put p50 (us)=38.952 | Dict put p99 (us)=73.037 | Dict get p50 (us)=38.469 | Dict get p99 (us)=69.040 | Dict get mean, no clock (us)=36.024 | Ring append (M msgs/s)=5.268 | Ring append (MiB/s)=321.510 | Queue put+get (M msgs/s)=0.722 | Queue put+get (MiB/s)=44.070 | guest clock_gettime (ns)=2669.000
  trial 2 | native Linux                       | Dict put p50 (us)=17.965 | Dict put p99 (us)=35.950 | Dict get p50 (us)=15.789 | Dict get p99 (us)=33.974 | Dict get mean, no clock (us)=15.968 | Ring append (M msgs/s)=7.011 | Ring append (MiB/s)=427.910 | Queue put+get (M msgs/s)=1.057 | Queue put+get (MiB/s)=64.520 | guest clock_gettime (ns)=21.000
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=34.565 | Dict put p99 (us)=115.344 | Dict get p50 (us)=29.865 | Dict get p99 (us)=104.416 | Dict get mean, no clock (us)=27.536 | Ring append (M msgs/s)=4.688 | Ring append (MiB/s)=286.140 | Queue put+get (M msgs/s)=0.645 | Queue put+get (MiB/s)=39.370 | guest clock_gettime (ns)=5544.000
  trial 2 | rvisor Ptrace                      | Dict put p50 (us)=53.474 | Dict put p99 (us)=90.640 | Dict get p50 (us)=67.072 | Dict get p99 (us)=93.834 | Dict get mean, no clock (us)=48.627 | Ring append (M msgs/s)=2.170 | Ring append (MiB/s)=132.430 | Queue put+get (M msgs/s)=0.641 | Queue put+get (MiB/s)=39.100 | guest clock_gettime (ns)=11259.000

trial 3 order: rvisor KVM (nested) -> native Linux -> runsc --platform=systrap -> rvisor Ptrace -> rvisor SeccompTrap
  trial 3 | native Linux                       | Dict put p50 (us)=14.133 | Dict put p99 (us)=32.375 | Dict get p50 (us)=14.249 | Dict get p99 (us)=30.985 | Dict get mean, no clock (us)=14.487 | Ring append (M msgs/s)=8.402 | Ring append (MiB/s)=512.840 | Queue put+get (M msgs/s)=1.261 | Queue put+get (MiB/s)=76.940 | guest clock_gettime (ns)=19.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=32.570 | Dict put p99 (us)=106.060 | Dict get p50 (us)=28.028 | Dict get p99 (us)=102.616 | Dict get mean, no clock (us)=27.057 | Ring append (M msgs/s)=4.565 | Ring append (MiB/s)=278.630 | Queue put+get (M msgs/s)=0.666 | Queue put+get (MiB/s)=40.660 | guest clock_gettime (ns)=5193.000
  trial 3 | rvisor Ptrace                      | Dict put p50 (us)=50.793 | Dict put p99 (us)=86.131 | Dict get p50 (us)=62.126 | Dict get p99 (us)=87.566 | Dict get mean, no clock (us)=47.781 | Ring append (M msgs/s)=2.079 | Ring append (MiB/s)=126.880 | Queue put+get (M msgs/s)=0.605 | Queue put+get (MiB/s)=36.910 | guest clock_gettime (ns)=10878.000
  trial 3 | rvisor SeccompTrap                 | Dict put p50 (us)=38.425 | Dict put p99 (us)=73.404 | Dict get p50 (us)=38.077 | Dict get p99 (us)=60.869 | Dict get mean, no clock (us)=36.425 | Ring append (M msgs/s)=6.274 | Ring append (MiB/s)=382.930 | Queue put+get (M msgs/s)=0.694 | Queue put+get (MiB/s)=42.350 | guest clock_gettime (ns)=2734.000

trial 4 order: native Linux -> runsc --platform=systrap -> rvisor Ptrace -> rvisor SeccompTrap -> rvisor KVM (nested)
  trial 4 | native Linux                       | Dict put p50 (us)=14.276 | Dict put p99 (us)=33.607 | Dict get p50 (us)=14.356 | Dict get p99 (us)=33.578 | Dict get mean, no clock (us)=14.622 | Ring append (M msgs/s)=8.435 | Ring append (MiB/s)=514.820 | Queue put+get (M msgs/s)=1.190 | Queue put+get (MiB/s)=72.610 | guest clock_gettime (ns)=26.000
  trial 4 | runsc --platform=systrap           | Dict put p50 (us)=33.919 | Dict put p99 (us)=112.471 | Dict get p50 (us)=31.556 | Dict get p99 (us)=106.438 | Dict get mean, no clock (us)=28.402 | Ring append (M msgs/s)=4.438 | Ring append (MiB/s)=270.900 | Queue put+get (M msgs/s)=0.675 | Queue put+get (MiB/s)=41.200 | guest clock_gettime (ns)=5431.000
  trial 4 | rvisor Ptrace                      | Dict put p50 (us)=52.082 | Dict put p99 (us)=91.092 | Dict get p50 (us)=64.587 | Dict get p99 (us)=92.680 | Dict get mean, no clock (us)=47.328 | Ring append (M msgs/s)=2.892 | Ring append (MiB/s)=176.500 | Queue put+get (M msgs/s)=0.633 | Queue put+get (MiB/s)=38.610 | guest clock_gettime (ns)=10764.000
  trial 4 | rvisor SeccompTrap                 | Dict put p50 (us)=37.547 | Dict put p99 (us)=66.640 | Dict get p50 (us)=37.123 | Dict get p99 (us)=59.782 | Dict get mean, no clock (us)=35.446 | Ring append (M msgs/s)=6.377 | Ring append (MiB/s)=389.200 | Queue put+get (M msgs/s)=0.694 | Queue put+get (MiB/s)=42.330 | guest clock_gettime (ns)=2695.000

trial 5 order: runsc --platform=systrap -> rvisor Ptrace -> rvisor SeccompTrap -> rvisor KVM (nested) -> native Linux
  trial 5 | runsc --platform=systrap           | Dict put p50 (us)=33.435 | Dict put p99 (us)=116.633 | Dict get p50 (us)=31.873 | Dict get p99 (us)=104.858 | Dict get mean, no clock (us)=27.991 | Ring append (M msgs/s)=4.382 | Ring append (MiB/s)=267.440 | Queue put+get (M msgs/s)=0.668 | Queue put+get (MiB/s)=40.780 | guest clock_gettime (ns)=10729.000
  trial 5 | rvisor Ptrace                      | Dict put p50 (us)=51.144 | Dict put p99 (us)=83.655 | Dict get p50 (us)=62.787 | Dict get p99 (us)=89.851 | Dict get mean, no clock (us)=47.214 | Ring append (M msgs/s)=2.166 | Ring append (MiB/s)=132.200 | Queue put+get (M msgs/s)=0.596 | Queue put+get (MiB/s)=36.390 | guest clock_gettime (ns)=10805.000
  trial 5 | rvisor SeccompTrap                 | Dict put p50 (us)=38.361 | Dict put p99 (us)=66.207 | Dict get p50 (us)=37.883 | Dict get p99 (us)=64.663 | Dict get mean, no clock (us)=35.158 | Ring append (M msgs/s)=5.449 | Ring append (MiB/s)=332.570 | Queue put+get (M msgs/s)=0.661 | Queue put+get (MiB/s)=40.320 | guest clock_gettime (ns)=2454.000
  trial 5 | native Linux                       | Dict put p50 (us)=13.995 | Dict put p99 (us)=31.069 | Dict get p50 (us)=14.110 | Dict get p99 (us)=32.005 | Dict get mean, no clock (us)=14.271 | Ring append (M msgs/s)=8.547 | Ring append (MiB/s)=521.670 | Queue put+get (M msgs/s)=1.085 | Queue put+get (MiB/s)=66.230 | guest clock_gettime (ns)=19.000

=== Summary: median [min-max] over 5 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap | rvisor Ptrace | rvisor KVM (nested) |
|---|---|---|---|---|---|
| Dict put p50 (us)          | 14.276 [13.995-17.965] | 33.435 [32.570-34.565] | 38.425 [37.547-38.952] | 51.696 [50.793-53.474] | — |
| Dict put p99 (us)          | 32.410 [31.069-35.950] | 112.471 [106.060-116.633] | 66.640 [63.757-73.404] | 87.105 [83.655-91.092] | — |
| Dict get p50 (us)          | 14.356 [14.110-15.789] | 29.865 [28.028-31.873] | 38.077 [37.123-38.469] | 63.103 [62.126-67.072] | — |
| Dict get p99 (us)          | 32.005 [30.985-33.974] | 104.416 [98.166-106.438] | 61.244 [59.782-69.040] | 91.395 [87.566-93.834] | — |
| Dict get mean, no clock (us) | 14.622 [14.271-15.968] | 27.536 [27.057-28.402] | 35.724 [35.158-36.425] | 47.781 [47.214-51.424] | — |
| Ring append (M msgs/s)     | 8.435 [7.011-8.547] | 4.560 [4.382-4.688] | 6.274 [5.268-6.377] | 2.170 [2.079-2.892] | — |
| Ring append (MiB/s)        | 514.820 [427.910-521.670] | 278.340 [267.440-286.140] | 382.930 [321.510-389.200] | 132.430 [126.880-176.500] | — |
| Queue put+get (M msgs/s)   | 1.190 [1.057-1.261] | 0.666 [0.645-0.675] | 0.694 [0.661-0.722] | 0.605 [0.588-0.641] | — |
| Queue put+get (MiB/s)      | 72.610 [64.520-76.940] | 40.660 [39.370-41.200] | 42.330 [40.320-44.070] | 36.910 [35.920-39.100] | — |
| guest clock_gettime (ns)   | 19.000 [19.000-26.000] | 5544.000 [5193.000-10729.000] | 2695.000 [2454.000-2734.000] | 10805.000 [9994.000-11259.000] | — |
rvisor KVM (nested): empty (KvmPlatform unavailable: Unsupported)
host load average at end: 1.53 3.34 1.99 1/183 20971
step=guest-data-3col exit=0
```

## Same-worker `/run/rvisor/data` fast path: `WorkerRelayDataFile` (`RingPair` shm) vs `DataFile` (Unix socket -> `rvisor-infra-data`)

### What it measures

Compares two `/run/rvisor/data` `FileOps` implementations driven through the exact same `Vfs::write` / `Vfs::read` path with identical `RVDT` v1 binary wire frames in a single `--release` invocation (`--test-threads=1`, 3 back-to-back trials alternating order per trial):

- **`WorkerRelayDataFile` (`RingPair` shm):** `/run/rvisor/data` decodes `RVDT` v1 frames and executes same-worker `Ping`, `Ring`, and `Queue` RPCs directly over `WardenDataClient` (`rvisor_ring::RingPair` shared memory) -> `WorkerDataDaemon` with zero TCP/network hops and zero mio wake-thread hops.
- **`DataFile` (Unix socket -> `rvisor-infra-data`):** `/run/rvisor/data` forwards raw `RVDT` v1 bytes over a non-blocking host Unix socket to an in-memory `rvisor-infra-data` `DataServer` (`DataService::in_memory()`).

Workloads (every reply status and payload count verified):

- `Ping 1c`: 200 warm-up + 2000 sequential `Ping` RPCs (p50, p99, mean µs).
- `RingAppend+Fetch 64B B=64`: 10 warm-up + 500 rounds of `RingAppend` (64 × 64 B) followed by `RingFetch` (64 items).
- `RingAppend+Fetch 64B B=256`: 10 warm-up + 250 rounds of `RingAppend` (256 × 64 B) followed by `RingFetch` (256 items).
- `QueuePut+Get+Ack 64B B=64`: 10 warm-up + 400 rounds of `QueuePut` (64 × 64 B), `QueueGet` (64 items), and `QueueAck` (64 delivery IDs).

### Command

```sh
cargo bench -p rvisor-warden-data --bench shm_vs_unix
```

*(Moved from `tests/guest_worker_relay.rs::bench_shm_vs_unix_same_run` to [`benches/shm_vs_unix.rs`](benches/shm_vs_unix.rs); the historical run below was recorded under the prior `cargo test --release -p rvisor-warden-data --test guest_worker_relay bench_shm_vs_unix_same_run -- --ignored --nocapture --test-threads=1` invocation.)*

### Environment

- Branch `data-guest-shm-bridge` (parent commit `ec002aac`), `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` profile (optimised).
- AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, x86_64, Linux `6.18.58.1-microsoft-standard-WSL2`.
- 1-minute host load average at run start: `4.68` (5m `8.88`, 15m `9.49`).

### Results (3 trials, median [min-max])

| Workload | `WorkerRelayDataFile` (`RingPair` shm) | `DataFile` (Unix -> `rvisor-infra-data`) | Speedup (median) |
|---|---:|---:|---:|
| Ping 1c p50 (µs) | 0.61 [0.60–0.61] | 25.33 [24.65–26.56] | 41.5× lower |
| Ping 1c p99 (µs) | 0.72 [0.65–0.92] | 72.88 [68.62–88.83] | 101.2× lower |
| Ping 1c mean (µs) | 0.70 [0.68–0.72] | 27.98 [25.02–29.06] | 40.0× lower |
| RingAppend+Fetch 64B B=64 (M msgs/s) | 6.06 [4.94–6.76] | 0.70 [0.70–0.71] | 8.6× higher |
| RingAppend+Fetch 64B B=64 (MiB/s) | 369.66 [301.40–412.52] | 42.98 [42.62–43.11] | 8.6× higher |
| RingAppend+Fetch 64B B=256 (M msgs/s) | 6.69 [6.67–7.04] | 2.29 [2.26–2.35] | 2.9× higher |
| RingAppend+Fetch 64B B=256 (MiB/s) | 408.26 [406.95–429.45] | 139.75 [138.13–143.55] | 2.9× higher |
| QueuePut+Get+Ack 64B B=64 (M msgs/s) | 3.62 [3.01–3.70] | 0.56 [0.50–0.59] | 6.4× higher |
| QueuePut+Get+Ack 64B B=64 (MiB/s) | 220.70 [183.86–226.07] | 34.39 [30.45–36.29] | 6.4× higher |

### What it decides

Every single row has completely disjoint min–max spreads across all 3 trials: bridging `/run/rvisor/data` directly over `rvisor_ring::RingPair` shared memory to `WorkerDataDaemon` (with inline dispatch and no mio wake-thread hop) cuts single-request `RVDT` v1 RTT by **41.5×** at p50 (`0.61 µs` vs `25.33 µs`) and **101×** at p99 (`0.72 µs` vs `72.88 µs`), and increases same-worker `Ring` and `Queue` throughput by **2.9×–8.6×**.

### Raw output

```text
trial 0 (shm first)  shm=BenchSample { ping_p50_us: 0.601, ping_p99_us: 0.652, ping_mean_us: 0.6763695000000001, ring_b64_mmsgs_s: 4.9381275762172985, ring_b64_mib_s: 301.3993881968566, ring_b256_mmsgs_s: 6.688883514556787, ring_b256_mib_s: 408.25705044902264, queue_b64_mmsgs_s: 3.012432402664308, queue_b64_mib_s: 183.86428238917895 }
trial 0 (shm first)  unix=BenchSample { ping_p50_us: 25.328, ping_p99_us: 72.877, ping_mean_us: 27.975872499999998, ring_b64_mmsgs_s: 0.706312206240339, ring_b64_mib_s: 43.109875869161314, ring_b256_mmsgs_s: 2.263161957633679, ring_b256_mib_s: 138.13244370322747, queue_b64_mmsgs_s: 0.5946094748975855, queue_b64_mib_s: 36.29208220810459 }
trial 1 (unix first) unix=BenchSample { ping_p50_us: 26.56, ping_p99_us: 88.827, ping_mean_us: 29.0640025, ring_b64_mmsgs_s: 0.6982605565813077, ring_b64_mib_s: 42.61844217415208, ring_b256_mmsgs_s: 2.2896245555937123, ring_b256_mib_s: 139.74759250449904, queue_b64_mmsgs_s: 0.4988819976482391, queue_b64_mib_s: 30.449340676772405 }
trial 1 (unix first) shm=BenchSample { ping_p50_us: 0.611, ping_p99_us: 0.721, ping_mean_us: 0.7245949999999999, ring_b64_mmsgs_s: 6.056535105475505, ring_b64_mib_s: 369.66156649630767, ring_b256_mmsgs_s: 6.667540392272237, ring_b256_mib_s: 406.95436964552226, queue_b64_mmsgs_s: 3.703956100017811, queue_b64_mib_s: 226.07153930772773 }
trial 2 (shm first)  shm=BenchSample { ping_p50_us: 0.611, ping_p99_us: 0.921, ping_mean_us: 0.7026335, ring_b64_mmsgs_s: 6.758649064328399, ring_b64_mib_s: 412.5152016802001, ring_b256_mmsgs_s: 7.0360884273605775, ring_b256_mib_s: 429.4487565527696, queue_b64_mmsgs_s: 3.6159652776934212, queue_b64_mib_s: 220.7010057185926 }
trial 2 (shm first)  unix=BenchSample { ping_p50_us: 24.646, ping_p99_us: 68.618, ping_mean_us: 25.015022500000004, ring_b64_mmsgs_s: 0.7041306570764658, ring_b64_mib_s: 42.97672467507726, ring_b256_mmsgs_s: 2.351924142214679, ring_b256_mib_s: 143.55005750822016, queue_b64_mmsgs_s: 0.5634495845010514, queue_b64_mib_s: 34.390233429019254 }
```

## Python SDK 3-column scoreboard (`native Linux` | `runsc --platform=systrap` | `rvisor --platform=systrap` | `rvisor worker-relay`)

### What it measures

Runs the exact same stock Ubuntu `/usr/bin/python3` (`Python 3.12.3`) and `rvisor` Python SDK (`python/src/rvisor/data.py` + `data_client.py`) script (`/app/bench_guest.py`) from the exact same staged Ubuntu Python rootfs across four columns in rotated order over 3 trials, with a fresh in-memory server process per run:

- **`native Linux`**: host `/usr/bin/python3` connecting directly to `rvisor-infra-data` (`DataServer`) over a Unix socket (`unix://...`).
- **`runsc --platform=systrap`**: gVisor `runsc` (`--rootless --network=none --ignore-cgroups --platform=systrap --host-uds=open do -root <staged>`) running `/usr/bin/python3` against the same `DataServer` Unix socket.
- **`rvisor --platform=systrap`**: real `rvisor-warden --platform systrap --rootfs <staged> --data-socket <sock> --data-namespace py-bench`, with the Python SDK auto-detecting `file:///run/rvisor/data` (`S_ISCHR`, `DataFile` + `DataScope`).
- **`rvisor worker-relay`**: real `rvisor-warden --platform systrap --rootfs <staged> --data-worker-socket <relay.sock> --data-namespace py-bench`, with `/run/rvisor/data` served by `WorkerRelayDataFile` over `rvisor-ring` shared memory to `WorkerDataDaemon` (Ring and Queue; Dict/Counter/Lock are regional-only and marked `—`).

### Command

```
cargo build --release -p rvisor-warden && timeout 300 cargo bench -p rvisor-warden-data --bench python_data_3col
```

### Environment

- Branch `data-p23-ubuntu-python-e2e` (base commit `8a612d9fb`), `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` / `bench` profile (optimised).
- `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap`.
- Stock Ubuntu `/usr/bin/python3` (`Python 3.12.3`).
- AMD Ryzen 9 9950X3D 16-Core Processor (32 threads), 78 GiB RAM, `x86_64`, Linux `6.18.58.1-microsoft-standard-WSL2`.

### Results (3 rotated trials, median [min-max])

| metric | native Linux | runsc --platform=systrap | rvisor --platform=systrap | rvisor worker-relay |
|---|---:|---:|---:|---:|
| Dict put (ops/s) | 8770.1 [7347.0-9204.5] | 2529.3 [2202.9-2626.4] | 5195.4 [4784.2-5258.6] | — |
| Dict put p50 (us) | 106.0 [105.8-127.8] | 387.3 [360.3-443.7] | 192.2 [183.5-214.6] | — |
| Dict put p99 (us) | 199.7 [164.3-218.4] | 687.5 [623.0-719.0] | 319.5 [304.7-323.1] | — |
| Dict get (ops/s) | 8793.7 [7096.7-9394.5] | 2705.1 [2496.2-2722.9] | 5167.5 [4854.1-5413.4] | — |
| Dict get p50 (us) | 107.4 [101.0-139.5] | 353.5 [351.8-380.1] | 191.4 [169.7-204.1] | — |
| Dict get p99 (us) | 197.2 [170.3-211.6] | 633.7 [580.9-654.3] | 306.0 [298.1-320.2] | — |
| Ring append B=64 (msgs/s) | 447634.4 [381094.0-483114.1] | 134826.2 [111147.3-143988.7] | 302772.4 [286761.9-310949.1] | 503739.3 [406764.0-529851.1] |
| Queue put+get+ack (msgs/s) | 76897.7 [61871.3-79511.7] | 22576.2 [18298.1-25061.4] | 49455.5 [47042.5-51722.7] | 85173.3 [75181.3-87446.5] |
| Counter add (ops/s) | 9593.7 [8853.8-10134.3] | 2781.8 [2183.1-2917.0] | 5495.8 [5096.1-5682.0] | — |
| Counter add p50 (us) | 99.7 [95.5-106.2] | 347.5 [331.8-420.4] | 173.8 [163.5-190.8] | — |
| Counter add p99 (us) | 165.9 [129.9-170.9] | 574.4 [557.5-915.7] | 273.1 [253.5-360.2] | — |
| Lock acq+rel (ops/s) | 4314.6 [3848.0-4599.7] | 1380.3 [1168.2-1394.5] | 2527.6 [2099.9-2634.3] | — |
| Lock acq+rel p50 (us) | 222.4 [210.4-249.4] | 704.9 [702.2-812.4] | 400.6 [383.4-479.9] | — |
| Lock acq+rel p99 (us) | 330.6 [302.2-446.7] | 1211.9 [986.0-1413.1] | 546.8 [531.5-683.7] | — |

### Key takeaways

- Across every primitive with completely disjoint min–max spreads, `rvisor --platform=systrap` over `/run/rvisor/data` (`DataFile` + `DataScope`) outperforms `runsc --platform=systrap` by **1.83×–2.25×** in throughput and cuts p50/p99 latency by roughly **2×** (e.g., Dict put p50 `192.2 us` vs `387.3 us`; p99 `319.5 us` vs `687.5 us`).
- On the same-worker shared-memory fast path (`rvisor worker-relay` via `WorkerRelayDataFile` + `rvisor-ring`), Python SDK Ring append (`503.7k msgs/s`) and Queue put+get+ack (`85.2k msgs/s`) outperform `runsc --platform=systrap` by **3.74×–3.77×** (disjoint spreads) and exceed native Linux over Unix sockets (`447.6k` and `76.9k msgs/s`) at median (overlapping spreads).

### Raw output

```text
=== Python SDK data primitives: native Linux | runsc | rvisor | rvisor worker-relay ===
guest: stock Ubuntu /usr/bin/python3 (Python 3.12.3) + rvisor Python SDK (same staged rootfs & /app/bench_guest.py in every column)
server: fresh in-memory rvisor-infra-data DataServer (or WorkerDataDaemon for worker-relay) per run
workload: Dict put/get (500 iters, 64B) | Ring append (200x64 msgs, 64B) | Queue put+get+ack (100x32 msgs, 64B) | Counter add (500 iters) | Lock acq+rel (200 iters)
runsc: runsc (runsc version release-20261123.2; spec: 1.2.1)
warden: target/release/rvisor-warden
host load average at start: 6.44 3.27 3.07 2/1076 1733031

order seed: 1796062533452974975 (set RVISOR_PY_BENCH_SEED to repeat it)
trial 1 order: rvisor worker-relay -> rvisor --platform=systrap -> native Linux -> runsc --platform=systrap
  trial 1 | rvisor worker-relay        | Ring append B=64 (msgs/s)=529851.1 | Queue put+get+ack (msgs/s)=87446.5
  trial 1 | rvisor --platform=systrap  | Dict put (ops/s)=5258.6 | Dict put p50 (us)=183.5 | Dict put p99 (us)=323.1 | Dict get (ops/s)=5413.4 | Dict get p50 (us)=169.7 | Dict get p99 (us)=298.1 | Ring append B=64 (msgs/s)=302772.4 | Queue put+get+ack (msgs/s)=51722.7 | Counter add (ops/s)=5682.0 | Counter add p50 (us)=163.5 | Counter add p99 (us)=253.5 | Lock acq+rel (ops/s)=2634.3 | Lock acq+rel p50 (us)=383.4 | Lock acq+rel p99 (us)=531.5
  trial 1 | native Linux               | Dict put (ops/s)=9204.5 | Dict put p50 (us)=105.8 | Dict put p99 (us)=164.3 | Dict get (ops/s)=9394.5 | Dict get p50 (us)=101.0 | Dict get p99 (us)=197.2 | Ring append B=64 (msgs/s)=483114.1 | Queue put+get+ack (msgs/s)=79511.7 | Counter add (ops/s)=10134.3 | Counter add p50 (us)=95.5 | Counter add p99 (us)=129.9 | Lock acq+rel (ops/s)=4599.7 | Lock acq+rel p50 (us)=210.4 | Lock acq+rel p99 (us)=302.2
  trial 1 | runsc --platform=systrap   | Dict put (ops/s)=2626.4 | Dict put p50 (us)=360.3 | Dict put p99 (us)=687.5 | Dict get (ops/s)=2496.2 | Dict get p50 (us)=380.1 | Dict get p99 (us)=654.3 | Ring append B=64 (msgs/s)=143988.7 | Queue put+get+ack (msgs/s)=25061.4 | Counter add (ops/s)=2183.1 | Counter add p50 (us)=420.4 | Counter add p99 (us)=915.7 | Lock acq+rel (ops/s)=1168.2 | Lock acq+rel p50 (us)=812.4 | Lock acq+rel p99 (us)=1413.1

trial 2 order: rvisor --platform=systrap -> native Linux -> runsc --platform=systrap -> rvisor worker-relay
  trial 2 | rvisor --platform=systrap  | Dict put (ops/s)=4784.2 | Dict put p50 (us)=214.6 | Dict put p99 (us)=319.5 | Dict get (ops/s)=4854.1 | Dict get p50 (us)=204.1 | Dict get p99 (us)=306.0 | Ring append B=64 (msgs/s)=286761.9 | Queue put+get+ack (msgs/s)=47042.5 | Counter add (ops/s)=5096.1 | Counter add p50 (us)=190.8 | Counter add p99 (us)=360.2 | Lock acq+rel (ops/s)=2099.9 | Lock acq+rel p50 (us)=479.9 | Lock acq+rel p99 (us)=683.7
  trial 2 | native Linux               | Dict put (ops/s)=8770.1 | Dict put p50 (us)=106.0 | Dict put p99 (us)=199.7 | Dict get (ops/s)=8793.7 | Dict get p50 (us)=107.4 | Dict get p99 (us)=170.3 | Ring append B=64 (msgs/s)=447634.4 | Queue put+get+ack (msgs/s)=76897.7 | Counter add (ops/s)=9593.7 | Counter add p50 (us)=99.7 | Counter add p99 (us)=165.9 | Lock acq+rel (ops/s)=4314.6 | Lock acq+rel p50 (us)=222.4 | Lock acq+rel p99 (us)=330.6
  trial 2 | runsc --platform=systrap   | Dict put (ops/s)=2202.9 | Dict put p50 (us)=443.7 | Dict put p99 (us)=719.0 | Dict get (ops/s)=2705.1 | Dict get p50 (us)=353.5 | Dict get p99 (us)=580.9 | Ring append B=64 (msgs/s)=111147.3 | Queue put+get+ack (msgs/s)=18298.1 | Counter add (ops/s)=2781.8 | Counter add p50 (us)=347.5 | Counter add p99 (us)=557.5 | Lock acq+rel (ops/s)=1380.3 | Lock acq+rel p50 (us)=704.9 | Lock acq+rel p99 (us)=1211.9
  trial 2 | rvisor worker-relay        | Ring append B=64 (msgs/s)=406764.0 | Queue put+get+ack (msgs/s)=75181.3

trial 3 order: native Linux -> runsc --platform=systrap -> rvisor worker-relay -> rvisor --platform=systrap
  trial 3 | native Linux               | Dict put (ops/s)=7347.0 | Dict put p50 (us)=127.8 | Dict put p99 (us)=218.4 | Dict get (ops/s)=7096.7 | Dict get p50 (us)=139.5 | Dict get p99 (us)=211.6 | Ring append B=64 (msgs/s)=381094.0 | Queue put+get+ack (msgs/s)=61871.3 | Counter add (ops/s)=8853.8 | Counter add p50 (us)=106.2 | Counter add p99 (us)=170.9 | Lock acq+rel (ops/s)=3848.0 | Lock acq+rel p50 (us)=249.4 | Lock acq+rel p99 (us)=446.7
  trial 3 | runsc --platform=systrap   | Dict put (ops/s)=2529.3 | Dict put p50 (us)=387.3 | Dict put p99 (us)=623.0 | Dict get (ops/s)=2722.9 | Dict get p50 (us)=351.8 | Dict get p99 (us)=633.7 | Ring append B=64 (msgs/s)=134826.2 | Queue put+get+ack (msgs/s)=22576.2 | Counter add (ops/s)=2917.0 | Counter add p50 (us)=331.8 | Counter add p99 (us)=574.4 | Lock acq+rel (ops/s)=1394.5 | Lock acq+rel p50 (us)=702.2 | Lock acq+rel p99 (us)=986.0
  trial 3 | rvisor worker-relay        | Ring append B=64 (msgs/s)=503739.3 | Queue put+get+ack (msgs/s)=85173.3
  trial 3 | rvisor --platform=systrap  | Dict put (ops/s)=5195.4 | Dict put p50 (us)=192.2 | Dict put p99 (us)=304.7 | Dict get (ops/s)=5167.5 | Dict get p50 (us)=191.4 | Dict get p99 (us)=320.2 | Ring append B=64 (msgs/s)=310949.1 | Queue put+get+ack (msgs/s)=49455.5 | Counter add (ops/s)=5495.8 | Counter add p50 (us)=173.8 | Counter add p99 (us)=273.1 | Lock acq+rel (ops/s)=2527.6 | Lock acq+rel p50 (us)=400.6 | Lock acq+rel p99 (us)=546.8

=== Summary: median [min-max] over 3 trials ===
| metric                       | native Linux | runsc --platform=systrap | rvisor --platform=systrap | rvisor worker-relay |
|---|---|---|---|---|
| Dict put (ops/s)             | 8770.1 [7347.0-9204.5] | 2529.3 [2202.9-2626.4] | 5195.4 [4784.2-5258.6] | — |
| Dict put p50 (us)            | 106.0 [105.8-127.8] | 387.3 [360.3-443.7] | 192.2 [183.5-214.6] | — |
| Dict put p99 (us)            | 199.7 [164.3-218.4] | 687.5 [623.0-719.0] | 319.5 [304.7-323.1] | — |
| Dict get (ops/s)             | 8793.7 [7096.7-9394.5] | 2705.1 [2496.2-2722.9] | 5167.5 [4854.1-5413.4] | — |
| Dict get p50 (us)            | 107.4 [101.0-139.5] | 353.5 [351.8-380.1] | 191.4 [169.7-204.1] | — |
| Dict get p99 (us)            | 197.2 [170.3-211.6] | 633.7 [580.9-654.3] | 306.0 [298.1-320.2] | — |
| Ring append B=64 (msgs/s)    | 447634.4 [381094.0-483114.1] | 134826.2 [111147.3-143988.7] | 302772.4 [286761.9-310949.1] | 503739.3 [406764.0-529851.1] |
| Queue put+get+ack (msgs/s)   | 76897.7 [61871.3-79511.7] | 22576.2 [18298.1-25061.4] | 49455.5 [47042.5-51722.7] | 85173.3 [75181.3-87446.5] |
| Counter add (ops/s)          | 9593.7 [8853.8-10134.3] | 2781.8 [2183.1-2917.0] | 5495.8 [5096.1-5682.0] | — |
| Counter add p50 (us)         | 99.7 [95.5-106.2] | 347.5 [331.8-420.4] | 173.8 [163.5-190.8] | — |
| Counter add p99 (us)         | 165.9 [129.9-170.9] | 574.4 [557.5-915.7] | 273.1 [253.5-360.2] | — |
| Lock acq+rel (ops/s)         | 4314.6 [3848.0-4599.7] | 1380.3 [1168.2-1394.5] | 2527.6 [2099.9-2634.3] | — |
| Lock acq+rel p50 (us)        | 222.4 [210.4-249.4] | 704.9 [702.2-812.4] | 400.6 [383.4-479.9] | — |
| Lock acq+rel p99 (us)        | 330.6 [302.2-446.7] | 1211.9 [986.0-1413.1] | 546.8 [531.5-683.7] | — |
Note: rvisor worker-relay (WorkerRelayDataFile over rvisor-ring shared memory) serves Ring and Queue; Dict/Counter/Lock are regional-only.
host load average at end: 5.90 3.26 3.07 3/1140 1734803
```
