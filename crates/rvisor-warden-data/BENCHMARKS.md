# rvisor-warden-data benchmarks

## Guest data primitives: native Linux | runsc | rvisor (`guest_data_3col`)

**Status: interim.** The numbers below are from `49cf18b`, before review fixes: fixed column
order every trial against one growing server. At `f338e83` the bench rotates column order
per trial and starts a fresh server per guest run; it was run 3 times there (exit 0 each),
but that output was lost when the worktree's `target/` was deleted by a disk cleanup, and was
not re-run. The rvisor Ring row at or above native has not yet been confirmed under rotation.

Known limit of the rvisor column: a blocking read of `/run/rvisor/data` waits in the host
`recv` with the guest thread online in its quiescence domain (`Vfs::with_pinned_file_ops`
holds a pin across `FileOps::read`), bounded by a 30 s `SO_RCVTIMEO` that surfaces as
`EAGAIN`. Not an issue for these short request/reply workloads; long polls would stall
reclamation. Needs a kernel seam (see `src/guest_file.rs` module docs).

### What it measures

One static musl x86-64 guest (`guest/data_guest.rs`, built at bench start with
`rustc --target x86_64-unknown-linux-musl -C opt-level=3`, same ELF in every column) runs
against one `rvisor-infra-data` server process (`DataServer` + in-memory `DataService`, the
same construction as the `rvisor-infra-data` binary with `--durability memory`, started by
re-executing the bench binary as `__data-server <socket>`). All columns, all trials, one
server process, one invocation.

Workloads, 64 B values/messages, every reply checked by the guest:

- Dict: 2000 `DictPut` then `DictGet` of the same key, one request in flight (10% warm-up).
  p50/p99 per op from chained `clock_gettime` stamps, so each sample includes one guest clock
  read. "Dict get mean, no clock" is a second loop of 2000 `DictGet`s timed as a block.
- Ring: 2000 `RingAppend` frames of 64 messages, sliding window of 8 frames in flight, then
  a `RingFetch` of the last batch checked byte for byte.
- Queue: 1000 rounds of `QueuePut` 64 messages then `QueueGet` 64 (single_reader, auto-ack).
- guest clock_gettime: 1000 back-to-back `Instant::now()` calls.

Transport differs by column (the only difference):

- native Linux: guest connects the server's Unix socket directly.
- runsc: same, through `--host-uds=open`:
  `runsc --root=<tmp> --rootless --network=none --ignore-cgroups --platform=systrap --host-uds=open do -quiet <guest> unix <socket> ...`
- rvisor: guest opens `/run/rvisor/data`. The file is `rvisor_warden_data::DataFile`
  (an `AttrOps` node in an `AttrTree` mounted at `/run/rvisor`), one host Unix-socket
  connection to the same server per guest open; guest writes are request frames, reads return
  reply bytes. The guest runs under `load_static_elf64` + `run_task_loop_with_services` with a
  `Vfs` (MemFs root) + `FdTable`, no network. Rows: `SeccompTrapPlatform` (like-for-like with
  runsc systrap), `PtracePlatform`, `KvmPlatform` (KVM here is nested under WSL2/Hyper-V).

Mechanism rows behind the file (`WriteMode`): `Forward` writes each guest `write` to the host
socket immediately; `Coalesce` buffers guest writes and flushes on the next read/poll/close.

### Command

```
cargo bench -p rvisor-warden-data --bench guest_data_3col
```

(3 trials per invocation, interleaved across columns; the invocation was repeated 3 times
back to back.)

### Environment

- Commit `49cf18b`, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised).
- AMD Ryzen 9 9950X3D 16C/32T, 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux
  6.18.58.1-microsoft-standard-WSL2, x86-64.
- `runsc version release-20261123.2` (spec 1.2.1), `--platform=systrap`.
- Shared host: other agents were compiling throughout. Load average at the start of each
  invocation was 49.6, 39.7, 33.2 (32 hardware threads). Absolute latencies are inflated by
  scheduler wake-up latency; an earlier set at `375e6e0` under load ~50-100 measured native
  Dict p50 at 14-64 us. Compare columns within a run, not against other hosts.

### Results (all 9 trials at `49cf18b`: median [min-max])

| metric | native Linux | runsc systrap | rvisor SeccompTrap Forward | rvisor SeccompTrap Coalesce | rvisor Ptrace Forward | rvisor KVM Forward (nested) |
|---|---|---|---|---|---|---|
| Dict put p50 (us) | 61.3 [53.7-71.4] | 213 [189-259] | 114 [80.9-147] | 130 [121-169] | 144 [129-171] | 109 [73.9-117] |
| Dict put p99 (us) | 142 [120-157] | 409 [341-707] | 242 [204-297] | 258 [229-415] | 275 [255-398] | 221 [193-297] |
| Dict get p50 (us) | 58.6 [44.3-66.8] | 210 [184-250] | 110 [77.3-142] | 128 [120-165] | 135 [127-161] | 99.8 [70.6-110] |
| Dict get p99 (us) | 127 [106-149] | 390 [339-959] | 220 [195-262] | 236 [208-364] | 254 [243-418] | 198 [186-223] |
| Dict get mean, no clock (us) | 54.9 [33.7-61.9] | 197 [179-219] | 97 [82.1-132] | 137 [121-185] | 112 [101-119] | 88.6 [80.8-109] |
| Ring append (M msgs/s) | 4.94 [4.17-6.12] | 0.644 [0.552-0.930] | 5.58 [3.57-7.30] | 1.84 [1.53-2.38] | 1.02 [0.96-1.17] | 2.13 [1.40-2.36] |
| Ring append (MiB/s) | 302 [254-374] | 39.3 [33.7-56.7] | 341 [218-446] | 112 [93.4-145] | 62.5 [58.6-71.2] | 130 [85.2-144] |
| Queue put+get (M msgs/s) | 0.449 [0.377-0.499] | 0.150 [0.137-0.173] | 0.237 [0.182-0.302] | 0.201 [0.174-0.246] | 0.259 [0.232-0.289] | 0.277 [0.228-0.315] |
| Queue put+get (MiB/s) | 27.4 [23.0-30.5] | 9.17 [8.37-10.6] | 14.5 [11.1-18.4] | 12.3 [10.6-15.0] | 15.8 [14.2-17.7] | 16.9 [13.9-19.2] |
| guest clock_gettime (ns) | 18 [17-22] | 5420 [3470-23600] | 2550 [1880-2800] | 2050 [1820-2810] | 26600 [12600-32700] | 9510 [9240-14300] |

