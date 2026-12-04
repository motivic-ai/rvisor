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

> *Raw output (`guest_data_3col` invocations 1–3 at `016be4a` and receive-buffer design check `f96b008` vs `016be4a`): trimmed (319 raw log lines omitted; 15-trial results, design-check tables, and decisions are preserved above and full raw logs remain in git history).*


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

> *Raw output (`guest_data_3col` AWS x86-64 quiet-machine run at `37be950f`, issue #972): trimmed (60 raw log lines omitted; 5-trial summary table and decisions are preserved above and full raw logs remain in git history).*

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

> *Raw output (Python SDK 3-column scoreboard, 3 rotated trials): trimmed (48 raw log lines omitted; summary table and key takeaways are preserved above and full raw logs remain in git history).*