### What it shows

- rvisor (SeccompTrap, Forward) vs runsc systrap, same run: Dict get round trip without the
  per-op clock 97 us vs 197 us (spreads do not overlap); Ring append 5.58 vs 0.644 M msgs/s
  (8.7x, spreads do not overlap); Queue put+get 0.237 vs 0.150 M msgs/s (spreads do not
  overlap). Against native Linux, rvisor adds about 40 us per round trip at this load, while
  pipelined Ring append is at native level (spreads overlap).
- The guest clock read traps in rvisor (no guest vDSO from `load_static_elf64`: 1.9-2.8 us on
  SeccompTrap) and also costs 3.5-24 us in runsc on this host, versus 18 ns natively. The
  p50/p99 rows include one clock read per sample; the "no clock" row does not.
- Decision, `Forward` over `Coalesce`: Ring append 3.57-7.30 vs 1.53-2.38 M msgs/s across all
  9 trials (disjoint in every invocation); Dict get without clock 82-132 vs 121-185 us
  (medians 97 vs 137 us, spreads overlap slightly).
  Forwarding lets the server work on a request while the guest is still trapping into its
  next `read`; coalescing serialises the two. `Forward` is also the simpler mode, so it is the
  default for the remaining rows. The earlier, noisier set at `375e6e0` (load 50-100) had
  overlapping spreads for this pair and decided nothing.
- Ptrace and nested KVM rows are given for reference; KVM is nested here and not
  representative of bare metal.

### Not measured

- The shared-memory path (`WardenDataClient` over `rvisor_ring::RingPair` to
  `rvisor-worker-data`): the worker daemon speaks `RVDR`, not `RVDT`, and has no
  `rvisor-infra-data` upstream yet, so the guest cannot reach this server through it. It has
  no runsc counterpart either; the cell would stay empty.
- The rvisor column runs in a harness (`tests/support/guest_harness.rs`), not in the
  `rvisor-warden` binary, which has no file table yet.
- Quiet-host numbers, bare-metal KVM, `runsc --platform=kvm`.

### Raw output (`49cf18b`, three invocations; first and last line of each are `/proc/loadavg`)


#### Invocation 1

```
49.56 57.36 46.23 11/1244 951265
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4838488 B)
server: one rvisor-infra-data DataServer process (in-memory), unix socket /tmp/rvisor-wdata-3col-951887-0/data.sock
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket)
runsc: /usr/local/bin/runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V

  trial 1 | native Linux                       | Dict put p50 (us)=63.675 | Dict put p99 (us)=132.231 | Dict get p50 (us)=60.764 | Dict get p99 (us)=119.747 | Dict get mean, no clock (us)=61.854 | Ring append (M msgs/s)=4.819 | Ring append (MiB/s)=294.130 | Queue put+get (M msgs/s)=0.431 | Queue put+get (MiB/s)=26.320 | guest clock_gettime (ns)=19.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=212.529 | Dict put p99 (us)=347.722 | Dict get p50 (us)=210.295 | Dict get p99 (us)=350.929 | Dict get mean, no clock (us)=214.684 | Ring append (M msgs/s)=0.583 | Ring append (MiB/s)=35.590 | Queue put+get (M msgs/s)=0.158 | Queue put+get (MiB/s)=9.630 | guest clock_gettime (ns)=3712.000
  trial 1 | rvisor SeccompTrap Forward         | Dict put p50 (us)=135.290 | Dict put p99 (us)=218.579 | Dict get p50 (us)=132.841 | Dict get p99 (us)=210.192 | Dict get mean, no clock (us)=112.370 | Ring append (M msgs/s)=5.911 | Ring append (MiB/s)=360.770 | Queue put+get (M msgs/s)=0.279 | Queue put+get (MiB/s)=17.040 | guest clock_gettime (ns)=2550.000
  trial 1 | rvisor SeccompTrap Coalesce        | Dict put p50 (us)=121.831 | Dict put p99 (us)=244.012 | Dict get p50 (us)=121.981 | Dict get p99 (us)=207.623 | Dict get mean, no clock (us)=120.735 | Ring append (M msgs/s)=2.382 | Ring append (MiB/s)=145.400 | Queue put+get (M msgs/s)=0.246 | Queue put+get (MiB/s)=15.020 | guest clock_gettime (ns)=2049.000
  trial 1 | rvisor Ptrace Forward              | Dict put p50 (us)=155.204 | Dict put p99 (us)=325.853 | Dict get p50 (us)=148.006 | Dict get p99 (us)=291.658 | Dict get mean, no clock (us)=118.078 | Ring append (M msgs/s)=1.002 | Ring append (MiB/s)=61.160 | Queue put+get (M msgs/s)=0.259 | Queue put+get (MiB/s)=15.780 | guest clock_gettime (ns)=32689.000
  trial 1 | rvisor KVM Forward                 | Dict put p50 (us)=100.901 | Dict put p99 (us)=211.223 | Dict get p50 (us)=97.444 | Dict get p99 (us)=187.295 | Dict get mean, no clock (us)=80.839 | Ring append (M msgs/s)=2.301 | Ring append (MiB/s)=140.450 | Queue put+get (M msgs/s)=0.315 | Queue put+get (MiB/s)=19.210 | guest clock_gettime (ns)=9298.000

  trial 2 | native Linux                       | Dict put p50 (us)=53.662 | Dict put p99 (us)=119.596 | Dict get p50 (us)=44.304 | Dict get p99 (us)=106.451 | Dict get mean, no clock (us)=33.718 | Ring append (M msgs/s)=6.120 | Ring append (MiB/s)=373.530 | Queue put+get (M msgs/s)=0.499 | Queue put+get (MiB/s)=30.460 | guest clock_gettime (ns)=17.000
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=205.920 | Dict put p99 (us)=351.860 | Dict get p50 (us)=199.643 | Dict get p99 (us)=339.301 | Dict get mean, no clock (us)=190.834 | Ring append (M msgs/s)=0.638 | Ring append (MiB/s)=38.920 | Queue put+get (M msgs/s)=0.141 | Queue put+get (MiB/s)=8.620 | guest clock_gettime (ns)=3473.000
  trial 2 | rvisor SeccompTrap Forward         | Dict put p50 (us)=147.045 | Dict put p99 (us)=263.629 | Dict get p50 (us)=142.490 | Dict get p99 (us)=251.737 | Dict get mean, no clock (us)=126.685 | Ring append (M msgs/s)=4.557 | Ring append (MiB/s)=278.120 | Queue put+get (M msgs/s)=0.182 | Queue put+get (MiB/s)=11.100 | guest clock_gettime (ns)=2663.000
  trial 2 | rvisor SeccompTrap Coalesce        | Dict put p50 (us)=147.179 | Dict put p99 (us)=415.285 | Dict get p50 (us)=142.490 | Dict get p99 (us)=363.753 | Dict get mean, no clock (us)=185.067 | Ring append (M msgs/s)=1.581 | Ring append (MiB/s)=96.520 | Queue put+get (M msgs/s)=0.190 | Queue put+get (MiB/s)=11.570 | guest clock_gettime (ns)=2806.000
  trial 2 | rvisor Ptrace Forward              | Dict put p50 (us)=171.231 | Dict put p99 (us)=313.039 | Dict get p50 (us)=160.508 | Dict get p99 (us)=271.244 | Dict get mean, no clock (us)=118.437 | Ring append (M msgs/s)=1.024 | Ring append (MiB/s)=62.480 | Queue put+get (M msgs/s)=0.241 | Queue put+get (MiB/s)=14.720 | guest clock_gettime (ns)=27206.000
  trial 2 | rvisor KVM Forward                 | Dict put p50 (us)=116.841 | Dict put p99 (us)=208.099 | Dict get p50 (us)=104.738 | Dict get p99 (us)=199.487 | Dict get mean, no clock (us)=92.358 | Ring append (M msgs/s)=2.358 | Ring append (MiB/s)=143.940 | Queue put+get (M msgs/s)=0.274 | Queue put+get (MiB/s)=16.730 | guest clock_gettime (ns)=9496.000

  trial 3 | native Linux                       | Dict put p50 (us)=63.671 | Dict put p99 (us)=142.053 | Dict get p50 (us)=60.515 | Dict get p99 (us)=129.070 | Dict get mean, no clock (us)=53.513 | Ring append (M msgs/s)=4.169 | Ring append (MiB/s)=254.430 | Queue put+get (M msgs/s)=0.377 | Queue put+get (MiB/s)=22.980 | guest clock_gettime (ns)=19.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=235.677 | Dict put p99 (us)=418.307 | Dict get p50 (us)=232.177 | Dict get p99 (us)=390.395 | Dict get mean, no clock (us)=194.795 | Ring append (M msgs/s)=0.674 | Ring append (MiB/s)=41.130 | Queue put+get (M msgs/s)=0.137 | Queue put+get (MiB/s)=8.370 | guest clock_gettime (ns)=5425.000
  trial 3 | rvisor SeccompTrap Forward         | Dict put p50 (us)=137.660 | Dict put p99 (us)=297.095 | Dict get p50 (us)=130.356 | Dict get p99 (us)=262.424 | Dict get mean, no clock (us)=132.142 | Ring append (M msgs/s)=3.573 | Ring append (MiB/s)=218.060 | Queue put+get (M msgs/s)=0.188 | Queue put+get (MiB/s)=11.490 | guest clock_gettime (ns)=2148.000
  trial 3 | rvisor SeccompTrap Coalesce        | Dict put p50 (us)=168.639 | Dict put p99 (us)=346.660 | Dict get p50 (us)=165.274 | Dict get p99 (us)=341.512 | Dict get mean, no clock (us)=162.242 | Ring append (M msgs/s)=1.530 | Ring append (MiB/s)=93.390 | Queue put+get (M msgs/s)=0.174 | Queue put+get (MiB/s)=10.640 | guest clock_gettime (ns)=2428.000
  trial 3 | rvisor Ptrace Forward              | Dict put p50 (us)=160.399 | Dict put p99 (us)=306.411 | Dict get p50 (us)=151.863 | Dict get p99 (us)=254.432 | Dict get mean, no clock (us)=118.701 | Ring append (M msgs/s)=0.960 | Ring append (MiB/s)=58.620 | Queue put+get (M msgs/s)=0.232 | Queue put+get (MiB/s)=14.150 | guest clock_gettime (ns)=22459.000
  trial 3 | rvisor KVM Forward                 | Dict put p50 (us)=73.920 | Dict put p99 (us)=297.023 | Dict get p50 (us)=70.603 | Dict get p99 (us)=222.637 | Dict get mean, no clock (us)=109.319 | Ring append (M msgs/s)=1.395 | Ring append (MiB/s)=85.150 | Queue put+get (M msgs/s)=0.228 | Queue put+get (MiB/s)=13.920 | guest clock_gettime (ns)=14283.000

=== Summary: median [min-max] over 3 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap Forward | rvisor SeccompTrap Coalesce | rvisor Ptrace Forward | rvisor KVM Forward |
|---|---|---|---|---|---|---|
| Dict put p50 (us)          | 63.671 [53.662-63.675] | 212.529 [205.920-235.677] | 137.660 [135.290-147.045] | 147.179 [121.831-168.639] | 160.399 [155.204-171.231] | 100.901 [73.920-116.841] |
| Dict put p99 (us)          | 132.231 [119.596-142.053] | 351.860 [347.722-418.307] | 263.629 [218.579-297.095] | 346.660 [244.012-415.285] | 313.039 [306.411-325.853] | 211.223 [208.099-297.023] |
| Dict get p50 (us)          | 60.515 [44.304-60.764] | 210.295 [199.643-232.177] | 132.841 [130.356-142.490] | 142.490 [121.981-165.274] | 151.863 [148.006-160.508] | 97.444 [70.603-104.738] |
| Dict get p99 (us)          | 119.747 [106.451-129.070] | 350.929 [339.301-390.395] | 251.737 [210.192-262.424] | 341.512 [207.623-363.753] | 271.244 [254.432-291.658] | 199.487 [187.295-222.637] |
| Dict get mean, no clock (us) | 53.513 [33.718-61.854] | 194.795 [190.834-214.684] | 126.685 [112.370-132.142] | 162.242 [120.735-185.067] | 118.437 [118.078-118.701] | 92.358 [80.839-109.319] |
| Ring append (M msgs/s)     | 4.819 [4.169-6.120] | 0.638 [0.583-0.674] | 4.557 [3.573-5.911] | 1.581 [1.530-2.382] | 1.002 [0.960-1.024] | 2.301 [1.395-2.358] |
| Ring append (MiB/s)        | 294.130 [254.430-373.530] | 38.920 [35.590-41.130] | 278.120 [218.060-360.770] | 96.520 [93.390-145.400] | 61.160 [58.620-62.480] | 140.450 [85.150-143.940] |
| Queue put+get (M msgs/s)   | 0.431 [0.377-0.499] | 0.141 [0.137-0.158] | 0.188 [0.182-0.279] | 0.190 [0.174-0.246] | 0.241 [0.232-0.259] | 0.274 [0.228-0.315] |
| Queue put+get (MiB/s)      | 26.320 [22.980-30.460] | 8.620 [8.370-9.630] | 11.490 [11.100-17.040] | 11.570 [10.640-15.020] | 14.720 [14.150-15.780] | 16.730 [13.920-19.210] |
| guest clock_gettime (ns)   | 19.000 [17.000-19.000] | 3712.000 [3473.000-5425.000] | 2550.000 [2148.000-2663.000] | 2428.000 [2049.000-2806.000] | 27206.000 [22459.000-32689.000] | 9496.000 [9298.000-14283.000] |
39.68 54.10 45.50 14/1289 966522
```

#### Invocation 2

```
39.68 54.10 45.50 12/1289 966523
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4838488 B)
server: one rvisor-infra-data DataServer process (in-memory), unix socket /tmp/rvisor-wdata-3col-966553-0/data.sock
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket)
runsc: /usr/local/bin/runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V

  trial 1 | native Linux                       | Dict put p50 (us)=68.480 | Dict put p99 (us)=156.803 | Dict get p50 (us)=65.023 | Dict get p99 (us)=137.869 | Dict get mean, no clock (us)=60.755 | Ring append (M msgs/s)=4.940 | Ring append (MiB/s)=301.500 | Queue put+get (M msgs/s)=0.417 | Queue put+get (MiB/s)=25.470 | guest clock_gettime (ns)=17.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=229.284 | Dict put p99 (us)=408.543 | Dict get p50 (us)=223.347 | Dict get p99 (us)=399.926 | Dict get mean, no clock (us)=201.460 | Ring append (M msgs/s)=0.552 | Ring append (MiB/s)=33.710 | Queue put+get (M msgs/s)=0.147 | Queue put+get (MiB/s)=8.990 | guest clock_gettime (ns)=4954.000
  trial 1 | rvisor SeccompTrap Forward         | Dict put p50 (us)=80.893 | Dict put p99 (us)=209.787 | Dict get p50 (us)=83.227 | Dict get p99 (us)=197.088 | Dict get mean, no clock (us)=82.136 | Ring append (M msgs/s)=7.226 | Ring append (MiB/s)=441.050 | Queue put+get (M msgs/s)=0.260 | Queue put+get (MiB/s)=15.890 | guest clock_gettime (ns)=2663.000
  trial 1 | rvisor SeccompTrap Coalesce        | Dict put p50 (us)=125.538 | Dict put p99 (us)=255.099 | Dict get p50 (us)=124.515 | Dict get p99 (us)=235.164 | Dict get mean, no clock (us)=135.675 | Ring append (M msgs/s)=1.744 | Ring append (MiB/s)=106.420 | Queue put+get (M msgs/s)=0.201 | Queue put+get (MiB/s)=12.270 | guest clock_gettime (ns)=2444.000
  trial 1 | rvisor Ptrace Forward              | Dict put p50 (us)=130.868 | Dict put p99 (us)=259.495 | Dict get p50 (us)=128.022 | Dict get p99 (us)=243.561 | Dict get mean, no clock (us)=103.312 | Ring append (M msgs/s)=1.167 | Ring append (MiB/s)=71.230 | Queue put+get (M msgs/s)=0.279 | Queue put+get (MiB/s)=17.030 | guest clock_gettime (ns)=30860.000
  trial 1 | rvisor KVM Forward                 | Dict put p50 (us)=104.357 | Dict put p99 (us)=225.672 | Dict get p50 (us)=93.547 | Dict get p99 (us)=193.607 | Dict get mean, no clock (us)=88.588 | Ring append (M msgs/s)=2.215 | Ring append (MiB/s)=135.200 | Queue put+get (M msgs/s)=0.270 | Queue put+get (MiB/s)=16.480 | guest clock_gettime (ns)=12403.000

  trial 2 | native Linux                       | Dict put p50 (us)=71.370 | Dict put p99 (us)=151.220 | Dict get p50 (us)=66.756 | Dict get p99 (us)=126.809 | Dict get mean, no clock (us)=54.899 | Ring append (M msgs/s)=4.314 | Ring append (MiB/s)=263.330 | Queue put+get (M msgs/s)=0.379 | Queue put+get (MiB/s)=23.150 | guest clock_gettime (ns)=22.000
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=259.345 | Dict put p99 (us)=417.113 | Dict get p50 (us)=249.687 | Dict get p99 (us)=440.928 | Dict get mean, no clock (us)=206.683 | Ring append (M msgs/s)=0.678 | Ring append (MiB/s)=41.370 | Queue put+get (M msgs/s)=0.153 | Queue put+get (MiB/s)=9.360 | guest clock_gettime (ns)=5480.000
  trial 2 | rvisor SeccompTrap Forward         | Dict put p50 (us)=106.411 | Dict put p99 (us)=252.331 | Dict get p50 (us)=84.920 | Dict get p99 (us)=228.697 | Dict get mean, no clock (us)=97.002 | Ring append (M msgs/s)=4.246 | Ring append (MiB/s)=259.180 | Queue put+get (M msgs/s)=0.227 | Queue put+get (MiB/s)=13.870 | guest clock_gettime (ns)=2651.000
  trial 2 | rvisor SeccompTrap Coalesce        | Dict put p50 (us)=145.585 | Dict put p99 (us)=311.183 | Dict get p50 (us)=142.199 | Dict get p99 (us)=287.297 | Dict get mean, no clock (us)=136.709 | Ring append (M msgs/s)=1.936 | Ring append (MiB/s)=118.190 | Queue put+get (M msgs/s)=0.191 | Queue put+get (MiB/s)=11.660 | guest clock_gettime (ns)=2615.000
  trial 2 | rvisor Ptrace Forward              | Dict put p50 (us)=137.716 | Dict put p99 (us)=258.089 | Dict get p50 (us)=132.431 | Dict get p99 (us)=260.297 | Dict get mean, no clock (us)=101.106 | Ring append (M msgs/s)=1.089 | Ring append (MiB/s)=66.470 | Queue put+get (M msgs/s)=0.289 | Queue put+get (MiB/s)=17.670 | guest clock_gettime (ns)=12581.000
  trial 2 | rvisor KVM Forward                 | Dict put p50 (us)=110.229 | Dict put p99 (us)=207.151 | Dict get p50 (us)=101.983 | Dict get p99 (us)=188.938 | Dict get mean, no clock (us)=90.635 | Ring append (M msgs/s)=2.246 | Ring append (MiB/s)=137.090 | Queue put+get (M msgs/s)=0.249 | Queue put+get (MiB/s)=15.180 | guest clock_gettime (ns)=9240.000

  trial 3 | native Linux                       | Dict put p50 (us)=60.013 | Dict put p99 (us)=151.697 | Dict get p50 (us)=56.427 | Dict get p99 (us)=148.922 | Dict get mean, no clock (us)=53.975 | Ring append (M msgs/s)=4.649 | Ring append (MiB/s)=283.750 | Queue put+get (M msgs/s)=0.449 | Queue put+get (MiB/s)=27.420 | guest clock_gettime (ns)=20.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=191.803 | Dict put p99 (us)=453.458 | Dict get p50 (us)=186.975 | Dict get p99 (us)=473.677 | Dict get mean, no clock (us)=179.264 | Ring append (M msgs/s)=0.679 | Ring append (MiB/s)=41.430 | Queue put+get (M msgs/s)=0.173 | Queue put+get (MiB/s)=10.570 | guest clock_gettime (ns)=23623.000
  trial 3 | rvisor SeccompTrap Forward         | Dict put p50 (us)=124.771 | Dict put p99 (us)=228.372 | Dict get p50 (us)=109.808 | Dict get p99 (us)=219.790 | Dict get mean, no clock (us)=83.378 | Ring append (M msgs/s)=7.302 | Ring append (MiB/s)=445.680 | Queue put+get (M msgs/s)=0.302 | Queue put+get (MiB/s)=18.440 | guest clock_gettime (ns)=1882.000
  trial 3 | rvisor SeccompTrap Coalesce        | Dict put p50 (us)=120.738 | Dict put p99 (us)=229.214 | Dict get p50 (us)=120.007 | Dict get p99 (us)=228.382 | Dict get mean, no clock (us)=122.871 | Ring append (M msgs/s)=2.203 | Ring append (MiB/s)=134.440 | Queue put+get (M msgs/s)=0.210 | Queue put+get (MiB/s)=12.840 | guest clock_gettime (ns)=1820.000
  trial 3 | rvisor Ptrace Forward              | Dict put p50 (us)=131.358 | Dict put p99 (us)=255.663 | Dict get p50 (us)=129.065 | Dict get p99 (us)=247.844 | Dict get mean, no clock (us)=112.578 | Ring append (M msgs/s)=1.072 | Ring append (MiB/s)=65.430 | Queue put+get (M msgs/s)=0.284 | Queue put+get (MiB/s)=17.330 | guest clock_gettime (ns)=26640.000
  trial 3 | rvisor KVM Forward                 | Dict put p50 (us)=96.943 | Dict put p99 (us)=192.905 | Dict get p50 (us)=88.627 | Dict get p99 (us)=185.852 | Dict get mean, no clock (us)=81.306 | Ring append (M msgs/s)=2.127 | Ring append (MiB/s)=129.810 | Queue put+get (M msgs/s)=0.297 | Queue put+get (MiB/s)=18.160 | guest clock_gettime (ns)=9503.000

=== Summary: median [min-max] over 3 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap Forward | rvisor SeccompTrap Coalesce | rvisor Ptrace Forward | rvisor KVM Forward |
|---|---|---|---|---|---|---|
| Dict put p50 (us)          | 68.480 [60.013-71.370] | 229.284 [191.803-259.345] | 106.411 [80.893-124.771] | 125.538 [120.738-145.585] | 131.358 [130.868-137.716] | 104.357 [96.943-110.229] |
| Dict put p99 (us)          | 151.697 [151.220-156.803] | 417.113 [408.543-453.458] | 228.372 [209.787-252.331] | 255.099 [229.214-311.183] | 258.089 [255.663-259.495] | 207.151 [192.905-225.672] |
| Dict get p50 (us)          | 65.023 [56.427-66.756] | 223.347 [186.975-249.687] | 84.920 [83.227-109.808] | 124.515 [120.007-142.199] | 129.065 [128.022-132.431] | 93.547 [88.627-101.983] |
| Dict get p99 (us)          | 137.869 [126.809-148.922] | 440.928 [399.926-473.677] | 219.790 [197.088-228.697] | 235.164 [228.382-287.297] | 247.844 [243.561-260.297] | 188.938 [185.852-193.607] |
| Dict get mean, no clock (us) | 54.899 [53.975-60.755] | 201.460 [179.264-206.683] | 83.378 [82.136-97.002] | 135.675 [122.871-136.709] | 103.312 [101.106-112.578] | 88.588 [81.306-90.635] |
| Ring append (M msgs/s)     | 4.649 [4.314-4.940] | 0.678 [0.552-0.679] | 7.226 [4.246-7.302] | 1.936 [1.744-2.203] | 1.089 [1.072-1.167] | 2.215 [2.127-2.246] |
| Ring append (MiB/s)        | 283.750 [263.330-301.500] | 41.370 [33.710-41.430] | 441.050 [259.180-445.680] | 118.190 [106.420-134.440] | 66.470 [65.430-71.230] | 135.200 [129.810-137.090] |
| Queue put+get (M msgs/s)   | 0.417 [0.379-0.449] | 0.153 [0.147-0.173] | 0.260 [0.227-0.302] | 0.201 [0.191-0.210] | 0.284 [0.279-0.289] | 0.270 [0.249-0.297] |
| Queue put+get (MiB/s)      | 25.470 [23.150-27.420] | 9.360 [8.990-10.570] | 15.890 [13.870-18.440] | 12.270 [11.660-12.840] | 17.330 [17.030-17.670] | 16.480 [15.180-18.160] |
| guest clock_gettime (ns)   | 20.000 [17.000-22.000] | 5480.000 [4954.000-23623.000] | 2651.000 [1882.000-2663.000] | 2444.000 [1820.000-2615.000] | 26640.000 [12581.000-30860.000] | 9503.000 [9240.000-12403.000] |
33.22 51.72 44.90 10/1235 982809
```

#### Invocation 3

```
33.22 51.72 44.90 11/1239 982814
=== Guest data primitives: native Linux | runsc | rvisor ===
guest: static musl x86-64 ELF, same binary in every column (4838488 B)
server: one rvisor-infra-data DataServer process (in-memory), unix socket /tmp/rvisor-wdata-3col-982857-0/data.sock
workload: dict 2000 put+get round trips (64 B values, 10% warm-up) | ring 2000 appends x 64 msgs, pipeline 8 | queue 1000 rounds x 64 msgs (put then get, single_reader auto-ack) | 64 B msgs
transport: native/runsc = guest connects the unix socket; rvisor = guest opens /run/rvisor/data (DataFile -> same socket)
runsc: /usr/local/bin/runsc (runsc version release-20261123.2; spec: 1.2.1)
kvm: nested KVM under WSL2/Hyper-V

  trial 1 | native Linux                       | Dict put p50 (us)=59.863 | Dict put p99 (us)=132.415 | Dict get p50 (us)=58.560 | Dict get p99 (us)=126.079 | Dict get mean, no clock (us)=56.113 | Ring append (M msgs/s)=5.098 | Ring append (MiB/s)=311.160 | Queue put+get (M msgs/s)=0.485 | Queue put+get (MiB/s)=29.570 | guest clock_gettime (ns)=18.000
  trial 1 | runsc --platform=systrap           | Dict put p50 (us)=188.677 | Dict put p99 (us)=382.982 | Dict get p50 (us)=183.948 | Dict get p99 (us)=353.465 | Dict get mean, no clock (us)=184.659 | Ring append (M msgs/s)=0.930 | Ring append (MiB/s)=56.740 | Queue put+get (M msgs/s)=0.160 | Queue put+get (MiB/s)=9.800 | guest clock_gettime (ns)=4174.000
  trial 1 | rvisor SeccompTrap Forward         | Dict put p50 (us)=110.447 | Dict put p99 (us)=203.964 | Dict get p50 (us)=92.404 | Dict get p99 (us)=194.907 | Dict get mean, no clock (us)=86.705 | Ring append (M msgs/s)=6.937 | Ring append (MiB/s)=423.410 | Queue put+get (M msgs/s)=0.281 | Queue put+get (MiB/s)=17.180 | guest clock_gettime (ns)=1927.000
  trial 1 | rvisor SeccompTrap Coalesce        | Dict put p50 (us)=130.086 | Dict put p99 (us)=257.307 | Dict get p50 (us)=127.701 | Dict get p99 (us)=236.347 | Dict get mean, no clock (us)=136.285 | Ring append (M msgs/s)=2.075 | Ring append (MiB/s)=126.650 | Queue put+get (M msgs/s)=0.215 | Queue put+get (MiB/s)=13.150 | guest clock_gettime (ns)=1856.000
  trial 1 | rvisor Ptrace Forward              | Dict put p50 (us)=144.008 | Dict put p99 (us)=255.328 | Dict get p50 (us)=135.480 | Dict get p99 (us)=244.261 | Dict get mean, no clock (us)=111.988 | Ring append (M msgs/s)=1.012 | Ring append (MiB/s)=61.760 | Queue put+get (M msgs/s)=0.266 | Queue put+get (MiB/s)=16.210 | guest clock_gettime (ns)=26235.000
  trial 1 | rvisor KVM Forward                 | Dict put p50 (us)=114.236 | Dict put p99 (us)=221.484 | Dict get p50 (us)=109.838 | Dict get p99 (us)=197.544 | Dict get mean, no clock (us)=101.615 | Ring append (M msgs/s)=1.567 | Ring append (MiB/s)=95.640 | Queue put+get (M msgs/s)=0.284 | Queue put+get (MiB/s)=17.360 | guest clock_gettime (ns)=9565.000

  trial 2 | native Linux                       | Dict put p50 (us)=60.685 | Dict put p99 (us)=141.317 | Dict get p50 (us)=57.534 | Dict get p99 (us)=128.934 | Dict get mean, no clock (us)=59.516 | Ring append (M msgs/s)=5.277 | Ring append (MiB/s)=322.080 | Queue put+get (M msgs/s)=0.463 | Queue put+get (MiB/s)=28.230 | guest clock_gettime (ns)=17.000
  trial 2 | runsc --platform=systrap           | Dict put p50 (us)=204.462 | Dict put p99 (us)=340.855 | Dict get p50 (us)=201.522 | Dict get p99 (us)=342.360 | Dict get mean, no clock (us)=218.881 | Ring append (M msgs/s)=0.579 | Ring append (MiB/s)=35.310 | Queue put+get (M msgs/s)=0.145 | Queue put+get (MiB/s)=8.860 | guest clock_gettime (ns)=6175.000
  trial 2 | rvisor SeccompTrap Forward         | Dict put p50 (us)=114.166 | Dict put p99 (us)=241.503 | Dict get p50 (us)=112.042 | Dict get p99 (us)=207.167 | Dict get mean, no clock (us)=88.906 | Ring append (M msgs/s)=5.581 | Ring append (MiB/s)=340.650 | Queue put+get (M msgs/s)=0.237 | Queue put+get (MiB/s)=14.460 | guest clock_gettime (ns)=2802.000
  trial 2 | rvisor SeccompTrap Coalesce        | Dict put p50 (us)=151.386 | Dict put p99 (us)=296.109 | Dict get p50 (us)=150.318 | Dict get p99 (us)=286.105 | Dict get mean, no clock (us)=168.908 | Ring append (M msgs/s)=1.681 | Ring append (MiB/s)=102.620 | Queue put+get (M msgs/s)=0.183 | Queue put+get (MiB/s)=11.150 | guest clock_gettime (ns)=1904.000
  trial 2 | rvisor Ptrace Forward              | Dict put p50 (us)=153.240 | Dict put p99 (us)=397.841 | Dict get p50 (us)=139.935 | Dict get p99 (us)=418.390 | Dict get mean, no clock (us)=108.960 | Ring append (M msgs/s)=0.965 | Ring append (MiB/s)=58.900 | Queue put+get (M msgs/s)=0.232 | Queue put+get (MiB/s)=14.170 | guest clock_gettime (ns)=32006.000
  trial 2 | rvisor KVM Forward                 | Dict put p50 (us)=108.736 | Dict put p99 (us)=234.349 | Dict get p50 (us)=99.799 | Dict get p99 (us)=212.002 | Dict get mean, no clock (us)=88.277 | Ring append (M msgs/s)=1.997 | Ring append (MiB/s)=121.910 | Queue put+get (M msgs/s)=0.277 | Queue put+get (MiB/s)=16.920 | guest clock_gettime (ns)=9809.000

  trial 3 | native Linux                       | Dict put p50 (us)=61.296 | Dict put p99 (us)=141.708 | Dict get p50 (us)=57.509 | Dict get p99 (us)=124.120 | Dict get mean, no clock (us)=50.753 | Ring append (M msgs/s)=5.070 | Ring append (MiB/s)=309.460 | Queue put+get (M msgs/s)=0.481 | Queue put+get (MiB/s)=29.350 | guest clock_gettime (ns)=17.000
  trial 3 | runsc --platform=systrap           | Dict put p50 (us)=218.815 | Dict put p99 (us)=706.573 | Dict get p50 (us)=214.827 | Dict get p99 (us)=958.926 | Dict get mean, no clock (us)=196.639 | Ring append (M msgs/s)=0.644 | Ring append (MiB/s)=39.330 | Queue put+get (M msgs/s)=0.150 | Queue put+get (MiB/s)=9.170 | guest clock_gettime (ns)=5977.000
  trial 3 | rvisor SeccompTrap Forward         | Dict put p50 (us)=81.264 | Dict put p99 (us)=272.596 | Dict get p50 (us)=77.347 | Dict get p99 (us)=247.974 | Dict get mean, no clock (us)=108.154 | Ring append (M msgs/s)=5.019 | Ring append (MiB/s)=306.320 | Queue put+get (M msgs/s)=0.233 | Queue put+get (MiB/s)=14.220 | guest clock_gettime (ns)=1992.000
  trial 3 | rvisor SeccompTrap Coalesce        | Dict put p50 (us)=128.303 | Dict put p99 (us)=257.637 | Dict get p50 (us)=126.399 | Dict get p99 (us)=229.209 | Dict get mean, no clock (us)=141.078 | Ring append (M msgs/s)=1.842 | Ring append (MiB/s)=112.440 | Queue put+get (M msgs/s)=0.219 | Queue put+get (MiB/s)=13.390 | guest clock_gettime (ns)=1938.000
  trial 3 | rvisor Ptrace Forward              | Dict put p50 (us)=129.294 | Dict put p99 (us)=275.427 | Dict get p50 (us)=126.990 | Dict get p99 (us)=243.234 | Dict get mean, no clock (us)=108.039 | Ring append (M msgs/s)=1.034 | Ring append (MiB/s)=63.090 | Queue put+get (M msgs/s)=0.254 | Queue put+get (MiB/s)=15.480 | guest clock_gettime (ns)=24352.000
  trial 3 | rvisor KVM Forward                 | Dict put p50 (us)=113.735 | Dict put p99 (us)=256.155 | Dict get p50 (us)=108.615 | Dict get p99 (us)=222.781 | Dict get mean, no clock (us)=82.306 | Ring append (M msgs/s)=1.945 | Ring append (MiB/s)=118.710 | Queue put+get (M msgs/s)=0.280 | Queue put+get (MiB/s)=17.110 | guest clock_gettime (ns)=9511.000

=== Summary: median [min-max] over 3 trials ===
| metric                     | native Linux | runsc --platform=systrap | rvisor SeccompTrap Forward | rvisor SeccompTrap Coalesce | rvisor Ptrace Forward | rvisor KVM Forward |
|---|---|---|---|---|---|---|
| Dict put p50 (us)          | 60.685 [59.863-61.296] | 204.462 [188.677-218.815] | 110.447 [81.264-114.166] | 130.086 [128.303-151.386] | 144.008 [129.294-153.240] | 113.735 [108.736-114.236] |
| Dict put p99 (us)          | 141.317 [132.415-141.708] | 382.982 [340.855-706.573] | 241.503 [203.964-272.596] | 257.637 [257.307-296.109] | 275.427 [255.328-397.841] | 234.349 [221.484-256.155] |
| Dict get p50 (us)          | 57.534 [57.509-58.560] | 201.522 [183.948-214.827] | 92.404 [77.347-112.042] | 127.701 [126.399-150.318] | 135.480 [126.990-139.935] | 108.615 [99.799-109.838] |
| Dict get p99 (us)          | 126.079 [124.120-128.934] | 353.465 [342.360-958.926] | 207.167 [194.907-247.974] | 236.347 [229.209-286.105] | 244.261 [243.234-418.390] | 212.002 [197.544-222.781] |
| Dict get mean, no clock (us) | 56.113 [50.753-59.516] | 196.639 [184.659-218.881] | 88.906 [86.705-108.154] | 141.078 [136.285-168.908] | 108.960 [108.039-111.988] | 88.277 [82.306-101.615] |
| Ring append (M msgs/s)     | 5.098 [5.070-5.277] | 0.644 [0.579-0.930] | 5.581 [5.019-6.937] | 1.842 [1.681-2.075] | 1.012 [0.965-1.034] | 1.945 [1.567-1.997] |
| Ring append (MiB/s)        | 311.160 [309.460-322.080] | 39.330 [35.310-56.740] | 340.650 [306.320-423.410] | 112.440 [102.620-126.650] | 61.760 [58.900-63.090] | 118.710 [95.640-121.910] |
| Queue put+get (M msgs/s)   | 0.481 [0.463-0.485] | 0.150 [0.145-0.160] | 0.237 [0.233-0.281] | 0.215 [0.183-0.219] | 0.254 [0.232-0.266] | 0.280 [0.277-0.284] |
| Queue put+get (MiB/s)      | 29.350 [28.230-29.570] | 9.170 [8.860-9.800] | 14.460 [14.220-17.180] | 13.150 [11.150-13.390] | 15.480 [14.170-16.210] | 17.110 [16.920-17.360] |
| guest clock_gettime (ns)   | 17.000 [17.000-18.000] | 5977.000 [4174.000-6175.000] | 1992.000 [1927.000-2802.000] | 1904.000 [1856.000-1938.000] | 26235.000 [24352.000-32006.000] | 9565.000 [9511.000-9809.000] |
30.01 49.42 44.31 15/1281 1009580
```
