# `rvisor-bench` Benchmarks & Scoreboard Baselines

This document records reproducible optimised (`--release`) baseline measurements for the scoreboards in `crates/rvisor-bench/` (`create`, `runtime`, `workloads`, `join --live`, and `drain --sim`). Every command below runs from a clean checkout via `cargo xtask bench ...`, which builds `rvisor-bench` with `--release`.

## Python SDK sandbox lifecycle

The [SDK lifecycle benchmark](sdk_lifecycle/README.md) runs create, a guest readiness challenge, exec, a memory snapshot, termination, and restore through both SDKs against existing local stacks. It records each operation's wall time and client CPU, with optional Linux cgroup CPU, memory and process PSS in a separate pass. A fresh challenge and a persisted file verify restored memory and filesystem state.

### Local rvisor release measurements, 2026-12-01

The Mac client was an Apple M5 running macOS 26.5.1 arm64 and Python 3.14.8. The Linux server was an Intel Xeon 6975P-C with 743.8 GiB RAM, Ubuntu 24.04.5 LTS x86_64, kernel 7.0.0-1017-aws. The Rust binaries used the repository's rustc 1.100.0 (`0ef1bc386`) and the release profile. Runs were sequential per host across two warm local stacks with the client on the Mac. The results below are the rvisor samples.

The integration build was commit `8f27b6b9cef066da82f5212e2a90185c743ca94e` with source tree `8e7ccc37fbec044044d789300bb130bd1803e417`, reproduced by merging shell `16adff54`, exec `b12c8e57` and snapshot `730803d6` on `70d1e597`. The measuring scripts were at `5e67549b`. Both scenarios used one CPU, 512 MiB and a warmed x86_64 rootfs from `python:3.12-slim@sha256:aa943ce411423c7582288f18707ff66eddcbaeb510502d747a72aeb34f30d159`. The fixture alias `ubuntu` resolved to that pinned Python image.

Set the local stack URLs and supply disjoint cgroups covering the rvisor control-plane services and the worker/sandbox parent as described in the SDK lifecycle benchmark guide. The recorded run interleaved both platforms. With shared flags in a Bash array, the commands were

```bash
bench=crates/rvisor-bench/sdk_lifecycle/bench.py
common=(--platform both --measurement both --rvisor-image ubuntu
        --modal-app "$LOCAL_MODAL_APP" --cgroups "$CGROUPS_JSON"
        --ssh "$WORKER_HOST" --observer-sudo)
python "$bench" "${common[@]}" --scenario lifecycle --runs 9 --out target/reviewed-lifecycle.jsonl
python "$bench" "${common[@]}" --scenario create-exec --runs 11 --out target/reviewed-create-exec.jsonl
```

The following output is from `bench.py --report`. The resource samples include all CPU consumed inside the selected cgroups across the observer window. Absolute cgroup memory includes the services already running at phase entry. Both terminal tables report sampled medians. The latency ranges give the smallest and largest observed wall times.

```text
rvisor  resources  (medians of complete runs)
phase              n     wall ms        wall range ms    client core-ms    client peak RSS MiB   server core-ms   cgroup peak MiB   peak above start MiB
create             9      78.791 71.76..141.91                    1.746                  33.66           63.895            607.70                  20.16
ready_proof        9     201.961 126.67..248.19                   0.618                  33.66          151.478            681.39                  68.94
exec               9     135.065 117.42..183.73                   0.671                  33.66          129.356            689.29                   7.89
snapshot           9      95.431 90.90..147.64                    0.471                  33.66           75.073            784.30                 110.39
terminate_source   9      65.164 56.85..129.39                    1.465                  33.66           17.116            770.83                   0.18
restore            9      68.046 58.46..131.49                    0.627                  33.66           38.316            640.96                  14.38
restored_proof     9     135.288 130.81..190.82                   0.823                  33.66           74.683            680.46                  39.21
restored_exec      9      64.851 56.67..141.62                    0.631                  33.66           63.274            690.81                  10.86
terminate_restored  9      64.335 40.40..125.60                    1.386                  33.66           13.595            690.56                   0.04

rvisor  timing  (medians of complete runs)
phase              n     wall ms        wall range ms    client core-ms    client peak RSS MiB
create             9      78.464 70.71..141.89                    1.580                  33.62
ready_proof        9     195.737 167.01..225.88                   0.482                  33.62
exec               9     124.947 121.97..178.06                   0.673                  33.62
snapshot           9      95.554 88.03..168.06                    0.318                  33.62
terminate_source   9      61.026 59.29..133.13                    1.479                  33.62
restore            9      66.269 59.13..131.84                    0.597                  33.62
restored_proof     9     134.943 126.42..172.31                   0.503                  33.62
restored_exec      9      64.002 56.80..77.08                     0.412                  33.62
terminate_restored  9      63.590 53.66..119.89                    1.222                  33.62

rvisor  resources  (medians of complete runs)
phase              n     wall ms        wall range ms    client core-ms    client peak RSS MiB   server core-ms   cgroup peak MiB   peak above start MiB
create_exec       11     119.819 109.98..193.78                   2.101                  33.72           45.482            936.86                  15.40
terminate         11      37.210 30.80..98.17                     0.711                  33.72            7.527            936.15                   0.24

rvisor  timing  (medians of complete runs)
phase              n     wall ms        wall range ms    client core-ms    client peak RSS MiB
create_exec       11     117.661 99.22..177.49                    1.856                  33.66
terminate         11      41.297 31.16..128.54                    0.530                  33.66
```

Across nine resource runs, sampled peak `rvisor-warden` PSS was 145.02 MiB during snapshot (144.77–145.71 MiB), 16.48 MiB during the restore call (16.39–16.68 MiB), and 53.41 MiB during the first restored guest challenge (53.38–53.67 MiB). All nine windows in each phase observed the warden. The challenge reads and hashes the 32 MiB buffer inside the restored process.

The PTY trials used the default `rvisor shell --image ubuntu` launch against the same server. The Mac release binaries were built from `70d1e597` (baseline, SHA-256 `b53b5cf640643d618643b7a6515dd5a4f52e1429888ecd2d49d357f9e79bff6a`) and `16adff54` (candidate, SHA-256 `ed987bab6a4b555ecb37857e2ba1e2fe3dcf07d091aefc1811b33710e7359cef`). Each of the 21 alternating pairs produced a prompt and returned guest exit status 7.

```sh
python crates/rvisor-bench/sdk_lifecycle/shell_tti.py \
  --baseline "$BASELINE_RVISOR" --candidate "$CANDIDATE_RVISOR" \
  --image ubuntu --runs 21 --prompt 'root@localhost:~# ' --out target/reviewed-shell.jsonl
```

```text
binary       n     TTI p50 ms [min..max]     exit p50 ms [min..max]
candidate   21      87.07 [79.08..153.40]      35.09 [31.12..100.58]
baseline    21     118.66 [104.62..187.52]      34.06 [32.20..100.42]
```

The candidate showed a shorter TTI in 17 of 21 pairs. The median paired reduction was 30.44 ms.

## Linux runtime workloads, 2026-12-01

Five rotating trials compared identical optimized binaries on a 96-vCPU Intel Xeon 6975P-C KVM host with 480 MiB shared L3, 743.8 GiB RAM, Ubuntu 24.04.5 x86-64 and Linux 7.0.0-1017-aws. The Mac SDK client ran Python 3.14.8 on Apple M5 arm64. Each workload had one CPU and 2 GiB memory. Native and runsc used `systemd-run --scope` limits. The rvisor job's host cgroup reported `cpu.max=100000 100000` and `memory.max=2147483648`. The published columns are the native, runsc and rvisor samples from the same sequential run. Every non-capability workload completed and verified its output in all five trials.

The guest suite used 7-Zip 23.01, STREAM 5.10 and fio 3.39, compiled on Ubuntu x86-64 with GCC 13.3.0 (7-Zip is the official statically linked binary). The release rvisor stack used Rust 1.100.0, integrated tree `8e7ccc37fbec044044d789300bb130bd1803e417`, and the systrap backend. `runsc version release-20261123.2` used `--platform=systrap --network=none --overlay2=none`. Native wrote to a fresh directory on XFS over a three-NVMe RAID0 array. `runsc` used a fresh XFS bind mount on the same array. The SDK used a fresh directory under `/root` in a private rvisor ExtentFs overlay on the prewarmed Python 3.12 image (`sha256:aa943ce411423c7582288f18707ff66eddcbaeb510502d747a72aeb34f30d159`).

The [workload guide](runtime_workloads/README.md) gives the exact tool build, runtime options, integrity checks and environment setup. Measurement code was at `7485e7f8`. With the prepared Linux root, its identical tool archive and local SDK credentials, the public reproduction command is

```sh
python3 crates/rvisor-bench/runtime_workloads/bench.py --host "$WORKER_HOST" \
  --host-root "$HOST_WORK" --bundle "$TOOL_BUNDLE" --platforms native runsc rvisor \
  --rvisor-image ubuntu --memory 2048 --runs 5 --out score.jsonl
python3 crates/rvisor-bench/runtime_workloads/report.py score.jsonl
```

The report prints the median and full trial range. Each STREAM result is the best timed full-array kernel iteration within that trial and passed upstream array validation. The three 256 MiB arrays together exceed this host's shared L3. Each individual array is smaller than that cache. A formal STREAM main-memory submission requires larger individual arrays on this host. Fio performs CRC32C-verified reads of the full file following writes. POSIX uses an independent byte comparison on both 64 MiB passes.

| Guest workload | native | runsc | rvisor |
|---|---:|---:|---:|
| 7-Zip compress (MIPS) | 7753.000 [7649.000–7753.000] | 8192.000 [8100.000–8251.000] | 7235.000 [6941.000–7276.000] |
| 7-Zip decompress (MIPS) | 7209.000 [7195.000–7214.000] | 6992.000 [6969.000–7007.000] | 7105.000 [7077.000–7116.000] |
| STREAM Copy (MB/s) | 25444.100 [24195.200–26245.100] | 29366.200 [26783.200–29802.700] | 24285.000 [23648.600–24696.200] |
| STREAM Scale (MB/s) | 18408.800 [18320.100–19022.400] | 20474.800 [19911.400–20730.200] | 16915.700 [16725.500–17025.700] |
| STREAM Add (MB/s) | 19195.100 [18752.100–19899.400] | 19839.100 [19616.800–20623.000] | 18274.600 [17694.000–18608.700] |
| STREAM Triad (MB/s) | 19148.100 [18779.200–19892.500] | 20202.800 [19751.500–20846.700] | 18063.000 [17588.200–18491.100] |
| fio buffered sequential write (MiB/s) | 2909.091 [2782.609–2909.091] | 1254.902 [1230.769–1280.000] | 1254.902 [1163.636–1333.333] |
| fio buffered verification read (MiB/s) | 4923.077 [4923.077–4923.077] | 1000.000 [941.176–1103.448] | 2666.667 [1207.547–3047.619] |
| fio 4 KiB random write (IOPS) | 29897.810 [29049.645–30117.647] | 13255.663 [12154.303–13342.020] | 195047.619 [163840.000–195047.619] |
| fio 4 KiB verification read (IOPS) | 682666.667 [682666.667–682666.667] | 25440.994 [24824.242–35310.345] | 315076.923 [256000.000–341333.333] |
| fio direct-requested sequential write (MiB/s) | 1142.857 [1103.448–1163.636] | alignment unverified | alignment unverified |
| fio direct-requested verification read (MiB/s) | 771.084 [719.101–820.513] | alignment unverified | alignment unverified |
| POSIX buffered write (MiB/s) | 7438.450 [7318.310–7618.640] | 6270.650 [5585.630–6748.200] | 2074.930 [2012.740–2103.080] |
| POSIX warm verified read (MiB/s) | 9028.640 [8787.490–9431.970] | 3587.570 [1278.900–4591.540] | 3459.890 [3322.810–3482.400] |
| POSIX 64 MiB warm read + verify (ms) | 7.089 [6.785–7.283] | 17.839 [13.939–50.043] | 18.498 [18.378–19.261] |
| POSIX 64 MiB read + verify after DONTNEED (ms) | 12.124 [11.879–12.423] | 12.393 [12.088–13.781] | 34.754 [18.112–56.689] |
| POSIX fdatasync (ms) | 4.363 [3.661–4.787] | 4.108 [3.729–4.985] | 0.008 [0.007–0.008] |

The score uses fio’s built-in `select` helper timer on all platforms. The default Linux timerfd variant 5 times aborted during guest initialization on rvisor. The original binary completed on native and runsc. An aligned 4 KiB direct-requested write succeeded everywhere. Only native rejected the offset-1 negative control with `EINVAL`, so the sandbox direct-requested speeds remain out of the table.

The warm 64 MiB files contained 16,384 4 KiB pages. After `POSIX_FADV_DONTNEED`, the exposed `mincore` residency was native 0 pages, runsc 16,384 pages, rvisor 16,384 pages. Native and the rvisor root have different sync semantics. The rvisor VFS acknowledges `fdatasync` on built-in image files in memory, and `fadvise64` accepts hints without evicting stored data. The recorded sandbox file rates measure guest-visible I/O on those backings. Crash durability and attached-volume performance require separate tests.

A second pass at `203d9c8a` compared the host block counters for the 64 MiB POSIX operation on the same server. It writes, calls `fdatasync`, verifies the entire file twice (once after the eviction hint), and unlinks it. For native and runsc, `IOAccounting=yes` systemd scopes include process startup. Each of three trials captured the same XFS RAID device (`md0`) at return and one second later. Values below are device MiB from the corresponding scope; component NVMe devices are counted separately by the kernel and excluded from these totals.

```sh
python3 crates/rvisor-bench/runtime_workloads/bench.py --host "$WORKER_HOST" \
  --host-root "$HOST_WORK" --bundle "$TOOL_BUNDLE" --platforms native runsc rvisor \
  --rvisor-image ubuntu --memory 2048 --only posix_seq --runs 3 \
  --io-scopes "$JOB_SCOPE_GLOBS_JSON" --out block-io.jsonl
```

| Scope | Verified trials | Block read after 1 s (MiB) | Block written after 1 s (MiB) |
|---|---:|---:|---:|
| Native systemd scope, `md0` | 3/3 | 64.000 each | 64.031 each |
| runsc systemd scope, `md0` | 3/3 | 0 each | 64.031 each |
| rvisor worker's exact sandbox cgroup | 3/3 | controller unavailable | controller unavailable |

The default rvisor worker delegation enabled CPU, memory and PIDs. Host `/proc/PID/io` deltas for the two stable PIDs directly in its sandbox cgroup were zero for storage reads and writes in all three passes. The broader user slice also contains unrelated work. The two observations have different scope from a per-job `io.stat` reading.

Raw guest scores below list each trial in its original order.

```text
native 7zip        compress_mips     7753.000, 7753.000, 7649.000, 7688.000, 7753.000
native 7zip        decompress_mips   7210.000, 7204.000, 7195.000, 7209.000, 7214.000
native stream      triad_mb_s        18779.200, 19410.100, 19107.100, 19148.100, 19892.500
native fio_seq     write_mib_s       2909.091, 2782.609, 2782.609, 2909.091, 2909.091
native fio_seq     read_mib_s        4923.077, 4923.077, 4923.077, 4923.077, 4923.077
native fio_random  write_iops        29049.645, 30117.647, 29897.810, 29049.645, 30117.647
native posix_seq   fdatasync_ms      4.787, 3.960, 4.477, 3.661, 4.363
runsc  7zip        compress_mips     8211.000, 8192.000, 8155.000, 8251.000, 8100.000
runsc  7zip        decompress_mips   6999.000, 6992.000, 7007.000, 6969.000, 6990.000
runsc  stream      triad_mb_s        19751.500, 20846.700, 20202.800, 20798.100, 20015.200
runsc  fio_seq     write_mib_s       1254.902, 1230.769, 1254.902, 1280.000, 1254.902
runsc  fio_seq     read_mib_s        955.224, 1000.000, 1103.448, 941.176, 1103.448
runsc  fio_random  write_iops        13342.020, 13255.663, 12154.303, 13003.175, 13255.663
runsc  posix_seq   fdatasync_ms      4.985, 4.279, 4.108, 4.011, 3.729
rvisor 7zip        compress_mips     7273.000, 7276.000, 7234.000, 7235.000, 6941.000
rvisor 7zip        decompress_mips   7105.000, 7097.000, 7116.000, 7115.000, 7077.000
rvisor stream      triad_mb_s        17588.200, 18063.000, 18230.700, 18491.100, 18038.100
rvisor fio_seq     write_mib_s       1163.636, 1333.333, 1254.902, 1185.185, 1280.000
rvisor fio_seq     read_mib_s        1207.547, 2666.667, 3047.619, 1939.394, 3047.619
rvisor fio_random  write_iops        163840.000, 195047.619, 186181.818, 195047.619, 195047.619
rvisor posix_seq   fdatasync_ms      0.008, 0.008, 0.008, 0.007, 0.008
```

### Deployed warden repeat

The updated warden combines snapshot streaming (`32a942a8`) and the KVM clock-frequency change (`0f34a5d4`) at `775bfc2af99380a842b43a3fb53466dbfd65477c`. Both live warden processes in the measured job had SHA-256 `21f14ee42c6b2a4522da859a36d0f7a3a1eb8435636d326c3baefdd1ab4bfa34`. The job kept one CPU and 2 GiB. The same Mac client drove the same Linux host, release profile, systrap backends, SDK image and five SHA-verified guest binaries as the baseline above. The command and workload options above apply to this repeat, with measurement code at `e323aafd`. Each row gives the median and full range from five new trials. [Per-trial metrics and capability results](runtime_workloads/deployed-x86_64.jsonl)

| Guest workload | native | runsc | rvisor |
|---|---:|---:|---:|
| 7-Zip compress (MIPS) | 7727.000 [6377.000–7853.000] | 8216.000 [8155.000–8349.000] | 7259.000 [6851.000–7370.000] |
| 7-Zip decompress (MIPS) | 7207.000 [7174.000–7212.000] | 6981.000 [6973.000–6987.000] | 7085.000 [7071.000–7091.000] |
| STREAM Copy (MB/s) | 26670.300 [24493.400–27531.800] | 29552.000 [26885.200–29728.700] | 24387.500 [23455.500–24891.900] |
| STREAM Scale (MB/s) | 19094.200 [18479.000–19485.800] | 20646.600 [20273.900–20753.300] | 16963.200 [16610.000–17235.500] |
| STREAM Add (MB/s) | 20030.500 [19281.400–20455.400] | 20475.600 [20118.500–20652.700] | 18307.800 [17621.200–18640.400] |
| STREAM Triad (MB/s) | 20082.500 [19220.200–20564.500] | 20846.700 [20153.300–20883.400] | 18058.700 [17469.800–18423.900] |
| fio buffered sequential write (MiB/s) | 2909.091 [2782.609–2909.091] | 1280.000 [1254.902–1280.000] | 1280.000 [1230.769–1280.000] |
| fio buffered verification read (MiB/s) | 4923.077 [4571.429–4923.077] | 955.224 [914.286–2285.714] | 3047.619 [1729.730–3047.619] |
| fio 4 KiB random write (IOPS) | 28054.795 [27306.667–28444.444] | 13385.621 [12760.125–13698.997] | 186181.818 [186181.818–195047.619] |
| fio 4 KiB verification read (IOPS) | 682666.667 [682666.667–682666.667] | 34133.333 [25440.994–39766.990] | 315076.923 [315076.923–315076.923] |
| fio direct-requested sequential write (MiB/s) | 1185.185 [969.697–1185.185] | alignment unverified | alignment unverified |
| fio direct-requested verification read (MiB/s) | 790.123 [727.273–831.169] | alignment unverified | alignment unverified |
| POSIX buffered write (MiB/s) | 7420.580 [7251.310–7465.640] | 6351.830 [6013.430–6552.660] | 2043.040 [1980.940–2087.940] |
| POSIX warm verified read (MiB/s) | 9178.790 [9140.960–9297.290] | 4172.810 [1130.470–4899.680] | 3750.820 [3295.820–3848.140] |
| POSIX 64 MiB warm read + verify (ms) | 6.973 [6.884–7.001] | 15.337 [13.062–56.614] | 17.063 [16.631–19.419] |
| POSIX 64 MiB read + verify after DONTNEED (ms) | 11.920 [11.731–12.130] | 12.908 [12.334–58.959] | 29.379 [17.118–56.507] |
| POSIX fdatasync (ms) | 4.181 [3.521–4.599] | 4.010 [3.934–4.489] | 0.008 [0.008–0.013] |

Every standard CPU, STREAM and verified file workload passed five times on each platform. Rvisor's five stock fio invocations again exited 134 during timer initialization. The scored fio binary used the upstream `select` helper. Only native Linux returned `EINVAL` for the misaligned direct write. After the 64 MiB file eviction hint, the observed resident page count was zero on native and 16,384 on both runsc and rvisor.

Three further 64 MiB POSIX samples per platform used the same host accounting command and one-second settle interval as the baseline. In each trial the native `md0` scope charged 64.000 MiB read and 64.031 MiB written, and the runsc `md0` scope charged 0.000 MiB read and 64.031 MiB written. The rvisor job's cgroup lacked `io.stat`, and both stable warden PIDs had zero changes to their read, write and cancelled-write storage-byte counters in every trial. These guest-visible filesystem rates apply to the backings described above.

## Environment & Metadata

- **Settled 3-column real-workload rows on `main` (post-#430 Ubuntu userland & #515 adaptive spin):** `9e836b29` (`main` with `#430` dynamic ELF / Ubuntu 24.04 userland and `#515` x86-64 systrap adaptive spin; 3 back-to-back runs in `## Real-workload rows`)
- **Settled 3-column in-sandbox loopback TCP scoreboard on `main`:** `d1fab880` (`main` with `#265` warden `NetSubsystem`, `#334`, and `#534` idle TCP timer fix; 3 back-to-back runs in §0b-2)
- **Storage harnesses in one command (`bench storage`):** `e5b8bfb` (`devex-bench-storage`, on `main` `e0866d8` with #436's `Cargo.toml`)
- **In-sandbox loopback TCP rows:** `2274b13` (`devex-bench-net`, on `main` `d8702f6`)
- **First x86-64 `rvisor` column, platform matrix (current):** `f5133cf` (`devex-bench-platform-matrix`, PR #251, on `main` `61f006a` with #217 and #236)
- **Freestanding runtime + `runsc` `unshare -Urm` checkpoint/restore commit:** `35910e6f881c380e8f0193264d979949a39c3be3` (`storage-bench-snapshot-row`, Issue #140)
- **Prior freestanding runtime scoreboard commit:** `8819dc8120e3e7a4db93940c3b43284490d7ce90` (`devex-bench-freestanding-probe`, Issue #200)
- **Prior glibc runtime + `join --live` + `drain --sim` commit:** `1b90afcce5d86dd623c273596eac4ff26148e569` (`devex-bench-scoreboards`)
- **Toolchain & profile:** `rustc 1.100.0` (pinned in `rust-toolchain.toml`), `cargo xtask bench` (`--release` profile); freestanding zero-libc static ELF64 probe (`~9.8 KiB`) compiled on the fly with `gcc 13.3.0` (`-O2 -ffreestanding -static -nostdlib -no-pie -fno-stack-protector -fno-builtin`); prior `1b90afc` runtime runs used glibc 2.39 `-O2 -static`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78.5 GiB RAM, Ubuntu 24.04 under WSL2 (WSL 3.0.5), shared host
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet` for startup/syscall/fault/memory; unprivileged `unshare -Urm` OCI `create`/`start`/`checkpoint`/`restore --background=true --detach` for snapshot/restore)

## End-to-end create scoreboard (`cargo xtask bench create`, M5 demo 2)

- **Command:** `cargo xtask bench create` (defaults: `--creates 100 --warmup 5 --trials 3 --pool-size 4 --platform systrap --runsc-platform systrap`). xtask builds `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-worker` and `rvisor-warden` with `--release`, then runs `rvisor-bench create`; one invocation runs all three trials back to back, every column in each trial. Each control-plane column also makes one unmeasured create first, which waits out the worker's join.
- **Commit:** `6d1d5065a4b78084e6fbb284252a64793cca10d1` (the raw output below was recorded at this commit, which includes main's blocking API accept); `rustc 1.100.0`, `--release`; probe compiled by `gcc 13.3.0` as above.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. Shared host: load average 40 at start and 29 at end of the run (other agents compiling).
- **rvisor platform:** `RVISOR_PLATFORM=systrap` (SeccompTrapPlatform). KVM not run: `/dev/kvm` here is nested.
- **runsc:** `release-20261123.2`, `--platform=systrap`, `--rootless --ignore-cgroups --network=none do -quiet`.

What runs: the freestanding static probe from `runtime`, mode `hello` (`write(1, "hello\n")`, `exit_group(0)`). Columns: the binary natively, under `runsc do`, under `rvisor-warden --run`, and created through the real control plane (scheduler with embedded log, API, one worker, real wardens), once with cold warden spawn and once with a 4-warden pre-started pool. Control-plane creates are sequential `POST /v1/sandboxes` with `wait_ready=true` on a fresh loopback connection each. "Create returned" is that call's latency on the bench's monotonic clock (decision 3: create returns when the sandbox is interactive). The worker runs with `--inherit-warden-stdout` so the bench sees the guest's `hello` line on the worker's stdout. Each control-plane row prints `pool hits h/n`, from per-job `pool_hit` / `pool_miss` stamps taken at worker admission.

Stage breakdown: with `RVISOR_STAGE_TRACE=<file>` set, the API, scheduler and worker append `<stage> <job> <unix_ns>` lines (`rvisor_infra_log::stage_trace`, copied in `rvisor_worker::stage_trace`). Unset, each call site costs one `OnceLock` load. Set, it is one `write(2)` per stage per job. Cross-process alignment: every process stamps `CLOCK_REALTIME` on the same host, and the bench's own stamps (`post`, `create_returned`, `first_output`, `exit_observed`) use the same clock. Each trial prints how far realtime drifted from monotonic over the trial (at most 0.4 us here), so no clock step happened during the run. A column whose stage traces are missing (for example binaries built without trace support) fails as "not measured" rather than printing empty cells.

### Headline (p50 / p99 ms, n=100 per trial; range is the spread across 3 trials)

| | native | runsc (systrap) | rvisor `--run` (systrap) | rvisor via control plane, cold | rvisor via control plane, pool=4 (100/100 hits) |
|---|---|---|---|---|---|
| create returned (interactive) | (no create step) | (no create step) | (no create step) | **16.7 .. 20.3** p50; p99 25.6 .. 37.1 | 14.8 .. 20.1 p50; p99 50.6 .. 91.5 |
| first guest output (from spawn / from POST) | 0.21 .. 0.27 | 38.4 .. 49.7 | 3.1 .. 4.2 | 16.3 .. 19.8 | 13.9 .. 19.1 |

Exit times, which are not comparable across these columns: process exit for native 0.31 .. 0.33, runsc 42.6 .. 55.5 and `--run` 4.3 .. 5.9. For the control plane the time is from POST until the exit is committed to the log: cold 36.2 .. 43.4, pool 33.4 .. 45.5.

The 200 ms target holds with room to spare for cold creates: p99 26–37 ms over 3 trials. A real guest created through the whole control plane prints its first output sooner (p50 16–20 ms from POST) than `runsc do` running the same binary directly (38–50 ms). These are not like-for-like: `runsc do` builds a whole gVisor sandbox from a host rootfs, while rvisor boots a static ELF. The pool served every create (100/100 hits per trial), but its p50 range (14.8–20.1) overlaps the cold range (16.7–20.3), and the columns run in a fixed order (cold, then pool) under varying host load. Nothing is decided about the pool. At n=100, p99 is the second-largest sample, so the pool's p99 values (51–92 ms) reflect one or two outliers.

### Where the cold create's ~17–20 ms goes (p50 of per-create deltas, trials 1..3)

| stage | from | p50 delta ms | where |
|---|---|---|---|
| api_accept | post | 0.23 / 0.18 / 0.16 | API blocking accept, one thread spawn per connection (main removed the 5 ms accept poll, which cost ~4.5 ms in the first recording) |
| create_committed | api_accept | 2.91 / 2.56 / 2.51 | shard log append + durable commit, acked to the API |
| sched_seen | create_committed | ~0 | scheduler long-poll wakes on commit |
| placed | sched_seen | 3.25 / 2.84 / 2.72 | placement decision + placement record commit |
| pushed + worker_recv | placed | ~0.15 | SpawnBatch enqueue and loopback transit |
| boot_sent | worker_recv | 8.66 / 7.30 / 6.74 | worker journal persist, warden spawn, control-socket connect, StartColdBoot |
| warden_ready | boot_sent | 4.02 / 3.67 / 3.43 | warden loads the image and boots the guest |
| ready_committed + create_returned | warden_ready | ~0.4 | readiness into the log, API long-poll wakes |
| exit path | first_output -> exit_committed | ~20 | warden teardown ~6, warden exit wait ~5.6, worker journal + ExitReport ~5.5, exit commit ~2.6 |

The bench's 1 ms `GET /v1/sandboxes/<job>` polling for `exit_observed` runs inside the exit window, between `create_returned` and `exit_committed`, so it competes with the exit path for the API and log. It does not overlap any stage before `create_returned`.

### Decisions and fixes from this work

1. **Fixed (rvisor-worker):** after the warden's `Exited` frame, the worker kept its read end of the control socket open while it waited for the warden process to exit. The warden, meanwhile, waits up to `EXITED_FLUSH_WAIT` (50 ms) for clients to disconnect. Each side waited on the other, and every sandbox exit paid ~60 ms. The worker now drops the socket before it waits for the child, and polls the child at 1 ms instead of 10 ms. Interim, uncommitted runs measured `warden_exited -> exit_recorded` p50 at 60.7 ms before the fix, 10.2 ms after, and 5.6 ms with the 1 ms poll. The committed run above shows 5.5–5.6 ms. Only the committed run is a measurement; the before numbers are illustration, and the fix is correct by construction.
2. **Follow-up, kernel:** the remaining ~5.6 ms between `warden_exited` and `exit_recorded` matches the warden's 5 ms `EXITED_FLUSH_POLL`. The warden only notices the client disconnect on its next poll.
3. **Largest remaining create stage:** `worker_recv -> boot_sent` (6.7–8.7 ms cold), which covers the worker journal persist plus warden spawn. The pool shortens the spawn part; measuring the split between the two is the next step.

### Not measured here

- `--platform kvm` for rvisor or runsc: this WSL2 host's `/dev/kvm` is nested, so its timings are not realistic.
- Concurrent creates, multiple workers or shards (this measures sequential single-create latency), and keep-alive API clients.
- Clone/restore-based creates: measured in the next section.
- Exec through the warden control endpoint (F9) does not exist yet. "First guest output" is the guest's own console write, observed on the worker's stdout.
- Interleaved cold/pool columns. Proc-column exit times are polled at 50 us, so do not read the native column below 0.1 ms.

### Verbatim raw output (commit `6d1d506`, `cargo xtask bench create`)

```text
=== rvisor end-to-end create scoreboard (M5 demo 2) ===
host: linux/x86_64 (32 CPUs) | guest: static freestanding probe `hello` (write + exit_group) | creates=100 warmup=5 (+1 join create per plane) trials=3 | rvisor RVISOR_PLATFORM=systrap | runsc runsc version release-20261123.2 --platform=systrap | pool_size=4

--- trial 1 (realtime-vs-monotonic drift over trial: +0.3 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.21 / 0.37 | 0.31 / 0.44 (process exit) |
| runsc | (no create step) | 41.59 / 79.67 | 47.01 / 103.89 (process exit) |
| rvisor --run | (no create step) | 4.16 / 5.23 | 5.93 / 7.45 (process exit) |
| rvisor plane cold | 20.29 / 32.82 | 19.79 / 32.10 | 43.42 / 57.69 (exit committed) |
| rvisor plane pool=4 | 14.75 / 91.54 | 13.90 / 90.94 | 33.39 / 190.65 (exit committed) |

rvisor plane cold: create p99 32.82 ms vs 200 ms target -> within (n=100, pool hits 0/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.23 / 0.62 | 0.23 / 0.62 |
| create_committed | api_accept | 2.91 / 8.36 | 3.15 / 8.59 |
| sched_seen | create_committed | 0.00 / 0.27 | 3.11 / 8.55 |
| placed | sched_seen | 3.25 / 7.51 | 6.62 / 13.05 |
| pushed | placed | 0.06 / 0.45 | 6.69 / 13.13 |
| worker_recv | pushed | 0.12 / 2.32 | 6.80 / 13.28 |
| boot_sent | worker_recv | 8.66 / 16.16 | 15.86 / 28.35 |
| warden_ready | boot_sent | 4.02 / 5.29 | 19.89 / 32.17 |
| ready_committed | warden_ready | 0.17 / 0.38 | 20.04 / 32.47 |
| create_returned | ready_committed | 0.30 / 0.97 | 20.29 / 32.82 |
| first_output | boot_sent | 3.97 / 5.34 | 19.79 / 32.10 |
| warden_exited | first_output | 7.42 / 12.72 | 27.12 / 41.50 |
| exit_recorded | warden_exited | 5.60 / 6.71 | 32.94 / 47.12 |
| exit_sent | exit_recorded | 6.66 / 13.49 | 40.25 / 55.11 |
| exit_committed | exit_sent | 2.92 / 7.36 | 43.42 / 57.69 |
| exit_observed | exit_committed | 0.27 / 0.58 | 43.65 / 58.18 |

rvisor plane pool=4: create p99 91.54 ms vs 200 ms target -> within (n=100, pool hits 100/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.17 / 0.24 | 0.17 / 0.24 |
| create_committed | api_accept | 2.43 / 25.45 | 2.57 / 25.67 |
| sched_seen | create_committed | -0.01 / 0.05 | 2.56 / 25.62 |
| placed | sched_seen | 2.69 / 29.90 | 5.39 / 52.10 |
| pushed | placed | 0.05 / 1.53 | 5.58 / 52.18 |
| worker_recv | pushed | 0.10 / 2.84 | 5.88 / 52.28 |
| boot_sent | worker_recv | 5.44 / 39.28 | 11.30 / 87.93 |
| warden_ready | boot_sent | 2.72 / 3.46 | 13.98 / 91.02 |
| ready_committed | warden_ready | 0.13 / 1.47 | 14.52 / 91.19 |
| create_returned | ready_committed | 0.23 / 0.31 | 14.75 / 91.54 |
| first_output | boot_sent | 2.64 / 3.26 | 13.90 / 90.94 |
| warden_exited | first_output | 5.69 / 43.43 | 20.02 / 133.55 |
| exit_recorded | warden_exited | 5.57 / 7.94 | 25.88 / 140.22 |
| exit_sent | exit_recorded | 5.50 / 51.01 | 31.17 / 166.38 |
| exit_committed | exit_sent | 2.48 / 26.44 | 33.39 / 190.65 |
| exit_observed | exit_committed | 0.20 / 0.50 | 33.61 / 190.91 |

--- trial 2 (realtime-vs-monotonic drift over trial: -0.4 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.22 / 0.34 | 0.32 / 0.46 (process exit) |
| runsc | (no create step) | 38.36 / 55.69 | 42.64 / 143.59 (process exit) |
| rvisor --run | (no create step) | 3.23 / 3.87 | 4.46 / 5.56 (process exit) |
| rvisor plane cold | 17.85 / 25.59 | 17.01 / 25.04 | 37.75 / 47.10 (exit committed) |
| rvisor plane pool=4 | 20.05 / 55.63 | 19.10 / 50.68 | 45.49 / 117.19 (exit committed) |

rvisor plane cold: create p99 25.59 ms vs 200 ms target -> within (n=100, pool hits 0/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.18 / 0.29 | 0.18 / 0.29 |
| create_committed | api_accept | 2.56 / 4.47 | 2.74 / 4.66 |
| sched_seen | create_committed | -0.02 / 0.05 | 2.70 / 4.70 |
| placed | sched_seen | 2.84 / 6.15 | 5.65 / 8.92 |
| pushed | placed | 0.05 / 1.50 | 5.80 / 8.97 |
| worker_recv | pushed | 0.10 / 3.09 | 6.08 / 10.99 |
| boot_sent | worker_recv | 7.30 / 12.26 | 13.61 / 20.81 |
| warden_ready | boot_sent | 3.67 / 4.33 | 17.04 / 25.13 |
| ready_committed | warden_ready | 0.15 / 1.51 | 17.61 / 25.31 |
| create_returned | ready_committed | 0.24 / 0.39 | 17.85 / 25.59 |
| first_output | boot_sent | 3.57 / 4.23 | 17.01 / 25.04 |
| warden_exited | first_output | 6.03 / 9.72 | 23.28 / 31.05 |
| exit_recorded | warden_exited | 5.59 / 7.74 | 29.35 / 37.64 |
| exit_sent | exit_recorded | 5.63 / 10.39 | 35.23 / 44.07 |
| exit_committed | exit_sent | 2.46 / 4.69 | 37.75 / 47.10 |
| exit_observed | exit_committed | 0.21 / 0.39 | 37.92 / 47.36 |

rvisor plane pool=4: create p99 55.63 ms vs 200 ms target -> within (n=100, pool hits 100/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.21 / 3.11 | 0.21 / 3.11 |
| create_committed | api_accept | 3.45 / 17.31 | 3.61 / 17.58 |
| sched_seen | create_committed | -0.02 / 0.11 | 3.70 / 16.12 |
| placed | sched_seen | 3.37 / 13.08 | 7.40 / 25.81 |
| pushed | placed | 0.06 / 5.66 | 7.87 / 29.72 |
| worker_recv | pushed | 0.12 / 11.70 | 8.99 / 34.68 |
| boot_sent | worker_recv | 6.91 / 22.22 | 16.46 / 45.41 |
| warden_ready | boot_sent | 3.13 / 11.69 | 19.09 / 54.93 |
| ready_committed | warden_ready | 0.18 / 12.64 | 19.65 / 55.38 |
| create_returned | ready_committed | 0.28 / 2.00 | 20.05 / 55.63 |
| first_output | boot_sent | 3.03 / 8.14 | 19.10 / 50.68 |
| warden_exited | first_output | 7.78 / 32.53 | 26.93 / 78.17 |
| exit_recorded | warden_exited | 6.01 / 16.55 | 34.04 / 84.21 |
| exit_sent | exit_recorded | 7.75 / 27.32 | 41.38 / 102.82 |
| exit_committed | exit_sent | 3.04 / 12.57 | 45.49 / 117.19 |
| exit_observed | exit_committed | 0.25 / 1.80 | 45.75 / 117.57 |

--- trial 3 (realtime-vs-monotonic drift over trial: -0.4 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.27 / 4.61 | 0.33 / 5.46 (process exit) |
| runsc | (no create step) | 49.65 / 95.16 | 55.54 / 127.18 (process exit) |
| rvisor --run | (no create step) | 3.08 / 3.40 | 4.26 / 4.69 (process exit) |
| rvisor plane cold | 16.66 / 37.05 | 16.26 / 36.62 | 36.20 / 83.46 (exit committed) |
| rvisor plane pool=4 | 18.55 / 50.62 | 17.68 / 51.63 | 40.30 / 114.59 (exit committed) |

rvisor plane cold: create p99 37.05 ms vs 200 ms target -> within (n=100, pool hits 0/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.16 / 0.28 | 0.16 / 0.28 |
| create_committed | api_accept | 2.51 / 23.41 | 2.67 / 23.59 |
| sched_seen | create_committed | -0.01 / 0.05 | 2.66 / 23.55 |
| placed | sched_seen | 2.72 / 5.68 | 5.55 / 25.95 |
| pushed | placed | 0.04 / 0.19 | 5.61 / 25.99 |
| worker_recv | pushed | 0.09 / 0.13 | 5.70 / 26.07 |
| boot_sent | worker_recv | 6.74 / 12.15 | 12.88 / 33.12 |
| warden_ready | boot_sent | 3.43 / 3.85 | 16.33 / 36.71 |
| ready_committed | warden_ready | 0.11 / 0.19 | 16.44 / 36.82 |
| create_returned | ready_committed | 0.22 / 0.36 | 16.66 / 37.05 |
| first_output | boot_sent | 3.36 / 3.78 | 16.26 / 36.62 |
| warden_exited | first_output | 5.84 / 9.14 | 22.15 / 44.82 |
| exit_recorded | warden_exited | 5.52 / 6.59 | 27.70 / 50.33 |
| exit_sent | exit_recorded | 5.18 / 10.57 | 33.25 / 80.74 |
| exit_committed | exit_sent | 2.58 / 5.66 | 36.20 / 83.46 |
| exit_observed | exit_committed | 0.20 / 0.38 | 36.36 / 83.64 |

rvisor plane pool=4: create p99 50.62 ms vs 200 ms target -> within (n=100, pool hits 100/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.17 / 0.76 | 0.17 / 0.76 |
| create_committed | api_accept | 3.33 / 8.74 | 3.50 / 8.93 |
| sched_seen | create_committed | -0.02 / 0.28 | 3.47 / 9.06 |
| placed | sched_seen | 3.23 / 9.96 | 6.91 / 19.03 |
| pushed | placed | 0.05 / 2.93 | 7.06 / 19.07 |
| worker_recv | pushed | 0.09 / 7.48 | 7.73 / 21.70 |
| boot_sent | worker_recv | 6.61 / 21.04 | 14.41 / 45.47 |
| warden_ready | boot_sent | 2.71 / 5.92 | 17.82 / 50.13 |
| ready_committed | warden_ready | 0.12 / 4.27 | 18.29 / 50.32 |
| create_returned | ready_committed | 0.23 / 0.86 | 18.55 / 50.63 |
| first_output | boot_sent | 2.60 / 9.82 | 17.68 / 51.63 |
| warden_exited | first_output | 6.92 / 16.39 | 24.50 / 59.78 |
| exit_recorded | warden_exited | 5.64 / 10.48 | 30.90 / 65.98 |
| exit_sent | exit_recorded | 6.03 / 22.06 | 37.23 / 92.54 |
| exit_committed | exit_sent | 2.68 / 13.78 | 40.30 / 114.59 |
| exit_observed | exit_committed | 0.21 / 3.52 | 40.48 / 114.83 |

--- spread of p50 across trials (min .. max ms) ---
native: first output 0.21 .. 0.27 | exit 0.31 .. 0.33
runsc: first output 38.36 .. 49.65 | exit 42.64 .. 55.54
rvisor --run: first output 3.08 .. 4.16 | exit 4.26 .. 5.93
rvisor plane cold: create returned 16.66 .. 20.29 | exit 36.20 .. 43.42
rvisor plane pool=4: create returned 14.75 .. 20.05 | exit 33.39 .. 45.49
```

## Clone, stop and resume through the control plane, beside `runsc checkpoint` / `restore` (`cargo xtask bench create`, snapshot rows)

> **Not re-measured; nothing below is settled.** These numbers come from `9434442`, before the review fixes to the bench. At that commit the clone and resume rows also accepted a sandbox that came back `exited`, so a restore that failed at once counted as a fast clone, and runsc ran n=20 against rvisor's n=100, so the two p99 columns are not comparable. The bench now requires `running`, requires every terminate in these rows to answer `status=delivered`, and runs the same n on both sides. It was not re-run at the PR's final code commit `37c11db`: every reading of the shared host's 1-minute load average over the hour this was attempted was between 68 and 198, and a 40-minute wait for it to drop below 50 timed out. One attempt at `d928130`, with load average 84 at start and 158 at the end, measured nothing. In trial 1 the clone rows failed on a bench bug (fixed in `3ad7d2a`). In trials 2 and 3 the worker missed its lease under the load and fenced itself. Native first output in that run was 0.21 .. 2.83 ms, against 0.17 .. 0.19 ms below. Re-run `cargo xtask bench create` on a quieter host before quoting any of these numbers.

- **Command:** `cargo xtask bench create` (same defaults as above, plus `--restores 20`). The snapshot rows run inside each of the three trials, after the cold and pooled rows; `--skip-snapshot` leaves them out.
- **Commit:** `9434442bd6ead6862b7fbb712115a5b2de73cd54` (`control-api-clone`: `main` `d8702f6` + PR #276 `01896fc` + PR #275 `cfd10a4` + this work); `rustc 1.100.0`, `--release`; probe compiled by `gcc 13.3.0`.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. Shared host: load average 22 at start and 13 at the end of the run (61 s wall for all three trials).
- **rvisor platform:** `RVISOR_PLATFORM=systrap`. **runsc:** `release-20261123.2`, `--platform=systrap`, `create`/`start`/`checkpoint`/`restore --background=true --detach` inside `unshare -Urm` (the driver storage added for the `runtime` scoreboard, now shared through `runsc_checkpoint_restore_samples`).

Guest, both sides: the freestanding probe in mode `snapshot 1024 1200`: it touches 1024 pages (4 MiB), prints `ready`, then sleeps in 1200 naps of 50 ms. The fourth argument is new; it defaults to 200 as before, and both sides pass 1200 here so the rvisor template outlives a trial.

What the rows measure, all sequential, fresh loopback connection per call, the bench's monotonic clock:

- **clone:** one cold-booted template, one `POST /v1/sandboxes/<id>/snapshot` (`mode=fork`, it keeps running); then 100 `POST /v1/sandboxes` with `mode=clone`, the manifest, `wait_ready=true`, each terminated once ready. A new job id each time; the warden restores into it with `StartFromManifest` (clone).
- **stop:** `POST /v1/sandboxes/<id>/snapshot` with `mode=stop` on one job. It returns once the worker answered `Committed`, which it does after the sandbox exited, and once the API committed the job's `Moved` exit (the job is then stopped).
- **resume:** right after each stop, `POST /v1/sandboxes` with `mode=resume`, the same job id and the stop's manifest, `wait_ready=true`. 100 stop+resume cycles of one job, each resume restoring the previous resume's snapshot.
- **runsc checkpoint / restore:** 20 cycles per trial, each a fresh container: `checkpoint --image-path` (stops the container) and `restore --detach` into a second container, timed around the `runsc` command alone.

Rows are not equal work. `runsc restore` timing covers the `runsc` command only (sentry start plus reading the checkpoint image); the rvisor rows cover the whole control plane (API, log commit, placement, push, warden spawn and restore, readiness commit). The rvisor manifest is in the worker's local blob directory; nothing moves between machines.

### Headline (p50 range across 3 trials; p99 range in brackets)

| | rvisor via control plane | runsc |
|---|---|---|
| sandbox from a snapshot, running | clone **10.5 .. 13.7** [14.2 .. 22.6]; resume **11.1 .. 12.0** [13.9 .. 17.4] | `restore --detach` **31.9 .. 36.6** [34.2 .. 82.6] |
| snapshot and stop | stop snapshot **38.7 .. 39.6** [44.9 .. 49.6] | `checkpoint` **12.0 .. 14.0** [15.2 .. 161.7] |
| for reference: cold create, same run | 9.7 .. 10.3 [11.1 .. 14.2] | `runsc do` first output 32.1 .. 34.3 |

Decided: a clone or resume through the whole control plane returns a running sandbox in about a third of the time `runsc restore` takes for the same guest on this host; the ranges do not overlap. Not decided: whether clone beats cold boot. Clone p50 (10.5–13.7) overlaps cold create (9.7–10.3) for this 4 MiB guest. Per stage (p50, trials 1..3), a clone spends a little more than a cold create in the two warden stages, `worker_recv -> boot_sent` 3.9–4.2 ms against 3.4–3.6 and `boot_sent -> warden_ready` (restore against boot) 3.0–3.4 ms against 2.7–3.0; the other stages match. This guest boots too fast for a restore to pay off.

Follow-up: an rvisor stop takes about three times as long as `runsc checkpoint` (38.7–39.6 ms against 12.0–14.0). It includes the snapshot, the kill, the worker's exit wait and the exit commit; the bench does not trace its stages yet, so where the time goes is not measured here.

### Not measured here

- Clones placed on a worker other than the one holding the manifest: the manifest is local to its worker until the registry/pager path serves it.
- Clones from the pre-started warden pool (the snapshot rows run with `--warden-pool-size 0`), concurrent clones, larger guests, `Delta` snapshots.
- Guest output after a restore: the restored guest is parked, so the rows stop at "ready". Restored sandboxes lose their signal handlers (kernel, issue #257), so the bench terminates them with `grace_ms=0`.
- `--platform kvm` for either side (nested `/dev/kvm`).

### Verbatim raw output (commit `9434442`, `cargo xtask bench create`)

```text
=== rvisor end-to-end create scoreboard (M5 demo 2) ===
host: linux/x86_64 (32 CPUs) | guest: static freestanding probe `hello` (write + exit_group) | creates=100 warmup=5 trials=3 | rvisor RVISOR_PLATFORM=systrap | runsc runsc version release-20261123.2 --platform=systrap | pool_size=4

--- trial 1 (realtime-vs-monotonic drift over trial: +0.1 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.18 / 0.28 | 0.26 / 0.38 (process exit) |
| runsc | (no create step) | 32.62 / 36.74 | 35.66 / 40.30 (process exit) |
| rvisor --run | (no create step) | 2.43 / 2.85 | 3.37 / 3.93 (process exit) |
| rvisor plane cold | 9.99 / 14.18 | 9.58 / 13.86 | 22.29 / 33.49 (exit committed) |
| rvisor plane pool=4 | 7.86 / 9.28 | 7.45 / 8.80 | 19.84 / 22.67 (exit committed) |

rvisor plane cold: create p99 14.18 ms vs 200 ms target -> within (n=100, pool hits 0/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.14 / 0.20 | 0.14 / 0.20 |
| create_committed | api_accept | 1.48 / 5.45 | 1.60 / 5.58 |
| sched_seen | create_committed | -0.02 / 0.02 | 1.57 / 5.55 |
| placed | sched_seen | 1.71 / 2.04 | 3.21 / 7.17 |
| pushed | placed | 0.03 / 0.06 | 3.23 / 7.20 |
| worker_recv | pushed | 0.07 / 0.97 | 3.31 / 7.42 |
| boot_sent | worker_recv | 3.48 / 3.92 | 6.85 / 11.19 |
| warden_ready | boot_sent | 2.80 / 3.40 | 9.67 / 13.90 |
| ready_committed | warden_ready | 0.11 / 0.18 | 9.79 / 13.99 |
| create_returned | ready_committed | 0.18 / 0.35 | 9.99 / 14.18 |
| first_output | boot_sent | 2.70 / 3.40 | 9.58 / 13.86 |
| warden_exited | first_output | 2.71 / 3.50 | 12.22 / 16.65 |
| exit_recorded | warden_exited | 6.53 / 6.59 | 18.76 / 23.17 |
| exit_sent | exit_recorded | 2.36 / 3.24 | 21.13 / 29.22 |
| exit_committed | exit_sent | 1.13 / 1.56 | 22.29 / 33.49 |
| exit_observed | exit_committed | 0.17 / 0.54 | 22.50 / 33.79 |

rvisor plane pool=4: create p99 9.28 ms vs 200 ms target -> within (n=100, pool hits 100/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.14 / 0.21 | 0.14 / 0.21 |
| create_committed | api_accept | 1.54 / 2.09 | 1.67 / 2.24 |
| sched_seen | create_committed | -0.02 / 0.01 | 1.65 / 2.22 |
| placed | sched_seen | 1.64 / 2.05 | 3.25 / 4.16 |
| pushed | placed | 0.03 / 0.06 | 3.28 / 4.18 |
| worker_recv | pushed | 0.07 / 0.09 | 3.35 / 4.26 |
| boot_sent | worker_recv | 2.25 / 2.51 | 5.57 / 6.72 |
| warden_ready | boot_sent | 2.00 / 2.29 | 7.55 / 8.80 |
| ready_committed | warden_ready | 0.10 / 0.17 | 7.64 / 8.89 |
| create_returned | ready_committed | 0.17 / 0.38 | 7.86 / 9.28 |
| first_output | boot_sent | 1.90 / 2.21 | 7.45 / 8.80 |
| warden_exited | first_output | 2.57 / 3.63 | 10.05 / 11.94 |
| exit_recorded | warden_exited | 6.55 / 6.64 | 16.59 / 18.49 |
| exit_sent | exit_recorded | 2.24 / 3.45 | 18.78 / 21.60 |
| exit_committed | exit_sent | 1.08 / 1.73 | 19.84 / 22.67 |
| exit_observed | exit_committed | 0.17 / 0.42 | 20.13 / 22.84 |

snapshot rows: guest `probe snapshot 1024 1200` (4096 KiB touched, then parked); rvisor: one fork snapshot of a template, 100 clones (each terminated once ready), then 100 stop+resume cycles of one job, cold wardens; runsc: 20 checkpoint+restore cycles, rootless under unshare -Urm
| row | p50 / p99 ms | n |
|---|---|---|
| rvisor plane: clone from manifest (create returned, ready) | 10.51 / 14.22 | 100 |
| rvisor plane: stop snapshot (returned, sandbox exited) | 38.75 / 44.92 | 100 |
| rvisor plane: resume from manifest (create returned, ready) | 11.10 / 13.87 | 100 |
| runsc checkpoint (container stopped) | 13.51 / 15.20 | 20 |
| runsc restore --detach (running) | 36.03 / 42.40 | 20 |

clone stages
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.17 / 0.28 | 0.17 / 0.28 |
| create_committed | api_accept | 1.22 / 1.72 | 1.39 / 1.90 |
| sched_seen | create_committed | -0.02 / 0.01 | 1.38 / 1.89 |
| placed | sched_seen | 1.66 / 1.90 | 3.03 / 3.60 |
| pushed | placed | 0.03 / 0.16 | 3.07 / 3.62 |
| worker_recv | pushed | 0.07 / 0.13 | 3.16 / 3.69 |
| boot_sent | worker_recv | 3.91 / 4.89 | 7.07 / 8.17 |
| warden_ready | boot_sent | 3.01 / 3.72 | 10.11 / 11.53 |
| ready_committed | warden_ready | 0.11 / 2.50 | 10.30 / 13.89 |
| create_returned | ready_committed | 0.19 / 1.37 | 10.51 / 14.22 |

--- trial 2 (realtime-vs-monotonic drift over trial: -0.5 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.19 / 0.38 | 0.28 / 0.48 (process exit) |
| runsc | (no create step) | 34.25 / 39.11 | 37.22 / 42.51 (process exit) |
| rvisor --run | (no create step) | 2.39 / 2.95 | 3.31 / 3.90 (process exit) |
| rvisor plane cold | 9.72 / 11.14 | 9.35 / 10.72 | 21.66 / 25.39 (exit committed) |
| rvisor plane pool=4 | 8.39 / 16.31 | 7.97 / 15.85 | 20.88 / 58.62 (exit committed) |

rvisor plane cold: create p99 11.14 ms vs 200 ms target -> within (n=100, pool hits 0/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.14 / 0.21 | 0.14 / 0.21 |
| create_committed | api_accept | 1.52 / 1.99 | 1.69 / 2.13 |
| sched_seen | create_committed | -0.02 / 0.01 | 1.66 / 2.11 |
| placed | sched_seen | 1.62 / 2.02 | 3.21 / 3.79 |
| pushed | placed | 0.03 / 0.06 | 3.24 / 3.82 |
| worker_recv | pushed | 0.07 / 0.12 | 3.32 / 3.88 |
| boot_sent | worker_recv | 3.37 / 4.17 | 6.71 / 7.57 |
| warden_ready | boot_sent | 2.74 / 3.31 | 9.42 / 10.84 |
| ready_committed | warden_ready | 0.11 / 0.19 | 9.54 / 10.96 |
| create_returned | ready_committed | 0.18 / 0.33 | 9.72 / 11.14 |
| first_output | boot_sent | 2.63 / 3.19 | 9.35 / 10.72 |
| warden_exited | first_output | 2.62 / 3.03 | 11.92 / 13.94 |
| exit_recorded | warden_exited | 6.54 / 6.61 | 18.41 / 20.53 |
| exit_sent | exit_recorded | 2.21 / 3.59 | 20.63 / 24.21 |
| exit_committed | exit_sent | 1.07 / 1.54 | 21.66 / 25.39 |
| exit_observed | exit_committed | 0.18 / 0.52 | 21.90 / 25.53 |

rvisor plane pool=4: create p99 16.31 ms vs 200 ms target -> within (n=100, pool hits 100/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.14 / 0.21 | 0.14 / 0.21 |
| create_committed | api_accept | 1.44 / 5.99 | 1.65 / 6.14 |
| sched_seen | create_committed | -0.02 / 0.03 | 1.63 / 6.09 |
| placed | sched_seen | 1.65 / 5.33 | 3.36 / 9.43 |
| pushed | placed | 0.03 / 0.06 | 3.40 / 9.47 |
| worker_recv | pushed | 0.07 / 0.11 | 3.47 / 9.54 |
| boot_sent | worker_recv | 2.31 / 6.29 | 5.90 / 13.68 |
| warden_ready | boot_sent | 2.02 / 2.52 | 8.06 / 15.98 |
| ready_committed | warden_ready | 0.11 / 0.18 | 8.16 / 16.08 |
| create_returned | ready_committed | 0.18 / 0.32 | 8.39 / 16.31 |
| first_output | boot_sent | 1.93 / 2.44 | 7.97 / 15.85 |
| warden_exited | first_output | 2.68 / 5.99 | 10.84 / 21.03 |
| exit_recorded | warden_exited | 6.55 / 6.62 | 17.38 / 27.68 |
| exit_sent | exit_recorded | 2.27 / 7.22 | 19.73 / 51.74 |
| exit_committed | exit_sent | 1.08 / 4.61 | 20.88 / 58.62 |
| exit_observed | exit_committed | 0.18 / 0.60 | 21.15 / 58.91 |

snapshot rows: guest `probe snapshot 1024 1200` (4096 KiB touched, then parked); rvisor: one fork snapshot of a template, 100 clones (each terminated once ready), then 100 stop+resume cycles of one job, cold wardens; runsc: 20 checkpoint+restore cycles, rootless under unshare -Urm
| row | p50 / p99 ms | n |
|---|---|---|
| rvisor plane: clone from manifest (create returned, ready) | 13.67 / 22.55 | 100 |
| rvisor plane: stop snapshot (returned, sandbox exited) | 39.58 / 49.57 | 100 |
| rvisor plane: resume from manifest (create returned, ready) | 11.90 / 15.51 | 100 |
| runsc checkpoint (container stopped) | 12.03 / 161.65 | 20 |
| runsc restore --detach (running) | 31.94 / 34.19 | 20 |

clone stages
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.19 / 0.28 | 0.19 / 0.28 |
| create_committed | api_accept | 1.34 / 3.16 | 1.53 / 3.41 |
| sched_seen | create_committed | -0.01 / 0.04 | 1.51 / 3.36 |
| placed | sched_seen | 1.80 / 5.31 | 3.36 / 7.13 |
| pushed | placed | 0.04 / 0.14 | 3.39 / 7.17 |
| worker_recv | pushed | 0.09 / 0.17 | 3.50 / 7.28 |
| boot_sent | worker_recv | 4.24 / 7.11 | 7.98 / 11.79 |
| warden_ready | boot_sent | 3.36 / 3.95 | 11.60 / 15.35 |
| ready_committed | warden_ready | 1.29 / 6.51 | 13.24 / 20.80 |
| create_returned | ready_committed | 0.22 / 1.84 | 13.67 / 22.55 |

--- trial 3 (realtime-vs-monotonic drift over trial: -0.5 us) ---
| column | create returned (ready) p50 / p99 ms | first guest output p50 / p99 ms | exit p50 / p99 ms |
|---|---|---|---|
| native | (no create step) | 0.17 / 0.35 | 0.26 / 0.38 (process exit) |
| runsc | (no create step) | 32.14 / 34.40 | 35.05 / 38.10 (process exit) |
| rvisor --run | (no create step) | 2.39 / 3.10 | 3.34 / 4.05 (process exit) |
| rvisor plane cold | 10.33 / 12.48 | 9.93 / 12.10 | 22.61 / 29.29 (exit committed) |
| rvisor plane pool=4 | 8.27 / 9.76 | 7.83 / 9.28 | 20.59 / 22.78 (exit committed) |

rvisor plane cold: create p99 12.48 ms vs 200 ms target -> within (n=100, pool hits 0/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.14 / 0.21 | 0.14 / 0.21 |
| create_committed | api_accept | 1.51 / 2.19 | 1.63 / 2.33 |
| sched_seen | create_committed | -0.02 / 0.05 | 1.61 / 2.34 |
| placed | sched_seen | 1.74 / 2.42 | 3.37 / 4.45 |
| pushed | placed | 0.03 / 0.07 | 3.40 / 4.49 |
| worker_recv | pushed | 0.07 / 0.12 | 3.46 / 4.58 |
| boot_sent | worker_recv | 3.56 / 4.94 | 7.06 / 9.08 |
| warden_ready | boot_sent | 2.96 / 3.63 | 10.02 / 12.19 |
| ready_committed | warden_ready | 0.12 / 0.19 | 10.15 / 12.30 |
| create_returned | ready_committed | 0.19 / 0.36 | 10.33 / 12.48 |
| first_output | boot_sent | 2.88 / 3.44 | 9.93 / 12.10 |
| warden_exited | first_output | 2.76 / 3.52 | 12.68 / 16.16 |
| exit_recorded | warden_exited | 6.56 / 6.67 | 19.22 / 22.76 |
| exit_sent | exit_recorded | 2.34 / 3.28 | 21.53 / 28.15 |
| exit_committed | exit_sent | 1.14 / 1.48 | 22.61 / 29.29 |
| exit_observed | exit_committed | 0.19 / 0.52 | 22.94 / 29.49 |

rvisor plane pool=4: create p99 9.76 ms vs 200 ms target -> within (n=100, pool hits 100/100)
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.14 / 0.20 | 0.14 / 0.20 |
| create_committed | api_accept | 1.65 / 2.18 | 1.78 / 2.36 |
| sched_seen | create_committed | -0.02 / 0.03 | 1.77 / 2.38 |
| placed | sched_seen | 1.72 / 2.07 | 3.46 / 4.22 |
| pushed | placed | 0.03 / 0.06 | 3.50 / 4.25 |
| worker_recv | pushed | 0.07 / 0.13 | 3.57 / 4.36 |
| boot_sent | worker_recv | 2.33 / 2.96 | 5.89 / 6.91 |
| warden_ready | boot_sent | 2.08 / 2.55 | 7.91 / 9.45 |
| ready_committed | warden_ready | 0.10 / 0.16 | 8.01 / 9.55 |
| create_returned | ready_committed | 0.18 / 0.36 | 8.28 / 9.76 |
| first_output | boot_sent | 2.01 / 2.37 | 7.83 / 9.28 |
| warden_exited | first_output | 2.69 / 3.15 | 10.58 / 12.27 |
| exit_recorded | warden_exited | 6.54 / 6.63 | 17.09 / 18.83 |
| exit_sent | exit_recorded | 2.30 / 2.94 | 19.46 / 21.59 |
| exit_committed | exit_sent | 1.13 / 1.61 | 20.59 / 22.78 |
| exit_observed | exit_committed | 0.18 / 0.43 | 20.81 / 23.18 |

snapshot rows: guest `probe snapshot 1024 1200` (4096 KiB touched, then parked); rvisor: one fork snapshot of a template, 100 clones (each terminated once ready), then 100 stop+resume cycles of one job, cold wardens; runsc: 20 checkpoint+restore cycles, rootless under unshare -Urm
| row | p50 / p99 ms | n |
|---|---|---|
| rvisor plane: clone from manifest (create returned, ready) | 10.98 / 14.97 | 100 |
| rvisor plane: stop snapshot (returned, sandbox exited) | 38.70 / 45.88 | 100 |
| rvisor plane: resume from manifest (create returned, ready) | 12.02 / 17.44 | 100 |
| runsc checkpoint (container stopped) | 14.02 / 16.27 | 20 |
| runsc restore --detach (running) | 36.57 / 82.63 | 20 |

clone stages
| stage | from | delta p50 / p99 ms | since post p50 / p99 ms |
|---|---|---|---|
| api_accept | post | 0.17 / 0.29 | 0.17 / 0.29 |
| create_committed | api_accept | 1.33 / 2.81 | 1.51 / 2.97 |
| sched_seen | create_committed | -0.02 / 0.04 | 1.50 / 2.96 |
| placed | sched_seen | 1.84 / 2.15 | 3.33 / 4.83 |
| pushed | placed | 0.03 / 0.07 | 3.37 / 4.87 |
| worker_recv | pushed | 0.07 / 0.39 | 3.45 / 5.39 |
| boot_sent | worker_recv | 4.12 / 4.94 | 7.61 / 9.15 |
| warden_ready | boot_sent | 3.01 / 3.50 | 10.66 / 12.60 |
| ready_committed | warden_ready | 0.10 / 2.93 | 10.79 / 14.46 |
| create_returned | ready_committed | 0.18 / 1.42 | 10.98 / 14.97 |

--- spread of p50 across trials (min .. max ms) ---
native: first output 0.17 .. 0.19 | exit 0.26 .. 0.28
runsc: first output 32.14 .. 34.25 | exit 35.05 .. 37.22
rvisor --run: first output 2.39 .. 2.43 | exit 3.31 .. 3.37
rvisor plane cold: create returned 9.72 .. 10.33 | exit 21.66 .. 22.61
rvisor plane pool=4: create returned 7.86 .. 8.39 | exit 19.84 .. 20.88
rvisor plane: clone from manifest (create returned, ready): 10.51 .. 13.67
rvisor plane: stop snapshot (returned, sandbox exited): 38.70 .. 39.58
rvisor plane: resume from manifest (create returned, ready): 11.10 .. 12.02
runsc checkpoint (container stopped): 12.03 .. 14.02
runsc restore --detach (running): 31.94 .. 36.57
```

## Real-workload rows (`cargo xtask bench workloads`, issue 353)

`rvisor-bench workloads` runs the same command on the same root in three columns. Each run is one
fresh sandbox; each cell is 10 measured runs after one unmeasured warm-up (cold sandbox, warm page
cache):

- native: `unshare -Ur --root=<root> <argv>`
- runsc: an OCI bundle with `root.path` = `<root>` (writable, pid/ipc/uts/mount namespaces, `/proc`
  mounted), `runsc --rootless --ignore-cgroups --network=none --overlay2=root:memory run --bundle`
- rvisor: `rvisor-warden --rootfs <root> --run <argv0> -- <argv1..>` (with `--tty` first for the pty
  row)

Every column gets `TERM=xterm-256color HOME=/root PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`
and nothing else.

**Roots.** Every column gets its own copy of each root, made once per invocation, so one runtime's
writes never reach another's runs. The roots hold the same bytes but are not equally backed:

- native writes into its copy on the host file system (ext4 here); `bash` leaves
  `/root/.bash_history` there.
- runsc writes to its memory overlay.
- rvisor writes to the in-memory root that `--rootfs` fills.

The two roots:

- Ubuntu root: `target/fixtures/<arch>-linux-gnu/ubuntu-rootfs` (`cargo xtask fixtures --ubuntu`,
  `ubuntu-base` 24.04.5) copied with `cp -a`, plus the static busybox as `/usr/bin/busybox`.
- busybox root: `/bin/busybox` (`cargo xtask fixtures`, Alpine `busybox-static` 1.37.0) with
  symlinks `sh`, `true`, `mkdir`, `tar`, `rm`, `echo`, and empty `/tmp`, `/proc`, `/dev`.

**`--rootfs` copies the host directory into the sandbox's memory at every start.** Until the image
root replaces it, that copy is part of rvisor's start-up cost on the Ubuntu root. The kernel swath
measured the split directly: warden init 146.7–230.4 ms with the Ubuntu root copied, against
6.3–10.3 ms with an empty root. That figure is in kernel PR #500, `crates/rvisor-warden/BENCHMARKS.md`,
measured on an unmerged tree (#430 and #422 merged onto `main` locally). `busybox sh -c true` here
runs on both roots, and the gap between those two rvisor rows is consistent with it. That gap is a
difference of p50s, not a timed stage.

**"First prompt"** (last row):

- `script -qec '<column command> /bin/bash' /dev/null` gives the command a pty.
- The clock runs from spawning `script` until the pty output first ends in `# `, which is the end
  of Ubuntu's root prompt from `/root/.bashrc`. Nothing is typed before it.
- So the time includes bash reading `/etc/bash.bashrc` and `/root/.bashrc`, and the two programs
  those start (`groups`, `dircolors -b`).
- The harness then types `exit` and requires exit status 0.
- A command that exits first is reported with its status and the start of its output, with the
  host's name replaced by `<host>`.
- Today the rvisor cell reports the warden's own answer to `--tty`. It will measure once the flag
  is on `main` (kernel PR #422).

**The kernel's bench is the fuller measurement of bash start-up.** Kernel PR #500
(`crates/rvisor-warden/tests/shell_runsc_bench.rs`) has `bash -c`/`-lc`/`-i` start-up, exit, PSS at
the prompt and echo round trips, on the same fixture. The two benches differ in method:

- **native:** theirs is an `unshare -Urm` read-only chroot with three mounts; ours is
  `unshare -Ur --root=`.
- **first prompt:** they find it by a marker passed in through `debian_chroot`, on a pty they open
  with `setsid -w -c`, with `TERM=vt100` and an empty `HISTFILE`; ours is the `# ` above, on
  `script`'s pty, with `TERM=xterm-256color`.
- **page cache:** warm in both.

The rows here exist so the busybox, churn and file rows and the bash rows run in one command; for
bash start-up numbers, cite theirs.

### Measurement on main (post-#430 Ubuntu userland & #515 adaptive spin)

- Commit `9e836b29` (`origin/main`, including `#430` stock Ubuntu 24.04 dynamic ELF userland under `rvisor-warden` and `#515` x86-64 systrap adaptive spin by default), `rustc 1.100.0 (0ef1bc386 2026-11-09)`.
  `--release` profile for `rvisor-bench` and `rvisor-warden`, both built from that checkout.
  `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap`.
- Machine: x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`, Ubuntu 24.04 under WSL2, ext4. Shared host: the 1-minute load average was 6.45–10.10 during these runs (start and end of each run below).
- Command, three times back to back (the `==` and `exit` lines in the raw output are this loop's):

```sh
cargo xtask fixtures --ubuntu
cargo build --release -p rvisor-bench -p rvisor-warden
for r in 1 2 3; do
  echo "== run $r $(date -u +%H:%M:%SZ) loadavg $(cut -d' ' -f1-3 /proc/loadavg)"
  timeout 600 target/release/rvisor-bench workloads --iters 10 --warden-bin target/release/rvisor-warden
  echo "exit $?"
done
```

p50 per run, in ms (run 1 / run 2 / run 3):

| Workload | native | runsc | rvisor |
|---|---|---|---|
| `bash -lc true` (Ubuntu root) | 2.94 / 2.47 / 2.48 | 73.93 / 69.04 / 72.40 | 146.15 / 147.81 / 143.82 |
| `busybox sh -c true` (busybox root) | 0.88 / 0.85 / 0.93 | 35.79 / 36.93 / 34.01 | 8.49 / 7.84 / 7.73 |
| `busybox sh -c true` (Ubuntu root) | 0.88 / 0.84 / 0.81 | 36.67 / 38.57 / 35.31 | 122.54 / 121.89 / 119.83 |
| process churn, 200 x `/bin/true` | 53.43 / 54.20 / 55.40 | 678.06 / 679.98 / 749.15 | 575.34 / 609.01 / 889.90 |
| file tree, 3000 files: create, `tar`, `rm` | 141.68 / 179.66 / 254.48 | 349.92 / 349.97 / 488.23 | 149.91 / 156.56 / 169.48 |
| glibc `/usr/bin/true` (Ubuntu root) | 0.94 / 1.01 / 1.03 | 35.20 / 37.68 / 41.96 | 116.13 / 120.13 / 141.59 |
| `bash` to first prompt (pty) | 4.26 / 7.94 / 4.55 | 65.85 / 107.41 / 79.83 | empty: `rvisor-warden: unexpected argument --tty` (exit 2) |

What changed and what the spreads allow (on this shared WSL2 host):

- **Dynamic ELF / Ubuntu userland rows now pass on `main`:** `bash -lc true` (Ubuntu root) and `glibc /usr/bin/true` (dynamic) both succeed in the `rvisor` column (previously empty with `ELF load error: dynamically linked ELF (PT_INTERP) passed to the static loader` before `#430`).
- **Ubuntu root start-up rows (settled direction, dominated by `--rootfs` copy):** across all three runs, `rvisor` is slower than `runsc` on `busybox sh -c true` (Ubuntu root: 119.83–122.54 ms vs 35.31–38.57 ms), `glibc /usr/bin/true` (116.13–141.59 ms vs 35.20–41.96 ms), and `bash -lc true` (143.82–147.81 ms vs 69.04–73.93 ms). The gap between `busybox sh -c true` on the busybox root (7.73–8.49 ms) and the Ubuntu root (119.83–122.54 ms) is ~112–114 ms, reflecting the per-start host-directory copy of `--rootfs` into memory; above that copy cost, `bash -lc true` adds ~24–26 ms over `busybox sh -c true` on the same Ubuntu root.
- **Busybox start-up on the busybox root (settled):** `rvisor` 7.73–8.49 ms vs `runsc` 34.01–36.93 ms (~4.3–4.6x faster across all three runs).
- **File tree, 3000 files (settled vs `runsc`):** `rvisor` 149.91–169.48 ms vs `runsc` 349.92–488.23 ms (~2.1–2.9x faster across all three runs). `rvisor` writes to memory here, so this is not a like-for-like comparison with native's disk-backed copy.
- **Process churn, 200 x `/bin/true` (overlapping, undecided):** `rvisor` (575.34–889.90 ms) was faster than `runsc` (678.06–749.15 ms) in runs 1 and 2 (575.34 vs 678.06 ms, 609.01 vs 679.98 ms) but spiked to 889.90 ms in run 3 as host 1-minute load rose from 6.45 to 10.10. Because the 3-run ranges overlap, nothing is decided.
- **`bash` to first prompt (pty):** still empty in `rvisor`; `rvisor-warden` exits with status 2 (`unexpected argument --tty`) until `--tty` lands (kernel PR `#422`).
- **Native** is a reference; its spread reflects host load.

Not run here:

- arm64: the rows are not in CI.
- `--platform kvm`: `/dev/kvm` on this WSL2 host is nested virtualisation.
- `bash` to first prompt (pty) under `rvisor`: blocked on `--tty` (kernel PR `#422`).
- A quiet, dedicated bare-metal host (load average 6.45–10.10 on this shared WSL2 host).

Raw output, all three runs (each exit 0):

```text
== run 1 11:11:53Z loadavg 9.68 7.12 6.51
=== rvisor real-workload rows (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | loadavg start 9.68 7.12 6.51 end 7.30 6.81 6.43 | 10 runs per cell, p50 (min-max) ms
runsc: runsc version release-20261123.2, --platform=systrap --rootless --ignore-cgroups --network=none --overlay2=root:memory

| Workload | native | runsc | rvisor |
|---|---|---|---|
| bash -lc true (Ubuntu root) | 2.94 ms (2.58-4.09) | 73.93 ms (68.09-83.59) | 146.15 ms (139.27-151.90) |
| busybox sh -c true | 0.88 ms (0.80-0.96) | 35.79 ms (35.55-36.88) | 8.49 ms (7.65-9.34) |
| busybox sh -c true (Ubuntu root) | 0.88 ms (0.84-1.08) | 36.67 ms (34.76-37.78) | 122.54 ms (116.97-127.88) |
| process churn (200 x /bin/true) | 53.43 ms (52.09-56.49) | 678.06 ms (647.40-724.85) | 575.34 ms (566.66-599.25) |
| file tree (3000 files: create, tar, rm) | 141.68 ms (138.06-171.11) | 349.92 ms (327.57-404.10) | 149.91 ms (144.55-154.94) |
| glibc /usr/bin/true (dynamic) | 0.94 ms (0.92-1.02) | 35.20 ms (34.26-37.52) | 116.13 ms (113.06-117.32) |
| bash to first prompt (pty) | 4.26 ms (3.90-5.86) | 65.85 ms (62.61-73.04) | (exited (exit status: 2) before a prompt:  rvisor-warden: unexpected argument `--tty`\r\n\r\nUsage:\r\n  rvisor-warden [--platform <p>] --control-socket <unix-socket-path> --blob-dir <dir> --exit-journal <file-path> [--pager-socket <path>]\r\n  rvisor-warden [--platform <p>] [--rootfs <dir>] --run <elf-path> [--snapshot-roundtrip <blob-dir>] [--job-) |
exit 0
== run 2 11:12:24Z loadavg 7.30 6.81 6.43
=== rvisor real-workload rows (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | loadavg start 7.30 6.81 6.43 end 6.45 6.67 6.40 | 10 runs per cell, p50 (min-max) ms
runsc: runsc version release-20261123.2, --platform=systrap --rootless --ignore-cgroups --network=none --overlay2=root:memory

| Workload | native | runsc | rvisor |
|---|---|---|---|
| bash -lc true (Ubuntu root) | 2.47 ms (2.34-2.76) | 69.04 ms (67.06-80.93) | 147.81 ms (139.27-156.11) |
| busybox sh -c true | 0.85 ms (0.81-0.89) | 36.93 ms (32.23-40.38) | 7.84 ms (7.44-8.02) |
| busybox sh -c true (Ubuntu root) | 0.84 ms (0.79-0.86) | 38.57 ms (34.37-41.52) | 121.89 ms (116.44-131.01) |
| process churn (200 x /bin/true) | 54.20 ms (52.94-58.66) | 679.98 ms (651.51-730.00) | 609.01 ms (590.32-647.57) |
| file tree (3000 files: create, tar, rm) | 179.66 ms (163.12-211.85) | 349.97 ms (343.46-366.48) | 156.56 ms (152.12-167.51) |
| glibc /usr/bin/true (dynamic) | 1.01 ms (0.94-1.07) | 37.68 ms (35.64-37.97) | 120.13 ms (116.01-217.32) |
| bash to first prompt (pty) | 7.94 ms (5.15-13.31) | 107.41 ms (87.77-117.01) | (exited (exit status: 2) before a prompt:  rvisor-warden: unexpected argument `--tty`\r\n\r\nUsage:\r\n  rvisor-warden [--platform <p>] --control-socket <unix-socket-path> --blob-dir <dir> --exit-journal <file-path> [--pager-socket <path>]\r\n  rvisor-warden [--platform <p>] [--rootfs <dir>] --run <elf-path> [--snapshot-roundtrip <blob-dir>] [--job-) |
exit 0
== run 3 11:12:56Z loadavg 6.45 6.67 6.40
=== rvisor real-workload rows (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | loadavg start 6.45 6.67 6.40 end 10.10 7.46 6.67 | 10 runs per cell, p50 (min-max) ms
runsc: runsc version release-20261123.2, --platform=systrap --rootless --ignore-cgroups --network=none --overlay2=root:memory

| Workload | native | runsc | rvisor |
|---|---|---|---|
| bash -lc true (Ubuntu root) | 2.48 ms (2.33-2.54) | 72.40 ms (66.93-79.77) | 143.82 ms (137.23-147.02) |
| busybox sh -c true | 0.93 ms (0.80-0.95) | 34.01 ms (31.22-327.57) | 7.73 ms (7.38-8.17) |
| busybox sh -c true (Ubuntu root) | 0.81 ms (0.79-0.95) | 35.31 ms (33.06-38.25) | 119.83 ms (113.11-130.61) |
| process churn (200 x /bin/true) | 55.40 ms (53.28-56.90) | 749.15 ms (714.90-809.00) | 889.90 ms (834.38-2173.48) |
| file tree (3000 files: create, tar, rm) | 254.48 ms (196.25-296.31) | 488.23 ms (419.75-505.06) | 169.48 ms (160.02-177.89) |
| glibc /usr/bin/true (dynamic) | 1.03 ms (0.96-1.18) | 41.96 ms (39.06-43.88) | 141.59 ms (121.16-195.11) |
| bash to first prompt (pty) | 4.55 ms (4.00-7.04) | 79.83 ms (75.40-81.75) | (exited (exit status: 2) before a prompt:  rvisor-warden: unexpected argument `--tty`\r\n\r\nUsage:\r\n  rvisor-warden [--platform <p>] --control-socket <unix-socket-path> --blob-dir <dir> --exit-journal <file-path> [--pager-socket <path>]\r\n  rvisor-warden [--platform <p>] [--rootfs <dir>] --run <elf-path> [--snapshot-roundtrip <blob-dir>] [--job-) |
exit 0
```

### Historical baseline (pre-#430, commit `f87932b`)

- Commit `f87932b` (branch `devex-workload-rows`, with `main` `1b8be57` merged), `rustc 1.100.0`.
  Release profile for `rvisor-bench` and `rvisor-warden`, both built from that checkout.
  `runsc version release-20261123.2`, `--platform=systrap`.
- Machine: x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM, Linux 6.18 under WSL2,
  ext4. Shared with other agents' builds: the 1-minute load average was 31.52–49.03 during these
  runs (start and end of each run below).
- Command, three times back to back (the `==` and `exit` lines in the raw output are this loop's):

```sh
cargo xtask fixtures --ubuntu
cargo build --release -p rvisor-bench -p rvisor-warden
for r in 1 2 3; do
  echo "== run $r $(date -u +%H:%M:%SZ) loadavg $(cut -d' ' -f1-3 /proc/loadavg)"
  target/release/rvisor-bench workloads --iters 10 --warden-bin target/release/rvisor-warden
  echo "exit $?"
done
```

p50 per run, in ms (run 1 / run 2 / run 3):

| Workload | native | runsc | rvisor |
|---|---|---|---|
| `bash -lc true` (Ubuntu root) | 4.18 / 4.15 / 3.92 | 111.11 / 128.23 / 110.92 | empty: `ELF load error: dynamically linked ELF (PT_INTERP) passed to the static loader` |
| `busybox sh -c true` (busybox root) | 1.34 / 1.42 / 1.43 | 45.31 / 54.85 / 62.65 | 16.65 / 11.94 / 22.79 |
| `busybox sh -c true` (Ubuntu root) | 1.29 / 1.46 / 1.67 | 47.90 / 56.78 / 95.26 | 162.23 / 207.42 / 207.22 |
| process churn, 200 x `/bin/true` | 134.72 / 66.03 / 77.35 | 1127.84 / 1244.23 / 1177.59 | 1155.94 / 1787.02 / 874.14 |
| file tree, 3000 files: create, `tar`, `rm` | 256.47 / 213.31 / 200.86 | 1270.48 / 502.54 / 445.92 | 207.06 / 230.42 / 212.75 |
| glibc `/usr/bin/true` (Ubuntu root) | 1.18 / 1.38 / 1.28 | 51.72 / 48.37 / 46.08 | empty: same `PT_INTERP` error |
| `bash` to first prompt (pty) | 6.25 / 4.87 / 4.79 | 125.35 / 100.74 / 94.60 | empty: `rvisor-warden: unexpected argument --tty` (exit 2) |

What the spreads allow (on this shared host). The first two hold in all three runs:

- busybox start-up on the busybox root: rvisor 11.94–22.79 ms against runsc 45.31–62.65 ms.
- File tree: rvisor 207.06–230.42 ms against runsc 445.92–1270.48 ms. rvisor writes to memory here,
  so this is not a comparison with native's disk-backed copy.
- Process churn: the ranges overlap (rvisor 874–1787 ms, runsc 1128–1244 ms). Nothing is decided.
- Native is a reference: its spread is the host load.

An earlier set of three runs at `872d510` (`main` `5daf4d5`, load average 69–145, before #350
reached `main`) had rvisor churn at 10.6–15.0 s and file tree at 2.15–3.71 s. Both the warden
(`main` moved by #350, syscall-site patching, among others) and the load changed between the two
sets, and this file does not separate them. Only the set above is the record.

Not run here:

- arm64: the rows are not in CI.
- The rvisor cells of the three bash/glibc rows on the kernel's unmerged trees: PR #500 has those.
- A quiet host.

Raw output, all three runs (each exit 0):

```
== run 1 21:34:00Z loadavg 49.03 60.24 90.34
=== rvisor real-workload rows (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | loadavg start 49.03 60.24 90.34 end 38.26 55.78 87.26 | 10 runs per cell, p50 (min-max) ms
runsc: runsc version release-20261123.2, --platform=systrap --rootless --ignore-cgroups --network=none --overlay2=root:memory

| Workload | native | runsc | rvisor |
|---|---|---|---|
| bash -lc true (Ubuntu root) | 4.18 ms (3.25-5.02) | 111.11 ms (99.83-125.14) | (exited with exit status: 1: rvisor-warden: ELF load error: dynamically linked ELF (PT_INTERP) passed to the static loader) |
| busybox sh -c true | 1.34 ms (0.97-1.54) | 45.31 ms (42.75-79.66) | 16.65 ms (11.71-50.51) |
| busybox sh -c true (Ubuntu root) | 1.29 ms (0.99-1.46) | 47.90 ms (43.21-57.35) | 162.23 ms (128.19-214.75) |
| process churn (200 x /bin/true) | 134.72 ms (88.58-204.04) | 1127.84 ms (965.52-1231.84) | 1155.94 ms (889.77-1577.46) |
| file tree (3000 files: create, tar, rm) | 256.47 ms (199.53-333.08) | 1270.48 ms (587.45-1513.69) | 207.06 ms (194.63-215.86) |
| glibc /usr/bin/true (dynamic) | 1.18 ms (1.08-1.33) | 51.72 ms (45.81-57.67) | (exited with exit status: 1: rvisor-warden: ELF load error: dynamically linked ELF (PT_INTERP) passed to the static loader) |
| bash to first prompt (pty) | 6.25 ms (5.28-7.58) | 125.35 ms (106.68-141.68) | (exited (exit status: 2) before a prompt:  rvisor-warden: unexpected argument `--tty`\r\n\r\nUsage:\r\n  rvisor-warden [--platform <p>] --control-socket <unix-socket-path> --blob-dir <dir> --exit-journal <file-path>\r\n  rvisor-warden [--platform <p>] [--rootfs <dir>] --run <elf-path> [--snapshot-roundtrip <blob-dir>] [-- <guest-args...>]\r\n  rvisor-) |
exit 0
== run 2 21:34:53Z loadavg 40.00 55.85 87.11
=== rvisor real-workload rows (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | loadavg start 40.00 55.85 87.11 end 39.55 53.33 84.61 | 10 runs per cell, p50 (min-max) ms
runsc: runsc version release-20261123.2, --platform=systrap --rootless --ignore-cgroups --network=none --overlay2=root:memory

| Workload | native | runsc | rvisor |
|---|---|---|---|
| bash -lc true (Ubuntu root) | 4.15 ms (3.70-4.56) | 128.23 ms (95.50-141.80) | (exited with exit status: 1: rvisor-warden: ELF load error: dynamically linked ELF (PT_INTERP) passed to the static loader) |
| busybox sh -c true | 1.42 ms (1.20-2.72) | 54.85 ms (51.09-57.27) | 11.94 ms (10.40-12.84) |
| busybox sh -c true (Ubuntu root) | 1.46 ms (1.14-1.60) | 56.78 ms (49.63-60.13) | 207.42 ms (134.96-230.32) |
| process churn (200 x /bin/true) | 66.03 ms (64.38-68.59) | 1244.23 ms (1071.30-1361.54) | 1787.02 ms (993.12-2877.15) |
| file tree (3000 files: create, tar, rm) | 213.31 ms (201.02-222.76) | 502.54 ms (466.41-530.35) | 230.42 ms (177.76-262.48) |
| glibc /usr/bin/true (dynamic) | 1.38 ms (1.09-1.61) | 48.37 ms (40.40-51.50) | (exited with exit status: 1: rvisor-warden: ELF load error: dynamically linked ELF (PT_INTERP) passed to the static loader) |
| bash to first prompt (pty) | 4.87 ms (4.54-5.57) | 100.74 ms (94.73-106.86) | (exited (exit status: 2) before a prompt:  rvisor-warden: unexpected argument `--tty`\r\n\r\nUsage:\r\n  rvisor-warden [--platform <p>] --control-socket <unix-socket-path> --blob-dir <dir> --exit-journal <file-path>\r\n  rvisor-warden [--platform <p>] [--rootfs <dir>] --run <elf-path> [--snapshot-roundtrip <blob-dir>] [-- <guest-args...>]\r\n  rvisor-) |
exit 0
== run 3 21:35:47Z loadavg 39.55 53.33 84.61
=== rvisor real-workload rows (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | loadavg start 39.55 53.33 84.61 end 31.52 49.40 81.81 | 10 runs per cell, p50 (min-max) ms
runsc: runsc version release-20261123.2, --platform=systrap --rootless --ignore-cgroups --network=none --overlay2=root:memory

| Workload | native | runsc | rvisor |
|---|---|---|---|
| bash -lc true (Ubuntu root) | 3.92 ms (2.87-4.94) | 110.92 ms (93.64-127.23) | (exited with exit status: 1: rvisor-warden: ELF load error: dynamically linked ELF (PT_INTERP) passed to the static loader) |
| busybox sh -c true | 1.43 ms (1.01-4.44) | 62.65 ms (50.74-88.93) | 22.79 ms (15.25-39.05) |
| busybox sh -c true (Ubuntu root) | 1.67 ms (1.22-5.36) | 95.26 ms (57.13-130.63) | 207.22 ms (161.67-238.05) |
| process churn (200 x /bin/true) | 77.35 ms (70.50-83.89) | 1177.59 ms (1024.41-1279.41) | 874.14 ms (783.59-1035.79) |
| file tree (3000 files: create, tar, rm) | 200.86 ms (189.59-269.38) | 445.92 ms (382.54-585.49) | 212.75 ms (181.57-252.31) |
| glibc /usr/bin/true (dynamic) | 1.28 ms (1.13-1.76) | 46.08 ms (42.97-52.32) | (exited with exit status: 1: rvisor-warden: ELF load error: dynamically linked ELF (PT_INTERP) passed to the static loader) |
| bash to first prompt (pty) | 4.79 ms (4.68-5.02) | 94.60 ms (89.01-101.30) | (exited (exit status: 2) before a prompt:  rvisor-warden: unexpected argument `--tty`\r\n\r\nUsage:\r\n  rvisor-warden [--platform <p>] --control-socket <unix-socket-path> --blob-dir <dir> --exit-journal <file-path>\r\n  rvisor-warden [--platform <p>] [--rootfs <dir>] --run <elf-path> [--snapshot-roundtrip <blob-dir>] [-- <guest-args...>]\r\n  rvisor-) |
exit 0
```

## Summary Tables

### 0. First x86-64 `rvisor` Column, One Column per Warden Platform (`f5133cf`, 3 Back-to-Back Runs)

Command (same machine and toolchain as below; load average 30-33 on 32 threads from other agents' builds at the start of each run, so read spreads, not single values):

```bash
cargo build --release --bin rvisor-warden
for i in 1 2 3; do
  cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 \
    --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace
done
```

3-run ranges (`/dev/kvm` here is nested virtualisation under WSL2, so the `kvm` column is not representative of bare-metal KVM):

| Metric | `native` | `runsc` `release-20261123.2` systrap | `rvisor` systrap | `rvisor` kvm (nested) | `rvisor` ptrace |
|---|---|---|---|---|---|
| Start-up (p50) | `0.34–0.36 ms` | `59.15–106.31 ms` | `4.84–6.09 ms` | `47.49–72.35 ms` | `4.40–6.81 ms` |
| Syscall (`getpid`) | `95–114 ns` | `3,573–11,823 ns` | `1,942–2,414 ns` | `9,672–13,646 ns` | `14,999–22,844 ns` |
| Page fault (4 KiB anon) | `1.19–1.72 us` | `2.51–3.25 us` | `14.83–248.15 us` | `23.80–40.91 us` | `43.83–136.78 us` |
| Host PSS | `20–24 KiB` | `25,342–50,705 KiB` | `4,514–4,716 KiB` | `4,444–4,565 KiB` | `4,396–4,566 KiB` |
| Snapshot (4 MiB dirty) | n/a | `15.07–29.14 ms` | `23.69–47.75 ms` (stw `8.0–12.6 ms`) | `10.95–28.18 ms` (stw `0.29–0.56 ms`) | `59.19–105.16 ms` (stw `38–93 ms`) |
| Restore | n/a | `42.99–54.45 ms` (background) | `2.62–4.88 ms` (lazy) | `2.72–3.79 ms` (lazy) | `1.88–2.55 ms` (lazy) |

What the spreads settle (gap wider than spread, all three runs):

- `rvisor` start-up (systrap or ptrace) is roughly 9–24x faster than `runsc`, host PSS 5–11x lower, and lazy restore roughly 9–29x faster than `runsc`'s background restore. The direction is settled; the magnitude is not, on this loaded host.
- On x86-64, systrap is the fastest warden platform for syscalls (`1.9–2.4 us` vs `9.7–13.6 us` nested KVM and `15–23 us` ptrace), which supports the warden's `auto` -> SeccompTrap default on this host. Not settled for bare-metal KVM (not available, issue 229).
- Page faults under `rvisor` are 5–80x slower than under `runsc` on every platform: the clearest gap in the table, reported to the kernel and platform swaths.

Not settled: snapshot (`runsc` and `rvisor` ranges overlap), `getpid` against `runsc` (no overlap, but `runsc`'s own spread is 3x). The quiet-machine rerun is §0a.

### 0a. Quiet Rented x86-64 Machine, Same Command (`07a05b5`, 3 Runs, Issue 272)

Run by the orchestrator, unattended, on one rented x86-64 VM: 8 vCPUs (Intel Xeon Platinum 8488C, 4 cores x 2 threads), 32 GiB, network block storage, Ubuntu 24.04, Linux 7.0, nothing else running, unprivileged user, `rustc 1.100.0`, `runsc release-20261123.2` (gVisor package repository), no `/dev/kvm` (so the `kvm` column is empty: `platform operation unsupported`). Command as in §0 with `--rvisor-platforms systrap,ptrace,kvm`, at commit `07a05b55bfd58bc1c59b4a1c85ac2e797cde5bb4`.

| Metric | `native` | `runsc` systrap | `rvisor` systrap | `rvisor` ptrace |
|---|---|---|---|---|
| Start-up (p50) | `0.09 ms` | `18.77–27.29 ms` | `2.60–2.64 ms` | `2.46–2.48 ms` |
| Syscall (`getpid`) | `85–86 ns` | `3,378–3,502 ns` | `1,744–1,808 ns` | `10,787–11,105 ns` |
| Page fault (4 KiB anon) | `0.96–1.24 us` | `1.49–1.65 us` | `9.97–10.42 us` | `35.97–137.22 us` |
| Host PSS | `16–24 KiB` | `47,184–47,592 KiB` | `4,797–4,882 KiB` | `4,770–4,834 KiB` |
| Snapshot (4 MiB dirty) | n/a | `10.88–52.75 ms` | `7.59–7.80 ms` (stw `1.41–1.48 ms`) | `15.12–17.66 ms` (stw `8.3–8.7 ms`) |
| Restore | n/a | `20.74–30.19 ms` (background) | `1.45–1.66 ms` (lazy) | `1.50–1.61 ms` (lazy) |

Settled on this machine (no overlap across the three runs). Most spreads are much tighter than on the shared host; `runsc` snapshot (`10.88–52.75 ms`) and ptrace page faults (`36–137 us`) stay wide, so for those two rows only the direction is settled, not the ratio:

- `rvisor` systrap against `runsc` systrap: start-up 7–10x faster, `getpid` 1.9–2.0x faster, host PSS 9.7–9.9x lower, snapshot 1.4–7x faster, lazy restore 12–21x faster.
- Page faults are 6–7x slower than `runsc` (`~10.2 us` vs `~1.55 us`), the one row where `rvisor` loses (issue 277).
- Systrap is the x86-64 default for a reason: ptrace starts 0.1–0.2 ms sooner but its syscalls are 6x and its faults 3.5–14x slower.

Not measured: KVM (no `/dev/kvm` on the rented VM; nested KVM only on the shared host, §0).

### 0b. In-Sandbox Loopback TCP Rows (`2274b13`, 3 Back-to-Back Runs, Roadmap Step 6, Issue 192)

New rows in `cargo xtask bench runtime`. The same freestanding probe binary (`tcp 50 1000 16777216`) runs under every column. It opens one loopback TCP pair inside the sandbox, single-threaded, over nonblocking sockets and `epoll_pwait`. That is the same syscall pattern as the network swath's `guest_tcp_3col` loopback guest (`crates/rvisor-infra-edge/benches/guest_tcp_3col.rs`). The probe reports the p50 and p99 RTT of 1,000 64 B ping-pongs, after 50 warm-up rounds, and the time to move 16 MiB one way in 16 KiB writes. The probe reads the clock with a raw `clock_gettime` syscall (it has no vDSO), so every RTT sample contains one clock syscall, which traps in the `runsc` and `rvisor` columns; the columns stay like-for-like, but the sample is the round trip plus that. `runsc` runs with `--network=none`, which still gives the sandbox its netstack loopback.

Command (machine, toolchain and `runsc` as in §0; `df -h /` showed 79 GiB free; load average 17-19 on 32 threads at the start of each run):

```bash
cargo build --release --bin rvisor-warden
for i in 1 2 3; do
  cat /proc/loadavg
  cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 \
    --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace
done
```

3-run ranges, TCP rows only (the other rows of these runs are in the raw output below):

| Metric | `native` | `runsc` `release-20261123.2` systrap, `--network=none` | `rvisor` systrap / kvm / ptrace (warden on `main` `d8702f6`) |
|---|---|---|---|
| Loopback TCP 64 B RTT p50 | `11.21–13.27 us` (p99 `29–84 us`) | `107.03–134.09 us` (p99 `478–648 us`) | empty: `tcp_error=socket errno=38` |
| Loopback TCP bulk, 16 MiB one way | `13,950–28,676 Mbps` | `475–1,843 Mbps` | empty: `tcp_error=socket errno=38` |

The `rvisor` cells are empty because `rvisor-warden --run` on `main` builds no `NetSubsystem`, so `socket(2)` returns `ENOSYS`. PR #265 (network/kernel, open) adds it. To check the probe against that warden, one extra invocation at the same commit, immediately after the three runs, passed `--warden-bin` a warden built from #265's head `481eb9d`. That warden is not on `main`, so this run is interim and is not a settled result:

| Metric (one run, #265 warden) | `native` | `runsc` systrap | `rvisor` systrap | `rvisor` kvm (nested) | `rvisor` ptrace |
|---|---|---|---|---|---|
| Loopback TCP 64 B RTT p50 | `11.32 us` | `114.60 us` | `16.68 us` | `67.50 us` | `232.80 us` |
| Loopback TCP bulk, 16 MiB | `26,976 Mbps` | `1,665 Mbps` | `6,236 Mbps` | `2,990 Mbps` | `1,533 Mbps` |

Settled by the three runs (no overlap between the ranges):

- In-sandbox loopback RTT under `runsc` is 8–12x native (`107–134 us` against `11–13 us`).
- `runsc` bulk is below native in every run, but its own spread is about 4x (`475–1,843 Mbps`), so only the direction is settled, not the ratio.

Not settled: anything about `rvisor` (the warden on `main` cannot run the rows; the #265 run is a single interim run).

Check at `71c6aad` (this branch merged with `main` `e243abb`, which has the process model, #312, and the file syscalls, #281; #265 is still open): one run of the same command exited 0, and all six `rvisor` TCP cells still read `tcp_error=socket errno=38`. The host was at load average 100 on 32 threads at the start of that run, so its numbers (raw output below) say nothing about speed and are not part of the ranges above. The probe's `tcp` mode at `71c6aad` differs from `2274b13` only in set-up, outside both timed regions: the client socket is no longer polled for writability once it is connected. (The probe also gained a `hello` mode from `main`; the TCP rows do not run it.)

Comparison with the network swath's numbers for the same workload. In the same session, at this commit, `cargo xtask bench net` (one invocation of 3 interleaved trials, load average 16.8 at its start) reported for its loopback workload, as median `[min–max]` (its raw output was not kept and `crates/rvisor-infra-edge/BENCHMARKS.md` does not hold this run, so the table below is a claim, not a measurement; the network swath's own record of this bench is that file):

| Workload 1, in-sandbox loopback (`guest_tcp_3col`, in-process harness, 4 MiB bulk) | 64 B RTT p50 | Bulk |
|---|---|---|
| native Linux | `11.32 us` `[11.29–11.36]` | `9,364.7 Mbps` `[9,237.1–19,445.3]` |
| `runsc --platform=systrap --network=none` | `124.03 us` `[112.84–130.60]` | `161.0 Mbps` `[134.0–161.7]` |
| rvisor `SeccompTrapPlatform` | `19.16 us` `[16.27–20.78]` | `9,033.2 Mbps` `[8,655.6–9,259.6]` |
| rvisor `KvmPlatform` | `67.75 us` `[66.11–68.08]` | `4,195.3 Mbps` `[1,799.9–4,393.4]` |
| rvisor `PtracePlatform` | `209.47 us` `[204.85–227.55]` | `1,078.4 Mbps` `[1,056.0–1,613.6]` |

- **RTT agrees.** Native and `runsc` overlap or nearly overlap between the two harnesses. The interim #265 warden values (`16.68`, `67.50`, `232.80 us`) sit inside or next to the network bench's in-process ranges, and next to its warden rows in issue 192 (systrap `16.51 us`, kvm `67.64 us` as that comment reads after an edit on 2026-11-29; measured on PR #334, which is not on `main`). The probe is C and the network guest is Rust and musl; they use the same socket and epoll calls per round trip, and whether the network guest's clock read also traps was not checked. The difference in guest code does not show at this resolution.
- **Bulk differs, and why is not decided.** This row moves 16 MiB and the network bench moves 4 MiB; `guest_tcp_3col` runs `rvisor` in-process (the guest under a platform backend inside the bench process, not the `rvisor-warden` binary); and native bulk swings 2x between runs in both harnesses. The probe run by hand under `runsc` gave `131`, `132` and `634 Mbps` with 4 MiB and `443`, `454` and `832 Mbps` with 16 MiB. The command of those six runs was not recorded, so they are a claim and not a measurement, and the two sets overlap each other and the 3-run range above (`475–1,843 Mbps`). Read `runsc` bulk as a direction only.
- Workload 2 (sandbox to sandbox through the switch) and Layers 1–4 need a host-side switch and peer. They stay in `guest_tcp_3col`, which `cargo xtask bench net` now runs in one command.

#### 0b-2. Settled 3-Column Loopback TCP Scoreboard on `main` (`d1fab880`, 3 Back-to-Back Runs, Roadmap Step 17 M6)

Now that PR #265 (warden `NetSubsystem`), PR #334 (`guest_tcp_3col` warden rows), and PR #534 (idle TCP timer fix) are all on `main`, `rvisor-warden` measures `tcp_rtt_us` and `tcp_bulk_mbps` across all three backends (`systrap`, `kvm`, `ptrace`) directly from `main`.

- **Commit:** `d1fab880` (`origin/main`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` profile (`cargo build --release --bin rvisor-warden` and `cargo xtask bench runtime`); freestanding zero-libc static ELF64 probe compiled with `gcc 13.3.0`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM, Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (shared host; 1-minute load average 12.20, 9.33, 8.53 on 32 threads at the start of runs 1, 2, 3)
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet` for startup/syscall/fault/memory/TCP; `unshare -Urm` OCI for snapshot/restore)
- **Command:**

```bash
cargo build --release --bin rvisor-warden
for i in 1 2 3; do
  echo "### run $i loadavg: $(cat /proc/loadavg)"
  cargo xtask bench runtime \
    --rvisor-platforms systrap,kvm,ptrace \
    --warden-bin target/release/rvisor-warden
  echo "exit=$?"
done
```

3-run min–max spread across all 5 columns (all 3 runs exited `0`, every TCP cell measured):

| Metric | `native` | `runsc` `release-20261123.2` systrap | `rvisor` systrap | `rvisor` kvm (nested) | `rvisor` ptrace |
|---|---|---|---|---|---|
| **Loopback TCP 64 B RTT p50** | `10.32–10.51 us` (p99 `22.63–24.67 us`) | `51.91–87.25 us` (p99 `278.50–722.63 us`) | `13.98–25.27 us` (p99 `26.97–846.01 us`) | `50.63–72.68 us` (p99 `80.47–133.77 us`) | `161.37–179.56 us` (p99 `249.63–337.43 us`) |
| **Loopback TCP bulk, 16 MiB one way** | `27,334–34,813 Mbps` (`3.86–4.91 ms`) | `515–1,990 Mbps` (`67.46–260.50 ms`) | `3,244–9,003 Mbps` (`14.91–41.37 ms`) | `3,017–4,911 Mbps` (`27.33–44.49 ms`) | `1,929–2,096 Mbps` (`64.03–69.59 ms`) |
| Start-up (p50) | `0.21–0.22 ms` | `38.63–51.57 ms` | `5.19–9.36 ms` | `43.58–73.95 ms` | `5.29–7.29 ms` |
| Syscall (`getpid`) | `80.31–81.58 ns` | `2,183–3,799 ns` | `1,710–2,336 ns` | `6,678–8,035 ns` | `14,924–18,333 ns` |
| Syscall (`getpid`, libc-shaped site) | `80.92–82.95 ns` | `408–1,070 ns` | `282–1,378 ns` | `6,667–8,788 ns` | `17,892–18,691 ns` |
| Page fault (4 KiB anon) | `1.15–1.56 us` | `2.21–2.95 us` | `2.42–3.96 us` | `8.45–13.72 us` | `2.87–3.54 us` |
| Memory per sandbox (host PSS) | `24–28 KiB` | `51,582–52,238 KiB` | `8,703–8,823 KiB` | `8,507–8,731 KiB` | `8,562–8,790 KiB` |
| Snapshot (1,024 pages) | (no meaning) | `12.33–18.13 ms` | `9.20–16.79 ms` | `11.07–15.27 ms` | `11.44–12.93 ms` |
| Restore (1,024 pages) | (no meaning) | `32.20–52.70 ms` | `3.88–6.45 ms` | `3.40–6.05 ms` | `4.05–4.99 ms` |

Settled by the three runs (no overlap between ranges):

- **`rvisor` systrap vs `runsc` systrap (loopback TCP RTT):** `rvisor` systrap p50 RTT (`13.98–25.27 us`) is strictly lower than `runsc` systrap (`51.91–87.25 us`) in all 3 runs (~2–6x lower, and `1.3–2.4x` native `10.32–10.51 us`).
- **`rvisor` systrap vs `runsc` systrap (loopback TCP bulk):** `rvisor` systrap (`3,244–9,003 Mbps`) is strictly faster than `runsc` systrap (`515–1,990 Mbps`) in all 3 runs (~2–17x higher, with no overlap).
- **`rvisor` systrap vs `rvisor` ptrace:** `rvisor` systrap beats `rvisor` ptrace on both RTT (`13.98–25.27 us` vs `161.37–179.56 us`) and bulk (`3,244–9,003 Mbps` vs `1,929–2,096 Mbps`).
- **CI regression guard:** the fast `main`-push scoreboard step in `.github/workflows/ci.yml` (`--startup-iters 3 --syscall-iters 2000 --pagefault-pages 64`) completed in `2.05 s` locally and now asserts `tcp_rtt_us` and `tcp_bulk_mbps` are `"measured"` alongside the 6 core metrics.

Not settled:

- **Bare-metal KVM:** `/dev/kvm` on this WSL2 host is nested, so `rvisor` kvm RTT (`50.63–72.68 us`, overlapping `runsc` systrap) and bulk (`3,017–4,911 Mbps`) are not representative of bare-metal KVM.
- **Exact bulk ratio under shared-host contention:** run 3 saw transient host contention (raising `rvisor` systrap p99 RTT to `846 us` and lowering bulk from `9,000 Mbps` to `3,244 Mbps`, while `runsc` bulk swung `515–1,990 Mbps`), so the ordering is settled but exact ratios require a quiet dedicated host.
- **`rvisor` ptrace vs `runsc` systrap bulk:** their ranges (`1,929–2,096 Mbps` vs `515–1,990 Mbps`) touch/overlap.

### 0c. Storage Swath's 3-Column Harnesses, One Command (`e5b8bfb`, 3 Back-to-Back Runs, Roadmap Step 6, Issue 140)

`cargo xtask bench storage` runs the storage swath's two harnesses unchanged, each with the release command its crate's `BENCHMARKS.md` documents, after a `--no-run` build, under `timeout 1800`:

- `cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1` (rootfs and volume VFS workloads, cold start from blobs; source of record: `crates/rvisor-image/BENCHMARKS.md`)
- `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` (cold start, live 16 MiB full/delta snapshot, lazy and eager restore, `runsc` checkpoint/restore under `unshare -Urm`; source of record: `crates/rvisor-warden/BENCHMARKS.md`)

Both run even if the first fails, and the command exits non-zero if either did. `RVISOR_WARDEN_BIN` and `RVISOR_WARDEN_EXTRA_ARGS` pass through to `storage_runsc_bench` from the environment. The runs below did not set them, so that harness's `rvisor` column is empty with its own reason (`rvisor-warden guest rootfs/volume/pager runtime not yet wired`).

A harness that runs past 1800 s is reported as `timed out after 1800 s`. `timeout` puts the harness in its own process group, so a Ctrl-C at the terminal stops `xtask` but not the harness, which then runs until it ends or the timeout fires. The measured commit `e5b8bfb` used `timeout -k 30 1800`. The kill-after was dropped in review because the SIGKILL it sends to its own group was reported as an out-of-memory kill. For a run that ends in time, the only other change is that the harness's stderr reaches the terminal directly instead of through `xtask`'s relay.

Command (machine, toolchain and `runsc` as in §0; the guest workload is built with `musl-gcc` over gcc 13.3.0; code at `e5b8bfb` on `main` `e0866d8`, with the root `Cargo.toml` of PR #436 applied locally because `main` at `e0866d8` did not parse (two `rustix` keys); nothing else differs):

```bash
for i in 1 2 3; do
  { echo "=== STORAGE RUN $i ==="; uptime; } > run$i.log
  timeout 4000 cargo xtask bench storage >> run$i.log 2>&1; echo "exit=$?" >> run$i.log; uptime >> run$i.log
done
```

All three exited 0, and each harness reported `1 passed`. The 1-minute load average at the start of the runs was `64.5`, `53.3` and `54.1` on 32 threads, and `85.2` at the end. Each harness takes the median of its own 3 trials per invocation. The ranges below are the spread of those medians across the three invocations, for a few headline rows. Every row is in the raw output below.

| Row | native | `runsc` systrap | `rvisor` ptrace | `rvisor` kvm (nested) |
|---|---|---|---|---|
| `rootfs_rand_read_us` (1000 x 4 KiB `pread`) | `0.59–0.81 us` | `27.90–40.26 us` | empty | empty |
| `rootfs_walk_ms` (200 nested files) | `0.869–1.076 ms` | `52.94–59.17 ms` | empty | empty |
| `vol_lock_write_unlock_us` | `2.90–3.14 us` | `33.13–146.18 us` | empty | empty |
| `coldstart_cold_wall_ms` (evicted cache) | `2.90–4.15 ms` | `63.48–211.68 ms` | empty | empty |
| Cold start + 4 MiB init (subprocess) | `2.11–4.54 ms` | `55.26–152.13 ms` | `12.00–28.54 ms` | empty in the harness |
| Cold start + 4 MiB init (in-process warden) | — | — | `9.48–21.36 ms` | `20.06–28.95 ms` |
| Live 16 MiB full snapshot total | — | `61.26–183.33 ms` | `29.59–91.66 ms` | `26.48–88.19 ms` |
| Lazy restore, time to `RESUMED` | — | `87.83–121.52 ms` | `11.01–21.19 ms` | `7.83–34.18 ms` |

Nothing is decided here. The host was loaded and the third run's spreads are several times the first two's. KVM is nested under WSL2, so its timings are not realistic. The storage swath's files remain the source of record for these workloads. This section shows that the one command runs both harnesses on this host.

Check at `51cc30c` (after the review fix, on `main` `5daf4d5`): the same loop, 3 more runs. All exited 0 with both harnesses `1 passed`. The 1-minute load average at the start of each run was `95.5`, `73.3` and `72.9`. Their numbers are not recorded here. A reviewer's single run on the same host, at load average 111–138, failed in `snapshot_runsc_bench` (`live Delta snapshot: Snapshot(Mm(InvalidAddressSpace))`). That is issue #483: 1 failure in 8 invocations here, and `bench storage` reported it and exited 1.

### 0d. Settled 3-Column Runtime Scoreboard on `main` (post-#515 adaptive spin, `9e836b29`, 3 Back-to-Back Runs)

Settled 3-column (`native | runsc | rvisor` with default `systrap`) release measurement on `origin/main` (`9e836b29`), which now includes PR #515 (x86-64 systrap adaptive spin by default), PR #350 (syscall-site patching), PR #430, and PR #265 (warden `NetSubsystem`).

- **Commit:** `9e836b29` (`9e836b298f7eef66c37b7a42cda7a875550dcbff`, `origin/main`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` profile; freestanding zero-libc static ELF64 probe compiled by the bench with `gcc (Ubuntu 13.3.0-6ubuntu2~24.04.1) 13.3.0`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM, Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (shared host; 1-minute load average `6.31`, `6.31`, `6.12` on 32 threads at the start of runs 1, 2, 3)
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`--network=none` for in-sandbox loopback TCP; `unshare -Urm` OCI for snapshot/restore)
- **Command:**

```bash
cargo build --release -p rvisor-bench -p rvisor-warden
for r in 1 2 3; do
  echo "== run $r $(date -u +%H:%M:%SZ) loadavg $(cut -d' ' -f1-3 /proc/loadavg)"
  timeout 600 target/release/rvisor-bench runtime --warden-bin target/release/rvisor-warden
  echo "exit $?"
done
```

3-run min–max ranges (and median across the 3 runs; all 3 runs exited `0`, default flags `--startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024`, `RVISOR_PLATFORM=auto` -> `systrap`):

| Metric | `native` (host) | `runsc` `release-20261123.2` (`--platform=systrap`) | `rvisor` (`auto` -> `systrap`) |
|---|---|---|---|
| Start-up (p50) | `0.21–0.25 ms` (med `0.22`) | `37.39–40.57 ms` (med `37.48`) | `5.34–5.56 ms` (med `5.38`) |
| Syscall (`getpid`) | `80.69–84.52 ns/call` (med `80.81`) | `2,177.06–2,261.92 ns/call` (med `2,219.37`) | `1,551.44–1,870.92 ns/call` (med `1,705.92`) |
| Syscall (`getpid`, libc-shaped site) | `77.93–81.07 ns/call` (med `79.90`) | `399.13–422.59 ns/call` (med `420.91`) | `290.77–301.54 ns/call` (med `293.01`) |
| Page fault (4 KiB anon) | `1.18–1.65 us/4KiB` (med `1.21`) | `2.16–2.21 us/4KiB` (med `2.21`) | `2.47–2.66 us/4KiB` (med `2.51`) |
| Memory per sandbox (host PSS) | `24.00 KiB` (all 3 runs) | `47,448–52,434 KiB` (med `49,690`) | `9,195–9,347 KiB` (med `9,314`) |
| Snapshot (1,024 pages / 4 MiB) | *(no meaning for native)* | `11.73–13.41 ms` (med `12.04`) | `10.44–10.86 ms` (med `10.73`, stw `0.17–0.20 ms`) |
| Restore (1,024 pages) | *(no meaning for native)* | `31.69–32.75 ms` (med `32.60`, `background=true`) | `3.75–4.16 ms` (med `4.04`, `lazy`) |
| Loopback TCP 64 B RTT (p50) | `10.12–10.62 us` (p99 `18.39–29.43 us`) | `59.99–92.08 us` (p99 `323.32–409.30 us`) | `13.89–13.92 us` (p99 `29.73–34.59 us`) |
| Loopback TCP bulk (16 MiB) | `32,669–40,002 Mbps` (`3.36–4.11 ms`) | `509–2,052 Mbps` (`65.41–263.80 ms`) | `9,132–9,438 Mbps` (`14.22–14.70 ms`) |

What the 3-run spreads settle (`rvisor` vs `runsc`, zero overlap across all 3 runs):

- **Libc-shaped `getpid` (#515 adaptive spin + #350 syscall-site patching):** `rvisor` (`290.77–301.54 ns/call`, 3.7% spread) is now strictly faster than `runsc` (`399.13–422.59 ns/call`) in all 3 runs (~1.32–1.45x faster, ~100–130 ns lower). At `6edcb41` (pre-#515, patching on), `rvisor` measured `319.2–576.7 ns` (med `350.3 ns`) and overlapped `runsc` (`456.6–693.3 ns`); at `f5133cf` (pre-#350 and pre-#515, unpatched `getpid`), `rvisor` systrap was `1,942–2,414 ns`.
- **Unpatched `getpid`:** `rvisor` (`1,551–1,871 ns/call`) stays strictly faster than `runsc` (`2,177–2,262 ns/call`, ~1.16–1.46x).
- **Start-up (p50):** `rvisor` (`5.34–5.56 ms`) is 6.7–7.6x faster than `runsc` (`37.39–40.57 ms`).
- **Memory per sandbox (host PSS):** `rvisor` (`9.2–9.3 MiB`) is 5.1–5.7x lower than `runsc` (`47.4–52.4 MiB`).
- **Snapshot and Restore:** `rvisor` snapshot (`10.44–10.86 ms`, stop-the-world `0.17–0.20 ms`, down from `23.69–47.75 ms` / stw `8.0–12.6 ms` at `f5133cf`) is 1.08–1.28x faster than `runsc` (`11.73–13.41 ms`) with zero overlap, and `rvisor` lazy restore (`3.75–4.16 ms`) is 7.6–8.7x faster than `runsc` background restore (`31.69–32.75 ms`).
- **Loopback TCP:** `rvisor` p50 RTT (`13.89–13.92 us`) is 4.3–6.6x lower than `runsc` (`59.99–92.08 us`), and bulk throughput (`9,132–9,438 Mbps`) is 4.5–18.5x higher than `runsc` (`509–2,052 Mbps`).
- **Page fault (4 KiB anon):** `rvisor` (`2.47–2.66 us/4KiB`) is dramatically faster than at `f5133cf` (`14.83–248.15 us`) and `07a05b5` (`9.97–10.42 us`), and now sits within ~0.26–0.50 us (~1.12–1.23x) of `runsc` (`2.16–2.21 us/4KiB`), which remains the only row where `runsc` is faster.

Not run here / not verified on this machine:

- **arm64:** not run on this x86-64 host.
- **Bare-metal (non-nested) KVM:** not run here (`--rvisor-platforms` was left at default `auto` -> `systrap`, and `/dev/kvm` on this WSL2 host is nested).
- **Quiet dedicated host:** this is a shared WSL2 host (load average `6.12–6.31` on 32 threads during the runs); spreads are tight here except `runsc` TCP bulk (`509–2,052 Mbps`), so exact bulk ratios still need a quiet dedicated machine.

### 1. Three-Column Runtime Scoreboard — Freestanding Probe + `runsc` OCI Checkpoint/Restore (`35910e6`, 3 Back-to-Back Runs, Issue #140)

Command:

```bash
for i in 1 2 3; do
  echo "=== RUNTIME RUN $i ==="
  cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
done
```

Same freestanding zero-libc static x86-64 ELF probe binary (`noop`, `getpid` loop, anonymous `mmap` + 1024-page touch, `hold` idle footprint, and `snapshot 1024` dirtying 4 MiB = 1,024 guaranteed non-zero pages before checkpoint/restore) executed under `native` and `runsc` in the same invocation on the same shared host (note: Run 3 experienced a shared-host background compile contention spike on `runsc` checkpoint; full 3-run spread reported):

| Metric | `native` (host Linux 6.18.58) — 3-run range | `runsc` (`release-20261123.2`, `--platform=systrap`) — 3-run range | `rvisor` |
|---|---|---|---|
| Start-up (p50) | `0.21–0.32 ms` (median `0.24 ms`) | `34.32–54.19 ms` (median `37.66 ms`) | *(not supplied in this run; pass `--warden-bin target/release/rvisor-warden` once #217 + `--snapshot-roundtrip` land)* |
| Syscall (`getpid`, 200k iters) | `82.91–102.26 ns/call` (median `83.79 ns/call`) | `2,321.62–2,632.18 ns/call` (median `2,380.66 ns/call`) | *(not supplied)* |
| Page fault (4 KiB anon, 1024 pages) | `1.20–1.59 us/4KiB` (median `1.21 us/4KiB`) | `2.22–2.33 us/4KiB` (median `2.25 us/4KiB`, `mmap+fault=2.37–2.47`) | *(not supplied)* |
| Memory per sandbox (host PSS, full proc tree) | `20.00–24.00 KiB` (median `24.00 KiB`) | `30,876–48,129 KiB` (median `44,770 KiB`, `8 procs`) | *(not supplied)* |
| Snapshot (`1024` dirty pages = 4 MiB) | *(no meaning for native host process)* | **`14.13–592.64 ms` (median `15.99 ms`**, `ckpt=4,158 KiB`, unprivileged `unshare -Urm`) | *(not supplied; wired to `--snapshot-roundtrip` CLI)* |
| Restore (`--background=true`) | *(no meaning for native host process)* | **`36.54–49.99 ms` (median `45.61 ms`**, `background=true`, unprivileged `unshare -Urm`) | *(not supplied; wired to `--snapshot-roundtrip` CLI)* |

### 1a. Prior Freestanding 6-Syscall Static ELF Baseline (`8819dc8`, 3 Back-to-Back Runs, Issue #200)

Command:

```bash
for i in 1 2 3; do
  echo "=== RUNTIME RUN $i ==="
  cargo xtask bench runtime --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
done
```

Same `~9.8 KiB` freestanding zero-libc static x86-64 ELF probe binary (`noop`, `getpid` loop after 500-iter warmup, anonymous `mmap` + `volatile` 4 KiB page touch reporting both touch-only and `mmap+fault`, `hold` idle footprint) executed under `native` and `runsc` in the same invocation on the same host (uses only Gate-G1 syscalls so the exact same probe pattern runs under `rvisor-warden --run` on Linux `aarch64` CI and x86-64 once #172 / PR #187 lands):

| Metric | `native` (host Linux 6.18.58) — 3-run range | `runsc` (`release-20261123.2`, `--platform=systrap`) — 3-run range | `rvisor` |
|---|---|---|---|
| Start-up (p50) | `0.20–0.21 ms` (median `0.20 ms`) | `31.68–32.15 ms` (median `31.86 ms`, ~159× native) | *(empty on x86-64: pending x86-64 `rvisor-warden` #172 / PR #187; live on `aarch64` CI)* |
| Syscall (`getpid`, 200k iters) | `76.90–81.89 ns/call` (median `77.49 ns/call`) | `2,124.35–2,154.02 ns/call` (median `2,142.49 ns/call`, ~27.6× native) | *(empty on x86-64: pending #172)* |
| Page fault (4 KiB anon, 1024 pages) | `1.07–1.22 us/4KiB` (median `1.17 us/4KiB`, `mmap+fault=1.07–1.22`) | `2.04–2.14 us/4KiB` (median `2.09 us/4KiB`, `mmap+fault=2.17–2.26`) | *(empty on x86-64: pending #172)* |
| Memory per sandbox (host PSS, full proc tree) | `20.00 KiB` (all 3 runs; `1 proc`, `anon=12 KiB`, `rss=20 KiB`, `guest_rss=16 KiB`) | `44,454–49,922 KiB` (~43.4–48.8 MiB, median `48,790 KiB`, `8 procs`, `anon=12,816–13,696 KiB`, `rss=66,672–68,024 KiB`, `guest_rss=444–1,248 KiB`) | *(empty on x86-64: pending #172)* |
| Snapshot | *(no meaning for native host process)* | *(unavailable under rootless `runsc do`; requires full OCI bundle + checkpoint/restore)* | *(empty: pending warden snapshot CLI)* |
| Restore | *(no meaning for native host process)* | *(unavailable under rootless `runsc do`; requires full OCI bundle + checkpoint/restore)* | *(empty: pending warden restore CLI)* |

### 1b. Live Arm64 `rvisor-warden` Runtime Scoreboard (`0ce646b`, Single CI Run on `ubuntu-24.04-arm`)

Measured directly on a separate arm64 Linux host (GitHub Actions `ubuntu-24.04-arm`, `linux/aarch64`, 4 CPUs, CI run `46275996415`, commit `0ce646b`, `rustc 1.100.0`, `--release`, `rvisor-warden` `PtracePlatform`). **Never mixed with the x86-64 table above** (different machine/arch, and `runsc` is not installed on the runner):

Command:

```bash
cargo build --release --bin rvisor-warden
cargo xtask bench runtime \
  --startup-iters 3 \
  --syscall-iters 2000 \
  --pagefault-pages 64 \
  --warden-bin target/release/rvisor-warden
```

| Metric | `native` (`ubuntu-24.04-arm`, 4 CPUs) | `runsc` | `rvisor` (`rvisor-warden --run`, arm64 `PtracePlatform`) |
|---|---|---|---|
| Start-up (p50) | `0.31 ms` (`min=0.31, max=0.33`) | *(empty: `runsc` not found in PATH)* | **`3.64 ms`** (`min=3.59, max=3.92`) |
| Syscall (`getpid`, 2,000 iters) | `195.01 ns/call` | *(empty: `runsc` not found in PATH)* | `50,529.84 ns/call` (ptrace baseline; arm64 `SeccompTrapPlatform` tracked in PR #77) |
| Page fault (64 × 4 KiB anon) | `1.21 us/4KiB` (`mmap+fault=1.28`) | *(empty: `runsc` not found in PATH)* | `100.29 us/4KiB` (`mmap+fault=101.90`) |
| Memory per sandbox (host PSS) | `20.00 KiB` (`1 proc`, `anon=16 KiB`, `guest_rss=16 KiB`) | *(empty: `runsc` not found in PATH)* | **`3,465.00 KiB`** (~3.38 MiB; `2 procs`, `anon=1,608 KiB`, `rss=4,812 KiB`) |
| Snapshot | *(no meaning for native host process)* | *(empty: `runsc` not found in PATH)* | *(warden snapshot CLI not wired in `--run` mode)* |
| Restore | *(no meaning for native host process)* | *(empty: `runsc` not found in PATH)* | *(warden restore CLI not wired in `--run` mode)* |

### 1b-2. Arm64 `rvisor-warden` on `SeccompTrapPlatform` vs `PtracePlatform` (`2d65b9c`, 5 Alternating Runs, Docker VM)

Both backends come from the same `rvisor-warden` release binary. Each invocation selects one with `RVISOR_PLATFORM`, and the two alternated back to back in one container session at commit `2d65b9c` (`rustc 1.100.0`, `--release`, probe built by `cc` Debian `12.2.0`). Snapshot and restore use `rvisor-warden --run --snapshot-roundtrip` (#236). Machine: Apple M3 Pro host, Linux arm64 in Docker Desktop (`Linux 6.12.54-linuxkit aarch64`, 11 vCPUs, 7.7 GiB RAM, 4 KiB pages, `transparent_hugepage=always`, Docker default seccomp so `Seccomp_filters: 1`, no `runsc`). Other agents share the VM, and one other agent's `rvisor-dev` container was running just before the measurement started. **Never mixed with the tables above** (different machine).

Command (inside `rvisor-dev:arm64`, `CARGO_TARGET_DIR=target/linux-arm64`):

```bash
cargo build --release --bin rvisor-warden
for i in 1 2 3 4 5; do
  for p in systrap ptrace; do
    echo "=== RUN $i RVISOR_PLATFORM=$p ==="
    RVISOR_PLATFORM=$p cargo xtask bench runtime --startup-iters 5 --syscall-iters 20000 \
      --pagefault-pages 256 --warden-bin target/linux-arm64/release/rvisor-warden
  done
done
```

This loop selects the backend only at the commit it ran at. Since #251 the bench clears `RVISOR_PLATFORM` for the warden unless `--rvisor-platforms` is given, so from there on the same comparison is one invocation with `--rvisor-platforms systrap,ptrace`.

| Metric | `native` (all 10 runs) | `runsc` | `rvisor` `SeccompTrapPlatform` (5 runs) | `rvisor` `PtracePlatform` (5 runs) |
|---|---|---|---|---|
| Start-up (p50 per run) | `0.14–0.17 ms` | *(empty: `runsc` not installed in the VM)* | `6.97–8.09 ms` (median `7.33 ms`) | `7.05–7.95 ms` (median `7.70 ms`) |
| Syscall (`getpid`, 20,000 iters) | `193.19–195.08 ns/call` | *(empty)* | **`1,237.24–1,439.16 ns/call` (median `1,242.75`)** | `105,988.68–108,021.33 ns/call` (median `107,664.21`) |
| Page fault (256 × 4 KiB anon, touch) | `0.59–2.55 us/4KiB` | *(empty)* | **`7.19–7.72 us/4KiB` (median `7.41`)** | `156.83–164.60 us/4KiB` (median `158.75`) |
| Memory per sandbox (host PSS) | `12–16 KiB` | *(empty)* | `4,286–4,291 KiB` (`procs=2`) | `4,255 KiB` (all 5, `procs=2`) |
| Snapshot (256 dirty pages, p50 per run) | *(no meaning)* | *(empty)* | **`2.58–3.60 ms` (median `3.04`, `stw=0.34–0.40 ms`)** | `21.25–22.37 ms` (median `21.30`, `stw=19.04–19.25 ms`) |
| Restore (lazy, p50 per run) | *(no meaning)* | *(empty)* | `1.26–1.36 ms` (median `1.31`) | `1.07–1.37 ms` (median `1.16`) |

Decided from it: `SeccompTrapPlatform` is the arm64 `rvisor-warden` default (`RVISOR_PLATFORM` unset or `auto`). At the medians, `PtracePlatform` is `~87x` slower on syscalls, `~21x` slower on page faults and `~7x` slower to snapshot (its stop-the-world pause is `~19 ms` against `~0.4 ms`). In all three rows the two ranges are disjoint. Nothing is decided on start-up, memory or restore. Start-up and restore ranges overlap (on restore, `PtracePlatform` has the lower median). The memory difference is `34 KiB` (under 1%).

### 1b-3. Native Arm64 Three-Column Run — `native` | `runsc` | `rvisor-warden` on Both Backends (`ea8ca39`, 5 Alternating Runs, Rented Arm64 VM, Issue 14)

The first arm64 run of the warden end to end with all three columns from one machine. Run by the orchestrator, unattended, from a clean clone at commit `ea8ca395a45bd559183aaf92a7264b698c13eb1f` (the head of PR #269 before it merged `main` again; what `main` added to the warden after that, the process model and the dynamic loader among it, is not in this measurement). Machine: one rented native arm64 VM, 4 vCPUs (Arm Neoverse-V1), 16 GiB, network block storage, Ubuntu 24.04, `Linux 7.0.0-1018-aws aarch64`, not in a container, `Seccomp: 0` and `Seccomp_filters: 0`, nothing else running, unprivileged user. Toolchain: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` for `rvisor-warden` and `rvisor-bench`; the probe was built on the fly by the machine's `cc` (version not recorded). Comparator: `runsc version release-20261123.2` (`spec: 1.2.1`, gVisor's package repository for arm64), `--platform=systrap`. **Never mixed with the tables above or below** (different machines); every ratio in this section is between columns of this one run.

Command (verbatim from the request in issue 14):

```bash
uname -a; nproc; grep Seccomp /proc/self/status; runsc --version; rustc --version
git checkout origin/arm64-warden-systrap && git log --oneline -1
cargo build --release -p rvisor-warden
for i in 1 2 3 4 5; do
  for p in systrap ptrace; do
    echo "=== RUN $i RVISOR_PLATFORM=$p ==="
    RVISOR_PLATFORM=$p timeout 900 cargo xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden
  done
done
```

This loop selects the backend only at the commit it ran at. Since #251 the bench clears `RVISOR_PLATFORM` for the warden unless `--rvisor-platforms` is given, so from there on the same comparison is one invocation with `--rvisor-platforms systrap,ptrace`.

Each invocation measures `native` and `runsc` again next to one `rvisor` backend, so those two columns have 10 samples and each `rvisor` column has 5. Cells are the median with the range across runs in brackets; all 160 measurable cells of the 10 tables were measured (no failure; the only empty cells are the 20 native snapshot and restore cells, which have no meaning).

| Metric | `native` (10 runs) | `runsc` systrap (10 runs) | `rvisor` `SeccompTrapPlatform` (5 runs) | `rvisor` `PtracePlatform` (5 runs) |
|---|---|---|---|---|
| Start-up (p50 per run) | `0.275 ms` (`0.27–0.28`) | `30.42 ms` (`29.82–31.52`) | `4.01 ms` (`3.93–4.13`) | `3.89 ms` (`3.84–3.92`) |
| Syscall (`getpid`, 20,000 iters) | `217.88 ns/call` (`215.70–219.20`) | `3,793.81 ns/call` (`3,475.25–4,221.96`) | `2,457.27 ns/call` (`2,416.99–2,523.36`) | `30,593.20 ns/call` (`28,419.68–32,954.02`) |
| Page fault (256 × 4 KiB anon, touch) | `1.39 us/4KiB` (`1.38–1.48`) | `2.04 us/4KiB` (`1.90–3.81`) | `12.87 us/4KiB` (`12.63–13.03`) | `69.31 us/4KiB` (`46.39–72.13`) |
| Memory per sandbox (host PSS) | `16 KiB` (`12–16`, `procs=1`) | `43,447 KiB` (`43,294–43,996`, `procs=8`) | `4,149 KiB` (`4,149–4,153`, `procs=2`) | `4,125 KiB` (`4,121–4,125`, `procs=2`) |
| Snapshot (256 dirty pages, p50 per run) | *(no meaning for a native host process)* | `17.09 ms` (`16.52–18.47`, `ckpt=1080 KiB`) | `3.12 ms` (`3.11–3.19`, `stw=0.83–0.90 ms`, `data=1032 KiB`) | `7.67 ms` (`7.66–7.73`, `stw=5.35–5.40 ms`, `data=1032 KiB`) |
| Restore (p50 per run) | *(no meaning for a native host process)* | `31.56 ms` (`30.95–32.66`, background) | `1.98 ms` (`1.94–2.03`, lazy) | `1.79 ms` (`1.76–1.83`, lazy) |

What it decides (every range pair named here is disjoint across all runs):

- **`rvisor` on `SeccompTrapPlatform` against `runsc --platform=systrap`, arm64:** start-up `7.2–8.0x` faster, `getpid` `1.4–1.7x` faster, host PSS `10.4–10.6x` lower, snapshot `5.2–5.9x` faster, restore `15–17x` faster (lazy against `runsc`'s background restore). Anonymous page faults are `3.3–6.9x` slower (`12.6–13.0 us` against `1.9–3.8 us`), the one row where `rvisor` loses; the same row loses on x86-64 (§0a, issue 277), so it is not an arm64 platform artefact.
- **Arm64 default backend:** `SeccompTrapPlatform` stays the default on native hardware. `PtracePlatform` is `11–14x` slower per syscall, `3.6–5.7x` slower per page fault and `2.4–2.5x` slower to snapshot (stop-the-world `5.4 ms` against `0.8–0.9 ms`), and its syscalls are `6.7–9.5x` slower than `runsc`'s. `PtracePlatform` does start `0.01–0.29 ms` sooner, restore `0.11–0.27 ms` sooner and use `24–32 KiB` less; none of that outweighs the per-trap cost.
- **Not decided:** the size of the page-fault gap to `runsc` (its own range is 2x wide: the five invocations beside `RVISOR_PLATFORM=systrap` read `1.95–3.81 us`, the five beside `ptrace` `1.90–2.13 us`, same binary both times) and the `PtracePlatform` page-fault figure (one run at `46.39 us`, four at `66.92–72.13 us`).

Not measured in this run: more than one vCPU, a multi-process or dynamically linked guest (the probe is the freestanding 6-syscall static ELF), `runsc --platform=kvm` and an `rvisor` KVM column (no `/dev/kvm` on the VM, and no arm64 `KvmPlatform` yet).

### 1c. Historical Baseline — Prior glibc Static Probe (`1b90afc`)

Earlier 3-run baseline using the glibc 2.39 `-O2 -static` probe (~750 KiB binary, prior to Issue #200):

| Metric | `native` (host Linux 6.18.58) — 3-run range | `runsc` (`release-20261123.2`, `--platform=systrap`) — 3-run range | `rvisor` |
|---|---|---|---|
| Start-up (p50) | `0.37–0.38 ms` (median `0.38 ms`) | `34.30–35.39 ms` (median `34.44 ms`, ~91× native) | *(empty: `rvisor-warden` R8 not yet landed)* |
| Syscall (`getpid`, 200k iters) | `85.28–88.49 ns/call` (median `87.49 ns/call`) | `2,187.24–2,238.59 ns/call` (median `2,213.75 ns/call`, ~25× native) | *(empty: pending R8)* |
| Page fault (4 KiB anon, 1024 pages) | `1.16–1.32 us/4KiB` (median `1.22 us/4KiB`) | `2.19–2.30 us/4KiB` (median `2.26 us/4KiB`, ~1.85× native) | *(empty: pending R8)* |
| Memory per sandbox (host PSS, full proc tree) | `724–728 KiB` (`1 proc`, `anon=56–60 KiB`, `rss=732–736 KiB`, `guest_rss=728–732 KiB`) | `49,710–51,062 KiB` (~48.5–49.9 MiB, `8 procs`, `anon=12,992–13,448 KiB`, `rss=68,328–69,808 KiB`, `guest_rss=904–2,848 KiB`) | *(empty: pending R8)* |
| Snapshot | *(no meaning for native host process)* | *(unavailable under rootless `runsc do`; requires full OCI bundle + checkpoint/restore)* | *(empty: pending R8)* |
| Restore | *(no meaning for native host process)* | *(unavailable under rootless `runsc do`; requires full OCI bundle + checkpoint/restore)* | *(empty: pending R8)* |

### 2. Live Loopback Worker Join Scoreboard (`join --live`)

Command:

```bash
for i in 1 2 3; do
  echo "=== JOIN LIVE RUN $i ==="
  cargo xtask bench join --live
done
```

Spawns `rvisor-bench null-worker` as a real child process against an in-process ephemeral `127.0.0.1:0` control-plane mock speaking framed `rvisor-protocol` messages (`JoinRequest` -> `JoinResponse` -> `SpawnBatch` -> `SpawnAdmitReply::Admitted`):

| Metric | 3-run range | Median | Budget / Notes |
|---|---|---|---|
| `shell_to_first_accept` | `0.93–1.37 ms` | `1.03 ms` | Target `< 1,000 ms` (local loopback null-worker; excludes real membership/scheduler persistence & SSH transfer) |
| `start_and_host_probe` | `0.69–1.09 ms` | `0.73 ms` | Process spawn + probe + TCP connect + `JoinRequest` |
| `join_rpc_round_trip` | `0.04–0.04 ms` | `0.04 ms` | Single-RTT `JoinRequest` -> `JoinResponse` |
| `first_spawn_accept` | `0.20–0.26 ms` | `0.24 ms` | `SpawnBatch` push -> `SpawnAdmitReply::Admitted` |
| `shell_to_first_interactive` | *(pending)* | — | Requires real `rvisor-warden` cold-boot ready path (R8) |

### 3. Spot Worker Drain Simulation (`drain --sim --jobs 100`)

Command:

```bash
for i in 1 2 3; do
  echo "=== DRAIN SIM RUN $i ==="
  cargo xtask bench drain --sim --jobs 100
done
```

Drives `NullWorkerState` directly in-process across 100 spot jobs (34 `Move`, 33 `Stop`, 33 `Terminate`), verifying `DrainRequest` + per-job `TerminateRequest` -> `ExitReport` -> `ExitAck`:

| Metric | 3-run range | Notes |
|---|---|---|
| `unaccounted_jobs` | `0` (all 3 runs) | Primary invariant (`PASS`, `active_count() == 0 && pending_exits_count() == 0`) |
| `drain_p50_ms` / `p95` / `p99` / `max` | `0.000` / `0.001` / `0.002` / `0.004 ms` | Identical across all 3 runs |
| `total_drain_ms` | `0.036–0.037 ms` | In-memory protocol state machine only — **not** live warden snapshot/migration |

### 4. Remote Client to a Local Stack (`e2e/run_e2e.py --tier remote`, Issue 356): Same Host Only

The stack and the client ran on **one machine**: the client reached the API through the machine's own non-loopback address, so this measures the stack and the HTTP path, not a network. Nothing is decided from it; it is the reference the two-machine row will be read against.

- **Commit:** `fdb4c66` (PR 380's branch), two clean clones of it: one for the stack, one for the client (Python only, nothing built).
- **Toolchain and profile:** `rustc 1.100.0`, release (`cargo xtask local-stack --release`).
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores, 32 threads), 78 GiB RAM, Ubuntu 24.04.3 under WSL2 (kernel 6.18), Python 3.12.3; warden platform systrap (the default). Shared with other builds: load average 109-110 (1-minute) during all three runs.
- **Stack** (from its clone; 3 min 47 s from the command to the client file on this host, with the toolchain installed and the crate download cache warm):
  `cargo xtask local-stack --release --worker real --listen <non-loopback address of the host>:<free port> --api-key-file <path> --client-env <path>`
- **Client** (from the other clone, three runs back to back, `RVISOR_*` unset):
  `PYTHONDONTWRITEBYTECODE=1 timeout 600 python3 e2e/run_e2e.py --client-env <path> --tier remote --remote-iters 10`
- **What each column is:** `create_to_ready` is `POST /v1/sandboxes` with the server-side ready wait until the response says `running`; `terminate_to_exit` starts at the terminate call, after a 250 ms settle (issue 338), and ends when `GET /v1/sandboxes/<id>` shows an exit record: the SIGTERM, the guest's exit, the warden's teardown and the exit report through worker, scheduler and API; `get_rtt` is one `GET /v1/sandboxes/<id>` of a running sandbox. 10 sandboxes per run, 10 GETs each.

| Metric (ms) | run 1 p50 (min-max) | run 2 p50 (min-max) | run 3 p50 (min-max) | p50 spread across runs |
|---|---|---|---|---|
| `create_to_ready` | `65.70` (`54.69`-`962.88`) | `63.94` (`45.22`-`86.13`) | `91.08` (`66.07`-`128.42`) | `63.94`-`91.08` |
| `terminate_to_exit` | `57.15` (`49.94`-`410.58`) | `56.15` (`48.38`-`126.92`) | `74.23` (`50.65`-`268.39`) | `56.15`-`74.23` |
| `get_rtt` (n=100) | `0.334` (`0.156`-`8.818`) | `0.320` (`0.162`-`6.948`) | `0.347` (`0.195`-`4.802`) | `0.320`-`0.347` |
| exit codes | 10 × `0` | 10 × `0` | 10 × `0` | `sigterm_retries` 0 in every run |

**Two machines (x86-64 Linux stack, arm64 client):** *empty.* This host is behind WSL2's NAT, so no second machine can reach it, and no agent has a second machine. The row is asked of the orchestrator with the same two commands from a clean checkout of `main`.

Raw `remote_summary` lines (the `api_url` field shows the host's address; elided here):

```text
run 1 loadavg: 109.97 88.15 72.49
remote_summary={"api_url": "<elided>", "create_to_ready_ms": {"max": 962.879, "min": 54.687, "n": 10, "p50": 65.702}, "exit_codes": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "get_sandbox_rtt_ms": {"max": 8.818, "min": 0.156, "n": 100, "p50": 0.334}, "guest_output": "not readable through the API yet (issue 356): exit status only", "iterations": 10, "ok": true, "sigterm_retries": 0, "terminate_to_exit_ms": {"max": 410.58, "min": 49.941, "n": 10, "p50": 57.145}}
run 2 loadavg: 109.17 88.35 72.64
remote_summary={"api_url": "<elided>", "create_to_ready_ms": {"max": 86.126, "min": 45.224, "n": 10, "p50": 63.939}, "exit_codes": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "get_sandbox_rtt_ms": {"max": 6.948, "min": 0.162, "n": 100, "p50": 0.32}, "guest_output": "not readable through the API yet (issue 356): exit status only", "iterations": 10, "ok": true, "sigterm_retries": 0, "terminate_to_exit_ms": {"max": 126.915, "min": 48.382, "n": 10, "p50": 56.15}}
run 3 loadavg: 109.16 88.69 72.83
remote_summary={"api_url": "<elided>", "create_to_ready_ms": {"max": 128.415, "min": 66.073, "n": 10, "p50": 91.084}, "exit_codes": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "get_sandbox_rtt_ms": {"max": 4.802, "min": 0.195, "n": 100, "p50": 0.347}, "guest_output": "not readable through the API yet (issue 356): exit status only", "iterations": 10, "ok": true, "sigterm_retries": 0, "terminate_to_exit_ms": {"max": 268.385, "min": 50.654, "n": 10, "p50": 74.233}}
```

## Measurement & Design Decisions Settled

1. **Host-side process-tree PSS vs guest-only `/proc/self/status` `VmRSS`:** Measuring guest-only `VmRSS` reported `904–2,848 KiB` for `runsc` while hiding ~49–50 MiB of host sentry/gofer/systrap memory, whereas summing raw `VmRSS` across `runsc`'s 8 processes double-counted ~18.6 MiB of shared executable pages (`68,328–69,808 KiB`). Reading `/proc/<pid>/smaps_rollup` `Pss:` strictly for our spawned process tree reports the true proportional single-sandbox host footprint (`48.5–49.9 MiB` for `runsc` vs `724–728 KiB` native), while also reporting `RssAnon` (`~13.0–13.1 MiB` for `runsc` vs `56–60 KiB` native) to show marginal per-sandbox private RAM at density.
2. **Sub-millisecond child wait & accept polling:** A naive `1–2 ms` polling sleep quantized native `0.37–0.38 ms` startup latency and `0.93–1.03 ms` loopback join latency into multi-millisecond buckets. Using threaded stdout/stderr draining plus fast initial backoff (`yield_now()` -> `50 µs` -> `250 µs` -> `1 ms`) in both `run_cmd_capture` and `join --live`'s non-blocking mock listener eliminated both quantization error and shutdown/accept deadlocks.
3. **Always `--release` via `cargo xtask bench`:** Enforced in `crates/xtask` (PR #31) so every scoreboard measurement runs optimised code by default.
4. **Freestanding zero-libc multi-arch probe (Issue #200):** Switching `rvisor-bench runtime` from a `~750 KiB` glibc static probe to a `~9.8 KiB` freestanding zero-libc static ELF (`x86_64` + `aarch64`) using only Gate-G1 syscalls removed glibc CRT startup noise (dropping native start-up from `0.38 ms` -> `0.20 ms`, native PSS from `724 KiB` -> `20 KiB`, and `runsc` start-up from `34.44 ms` -> `31.86 ms`), enabled direct execution on Gate-G1 `rvisor-warden --run` (verified live on `Linux (arm64)` CI), and separated touch-only `page_fault_us` from `mmap+fault` in line with PR #195.
5. **Unprivileged `runsc` OCI checkpoint/restore via `unshare -Urm` (Issue #140):** `runsc release-20261123.2` explicitly rejects `--rootless` on `create`/`restore` (`Rootless mode not supported with "create"`), and `unshare -Ur` alone fails mount setup. Running standard OCI `runsc --platform=systrap --ignore-cgroups --network=none create/start/checkpoint/restore` inside a single unprivileged `unshare -Urm` user+mount namespace with file-redirected stdio (so daemonized sentry/gofer processes do not hold open parent pipe descriptors) and an `EXIT` trap (`runsc delete -force`) measures real `runsc` checkpoint (`15.99 ms` median for 1,024 guaranteed non-zero dirty pages = `4,158 KiB` checkpoint) and lazy background restore (`45.61 ms` median) with zero root privileges or host configuration changes.

6. **Arm64 `rvisor-warden` default backend:** `SeccompTrapPlatform` over `PtracePlatform`, from table 1b-2 (`1,243 ns` vs `107,664 ns` median `getpid`, `7.4 us` vs `158.8 us` median 4 KiB fault, `3.0 ms` vs `21.3 ms` median snapshot, 5 alternating runs each on one machine). Confirmed on native arm64 hardware by table 1b-3 (`2,457 ns` vs `30,593 ns` median `getpid`, `12.9 us` vs `69.3 us` median 4 KiB fault, `3.1 ms` vs `7.7 ms` median snapshot, 5 alternating runs each on one rented machine).

## Not Measured Here

- **Bare-metal KVM:** the `rvisor` kvm column in §0 is nested KVM under WSL2; the quiet rented VM in §0a has no `/dev/kvm`; bare metal is not available (issue 229).
- **KVM platform (`runsc --platform=kvm`):** This WSL2 host exposes `/dev/kvm` only via nested virtualisation, which yields unrealistic KVM exit timings.
- **Live control-plane join (`membership_commit`, `scheduler_push`) and live M5 spot drain:** Measured here against an in-process mock / `NullWorkerState`; live N1+N2+N3+N4 join and M5 C6 drain will be recorded once those daemons are wired end-to-end.
- **Native arm64 timings on this host:** This machine is x86-64; native arm64 runtime + live `rvisor-warden` numbers run directly on GitHub Actions `ubuntu-24.04-arm` CI (§1b), in a Docker VM on an Apple M3 Pro (§1b-2) and on a rented native arm64 VM with `runsc` (§1b-3).

## Verbatim Raw Output — Settled In-Sandbox Loopback TCP Scoreboard on `main` (Commit `d1fab880`)

Three back-to-back runs on `main` (`d1fab880`) with `cargo xtask bench runtime --rvisor-platforms systrap,kvm,ptrace --warden-bin target/release/rvisor-warden`. Cargo build/running lines on stderr are omitted.

```text
### run 1 loadavg: 12.20 5.21 3.67 2/1175 2988233
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.21 ms (min=0.20, max=0.25) | 38.63 ms (min=35.29, max=43.09) | 5.19 ms (min=4.91, max=5.87) | 43.58 ms (min=32.81, max=52.39) | 5.55 ms (min=5.15, max=5.89) |
| Syscall (`getpid`) | 81.28 ns/call | 2183.40 ns/call | 1710.20 ns/call | 6677.69 ns/call | 18217.22 ns/call |
| Syscall (`getpid`, libc-shaped site) | 80.92 ns/call | 412.29 ns/call | 293.42 ns/call | 6701.67 ns/call | 18690.77 ns/call |
| Page fault (4 KiB anon) | 1.15 us/4KiB (mmap+fault=1.15 us/4KiB) | 2.21 us/4KiB (mmap+fault=2.35 us/4KiB) | 2.42 us/4KiB (mmap+fault=2.42 us/4KiB) | 8.45 us/4KiB (mmap+fault=8.47 us/4KiB) | 3.54 us/4KiB (mmap+fault=3.61 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 51582.00 KiB (procs=8, anon=15536 KiB, rss=69784 KiB, guest_rss=1132 KiB) | 8703.00 KiB (procs=2, anon=3284 KiB, rss=10472 KiB, guest_rss=0 KiB) | 8507.00 KiB (procs=1, anon=3304 KiB, rss=10272 KiB, guest_rss=0 KiB) | 8562.00 KiB (procs=2, anon=3304 KiB, rss=10332 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 13.10 ms (min=12.33, max=16.31, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.29 ms (min=10.19, max=10.52, pages=1024, stw=0.20 ms, data=4120 KiB) | 11.46 ms (min=11.05, max=11.52, pages=1024, stw=0.07 ms, data=4120 KiB) | 11.81 ms (min=10.77, max=12.03, pages=1024, stw=0.74 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 33.06 ms (min=31.45, max=34.50, background=true, unshare -Urm) | 3.88 ms (min=3.71, max=4.09, lazy) | 3.40 ms (min=3.22, max=3.83, lazy) | 4.17 ms (min=4.07, max=4.22, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 10.38 us (p99=24.56 us, n=1000) | 77.92 us (p99=278.50 us, n=1000) | 14.07 us (p99=30.36 us, n=1000) | 51.39 us (p99=80.47 us, n=1000) | 164.37 us (p99=274.96 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 27333.86 Mbps (4.91 ms) | 1989.50 Mbps (67.46 ms) | 8996.23 Mbps (14.92 ms) | 4911.08 Mbps (27.33 ms) | 2058.32 Mbps (65.21 ms) |
exit=0
### run 2 loadavg: 9.33 5.00 3.64 4/1096 2990300
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.22 ms (min=0.20, max=0.25) | 38.70 ms (min=37.51, max=39.96) | 5.78 ms (min=5.31, max=6.47) | 52.23 ms (min=32.77, max=59.78) | 5.29 ms (min=4.77, max=5.71) |
| Syscall (`getpid`) | 80.31 ns/call | 2212.67 ns/call | 1756.30 ns/call | 6706.52 ns/call | 18332.87 ns/call |
| Syscall (`getpid`, libc-shaped site) | 82.95 ns/call | 408.09 ns/call | 281.86 ns/call | 6666.57 ns/call | 18293.96 ns/call |
| Page fault (4 KiB anon) | 1.56 us/4KiB (mmap+fault=1.56 us/4KiB) | 2.47 us/4KiB (mmap+fault=2.61 us/4KiB) | 3.31 us/4KiB (mmap+fault=3.32 us/4KiB) | 8.59 us/4KiB (mmap+fault=8.61 us/4KiB) | 2.87 us/4KiB (mmap+fault=2.93 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 52238.00 KiB (procs=8, anon=15688 KiB, rss=70544 KiB, guest_rss=156 KiB) | 8759.00 KiB (procs=2, anon=3280 KiB, rss=10528 KiB, guest_rss=0 KiB) | 8731.00 KiB (procs=1, anon=3308 KiB, rss=10496 KiB, guest_rss=0 KiB) | 8790.00 KiB (procs=2, anon=3308 KiB, rss=10568 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 12.33 ms (min=11.95, max=14.35, pages=1024, ckpt=4158 KiB, unshare -Urm) | 9.20 ms (min=8.81, max=10.39, pages=1024, stw=0.18 ms, data=4120 KiB) | 11.07 ms (min=10.82, max=11.16, pages=1024, stw=0.07 ms, data=4120 KiB) | 11.44 ms (min=11.15, max=11.99, pages=1024, stw=0.65 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 32.20 ms (min=31.98, max=46.68, background=true, unshare -Urm) | 4.34 ms (min=3.71, max=4.92, lazy) | 3.59 ms (min=3.56, max=3.66, lazy) | 4.05 ms (min=3.72, max=4.57, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 10.51 us (p99=22.63 us, n=1000) | 87.25 us (p99=339.59 us, n=1000) | 13.98 us (p99=26.97 us, n=1000) | 50.63 us (p99=83.00 us, n=1000) | 161.37 us (p99=249.63 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 34812.96 Mbps (3.86 ms) | 515.24 Mbps (260.50 ms) | 9003.29 Mbps (14.91 ms) | 4235.45 Mbps (31.69 ms) | 2096.16 Mbps (64.03 ms) |
exit=0
### run 3 loadavg: 8.53 4.97 3.64 2/1105 2992159
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.21 ms (min=0.20, max=0.24) | 51.57 ms (min=38.68, max=101.31) | 9.36 ms (min=7.67, max=16.19) | 73.95 ms (min=59.59, max=94.80) | 7.29 ms (min=6.38, max=8.22) |
| Syscall (`getpid`) | 81.58 ns/call | 3798.70 ns/call | 2335.87 ns/call | 8035.04 ns/call | 14924.37 ns/call |
| Syscall (`getpid`, libc-shaped site) | 81.58 ns/call | 1070.00 ns/call | 1377.65 ns/call | 8787.95 ns/call | 17892.30 ns/call |
| Page fault (4 KiB anon) | 1.21 us/4KiB (mmap+fault=1.21 us/4KiB) | 2.95 us/4KiB (mmap+fault=2.99 us/4KiB) | 3.96 us/4KiB (mmap+fault=4.01 us/4KiB) | 13.72 us/4KiB (mmap+fault=13.77 us/4KiB) | 3.14 us/4KiB (mmap+fault=3.20 us/4KiB) |
| Memory per sandbox (host PSS) | 28.00 KiB (procs=1, anon=16 KiB, rss=28 KiB, guest_rss=24 KiB) | 51827.00 KiB (procs=8, anon=15844 KiB, rss=70036 KiB, guest_rss=1352 KiB) | 8823.00 KiB (procs=2, anon=3280 KiB, rss=10628 KiB, guest_rss=0 KiB) | 8658.00 KiB (procs=1, anon=3308 KiB, rss=10460 KiB, guest_rss=0 KiB) | 8753.00 KiB (procs=2, anon=3304 KiB, rss=10540 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 18.13 ms (min=16.78, max=25.30, pages=1024, ckpt=4158 KiB, unshare -Urm) | 16.79 ms (min=15.34, max=18.98, pages=1024, stw=1.07 ms, data=4120 KiB) | 15.27 ms (min=14.18, max=16.94, pages=1024, stw=0.13 ms, data=4120 KiB) | 12.93 ms (min=11.71, max=13.15, pages=1024, stw=0.83 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 52.70 ms (min=50.48, max=74.10, background=true, unshare -Urm) | 6.45 ms (min=5.77, max=6.98, lazy) | 6.05 ms (min=4.40, max=9.16, lazy) | 4.99 ms (min=4.66, max=5.26, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 10.32 us (p99=24.67 us, n=1000) | 51.91 us (p99=722.63 us, n=1000) | 25.27 us (p99=846.01 us, n=1000) | 72.68 us (p99=133.77 us, n=1000) | 179.56 us (p99=337.43 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 31484.80 Mbps (4.26 ms) | 1588.46 Mbps (84.50 ms) | 3244.03 Mbps (41.37 ms) | 3016.51 Mbps (44.49 ms) | 1928.72 Mbps (69.59 ms) |
exit=0
```

## Verbatim Raw Output — In-Sandbox Loopback TCP Rows (Commit `2274b13`)

Three runs with the warden on `main`, then the extra interim run with PR #265's warden (`481eb9d`). Build warnings on stderr are omitted.

```text
### run 1 loadavg: 17.53 22.97 24.10 3/959 1169293
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.23 ms (min=0.22, max=0.28) | 43.40 ms (min=39.18, max=50.10) | 3.65 ms (min=3.46, max=3.79) | 43.76 ms (min=27.04, max=56.40) | 3.76 ms (min=3.53, max=4.05) |
| Syscall (`getpid`) | 87.20 ns/call | 2557.02 ns/call | 1669.75 ns/call | 8452.61 ns/call | 21607.09 ns/call |
| Page fault (4 KiB anon) | 1.27 us/4KiB (mmap+fault=1.27 us/4KiB) | 2.30 us/4KiB (mmap+fault=2.46 us/4KiB) | 3.39 us/4KiB (mmap+fault=3.40 us/4KiB) | 10.29 us/4KiB (mmap+fault=10.32 us/4KiB) | 3.05 us/4KiB (mmap+fault=3.13 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 49946.00 KiB (procs=8, anon=14084 KiB, rss=68212 KiB, guest_rss=1692 KiB) | 4485.00 KiB (procs=2, anon=1640 KiB, rss=6268 KiB) | 4505.00 KiB (procs=1, anon=1688 KiB, rss=6284 KiB) | 4540.00 KiB (procs=2, anon=1636 KiB, rss=6332 KiB) |
| Snapshot | (no meaning for native host process) | 16.39 ms (min=15.81, max=20.17, pages=1024, ckpt=4158 KiB, unshare -Urm) | 13.97 ms (min=13.27, max=17.52, pages=1024, stw=0.28 ms, data=4120 KiB) | 10.91 ms (min=10.13, max=11.79, pages=1024, stw=0.15 ms, data=4120 KiB) | 12.72 ms (min=11.47, max=13.42, pages=1024, stw=0.81 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 40.06 ms (min=39.51, max=42.00, background=true, unshare -Urm) | 2.35 ms (min=1.87, max=3.77, lazy) | 2.70 ms (min=2.56, max=2.72, lazy) | 1.84 ms (min=1.68, max=2.00, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 11.21 us (p99=29.23 us, n=1000) | 107.03 us (p99=477.76 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 17215.56 Mbps (7.80 ms) | 1842.72 Mbps (72.84 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
exit=0
### run 2 loadavg: 16.84 22.64 23.98 9/986 1171894
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.23 ms (min=0.22, max=0.38) | 49.99 ms (min=44.01, max=53.40) | 4.33 ms (min=4.02, max=5.34) | 48.31 ms (min=39.85, max=103.81) | 4.98 ms (min=4.68, max=5.37) |
| Syscall (`getpid`) | 90.83 ns/call | 2764.18 ns/call | 1642.80 ns/call | 12445.73 ns/call | 19043.82 ns/call |
| Page fault (4 KiB anon) | 1.27 us/4KiB (mmap+fault=1.27 us/4KiB) | 2.39 us/4KiB (mmap+fault=2.58 us/4KiB) | 2.64 us/4KiB (mmap+fault=2.65 us/4KiB) | 15.01 us/4KiB (mmap+fault=15.04 us/4KiB) | 3.81 us/4KiB (mmap+fault=3.92 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 49932.00 KiB (procs=8, anon=14076 KiB, rss=67936 KiB, guest_rss=1128 KiB) | 4467.00 KiB (procs=2, anon=1640 KiB, rss=6260 KiB) | 4545.00 KiB (procs=1, anon=1688 KiB, rss=6344 KiB) | 4486.00 KiB (procs=2, anon=1640 KiB, rss=6240 KiB) |
| Snapshot | (no meaning for native host process) | 17.90 ms (min=17.35, max=20.84, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.89 ms (min=10.86, max=11.02, pages=1024, stw=0.27 ms, data=4120 KiB) | 13.27 ms (min=11.38, max=13.82, pages=1024, stw=0.19 ms, data=4120 KiB) | 14.98 ms (min=14.04, max=15.65, pages=1024, stw=1.00 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 42.99 ms (min=39.72, max=44.13, background=true, unshare -Urm) | 1.94 ms (min=1.71, max=1.97, lazy) | 2.90 ms (min=2.63, max=3.83, lazy) | 2.09 ms (min=1.83, max=2.20, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 11.62 us (p99=36.93 us, n=1000) | 111.81 us (p99=565.38 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 28676.36 Mbps (4.68 ms) | 474.90 Mbps (282.62 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
exit=0
### run 3 loadavg: 18.88 22.81 24.02 14/1003 1176836
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.25 ms (min=0.22, max=0.37) | 46.53 ms (min=44.27, max=49.88) | 4.56 ms (min=4.13, max=5.93) | 44.09 ms (min=28.17, max=52.36) | 4.59 ms (min=4.39, max=4.71) |
| Syscall (`getpid`) | 91.80 ns/call | 3329.57 ns/call | 2063.14 ns/call | 9160.51 ns/call | 23168.80 ns/call |
| Page fault (4 KiB anon) | 1.30 us/4KiB (mmap+fault=1.30 us/4KiB) | 2.43 us/4KiB (mmap+fault=2.62 us/4KiB) | 3.16 us/4KiB (mmap+fault=3.17 us/4KiB) | 11.11 us/4KiB (mmap+fault=11.14 us/4KiB) | 3.26 us/4KiB (mmap+fault=3.40 us/4KiB) |
| Memory per sandbox (host PSS) | 28.00 KiB (procs=1, anon=16 KiB, rss=28 KiB, guest_rss=24 KiB) | 50632.00 KiB (procs=8, anon=14080 KiB, rss=68620 KiB, guest_rss=612 KiB) | 4546.00 KiB (procs=2, anon=1640 KiB, rss=6344 KiB) | 4520.00 KiB (procs=1, anon=1692 KiB, rss=6316 KiB) | 4553.00 KiB (procs=2, anon=1644 KiB, rss=6344 KiB) |
| Snapshot | (no meaning for native host process) | 15.69 ms (min=14.64, max=18.05, pages=1024, ckpt=4158 KiB, unshare -Urm) | 12.11 ms (min=11.75, max=14.42, pages=1024, stw=0.39 ms, data=4120 KiB) | 19.97 ms (min=13.87, max=30.32, pages=1024, stw=0.16 ms, data=4120 KiB) | 17.11 ms (min=15.80, max=18.22, pages=1024, stw=0.93 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 42.95 ms (min=40.57, max=44.03, background=true, unshare -Urm) | 2.18 ms (min=1.89, max=2.60, lazy) | 4.53 ms (min=4.36, max=4.99, lazy) | 2.00 ms (min=1.73, max=3.71, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 13.27 us (p99=84.03 us, n=1000) | 134.09 us (p99=647.82 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 13949.69 Mbps (9.62 ms) | 1644.25 Mbps (81.63 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
exit=0
### extra run (warden from PR #265 head 481eb9d, not on main)
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.26 ms (min=0.23, max=0.38) | 40.48 ms (min=39.51, max=41.58) | 6.88 ms (min=5.96, max=7.42) | 52.07 ms (min=31.48, max=64.46) | 7.81 ms (min=7.44, max=8.74) |
| Syscall (`getpid`) | 87.63 ns/call | 2846.32 ns/call | 1910.96 ns/call | 9499.95 ns/call | 20640.58 ns/call |
| Page fault (4 KiB anon) | 1.32 us/4KiB (mmap+fault=1.32 us/4KiB) | 2.51 us/4KiB (mmap+fault=2.71 us/4KiB) | 3.19 us/4KiB (mmap+fault=3.20 us/4KiB) | 11.01 us/4KiB (mmap+fault=11.04 us/4KiB) | 3.20 us/4KiB (mmap+fault=3.29 us/4KiB) |
| Memory per sandbox (host PSS) | 28.00 KiB (procs=1, anon=16 KiB, rss=28 KiB, guest_rss=24 KiB) | 50661.00 KiB (procs=8, anon=14288 KiB, rss=69120 KiB, guest_rss=108 KiB) | 7874.00 KiB (procs=2, anon=3688 KiB, rss=9672 KiB) | 7900.00 KiB (procs=1, anon=3732 KiB, rss=9696 KiB) | 7689.00 KiB (procs=2, anon=3688 KiB, rss=9488 KiB) |
| Snapshot | (no meaning for native host process) | 17.84 ms (min=17.33, max=40.90, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.12 ms (min=11.10, max=12.66, pages=1024, stw=0.30 ms, data=4120 KiB) | 18.45 ms (min=16.65, max=29.97, pages=1024, stw=0.16 ms, data=4120 KiB) | 25.16 ms (min=15.61, max=26.77, pages=1024, stw=1.06 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 43.90 ms (min=40.12, max=50.68, background=true, unshare -Urm) | 3.20 ms (min=3.05, max=3.77, lazy) | 5.15 ms (min=3.70, max=8.96, lazy) | 3.60 ms (min=2.60, max=5.57, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 11.32 us (p99=33.18 us, n=1000) | 114.60 us (p99=568.58 us, n=1000) | 16.68 us (p99=46.04 us, n=1000) | 67.50 us (p99=116.53 us, n=1000) | 232.80 us (p99=334.85 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 26975.74 Mbps (4.98 ms) | 1665.00 Mbps (80.61 ms) | 6235.90 Mbps (21.52 ms) | 2989.71 Mbps (44.89 ms) | 1532.99 Mbps (87.55 ms) |
exit=0
```

One check run at `71c6aad` (merged with `main` `e243abb`), same command, on a host at load average 100. Not part of the ranges in §0b.

```text
### check run loadavg: 100.25 90.33 61.65 151/1456 3349170
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
| Start-up (p50) | 0.33 ms (min=0.30, max=0.50) | 77.48 ms (min=59.88, max=256.91) | 27.58 ms (min=13.97, max=34.95) | 70.46 ms (min=51.36, max=102.59) | 13.12 ms (min=7.97, max=18.09) |
| Syscall (`getpid`) | 111.33 ns/call | 14605.28 ns/call | 6887.98 ns/call | 21329.52 ns/call | 25391.96 ns/call |
| Page fault (4 KiB anon) | 1.38 us/4KiB (mmap+fault=1.38 us/4KiB) | 8.97 us/4KiB (mmap+fault=9.01 us/4KiB) | 5.09 us/4KiB (mmap+fault=5.10 us/4KiB) | 27.73 us/4KiB (mmap+fault=27.78 us/4KiB) | 3.65 us/4KiB (mmap+fault=3.69 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 31965.00 KiB (procs=8, anon=13944 KiB, rss=67436 KiB, guest_rss=1520 KiB) | 5123.00 KiB (procs=2, anon=1776 KiB, rss=6884 KiB) | 5132.00 KiB (procs=1, anon=1792 KiB, rss=6936 KiB) | 5043.00 KiB (procs=2, anon=1744 KiB, rss=6844 KiB) |
| Snapshot | (no meaning for native host process) | 88.19 ms (min=63.82, max=320.80, pages=1024, ckpt=4158 KiB, unshare -Urm) | 67.09 ms (min=28.07, max=207.26, pages=1024, stw=1.08 ms, data=4120 KiB) | 105.36 ms (min=40.55, max=3209.04, pages=1024, stw=0.11 ms, data=4120 KiB) | 36.59 ms (min=27.56, max=83.89, pages=1024, stw=0.55 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 163.95 ms (min=135.05, max=188.50, background=true, unshare -Urm) | 17.98 ms (min=4.11, max=43.36, lazy) | 238.60 ms (min=2.26, max=857.49, lazy) | 8.95 ms (min=2.94, max=10.04, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 12.74 us (p99=42.00 us, n=1000) | 367.27 us (p99=1148.95 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 20710.99 Mbps (6.48 ms) | 1069.36 Mbps (125.51 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
exit=0
```

## Verbatim Raw Output — Quiet Rented x86-64 Machine (Commit `07a05b5`, Issue 272)

```text
### run 1
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (8 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=ptrace) | rvisor (RVISOR_PLATFORM=kvm) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.09 ms (min=0.09, max=0.14) | 27.29 ms (min=24.06, max=52.71) | 2.64 ms (min=2.50, max=2.83) | 2.46 ms (min=2.37, max=2.49) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Syscall (`getpid`) | 86.12 ns/call | 3377.65 ns/call | 1743.92 ns/call | 10786.88 ns/call | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Page fault (4 KiB anon) | 1.24 us/4KiB (mmap+fault=1.24 us/4KiB) | 1.65 us/4KiB (mmap+fault=1.70 us/4KiB) | 10.35 us/4KiB (mmap+fault=10.37 us/4KiB) | 118.03 us/4KiB (mmap+fault=118.08 us/4KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 47250.00 KiB (procs=8, anon=11124 KiB, rss=65492 KiB, guest_rss=600 KiB) | 4882.00 KiB (procs=2, anon=1636 KiB, rss=6624 KiB) | 4834.00 KiB (procs=2, anon=1636 KiB, rss=6572 KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Snapshot | (no meaning for native host process) | 52.75 ms (min=39.78, max=208.64, pages=1024, ckpt=4159 KiB, unshare -Urm) | 7.69 ms (min=7.39, max=8.01, pages=1024, stw=1.46 ms, data=4112 KiB) | 15.12 ms (min=14.43, max=17.69, pages=1024, stw=8.54 ms, data=4112 KiB) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
| Restore | (no meaning for native host process) | 30.19 ms (min=28.34, max=34.89, background=true, unshare -Urm) | 1.66 ms (min=1.60, max=1.89, lazy) | 1.55 ms (min=1.46, max=1.64, lazy) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
### run 2
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (8 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=ptrace) | rvisor (RVISOR_PLATFORM=kvm) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.09 ms (min=0.08, max=0.14) | 19.89 ms (min=19.53, max=20.64) | 2.60 ms (min=2.50, max=2.77) | 2.48 ms (min=2.36, max=2.58) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Syscall (`getpid`) | 86.46 ns/call | 3431.36 ns/call | 1807.62 ns/call | 10977.94 ns/call | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Page fault (4 KiB anon) | 1.18 us/4KiB (mmap+fault=1.18 us/4KiB) | 1.52 us/4KiB (mmap+fault=1.56 us/4KiB) | 10.42 us/4KiB (mmap+fault=10.44 us/4KiB) | 137.22 us/4KiB (mmap+fault=137.26 us/4KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 47184.00 KiB (procs=8, anon=11504 KiB, rss=65420 KiB, guest_rss=228 KiB) | 4797.00 KiB (procs=2, anon=1636 KiB, rss=6536 KiB) | 4770.00 KiB (procs=2, anon=1636 KiB, rss=6508 KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Snapshot | (no meaning for native host process) | 11.29 ms (min=10.96, max=12.35, pages=1024, ckpt=4159 KiB, unshare -Urm) | 7.59 ms (min=7.31, max=8.05, pages=1024, stw=1.48 ms, data=4112 KiB) | 17.36 ms (min=15.17, max=17.51, pages=1024, stw=8.67 ms, data=4112 KiB) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
| Restore | (no meaning for native host process) | 20.99 ms (min=20.64, max=22.02, background=true, unshare -Urm) | 1.56 ms (min=1.54, max=1.60, lazy) | 1.50 ms (min=1.35, max=1.56, lazy) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
### run 3
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (8 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=ptrace) | rvisor (RVISOR_PLATFORM=kvm) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.09 ms (min=0.08, max=0.26) | 18.77 ms (min=18.14, max=19.81) | 2.60 ms (min=2.49, max=2.77) | 2.48 ms (min=2.26, max=2.57) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Syscall (`getpid`) | 85.39 ns/call | 3502.33 ns/call | 1796.46 ns/call | 11104.78 ns/call | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Page fault (4 KiB anon) | 0.96 us/4KiB (mmap+fault=0.96 us/4KiB) | 1.49 us/4KiB (mmap+fault=1.53 us/4KiB) | 9.97 us/4KiB (mmap+fault=9.99 us/4KiB) | 35.97 us/4KiB (mmap+fault=36.02 us/4KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=8 KiB, rss=16 KiB, guest_rss=12 KiB) | 47592.00 KiB (procs=8, anon=11464 KiB, rss=65964 KiB, guest_rss=1496 KiB) | 4866.00 KiB (procs=2, anon=1636 KiB, rss=6608 KiB) | 4786.00 KiB (procs=2, anon=1636 KiB, rss=6524 KiB) | (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported) |
| Snapshot | (no meaning for native host process) | 10.88 ms (min=10.68, max=11.03, pages=1024, ckpt=4159 KiB, unshare -Urm) | 7.80 ms (min=7.48, max=7.98, pages=1024, stw=1.41 ms, data=4112 KiB) | 17.66 ms (min=14.81, max=18.43, pages=1024, stw=8.28 ms, data=4112 KiB) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
| Restore | (no meaning for native host process) | 20.74 ms (min=20.70, max=21.16, background=true, unshare -Urm) | 1.45 ms (min=1.40, max=1.78, lazy) | 1.61 ms (min=1.45, max=1.74, lazy) | (warden snapshot CLI unavailable (exited with exit status: 1: rvisor-warden: platform error: platform operation unsupported)) |
```

## Verbatim Raw Output — First x86-64 `rvisor` Column, Platform Matrix (Commit `f5133cf`)

```text
### run 1 loadavg: 30.13 52.53 36.43 22/1190 464616
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.36 ms (min=0.32, max=0.46) | 106.31 ms (min=52.35, max=1510.59) | 4.84 ms (min=4.05, max=5.28) | 56.12 ms (min=43.87, max=71.32) | 6.81 ms (min=5.28, max=11.86) |
| Syscall (`getpid`) | 114.27 ns/call | 11823.06 ns/call | 1941.91 ns/call | 13428.09 ns/call | 22722.93 ns/call |
| Page fault (4 KiB anon) | 1.72 us/4KiB (mmap+fault=1.73 us/4KiB) | 2.90 us/4KiB (mmap+fault=3.09 us/4KiB) | 24.16 us/4KiB (mmap+fault=24.17 us/4KiB) | 40.91 us/4KiB (mmap+fault=40.95 us/4KiB) | 108.25 us/4KiB (mmap+fault=108.29 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 25513.00 KiB (procs=8, anon=13256 KiB, rss=67004 KiB, guest_rss=108 KiB) | 4716.00 KiB (procs=2, anon=1640 KiB, rss=6512 KiB) | 4444.00 KiB (procs=1, anon=1688 KiB, rss=6244 KiB) | 4566.00 KiB (procs=2, anon=1636 KiB, rss=6328 KiB) |
| Snapshot | (no meaning for native host process) | 17.19 ms (min=17.13, max=19.21, pages=1024, ckpt=4158 KiB, unshare -Urm) | 34.98 ms (min=30.61, max=37.32, pages=1024, stw=8.03 ms, data=4116 KiB) | 28.18 ms (min=19.38, max=30.20, pages=1024, stw=0.56 ms, data=4116 KiB) | 59.26 ms (min=44.44, max=89.17, pages=1024, stw=38.10 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 48.03 ms (min=46.90, max=52.61, background=true, unshare -Urm) | 3.26 ms (min=2.46, max=3.38, lazy) | 3.79 ms (min=3.77, max=5.29, lazy) | 2.55 ms (min=2.34, max=2.99, lazy) |
### run 2 loadavg: 30.94 51.25 36.35 37/1340 484608
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.35 ms (min=0.27, max=0.39) | 59.15 ms (min=47.23, max=63.79) | 6.09 ms (min=5.24, max=8.34) | 47.49 ms (min=39.28, max=63.27) | 4.40 ms (min=4.18, max=4.72) |
| Syscall (`getpid`) | 95.31 ns/call | 3572.71 ns/call | 2200.86 ns/call | 9672.03 ns/call | 14998.56 ns/call |
| Page fault (4 KiB anon) | 1.19 us/4KiB (mmap+fault=1.19 us/4KiB) | 2.51 us/4KiB (mmap+fault=2.73 us/4KiB) | 14.83 us/4KiB (mmap+fault=14.84 us/4KiB) | 23.80 us/4KiB (mmap+fault=23.83 us/4KiB) | 43.83 us/4KiB (mmap+fault=43.86 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 25342.00 KiB (procs=8, anon=13276 KiB, rss=67204 KiB, guest_rss=1912 KiB) | 4715.00 KiB (procs=2, anon=1640 KiB, rss=6512 KiB) | 4565.00 KiB (procs=1, anon=1688 KiB, rss=6360 KiB) | 4396.00 KiB (procs=2, anon=1640 KiB, rss=6192 KiB) |
| Snapshot | (no meaning for native host process) | 15.07 ms (min=15.04, max=16.37, pages=1024, ckpt=4158 KiB, unshare -Urm) | 23.69 ms (min=17.46, max=30.53, pages=1024, stw=8.77 ms, data=4116 KiB) | 10.95 ms (min=10.85, max=13.88, pages=1024, stw=0.29 ms, data=4116 KiB) | 59.19 ms (min=48.14, max=96.60, pages=1024, stw=43.84 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 42.99 ms (min=42.57, max=50.19, background=true, unshare -Urm) | 2.62 ms (min=2.17, max=4.60, lazy) | 2.90 ms (min=2.85, max=13.07, lazy) | 2.53 ms (min=2.18, max=2.98, lazy) |
### run 3 loadavg: 32.94 50.98 36.42 31/1304 494076
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.34 ms (min=0.27, max=0.37) | 60.93 ms (min=54.07, max=92.58) | 5.98 ms (min=5.22, max=6.58) | 72.35 ms (min=51.27, max=115.56) | 5.13 ms (min=4.85, max=5.29) |
| Syscall (`getpid`) | 111.54 ns/call | 5652.16 ns/call | 2413.80 ns/call | 13646.11 ns/call | 22843.84 ns/call |
| Page fault (4 KiB anon) | 1.48 us/4KiB (mmap+fault=1.48 us/4KiB) | 3.25 us/4KiB (mmap+fault=3.43 us/4KiB) | 248.15 us/4KiB (mmap+fault=248.38 us/4KiB) | 33.61 us/4KiB (mmap+fault=33.63 us/4KiB) | 136.78 us/4KiB (mmap+fault=136.81 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50705.00 KiB (procs=8, anon=14408 KiB, rss=69228 KiB, guest_rss=440 KiB) | 4514.00 KiB (procs=2, anon=1640 KiB, rss=6312 KiB) | 4541.00 KiB (procs=1, anon=1688 KiB, rss=6340 KiB) | 4485.00 KiB (procs=2, anon=1640 KiB, rss=6276 KiB) |
| Snapshot | (no meaning for native host process) | 29.14 ms (min=18.65, max=39.11, pages=1024, ckpt=4158 KiB, unshare -Urm) | 47.75 ms (min=29.78, max=55.21, pages=1024, stw=12.56 ms, data=4116 KiB) | 14.06 ms (min=12.57, max=21.26, pages=1024, stw=0.38 ms, data=4116 KiB) | 105.16 ms (min=93.13, max=145.45, pages=1024, stw=92.89 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 54.45 ms (min=50.35, max=62.94, background=true, unshare -Urm) | 4.88 ms (min=2.72, max=5.17, lazy) | 2.72 ms (min=2.70, max=3.17, lazy) | 1.88 ms (min=1.76, max=2.23, lazy) |
```

## Verbatim Raw Output — Freestanding Runtime + `runsc` OCI Checkpoint/Restore (Commit `35910e6f881c380e8f0193264d979949a39c3be3`)

```text
=== RUNTIME RUN 1 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.21 ms (min=0.20, max=0.24) | 37.66 ms (min=35.39, max=42.14) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 82.91 ns/call | 2380.66 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.20 us/4KiB (mmap+fault=1.21 us/4KiB) | 2.25 us/4KiB (mmap+fault=2.42 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 30876.00 KiB (procs=8, anon=12976 KiB, rss=66388 KiB, guest_rss=432 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | 15.99 ms (min=15.67, max=32.51, pages=1024, ckpt=4158 KiB, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | 45.61 ms (min=33.57, max=57.57, background=true, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |

=== RUNTIME RUN 2 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.32 ms (min=0.23, max=0.35) | 54.19 ms (min=39.15, max=86.25) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 102.26 ns/call | 2632.18 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.59 us/4KiB (mmap+fault=1.59 us/4KiB) | 2.22 us/4KiB (mmap+fault=2.37 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 48129.00 KiB (procs=8, anon=12928 KiB, rss=66352 KiB, guest_rss=1432 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | 14.13 ms (min=12.72, max=16.01, pages=1024, ckpt=4158 KiB, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | 36.54 ms (min=32.76, max=49.81, background=true, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |

=== RUNTIME RUN 3 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.24 ms (min=0.21, max=0.27) | 34.32 ms (min=32.34, max=35.39) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 83.79 ns/call | 2321.62 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.21 us/4KiB (mmap+fault=1.22 us/4KiB) | 2.33 us/4KiB (mmap+fault=2.47 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 44770.00 KiB (procs=8, anon=13420 KiB, rss=67016 KiB, guest_rss=992 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | 592.64 ms (min=13.35, max=908.26, pages=1024, ckpt=4158 KiB, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | 49.99 ms (min=33.01, max=58.69, background=true, unshare -Urm) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
```

## Verbatim Raw Output — Prior Freestanding Runtime Scoreboard (Commit `8819dc8120e3e7a4db93940c3b43284490d7ce90`)

```text
=== RUNTIME RUN 1 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.20 ms (min=0.20, max=0.25) | 32.15 ms (min=31.19, max=48.57) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 81.89 ns/call | 2124.35 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.22 us/4KiB (mmap+fault=1.22 us/4KiB) | 2.04 us/4KiB (mmap+fault=2.17 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 49922.00 KiB (procs=8, anon=13696 KiB, rss=68024 KiB, guest_rss=904 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |

=== RUNTIME RUN 2 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.20 ms (min=0.19, max=0.21) | 31.68 ms (min=30.77, max=33.15) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 77.49 ns/call | 2142.49 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.07 us/4KiB (mmap+fault=1.07 us/4KiB) | 2.14 us/4KiB (mmap+fault=2.26 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 44454.00 KiB (procs=8, anon=12816 KiB, rss=66672 KiB, guest_rss=1248 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |

=== RUNTIME RUN 3 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.21 ms (min=0.20, max=0.24) | 31.86 ms (min=29.81, max=32.15) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Syscall (`getpid`) | 76.90 ns/call | 2154.02 ns/call | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Page fault (4 KiB anon) | 1.17 us/4KiB (mmap+fault=1.18 us/4KiB) | 2.09 us/4KiB (mmap+fault=2.21 us/4KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 48790.00 KiB (procs=8, anon=13104 KiB, rss=66720 KiB, guest_rss=444 KiB) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin <path>)) |
```

## Verbatim Raw Output — Live Arm64 `rvisor-warden` Runtime Scoreboard (Commit `0ce646b`, CI Run `46275996415`)

```text
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=3 | syscall_iters=2000 | pagefault_pages=64

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.31 ms (min=0.31, max=0.33) | (runsc not found in PATH) | 3.64 ms (min=3.59, max=3.92) |
| Syscall (`getpid`) | 195.01 ns/call | (runsc not found in PATH) | 50529.84 ns/call |
| Page fault (4 KiB anon) | 1.21 us/4KiB (mmap+fault=1.28 us/4KiB) | (runsc not found in PATH) | 100.29 us/4KiB (mmap+fault=101.90 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=16 KiB, rss=20 KiB, guest_rss=16 KiB) | (runsc not found in PATH) | 3465.00 KiB (procs=2, anon=1608 KiB, rss=4812 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | (warden snapshot CLI not wired in --run mode) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | (warden restore CLI not wired in --run mode) |
```

## Verbatim Raw Output — Arm64 `rvisor-warden` `SeccompTrapPlatform` vs `PtracePlatform` (Commit `2d65b9c`, Docker VM)

Cargo build lines and workspace-manifest warnings removed; every scoreboard table is verbatim.

```text
=== RUN 1 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.14, max=0.22) | (runsc not found in PATH) | 8.09 ms (min=6.76, max=9.05) |
| Syscall (`getpid`) | 194.56 ns/call | (runsc not found in PATH) | 1242.75 ns/call |
| Page fault (4 KiB anon) | 1.14 us/4KiB (mmap+fault=1.15 us/4KiB) | (runsc not found in PATH) | 7.19 us/4KiB (mmap+fault=7.22 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4287.00 KiB (procs=2, anon=1616 KiB, rss=5316 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 3.10 ms (min=2.89, max=3.70, pages=256, stw=0.35 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.34 ms (min=1.18, max=1.67, lazy) |

=== RUN 1 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.15, max=0.19) | (runsc not found in PATH) | 7.70 ms (min=6.95, max=8.99) |
| Syscall (`getpid`) | 193.19 ns/call | (runsc not found in PATH) | 107341.27 ns/call |
| Page fault (4 KiB anon) | 1.04 us/4KiB (mmap+fault=1.05 us/4KiB) | (runsc not found in PATH) | 156.83 us/4KiB (mmap+fault=157.72 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1624 KiB, rss=5280 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 21.30 ms (min=21.17, max=21.33, pages=256, stw=19.19 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.18 ms (min=1.08, max=1.22, lazy) |

=== RUN 2 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.14 ms (min=0.13, max=0.16) | (runsc not found in PATH) | 7.33 ms (min=6.61, max=8.27) |
| Syscall (`getpid`) | 194.60 ns/call | (runsc not found in PATH) | 1238.78 ns/call |
| Page fault (4 KiB anon) | 0.62 us/4KiB (mmap+fault=0.63 us/4KiB) | (runsc not found in PATH) | 7.72 us/4KiB (mmap+fault=7.74 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4290.00 KiB (procs=2, anon=1620 KiB, rss=5312 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 2.58 ms (min=2.45, max=3.85, pages=256, stw=0.37 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.26 ms (min=1.19, max=1.58, lazy) |

=== RUN 2 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.13, max=0.19) | (runsc not found in PATH) | 7.95 ms (min=6.77, max=8.26) |
| Syscall (`getpid`) | 194.02 ns/call | (runsc not found in PATH) | 108021.33 ns/call |
| Page fault (4 KiB anon) | 0.59 us/4KiB (mmap+fault=0.60 us/4KiB) | (runsc not found in PATH) | 157.51 us/4KiB (mmap+fault=158.45 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1624 KiB, rss=5280 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 21.28 ms (min=21.27, max=21.55, pages=256, stw=19.25 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.07 ms (min=1.05, max=1.16, lazy) |

=== RUN 3 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.14, max=0.19) | (runsc not found in PATH) | 6.97 ms (min=6.63, max=8.22) |
| Syscall (`getpid`) | 193.32 ns/call | (runsc not found in PATH) | 1257.49 ns/call |
| Page fault (4 KiB anon) | 2.55 us/4KiB (mmap+fault=2.56 us/4KiB) | (runsc not found in PATH) | 7.41 us/4KiB (mmap+fault=7.44 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4291.00 KiB (procs=2, anon=1620 KiB, rss=5320 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 3.60 ms (min=2.79, max=4.71, pages=256, stw=0.40 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.31 ms (min=1.09, max=1.66, lazy) |

=== RUN 3 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.15 ms (min=0.15, max=0.17) | (runsc not found in PATH) | 7.76 ms (min=6.88, max=8.23) |
| Syscall (`getpid`) | 195.08 ns/call | (runsc not found in PATH) | 107664.21 ns/call |
| Page fault (4 KiB anon) | 0.74 us/4KiB (mmap+fault=0.75 us/4KiB) | (runsc not found in PATH) | 164.60 us/4KiB (mmap+fault=165.53 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1620 KiB, rss=5280 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 22.37 ms (min=17.27, max=23.60, pages=256, stw=19.12 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.37 ms (min=1.28, max=1.46, lazy) |

=== RUN 4 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.17 ms (min=0.15, max=0.22) | (runsc not found in PATH) | 8.01 ms (min=7.74, max=8.29) |
| Syscall (`getpid`) | 193.64 ns/call | (runsc not found in PATH) | 1439.16 ns/call |
| Page fault (4 KiB anon) | 0.90 us/4KiB (mmap+fault=0.92 us/4KiB) | (runsc not found in PATH) | 7.24 us/4KiB (mmap+fault=7.28 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4289.00 KiB (procs=2, anon=1620 KiB, rss=5312 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 3.04 ms (min=2.99, max=3.61, pages=256, stw=0.38 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.36 ms (min=1.36, max=1.57, lazy) |

=== RUN 4 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.16 ms (min=0.15, max=0.25) | (runsc not found in PATH) | 7.24 ms (min=6.56, max=8.25) |
| Syscall (`getpid`) | 193.93 ns/call | (runsc not found in PATH) | 105988.68 ns/call |
| Page fault (4 KiB anon) | 0.59 us/4KiB (mmap+fault=0.60 us/4KiB) | (runsc not found in PATH) | 158.75 us/4KiB (mmap+fault=159.62 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1620 KiB, rss=5276 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 21.41 ms (min=21.18, max=21.75, pages=256, stw=19.24 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.16 ms (min=1.07, max=1.25, lazy) |

=== RUN 5 RVISOR_PLATFORM=systrap ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.16 ms (min=0.13, max=0.22) | (runsc not found in PATH) | 7.16 ms (min=6.93, max=8.15) |
| Syscall (`getpid`) | 193.43 ns/call | (runsc not found in PATH) | 1237.24 ns/call |
| Page fault (4 KiB anon) | 0.61 us/4KiB (mmap+fault=0.62 us/4KiB) | (runsc not found in PATH) | 7.41 us/4KiB (mmap+fault=7.43 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | (runsc not found in PATH) | 4286.00 KiB (procs=2, anon=1616 KiB, rss=5312 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 2.88 ms (min=2.36, max=4.05, pages=256, stw=0.34 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.27 ms (min=1.24, max=1.57, lazy) |

=== RUN 5 RVISOR_PLATFORM=ptrace ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (11 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (--platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.16 ms (min=0.15, max=0.17) | (runsc not found in PATH) | 7.05 ms (min=6.89, max=7.77) |
| Syscall (`getpid`) | 194.70 ns/call | (runsc not found in PATH) | 108008.90 ns/call |
| Page fault (4 KiB anon) | 0.59 us/4KiB (mmap+fault=0.60 us/4KiB) | (runsc not found in PATH) | 161.50 us/4KiB (mmap+fault=162.39 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | (runsc not found in PATH) | 4255.00 KiB (procs=2, anon=1624 KiB, rss=5280 KiB) |
| Snapshot | (no meaning for native host process) | (runsc not found in PATH) | 21.25 ms (min=21.10, max=21.28, pages=256, stw=19.04 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | (runsc not found in PATH) | 1.08 ms (min=1.05, max=1.10, lazy) |

```

## Verbatim Raw Output — Native Arm64 Three-Column Run (Commit `ea8ca39`, Rented Arm64 VM, Issue 14)

As posted by the orchestrator in issue 14 (comment `7260962621`, the part before the second branch is checked out), which had already removed cargo's `Compiling` and `Downloaded` lines and colour codes. Removed here as well: the three `unused workspace dependency` manifest warnings cargo repeats before every command. The first eleven lines are the machine header: CPU count and model and memory in GiB (added by the orchestrator), then the output of `uname -a`, `nproc`, `grep Seccomp /proc/self/status`, `runsc --version` and `rustc --version`. The host name field is removed from the `uname -a` line. Every scoreboard table is verbatim.

```text
CPU(s):                                  4
Model name:                              Neoverse-V1
               total        used        free      shared  buff/cache   available
Mem:              15           0          11           0           3          14
Linux 7.0.0-1018-aws #19~24.04.1-Ubuntu SMP PREEMPT Thu Nov 12 17:51:09 UTC 2026 aarch64 aarch64 aarch64 GNU/Linux
4
Seccomp:	0
Seccomp_filters:	0
runsc version release-20261123.2
spec: 1.2.1
rustc 1.100.0 (0ef1bc386 2026-11-09)
ea8ca39 [kernel][platform] Re-measure arm64 warden scoreboard at 2d65b9c with snapshot/restore rows (#236)
=== RUN 1 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.85s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 3.87s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.26, max=0.35) | 30.98 ms (min=28.07, max=31.54) | 4.01 ms (min=3.92, max=4.10) |
| Syscall (`getpid`) | 217.86 ns/call | 3475.25 ns/call | 2505.88 ns/call |
| Page fault (4 KiB anon) | 1.47 us/4KiB (mmap+fault=1.48 us/4KiB) | 2.78 us/4KiB (mmap+fault=3.12 us/4KiB) | 12.63 us/4KiB (mmap+fault=12.70 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | 43434.00 KiB (procs=8, anon=10940 KiB, rss=60692 KiB, guest_rss=308 KiB) | 4153.00 KiB (procs=2, anon=1624 KiB, rss=5500 KiB) |
| Snapshot | (no meaning for native host process) | 18.47 ms (min=18.14, max=20.29, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.11 ms (min=3.08, max=3.15, pages=256, stw=0.83 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 32.66 ms (min=31.85, max=33.97, background=true, unshare -Urm) | 1.99 ms (min=1.95, max=1.99, lazy) |
=== RUN 1 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.26, max=0.29) | 30.30 ms (min=29.70, max=31.16) | 3.84 ms (min=3.63, max=4.05) |
| Syscall (`getpid`) | 215.70 ns/call | 3709.70 ns/call | 28678.52 ns/call |
| Page fault (4 KiB anon) | 1.43 us/4KiB (mmap+fault=1.44 us/4KiB) | 1.90 us/4KiB (mmap+fault=2.13 us/4KiB) | 46.39 us/4KiB (mmap+fault=46.67 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43294.00 KiB (procs=8, anon=10992 KiB, rss=60680 KiB, guest_rss=1492 KiB) | 4125.00 KiB (procs=2, anon=1624 KiB, rss=5468 KiB) |
| Snapshot | (no meaning for native host process) | 17.09 ms (min=16.77, max=17.78, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.71 ms (min=7.71, max=7.80, pages=256, stw=5.35 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.43 ms (min=31.01, max=32.44, background=true, unshare -Urm) | 1.83 ms (min=1.82, max=5.31, lazy) |
=== RUN 2 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.26, max=0.31) | 30.40 ms (min=28.95, max=32.46) | 4.13 ms (min=3.91, max=4.16) |
| Syscall (`getpid`) | 218.33 ns/call | 4195.61 ns/call | 2457.27 ns/call |
| Page fault (4 KiB anon) | 1.39 us/4KiB (mmap+fault=1.40 us/4KiB) | 3.81 us/4KiB (mmap+fault=4.22 us/4KiB) | 12.94 us/4KiB (mmap+fault=12.99 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43460.00 KiB (procs=8, anon=10776 KiB, rss=60840 KiB, guest_rss=1992 KiB) | 4149.00 KiB (procs=2, anon=1620 KiB, rss=5496 KiB) |
| Snapshot | (no meaning for native host process) | 16.52 ms (min=16.41, max=17.77, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.19 ms (min=3.08, max=8.94, pages=256, stw=0.90 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.34 ms (min=31.34, max=33.00, background=true, unshare -Urm) | 1.98 ms (min=1.93, max=2.07, lazy) |
=== RUN 2 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.27, max=0.29) | 30.36 ms (min=29.58, max=31.31) | 3.88 ms (min=3.62, max=4.10) |
| Syscall (`getpid`) | 219.20 ns/call | 3641.26 ns/call | 32954.02 ns/call |
| Page fault (4 KiB anon) | 1.38 us/4KiB (mmap+fault=1.40 us/4KiB) | 1.94 us/4KiB (mmap+fault=2.20 us/4KiB) | 69.31 us/4KiB (mmap+fault=69.57 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43482.00 KiB (procs=8, anon=10928 KiB, rss=60868 KiB, guest_rss=1336 KiB) | 4125.00 KiB (procs=2, anon=1624 KiB, rss=5468 KiB) |
| Snapshot | (no meaning for native host process) | 17.35 ms (min=16.77, max=17.80, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.67 ms (min=7.50, max=7.79, pages=256, stw=5.36 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 30.95 ms (min=30.60, max=33.09, background=true, unshare -Urm) | 1.79 ms (min=1.72, max=1.80, lazy) |
=== RUN 3 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.23, max=0.29) | 30.44 ms (min=29.31, max=31.25) | 3.98 ms (min=3.96, max=4.17) |
| Syscall (`getpid`) | 218.59 ns/call | 4015.74 ns/call | 2416.99 ns/call |
| Page fault (4 KiB anon) | 1.41 us/4KiB (mmap+fault=1.42 us/4KiB) | 3.52 us/4KiB (mmap+fault=3.84 us/4KiB) | 12.87 us/4KiB (mmap+fault=12.97 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43378.00 KiB (procs=8, anon=11012 KiB, rss=60828 KiB, guest_rss=1800 KiB) | 4153.00 KiB (procs=2, anon=1624 KiB, rss=5500 KiB) |
| Snapshot | (no meaning for native host process) | 17.12 ms (min=17.10, max=18.56, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.12 ms (min=3.08, max=3.18, pages=256, stw=0.84 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.05 ms (min=30.47, max=31.86, background=true, unshare -Urm) | 1.98 ms (min=1.95, max=2.04, lazy) |
=== RUN 3 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.25, max=0.31) | 30.58 ms (min=29.76, max=32.14) | 3.89 ms (min=3.74, max=4.05) |
| Syscall (`getpid`) | 216.94 ns/call | 4221.96 ns/call | 30593.20 ns/call |
| Page fault (4 KiB anon) | 1.48 us/4KiB (mmap+fault=1.49 us/4KiB) | 2.03 us/4KiB (mmap+fault=2.31 us/4KiB) | 66.92 us/4KiB (mmap+fault=67.36 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43582.00 KiB (procs=8, anon=11216 KiB, rss=61028 KiB, guest_rss=856 KiB) | 4125.00 KiB (procs=2, anon=1624 KiB, rss=5468 KiB) |
| Snapshot | (no meaning for native host process) | 16.93 ms (min=16.12, max=17.17, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.73 ms (min=7.56, max=7.73, pages=256, stw=5.40 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.03 ms (min=31.02, max=33.23, background=true, unshare -Urm) | 1.76 ms (min=1.72, max=1.77, lazy) |
=== RUN 4 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.27, max=0.31) | 29.82 ms (min=28.75, max=31.38) | 4.04 ms (min=3.88, max=4.09) |
| Syscall (`getpid`) | 217.54 ns/call | 3590.86 ns/call | 2523.36 ns/call |
| Page fault (4 KiB anon) | 1.39 us/4KiB (mmap+fault=1.41 us/4KiB) | 1.95 us/4KiB (mmap+fault=2.19 us/4KiB) | 12.79 us/4KiB (mmap+fault=12.84 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | 43540.00 KiB (procs=8, anon=10804 KiB, rss=60612 KiB, guest_rss=1504 KiB) | 4149.00 KiB (procs=2, anon=1620 KiB, rss=5492 KiB) |
| Snapshot | (no meaning for native host process) | 18.21 ms (min=15.83, max=19.20, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.18 ms (min=3.10, max=3.29, pages=256, stw=0.90 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.77 ms (min=30.74, max=32.55, background=true, unshare -Urm) | 2.03 ms (min=1.94, max=2.06, lazy) |
=== RUN 4 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.20, max=0.29) | 31.52 ms (min=28.74, max=32.49) | 3.91 ms (min=3.86, max=4.24) |
| Syscall (`getpid`) | 216.51 ns/call | 3877.91 ns/call | 32888.57 ns/call |
| Page fault (4 KiB anon) | 1.38 us/4KiB (mmap+fault=1.40 us/4KiB) | 2.13 us/4KiB (mmap+fault=2.40 us/4KiB) | 70.69 us/4KiB (mmap+fault=71.02 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43422.00 KiB (procs=8, anon=11120 KiB, rss=60676 KiB, guest_rss=1452 KiB) | 4121.00 KiB (procs=2, anon=1620 KiB, rss=5464 KiB) |
| Snapshot | (no meaning for native host process) | 16.91 ms (min=16.48, max=17.71, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.66 ms (min=7.52, max=7.72, pages=256, stw=5.36 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.69 ms (min=31.30, max=33.00, background=true, unshare -Urm) | 1.79 ms (min=1.78, max=1.80, lazy) |
=== RUN 5 RVISOR_PLATFORM=systrap ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.22, max=0.29) | 31.06 ms (min=30.16, max=31.99) | 3.93 ms (min=3.90, max=4.19) |
| Syscall (`getpid`) | 218.76 ns/call | 3601.76 ns/call | 2454.78 ns/call |
| Page fault (4 KiB anon) | 1.39 us/4KiB (mmap+fault=1.40 us/4KiB) | 2.05 us/4KiB (mmap+fault=2.34 us/4KiB) | 13.03 us/4KiB (mmap+fault=13.09 us/4KiB) |
| Memory per sandbox (host PSS) | 16.00 KiB (procs=1, anon=12 KiB, rss=16 KiB, guest_rss=12 KiB) | 43344.00 KiB (procs=8, anon=10856 KiB, rss=60792 KiB, guest_rss=1580 KiB) | 4149.00 KiB (procs=2, anon=1620 KiB, rss=5496 KiB) |
| Snapshot | (no meaning for native host process) | 16.95 ms (min=16.82, max=17.28, pages=256, ckpt=1080 KiB, unshare -Urm) | 3.12 ms (min=3.08, max=3.16, pages=256, stw=0.83 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.77 ms (min=31.66, max=32.27, background=true, unshare -Urm) | 1.94 ms (min=1.91, max=2.00, lazy) |
=== RUN 5 RVISOR_PLATFORM=ptrace ===
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s
     Running `target/debug/xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
    Finished `release` profile [optimized] target(s) in 0.03s
     Running `target/release/rvisor-bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden`
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/aarch64 (4 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=5 | syscall_iters=20000 | pagefault_pages=256

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.26, max=0.31) | 30.33 ms (min=30.10, max=33.09) | 3.92 ms (min=3.80, max=4.01) |
| Syscall (`getpid`) | 217.90 ns/call | 4092.99 ns/call | 28419.68 ns/call |
| Page fault (4 KiB anon) | 1.39 us/4KiB (mmap+fault=1.40 us/4KiB) | 2.03 us/4KiB (mmap+fault=2.33 us/4KiB) | 72.13 us/4KiB (mmap+fault=72.51 us/4KiB) |
| Memory per sandbox (host PSS) | 12.00 KiB (procs=1, anon=8 KiB, rss=12 KiB, guest_rss=8 KiB) | 43996.00 KiB (procs=8, anon=11120 KiB, rss=61576 KiB, guest_rss=1140 KiB) | 4125.00 KiB (procs=2, anon=1624 KiB, rss=5468 KiB) |
| Snapshot | (no meaning for native host process) | 17.09 ms (min=17.04, max=18.10, pages=256, ckpt=1080 KiB, unshare -Urm) | 7.67 ms (min=7.64, max=7.72, pages=256, stw=5.37 ms, data=1032 KiB) |
| Restore | (no meaning for native host process) | 31.88 ms (min=31.38, max=32.50, background=true, unshare -Urm) | 1.78 ms (min=1.73, max=1.81, lazy) |
```

## Verbatim Raw Output — Historical Baseline (Commit `1b90afcce5d86dd623c273596eac4ff26148e569`)

```text
=== RUNTIME RUN 1 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: static-elf-probe (noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.37 ms (min=0.36, max=0.44) | 35.39 ms (min=34.28, max=36.28) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Syscall (`getpid`) | 85.28 ns/call | 2187.24 ns/call | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Page fault (4 KiB anon) | 1.32 us/4KiB | 2.19 us/4KiB | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Memory per sandbox (host PSS) | 724.00 KiB (procs=1, anon=56 KiB, rss=732 KiB, guest_rss=728 KiB) | 51062.00 KiB (procs=8, anon=13448 KiB, rss=69808 KiB, guest_rss=2848 KiB) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |

=== RUNTIME RUN 2 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: static-elf-probe (noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.38 ms (min=0.36, max=0.50) | 34.30 ms (min=33.45, max=35.54) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Syscall (`getpid`) | 87.49 ns/call | 2238.59 ns/call | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Page fault (4 KiB anon) | 1.16 us/4KiB | 2.30 us/4KiB | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Memory per sandbox (host PSS) | 728.00 KiB (procs=1, anon=60 KiB, rss=736 KiB, guest_rss=732 KiB) | 49710.00 KiB (procs=8, anon=12992 KiB, rss=68328 KiB, guest_rss=2204 KiB) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |

=== RUNTIME RUN 3 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: static-elf-probe (noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.38 ms (min=0.36, max=0.83) | 34.44 ms (min=33.22, max=36.83) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Syscall (`getpid`) | 88.49 ns/call | 2213.75 ns/call | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Page fault (4 KiB anon) | 1.22 us/4KiB | 2.26 us/4KiB | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Memory per sandbox (host PSS) | 724.00 KiB (procs=1, anon=56 KiB, rss=732 KiB, guest_rss=728 KiB) | 49968.00 KiB (procs=8, anon=13000 KiB, rss=68580 KiB, guest_rss=904 KiB) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Snapshot | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |
| Restore | (no meaning for native host process) | (unavailable under rootless `runsc do` (requires full OCI bundle + checkpoint/restore)) | (rvisor-warden not supplied (pass --warden-bin once R8 lands)) |

=== JOIN LIVE RUN 1 ===
=== rvisor join scoreboard ===
target: local | host: linux/x86_64 (32 CPUs)

Headline metrics:
  download_time               : skipped (local binary)
  shell_to_first_accept       : 1.37 ms  (target: < 1000 ms)
  shell_to_first_interactive  : pending (null-worker mode (requires rvisor-warden cold-boot ready path (R8)))

Phase breakdown:
  1. bundle_transfer            : skipped (local binary)  -- Download or stream single static worker bundle
  2. start_and_host_probe       : 1.09 ms  -- Start null-worker process, probe host, and deliver JoinRequest
  3. join_rpc_round_trip        : 0.04 ms  -- Single-round-trip join RPC (JoinRequest -> JoinResponse)
  4. membership_commit          : skipped (in-process mock control plane)  -- Commit worker record in membership/control plane
  5. scheduler_push             : skipped (in-process mock control plane)  -- Push joined worker immediately to scheduler worker table
  6. first_spawn_accept         : 0.24 ms  -- Receive first SpawnBatch push and reply SpawnAdmitReply::Admitted
  7. first_job_interactive      : pending (null-worker mode (requires rvisor-warden R8))  -- Emit SpawnReadyEvent::Ready (warden control socket accepting exec)

=== JOIN LIVE RUN 2 ===
=== rvisor join scoreboard ===
target: local | host: linux/x86_64 (32 CPUs)

Headline metrics:
  download_time               : skipped (local binary)
  shell_to_first_accept       : 0.93 ms  (target: < 1000 ms)
  shell_to_first_interactive  : pending (null-worker mode (requires rvisor-warden cold-boot ready path (R8)))

Phase breakdown:
  1. bundle_transfer            : skipped (local binary)  -- Download or stream single static worker bundle
  2. start_and_host_probe       : 0.69 ms  -- Start null-worker process, probe host, and deliver JoinRequest
  3. join_rpc_round_trip        : 0.04 ms  -- Single-round-trip join RPC (JoinRequest -> JoinResponse)
  4. membership_commit          : skipped (in-process mock control plane)  -- Commit worker record in membership/control plane
  5. scheduler_push             : skipped (in-process mock control plane)  -- Push joined worker immediately to scheduler worker table
  6. first_spawn_accept         : 0.20 ms  -- Receive first SpawnBatch push and reply SpawnAdmitReply::Admitted
  7. first_job_interactive      : pending (null-worker mode (requires rvisor-warden R8))  -- Emit SpawnReadyEvent::Ready (warden control socket accepting exec)

=== JOIN LIVE RUN 3 ===
=== rvisor join scoreboard ===
target: local | host: linux/x86_64 (32 CPUs)

Headline metrics:
  download_time               : skipped (local binary)
  shell_to_first_accept       : 1.03 ms  (target: < 1000 ms)
  shell_to_first_interactive  : pending (null-worker mode (requires rvisor-warden cold-boot ready path (R8)))

Phase breakdown:
  1. bundle_transfer            : skipped (local binary)  -- Download or stream single static worker bundle
  2. start_and_host_probe       : 0.73 ms  -- Start null-worker process, probe host, and deliver JoinRequest
  3. join_rpc_round_trip        : 0.04 ms  -- Single-round-trip join RPC (JoinRequest -> JoinResponse)
  4. membership_commit          : skipped (in-process mock control plane)  -- Commit worker record in membership/control plane
  5. scheduler_push             : skipped (in-process mock control plane)  -- Push joined worker immediately to scheduler worker table
  6. first_spawn_accept         : 0.26 ms  -- Receive first SpawnBatch push and reply SpawnAdmitReply::Admitted
  7. first_job_interactive      : pending (null-worker mode (requires rvisor-warden R8))  -- Emit SpawnReadyEvent::Ready (warden control socket accepting exec)

=== DRAIN SIM RUN 1 ===
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: sim (NullWorkerState protocol drain — NOT live warden migration) | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 100
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 34
  graceful_stops      : 33
  graceful_terminates : 33
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 0.000 ms
  drain_p95_ms        : 0.001 ms
  drain_p99_ms        : 0.002 ms
  drain_max_ms        : 0.004 ms
  total_drain_ms      : 0.036 ms  (within 30000 ms notice: true)

=== DRAIN SIM RUN 2 ===
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: sim (NullWorkerState protocol drain — NOT live warden migration) | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 100
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 34
  graceful_stops      : 33
  graceful_terminates : 33
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 0.000 ms
  drain_p95_ms        : 0.001 ms
  drain_p99_ms        : 0.002 ms
  drain_max_ms        : 0.004 ms
  total_drain_ms      : 0.037 ms  (within 30000 ms notice: true)

=== DRAIN SIM RUN 3 ===
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: sim (NullWorkerState protocol drain — NOT live warden migration) | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 100
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 34
  graceful_stops      : 33
  graceful_terminates : 33
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 0.000 ms
  drain_p95_ms        : 0.001 ms
  drain_p99_ms        : 0.002 ms
  drain_max_ms        : 0.004 ms
  total_drain_ms      : 0.036 ms  (within 30000 ms notice: true)
```

## Runtime scoreboard with the libc-shaped `getpid` row, `SeccompTrapPlatform` patching off vs on (Commit `6edcb41`)

`Syscall (`getpid`, libc-shaped site)` runs `getpid` through `mov $39, %eax; syscall` (`syscall-libc` probe mode), the shape glibc and musl wrappers emit and the one gVisor's systrap and rvisor's `usertrap` patch. The existing `Syscall (`getpid`)` row compiles to `mov %reg,%rax; syscall` (gcc hoists the number out of the loop into a register: `%rdi` before this commit, `%rsi` at it), which neither runtime patches. Recorded by the platform-x86 swath; the decision is in `crates/rvisor-kernel-platform/BENCHMARKS.md` ("syscall-site patching (`usertrap`): off vs on").

- **Machine:** AMD Ryzen 9 9950X3D (16C/32T), Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2`, shared host, 1-minute load 19.0–19.9 during the runs
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `release`; probe built by the bench with `gcc 13.3.0 -O2`
- **runsc:** `release-20261123.2`, `--platform=systrap`
- **Command:** five interleaved pairs, patching off (`RVISOR_SYSTRAP_PATCH=0`) then on:

```sh
cargo build --release --bin rvisor-warden
RVISOR_SYSTRAP_PATCH=0 cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
```

`getpid` ns/call, median (min–max). The rvisor cells are over the five runs of their mode. `runsc` and native do not read the switch, so their cells are over all ten runs.

| Row | native | runsc | rvisor, patching off | rvisor, patching on |
|---|---|---|---|---|
| `getpid` (`mov %rsi,%rax; syscall`) | 87.3 (84.1–93.6) | 2,574.9 (2,478.6–2,729.8) | 1,796.9 (1,616.6–1,945.6) | 1,925.8 (1,839.0–1,998.5) |
| `getpid`, libc-shaped site | 86.8 (84.5–89.9) | 534.4 (456.6–693.3) | 1,724.2 (1,692.2–1,790.0) | **350.3 (319.2–576.7)** |

The bold rvisor cell overlaps the `runsc` cell beside it (319–577 against 457–693): the medians differ, the ranges do not separate. The two row shapes hold for the gcc that built the probe here; the devex review of PR #350 found that clang 18.1.3 compiles the old row to `mov $39, %eax; syscall` too (not re-checked by the author), and the bench does not print which compiler it used. On arm64 the two rows are the same instructions and nothing patches them, so a difference between them there is noise.

Per pair (off / on), libc-shaped row: runsc 540.9 / 528.0, 456.6 / 693.3, 508.2 / 551.4, 668.8 / 472.6, 472.3 / 572.5; rvisor 1,708.2 / 350.3, 1,741.1 / 338.1, 1,724.2 / 447.5, 1,790.0 / 576.7, 1,692.2 / 319.2.

### Verbatim raw output, all ten runs

```text
pair 1 off 13:27:26 load: 19.68 24.10 24.50
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.25 ms (min=0.24, max=0.29) | 40.62 ms (min=38.24, max=42.67) | 3.77 ms (min=3.56, max=4.11) |
| Syscall (`getpid`) | 89.70 ns/call | 2622.73 ns/call | 1829.69 ns/call |
| Syscall (`getpid`, libc-shaped site) | 87.27 ns/call | 540.85 ns/call | 1708.19 ns/call |
| Page fault (4 KiB anon) | 1.29 us/4KiB (mmap+fault=1.30 us/4KiB) | 2.29 us/4KiB (mmap+fault=2.46 us/4KiB) | 2.95 us/4KiB (mmap+fault=2.96 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 32646.00 KiB (procs=8, anon=14528 KiB, rss=68676 KiB, guest_rss=1212 KiB) | 4706.00 KiB (procs=2, anon=1672 KiB, rss=6500 KiB) |
| Snapshot | (no meaning for native host process) | 14.63 ms (min=13.21, max=17.29, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.26 ms (min=9.79, max=11.34, pages=1024, stw=0.34 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 37.24 ms (min=36.75, max=38.02, background=true, unshare -Urm) | 1.91 ms (min=1.89, max=2.12, lazy) |
```

```text
pair 1 on 13:27:29 load: 19.87 24.07 24.49
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.26 ms (min=0.23, max=0.33) | 40.79 ms (min=38.54, max=42.07) | 3.83 ms (min=3.56, max=4.24) |
| Syscall (`getpid`) | 89.00 ns/call | 2729.77 ns/call | 1903.10 ns/call |
| Syscall (`getpid`, libc-shaped site) | 86.95 ns/call | 527.96 ns/call | 350.33 ns/call |
| Page fault (4 KiB anon) | 1.37 us/4KiB (mmap+fault=1.38 us/4KiB) | 2.32 us/4KiB (mmap+fault=2.50 us/4KiB) | 2.62 us/4KiB (mmap+fault=2.64 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50398.00 KiB (procs=8, anon=14172 KiB, rss=68820 KiB, guest_rss=984 KiB) | 4748.00 KiB (procs=2, anon=1672 KiB, rss=6540 KiB) |
| Snapshot | (no meaning for native host process) | 14.26 ms (min=14.17, max=14.83, pages=1024, ckpt=4158 KiB, unshare -Urm) | 9.72 ms (min=9.57, max=10.33, pages=1024, stw=0.30 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 38.33 ms (min=36.32, max=38.89, background=true, unshare -Urm) | 1.89 ms (min=1.83, max=1.90, lazy) |
```

```text
pair 2 off 13:27:32 load: 19.87 24.07 24.49
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.24 ms (min=0.23, max=0.27) | 38.20 ms (min=36.95, max=40.46) | 3.82 ms (min=3.48, max=4.13) |
| Syscall (`getpid`) | 85.84 ns/call | 2567.37 ns/call | 1616.59 ns/call |
| Syscall (`getpid`, libc-shaped site) | 86.01 ns/call | 456.62 ns/call | 1741.08 ns/call |
| Page fault (4 KiB anon) | 1.29 us/4KiB (mmap+fault=1.30 us/4KiB) | 2.36 us/4KiB (mmap+fault=2.52 us/4KiB) | 2.52 us/4KiB (mmap+fault=2.52 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 50499.00 KiB (procs=8, anon=14388 KiB, rss=68828 KiB, guest_rss=1508 KiB) | 4643.00 KiB (procs=2, anon=1672 KiB, rss=6432 KiB) |
| Snapshot | (no meaning for native host process) | 17.67 ms (min=16.18, max=18.85, pages=1024, ckpt=4158 KiB, unshare -Urm) | 13.86 ms (min=13.17, max=14.41, pages=1024, stw=0.32 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 41.99 ms (min=40.61, max=45.96, background=true, unshare -Urm) | 3.14 ms (min=1.97, max=3.91, lazy) |
```

```text
pair 2 on 13:27:35 load: 19.40 23.90 24.43
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.24 ms (min=0.22, max=0.35) | 44.73 ms (min=39.72, max=58.20) | 3.78 ms (min=3.58, max=3.99) |
| Syscall (`getpid`) | 85.93 ns/call | 2518.61 ns/call | 1998.48 ns/call |
| Syscall (`getpid`, libc-shaped site) | 84.65 ns/call | 693.33 ns/call | 338.09 ns/call |
| Page fault (4 KiB anon) | 1.19 us/4KiB (mmap+fault=1.19 us/4KiB) | 2.49 us/4KiB (mmap+fault=2.68 us/4KiB) | 2.85 us/4KiB (mmap+fault=2.86 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50255.00 KiB (procs=8, anon=14152 KiB, rss=68560 KiB, guest_rss=200 KiB) | 4726.00 KiB (procs=2, anon=1672 KiB, rss=6520 KiB) |
| Snapshot | (no meaning for native host process) | 102.32 ms (min=68.02, max=114.96, pages=1024, ckpt=4158 KiB, unshare -Urm) | 13.98 ms (min=13.64, max=15.82, pages=1024, stw=0.36 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 80.70 ms (min=70.53, max=147.38, background=true, unshare -Urm) | 2.13 ms (min=2.05, max=2.69, lazy) |
```

```text
pair 3 off 13:27:38 load: 19.40 23.90 24.43
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.29 ms (min=0.25, max=0.34) | 45.00 ms (min=41.71, max=53.65) | 4.49 ms (min=3.96, max=4.95) |
| Syscall (`getpid`) | 89.68 ns/call | 2677.55 ns/call | 1750.65 ns/call |
| Syscall (`getpid`, libc-shaped site) | 89.88 ns/call | 508.24 ns/call | 1724.15 ns/call |
| Page fault (4 KiB anon) | 1.31 us/4KiB (mmap+fault=1.31 us/4KiB) | 2.25 us/4KiB (mmap+fault=2.46 us/4KiB) | 2.72 us/4KiB (mmap+fault=2.73 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=16 KiB, rss=24 KiB, guest_rss=20 KiB) | 50418.00 KiB (procs=8, anon=14312 KiB, rss=68684 KiB, guest_rss=732 KiB) | 4700.00 KiB (procs=2, anon=1672 KiB, rss=6492 KiB) |
| Snapshot | (no meaning for native host process) | 16.95 ms (min=15.25, max=19.56, pages=1024, ckpt=4158 KiB, unshare -Urm) | 12.27 ms (min=12.16, max=12.69, pages=1024, stw=0.33 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 46.30 ms (min=46.08, max=50.20, background=true, unshare -Urm) | 4.18 ms (min=2.86, max=5.45, lazy) |
```

```text
pair 3 on 13:27:42 load: 19.53 23.85 24.41
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.29 ms (min=0.24, max=0.51) | 43.65 ms (min=41.06, max=48.06) | 3.94 ms (min=3.67, max=4.58) |
| Syscall (`getpid`) | 93.60 ns/call | 2574.63 ns/call | 1839.03 ns/call |
| Syscall (`getpid`, libc-shaped site) | 88.78 ns/call | 551.39 ns/call | 447.45 ns/call |
| Page fault (4 KiB anon) | 1.24 us/4KiB (mmap+fault=1.24 us/4KiB) | 2.36 us/4KiB (mmap+fault=2.92 us/4KiB) | 2.94 us/4KiB (mmap+fault=2.96 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50718.00 KiB (procs=8, anon=14488 KiB, rss=68788 KiB, guest_rss=420 KiB) | 4794.00 KiB (procs=2, anon=1672 KiB, rss=6588 KiB) |
| Snapshot | (no meaning for native host process) | 17.85 ms (min=15.95, max=18.01, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.64 ms (min=11.35, max=12.62, pages=1024, stw=0.34 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 39.31 ms (min=37.17, max=39.55, background=true, unshare -Urm) | 2.47 ms (min=1.97, max=3.54, lazy) |
```

```text
pair 4 off 13:27:44 load: 19.49 23.77 24.38
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.23 ms (min=0.22, max=0.25) | 43.83 ms (min=42.49, max=47.26) | 4.12 ms (min=3.56, max=4.65) |
| Syscall (`getpid`) | 84.52 ns/call | 2614.29 ns/call | 1796.91 ns/call |
| Syscall (`getpid`, libc-shaped site) | 85.31 ns/call | 668.83 ns/call | 1790.04 ns/call |
| Page fault (4 KiB anon) | 1.28 us/4KiB (mmap+fault=1.28 us/4KiB) | 3.07 us/4KiB (mmap+fault=3.29 us/4KiB) | 2.79 us/4KiB (mmap+fault=2.80 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50159.00 KiB (procs=8, anon=14240 KiB, rss=68676 KiB, guest_rss=564 KiB) | 4726.00 KiB (procs=2, anon=1672 KiB, rss=6520 KiB) |
| Snapshot | (no meaning for native host process) | 15.04 ms (min=14.92, max=16.78, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.48 ms (min=9.84, max=11.70, pages=1024, stw=0.32 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 39.79 ms (min=37.38, max=40.01, background=true, unshare -Urm) | 2.11 ms (min=2.07, max=2.12, lazy) |
```

```text
pair 4 on 13:27:48 load: 19.49 23.77 24.38
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.28 ms (min=0.23, max=0.42) | 39.19 ms (min=37.16, max=40.53) | 3.85 ms (min=3.66, max=4.30) |
| Syscall (`getpid`) | 88.76 ns/call | 2575.20 ns/call | 1925.75 ns/call |
| Syscall (`getpid`, libc-shaped site) | 88.89 ns/call | 472.60 ns/call | 576.68 ns/call |
| Page fault (4 KiB anon) | 1.30 us/4KiB (mmap+fault=1.30 us/4KiB) | 2.31 us/4KiB (mmap+fault=2.47 us/4KiB) | 2.60 us/4KiB (mmap+fault=2.61 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50938.00 KiB (procs=8, anon=14380 KiB, rss=68884 KiB, guest_rss=60 KiB) | 4867.00 KiB (procs=2, anon=1672 KiB, rss=6652 KiB) |
| Snapshot | (no meaning for native host process) | 14.18 ms (min=13.36, max=14.23, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.24 ms (min=9.61, max=10.45, pages=1024, stw=0.32 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 39.24 ms (min=35.78, max=40.25, background=true, unshare -Urm) | 1.95 ms (min=1.90, max=2.31, lazy) |
```

```text
pair 5 off 13:27:50 load: 19.05 23.61 24.33
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.27 ms (min=0.24, max=0.29) | 39.42 ms (min=37.48, max=41.34) | 3.72 ms (min=3.49, max=4.10) |
| Syscall (`getpid`) | 84.54 ns/call | 2478.58 ns/call | 1945.61 ns/call |
| Syscall (`getpid`, libc-shaped site) | 86.68 ns/call | 472.27 ns/call | 1692.20 ns/call |
| Page fault (4 KiB anon) | 1.26 us/4KiB (mmap+fault=1.26 us/4KiB) | 2.43 us/4KiB (mmap+fault=2.57 us/4KiB) | 2.56 us/4KiB (mmap+fault=2.58 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50628.00 KiB (procs=8, anon=14452 KiB, rss=69084 KiB, guest_rss=588 KiB) | 4799.00 KiB (procs=2, anon=1672 KiB, rss=6588 KiB) |
| Snapshot | (no meaning for native host process) | 13.56 ms (min=12.89, max=14.36, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.54 ms (min=11.11, max=12.20, pages=1024, stw=0.29 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 36.33 ms (min=35.86, max=39.55, background=true, unshare -Urm) | 1.79 ms (min=1.74, max=1.87, lazy) |
```

```text
pair 5 on 13:27:53 load: 19.05 23.61 24.33
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024
| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor |
|---|---|---|---|
| Start-up (p50) | 0.26 ms (min=0.23, max=0.37) | 39.28 ms (min=38.38, max=40.08) | 3.83 ms (min=3.41, max=4.29) |
| Syscall (`getpid`) | 84.07 ns/call | 2506.58 ns/call | 1963.21 ns/call |
| Syscall (`getpid`, libc-shaped site) | 84.45 ns/call | 572.46 ns/call | 319.20 ns/call |
| Page fault (4 KiB anon) | 1.24 us/4KiB (mmap+fault=1.24 us/4KiB) | 2.29 us/4KiB (mmap+fault=2.44 us/4KiB) | 3.00 us/4KiB (mmap+fault=3.01 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50875.00 KiB (procs=8, anon=14188 KiB, rss=69076 KiB, guest_rss=28 KiB) | 4752.00 KiB (procs=2, anon=1672 KiB, rss=6540 KiB) |
| Snapshot | (no meaning for native host process) | 13.90 ms (min=13.51, max=14.66, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.20 ms (min=10.07, max=12.14, pages=1024, stw=0.30 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 36.95 ms (min=36.16, max=37.22, background=true, unshare -Urm) | 1.90 ms (min=1.79, max=1.93, lazy) |
```

## Verbatim Raw Output — Post-#515 Runtime Scoreboard on `main` (Commit `9e836b29`, 3 Runs)

Verbatim output of the 3 back-to-back runs summarized in §0d.

```text
== run 1 11:20:44Z loadavg 6.31 8.41 7.71
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=auto) |
|---|---|---|---|
| Start-up (p50) | 0.22 ms (min=0.21, max=0.27) | 40.57 ms (min=36.47, max=43.49) | 5.34 ms (min=5.09, max=6.07) |
| Syscall (`getpid`) | 84.52 ns/call | 2261.92 ns/call | 1705.92 ns/call |
| Syscall (`getpid`, libc-shaped site) | 79.90 ns/call | 422.59 ns/call | 290.77 ns/call |
| Page fault (4 KiB anon) | 1.65 us/4KiB (mmap+fault=1.65 us/4KiB) | 2.21 us/4KiB (mmap+fault=2.39 us/4KiB) | 2.66 us/4KiB (mmap+fault=2.67 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 49690.00 KiB (procs=8, anon=15616 KiB, rss=70084 KiB, guest_rss=1356 KiB) | 9347.00 KiB (procs=2, anon=3304 KiB, rss=11096 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 12.04 ms (min=11.85, max=12.11, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.44 ms (min=10.22, max=10.72, pages=1024, stw=0.17 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 32.60 ms (min=30.62, max=36.14, background=true, unshare -Urm) | 4.16 ms (min=3.92, max=4.22, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 10.62 us (p99=29.43 us, n=1000) | 79.34 us (p99=338.76 us, n=1000) | 13.92 us (p99=34.59 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 37812.45 Mbps (3.55 ms) | 514.53 Mbps (260.85 ms) | 9132.09 Mbps (14.70 ms) |
exit 0
== run 2 11:20:47Z loadavg 6.31 8.41 7.71
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=auto) |
|---|---|---|---|
| Start-up (p50) | 0.25 ms (min=0.21, max=0.34) | 37.48 ms (min=36.50, max=43.70) | 5.56 ms (min=5.26, max=5.81) |
| Syscall (`getpid`) | 80.81 ns/call | 2219.37 ns/call | 1870.92 ns/call |
| Syscall (`getpid`, libc-shaped site) | 81.07 ns/call | 420.91 ns/call | 293.01 ns/call |
| Page fault (4 KiB anon) | 1.18 us/4KiB (mmap+fault=1.18 us/4KiB) | 2.16 us/4KiB (mmap+fault=2.33 us/4KiB) | 2.47 us/4KiB (mmap+fault=2.48 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 52434.00 KiB (procs=8, anon=15684 KiB, rss=71016 KiB, guest_rss=1608 KiB) | 9314.00 KiB (procs=2, anon=3308 KiB, rss=11072 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 11.73 ms (min=11.63, max=13.37, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.73 ms (min=10.70, max=10.84, pages=1024, stw=0.20 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 31.69 ms (min=31.54, max=34.48, background=true, unshare -Urm) | 3.75 ms (min=3.63, max=4.43, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 10.33 us (p99=18.39 us, n=1000) | 59.99 us (p99=323.32 us, n=1000) | 13.89 us (p99=29.73 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 32668.87 Mbps (4.11 ms) | 508.78 Mbps (263.80 ms) | 9280.15 Mbps (14.46 ms) |
exit 0
== run 3 11:20:49Z loadavg 6.12 8.34 7.69
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=auto) |
|---|---|---|---|
| Start-up (p50) | 0.21 ms (min=0.19, max=0.32) | 37.39 ms (min=35.52, max=38.55) | 5.38 ms (min=5.27, max=6.12) |
| Syscall (`getpid`) | 80.69 ns/call | 2177.06 ns/call | 1551.44 ns/call |
| Syscall (`getpid`, libc-shaped site) | 77.93 ns/call | 399.13 ns/call | 301.54 ns/call |
| Page fault (4 KiB anon) | 1.21 us/4KiB (mmap+fault=1.21 us/4KiB) | 2.21 us/4KiB (mmap+fault=2.33 us/4KiB) | 2.51 us/4KiB (mmap+fault=2.52 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 47448.00 KiB (procs=8, anon=15320 KiB, rss=70144 KiB, guest_rss=1004 KiB) | 9195.00 KiB (procs=2, anon=3304 KiB, rss=10952 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 13.41 ms (min=12.47, max=14.02, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.86 ms (min=10.78, max=11.95, pages=1024, stw=0.19 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 32.75 ms (min=32.57, max=36.04, background=true, unshare -Urm) | 4.04 ms (min=3.48, max=4.26, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 10.12 us (p99=19.96 us, n=1000) | 92.08 us (p99=409.30 us, n=1000) | 13.91 us (p99=30.84 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 40002.10 Mbps (3.36 ms) | 2051.87 Mbps (65.41 ms) | 9438.37 Mbps (14.22 ms) |
exit 0
```

## Verbatim Raw Output — `cargo xtask bench storage` (Commit `e5b8bfb`, 3 Runs)

`run1.log`, `run2.log` and `run3.log` from the loop in §0c, concatenated. Removed: cargo's `Compiling`, `Executable` and `Blocking waiting` lines, the workspace's `unused workspace dependency` warning, and blank lines. Nothing else.

<details><summary>raw output, 3 runs</summary>

```text
=== STORAGE RUN 1 ===
 15:50:05 up 17:36,  1 user,  load average: 64.48, 106.10, 112.73
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s
     Running `target/debug/xtask bench storage`
    Finished `release` profile [optimized] target(s) in 0.14s
    Finished `release` profile [optimized] target(s) in 0.09s
     Running tests/storage_runsc_bench.rs (target/release/build/rvisor-image/52902efda3c3c7ff/out/storage_runsc_bench-52902efda3c3c7ff)
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66712 bytes)
RVIM fixture: image_id=051d38471062d8a4.. (215 inodes, 2 data blobs, payload=4194304 B, nested_files=200, ingest=25.12 ms, materialize=558.20 ms)
runsc: release-20261123.2 (platform=systrap)
--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs(seq=5346.4MiB/s/0.748ms, rand=0.59us, walk=0.881ms, sw=46.06us, fsync=2867.4us) | vol(lock=3.56us, lock_fsync=643.4us, tree=36.50ms, seq_rw=2192.9MiB/s) | coldstart(cold=2.90ms[read=2.277ms], warm=1.07ms[read=0.432ms])
  [runsc  run 1/3] rootfs(seq=1835.6MiB/s/2.179ms, rand=29.66us, walk=59.167ms, sw=665.71us, fsync=3059.5us) | vol(lock=33.13us, lock_fsync=1194.8us, tree=318.95ms, seq_rw=483.9MiB/s) | coldstart(cold=92.88ms[read=4.269ms], warm=81.54ms[read=4.079ms])
  [native run 2/3] rootfs(seq=9988.9MiB/s/0.400ms, rand=0.59us, walk=0.734ms, sw=58.79us, fsync=3596.1us) | vol(lock=3.04us, lock_fsync=975.2us, tree=47.68ms, seq_rw=2756.0MiB/s) | coldstart(cold=2.95ms[read=2.326ms], warm=1.08ms[read=0.451ms])
  [runsc  run 2/3] rootfs(seq=704.7MiB/s/5.676ms, rand=36.04us, walk=95.175ms, sw=562.04us, fsync=3653.2us) | vol(lock=36.60us, lock_fsync=1236.2us, tree=399.27ms, seq_rw=509.6MiB/s) | coldstart(cold=62.84ms[read=5.360ms], warm=77.71ms[read=5.509ms])
  [native run 3/3] rootfs(seq=10950.5MiB/s/0.365ms, rand=0.56us, walk=0.918ms, sw=45.40us, fsync=2825.0us) | vol(lock=3.07us, lock_fsync=761.7us, tree=27.71ms, seq_rw=2103.5MiB/s) | coldstart(cold=2.56ms[read=2.080ms], warm=0.77ms[read=0.313ms])
  [runsc  run 3/3] rootfs(seq=1641.0MiB/s/2.438ms, rand=9.10us, walk=47.087ms, sw=550.78us, fsync=2446.3us) | vol(lock=28.17us, lock_fsync=846.7us, tree=329.39ms, seq_rw=606.3MiB/s) | coldstart(cold=63.48ms[read=6.909ms], warm=62.18ms[read=5.399ms])
--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | runsc / native | rvisor |
|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 9988.9 MiB/s [5346.4 .. 10950.5] | 1641.0 MiB/s [704.7 .. 1835.6] | 6.09x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_seq_read_ms (4 MiB total) | 0.400 ms [0.365 .. 0.748] | 2.438 ms [2.179 .. 5.676] | 6.09x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.59 us/op [0.56 .. 0.59] | 29.66 us/op [9.10 .. 36.04] | 50.47x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_walk_ms (200 nested files lstat) | 0.881 ms [0.734 .. 0.918] | 59.167 ms [47.087 .. 95.175] | 67.16x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_write_us (200 x 4 KiB create+write) | 46.06 us/file [45.40 .. 58.79] | 562.04 us/file [550.78 .. 665.71] | 12.20x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 2867.4 us/file [2825.0 .. 3596.1] | 3059.5 us/file [2446.3 .. 3653.2] | 1.07x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 3.07 us/txn [3.04 .. 3.56] | 33.13 us/txn [28.17 .. 36.60] | 10.80x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 761.7 us/txn [643.4 .. 975.2] | 1194.8 us/txn [846.7 .. 1236.2] | 1.57x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 36.50 ms [27.71 .. 47.68] | 329.39 ms [318.95 .. 399.27] | 9.02x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 2192.9 MiB/s [2103.5 .. 2756.0] | 509.6 MiB/s [483.9 .. 606.3] | 4.30x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 2.90 ms [2.56 .. 2.95] | 63.48 ms [62.84 .. 92.88] | 21.87x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 2.277 ms [2.080 .. 2.326] | 5.360 ms [4.269 .. 6.909] | 2.35x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 1.07 ms [0.77 .. 1.08] | 77.71 ms [62.18 .. 81.54] | 72.65x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.432 ms [0.313 .. 0.451] | 5.399 ms [4.079 .. 5.509] | 12.49x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 9.70s
    Finished `release` profile [optimized] target(s) in 0.06s
    Finished `release` profile [optimized] target(s) in 0.04s
     Running tests/snapshot_runsc_bench.rs (target/release/build/rvisor-warden/325d35c2f1c3d229/out/snapshot_runsc_bench-325d35c2f1c3d229)
running 1 test
test bench_three_column_startup_and_live_snapshot_restore ... 
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true
| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 2.11 ms (1.95..2.22) | 55.26 ms (55.06..57.20) | 12.08 ms (11.39..12.63) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 9.48 ms (9.43..10.38) | 20.06 ms (17.41..20.54) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 1.73 ms (1.71..1.96) | 0.28 ms (0.25..0.31) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 61.26 ms (40.32..64.18) | 53.55 ms (23.31..69.28) | 26.48 ms (23.98..30.01) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 0.22 ms (0.06..0.23) | 0.03 ms (0.03..0.04) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.52 ms (1.26..1.55) | 1.49 ms (1.42..1.58) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 89.67 ms (54.16..92.14) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 87.83 ms (53.23..91.57) | 21.19 ms (7.94..26.95) | 7.83 ms (6.78..10.97) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 90.64 ms (56.49..93.51) | 326.38 ms (317.34..1025.67) | 207.64 ms (198.01..328.69) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 88.58 ms (65.75..110.48) | 23.51 ms (22.89..25.30) | 16.04 ms (8.67..19.88) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 88.13 ms (58.30..107.68) | 24.40 ms (23.90..25.88) | 16.67 ms (9.23..20.60) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 91.29 ms (60.92..110.83) | 233.62 ms (231.07..658.31) | 171.03 ms (154.88..229.30) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 16.01 ms (12.06..37.06) | 6.82 ms (4.22..9.38) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 617.03 ms (216.72..622.10) | 176.64 ms (166.44..185.54) |
runsc_details:  ckpt_total=16840435 B (checkpoint.img=46471 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=73.93 ms (65.35..140.70)
discard_zero_pages=true
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16400
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
ptrace_details: full_data=16789504 B full_idx=1677 B delta_data=69632 B delta_idx=1710 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1677 B delta_data=69632 B delta_idx=1710 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 15.54s
exit=0
 15:50:31 up 17:36,  1 user,  load average: 53.32, 99.32, 110.26
=== STORAGE RUN 2 ===
 15:50:31 up 17:36,  1 user,  load average: 53.32, 99.32, 110.26
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench storage`
    Finished `release` profile [optimized] target(s) in 0.05s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running tests/storage_runsc_bench.rs (target/release/build/rvisor-image/52902efda3c3c7ff/out/storage_runsc_bench-52902efda3c3c7ff)
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66712 bytes)
RVIM fixture: image_id=194eb090ddb798c8.. (215 inodes, 2 data blobs, payload=4194304 B, nested_files=200, ingest=17.72 ms, materialize=1640.00 ms)
runsc: release-20261123.2 (platform=systrap)
--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs(seq=6629.1MiB/s/0.603ms, rand=0.81us, walk=0.913ms, sw=158.45us, fsync=8738.8us) | vol(lock=3.14us, lock_fsync=779.4us, tree=51.90ms, seq_rw=2701.6MiB/s) | coldstart(cold=4.73ms[read=2.680ms], warm=1.15ms[read=0.554ms])
  [runsc  run 1/3] rootfs(seq=762.1MiB/s/5.248ms, rand=38.31us, walk=57.818ms, sw=422.31us, fsync=7587.7us) | vol(lock=78.10us, lock_fsync=1113.9us, tree=237.02ms, seq_rw=888.2MiB/s) | coldstart(cold=100.41ms[read=8.230ms], warm=67.09ms[read=4.400ms])
  [native run 2/3] rootfs(seq=7832.6MiB/s/0.511ms, rand=0.98us, walk=0.869ms, sw=39.77us, fsync=26256.0us) | vol(lock=4.12us, lock_fsync=24233.0us, tree=30.90ms, seq_rw=2273.2MiB/s) | coldstart(cold=3.47ms[read=2.945ms], warm=1.07ms[read=0.467ms])
  [runsc  run 2/3] rootfs(seq=1521.8MiB/s/2.628ms, rand=21.89us, walk=58.361ms, sw=501.71us, fsync=4839.0us) | vol(lock=51.96us, lock_fsync=3423.5us, tree=334.58ms, seq_rw=878.9MiB/s) | coldstart(cold=77.40ms[read=4.444ms], warm=79.97ms[read=4.067ms])
  [native run 3/3] rootfs(seq=9216.4MiB/s/0.434ms, rand=0.76us, walk=0.841ms, sw=52.75us, fsync=5389.4us) | vol(lock=3.08us, lock_fsync=788.1us, tree=43.02ms, seq_rw=2301.7MiB/s) | coldstart(cold=4.15ms[read=2.954ms], warm=1.57ms[read=0.570ms])
  [runsc  run 3/3] rootfs(seq=658.2MiB/s/6.077ms, rand=27.90us, walk=62.055ms, sw=558.07us, fsync=4668.4us) | vol(lock=89.27us, lock_fsync=1475.4us, tree=255.64ms, seq_rw=954.0MiB/s) | coldstart(cold=60.45ms[read=5.454ms], warm=50.73ms[read=4.090ms])
--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | runsc / native | rvisor |
|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 7832.6 MiB/s [6629.1 .. 9216.4] | 762.1 MiB/s [658.2 .. 1521.8] | 10.28x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_seq_read_ms (4 MiB total) | 0.511 ms [0.434 .. 0.603] | 5.248 ms [2.628 .. 6.077] | 10.28x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.81 us/op [0.76 .. 0.98] | 27.90 us/op [21.89 .. 38.31] | 34.57x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_walk_ms (200 nested files lstat) | 0.869 ms [0.841 .. 0.913] | 58.361 ms [57.818 .. 62.055] | 67.17x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_write_us (200 x 4 KiB create+write) | 52.75 us/file [39.77 .. 158.45] | 501.71 us/file [422.31 .. 558.07] | 9.51x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 8738.8 us/file [5389.4 .. 26256.0] | 4839.0 us/file [4668.4 .. 7587.7] | 0.55x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 3.14 us/txn [3.08 .. 4.12] | 78.10 us/txn [51.96 .. 89.27] | 24.84x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 788.1 us/txn [779.4 .. 24233.0] | 1475.4 us/txn [1113.9 .. 3423.5] | 1.87x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 43.02 ms [30.90 .. 51.90] | 255.64 ms [237.02 .. 334.58] | 5.94x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 2301.7 MiB/s [2273.2 .. 2701.6] | 888.2 MiB/s [878.9 .. 954.0] | 2.59x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 4.15 ms [3.47 .. 4.73] | 77.40 ms [60.45 .. 100.41] | 18.66x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 2.945 ms [2.680 .. 2.954] | 5.454 ms [4.444 .. 8.230] | 1.85x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 1.15 ms [1.07 .. 1.57] | 67.09 ms [50.73 .. 79.97] | 58.20x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.554 ms [0.467 .. 0.570] | 4.090 ms [4.067 .. 4.400] | 7.39x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 14.57s
    Finished `release` profile [optimized] target(s) in 0.04s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running tests/snapshot_runsc_bench.rs (target/release/build/rvisor-warden/325d35c2f1c3d229/out/snapshot_runsc_bench-325d35c2f1c3d229)
running 1 test
test bench_three_column_startup_and_live_snapshot_restore ... 
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true
| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 2.11 ms (1.88..2.33) | 57.99 ms (56.93..59.16) | 12.00 ms (11.53..12.32) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 9.93 ms (9.44..11.49) | 21.38 ms (20.70..23.36) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 2.19 ms (0.83..2.35) | 0.24 ms (0.24..0.32) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 82.68 ms (69.09..91.94) | 29.59 ms (25.19..45.12) | 29.18 ms (21.79..62.22) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 0.23 ms (0.23..0.26) | 0.04 ms (0.03..0.04) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.72 ms (1.24..1.84) | 2.36 ms (2.03..8.89) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 117.61 ms (98.39..127.72) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 113.67 ms (95.24..126.04) | 11.01 ms (7.04..13.51) | 14.00 ms (13.72..16.02) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 114.03 ms (98.71..130.27) | 589.48 ms (516.77..659.87) | 284.00 ms (250.56..289.67) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 107.30 ms (74.95..141.84) | 25.17 ms (21.88..34.69) | 16.37 ms (10.97..17.95) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 98.79 ms (73.75..130.29) | 26.34 ms (22.76..35.63) | 17.02 ms (11.60..18.51) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 99.27 ms (77.08..135.10) | 397.10 ms (306.91..682.98) | 173.99 ms (166.89..184.73) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 14.36 ms (10.71..61.66) | 8.97 ms (6.34..11.82) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 605.65 ms (223.26..643.29) | 181.43 ms (171.84..189.40) |
runsc_details:  ckpt_total=16840437 B (checkpoint.img=46473 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=149.88 ms (149.79..151.96)
discard_zero_pages=true
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16404 after_delta=16404
ptrace_details: full_data=16789504 B full_idx=1677 B delta_data=69632 B delta_idx=1710 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1677 B delta_data=69632 B delta_idx=1710 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 16.63s
exit=0
 15:51:03 up 17:37,  1 user,  load average: 54.08, 94.97, 108.46
=== STORAGE RUN 3 ===
 15:51:03 up 17:37,  1 user,  load average: 54.08, 94.97, 108.46
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench storage`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running tests/storage_runsc_bench.rs (target/release/build/rvisor-image/52902efda3c3c7ff/out/storage_runsc_bench-52902efda3c3c7ff)
running 1 test
test bench_storage_runsc_3col ... === rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===
host: linux/x86_64 (32 logical CPUs) | profile: release (full) | runs: 3
workload binary: static ELF via `musl-gcc (-static)` (66712 bytes)
RVIM fixture: image_id=390451696c79b539.. (215 inodes, 2 data blobs, payload=4194304 B, nested_files=200, ingest=16.25 ms, materialize=1757.67 ms)
runsc: release-20261123.2 (platform=systrap)
--- Raw Per-Run Measurements ---
  [native run 1/3] rootfs(seq=5433.5MiB/s/0.736ms, rand=0.57us, walk=1.076ms, sw=49.82us, fsync=10736.2us) | vol(lock=2.90us, lock_fsync=865.7us, tree=43.35ms, seq_rw=2694.0MiB/s) | coldstart(cold=3.82ms[read=2.602ms], warm=4.84ms[read=0.591ms])
  [runsc  run 1/3] rootfs(seq=1517.8MiB/s/2.635ms, rand=40.26us, walk=64.066ms, sw=480.58us, fsync=12290.5us) | vol(lock=146.18us, lock_fsync=758.7us, tree=341.16ms, seq_rw=834.7MiB/s) | coldstart(cold=169.24ms[read=6.577ms], warm=123.84ms[read=3.269ms])
  [native run 2/3] rootfs(seq=7026.6MiB/s/0.569ms, rand=0.97us, walk=0.890ms, sw=81.75us, fsync=6666.9us) | vol(lock=4.51us, lock_fsync=649.6us, tree=46.20ms, seq_rw=2037.8MiB/s) | coldstart(cold=3.30ms[read=2.520ms], warm=1.16ms[read=0.501ms])
  [runsc  run 2/3] rootfs(seq=530.3MiB/s/7.542ms, rand=44.76us, walk=52.940ms, sw=476.40us, fsync=5868.6us) | vol(lock=70.68us, lock_fsync=1141.7us, tree=308.04ms, seq_rw=526.4MiB/s) | coldstart(cold=214.08ms[read=15.073ms], warm=183.05ms[read=3.550ms])
  [native run 3/3] rootfs(seq=9015.9MiB/s/0.444ms, rand=0.78us, walk=1.542ms, sw=83.57us, fsync=8317.7us) | vol(lock=2.53us, lock_fsync=1001.0us, tree=49.77ms, seq_rw=2441.7MiB/s) | coldstart(cold=6.57ms[read=2.473ms], warm=2.97ms[read=0.316ms])
  [runsc  run 3/3] rootfs(seq=2164.6MiB/s/1.848ms, rand=26.08us, walk=47.797ms, sw=385.13us, fsync=7323.7us) | vol(lock=166.55us, lock_fsync=951.1us, tree=493.81ms, seq_rw=693.5MiB/s) | coldstart(cold=211.68ms[read=5.426ms], warm=193.43ms[read=2.388ms])
--- 3-Column Comparison Table (median [min .. max] across 3 run(s)) ---
| Workload / Metric | native Linux | runsc (release-20261123.2, --platform=systrap) | runsc / native | rvisor |
|---|---|---|---|---|
| rootfs_seq_read_mibs (4 MiB, 64 KiB chunks) | 7026.6 MiB/s [5433.5 .. 9015.9] | 1517.8 MiB/s [530.3 .. 2164.6] | 4.63x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_seq_read_ms (4 MiB total) | 0.569 ms [0.444 .. 0.736] | 2.635 ms [1.848 .. 7.542] | 4.63x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_rand_read_us (1000 x 4 KiB pread) | 0.78 us/op [0.57 .. 0.97] | 40.26 us/op [26.08 .. 44.76] | 51.93x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_walk_ms (200 nested files lstat) | 1.076 ms [0.890 .. 1.542] | 52.940 ms [47.797 .. 64.066] | 49.22x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_write_us (200 x 4 KiB create+write) | 81.75 us/file [49.82 .. 83.57] | 476.40 us/file [385.13 .. 480.58] | 5.83x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| rootfs_small_fsync_us (50 x 4 KiB write+fsync) | 8317.7 us/file [6666.9 .. 10736.2] | 7323.7 us/file [5868.6 .. 12290.5] | 0.88x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_unlock_us (200 x fcntl+pwrite) | 2.90 us/txn [2.53 .. 4.51] | 146.18 us/txn [70.68 .. 166.55] | 50.40x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync) | 865.7 us/txn [649.6 .. 1001.0] | 951.1 us/txn [758.7 .. 1141.7] | 1.10x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_create_tree_ms (500 x 1 KiB across 20 dirs) | 46.20 ms [43.35 .. 49.77] | 341.16 ms [308.04 .. 493.81] | 7.38x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| vol_seq_rw_mibs (4 MiB write + 4 MiB verified read) | 2441.7 MiB/s [2037.8 .. 2694.0] | 693.5 MiB/s [526.4 .. 834.7] | 3.52x slower | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit) | 3.82 ms [3.30 .. 6.57] | 211.68 ms [169.24 .. 214.08] | 55.42x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read) | 2.520 ms [2.473 .. 2.602] | 6.577 ms [5.426 .. 15.073] | 2.61x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit) | 2.97 ms [1.16 .. 4.84] | 183.05 ms [123.84 .. 193.43] | 61.67x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
| coldstart_warm_read_ms (warm cache, in-guest 4 MiB read) | 0.501 ms [0.316 .. 0.591] | 3.269 ms [2.388 .. 3.550] | 6.53x | — (rvisor-warden guest rootfs/volume/pager runtime not yet wired) |
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 25.05s
    Finished `release` profile [optimized] target(s) in 0.15s
    Finished `release` profile [optimized] target(s) in 0.07s
     Running tests/snapshot_runsc_bench.rs (target/release/build/rvisor-warden/325d35c2f1c3d229/out/snapshot_runsc_bench-325d35c2f1c3d229)
running 1 test
test bench_three_column_startup_and_live_snapshot_restore ... 
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true
| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 4.54 ms (3.32..5.94) | 152.13 ms (150.68..211.67) | 28.54 ms (16.37..38.64) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 21.36 ms (15.18..26.38) | 28.95 ms (23.35..35.08) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 1.59 ms (1.47..2.77) | 0.30 ms (0.24..0.32) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 183.33 ms (25.39..394.15) | 91.66 ms (62.52..104.94) | 88.19 ms (31.12..206.89) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 0.08 ms (0.06..0.09) | 0.04 ms (0.03..0.05) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.87 ms (1.44..6.63) | 1.64 ms (1.58..8.27) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 129.18 ms (127.52..246.09) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 121.52 ms (114.72..238.06) | 18.69 ms (14.12..34.08) | 34.18 ms (21.36..34.21) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 127.80 ms (121.94..273.38) | 565.66 ms (412.05..883.79) | 593.99 ms (354.26..612.66) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 134.94 ms (77.46..168.18) | 57.12 ms (56.09..63.71) | 31.70 ms (28.76..42.84) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 133.81 ms (74.87..163.42) | 70.96 ms (60.96..75.54) | 32.58 ms (28.76..42.84) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 136.69 ms (78.08..183.36) | 416.93 ms (383.80..772.35) | 398.84 ms (292.57..650.51) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 98.81 ms (40.95..103.25) | 24.75 ms (17.81..27.77) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 749.71 ms (508.75..1190.78) | 456.44 ms (408.43..605.59) |
runsc_details:  ckpt_total=16840436 B (checkpoint.img=46472 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=148.85 ms (82.37..767.98)
discard_zero_pages=true
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16404 after_delta=16404
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16404 after_delta=16404
ptrace_details: full_data=16789504 B full_idx=1677 B delta_data=69632 B delta_idx=1710 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1677 B delta_data=69632 B delta_idx=1710 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 24.11s
exit=0
 15:51:52 up 17:37,  1 user,  load average: 85.15, 97.50, 108.63
```

</details>

## Two-Machine Remote Stack Scoreboard (EC2 c7i.xlarge, Issue #859 / #356)

- **Commit:** `d1fab8803db079cb9582b9eaa87ab93c24058399` (`main`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`rvisor`, `rvisor-infra-scheduler`, `rvisor-infra-api`, `rvisor-infra-data`, `rvisor-worker`, `rvisor-warden`), Python 3.12.3
- **Machines & network:** 2× AWS EC2 `c7i.xlarge` (4 vCPU Intel Xeon Platinum 8488C, 8 GiB RAM, Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws`), single AZ (`us-east-1c`), single VPC private subnet, intra-SG TCP open between the two VMs, zero external ingress. Inter-VM ICMP ping RTT: `0.380 / 0.515 / 0.641 ms` (min / avg / max, mdev `0.084 ms`, 5 packets, 0% packet loss).
- **Exact commands:**
  - Server (Machine A):
    `rvisor local up --mode real --worker real --bin-dir target/release --listen <HOST_A_IP>:18080 --api-key-file <api_key_file> --client-env <client_env_file>`
  - Client (Machine B, 3 back-to-back trials with `<client_env_file>` sourced):
    `python3 e2e/run_e2e.py --tier g1,rpc,remote --remote-iters 20`

### 3-Run Summary (`n=20` real-guest lifecycles / trial = 60 total; `n=200` `GET /v1/sandboxes/<id>` polls / trial = 600 total)

| Metric | Run 1 | Run 2 | Run 3 | Notes |
|---|---|---|---|---|
| Inter-VM ping RTT (min / avg / max) | `0.380 / 0.515 / 0.641 ms` | *(same host pair)* | *(same host pair)* | 5 packets, 0% loss, mdev `0.084 ms` |
| `get_sandbox_rtt_ms` p50 (min–max, `n=200`) | `0.614 ms` (`0.336–0.840`) | `0.617 ms` (`0.349–1.063`) | `0.789 ms` (`0.406–1.029`) | HTTP keep-alive `GET /v1/sandboxes/<id>` |
| `create_to_ready_ms` p50 (min–max, `n=20`) | `27.203 ms` (`24.392–28.407`) | `26.192 ms` (`24.856–30.478`) | `26.872 ms` (`24.866–28.772`) | Real-guest lifecycle (`rvisor-worker` + `rvisor-warden`) |
| `terminate_to_exit_ms` p50 (min–max, `n=20`) | `29.291 ms` (`21.820–32.117`) | `29.782 ms` (`27.615–37.049`) | `27.671 ms` (`24.965–30.906`) | SIGTERM delivery to recorded exit |
| `remote.auth_enforced` (`401` without key) | `1.09 ms` | `1.13 ms` | `1.59 ms` | Unauthenticated `GET` rejected with HTTP 401 |
| Exit code `0` / SIGTERM retries | `20/20` / `0` | `20/20` / `0` | `20/20` / `0` | `60/60` exit code `0`, `0` retries overall |
| Suite result (`g1,rpc,remote`) | `9 passed, 1 skipped, 0 failed` | `9 passed, 1 skipped, 0 failed` | `9 passed, 1 skipped, 0 failed` | `rpc.rvrp_endpoint` skipped (see below) |

### Findings & Follow-ups

- `get_sandbox_rtt_ms` p50 (`0.614–0.789 ms`) sits just `~0.10–0.27 ms` above the raw inter-VM ICMP ping (`0.515 ms` avg), confirming minimal HTTP/JSON/keep-alive overhead across two hosts on a private VPC subnet.
- `rpc.rvrp_endpoint` reported `[SKIP] RVISOR_RPC_URL not set (server without RVRP)` in all 3 trials because `rvisor local up --listen <HOST_A_IP>:18080 --client-env` wrote `RVISOR_API_URL`, `RVISOR_API_KEY`, and `RVISOR_SPEC_DIGEST` without emitting a remote `RVISOR_RPC_URL` into `--client-env` (follow-up tracked in `devex`).
- `--tier shell` (interactive Ubuntu bash PTY across two machines) awaits the remaining `#356` shell seam PRs (`#422`, `#694`, `#695`).

### Not Measured Here

- `RVRP` v2 (`rvrp://` / `rvrps://`) cross-host transport
- `--tier shell` two-machine interactive PTY
- Cross-AZ or cross-region WAN links
- `arm64` EC2 instances

<details><summary>verbatim raw output — server startup + client ping RTT & 3 back-to-back trials (Issue #859)</summary>

#### Server metadata & startup (`req-859-server.txt`, header + tail)

```text
role: server
commit: d1fab8803db079cb9582b9eaa87ab93c24058399
Linux 7.0.0-1018-aws
Ubuntu 24.04.5 LTS
CPU(s):                                  4
Model name:                              Intel(R) Xeon(R) Platinum 8488C
               total        used        free      shared  buff/cache   available
Mem:               7           0           6           0           1           6
rustc 1.100.0 (0ef1bc386 2026-11-09)
    Updating crates.io index
   Compiling xtask v0.1.0 (<repo>/crates/xtask)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.19s
     Running `target/debug/xtask fixtures --arch x86_64`
==> Built musl-static x86_64 fixtures in <repo>/target/fixtures/x86_64-linux-musl
 Downloading crates ...
...
   Compiling rvisor-infra-data v0.1.0 (<repo>/crates/rvisor-infra-data)
    Finished `release` profile [optimized] target(s) in 3m 40s
step=build exit=0
step=stack_start exit=0
RVISOR_API_URL=http://<HOST_A_IP>:18080
RVISOR_API_KEY=<redacted>
RVISOR_SPEC_DIGEST=364e74796837b1a5f9d43fee269bc94d18e7a723050b5c8b7e9deca4ffd6522e
step=coord exit=0
```

#### Client output — ping RTT + 3 back-to-back `e2e/run_e2e.py` trials (verbatim)

```text
role: client
commit: d1fab8803db079cb9582b9eaa87ab93c24058399
Linux 7.0.0-1018-aws
Ubuntu 24.04.5 LTS
CPU(s):                                  4
Model name:                              Intel(R) Xeon(R) Platinum 8488C
               total        used        free      shared  buff/cache   available
Mem:               7           0           6           0           1           6
=== waiting for server ===
step=wait_server exit=0
=== inter-VM ping RTT ===
PING <HOST_A_IP> (<HOST_A_IP>) 56(84) bytes of data.
64 bytes from <HOST_A_IP>: icmp_seq=1 ttl=64 time=0.380 ms
64 bytes from <HOST_A_IP>: icmp_seq=2 ttl=64 time=0.493 ms
64 bytes from <HOST_A_IP>: icmp_seq=3 ttl=64 time=0.641 ms
64 bytes from <HOST_A_IP>: icmp_seq=4 ttl=64 time=0.544 ms
64 bytes from <HOST_A_IP>: icmp_seq=5 ttl=64 time=0.518 ms

--- <HOST_A_IP> ping statistics ---
5 packets transmitted, 5 received, 0% packet loss, time 4078ms
rtt min/avg/max/mdev = 0.380/0.515/0.641/0.084 ms
=== remote run 1 ===
=== rvisor e2e (Linux 7.0.0-1018-aws x86_64, Python 3.12.3, api_url=http://<HOST_A_IP>:18080) ===
[PASS] g1.health_and_workers                                 (  3.17 ms)  health=ok, workers=1
[PASS] g1.create_idempotent_get_list_terminate               (319.85 ms)  job_id=0:1, terminate=delivered, exit_code=0, exit_count=1
[PASS] g1.cold_boot_and_spot_tier                            (337.93 ms)  spot cold-boot job_id=0:2 cleaned up cleanly
[PASS] g1.missing_sandbox_404                                (  1.02 ms)  404 NotFoundError verified
[PASS] g1.app_lifecycle                                      (332.01 ms)  App.run() created and cleaned up 0:3
[PASS] g1.real_guest_ready_sigterm_exit0                     (313.84 ms)  job_id=0:4 create_to_ready_ms=27.61 terminate_to_exit_ms=34.58 exit_code=0
[SKIP] rpc.rvrp_endpoint                                      (  0.00 ms)  RVISOR_RPC_URL not set (server without RVRP)
[PASS] remote.auth_enforced                                      (  1.09 ms)  GET without a key -> 401
[PASS] remote.health_and_workers                                 (  0.89 ms)  workers=1
[PASS] remote.guest_lifecycle                                    (6230.10 ms)  iters=20 create_to_ready_p50_ms=27.20 terminate_to_exit_p50_ms=29.29 exit_code=0; guest output not readable through the API yet (issue 356): exit status only
remote_summary={"api_url": "http://<HOST_A_IP>:18080", "create_to_ready_ms": {"max": 28.407, "min": 24.392, "n": 20, "p50": 27.203}, "exit_codes": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "get_sandbox_rtt_ms": {"max": 0.84, "min": 0.336, "n": 200, "p50": 0.614}, "guest_output": "not readable through the API yet (issue 356): exit status only", "iterations": 20, "ok": true, "sigterm_retries": 0, "terminate_to_exit_ms": {"max": 32.117, "min": 21.82, "n": 20, "p50": 29.291}, "transport": "http"}

Summary: 9 passed, 1 skipped, 0 failed (10 total)
step=remote_run_1 exit=0
=== remote run 2 ===
=== rvisor e2e (Linux 7.0.0-1018-aws x86_64, Python 3.12.3, api_url=http://<HOST_A_IP>:18080) ===
[PASS] g1.health_and_workers                                 (  3.88 ms)  health=ok, workers=1
[PASS] g1.create_idempotent_get_list_terminate               (303.14 ms)  job_id=0:25, terminate=delivered, exit_code=0, exit_count=1
[PASS] g1.cold_boot_and_spot_tier                            (332.04 ms)  spot cold-boot job_id=0:26 cleaned up cleanly
[PASS] g1.missing_sandbox_404                                (  1.15 ms)  404 NotFoundError verified
[PASS] g1.app_lifecycle                                      (331.73 ms)  App.run() created and cleaned up 0:27
[PASS] g1.real_guest_ready_sigterm_exit0                     (301.10 ms)  job_id=0:28 create_to_ready_ms=25.62 terminate_to_exit_ms=23.99 exit_code=0
[SKIP] rpc.rvrp_endpoint                                      (  0.00 ms)  RVISOR_RPC_URL not set (server without RVRP)
[PASS] remote.auth_enforced                                      (  1.13 ms)  GET without a key -> 401
[PASS] remote.health_and_workers                                 (  0.97 ms)  workers=1
[PASS] remote.guest_lifecycle                                    (6251.55 ms)  iters=20 create_to_ready_p50_ms=26.19 terminate_to_exit_p50_ms=29.78 exit_code=0; guest output not readable through the API yet (issue 356): exit status only
remote_summary={"api_url": "http://<HOST_A_IP>:18080", "create_to_ready_ms": {"max": 30.478, "min": 24.856, "n": 20, "p50": 26.192}, "exit_codes": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "get_sandbox_rtt_ms": {"max": 1.063, "min": 0.349, "n": 200, "p50": 0.617}, "guest_output": "not readable through the API yet (issue 356): exit status only", "iterations": 20, "ok": true, "sigterm_retries": 0, "terminate_to_exit_ms": {"max": 37.049, "min": 27.615, "n": 20, "p50": 29.782}, "transport": "http"}

Summary: 9 passed, 1 skipped, 0 failed (10 total)
step=remote_run_2 exit=0
=== remote run 3 ===
=== rvisor e2e (Linux 7.0.0-1018-aws x86_64, Python 3.12.3, api_url=http://<HOST_A_IP>:18080) ===
[PASS] g1.health_and_workers                                 (  9.59 ms)  health=ok, workers=1
[PASS] g1.create_idempotent_get_list_terminate               (310.60 ms)  job_id=0:49, terminate=delivered, exit_code=0, exit_count=1
[PASS] g1.cold_boot_and_spot_tier                            (332.43 ms)  spot cold-boot job_id=0:50 cleaned up cleanly
[PASS] g1.missing_sandbox_404                                (  1.02 ms)  404 NotFoundError verified
[PASS] g1.app_lifecycle                                      (341.94 ms)  App.run() created and cleaned up 0:51
[PASS] g1.real_guest_ready_sigterm_exit0                     (309.89 ms)  job_id=0:52 create_to_ready_ms=26.18 terminate_to_exit_ms=31.96 exit_code=0
[SKIP] rpc.rvrp_endpoint                                      (  0.00 ms)  RVISOR_RPC_URL not set (server without RVRP)
[PASS] remote.auth_enforced                                      (  1.59 ms)  GET without a key -> 401
[PASS] remote.health_and_workers                                 (  1.32 ms)  workers=1
[PASS] remote.guest_lifecycle                                    (6242.23 ms)  iters=20 create_to_ready_p50_ms=26.87 terminate_to_exit_p50_ms=27.67 exit_code=0; guest output not readable through the API yet (issue 356): exit status only
remote_summary={"api_url": "http://<HOST_A_IP>:18080", "create_to_ready_ms": {"max": 28.772, "min": 24.866, "n": 20, "p50": 26.872}, "exit_codes": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "get_sandbox_rtt_ms": {"max": 1.029, "min": 0.406, "n": 200, "p50": 0.789}, "guest_output": "not readable through the API yet (issue 356): exit status only", "iterations": 20, "ok": true, "sigterm_retries": 0, "terminate_to_exit_ms": {"max": 30.906, "min": 24.965, "n": 20, "p50": 27.671}, "transport": "http"}

Summary: 9 passed, 1 skipped, 0 failed (10 total)
step=remote_run_3 exit=0
```

</details>

## Live Spot Worker Drain Scoreboard (`--live --worker null|real`) — 2026-11-29

- **Commands (3 back-to-back `--release` runs each):**
  - `cargo xtask bench drain --live --worker null --jobs 100`
  - `cargo xtask bench drain --live --worker real --jobs 8`
- **Commit / branch:** `devex-bench-drain-live` (parent `9726fcb3`)
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`optimized`)
- **Machine:** Linux `6.18.58.1-microsoft-standard-WSL2` `x86_64`, AMD Ryzen 9 9950X3D 16-Core Processor (32 logical CPUs), 78 GiB RAM, shared host load average `24.39, 15.39, 18.49`
- **Protocol / guest setup:**
  - `live-null`: live loopback `rvisor-bench null-worker` process (`--reclaimable --reclaim-notice-ms 30000`), 100 active jobs, `DrainRequest` cordon + post-cordon `SpawnBatch` verified refused with `RefusalReason::Draining`, `TerminateRequest(grace_ms=5000)` + `ExitReport`/`ExitAck` for every job.
  - `live-real`: live loopback `rvisor-worker` + `rvisor-warden` (`RVISOR_PLATFORM=systrap`), 8 concurrent parked freestanding static `probe sleep` sandboxes, `DrainRequest` cordon + post-cordon `SpawnBatch` verified refused with `RefusalReason::Draining`, `TerminateRequest(grace_ms=5000)` + `ExitReport`/`ExitAck` for every sandbox.

### Summary (3 trials: median `[min .. max]`)

| Mode | Jobs | Unaccounted | Completeness | `drain_p50_ms` | `drain_p99_ms` | `total_drain_ms` | Within 30 s notice |
|---|---:|---:|---|---:|---:|---:|---|
| `live-null` (`null-worker`) | 100 | 0 | PASS (3/3) | 2.513 ms `[2.280 .. 2.883]` | 14.765 ms `[11.479 .. 15.804]` | 14.785 ms `[11.506 .. 15.811]` | true (3/3) |
| `live-real` (`rvisor-worker` + `rvisor-warden`, `systrap`) | 8 | 0 | PASS (3/3) | 33.496 ms `[33.038 .. 40.881]` | 33.529 ms `[33.053 .. 40.897]` | 33.529 ms `[33.053 .. 40.897]` | true (3/3) |

### Decision

- Both `live-null` (100 active jobs) and `live-real` (8 live `rvisor-warden` sandboxes) achieve 100% drain completeness (`unaccounted_jobs = 0`), enforce live cordon refusal (`RefusalReason::Draining`), and finish in ~15 ms (`live-null`) and ~34 ms (`live-real`) — ~880x under the 30,000 ms spot reclaim notice budget.
- Default `--jobs` is kept at `100` for `--sim` / `--live --worker null` and `8` for `--live --worker real` so real-warden drain finishes comfortably in seconds.

<details>
<summary>Raw output (3 back-to-back trials each)</summary>

```text
--- live-null trial 1 ---
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: live-null | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 100
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 0
  graceful_stops      : 0
  graceful_terminates : 100
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 2.883 ms
  drain_p95_ms        : 11.307 ms
  drain_p99_ms        : 11.479 ms
  drain_max_ms        : 11.505 ms
  total_drain_ms      : 11.506 ms  (within 30000 ms notice: true)

--- live-null trial 2 ---
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: live-null | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 100
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 0
  graceful_stops      : 0
  graceful_terminates : 100
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 2.280 ms
  drain_p95_ms        : 14.585 ms
  drain_p99_ms        : 14.765 ms
  drain_max_ms        : 14.784 ms
  total_drain_ms      : 14.785 ms  (within 30000 ms notice: true)

--- live-null trial 3 ---
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: live-null | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 100
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 0
  graceful_stops      : 0
  graceful_terminates : 100
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 2.513 ms
  drain_p95_ms        : 15.641 ms
  drain_p99_ms        : 15.804 ms
  drain_max_ms        : 15.810 ms
  total_drain_ms      : 15.811 ms  (within 30000 ms notice: true)

--- live-real trial 1 ---
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: live-real | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 8
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 0
  graceful_stops      : 0
  graceful_terminates : 8
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 40.881 ms
  drain_p95_ms        : 40.897 ms
  drain_p99_ms        : 40.897 ms
  drain_max_ms        : 40.897 ms
  total_drain_ms      : 40.897 ms  (within 30000 ms notice: true)

--- live-real trial 2 ---
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: live-real | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 8
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 0
  graceful_stops      : 0
  graceful_terminates : 8
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 33.496 ms
  drain_p95_ms        : 33.529 ms
  drain_p99_ms        : 33.529 ms
  drain_max_ms        : 33.529 ms
  total_drain_ms      : 33.529 ms  (within 30000 ms notice: true)

--- live-real trial 3 ---
=== rvisor drain scoreboard (completeness first, speed second) ===
mode: live-real | host: linux/x86_64 (32 CPUs) | notice_window: 30000 ms

Completeness (primary invariant):
  total_jobs          : 8
  unaccounted_jobs    : 0  (target: 0)
  graceful_moves      : 0
  graceful_stops      : 0
  graceful_terminates : 8
  hard_kills          : 0
  completeness        : PASS

Speed (secondary):
  drain_p50_ms        : 33.038 ms
  drain_p95_ms        : 33.053 ms
  drain_p99_ms        : 33.053 ms
  drain_max_ms        : 33.053 ms
  total_drain_ms      : 33.053 ms  (within 30000 ms notice: true)
```

</details>

---

## S7 Snapshot Size-Scaling & Multi-Clone PSS Density Scoreboard (`cargo xtask bench snapshot`)

- **Base commit:** `a212495c` + S7 `snapshot` scoreboard implementation (this PR)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **Machine:** Linux x86_64 (kernel `6.18.58.1-microsoft-standard-WSL2`, AMD Ryzen 9 9950X3D 16-Core / 32 threads, 78 GiB RAM, shared machine; pre-run loadavg `9.72 14.48 10.64`, post-run loadavg `8.61 14.08 10.55`)
- **Comparator:** `runsc version release-20261123.2`, `--platform=systrap` (rootless OCI under `unshare -Urm`; empirically verified that `runsc restore --background=true --detach` shares a single read-only `--image-path` checkpoint directory across concurrent restores using distinct container IDs and bundle dirs)
- **rvisor platform:** `RVISOR_PLATFORM=systrap`
- **Exact commands:**
  ```sh
  cargo build --release --bin rvisor-warden --bin rvisor-worker --bin rvisor-infra-api --bin rvisor-infra-scheduler --bin rvisor-bench
  for trial in 1 2 3; do
    cargo xtask bench snapshot --sizes 4m,64m,256m --clones 1,4,8 --density-size 16m --bin-dir target/release
  done
  ```

### 3-Trial Summary (min .. max across 3 back-to-back runs)

#### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | `runsc` (`release-20261123.2`, `systrap`) | `rvisor` (`RVISOR_PLATFORM=systrap`) |
|---|---|---|---|
| 4 MiB (1024 pages) | n/a | ckpt `12.61 .. 14.02 ms`, restore `32.40 .. 35.16 ms`, img `4158 KiB` | snap `9.98 .. 11.20 ms` (stw `0.19 .. 0.27 ms`), lazy restore `3.15 .. 3.41 ms`, data `4120 KiB` |
| 64 MiB (16384 pages) | n/a | ckpt `35.40 .. 61.80 ms`, restore `35.00 .. 38.46 ms`, img `65598 KiB` | snap `106.87 .. 113.21 ms` (stw `1.91 .. 2.34 ms`), lazy restore `4.80 .. 6.01 ms`, data `65560 KiB` |
| 256 MiB (65536 pages) | n/a | ckpt `153.14 .. 193.14 ms`, restore `35.60 .. 42.14 ms`, img `262206 KiB` | snap `403.32 .. 475.94 ms` (stw `9.35 .. 14.77 ms`), lazy restore `11.71 .. 13.82 ms`, data `262168 KiB` |

#### Part B: Multi-Clone Density (16 MiB dirty per clone, live concurrent host PSS)

| Clones (N) | native (host) | `runsc` (`release-20261123.2`, `systrap`, shared ro `--image-path`) | `rvisor` (`RVISOR_PLATFORM=systrap`, clone wardens + separate `worker_pss`) |
|---|---|---|---|
| 1 | `16404 .. 16408 KiB` (`16404.0 .. 16408.0 KiB/clone`), priv_dirty `16404 .. 16408 KiB`, lat p50 `5.05 .. 5.66 ms`, 1 proc | `42454 .. 44158 KiB` (`42454.0 .. 44158.0 KiB/clone`), priv_dirty `25896 .. 26284 KiB`, lat p50 `34.06 .. 38.02 ms`, 5 procs | `7296 .. 7410 KiB` (`7296.0 .. 7410.0 KiB/clone`), priv_dirty `2092 .. 2096 KiB`, lat p50 `10.44 .. 13.21 ms`, 2 procs; `worker_pss 1692 .. 1722 KiB` |
| 4 | `65580 .. 65584 KiB` (`16395.0 .. 16396.0 KiB/clone`), priv_dirty `65568 .. 65572 KiB`, lat p50 `5.54 .. 6.18 ms`, 4 procs | `138040 .. 138781 KiB` (`34510.0 .. 34695.2 KiB/clone`), priv_dirty `103816 .. 104488 KiB`, lat p50 `39.94 .. 46.76 ms`, 20 procs | `13918 .. 13995 KiB` (`3479.5 .. 3498.8 KiB/clone`), priv_dirty `8368 .. 8376 KiB`, lat p50 `20.83 .. 22.65 ms`, 8 procs; `worker_pss 1728 .. 1804 KiB` |
| 8 | `131152 .. 131156 KiB` (`16394.0 .. 16394.5 KiB/clone`), priv_dirty `131144 .. 131148 KiB`, lat p50 `5.88 .. 6.14 ms`, 8 procs | `244580 .. 247810 KiB` (`30572.5 .. 30976.2 KiB/clone`), priv_dirty `208628 .. 210004 KiB`, lat p50 `46.39 .. 59.86 ms`, 40 procs | `22518 .. 22582 KiB` (`2814.8 .. 2822.8 KiB/clone`), priv_dirty `16748 .. 16752 KiB`, lat p50 `33.71 .. 34.19 ms`, 16 procs; `worker_pss 1868 .. 1919 KiB` |

### What Is Decided vs Open

- **Decided:**
  - `runsc restore --background=true --detach` supports sharing one read-only `--image-path` directory across `N` concurrent restores with distinct container IDs and bundle dirs (no per-clone checkpoint copy needed).
  - Across 4–256 MiB dirty working sets, `rvisor` lazy restore is **3x–10x faster** than `runsc` restore (`3.15–13.82 ms` vs `32.40–42.14 ms`) and holds the parent stopped for only `0.19–14.77 ms` (`stw_ms`) vs `runsc`'s full checkpoint pause (`12.61–193.14 ms`).
  - Under 8 concurrent clones of a 16 MiB dirty snapshot, `rvisor` uses **`2.75 MiB/clone`** (`22.0 MiB` total clone wardens + `1.9 MiB` shared `rvisor-worker`) vs **`30.0 MiB/clone`** (`239–242 MiB` total) for `runsc` (~10.9x lower host PSS/clone) and **`16.0 MiB/clone`** for native eager-dirty processes (~5.8x lower), because demand-paged clones do not fault untouched snapshot pages and share warden text/RO mappings.
- **Not yet decided / follow-up:**
  - Total durable snapshot wall time at 64–256 MiB is ~2.5x–2.8x slower on `rvisor` (`107–113 ms` at 64 MiB, `403–476 ms` at 256 MiB) than `runsc` (`35–62 ms` at 64 MiB, `153–193 ms` at 256 MiB); worth profiling chunk hashing/fsync in `LocalDirStore` in a separate storage/kernel pass.
  - At `N=4` (Trial 2) and `N=8` (all 3 trials), one or more `runsc` helper processes could not open `/proc/<pid>/smaps_rollup` and fell back to `VmRSS` (`[VmRSS fallback]`); `private_dirty` and `total_pss` for `rvisor` and `native` used `smaps_rollup` on 100% of processes.
  - Not measured on arm64 Linux, bare-metal Linux, or `>256 MiB` dirty sizes (e.g., `1g`/`4g`) in this run.

<details>
<summary>Raw 3-trial output (click to expand)</summary>

```text
================ TRIAL 1 / 3 ================
=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (`probe snapshot <pages> <naps>`) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap)

### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 4 MiB (1024 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 14.02 ms, restore 32.64 ms, img 4158 KiB | snap 10.99 ms (stw 0.19 ms), lazy restore 3.41 ms, data 4120 KiB |
| 64 MiB (16384 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 61.80 ms, restore 35.00 ms, img 65598 KiB | snap 111.41 ms (stw 2.05 ms), lazy restore 4.97 ms, data 65560 KiB |
| 256 MiB (65536 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 192.79 ms, restore 35.60 ms, img 262206 KiB | snap 475.94 ms (stw 9.89 ms), lazy restore 13.82 ms, data 262168 KiB |

### Part B: Multi-Clone Density (16 MiB dirty per clone, live concurrent host PSS)

| Clones (N) | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 1 | total 16404 KiB (16404.0 KiB/clone), priv_dirty 16404 KiB, lat p50/max 5.66/5.66 ms, procs=1 | total 42454 KiB (42454.0 KiB/clone), priv_dirty 25976 KiB, lat p50/max 38.02/38.02 ms, procs=5; shared ro image-path | total 7344 KiB (7344.0 KiB/clone), priv_dirty 2092 KiB, lat p50/max 11.12/11.12 ms, procs=2; worker_pss=1692 KiB |
| 4 | total 65584 KiB (16396.0 KiB/clone), priv_dirty 65572 KiB, lat p50/max 6.18/6.33 ms, procs=4 | total 138591 KiB (34647.8 KiB/clone), priv_dirty 104236 KiB, lat p50/max 43.97/44.55 ms, procs=20; shared ro image-path | total 13960 KiB (3490.0 KiB/clone), priv_dirty 8376 KiB, lat p50/max 22.65/24.75 ms, procs=8; worker_pss=1728 KiB |
| 8 | total 131156 KiB (16394.5 KiB/clone), priv_dirty 131148 KiB, lat p50/max 6.05/6.93 ms, procs=8 | total 247040 KiB (30880.0 KiB/clone), priv_dirty 209212 KiB, lat p50/max 59.86/61.47 ms, procs=40 [VmRSS fallback]; shared ro image-path | total 22570 KiB (2821.2 KiB/clone), priv_dirty 16748 KiB, lat p50/max 34.07/38.99 ms, procs=16; worker_pss=1919 KiB |

================ TRIAL 2 / 3 ================
=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (`probe snapshot <pages> <naps>`) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap)

### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 4 MiB (1024 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 13.66 ms, restore 35.16 ms, img 4158 KiB | snap 11.20 ms (stw 0.27 ms), lazy restore 3.27 ms, data 4120 KiB |
| 64 MiB (16384 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 38.67 ms, restore 38.46 ms, img 65598 KiB | snap 113.21 ms (stw 2.34 ms), lazy restore 6.01 ms, data 65560 KiB |
| 256 MiB (65536 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 193.14 ms, restore 42.14 ms, img 262206 KiB | snap 451.82 ms (stw 14.77 ms), lazy restore 13.07 ms, data 262168 KiB |

### Part B: Multi-Clone Density (16 MiB dirty per clone, live concurrent host PSS)

| Clones (N) | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 1 | total 16408 KiB (16408.0 KiB/clone), priv_dirty 16408 KiB, lat p50/max 5.52/5.52 ms, procs=1 | total 43561 KiB (43561.0 KiB/clone), priv_dirty 25896 KiB, lat p50/max 35.14/35.14 ms, procs=5; shared ro image-path | total 7296 KiB (7296.0 KiB/clone), priv_dirty 2092 KiB, lat p50/max 13.21/13.21 ms, procs=2; worker_pss=1717 KiB |
| 4 | total 65580 KiB (16395.0 KiB/clone), priv_dirty 65568 KiB, lat p50/max 5.54/5.78 ms, procs=4 | total 138040 KiB (34510.0 KiB/clone), priv_dirty 103816 KiB, lat p50/max 46.76/47.14 ms, procs=20 [VmRSS fallback]; shared ro image-path | total 13918 KiB (3479.5 KiB/clone), priv_dirty 8368 KiB, lat p50/max 20.89/23.15 ms, procs=8; worker_pss=1804 KiB |
| 8 | total 131152 KiB (16394.0 KiB/clone), priv_dirty 131144 KiB, lat p50/max 6.14/7.18 ms, procs=8 | total 247810 KiB (30976.2 KiB/clone), priv_dirty 210004 KiB, lat p50/max 46.39/54.65 ms, procs=40 [VmRSS fallback]; shared ro image-path | total 22518 KiB (2814.8 KiB/clone), priv_dirty 16752 KiB, lat p50/max 34.19/39.36 ms, procs=16; worker_pss=1868 KiB |

================ TRIAL 3 / 3 ================
=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (`probe snapshot <pages> <naps>`) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap)

### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 4 MiB (1024 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 12.61 ms, restore 32.40 ms, img 4158 KiB | snap 9.98 ms (stw 0.19 ms), lazy restore 3.15 ms, data 4120 KiB |
| 64 MiB (16384 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 35.40 ms, restore 38.01 ms, img 65598 KiB | snap 106.87 ms (stw 1.91 ms), lazy restore 4.80 ms, data 65560 KiB |
| 256 MiB (65536 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 153.14 ms, restore 39.16 ms, img 262206 KiB | snap 403.32 ms (stw 9.35 ms), lazy restore 11.71 ms, data 262168 KiB |

### Part B: Multi-Clone Density (16 MiB dirty per clone, live concurrent host PSS)

| Clones (N) | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 1 | total 16404 KiB (16404.0 KiB/clone), priv_dirty 16404 KiB, lat p50/max 5.05/5.05 ms, procs=1 | total 44158 KiB (44158.0 KiB/clone), priv_dirty 26284 KiB, lat p50/max 34.06/34.06 ms, procs=5; shared ro image-path | total 7410 KiB (7410.0 KiB/clone), priv_dirty 2096 KiB, lat p50/max 10.44/10.44 ms, procs=2; worker_pss=1722 KiB |
| 4 | total 65584 KiB (16396.0 KiB/clone), priv_dirty 65572 KiB, lat p50/max 5.58/5.91 ms, procs=4 | total 138781 KiB (34695.2 KiB/clone), priv_dirty 104488 KiB, lat p50/max 39.94/43.76 ms, procs=20; shared ro image-path | total 13995 KiB (3498.8 KiB/clone), priv_dirty 8376 KiB, lat p50/max 20.83/23.12 ms, procs=8; worker_pss=1774 KiB |
| 8 | total 131156 KiB (16394.5 KiB/clone), priv_dirty 131148 KiB, lat p50/max 5.88/6.14 ms, procs=8 | total 244580 KiB (30572.5 KiB/clone), priv_dirty 208628 KiB, lat p50/max 52.08/56.66 ms, procs=40 [VmRSS fallback]; shared ro image-path | total 22582 KiB (2822.8 KiB/clone), priv_dirty 16752 KiB, lat p50/max 33.71/42.25 ms, procs=16; worker_pss=1903 KiB |
```

</details>


## Live-worker upgrade cutover benchmark (`cargo xtask bench cutover`, Phase 2 Step 15)

Hermetic, single-binary comparison of two live-worker binary-cutover mechanisms in 100% safe Rust (`#![forbid(unsafe_code)]`, zero external binaries):

1. **Side-by-side spawn + `AF_UNIX` `SCM_RIGHTS` handover:** Blue spawns a fresh Green child (`_cutover-scm-green`), waits for Green `READY` while Blue remains live, then freezes writes on `N` active sandbox control sockets, transfers all `N` FDs in safe `SCM_RIGHTS` batches (`rvisor_ring::send_all_fds`, chunked at `MAX_FDS_PER_MSG=128` safely below Linux `SCM_MAX_FD=253`) together with the serialized worker state envelope (`26 + 64*N` bytes, FNV-1a checksummed), verifies Green immediately exchanges a live ping-pong byte on all `N` sockets, and waits for Green's `ACK`. Blue stays alive until `ACK`, enabling instant lossless rollback if Green fails before `ACK`.
2. **In-place `execve` + inherited FDs + `memfd` state envelope:** A Blue worker helper (`_cutover-exec-blue`) holding `N` live sandbox control sockets freezes writes, writes the identical serialized state envelope into a `memfd` (`rvisor_ring::MemfdRegion`), clears `FD_CLOEXEC` on the `memfd`, sync socket, and all `N` control sockets (`rustix::io::fcntl_setfd`), and replaces itself in-place via `std::os::unix::process::CommandExt::exec` into `_cutover-exec-green`. Green safely adopts inherited FDs on Linux via `pidfd_open(self) + pidfd_getfd`, reads and verifies the state envelope via `MemfdRegion::read_at_private`, and immediately exchanges a live ping-pong byte on all `N` sockets. Because Blue is replaced before Green starts, the entire `execve` + ELF load + state parse + FD adoption window is part of `quiesce_pause_us`, and no rollback is available if Green fails after `execve`.

- **Command (3 back-to-back runs):** `cargo xtask bench cutover --fds 1,16,64,256 --iters 10` (default `--warmup 1`; interleaved per-iteration `SCM_RIGHTS` and `execve + memfd` measurements on the same monotonic clock)
- **Commit:** `ec8e617de6642eca8c3b7197f404449ff901cf89` (branch `devex-bench-worker-cutover`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo xtask bench` (`--release` profile)
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`; shared host 1-minute load average `2.06 .. 2.26` across the 3 trials.

### Spread across 3 back-to-back trials (p50 `min .. max` across trials; `n=10` measured iters per trial after 1 warm-up)

| FDs | SCM batches | State | Mechanism | `total_cutover_ms` p50 spread | `quiesce_pause_us` p50 spread | Quiesce ratio (`execve / SCM`) | Rollback |
|---:|---:|---:|---|---:|---:|---:|---|
| 1 | 1 | 90 B | `SCM_RIGHTS` (side-by-side) | `0.70 .. 0.73 ms` | **`70.4 .. 77.0 us`** | `8.09x .. 8.73x` | instant (Blue alive until ACK) |
| 1 | n/a | 90 B | `execve + memfd` (in-place) | `0.64 .. 0.67 ms` | `594.2 .. 622.9 us` | — | none (Blue replaced before Green starts) |
| 16 | 1 | 1050 B | `SCM_RIGHTS` (side-by-side) | `0.77 .. 0.79 ms` | **`88.1 .. 109.3 us`** | `5.74x .. 6.95x` | instant (Blue alive until ACK) |
| 16 | n/a | 1050 B | `execve + memfd` (in-place) | `0.67 .. 0.71 ms` | `600.6 .. 627.1 us` | — | none (Blue replaced before Green starts) |
| 64 | 1 | 4122 B | `SCM_RIGHTS` (side-by-side) | `0.91 .. 0.95 ms` | **`197.6 .. 205.0 us`** | `3.47x .. 3.67x` | instant (Blue alive until ACK) |
| 64 | n/a | 4122 B | `execve + memfd` (in-place) | `0.81 .. 0.82 ms` | `712.4 .. 729.2 us` | — | none (Blue replaced before Green starts) |
| 256 | 2 | 16410 B | `SCM_RIGHTS` (side-by-side) | `1.35 .. 1.42 ms` | **`473.4 .. 483.2 us`** | `2.14x .. 2.24x` | instant (Blue alive until ACK) |
| 256 | n/a | 16410 B | `execve + memfd` (in-place) | `1.27 .. 1.30 ms` | `1034.2 .. 1078.7 us` | — | none (Blue replaced before Green starts) |

### What Was Decided

- **Decided: use side-by-side spawn + `AF_UNIX` `SCM_RIGHTS` handover (chunked via `rvisor-ring`) for live `rvisor-worker` upgrades.**
  - Across all 4 FD counts (`1, 16, 64, 256`), `SCM_RIGHTS` delivers a **2.1x–8.7x shorter quiesce blackout pause** than in-place `execve + memfd` with zero range overlap across 3 trials (`70.4–483.2 us` vs `594.2–1078.7 us`). Moving process spawn + ELF load + runtime initialization ahead of the freeze keeps the blackout window below **0.5 ms** even at 256 active sandboxes.
  - Although `execve + memfd` saves `0.06–0.12 ms` in total cutover wall time (`0.64–1.30 ms` vs `0.70–1.42 ms`) by avoiding `fork` + Unix socket accept/handshake, it forces the entire `execve` + ELF load into the blackout window and destroys Blue before Green starts, eliminating instant rollback on Green startup failure.
  - Note on safe FD adoption: to preserve `#![forbid(unsafe_code)]`, `_cutover-exec-green` adopts inherited FDs via Linux `pidfd_open(self) + pidfd_getfd`. An `unsafe` worker calling `OwnedFd::from_raw_fd` directly would avoid those `N` syscalls (~0.3–1 us/FD), but the fixed ~550–600 us kernel `execve` + ELF load blackout floor (visible at `N=1`: `594.2–622.9 us`) still dominates and still provides no rollback.

### Not Measured Here

- **`systemd FDSTORE` (`NOTIFY_SOCKET` / `SD_LISTEN_FDS`):** requires systemd PID 1 and `NOTIFY_SOCKET`, which is absent in this WSL2 container environment.
- **`arm64` Linux and bare-metal Linux:** measured on x86-64 under WSL2 only.
- **Real `rvisor-worker` control-plane / journal reconnect and `N > 256` sandboxes:** this benchmark is hermetic and isolates the OS cutover transport (FD transfer + state envelope + socket liveness); scaling beyond ~480 FDs on hosts with default `ulimit -n 1024` requires raising `RLIMIT_NOFILE`.

<details>
<summary>Verbatim raw output from 3 back-to-back trials (commit ec8e617d, click to expand)</summary>

```text
================ TRIAL 1 / 3 (loadavg 2.26 1.65 3.05) ================
=== rvisor live-worker upgrade cutover benchmark (SCM_RIGHTS vs execve+memfd) ===
host: linux/x86_64 (32 CPUs) | iters=10 warmup=1 | SCM_RIGHTS batch_limit=128 (Linux SCM_MAX_FD=253)

| FDs | SCM batches | State | Mechanism | total_cutover_ms (min / p50 / p95 / max) | quiesce_pause_us (min / p50 / p95 / max) | Rollback |
|---:|---:|---:|---|---:|---:|---|
| 1 | 1 | 90 B | SCM_RIGHTS (side-by-side) | 0.69 / 0.71 / 0.78 / 0.78 | 65.8 / 72.8 / 81.7 / 81.7 | instant (Blue alive until ACK) |
| 1 | n/a | 90 B | execve + memfd (in-place) | 0.62 / 0.64 / 0.73 / 0.73 | 579.5 / 594.2 / 690.1 / 690.1 | none (Blue replaced before Green starts) |
| 16 | 1 | 1050 B | SCM_RIGHTS (side-by-side) | 0.73 / 0.77 / 0.83 / 0.83 | 82.0 / 96.3 / 111.3 / 111.3 | instant (Blue alive until ACK) |
| 16 | n/a | 1050 B | execve + memfd (in-place) | 0.65 / 0.67 / 0.76 / 0.76 | 586.5 / 600.6 / 660.9 / 660.9 | none (Blue replaced before Green starts) |
| 64 | 1 | 4122 B | SCM_RIGHTS (side-by-side) | 0.85 / 0.95 / 1.42 / 1.42 | 182.2 / 205.0 / 271.6 / 271.6 | instant (Blue alive until ACK) |
| 64 | n/a | 4122 B | execve + memfd (in-place) | 0.76 / 0.81 / 0.83 / 0.83 | 668.2 / 712.4 / 730.3 / 730.3 | none (Blue replaced before Green starts) |
| 256 | 2 | 16410 B | SCM_RIGHTS (side-by-side) | 1.28 / 1.37 / 2.03 / 2.03 | 463.7 / 473.4 / 520.0 / 520.0 | instant (Blue alive until ACK) |
| 256 | n/a | 16410 B | execve + memfd (in-place) | 1.22 / 1.27 / 1.47 / 1.47 | 1015.0 / 1054.7 / 1246.5 / 1246.5 | none (Blue replaced before Green starts) |

Quiesce blackout ratio (execve p50 / SCM_RIGHTS p50):
  fds=1    scm_quiesce_p50=   72.8 us | execve_quiesce_p50=  594.2 us | ratio=8.16x
  fds=16   scm_quiesce_p50=   96.3 us | execve_quiesce_p50=  600.6 us | ratio=6.24x
  fds=64   scm_quiesce_p50=  205.0 us | execve_quiesce_p50=  712.4 us | ratio=3.47x
  fds=256  scm_quiesce_p50=  473.4 us | execve_quiesce_p50= 1054.7 us | ratio=2.23x

================ TRIAL 2 / 3 (loadavg 2.06 1.63 3.02) ================
=== rvisor live-worker upgrade cutover benchmark (SCM_RIGHTS vs execve+memfd) ===
host: linux/x86_64 (32 CPUs) | iters=10 warmup=1 | SCM_RIGHTS batch_limit=128 (Linux SCM_MAX_FD=253)

| FDs | SCM batches | State | Mechanism | total_cutover_ms (min / p50 / p95 / max) | quiesce_pause_us (min / p50 / p95 / max) | Rollback |
|---:|---:|---:|---|---:|---:|---|
| 1 | 1 | 90 B | SCM_RIGHTS (side-by-side) | 0.71 / 0.73 / 0.89 / 0.89 | 62.0 / 77.0 / 112.0 / 112.0 | instant (Blue alive until ACK) |
| 1 | n/a | 90 B | execve + memfd (in-place) | 0.63 / 0.67 / 0.76 / 0.76 | 594.3 / 622.9 / 718.8 / 718.8 | none (Blue replaced before Green starts) |
| 16 | 1 | 1050 B | SCM_RIGHTS (side-by-side) | 0.74 / 0.79 / 1.35 / 1.35 | 84.1 / 109.3 / 162.2 / 162.2 | instant (Blue alive until ACK) |
| 16 | n/a | 1050 B | execve + memfd (in-place) | 0.66 / 0.71 / 0.77 / 0.77 | 598.4 / 627.1 / 699.3 / 699.3 | none (Blue replaced before Green starts) |
| 64 | 1 | 4122 B | SCM_RIGHTS (side-by-side) | 0.88 / 0.91 / 0.98 / 0.98 | 190.4 / 199.0 / 243.6 / 243.6 | instant (Blue alive until ACK) |
| 64 | n/a | 4122 B | execve + memfd (in-place) | 0.77 / 0.82 / 0.91 / 0.91 | 680.3 / 729.2 / 816.8 / 816.8 | none (Blue replaced before Green starts) |
| 256 | 2 | 16410 B | SCM_RIGHTS (side-by-side) | 1.28 / 1.35 / 1.84 / 1.84 | 464.4 / 483.2 / 699.3 / 699.3 | instant (Blue alive until ACK) |
| 256 | n/a | 16410 B | execve + memfd (in-place) | 1.22 / 1.27 / 1.48 / 1.48 | 1014.0 / 1034.2 / 1158.4 / 1158.4 | none (Blue replaced before Green starts) |

Quiesce blackout ratio (execve p50 / SCM_RIGHTS p50):
  fds=1    scm_quiesce_p50=   77.0 us | execve_quiesce_p50=  622.9 us | ratio=8.09x
  fds=16   scm_quiesce_p50=  109.3 us | execve_quiesce_p50=  627.1 us | ratio=5.74x
  fds=64   scm_quiesce_p50=  199.0 us | execve_quiesce_p50=  729.2 us | ratio=3.67x
  fds=256  scm_quiesce_p50=  483.2 us | execve_quiesce_p50= 1034.2 us | ratio=2.14x

================ TRIAL 3 / 3 (loadavg 2.06 1.63 3.02) ================
=== rvisor live-worker upgrade cutover benchmark (SCM_RIGHTS vs execve+memfd) ===
host: linux/x86_64 (32 CPUs) | iters=10 warmup=1 | SCM_RIGHTS batch_limit=128 (Linux SCM_MAX_FD=253)

| FDs | SCM batches | State | Mechanism | total_cutover_ms (min / p50 / p95 / max) | quiesce_pause_us (min / p50 / p95 / max) | Rollback |
|---:|---:|---:|---|---:|---:|---|
| 1 | 1 | 90 B | SCM_RIGHTS (side-by-side) | 0.66 / 0.70 / 0.76 / 0.76 | 60.3 / 70.4 / 96.7 / 96.7 | instant (Blue alive until ACK) |
| 1 | n/a | 90 B | execve + memfd (in-place) | 0.61 / 0.66 / 0.69 / 0.69 | 575.5 / 614.7 / 630.0 / 630.0 | none (Blue replaced before Green starts) |
| 16 | 1 | 1050 B | SCM_RIGHTS (side-by-side) | 0.72 / 0.77 / 0.95 / 0.95 | 72.7 / 88.1 / 167.0 / 167.0 | instant (Blue alive until ACK) |
| 16 | n/a | 1050 B | execve + memfd (in-place) | 0.65 / 0.69 / 0.81 / 0.81 | 581.4 / 612.3 / 743.4 / 743.4 | none (Blue replaced before Green starts) |
| 64 | 1 | 4122 B | SCM_RIGHTS (side-by-side) | 0.87 / 0.93 / 1.29 / 1.29 | 190.8 / 197.6 / 210.2 / 210.2 | instant (Blue alive until ACK) |
| 64 | n/a | 4122 B | execve + memfd (in-place) | 0.76 / 0.82 / 0.93 / 0.93 | 671.6 / 723.0 / 827.6 / 827.6 | none (Blue replaced before Green starts) |
| 256 | 2 | 16410 B | SCM_RIGHTS (side-by-side) | 1.32 / 1.42 / 2.30 / 2.30 | 473.8 / 480.9 / 1474.3 / 1474.3 | instant (Blue alive until ACK) |
| 256 | n/a | 16410 B | execve + memfd (in-place) | 1.24 / 1.30 / 1.60 / 1.60 | 1030.7 / 1078.7 / 1382.5 / 1382.5 | none (Blue replaced before Green starts) |

Quiesce blackout ratio (execve p50 / SCM_RIGHTS p50):
  fds=1    scm_quiesce_p50=   70.4 us | execve_quiesce_p50=  614.7 us | ratio=8.73x
  fds=16   scm_quiesce_p50=   88.1 us | execve_quiesce_p50=  612.3 us | ratio=6.95x
  fds=64   scm_quiesce_p50=  197.6 us | execve_quiesce_p50=  723.0 us | ratio=3.66x
  fds=256  scm_quiesce_p50=  480.9 us | execve_quiesce_p50= 1078.7 us | ratio=2.24x
```

</details>

## Serial SDK sandbox creates and idle memory

Three repetitions each retained eight fresh rvisor sandboxes on one worker. Each PID 1 wrote a unique marker and then slept. The driver proved that each sandbox could return the marker, empty stderr and exit status 7 through a fresh exec. It terminated and waited for every sandbox before the next trial.

The worker and local client ran on an Intel Xeon 6975P-C with 96 online CPUs and 743.8 GiB of memory, Ubuntu 24.04.5 LTS x86-64, Linux 7.0.0-1017-aws. The remote client ran on an Apple M5, macOS 26.5.1 arm64, using an SSH tunnel to that worker. Both clients used CPython 3.14.8. The stack used rustc 1.100.0 `--release`. To reproduce the runtime, merge `16adff54`, `b12c8e57` and `730803d6` onto `70d1e597` (tree `8e7ccc37fbec044044d789300bb130bd1803e417`). Each sandbox requested 1 CPU and 512 MiB. Its locally seeded warm image was built from `python:3.12-slim@sha256:aa943ce411423c7582288f18707ff66eddcbaeb510502d747a72aeb34f30d159`.

Run the [SDK create benchmark command](serial_create/README.md) at harness revision `f6df5b1e` on each client. For the Mac, supply `--ssh "$WORKER_SSH"` on invocations that specify a runtime cgroup. The raw report below includes only rvisor rows. Each rate is eight creates divided by the timed wall interval. Each duration is the median of the three per-trial median call times.

```text
client  loop        endpoint        runs  ops/s p50 [min..max]  create p50 ms  proof p50 ms  cgroup slope MiB/job  PSS slope MiB/job
darwin  create      rvisor-handle    3   54.78 [50.20..57.61]         15.51         45.89                11.64               7.39
darwin  create      rvisor-ready     3   16.43 [13.98..16.78]         57.39         30.17                11.49               7.40
darwin  responsive  rvisor-ready     3    9.99 [9.92..10.67]         54.85         30.40
linux   create      rvisor-handle    3  623.20 [580.00..657.40]          1.35         37.35                11.76               7.40
linux   create      rvisor-ready     3   23.38 [22.87..24.45]         41.28         15.91                11.68               7.40
linux   responsive  rvisor-ready     3   20.01 [18.07..20.03]         40.69         10.37
```

The create loop issued serial batches of 1, 1, 2 and 4 creates. It paused between batches for guest checks and memory observations. A handle-only SDK return allows sandbox startup to overlap the following create. The ready return waits for the warden. The responsive loop required a verified guest response before issuing each subsequent create.

The memory samples cover the worker's delegated cgroup and all sandbox descendants. Each slope is a least-squares fit with a free intercept across 0, 1, 2, 4 and 8 idle sandboxes. Brackets give the full range across three trials.

| Client | Return | Cgroup MiB/retained sandbox | PSS MiB/retained sandbox | 0→8 cgroup MiB | Cgroup after–before MiB |
|---|---|---:|---:|---:|---:|
| Mac, SSH tunnel | rvisor-handle | 11.64 [11.52–11.64] | 7.39 [7.39–7.42] | 93.70 [92.88–93.84] | 3.34 [2.15–4.40] |
| Mac, SSH tunnel | rvisor-ready | 11.49 [11.28–11.58] | 7.40 [7.40–7.41] | 91.17 [91.08–93.18] | 3.25 [1.65–4.20] |
| Linux, same server | rvisor-handle | 11.76 [11.67–12.15] | 7.40 [7.38–7.41] | 94.74 [94.39–97.77] | 3.70 [2.10–4.51] |
| Linux, same server | rvisor-ready | 11.68 [11.41–11.72] | 7.40 [7.39–7.41] | 94.12 [92.02–94.31] | 2.75 [2.51–4.31] |

The same-host client observed 23.38 ready returns/s and 20.01 fully verified create-plus-command operations/s in these short trials. The idle cgroup charge grew by a median 94.12 MiB across eight ready-created sandboxes. Userspace proportional resident memory grew by 7.40 MiB per sandbox. File cache and kernel charges contribute to cgroup memory. These cohorts measure single-client operations and low-occupancy idle footprint. They do not establish a concurrent or fleet capacity ceiling.

### Uninterrupted 32-sandbox creates and the KVM clock

The second machine used an Intel Xeon 6975P-C with 192 online CPUs and 371.7 GiB RAM under Ubuntu 24.04.5 LTS, Linux 7.0.0-1017-aws x86-64. The local CPython 3.12.3 client kept all 32 sandboxes alive during each trial. Each sandbox requested 1 CPU and 512 MiB. The first worker inventory reported all 192 CPU cores and 380,643 MiB of allocation capacity available. The same seeded image and release stack were used on this machine. The clock candidate added `0f34a5d4` to the warden, leaving the API, scheduler and worker on the baseline build. Warden SHA-256 was `2c33c81eca03911664739edf4d769898d8d0bcc85943f7ce595eb16e2a1ba5e6` for the baseline and `c96eb2dcc9d07af87bdf8a2296c100e11fee9f4aa4f96d09bf54d4e8f5fe7b43` for the candidate.

Run the [uninterrupted create command](serial_create/README.md) at harness revision `a6328dd0` for each return mode and warden. All timing starts at the first create. The first eight and final eight return rates use their summed SDK call durations. The driver immediately probed the last-created sandbox after all 32 returns, then executed the command in the other 31 sandboxes serially. The post-return probe duration is measured within each trial. The table gives the median and full range across three trials per configuration, with warden order alternating between repetitions.

| Warden | Return | Serial returns/s | First 8 returns/s | Last 8 returns/s | All 32 returns ms | Last created verified ms | Post-return probe ms | All 32 verified ms |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| baseline | rvisor-handle | 115.27 [114.15–119.03] | 119.66 [106.88–127.27] | 121.18 [115.95–122.32] | 277.60 [268.83–280.32] | 327.25 [322.99–334.83] | 54.50 [45.40–58.42] | 833.07 [803.71–838.20] |
| baseline | rvisor-ready | 18.01 [17.71–18.85] | 17.98 [17.36–19.10] | 18.81 [17.78–19.84] | 1776.50 [1697.76–1806.82] | 1783.47 [1712.79–1817.67] | 10.85 [6.98–15.03] | 2247.85 [2170.61–2354.39] |
| clock | rvisor-ready | 25.39 [24.79–26.04] | 25.01 [24.69–26.27] | 26.25 [25.15–26.65] | 1260.25 [1229.01–1290.91] | 1268.39 [1243.63–1304.67] | 13.76 [8.13–14.62] | 1746.04 [1731.94–1819.15] |

Using the KVM clock increased the median ready-return rate from 18.01 to 25.39 per second in this loop. Its last-created sandbox returned a verified command 1.268 s after the first create. All 288 guest proofs and all terminations completed.

### Uninterrupted creates on the 96-CPU worker

The original 96-CPU worker ran the uninterrupted 32-sandbox control at harness revision `a6328dd0`. Three repetitions per mode used its baseline warden, followed by three repetitions per mode on the combined release warden. These runs used the same worker, scheduler and API, the same warm image and the same resource requests. The local Linux client reached the API over a local route. Before and after the run, the worker reported zero active jobs, all 96,000 CPU-milliseconds and all 761,667 MiB available. The benchmark retained 32 live sandboxes during each trial. On top of the baseline tree, the combined build applied `32a942a8` (streamed checkpoints), `0f34a5d4` (KVM clock) and `d247d540` (test harness). The resulting tree was `710b2c02da70f487cb70d2d987fbfdecddab8b3a`. The deployed release warden had SHA-256 `21f14ee42c6b2a4522da859a36d0f7a3a1eb8435636d326c3baefdd1ab4bfa34`.

| Warden | SDK return | Serial returns/s | First 8 returns/s | Last 8 returns/s | All 32 returns ms | Last created verified ms | Post-return probe ms | All 32 verified ms |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| baseline | rvisor-handle | 1583.15 [1466.63–1821.26] | 1030.91 [830.98–1240.17] | 2295.26 [1680.65–2325.83] | 20.21 [17.57–21.82] | 104.45 [90.71–104.77] | 82.95 [73.14–84.24] | 572.97 [547.25–584.21] |
| baseline | rvisor-ready | 22.82 [22.70–23.23] | 23.31 [21.42–23.48] | 23.94 [22.71–24.60] | 1401.98 [1377.47–1409.42] | 1412.82 [1390.50–1422.51] | 13.03 [10.84–13.08] | 1906.22 [1849.90–1924.44] |
| combined | rvisor-handle | 1960.49 [1653.79–2011.43] | 1358.13 [1021.08–1391.85] | 2363.45 [1968.35–2391.01] | 16.32 [15.91–19.35] | 81.16 [55.09–83.00] | 65.25 [35.74–66.68] | 516.76 [516.27–585.06] |
| combined | rvisor-ready | 77.42 [74.84–78.81] | 63.35 [57.32–63.39] | 85.29 [68.99–86.84] | 413.35 [406.03–427.56] | 423.94 [413.58–434.48] | 7.56 [6.92–10.59] | 865.39 [859.30–900.37] |

The uninterrupted baseline ready loop returned 22.82 sandboxes/s, close to the 23.38/s seen in the smaller batches on this machine. Handle-only calls returned faster in the last quarter of the burst. Output from the last-created sandbox reached the client a median 82.95 ms after the final handle returned. Each all-verified duration includes 32 separately issued guest exec calls. Cross-machine variation was substantial for handle-only calls. The two worker configurations are reported separately.

On the combined release, all 32 ready returns took a median 413.35 ms and sandbox 32 returned its proof by 423.94 ms. The ready-return rate rose from 22.82/s to 77.42/s with the same retained cohort size and resource requests. For handle-only calls, the baseline and combined trial ranges overlap. All 192 guest checks and terminations succeeded on the combined release.

### Counterbalanced warden comparison on the 96-CPU worker

The same server hosted a disposable local stack to check whether benchmark order explained the ready-return difference. Each pair used one API, scheduler, worker and seeded image. The [counterbalanced benchmark command](serial_create/README.md) issued 32 serial ready creates before probing the last-created guest and the remaining 31 guests. The measurement checked the worker inventory before and after each batch. All batches had zero active jobs and all 96 CPUs and 761,667 MiB available at their boundaries. The warden SHA-256 values were `b7eecb229aeb983ee3a5b3ef61591be8c752d5d7c7dcbf263cf3f30331db976d` (baseline) and `21f14ee42c6b2a4522da859a36d0f7a3a1eb8435636d326c3baefdd1ab4bfa34` (combined). The client verified the selected binary before each batch. The guest workload, harness revision, SDK and optimized warden sources were the same as in the 96-CPU test above.

| Pair | Warden | Ready returns/s | 32 returns ms | Last-created verified ms | All 32 verified ms |
|---:|---|---:|---:|---:|---:|
| 1 | baseline | 23.41 | 1367.06 | 1375.62 | 1815.68 |
| 1 | combined | 87.58 | 365.38 | 380.02 | 850.22 |
| 2 | combined | 71.14 | 449.84 | 459.44 | 963.83 |
| 2 | baseline | 23.64 | 1353.45 | 1365.14 | 1835.60 |
| 3 | baseline | 22.29 | 1435.34 | 1446.60 | 1913.80 |
| 3 | combined | 81.83 | 391.05 | 404.08 | 957.27 |

The median rates were 23.41 baseline and 81.83 combined ready returns/s. The paired saving across 32 creates was 1001.68 ms (range 903.61–1044.29 ms), or 31.30 ms per create. All 192 guest proofs and terminations completed. The measured change covers the full warden release and create path on this machine.

## Idle footprint including a Firecracker guest kernel

Five rotated-order trials of one, four, and eight live guests on an Intel Xeon 6975P-C, 192 logical CPUs, Ubuntu 24.04.5 LTS x86-64, Linux 7.0.0-1017-aws, virtualized with KVM. Each runtime runs the same statically linked GCC 13.3.0 `-O2` C binary. It prints a ready marker and sleeps. Native Linux uses a process. Runsc release-20261123.2 and the release rvisor warden use systrap. Firecracker 1.18.0 boots one vCPU from a read-only ext4 disk using its CI Linux 6.1.188 x86-64 kernel and the probe as PID 1, with 128 or 512 MiB configured guest RAM. The runtime-only command bypasses scheduling and control services.

One unrecorded guest warms each runtime. Each cohort owns a fresh cgroup v2 leaf. At each size every guest has reported ready and stays alive for a further 500 ms. Host PSS sums all processes in the leaf. The charge is `memory.current`, including resident anonymous and file pages and kernel charges. Shared pages can be charged to the earlier group which populated them. The added charge uses (eight minus one) / seven within each trial, then reports its median and full range. This average over seven additions does not predict exhaustion, memory under load, or boot latency.

Source of the benchmark: `c84fa316`. Measured warden: integrated tree `8e7ccc37fbec044044d789300bb130bd1803e417` (base `70d1e597`, shell `16adff54`, guest exec `b12c8e57`, image restore `730803d6`), rustc 1.100.0 optimized. The public commits listed above reconstruct this tree. The output includes all five trials and the proportional size of the single guest-RAM mapping when it can be uniquely identified. [Raw JSONL](idle-footprint/idle-x86_64.jsonl)

After building the warden with `cargo build --release -p rvisor-warden`, run from the checkout on a Linux KVM host with a writable cgroup v2 subtree, GCC with static libc, util-linux and e2fsprogs:

```sh
sudo python3 crates/rvisor-bench/idle-footprint/bench.py \
  --warden target/release/rvisor-warden --runsc "$RUNSC" \
  --firecracker "$FIRECRACKER" --kernel "$VMLINUX"
```

The reference binaries were [Firecracker v1.18.0](https://github.com/firecracker-microvm/firecracker/releases/tag/v1.18.0), [Firecracker CI vmlinux 6.1.188](https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/20261125-454a9e84e707-0/x86_64/vmlinux-6.1.188) (SHA-256 `c4a387bc61810cc7d3b8fab6136964cbcdb4007a7b6586c08361b83595791648`) and [gVisor release-20261123.2](https://github.com/google/gvisor/releases/tag/release-20261123.2). The image and per-guest cgroups are built and removed by the runner.

| Runtime | One guest PSS, MiB | One guest charge, MiB | Four guests, MiB charged | Eight guests, MiB charged | Added charge per guest, 1→8 (range), MiB |
|---|---:|---:|---:|---:|---:|
| native | 0.64 | 0.28 | 1.03 | 1.36 | 0.18 (0.14–0.18) |
| runsc | 56.75 | 38.77 | 124.79 | 230.14 | 27.13 (26.88–28.07) |
| rvisor | 11.90 | 6.62 | 24.75 | 46.00 | 5.65 (5.62–5.68) |
| firecracker-128 | 46.13 | 44.29 | 177.14 | 354.63 | 44.32 (44.23–44.36) |
| firecracker-512 | 51.50 | 49.99 | 199.20 | 398.02 | 49.72 (49.70–49.93) |

### Cold launch to a guest userspace marker

Separately, on the same host, with five rotated cohorts of eight retained guests per runtime (200 markers), the release benchmark at `bde65652` ran:

```sh
sudo timeout 160 python3 crates/rvisor-bench/idle-footprint/bench.py \
  --warden "$WARDEN" --runsc "$RUNSC" --firecracker "$FIRECRACKER" \
  --kernel "$VMLINUX" --serial-ready --counts 8 --runs 5
```

All eight guests in each cohort remained live through the last marker. Each process-launch interval starts before launching the runtime, and ends when the host reads the guest's readiness marker. The cohort rate divides eight by elapsed time from the first launch to the eighth marker, including work between launches. Test artifacts were prepared once, and the scored run followed a one-guest warm-up per runtime. Direct rvisor used the optimized combined warden at `775bfc2a` (the earlier tree with full-capture streaming `32a942a8` and KVM clock frequency lookup `0f34a5d4`). Runsc used systrap. Firecracker booted a fresh operating system with a serial console on nested KVM. There was no restored VM template in this test. These rates are at runtime boundaries and exclude API/scheduling work. [Raw launch samples](idle-footprint/boot-x86_64.jsonl)

| Runtime | Process launch → guest marker, median (range) ms | Eight serial live guests, median (range) /s |
|---|---:|---:|
| native | 2.26 (1.77–14.55) | 295.53 (236.65–333.64) |
| runsc | 69.56 (56.96–78.85) | 14.21 (13.95–14.48) |
| rvisor | 6.84 (6.09–27.48) | 118.53 (105.70–127.50) |
| firecracker-128 | 707.16 (677.70–718.73) | 1.43 (1.41–1.44) |
| firecracker-512 | 720.33 (711.64–731.44) | 1.39 (1.38–1.39) |

## Three-column GPU scoreboard on a native NVIDIA host (`cargo xtask bench gpu`, gpu roadmap Steps 10 and 16)

The first run of the committed GPU scoreboard with all three columns measured: the same guest files under
`runsc --nvproxy` and under `rvisor-warden` with its per-sandbox `rvisor-warden-gpuio` broker, beside the host binaries
run natively. The benchmark assembles the guest image itself (the workloads, their library closure, the NVIDIA
userspace matching the loaded module) and starts `runsc` through `sudo -n`.

- **Command (3 back-to-back invocations):** `cargo xtask bench gpu --require-gpu --iters 5` (default `--warmup 1`; the
  three columns alternate within each iteration)
- **Commit:** `d0fc0a839f2e61eaaf17f497e167200de9e33925` (branch `gpu/bench-gpu-self-image`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo xtask bench` (`--release` profile); CUDA
  toolkit 13.4 (`nvcc` 13.4.92) for the two CUDA programs; `runsc release-20261123.2`, `--platform=systrap`;
  `rvisor-warden --platform=systrap`
- **Machine:** a shared x86-64 cloud virtual machine: 32 vCPUs (AMD EPYC 7R13), 248 GiB RAM, one NVIDIA L40S
  (46,068 MiB), Ubuntu 24.04.5, Linux 7.0.0, NVIDIA open kernel module and userspace 615.71.09, no `/dev/kvm`. Other
  builds ran on the host during the runs (1-minute load average 10.6 before, 7.1 after). Not bare metal: same-run
  differences and spreads are the result.
- **What each column times** (the report prints it): native, spawn to exit of the host binary. `runsc`: `sudo -n`,
  `timeout`, then `runsc run` to exit; `runsc delete` is outside. `rvisor-warden`: the broker's spawn and socket
  readiness, then the warden from start to exit; the broker's teardown is outside. The image is assembled and imported
  once, outside every interval. Both guests get an empty environment.
- **The `sudo -n -- timeout -k 5 120 true` wrapper alone**, measured interleaved in the same run: median 26.00 to
  26.03 ms across the invocations (22.84–28.14 ms over all runs). It is inside the `runsc` column and is not
  subtracted from anything below.

### Spread across the 3 invocations (wall ms, median `min .. max` across invocations; 5 measured runs per cell per invocation)

| workload | native Linux | `runsc --nvproxy` (wrapper included) | `rvisor-warden` (broker start included) | correct |
|---|---:|---:|---:|---|
| `nvidia-smi` | `24.93 .. 26.00` | `94.49 .. 100.80` | `70.96 .. 76.54` | 15/15 in every column; guest UUID isolation `ok` |
| `cuda_plain` | `326.07 .. 346.22` | `426.19 .. 458.11` | `491.40 .. 524.15` | 15/15 in every column |
| `cuda_uvm` | `321.88 .. 334.73` | `457.72 .. 466.44` | `505.33 .. 524.57` | 15/15 in every column |

### What Is Decided vs Open

- **Decided: the rvisor sandbox path runs unmodified `nvidia-smi`, plain CUDA and unified-memory CUDA correctly on a
  native R615 host.** All 135 measured runs pass, and `nvidia-smi` inside `rvisor-warden` reports the guest UUID, not
  the host's. This is the hardware half of gpu roadmap Step 10 on this host for its three default workloads.
- **`nvidia-smi`: nothing is decided between `rvisor-warden` and `runsc`.** The `rvisor-warden` interval is 22.1 to
  28.7 ms shorter between medians of the same invocation, and the `runsc` interval carries a wrapper measured at 26 ms.
  The difference is the size of the wrapper. Against native, `rvisor-warden` costs 45 to 52 ms for a 25 ms program.
- **The two CUDA programs: `rvisor-warden`'s median is above `runsc`'s in every invocation; the size is not decided.**
  Between medians of the same invocation the difference is 33 to 83 ms (`cuda_plain`) and 47 to 67 ms (`cuda_uvm`),
  with the wrapper counted against `runsc`. Across invocations the two columns' medians do not overlap (`cuda_plain`:
  `runsc` at most 458.11, `rvisor-warden` at least 491.40; `cuda_uvm`: 466.44 and 505.33). The per-run ranges within
  an invocation overlap in two of three invocations for each program, and each cell is 5 runs on a shared host, so
  this points at work to do and fixes no number. Against native, `rvisor-warden` costs 159 to 178 ms (`cuda_plain`)
  and 171 to 200 ms (`cuda_uvm`).
- **Open: where that time goes.** This scoreboard reports one wall time per run. It does not split broker start,
  warden start, image mount and device calls. The interposed split in `crates/rvisor-warden-gpu/BENCHMARKS.md`
  measures the proxy and ring without the rvisor kernel and is not a breakdown of this column. Nothing is decided here
  about per-call cost or the ring's spin budget.
- **Open: `runsc` without a `sudo` wrapper.** Timing from inside the privileged boundary, or a run as root, would
  remove the wrapper from the comparison instead of reporting it beside it.

### Not Measured Here

- `torch_work` (no CUDA-enabled PyTorch on this host), `--cold`, and `runsc` or rvisor on KVM (no `/dev/kvm`).
- `cargo xtask bench gpu-snapshot`: its native mode expects probe programs that are not committed and does not drive
  a snapshot, so no live snapshot, clone or handover number exists.
  (Since this record: the next section has live checkpoint, stop and restore numbers from `cargo xtask bench gpu-parity`.)
- Bare metal, arm64, a second GPU, MIG.
- After the three invocations nothing was left behind: no benchmark directory under the temp dir, no mount under it,
  no benchmark, warden or workload process (checked by listing).

<details>
<summary>Raw output from the 3 back-to-back invocations, verbatim except that the checkout's absolute path is replaced by `<checkout>` (commit d0fc0a83, click to expand)</summary>

```text
######## invocation 1 2026-12-01T12:53:59Z
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu --require-gpu --iters 5`
   Compiling rvisor-kernel-platform v0.1.0 (<checkout>/crates/rvisor-kernel-platform)
   Compiling rvisor-blob v0.1.0 (<checkout>/crates/rvisor-blob)
   Compiling rvisor-kernel-net v0.1.0 (<checkout>/crates/rvisor-kernel-net)
   Compiling rvisor-warden-guestfs v0.1.0 (<checkout>/crates/rvisor-warden-guestfs)
   Compiling rvisor-warden-gpu v0.1.0 (<checkout>/crates/rvisor-warden-gpu)
   Compiling rvisor-warden-data v0.1.0 (<checkout>/crates/rvisor-warden-data)
   Compiling rvisor-image v0.1.0 (<checkout>/crates/rvisor-image)
   Compiling rvisor-worker-pager v0.1.0 (<checkout>/crates/rvisor-worker-pager)
   Compiling rvisor-warden-snapshot v0.1.0 (<checkout>/crates/rvisor-warden-snapshot)
   Compiling rvisor-kernel-sys v0.1.0 (<checkout>/crates/rvisor-kernel-sys)
   Compiling rvisor-worker-switch v0.1.0 (<checkout>/crates/rvisor-worker-switch)
   Compiling rvisor-warden v0.1.0 (<checkout>/crates/rvisor-warden)
    Finished `release` profile [optimized] target(s) in 18.27s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu --require-gpu --iters 5`
=== rvisor 3-column GPU scoreboard (native | runsc --nvproxy | rvisor-warden) ===
host: linux/x86_64 (kernel 7.0.0-1017-aws) | binary_version: v1 | nvidia driver: 615.71.09 | iters=5 warmup=1
runsc: runsc version release-20261123.2 (--platform=systrap) | rvisor-warden: --platform=systrap
guest image: assembled by benchmark (28 files, 14 driver-layer entries, imported via rvisor-image; shared by runsc and rvisor-warden)
guest env: empty (runsc & rvisor-warden; rvisor-warden --image has no --env flag and rvisor-image import --format dir writes empty ImageConfig.env); native: host env + CUDA_CACHE_DISABLE=1
timed intervals: native = spawn..exit; runsc = sudo -n + timeout + runsc run (excl. runsc delete); rvisor-warden = broker spawn + socket ready + warden start..exit (excl. broker teardown)
runsc wrapper (sudo -n -- timeout -k 5 120 true): 26.02 ms [22.84–27.15] (not subtracted)

| Workload | Native Linux | runsc --nvproxy (systrap) | rvisor-warden (systrap) |
|---|---|---|---|
| `nvidia-smi` | 25.93 ms [24.86–26.02]; 5/5 PASS | 94.49 ms [90.09–97.68]; 5/5 PASS | 70.96 ms [69.94–72.16]; iso=ok; 5/5 PASS |
| `cuda_plain` | 346.22 ms [324.94–347.59]; 5/5 PASS | 440.81 ms [413.79–481.45]; 5/5 PASS | 524.15 ms [474.10–542.49]; 5/5 PASS |
| `cuda_uvm` | 334.73 ms [302.63–360.49]; 5/5 PASS | 458.66 ms [395.75–478.72]; 5/5 PASS | 505.33 ms [459.43–538.08]; 5/5 PASS |

all_measured_passed: true
exit=0
######## invocation 2 2026-12-01T12:54:38Z
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu --require-gpu --iters 5`
    Finished `release` profile [optimized] target(s) in 0.06s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu --require-gpu --iters 5`
=== rvisor 3-column GPU scoreboard (native | runsc --nvproxy | rvisor-warden) ===
host: linux/x86_64 (kernel 7.0.0-1017-aws) | binary_version: v1 | nvidia driver: 615.71.09 | iters=5 warmup=1
runsc: runsc version release-20261123.2 (--platform=systrap) | rvisor-warden: --platform=systrap
guest image: assembled by benchmark (28 files, 14 driver-layer entries, imported via rvisor-image; shared by runsc and rvisor-warden)
guest env: empty (runsc & rvisor-warden; rvisor-warden --image has no --env flag and rvisor-image import --format dir writes empty ImageConfig.env); native: host env + CUDA_CACHE_DISABLE=1
timed intervals: native = spawn..exit; runsc = sudo -n + timeout + runsc run (excl. runsc delete); rvisor-warden = broker spawn + socket ready + warden start..exit (excl. broker teardown)
runsc wrapper (sudo -n -- timeout -k 5 120 true): 26.03 ms [24.93–27.06] (not subtracted)

| Workload | Native Linux | runsc --nvproxy (systrap) | rvisor-warden (systrap) |
|---|---|---|---|
| `nvidia-smi` | 24.93 ms [23.93–26.06]; 5/5 PASS | 98.63 ms [93.07–99.60]; 5/5 PASS | 76.54 ms [72.03–78.72]; iso=ok; 5/5 PASS |
| `cuda_plain` | 332.78 ms [289.20–355.04]; 5/5 PASS | 458.11 ms [399.26–495.14]; 5/5 PASS | 491.40 ms [470.85–585.18]; 5/5 PASS |
| `cuda_uvm` | 324.17 ms [290.91–367.19]; 5/5 PASS | 457.72 ms [397.37–479.25]; 5/5 PASS | 524.57 ms [494.47–532.85]; 5/5 PASS |

all_measured_passed: true
exit=0
######## invocation 3 2026-12-01T12:54:58Z
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu --require-gpu --iters 5`
    Finished `release` profile [optimized] target(s) in 0.06s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu --require-gpu --iters 5`
=== rvisor 3-column GPU scoreboard (native | runsc --nvproxy | rvisor-warden) ===
host: linux/x86_64 (kernel 7.0.0-1017-aws) | binary_version: v1 | nvidia driver: 615.71.09 | iters=5 warmup=1
runsc: runsc version release-20261123.2 (--platform=systrap) | rvisor-warden: --platform=systrap
guest image: assembled by benchmark (28 files, 14 driver-layer entries, imported via rvisor-image; shared by runsc and rvisor-warden)
guest env: empty (runsc & rvisor-warden; rvisor-warden --image has no --env flag and rvisor-image import --format dir writes empty ImageConfig.env); native: host env + CUDA_CACHE_DISABLE=1
timed intervals: native = spawn..exit; runsc = sudo -n + timeout + runsc run (excl. runsc delete); rvisor-warden = broker spawn + socket ready + warden start..exit (excl. broker teardown)
runsc wrapper (sudo -n -- timeout -k 5 120 true): 26.00 ms [24.99–28.14] (not subtracted)

| Workload | Native Linux | runsc --nvproxy (systrap) | rvisor-warden (systrap) |
|---|---|---|---|
| `nvidia-smi` | 26.00 ms [24.92–26.02]; 5/5 PASS | 100.80 ms [97.20–102.92]; 5/5 PASS | 72.14 ms [72.09–74.32]; iso=ok; 5/5 PASS |
| `cuda_plain` | 326.07 ms [307.74–353.07]; 5/5 PASS | 426.19 ms [416.41–457.63]; 5/5 PASS | 498.08 ms [465.81–552.69]; 5/5 PASS |
| `cuda_uvm` | 321.88 ms [285.25–344.39]; 5/5 PASS | 466.44 ms [436.46–491.20]; 5/5 PASS | 518.29 ms [491.06–578.18]; 5/5 PASS |

all_measured_passed: true
exit=0

## GPU checkpoint parity scoreboard on one card: native and Warden (`cargo xtask bench gpu-parity`, issue 1978)

The first record of the parity scoreboard: one CUDA probe (`ckpt serve`,
`crates/rvisor-warden-gpu/tools/native_gpu_probe/ckpt.c`) that holds a given amount of device memory, launches a
kernel over it every 10 ms and logs each completed launch, checkpointed while it runs, stopped, and restored, natively
with NVIDIA's `cuda-checkpoint` and in a sandbox under `rvisor-warden`. The scoreboard also has a `runsc` column; it
is not part of this record.

- **Commands (five invocations, back to back):**
  `cargo xtask bench gpu-parity --columns native,warden --vram-sizes 64MiB --runs 1`, then
  `--vram-sizes 1GiB --runs 3`, `--vram-sizes 1GiB --runs 3 --keep-cache`, `--vram-sizes 4GiB --runs 3` and
  `--vram-sizes 4GiB --runs 3 --keep-cache` with the same `--columns`, each with `--json <file>`. The two columns
  alternate within each invocation.
- **Commit:** `ef921c668d694d8cfbdfe0f813c66953a9abbfd2` (branch `gpu/bench-gpu-parity`: the warden's GPU snapshot
  wiring of pull request 1955, which is not on `main` yet, merged with `main` at `7bc09027`, which has pull request
  2042).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo xtask bench` (`--release` profile); CUDA
  toolkit 13.4 (`nvcc` 13.4.92) for the probe's kernel; `cuda-checkpoint` with sha256
  `707fa7f54136824d6c1d6dd724b9b1717610f831033c00d06da474de363a06db` for the native column; `rvisor-warden` on its
  default platform (systrap) with its per-sandbox `rvisor-warden-gpuio` broker.
- **Machine:** a shared x86-64 cloud virtual machine: 32 vCPUs (AMD EPYC 7R13), 248 GiB RAM, one NVIDIA L40S
  (46,068 MiB), Ubuntu 24.04.5, Linux 7.0.0, NVIDIA open kernel module and userspace 615.71.09, root filesystem ext4
  on an NVMe volume, no `/dev/kvm`. Nothing else of this benchmark's author ran on the host during the five
  invocations. Not bare metal: same-run differences and spreads are the result.
- **Checks at this commit, same host, before the runs:** `cargo fmt --all -- --check` exit 0; `cargo xtask check` exit
  0; `cargo xtask test rvisor-bench gpu` exit 0 (51 + 7 + 8 passed); `cargo xtask test xtask` exit 0 (35 passed);
  `cargo xtask test rvisor-warden-snapshot` exit 0 (108 passed).

### What the four scores time

- `live_interruption_ms`: the longest gap between two consecutive completed launches, from the last launch completed
  before the live checkpoint was requested to the first completed after it was acknowledged, on the probe's own
  monotonic clock. Natively the checkpoint is `cuda-checkpoint --action lock`, `checkpoint`, `restore`, `unlock` on the
  running process (no process snapshot exists there); under Warden it is one `Fork` snapshot of the sandbox with its
  GPU state.
- `stop_to_durable_ms`: the request of a `Stop` snapshot to the end of the harness's `fsync` of every file the store
  gained since a listing taken just before the request.
- `restore_to_ready_ms`: from before the broker and the warden are started to the warden's `Ready` for a start from the
  stop snapshot's manifest.
- `restore_to_verified_ms`: the same start to the probe's first full check of every byte of device memory, which has to
  pass, with the destination's first launch following the source's last.

The live checkpoint is restored as well (`live_restore_to_verified_ms`). Every completed restore in this record passed
the full check with no mismatch, and all five invocations of this first record exited 0.

**Snapshot page cache.** In the `dropped` columns the harness drops, before each restore, the page cache of every file
the store has gained since the guest image was imported (`posix_fadvise(POSIX_FADV_DONTNEED)` after an `fsync`,
file by file; nothing else on the host is touched). `cache_dropped_bytes` is the size of that set and grows with each
repeat. The guest image is not dropped. In the `kept` columns nothing is dropped, and at 1 GiB and 4 GiB the restore
read what was written seconds earlier from memory. `restore_disk_read_bytes` shows which of the two a row was; "kept"
says that the harness dropped nothing, not that every page stayed (the 40 GiB invocations below).

### Scores (median `[min .. max]` over 3 repeats; ms)

| | 1 GiB, dropped | 1 GiB, kept | 4 GiB, dropped | 4 GiB, kept |
|---|---|---|---|---|
| native `live_interruption_ms` | 1,396 [1,371 .. 1,469] | 1,393 [1,379 .. 1,396] | 5,177 [5,150 .. 5,198] | 5,176 [5,170 .. 5,182] |
| Warden `live_interruption_ms` | 4,855 [4,177 .. 4,882] | 4,514 [4,261 .. 4,823] | 11,971 [11,784 .. 14,462] | 13,900 [12,454 .. 14,257] |
| Warden `stop_to_durable_ms` | 4,503 [4,370 .. 4,642] | 4,305 [3,909 .. 4,484] | 13,543 [11,747 .. 13,559] | 13,656 [11,642 .. 13,700] |
| Warden `restore_to_ready_ms` | 10,467 [10,440 .. 10,769] | 3,842 [3,837 .. 4,101] | 34,373 [34,267 .. 36,400] | 8,199 [8,017 .. 8,786] |
| Warden `restore_to_verified_ms` | 11,816 [11,790 .. 12,161] | 5,189 [5,182 .. 5,450] | 39,588 [39,447 .. 41,607] | 13,404 [13,222 .. 14,617] |
| Warden `live_restore_to_verified_ms` | 12,250 [12,086 .. 12,292] | 5,196 [4,905 .. 5,260] | 40,009 [39,802 .. 40,524] | 13,350 [13,239 .. 14,295] |

### Diagnostics from the same runs (median `[min .. max]` for the times; the median alone for counters and sizes, which vary by at most 0.3% between repeats)

| | 1 GiB, dropped | 1 GiB, kept | 4 GiB, dropped | 4 GiB, kept |
|---|---|---|---|---|
| native `live_request_to_ack_ms` | 1,391 [1,382 .. 1,406] | 1,406 [1,392 .. 1,407] | 3,495 [3,420 .. 3,538] | 3,549 [3,457 .. 3,551] |
| native `driver_checkpoint_ms` | 904 [899 .. 919] | 902 [899 .. 916] | 2,391 [2,359 .. 2,429] | 2,375 [2,360 .. 2,405] |
| native `driver_restore_ms` | 450 [446 .. 450] | 455 [453 .. 466] | 1,064 [1,019 .. 1,067] | 1,104 [1,055 .. 1,132] |
| Warden `live_request_to_ack_ms` | 4,891 [4,216 .. 4,918] | 4,549 [4,300 .. 4,859] | 12,008 [11,818 .. 14,489] | 13,927 [12,489 .. 14,284] |
| Warden `live_request_to_durable_ms` | 5,181 [5,156 .. 6,334] | 5,911 [5,121 .. 6,466] | 16,176 [14,767 .. 16,939] | 14,549 [14,182 .. 17,407] |
| Warden `stop_request_to_ack_ms` | 3,198 [3,059 .. 3,319] | 3,185 [2,972 .. 3,684] | 9,346 [9,267 .. 11,459] | 9,523 [9,463 .. 11,417] |
| Warden `helper_resume_ms` | 10,381 [10,359 .. 10,686] | 3,795 [3,789 .. 4,052] | 34,282 [34,186 .. 36,308] | 8,151 [7,966 .. 8,738] |
| Warden `stop_snapshot_bytes` | 1,052 MiB | 1,052 MiB | 4,124 MiB | 4,124 MiB |
| Warden `backing_page_in_calls` | 115,249 | 115,252 | 127,537 | 127,540 |
| Warden `backing_pages_faulted` | 264,230 | 264,358 | 1,050,627 | 1,050,819 |
| Warden `backing_blob_reads` | 4,211 | 4,213 | 16,498 | 16,501 |
| Warden `backing_read_bytes` | 1,032 MiB | 1,033 MiB | 4,104 MiB | 4,105 MiB |
| Warden `restore_read_calls` | 4,651 | 4,651 | 16,949 | 16,948 |
| Warden `restore_read_call_bytes` | 1,054 MiB | 1,054 MiB | 4,126 MiB | 4,126 MiB |
| Warden `restore_disk_read_bytes` | 1,039 MiB | 0 MiB | 4,111 MiB | 0 MiB |
| Warden `cache_dropped_bytes` | 3,127 MiB [2,085 MiB .. 4,167 MiB] | 0 MiB | 12,341 MiB [8,229 MiB .. 16,454 MiB] | 0 MiB |
| native `source_peak_rss_bytes` | 1,667 MiB | 1,667 MiB | 4,739 MiB | 4,740 MiB |
| Warden `source_peak_rss_bytes` | 3,078 MiB | 3,078 MiB | 10,106 MiB | 10,107 MiB |
| Warden `restore_peak_rss_bytes` | 2,719 MiB | 2,719 MiB | 8,868 MiB | 8,867 MiB |

`backing_*` are the warden's own counters for its lazy backings over the guest helper's resume (a line on its stderr);
`restore_read_*` are `/proc/<pid>/io` of the destination's processes alive at the first full check, so lower bounds.
The two agree.

### Before and after pull request 2042 (lazy restore reads the blob unit a fault falls in)

Run the same day, before the record above, as back-to-back invocations in one session on the same host: two wardens
that differ only in pull request 2042's four files, the benchmark binary built once and the second warden selected
with `--warden`. "Before" is `gpu/bench-gpu-parity` at `406c6bbf8344f78beba816087056d258bd3c60b3` (merged with `main`
at `e3a5808f`); "after" is `gpu/parity-with-2042` at `0d5718391a213e59bcf9b69aca7c825800dc0f5f` (the same plus
`kernel/page-in-blob-aligned` at `48f669c3`). Command:
`cargo xtask bench gpu-parity --columns warden --vram-sizes <size> --runs <n> [--keep-cache] [--warden <path>]`, in
the order 64 MiB before and after (n=1 each, a check), 1 GiB before dropped (n=1), after dropped, before kept, after
kept (n=3 each), 4 GiB after dropped, after kept (n=3 each), before kept (n=1).

Counters and sizes are medians, as above. 1 GiB of device memory:

| | before, dropped (n=1) | after, dropped (n=3) | before, kept (n=3) | after, kept (n=3) |
|---|---|---|---|---|
| `restore_to_ready_ms` | 160,431 | 10,767 [10,391 .. 11,085] | 20,928 [20,443 .. 22,765] | 3,802 [3,759 .. 4,030] |
| `restore_to_verified_ms` | 161,791 | 12,119 [11,743 .. 12,437] | 22,270 [21,794 .. 24,113] | 5,148 [5,106 .. 5,376] |
| `helper_resume_ms` | 160,347 | 10,684 [10,304 .. 10,996] | 20,880 [20,393 .. 22,715] | 3,753 [3,711 .. 3,980] |
| `backing_page_in_calls` | 342,062 | 115,249 | 342,070 | 115,252 |
| `backing_pages_faulted` | 14,513,099 | 264,230 | 14,513,367 | 264,358 |
| `backing_blob_reads` | 231,024 | 4,211 | 231,031 | 4,213 |
| `backing_read_bytes` | 56,692 MiB | 1,032 MiB | 56,693 MiB | 1,033 MiB |
| `restore_read_calls` | 231,467 | 4,650 | 231,468 | 4,652 |
| `restore_read_call_bytes` | 56,714 MiB | 1,054 MiB | 56,715 MiB | 1,054 MiB |
| `restore_disk_read_bytes` | 1,038 MiB | 1,039 MiB | 0 MiB | 0 MiB |
| `restore_peak_rss_bytes` | 2,862 MiB | 2,718 MiB | 2,865 MiB | 2,719 MiB |

4 GiB of device memory:

| | before, kept (n=1) | after, kept (n=3) | after, dropped (n=3) |
|---|---|---|---|
| `restore_to_ready_ms` | 88,046 | 8,087 [7,524 .. 8,578] | 35,218 [35,191 .. 35,725] |
| `restore_to_verified_ms` | 93,255 | 13,291 [12,691 .. 14,135] | 40,946 [40,407 .. 40,996] |
| `helper_resume_ms` | 87,994 | 8,037 [7,474 .. 8,529] | 35,133 [35,106 .. 35,642] |
| `backing_page_in_calls` | 1,031,730 | 127,540 | 127,537 |
| `backing_pages_faulted` | 57,877,587 | 1,050,819 | 1,050,662 |
| `backing_blob_reads` | 920,691 | 16,501 | 16,499 |
| `backing_read_bytes` | 226,084 MiB | 4,105 MiB | 4,104 MiB |
| `restore_read_calls` | 921,140 | 16,950 | 16,949 |
| `restore_read_call_bytes` | 226,106 MiB | 4,126 MiB | 4,126 MiB |
| `restore_disk_read_bytes` | 0 MiB | 0 MiB | 4,111 MiB |
| `restore_peak_rss_bytes` | 9,517 MiB | 8,868 MiB | 8,867 MiB |

"Before" at 4 GiB with the cache dropped was not run in that session. It had been run once, an hour earlier, at
`df428bc9a5ecdb43c9564a290d549ea5f3c4d99f`, a head with the same restore code, and failed:
`StartFromManifest failed (-14): GPU setup failed: GPU resume failed: checkpoint helper timed out`, the warden's
180 s limit on the guest helper. That row is in the raw output below.

### 16 GiB and 40 GiB, the probe's full check, and memory counted once (same day, later commits)

Run after the record above on the same host, with nothing else of this benchmark's author running but the samplers
named below, and with the same toolchain and build profile (`rustc 1.100.0`, `nvcc` 13.4.92, both read again on the
host after these runs; the three lines are with the checks' output below). Every invocation is
`cargo xtask bench gpu-parity --columns native,warden --vram-sizes <size> --runs 1 [--keep-cache] --json <out>/<name>.json`
unless it says `--columns warden`; one repeat per invocation at these sizes because a repeat leaves two snapshots of
the device memory in the store.

| invocations | commit | what |
|---|---|---|
| six at 16 GiB, alternately dropped and kept, after one at 64 MiB | `963f0507f3d11ea427b6b539a62d09fd62478f41` | the 16 GiB rows |
| one at 40 GiB kept | `72714864` | failed in the harness, below |
| 40 GiB kept, then 40 GiB dropped | `3cb5fc3a80451c472d67ad19a4113fdcf53dc258` | the 40 GiB rows |
| 40 GiB kept, `--columns warden` | `3cb5fc3a` | the page-cache residency series |
| 64 MiB, 4 GiB kept, 16 GiB kept | `075b473000a944a8421dd7dd0bc83195fb7ba721` | the full-check and `Pss` rows |
| 64 MiB dropped, 40 GiB dropped, then 40 GiB kept, all `--columns warden` | `c7a5646adb71149696610e56c720177ddae2c9af` | the helper's time on a failed resume; `Pss` at 40 GiB; reclaim counters |

Between those commits only the harness changed, and the two lines the warden prints about the helper's resume.
`963f0507` stops requiring the source warden to outlive the harness's own `fsync` of a stop snapshot (the warden ends a
stopped sandbox by itself after 5 s, and at 16 GiB the stop acknowledgement to the harness's durable timestamp is
15.0 to 16.2 s in the six invocations below; the first two 16 GiB attempts, at `22749e04`, failed with
`write control frame: Broken pipe` after both checkpoints had succeeded; their output is in the raw output below).
`3cb5fc3a` makes the harness wait 600 s on the control socket instead of 180 s, which is also the warden's limit on the
guest helper: the first 40 GiB attempt ended with the harness's `read control header failed: Resource temporarily
unavailable` in place of an answer from the warden.

Checks on the same host before the runs at each of those commits: `cargo fmt --all -- --check` exit 0 and
`cargo xtask check` exit 0 at all five; `cargo xtask test rvisor-bench gpu` exit 0 (51 + 7 + 8 passed at `963f0507`,
53 + 7 + 8 at the later four); `cargo xtask test xtask` exit 0 (35 passed) at `075b4730`;
`cargo xtask test rvisor-warden gpu_helper` exit 0 (11 passed) at the last. The output of those checks is in the raw
output below.

#### Scores and diagnostics (median `[min .. max]` where there are three invocations; ms)

| | 16 GiB, dropped (n=3) | 16 GiB, kept (n=3) | 40 GiB, kept (n=1) | 40 GiB, dropped (n=1) |
|---|---|---|---|---|
| native `live_interruption_ms` | 20,499 [20,491 .. 20,545] | 20,490 [20,490 .. 20,504] | 51,294 | 51,461 |
| Warden `live_interruption_ms` | 42,687 [41,575 .. 43,421] | 41,468 [40,989 .. 41,990] | 97,054 | 99,571 |
| Warden `stop_to_durable_ms` | 50,166 [48,469 .. 50,742] | 49,700 [49,420 .. 50,708] | 105,273 | 103,263 |
| Warden `restore_to_ready_ms` | 129,945 [128,425 .. 131,887] | 25,205 [24,983 .. 25,463] | 58,180 | failed |
| Warden `restore_to_verified_ms` | 150,497 [148,944 .. 152,501] | 45,992 [45,643 .. 47,934] | 112,268 | failed |
| Warden `live_restore_to_ready_ms` | 132,190 [127,701 .. 132,481] | 27,138 [24,238 .. 28,026] | 178,533 | not run |
| Warden `live_restore_to_verified_ms` | 154,123 [149,473 .. 154,368] | 47,809 [44,738 .. 48,514] | 230,080 | not run |
| native `live_request_to_ack_ms` | 11,799 [11,675 .. 11,987] | 11,762 [11,648 .. 12,026] | 27,671 | 27,642 |
| native `driver_checkpoint_ms` | 8,242 [8,148 .. 8,361] | 8,170 [8,144 .. 8,440] | 19,264 | 19,292 |
| native `driver_restore_ms` | 3,473 [3,445 .. 3,543] | 3,503 [3,419 .. 3,510] | 8,244 | 8,184 |
| Warden `live_request_to_ack_ms` | 42,688 [41,576 .. 43,420] | 41,466 [40,986 .. 41,988] | 97,051 | 99,569 |
| Warden `stop_request_to_ack_ms` | 34,009 [33,449 .. 35,041] | 34,312 [33,558 .. 35,054] | 87,016 | 85,046 |
| Warden `helper_resume_ms` | 129,863 [128,337 .. 131,795] | 25,150 [24,935 .. 25,414] | 58,113 | failed |
| Warden `stop_snapshot_bytes` | 16,412 MiB | 16,412 MiB | 40,988 MiB | 40,988 MiB |
| Warden `backing_page_in_calls` | 176,688 | 176,692 | 274,996 | failed |
| Warden `backing_blob_reads` | 65,650 [65,649 .. 65,650] | 65,653 | 163,957 | failed |
| Warden `backing_read_bytes` | 16,392 MiB [16,392 MiB .. 16,392 MiB] | 16,393 MiB | 40,969 MiB | failed |
| Warden `restore_disk_read_bytes` | 16,400 MiB | 0 MiB | 6 MiB | failed |
| Warden `cache_dropped_bytes` | 32,806 MiB | 0 MiB | 0 MiB | 81,958 MiB |

The 40 GiB dropped column is one invocation whose restore from the stop snapshot failed, so the restore of its live
snapshot was not run. Its live and stop rows are what that repeat had recorded when it failed: the scoreboard's table
leaves a failed repeat out, and the figures are in its row of the `--json` file, copied into the raw output below. The warden's answer was `StartFromManifest failed (-14):
GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))`.
The last invocation of that kind, at the last commit, where the warden reports a failed resume as well, gave
`GPU checkpoint resume failed after 180005 ms` with `bytes_read=24182505472` (23,062 MiB) in 92,303 reads. Every
completed restore of a stop snapshot of this size read 40,969 MiB that way (`backing_read_bytes` of the three kept
invocations, and of the first attempt before it failed in the harness), so the helper was cut off with 56% of that
volume read. The destination warden's `read_bytes`, sampled every
5 s beside the run (the samples are in the raw output below), grew by 127 to 133 MiB/s in each of the six
windows of about 26 s between 14:08:00 and 14:10:39, and stood at 23,068 MiB from 14:10:55, its last increase.

#### The probe's first full check (ms; one invocation per size, cache kept)

| | 4 GiB | 16 GiB | 40 GiB |
|---|---|---|---|
| native `source_full_check_ms` | 5,138 | 20,525 | 51,020 |
| Warden `source_full_check_ms` | 5,189 | 20,767 | 51,217 |
| Warden `restore_full_check_ms` | 5,194 | 20,491 | 54,090 |

`restore_to_verified_ms` less `restore_to_ready_ms` is this check: a device-to-host copy of all device memory in
64 MiB pieces and a byte loop, in the probe. The native column's check and the Warden destination's are within 1.1%
of each other at 4 GiB and 16 GiB, and the destination's is 6.0% longer at 40 GiB; one invocation per size, so there
is no spread to set those differences against. At these commits the Warden source's row would have taken a
destination's check had the source logged none (fixed in `519a1385`); in each invocation here it differs from the
destination's row, so it is the source's own.

#### Memory (one invocation per size, cache kept)

| | 4 GiB | 16 GiB | 40 GiB (`--columns warden`) |
|---|---|---|---|
| native `source_peak_rss_bytes` | 4,740 MiB | 17,028 MiB |  |
| Warden `source_pss_bytes` | 4,786 MiB | 18,786 MiB | 46,048 MiB |
| Warden `restore_pss_bytes` | 4,258 MiB | 16,557 MiB | 41,183 MiB |
| Warden `source_peak_rss_bytes` | 10,108 MiB | 38,101 MiB | 92,641 MiB |
| Warden `restore_peak_rss_bytes` | 8,868 MiB | 33,456 MiB | 82,663 MiB |

`source_peak_rss_bytes` and `restore_peak_rss_bytes` are sums of `VmHWM` over the runtime's process tree. Under Warden
the warden process and the stub that runs the guest both map the guest's memory, so those sums count it twice; during
the last 40 GiB invocation's stop snapshot (14:16:40 in its sampler output below) the two processes had 46,049 MiB
and 41,010 MiB of RSS while the whole host had 41,338 MiB of shared memory. The `Pss` rows count a shared page once.
The native probe is one process, so its peak RSS is the figure to set beside them (41,603 MiB at 40 GiB, from the kept
invocation that had the native column). Set that way, the Warden
source's `Pss` at the stop acknowledgement is 46 MiB (1.0%) above the native peak at 4 GiB, 1,758 MiB (10.3%) above
at 16 GiB and 4,444 MiB (10.7%) above at 40 GiB. That is a point sample against a high-water mark, one invocation per
size, and at 40 GiB the two figures come from different invocations at different commits.

#### What is in the page cache during a run that drops nothing (40 GiB, `--keep-cache`, `--columns warden`)

A script beside the benchmark walked the run's blob store every 20 s and asked the kernel, file by file, how many
pages are in the page cache (`mincore` over a mapping of the file, which touches no page), grouped by the minute the
file was last written. A second one sampled `/proc/meminfo` and each warden's `/proc/<pid>/io` every 5 s. Neither is
committed, so by this repository's rule what rests on them is a claim and nothing is decided from it; both series are
in the raw output below. Cached MiB:

| time (UTC) | guest image, 346 MiB | live snapshot, 40,987 MiB | stop snapshot | what else the output has near that time |
|---|---|---|---|---|
| 13:43:50 | 346 | 40,987 | | the live snapshot's two groups are at their final size |
| 13:45:34 | 346 | 40,975 of 40,975 | 9,978 of 9,978 so far | the older of the live snapshot's two groups has 150 fewer files and 12 MiB less than before; the series does not say why |
| 13:45:56 | 25 | 39,703 | 29,338 of 29,338 so far | the lowest free memory in the sampler's output is at 13:45:41: 84,935 MiB |
| 13:46:17 | 25 | 29,067 | 40,987 of 40,987 | the stop snapshot's groups are at their final size |
| 13:47:44 | 31 | 29,067 | 40,987 | the stop snapshot's restore, over the whole of it: `restore_disk_read_bytes` 8 MiB, ready in 54.3 s |
| 13:50:16 | 31 | 40,965 | 40,987 | the live snapshot's restore, over the whole of it: its warden's `read_bytes` ends at 11,899 MiB (sampler, 13:51:36), ready in 137.5 s |

What the series shows: the guest image and the first-written group of the live snapshot both first show pages
missing at 13:45:56, the rest of the live snapshot at 13:46:17, all while the stop snapshot's groups grow, and the
stop snapshot's groups are fully cached in every sample. The samples are 20 s apart and count whole MiB per group of
files; they show neither the order within an interval nor what removed the pages. The host's `MemTotal` is
254,333 MiB and the cgroup these processes ran in had no memory limit; both were read on the host afterwards and
their output is not in this record. In the invocation of the same kind at the last commit, half an hour later, with `/proc/vmstat` added to the 5 s
sampler, no residency sample shows a group less than fully cached, `restore_disk_read_bytes` is 0 and the live
snapshot's destination had `read_bytes` 0 at its last sample (it was ready in 53.6 s), `pgsteal_kswapd`,
`pgsteal_direct`, `compact_stall`, `allocstall_*` and `drop_pagecache` are the same in the first and last sample, and
free memory went lower (61,661 MiB) than in the run tabulated here.

Of the four kept attempts at 40 GiB: the one tabulated here; the earlier kept invocation, which has no residency
series, where the `read_bytes` of the live snapshot's destination warden ended at 19,054 MiB (13:28:00) and it was
ready after 178.5 s; the very first, which ended in the harness's 180 s read timeout during that same restore of the
live snapshot; and the last, where nothing that was sampled left the cache. What removed the pages is not
established by this record. Whether the counters sampled in the last invocation would have
shown reclaim done on behalf of a cgroup is a question raised on issue 1978; nothing here measures it. These are a
process's cumulative reads, with no breakdown by file. The host is shared.

### What Is Decided vs Open

- **Decided: pull request 2042 removes the read amplification of a GPU restore, measured on a card.** Before it, a
  restore of 1 GiB of device memory read 56,692 MiB from the store in 231,024 reads; after it, 1,032 MiB in 4,211. The
  restore to a verified destination went from 161.8 s to 12.1 s with the snapshot's cache dropped and from 22.3 s to
  5.1 s with it kept; at 4 GiB, from 93.3 s to 13.3 s kept, and from a failure at the helper limit to 40.9 s dropped.
  Every gap is many times the spread of either side. The change was merged on its own benchmark in
  `crates/rvisor-warden-snapshot/BENCHMARKS.md`, which has no guest and no card; this is the same change under a real
  restore.
- **Withdrawn: "the helper limit stays at 180 s".** That was read from rows up to 4 GiB. At 40 GiB both
  invocations with the cache dropped were refused at the limit, the second after 180,005 ms with 56% of a completed
  restore's volume read and its warden's storage reads arriving at 127 to 133 MiB/s in every window sampled (the
  section on 16 GiB and 40 GiB above). A restore of the live snapshot whose warden read 19,054 MiB from storage was
  ready after 178.5 s. With the snapshot cached, the restore from the stop snapshot was ready in
  58.2 s, 54.3 s and 58.0 s in the three kept invocations that completed. What the limit should be, or follow, is not
  settled by this and is the kernel swath's (issue 2138).
- **Recorded, nothing chosen from it: where Warden stands against native on this probe.** The live checkpoint
  interrupts the probe for 4.5 to 4.9 s at 1 GiB and 12.0 to 13.9 s at 4 GiB (medians of the two invocations at each
  size), against 1.4 s and 5.2 s natively. The native column takes no process snapshot and writes nothing to a store,
  so the two do not do the same work; the row says what a caller of each waits for.
- **Open: a restore from a dropped cache reads about 155 MiB/s.** Dropped against kept costs 6.6 s for 1,039 MiB at
  1 GiB and 26.2 s for 4,111 MiB at 4 GiB (medians of `restore_to_ready_ms`). The reads are one fetch unit (256 KiB)
  at a time from the faulting thread.
- **Open: the helper's resume with the cache kept**, 3.8 s at 1 GiB and 8.2 s at 4 GiB, against the driver's own
  restore of the same device memory natively, 0.45 s and 1.1 s (`driver_restore_ms`). About 111 thousand page-in calls
  in every row are not answered by a read of the store (`backing_page_in_calls` less `backing_blob_reads`), whatever
  the size. This record does not split the time further.
- **Closed: `restore_to_verified_ms` less `restore_to_ready_ms`**, 1.3 s at 1 GiB and 5.2 s at 4 GiB, is the probe's
  own full check. Natively the same check took 5.1 s at 4 GiB, 20.5 s at 16 GiB and 51.0 s at 40 GiB, against
  5.2 s, 20.5 s and 54.1 s on the Warden destination (one invocation per size; rows above).
  `restore_to_ready_ms` is the row to compare.
- **Corrected: the two peak-RSS rows count the guest's memory twice under Warden** (above). Nothing was decided from
  them. By `Pss` at the stop acknowledgement a Warden source holds 1% more than the native probe's peak RSS at
  4 GiB and 10% to 11% more at 16 GiB and 40 GiB (one invocation per size; the 40 GiB pair is from two invocations).
- **Open: with nothing dropped, the restore of the older snapshot read from storage in two of the three kept
  40 GiB invocations that completed** (its warden's `read_bytes` ended at 19,054 MiB and 11,899 MiB, sampled beside
  the runs), and the residency series of the second of them shows that snapshot leaving the page cache while the
  next one was written, with 84,935 MiB free at the lowest sample (above). What removes it is not established. A `kept` row is only kept if its storage-read row
  says so; `live_restore_disk_read_bytes` was added for the
  restore of the live snapshot after these runs and no row here has it.
- **Open: where the live interruption and the stop go.** The scoreboard reports one time for each.

### Not Measured Here

- The `runsc` column. Sizes above 40 GiB, and more than one completed invocation per commit and configuration at 40 GiB (the
  Warden-only kept command ran once at each of two commits). A restore on another
  machine or another card, a restore through a worker, a worker with nothing cached, a second GPU, MIG, arm64, bare
  metal.
- A workload other than the probe (no PyTorch on this host).
- How much of a file's cache is left after the drop: the label rests on `restore_disk_read_bytes`, which is 1,039 MiB
  and 4,111 MiB in the dropped columns and 0 in the kept ones of the first record (1 GiB and 4 GiB; the later kept
  rows print 0 at 16 GiB and 0, 6 and 8 MiB at 40 GiB).
- After the invocations nothing was left on the card (`nvidia-smi --query-compute-apps` printed nothing).

<details>
<summary>Raw output of the five record invocations, verbatim except that the checkout's and the output directory's absolute paths are replaced by `<checkout>` and `<out>` (commit ef921c66, click to expand)</summary>

```text
######## r0-64m
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 64MiB --runs 1 --json <out>/r0-64m.json`
   Compiling rvisor-kernel-platform v0.1.0 (<checkout>/crates/rvisor-kernel-platform)
   Compiling rvisor-image v0.1.0 (<checkout>/crates/rvisor-image)
   Compiling rvisor-warden-snapshot v0.1.0 (<checkout>/crates/rvisor-warden-snapshot)
   Compiling rvisor-worker-switch v0.1.0 (<checkout>/crates/rvisor-worker-switch)
   Compiling rvisor-warden v0.1.0 (<checkout>/crates/rvisor-warden)
    Finished `release` profile [optimized] target(s) in 15.10s
   Compiling rvisor-bench v0.1.0 (<checkout>/crates/rvisor-bench)
    Finished `release` profile [optimized] target(s) in 7.84s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 64MiB --runs 1 --json <out>/r0-64m.json`
gpu-parity [native 64MiB run=0]: live_interruption_ms=720.9
gpu-parity [warden 64MiB run=0]: live_interruption_ms=2028.0 stop_to_durable_ms=1619.0 restore_to_ready_ms=3044.2 restore_to_verified_ms=3192.1
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 720.9 [720.9 .. 720.9] (n=1) | 2028.0 [2028.0 .. 2028.0] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 1619.0 [1619.0 .. 1619.0] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 3044.2 [3044.2 .. 3044.2] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 3192.1 [3192.1 .. 3192.1] (n=1) |
| live_request_to_ack_ms | 729.0 [729.0 .. 729.0] (n=1) | 2061.6 [2061.6 .. 2061.6] (n=1) |
| live_request_to_durable_ms |  | 3203.5 [3203.5 .. 3203.5] (n=1) |
| live_ops_before_durable |  | 98 [98 .. 98] (n=1) |
| stop_request_to_ack_ms |  | 1184.8 [1184.8 .. 1184.8] (n=1) |
| restore_to_first_op_ms |  | 3049.0 [3049.0 .. 3049.0] (n=1) |
| live_restore_to_ready_ms |  | 3145.4 [3145.4 .. 3145.4] (n=1) |
| live_restore_to_verified_ms |  | 3294.1 [3294.1 .. 3294.1] (n=1) |
| restore_message_to_ready_ms |  | 3022.9 [3022.9 .. 3022.9] (n=1) |
| helper_resume_ms |  | 2961.0 [2961.0 .. 2961.0] (n=1) |
| driver_lock_ms | 16.8 [16.8 .. 16.8] (n=1) |  |
| driver_checkpoint_ms | 448.9 [448.9 .. 448.9] (n=1) |  |
| driver_restore_ms | 246.1 [246.1 .. 246.1] (n=1) |  |
| driver_unlock_ms | 17.2 [17.2 .. 17.2] (n=1) |  |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes |  | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes |  | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files |  | 301 [301 .. 301] (n=1) |
| restore_disk_read_bytes |  | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| restore_read_calls |  | 806 [806 .. 806] (n=1) |
| restore_read_call_bytes |  | 94.1 MiB [94.1 MiB .. 94.1 MiB] (n=1) |
| backing_page_in_calls |  | 111412 [111412 .. 111412] (n=1) |
| backing_pages_faulted |  | 18448 [18448 .. 18448] (n=1) |
| backing_blob_reads |  | 373 [373 .. 373] (n=1) |
| backing_read_bytes |  | 72.1 MiB [72.1 MiB .. 72.1 MiB] (n=1) |
| cache_dropped_bytes |  | 165.0 MiB [165.0 MiB .. 165.0 MiB] (n=1) |
| source_peak_rss_bytes | 707.7 MiB [707.7 MiB .. 707.7 MiB] (n=1) | 1017.6 MiB [1017.6 MiB .. 1017.6 MiB] (n=1) |
| restore_peak_rss_bytes |  | 782.6 MiB [782.6 MiB .. 782.6 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) | 2.3 [2.3 .. 2.3] (n=1) |
exit=0

######## r1-1g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 1GiB --runs 3 --json <out>/r1-1g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 1GiB --runs 3 --json <out>/r1-1g-cold.json`
gpu-parity [native 1024MiB run=0]: live_interruption_ms=1469.2
gpu-parity [warden 1024MiB run=0]: live_interruption_ms=4176.5 stop_to_durable_ms=4369.6 restore_to_ready_ms=10466.9 restore_to_verified_ms=11815.7
gpu-parity [warden 1024MiB run=1]: live_interruption_ms=4855.0 stop_to_durable_ms=4502.7 restore_to_ready_ms=10440.2 restore_to_verified_ms=11789.7
gpu-parity [native 1024MiB run=1]: live_interruption_ms=1396.3
gpu-parity [native 1024MiB run=2]: live_interruption_ms=1371.3
gpu-parity [warden 1024MiB run=2]: live_interruption_ms=4882.3 stop_to_durable_ms=4642.4 restore_to_ready_ms=10769.0 restore_to_verified_ms=12160.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 1 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 1396.3 [1371.3 .. 1469.2] (n=3) | 4855.0 [4176.5 .. 4882.3] (n=3) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 4502.7 [4369.6 .. 4642.4] (n=3) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 10466.9 [10440.2 .. 10769.0] (n=3) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 11815.7 [11789.7 .. 12160.6] (n=3) |
| live_request_to_ack_ms | 1391.2 [1381.8 .. 1406.3] (n=3) | 4891.1 [4216.3 .. 4918.3] (n=3) |
| live_request_to_durable_ms |  | 5181.0 [5156.3 .. 6334.1] (n=3) |
| live_ops_before_durable |  | 4 [4 .. 59] (n=3) |
| stop_request_to_ack_ms |  | 3198.2 [3058.6 .. 3319.3] (n=3) |
| restore_to_first_op_ms |  | 10472.6 [10446.2 .. 10766.9] (n=3) |
| live_restore_to_ready_ms |  | 10811.0 [10733.0 .. 10814.9] (n=3) |
| live_restore_to_verified_ms |  | 12250.4 [12086.0 .. 12291.5] (n=3) |
| restore_message_to_ready_ms |  | 10445.0 [10418.4 .. 10747.5] (n=3) |
| helper_resume_ms |  | 10381.0 [10359.0 .. 10686.0] (n=3) |
| driver_lock_ms | 18.4 [18.4 .. 18.5] (n=3) |  |
| driver_checkpoint_ms | 903.8 [898.9 .. 918.6] (n=3) |  |
| driver_restore_ms | 449.7 [446.2 .. 450.4] (n=3) |  |
| driver_unlock_ms | 18.9 [18.3 .. 19.2] (n=3) |  |
| device_bytes | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=3) | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=3) |
| live_snapshot_bytes |  | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_bytes |  | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_files |  | 400 [399 .. 410] (n=3) |
| restore_disk_read_bytes |  | 1039.3 MiB [1039.3 MiB .. 1039.3 MiB] (n=3) |
| restore_read_calls |  | 4651 [4645 .. 4652] (n=3) |
| restore_read_call_bytes |  | 1054.3 MiB [1054.3 MiB .. 1054.4 MiB] (n=3) |
| backing_page_in_calls |  | 115249 [115249 .. 115250] (n=3) |
| backing_pages_faulted |  | 264230 [264195 .. 264230] (n=3) |
| backing_blob_reads |  | 4211 [4210 .. 4211] (n=3) |
| backing_read_bytes |  | 1032.1 MiB [1032.0 MiB .. 1032.1 MiB] (n=3) |
| cache_dropped_bytes |  | 3127.3 MiB [2085.2 MiB .. 4167.3 MiB] (n=3) |
| source_peak_rss_bytes | 1667.2 MiB [1667.0 MiB .. 1667.2 MiB] (n=3) | 3078.1 MiB [3078.0 MiB .. 3078.4 MiB] (n=3) |
| restore_peak_rss_bytes |  | 2718.7 MiB [2717.8 MiB .. 2718.9 MiB] (n=3) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=3) | 0.0 [0.0 .. 0.0] (n=3) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=3) | 2.2 [2.2 .. 4.2] (n=3) |
exit=0

######## r2-1g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 1GiB --runs 3 --keep-cache --json <out>/r2-1g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 1GiB --runs 3 --keep-cache --json <out>/r2-1g-warm.json`
gpu-parity [native 1024MiB run=0]: live_interruption_ms=1395.6
gpu-parity [warden 1024MiB run=0]: live_interruption_ms=4261.0 stop_to_durable_ms=4304.9 restore_to_ready_ms=3842.4 restore_to_verified_ms=5181.8
gpu-parity [warden 1024MiB run=1]: live_interruption_ms=4513.6 stop_to_durable_ms=4484.2 restore_to_ready_ms=3837.3 restore_to_verified_ms=5188.9
gpu-parity [native 1024MiB run=1]: live_interruption_ms=1393.0
gpu-parity [native 1024MiB run=2]: live_interruption_ms=1379.0
gpu-parity [warden 1024MiB run=2]: live_interruption_ms=4823.2 stop_to_durable_ms=3909.4 restore_to_ready_ms=4101.3 restore_to_verified_ms=5449.8
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 1 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 1393.0 [1379.0 .. 1395.6] (n=3) | 4513.6 [4261.0 .. 4823.2] (n=3) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 4304.9 [3909.4 .. 4484.2] (n=3) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 3842.4 [3837.3 .. 4101.3] (n=3) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 5188.9 [5181.8 .. 5449.8] (n=3) |
| live_request_to_ack_ms | 1406.3 [1392.2 .. 1406.7] (n=3) | 4549.2 [4300.1 .. 4858.5] (n=3) |
| live_request_to_durable_ms |  | 5910.5 [5120.6 .. 6465.7] (n=3) |
| live_ops_before_durable |  | 4 [4 .. 62] (n=3) |
| stop_request_to_ack_ms |  | 3184.5 [2972.4 .. 3683.7] (n=3) |
| restore_to_first_op_ms |  | 3842.9 [3837.4 .. 4101.4] (n=3) |
| live_restore_to_ready_ms |  | 3855.7 [3558.1 .. 3914.6] (n=3) |
| live_restore_to_verified_ms |  | 5195.7 [4905.2 .. 5260.3] (n=3) |
| restore_message_to_ready_ms |  | 3819.8 [3815.3 .. 4079.3] (n=3) |
| helper_resume_ms |  | 3795.0 [3789.0 .. 4052.0] (n=3) |
| driver_lock_ms | 19.1 [18.7 .. 19.2] (n=3) |  |
| driver_checkpoint_ms | 901.9 [898.6 .. 916.4] (n=3) |  |
| driver_restore_ms | 455.1 [453.3 .. 465.9] (n=3) |  |
| driver_unlock_ms | 19.1 [18.2 .. 19.4] (n=3) |  |
| device_bytes | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=3) | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=3) |
| live_snapshot_bytes |  | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_bytes |  | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_files |  | 406 [394 .. 415] (n=3) |
| restore_disk_read_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| restore_read_calls |  | 4651 [4641 .. 4652] (n=3) |
| restore_read_call_bytes |  | 1054.3 MiB [1054.1 MiB .. 1054.3 MiB] (n=3) |
| backing_page_in_calls |  | 115252 [115252 .. 115252] (n=3) |
| backing_pages_faulted |  | 264358 [264358 .. 264358] (n=3) |
| backing_blob_reads |  | 4213 [4213 .. 4213] (n=3) |
| backing_read_bytes |  | 1032.6 MiB [1032.6 MiB .. 1032.6 MiB] (n=3) |
| cache_dropped_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| source_peak_rss_bytes | 1667.1 MiB [1667.0 MiB .. 1667.5 MiB] (n=3) | 3077.8 MiB [3077.0 MiB .. 3078.5 MiB] (n=3) |
| restore_peak_rss_bytes |  | 2719.0 MiB [2718.2 MiB .. 2719.1 MiB] (n=3) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=3) | 0.1 [0.0 .. 0.1] (n=3) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=3) | 0.8 [0.7 .. 0.9] (n=3) |
exit=0

######## r3-4g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 4GiB --runs 3 --json <out>/r3-4g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 4GiB --runs 3 --json <out>/r3-4g-cold.json`
gpu-parity [native 4096MiB run=0]: live_interruption_ms=5176.7
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11783.8 stop_to_durable_ms=13559.0 restore_to_ready_ms=34373.0 restore_to_verified_ms=39587.5
gpu-parity [warden 4096MiB run=1]: live_interruption_ms=14462.3 stop_to_durable_ms=13542.8 restore_to_ready_ms=36400.0 restore_to_verified_ms=41607.1
gpu-parity [native 4096MiB run=1]: live_interruption_ms=5150.1
gpu-parity [native 4096MiB run=2]: live_interruption_ms=5198.2
gpu-parity [warden 4096MiB run=2]: live_interruption_ms=11971.1 stop_to_durable_ms=11747.3 restore_to_ready_ms=34267.0 restore_to_verified_ms=39447.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 5176.7 [5150.1 .. 5198.2] (n=3) | 11971.1 [11783.8 .. 14462.3] (n=3) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 13542.8 [11747.3 .. 13559.0] (n=3) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 34373.0 [34267.0 .. 36400.0] (n=3) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 39587.5 [39447.0 .. 41607.1] (n=3) |
| live_request_to_ack_ms | 3494.9 [3420.0 .. 3537.7] (n=3) | 12007.8 [11817.5 .. 14489.2] (n=3) |
| live_request_to_durable_ms |  | 16175.8 [14767.2 .. 16939.4] (n=3) |
| live_ops_before_durable |  | 3 [3 .. 3] (n=3) |
| stop_request_to_ack_ms |  | 9345.5 [9266.8 .. 11458.6] (n=3) |
| restore_to_first_op_ms |  | 34372.0 [34266.1 .. 36416.8] (n=3) |
| live_restore_to_ready_ms |  | 34807.3 [34605.0 .. 35324.2] (n=3) |
| live_restore_to_verified_ms |  | 40009.2 [39801.9 .. 40523.5] (n=3) |
| restore_message_to_ready_ms |  | 34350.7 [34245.0 .. 36377.7] (n=3) |
| helper_resume_ms |  | 34282.0 [34186.0 .. 36308.0] (n=3) |
| driver_lock_ms | 23.0 [22.5 .. 24.2] (n=3) |  |
| driver_checkpoint_ms | 2391.1 [2359.0 .. 2429.4] (n=3) |  |
| driver_restore_ms | 1063.9 [1019.0 .. 1067.3] (n=3) |  |
| driver_unlock_ms | 17.7 [17.3 .. 17.9] (n=3) |  |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=3) | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=3) |
| live_snapshot_bytes |  | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=3) |
| stop_snapshot_bytes |  | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=3) |
| stop_snapshot_files |  | 786 [784 .. 795] (n=3) |
| restore_disk_read_bytes |  | 4111.4 MiB [4111.4 MiB .. 4111.4 MiB] (n=3) |
| restore_read_calls |  | 16949 [16949 .. 16951] (n=3) |
| restore_read_call_bytes |  | 4126.2 MiB [4126.2 MiB .. 4126.3 MiB] (n=3) |
| backing_page_in_calls |  | 127537 [127537 .. 127537] (n=3) |
| backing_pages_faulted |  | 1050627 [1050627 .. 1050662] (n=3) |
| backing_blob_reads |  | 16498 [16498 .. 16499] (n=3) |
| backing_read_bytes |  | 4104.0 MiB [4104.0 MiB .. 4104.1 MiB] (n=3) |
| cache_dropped_bytes |  | 12341.3 MiB [8229.3 MiB .. 16453.7 MiB] (n=3) |
| source_peak_rss_bytes | 4739.4 MiB [4739.4 MiB .. 4739.5 MiB] (n=3) | 10106.2 MiB [10105.8 MiB .. 10106.8 MiB] (n=3) |
| restore_peak_rss_bytes |  | 8867.9 MiB [8867.4 MiB .. 8868.2 MiB] (n=3) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=3) | 0.1 [0.0 .. 0.1] (n=3) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=3) | 7.2 [2.4 .. 11.9] (n=3) |
exit=0

######## r4-4g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.08s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 4GiB --runs 3 --keep-cache --json <out>/r4-4g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 4GiB --runs 3 --keep-cache --json <out>/r4-4g-warm.json`
gpu-parity [native 4096MiB run=0]: live_interruption_ms=5176.3
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=12453.8 stop_to_durable_ms=13699.5 restore_to_ready_ms=8198.9 restore_to_verified_ms=13404.2
gpu-parity [warden 4096MiB run=1]: live_interruption_ms=13900.2 stop_to_durable_ms=13655.9 restore_to_ready_ms=8016.5 restore_to_verified_ms=13222.4
gpu-parity [native 4096MiB run=1]: live_interruption_ms=5170.2
gpu-parity [native 4096MiB run=2]: live_interruption_ms=5181.5
gpu-parity [warden 4096MiB run=2]: live_interruption_ms=14257.1 stop_to_durable_ms=11641.6 restore_to_ready_ms=8785.5 restore_to_verified_ms=14616.5
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 5176.3 [5170.2 .. 5181.5] (n=3) | 13900.2 [12453.8 .. 14257.1] (n=3) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 13655.9 [11641.6 .. 13699.5] (n=3) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 8198.9 [8016.5 .. 8785.5] (n=3) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 13404.2 [13222.4 .. 14616.5] (n=3) |
| live_request_to_ack_ms | 3548.9 [3457.3 .. 3551.1] (n=3) | 13927.3 [12489.3 .. 14283.5] (n=3) |
| live_request_to_durable_ms |  | 14548.5 [14182.4 .. 17407.2] (n=3) |
| live_ops_before_durable |  | 3 [3 .. 3] (n=3) |
| stop_request_to_ack_ms |  | 9522.5 [9462.6 .. 11417.1] (n=3) |
| restore_to_first_op_ms |  | 8208.7 [8014.1 .. 8783.3] (n=3) |
| live_restore_to_ready_ms |  | 8039.7 [7508.8 .. 9052.0] (n=3) |
| live_restore_to_verified_ms |  | 13349.7 [13238.8 .. 14295.3] (n=3) |
| restore_message_to_ready_ms |  | 8176.7 [7994.0 .. 8763.6] (n=3) |
| helper_resume_ms |  | 8151.0 [7966.0 .. 8738.0] (n=3) |
| driver_lock_ms | 24.7 [24.1 .. 24.9] (n=3) |  |
| driver_checkpoint_ms | 2375.4 [2360.2 .. 2404.6] (n=3) |  |
| driver_restore_ms | 1103.5 [1055.4 .. 1131.5] (n=3) |  |
| driver_unlock_ms | 17.9 [17.0 .. 18.1] (n=3) |  |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=3) | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=3) |
| live_snapshot_bytes |  | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=3) |
| stop_snapshot_bytes |  | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=3) |
| stop_snapshot_files |  | 785 [784 .. 797] (n=3) |
| restore_disk_read_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| restore_read_calls |  | 16948 [16933 .. 16949] (n=3) |
| restore_read_call_bytes |  | 4126.2 MiB [4126.1 MiB .. 4126.2 MiB] (n=3) |
| backing_page_in_calls |  | 127540 [127539 .. 127540] (n=3) |
| backing_pages_faulted |  | 1050819 [1050726 .. 1050819] (n=3) |
| backing_blob_reads |  | 16501 [16500 .. 16501] (n=3) |
| backing_read_bytes |  | 4104.8 MiB [4104.4 MiB .. 4104.8 MiB] (n=3) |
| cache_dropped_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| source_peak_rss_bytes | 4739.5 MiB [4739.4 MiB .. 4739.5 MiB] (n=3) | 10107.0 MiB [10106.9 MiB .. 10107.1 MiB] (n=3) |
| restore_peak_rss_bytes |  | 8867.4 MiB [8867.1 MiB .. 8868.1 MiB] (n=3) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=3) | 0.0 [0.0 .. 0.1] (n=3) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=3) | 6.4 [0.6 .. 10.5] (n=3) |
exit=0
```

</details>

<details>
<summary>Raw output of the before and after invocations, with the same replacements and `<checkout-with-2042>` for the second checkout (commits 406c6bbf and 0d571839, click to expand)</summary>

```text
######## q0-base-64m
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns warden --vram-sizes 64MiB --runs 1 --json <out>/q0-base-64m.json`
   Compiling ring v0.17.14
   Compiling rustls v0.23.46
   Compiling rvisor-kernel-net v0.1.0 (<checkout>/crates/rvisor-kernel-net)
   Compiling rustls-webpki v0.103.17
   Compiling rvisor-blob v0.1.0 (<checkout>/crates/rvisor-blob)
   Compiling rvisor-infra-svid v0.1.0 (<checkout>/crates/rvisor-infra-svid)
   Compiling rvisor-worker-switch v0.1.0 (<checkout>/crates/rvisor-worker-switch)
   Compiling rvisor-kernel-sys v0.1.0 (<checkout>/crates/rvisor-kernel-sys)
   Compiling rvisor-image v0.1.0 (<checkout>/crates/rvisor-image)
   Compiling rvisor-worker-pager v0.1.0 (<checkout>/crates/rvisor-worker-pager)
   Compiling rvisor-warden-snapshot v0.1.0 (<checkout>/crates/rvisor-warden-snapshot)
   Compiling rvisor-warden v0.1.0 (<checkout>/crates/rvisor-warden)
    Finished `release` profile [optimized] target(s) in 26.95s
   Compiling ring v0.17.14
   Compiling rvisor-warden-gpu v0.1.0 (<checkout>/crates/rvisor-warden-gpu)
   Compiling rustls-webpki v0.103.17
   Compiling rustls v0.23.46
   Compiling rvisor-blob v0.1.0 (<checkout>/crates/rvisor-blob)
   Compiling rvisor-bench v0.1.0 (<checkout>/crates/rvisor-bench)
    Finished `release` profile [optimized] target(s) in 14.54s
     Running `target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 64MiB --runs 1 --json <out>/q0-base-64m.json`
gpu-parity [warden 64MiB run=0]: live_interruption_ms=2130.3 stop_to_durable_ms=1641.5 restore_to_ready_ms=12831.7 restore_to_verified_ms=12986.8
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 2130.3 [2130.3 .. 2130.3] (n=1) |
| **score** stop_to_durable_ms | 1641.5 [1641.5 .. 1641.5] (n=1) |
| **score** restore_to_ready_ms | 12831.7 [12831.7 .. 12831.7] (n=1) |
| **score** restore_to_verified_ms | 12986.8 [12986.8 .. 12986.8] (n=1) |
| live_request_to_ack_ms | 2173.0 [2173.0 .. 2173.0] (n=1) |
| live_request_to_durable_ms | 3204.5 [3204.5 .. 3204.5] (n=1) |
| live_ops_before_durable | 88 [88 .. 88] (n=1) |
| stop_request_to_ack_ms | 1215.1 [1215.1 .. 1215.1] (n=1) |
| restore_to_first_op_ms | 12841.3 [12841.3 .. 12841.3] (n=1) |
| live_restore_to_ready_ms | 13024.6 [13024.6 .. 13024.6] (n=1) |
| live_restore_to_verified_ms | 13182.6 [13182.6 .. 13182.6] (n=1) |
| restore_message_to_ready_ms | 12809.5 [12809.5 .. 12809.5] (n=1) |
| helper_resume_ms | 12743.0 [12743.0 .. 12743.0] (n=1) |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files | 290 [290 .. 290] (n=1) |
| restore_disk_read_bytes | 77.9 MiB [77.9 MiB .. 77.9 MiB] (n=1) |
| restore_read_calls | 15945 [15945 .. 15945] (n=1) |
| restore_read_call_bytes | 3779.3 MiB [3779.3 MiB .. 3779.3 MiB] (n=1) |
| backing_page_in_calls | 126544 [126544 .. 126544] (n=1) |
| backing_pages_faulted | 961688 [961688 .. 961688] (n=1) |
| backing_blob_reads | 15505 [15505 .. 15505] (n=1) |
| backing_read_bytes | 3756.6 MiB [3756.6 MiB .. 3756.6 MiB] (n=1) |
| cache_dropped_bytes | 165.0 MiB [165.0 MiB .. 165.0 MiB] (n=1) |
| source_peak_rss_bytes | 1013.1 MiB [1013.1 MiB .. 1013.1 MiB] (n=1) |
| restore_peak_rss_bytes | 804.0 MiB [804.0 MiB .. 804.0 MiB] (n=1) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 2.5 [2.5 .. 2.5] (n=1) |
exit=0

######## q0-2042-64m
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 64MiB --runs 1 --json <out>/q0-2042-64m.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 64MiB --runs 1 --json <out>/q0-2042-64m.json`
gpu-parity [warden 64MiB run=0]: live_interruption_ms=2013.7 stop_to_durable_ms=1728.7 restore_to_ready_ms=2838.8 restore_to_verified_ms=2984.8
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 2013.7 [2013.7 .. 2013.7] (n=1) |
| **score** stop_to_durable_ms | 1728.7 [1728.7 .. 1728.7] (n=1) |
| **score** restore_to_ready_ms | 2838.8 [2838.8 .. 2838.8] (n=1) |
| **score** restore_to_verified_ms | 2984.8 [2984.8 .. 2984.8] (n=1) |
| live_request_to_ack_ms | 2054.1 [2054.1 .. 2054.1] (n=1) |
| live_request_to_durable_ms | 3137.4 [3137.4 .. 3137.4] (n=1) |
| live_ops_before_durable | 91 [91 .. 91] (n=1) |
| stop_request_to_ack_ms | 1287.5 [1287.5 .. 1287.5] (n=1) |
| restore_to_first_op_ms | 2843.6 [2843.6 .. 2843.6] (n=1) |
| live_restore_to_ready_ms | 2995.1 [2995.1 .. 2995.1] (n=1) |
| live_restore_to_verified_ms | 3145.0 [3145.0 .. 3145.0] (n=1) |
| restore_message_to_ready_ms | 2816.5 [2816.5 .. 2816.5] (n=1) |
| helper_resume_ms | 2755.0 [2755.0 .. 2755.0] (n=1) |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files | 289 [289 .. 289] (n=1) |
| restore_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| restore_read_calls | 806 [806 .. 806] (n=1) |
| restore_read_call_bytes | 94.1 MiB [94.1 MiB .. 94.1 MiB] (n=1) |
| backing_page_in_calls | 111411 [111411 .. 111411] (n=1) |
| backing_pages_faulted | 18448 [18448 .. 18448] (n=1) |
| backing_blob_reads | 373 [373 .. 373] (n=1) |
| backing_read_bytes | 72.1 MiB [72.1 MiB .. 72.1 MiB] (n=1) |
| cache_dropped_bytes | 165.0 MiB [165.0 MiB .. 165.0 MiB] (n=1) |
| source_peak_rss_bytes | 1014.1 MiB [1014.1 MiB .. 1014.1 MiB] (n=1) |
| restore_peak_rss_bytes | 782.9 MiB [782.9 MiB .. 782.9 MiB] (n=1) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 2.4 [2.4 .. 2.4] (n=1) |
exit=0

######## q1-base-1g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns warden --vram-sizes 1GiB --runs 1 --json <out>/q1-base-1g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 1GiB --runs 1 --json <out>/q1-base-1g-cold.json`
gpu-parity [warden 1024MiB run=0]: live_interruption_ms=4457.3 stop_to_durable_ms=4559.0 restore_to_ready_ms=160431.4 restore_to_verified_ms=161790.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 1 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 4457.3 [4457.3 .. 4457.3] (n=1) |
| **score** stop_to_durable_ms | 4559.0 [4559.0 .. 4559.0] (n=1) |
| **score** restore_to_ready_ms | 160431.4 [160431.4 .. 160431.4] (n=1) |
| **score** restore_to_verified_ms | 161790.6 [161790.6 .. 161790.6] (n=1) |
| live_request_to_ack_ms | 4494.3 [4494.3 .. 4494.3] (n=1) |
| live_request_to_durable_ms | 6770.5 [6770.5 .. 6770.5] (n=1) |
| live_ops_before_durable | 70 [70 .. 70] (n=1) |
| stop_request_to_ack_ms | 3199.2 [3199.2 .. 3199.2] (n=1) |
| restore_to_first_op_ms | 160441.9 [160441.9 .. 160441.9] (n=1) |
| live_restore_to_ready_ms | 160142.9 [160142.9 .. 160142.9] (n=1) |
| live_restore_to_verified_ms | 161509.4 [161509.4 .. 161509.4] (n=1) |
| restore_message_to_ready_ms | 160409.8 [160409.8 .. 160409.8] (n=1) |
| helper_resume_ms | 160347.0 [160347.0 .. 160347.0] (n=1) |
| device_bytes | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=1) |
| live_snapshot_bytes | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=1) |
| stop_snapshot_bytes | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=1) |
| stop_snapshot_files | 416 [416 .. 416] (n=1) |
| restore_disk_read_bytes | 1038.0 MiB [1038.0 MiB .. 1038.0 MiB] (n=1) |
| restore_read_calls | 231467 [231467 .. 231467] (n=1) |
| restore_read_call_bytes | 56714.3 MiB [56714.3 MiB .. 56714.3 MiB] (n=1) |
| backing_page_in_calls | 342062 [342062 .. 342062] (n=1) |
| backing_pages_faulted | 14513099 [14513099 .. 14513099] (n=1) |
| backing_blob_reads | 231024 [231024 .. 231024] (n=1) |
| backing_read_bytes | 56691.8 MiB [56691.8 MiB .. 56691.8 MiB] (n=1) |
| cache_dropped_bytes | 2085.2 MiB [2085.2 MiB .. 2085.2 MiB] (n=1) |
| source_peak_rss_bytes | 3078.9 MiB [3078.9 MiB .. 3078.9 MiB] (n=1) |
| restore_peak_rss_bytes | 2862.2 MiB [2862.2 MiB .. 2862.2 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 2.4 [2.4 .. 2.4] (n=1) |
exit=0

######## q2-2042-1g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 1GiB --runs 3 --json <out>/q2-2042-1g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 1GiB --runs 3 --json <out>/q2-2042-1g-cold.json`
gpu-parity [warden 1024MiB run=0]: live_interruption_ms=4564.0 stop_to_durable_ms=4662.7 restore_to_ready_ms=11085.4 restore_to_verified_ms=12437.0
gpu-parity [warden 1024MiB run=1]: live_interruption_ms=4896.5 stop_to_durable_ms=4272.8 restore_to_ready_ms=10391.4 restore_to_verified_ms=11743.3
gpu-parity [warden 1024MiB run=2]: live_interruption_ms=4303.1 stop_to_durable_ms=4653.8 restore_to_ready_ms=10767.4 restore_to_verified_ms=12119.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 1 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 4564.0 [4303.1 .. 4896.5] (n=3) |
| **score** stop_to_durable_ms | 4653.8 [4272.8 .. 4662.7] (n=3) |
| **score** restore_to_ready_ms | 10767.4 [10391.4 .. 11085.4] (n=3) |
| **score** restore_to_verified_ms | 12119.0 [11743.3 .. 12437.0] (n=3) |
| live_request_to_ack_ms | 4601.7 [4352.7 .. 4933.5] (n=3) |
| live_request_to_durable_ms | 5711.7 [5182.3 .. 6829.7] (n=3) |
| live_ops_before_durable | 5 [4 .. 65] (n=3) |
| stop_request_to_ack_ms | 3224.4 [3055.0 .. 3257.1] (n=3) |
| restore_to_first_op_ms | 10773.6 [10396.2 .. 11091.5] (n=3) |
| live_restore_to_ready_ms | 10584.7 [10535.5 .. 10759.0] (n=3) |
| live_restore_to_verified_ms | 12123.1 [11944.2 .. 12145.4] (n=3) |
| restore_message_to_ready_ms | 10745.6 [10369.6 .. 11063.4] (n=3) |
| helper_resume_ms | 10684.0 [10304.0 .. 10996.0] (n=3) |
| device_bytes | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=3) |
| live_snapshot_bytes | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_bytes | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_files | 403 [394 .. 419] (n=3) |
| restore_disk_read_bytes | 1039.3 MiB [1039.3 MiB .. 1039.3 MiB] (n=3) |
| restore_read_calls | 4650 [4649 .. 4657] (n=3) |
| restore_read_call_bytes | 1054.1 MiB [1054.1 MiB .. 1054.2 MiB] (n=3) |
| backing_page_in_calls | 115249 [115249 .. 115250] (n=3) |
| backing_pages_faulted | 264230 [264230 .. 264230] (n=3) |
| backing_blob_reads | 4211 [4211 .. 4211] (n=3) |
| backing_read_bytes | 1032.1 MiB [1032.1 MiB .. 1032.1 MiB] (n=3) |
| cache_dropped_bytes | 3127.3 MiB [2085.2 MiB .. 5195.7 MiB] (n=3) |
| source_peak_rss_bytes | 3076.9 MiB [3075.3 MiB .. 3078.2 MiB] (n=3) |
| restore_peak_rss_bytes | 2717.7 MiB [2717.1 MiB .. 2718.0 MiB] (n=3) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=3) |
| clock_offset_max_ms | 2.3 [2.2 .. 2.8] (n=3) |
exit=0

######## q3-base-1g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s
     Running `target/debug/xtask bench gpu-parity --columns warden --vram-sizes 1GiB --runs 3 --keep-cache --json <out>/q3-base-1g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 1GiB --runs 3 --keep-cache --json <out>/q3-base-1g-warm.json`
gpu-parity [warden 1024MiB run=0]: live_interruption_ms=4423.2 stop_to_durable_ms=4460.8 restore_to_ready_ms=22764.8 restore_to_verified_ms=24112.9
gpu-parity [warden 1024MiB run=1]: live_interruption_ms=4851.9 stop_to_durable_ms=4283.7 restore_to_ready_ms=20927.9 restore_to_verified_ms=22269.5
gpu-parity [warden 1024MiB run=2]: live_interruption_ms=4514.0 stop_to_durable_ms=4147.5 restore_to_ready_ms=20442.8 restore_to_verified_ms=21794.4
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 1 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 4514.0 [4423.2 .. 4851.9] (n=3) |
| **score** stop_to_durable_ms | 4283.7 [4147.5 .. 4460.8] (n=3) |
| **score** restore_to_ready_ms | 20927.9 [20442.8 .. 22764.8] (n=3) |
| **score** restore_to_verified_ms | 22269.5 [21794.4 .. 24112.9] (n=3) |
| live_request_to_ack_ms | 4549.4 [4462.8 .. 4890.9] (n=3) |
| live_request_to_durable_ms | 5831.4 [5144.5 .. 6563.3] (n=3) |
| live_ops_before_durable | 4 [4 .. 56] (n=3) |
| stop_request_to_ack_ms | 3128.0 [3026.4 .. 3882.8] (n=3) |
| restore_to_first_op_ms | 20927.8 [20442.9 .. 22764.8] (n=3) |
| live_restore_to_ready_ms | 21320.9 [20462.1 .. 21351.8] (n=3) |
| live_restore_to_verified_ms | 22664.7 [21805.2 .. 22702.0] (n=3) |
| restore_message_to_ready_ms | 20906.1 [20420.7 .. 22743.4] (n=3) |
| helper_resume_ms | 20880.0 [20393.0 .. 22715.0] (n=3) |
| device_bytes | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=3) |
| live_snapshot_bytes | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_bytes | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_files | 402 [395 .. 421] (n=3) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| restore_read_calls | 231468 [231459 .. 231468] (n=3) |
| restore_read_call_bytes | 56714.5 MiB [56714.3 MiB .. 56714.5 MiB] (n=3) |
| backing_page_in_calls | 342070 [342070 .. 342070] (n=3) |
| backing_pages_faulted | 14513367 [14513367 .. 14513368] (n=3) |
| backing_blob_reads | 231031 [231031 .. 231031] (n=3) |
| backing_read_bytes | 56692.8 MiB [56692.8 MiB .. 56692.8 MiB] (n=3) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| source_peak_rss_bytes | 3077.4 MiB [3076.8 MiB .. 3077.4 MiB] (n=3) |
| restore_peak_rss_bytes | 2865.4 MiB [2863.7 MiB .. 2865.5 MiB] (n=3) |
| clock_offset_min_ms | 0.1 [0.0 .. 0.1] (n=3) |
| clock_offset_max_ms | 0.7 [0.6 .. 4.2] (n=3) |
exit=0

######## q4-2042-1g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 1GiB --runs 3 --keep-cache --json <out>/q4-2042-1g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 1GiB --runs 3 --keep-cache --json <out>/q4-2042-1g-warm.json`
gpu-parity [warden 1024MiB run=0]: live_interruption_ms=4221.9 stop_to_durable_ms=4480.2 restore_to_ready_ms=4029.5 restore_to_verified_ms=5376.0
gpu-parity [warden 1024MiB run=1]: live_interruption_ms=4760.4 stop_to_durable_ms=4371.2 restore_to_ready_ms=3758.7 restore_to_verified_ms=5106.3
gpu-parity [warden 1024MiB run=2]: live_interruption_ms=4825.4 stop_to_durable_ms=3904.8 restore_to_ready_ms=3802.2 restore_to_verified_ms=5148.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 1 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 4760.4 [4221.9 .. 4825.4] (n=3) |
| **score** stop_to_durable_ms | 4371.2 [3904.8 .. 4480.2] (n=3) |
| **score** restore_to_ready_ms | 3802.2 [3758.7 .. 4029.5] (n=3) |
| **score** restore_to_verified_ms | 5148.0 [5106.3 .. 5376.0] (n=3) |
| live_request_to_ack_ms | 4798.1 [4252.0 .. 4861.5] (n=3) |
| live_request_to_durable_ms | 5129.7 [5075.4 .. 6471.5] (n=3) |
| live_ops_before_durable | 4 [4 .. 65] (n=3) |
| stop_request_to_ack_ms | 3064.3 [3043.6 .. 3685.7] (n=3) |
| restore_to_first_op_ms | 3802.5 [3759.4 .. 4029.7] (n=3) |
| live_restore_to_ready_ms | 3833.6 [3465.6 .. 4109.0] (n=3) |
| live_restore_to_verified_ms | 5173.9 [4804.3 .. 5453.0] (n=3) |
| restore_message_to_ready_ms | 3780.3 [3736.5 .. 4006.0] (n=3) |
| helper_resume_ms | 3753.0 [3711.0 .. 3980.0] (n=3) |
| device_bytes | 1024.0 MiB [1024.0 MiB .. 1024.0 MiB] (n=3) |
| live_snapshot_bytes | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_bytes | 1051.7 MiB [1051.7 MiB .. 1051.7 MiB] (n=3) |
| stop_snapshot_files | 399 [394 .. 418] (n=3) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| restore_read_calls | 4652 [4649 .. 4652] (n=3) |
| restore_read_call_bytes | 1054.3 MiB [1054.1 MiB .. 1054.3 MiB] (n=3) |
| backing_page_in_calls | 115252 [115252 .. 115252] (n=3) |
| backing_pages_faulted | 264358 [264358 .. 264358] (n=3) |
| backing_blob_reads | 4213 [4213 .. 4213] (n=3) |
| backing_read_bytes | 1032.6 MiB [1032.6 MiB .. 1032.6 MiB] (n=3) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| source_peak_rss_bytes | 3078.5 MiB [3077.5 MiB .. 3078.7 MiB] (n=3) |
| restore_peak_rss_bytes | 2718.6 MiB [2718.5 MiB .. 2719.0 MiB] (n=3) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.1] (n=3) |
| clock_offset_max_ms | 0.9 [0.7 .. 1.0] (n=3) |
exit=0

######## q5-2042-4g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 4GiB --runs 3 --json <out>/q5-2042-4g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 4GiB --runs 3 --json <out>/q5-2042-4g-cold.json`
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11609.1 stop_to_durable_ms=13655.5 restore_to_ready_ms=35191.3 restore_to_verified_ms=40995.8
gpu-parity [warden 4096MiB run=1]: live_interruption_ms=14729.6 stop_to_durable_ms=13895.2 restore_to_ready_ms=35725.2 restore_to_verified_ms=40945.6
gpu-parity [warden 4096MiB run=2]: live_interruption_ms=14665.1 stop_to_durable_ms=14200.2 restore_to_ready_ms=35218.1 restore_to_verified_ms=40407.2
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 14665.1 [11609.1 .. 14729.6] (n=3) |
| **score** stop_to_durable_ms | 13895.2 [13655.5 .. 14200.2] (n=3) |
| **score** restore_to_ready_ms | 35218.1 [35191.3 .. 35725.2] (n=3) |
| **score** restore_to_verified_ms | 40945.6 [40407.2 .. 40995.8] (n=3) |
| live_request_to_ack_ms | 14691.6 [11633.7 .. 14757.4] (n=3) |
| live_request_to_durable_ms | 15033.0 [14953.4 .. 16557.5] (n=3) |
| live_ops_before_durable | 3 [2 .. 3] (n=3) |
| stop_request_to_ack_ms | 9543.5 [9341.3 .. 9992.9] (n=3) |
| restore_to_first_op_ms | 35217.1 [35208.5 .. 35742.0] (n=3) |
| live_restore_to_ready_ms | 35372.1 [35308.3 .. 35484.3] (n=3) |
| live_restore_to_verified_ms | 40694.4 [40533.3 .. 41012.5] (n=3) |
| restore_message_to_ready_ms | 35196.2 [35169.2 .. 35703.2] (n=3) |
| helper_resume_ms | 35133.0 [35106.0 .. 35642.0] (n=3) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=3) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=3) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=3) |
| stop_snapshot_files | 785 [784 .. 796] (n=3) |
| restore_disk_read_bytes | 4111.4 MiB [4111.4 MiB .. 4111.4 MiB] (n=3) |
| restore_read_calls | 16949 [16941 .. 16951] (n=3) |
| restore_read_call_bytes | 4126.2 MiB [4126.2 MiB .. 4126.3 MiB] (n=3) |
| backing_page_in_calls | 127537 [127537 .. 127537] (n=3) |
| backing_pages_faulted | 1050662 [1050627 .. 1050662] (n=3) |
| backing_blob_reads | 16499 [16498 .. 16499] (n=3) |
| backing_read_bytes | 4104.1 MiB [4104.0 MiB .. 4104.1 MiB] (n=3) |
| cache_dropped_bytes | 12345.4 MiB [8229.3 MiB .. 16457.5 MiB] (n=3) |
| source_peak_rss_bytes | 10106.3 MiB [10105.7 MiB .. 10108.3 MiB] (n=3) |
| restore_peak_rss_bytes | 8867.3 MiB [8866.1 MiB .. 8867.6 MiB] (n=3) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.1] (n=3) |
| clock_offset_max_ms | 2.5 [2.1 .. 7.2] (n=3) |
exit=0

######## q6-2042-4g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 4GiB --runs 3 --keep-cache --json <out>/q6-2042-4g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns warden --warden <checkout-with-2042>/target/release/rvisor-warden --vram-sizes 4GiB --runs 3 --keep-cache --json <out>/q6-2042-4g-warm.json`
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11931.0 stop_to_durable_ms=14010.6 restore_to_ready_ms=8086.6 restore_to_verified_ms=13290.5
gpu-parity [warden 4096MiB run=1]: live_interruption_ms=12817.0 stop_to_durable_ms=13956.8 restore_to_ready_ms=8577.6 restore_to_verified_ms=14135.2
gpu-parity [warden 4096MiB run=2]: live_interruption_ms=13927.8 stop_to_durable_ms=11766.1 restore_to_ready_ms=7523.5 restore_to_verified_ms=12691.1
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 12817.0 [11931.0 .. 13927.8] (n=3) |
| **score** stop_to_durable_ms | 13956.8 [11766.1 .. 14010.6] (n=3) |
| **score** restore_to_ready_ms | 8086.6 [7523.5 .. 8577.6] (n=3) |
| **score** restore_to_verified_ms | 13290.5 [12691.1 .. 14135.2] (n=3) |
| live_request_to_ack_ms | 12856.4 [11963.9 .. 13963.8] (n=3) |
| live_request_to_durable_ms | 16961.9 [14233.6 .. 17212.8] (n=3) |
| live_ops_before_durable | 3 [3 .. 3] (n=3) |
| stop_request_to_ack_ms | 9762.5 [9760.3 .. 11530.4] (n=3) |
| restore_to_first_op_ms | 8097.0 [7521.1 .. 8575.8] (n=3) |
| live_restore_to_ready_ms | 8309.8 [8051.3 .. 8848.7] (n=3) |
| live_restore_to_verified_ms | 13514.9 [13235.6 .. 14021.5] (n=3) |
| restore_message_to_ready_ms | 8064.4 [7500.8 .. 8555.5] (n=3) |
| helper_resume_ms | 8037.0 [7474.0 .. 8529.0] (n=3) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=3) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=3) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=3) |
| stop_snapshot_files | 784 [784 .. 796] (n=3) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| restore_read_calls | 16950 [16948 .. 16952] (n=3) |
| restore_read_call_bytes | 4126.2 MiB [4126.2 MiB .. 4126.4 MiB] (n=3) |
| backing_page_in_calls | 127540 [127539 .. 127540] (n=3) |
| backing_pages_faulted | 1050819 [1050726 .. 1050819] (n=3) |
| backing_blob_reads | 16501 [16500 .. 16501] (n=3) |
| backing_read_bytes | 4104.8 MiB [4104.4 MiB .. 4104.8 MiB] (n=3) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=3) |
| source_peak_rss_bytes | 10106.3 MiB [10105.6 MiB .. 10106.6 MiB] (n=3) |
| restore_peak_rss_bytes | 8868.1 MiB [8868.0 MiB .. 8868.1 MiB] (n=3) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=3) |
| clock_offset_max_ms | 0.7 [0.6 .. 11.0] (n=3) |
exit=0

######## q7-base-4g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns warden --vram-sizes 4GiB --runs 1 --keep-cache --json <out>/q7-base-4g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 4GiB --runs 1 --keep-cache --json <out>/q7-base-4g-warm.json`
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11672.1 stop_to_durable_ms=13967.7 restore_to_ready_ms=88045.9 restore_to_verified_ms=93254.9
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11672.1 [11672.1 .. 11672.1] (n=1) |
| **score** stop_to_durable_ms | 13967.7 [13967.7 .. 13967.7] (n=1) |
| **score** restore_to_ready_ms | 88045.9 [88045.9 .. 88045.9] (n=1) |
| **score** restore_to_verified_ms | 93254.9 [93254.9 .. 93254.9] (n=1) |
| live_request_to_ack_ms | 11705.8 [11705.8 .. 11705.8] (n=1) |
| live_request_to_durable_ms | 16593.7 [16593.7 .. 16593.7] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 9408.0 [9408.0 .. 9408.0] (n=1) |
| restore_to_first_op_ms | 88055.6 [88055.6 .. 88055.6] (n=1) |
| live_restore_to_ready_ms | 80914.7 [80914.7 .. 80914.7] (n=1) |
| live_restore_to_verified_ms | 86145.4 [86145.4 .. 86145.4] (n=1) |
| restore_message_to_ready_ms | 88024.8 [88024.8 .. 88024.8] (n=1) |
| helper_resume_ms | 87994.0 [87994.0 .. 87994.0] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 796 [796 .. 796] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 921140 [921140 .. 921140] (n=1) |
| restore_read_call_bytes | 226106.4 MiB [226106.4 MiB .. 226106.4 MiB] (n=1) |
| backing_page_in_calls | 1031730 [1031730 .. 1031730] (n=1) |
| backing_pages_faulted | 57877587 [57877587 .. 57877587] (n=1) |
| backing_blob_reads | 920691 [920691 .. 920691] (n=1) |
| backing_read_bytes | 226084.3 MiB [226084.3 MiB .. 226084.3 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 10107.4 MiB [10107.4 MiB .. 10107.4 MiB] (n=1) |
| restore_peak_rss_bytes | 9517.2 MiB [9517.2 MiB .. 9517.2 MiB] (n=1) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.6 [0.6 .. 0.6] (n=1) |
exit=0
```

</details>

<details>
<summary>Raw output of the failed 4 GiB restore from a dropped cache before pull request 2042 (commit df428bc9, click to expand)</summary>

```text
######## p4-4g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 4GiB --runs 1 --json <out>/p4-4g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 4GiB --runs 1 --json <out>/p4-4g-cold.json`
gpu-parity [native 4096MiB run=0]: live_interruption_ms=5161.1
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11725.4 stop_to_durable_ms=13772.9 ERROR: StartFromManifest failed (-14): GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) (stderr: rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)))
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 5161.1 [5161.1 .. 5161.1] (n=1) | failed (see raw rows) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| live_request_to_ack_ms | 3518.3 [3518.3 .. 3518.3] (n=1) |  |
| driver_lock_ms | 24.9 [24.9 .. 24.9] (n=1) |  |
| driver_checkpoint_ms | 2401.7 [2401.7 .. 2401.7] (n=1) |  |
| driver_restore_ms | 1074.8 [1074.8 .. 1074.8] (n=1) |  |
| driver_unlock_ms | 17.0 [17.0 .. 17.0] (n=1) |  |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |  |
| source_peak_rss_bytes | 4739.5 MiB [4739.5 MiB .. 4739.5 MiB] (n=1) |  |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |  |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) |  |

failed repeats:
- warden 4 GiB run 0: StartFromManifest failed (-14): GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) (stderr: rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)))
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1
```

</details>

<details>
<summary>Output of the checks before the invocations at each of the five commits (lines of test binaries with nothing selected left out; click to expand)</summary>

```text
######## checks before the invocations at 963f0507
11:42:36Z
fmt exit=0
xtask check exit=0
test rvisor-bench gpu exit=0
test result: ok. 51 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.06s
11:43:11Z

######## checks before the invocations at 72714864
12:52:16Z
fmt exit=0
xtask check exit=0
test rvisor-bench gpu exit=0
test result: ok. 53 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.05s
12:52:48Z

######## checks before the invocations at 3cb5fc3a
13:11:06Z
fmt exit=0
xtask check exit=0
test rvisor-bench gpu exit=0
test result: ok. 53 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.06s
13:11:41Z

######## checks before the invocations at 075b4730
13:51:58Z
fmt exit=0
xtask check exit=0
test rvisor-bench gpu exit=0
test result: ok. 53 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.05s
test xtask exit=0
test result: ok. 35 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.15s
13:52:38Z

######## checks before the invocations at c7a5646a
14:00:13Z
fmt exit=0
xtask check exit=0
test rvisor-bench gpu exit=0
test result: ok. 53 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.05s
test rvisor-warden gpu_helper exit=0
test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 13 filtered out; finished in 0.69s
14:01:26Z

######## toolchain, read on the host after the runs: rustc --version, cargo --version, nvcc --version (last line but one)
rustc 1.100.0 (0ef1bc386 2026-11-09)
cargo 1.100.0 (3acc79c0c 2026-11-05)
Cuda compilation tools, release 13.4, V13.4.92
```

</details>

<details>
<summary>Raw output of the two 16 GiB attempts that failed in the harness (commit 22749e04) and of the 16 GiB invocations (commit 963f0507), with the same replacements (click to expand)</summary>

```text
######## u1-16g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --json <out>/u1-16g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --json <out>/u1-16g-cold.json`
gpu-parity [native 16384MiB run=0]: live_interruption_ms=20586.9
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=41842.9 stop_to_durable_ms=52676.3 ERROR: write control frame: Broken pipe (os error 32)
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 20586.9 [20586.9 .. 20586.9] (n=1) | failed (see raw rows) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| live_request_to_ack_ms | 12236.7 [12236.7 .. 12236.7] (n=1) |  |
| driver_lock_ms | 66.9 [66.9 .. 66.9] (n=1) |  |
| driver_checkpoint_ms | 8482.6 [8482.6 .. 8482.6] (n=1) |  |
| driver_restore_ms | 3669.2 [3669.2 .. 3669.2] (n=1) |  |
| driver_unlock_ms | 18.0 [18.0 .. 18.0] (n=1) |  |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |  |
| source_peak_rss_bytes | 17026.6 MiB [17026.6 MiB .. 17026.6 MiB] (n=1) |  |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |  |
| clock_offset_max_ms | 0.1 [0.1 .. 0.1] (n=1) |  |

failed repeats:
- warden 16 GiB run 0: write control frame: Broken pipe (os error 32)
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1

######## u2-16g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/u2-16g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.14s
    Finished `release` profile [optimized] target(s) in 0.07s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/u2-16g-warm.json`
gpu-parity [native 16384MiB run=0]: live_interruption_ms=20480.9
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=41086.7 stop_to_durable_ms=50438.8 ERROR: write control frame: Broken pipe (os error 32)
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 20480.9 [20480.9 .. 20480.9] (n=1) | failed (see raw rows) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| live_request_to_ack_ms | 11946.7 [11946.7 .. 11946.7] (n=1) |  |
| driver_lock_ms | 68.1 [68.1 .. 68.1] (n=1) |  |
| driver_checkpoint_ms | 8270.5 [8270.5 .. 8270.5] (n=1) |  |
| driver_restore_ms | 3590.4 [3590.4 .. 3590.4] (n=1) |  |
| driver_unlock_ms | 17.7 [17.7 .. 17.7] (n=1) |  |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |  |
| source_peak_rss_bytes | 17027.0 MiB [17027.0 MiB .. 17027.0 MiB] (n=1) |  |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |  |
| clock_offset_max_ms | 0.1 [0.1 .. 0.1] (n=1) |  |

failed repeats:
- warden 16 GiB run 0: write control frame: Broken pipe (os error 32)
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1

######## u1-16g-cold, column warden: what the failed repeat had recorded, from its row in the --json file
device_bytes=17179869184
live_interruption_ms=41842.892669
live_ops_before_durable=1
live_request_to_ack_ms=41843.895296
live_request_to_durable_ms=53770.06208
live_snapshot_bytes=17209037308
stop_durable_listing_ms=30.636077
stop_request_to_ack_ms=37263.206144
stop_snapshot_bytes=17209045500
stop_snapshot_files=2344
stop_to_durable_ms=52676.32896
######## u2-16g-warm, column warden: what the failed repeat had recorded, from its row in the --json file
device_bytes=17179869184
live_interruption_ms=41086.719874
live_ops_before_durable=1
live_request_to_ack_ms=41085.864448
live_request_to_durable_ms=52137.003776
live_snapshot_bytes=17209037308
stop_durable_listing_ms=30.756753
stop_request_to_ack_ms=34610.745856
stop_snapshot_bytes=17209045500
stop_snapshot_files=2344
stop_to_durable_ms=50438.817792

######## w0-64m
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 64MiB --runs 1 --json <out>/w0-64m.json`
    Finished `release` profile [optimized] target(s) in 0.07s
   Compiling rvisor-bench v0.1.0 (<checkout>/crates/rvisor-bench)
    Finished `release` profile [optimized] target(s) in 7.89s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 64MiB --runs 1 --json <out>/w0-64m.json`
gpu-parity [native 64MiB run=0]: live_interruption_ms=712.5
gpu-parity [warden 64MiB run=0]: live_interruption_ms=1931.0 stop_to_durable_ms=1618.5 restore_to_ready_ms=2852.1 restore_to_verified_ms=2999.8
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 712.5 [712.5 .. 712.5] (n=1) | 1931.0 [1931.0 .. 1931.0] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 1618.5 [1618.5 .. 1618.5] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 2852.1 [2852.1 .. 2852.1] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 2999.8 [2999.8 .. 2999.8] (n=1) |
| live_request_to_ack_ms | 724.2 [724.2 .. 724.2] (n=1) | 1970.7 [1970.7 .. 1970.7] (n=1) |
| live_request_to_durable_ms |  | 3011.4 [3011.4 .. 3011.4] (n=1) |
| live_ops_before_durable |  | 89 [89 .. 89] (n=1) |
| stop_request_to_ack_ms |  | 1199.5 [1199.5 .. 1199.5] (n=1) |
| restore_to_first_op_ms |  | 2857.1 [2857.1 .. 2857.1] (n=1) |
| live_restore_to_ready_ms |  | 2765.8 [2765.8 .. 2765.8] (n=1) |
| live_restore_to_verified_ms |  | 2914.5 [2914.5 .. 2914.5] (n=1) |
| restore_message_to_ready_ms |  | 2830.1 [2830.1 .. 2830.1] (n=1) |
| helper_resume_ms |  | 2770.0 [2770.0 .. 2770.0] (n=1) |
| driver_lock_ms | 17.8 [17.8 .. 17.8] (n=1) |  |
| driver_checkpoint_ms | 426.5 [426.5 .. 426.5] (n=1) |  |
| driver_restore_ms | 262.5 [262.5 .. 262.5] (n=1) |  |
| driver_unlock_ms | 17.3 [17.3 .. 17.3] (n=1) |  |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes |  | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes |  | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files |  | 299 [299 .. 299] (n=1) |
| stop_durable_listing_ms |  | 3.8 [3.8 .. 3.8] (n=1) |
| restore_disk_read_bytes |  | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| restore_read_calls |  | 797 [797 .. 797] (n=1) |
| restore_read_call_bytes |  | 94.0 MiB [94.0 MiB .. 94.0 MiB] (n=1) |
| backing_page_in_calls |  | 111411 [111411 .. 111411] (n=1) |
| backing_pages_faulted |  | 18448 [18448 .. 18448] (n=1) |
| backing_blob_reads |  | 373 [373 .. 373] (n=1) |
| backing_read_bytes |  | 72.1 MiB [72.1 MiB .. 72.1 MiB] (n=1) |
| cache_dropped_bytes |  | 165.0 MiB [165.0 MiB .. 165.0 MiB] (n=1) |
| source_peak_rss_bytes | 707.5 MiB [707.5 MiB .. 707.5 MiB] (n=1) | 1017.8 MiB [1017.8 MiB .. 1017.8 MiB] (n=1) |
| restore_peak_rss_bytes |  | 782.6 MiB [782.6 MiB .. 782.6 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) | 2.4 [2.4 .. 2.4] (n=1) |
exit=0

######## w1-16g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --json <out>/w1-16g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --json <out>/w1-16g-cold.json`
gpu-parity [native 16384MiB run=0]: live_interruption_ms=20490.8
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=42687.0 stop_to_durable_ms=48468.8 restore_to_ready_ms=131886.6 restore_to_verified_ms=152500.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 20490.8 [20490.8 .. 20490.8] (n=1) | 42687.0 [42687.0 .. 42687.0] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 48468.8 [48468.8 .. 48468.8] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 131886.6 [131886.6 .. 131886.6] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 152500.6 [152500.6 .. 152500.6] (n=1) |
| live_request_to_ack_ms | 11987.3 [11987.3 .. 11987.3] (n=1) | 42687.7 [42687.7 .. 42687.7] (n=1) |
| live_request_to_durable_ms |  | 55827.0 [55827.0 .. 55827.0] (n=1) |
| live_ops_before_durable |  | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms |  | 33448.7 [33448.7 .. 33448.7] (n=1) |
| restore_to_first_op_ms |  | 131886.2 [131886.2 .. 131886.2] (n=1) |
| live_restore_to_ready_ms |  | 132189.9 [132189.9 .. 132189.9] (n=1) |
| live_restore_to_verified_ms |  | 154123.2 [154123.2 .. 154123.2] (n=1) |
| restore_message_to_ready_ms |  | 131864.6 [131864.6 .. 131864.6] (n=1) |
| helper_resume_ms |  | 131795.0 [131795.0 .. 131795.0] (n=1) |
| driver_lock_ms | 66.0 [66.0 .. 66.0] (n=1) |  |
| driver_checkpoint_ms | 8361.1 [8361.1 .. 8361.1] (n=1) |  |
| driver_restore_ms | 3543.0 [3543.0 .. 3543.0] (n=1) |  |
| driver_unlock_ms | 17.1 [17.1 .. 17.1] (n=1) |  |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_files |  | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms |  | 32.8 [32.8 .. 32.8] (n=1) |
| restore_disk_read_bytes |  | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| restore_read_calls |  | 66151 [66151 .. 66151] (n=1) |
| restore_read_call_bytes |  | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls |  | 176688 [176688 .. 176688] (n=1) |
| backing_pages_faulted |  | 4196355 [4196355 .. 4196355] (n=1) |
| backing_blob_reads |  | 65650 [65650 .. 65650] (n=1) |
| backing_read_bytes |  | 16392.0 MiB [16392.0 MiB .. 16392.0 MiB] (n=1) |
| cache_dropped_bytes |  | 32805.5 MiB [32805.5 MiB .. 32805.5 MiB] (n=1) |
| source_peak_rss_bytes | 17026.7 MiB [17026.7 MiB .. 17026.7 MiB] (n=1) | 38102.3 MiB [38102.3 MiB .. 38102.3 MiB] (n=1) |
| restore_peak_rss_bytes |  | 33457.4 MiB [33457.4 MiB .. 33457.4 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.1 [0.1 .. 0.1] (n=1) | 4.9 [4.9 .. 4.9] (n=1) |
exit=0

######## w2-16g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/w2-16g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/w2-16g-warm.json`
gpu-parity [native 16384MiB run=0]: live_interruption_ms=20490.1
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=41467.7 stop_to_durable_ms=50707.7 restore_to_ready_ms=25463.4 restore_to_verified_ms=45991.9
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 20490.1 [20490.1 .. 20490.1] (n=1) | 41467.7 [41467.7 .. 41467.7] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 50707.7 [50707.7 .. 50707.7] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 25463.4 [25463.4 .. 25463.4] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 45991.9 [45991.9 .. 45991.9] (n=1) |
| live_request_to_ack_ms | 11761.9 [11761.9 .. 11761.9] (n=1) | 41465.6 [41465.6 .. 41465.6] (n=1) |
| live_request_to_durable_ms |  | 52840.6 [52840.6 .. 52840.6] (n=1) |
| live_ops_before_durable |  | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms |  | 35053.6 [35053.6 .. 35053.6] (n=1) |
| restore_to_first_op_ms |  | 25461.8 [25461.8 .. 25461.8] (n=1) |
| live_restore_to_ready_ms |  | 27138.4 [27138.4 .. 27138.4] (n=1) |
| live_restore_to_verified_ms |  | 47808.8 [47808.8 .. 47808.8] (n=1) |
| restore_message_to_ready_ms |  | 25441.8 [25441.8 .. 25441.8] (n=1) |
| helper_resume_ms |  | 25414.0 [25414.0 .. 25414.0] (n=1) |
| driver_lock_ms | 65.2 [65.2 .. 65.2] (n=1) |  |
| driver_checkpoint_ms | 8169.8 [8169.8 .. 8169.8] (n=1) |  |
| driver_restore_ms | 3509.6 [3509.6 .. 3509.6] (n=1) |  |
| driver_unlock_ms | 17.3 [17.3 .. 17.3] (n=1) |  |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_files |  | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms |  | 31.8 [31.8 .. 31.8] (n=1) |
| restore_disk_read_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls |  | 66140 [66140 .. 66140] (n=1) |
| restore_read_call_bytes |  | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls |  | 176692 [176692 .. 176692] (n=1) |
| backing_pages_faulted |  | 4196547 [4196547 .. 4196547] (n=1) |
| backing_blob_reads |  | 65653 [65653 .. 65653] (n=1) |
| backing_read_bytes |  | 16392.8 MiB [16392.8 MiB .. 16392.8 MiB] (n=1) |
| cache_dropped_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 17026.9 MiB [17026.9 MiB .. 17026.9 MiB] (n=1) | 38100.9 MiB [38100.9 MiB .. 38100.9 MiB] (n=1) |
| restore_peak_rss_bytes |  | 33456.6 MiB [33456.6 MiB .. 33456.6 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) | 12.9 [12.9 .. 12.9] (n=1) |
exit=0

######## w3-16g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --json <out>/w3-16g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --json <out>/w3-16g-cold.json`
gpu-parity [native 16384MiB run=0]: live_interruption_ms=20545.2
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=43421.0 stop_to_durable_ms=50742.4 restore_to_ready_ms=128424.5 restore_to_verified_ms=148944.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 20545.2 [20545.2 .. 20545.2] (n=1) | 43421.0 [43421.0 .. 43421.0] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 50742.4 [50742.4 .. 50742.4] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 128424.5 [128424.5 .. 128424.5] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 148944.0 [148944.0 .. 148944.0] (n=1) |
| live_request_to_ack_ms | 11799.4 [11799.4 .. 11799.4] (n=1) | 43419.5 [43419.5 .. 43419.5] (n=1) |
| live_request_to_durable_ms |  | 53161.3 [53161.3 .. 53161.3] (n=1) |
| live_ops_before_durable |  | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms |  | 35041.2 [35041.2 .. 35041.2] (n=1) |
| restore_to_first_op_ms |  | 128427.1 [128427.1 .. 128427.1] (n=1) |
| live_restore_to_ready_ms |  | 132480.9 [132480.9 .. 132480.9] (n=1) |
| live_restore_to_verified_ms |  | 154368.1 [154368.1 .. 154368.1] (n=1) |
| restore_message_to_ready_ms |  | 128402.6 [128402.6 .. 128402.6] (n=1) |
| helper_resume_ms |  | 128337.0 [128337.0 .. 128337.0] (n=1) |
| driver_lock_ms | 67.0 [67.0 .. 67.0] (n=1) |  |
| driver_checkpoint_ms | 8241.8 [8241.8 .. 8241.8] (n=1) |  |
| driver_restore_ms | 3473.1 [3473.1 .. 3473.1] (n=1) |  |
| driver_unlock_ms | 17.5 [17.5 .. 17.5] (n=1) |  |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_files |  | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms |  | 53.2 [53.2 .. 53.2] (n=1) |
| restore_disk_read_bytes |  | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| restore_read_calls |  | 66149 [66149 .. 66149] (n=1) |
| restore_read_call_bytes |  | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls |  | 176688 [176688 .. 176688] (n=1) |
| backing_pages_faulted |  | 4196303 [4196303 .. 4196303] (n=1) |
| backing_blob_reads |  | 65649 [65649 .. 65649] (n=1) |
| backing_read_bytes |  | 16391.8 MiB [16391.8 MiB .. 16391.8 MiB] (n=1) |
| cache_dropped_bytes |  | 32805.5 MiB [32805.5 MiB .. 32805.5 MiB] (n=1) |
| source_peak_rss_bytes | 17027.1 MiB [17027.1 MiB .. 17027.1 MiB] (n=1) | 38102.1 MiB [38102.1 MiB .. 38102.1 MiB] (n=1) |
| restore_peak_rss_bytes |  | 33453.2 MiB [33453.2 MiB .. 33453.2 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.1 [0.1 .. 0.1] (n=1) | 6.2 [6.2 .. 6.2] (n=1) |
exit=0

######## w4-16g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/w4-16g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.09s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/w4-16g-warm.json`
gpu-parity [native 16384MiB run=0]: live_interruption_ms=20503.7
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=40988.5 stop_to_durable_ms=49420.4 restore_to_ready_ms=24983.0 restore_to_verified_ms=45642.9
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 20503.7 [20503.7 .. 20503.7] (n=1) | 40988.5 [40988.5 .. 40988.5] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 49420.4 [49420.4 .. 49420.4] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 24983.0 [24983.0 .. 24983.0] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 45642.9 [45642.9 .. 45642.9] (n=1) |
| live_request_to_ack_ms | 12026.2 [12026.2 .. 12026.2] (n=1) | 40986.4 [40986.4 .. 40986.4] (n=1) |
| live_request_to_durable_ms |  | 56745.7 [56745.7 .. 56745.7] (n=1) |
| live_ops_before_durable |  | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms |  | 33558.2 [33558.2 .. 33558.2] (n=1) |
| restore_to_first_op_ms |  | 24980.1 [24980.1 .. 24980.1] (n=1) |
| live_restore_to_ready_ms |  | 28025.5 [28025.5 .. 28025.5] (n=1) |
| live_restore_to_verified_ms |  | 48513.6 [48513.6 .. 48513.6] (n=1) |
| restore_message_to_ready_ms |  | 24960.9 [24960.9 .. 24960.9] (n=1) |
| helper_resume_ms |  | 24935.0 [24935.0 .. 24935.0] (n=1) |
| driver_lock_ms | 66.1 [66.1 .. 66.1] (n=1) |  |
| driver_checkpoint_ms | 8439.9 [8439.9 .. 8439.9] (n=1) |  |
| driver_restore_ms | 3502.7 [3502.7 .. 3502.7] (n=1) |  |
| driver_unlock_ms | 17.4 [17.4 .. 17.4] (n=1) |  |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_files |  | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms |  | 32.0 [32.0 .. 32.0] (n=1) |
| restore_disk_read_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls |  | 66148 [66148 .. 66148] (n=1) |
| restore_read_call_bytes |  | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls |  | 176692 [176692 .. 176692] (n=1) |
| backing_pages_faulted |  | 4196547 [4196547 .. 4196547] (n=1) |
| backing_blob_reads |  | 65653 [65653 .. 65653] (n=1) |
| backing_read_bytes |  | 16392.8 MiB [16392.8 MiB .. 16392.8 MiB] (n=1) |
| cache_dropped_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 17027.1 MiB [17027.1 MiB .. 17027.1 MiB] (n=1) | 38102.1 MiB [38102.1 MiB .. 38102.1 MiB] (n=1) |
| restore_peak_rss_bytes |  | 33456.8 MiB [33456.8 MiB .. 33456.8 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.9 [0.9 .. 0.9] (n=1) |
exit=0

######## w5-16g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --json <out>/w5-16g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --json <out>/w5-16g-cold.json`
gpu-parity [native 16384MiB run=0]: live_interruption_ms=20498.5
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=41574.8 stop_to_durable_ms=50165.5 restore_to_ready_ms=129945.0 restore_to_verified_ms=150496.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 20498.5 [20498.5 .. 20498.5] (n=1) | 41574.8 [41574.8 .. 41574.8] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 50165.5 [50165.5 .. 50165.5] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 129945.0 [129945.0 .. 129945.0] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 150496.6 [150496.6 .. 150496.6] (n=1) |
| live_request_to_ack_ms | 11674.6 [11674.6 .. 11674.6] (n=1) | 41575.9 [41575.9 .. 41575.9] (n=1) |
| live_request_to_durable_ms |  | 50414.3 [50414.3 .. 50414.3] (n=1) |
| live_ops_before_durable |  | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms |  | 34009.3 [34009.3 .. 34009.3] (n=1) |
| restore_to_first_op_ms |  | 129945.8 [129945.8 .. 129945.8] (n=1) |
| live_restore_to_ready_ms |  | 127701.0 [127701.0 .. 127701.0] (n=1) |
| live_restore_to_verified_ms |  | 149472.8 [149472.8 .. 149472.8] (n=1) |
| restore_message_to_ready_ms |  | 129923.2 [129923.2 .. 129923.2] (n=1) |
| helper_resume_ms |  | 129863.0 [129863.0 .. 129863.0] (n=1) |
| driver_lock_ms | 63.8 [63.8 .. 63.8] (n=1) |  |
| driver_checkpoint_ms | 8148.1 [8148.1 .. 8148.1] (n=1) |  |
| driver_restore_ms | 3445.1 [3445.1 .. 3445.1] (n=1) |  |
| driver_unlock_ms | 17.6 [17.6 .. 17.6] (n=1) |  |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_files |  | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms |  | 32.3 [32.3 .. 32.3] (n=1) |
| restore_disk_read_bytes |  | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| restore_read_calls |  | 66150 [66150 .. 66150] (n=1) |
| restore_read_call_bytes |  | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls |  | 176688 [176688 .. 176688] (n=1) |
| backing_pages_faulted |  | 4196355 [4196355 .. 4196355] (n=1) |
| backing_blob_reads |  | 65650 [65650 .. 65650] (n=1) |
| backing_read_bytes |  | 16392.0 MiB [16392.0 MiB .. 16392.0 MiB] (n=1) |
| cache_dropped_bytes |  | 32805.5 MiB [32805.5 MiB .. 32805.5 MiB] (n=1) |
| source_peak_rss_bytes | 17027.4 MiB [17027.4 MiB .. 17027.4 MiB] (n=1) | 38103.5 MiB [38103.5 MiB .. 38103.5 MiB] (n=1) |
| restore_peak_rss_bytes |  | 33455.4 MiB [33455.4 MiB .. 33455.4 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) | 4.3 [4.3 .. 4.3] (n=1) |
exit=0

######## w6-16g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/w6-16g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/w6-16g-warm.json`
gpu-parity [native 16384MiB run=0]: live_interruption_ms=20489.7
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=41989.8 stop_to_durable_ms=49700.0 restore_to_ready_ms=25205.2 restore_to_verified_ms=47933.9
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 20489.7 [20489.7 .. 20489.7] (n=1) | 41989.8 [41989.8 .. 41989.8] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 49700.0 [49700.0 .. 49700.0] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 25205.2 [25205.2 .. 25205.2] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 47933.9 [47933.9 .. 47933.9] (n=1) |
| live_request_to_ack_ms | 11647.9 [11647.9 .. 11647.9] (n=1) | 41988.4 [41988.4 .. 41988.4] (n=1) |
| live_request_to_durable_ms |  | 53371.9 [53371.9 .. 53371.9] (n=1) |
| live_ops_before_durable |  | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms |  | 34311.7 [34311.7 .. 34311.7] (n=1) |
| restore_to_first_op_ms |  | 25203.6 [25203.6 .. 25203.6] (n=1) |
| live_restore_to_ready_ms |  | 24237.8 [24237.8 .. 24237.8] (n=1) |
| live_restore_to_verified_ms |  | 44738.4 [44738.4 .. 44738.4] (n=1) |
| restore_message_to_ready_ms |  | 25183.0 [25183.0 .. 25183.0] (n=1) |
| helper_resume_ms |  | 25150.0 [25150.0 .. 25150.0] (n=1) |
| driver_lock_ms | 67.6 [67.6 .. 67.6] (n=1) |  |
| driver_checkpoint_ms | 8144.3 [8144.3 .. 8144.3] (n=1) |  |
| driver_restore_ms | 3419.2 [3419.2 .. 3419.2] (n=1) |  |
| driver_unlock_ms | 16.7 [16.7 .. 16.7] (n=1) |  |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_files |  | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms |  | 33.0 [33.0 .. 33.0] (n=1) |
| restore_disk_read_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls |  | 66150 [66150 .. 66150] (n=1) |
| restore_read_call_bytes |  | 16414.4 MiB [16414.4 MiB .. 16414.4 MiB] (n=1) |
| backing_page_in_calls |  | 176692 [176692 .. 176692] (n=1) |
| backing_pages_faulted |  | 4196547 [4196547 .. 4196547] (n=1) |
| backing_blob_reads |  | 65653 [65653 .. 65653] (n=1) |
| backing_read_bytes |  | 16392.8 MiB [16392.8 MiB .. 16392.8 MiB] (n=1) |
| cache_dropped_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 17026.7 MiB [17026.7 MiB .. 17026.7 MiB] (n=1) | 38100.6 MiB [38100.6 MiB .. 38100.6 MiB] (n=1) |
| restore_peak_rss_bytes |  | 33457.6 MiB [33457.6 MiB .. 33457.6 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) | 4.6 [4.6 .. 4.6] (n=1) |
exit=0
```

</details>

<details>
<summary>Raw output of the 40 GiB invocations: the one that failed in the harness (72714864), kept and dropped (3cb5fc3a), and the Warden-only kept one with its residency series (3cb5fc3a) (click to expand)</summary>

```text
######## x1-40g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 40GiB --runs 1 --keep-cache --json <out>/x1-40g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 40GiB --runs 1 --keep-cache --json <out>/x1-40g-warm.json`
gpu-parity [native 40960MiB run=0]: live_interruption_ms=51205.0
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=98563.5 stop_to_durable_ms=101128.4 ERROR: read control header failed: Resource temporarily unavailable (os error 11) (stderr: )
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 51205.0 [51205.0 .. 51205.0] (n=1) | failed (see raw rows) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| live_request_to_ack_ms | 27704.4 [27704.4 .. 27704.4] (n=1) |  |
| source_full_check_ms | 51102.5 [51102.5 .. 51102.5] (n=1) |  |
| driver_lock_ms | 148.7 [148.7 .. 148.7] (n=1) |  |
| driver_checkpoint_ms | 19397.3 [19397.3 .. 19397.3] (n=1) |  |
| driver_restore_ms | 8141.5 [8141.5 .. 8141.5] (n=1) |  |
| driver_unlock_ms | 16.9 [16.9 .. 16.9] (n=1) |  |
| device_bytes | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) |  |
| source_peak_rss_bytes | 41602.9 MiB [41602.9 MiB .. 41602.9 MiB] (n=1) |  |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |  |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) |  |

failed repeats:
- warden 40 GiB run 0: read control header failed: Resource temporarily unavailable (os error 11) (stderr: )
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1

######## d1-40g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 40GiB --runs 1 --keep-cache --json <out>/d1-40g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 40GiB --runs 1 --keep-cache --json <out>/d1-40g-warm.json`
gpu-parity [native 40960MiB run=0]: live_interruption_ms=51294.2
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=97054.2 stop_to_durable_ms=105273.0 restore_to_ready_ms=58180.3 restore_to_verified_ms=112267.9
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 51294.2 [51294.2 .. 51294.2] (n=1) | 97054.2 [97054.2 .. 97054.2] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 105273.0 [105273.0 .. 105273.0] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 58180.3 [58180.3 .. 58180.3] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 112267.9 [112267.9 .. 112267.9] (n=1) |
| live_request_to_ack_ms | 27671.2 [27671.2 .. 27671.2] (n=1) | 97051.4 [97051.4 .. 97051.4] (n=1) |
| live_request_to_durable_ms |  | 103345.3 [103345.3 .. 103345.3] (n=1) |
| live_ops_before_durable |  | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms |  | 87016.2 [87016.2 .. 87016.2] (n=1) |
| restore_to_first_op_ms |  | 58178.4 [58178.4 .. 58178.4] (n=1) |
| source_full_check_ms | 51019.9 [51019.9 .. 51019.9] (n=1) | 51216.9 [51216.9 .. 51216.9] (n=1) |
| restore_full_check_ms |  | 54089.5 [54089.5 .. 54089.5] (n=1) |
| live_restore_to_ready_ms |  | 178532.6 [178532.6 .. 178532.6] (n=1) |
| live_restore_to_verified_ms |  | 230079.7 [230079.7 .. 230079.7] (n=1) |
| restore_message_to_ready_ms |  | 58158.6 [58158.6 .. 58158.6] (n=1) |
| helper_resume_ms |  | 58113.0 [58113.0 .. 58113.0] (n=1) |
| driver_lock_ms | 146.6 [146.6 .. 146.6] (n=1) |  |
| driver_checkpoint_ms | 19263.7 [19263.7 .. 19263.7] (n=1) |  |
| driver_restore_ms | 8244.1 [8244.1 .. 8244.1] (n=1) |  |
| driver_unlock_ms | 16.8 [16.8 .. 16.8] (n=1) |  |
| device_bytes | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) |
| live_snapshot_bytes |  | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_bytes |  | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_files |  | 5466 [5466 .. 5466] (n=1) |
| stop_durable_listing_ms |  | 80.9 [80.9 .. 80.9] (n=1) |
| restore_disk_read_bytes |  | 6.4 MiB [6.4 MiB .. 6.4 MiB] (n=1) |
| restore_read_calls |  | 164551 [164551 .. 164551] (n=1) |
| restore_read_call_bytes |  | 40990.4 MiB [40990.4 MiB .. 40990.4 MiB] (n=1) |
| backing_page_in_calls |  | 274996 [274996 .. 274996] (n=1) |
| backing_pages_faulted |  | 10488003 [10488003 .. 10488003] (n=1) |
| backing_blob_reads |  | 163957 [163957 .. 163957] (n=1) |
| backing_read_bytes |  | 40968.8 MiB [40968.8 MiB .. 40968.8 MiB] (n=1) |
| cache_dropped_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 41603.1 MiB [41603.1 MiB .. 41603.1 MiB] (n=1) | 92641.9 MiB [92641.9 MiB .. 92641.9 MiB] (n=1) |
| restore_peak_rss_bytes |  | 82660.0 MiB [82660.0 MiB .. 82660.0 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.1 [0.1 .. 0.1] (n=1) | 2.2 [2.2 .. 2.2] (n=1) |
exit=0

######## d2-40g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 40GiB --runs 1 --json <out>/d2-40g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.14s
    Finished `release` profile [optimized] target(s) in 0.07s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 40GiB --runs 1 --json <out>/d2-40g-cold.json`
gpu-parity [native 40960MiB run=0]: live_interruption_ms=51460.7
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=99571.1 stop_to_durable_ms=103263.3 ERROR: StartFromManifest failed (-14): GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) (stderr: rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)))
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 51460.7 [51460.7 .. 51460.7] (n=1) | failed (see raw rows) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | failed (see raw rows) |
| live_request_to_ack_ms | 27642.3 [27642.3 .. 27642.3] (n=1) |  |
| source_full_check_ms | 51321.5 [51321.5 .. 51321.5] (n=1) |  |
| driver_lock_ms | 149.9 [149.9 .. 149.9] (n=1) |  |
| driver_checkpoint_ms | 19291.6 [19291.6 .. 19291.6] (n=1) |  |
| driver_restore_ms | 8183.8 [8183.8 .. 8183.8] (n=1) |  |
| driver_unlock_ms | 16.9 [16.9 .. 16.9] (n=1) |  |
| device_bytes | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) |  |
| source_peak_rss_bytes | 41602.8 MiB [41602.8 MiB .. 41602.8 MiB] (n=1) |  |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |  |
| clock_offset_max_ms | 0.1 [0.1 .. 0.1] (n=1) |  |

failed repeats:
- warden 40 GiB run 0: StartFromManifest failed (-14): GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) (stderr: rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)))
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1

######## e1-40g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns warden --vram-sizes 40GiB --runs 1 --keep-cache --json <out>/e1-40g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.13s
    Finished `release` profile [optimized] target(s) in 0.07s
     Running `target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 40GiB --runs 1 --keep-cache --json <out>/e1-40g-warm.json`
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=98344.8 stop_to_durable_ms=103091.8 restore_to_ready_ms=54266.9 restore_to_verified_ms=105483.1
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 98344.8 [98344.8 .. 98344.8] (n=1) |
| **score** stop_to_durable_ms | 103091.8 [103091.8 .. 103091.8] (n=1) |
| **score** restore_to_ready_ms | 54266.9 [54266.9 .. 54266.9] (n=1) |
| **score** restore_to_verified_ms | 105483.1 [105483.1 .. 105483.1] (n=1) |
| live_request_to_ack_ms | 98343.0 [98343.0 .. 98343.0] (n=1) |
| live_request_to_durable_ms | 104717.9 [104717.9 .. 104717.9] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 86232.2 [86232.2 .. 86232.2] (n=1) |
| restore_to_first_op_ms | 54265.0 [54265.0 .. 54265.0] (n=1) |
| source_full_check_ms | 52949.2 [52949.2 .. 52949.2] (n=1) |
| restore_full_check_ms | 51218.2 [51218.2 .. 51218.2] (n=1) |
| live_restore_to_ready_ms | 137484.2 [137484.2 .. 137484.2] (n=1) |
| live_restore_to_verified_ms | 189308.9 [189308.9 .. 189308.9] (n=1) |
| restore_message_to_ready_ms | 54244.0 [54244.0 .. 54244.0] (n=1) |
| helper_resume_ms | 54174.0 [54174.0 .. 54174.0] (n=1) |
| device_bytes | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) |
| live_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_files | 5466 [5466 .. 5466] (n=1) |
| stop_durable_listing_ms | 79.2 [79.2 .. 79.2] (n=1) |
| restore_disk_read_bytes | 7.7 MiB [7.7 MiB .. 7.7 MiB] (n=1) |
| restore_read_calls | 164557 [164557 .. 164557] (n=1) |
| restore_read_call_bytes | 40990.8 MiB [40990.8 MiB .. 40990.8 MiB] (n=1) |
| backing_page_in_calls | 274996 [274996 .. 274996] (n=1) |
| backing_pages_faulted | 10488003 [10488003 .. 10488003] (n=1) |
| backing_blob_reads | 163957 [163957 .. 163957] (n=1) |
| backing_read_bytes | 40968.8 MiB [40968.8 MiB .. 40968.8 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 92634.7 MiB [92634.7 MiB .. 92634.7 MiB] (n=1) |
| restore_peak_rss_bytes | 82662.1 MiB [82662.1 MiB .. 82662.1 MiB] (n=1) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.8 [0.8 .. 0.8] (n=1) |
exit=0

######## x1-40g-warm, column warden: what the failed repeat had recorded, from its row in the --json file
backing_blob_reads=163957
backing_page_in_calls=274996
backing_pages_faulted=10488003
backing_read_bytes=42958860288
cache_dropped_bytes=0
device_bytes=42949672960
helper_resume_ms=54428
live_interruption_ms=98563.488271
live_ops_before_durable=1
live_request_to_ack_ms=98561.308416
live_request_to_durable_ms=105580.996096
live_snapshot_bytes=42979047886
restore_disk_read_bytes=6836224
restore_message_to_ready_ms=54473.498036000005
restore_peak_rss_bytes=86678052864
restore_read_call_bytes=42981681236
restore_read_calls=164554
source_peak_rss_bytes=97142415360
stop_durable_listing_ms=80.982351
stop_request_to_ack_ms=82984.153088
stop_snapshot_bytes=42979056078
stop_snapshot_files=5466
stop_to_durable_ms=101128.407296
######## d2-40g-cold, column warden: what the failed repeat had recorded, from its row in the --json file
cache_dropped_bytes=85939058973
device_bytes=42949672960
live_interruption_ms=99571.127804
live_ops_before_durable=1
live_request_to_ack_ms=99569.413376
live_request_to_durable_ms=105642.740224
live_snapshot_bytes=42979047886
source_peak_rss_bytes=97138683904
stop_durable_listing_ms=76.920431
stop_request_to_ack_ms=85045.548288
stop_snapshot_bytes=42979056078
stop_snapshot_files=5466
stop_to_durable_ms=103263.28192

######## e1 residency: [minute written, files, MiB, MiB in the page cache], groups of at least 100 MiB
R 13:40:28 
R 13:40:48 [13:40 n=60 mib=346 cached_mib=346]
R 13:41:08 [13:40 n=60 mib=346 cached_mib=346]
R 13:41:28 [13:40 n=60 mib=346 cached_mib=346]
R 13:41:48 [13:40 n=60 mib=346 cached_mib=346]
R 13:42:08 [13:40 n=60 mib=346 cached_mib=346]
R 13:42:28 [13:40 n=60 mib=346 cached_mib=346]
R 13:42:48 [13:40 n=60 mib=346 cached_mib=346]
R 13:43:08 [13:40 n=60 mib=346 cached_mib=346] [13:42 n=722 mib=4242 cached_mib=4242] [13:43 n=1161 mib=9288 cached_mib=9288]
R 13:43:29 [13:40 n=60 mib=346 cached_mib=346] [13:42 n=722 mib=4242 cached_mib=4242] [13:43 n=4100 mib=32800 cached_mib=32800]
R 13:43:50 [13:40 n=60 mib=346 cached_mib=346] [13:42 n=722 mib=4242 cached_mib=4242] [13:43 n=4744 mib=36745 cached_mib=36745]
R 13:44:11 [13:40 n=60 mib=346 cached_mib=346] [13:42 n=722 mib=4242 cached_mib=4242] [13:43 n=4744 mib=36745 cached_mib=36745]
R 13:44:32 [13:40 n=60 mib=346 cached_mib=346] [13:42 n=722 mib=4242 cached_mib=4242] [13:43 n=4744 mib=36745 cached_mib=36745]
R 13:44:52 [13:40 n=60 mib=346 cached_mib=346] [13:42 n=722 mib=4242 cached_mib=4242] [13:43 n=4744 mib=36745 cached_mib=36745]
R 13:45:13 [13:40 n=60 mib=346 cached_mib=346] [13:42 n=722 mib=4242 cached_mib=4242] [13:43 n=4744 mib=36745 cached_mib=36745]
R 13:45:34 [13:40 n=60 mib=346 cached_mib=346] [13:42 n=572 mib=4230 cached_mib=4230] [13:43 n=4744 mib=36745 cached_mib=36745] [13:45 n=1439 mib=9978 cached_mib=9978]
R 13:45:56 [13:40 n=60 mib=346 cached_mib=25] [13:42 n=572 mib=4230 cached_mib=2958] [13:43 n=4744 mib=36745 cached_mib=36745] [13:45 n=3859 mib=29338 cached_mib=29338]
R 13:46:17 [13:40 n=60 mib=346 cached_mib=25] [13:42 n=572 mib=4230 cached_mib=0] [13:43 n=4715 mib=36738 cached_mib=29067] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:46:39 [13:40 n=60 mib=346 cached_mib=30] [13:42 n=572 mib=4230 cached_mib=0] [13:43 n=4715 mib=36738 cached_mib=29067] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:47:01 [13:40 n=60 mib=346 cached_mib=30] [13:42 n=572 mib=4230 cached_mib=0] [13:43 n=4715 mib=36738 cached_mib=29067] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:47:23 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=0] [13:43 n=4715 mib=36738 cached_mib=29067] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:47:44 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=0] [13:43 n=4715 mib=36738 cached_mib=29067] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:48:06 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=0] [13:43 n=4715 mib=36738 cached_mib=29067] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:48:28 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=754] [13:43 n=4715 mib=36738 cached_mib=29067] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:48:49 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=3418] [13:43 n=4715 mib=36738 cached_mib=29067] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:49:11 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=4226] [13:43 n=4715 mib=36738 cached_mib=31075] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:49:33 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=4226] [13:43 n=4715 mib=36738 cached_mib=33852] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:49:55 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=4226] [13:43 n=4715 mib=36738 cached_mib=36691] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:50:16 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=4226] [13:43 n=4715 mib=36738 cached_mib=36739] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:50:38 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=4227] [13:43 n=4715 mib=36738 cached_mib=36739] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:51:00 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=4227] [13:43 n=4715 mib=36738 cached_mib=36739] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:51:22 [13:40 n=60 mib=346 cached_mib=31] [13:42 n=572 mib=4230 cached_mib=4227] [13:43 n=4715 mib=36738 cached_mib=36739] [13:45 n=4636 mib=35554 cached_mib=35554] [13:46 n=830 mib=5433 cached_mib=5433]
R 13:51:42 [13:40 n=30 mib=200 cached_mib=24] [13:42 n=258 mib=1924 cached_mib=1922] [13:43 n=1996 mib=15880 cached_mib=15872] [13:45 n=2028 mib=15600 cached_mib=15600] [13:46 n=314 mib=2338 cached_mib=2338]

######## d1 sampler, every sixth 5 s sample and the ones cited. T: /proc/meminfo in MiB. V: /proc/vmstat. W: one line per process named rvisor-warden (the warden and its stubs) with its age in seconds, RSS and /proc/<pid>/io
T 13:13:15 MemFree:192155 Cached:26848 Dirty:27 Writeback:0 Shmem:314 
T 13:13:45 MemFree:189623 Cached:27643 Dirty:714 Writeback:0 Shmem:322 
T 13:14:15 MemFree:190131 Cached:27635 Dirty:23 Writeback:0 Shmem:322 
T 13:14:46 MemFree:190636 Cached:27628 Dirty:13 Writeback:0 Shmem:322 
T 13:15:16 MemFree:162976 Cached:27617 Dirty:17 Writeback:0 Shmem:322 
T 13:15:46 MemFree:189620 Cached:27618 Dirty:19 Writeback:0 Shmem:322 
T 13:16:17 MemFree:190604 Cached:27705 Dirty:20 Writeback:0 Shmem:412 
  W pid=1759863 age=6 rss_mib=91 rchar: 16628534 syscr: 360 read_bytes: 0 
  W pid=1759889 age=6 rss_mib=149 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1759893 age=6 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:16:48 MemFree:191795 Cached:27700 Dirty:17 Writeback:0 Shmem:412 
  W pid=1759863 age=38 rss_mib=91 rchar: 16628534 syscr: 360 read_bytes: 0 
  W pid=1759889 age=38 rss_mib=149 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1759893 age=38 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:17:20 MemFree:190312 Cached:27721 Dirty:22 Writeback:0 Shmem:436 
  W pid=1759863 age=69 rss_mib=109 rchar: 39165490 syscr: 707 read_bytes: 0 
  W pid=1759889 age=69 rss_mib=174 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1759893 age=69 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:17:51 MemFree:184311 Cached:33353 Dirty:20 Writeback:0 Shmem:6060 
  W pid=1759863 age=101 rss_mib=123 rchar: 40557049 syscr: 767 read_bytes: 0 
  W pid=1759889 age=101 rss_mib=5977 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1759893 age=101 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1787914 age=6 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:18:23 MemFree:152593 Cached:66845 Dirty:22 Writeback:0 Shmem:39556 
  W pid=1759863 age=132 rss_mib=160 rchar: 40557049 syscr: 767 read_bytes: 0 
  W pid=1759889 age=132 rss_mib=39463 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1759893 age=133 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1787914 age=37 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:18:55 MemFree:118954 Cached:96871 Dirty:17503 Writeback:0 Shmem:41341 
  W pid=1759863 age=164 rss_mib=32098 rchar: 40711401 syscr: 770 read_bytes: 0 
  W pid=1759889 age=164 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1759893 age=164 rss_mib=0 
  W pid=1787914 age=69 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:19:27 MemFree:145906 Cached:68720 Dirty:2074 Writeback:15 Shmem:439 
  W pid=1759863 age=196 rss_mib=3722 rchar: 40816610 syscr: 805 read_bytes: 0 
  W pid=1759889 age=196 rss_mib=171 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1787914 age=101 rss_mib=0 
  W pid=1810471 age=19 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:19:58 MemFree:145082 Cached:68722 Dirty:16 Writeback:0 Shmem:439 
  W pid=1759863 age=228 rss_mib=3722 rchar: 40816610 syscr: 805 read_bytes: 0 
  W pid=1759889 age=228 rss_mib=171 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1787914 age=133 rss_mib=0 
  W pid=1810471 age=51 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:20:30 MemFree:130428 Cached:83778 Dirty:19 Writeback:0 Shmem:15503 
  W pid=1759863 age=260 rss_mib=3730 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=1759889 age=260 rss_mib=15409 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1810471 age=83 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1828914 age=16 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:21:02 MemFree:104159 Cached:110055 Dirty:21 Writeback:0 Shmem:41771 
  W pid=1759863 age=291 rss_mib=5090 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=1759889 age=292 rss_mib=41419 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1810471 age=115 rss_mib=0 
  W pid=1828914 age=48 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:21:34 MemFree:83420 Cached:129946 Dirty:18120 Writeback:16 Shmem:41342 
  W pid=1759863 age=323 rss_mib=40798 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=1759889 age=323 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1810471 age=146 rss_mib=0 
  W pid=1828914 age=80 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:22:05 MemFree:127116 Cached:92706 Dirty:25 Writeback:0 Shmem:3596 
  W pid=1857838 age=6 rss_mib=3045 rchar: 3071836520 syscr: 12115 read_bytes: 6213632 
  W pid=1857845 age=6 rss_mib=3455 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1857848 age=6 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1857862 age=6 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:22:37 MemFree:102629 Cached:116765 Dirty:21 Writeback:0 Shmem:27652 
  W pid=1857838 age=38 rss_mib=27127 rchar: 28292648460 syscr: 108418 read_bytes: 6533120 
  W pid=1857845 age=38 rss_mib=27503 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1857848 age=38 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1857862 age=38 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:23:09 MemFree:88871 Cached:130921 Dirty:23 Writeback:0 Shmem:41806 
  W pid=1857838 age=70 rss_mib=41182 rchar: 42980747348 syscr: 164543 read_bytes: 6758400 
  W pid=1857845 age=70 rss_mib=133 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1857848 age=70 rss_mib=0 
  W pid=1857862 age=70 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:23:41 MemFree:87728 Cached:130911 Dirty:21 Writeback:0 Shmem:41806 
  W pid=1857838 age=101 rss_mib=41182 rchar: 42980747348 syscr: 164543 read_bytes: 6758400 
  W pid=1857845 age=101 rss_mib=133 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1857848 age=102 rss_mib=0 
  W pid=1857862 age=102 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:24:12 MemFree:126086 Cached:91837 Dirty:22 Writeback:0 Shmem:1749 
  W pid=1893350 age=10 rss_mib=1130 rchar: 1063063224 syscr: 4447 read_bytes: 1037836288 
  W pid=1893358 age=10 rss_mib=1499 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893365 age=10 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893390 age=10 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:24:44 MemFree:118618 Cached:100033 Dirty:13 Writeback:0 Shmem:5846 
  W pid=1893350 age=42 rss_mib=5234 rchar: 5360423832 syscr: 20856 read_bytes: 5335162880 
  W pid=1893358 age=42 rss_mib=5597 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893365 age=42 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893390 age=42 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:25:16 MemFree:110555 Cached:108167 Dirty:13 Writeback:0 Shmem:9914 
  W pid=1893350 age=74 rss_mib=9307 rchar: 9626589304 syscr: 37146 read_bytes: 9601556480 
  W pid=1893358 age=74 rss_mib=9666 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893365 age=74 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893390 age=74 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:25:48 MemFree:102456 Cached:116597 Dirty:10 Writeback:0 Shmem:14129 
  W pid=1893350 age=105 rss_mib=13526 rchar: 14046113268 syscr: 54023 read_bytes: 14020780032 
  W pid=1893358 age=105 rss_mib=13881 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893365 age=105 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893390 age=106 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:26:20 MemFree:94272 Cached:125027 Dirty:14 Writeback:0 Shmem:18347 
  W pid=1893350 age=137 rss_mib=17750 rchar: 18467992276 syscr: 70907 read_bytes: 18442887168 
  W pid=1893358 age=137 rss_mib=18098 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893365 age=137 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893390 age=137 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:26:51 MemFree:74388 Cached:144442 Dirty:13 Writeback:0 Shmem:36284 
  W pid=1893350 age=169 rss_mib=35788 rchar: 37346703400 syscr: 142993 read_bytes: 19978436608 
  W pid=1893358 age=169 rss_mib=36138 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893365 age=169 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893390 age=169 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:27:23 MemFree:68044 Cached:149965 Dirty:12 Writeback:0 Shmem:41806 
  W pid=1893350 age=201 rss_mib=41182 rchar: 42980796564 syscr: 164545 read_bytes: 19979436032 
  W pid=1893358 age=201 rss_mib=134 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893365 age=201 rss_mib=0 
  W pid=1893390 age=201 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:27:28 MemFree:67909 Cached:149962 Dirty:14 Writeback:0 Shmem:41806 
  W pid=1893350 age=206 rss_mib=41182 rchar: 42980796564 syscr: 164545 read_bytes: 19979436032 
  W pid=1893358 age=206 rss_mib=134 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=1893365 age=206 rss_mib=0 
  W pid=1893390 age=206 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:27:55 MemFree:79505 Cached:139044 Dirty:13 Writeback:0 Shmem:30885 
  W pid=1893350 age=233 rss_mib=30341 rchar: 42980796564 syscr: 164545 read_bytes: 19979436032 
  W pid=1893358 age=233 rss_mib=0 
  W pid=1893390 age=233 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:28:00 MemFree:101170 Cached:117211 Dirty:16 Writeback:0 Shmem:9054 
  W pid=1893350 age=238 rss_mib=8725 rchar: 42980796564 syscr: 164545 read_bytes: 19979436032 
  W pid=1893358 age=238 rss_mib=0 
  W pid=1893390 age=238 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:28:05 MemFree:141951 Cached:76955 Dirty:24 Writeback:0 Shmem:314 

######## e1 sampler, every sixth 5 s sample and the ones cited
T 13:41:11 MemFree:191524 Cached:27352 Dirty:14 Writeback:0 Shmem:412 
  W pid=2168323 age=41 rss_mib=91 rchar: 16628534 syscr: 360 read_bytes: 0 
  W pid=2168330 age=41 rss_mib=149 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2168334 age=41 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:41:42 MemFree:190427 Cached:27411 Dirty:9 Writeback:0 Shmem:437 
  W pid=2168323 age=72 rss_mib=109 rchar: 39165490 syscr: 707 read_bytes: 0 
  W pid=2168330 age=72 rss_mib=174 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2168334 age=72 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:42:14 MemFree:186852 Cached:31111 Dirty:9 Writeback:0 Shmem:4134 
  W pid=2168323 age=104 rss_mib=122 rchar: 40557049 syscr: 767 read_bytes: 0 
  W pid=2168330 age=104 rss_mib=4032 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2168334 age=104 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2196394 age=4 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:42:46 MemFree:154001 Cached:63895 Dirty:10 Writeback:0 Shmem:36916 
  W pid=2168323 age=135 rss_mib=152 rchar: 40557049 syscr: 767 read_bytes: 0 
  W pid=2168330 age=136 rss_mib=36831 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2168334 age=136 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2196394 age=36 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:43:17 MemFree:120391 Cached:92932 Dirty:17334 Writeback:16 Shmem:41341 
  W pid=2168323 age=167 rss_mib=27673 rchar: 40711401 syscr: 770 read_bytes: 0 
  W pid=2168330 age=167 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2168334 age=167 rss_mib=0 
  W pid=2196394 age=68 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:43:49 MemFree:146219 Cached:68409 Dirty:5045 Writeback:24 Shmem:439 
  W pid=2168323 age=199 rss_mib=3722 rchar: 40816610 syscr: 805 read_bytes: 0 
  W pid=2168330 age=199 rss_mib=171 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2196394 age=99 rss_mib=0 
  W pid=2219893 age=16 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:44:21 MemFree:146809 Cached:68420 Dirty:18 Writeback:0 Shmem:439 
  W pid=2168323 age=231 rss_mib=3722 rchar: 40816610 syscr: 805 read_bytes: 0 
  W pid=2168330 age=231 rss_mib=171 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2196394 age=131 rss_mib=0 
  W pid=2219893 age=48 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:44:53 MemFree:133773 Cached:81910 Dirty:18 Writeback:0 Shmem:13925 
  W pid=2168323 age=263 rss_mib=3730 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=2168330 age=263 rss_mib=13835 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2219893 age=80 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2238932 age=13 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:45:25 MemFree:104527 Cached:109357 Dirty:26 Writeback:0 Shmem:41371 
  W pid=2168323 age=295 rss_mib=5243 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=2168330 age=295 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2219893 age=112 rss_mib=0 
  W pid=2238932 age=45 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:45:41 MemFree:84935 Cached:128018 Dirty:14606 Writeback:8 Shmem:41342 
  W pid=2168323 age=311 rss_mib=24626 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=2168330 age=311 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2219893 age=128 rss_mib=0 
  W pid=2238932 age=61 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:45:57 MemFree:98923 Cached:116400 Dirty:12026 Writeback:8 Shmem:41342 
  W pid=2168323 age=326 rss_mib=38730 rchar: 40864479 syscr: 841 read_bytes: 4096 
  W pid=2168330 age=327 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2219893 age=144 rss_mib=0 
  W pid=2238932 age=77 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:46:29 MemFree:141305 Cached:78640 Dirty:16 Writeback:0 Shmem:3965 
  W pid=2268133 age=6 rss_mib=3425 rchar: 3466236420 syscr: 13626 read_bytes: 7880704 
  W pid=2268140 age=6 rss_mib=3823 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2268142 age=6 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2268162 age=6 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:47:00 MemFree:115712 Cached:104473 Dirty:16 Writeback:0 Shmem:29782 
  W pid=2268133 age=37 rss_mib=29279 rchar: 30543564924 syscr: 117017 read_bytes: 7880704 
  W pid=2268140 age=38 rss_mib=29655 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2268142 age=38 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2268162 age=38 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:47:32 MemFree:103835 Cached:116512 Dirty:13 Writeback:0 Shmem:41806 
  W pid=2268133 age=69 rss_mib=41182 rchar: 42981140564 syscr: 164549 read_bytes: 8105984 
  W pid=2268140 age=69 rss_mib=134 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2268142 age=69 rss_mib=0 
  W pid=2268162 age=69 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:48:04 MemFree:103125 Cached:116530 Dirty:18 Writeback:0 Shmem:41806 
  W pid=2268133 age=101 rss_mib=41182 rchar: 42981140564 syscr: 164549 read_bytes: 8105984 
  W pid=2268140 age=101 rss_mib=134 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2268142 age=101 rss_mib=0 
  W pid=2268162 age=101 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:48:36 MemFree:140311 Cached:79210 Dirty:21 Writeback:0 Shmem:2621 
  W pid=2301965 age=17 rss_mib=2004 rchar: 1977692144 syscr: 7940 read_bytes: 1952305152 
  W pid=2301972 age=17 rss_mib=2371 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301977 age=17 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301998 age=17 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:49:08 MemFree:131811 Cached:87295 Dirty:24 Writeback:0 Shmem:6657 
  W pid=2301965 age=49 rss_mib=6044 rchar: 6209778896 syscr: 24100 read_bytes: 6184357888 
  W pid=2301972 age=49 rss_mib=6408 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301977 age=49 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301998 age=49 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:49:40 MemFree:123673 Cached:95543 Dirty:12 Writeback:0 Shmem:10775 
  W pid=2301965 age=80 rss_mib=10168 rchar: 10528897456 syscr: 40592 read_bytes: 10503180288 
  W pid=2301972 age=80 rss_mib=10527 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301977 age=81 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301998 age=81 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:50:11 MemFree:109270 Cached:111427 Dirty:22 Writeback:0 Shmem:24745 
  W pid=2301965 age=112 rss_mib=24219 rchar: 25247087140 syscr: 96791 read_bytes: 12476600320 
  W pid=2301972 age=112 rss_mib=24596 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301977 age=112 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301998 age=112 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:50:43 MemFree:91456 Cached:128503 Dirty:15 Writeback:0 Shmem:41806 
  W pid=2301965 age=144 rss_mib=41182 rchar: 42980800660 syscr: 164546 read_bytes: 12477313024 
  W pid=2301972 age=144 rss_mib=134 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301977 age=144 rss_mib=0 
  W pid=2301998 age=144 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:51:15 MemFree:91871 Cached:128522 Dirty:22 Writeback:0 Shmem:41806 
  W pid=2301965 age=176 rss_mib=41182 rchar: 42980800660 syscr: 164546 read_bytes: 12477313024 
  W pid=2301972 age=176 rss_mib=134 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2301977 age=176 rss_mib=0 
  W pid=2301998 age=176 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:51:36 MemFree:126585 Cached:94426 Dirty:17 Writeback:0 Shmem:7699 
  W pid=2301965 age=197 rss_mib=7375 rchar: 42980800660 syscr: 164546 read_bytes: 12477313024 
  W pid=2301972 age=197 rss_mib=0 
  W pid=2301998 age=197 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 13:51:42 MemFree:179294 Cached:42322 Dirty:21 Writeback:0 Shmem:314 
```

</details>

<details>
<summary>Raw output of the invocations with the full-check and Pss rows (commit 075b4730; its native column still printed a `source_pss_bytes` read after the checkpoint was released, removed in 498c1aa5) (click to expand)</summary>

```text
######## f0-64m
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 64MiB --runs 1 --json <out>/f0-64m.json`
    Finished `release` profile [optimized] target(s) in 0.13s
   Compiling rvisor-bench v0.1.0 (<checkout>/crates/rvisor-bench)
    Finished `release` profile [optimized] target(s) in 8.38s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 64MiB --runs 1 --json <out>/f0-64m.json`
gpu-parity [native 64MiB run=0]: live_interruption_ms=668.3
gpu-parity [warden 64MiB run=0]: live_interruption_ms=1921.6 stop_to_durable_ms=1692.0 restore_to_ready_ms=3155.9 restore_to_verified_ms=3305.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 668.3 [668.3 .. 668.3] (n=1) | 1921.6 [1921.6 .. 1921.6] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 1692.0 [1692.0 .. 1692.0] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 3155.9 [3155.9 .. 3155.9] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 3305.0 [3305.0 .. 3305.0] (n=1) |
| live_request_to_ack_ms | 676.8 [676.8 .. 676.8] (n=1) | 1963.8 [1963.8 .. 1963.8] (n=1) |
| live_request_to_durable_ms |  | 3032.6 [3032.6 .. 3032.6] (n=1) |
| live_ops_before_durable |  | 89 [89 .. 89] (n=1) |
| stop_request_to_ack_ms |  | 1254.0 [1254.0 .. 1254.0] (n=1) |
| restore_to_first_op_ms |  | 3160.4 [3160.4 .. 3160.4] (n=1) |
| source_full_check_ms | 121.4 [121.4 .. 121.4] (n=1) | 155.1 [155.1 .. 155.1] (n=1) |
| restore_full_check_ms |  | 144.5 [144.5 .. 144.5] (n=1) |
| live_restore_to_ready_ms |  | 2916.5 [2916.5 .. 2916.5] (n=1) |
| live_restore_to_verified_ms |  | 3068.9 [3068.9 .. 3068.9] (n=1) |
| restore_message_to_ready_ms |  | 3133.7 [3133.7 .. 3133.7] (n=1) |
| helper_resume_ms |  | 3072.0 [3072.0 .. 3072.0] (n=1) |
| driver_lock_ms | 17.9 [17.9 .. 17.9] (n=1) |  |
| driver_checkpoint_ms | 394.0 [394.0 .. 394.0] (n=1) |  |
| driver_restore_ms | 246.7 [246.7 .. 246.7] (n=1) |  |
| driver_unlock_ms | 18.2 [18.2 .. 18.2] (n=1) |  |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes |  | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes |  | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files |  | 292 [292 .. 292] (n=1) |
| stop_durable_listing_ms |  | 3.6 [3.6 .. 3.6] (n=1) |
| restore_disk_read_bytes |  | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| restore_read_calls |  | 806 [806 .. 806] (n=1) |
| restore_read_call_bytes |  | 94.1 MiB [94.1 MiB .. 94.1 MiB] (n=1) |
| backing_page_in_calls |  | 111412 [111412 .. 111412] (n=1) |
| backing_pages_faulted |  | 18448 [18448 .. 18448] (n=1) |
| backing_blob_reads |  | 373 [373 .. 373] (n=1) |
| backing_read_bytes |  | 72.1 MiB [72.1 MiB .. 72.1 MiB] (n=1) |
| cache_dropped_bytes |  | 165.0 MiB [165.0 MiB .. 165.0 MiB] (n=1) |
| source_peak_rss_bytes | 707.9 MiB [707.9 MiB .. 707.9 MiB] (n=1) | 1017.3 MiB [1017.3 MiB .. 1017.3 MiB] (n=1) |
| restore_peak_rss_bytes |  | 782.4 MiB [782.4 MiB .. 782.4 MiB] (n=1) |
| source_pss_bytes | 116.7 MiB [116.7 MiB .. 116.7 MiB] (n=1) | 256.1 MiB [256.1 MiB .. 256.1 MiB] (n=1) |
| restore_pss_bytes |  | 203.8 MiB [203.8 MiB .. 203.8 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 0.1 [0.1 .. 0.1] (n=1) | 2.3 [2.3 .. 2.3] (n=1) |
exit=0

######## f1-4g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 4GiB --runs 1 --keep-cache --json <out>/f1-4g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 4GiB --runs 1 --keep-cache --json <out>/f1-4g-warm.json`
gpu-parity [native 4096MiB run=0]: live_interruption_ms=5165.4
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11316.3 stop_to_durable_ms=13424.0 restore_to_ready_ms=8250.8 restore_to_verified_ms=13442.1
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 5165.4 [5165.4 .. 5165.4] (n=1) | 11316.3 [11316.3 .. 11316.3] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 13424.0 [13424.0 .. 13424.0] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 8250.8 [8250.8 .. 8250.8] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 13442.1 [13442.1 .. 13442.1] (n=1) |
| live_request_to_ack_ms | 3280.5 [3280.5 .. 3280.5] (n=1) | 11340.6 [11340.6 .. 11340.6] (n=1) |
| live_request_to_durable_ms |  | 16394.9 [16394.9 .. 16394.9] (n=1) |
| live_ops_before_durable |  | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms |  | 9172.6 [9172.6 .. 9172.6] (n=1) |
| restore_to_first_op_ms |  | 8248.2 [8248.2 .. 8248.2] (n=1) |
| source_full_check_ms | 5138.1 [5138.1 .. 5138.1] (n=1) | 5189.0 [5189.0 .. 5189.0] (n=1) |
| restore_full_check_ms |  | 5193.9 [5193.9 .. 5193.9] (n=1) |
| live_restore_to_ready_ms |  | 7451.8 [7451.8 .. 7451.8] (n=1) |
| live_restore_to_verified_ms |  | 12640.6 [12640.6 .. 12640.6] (n=1) |
| restore_message_to_ready_ms |  | 8228.4 [8228.4 .. 8228.4] (n=1) |
| helper_resume_ms |  | 8200.0 [8200.0 .. 8200.0] (n=1) |
| driver_lock_ms | 26.0 [26.0 .. 26.0] (n=1) |  |
| driver_checkpoint_ms | 2249.7 [2249.7 .. 2249.7] (n=1) |  |
| driver_restore_ms | 987.6 [987.6 .. 987.6] (n=1) |  |
| driver_unlock_ms | 17.1 [17.1 .. 17.1] (n=1) |  |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes |  | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes |  | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files |  | 794 [794 .. 794] (n=1) |
| stop_durable_listing_ms |  | 10.8 [10.8 .. 10.8] (n=1) |
| restore_disk_read_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls |  | 16949 [16949 .. 16949] (n=1) |
| restore_read_call_bytes |  | 4126.2 MiB [4126.2 MiB .. 4126.2 MiB] (n=1) |
| backing_page_in_calls |  | 127540 [127540 .. 127540] (n=1) |
| backing_pages_faulted |  | 1050819 [1050819 .. 1050819] (n=1) |
| backing_blob_reads |  | 16501 [16501 .. 16501] (n=1) |
| backing_read_bytes |  | 4104.8 MiB [4104.8 MiB .. 4104.8 MiB] (n=1) |
| cache_dropped_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 4740.0 MiB [4740.0 MiB .. 4740.0 MiB] (n=1) | 10107.9 MiB [10107.9 MiB .. 10107.9 MiB] (n=1) |
| restore_peak_rss_bytes |  | 8867.6 MiB [8867.6 MiB .. 8867.6 MiB] (n=1) |
| source_pss_bytes | 116.7 MiB [116.7 MiB .. 116.7 MiB] (n=1) | 4785.5 MiB [4785.5 MiB .. 4785.5 MiB] (n=1) |
| restore_pss_bytes |  | 4258.1 MiB [4258.1 MiB .. 4258.1 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.7 [0.7 .. 0.7] (n=1) |
exit=0

######## f2-16g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/f2-16g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.05s
     Running `target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 16GiB --runs 1 --keep-cache --json <out>/f2-16g-warm.json`
gpu-parity [native 16384MiB run=0]: live_interruption_ms=20503.4
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=41050.6 stop_to_durable_ms=50406.1 restore_to_ready_ms=25515.3 restore_to_verified_ms=46005.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | native | warden |
|---|---|---|
| **score** live_interruption_ms | 20503.4 [20503.4 .. 20503.4] (n=1) | 41050.6 [41050.6 .. 41050.6] (n=1) |
| **score** stop_to_durable_ms | unavailable: no process snapshot natively | 50406.1 [50406.1 .. 50406.1] (n=1) |
| **score** restore_to_ready_ms | unavailable: no process snapshot natively | 25515.3 [25515.3 .. 25515.3] (n=1) |
| **score** restore_to_verified_ms | unavailable: no process snapshot natively | 46005.0 [46005.0 .. 46005.0] (n=1) |
| live_request_to_ack_ms | 11449.7 [11449.7 .. 11449.7] (n=1) | 41048.7 [41048.7 .. 41048.7] (n=1) |
| live_request_to_durable_ms |  | 53076.7 [53076.7 .. 53076.7] (n=1) |
| live_ops_before_durable |  | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms |  | 35027.1 [35027.1 .. 35027.1] (n=1) |
| restore_to_first_op_ms |  | 25514.0 [25514.0 .. 25514.0] (n=1) |
| source_full_check_ms | 20525.3 [20525.3 .. 20525.3] (n=1) | 20767.2 [20767.2 .. 20767.2] (n=1) |
| restore_full_check_ms |  | 20491.1 [20491.1 .. 20491.1] (n=1) |
| live_restore_to_ready_ms |  | 27053.9 [27053.9 .. 27053.9] (n=1) |
| live_restore_to_verified_ms |  | 48441.9 [48441.9 .. 48441.9] (n=1) |
| restore_message_to_ready_ms |  | 25493.4 [25493.4 .. 25493.4] (n=1) |
| helper_resume_ms |  | 25466.0 [25466.0 .. 25466.0] (n=1) |
| driver_lock_ms | 66.5 [66.5 .. 66.5] (n=1) |  |
| driver_checkpoint_ms | 8046.0 [8046.0 .. 8046.0] (n=1) |  |
| driver_restore_ms | 3319.6 [3319.6 .. 3319.6] (n=1) |  |
| driver_unlock_ms | 17.5 [17.5 .. 17.5] (n=1) |  |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes |  | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_files |  | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms |  | 39.1 [39.1 .. 39.1] (n=1) |
| restore_disk_read_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls |  | 66148 [66148 .. 66148] (n=1) |
| restore_read_call_bytes |  | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls |  | 176690 [176690 .. 176690] (n=1) |
| backing_pages_faulted |  | 4196483 [4196483 .. 4196483] (n=1) |
| backing_blob_reads |  | 65652 [65652 .. 65652] (n=1) |
| backing_read_bytes |  | 16392.5 MiB [16392.5 MiB .. 16392.5 MiB] (n=1) |
| cache_dropped_bytes |  | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 17027.9 MiB [17027.9 MiB .. 17027.9 MiB] (n=1) | 38100.5 MiB [38100.5 MiB .. 38100.5 MiB] (n=1) |
| restore_peak_rss_bytes |  | 33455.7 MiB [33455.7 MiB .. 33455.7 MiB] (n=1) |
| source_pss_bytes | 116.7 MiB [116.7 MiB .. 116.7 MiB] (n=1) | 18786.0 MiB [18786.0 MiB .. 18786.0 MiB] (n=1) |
| restore_pss_bytes |  | 16557.1 MiB [16557.1 MiB .. 16557.1 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.0 [0.0 .. 0.0] (n=1) | 0.9 [0.9 .. 0.9] (n=1) |
exit=0
```

</details>

<details>
<summary>Raw output of the last two 40 GiB invocations, Warden only, with the residency series of the kept one (commit c7a5646a, click to expand)</summary>

```text
######## g0-64m
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s
     Running `target/debug/xtask bench gpu-parity --columns warden --vram-sizes 64MiB --runs 1 --json <out>/g0-64m.json`
   Compiling rvisor-warden v0.1.0 (<checkout>/crates/rvisor-warden)
    Finished `release` profile [optimized] target(s) in 12.89s
   Compiling rvisor-bench v0.1.0 (<checkout>/crates/rvisor-bench)
    Finished `release` profile [optimized] target(s) in 7.61s
     Running `target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 64MiB --runs 1 --json <out>/g0-64m.json`
gpu-parity [warden 64MiB run=0]: live_interruption_ms=1919.4 stop_to_durable_ms=2445.5 restore_to_ready_ms=2885.2 restore_to_verified_ms=3046.1
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 1919.4 [1919.4 .. 1919.4] (n=1) |
| **score** stop_to_durable_ms | 2445.5 [2445.5 .. 2445.5] (n=1) |
| **score** restore_to_ready_ms | 2885.2 [2885.2 .. 2885.2] (n=1) |
| **score** restore_to_verified_ms | 3046.1 [3046.1 .. 3046.1] (n=1) |
| live_request_to_ack_ms | 1951.3 [1951.3 .. 1951.3] (n=1) |
| live_request_to_durable_ms | 4887.4 [4887.4 .. 4887.4] (n=1) |
| live_ops_before_durable | 268 [268 .. 268] (n=1) |
| stop_request_to_ack_ms | 1335.2 [1335.2 .. 1335.2] (n=1) |
| restore_to_first_op_ms | 2889.0 [2889.0 .. 2889.0] (n=1) |
| source_full_check_ms | 139.2 [139.2 .. 139.2] (n=1) |
| restore_full_check_ms | 157.2 [157.2 .. 157.2] (n=1) |
| live_restore_to_ready_ms | 3117.2 [3117.2 .. 3117.2] (n=1) |
| live_restore_to_verified_ms | 3267.9 [3267.9 .. 3267.9] (n=1) |
| restore_message_to_ready_ms | 2855.6 [2855.6 .. 2855.6] (n=1) |
| helper_resume_ms | 2786.0 [2786.0 .. 2786.0] (n=1) |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files | 291 [291 .. 291] (n=1) |
| stop_durable_listing_ms | 5.2 [5.2 .. 5.2] (n=1) |
| restore_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| restore_read_calls | 805 [805 .. 805] (n=1) |
| restore_read_call_bytes | 94.1 MiB [94.1 MiB .. 94.1 MiB] (n=1) |
| backing_page_in_calls | 111412 [111412 .. 111412] (n=1) |
| backing_pages_faulted | 18452 [18452 .. 18452] (n=1) |
| backing_blob_reads | 373 [373 .. 373] (n=1) |
| backing_read_bytes | 72.1 MiB [72.1 MiB .. 72.1 MiB] (n=1) |
| cache_dropped_bytes | 165.1 MiB [165.1 MiB .. 165.1 MiB] (n=1) |
| source_peak_rss_bytes | 1015.1 MiB [1015.1 MiB .. 1015.1 MiB] (n=1) |
| restore_peak_rss_bytes | 782.2 MiB [782.2 MiB .. 782.2 MiB] (n=1) |
| source_pss_bytes | 252.9 MiB [252.9 MiB .. 252.9 MiB] (n=1) |
| restore_pss_bytes | 203.9 MiB [203.9 MiB .. 203.9 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 4.5 [4.5 .. 4.5] (n=1) |
exit=0

######## g1-40g-cold
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.05s
     Running `target/debug/xtask bench gpu-parity --columns warden --vram-sizes 40GiB --runs 1 --json <out>/g1-40g-cold.json`
    Finished `release` profile [optimized] target(s) in 0.07s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 40GiB --runs 1 --json <out>/g1-40g-cold.json`
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=95057.2 stop_to_durable_ms=102643.6 ERROR: StartFromManifest failed (-14): GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) (stderr: rvisor-warden: GPU checkpoint resume failed after 180005 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=202318 pages_faulted=5903932 blob_reads=92303 bytes_read=24182505472 zero_faults=110014 warm_cache_hits=0 | rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)))
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | failed (see raw rows) |
| **score** stop_to_durable_ms | failed (see raw rows) |
| **score** restore_to_ready_ms | failed (see raw rows) |
| **score** restore_to_verified_ms | failed (see raw rows) |

failed repeats:
- warden 40 GiB run 0: StartFromManifest failed (-14): GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) (stderr: rvisor-warden: GPU checkpoint resume failed after 180005 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=202318 pages_faulted=5903932 blob_reads=92303 bytes_read=24182505472 zero_faults=110014 warm_cache_hits=0 | rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)))
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1

######## g2-40g-warm
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.06s
     Running `target/debug/xtask bench gpu-parity --columns warden --vram-sizes 40GiB --runs 1 --keep-cache --json <out>/g2-40g-warm.json`
    Finished `release` profile [optimized] target(s) in 0.08s
    Finished `release` profile [optimized] target(s) in 0.06s
     Running `target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 40GiB --runs 1 --keep-cache --json <out>/g2-40g-warm.json`
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=95502.9 stop_to_durable_ms=99474.3 restore_to_ready_ms=58024.5 restore_to_verified_ms=109270.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 95502.9 [95502.9 .. 95502.9] (n=1) |
| **score** stop_to_durable_ms | 99474.3 [99474.3 .. 99474.3] (n=1) |
| **score** restore_to_ready_ms | 58024.5 [58024.5 .. 58024.5] (n=1) |
| **score** restore_to_verified_ms | 109270.6 [109270.6 .. 109270.6] (n=1) |
| live_request_to_ack_ms | 95503.5 [95503.5 .. 95503.5] (n=1) |
| live_request_to_durable_ms | 103285.2 [103285.2 .. 103285.2] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 79664.3 [79664.3 .. 79664.3] (n=1) |
| restore_to_first_op_ms | 58022.9 [58022.9 .. 58022.9] (n=1) |
| source_full_check_ms | 51282.0 [51282.0 .. 51282.0] (n=1) |
| restore_full_check_ms | 51247.7 [51247.7 .. 51247.7] (n=1) |
| live_restore_to_ready_ms | 53630.7 [53630.7 .. 53630.7] (n=1) |
| live_restore_to_verified_ms | 104822.1 [104822.1 .. 104822.1] (n=1) |
| restore_message_to_ready_ms | 58002.6 [58002.6 .. 58002.6] (n=1) |
| helper_resume_ms | 57977.0 [57977.0 .. 57977.0] (n=1) |
| device_bytes | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) |
| live_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_files | 5466 [5466 .. 5466] (n=1) |
| stop_durable_listing_ms | 80.7 [80.7 .. 80.7] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 164553 [164553 .. 164553] (n=1) |
| restore_read_call_bytes | 40990.5 MiB [40990.5 MiB .. 40990.5 MiB] (n=1) |
| backing_page_in_calls | 274996 [274996 .. 274996] (n=1) |
| backing_pages_faulted | 10488003 [10488003 .. 10488003] (n=1) |
| backing_blob_reads | 163957 [163957 .. 163957] (n=1) |
| backing_read_bytes | 40968.8 MiB [40968.8 MiB .. 40968.8 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 92641.4 MiB [92641.4 MiB .. 92641.4 MiB] (n=1) |
| restore_peak_rss_bytes | 82663.1 MiB [82663.1 MiB .. 82663.1 MiB] (n=1) |
| source_pss_bytes | 46047.5 MiB [46047.5 MiB .. 46047.5 MiB] (n=1) |
| restore_pss_bytes | 41183.4 MiB [41183.4 MiB .. 41183.4 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 0.8 [0.8 .. 0.8] (n=1) |
exit=0

######## g1-40g-cold, column warden: what the failed repeat had recorded, from its row in the --json file
cache_dropped_bytes=85939058973
device_bytes=42949672960
live_interruption_ms=95057.191119
live_ops_before_durable=1
live_request_to_ack_ms=95057.317632
live_request_to_durable_ms=110988.008704
live_snapshot_bytes=42979047886
source_peak_rss_bytes=95353778176
source_pss_bytes=48231032832
stop_durable_listing_ms=76.772671
stop_request_to_ack_ms=83517.573888
stop_snapshot_bytes=42979056078
stop_snapshot_files=5466
stop_to_durable_ms=102643.610624

######## g2 residency
R 14:11:12 
R 14:11:32 [14:11 n=60 mib=346 cached_mib=346]
R 14:11:52 [14:11 n=60 mib=346 cached_mib=346]
R 14:12:12 [14:11 n=60 mib=346 cached_mib=346]
R 14:12:32 [14:11 n=60 mib=346 cached_mib=346]
R 14:12:52 [14:11 n=60 mib=346 cached_mib=346]
R 14:13:12 [14:11 n=60 mib=346 cached_mib=346]
R 14:13:32 [14:11 n=60 mib=346 cached_mib=346]
R 14:13:53 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=2992 mib=22402 cached_mib=22402]
R 14:14:13 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3976 mib=30274 cached_mib=30274] [14:14 n=1490 mib=10713 cached_mib=10713]
R 14:14:34 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3976 mib=30274 cached_mib=30274] [14:14 n=1490 mib=10713 cached_mib=10713]
R 14:14:55 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3976 mib=30274 cached_mib=30274] [14:14 n=1490 mib=10713 cached_mib=10713]
R 14:15:16 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3976 mib=30274 cached_mib=30274] [14:14 n=1490 mib=10713 cached_mib=10713]
R 14:15:37 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3976 mib=30274 cached_mib=30274] [14:14 n=1490 mib=10713 cached_mib=10713]
R 14:15:58 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3975 mib=30274 cached_mib=30274] [14:14 n=1490 mib=10713 cached_mib=10713]
R 14:16:19 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1490 mib=10713 cached_mib=10713] [14:16 n=2783 mib=20786 cached_mib=20786]
R 14:16:41 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:17:03 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:17:24 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:17:46 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:18:08 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:18:29 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:18:51 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:19:13 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:19:34 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:19:56 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:20:18 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]
R 14:20:39 [14:11 n=60 mib=346 cached_mib=346] [14:13 n=3826 mib=30262 cached_mib=30262] [14:14 n=1461 mib=10706 cached_mib=10707] [14:16 n=5459 mib=40988 cached_mib=40988]

######## g1 sampler, every fifth 5 s sample and the ones cited. T: /proc/meminfo in MiB. V: /proc/vmstat. W: one line per process named rvisor-warden (the warden and its stubs) with its age in seconds, RSS and /proc/<pid>/io
T 14:02:04 MemFree:194491 Cached:26131 Dirty:65 Writeback:0 Shmem:315 AnonHugePages:268 ShmemHugePages:0 FileHugePages:500 
  V workingset_refault_file=19551397 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
T 14:02:30 MemFree:193221 Cached:27034 Dirty:720 Writeback:0 Shmem:412 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19551426 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=24 rss_mib=91 rchar: 16628534 syscr: 360 read_bytes: 0 
  W pid=2548097 age=24 rss_mib=149 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2548101 age=24 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:02:57 MemFree:193667 Cached:27078 Dirty:27 Writeback:0 Shmem:437 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552416 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=50 rss_mib=109 rchar: 39165490 syscr: 707 read_bytes: 0 
  W pid=2548097 age=50 rss_mib=174 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2548101 age=50 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:03:23 MemFree:193503 Cached:27077 Dirty:13 Writeback:0 Shmem:437 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552437 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=76 rss_mib=109 rchar: 39165490 syscr: 707 read_bytes: 0 
  W pid=2548097 age=76 rss_mib=174 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2548101 age=76 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:03:49 MemFree:186254 Cached:35271 Dirty:21 Writeback:0 Shmem:8624 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552437 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=103 rss_mib=126 rchar: 40557049 syscr: 767 read_bytes: 0 
  W pid=2548097 age=103 rss_mib=8544 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2548101 age=103 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2574310 age=8 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:04:16 MemFree:158834 Cached:63153 Dirty:25 Writeback:0 Shmem:36515 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552437 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=129 rss_mib=152 rchar: 40557049 syscr: 767 read_bytes: 0 
  W pid=2548097 age=129 rss_mib=36438 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2548101 age=129 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2574310 age=34 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:04:42 MemFree:130716 Cached:87894 Dirty:13706 Writeback:0 Shmem:41341 AnonHugePages:268 ShmemHugePages:0 FileHugePages:20736 
  V workingset_refault_file=19552452 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=156 rss_mib=23004 rchar: 40711401 syscr: 770 read_bytes: 0 
  W pid=2548097 age=156 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2548101 age=156 rss_mib=0 
  W pid=2574310 age=61 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:05:09 MemFree:113034 Cached:102530 Dirty:16896 Writeback:0 Shmem:34876 AnonHugePages:268 ShmemHugePages:0 FileHugePages:41802 
  V workingset_refault_file=19552571 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=182 rss_mib=37687 rchar: 40816610 syscr: 805 read_bytes: 0 
  W pid=2548097 age=182 rss_mib=107 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2574310 age=88 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2596786 age=7 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:05:35 MemFree:148062 Cached:68091 Dirty:12 Writeback:0 Shmem:439 AnonHugePages:268 ShmemHugePages:0 FileHugePages:41802 
  V workingset_refault_file=19552584 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=209 rss_mib=2013 rchar: 40816611 syscr: 806 read_bytes: 0 
  W pid=2548097 age=209 rss_mib=171 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2574310 age=114 rss_mib=0 
  W pid=2596786 age=34 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:06:02 MemFree:147579 Cached:68117 Dirty:47 Writeback:0 Shmem:439 AnonHugePages:268 ShmemHugePages:0 FileHugePages:41802 
  V workingset_refault_file=19552623 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=235 rss_mib=2013 rchar: 40816611 syscr: 806 read_bytes: 0 
  W pid=2548097 age=235 rss_mib=171 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2574310 age=141 rss_mib=0 
  W pid=2596786 age=60 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:06:28 MemFree:130815 Cached:87132 Dirty:24 Writeback:0 Shmem:19455 AnonHugePages:268 ShmemHugePages:0 FileHugePages:41802 
  V workingset_refault_file=19552623 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=262 rss_mib=2022 rchar: 40864480 syscr: 842 read_bytes: 0 
  W pid=2548097 age=262 rss_mib=19374 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2596786 age=87 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2615587 age=19 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:06:55 MemFree:107199 Cached:109476 Dirty:39 Writeback:0 Shmem:41771 AnonHugePages:268 ShmemHugePages:0 FileHugePages:41802 
  V workingset_refault_file=19552638 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=288 rss_mib=4200 rchar: 40864480 syscr: 842 read_bytes: 0 
  W pid=2548097 age=288 rss_mib=41443 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2596786 age=113 rss_mib=0 
  W pid=2615587 age=46 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:07:21 MemFree:74504 Cached:138065 Dirty:17773 Writeback:7 Shmem:41342 AnonHugePages:268 ShmemHugePages:0 FileHugePages:70794 
  V workingset_refault_file=19552656 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=315 rss_mib=35662 rchar: 40864480 syscr: 842 read_bytes: 0 
  W pid=2548097 age=315 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2596786 age=140 rss_mib=0 
  W pid=2615587 age=72 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:07:50 MemFree:108987 Cached:109007 Dirty:1322 Writeback:7 Shmem:314 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82754 
  V workingset_refault_file=19552664 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2548087 age=343 rss_mib=0 
T 14:08:00 MemFree:191581 Cached:28198 Dirty:16 Writeback:0 Shmem:1112 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552665 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=4 rss_mib=486 rchar: 396439132 syscr: 1900 read_bytes: 381865984 
  W pid=2644977 age=5 rss_mib=863 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=5 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=5 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:08:16 MemFree:187829 Cached:32327 Dirty:43 Writeback:0 Shmem:3165 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552709 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=20 rss_mib=2550 rchar: 2550231244 syscr: 10124 read_bytes: 2535411712 
  W pid=2644977 age=20 rss_mib=2918 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=21 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=21 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:08:27 MemFree:185708 Cached:35055 Dirty:47 Writeback:0 Shmem:4527 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552709 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=31 rss_mib=3913 rchar: 3977880224 syscr: 15576 read_bytes: 3963334656 
  W pid=2644977 age=31 rss_mib=4279 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=31 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=31 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:08:43 MemFree:181183 Cached:39141 Dirty:13 Writeback:0 Shmem:6573 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552709 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=47 rss_mib=5962 rchar: 6123808016 syscr: 23770 read_bytes: 6109016064 
  W pid=2644977 age=47 rss_mib=6326 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=47 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=47 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:08:53 MemFree:177262 Cached:41951 Dirty:37 Writeback:0 Shmem:7968 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552740 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=58 rss_mib=7359 rchar: 7586055752 syscr: 29352 read_bytes: 7571533824 
  W pid=2644977 age=58 rss_mib=7721 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=58 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=58 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:09:09 MemFree:173923 Cached:46072 Dirty:33 Writeback:0 Shmem:10031 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552751 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=74 rss_mib=9425 rchar: 9749813588 syscr: 37616 read_bytes: 9735311360 
  W pid=2644977 age=74 rss_mib=9783 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=74 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=74 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:09:20 MemFree:171499 Cached:48854 Dirty:38 Writeback:0 Shmem:11427 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552751 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=84 rss_mib=10821 rchar: 11212847756 syscr: 43201 read_bytes: 11198353408 
  W pid=2644977 age=84 rss_mib=11178 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=84 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=84 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:09:36 MemFree:166370 Cached:52995 Dirty:32 Writeback:0 Shmem:13488 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552767 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=100 rss_mib=12884 rchar: 13373455612 syscr: 51451 read_bytes: 13358977024 
  W pid=2644977 age=100 rss_mib=13239 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=100 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=100 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:09:46 MemFree:162605 Cached:55761 Dirty:32 Writeback:0 Shmem:14872 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552783 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=111 rss_mib=14272 rchar: 14824173264 syscr: 56991 read_bytes: 14809706496 
  W pid=2644977 age=111 rss_mib=14623 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=111 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=111 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:10:02 MemFree:160129 Cached:59885 Dirty:41 Writeback:0 Shmem:16935 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552783 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=127 rss_mib=16338 rchar: 16988975424 syscr: 65257 read_bytes: 16974524416 
  W pid=2644977 age=127 rss_mib=16687 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=127 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=127 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:10:13 MemFree:158647 Cached:62630 Dirty:14 Writeback:0 Shmem:18308 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19552791 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=137 rss_mib=17713 rchar: 18430255892 syscr: 70761 read_bytes: 18415554560 
  W pid=2644977 age=137 rss_mib=18062 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=137 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=137 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:10:29 MemFree:154746 Cached:66826 Dirty:46 Writeback:0 Shmem:20392 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19553535 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=153 rss_mib=19798 rchar: 20614456708 syscr: 79101 read_bytes: 20600033280 
  W pid=2644977 age=153 rss_mib=20145 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=153 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=153 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:10:39 MemFree:151795 Cached:69579 Dirty:38 Writeback:0 Shmem:21762 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19553535 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=164 rss_mib=21168 rchar: 22049179324 syscr: 84578 read_bytes: 22035025920 
  W pid=2644977 age=164 rss_mib=21514 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2644994 age=164 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2645024 age=164 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:10:55 MemFree:147049 Cached:73712 Dirty:25 Writeback:0 Shmem:23831 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19553563 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=181 rss_mib=23145 rchar: 24203512108 syscr: 92806 read_bytes: 24188850176 
  W pid=2644977 age=gone rss_mib=0 
  W pid=2644994 age=181 rss_mib=0 
  W pid=2645024 age=181 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:11:01 MemFree:168367 Cached:52341 Dirty:21 Writeback:0 Shmem:2460 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19553563 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2644969 age=186 rss_mib=1946 rchar: 24203512108 syscr: 92806 read_bytes: 24188850176 
  W pid=2644994 age=186 rss_mib=0 
  W pid=2645024 age=186 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 

######## g2 sampler, every sixth 5 s sample and the ones cited
T 14:11:12 MemFree:194369 Cached:26347 Dirty:36 Writeback:0 Shmem:314 AnonHugePages:268 ShmemHugePages:0 FileHugePages:500 
  V workingset_refault_file=19553572 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
T 14:11:43 MemFree:193475 Cached:27241 Dirty:708 Writeback:0 Shmem:412 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19553605 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=29 rss_mib=91 rchar: 16628534 syscr: 360 read_bytes: 0 
  W pid=2702213 age=29 rss_mib=149 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2702217 age=29 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:12:15 MemFree:191630 Cached:27304 Dirty:38 Writeback:0 Shmem:437 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19553653 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=61 rss_mib=109 rchar: 39165490 syscr: 707 read_bytes: 0 
  W pid=2702213 age=61 rss_mib=174 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2702217 age=61 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:12:46 MemFree:192844 Cached:27322 Dirty:32 Writeback:0 Shmem:437 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19553658 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=92 rss_mib=109 rchar: 39165490 syscr: 707 read_bytes: 0 
  W pid=2702213 age=92 rss_mib=110 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2702217 age=92 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:13:18 MemFree:163453 Cached:57453 Dirty:13 Writeback:0 Shmem:30574 AnonHugePages:268 ShmemHugePages:0 FileHugePages:834 
  V workingset_refault_file=19553678 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=124 rss_mib=151 rchar: 40557049 syscr: 767 read_bytes: 0 
  W pid=2702213 age=124 rss_mib=30499 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2702217 age=124 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2728704 age=29 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:13:50 MemFree:129515 Cached:87789 Dirty:15444 Writeback:0 Shmem:41341 AnonHugePages:268 ShmemHugePages:0 FileHugePages:20392 
  V workingset_refault_file=19553739 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=156 rss_mib=22656 rchar: 40711401 syscr: 770 read_bytes: 0 
  W pid=2702213 age=156 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2702217 age=156 rss_mib=0 
  W pid=2728704 age=61 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:14:22 MemFree:133872 Cached:79855 Dirty:10237 Writeback:9 Shmem:11976 AnonHugePages:268 ShmemHugePages:0 FileHugePages:41802 
  V workingset_refault_file=19553777 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=188 rss_mib=14788 rchar: 40816610 syscr: 805 read_bytes: 0 
  W pid=2702213 age=188 rss_mib=107 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2728704 age=93 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2751466 age=12 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:14:53 MemFree:146916 Cached:68315 Dirty:39 Writeback:0 Shmem:439 AnonHugePages:268 ShmemHugePages:0 FileHugePages:41802 
  V workingset_refault_file=19553854 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=219 rss_mib=3721 rchar: 40816610 syscr: 805 read_bytes: 0 
  W pid=2702213 age=219 rss_mib=171 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2728704 age=125 rss_mib=0 
  W pid=2751466 age=44 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:15:25 MemFree:138395 Cached:77871 Dirty:18 Writeback:0 Shmem:10024 AnonHugePages:268 ShmemHugePages:0 FileHugePages:41802 
  V workingset_refault_file=19553871 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=251 rss_mib=3730 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=2702213 age=251 rss_mib=9949 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2751466 age=75 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2769850 age=9 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:15:57 MemFree:107348 Cached:109635 Dirty:32 Writeback:0 Shmem:41771 AnonHugePages:268 ShmemHugePages:0 FileHugePages:41802 
  V workingset_refault_file=19553912 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=283 rss_mib=3665 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=2702213 age=283 rss_mib=41443 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2751466 age=107 rss_mib=0 
  W pid=2769850 age=41 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:16:29 MemFree:67836 Cached:143707 Dirty:19217 Writeback:7 Shmem:41342 AnonHugePages:268 ShmemHugePages:0 FileHugePages:76298 
  V workingset_refault_file=19553947 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=315 rss_mib=41170 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=2702213 age=315 rss_mib=41014 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2751466 age=139 rss_mib=0 
  W pid=2769850 age=73 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:16:40 MemFree:61661 Cached:150172 Dirty:15021 Writeback:8 Shmem:41338 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19553947 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2702206 age=326 rss_mib=46049 rchar: 40864479 syscr: 841 read_bytes: 0 
  W pid=2702213 age=326 rss_mib=41010 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2751466 age=150 rss_mib=0 
  W pid=2769850 age=84 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:17:01 MemFree:103999 Cached:112362 Dirty:19 Writeback:0 Shmem:3549 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19553948 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2797483 age=5 rss_mib=2998 rchar: 3020980584 syscr: 11921 read_bytes: 0 
  W pid=2797492 age=5 rss_mib=3401 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2797499 age=5 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2797523 age=5 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:17:33 MemFree:80200 Cached:136517 Dirty:41 Writeback:0 Shmem:27676 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19553950 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2797483 age=37 rss_mib=27162 rchar: 28330135052 syscr: 108561 read_bytes: 0 
  W pid=2797492 age=37 rss_mib=27538 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2797499 age=37 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2797523 age=37 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:18:05 MemFree:66087 Cached:150647 Dirty:39 Writeback:0 Shmem:41806 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19553951 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2797483 age=69 rss_mib=41182 rchar: 42980816980 syscr: 164545 read_bytes: 0 
  W pid=2797492 age=69 rss_mib=134 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2797499 age=69 rss_mib=0 
  W pid=2797523 age=69 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:18:36 MemFree:68085 Cached:150625 Dirty:16 Writeback:0 Shmem:41806 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19553987 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2797483 age=101 rss_mib=41182 rchar: 42980816980 syscr: 164545 read_bytes: 0 
  W pid=2797492 age=101 rss_mib=134 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2797499 age=101 rss_mib=0 
  W pid=2797523 age=101 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:18:52 MemFree:96295 Cached:121408 Dirty:33 Writeback:0 Shmem:12566 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19554003 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2797483 age=117 rss_mib=12172 rchar: 42981615700 syscr: 164553 read_bytes: 0 
  W pid=2797492 age=117 rss_mib=0 
  W pid=2797523 age=117 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:19:08 MemFree:100353 Cached:117895 Dirty:37 Writeback:0 Shmem:9075 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19554003 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2830892 age=12 rss_mib=8542 rchar: 8827832284 syscr: 34097 read_bytes: 0 
  W pid=2830902 age=12 rss_mib=8942 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2830907 age=12 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2830943 age=12 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:19:40 MemFree:74195 Cached:144475 Dirty:43 Writeback:0 Shmem:35639 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19554003 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2830892 age=44 rss_mib=35159 rchar: 36688717708 syscr: 140481 read_bytes: 0 
  W pid=2830902 age=44 rss_mib=35515 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2830907 age=44 rss_mib=8 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2830943 age=44 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:20:12 MemFree:66752 Cached:150634 Dirty:33 Writeback:0 Shmem:41805 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19554041 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2830892 age=76 rss_mib=41182 rchar: 42980796564 syscr: 164545 read_bytes: 0 
  W pid=2830902 age=76 rss_mib=134 rchar: 0 syscr: 0 read_bytes: 0 
  W pid=2830907 age=76 rss_mib=0 
  W pid=2830943 age=76 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:20:44 MemFree:79939 Cached:136016 Dirty:11 Writeback:0 Shmem:27205 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19554064 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2830892 age=108 rss_mib=26684 rchar: 42980796564 syscr: 164545 read_bytes: 0 
  W pid=2830902 age=108 rss_mib=0 
  W pid=2830943 age=108 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:20:49 MemFree:102664 Cached:113782 Dirty:13 Writeback:0 Shmem:4970 AnonHugePages:268 ShmemHugePages:0 FileHugePages:82764 
  V workingset_refault_file=19554064 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
  W pid=2830892 age=113 rss_mib=4628 rchar: 42980796564 syscr: 164545 read_bytes: 0 
  W pid=2830902 age=113 rss_mib=0 
  W pid=2830943 age=113 rss_mib=0 rchar: 0 syscr: 0 read_bytes: 0 
T 14:20:54 MemFree:181619 Cached:38082 Dirty:22 Writeback:0 Shmem:314 AnonHugePages:268 ShmemHugePages:0 FileHugePages:12216 
  V workingset_refault_file=19554064 allocstall_normal=1805 allocstall_movable=5725 pgsteal_kswapd=234179001 pgsteal_direct=1637545 pgscan_kswapd=235058892 pgscan_direct=1720127 pageoutrun=9050 drop_pagecache=75 compact_stall=27611 thp_fault_alloc=1704 thp_fault_fallback=0 thp_file_alloc=3227256 
```

</details>

## GPU restore under a fault on one card: `Terminate` after the start, a stopped broker, and the helper's bound (`cargo xtask bench gpu-parity --restore-fault`, issue 2138)

The parity scoreboard of the record above with one fault sent a set time after the start of the restore from the
stop snapshot (10 s; 30 s in command 8) to a warden that had not yet answered the start, and the same
restores without a fault. The driver observes that order and the kind of the answer; it does not observe which
phase the restore was in when the fault reached it ("What the checks do not establish" below). The first chain (commands 1 to 11) is on three
wardens: the warden built at `ccd92d24` ("base"), and two commits that were then on pull request 2174 (kernel
swath) passed with `--warden`; a second chain (commands 12 to 17), a third (commands 18 to 21) and a fourth (commands 22 to 25) follow further down. `--restore-fault` exists only in
the Warden column, and every invocation here selected the Warden column only.

- **Commands (eleven invocations, in this order; `<bound>` and `<answer>` are the two other wardens, below):**
  with `--columns warden --runs 1` and `--json <file>` on each,
  1. `cargo xtask bench gpu-parity --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <bound>/rvisor-warden`
  2. the same without `--warden`
  3. `--vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10`
  4. `--vram-sizes 40GiB`
  5. `--vram-sizes 40GiB --warden <bound>/rvisor-warden`
  6. `--vram-sizes 40GiB --keep-cache --warden <bound>/rvisor-warden`
  7. `--vram-sizes 16GiB --warden <bound>/rvisor-warden`
  8. `--vram-sizes 40GiB --restore-fault terminate --restore-fault-after 30 --restore-fault-reply-within 5 --warden <bound>/rvisor-warden`
  9. `--vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <answer>/rvisor-warden`
  10. `--vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <answer>/rvisor-warden`
  11. command 9 again.

  Commands 1 to 8 ran one after another in one chain; `<answer>` was built after it and commands 9 to 11 followed.
  The pairs that are adjacent are 1 and 2 (`terminate` at 4 GiB, progress bound and base) and 4 and 5 (40 GiB from
  storage, base and progress bound). The two `stall-broker` invocations, 3 and 10, are separated by six other
  invocations and a build. One invocation per cell and one repeat each, on a shared virtual machine: no spread is
  reported, and a difference between two cells that is not a pass against a failure is one sample against one
  sample.
- **Commit:** the scoreboard, the broker and the base warden are `ccd92d24ae584fbf488c02b12d65b5d0213391ca`, an
  ancestor of this branch's head. The merge with `main` that followed left `gpu_parity.rs` and `gpu_snapshot.rs` as
  they were and changed other files of the workspace, among them the command lines of the warden and of its broker
  (`rvisor-warden/src/cli.rs`, `rvisor-warden-gpuio/src/cli.rs`); nothing of the first chain was rerun after it
  (the second chain runs two of its configurations on the later base). `<bound>` is
  `rvisor-warden` of `fdee9be3e570f13be028b46ae4140dbf9d2eefba` ("progress bound": the helper's resume fails after
  180 s in which the warden's backing counters did not move, instead of after 180 s in total, and `Terminate` cancels
  it); `<answer>` is `rvisor-warden` of `6bd7c662c6fc6c61e1e563b8025fc664f0643d28`, its child ("answer first": a
  failed start is answered when the teardown is done or after 2 s, and the process exits with status 1 if the
  teardown is still blocked 5 s after that). Both were on the branch of pull request 2174 when these rows ran (the
  second has since moved to pull request 2291) and neither was on `main`; each was
  built with `cargo build --release -p rvisor-warden` in a checkout of its commit, into one shared target directory,
  the second after the first had been copied out. To run this again: the scoreboard at `ccd92d24`, and the two
  wardens built at their commits and kept under two paths. After the runs the author compared each of the three
  trees that had been built with its commit, blob by blob (2,234, 2,236 and 2,236 files, none different); the output
  of that comparison is not in this file.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`,
  `cargo xtask bench` (`--release` profile); the probe and CUDA toolkit of the record above.
- **Machine:** the machine of the record above: a shared x86-64 cloud virtual machine, 32 vCPUs (AMD EPYC 7R13),
  248 GiB RAM, one NVIDIA L40S (46,068 MiB), Ubuntu 24.04.5, Linux 7.0.0, NVIDIA open kernel module and userspace
  615.71.09, root filesystem ext4 on an NVMe volume, no `/dev/kvm`. No build or other benchmark of this record's
  author ran during a measurement (the first invocation compiled the scoreboard for 8 s before the benchmark
  started). Beside commands 1 to 8 ran a sampler of the host's memory counters (about every 5 s) and a `bpftrace`
  script with one kernel probe, `kprobe:user_proactive_reclaim`, which by the author's account the chain's script started before command 1
  and ended after command 8 (the script's capture holds only its attach line, for that probe and the timer that
  ends it, so neither the probe's name nor its coverage can be read from the capture); during command 3 a debugger attached to the destination's warden three times, once it was
  200 s, 300 s and 616 s old, to print its stacks. Not bare metal.
- **Checks at `ccd92d24`, same host, before command 1:** `cargo fmt --all -- --check` exit 0; `cargo xtask check` exit
  0; `cargo xtask test rvisor-bench gpu` exit 0 (57 + 7 + 8 passed).

### What a fault row does and checks

The source runs as in the record above up to the durable stop snapshot; the two normal restores are skipped. The
harness reads `memory.used` of the card, starts a broker and a warden for the destination, sends `StartFromManifest`
with correlation id 1 and starts reading the answer, with a 600 s timeout on that read. `--restore-fault-after`
seconds after the start it records the destination's process tree and what the tree has read from storage, and
injects the fault: `terminate` sends `Terminate` with no grace on the control socket; `stall-broker` sends `SIGSTOP`
to the destination's broker, which stands in for a broker that does not return from the driver.

The row fails with the errors of its checks joined (the injection and the answer, the exit, the recording of
the tree, survivors, the broker's end, the card's memory):

- the answer: it arrives after the fault, and it is an `Error` with correlation id 1 (or, for `terminate`, an
  `Exited` for the job); with `--restore-fault-reply-within`, it arrives within that many seconds of the fault
  (`fault_to_reply_ms`). Only the first of these that fails is reported;
- the exit: once the read of the answer has returned (in `stall-broker` mode the harness then sends `Terminate`),
  the warden exits without being killed within 30 s, with a success status. `fault_to_exit_ms` is from the fault to
  the harness seeing that exit;
- the destination's process tree could be recorded at the fault, and no process of it is alive 5 s after the exit
  (by pidfd, so a recycled pid does not count; one deadline for all of them);
- after the harness has killed the broker, `memory.used` comes down to at most 64 MiB above its reading before the
  destination started, within 10 s.

Two checks were added after the second chain, in answer to reviews of the mode's code. The recording fails when
the destination's warden is not seen running, by its pidfd, just before the fault's timestamp: a start answered
early by a warden that then ended could otherwise pass a `stall-broker` row if the harness read the answer late.
And a warden or a broker that the harness has to kill is waited for at most 10 s; one that is not reaped by then,
or whose wait fails, fails the row with its pid in the error and stays with its guard, which waits for it once
more, for the same time, when it is dropped. Commands 20 and 21 below ran a first form of both, at
`8737470c`: there the warden was looked at before the harness read the tree's storage counters, not after, and a
wait that failed counted as a reap. Commands 22 to 25 ran the form of `7cb83b6b`, in which a process that was not
reaped was given up at once and the error did not name it. No command ran the form described here, which is the
head's; the two differ only where a reap fails, and a row with a failed reap does not pass.

What the checks do not establish:

- **The kind of the answer, not its cause, and not the phase of the restore at the fault.** Any `Error` with the
  start's correlation id passes, whatever its text, and in `terminate` mode so does an `Exited` for the job,
  whatever its reason. Before the fault the driver sleeps, records the destination's process tree, reads the
  tree's storage counters and sees the warden running; `fault_read_bytes` is what the tree had read from storage by
  then, and a passing row may have none. A recording that fails, or a warden not seen running, fails the row, and
  the fault is sent all the same. An error that the warden had already produced for another reason, and that the
  harness reads after its fault stamp, would pass. The text of each answer is in the tables: in the passing
  `terminate` rows here it is `GPU resume cancelled`, in the passing `stall-broker` rows
  `checkpoint helper timed out`. That text is evidence for these runs and not something a passing row requires.
- **The times are the harness's observations.** `fault_to_reply_ms` runs from just before the harness's injection
  call to its read of the answer returning. `fault_to_exit_ms` runs to the harness's poll seeing the exit; that poll
  starts once the read has returned, the injecting thread has been joined and, in `stall-broker` mode, the cleanup
  `Terminate` has been written, and then repeats every 10 ms. An answer that arrives while the injection call is in
  progress counts as after the fault.
- **The tree is the processes the walk of `/proc` recorded at the fault.** One that the walk could not read, or
  that the destination starts later, is not recorded and is not looked for afterwards; a recorded one stays tracked
  if it is reparented. A recorded process that is still alive at the deadline fails the row and is sent `SIGKILL`;
  whether it then dies is not checked. A passing row therefore shows that the recorded processes had exited and
  what the card read, not that every allocation of the destination was released.
- **The card's memory is the card's, not the destination's.** The check is an upper limit on `memory.used` of the
  whole card; another client that frees or takes memory in those seconds moves it either way. `memory.used` read
  0 MiB before the destination of every fault row and after its end; the record has no other evidence of what else
  used the card in between.

`fault_helper_failed_ms` and `resume_longest_gap_ms` are read from the warden's standard error
(`GPU checkpoint resume failed after <n> ms`, `longest_gap_ms=<n>`); the base warden prints no gap. The gap is the
longest interval in which the warden saw no change in the sum of its backing counters during the helper's resume,
from the start of the resume to the helper's return; times of single page reads are not recorded.

A failed row prints no values in the scoreboard's table. Its numeric cells below are from its row in the `--json`
file (`rows[0].values`), which is printed after that invocation's output in the raw block; the answer is from the
harness's `StartFromManifest reply:` line in a fault invocation and from the `StartFromManifest failed` text of
`rows[0].error` in the one failed invocation without a fault, the reason from `rows[0].error` and the exit status
from the `exit=` line appended to each invocation's output.

### `Terminate` after the start

| | 4 GiB, base | 4 GiB, progress bound | 4 GiB, answer first | 4 GiB, answer first, again | 40 GiB, progress bound |
|---|---|---|---|---|---|
| fault injected after the start message (`fault_after_ms`) | 10,043 ms | 10,044 ms | 10,043 ms | 10,044 ms | 30,044 ms |
| read from storage by the destination by then (`fault_read_bytes`) | 1,011 MiB | 978 MiB | 1,027 MiB | 999 MiB | 3,587 MiB |
| answer to `StartFromManifest` | `Ready`, id 1 | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` |
| `fault_to_reply_ms` | 24,417 | 699 | 693 | 690 | 1,500 |
| `fault_to_exit_ms` | 25,808 | 710 | 703 | 700 | 1,510 |
| the warden's `resume failed after` (`fault_helper_failed_ms`) | none | 10,054 | 10,054 | 10,059 | 30,044 |
| `resume_longest_gap_ms` | none | 104 | 105 | 104 | 105 |
| `backing_read_bytes` | 4,104 MiB | 982 MiB | 1,031 MiB | 1,004 MiB | 3,589 MiB |
| card before the destination / after its end | 0 MiB / 0 MiB | 0 MiB / 0 MiB | 0 MiB / 0 MiB | 0 MiB / 0 MiB | 0 MiB / 0 MiB |
| the row | fails: the answer after `Terminate` was `Ready` | passes | passes | passes | passes |
| exit status of the command | 1 | 0 | 0 | 0 | 0 |

The base warden answered `Ready` 24,417 ms after the `Terminate`, with
4,104 MiB of backing reads, and then exited.

### A stopped broker

| | 4 GiB, base | 4 GiB, answer first |
|---|---|---|
| fault injected after the start message (`fault_after_ms`) | 10,062 ms | 10,044 ms |
| read from storage by the destination by then (`fault_read_bytes`) | 1,008 MiB | 1,007 MiB |
| answer to `StartFromManifest` | none: the harness's read of the control socket timed out after 600 s | `Error (-14)`, id 1: `GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))` |
| `fault_to_reply_ms` | none | 207,970 |
| `fault_to_exit_ms` | none | 213,178 |
| the warden's `resume failed after` (`fault_helper_failed_ms`) | 182,000 | 215,952 |
| `resume_longest_gap_ms` | none | 182,000 |
| `backing_read_bytes` | 4,103 MiB | 4,103 MiB |
| card before the destination / after its end | 0 MiB / 0 MiB | 0 MiB / 0 MiB |
| the row | fails: no answer (the read of the control socket timed out); the warden did not exit within 30 s | fails: the warden exited with status 1 |
| exit status of the command | 1 | 1 |

- **Base** (command 3). The warden printed `GPU checkpoint resume failed after 182000 ms`, the read of the answer
  timed out, and the warden did not exit within 30 s of the harness's `Terminate` and was killed. The full error,
  with the warden's standard error, is in the raw block. Stacks of that warden, taken with a debugger when it was
  200 s, 300 s and 616 s old (posted on issue 2138), show the same in all three: its main thread joining the
  sandbox's runner, the runner joining the guest's tasks, one guest task in `IoctlRing::submit_and_wait_while`, which
  with the peer stopped returns only when the broker's socket closes, and one in `BrokerClient::call_uds`, in a
  `recvmsg` with no bound, closing a GPU descriptor as the task dies.
- **Answer first** (command 10). The row records 1,007 MiB read from storage by the
  destination's tree at the fault, 4,103 MiB of backing reads at the end, a longest
  interval without progress of 182,000 ms and `checkpoint helper timed out`. That fits a read that ran to its end
  after the broker stopped and a helper that then waited on the stopped broker; no stack was taken of this warden,
  so where it waited is an inference from the base warden's stacks. The start was answered with an `Error`
  207,970 ms after the fault, and the harness saw the warden exit
  5,208 ms after the answer with status 1, having printed
  `GPU restore teardown still blocked 5s after start failure`. The harness does not time the 2 s the warden's code
  waits between the failure and the answer. The exit status is the only reason the row gives.

The two stopped-broker rows are one invocation each, with six other invocations and a build between them, on
two wardens, the second with both of the kernel swath's changes on top of the first's source; they show two
outcomes, not a measured difference. The warden in between ("progress
bound") was not run with a stopped broker at this commit of the scoreboard.

### The same restores with no fault

| | 40 GiB, dropped, base | 40 GiB, dropped, progress bound | 40 GiB, kept, progress bound | 16 GiB, dropped, progress bound |
|---|---|---|---|---|
| the row | fails: the start was answered `Error (-14)`, `checkpoint helper timed out` | passes | passes | passes |
| `restore_to_ready_ms` | none | 312,504 | 57,977 | 125,929 |
| `restore_to_verified_ms` | none | 363,791 | 110,395 | 146,514 |
| `helper_resume_ms` | none | 312,417 | 57,924 | 125,843 |
| `resume_longest_gap_ms` | none | 1,607 | 1,707 | 802 |
| `backing_read_bytes` | none | 40,968 MiB | 40,968 MiB | 16,392 MiB |
| `restore_disk_read_bytes` | none | 40,976 MiB | 0 MiB | 16,400 MiB |
| `live_restore_to_ready_ms` | none | 311,276 | 56,331 | 127,337 |
| `live_restore_to_verified_ms` | none | 362,391 | 107,686 | 148,381 |
| `live_restore_disk_read_bytes` | none | 40,976 MiB | 0 MiB | 16,400 MiB |
| `live_interruption_ms` | 96,933 | 98,584 | 100,083 | 40,292 |
| `stop_to_durable_ms` | 98,846 | 100,577 | 99,268 | 51,138 |
| exit status of the command | 1 | 0 | 0 | 0 |

The base warden's helper was cut by its fixed limit: its warden printed `GPU checkpoint resume failed after 180005 ms`
with `bytes_read=24509923328` (23,374 MiB; a completed restore's `backing_read_bytes` is 40,968 MiB). A failed start
leaves the base row without `backing_read_bytes`; the figure is in its error text in the raw block. With the bound by
progress the same restore completed and passed the probe's full check, with a longest interval without progress of
1,607 ms on the restore of the stop snapshot. In the row with the cache kept,
both restores read 0 MiB from storage (`restore_disk_read_bytes`, `live_restore_disk_read_bytes`); that says what
the two restores read, not that every page of the snapshots stayed resident throughout.

### A second chain: the warden that calls the broker abandon

After the eleven invocations above, the kernel swath pushed `6da54c285a0c97ceff863d3329aa428d39811875` on the branch
of pull request 2174 ("abandon": "answer first" merged with pull request 2206's branch at `b41ecbca` and with pull
request 2093's head, plus a call of `InstalledSandboxGpus::abandon_broker()` where the warden kills a sandbox). Six
more invocations, the same day on the same machine and card:

- **Commands, in this order,** each with `--columns warden --runs 1 --vram-sizes 4GiB` and `--json <file>`:

  12. `cargo xtask bench gpu-parity --restore-fault stall-broker --restore-fault-after 10 --warden <abandon>/rvisor-warden`
  13. `--restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <abandon>/rvisor-warden`
  14. command 12 again
  15. command 13 again
  16. command 13 without `--warden`
  17. command 12 without `--warden`.

- **Commit:** the scoreboard, the broker and the base warden of this chain are `48baf950` of this branch (an
  ancestor of this commit; up to `aee70e88` the branch differs from it in this file only). It is not the scoreboard of the first chain:
  between `ccd92d24` and `48baf950` the merge with `main` raised the control protocol's version from 5 to 6
  (`PROTOCOL_VERSION` in `rvisor-protocol`, the only version accepted on the wire), so by the source a scoreboard
  built at `ccd92d24` sends frames that a warden built at `6da54c28` refuses; that pairing was not tried.
  `gpu_parity.rs` and `gpu_snapshot.rs` are the same at both. So the rows of this chain are compared with each other, and with the
  first chain only as outcomes. `<abandon>` was built with `cargo build --release -p rvisor-warden` in an extraction
  of its commit (`git archive`), with every source file touched first. After the chain the author compared both
  trees that had been built with their commits, blob by blob (2,263 and 2,267 files, none different); the output of
  that comparison is not in this file.
- **Toolchain, profile and machine:** as above. By the author's account, the same card, and no sampler, probe or
  debugger beside this chain.
- **Checks at `48baf950`, same host, before command 12:** `cargo fmt --all -- --check` exit 0;
  `cargo xtask test rvisor-bench gpu` exit 0 (57 + 7 + 8 passed). `cargo xtask check` was not run at this commit on
  this host.

#### A stopped broker

| | base of `48baf950` | abandon | abandon, again |
|---|---|---|---|
| fault injected after the start message (`fault_after_ms`) | 10,044 ms | 10,044 ms | 10,044 ms |
| read from storage by the destination by then (`fault_read_bytes`) | 1,064 MiB | 1,006 MiB | 1,017 MiB |
| answer to `StartFromManifest` | none: the harness's read of the control socket timed out after 600 s | `Error (-14)`, id 1: `GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))` |
| `fault_to_reply_ms` | none | 206,731 | 206,810 |
| `fault_to_exit_ms` | none | 206,751 | 206,820 |
| the warden's `resume failed after` (`fault_helper_failed_ms`) | 182,000 | 215,183 | 215,244 |
| `resume_longest_gap_ms` | none | 182,000 | 182,000 |
| `backing_read_bytes` | 4,103 MiB | 4,103 MiB | 4,103 MiB |
| card before the destination / after its end | 0 MiB / 0 MiB | 0 MiB / 0 MiB | 0 MiB / 0 MiB |
| the row | fails: no answer (the read of the control socket timed out); the warden did not exit within 30 s | passes | passes |
| exit status of the command | 1 | 0 | 0 |

#### `Terminate` after the start

| | base of `48baf950` | abandon | abandon, again |
|---|---|---|---|
| fault injected after the start message (`fault_after_ms`) | 10,055 ms | 10,044 ms | 10,043 ms |
| read from storage by the destination by then (`fault_read_bytes`) | 1,015 MiB | 1,016 MiB | 1,018 MiB |
| answer to `StartFromManifest` | `Ready`, id 1 | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` |
| `fault_to_reply_ms` | 24,263 | 781 | 760 |
| `fault_to_exit_ms` | 25,602 | 791 | 770 |
| the warden's `resume failed after` (`fault_helper_failed_ms`) | none | 10,048 | 10,050 |
| `resume_longest_gap_ms` | none | 105 | 105 |
| `backing_read_bytes` | 4,104 MiB | 1,019 MiB | 1,021 MiB |
| card before the destination / after its end | 0 MiB / 0 MiB | 0 MiB / 0 MiB | 0 MiB / 0 MiB |
| the row | fails: the answer after `Terminate` was `Ready` | passes | passes |
| exit status of the command | 1 | 0 | 0 |

- **A stopped broker.** On "abandon" the row passes in both invocations: the start is answered with an `Error`
  206,731 ms and 206,810 ms after the
  fault, the harness sees the warden's exit, with a success status,
  20 ms and
  10 ms after it has read the answer (it sends
  `Terminate` and then polls every 10 ms), none of the processes recorded at the fault is alive 5 s later and the
  card reads 0 MiB. The base of this chain behaves as the base of the first:
  no answer within the 600 s of the read, and no exit within 30 s of the harness's `Terminate`.
- **The time to the answer** in these two invocations is close to the one invocation on "answer first"
  (207,970 ms, on the other scoreboard); they do not establish that it is the same. By the kernel lead's account on issue 2138
  the abandon is called where the warden kills the sandbox, which on this path is after the bound has fired, so it
  frees the teardown and does not shorten the wait for the bound.
- **`Terminate`.** 781 ms and
  760 ms on "abandon"; the base answers `Ready` after
  24,263 ms.
- **Limits.** 4 GiB only; each base once and each "abandon" row twice, on a shared virtual machine. `6da54c28` was
  the head of pull request 2174 when these rows ran and not meant to be its last: the kernel lead had accepted
  three findings of its review and planned a successor (the kill is to be pending before the abandon; the
  sandbox's GPU owner is to be kept until the last descriptor is closed, for a `Terminate` with a grace followed by
  an escalation; the forced exit is not to depend on writing its diagnostic). These rows take none of the last two
  paths, and they are results for `6da54c28`. The successor is the warden of the third chain.

### A third chain: the successor of "abandon", and the scoreboard with its two added checks

The kernel swath then pushed `fad319c8fc86fd85961a7fe420307386620e8c53`, one commit on `6da54c28` with the three
changes named above, and moved the stopped-broker commits (`6bd7c662`, `6da54c28`, `fad319c8`) from pull request
2174 to pull request 2291; pull request 2174 is again `fdee9be3` alone ("progress bound"). Four more invocations,
the same day on the same machine and card:

- **Commands, in this order,** each with `--columns warden --runs 1 --vram-sizes 4GiB --warden <fad319c8>/rvisor-warden`
  and `--json <file>`:

  18. `cargo xtask bench gpu-parity --restore-fault stall-broker --restore-fault-after 10`
  19. `--restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5`
  20. command 19 again, with the scoreboard that has the two added checks
  21. command 18 again, with that scoreboard.

- **Commits:** commands 18 and 19 ran the scoreboard and broker of `aee70e88` of this branch, whose source is that
  of `48baf950` (the commits between change this file only). Commands 20 and 21 ran the scoreboard and broker of
  `8737470c`, the commit that adds the two checks. `<fad319c8>` was built with
  `cargo build --release -p rvisor-warden` in an extraction of its commit (`git archive`), with every source file
  under `crates/` touched first. The author compared the scoreboard's tree and the warden's tree on the host with
  their commits, blob by blob, before command 18 and after command 19 (2,263 and 2,267 files, none different, none
  extra), and the scoreboard's tree with `8737470c` after command 21 (2,263 files, none different, none extra); the output of those comparisons
  is not in this file.
- **Toolchain, profile and machine:** as above. By the author's account, the same card, and no sampler, probe or
  debugger beside this chain.
- **Checks, same host:** at `aee70e88` before command 18, `cargo fmt --all -- --check` exit 0 and
  `cargo xtask test rvisor-bench gpu` exit 0 (57 + 7 + 8 passed); `cargo xtask check` was not run at that commit.
  At `8737470c` before command 20, the same two exit 0 (58 + 7 + 8 passed) and `cargo xtask check` exit 0.

| | command 18: stopped broker | command 19: `Terminate` | command 20: `Terminate`, added checks | command 21: stopped broker, added checks |
|---|---|---|---|---|
| fault injected after the start message (`fault_after_ms`) | 10,043 ms | 10,043 ms | 10,044 ms | 10,044 ms |
| read from storage by the destination by then (`fault_read_bytes`) | 968 MiB | 1,024 MiB | 974 MiB | 1,018 MiB |
| answer to `StartFromManifest` | `Error (-14)`, id 1: `GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))` |
| `fault_to_reply_ms` | 208,119 | 820 | 806 | 207,310 |
| `fault_to_exit_ms` | 208,129 | 830 | 817 | 207,320 |
| the warden's `resume failed after` (`fault_helper_failed_ms`) | 216,610 | 10,067 | 10,052 | 215,756 |
| `resume_longest_gap_ms` | 182,000 | 105 | 105 | 182,000 |
| `backing_read_bytes` | 4,103 MiB | 1,030 MiB | 977 MiB | 4,103 MiB |
| card before the destination / after its end | 0 MiB / 0 MiB | 0 MiB / 0 MiB | 0 MiB / 0 MiB | 0 MiB / 0 MiB |
| the row | passes | passes | passes | passes |
| exit status of the command | 0 | 0 | 0 | 0 |

- **Both rows pass on `fad319c8`, on both scoreboards.** A stopped broker: the start is answered with an `Error`
  208,119 ms and 207,310 ms after the
  fault, and the harness sees the warden's exit, with a success status,
  10 ms and
  10 ms after it has read the answer. `Terminate`:
  820 ms and 806 ms.
- **The two added checks did not change a verdict:** commands 20 and 21 pass as commands 19 and 18 do, with the
  checks' first form (`8737470c`). In both the warden exited by itself within its 30 s, so the harness did not
  kill it; the broker's reap raised no error. In command 21 the helper's failure line is
  215,756 ms into the resume, against
  10,044 ms from before the start was sent to the fault's stamp, and in command
  20 it is 10,052 ms against
  10,044 ms, so both wardens were running at that stamp whatever the check
  says. Neither comparison shows when the fault was delivered. The rows show that the
  checks do not fail a passing row, and nothing about the cases they are for. Those have one unit test
  (`a_warden_that_exited_before_the_fault_fails_the_recording`: a child that has exited fails the recording, and a
  killed child is reaped). A process that stays after the kill has no test.
- **Against the second chain** the times are of the same size (206,731 ms and
  206,810 ms to the answer under a stopped broker there,
  781 ms and 760 ms for
  `Terminate`). Two invocations a side on a shared virtual machine; no difference is read from them.
- **The warden's two timing lines.** At `fad319c8` a failed start writes `resume failed after` and the
  `resume read:` line after the `Error` frame has been sent, not before it. The fault mode looks for them after
  the warden's exit and all four invocations have both; a row without a fault whose start fails takes the warden's
  standard error when the `Error` arrives, for its error text, and could miss them. The kernel lead planned to
  move them back.
- **Limits.** 4 GiB only. `fad319c8` was not the last head either: the review of it on pull request 2174 found two
  further teardown paths (a forked child that can run after the abandon; a GPU descriptor held by an unread
  message on a Unix socket, closed after the sandbox's GPU owner is gone), and when this was written the kernel
  lead planned another commit on pull request 2291. None of these four invocations was built to reach those paths.

### A fourth chain: the checks as of `7cb83b6b`, and the next head of the stopped-broker series

Four more invocations the same day on the same machine and card, after the fault mode's two checks had taken the
form of `7cb83b6b` and the kernel swath had pushed `206c3414388f6b6c98a39d67f926adfc2f193fbe` to pull request
2291 (two commits on `fad319c8`: a forced kill ends every guest thread group before the abandon, and every release
of the sandbox's file system abandons the broker connection after its descriptor table is drained).

- **Commands, in this order,** each with `--columns warden --runs 1 --vram-sizes 4GiB` and `--json <file>`:

  22. `cargo xtask bench gpu-parity --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <fad319c8>/rvisor-warden`
  23. `--restore-fault stall-broker --restore-fault-after 10 --warden <fad319c8>/rvisor-warden`
  24. `--restore-fault stall-broker --restore-fault-after 10 --warden <206c3414>/rvisor-warden`
  25. `--restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <206c3414>/rvisor-warden`

  Between commands 23 and 24 ran four invocations of the clone mode of another branch, the checks of two other
  branches, a native probe on the card, and the build of `<206c3414>`.
- **Commits:** the scoreboard and broker of `89535f56` of this branch, whose source is that of `7cb83b6b` (the
  commit between changes this file only). `<206c3414>` was built as `<fad319c8>` was, in an extraction of its
  commit. The author compared the scoreboard's tree and the tree of `206c3414` on the host with their commits,
  blob by blob, before command 22, before command 24 and after command 25 (2,263 and 2,267 files, none different,
  none extra); the output of those comparisons is not in this file.
- **Toolchain, profile and machine:** as above. By the author's account, the same card, and no sampler, probe or
  debugger beside these invocations.
- **Checks at `89535f56`, same host, before command 22:** `cargo fmt --all -- --check` exit 0;
  `cargo xtask test rvisor-bench gpu` exit 0 (58 + 7 + 8 passed); `cargo xtask check` exit 0.

| | command 22: `Terminate`, `fad319c8` | command 23: stopped broker, `fad319c8` | command 24: stopped broker, `206c3414` | command 25: `Terminate`, `206c3414` |
|---|---|---|---|---|
| fault injected after the start message (`fault_after_ms`) | 10,044 ms | 10,044 ms | 10,044 ms | 10,045 ms |
| read from storage by the destination by then (`fault_read_bytes`) | 1,073 MiB | 983 MiB | 977 MiB | 1,006 MiB |
| answer to `StartFromManifest` | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))` | `Error (-14)`, id 1: `GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))` |
| `fault_to_reply_ms` | 789 | 207,797 | 207,739 | 776 |
| `fault_to_exit_ms` | 799 | 207,807 | 207,749 | 786 |
| the warden's `resume failed after` (`fault_helper_failed_ms`) | 10,057 | 216,265 | 216,197 | 10,061 |
| `resume_longest_gap_ms` | 104 | 182,000 | 182,001 | 105 |
| `backing_read_bytes` | 1,078 MiB | 4,103 MiB | 4,103 MiB | 1,011 MiB |
| card before the destination / after its end | 0 MiB / 0 MiB | 0 MiB / 0 MiB | 0 MiB / 0 MiB | 0 MiB / 0 MiB |
| the row | passes | passes | passes | passes |
| exit status of the command | 0 | 0 | 0 | 0 |

- **All four rows pass.** On `fad319c8` with the checks of `7cb83b6b` the verdicts and the sizes of the times are
  those of commands 18 to 21. On `206c3414` a stopped broker is answered
  207,739 ms after the fault and the warden's exit is seen
  10 ms after the answer was read; `Terminate` is
  answered in 776 ms.
- **In none of the four did either check fire,** and in none did the harness have to kill the warden. They show
  that the form of `7cb83b6b` does not fail a passing row. The cases the checks are for are still shown by the unit test
  alone.
- **Limits.** 4 GiB only, one invocation per cell. `206c3414` was not the last head: its review on pull request
  2291 asked for changes while these invocations ran (a process can still publish a runnable child after its
  parent was marked for the kill), and the kernel lead pushed `c752aa99` for it. None of these invocations was
  built to reach that path, or the two paths `206c3414` closes.

### What Is Decided vs Open

- **Checked on a card, not decided here: the bound by progress (pull request 2174, a draft when this was written).**
  The kernel swath wrote the bound and the cancellation before these runs. In the one pair run (commands 4 and 5),
  the base was cut at 180 s and the bound let the 40 GiB restore from storage complete, with
  312,417 ms of helper resume and a longest interval without progress of
  1,607 ms (1,707 ms kept,
  802 ms at 16 GiB). After that result the kernel lead kept the bound and its
  180 s default (issue 2138). One invocation each: a completion against a refusal, not a difference of times, and
  not the least time such a restore takes on this host.
- **Checked likewise: a `Terminate` sent 10 s (command 8: 30 s) after the start, before the harness had observed an answer, was answered
  with a cancellation.** Commands 1 and 8 were answered with an
  `Error` (`GPU resume cancelled`) 699 ms and 1,500 ms after
  the `Terminate`, with 978 MiB and 3,587 MiB read from storage by the destination before it; the base (command 2) answered `Ready` after 24,417 ms. On
  "answer first" the two invocations took 693 ms and
  690 ms. Three passing observations at 4 GiB in the first chain (commands 1, 9 and 11); whether the two wardens
  differ here is not established by them. The kernel lead states that on this path the answer follows the teardown
  on "answer first" too.
- **Checked on a card, at 4 GiB, twice: with the abandon call a stopped broker did not hold the warden** (the
  second chain: the row passes in both invocations on `6da54c28`, and fails on the base of the same scoreboard).
  On "answer first" alone the start is answered and the process ends with status 1. The row also passes three times on
  the successor `fad319c8` (commands 18 and 21 in the third chain, command 23 in the fourth) and once on its
  successor `206c3414` (command 24).
  The client-side call is pull request 2206, merged to `main` between the third and the fourth chain; the call
  site is pull request 2291, not on `main` when this was written and with a further head expected.
- **Open: 180 s as the value of the bound.** Nothing here varies it.
- **Open: what evicts a kept snapshot on this host** (the record above). The `bpftrace` script printed its attach
  line and no event; its output carries no start or end time of its own.

### Not Measured Here

- `stall-broker` on "progress bound"; `stall-broker` at 16 GiB or 40 GiB at this commit of the scoreboard; a broker
  stopped before the read starts or after it ends; a broker that is killed instead of stopped.
- `terminate` at 40 GiB on the base warden and on "answer first" at this commit of the scoreboard; the base warden
  at 40 GiB with the cache kept and at 16 GiB in this chain (the record above has both at other commits).
- With the abandon call: 16 GiB and 40 GiB; a `Terminate` with a grace followed by an escalation; a forced exit
  whose diagnostic cannot be written; a second guest process inside a broker call at the kill; and the head
  that follows `206c3414` on pull request 2291.
- The fault mode's two added checks in the cases they are for: a destination warden that has exited before the
  fault, and a warden or broker that does not die on `SIGKILL`. No command reached either case. The second has a
  unit test only for a wait that is too short for a child that does die
  (`a_child_not_reaped_in_time_stays_with_its_guard`).
- Repeats: every condition ran once, except three that ran twice on one scoreboard: `terminate` at 4 GiB on
  "answer first" (commands 9 and 11), and `stall-broker` and `terminate` at 4 GiB on "abandon" (commands 12 and 14,
  13 and 15). On `fad319c8` each ran once on each of three scoreboards (commands 18, 21 and 23; 19, 20 and 22), and
  on `206c3414` each ran once.
- The native and `runsc` columns: the fault mode has none, and the four invocations without a fault did not select
  them. Another machine, a second card, MIG, arm64, bare metal.
- Runs of an earlier, unpushed version of the fault mode are on issue 2138 as claims and are not part of this record.

8 whole-number values of passing rows in this section come from a value that the scoreboard's text output
prints as `.5`, so the rounding cannot be redone from the raw output below (a failed row has its values there).
Their values in the `--json` file of the command, by the author's account (the files are not in this record):

| command | metric | value in the `--json` file | as written here |
|---|---|---|---|
| 1 | `fault_after_ms` | 10043.546761 | 10,044 |
| 1 | `fault_to_exit_ms` | 709.540123 | 710 |
| 5 | `live_restore_to_ready_ms` | 311276.466034 | 311,276 |
| 6 | `live_interruption_ms` | 100083.477149 | 100,083 |
| 7 | `live_restore_to_ready_ms` | 127337.48087799999 | 127,337 |
| 14 | `fault_to_reply_ms` | 206809.52351199999 | 206,810 |
| 20 | `backing_read_bytes` | 1024966656 | 977 MiB |
| 24 | `fault_to_reply_ms` | 207738.512298 | 207,739 |

<details>
<summary>Raw output of the eleven invocations in the order they ran, verbatim except that build-progress lines are left out and absolute paths are replaced by `<checkout>`, `<out>`, `<bound>` and `<answer>`; after each failed invocation, the values of its row in the `--json` file (click to expand)</summary>

```text
######## i1-4g-terminate-fix
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <bound>/rvisor-warden --json <out>/i1-4g-terminate-fix.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <bound>/rvisor-warden --json <out>/i1-4g-terminate-fix.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11806.5 stop_to_durable_ms=13266.7
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11806.5 [11806.5 .. 11806.5] (n=1) |
| **score** stop_to_durable_ms | 13266.7 [13266.7 .. 13266.7] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11832.3 [11832.3 .. 11832.3] (n=1) |
| live_request_to_durable_ms | 17400.8 [17400.8 .. 17400.8] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 9117.1 [9117.1 .. 9117.1] (n=1) |
| resume_longest_gap_ms | 104.0 [104.0 .. 104.0] (n=1) |
| fault_after_ms | 10043.5 [10043.5 .. 10043.5] (n=1) |
| fault_read_bytes | 978.4 MiB [978.4 MiB .. 978.4 MiB] (n=1) |
| fault_to_reply_ms | 699.4 [699.4 .. 699.4] (n=1) |
| fault_to_exit_ms | 709.5 [709.5 .. 709.5] (n=1) |
| fault_helper_failed_ms | 10054.0 [10054.0 .. 10054.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 797 [797 .. 797] (n=1) |
| stop_durable_listing_ms | 10.1 [10.1 .. 10.1] (n=1) |
| backing_page_in_calls | 113996 [113996 .. 113996] (n=1) |
| backing_pages_faulted | 251388 [251388 .. 251388] (n=1) |
| backing_blob_reads | 3982 [3982 .. 3982] (n=1) |
| backing_read_bytes | 982.0 MiB [982.0 MiB .. 982.0 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10104.0 MiB [10104.0 MiB .. 10104.0 MiB] (n=1) |
| source_pss_bytes | 4785.6 MiB [4785.6 MiB .. 4785.6 MiB] (n=1) |
exit=0

######## i2-4g-terminate-base
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --json <out>/i2-4g-terminate-base.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --json <out>/i2-4g-terminate-base.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Ready))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11694.7 stop_to_durable_ms=13526.5 ERROR: unexpected StartFromManifest answer after Terminate: id 1, Ready
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | failed (see raw rows) |
| **score** stop_to_durable_ms | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |

failed repeats:
- warden 4 GiB run 0: unexpected StartFromManifest answer after Terminate: id 1, Ready
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1
######## i2-4g-terminate-base: the values of this failed row in its --json file (rows[0].values)
backing_blob_reads=16499
backing_page_in_calls=127537
backing_pages_faulted=1050662
backing_read_bytes=4303511552
cache_dropped_bytes=8629027399
device_bytes=4294967296
fault_after_ms=10043.491541
fault_device_used_before_bytes=0
fault_device_used_bytes=0
fault_read_bytes=1060032512
fault_to_exit_ms=25807.713182
fault_to_reply_ms=24417.399198
live_interruption_ms=11694.730345
live_ops_before_durable=3
live_request_to_ack_ms=11728.397056
live_request_to_durable_ms=16856.156928
live_snapshot_bytes=4324032099
source_peak_rss_bytes=10594045952
source_pss_bytes=5017875456
stop_durable_listing_ms=15.766689
stop_request_to_ack_ms=9072.911616
stop_snapshot_bytes=4324040291
stop_snapshot_files=798
stop_to_durable_ms=13526.51904

######## i0-4g-stall-base
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --json <out>/i0-4g-stall-base.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --json <out>/i0-4g-stall-base.json`
gpu-parity StallBroker StartFromManifest reply: Err("read control header failed: Resource temporarily unavailable (os error 11) (stderr: rvisor-warden: GPU checkpoint resume failed after 182000 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=127505 pages_faulted=1050428 blob_reads=16467 bytes_read=4302553088 zero_faults=111038 warm_cache_hits=0)")
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11511.7 stop_to_durable_ms=14201.3 ERROR: read control header failed: Resource temporarily unavailable (os error 11) (stderr: rvisor-warden: GPU checkpoint resume failed after 182000 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=127505 pages_faulted=1050428 blob_reads=16467 bytes_read=4302553088 zero_faults=111038 warm_cache_hits=0); warden did not exit within 30s
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: stall-broker after 10 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | failed (see raw rows) |
| **score** stop_to_durable_ms | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |

failed repeats:
- warden 4 GiB run 0: read control header failed: Resource temporarily unavailable (os error 11) (stderr: rvisor-warden: GPU checkpoint resume failed after 182000 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=127505 pages_faulted=1050428 blob_reads=16467 bytes_read=4302553088 zero_faults=111038 warm_cache_hits=0); warden did not exit within 30s
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1
######## i0-4g-stall-base: the values of this failed row in its --json file (rows[0].values)
backing_blob_reads=16467
backing_page_in_calls=127505
backing_pages_faulted=1050428
backing_read_bytes=4302553088
cache_dropped_bytes=8629027399
device_bytes=4294967296
fault_after_ms=10061.74517
fault_device_used_before_bytes=0
fault_device_used_bytes=0
fault_helper_failed_ms=182000
fault_read_bytes=1056624640
live_interruption_ms=11511.65578
live_ops_before_durable=3
live_request_to_ack_ms=11546.023424
live_request_to_durable_ms=16492.251136
live_snapshot_bytes=4324032099
source_peak_rss_bytes=10597392384
source_pss_bytes=5018174464
stop_durable_listing_ms=10.477709
stop_request_to_ack_ms=9461.253376
stop_snapshot_bytes=4324040291
stop_snapshot_files=795
stop_to_durable_ms=14201.25824

######## i3-40g-cold-base
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 40GiB --json <out>/i3-40g-cold-base.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 40GiB --json <out>/i3-40g-cold-base.json`
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=96933.4 stop_to_durable_ms=98845.5 ERROR: StartFromManifest failed (-14): GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) (stderr: rvisor-warden: GPU checkpoint resume failed after 180005 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=203567 pages_faulted=5983868 blob_reads=93552 bytes_read=24509923328 zero_faults=110014 warm_cache_hits=0 | rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)))
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | failed (see raw rows) |
| **score** stop_to_durable_ms | failed (see raw rows) |
| **score** restore_to_ready_ms | failed (see raw rows) |
| **score** restore_to_verified_ms | failed (see raw rows) |

failed repeats:
- warden 40 GiB run 0: StartFromManifest failed (-14): GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) (stderr: rvisor-warden: GPU checkpoint resume failed after 180005 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=203567 pages_faulted=5983868 blob_reads=93552 bytes_read=24509923328 zero_faults=110014 warm_cache_hits=0 | rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)))
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1
######## i3-40g-cold-base: the values of this failed row in its --json file (rows[0].values)
cache_dropped_bytes=85939058973
device_bytes=42949672960
live_interruption_ms=96933.360109
live_ops_before_durable=1
live_request_to_ack_ms=96933.057024
live_request_to_durable_ms=104821.156096
live_snapshot_bytes=42979047886
source_peak_rss_bytes=97140637696
source_pss_bytes=48284668928
stop_durable_listing_ms=78.601942
stop_request_to_ack_ms=80646.625024
stop_snapshot_bytes=42979056078
stop_snapshot_files=5466
stop_to_durable_ms=98845.507328

######## i4-40g-cold-fix
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 40GiB --warden <bound>/rvisor-warden --json <out>/i4-40g-cold-fix.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 40GiB --warden <bound>/rvisor-warden --json <out>/i4-40g-cold-fix.json`
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=98584.1 stop_to_durable_ms=100577.1 restore_to_ready_ms=312503.6 restore_to_verified_ms=363790.8
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 98584.1 [98584.1 .. 98584.1] (n=1) |
| **score** stop_to_durable_ms | 100577.1 [100577.1 .. 100577.1] (n=1) |
| **score** restore_to_ready_ms | 312503.6 [312503.6 .. 312503.6] (n=1) |
| **score** restore_to_verified_ms | 363790.8 [363790.8 .. 363790.8] (n=1) |
| live_request_to_ack_ms | 98586.3 [98586.3 .. 98586.3] (n=1) |
| live_request_to_durable_ms | 105813.7 [105813.7 .. 105813.7] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 82967.1 [82967.1 .. 82967.1] (n=1) |
| restore_to_first_op_ms | 312503.8 [312503.8 .. 312503.8] (n=1) |
| source_full_check_ms | 52892.8 [52892.8 .. 52892.8] (n=1) |
| restore_full_check_ms | 51287.0 [51287.0 .. 51287.0] (n=1) |
| live_restore_to_ready_ms | 311276.5 [311276.5 .. 311276.5] (n=1) |
| live_restore_to_verified_ms | 362391.2 [362391.2 .. 362391.2] (n=1) |
| restore_message_to_ready_ms | 312481.6 [312481.6 .. 312481.6] (n=1) |
| helper_resume_ms | 312417.0 [312417.0 .. 312417.0] (n=1) |
| resume_longest_gap_ms | 1607.0 [1607.0 .. 1607.0] (n=1) |
| device_bytes | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) |
| live_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_files | 5466 [5466 .. 5466] (n=1) |
| stop_durable_listing_ms | 75.9 [75.9 .. 75.9] (n=1) |
| restore_disk_read_bytes | 40975.9 MiB [40975.9 MiB .. 40975.9 MiB] (n=1) |
| live_restore_disk_read_bytes | 40975.9 MiB [40975.9 MiB .. 40975.9 MiB] (n=1) |
| restore_read_calls | 164555 [164555 .. 164555] (n=1) |
| restore_read_call_bytes | 40990.6 MiB [40990.6 MiB .. 40990.6 MiB] (n=1) |
| backing_page_in_calls | 274992 [274992 .. 274992] (n=1) |
| backing_pages_faulted | 10487811 [10487811 .. 10487811] (n=1) |
| backing_blob_reads | 163954 [163954 .. 163954] (n=1) |
| backing_read_bytes | 40968.0 MiB [40968.0 MiB .. 40968.0 MiB] (n=1) |
| cache_dropped_bytes | 81957.9 MiB [81957.9 MiB .. 81957.9 MiB] (n=1) |
| source_peak_rss_bytes | 92639.2 MiB [92639.2 MiB .. 92639.2 MiB] (n=1) |
| restore_peak_rss_bytes | 82659.7 MiB [82659.7 MiB .. 82659.7 MiB] (n=1) |
| source_pss_bytes | 46047.6 MiB [46047.6 MiB .. 46047.6 MiB] (n=1) |
| restore_pss_bytes | 41183.3 MiB [41183.3 MiB .. 41183.3 MiB] (n=1) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 2.2 [2.2 .. 2.2] (n=1) |
exit=0

######## i5-40g-warm-fix
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 40GiB --keep-cache --warden <bound>/rvisor-warden --json <out>/i5-40g-warm-fix.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 40GiB --keep-cache --warden <bound>/rvisor-warden --json <out>/i5-40g-warm-fix.json`
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=100083.5 stop_to_durable_ms=99267.7 restore_to_ready_ms=57976.7 restore_to_verified_ms=110394.9
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 100083.5 [100083.5 .. 100083.5] (n=1) |
| **score** stop_to_durable_ms | 99267.7 [99267.7 .. 99267.7] (n=1) |
| **score** restore_to_ready_ms | 57976.7 [57976.7 .. 57976.7] (n=1) |
| **score** restore_to_verified_ms | 110394.9 [110394.9 .. 110394.9] (n=1) |
| live_request_to_ack_ms | 100083.3 [100083.3 .. 100083.3] (n=1) |
| live_request_to_durable_ms | 107453.3 [107453.3 .. 107453.3] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 81696.8 [81696.8 .. 81696.8] (n=1) |
| restore_to_first_op_ms | 58113.1 [58113.1 .. 58113.1] (n=1) |
| source_full_check_ms | 51309.0 [51309.0 .. 51309.0] (n=1) |
| restore_full_check_ms | 52281.8 [52281.8 .. 52281.8] (n=1) |
| live_restore_to_ready_ms | 56331.0 [56331.0 .. 56331.0] (n=1) |
| live_restore_to_verified_ms | 107685.6 [107685.6 .. 107685.6] (n=1) |
| restore_message_to_ready_ms | 57954.3 [57954.3 .. 57954.3] (n=1) |
| helper_resume_ms | 57924.0 [57924.0 .. 57924.0] (n=1) |
| resume_longest_gap_ms | 1707.0 [1707.0 .. 1707.0] (n=1) |
| device_bytes | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) |
| live_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_files | 5466 [5466 .. 5466] (n=1) |
| stop_durable_listing_ms | 78.3 [78.3 .. 78.3] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 164552 [164552 .. 164552] (n=1) |
| restore_read_call_bytes | 40990.5 MiB [40990.5 MiB .. 40990.5 MiB] (n=1) |
| backing_page_in_calls | 274995 [274995 .. 274995] (n=1) |
| backing_pages_faulted | 10487910 [10487910 .. 10487910] (n=1) |
| backing_blob_reads | 163956 [163956 .. 163956] (n=1) |
| backing_read_bytes | 40968.4 MiB [40968.4 MiB .. 40968.4 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 92638.4 MiB [92638.4 MiB .. 92638.4 MiB] (n=1) |
| restore_peak_rss_bytes | 82661.2 MiB [82661.2 MiB .. 82661.2 MiB] (n=1) |
| source_pss_bytes | 46047.5 MiB [46047.5 MiB .. 46047.5 MiB] (n=1) |
| restore_pss_bytes | 41183.2 MiB [41183.2 MiB .. 41183.2 MiB] (n=1) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.9 [0.9 .. 0.9] (n=1) |
exit=0

######## i6-16g-cold-fix
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 16GiB --warden <bound>/rvisor-warden --json <out>/i6-16g-cold-fix.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 16GiB --warden <bound>/rvisor-warden --json <out>/i6-16g-cold-fix.json`
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=40291.6 stop_to_durable_ms=51138.4 restore_to_ready_ms=125929.1 restore_to_verified_ms=146513.9
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 40291.6 [40291.6 .. 40291.6] (n=1) |
| **score** stop_to_durable_ms | 51138.4 [51138.4 .. 51138.4] (n=1) |
| **score** restore_to_ready_ms | 125929.1 [125929.1 .. 125929.1] (n=1) |
| **score** restore_to_verified_ms | 146513.9 [146513.9 .. 146513.9] (n=1) |
| live_request_to_ack_ms | 40291.3 [40291.3 .. 40291.3] (n=1) |
| live_request_to_durable_ms | 48051.3 [48051.3 .. 48051.3] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 35775.5 [35775.5 .. 35775.5] (n=1) |
| restore_to_first_op_ms | 125929.2 [125929.2 .. 125929.2] (n=1) |
| source_full_check_ms | 20518.0 [20518.0 .. 20518.0] (n=1) |
| restore_full_check_ms | 20584.7 [20584.7 .. 20584.7] (n=1) |
| live_restore_to_ready_ms | 127337.5 [127337.5 .. 127337.5] (n=1) |
| live_restore_to_verified_ms | 148381.2 [148381.2 .. 148381.2] (n=1) |
| restore_message_to_ready_ms | 125906.9 [125906.9 .. 125906.9] (n=1) |
| helper_resume_ms | 125843.0 [125843.0 .. 125843.0] (n=1) |
| resume_longest_gap_ms | 802.0 [802.0 .. 802.0] (n=1) |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_files | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms | 33.7 [33.7 .. 33.7] (n=1) |
| restore_disk_read_bytes | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| live_restore_disk_read_bytes | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| restore_read_calls | 66220 [66220 .. 66220] (n=1) |
| restore_read_call_bytes | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls | 176688 [176688 .. 176688] (n=1) |
| backing_pages_faulted | 4196355 [4196355 .. 4196355] (n=1) |
| backing_blob_reads | 65650 [65650 .. 65650] (n=1) |
| backing_read_bytes | 16392.0 MiB [16392.0 MiB .. 16392.0 MiB] (n=1) |
| cache_dropped_bytes | 32805.5 MiB [32805.5 MiB .. 32805.5 MiB] (n=1) |
| source_peak_rss_bytes | 38102.6 MiB [38102.6 MiB .. 38102.6 MiB] (n=1) |
| restore_peak_rss_bytes | 33456.7 MiB [33456.7 MiB .. 33456.7 MiB] (n=1) |
| source_pss_bytes | 18787.0 MiB [18787.0 MiB .. 18787.0 MiB] (n=1) |
| restore_pss_bytes | 16557.3 MiB [16557.3 MiB .. 16557.3 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 6.3 [6.3 .. 6.3] (n=1) |
exit=0

######## i7-40g-terminate-fix
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 40GiB --restore-fault terminate --restore-fault-after 30 --restore-fault-reply-within 5 --warden <bound>/rvisor-warden --json <out>/i7-40g-terminate-fix.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 40GiB --restore-fault terminate --restore-fault-after 30 --restore-fault-reply-within 5 --warden <bound>/rvisor-warden --json <out>/i7-40g-terminate-fix.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=96951.6 stop_to_durable_ms=100574.5
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 30 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 96951.6 [96951.6 .. 96951.6] (n=1) |
| **score** stop_to_durable_ms | 100574.5 [100574.5 .. 100574.5] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 96949.7 [96949.7 .. 96949.7] (n=1) |
| live_request_to_durable_ms | 104755.5 [104755.5 .. 104755.5] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 83194.0 [83194.0 .. 83194.0] (n=1) |
| resume_longest_gap_ms | 105.0 [105.0 .. 105.0] (n=1) |
| fault_after_ms | 30044.1 [30044.1 .. 30044.1] (n=1) |
| fault_read_bytes | 3587.0 MiB [3587.0 MiB .. 3587.0 MiB] (n=1) |
| fault_to_reply_ms | 1500.3 [1500.3 .. 1500.3] (n=1) |
| fault_to_exit_ms | 1510.4 [1510.4 .. 1510.4] (n=1) |
| fault_helper_failed_ms | 30044.0 [30044.0 .. 30044.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) |
| live_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_files | 5466 [5466 .. 5466] (n=1) |
| stop_durable_listing_ms | 79.5 [79.5 .. 79.5] (n=1) |
| backing_page_in_calls | 124426 [124426 .. 124426] (n=1) |
| backing_pages_faulted | 918844 [918844 .. 918844] (n=1) |
| backing_blob_reads | 14411 [14411 .. 14411] (n=1) |
| backing_read_bytes | 3589.2 MiB [3589.2 MiB .. 3589.2 MiB] (n=1) |
| cache_dropped_bytes | 81957.9 MiB [81957.9 MiB .. 81957.9 MiB] (n=1) |
| source_peak_rss_bytes | 92638.6 MiB [92638.6 MiB .. 92638.6 MiB] (n=1) |
| source_pss_bytes | 46047.5 MiB [46047.5 MiB .. 46047.5 MiB] (n=1) |
exit=0

######## j1-4g-terminate-6bd7
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <answer>/rvisor-warden --json <out>/j1-4g-terminate-6bd7.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <answer>/rvisor-warden --json <out>/j1-4g-terminate-6bd7.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11716.5 stop_to_durable_ms=13170.2
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11716.5 [11716.5 .. 11716.5] (n=1) |
| **score** stop_to_durable_ms | 13170.2 [13170.2 .. 13170.2] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11753.4 [11753.4 .. 11753.4] (n=1) |
| live_request_to_durable_ms | 16014.0 [16014.0 .. 16014.0] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 8888.0 [8888.0 .. 8888.0] (n=1) |
| resume_longest_gap_ms | 105.0 [105.0 .. 105.0] (n=1) |
| fault_after_ms | 10042.9 [10042.9 .. 10042.9] (n=1) |
| fault_read_bytes | 1026.7 MiB [1026.7 MiB .. 1026.7 MiB] (n=1) |
| fault_to_reply_ms | 692.7 [692.7 .. 692.7] (n=1) |
| fault_to_exit_ms | 702.9 [702.9 .. 702.9] (n=1) |
| fault_helper_failed_ms | 10054.0 [10054.0 .. 10054.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 799 [799 .. 799] (n=1) |
| stop_durable_listing_ms | 9.8 [9.8 .. 9.8] (n=1) |
| backing_page_in_calls | 114192 [114192 .. 114192] (n=1) |
| backing_pages_faulted | 263932 [263932 .. 263932] (n=1) |
| backing_blob_reads | 4178 [4178 .. 4178] (n=1) |
| backing_read_bytes | 1031.0 MiB [1031.0 MiB .. 1031.0 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10104.8 MiB [10104.8 MiB .. 10104.8 MiB] (n=1) |
| source_pss_bytes | 4785.8 MiB [4785.8 MiB .. 4785.8 MiB] (n=1) |
exit=0

######## j2-4g-stall-6bd7
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <answer>/rvisor-warden --json <out>/j2-4g-stall-6bd7.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <answer>/rvisor-warden --json <out>/j2-4g-stall-6bd7.json`
gpu-parity StallBroker StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11193.8 stop_to_durable_ms=13565.9 ERROR: warden exited with exit status: 1: rvisor-warden: GPU checkpoint resume failed after 215952 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=127505 pages_faulted=1050428 blob_reads=16467 bytes_read=4302553088 zero_faults=111038 warm_cache_hits=0 longest_gap_ms=182000 | rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) | rvisor-warden: GPU restore teardown still blocked 5s after start failure
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: stall-broker after 10 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | failed (see raw rows) |
| **score** stop_to_durable_ms | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |

failed repeats:
- warden 4 GiB run 0: warden exited with exit status: 1: rvisor-warden: GPU checkpoint resume failed after 215952 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=127505 pages_faulted=1050428 blob_reads=16467 bytes_read=4302553088 zero_faults=111038 warm_cache_hits=0 longest_gap_ms=182000 | rvisor-warden: start from manifest failed: GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110)) | rvisor-warden: GPU restore teardown still blocked 5s after start failure
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1
######## j2-4g-stall-6bd7: the values of this failed row in its --json file (rows[0].values)
backing_blob_reads=16467
backing_page_in_calls=127505
backing_pages_faulted=1050428
backing_read_bytes=4302553088
cache_dropped_bytes=8629027399
device_bytes=4294967296
fault_after_ms=10044.23901
fault_device_used_before_bytes=0
fault_device_used_bytes=0
fault_helper_failed_ms=215952
fault_read_bytes=1056100352
fault_to_exit_ms=213177.577712
fault_to_reply_ms=207969.81798999998
live_interruption_ms=11193.84822
live_ops_before_durable=3
live_request_to_ack_ms=11227.439616
live_request_to_durable_ms=16347.762432
live_snapshot_bytes=4324032099
resume_longest_gap_ms=182000
source_peak_rss_bytes=10596827136
source_pss_bytes=5018159104
stop_durable_listing_ms=10.046481
stop_request_to_ack_ms=9076.915968
stop_snapshot_bytes=4324040291
stop_snapshot_files=799
stop_to_durable_ms=13565.9136

######## j3-4g-terminate-6bd7-b
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <answer>/rvisor-warden --json <out>/j3-4g-terminate-6bd7-b.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <answer>/rvisor-warden --json <out>/j3-4g-terminate-6bd7-b.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11160.7 stop_to_durable_ms=13248.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11160.7 [11160.7 .. 11160.7] (n=1) |
| **score** stop_to_durable_ms | 13248.6 [13248.6 .. 13248.6] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11183.5 [11183.5 .. 11183.5] (n=1) |
| live_request_to_durable_ms | 16086.1 [16086.1 .. 16086.1] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 8898.3 [8898.3 .. 8898.3] (n=1) |
| resume_longest_gap_ms | 104.0 [104.0 .. 104.0] (n=1) |
| fault_after_ms | 10044.2 [10044.2 .. 10044.2] (n=1) |
| fault_read_bytes | 998.9 MiB [998.9 MiB .. 998.9 MiB] (n=1) |
| fault_to_reply_ms | 690.0 [690.0 .. 690.0] (n=1) |
| fault_to_exit_ms | 700.2 [700.2 .. 700.2] (n=1) |
| fault_helper_failed_ms | 10059.0 [10059.0 .. 10059.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 796 [796 .. 796] (n=1) |
| stop_durable_listing_ms | 10.0 [10.0 .. 10.0] (n=1) |
| backing_page_in_calls | 114084 [114084 .. 114084] (n=1) |
| backing_pages_faulted | 256956 [256956 .. 256956] (n=1) |
| backing_blob_reads | 4069 [4069 .. 4069] (n=1) |
| backing_read_bytes | 1003.7 MiB [1003.7 MiB .. 1003.7 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10108.2 MiB [10108.2 MiB .. 10108.2 MiB] (n=1) |
| source_pss_bytes | 4785.5 MiB [4785.5 MiB .. 4785.5 MiB] (n=1) |
exit=0
```

</details>

<details>
<summary>Raw output of the six invocations of the second chain, in the order they ran, with the same omissions and replacements and `<abandon>` for the third warden's directory; then the output of its checks and of the warden's build (click to expand)</summary>

```text
######## k1-4g-stall-6da54c28
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <abandon>/rvisor-warden --json <out>/k1-4g-stall-6da54c28.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <abandon>/rvisor-warden --json <out>/k1-4g-stall-6da54c28.json`
gpu-parity StallBroker StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11585.0 stop_to_durable_ms=13485.3
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: stall-broker after 10 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11585.0 [11585.0 .. 11585.0] (n=1) |
| **score** stop_to_durable_ms | 13485.3 [13485.3 .. 13485.3] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11609.6 [11609.6 .. 11609.6] (n=1) |
| live_request_to_durable_ms | 16509.0 [16509.0 .. 16509.0] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 9073.4 [9073.4 .. 9073.4] (n=1) |
| resume_longest_gap_ms | 182000.0 [182000.0 .. 182000.0] (n=1) |
| fault_after_ms | 10043.8 [10043.8 .. 10043.8] (n=1) |
| fault_read_bytes | 1006.2 MiB [1006.2 MiB .. 1006.2 MiB] (n=1) |
| fault_to_reply_ms | 206730.6 [206730.6 .. 206730.6] (n=1) |
| fault_to_exit_ms | 206750.9 [206750.9 .. 206750.9] (n=1) |
| fault_helper_failed_ms | 215183.0 [215183.0 .. 215183.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 798 [798 .. 798] (n=1) |
| stop_durable_listing_ms | 10.4 [10.4 .. 10.4] (n=1) |
| backing_page_in_calls | 127505 [127505 .. 127505] (n=1) |
| backing_pages_faulted | 1050428 [1050428 .. 1050428] (n=1) |
| backing_blob_reads | 16467 [16467 .. 16467] (n=1) |
| backing_read_bytes | 4103.2 MiB [4103.2 MiB .. 4103.2 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10105.8 MiB [10105.8 MiB .. 10105.8 MiB] (n=1) |
| source_pss_bytes | 4785.8 MiB [4785.8 MiB .. 4785.8 MiB] (n=1) |
exit=0

######## k2-4g-terminate-6da54c28
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <abandon>/rvisor-warden --json <out>/k2-4g-terminate-6da54c28.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <abandon>/rvisor-warden --json <out>/k2-4g-terminate-6da54c28.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11992.8 stop_to_durable_ms=14232.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11992.8 [11992.8 .. 11992.8] (n=1) |
| **score** stop_to_durable_ms | 14232.6 [14232.6 .. 14232.6] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 12028.0 [12028.0 .. 12028.0] (n=1) |
| live_request_to_durable_ms | 17004.0 [17004.0 .. 17004.0] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 10017.7 [10017.7 .. 10017.7] (n=1) |
| resume_longest_gap_ms | 105.0 [105.0 .. 105.0] (n=1) |
| fault_after_ms | 10043.8 [10043.8 .. 10043.8] (n=1) |
| fault_read_bytes | 1015.7 MiB [1015.7 MiB .. 1015.7 MiB] (n=1) |
| fault_to_reply_ms | 780.6 [780.6 .. 780.6] (n=1) |
| fault_to_exit_ms | 790.8 [790.8 .. 790.8] (n=1) |
| fault_helper_failed_ms | 10048.0 [10048.0 .. 10048.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 798 [798 .. 798] (n=1) |
| stop_durable_listing_ms | 13.0 [13.0 .. 13.0] (n=1) |
| backing_page_in_calls | 114145 [114145 .. 114145] (n=1) |
| backing_pages_faulted | 260860 [260860 .. 260860] (n=1) |
| backing_blob_reads | 4130 [4130 .. 4130] (n=1) |
| backing_read_bytes | 1019.0 MiB [1019.0 MiB .. 1019.0 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10107.2 MiB [10107.2 MiB .. 10107.2 MiB] (n=1) |
| source_pss_bytes | 4785.9 MiB [4785.9 MiB .. 4785.9 MiB] (n=1) |
exit=0

######## k3-4g-stall-6da54c28-b
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <abandon>/rvisor-warden --json <out>/k3-4g-stall-6da54c28-b.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <abandon>/rvisor-warden --json <out>/k3-4g-stall-6da54c28-b.json`
gpu-parity StallBroker StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11236.9 stop_to_durable_ms=13330.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: stall-broker after 10 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11236.9 [11236.9 .. 11236.9] (n=1) |
| **score** stop_to_durable_ms | 13330.0 [13330.0 .. 13330.0] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11272.7 [11272.7 .. 11272.7] (n=1) |
| live_request_to_durable_ms | 16540.4 [16540.4 .. 16540.4] (n=1) |
| live_ops_before_durable | 4 [4 .. 4] (n=1) |
| stop_request_to_ack_ms | 8905.1 [8905.1 .. 8905.1] (n=1) |
| resume_longest_gap_ms | 182000.0 [182000.0 .. 182000.0] (n=1) |
| fault_after_ms | 10044.2 [10044.2 .. 10044.2] (n=1) |
| fault_read_bytes | 1017.4 MiB [1017.4 MiB .. 1017.4 MiB] (n=1) |
| fault_to_reply_ms | 206809.5 [206809.5 .. 206809.5] (n=1) |
| fault_to_exit_ms | 206819.7 [206819.7 .. 206819.7] (n=1) |
| fault_helper_failed_ms | 215244.0 [215244.0 .. 215244.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 796 [796 .. 796] (n=1) |
| stop_durable_listing_ms | 10.0 [10.0 .. 10.0] (n=1) |
| backing_page_in_calls | 127505 [127505 .. 127505] (n=1) |
| backing_pages_faulted | 1050428 [1050428 .. 1050428] (n=1) |
| backing_blob_reads | 16467 [16467 .. 16467] (n=1) |
| backing_read_bytes | 4103.2 MiB [4103.2 MiB .. 4103.2 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10106.9 MiB [10106.9 MiB .. 10106.9 MiB] (n=1) |
| source_pss_bytes | 4786.3 MiB [4786.3 MiB .. 4786.3 MiB] (n=1) |
exit=0

######## k4-4g-terminate-6da54c28-b
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <abandon>/rvisor-warden --json <out>/k4-4g-terminate-6da54c28-b.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <abandon>/rvisor-warden --json <out>/k4-4g-terminate-6da54c28-b.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11858.1 stop_to_durable_ms=13623.9
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11858.1 [11858.1 .. 11858.1] (n=1) |
| **score** stop_to_durable_ms | 13623.9 [13623.9 .. 13623.9] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11894.2 [11894.2 .. 11894.2] (n=1) |
| live_request_to_durable_ms | 16813.0 [16813.0 .. 16813.0] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 9459.2 [9459.2 .. 9459.2] (n=1) |
| resume_longest_gap_ms | 105.0 [105.0 .. 105.0] (n=1) |
| fault_after_ms | 10043.4 [10043.4 .. 10043.4] (n=1) |
| fault_read_bytes | 1017.7 MiB [1017.7 MiB .. 1017.7 MiB] (n=1) |
| fault_to_reply_ms | 759.6 [759.6 .. 759.6] (n=1) |
| fault_to_exit_ms | 769.8 [769.8 .. 769.8] (n=1) |
| fault_helper_failed_ms | 10050.0 [10050.0 .. 10050.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 797 [797 .. 797] (n=1) |
| stop_durable_listing_ms | 12.2 [12.2 .. 12.2] (n=1) |
| backing_page_in_calls | 114152 [114152 .. 114152] (n=1) |
| backing_pages_faulted | 261308 [261308 .. 261308] (n=1) |
| backing_blob_reads | 4137 [4137 .. 4137] (n=1) |
| backing_read_bytes | 1020.7 MiB [1020.7 MiB .. 1020.7 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10107.0 MiB [10107.0 MiB .. 10107.0 MiB] (n=1) |
| source_pss_bytes | 4785.7 MiB [4785.7 MiB .. 4785.7 MiB] (n=1) |
exit=0

######## k5-4g-terminate-base
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --json <out>/k5-4g-terminate-base.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --json <out>/k5-4g-terminate-base.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Ready))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11305.4 stop_to_durable_ms=13513.8 ERROR: unexpected StartFromManifest answer after Terminate: id 1, Ready
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | failed (see raw rows) |
| **score** stop_to_durable_ms | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |

failed repeats:
- warden 4 GiB run 0: unexpected StartFromManifest answer after Terminate: id 1, Ready
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1
######## k5-4g-terminate-base: the values of this failed row in its --json file (rows[0].values)
backing_blob_reads=16499
backing_page_in_calls=127537
backing_pages_faulted=1050662
backing_read_bytes=4303511552
cache_dropped_bytes=8629027399
device_bytes=4294967296
fault_after_ms=10054.603417999999
fault_device_used_before_bytes=0
fault_device_used_bytes=0
fault_read_bytes=1064226816
fault_to_exit_ms=25602.408930999998
fault_to_reply_ms=24262.952778
live_interruption_ms=11305.370551
live_ops_before_durable=3
live_request_to_ack_ms=11340.076032
live_request_to_durable_ms=16254.972672
live_snapshot_bytes=4324032099
source_peak_rss_bytes=10599665664
source_pss_bytes=5018658816
stop_durable_listing_ms=10.710898
stop_request_to_ack_ms=9344.775936
stop_snapshot_bytes=4324040291
stop_snapshot_files=798
stop_to_durable_ms=13513.8368

######## k6-4g-stall-base
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --json <out>/k6-4g-stall-base.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --json <out>/k6-4g-stall-base.json`
gpu-parity StallBroker StartFromManifest reply: Err("read control header failed: Resource temporarily unavailable (os error 11) (stderr: rvisor-warden: GPU checkpoint resume failed after 182000 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=127505 pages_faulted=1050428 blob_reads=16467 bytes_read=4302553088 zero_faults=111038 warm_cache_hits=0)")
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11840.2 stop_to_durable_ms=13549.4 ERROR: read control header failed: Resource temporarily unavailable (os error 11) (stderr: rvisor-warden: GPU checkpoint resume failed after 182000 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=127505 pages_faulted=1050428 blob_reads=16467 bytes_read=4302553088 zero_faults=111038 warm_cache_hits=0); warden did not exit within 30s
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: stall-broker after 10 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | failed (see raw rows) |
| **score** stop_to_durable_ms | failed (see raw rows) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |

failed repeats:
- warden 4 GiB run 0: read control header failed: Resource temporarily unavailable (os error 11) (stderr: rvisor-warden: GPU checkpoint resume failed after 182000 ms | rvisor-warden: GPU checkpoint resume read: backend=Auto page_in_calls=127505 pages_faulted=1050428 blob_reads=16467 bytes_read=4302553088 zero_faults=111038 warm_cache_hits=0); warden did not exit within 30s
xtask error: `cargo xtask bench (--release)` failed (exit status: 1)
exit=1
######## k6-4g-stall-base: the values of this failed row in its --json file (rows[0].values)
backing_blob_reads=16467
backing_page_in_calls=127505
backing_pages_faulted=1050428
backing_read_bytes=4302553088
cache_dropped_bytes=8629027399
device_bytes=4294967296
fault_after_ms=10043.678496
fault_device_used_before_bytes=0
fault_device_used_bytes=0
fault_helper_failed_ms=182000
fault_read_bytes=1116131328
live_interruption_ms=11840.230812
live_ops_before_durable=3
live_request_to_ack_ms=11874.58944
live_request_to_durable_ms=16742.625024
live_snapshot_bytes=4324032099
source_peak_rss_bytes=10597437440
source_pss_bytes=5018276864
stop_durable_listing_ms=9.984612
stop_request_to_ack_ms=9262.405632
stop_snapshot_bytes=4324040291
stop_snapshot_files=798
stop_to_durable_ms=13549.360384

######## checks at 48baf950, then the build of 6da54c28 with the sha256 prefix of the built warden
17:25:46Z
fmt exit=0
test rvisor-bench gpu exit=0
test result: ok. 57 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.06s
17:26:06Z
17:26:06Z
   Compiling rvisor-warden-volume v0.1.0 (<work>/kfix-6da54c28/crates/rvisor-warden-volume)
   Compiling rvisor-warden-gpu v0.1.0 (<work>/kfix-6da54c28/crates/rvisor-warden-gpu)
   Compiling rvisor-worker-switch v0.1.0 (<work>/kfix-6da54c28/crates/rvisor-worker-switch)
   Compiling rvisor-warden v0.1.0 (<work>/kfix-6da54c28/crates/rvisor-warden)
    Finished `release` profile [optimized] target(s) in 29.11s
build exit=0
d572565ff9bd4cfa
17:26:35Z
```

</details>

<details>
<summary>Raw output of the four invocations of the third chain, in the order they ran, with the same omissions and replacements and `<fad319c8>` for the warden's directory; then the output of the checks and of the warden's build (click to expand)</summary>

```text
######## p1-4g-stall-fad319c8
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <fad319c8>/rvisor-warden --json <out>/p1-4g-stall-fad319c8.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <fad319c8>/rvisor-warden --json <out>/p1-4g-stall-fad319c8.json`
gpu-parity StallBroker StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=10908.8 stop_to_durable_ms=13363.3
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: stall-broker after 10 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 10908.8 [10908.8 .. 10908.8] (n=1) |
| **score** stop_to_durable_ms | 13363.3 [13363.3 .. 13363.3] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 10932.0 [10932.0 .. 10932.0] (n=1) |
| live_request_to_durable_ms | 16153.7 [16153.7 .. 16153.7] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 8890.6 [8890.6 .. 8890.6] (n=1) |
| resume_longest_gap_ms | 182000.0 [182000.0 .. 182000.0] (n=1) |
| fault_after_ms | 10043.4 [10043.4 .. 10043.4] (n=1) |
| fault_read_bytes | 968.4 MiB [968.4 MiB .. 968.4 MiB] (n=1) |
| fault_to_reply_ms | 208118.7 [208118.7 .. 208118.7] (n=1) |
| fault_to_exit_ms | 208128.9 [208128.9 .. 208128.9] (n=1) |
| fault_helper_failed_ms | 216610.0 [216610.0 .. 216610.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 796 [796 .. 796] (n=1) |
| stop_durable_listing_ms | 10.0 [10.0 .. 10.0] (n=1) |
| backing_page_in_calls | 127505 [127505 .. 127505] (n=1) |
| backing_pages_faulted | 1050428 [1050428 .. 1050428] (n=1) |
| backing_blob_reads | 16467 [16467 .. 16467] (n=1) |
| backing_read_bytes | 4103.2 MiB [4103.2 MiB .. 4103.2 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10107.7 MiB [10107.7 MiB .. 10107.7 MiB] (n=1) |
| source_pss_bytes | 4785.8 MiB [4785.8 MiB .. 4785.8 MiB] (n=1) |
exit=0

######## p2-4g-terminate-fad319c8
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <fad319c8>/rvisor-warden --json <out>/p2-4g-terminate-fad319c8.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <fad319c8>/rvisor-warden --json <out>/p2-4g-terminate-fad319c8.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11567.5 stop_to_durable_ms=13234.3
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11567.5 [11567.5 .. 11567.5] (n=1) |
| **score** stop_to_durable_ms | 13234.3 [13234.3 .. 13234.3] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11603.6 [11603.6 .. 11603.6] (n=1) |
| live_request_to_durable_ms | 16612.0 [16612.0 .. 16612.0] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 9040.3 [9040.3 .. 9040.3] (n=1) |
| resume_longest_gap_ms | 105.0 [105.0 .. 105.0] (n=1) |
| fault_after_ms | 10042.6 [10042.6 .. 10042.6] (n=1) |
| fault_read_bytes | 1024.2 MiB [1024.2 MiB .. 1024.2 MiB] (n=1) |
| fault_to_reply_ms | 820.1 [820.1 .. 820.1] (n=1) |
| fault_to_exit_ms | 830.3 [830.3 .. 830.3] (n=1) |
| fault_helper_failed_ms | 10067.0 [10067.0 .. 10067.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 797 [797 .. 797] (n=1) |
| stop_durable_listing_ms | 12.9 [12.9 .. 12.9] (n=1) |
| backing_page_in_calls | 114187 [114187 .. 114187] (n=1) |
| backing_pages_faulted | 263612 [263612 .. 263612] (n=1) |
| backing_blob_reads | 4173 [4173 .. 4173] (n=1) |
| backing_read_bytes | 1029.7 MiB [1029.7 MiB .. 1029.7 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10107.3 MiB [10107.3 MiB .. 10107.3 MiB] (n=1) |
| source_pss_bytes | 4785.7 MiB [4785.7 MiB .. 4785.7 MiB] (n=1) |
exit=0

######## q1-4g-terminate-fad319c8
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <fad319c8>/rvisor-warden --json <out>/q1-4g-terminate-fad319c8.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <fad319c8>/rvisor-warden --json <out>/q1-4g-terminate-fad319c8.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=10973.8 stop_to_durable_ms=13457.3
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 10973.8 [10973.8 .. 10973.8] (n=1) |
| **score** stop_to_durable_ms | 13457.3 [13457.3 .. 13457.3] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11007.2 [11007.2 .. 11007.2] (n=1) |
| live_request_to_durable_ms | 16107.9 [16107.9 .. 16107.9] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 9181.0 [9181.0 .. 9181.0] (n=1) |
| resume_longest_gap_ms | 105.0 [105.0 .. 105.0] (n=1) |
| fault_after_ms | 10043.9 [10043.9 .. 10043.9] (n=1) |
| fault_read_bytes | 973.9 MiB [973.9 MiB .. 973.9 MiB] (n=1) |
| fault_to_reply_ms | 806.4 [806.4 .. 806.4] (n=1) |
| fault_to_exit_ms | 816.6 [816.6 .. 816.6] (n=1) |
| fault_helper_failed_ms | 10052.0 [10052.0 .. 10052.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 797 [797 .. 797] (n=1) |
| stop_durable_listing_ms | 10.1 [10.1 .. 10.1] (n=1) |
| backing_page_in_calls | 113978 [113978 .. 113978] (n=1) |
| backing_pages_faulted | 250236 [250236 .. 250236] (n=1) |
| backing_blob_reads | 3964 [3964 .. 3964] (n=1) |
| backing_read_bytes | 977.5 MiB [977.5 MiB .. 977.5 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10108.2 MiB [10108.2 MiB .. 10108.2 MiB] (n=1) |
| source_pss_bytes | 4786.2 MiB [4786.2 MiB .. 4786.2 MiB] (n=1) |
exit=0

######## q2-4g-stall-fad319c8
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <fad319c8>/rvisor-warden --json <out>/q2-4g-stall-fad319c8.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <fad319c8>/rvisor-warden --json <out>/q2-4g-stall-fad319c8.json`
gpu-parity StallBroker StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11847.2 stop_to_durable_ms=13954.1
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: stall-broker after 10 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11847.2 [11847.2 .. 11847.2] (n=1) |
| **score** stop_to_durable_ms | 13954.1 [13954.1 .. 13954.1] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11881.7 [11881.7 .. 11881.7] (n=1) |
| live_request_to_durable_ms | 17198.4 [17198.4 .. 17198.4] (n=1) |
| live_ops_before_durable | 5 [5 .. 5] (n=1) |
| stop_request_to_ack_ms | 9600.4 [9600.4 .. 9600.4] (n=1) |
| resume_longest_gap_ms | 182000.0 [182000.0 .. 182000.0] (n=1) |
| fault_after_ms | 10043.6 [10043.6 .. 10043.6] (n=1) |
| fault_read_bytes | 1017.7 MiB [1017.7 MiB .. 1017.7 MiB] (n=1) |
| fault_to_reply_ms | 207310.2 [207310.2 .. 207310.2] (n=1) |
| fault_to_exit_ms | 207320.3 [207320.3 .. 207320.3] (n=1) |
| fault_helper_failed_ms | 215756.0 [215756.0 .. 215756.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 796 [796 .. 796] (n=1) |
| stop_durable_listing_ms | 9.9 [9.9 .. 9.9] (n=1) |
| backing_page_in_calls | 127505 [127505 .. 127505] (n=1) |
| backing_pages_faulted | 1050428 [1050428 .. 1050428] (n=1) |
| backing_blob_reads | 16467 [16467 .. 16467] (n=1) |
| backing_read_bytes | 4103.2 MiB [4103.2 MiB .. 4103.2 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10107.2 MiB [10107.2 MiB .. 10107.2 MiB] (n=1) |
| source_pss_bytes | 4786.4 MiB [4786.4 MiB .. 4786.4 MiB] (n=1) |
exit=0

######## checks at aee70e88, then the build of fad319c8 with the sha256 prefix of the built warden
18:33:10Z
fmt exit=0
test rvisor-bench gpu exit=0
test result: ok. 57 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.05s
18:33:30Z
18:33:30Z
   Compiling rvisor-warden-volume v0.1.0 (<work>/kfix-fad319c8/crates/rvisor-warden-volume)
   Compiling rvisor-warden-gpu v0.1.0 (<work>/kfix-fad319c8/crates/rvisor-warden-gpu)
   Compiling rvisor-worker-switch v0.1.0 (<work>/kfix-fad319c8/crates/rvisor-worker-switch)
   Compiling rvisor-warden v0.1.0 (<work>/kfix-fad319c8/crates/rvisor-warden)
    Finished `release` profile [optimized] target(s) in 28.75s
build exit=0
a5ff9a0d08721493
18:33:59Z

######## checks at 8737470c
18:46:15Z
fmt exit=0
test rvisor-bench gpu exit=0
test result: ok. 58 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.05s
xtask check exit=0
warning: `rvisor-warden-control` (manifest) generated 1 warning
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 8.36s
==> All checks passed.
18:47:00Z
```

</details>

<details>
<summary>Raw output of the four invocations of the fourth chain, in the order they ran, with the same omissions and replacements and `<206c3414>` for the second warden's directory; then the output of the checks at `89535f56` and of that warden's build (click to expand)</summary>

```text
######## l1-4g-terminate-fad319c8
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <fad319c8>/rvisor-warden --json <out>/l1-4g-terminate-fad319c8.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <fad319c8>/rvisor-warden --json <out>/l1-4g-terminate-fad319c8.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11244.6 stop_to_durable_ms=13308.8
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11244.6 [11244.6 .. 11244.6] (n=1) |
| **score** stop_to_durable_ms | 13308.8 [13308.8 .. 13308.8] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11270.8 [11270.8 .. 11270.8] (n=1) |
| live_request_to_durable_ms | 16167.1 [16167.1 .. 16167.1] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 8981.9 [8981.9 .. 8981.9] (n=1) |
| resume_longest_gap_ms | 104.0 [104.0 .. 104.0] (n=1) |
| fault_after_ms | 10043.6 [10043.6 .. 10043.6] (n=1) |
| fault_read_bytes | 1073.4 MiB [1073.4 MiB .. 1073.4 MiB] (n=1) |
| fault_to_reply_ms | 788.8 [788.8 .. 788.8] (n=1) |
| fault_to_exit_ms | 799.0 [799.0 .. 799.0] (n=1) |
| fault_helper_failed_ms | 10057.0 [10057.0 .. 10057.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 794 [794 .. 794] (n=1) |
| stop_durable_listing_ms | 9.9 [9.9 .. 9.9] (n=1) |
| backing_page_in_calls | 114380 [114380 .. 114380] (n=1) |
| backing_pages_faulted | 275900 [275900 .. 275900] (n=1) |
| backing_blob_reads | 4365 [4365 .. 4365] (n=1) |
| backing_read_bytes | 1077.7 MiB [1077.7 MiB .. 1077.7 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10107.2 MiB [10107.2 MiB .. 10107.2 MiB] (n=1) |
| source_pss_bytes | 4786.0 MiB [4786.0 MiB .. 4786.0 MiB] (n=1) |
exit=0

######## l2-4g-stall-fad319c8
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <fad319c8>/rvisor-warden --json <out>/l2-4g-stall-fad319c8.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <fad319c8>/rvisor-warden --json <out>/l2-4g-stall-fad319c8.json`
gpu-parity StallBroker StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11007.5 stop_to_durable_ms=13085.1
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: stall-broker after 10 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11007.5 [11007.5 .. 11007.5] (n=1) |
| **score** stop_to_durable_ms | 13085.1 [13085.1 .. 13085.1] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11033.7 [11033.7 .. 11033.7] (n=1) |
| live_request_to_durable_ms | 15969.8 [15969.8 .. 15969.8] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 8841.4 [8841.4 .. 8841.4] (n=1) |
| resume_longest_gap_ms | 182000.0 [182000.0 .. 182000.0] (n=1) |
| fault_after_ms | 10044.2 [10044.2 .. 10044.2] (n=1) |
| fault_read_bytes | 983.4 MiB [983.4 MiB .. 983.4 MiB] (n=1) |
| fault_to_reply_ms | 207796.7 [207796.7 .. 207796.7] (n=1) |
| fault_to_exit_ms | 207806.9 [207806.9 .. 207806.9] (n=1) |
| fault_helper_failed_ms | 216265.0 [216265.0 .. 216265.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 797 [797 .. 797] (n=1) |
| stop_durable_listing_ms | 10.2 [10.2 .. 10.2] (n=1) |
| backing_page_in_calls | 127505 [127505 .. 127505] (n=1) |
| backing_pages_faulted | 1050428 [1050428 .. 1050428] (n=1) |
| backing_blob_reads | 16467 [16467 .. 16467] (n=1) |
| backing_read_bytes | 4103.2 MiB [4103.2 MiB .. 4103.2 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10106.6 MiB [10106.6 MiB .. 10106.6 MiB] (n=1) |
| source_pss_bytes | 4786.1 MiB [4786.1 MiB .. 4786.1 MiB] (n=1) |
exit=0

######## o1-4g-stall-206c3414
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <206c3414>/rvisor-warden --json <out>/o1-4g-stall-206c3414.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault stall-broker --restore-fault-after 10 --warden <206c3414>/rvisor-warden --json <out>/o1-4g-stall-206c3414.json`
gpu-parity StallBroker StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume failed: checkpoint helper timed out (sandbox exec: Connection timed out (os error 110))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11082.5 stop_to_durable_ms=13545.4
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: stall-broker after 10 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11082.5 [11082.5 .. 11082.5] (n=1) |
| **score** stop_to_durable_ms | 13545.4 [13545.4 .. 13545.4] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11116.6 [11116.6 .. 11116.6] (n=1) |
| live_request_to_durable_ms | 16215.1 [16215.1 .. 16215.1] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 9047.8 [9047.8 .. 9047.8] (n=1) |
| resume_longest_gap_ms | 182001.0 [182001.0 .. 182001.0] (n=1) |
| fault_after_ms | 10044.4 [10044.4 .. 10044.4] (n=1) |
| fault_read_bytes | 977.2 MiB [977.2 MiB .. 977.2 MiB] (n=1) |
| fault_to_reply_ms | 207738.5 [207738.5 .. 207738.5] (n=1) |
| fault_to_exit_ms | 207748.7 [207748.7 .. 207748.7] (n=1) |
| fault_helper_failed_ms | 216197.0 [216197.0 .. 216197.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 798 [798 .. 798] (n=1) |
| stop_durable_listing_ms | 10.8 [10.8 .. 10.8] (n=1) |
| backing_page_in_calls | 127505 [127505 .. 127505] (n=1) |
| backing_pages_faulted | 1050428 [1050428 .. 1050428] (n=1) |
| backing_blob_reads | 16467 [16467 .. 16467] (n=1) |
| backing_read_bytes | 4103.2 MiB [4103.2 MiB .. 4103.2 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10107.2 MiB [10107.2 MiB .. 10107.2 MiB] (n=1) |
| source_pss_bytes | 4785.8 MiB [4785.8 MiB .. 4785.8 MiB] (n=1) |
exit=0

######## o2-4g-terminate-206c3414
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <206c3414>/rvisor-warden --json <out>/o2-4g-terminate-206c3414.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --vram-sizes 4GiB --restore-fault terminate --restore-fault-after 10 --restore-fault-reply-within 5 --warden <206c3414>/rvisor-warden --json <out>/o2-4g-terminate-206c3414.json`
gpu-parity Terminate StartFromManifest reply: Ok((1, Error { code: -14, message: "GPU setup failed: GPU resume cancelled (sandbox exec: Operation canceled (os error 125))" }))
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11951.6 stop_to_durable_ms=13861.1
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
restore fault: terminate after 10 s, reply within 5 s
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11951.6 [11951.6 .. 11951.6] (n=1) |
| **score** stop_to_durable_ms | 13861.1 [13861.1 .. 13861.1] (n=1) |
| **score** restore_to_ready_ms | unavailable: the normal restores are skipped in fault mode |
| **score** restore_to_verified_ms | unavailable: the normal restores are skipped in fault mode |
| live_request_to_ack_ms | 11977.5 [11977.5 .. 11977.5] (n=1) |
| live_request_to_durable_ms | 17165.7 [17165.7 .. 17165.7] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 9642.4 [9642.4 .. 9642.4] (n=1) |
| resume_longest_gap_ms | 105.0 [105.0 .. 105.0] (n=1) |
| fault_after_ms | 10044.7 [10044.7 .. 10044.7] (n=1) |
| fault_read_bytes | 1005.9 MiB [1005.9 MiB .. 1005.9 MiB] (n=1) |
| fault_to_reply_ms | 775.6 [775.6 .. 775.6] (n=1) |
| fault_to_exit_ms | 785.8 [785.8 .. 785.8] (n=1) |
| fault_helper_failed_ms | 10061.0 [10061.0 .. 10061.0] (n=1) |
| fault_device_used_before_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| fault_device_used_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 794 [794 .. 794] (n=1) |
| stop_durable_listing_ms | 10.3 [10.3 .. 10.3] (n=1) |
| backing_page_in_calls | 114112 [114112 .. 114112] (n=1) |
| backing_pages_faulted | 258748 [258748 .. 258748] (n=1) |
| backing_blob_reads | 4097 [4097 .. 4097] (n=1) |
| backing_read_bytes | 1010.7 MiB [1010.7 MiB .. 1010.7 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10105.7 MiB [10105.7 MiB .. 10105.7 MiB] (n=1) |
| source_pss_bytes | 4785.8 MiB [4785.8 MiB .. 4785.8 MiB] (n=1) |
exit=0

######## checks at 89535f56
19:45:53Z
fmt exit=0
test rvisor-bench gpu exit=0
test result: ok. 58 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.06s
xtask check exit=0
==> All checks passed.
19:46:36Z

######## the build of 206c3414 with the sha256 prefix of the built warden
20:10:23Z
   Compiling rvisor-warden-volume v0.1.0 (<work>/kfix-206c3414/crates/rvisor-warden-volume)
   Compiling rvisor-warden-gpu v0.1.0 (<work>/kfix-206c3414/crates/rvisor-warden-gpu)
   Compiling rvisor-worker-switch v0.1.0 (<work>/kfix-206c3414/crates/rvisor-worker-switch)
   Compiling rvisor-warden v0.1.0 (<work>/kfix-206c3414/crates/rvisor-warden)
    Finished `release` profile [optimized] target(s) in 28.96s
build exit=0
d7e5b2065c67fc27
20:10:52Z
```

</details>

<details>
<summary>Output of the checks before command 1, and of the two warden builds (`<work>` is the directory holding the checkouts; click to expand)</summary>

```text
######## checks at ccd92d24 (the last line but one is the sha256 prefix of the progress-bound warden where it was built)
15:38:09Z
fmt exit=0
xtask check exit=0
test rvisor-bench gpu exit=0
test result: ok. 57 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.06s
fixed warden: b9c3b5859b87989b 1 line(s) of help name --gpu-resume-stall-ms
15:38:45Z

######## build of fdee9be3 (one line, a listing of the built file with its owner, is left out; the last line but one is its sha256 prefix)
15:30:11Z
   Compiling rvisor-warden-snapshot v0.1.0 (<work>/kfix/crates/rvisor-warden-snapshot)
   Compiling rvisor-worker-pager v0.1.0 (<work>/kfix/crates/rvisor-worker-pager)
   Compiling rvisor-worker-switch v0.1.0 (<work>/kfix/crates/rvisor-worker-switch)
   Compiling rvisor-warden v0.1.0 (<work>/kfix/crates/rvisor-warden)
    Finished `release` profile [optimized] target(s) in 32.24s
build exit=0
b9c3b5859b87989b
15:30:44Z

######## build of 6bd7c662, then the sha256 prefixes of the copy of the progress-bound warden (commands 1 and 5 to 8 used it from its build location) and of this one
16:44:12Z
   Compiling rvisor-warden-volume v0.1.0 (<work>/kfix2/crates/rvisor-warden-volume)
   Compiling rvisor-warden-gpu v0.1.0 (<work>/kfix2/crates/rvisor-warden-gpu)
   Compiling rvisor-worker-switch v0.1.0 (<work>/kfix2/crates/rvisor-worker-switch)
   Compiling rvisor-warden v0.1.0 (<work>/kfix2/crates/rvisor-warden)
    Finished `release` profile [optimized] target(s) in 29.66s
build exit=0
b9c3b5859b87989b  <bound>/rvisor-warden
f486f7df813b6822  <answer>/rvisor-warden
16:44:42Z
```

</details>

## A clone of a live GPU snapshot beside its source on one card (`cargo xtask bench gpu-parity --clone`, issue 1457)

The parity scoreboard of the records above with one more start in each row: after the durable live (`Fork`)
snapshot, and with the source still launching, a second warden starts from that snapshot's manifest with
`SpawnMode::Clone` under another job id, on the same card. `--clone` exists only in the Warden column and cannot be
combined with `--restore-fault`.

- **Commands (eighteen invocations in four chains, in this order),** with `--columns warden --runs 1 --clone` and
  `--json <file>` on each:
  1. `cargo xtask bench gpu-parity --vram-sizes 64MiB`
  2. `--vram-sizes 4GiB`
  3. `--vram-sizes 4GiB --keep-cache`
  4. `--vram-sizes 16GiB`
  5. `--vram-sizes 16GiB --keep-cache`
  6. `--vram-sizes 40GiB --keep-cache`
  7. `--vram-sizes 64MiB`
  8. `--vram-sizes 4GiB --keep-cache`
  9. `--vram-sizes 4GiB`
  10. `--vram-sizes 16GiB --keep-cache`
  11. `--vram-sizes 64MiB`
  12. `--vram-sizes 4GiB --keep-cache`
  13. `--vram-sizes 4GiB`
  14. `--vram-sizes 16GiB --keep-cache`
  15. `--vram-sizes 16GiB`
  16. `--vram-sizes 24GiB --keep-cache`
  17. `--vram-sizes 64MiB`
  18. `--vram-sizes 24GiB --keep-cache`

  One invocation per column of each table, one after another, on a shared virtual machine: no spread is reported
  and nothing is decided from a difference between two cells.
- **Commits:** commands 1 to 6 ran `434f9eb4`, an ancestor of this branch's head; the clone phase's checks of the
  clocks (below) were added after it and did not run in them. Commands 7 to 10 ran `757ccee0`, which has those
  checks, later the same day on the same machine and card. Commands 11 to 16 ran `57b02f70`, later again the same
  day on the same machine and card: it answers a review of `757ccee0`'s code (the host's clock is checked over the
  whole row, a start of the watch after the source fails a row in which the clone fits, and the checks after the
  clone's `Ready` are one
  function that the crate's tests drive without a card). Commands 17 and 18 ran `9a10e54d`, later again the same
  day on the same machine and card: it answers a review of `57b02f70`'s code (every check of the watch compares
  the watch's first sample with the start of the source, on the path that skips the clone as well; an
  acknowledgment read before its request, or a launch sequence that cannot be followed, fails the row). The head
  differs from `9a10e54d` in this file only.
- **Toolchain, profile and machine:** those of the record above (`cargo xtask bench`, `--release`; a shared x86-64
  cloud virtual machine with one NVIDIA L40S, 46,068 MiB, driver 615.71.09). By the author's account nothing else
  of the author's used the card or built on the machine during a measurement. Commands 17 and 18 had first been
  run at the same commit while the author's builds of two other branches ran on the machine; both exited 0, and
  that output is set aside and not in this file.
- **Checks, same host:** at `434f9eb4` before command 1, `cargo fmt --all -- --check` exit 0,
  `cargo xtask test rvisor-bench gpu` exit 0 (64 + 7 + 8 passed) and `cargo xtask check` exit 0. At `757ccee0`
  before command 7, the same three exit 0 (66 + 7 + 8 passed). The author compared the tree on the host with its
  commit, blob by blob, after command 6 and before and after commands 7 to 10 (2,263 files each time, none
  different, none extra); the output of those comparisons is not in this file. At `57b02f70` before command 11,
  `cargo fmt --all -- --check` exit 0, `cargo xtask test rvisor-bench` exit 0 (175 passed) and `cargo xtask check`
  exit 0, with the tree compared the same way before them (2,284 files, none different, none extra). At
  `9a10e54d` before the first run of commands 17 and 18, the same three exit 0 (176 passed), with the tree
  compared the same way before them (2,284 files, none different, none extra).

### What a clone row does and checks

The row runs as on `main` up to the durable live snapshot. The harness then reads `memory.used` and the card's
total; when the reading plus the probe's allocation plus 512 MiB exceeds the total, the clone's metrics are
unavailable with that sum as the reason and the row goes on without a clone. Otherwise it drops the page cache of
the snapshot's files (unless `--keep-cache`), takes the request time, starts a second broker and a second warden
and sends `StartFromManifest` with `SpawnMode::Clone`. The row fails unless:

- the clone answers `Ready` (`clone_to_ready_ms`, from the request, the two starts included);
- the clone's first launch continues the sequence after the source's last launch before the live snapshot was
  requested, and a full check of its device memory finds no mismatch (`clone_to_verified_ms`, from the request to
  the probe's own stamp on that check);
- the clone completes a launch of its own after that check;
- the source completes a launch after the clone's check (`clone_source_longest_gap_ms`: the longest time, on the
  source's monotonic clock, between two consecutive launches of the source from its last one before the request
  to its first one after the clone's check);
- `memory.used` of the card can be read while both run (`clone_device_used_bytes`), and the clone completes
  another launch after that reading;
- the clone ends with `Exited`, reason `Killed`, for its own job id on a `Terminate` without grace;
- from `757ccee0` (commands 7 to 16): the clocks agree. The phase orders the source's launches, the clone's and
  the harness's readings by wall-clock stamps, so the row fails when samples of the host's wall clock against its
  monotonic clock, taken from before the source starts (the first is required, then one attempt after every 10 ms
  of sleep), allow a movement above 100 ms; when a probe's own two stamps do; or when the harness read a line
  more than 100 ms from the line's stamp;
- from `57b02f70` (commands 11 to 16): a clone that fits fails when the watch of the host's clock took its first
  sample after the instant read before the source's broker is spawned; each check of the watch takes a closing
  sample and fails without one; and it is checked not only at
  the end of the clone phase but also when the clone does not fit, and at the end of the row after the last
  restore has been verified. In commands 7 to 10 it was checked at the end of the clone phase only, so the
  source's `Stop` and the two later restores of those rows, and with them `stop_to_durable_ms` and the later
  `*_to_verified_ms`, are outside it, and a closing sample that could not be taken was not an error;
- from `9a10e54d` (commands 17 and 18): every check of the watch compares its first sample with the source's
  start, so a row that skips the clone is covered as well (command 16 was not: its watch was started in the same
  place, and nothing compared the two). The watch and the source are started by one function, the watch first; a
  first sample read at the same instant as the source's start passes, the order of execution deciding.
  `live_interruption_ms` fails when the acknowledgment of the snapshot was read before its request (before, such
  a pair gave 0 ms when both selected the same launch) and when the launch numbers across the snapshot cannot be
  followed.

The row then continues as on `main`: the `Stop` snapshot of the source, the restore of it, and a `Resume` of the
same live snapshot with the source gone.

Commands 1 to 6, at `434f9eb4`:

| | 64 MiB, dropped | 4 GiB, dropped | 4 GiB, kept | 16 GiB, dropped | 16 GiB, kept | 40 GiB, kept |
|---|---|---|---|---|---|---|
| `clone_to_ready_ms` | 3,000 | 34,631 | 7,747 | 127,316 | 25,620 | unavailable |
| `clone_to_verified_ms` | 3,148 | 39,912 | 12,917 | 148,923 | 46,124 | unavailable |
| `clone_helper_resume_ms` | 2,917 | 34,546 | 7,698 | 127,231 | 25,572 | unavailable |
| `clone_disk_read_bytes` | 79 MiB | 4,111 MiB | 0 MiB | 16,400 MiB | 0 MiB | unavailable |
| `clone_source_longest_gap_ms` | 10.7 | 24.2 | 24.4 | 65.6 | 65.7 | unavailable |
| `clone_device_used_bytes` | 994 MiB | 9,058 MiB | 9,058 MiB | 33,634 MiB | 33,634 MiB | unavailable |
| `live_restore_to_ready_ms`: the same snapshot as a `Resume`, later in the row, the source gone | 2,778 | 34,519 | 7,363 | 130,419 | 26,506 | 58,748 |
| `live_restore_to_verified_ms` | 2,923 | 39,745 | 12,539 | 150,932 | 47,050 | 109,976 |
| `live_restore_disk_read_bytes` | 79 MiB | 4,111 MiB | 0 MiB | 16,400 MiB | 0 MiB | 0 MiB |
| `live_interruption_ms` | 1,910 | 11,133 | 11,147 | 39,311 | 39,931 | 95,161 |
| `stop_to_durable_ms` | 1,550 | 13,172 | 13,107 | 48,441 | 48,927 | 100,079 |
| `restore_to_ready_ms` | 3,218 | 34,749 | 7,743 | 125,819 | 22,828 | 56,730 |
| `restore_to_verified_ms` | 3,367 | 40,378 | 12,937 | 146,378 | 43,346 | 108,015 |
| exit status of the command | 0 | 0 | 0 | 0 | 0 | 0 |

Times in ms. "dropped" and "kept" are the page cache of the snapshot's files before each start. The clone
metrics of the 40 GiB column are unavailable with the reason `43405803520 bytes used + 42949672960 probe bytes + 512 MiB exceeds 48305799168 bytes total`; the rest of that row ran.

- **A clone started, verified every byte and launched while the source kept launching, at 64 MiB, 4 GiB and
  16 GiB.** All five rows that had room for two copies pass.
- **The start takes about what a `Resume` of the same snapshot takes later in the row with the source gone:**
  34,631 ms against 34,519 ms at 4 GiB
  from storage, 127,316 ms against
  130,419 ms at 16 GiB, and 7,747 ms
  against 7,363 ms and 25,620 ms
  against 26,506 ms with the cache kept. One invocation each; the two
  are of the same size and no difference is read.
- **Both copies are on the card at the reading:** 9,058 MiB with two
  4 GiB copies, 33,634 MiB with two 16 GiB copies. The reading is of the
  whole card.
- **No stall of the source is visible.** `clone_source_longest_gap_ms` is
  10.7 ms, 24.2 ms
  and 65.6 ms at the three sizes. Each launch of the probe
  sleeps 10 ms and runs a kernel over the whole allocation, so these are about one launch each: the metric shows no
  stall, and cannot show a delay shorter than a launch.

### The same rows with the clock checks

Commands 7 to 10, at `757ccee0`, in the order 64 MiB, 4 GiB kept, 4 GiB dropped, 16 GiB kept:

| | 64 MiB, dropped | 4 GiB, dropped | 4 GiB, kept | 16 GiB, kept |
|---|---|---|---|---|
| `clone_to_ready_ms` | 3,080 | 34,471 | 8,978 | 22,686 |
| `clone_to_verified_ms` | 3,233 | 39,677 | 14,234 | 43,255 |
| `clone_helper_resume_ms` | 2,995 | 34,384 | 8,929 | 22,639 |
| `clone_disk_read_bytes` | 79 MiB | 4,111 MiB | 0 MiB | 0 MiB |
| `clone_source_longest_gap_ms` | 10.9 | 24.3 | 27.7 | 65.7 |
| `clone_device_used_bytes` | 994 MiB | 9,058 MiB | 9,058 MiB | 33,634 MiB |
| `live_restore_to_ready_ms`: the same snapshot as a `Resume`, later in the row, the source gone | 3,266 | 33,790 | 7,388 | 22,352 |
| `live_restore_to_verified_ms` | 3,412 | 38,984 | 12,632 | 42,863 |
| `live_restore_disk_read_bytes` | 79 MiB | 4,111 MiB | 0 MiB | 0 MiB |
| `live_interruption_ms` | 1,903 | 10,884 | 11,024 | 38,959 |
| `stop_to_durable_ms` | 1,628 | 13,376 | 13,602 | 48,435 |
| `restore_to_ready_ms` | 2,949 | 34,173 | 8,497 | 24,456 |
| `restore_to_verified_ms` | 3,109 | 39,412 | 13,696 | 45,037 |
| `clock_offset_max_ms` | 5.0 | 3.0 | 5.6 | 0.8 |
| exit status of the command | 0 | 0 | 0 | 0 |

- **All four rows pass with the clock checks:** none of the three saw more than 100 ms in these four.
  `clock_offset_max_ms` is the scoreboard's older figure for the same thing
  (the largest difference between a line's stamp and its read time over the source's and the two later
  destinations' launches, not the clone's): at most 5.6 ms here.
- **The numbers are of the size of the first chain's.** `clone_to_ready_ms` at 4 GiB from storage is
  34,471 ms against 34,631 ms there; with the
  cache kept 8,978 ms against 7,747 ms at
  4 GiB and 22,686 ms against 25,620 ms at
  16 GiB. The source's longest gap is 10.9 ms,
  24.3 ms and
  65.7 ms at the three sizes, again about one launch. One
  invocation a side on a shared machine; no difference is read.

### The same rows at `57b02f70`, with 16 GiB from storage and a size that does not fit twice

Commands 11 to 16, in the order 64 MiB, 4 GiB kept, 4 GiB dropped, 16 GiB kept, 16 GiB dropped, 24 GiB kept:

| | 64 MiB, dropped | 4 GiB, dropped | 4 GiB, kept | 16 GiB, dropped | 16 GiB, kept | 24 GiB, kept |
|---|---|---|---|---|---|---|
| `clone_to_ready_ms` | 3,060 | 34,015 | 8,422 | 126,461 | 24,042 | unavailable |
| `clone_to_verified_ms` | 3,212 | 39,241 | 13,676 | 147,039 | 44,719 | unavailable |
| `clone_helper_resume_ms` | 2,979 | 33,931 | 8,374 | 126,373 | 23,994 | unavailable |
| `clone_disk_read_bytes` | 79 MiB | 4,111 MiB | 0 MiB | 16,400 MiB | 0 MiB | unavailable |
| `clone_source_longest_gap_ms` | 10.7 | 27.7 | 37.7 | 65.9 | 65.6 | unavailable |
| `clone_device_used_bytes` | 994 MiB | 9,058 MiB | 9,058 MiB | 33,634 MiB | 33,634 MiB | unavailable |
| `live_restore_to_ready_ms`: the same snapshot as a `Resume`, later in the row, the source gone | 3,142 | 34,496 | 8,089 | 128,022 | 21,858 | 38,421 |
| `live_restore_to_verified_ms` | 3,290 | 39,705 | 13,298 | 148,553 | 42,335 | 69,090 |
| `live_restore_disk_read_bytes` | 79 MiB | 4,111 MiB | 0 MiB | 16,400 MiB | 0 MiB | 0 MiB |
| `live_interruption_ms` | 1,909 | 11,025 | 10,793 | 38,816 | 39,670 | 57,869 |
| `stop_to_durable_ms` | 1,585 | 13,039 | 13,046 | 46,241 | 47,959 | 67,216 |
| `restore_to_ready_ms` | 3,021 | 34,388 | 8,151 | 125,888 | 22,917 | 38,888 |
| `restore_to_verified_ms` | 3,171 | 40,228 | 13,377 | 146,580 | 43,409 | 69,865 |
| `clock_offset_max_ms` | 2.5 | 2.2 | 6.5 | 2.2 | 0.7 | 3.5 |
| exit status of the command | 0 | 0 | 0 | 0 | 0 | 0 |

The clone metrics of the 24 GiB column are unavailable with the reason `26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total`; the rest of that row ran,
and its clock watch was checked on that path and at the end of the row.

- **All six rows pass.** The five that had room for two copies pass every check of the list above, the whole-row
  clock checks included; the 24 GiB row passes without a clone.
- **16 GiB from storage with the clock checks:** `clone_to_ready_ms` 126,461 ms
  against 127,316 ms in command 4, and
  `clone_source_longest_gap_ms` 65.9 ms.
- **The numbers are of the size of the earlier chains'.** `clone_to_ready_ms` at 4 GiB from storage is
  34,015 ms (commands 2 and 9: 34,631 ms and
  34,471 ms); with the cache kept 8,422 ms at
  4 GiB (commands 3 and 8: 7,747 ms and
  8,978 ms) and 24,042 ms at 16 GiB
  (commands 5 and 10: 25,620 ms and
  22,686 ms). One invocation each on a shared machine, at three commits; no
  difference is read.

### A clone that fits and one that does not, at `9a10e54d`

Commands 17 and 18:

| | 64 MiB, dropped | 24 GiB, kept |
|---|---|---|
| `clone_to_ready_ms` | 3,095 | unavailable |
| `clone_to_verified_ms` | 3,252 | unavailable |
| `clone_helper_resume_ms` | 3,008 | unavailable |
| `clone_disk_read_bytes` | 79 MiB | unavailable |
| `clone_source_longest_gap_ms` | 10.8 | unavailable |
| `clone_device_used_bytes` | 994 MiB | unavailable |
| `live_restore_to_ready_ms`: the same snapshot as a `Resume`, later in the row, the source gone | 2,787 | 37,900 |
| `live_restore_to_verified_ms` | 2,938 | 68,765 |
| `live_restore_disk_read_bytes` | 79 MiB | 0 MiB |
| `live_interruption_ms` | 1,965 | 57,950 |
| `stop_to_durable_ms` | 1,662 | 67,352 |
| `restore_to_ready_ms` | 2,985 | 36,279 |
| `restore_to_verified_ms` | 3,138 | 67,020 |
| `clock_offset_max_ms` | 2.4 | 0.6 |
| exit status of the command | 0 | 0 |

The clone metrics of the 24 GiB column are unavailable with the reason `26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total`; the rest of that row ran,
and its clock watch, with the comparison against the source's start, was checked on that path and at the end of
the row.

- **Both rows pass,** the 64 MiB one with every check of the list above and the 24 GiB one without a clone.
- **The numbers are of the size of commands 11 and 16.** At 64 MiB `clone_to_ready_ms` is
  3,095 ms (command 11: 3,060 ms). At 24 GiB
  `live_interruption_ms` is 57,950 ms and `stop_to_durable_ms`
  67,352 ms (command 16: 57,869 ms
  and 67,216 ms). One invocation each on a shared machine, at two commits;
  no difference is read.

### Limits

- **The order of events is read from wall-clock stamps.** A step of the host's wall clock during the clone could
  close the window of `clone_source_longest_gap_ms` early and leave a whole stall of the source out of it, move
  `clone_to_verified_ms` by the size of the step, or let a launch that completed before the card's reading count
  as one after it. Commands 1 to 6 had one guard, that the source's stamps do not go backwards; their numbers hold
  if the clock did not step in those minutes, and the only evidence of that is each row's
  `clock_offset_max_ms`, under 3 ms in all six. Commands 7 to 16 have the three checks above, which do not see: a
  movement whose samples allow no more than 100 ms; one that comes and goes while the sampling thread did not run
  (it sleeps 10 ms after each attempt and nothing bounds how long it can be kept from running); and a probe clock
  that differs from the host's by the time its line spent on the way. An unseen movement has no bound on the
  error it can cause in the source's gap. Near the limit, on a suspend of the host, or when no sample can be
  taken, the checks can also fail a row that was sound.
- **The source's gap has no limit that fails a row.** A source that stalls for the whole clone and then launches
  again passes, with the stall as its one large gap; the figure shows it, the row's status does not.
- **"Verified" is the probe's own full check.** Every byte of the clone's allocation is compared with the
  probe's pattern at a launch count after the source's last one before the snapshot was requested. The clone is
  not bound to this snapshot's digest or to an exact launch count: another self-consistent state past that count
  would pass.
- **One clone, one card, one machine.** Nothing here starts two clones, a clone on another card or machine, or a
  clone while the source is being stopped.
- **The source's device memory is not checked again after the clone.** The row shows that the source keeps
  launching and that its later `Stop` snapshot restores and verifies; it does not run a full check of the source
  between the clone's start and its end.

### What Is Decided vs Open

- **Shown once per size on one card:** a live snapshot can be started as a second sandbox beside its source, and
  both run.
- **Open: 40 GiB.** Two copies do not fit a 46 GiB card; a larger or a second card is needed (issue 1383).
- **Open: the cost to the source.** The gap metric's resolution is one launch of the probe.

### Not Measured Here

- 40 GiB at a commit that has the clock checks (the 24 GiB rows of commands 16 and 18 take the same path); any repeat of
  a condition on one commit under comparable load; `--runs` above 1; a row in which a clock check fires on a real
  step, or in which the watch started late or could not take its closing sample (the first of those two has a unit
  test, the second none).
- The native and `runsc` columns: the clone mode has none.
- A clone through a worker or the SDK; warden replacement; MIG; arm64; bare metal.

25 whole-number values in this section come from a value that the scoreboard's text output prints as `.5`,
so the rounding cannot be redone from the raw output below. Their values in the `--json` file of the command,
by the author's account (the files are not in this record):

| command | metric | value in the `--json` file | as written here |
|---|---|---|---|
| 1 | `stop_to_durable_ms` | 1549.52576 | 1,550 |
| 2 | `clone_to_verified_ms` | 39912.46976 | 39,912 |
| 2 | `restore_to_ready_ms` | 34749.458380000004 | 34,749 |
| 2 | `restore_to_verified_ms` | 40377.54752 | 40,378 |
| 3 | `live_restore_to_verified_ms` | 12539.479808 | 12,539 |
| 3 | `stop_to_durable_ms` | 13107.45344 | 13,107 |
| 4 | `clone_to_ready_ms` | 127315.546454 | 127,316 |
| 5 | `live_restore_to_ready_ms` | 26506.47679 | 26,506 |
| 5 | `stop_to_durable_ms` | 48927.495424 | 48,927 |
| 6 | `stop_to_durable_ms` | 100078.507008 | 100,079 |
| 7 | `live_interruption_ms` | 1903.499477 | 1,903 |
| 8 | `live_restore_to_ready_ms` | 7388.4713489999995 | 7,388 |
| 9 | `live_restore_to_verified_ms` | 38983.527168 | 38,984 |
| 9 | `stop_to_durable_ms` | 13375.519232 | 13,376 |
| 10 | `clone_to_verified_ms` | 43255.491328 | 43,255 |
| 11 | `stop_to_durable_ms` | 1584.533504 | 1,585 |
| 13 | `live_restore_to_ready_ms` | 34496.464132 | 34,496 |
| 14 | `live_restore_to_ready_ms` | 21858.458165999997 | 21,858 |
| 14 | `restore_to_verified_ms` | 43409.46176 | 43,409 |
| 15 | `live_restore_to_verified_ms` | 148552.548352 | 148,553 |
| 15 | `stop_to_durable_ms` | 46241.499648 | 46,241 |
| 17 | `restore_to_verified_ms` | 3137.515776 | 3,138 |
| 18 | `live_interruption_ms` | 57949.547723 | 57,950 |
| 18 | `live_restore_to_ready_ms` | 37899.516589 | 37,900 |
| 18 | `restore_to_ready_ms` | 36279.491742 | 36,279 |

<details>
<summary>Raw output of commands 1 to 6 in the order they ran, verbatim except that build-progress lines are left out and absolute paths are replaced by `<checkout>` and `<out>` (click to expand)</summary>

```text
######## n0-64m-clone
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 64MiB --json <out>/n0-64m-clone.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 64MiB --json <out>/n0-64m-clone.json`
gpu-parity [warden 64MiB run=0]: live_interruption_ms=1910.4 stop_to_durable_ms=1549.5 restore_to_ready_ms=3218.0 restore_to_verified_ms=3366.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 1910.4 [1910.4 .. 1910.4] (n=1) |
| **score** stop_to_durable_ms | 1549.5 [1549.5 .. 1549.5] (n=1) |
| **score** restore_to_ready_ms | 3218.0 [3218.0 .. 3218.0] (n=1) |
| **score** restore_to_verified_ms | 3366.6 [3366.6 .. 3366.6] (n=1) |
| live_request_to_ack_ms | 1951.8 [1951.8 .. 1951.8] (n=1) |
| live_request_to_durable_ms | 3024.1 [3024.1 .. 3024.1] (n=1) |
| live_ops_before_durable | 91 [91 .. 91] (n=1) |
| stop_request_to_ack_ms | 1140.9 [1140.9 .. 1140.9] (n=1) |
| restore_to_first_op_ms | 3224.6 [3224.6 .. 3224.6] (n=1) |
| source_full_check_ms | 138.2 [138.2 .. 138.2] (n=1) |
| restore_full_check_ms | 142.0 [142.0 .. 142.0] (n=1) |
| live_restore_to_ready_ms | 2777.8 [2777.8 .. 2777.8] (n=1) |
| live_restore_to_verified_ms | 2923.3 [2923.3 .. 2923.3] (n=1) |
| clone_to_ready_ms | 2999.7 [2999.7 .. 2999.7] (n=1) |
| clone_to_verified_ms | 3147.8 [3147.8 .. 3147.8] (n=1) |
| clone_helper_resume_ms | 2917.0 [2917.0 .. 2917.0] (n=1) |
| clone_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| clone_source_longest_gap_ms | 10.7 [10.7 .. 10.7] (n=1) |
| clone_device_used_bytes | 994.0 MiB [994.0 MiB .. 994.0 MiB] (n=1) |
| restore_message_to_ready_ms | 3196.7 [3196.7 .. 3196.7] (n=1) |
| helper_resume_ms | 3137.0 [3137.0 .. 3137.0] (n=1) |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files | 297 [297 .. 297] (n=1) |
| stop_durable_listing_ms | 3.5 [3.5 .. 3.5] (n=1) |
| restore_disk_read_bytes | 79.3 MiB [79.3 MiB .. 79.3 MiB] (n=1) |
| live_restore_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| restore_read_calls | 805 [805 .. 805] (n=1) |
| restore_read_call_bytes | 94.1 MiB [94.1 MiB .. 94.1 MiB] (n=1) |
| backing_page_in_calls | 111410 [111410 .. 111410] (n=1) |
| backing_pages_faulted | 18405 [18405 .. 18405] (n=1) |
| backing_blob_reads | 372 [372 .. 372] (n=1) |
| backing_read_bytes | 71.9 MiB [71.9 MiB .. 71.9 MiB] (n=1) |
| cache_dropped_bytes | 165.1 MiB [165.1 MiB .. 165.1 MiB] (n=1) |
| source_peak_rss_bytes | 1014.2 MiB [1014.2 MiB .. 1014.2 MiB] (n=1) |
| restore_peak_rss_bytes | 782.9 MiB [782.9 MiB .. 782.9 MiB] (n=1) |
| source_pss_bytes | 252.9 MiB [252.9 MiB .. 252.9 MiB] (n=1) |
| restore_pss_bytes | 204.0 MiB [204.0 MiB .. 204.0 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 2.5 [2.5 .. 2.5] (n=1) |
exit=0

######## n1-4g-clone-cold
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --json <out>/n1-4g-clone-cold.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --json <out>/n1-4g-clone-cold.json`
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11133.4 stop_to_durable_ms=13171.9 restore_to_ready_ms=34749.5 restore_to_verified_ms=40377.5
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11133.4 [11133.4 .. 11133.4] (n=1) |
| **score** stop_to_durable_ms | 13171.9 [13171.9 .. 13171.9] (n=1) |
| **score** restore_to_ready_ms | 34749.5 [34749.5 .. 34749.5] (n=1) |
| **score** restore_to_verified_ms | 40377.5 [40377.5 .. 40377.5] (n=1) |
| live_request_to_ack_ms | 11158.6 [11158.6 .. 11158.6] (n=1) |
| live_request_to_durable_ms | 16239.8 [16239.8 .. 16239.8] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 8771.6 [8771.6 .. 8771.6] (n=1) |
| restore_to_first_op_ms | 34749.0 [34749.0 .. 34749.0] (n=1) |
| source_full_check_ms | 5168.5 [5168.5 .. 5168.5] (n=1) |
| restore_full_check_ms | 5628.6 [5628.6 .. 5628.6] (n=1) |
| live_restore_to_ready_ms | 34518.6 [34518.6 .. 34518.6] (n=1) |
| live_restore_to_verified_ms | 39745.3 [39745.3 .. 39745.3] (n=1) |
| clone_to_ready_ms | 34631.2 [34631.2 .. 34631.2] (n=1) |
| clone_to_verified_ms | 39912.5 [39912.5 .. 39912.5] (n=1) |
| clone_helper_resume_ms | 34546.0 [34546.0 .. 34546.0] (n=1) |
| clone_disk_read_bytes | 4111.4 MiB [4111.4 MiB .. 4111.4 MiB] (n=1) |
| clone_source_longest_gap_ms | 24.2 [24.2 .. 24.2] (n=1) |
| clone_device_used_bytes | 9058.0 MiB [9058.0 MiB .. 9058.0 MiB] (n=1) |
| restore_message_to_ready_ms | 34727.5 [34727.5 .. 34727.5] (n=1) |
| helper_resume_ms | 34665.0 [34665.0 .. 34665.0] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.8 MiB [4123.8 MiB .. 4123.8 MiB] (n=1) |
| stop_snapshot_files | 797 [797 .. 797] (n=1) |
| stop_durable_listing_ms | 12.1 [12.1 .. 12.1] (n=1) |
| restore_disk_read_bytes | 4111.2 MiB [4111.2 MiB .. 4111.2 MiB] (n=1) |
| live_restore_disk_read_bytes | 4111.1 MiB [4111.1 MiB .. 4111.1 MiB] (n=1) |
| restore_read_calls | 16947 [16947 .. 16947] (n=1) |
| restore_read_call_bytes | 4126.2 MiB [4126.2 MiB .. 4126.2 MiB] (n=1) |
| backing_page_in_calls | 127537 [127537 .. 127537] (n=1) |
| backing_pages_faulted | 1050643 [1050643 .. 1050643] (n=1) |
| backing_blob_reads | 16498 [16498 .. 16498] (n=1) |
| backing_read_bytes | 4104.1 MiB [4104.1 MiB .. 4104.1 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10107.4 MiB [10107.4 MiB .. 10107.4 MiB] (n=1) |
| restore_peak_rss_bytes | 8868.2 MiB [8868.2 MiB .. 8868.2 MiB] (n=1) |
| source_pss_bytes | 4785.4 MiB [4785.4 MiB .. 4785.4 MiB] (n=1) |
| restore_pss_bytes | 4258.4 MiB [4258.4 MiB .. 4258.4 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 2.4 [2.4 .. 2.4] (n=1) |
exit=0

######## n2-4g-clone-warm
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --keep-cache --json <out>/n2-4g-clone-warm.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --keep-cache --json <out>/n2-4g-clone-warm.json`
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11146.8 stop_to_durable_ms=13107.5 restore_to_ready_ms=7742.6 restore_to_verified_ms=12937.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11146.8 [11146.8 .. 11146.8] (n=1) |
| **score** stop_to_durable_ms | 13107.5 [13107.5 .. 13107.5] (n=1) |
| **score** restore_to_ready_ms | 7742.6 [7742.6 .. 7742.6] (n=1) |
| **score** restore_to_verified_ms | 12937.0 [12937.0 .. 12937.0] (n=1) |
| live_request_to_ack_ms | 11170.7 [11170.7 .. 11170.7] (n=1) |
| live_request_to_durable_ms | 16274.2 [16274.2 .. 16274.2] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 8872.6 [8872.6 .. 8872.6] (n=1) |
| restore_to_first_op_ms | 7753.0 [7753.0 .. 7753.0] (n=1) |
| source_full_check_ms | 5176.2 [5176.2 .. 5176.2] (n=1) |
| restore_full_check_ms | 5184.0 [5184.0 .. 5184.0] (n=1) |
| live_restore_to_ready_ms | 7363.1 [7363.1 .. 7363.1] (n=1) |
| live_restore_to_verified_ms | 12539.5 [12539.5 .. 12539.5] (n=1) |
| clone_to_ready_ms | 7746.6 [7746.6 .. 7746.6] (n=1) |
| clone_to_verified_ms | 12916.9 [12916.9 .. 12916.9] (n=1) |
| clone_helper_resume_ms | 7698.0 [7698.0 .. 7698.0] (n=1) |
| clone_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| clone_source_longest_gap_ms | 24.4 [24.4 .. 24.4] (n=1) |
| clone_device_used_bytes | 9058.0 MiB [9058.0 MiB .. 9058.0 MiB] (n=1) |
| restore_message_to_ready_ms | 7720.9 [7720.9 .. 7720.9] (n=1) |
| helper_resume_ms | 7695.0 [7695.0 .. 7695.0] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_files | 798 [798 .. 798] (n=1) |
| stop_durable_listing_ms | 9.7 [9.7 .. 9.7] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 16953 [16953 .. 16953] (n=1) |
| restore_read_call_bytes | 4126.4 MiB [4126.4 MiB .. 4126.4 MiB] (n=1) |
| backing_page_in_calls | 127539 [127539 .. 127539] (n=1) |
| backing_pages_faulted | 1050732 [1050732 .. 1050732] (n=1) |
| backing_blob_reads | 16500 [16500 .. 16500] (n=1) |
| backing_read_bytes | 4104.4 MiB [4104.4 MiB .. 4104.4 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 10107.2 MiB [10107.2 MiB .. 10107.2 MiB] (n=1) |
| restore_peak_rss_bytes | 8868.3 MiB [8868.3 MiB .. 8868.3 MiB] (n=1) |
| source_pss_bytes | 4785.5 MiB [4785.5 MiB .. 4785.5 MiB] (n=1) |
| restore_pss_bytes | 4258.1 MiB [4258.1 MiB .. 4258.1 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 0.7 [0.7 .. 0.7] (n=1) |
exit=0

######## n3-16g-clone-cold
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --json <out>/n3-16g-clone-cold.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --json <out>/n3-16g-clone-cold.json`
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=39311.1 stop_to_durable_ms=48440.7 restore_to_ready_ms=125818.8 restore_to_verified_ms=146378.2
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 39311.1 [39311.1 .. 39311.1] (n=1) |
| **score** stop_to_durable_ms | 48440.7 [48440.7 .. 48440.7] (n=1) |
| **score** restore_to_ready_ms | 125818.8 [125818.8 .. 125818.8] (n=1) |
| **score** restore_to_verified_ms | 146378.2 [146378.2 .. 146378.2] (n=1) |
| live_request_to_ack_ms | 39311.4 [39311.4 .. 39311.4] (n=1) |
| live_request_to_durable_ms | 46477.1 [46477.1 .. 46477.1] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 32458.3 [32458.3 .. 32458.3] (n=1) |
| restore_to_first_op_ms | 125818.3 [125818.3 .. 125818.3] (n=1) |
| source_full_check_ms | 22050.3 [22050.3 .. 22050.3] (n=1) |
| restore_full_check_ms | 20559.9 [20559.9 .. 20559.9] (n=1) |
| live_restore_to_ready_ms | 130419.1 [130419.1 .. 130419.1] (n=1) |
| live_restore_to_verified_ms | 150932.1 [150932.1 .. 150932.1] (n=1) |
| clone_to_ready_ms | 127315.5 [127315.5 .. 127315.5] (n=1) |
| clone_to_verified_ms | 148923.4 [148923.4 .. 148923.4] (n=1) |
| clone_helper_resume_ms | 127231.0 [127231.0 .. 127231.0] (n=1) |
| clone_disk_read_bytes | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| clone_source_longest_gap_ms | 65.6 [65.6 .. 65.6] (n=1) |
| clone_device_used_bytes | 33634.0 MiB [33634.0 MiB .. 33634.0 MiB] (n=1) |
| restore_message_to_ready_ms | 125796.5 [125796.5 .. 125796.5] (n=1) |
| helper_resume_ms | 125733.0 [125733.0 .. 125733.0] (n=1) |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes | 16411.9 MiB [16411.9 MiB .. 16411.9 MiB] (n=1) |
| stop_snapshot_files | 2343 [2343 .. 2343] (n=1) |
| stop_durable_listing_ms | 30.8 [30.8 .. 30.8] (n=1) |
| restore_disk_read_bytes | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| live_restore_disk_read_bytes | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| restore_read_calls | 66141 [66141 .. 66141] (n=1) |
| restore_read_call_bytes | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls | 176689 [176689 .. 176689] (n=1) |
| backing_pages_faulted | 4196371 [4196371 .. 4196371] (n=1) |
| backing_blob_reads | 65650 [65650 .. 65650] (n=1) |
| backing_read_bytes | 16392.1 MiB [16392.1 MiB .. 16392.1 MiB] (n=1) |
| cache_dropped_bytes | 32805.5 MiB [32805.5 MiB .. 32805.5 MiB] (n=1) |
| source_peak_rss_bytes | 38103.0 MiB [38103.0 MiB .. 38103.0 MiB] (n=1) |
| restore_peak_rss_bytes | 33456.9 MiB [33456.9 MiB .. 33456.9 MiB] (n=1) |
| source_pss_bytes | 18786.3 MiB [18786.3 MiB .. 18786.3 MiB] (n=1) |
| restore_pss_bytes | 16557.3 MiB [16557.3 MiB .. 16557.3 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 2.3 [2.3 .. 2.3] (n=1) |
exit=0

######## n4-16g-clone-warm
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --keep-cache --json <out>/n4-16g-clone-warm.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --keep-cache --json <out>/n4-16g-clone-warm.json`
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=39930.6 stop_to_durable_ms=48927.5 restore_to_ready_ms=22828.4 restore_to_verified_ms=43346.4
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 39930.6 [39930.6 .. 39930.6] (n=1) |
| **score** stop_to_durable_ms | 48927.5 [48927.5 .. 48927.5] (n=1) |
| **score** restore_to_ready_ms | 22828.4 [22828.4 .. 22828.4] (n=1) |
| **score** restore_to_verified_ms | 43346.4 [43346.4 .. 43346.4] (n=1) |
| live_request_to_ack_ms | 39930.6 [39930.6 .. 39930.6] (n=1) |
| live_request_to_durable_ms | 51238.0 [51238.0 .. 51238.0] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 33372.7 [33372.7 .. 33372.7] (n=1) |
| restore_to_first_op_ms | 22826.6 [22826.6 .. 22826.6] (n=1) |
| source_full_check_ms | 20489.6 [20489.6 .. 20489.6] (n=1) |
| restore_full_check_ms | 20519.7 [20519.7 .. 20519.7] (n=1) |
| live_restore_to_ready_ms | 26506.5 [26506.5 .. 26506.5] (n=1) |
| live_restore_to_verified_ms | 47049.8 [47049.8 .. 47049.8] (n=1) |
| clone_to_ready_ms | 25620.2 [25620.2 .. 25620.2] (n=1) |
| clone_to_verified_ms | 46124.4 [46124.4 .. 46124.4] (n=1) |
| clone_helper_resume_ms | 25572.0 [25572.0 .. 25572.0] (n=1) |
| clone_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| clone_source_longest_gap_ms | 65.7 [65.7 .. 65.7] (n=1) |
| clone_device_used_bytes | 33634.0 MiB [33634.0 MiB .. 33634.0 MiB] (n=1) |
| restore_message_to_ready_ms | 22806.3 [22806.3 .. 22806.3] (n=1) |
| helper_resume_ms | 22780.0 [22780.0 .. 22780.0] (n=1) |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes | 16411.9 MiB [16411.9 MiB .. 16411.9 MiB] (n=1) |
| stop_snapshot_files | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms | 30.9 [30.9 .. 30.9] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 66140 [66140 .. 66140] (n=1) |
| restore_read_call_bytes | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls | 176692 [176692 .. 176692] (n=1) |
| backing_pages_faulted | 4196556 [4196556 .. 4196556] (n=1) |
| backing_blob_reads | 65653 [65653 .. 65653] (n=1) |
| backing_read_bytes | 16392.8 MiB [16392.8 MiB .. 16392.8 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 38103.1 MiB [38103.1 MiB .. 38103.1 MiB] (n=1) |
| restore_peak_rss_bytes | 33457.8 MiB [33457.8 MiB .. 33457.8 MiB] (n=1) |
| source_pss_bytes | 18787.2 MiB [18787.2 MiB .. 18787.2 MiB] (n=1) |
| restore_pss_bytes | 16557.5 MiB [16557.5 MiB .. 16557.5 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 0.7 [0.7 .. 0.7] (n=1) |
exit=0

######## n5-40g-clone-nofit
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 40GiB --keep-cache --json <out>/n5-40g-clone-nofit.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 40GiB --keep-cache --json <out>/n5-40g-clone-nofit.json`
gpu-parity [warden 40960MiB run=0]: live_interruption_ms=95161.1 stop_to_durable_ms=100078.5 restore_to_ready_ms=56730.0 restore_to_verified_ms=108014.7
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 40 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 95161.1 [95161.1 .. 95161.1] (n=1) |
| **score** stop_to_durable_ms | 100078.5 [100078.5 .. 100078.5] (n=1) |
| **score** restore_to_ready_ms | 56730.0 [56730.0 .. 56730.0] (n=1) |
| **score** restore_to_verified_ms | 108014.7 [108014.7 .. 108014.7] (n=1) |
| live_request_to_ack_ms | 95160.0 [95160.0 .. 95160.0] (n=1) |
| live_request_to_durable_ms | 102361.9 [102361.9 .. 102361.9] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 80911.7 [80911.7 .. 80911.7] (n=1) |
| restore_to_first_op_ms | 56728.3 [56728.3 .. 56728.3] (n=1) |
| source_full_check_ms | 51345.2 [51345.2 .. 51345.2] (n=1) |
| restore_full_check_ms | 51286.4 [51286.4 .. 51286.4] (n=1) |
| live_restore_to_ready_ms | 58747.9 [58747.9 .. 58747.9] (n=1) |
| live_restore_to_verified_ms | 109975.7 [109975.7 .. 109975.7] (n=1) |
| clone_to_ready_ms | unavailable: 43405803520 bytes used + 42949672960 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_to_verified_ms | unavailable: 43405803520 bytes used + 42949672960 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_helper_resume_ms | unavailable: 43405803520 bytes used + 42949672960 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_disk_read_bytes | unavailable: 43405803520 bytes used + 42949672960 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_source_longest_gap_ms | unavailable: 43405803520 bytes used + 42949672960 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_device_used_bytes | unavailable: 43405803520 bytes used + 42949672960 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| restore_message_to_ready_ms | 56706.9 [56706.9 .. 56706.9] (n=1) |
| helper_resume_ms | 56679.0 [56679.0 .. 56679.0] (n=1) |
| device_bytes | 40960.0 MiB [40960.0 MiB .. 40960.0 MiB] (n=1) |
| live_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_bytes | 40988.0 MiB [40988.0 MiB .. 40988.0 MiB] (n=1) |
| stop_snapshot_files | 5466 [5466 .. 5466] (n=1) |
| stop_durable_listing_ms | 112.9 [112.9 .. 112.9] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 164552 [164552 .. 164552] (n=1) |
| restore_read_call_bytes | 40990.5 MiB [40990.5 MiB .. 40990.5 MiB] (n=1) |
| backing_page_in_calls | 274996 [274996 .. 274996] (n=1) |
| backing_pages_faulted | 10488003 [10488003 .. 10488003] (n=1) |
| backing_blob_reads | 163957 [163957 .. 163957] (n=1) |
| backing_read_bytes | 40968.8 MiB [40968.8 MiB .. 40968.8 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 92641.0 MiB [92641.0 MiB .. 92641.0 MiB] (n=1) |
| restore_peak_rss_bytes | 82662.5 MiB [82662.5 MiB .. 82662.5 MiB] (n=1) |
| source_pss_bytes | 46047.6 MiB [46047.6 MiB .. 46047.6 MiB] (n=1) |
| restore_pss_bytes | 41183.4 MiB [41183.4 MiB .. 41183.4 MiB] (n=1) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.7 [0.7 .. 0.7] (n=1) |
exit=0
```

</details>

<details>
<summary>Raw output of commands 7 to 10 in the order they ran, with the same omissions and replacements; then the output of the checks at `757ccee0` (click to expand)</summary>

```text
######## l3-64m-clone
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 64MiB --json <out>/l3-64m-clone.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 64MiB --json <out>/l3-64m-clone.json`
gpu-parity [warden 64MiB run=0]: live_interruption_ms=1903.5 stop_to_durable_ms=1628.4 restore_to_ready_ms=2948.7 restore_to_verified_ms=3109.4
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 1903.5 [1903.5 .. 1903.5] (n=1) |
| **score** stop_to_durable_ms | 1628.4 [1628.4 .. 1628.4] (n=1) |
| **score** restore_to_ready_ms | 2948.7 [2948.7 .. 2948.7] (n=1) |
| **score** restore_to_verified_ms | 3109.4 [3109.4 .. 3109.4] (n=1) |
| live_request_to_ack_ms | 1943.5 [1943.5 .. 1943.5] (n=1) |
| live_request_to_durable_ms | 3052.1 [3052.1 .. 3052.1] (n=1) |
| live_ops_before_durable | 96 [96 .. 96] (n=1) |
| stop_request_to_ack_ms | 1168.3 [1168.3 .. 1168.3] (n=1) |
| restore_to_first_op_ms | 2960.4 [2960.4 .. 2960.4] (n=1) |
| source_full_check_ms | 138.5 [138.5 .. 138.5] (n=1) |
| restore_full_check_ms | 149.0 [149.0 .. 149.0] (n=1) |
| live_restore_to_ready_ms | 3266.0 [3266.0 .. 3266.0] (n=1) |
| live_restore_to_verified_ms | 3411.7 [3411.7 .. 3411.7] (n=1) |
| clone_to_ready_ms | 3079.7 [3079.7 .. 3079.7] (n=1) |
| clone_to_verified_ms | 3233.2 [3233.2 .. 3233.2] (n=1) |
| clone_helper_resume_ms | 2995.0 [2995.0 .. 2995.0] (n=1) |
| clone_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| clone_source_longest_gap_ms | 10.9 [10.9 .. 10.9] (n=1) |
| clone_device_used_bytes | 994.0 MiB [994.0 MiB .. 994.0 MiB] (n=1) |
| restore_message_to_ready_ms | 2926.3 [2926.3 .. 2926.3] (n=1) |
| helper_resume_ms | 2864.0 [2864.0 .. 2864.0] (n=1) |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files | 296 [296 .. 296] (n=1) |
| stop_durable_listing_ms | 6.5 [6.5 .. 6.5] (n=1) |
| restore_disk_read_bytes | 79.3 MiB [79.3 MiB .. 79.3 MiB] (n=1) |
| live_restore_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| restore_read_calls | 806 [806 .. 806] (n=1) |
| restore_read_call_bytes | 94.1 MiB [94.1 MiB .. 94.1 MiB] (n=1) |
| backing_page_in_calls | 111410 [111410 .. 111410] (n=1) |
| backing_pages_faulted | 18370 [18370 .. 18370] (n=1) |
| backing_blob_reads | 371 [371 .. 371] (n=1) |
| backing_read_bytes | 71.8 MiB [71.8 MiB .. 71.8 MiB] (n=1) |
| cache_dropped_bytes | 165.1 MiB [165.1 MiB .. 165.1 MiB] (n=1) |
| source_peak_rss_bytes | 1014.8 MiB [1014.8 MiB .. 1014.8 MiB] (n=1) |
| restore_peak_rss_bytes | 783.6 MiB [783.6 MiB .. 783.6 MiB] (n=1) |
| source_pss_bytes | 253.0 MiB [253.0 MiB .. 253.0 MiB] (n=1) |
| restore_pss_bytes | 204.0 MiB [204.0 MiB .. 204.0 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 5.0 [5.0 .. 5.0] (n=1) |
exit=0

######## l4-4g-clone-warm
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --keep-cache --json <out>/l4-4g-clone-warm.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --keep-cache --json <out>/l4-4g-clone-warm.json`
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11024.3 stop_to_durable_ms=13601.7 restore_to_ready_ms=8496.6 restore_to_verified_ms=13696.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11024.3 [11024.3 .. 11024.3] (n=1) |
| **score** stop_to_durable_ms | 13601.7 [13601.7 .. 13601.7] (n=1) |
| **score** restore_to_ready_ms | 8496.6 [8496.6 .. 8496.6] (n=1) |
| **score** restore_to_verified_ms | 13696.0 [13696.0 .. 13696.0] (n=1) |
| live_request_to_ack_ms | 11059.6 [11059.6 .. 11059.6] (n=1) |
| live_request_to_durable_ms | 15892.6 [15892.6 .. 15892.6] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 9241.1 [9241.1 .. 9241.1] (n=1) |
| restore_to_first_op_ms | 8493.3 [8493.3 .. 8493.3] (n=1) |
| source_full_check_ms | 5172.7 [5172.7 .. 5172.7] (n=1) |
| restore_full_check_ms | 5202.7 [5202.7 .. 5202.7] (n=1) |
| live_restore_to_ready_ms | 7388.5 [7388.5 .. 7388.5] (n=1) |
| live_restore_to_verified_ms | 12631.7 [12631.7 .. 12631.7] (n=1) |
| clone_to_ready_ms | 8977.9 [8977.9 .. 8977.9] (n=1) |
| clone_to_verified_ms | 14233.7 [14233.7 .. 14233.7] (n=1) |
| clone_helper_resume_ms | 8929.0 [8929.0 .. 8929.0] (n=1) |
| clone_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| clone_source_longest_gap_ms | 27.7 [27.7 .. 27.7] (n=1) |
| clone_device_used_bytes | 9058.0 MiB [9058.0 MiB .. 9058.0 MiB] (n=1) |
| restore_message_to_ready_ms | 8474.5 [8474.5 .. 8474.5] (n=1) |
| helper_resume_ms | 8446.0 [8446.0 .. 8446.0] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.8 MiB [4123.8 MiB .. 4123.8 MiB] (n=1) |
| stop_snapshot_files | 795 [795 .. 795] (n=1) |
| stop_durable_listing_ms | 10.0 [10.0 .. 10.0] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 16951 [16951 .. 16951] (n=1) |
| restore_read_call_bytes | 4126.3 MiB [4126.3 MiB .. 4126.3 MiB] (n=1) |
| backing_page_in_calls | 127540 [127540 .. 127540] (n=1) |
| backing_pages_faulted | 1050826 [1050826 .. 1050826] (n=1) |
| backing_blob_reads | 16501 [16501 .. 16501] (n=1) |
| backing_read_bytes | 4104.8 MiB [4104.8 MiB .. 4104.8 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 10108.3 MiB [10108.3 MiB .. 10108.3 MiB] (n=1) |
| restore_peak_rss_bytes | 8868.6 MiB [8868.6 MiB .. 8868.6 MiB] (n=1) |
| source_pss_bytes | 4785.8 MiB [4785.8 MiB .. 4785.8 MiB] (n=1) |
| restore_pss_bytes | 4258.3 MiB [4258.3 MiB .. 4258.3 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 5.6 [5.6 .. 5.6] (n=1) |
exit=0

######## l5-4g-clone-cold
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --json <out>/l5-4g-clone-cold.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --json <out>/l5-4g-clone-cold.json`
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=10884.2 stop_to_durable_ms=13375.5 restore_to_ready_ms=34173.2 restore_to_verified_ms=39412.2
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 10884.2 [10884.2 .. 10884.2] (n=1) |
| **score** stop_to_durable_ms | 13375.5 [13375.5 .. 13375.5] (n=1) |
| **score** restore_to_ready_ms | 34173.2 [34173.2 .. 34173.2] (n=1) |
| **score** restore_to_verified_ms | 39412.2 [39412.2 .. 39412.2] (n=1) |
| live_request_to_ack_ms | 10910.7 [10910.7 .. 10910.7] (n=1) |
| live_request_to_durable_ms | 15056.8 [15056.8 .. 15056.8] (n=1) |
| live_ops_before_durable | 2 [2 .. 2] (n=1) |
| stop_request_to_ack_ms | 9018.3 [9018.3 .. 9018.3] (n=1) |
| restore_to_first_op_ms | 34173.0 [34173.0 .. 34173.0] (n=1) |
| source_full_check_ms | 5187.2 [5187.2 .. 5187.2] (n=1) |
| restore_full_check_ms | 5239.2 [5239.2 .. 5239.2] (n=1) |
| live_restore_to_ready_ms | 33789.9 [33789.9 .. 33789.9] (n=1) |
| live_restore_to_verified_ms | 38983.5 [38983.5 .. 38983.5] (n=1) |
| clone_to_ready_ms | 34471.1 [34471.1 .. 34471.1] (n=1) |
| clone_to_verified_ms | 39677.4 [39677.4 .. 39677.4] (n=1) |
| clone_helper_resume_ms | 34384.0 [34384.0 .. 34384.0] (n=1) |
| clone_disk_read_bytes | 4111.4 MiB [4111.4 MiB .. 4111.4 MiB] (n=1) |
| clone_source_longest_gap_ms | 24.3 [24.3 .. 24.3] (n=1) |
| clone_device_used_bytes | 9058.0 MiB [9058.0 MiB .. 9058.0 MiB] (n=1) |
| restore_message_to_ready_ms | 34150.8 [34150.8 .. 34150.8] (n=1) |
| helper_resume_ms | 34088.0 [34088.0 .. 34088.0] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.8 MiB [4123.8 MiB .. 4123.8 MiB] (n=1) |
| stop_snapshot_files | 794 [794 .. 794] (n=1) |
| stop_durable_listing_ms | 10.2 [10.2 .. 10.2] (n=1) |
| restore_disk_read_bytes | 4111.4 MiB [4111.4 MiB .. 4111.4 MiB] (n=1) |
| live_restore_disk_read_bytes | 4111.4 MiB [4111.4 MiB .. 4111.4 MiB] (n=1) |
| restore_read_calls | 16949 [16949 .. 16949] (n=1) |
| restore_read_call_bytes | 4126.2 MiB [4126.2 MiB .. 4126.2 MiB] (n=1) |
| backing_page_in_calls | 127536 [127536 .. 127536] (n=1) |
| backing_pages_faulted | 1050643 [1050643 .. 1050643] (n=1) |
| backing_blob_reads | 16498 [16498 .. 16498] (n=1) |
| backing_read_bytes | 4104.1 MiB [4104.1 MiB .. 4104.1 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10107.6 MiB [10107.6 MiB .. 10107.6 MiB] (n=1) |
| restore_peak_rss_bytes | 8868.4 MiB [8868.4 MiB .. 8868.4 MiB] (n=1) |
| source_pss_bytes | 4786.1 MiB [4786.1 MiB .. 4786.1 MiB] (n=1) |
| restore_pss_bytes | 4258.2 MiB [4258.2 MiB .. 4258.2 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 3.0 [3.0 .. 3.0] (n=1) |
exit=0

######## l6-16g-clone-warm
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --keep-cache --json <out>/l6-16g-clone-warm.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --keep-cache --json <out>/l6-16g-clone-warm.json`
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=38958.8 stop_to_durable_ms=48435.3 restore_to_ready_ms=24456.3 restore_to_verified_ms=45036.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 38958.8 [38958.8 .. 38958.8] (n=1) |
| **score** stop_to_durable_ms | 48435.3 [48435.3 .. 48435.3] (n=1) |
| **score** restore_to_ready_ms | 24456.3 [24456.3 .. 24456.3] (n=1) |
| **score** restore_to_verified_ms | 45036.6 [45036.6 .. 45036.6] (n=1) |
| live_request_to_ack_ms | 38959.7 [38959.7 .. 38959.7] (n=1) |
| live_request_to_durable_ms | 46543.3 [46543.3 .. 46543.3] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 32563.8 [32563.8 .. 32563.8] (n=1) |
| restore_to_first_op_ms | 24455.0 [24455.0 .. 24455.0] (n=1) |
| source_full_check_ms | 20480.3 [20480.3 .. 20480.3] (n=1) |
| restore_full_check_ms | 20581.6 [20581.6 .. 20581.6] (n=1) |
| live_restore_to_ready_ms | 22352.4 [22352.4 .. 22352.4] (n=1) |
| live_restore_to_verified_ms | 42863.3 [42863.3 .. 42863.3] (n=1) |
| clone_to_ready_ms | 22686.0 [22686.0 .. 22686.0] (n=1) |
| clone_to_verified_ms | 43255.5 [43255.5 .. 43255.5] (n=1) |
| clone_helper_resume_ms | 22639.0 [22639.0 .. 22639.0] (n=1) |
| clone_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| clone_source_longest_gap_ms | 65.7 [65.7 .. 65.7] (n=1) |
| clone_device_used_bytes | 33634.0 MiB [33634.0 MiB .. 33634.0 MiB] (n=1) |
| restore_message_to_ready_ms | 24434.4 [24434.4 .. 24434.4] (n=1) |
| helper_resume_ms | 24409.0 [24409.0 .. 24409.0] (n=1) |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes | 16411.9 MiB [16411.9 MiB .. 16411.9 MiB] (n=1) |
| stop_snapshot_files | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms | 30.3 [30.3 .. 30.3] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 66148 [66148 .. 66148] (n=1) |
| restore_read_call_bytes | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls | 176691 [176691 .. 176691] (n=1) |
| backing_pages_faulted | 4196491 [4196491 .. 4196491] (n=1) |
| backing_blob_reads | 65652 [65652 .. 65652] (n=1) |
| backing_read_bytes | 16392.5 MiB [16392.5 MiB .. 16392.5 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 38105.4 MiB [38105.4 MiB .. 38105.4 MiB] (n=1) |
| restore_peak_rss_bytes | 33456.7 MiB [33456.7 MiB .. 33456.7 MiB] (n=1) |
| source_pss_bytes | 18787.7 MiB [18787.7 MiB .. 18787.7 MiB] (n=1) |
| restore_pss_bytes | 16557.4 MiB [16557.4 MiB .. 16557.4 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 0.8 [0.8 .. 0.8] (n=1) |
exit=0

######## checks at 757ccee0
19:52:36Z
fmt exit=0
test rvisor-bench gpu exit=0
test result: ok. 66 passed; 0 failed; 0 ignored; 0 measured; 40 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.06s
xtask check exit=0
==> All checks passed.
19:53:22Z
```

</details>

<details>
<summary>Raw output of commands 11 to 16 in the order they ran, with the same omissions and replacements; then the output of the checks at `57b02f70` (click to expand)</summary>

```text
######## aa1-64m-clone
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 64MiB --json <out>/aa1-64m-clone.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 64MiB --json <out>/aa1-64m-clone.json`
gpu-parity [warden 64MiB run=0]: live_interruption_ms=1909.0 stop_to_durable_ms=1584.5 restore_to_ready_ms=3021.4 restore_to_verified_ms=3170.7
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 1909.0 [1909.0 .. 1909.0] (n=1) |
| **score** stop_to_durable_ms | 1584.5 [1584.5 .. 1584.5] (n=1) |
| **score** restore_to_ready_ms | 3021.4 [3021.4 .. 3021.4] (n=1) |
| **score** restore_to_verified_ms | 3170.7 [3170.7 .. 3170.7] (n=1) |
| live_request_to_ack_ms | 1952.1 [1952.1 .. 1952.1] (n=1) |
| live_request_to_durable_ms | 2986.3 [2986.3 .. 2986.3] (n=1) |
| live_ops_before_durable | 88 [88 .. 88] (n=1) |
| stop_request_to_ack_ms | 1188.4 [1188.4 .. 1188.4] (n=1) |
| restore_to_first_op_ms | 3028.4 [3028.4 .. 3028.4] (n=1) |
| source_full_check_ms | 141.1 [141.1 .. 141.1] (n=1) |
| restore_full_check_ms | 142.4 [142.4 .. 142.4] (n=1) |
| live_restore_to_ready_ms | 3141.7 [3141.7 .. 3141.7] (n=1) |
| live_restore_to_verified_ms | 3290.1 [3290.1 .. 3290.1] (n=1) |
| clone_to_ready_ms | 3060.1 [3060.1 .. 3060.1] (n=1) |
| clone_to_verified_ms | 3211.9 [3211.9 .. 3211.9] (n=1) |
| clone_helper_resume_ms | 2979.0 [2979.0 .. 2979.0] (n=1) |
| clone_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| clone_source_longest_gap_ms | 10.7 [10.7 .. 10.7] (n=1) |
| clone_device_used_bytes | 994.0 MiB [994.0 MiB .. 994.0 MiB] (n=1) |
| restore_message_to_ready_ms | 2999.4 [2999.4 .. 2999.4] (n=1) |
| helper_resume_ms | 2938.0 [2938.0 .. 2938.0] (n=1) |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files | 294 [294 .. 294] (n=1) |
| stop_durable_listing_ms | 3.6 [3.6 .. 3.6] (n=1) |
| restore_disk_read_bytes | 79.3 MiB [79.3 MiB .. 79.3 MiB] (n=1) |
| live_restore_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| restore_read_calls | 803 [803 .. 803] (n=1) |
| restore_read_call_bytes | 94.0 MiB [94.0 MiB .. 94.0 MiB] (n=1) |
| backing_page_in_calls | 111411 [111411 .. 111411] (n=1) |
| backing_pages_faulted | 18457 [18457 .. 18457] (n=1) |
| backing_blob_reads | 373 [373 .. 373] (n=1) |
| backing_read_bytes | 72.1 MiB [72.1 MiB .. 72.1 MiB] (n=1) |
| cache_dropped_bytes | 165.1 MiB [165.1 MiB .. 165.1 MiB] (n=1) |
| source_peak_rss_bytes | 1012.8 MiB [1012.8 MiB .. 1012.8 MiB] (n=1) |
| restore_peak_rss_bytes | 782.2 MiB [782.2 MiB .. 782.2 MiB] (n=1) |
| source_pss_bytes | 252.8 MiB [252.8 MiB .. 252.8 MiB] (n=1) |
| restore_pss_bytes | 204.2 MiB [204.2 MiB .. 204.2 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 2.5 [2.5 .. 2.5] (n=1) |
exit=0

######## aa2-4g-clone-warm
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --keep-cache --json <out>/aa2-4g-clone-warm.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --keep-cache --json <out>/aa2-4g-clone-warm.json`
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=10792.6 stop_to_durable_ms=13045.6 restore_to_ready_ms=8151.2 restore_to_verified_ms=13376.8
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 10792.6 [10792.6 .. 10792.6] (n=1) |
| **score** stop_to_durable_ms | 13045.6 [13045.6 .. 13045.6] (n=1) |
| **score** restore_to_ready_ms | 8151.2 [8151.2 .. 8151.2] (n=1) |
| **score** restore_to_verified_ms | 13376.8 [13376.8 .. 13376.8] (n=1) |
| live_request_to_ack_ms | 10828.6 [10828.6 .. 10828.6] (n=1) |
| live_request_to_durable_ms | 15841.2 [15841.2 .. 15841.2] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 8954.7 [8954.7 .. 8954.7] (n=1) |
| restore_to_first_op_ms | 8148.9 [8148.9 .. 8148.9] (n=1) |
| source_full_check_ms | 5169.7 [5169.7 .. 5169.7] (n=1) |
| restore_full_check_ms | 5227.9 [5227.9 .. 5227.9] (n=1) |
| live_restore_to_ready_ms | 8088.7 [8088.7 .. 8088.7] (n=1) |
| live_restore_to_verified_ms | 13298.3 [13298.3 .. 13298.3] (n=1) |
| clone_to_ready_ms | 8421.7 [8421.7 .. 8421.7] (n=1) |
| clone_to_verified_ms | 13675.7 [13675.7 .. 13675.7] (n=1) |
| clone_helper_resume_ms | 8374.0 [8374.0 .. 8374.0] (n=1) |
| clone_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| clone_source_longest_gap_ms | 37.7 [37.7 .. 37.7] (n=1) |
| clone_device_used_bytes | 9058.0 MiB [9058.0 MiB .. 9058.0 MiB] (n=1) |
| restore_message_to_ready_ms | 8129.1 [8129.1 .. 8129.1] (n=1) |
| helper_resume_ms | 8103.0 [8103.0 .. 8103.0] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.8 MiB [4123.8 MiB .. 4123.8 MiB] (n=1) |
| stop_snapshot_files | 799 [799 .. 799] (n=1) |
| stop_durable_listing_ms | 10.3 [10.3 .. 10.3] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 16938 [16938 .. 16938] (n=1) |
| restore_read_call_bytes | 4126.1 MiB [4126.1 MiB .. 4126.1 MiB] (n=1) |
| backing_page_in_calls | 127540 [127540 .. 127540] (n=1) |
| backing_pages_faulted | 1050826 [1050826 .. 1050826] (n=1) |
| backing_blob_reads | 16501 [16501 .. 16501] (n=1) |
| backing_read_bytes | 4104.8 MiB [4104.8 MiB .. 4104.8 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 10107.3 MiB [10107.3 MiB .. 10107.3 MiB] (n=1) |
| restore_peak_rss_bytes | 8867.5 MiB [8867.5 MiB .. 8867.5 MiB] (n=1) |
| source_pss_bytes | 4786.0 MiB [4786.0 MiB .. 4786.0 MiB] (n=1) |
| restore_pss_bytes | 4258.4 MiB [4258.4 MiB .. 4258.4 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 6.5 [6.5 .. 6.5] (n=1) |
exit=0

######## aa3-4g-clone-cold
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --json <out>/aa3-4g-clone-cold.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 4GiB --json <out>/aa3-4g-clone-cold.json`
gpu-parity [warden 4096MiB run=0]: live_interruption_ms=11024.7 stop_to_durable_ms=13038.6 restore_to_ready_ms=34387.7 restore_to_verified_ms=40227.8
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 4 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 11024.7 [11024.7 .. 11024.7] (n=1) |
| **score** stop_to_durable_ms | 13038.6 [13038.6 .. 13038.6] (n=1) |
| **score** restore_to_ready_ms | 34387.7 [34387.7 .. 34387.7] (n=1) |
| **score** restore_to_verified_ms | 40227.8 [40227.8 .. 40227.8] (n=1) |
| live_request_to_ack_ms | 11061.0 [11061.0 .. 11061.0] (n=1) |
| live_request_to_durable_ms | 15915.5 [15915.5 .. 15915.5] (n=1) |
| live_ops_before_durable | 3 [3 .. 3] (n=1) |
| stop_request_to_ack_ms | 8832.3 [8832.3 .. 8832.3] (n=1) |
| restore_to_first_op_ms | 34403.8 [34403.8 .. 34403.8] (n=1) |
| source_full_check_ms | 5236.2 [5236.2 .. 5236.2] (n=1) |
| restore_full_check_ms | 5824.1 [5824.1 .. 5824.1] (n=1) |
| live_restore_to_ready_ms | 34496.5 [34496.5 .. 34496.5] (n=1) |
| live_restore_to_verified_ms | 39705.0 [39705.0 .. 39705.0] (n=1) |
| clone_to_ready_ms | 34015.1 [34015.1 .. 34015.1] (n=1) |
| clone_to_verified_ms | 39241.2 [39241.2 .. 39241.2] (n=1) |
| clone_helper_resume_ms | 33931.0 [33931.0 .. 33931.0] (n=1) |
| clone_disk_read_bytes | 4111.4 MiB [4111.4 MiB .. 4111.4 MiB] (n=1) |
| clone_source_longest_gap_ms | 27.7 [27.7 .. 27.7] (n=1) |
| clone_device_used_bytes | 9058.0 MiB [9058.0 MiB .. 9058.0 MiB] (n=1) |
| restore_message_to_ready_ms | 34365.6 [34365.6 .. 34365.6] (n=1) |
| helper_resume_ms | 34304.0 [34304.0 .. 34304.0] (n=1) |
| device_bytes | 4096.0 MiB [4096.0 MiB .. 4096.0 MiB] (n=1) |
| live_snapshot_bytes | 4123.7 MiB [4123.7 MiB .. 4123.7 MiB] (n=1) |
| stop_snapshot_bytes | 4123.8 MiB [4123.8 MiB .. 4123.8 MiB] (n=1) |
| stop_snapshot_files | 796 [796 .. 796] (n=1) |
| stop_durable_listing_ms | 10.1 [10.1 .. 10.1] (n=1) |
| restore_disk_read_bytes | 4111.4 MiB [4111.4 MiB .. 4111.4 MiB] (n=1) |
| live_restore_disk_read_bytes | 4111.4 MiB [4111.4 MiB .. 4111.4 MiB] (n=1) |
| restore_read_calls | 16939 [16939 .. 16939] (n=1) |
| restore_read_call_bytes | 4126.1 MiB [4126.1 MiB .. 4126.1 MiB] (n=1) |
| backing_page_in_calls | 127538 [127538 .. 127538] (n=1) |
| backing_pages_faulted | 1050678 [1050678 .. 1050678] (n=1) |
| backing_blob_reads | 16499 [16499 .. 16499] (n=1) |
| backing_read_bytes | 4104.2 MiB [4104.2 MiB .. 4104.2 MiB] (n=1) |
| cache_dropped_bytes | 8229.3 MiB [8229.3 MiB .. 8229.3 MiB] (n=1) |
| source_peak_rss_bytes | 10105.6 MiB [10105.6 MiB .. 10105.6 MiB] (n=1) |
| restore_peak_rss_bytes | 8866.3 MiB [8866.3 MiB .. 8866.3 MiB] (n=1) |
| source_pss_bytes | 4785.4 MiB [4785.4 MiB .. 4785.4 MiB] (n=1) |
| restore_pss_bytes | 4258.0 MiB [4258.0 MiB .. 4258.0 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 2.2 [2.2 .. 2.2] (n=1) |
exit=0

######## aa4-16g-clone-warm
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --keep-cache --json <out>/aa4-16g-clone-warm.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --keep-cache --json <out>/aa4-16g-clone-warm.json`
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=39669.7 stop_to_durable_ms=47958.7 restore_to_ready_ms=22916.7 restore_to_verified_ms=43409.5
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 39669.7 [39669.7 .. 39669.7] (n=1) |
| **score** stop_to_durable_ms | 47958.7 [47958.7 .. 47958.7] (n=1) |
| **score** restore_to_ready_ms | 22916.7 [22916.7 .. 22916.7] (n=1) |
| **score** restore_to_verified_ms | 43409.5 [43409.5 .. 43409.5] (n=1) |
| live_request_to_ack_ms | 39667.3 [39667.3 .. 39667.3] (n=1) |
| live_request_to_durable_ms | 47112.4 [47112.4 .. 47112.4] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 32523.4 [32523.4 .. 32523.4] (n=1) |
| restore_to_first_op_ms | 22915.0 [22915.0 .. 22915.0] (n=1) |
| source_full_check_ms | 20676.9 [20676.9 .. 20676.9] (n=1) |
| restore_full_check_ms | 20494.5 [20494.5 .. 20494.5] (n=1) |
| live_restore_to_ready_ms | 21858.5 [21858.5 .. 21858.5] (n=1) |
| live_restore_to_verified_ms | 42335.4 [42335.4 .. 42335.4] (n=1) |
| clone_to_ready_ms | 24041.6 [24041.6 .. 24041.6] (n=1) |
| clone_to_verified_ms | 44718.7 [44718.7 .. 44718.7] (n=1) |
| clone_helper_resume_ms | 23994.0 [23994.0 .. 23994.0] (n=1) |
| clone_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| clone_source_longest_gap_ms | 65.6 [65.6 .. 65.6] (n=1) |
| clone_device_used_bytes | 33634.0 MiB [33634.0 MiB .. 33634.0 MiB] (n=1) |
| restore_message_to_ready_ms | 22894.3 [22894.3 .. 22894.3] (n=1) |
| helper_resume_ms | 22869.0 [22869.0 .. 22869.0] (n=1) |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes | 16411.9 MiB [16411.9 MiB .. 16411.9 MiB] (n=1) |
| stop_snapshot_files | 2344 [2344 .. 2344] (n=1) |
| stop_durable_listing_ms | 30.7 [30.7 .. 30.7] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 66139 [66139 .. 66139] (n=1) |
| restore_read_call_bytes | 16414.2 MiB [16414.2 MiB .. 16414.2 MiB] (n=1) |
| backing_page_in_calls | 176692 [176692 .. 176692] (n=1) |
| backing_pages_faulted | 4196556 [4196556 .. 4196556] (n=1) |
| backing_blob_reads | 65653 [65653 .. 65653] (n=1) |
| backing_read_bytes | 16392.8 MiB [16392.8 MiB .. 16392.8 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 38103.2 MiB [38103.2 MiB .. 38103.2 MiB] (n=1) |
| restore_peak_rss_bytes | 33457.0 MiB [33457.0 MiB .. 33457.0 MiB] (n=1) |
| source_pss_bytes | 18786.8 MiB [18786.8 MiB .. 18786.8 MiB] (n=1) |
| restore_pss_bytes | 16557.6 MiB [16557.6 MiB .. 16557.6 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 0.7 [0.7 .. 0.7] (n=1) |
exit=0

######## aa5-16g-clone-cold
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --json <out>/aa5-16g-clone-cold.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 16GiB --json <out>/aa5-16g-clone-cold.json`
gpu-parity [warden 16384MiB run=0]: live_interruption_ms=38815.8 stop_to_durable_ms=46241.5 restore_to_ready_ms=125887.9 restore_to_verified_ms=146579.6
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 16 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 38815.8 [38815.8 .. 38815.8] (n=1) |
| **score** stop_to_durable_ms | 46241.5 [46241.5 .. 46241.5] (n=1) |
| **score** restore_to_ready_ms | 125887.9 [125887.9 .. 125887.9] (n=1) |
| **score** restore_to_verified_ms | 146579.6 [146579.6 .. 146579.6] (n=1) |
| live_request_to_ack_ms | 38816.3 [38816.3 .. 38816.3] (n=1) |
| live_request_to_durable_ms | 47474.9 [47474.9 .. 47474.9] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 33660.2 [33660.2 .. 33660.2] (n=1) |
| restore_to_first_op_ms | 125888.6 [125888.6 .. 125888.6] (n=1) |
| source_full_check_ms | 20603.3 [20603.3 .. 20603.3] (n=1) |
| restore_full_check_ms | 20691.0 [20691.0 .. 20691.0] (n=1) |
| live_restore_to_ready_ms | 128022.4 [128022.4 .. 128022.4] (n=1) |
| live_restore_to_verified_ms | 148552.5 [148552.5 .. 148552.5] (n=1) |
| clone_to_ready_ms | 126460.9 [126460.9 .. 126460.9] (n=1) |
| clone_to_verified_ms | 147039.1 [147039.1 .. 147039.1] (n=1) |
| clone_helper_resume_ms | 126373.0 [126373.0 .. 126373.0] (n=1) |
| clone_disk_read_bytes | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| clone_source_longest_gap_ms | 65.9 [65.9 .. 65.9] (n=1) |
| clone_device_used_bytes | 33634.0 MiB [33634.0 MiB .. 33634.0 MiB] (n=1) |
| restore_message_to_ready_ms | 125866.0 [125866.0 .. 125866.0] (n=1) |
| helper_resume_ms | 125803.0 [125803.0 .. 125803.0] (n=1) |
| device_bytes | 16384.0 MiB [16384.0 MiB .. 16384.0 MiB] (n=1) |
| live_snapshot_bytes | 16411.8 MiB [16411.8 MiB .. 16411.8 MiB] (n=1) |
| stop_snapshot_bytes | 16411.9 MiB [16411.9 MiB .. 16411.9 MiB] (n=1) |
| stop_snapshot_files | 2343 [2343 .. 2343] (n=1) |
| stop_durable_listing_ms | 30.6 [30.6 .. 30.6] (n=1) |
| restore_disk_read_bytes | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| live_restore_disk_read_bytes | 16399.6 MiB [16399.6 MiB .. 16399.6 MiB] (n=1) |
| restore_read_calls | 66140 [66140 .. 66140] (n=1) |
| restore_read_call_bytes | 16414.3 MiB [16414.3 MiB .. 16414.3 MiB] (n=1) |
| backing_page_in_calls | 176688 [176688 .. 176688] (n=1) |
| backing_pages_faulted | 4196371 [4196371 .. 4196371] (n=1) |
| backing_blob_reads | 65650 [65650 .. 65650] (n=1) |
| backing_read_bytes | 16392.1 MiB [16392.1 MiB .. 16392.1 MiB] (n=1) |
| cache_dropped_bytes | 32805.5 MiB [32805.5 MiB .. 32805.5 MiB] (n=1) |
| source_peak_rss_bytes | 38103.1 MiB [38103.1 MiB .. 38103.1 MiB] (n=1) |
| restore_peak_rss_bytes | 33456.9 MiB [33456.9 MiB .. 33456.9 MiB] (n=1) |
| source_pss_bytes | 18786.7 MiB [18786.7 MiB .. 18786.7 MiB] (n=1) |
| restore_pss_bytes | 16557.2 MiB [16557.2 MiB .. 16557.2 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 2.2 [2.2 .. 2.2] (n=1) |
exit=0

######## aa6-24g-clone-nofit
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 24GiB --keep-cache --json <out>/aa6-24g-clone-nofit.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 24GiB --keep-cache --json <out>/aa6-24g-clone-nofit.json`
gpu-parity [warden 24576MiB run=0]: live_interruption_ms=57868.9 stop_to_durable_ms=67215.6 restore_to_ready_ms=38887.9 restore_to_verified_ms=69864.9
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 24 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 57868.9 [57868.9 .. 57868.9] (n=1) |
| **score** stop_to_durable_ms | 67215.6 [67215.6 .. 67215.6] (n=1) |
| **score** restore_to_ready_ms | 38887.9 [38887.9 .. 38887.9] (n=1) |
| **score** restore_to_verified_ms | 69864.9 [69864.9 .. 69864.9] (n=1) |
| live_request_to_ack_ms | 57868.5 [57868.5 .. 57868.5] (n=1) |
| live_request_to_durable_ms | 71651.5 [71651.5 .. 71651.5] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 48986.9 [48986.9 .. 48986.9] (n=1) |
| restore_to_first_op_ms | 38885.4 [38885.4 .. 38885.4] (n=1) |
| source_full_check_ms | 30792.5 [30792.5 .. 30792.5] (n=1) |
| restore_full_check_ms | 30979.5 [30979.5 .. 30979.5] (n=1) |
| live_restore_to_ready_ms | 38420.8 [38420.8 .. 38420.8] (n=1) |
| live_restore_to_verified_ms | 69089.7 [69089.7 .. 69089.7] (n=1) |
| clone_to_ready_ms | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_to_verified_ms | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_helper_resume_ms | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_disk_read_bytes | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_source_longest_gap_ms | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_device_used_bytes | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| restore_message_to_ready_ms | 38866.1 [38866.1 .. 38866.1] (n=1) |
| helper_resume_ms | 38838.0 [38838.0 .. 38838.0] (n=1) |
| device_bytes | 24576.0 MiB [24576.0 MiB .. 24576.0 MiB] (n=1) |
| live_snapshot_bytes | 24603.9 MiB [24603.9 MiB .. 24603.9 MiB] (n=1) |
| stop_snapshot_bytes | 24603.9 MiB [24603.9 MiB .. 24603.9 MiB] (n=1) |
| stop_snapshot_files | 3384 [3384 .. 3384] (n=1) |
| stop_durable_listing_ms | 48.4 [48.4 .. 48.4] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 98946 [98946 .. 98946] (n=1) |
| restore_read_call_bytes | 24606.2 MiB [24606.2 MiB .. 24606.2 MiB] (n=1) |
| backing_page_in_calls | 209460 [209460 .. 209460] (n=1) |
| backing_pages_faulted | 6293699 [6293699 .. 6293699] (n=1) |
| backing_blob_reads | 98421 [98421 .. 98421] (n=1) |
| backing_read_bytes | 24584.8 MiB [24584.8 MiB .. 24584.8 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 55328.2 MiB [55328.2 MiB .. 55328.2 MiB] (n=1) |
| restore_peak_rss_bytes | 49851.8 MiB [49851.8 MiB .. 49851.8 MiB] (n=1) |
| source_pss_bytes | 27391.1 MiB [27391.1 MiB .. 27391.1 MiB] (n=1) |
| restore_pss_bytes | 24760.3 MiB [24760.3 MiB .. 24760.3 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 3.5 [3.5 .. 3.5] (n=1) |
exit=0

######## checks at 57b02f70
21:05:30Z
fmt exit=0
scheduler build exit=0
test rvisor-bench exit=0
test result: ok. 120 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.57s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.12s
test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.10s
test result: ok. 14 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.39s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.41s
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
xtask check exit=0
==> All checks passed.
21:06:28Z
```

</details>

<details>
<summary>Raw output of commands 17 and 18 in the order they ran, with the same omissions and replacements; then the output of the checks at `9a10e54d` (click to expand)</summary>

```text
######## ak1-64m-clone
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 64MiB --json <out>/ak1-64m-clone.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 64MiB --json <out>/ak1-64m-clone.json`
gpu-parity [warden 64MiB run=0]: live_interruption_ms=1965.2 stop_to_durable_ms=1662.4 restore_to_ready_ms=2984.6 restore_to_verified_ms=3137.5
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: dropped
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 64 MiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 1965.2 [1965.2 .. 1965.2] (n=1) |
| **score** stop_to_durable_ms | 1662.4 [1662.4 .. 1662.4] (n=1) |
| **score** restore_to_ready_ms | 2984.6 [2984.6 .. 2984.6] (n=1) |
| **score** restore_to_verified_ms | 3137.5 [3137.5 .. 3137.5] (n=1) |
| live_request_to_ack_ms | 2007.6 [2007.6 .. 2007.6] (n=1) |
| live_request_to_durable_ms | 3069.0 [3069.0 .. 3069.0] (n=1) |
| live_ops_before_durable | 90 [90 .. 90] (n=1) |
| stop_request_to_ack_ms | 1222.2 [1222.2 .. 1222.2] (n=1) |
| restore_to_first_op_ms | 2991.7 [2991.7 .. 2991.7] (n=1) |
| source_full_check_ms | 147.8 [147.8 .. 147.8] (n=1) |
| restore_full_check_ms | 145.8 [145.8 .. 145.8] (n=1) |
| live_restore_to_ready_ms | 2787.4 [2787.4 .. 2787.4] (n=1) |
| live_restore_to_verified_ms | 2937.7 [2937.7 .. 2937.7] (n=1) |
| clone_to_ready_ms | 3095.4 [3095.4 .. 3095.4] (n=1) |
| clone_to_verified_ms | 3252.4 [3252.4 .. 3252.4] (n=1) |
| clone_helper_resume_ms | 3008.0 [3008.0 .. 3008.0] (n=1) |
| clone_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| clone_source_longest_gap_ms | 10.8 [10.8 .. 10.8] (n=1) |
| clone_device_used_bytes | 994.0 MiB [994.0 MiB .. 994.0 MiB] (n=1) |
| restore_message_to_ready_ms | 2962.5 [2962.5 .. 2962.5] (n=1) |
| helper_resume_ms | 2895.0 [2895.0 .. 2895.0] (n=1) |
| device_bytes | 64.0 MiB [64.0 MiB .. 64.0 MiB] (n=1) |
| live_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_bytes | 91.6 MiB [91.6 MiB .. 91.6 MiB] (n=1) |
| stop_snapshot_files | 291 [291 .. 291] (n=1) |
| stop_durable_listing_ms | 7.1 [7.1 .. 7.1] (n=1) |
| restore_disk_read_bytes | 79.3 MiB [79.3 MiB .. 79.3 MiB] (n=1) |
| live_restore_disk_read_bytes | 79.2 MiB [79.2 MiB .. 79.2 MiB] (n=1) |
| restore_read_calls | 806 [806 .. 806] (n=1) |
| restore_read_call_bytes | 94.1 MiB [94.1 MiB .. 94.1 MiB] (n=1) |
| backing_page_in_calls | 111411 [111411 .. 111411] (n=1) |
| backing_pages_faulted | 18405 [18405 .. 18405] (n=1) |
| backing_blob_reads | 372 [372 .. 372] (n=1) |
| backing_read_bytes | 71.9 MiB [71.9 MiB .. 71.9 MiB] (n=1) |
| cache_dropped_bytes | 165.1 MiB [165.1 MiB .. 165.1 MiB] (n=1) |
| source_peak_rss_bytes | 1013.2 MiB [1013.2 MiB .. 1013.2 MiB] (n=1) |
| restore_peak_rss_bytes | 782.9 MiB [782.9 MiB .. 782.9 MiB] (n=1) |
| source_pss_bytes | 252.9 MiB [252.9 MiB .. 252.9 MiB] (n=1) |
| restore_pss_bytes | 204.3 MiB [204.3 MiB .. 204.3 MiB] (n=1) |
| clock_offset_min_ms | 0.0 [0.0 .. 0.0] (n=1) |
| clock_offset_max_ms | 2.4 [2.4 .. 2.4] (n=1) |
exit=0

######## ak2-24g-clone-nofit
     Running `target/debug/xtask bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 24GiB --keep-cache --json <out>/ak2-24g-clone-nofit.json`
     Running `target/release/rvisor-bench gpu-parity --columns warden --runs 1 --clone --vram-sizes 24GiB --keep-cache --json <out>/ak2-24g-clone-nofit.json`
gpu-parity [warden 24576MiB run=0]: live_interruption_ms=57949.5 stop_to_durable_ms=67351.6 restore_to_ready_ms=36279.5 restore_to_verified_ms=67020.0
=== rvisor GPU checkpoint parity scoreboard ===
kernel: 7.0.0-1017-aws | driver: 615.71.09 | gpu: NVIDIA L40S | snapshot page cache before each restore: kept
probe sha256: c14364d2d07a0df96109b7aed0b18cefba1bf98b1731a9851806dbcba4df017f | runsc: not run
clone: live snapshot on the source GPU
cells: median [min .. max] (n) over the repeats that completed

--- device memory 24 GiB ---
| metric | warden |
|---|---|
| **score** live_interruption_ms | 57949.5 [57949.5 .. 57949.5] (n=1) |
| **score** stop_to_durable_ms | 67351.6 [67351.6 .. 67351.6] (n=1) |
| **score** restore_to_ready_ms | 36279.5 [36279.5 .. 36279.5] (n=1) |
| **score** restore_to_verified_ms | 67020.0 [67020.0 .. 67020.0] (n=1) |
| live_request_to_ack_ms | 57950.7 [57950.7 .. 57950.7] (n=1) |
| live_request_to_durable_ms | 72290.9 [72290.9 .. 72290.9] (n=1) |
| live_ops_before_durable | 1 [1 .. 1] (n=1) |
| stop_request_to_ack_ms | 48651.2 [48651.2 .. 48651.2] (n=1) |
| restore_to_first_op_ms | 36277.2 [36277.2 .. 36277.2] (n=1) |
| source_full_check_ms | 30736.0 [30736.0 .. 30736.0] (n=1) |
| restore_full_check_ms | 30742.7 [30742.7 .. 30742.7] (n=1) |
| live_restore_to_ready_ms | 37899.5 [37899.5 .. 37899.5] (n=1) |
| live_restore_to_verified_ms | 68765.2 [68765.2 .. 68765.2] (n=1) |
| clone_to_ready_ms | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_to_verified_ms | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_helper_resume_ms | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_disk_read_bytes | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_source_longest_gap_ms | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| clone_device_used_bytes | unavailable: 26225934336 bytes used + 25769803776 probe bytes + 512 MiB exceeds 48305799168 bytes total |
| restore_message_to_ready_ms | 36257.2 [36257.2 .. 36257.2] (n=1) |
| helper_resume_ms | 36232.0 [36232.0 .. 36232.0] (n=1) |
| device_bytes | 24576.0 MiB [24576.0 MiB .. 24576.0 MiB] (n=1) |
| live_snapshot_bytes | 24603.9 MiB [24603.9 MiB .. 24603.9 MiB] (n=1) |
| stop_snapshot_bytes | 24603.9 MiB [24603.9 MiB .. 24603.9 MiB] (n=1) |
| stop_snapshot_files | 3384 [3384 .. 3384] (n=1) |
| stop_durable_listing_ms | 45.6 [45.6 .. 45.6] (n=1) |
| restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| live_restore_disk_read_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| restore_read_calls | 98939 [98939 .. 98939] (n=1) |
| restore_read_call_bytes | 24606.2 MiB [24606.2 MiB .. 24606.2 MiB] (n=1) |
| backing_page_in_calls | 209460 [209460 .. 209460] (n=1) |
| backing_pages_faulted | 6293699 [6293699 .. 6293699] (n=1) |
| backing_blob_reads | 98421 [98421 .. 98421] (n=1) |
| backing_read_bytes | 24584.8 MiB [24584.8 MiB .. 24584.8 MiB] (n=1) |
| cache_dropped_bytes | 0.0 MiB [0.0 MiB .. 0.0 MiB] (n=1) |
| source_peak_rss_bytes | 55328.3 MiB [55328.3 MiB .. 55328.3 MiB] (n=1) |
| restore_peak_rss_bytes | 49852.5 MiB [49852.5 MiB .. 49852.5 MiB] (n=1) |
| source_pss_bytes | 27390.9 MiB [27390.9 MiB .. 27390.9 MiB] (n=1) |
| restore_pss_bytes | 24760.4 MiB [24760.4 MiB .. 24760.4 MiB] (n=1) |
| clock_offset_min_ms | 0.1 [0.1 .. 0.1] (n=1) |
| clock_offset_max_ms | 0.6 [0.6 .. 0.6] (n=1) |
exit=0

######## checks at 9a10e54d
22:11:50Z
fmt exit=0
scheduler build exit=0
test rvisor-bench exit=0
test result: ok. 121 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.56s
test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.06s
test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 3.11s
test result: ok. 14 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.38s
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.40s
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
xtask check exit=0
==> All checks passed.
22:12:46Z
```

</details>

## Dashboard read path before pagination: the full sandbox list under churn (`dashboard_load/grid.sh`)

What a dashboard that polls `GET /v1/frontend/sandboxes` costs the control plane before the list is paged, across
live resources, exited history, viewers and write rate. The stack is `rvisor local up --mode real --worker null`, so
jobs are placed and recorded and no guest runs. This is the "before" row for the paged list (#1442), which merged
after the stack commit measured here.

- **Command:** `crates/rvisor-bench/dashboard_load/grid.sh <release binaries> <output directory>` (nine cells, three
  runs each, a fresh stack per run, 60 s measured per run). Each run is one `load.py` invocation with
  `--duration 60 --interval 2 --detail-per-poll 2 --burst-factor 10 --burst-seconds 5 --check-viewers 2
  --seed-concurrency 64 --churn-concurrency 64 --seed <run>` and the cell's `--resources`, `--viewers`,
  `--event-rate` and `--history`. The tables below are `report.py` over the 27 output files.
- **Commits:** harness `3e7cc562` (branch `devex/dashboard-load`) for the 27 runs; stack binaries built from `main`
  at `849b0a24`, which is older than the harness branch point and has the unpaged list. The grid ran from an earlier
  copy of `grid.sh` with the same cells and the same `load.py` arguments; the committed one takes its directories as
  arguments, can run a subset of cells, and stops the load and the stack on a signal. The raw output was produced by
  `report.py` as committed with this record, which adds the "by half" line and changes no other number. The
  committed `grid.sh` was run for one cell and interrupted once; no number here is from those runs.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo build --release` of `rvisor`,
  `rvisor-infra-api`, `rvisor-infra-scheduler`, `rvisor-infra-data` and `rvisor-bench` (the null worker); Python 3.12.3.
- **Machine:** a shared x86-64 cloud virtual machine: 192 vCPUs (Intel Xeon 6975P-C, 2 threads per core), 371 GiB
  RAM, Ubuntu 24.04.5, Linux 7.0.0, ext4 on NVMe. Stack and harness on the same machine over loopback. Other leads'
  builds ran on it during the grid: the 1-minute load average at the start of a run was between 1.5 and 15.6. Not
  bare metal; the spread between the three runs is part of the result.

### Two regimes in every run with a burst

The 100 events/s cells carry a 5 s burst at 1,000 events/s that starts at the middle of the minute. This stack
completes at most about 200 creates and terminates per second, and the harness queues what it cannot send, so the
burst's 5,000 events are not worked off by the end of the run: those runs complete 7,892 to 8,881 of 10,500 intended
events (6,543 in `res-100k` run 2), and their whole second half is spent with a write backlog. `rate-10` works its
burst off (1,050 of 1,050). `rate-1000` is backlogged from the start. A whole-window median therefore mixes two
regimes, and the first table splits each run at the middle of the window. Every cell is `min .. max` over the
three runs; latencies are milliseconds from the moment the request was sent.

| cell | live / exited / viewers / events per s | list p50, first half | list p50, second half | detail p50, first half | detail p50, second half |
|---|---|---:|---:|---:|---:|
| `res-1k` | 1,000 / 0 / 10 / 100 | `4 .. 4` | `140 .. 176` | `0.6 .. 0.7` | `145 .. 178` |
| `base` | 10,000 / 0 / 10 / 100 | `18 .. 136` | `158 .. 169` | `0.4 .. 116.9` | `141 .. 153` |
| `res-100k` | 100,000 / 0 / 10 / 100 | `187 .. 232` | `341 .. 447` | `0.4 .. 8.3` | `145 .. 201` |
| `view-1` | 10,000 / 0 / 1 / 100 | `16 .. 19` | `122 .. 141` | `0.2 .. 0.5` | `111 .. 176` |
| `view-100` | 10,000 / 0 / 100 / 100 | `18 .. 175` | `197 .. 203` | `0.3 .. 152.4` | `165 .. 172` |
| `rate-10` | 10,000 / 0 / 10 / 10 | `14 .. 15` | `15 .. 16` | `0.2 .. 0.2` | `0.2 .. 0.2` |
| `rate-1000` | 10,000 / 0 / 10 / 1,000 | `148 .. 176` | `150 .. 171` | `134.3 .. 163.3` | `137 .. 141` |
| `hist-10k` | 10,000 / 10,000 / 10 / 100 | `41 .. 42` | `179 .. 210` | `0.3 .. 0.4` | `139 .. 150` |
| `hist-100k` | 10,000 / 100,000 / 10 / 100 | `331 .. 355` | `523 .. 526` | `0.8 .. 5.4` | `172 .. 190` |

Two runs were in the slow regime from the start and account for the upper ends in their rows: `base` run 1 (first
half: list 136 ms, detail 117 ms) and `view-100` run 1 (175 ms and 152 ms). The other two runs of each have 18 to
19 ms and 0.3 to 0.4 ms. Neither had a seeding retry, and what backlogged them early is not known.

### Whole-window figures

"From intended send" adds the time a poll waited behind the same viewer's previous poll (one connection per
viewer, 2 s interval). With the second half backlogged, the p50 and p99 columns here describe the mixture.

| cell | live / exited / viewers / events per s | list p50 | list p99 | list p99 from intended send | detail p50 | detail p99 | list body MB | list MB per viewer-minute |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `res-1k` | 1,000 / 0 / 10 / 100 | `8 .. 12` | `593 .. 836` | `595 .. 838` | `5 .. 8` | `572 .. 814` | `0.59 .. 0.62` | `18 .. 19` |
| `base` | 10,000 / 0 / 10 / 100 | `87 .. 148` | `953 .. 1818` | `1026 .. 6760` | `100 .. 131` | `1001 .. 1639` | `2.12 .. 2.13` | `64 .. 64` |
| `res-100k` | 100,000 / 0 / 10 / 100 | `253 .. 302` | `747 .. 2390` | `748 .. 4929` | `18 .. 102` | `646 .. 2498` | `17.36 .. 17.43` | `477 .. 523` |
| `view-1` | 10,000 / 0 / 1 / 100 | `24 .. 29` | `372 .. 586` | `373 .. 587` | `3 .. 80` | `502 .. 663` | `2.11 .. 2.12` | `63 .. 64` |
| `view-100` | 10,000 / 0 / 100 / 100 | `25 .. 188` | `656 .. 2270` | `657 .. 6558` | `4 .. 162` | `636 .. 1723` | `2.09 .. 2.12` | `63 .. 64` |
| `rate-10` | 10,000 / 0 / 10 / 10 | `15 .. 16` | `22 .. 23` | `23 .. 25` | `0 .. 0` | `1 .. 4` | `1.74 .. 1.74` | `52 .. 52` |
| `rate-1000` | 10,000 / 0 / 10 / 1,000 | `155 .. 168` | `582 .. 1116` | `585 .. 3125` | `136 .. 153` | `672 .. 1163` | `2.28 .. 2.43` | `68 .. 73` |
| `hist-10k` | 10,000 / 10,000 / 10 / 100 | `54 .. 62` | `633 .. 655` | `635 .. 655` | `7 .. 8` | `565 .. 689` | `4.59 .. 4.60` | `138 .. 138` |
| `hist-100k` | 10,000 / 100,000 / 10 / 100 | `409 .. 455` | `1025 .. 1668` | `1380 .. 2029` | `39 .. 112` | `657 .. 701` | `26.83 .. 26.84` | `805 .. 805` |

| cell | churn intended per s | churn achieved per s | list send lateness p99 ms | harness CPU core-s per 60 s |
|---|---:|---:|---:|---:|
| `res-1k` | 175 | `132 .. 147` | `2 .. 2` | `4.3 .. 5.0` |
| `base` | 175 | `143 .. 146` | `304 .. 6000` | `6.0 .. 6.2` |
| `res-100k` | 175 | `109 .. 145` | `91 .. 3231` | `18.5 .. 21.4` |
| `view-1` | 175 | `142 .. 148` | `11 .. 23` | `4.7 .. 4.8` |
| `view-100` | 175 | `135 .. 140` | `9 .. 5942` | `14.3 .. 15.0` |
| `rate-10` | 18 | `18 .. 18` | `2 .. 2` | `2.0 .. 2.2` |
| `rate-1000` | 1750 | `170 .. 202` | `12 .. 2873` | `7.5 .. 8.9` |
| `hist-10k` | 175 | `143 .. 146` | `18 .. 20` | `7.9 .. 8.3` |
| `hist-100k` | 175 | `132 .. 139` | `398 .. 913` | `24.6 .. 25.1` |

Intended churn is the average over the minute with the burst (100 events/s gives 175).

### Correctness in the same runs

- No sandbox list request and no detail request failed in any of the 27 runs; one worker list request failed, in
  `res-100k` run 2. Of the list responses checked for consistency (60 per run; 30 in the `view-1` runs and 56 in
  `res-100k` run 2), none had a duplicate `job_id` and none missed a sandbox it had to contain.
- Churn calls that failed: 2 in `base` run 1 and 4 in `res-100k` run 2. Completed churn calls per run were between
  1,050 (`rate-10`) and 12,116.
- Seeding at 64 concurrent creates retried calls in 5 of 27 runs (33, 116, 74, 64 and 1 retries; the count covers
  `503` answers and transport errors alike); every seed completed.
- `res-100k` run 2 is the one run that is not clean: 25 of 300 polls were dropped because the viewer was still
  waiting when their time came, and `load.py` exited 1 at cleanup with one create left in doubt (its measurement
  records are complete, and every sandbox it knew of was terminated: 103,273 of 103,273). The likely cause is that
  an in-doubt create is resolved by re-sending the request, and the API's five-minute request deadline had passed
  by the time the long terminate phase reached it; the harness does not log why the resolution failed, so this is
  not established. Resolving in-doubt creates before the terminate phase, and logging the failure, is a harness
  follow-up.
- During about the first minute of `res-1k` run 1, a second stack of the same kind, idle, was running on the machine.

### What Is Decided vs Open

- **Decided: the dashboard does not poll the full list.** By differences between cells with the same churn, one
  list response carries about 170 bytes per live sandbox (168 and 170) and about 247 bytes per exited one (247 and
  248). A viewer polling every 2 s reads 52 MB a minute for 10,000 live sandboxes alone (`rate-10`), 64 MB with the
  exited entries a minute of churn leaves behind (`base`), and 523 MB at 100,000 (the two `res-100k` runs without
  dropped polls). The byte counts barely move between runs; this does not rest on the latency spread. The dashboard
  reads the paged list (#1442).
- **Decided: exited sandboxes have to leave the default list or be paged.** Every exited sandbox was still in the
  first list response (10,000 of 10,000 and 100,000 of 100,000). With 100,000 of them retained beside 10,000 live
  sandboxes, the median list read before the burst is 331 to 355 ms, against 18 to 19 ms for the same 10,000 live
  sandboxes without them (the two `base` runs that were not slow from the start) and 41 to 42 ms with 10,000.
- **Observed, within each run: while writes are backlogged, every read takes about 150 ms.** In the first half a
  read of one sandbox (a 408-byte response) has a median of 0.2 to 0.7 ms in 17 of the 24 runs that are not
  `rate-1000`, 0.9 to 8.3 ms in five runs of the two cells with 100,000 or more entries, and above 100 ms in the two
  runs that were slow from the start; in the second half it is 111 to 201 ms in every run with a burst, and so is
  `rate-1000` throughout. The list of 1,000 sandboxes goes from 4 ms to 140 to 176 ms the same way. `rate-10`,
  which never backlogs, stays at 14 to 16 ms and 0.2 ms in both halves. The comparison is inside one run on one stack, so it does not depend on the
  spread between runs. Where the 150 ms comes from is control's to find; the harness does not look inside the API.
- **Observed: the write path levels off near 200 events per second here.** Asked for 1,750 creates and terminates
  per second at 64 concurrent, the stack completed 170 to 202; the cells asked for 175 on average completed 132 to
  148 (109 in `res-100k` run 2). This is one API process and one log on one machine with null workers, and says
  nothing about a deployed region.
- **Observed, not decided: no viewer effect on the median up to 100 viewers.** Before the burst the list median at
  10,000 sandboxes is 16 to 19 ms with 1, 10 and 100 viewers in seven of nine runs; the other two are the runs that
  were slow from the start. Setting two runs aside after the fact is a judgement, so this is not a decision.
- **Nothing is decided from the p99 columns.** They are the backlogged half of each run. The harness was not short
  of CPU (at most 25.1 core-seconds per 60 s, in several threads), so the lateness is polls waiting behind slow
  responses, not the load generator.
- **Open: the same grid against the paged route, and a grid whose burst the stack can work off.** `load.py` reads
  the unpaged route only; the "after" row needs a paging mode in the harness and stack binaries from a commit with
  #1442. A burst sized to the stack (or none) would give a clean steady-state row for each cell.

### Not Measured Here

- Browser cost (parsing, reconciliation, layout); that is the browser pass that follows this harness.
- A real worker, a second machine, a network between viewer and API, TLS, or arm64.
- One million exited sandboxes (the README's proposed grid names it; this grid stops at 100,000).
- More than three runs per cell, or runs on an idle machine.

<details>
<summary>Raw `report.py` output for the 27 runs (harness 3e7cc562, stack 849b0a24, click to expand)</summary>

```text
=== grid/base.1.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0   147.62  1052.11  1817.77  2951.35   174.28  5430.97  6759.70  7649.98    30.0  2120345.3  2727039  63610358.0
workers_list    300    0   139.94   779.04  2247.93  3027.45        -        -        -        -    30.0     2682.0     2682     80460.0
sandbox_detail  595    0   131.09   760.78  1638.72  4034.33        -        -        -        -    59.5      408.0      410     24278.7
list send lateness ms p50=1.53 p99=5999.54 max=6342.62; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=136.13 / 168.85, workers_list=126.67 / 155.56, sandbox_detail=116.92 / 146.10
dropped_polls: 0
harness: cpu 6.00 core-s over 60.00 s (10.0% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=143.20/s (8592 ok, 2 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=14297/14297, remaining=0, in_doubt=0, errors=0)

=== grid/base.2.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    86.53   455.93   952.77  1371.17    87.71   526.42  1025.72  1371.50    30.0  2116898.1  2726110  63506941.9
workers_list    298    0    92.75   459.46  1004.53  1209.96        -        -        -        -    29.8     2682.0     2682     79923.6
sandbox_detail  593    0    99.59   462.07  1001.40  1454.53        -        -        -        -    59.3      408.2      410     24203.4
list send lateness ms p50=1.60 p99=304.07 max=849.23; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=18.75 / 158.24, workers_list=0.78 / 167.37, sandbox_detail=0.38 / 152.95
dropped_polls: 0
harness: cpu 6.07 core-s over 60.00 s (10.1% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=142.85/s (8571 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=14286/14286, remaining=0, in_doubt=0, errors=0)

=== grid/base.3.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0   124.55   603.53  1303.35  2433.64   127.30  1453.51  2679.17  3314.22    30.0  2126134.5  2755523  63784035.2
workers_list    299    0   117.96   456.43  1994.03  2838.48        -        -        -        -    29.9     2682.0     2682     80191.8
sandbox_detail  597    0   107.63   412.20  1088.00  4266.86        -        -        -        -    59.7      408.2      410     24368.0
list send lateness ms p50=1.49 p99=2560.57 max=2919.00; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=17.63 / 163.08, workers_list=0.70 / 148.57, sandbox_detail=0.42 / 141.03
dropped_polls: 0
harness: cpu 6.22 core-s over 60.00 s (10.4% of one core)
seeding: retries=74 failures=0
churn: intended=175.00/s (10500 events), achieved=145.85/s (8751 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=14376/14376, remaining=0, in_doubt=0, errors=0)

=== grid/hist-100k.1.jsonl ===
params: resources=10000 history=100000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   454.63   924.49  1667.81  2473.72   480.11  1207.65  2028.52  2486.00    30.0  26830706.4  27373492  804921192.6
workers_list    297    0   113.21   502.01   686.64   783.23        -        -        -        -    29.7      2682.0      2682      79655.4
sandbox_detail  591    0   112.13   505.31   701.18  1061.56        -        -        -        -    59.1       412.0       412      24349.2
list send lateness ms p50=1.72 p99=913.26 max=1417.44; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=354.92 / 526.02, workers_list=4.77 / 191.15, sandbox_detail=5.44 / 189.68
dropped_polls: 0
harness: cpu 24.83 core-s over 60.00 s (41.4% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=132.38/s (7943 ok, 0 failed)
exited_entries_first_list: 100000
violations: duplicate=0, missing=0
cleanup: ok (terminated=113972/113972, remaining=0, in_doubt=0, errors=0)

=== grid/hist-100k.2.jsonl ===
params: resources=10000 history=100000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   426.69   841.85  1024.99  1513.67   433.70  1025.14  1525.72  2370.83    30.0  26834678.1  27393577  805040344.0
workers_list    297    0    50.93   475.54   713.46  2265.30        -        -        -        -    29.7      2682.0      2682      79655.4
sandbox_detail  590    0    45.19   428.05   656.61  1337.97        -        -        -        -    59.0       411.8       412      24298.1
list send lateness ms p50=1.59 p99=856.75 max=1923.78; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=333.04 / 526.22, workers_list=0.94 / 189.54, sandbox_detail=3.70 / 171.94
dropped_polls: 0
harness: cpu 25.07 core-s over 60.00 s (41.8% of one core)
seeding: retries=1 failures=0
churn: intended=175.00/s (10500 events), achieved=133.78/s (8027 ok, 0 failed)
exited_entries_first_list: 100000
violations: duplicate=0, missing=0
cleanup: ok (terminated=114014/114014, remaining=0, in_doubt=0, errors=0)

=== grid/hist-100k.3.jsonl ===
params: resources=10000 history=100000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   409.00   857.13  1084.24  1474.80   439.41   925.58  1380.22  1512.47    30.0  26842490.7  27427434  805274722.0
workers_list    298    0    52.71   450.30   812.21   875.54        -        -        -        -    29.8      2682.0      2682      79923.6
sandbox_detail  593    0    39.29   434.76   668.71   805.93        -        -        -        -    59.3       411.8       501      24420.7
list send lateness ms p50=1.64 p99=397.60 max=867.84; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=331.00 / 522.59, workers_list=0.76 / 193.39, sandbox_detail=0.85 / 177.17
dropped_polls: 0
harness: cpu 24.57 core-s over 60.00 s (41.0% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=139.43/s (8366 ok, 0 failed)
exited_entries_first_list: 100000
violations: duplicate=0, missing=0
cleanup: ok (terminated=114183/114183, remaining=0, in_doubt=0, errors=0)

=== grid/hist-10k.1.jsonl ===
params: resources=10000 history=10000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  300    0    57.51   403.30   638.01   788.59    59.05   404.62   638.62   790.14    30.0  4599950.5  5210163  137998515.3
workers_list    299    0     7.34   357.41   539.08   919.77        -        -        -        -    29.9     2682.0     2682      80191.8
sandbox_detail  596    0     7.56   376.21   688.91   800.65        -        -        -        -    59.6      410.0      410      24436.0
list send lateness ms p50=1.78 p99=18.84 max=40.55; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=41.35 / 178.68, workers_list=0.84 / 148.81, sandbox_detail=0.37 / 148.07
dropped_polls: 0
harness: cpu 8.27 core-s over 60.00 s (13.8% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=145.75/s (8745 ok, 0 failed)
exited_entries_first_list: 10000
violations: duplicate=0, missing=0
cleanup: ok (terminated=24373/24373, remaining=0, in_doubt=0, errors=0)

=== grid/hist-10k.2.jsonl ===
params: resources=10000 history=10000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  300    0    62.09   514.00   654.58   850.52    66.06   514.67   655.40   852.08    30.0  4594146.3  5201545  137824389.1
workers_list    299    0     5.79   416.38   669.21   912.97        -        -        -        -    29.9     2682.0     2682      80191.8
sandbox_detail  596    0     7.44   404.91   604.66   819.10        -        -        -        -    59.6      410.0      410      24436.0
list send lateness ms p50=1.59 p99=19.71 max=29.81; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=41.64 / 210.37, workers_list=0.81 / 152.77, sandbox_detail=0.42 / 150.22
dropped_polls: 0
harness: cpu 8.00 core-s over 60.00 s (13.3% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=143.05/s (8583 ok, 0 failed)
exited_entries_first_list: 10000
violations: duplicate=0, missing=0
cleanup: ok (terminated=24292/24292, remaining=0, in_doubt=0, errors=0)

=== grid/hist-10k.3.jsonl ===
params: resources=10000 history=10000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  300    0    54.49   386.95   633.31   739.74    56.50   387.84   634.53   740.65    30.0  4601065.7  5212968  138031971.0
workers_list    300    0     3.82   441.90   667.08   878.95        -        -        -        -    30.0     2682.0     2682      80460.0
sandbox_detail  596    0     7.98   384.26   565.32   752.32        -        -        -        -    59.6      409.9      410      24429.7
list send lateness ms p50=1.90 p99=17.90 max=22.22; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=40.77 / 207.75, workers_list=0.61 / 148.28, sandbox_detail=0.33 / 138.68
dropped_polls: 0
harness: cpu 7.88 core-s over 60.00 s (13.1% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=146.23/s (8774 ok, 0 failed)
exited_entries_first_list: 10000
violations: duplicate=0, missing=0
cleanup: ok (terminated=24387/24387, remaining=0, in_doubt=0, errors=0)

=== grid/rate-10.1.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=10.0/s burst=10.0x/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    15.51    19.09    22.51   222.90    17.57    21.13    23.79   224.50    30.0  1740357.0  1807488  52210708.8
workers_list    300    0     0.55     1.02     4.69    32.77        -        -        -        -    30.0     2682.0     2682     80460.0
sandbox_detail  600    0     0.18     0.74     3.82    30.62        -        -        -        -    60.0      407.8      410     24470.2
list send lateness ms p50=2.05 p99=2.16 max=17.72; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=15.15 / 15.98, workers_list=0.57 / 0.53, sandbox_detail=0.18 / 0.19
dropped_polls: 0
harness: cpu 2.18 core-s over 60.00 s (3.6% of one core)
seeding: retries=0 failures=0
churn: intended=17.50/s (1050 events), achieved=17.50/s (1050 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=10525/10525, remaining=0, in_doubt=0, errors=0)

=== grid/rate-10.2.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=10.0/s burst=10.0x/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    15.59    20.09    22.75    35.05    17.68    21.80    24.59    47.63    30.0  1740358.6  1807488  52210757.2
workers_list    300    0     0.50     1.11     1.81     3.23        -        -        -        -    30.0     2682.0     2682     80460.0
sandbox_detail  600    0     0.18     0.56     0.79     4.06        -        -        -        -    60.0      407.9      410     24471.0
list send lateness ms p50=2.06 p99=2.22 max=12.57; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=14.67 / 16.39, workers_list=0.48 / 0.52, sandbox_detail=0.17 / 0.18
dropped_polls: 0
harness: cpu 2.17 core-s over 60.00 s (3.6% of one core)
seeding: retries=0 failures=0
churn: intended=17.50/s (1050 events), achieved=17.50/s (1050 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=10525/10525, remaining=0, in_doubt=0, errors=0)

=== grid/rate-10.3.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=10.0/s burst=10.0x/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    14.70    16.68    21.97    23.82    16.80    18.87    23.20    39.61    30.0  1740361.3  1807488  52210838.3
workers_list    300    0     0.45     0.72     0.89     2.76        -        -        -        -    30.0     2682.0     2682     80460.0
sandbox_detail  600    0     0.17     0.39     0.66     4.11        -        -        -        -    60.0      407.9      410     24472.0
list send lateness ms p50=2.07 p99=2.29 max=16.75; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=14.12 / 15.15, workers_list=0.45 / 0.43, sandbox_detail=0.17 / 0.17
dropped_polls: 0
harness: cpu 2.01 core-s over 60.00 s (3.4% of one core)
seeding: retries=0 failures=0
churn: intended=17.50/s (1050 events), achieved=17.50/s (1050 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=10525/10525, remaining=0, in_doubt=0, errors=0)

=== grid/rate-1000.1.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=1000.0/s burst=10.0x/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0   154.68   428.32   582.36   910.56   156.53   430.53   584.61   911.66    30.0  2425646.9  3168151  72769407.6
workers_list    299    0   146.03   487.71   631.19   697.87        -        -        -        -    29.9     2682.0     2682     80191.8
sandbox_detail  595    0   137.00   435.58   688.32   874.87        -        -        -        -    59.5      408.4      410     24298.8
list send lateness ms p50=1.35 p99=13.62 max=42.14; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=147.53 / 170.86, workers_list=147.77 / 139.42, sandbox_detail=136.25 / 137.32
dropped_polls: 0
harness: cpu 8.91 core-s over 60.00 s (14.8% of one core)
seeding: retries=0 failures=0
churn: intended=1750.00/s (105000 events), achieved=201.93/s (12116 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=16058/16058, remaining=0, in_doubt=0, errors=0)

=== grid/rate-1000.2.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=1000.0/s burst=10.0x/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0   168.17   638.83  1115.97  2769.97   179.23  2010.06  3125.37  3406.04    30.0  2281314.8  2921677  68439445.1
workers_list    300    0   149.39   667.49  1605.39  2807.25        -        -        -        -    30.0     2682.0     2682     80460.0
sandbox_detail  598    0   152.85   620.06  1163.38  2102.78        -        -        -        -    59.8      408.3      410     24415.4
list send lateness ms p50=1.25 p99=2873.41 max=3132.03; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=176.15 / 155.15, workers_list=164.58 / 144.06, sandbox_detail=163.31 / 140.72
dropped_polls: 0
harness: cpu 7.55 core-s over 60.00 s (12.6% of one core)
seeding: retries=0 failures=0
churn: intended=1750.00/s (105000 events), achieved=170.33/s (10220 ok, 0 failed)
exited_entries_first_list: 1
violations: duplicate=0, missing=0
cleanup: ok (terminated=15110/15110, remaining=0, in_doubt=0, errors=0)

=== grid/rate-1000.3.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=1000.0/s burst=10.0x/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0   156.49   447.25   644.37  1123.13   157.84   448.90   645.53  1124.93    30.0  2412558.1  3153782  72376741.7
workers_list    300    0   140.89   435.23   638.63   898.31        -        -        -        -    30.0     2682.0     2682     80460.0
sandbox_detail  599    0   136.10   443.17   672.13  1201.96        -        -        -        -    59.9      408.1      410     24443.9
list send lateness ms p50=1.33 p99=11.78 max=36.20; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=161.70 / 150.47, workers_list=147.06 / 136.49, sandbox_detail=134.26 / 139.17
dropped_polls: 0
harness: cpu 7.98 core-s over 60.00 s (13.3% of one core)
seeding: retries=0 failures=0
churn: intended=1750.00/s (105000 events), achieved=200.88/s (12053 ok, 0 failed)
exited_entries_first_list: 1
violations: duplicate=0, missing=0
cleanup: ok (terminated=16027/16027, remaining=0, in_doubt=0, errors=0)

=== grid/res-100k.1.jsonl ===
params: resources=100000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   301.69   897.83  1200.73  1946.74   321.71  1176.83  2197.15  3204.99    30.0  17430677.4  18044115  522920322.0
workers_list    297    0   104.50   562.29  1018.70  1832.12        -        -        -        -    29.7      2690.0      2690      79893.0
sandbox_detail  594    0   101.76   475.66  1011.83  2150.79        -        -        -        -    59.4       409.9       412      24347.4
list send lateness ms p50=1.70 p99=1873.60 max=2615.11; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=231.78 / 365.56, workers_list=11.16 / 143.95, sandbox_detail=8.34 / 144.88
dropped_polls: 0
harness: cpu 21.37 core-s over 60.00 s (35.6% of one core)
seeding: retries=33 failures=0
churn: intended=175.00/s (10500 events), achieved=144.95/s (8697 ok, 0 failed)
exited_entries_first_list: 1
violations: duplicate=0, missing=0
cleanup: ok (terminated=104349/104349, remaining=0, in_doubt=0, errors=0)

=== grid/res-100k.2.jsonl ===
params: resources=100000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  275    0   272.30   845.98  2389.64  2694.34   283.28  1142.75  4928.89  5845.79    27.5  17355319.6  17783355  477271288.4
workers_list    274    1    28.11   619.72  2426.74  5090.38        -        -        -        -    27.4      2681.2      2690      73465.5
sandbox_detail  538    0    18.32   729.42  2497.93  4876.78        -        -        -        -    53.8       409.8       412      22048.4
list send lateness ms p50=1.85 p99=3231.11 max=4526.97; list reads checked=56
act_p50 ms by half of the window (first / second): sandboxes_list=201.08 / 446.78, workers_list=4.67 / 209.32, sandbox_detail=4.18 / 201.06
dropped_polls: 25
harness: cpu 18.52 core-s over 60.00 s (30.9% of one core)
seeding: retries=116 failures=0
churn: intended=175.00/s (10500 events), achieved=109.05/s (6543 ok, 4 failed)
exited_entries_first_list: 2
violations: duplicate=0, missing=0
cleanup: incomplete (terminated=103273/103273, remaining=0, in_doubt=1, errors=1)

=== grid/res-100k.3.jsonl ===
params: resources=100000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   252.51   589.78   747.32   981.91   267.11   620.89   748.22   984.92    30.0  17418529.8  17993770  522555893.6
workers_list    299    0    21.72   432.33   825.95   907.94        -        -        -        -    29.9      2690.0      2690      80431.0
sandbox_detail  592    0    25.17   427.33   645.65   913.66        -        -        -        -    59.2       409.8       412      24263.0
list send lateness ms p50=1.72 p99=90.67 max=111.75; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=186.63 / 341.02, workers_list=1.01 / 159.05, sandbox_detail=0.39 / 164.49
dropped_polls: 0
harness: cpu 19.29 core-s over 60.00 s (32.2% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=138.02/s (8281 ok, 0 failed)
exited_entries_first_list: 4
violations: duplicate=0, missing=0
cleanup: ok (terminated=104141/104141, remaining=0, in_doubt=0, errors=0)

=== grid/res-1k.1.jsonl ===
params: resources=1000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm    mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  --------  -------  ----------
sandboxes_list  300    0     8.23   360.82   593.24   894.69    10.29   361.83   594.53   896.83    30.0  608284.6  1209973  18248537.5
workers_list    298    0     9.92   393.87   806.09   999.77        -        -        -        -    29.8    2674.0     2674     79685.2
sandbox_detail  595    0     5.07   383.32   607.77   949.30        -        -        -        -    59.5     405.7      408     24136.3
list send lateness ms p50=1.54 p99=2.18 max=12.85; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=4.26 / 145.09, workers_list=3.34 / 158.60, sandbox_detail=0.66 / 160.46
dropped_polls: 0
harness: cpu 4.88 core-s over 60.00 s (8.1% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=143.30/s (8598 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=5299/5299, remaining=0, in_doubt=0, errors=0)

=== grid/res-1k.2.jsonl ===
params: resources=1000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm    mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  --------  -------  ----------
sandboxes_list  300    0    12.26   493.89   836.49  1108.90    13.75   496.81   838.19  1109.98    30.0  585795.7  1123406  17573872.1
workers_list    299    0    23.65   457.31   957.34  2478.91        -        -        -        -    29.9    2674.0     2674     79952.6
sandbox_detail  592    0     8.41   449.46   814.11  1217.85        -        -        -        -    59.2     406.5      497     24064.8
list send lateness ms p50=1.69 p99=2.44 max=179.27; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=4.39 / 175.68, workers_list=3.65 / 167.41, sandbox_detail=0.56 / 178.35
dropped_polls: 0
harness: cpu 4.29 core-s over 60.00 s (7.2% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=131.53/s (7892 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=4946/4946, remaining=0, in_doubt=0, errors=0)

=== grid/res-1k.3.jsonl ===
params: resources=1000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm    mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  --------  -------  ----------
sandboxes_list  300    0    12.26   370.72   608.68   759.99    13.39   371.85   609.92   760.91    30.0  620254.9  1237744  18607646.4
workers_list    299    0    15.41   399.94   599.79   891.00        -        -        -        -    29.9    2674.0     2674     79952.6
sandbox_detail  596    0     4.66   346.87   571.58   668.31        -        -        -        -    59.6     406.4      495     24222.9
list send lateness ms p50=1.74 p99=2.38 max=9.60; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=4.42 / 139.67, workers_list=3.64 / 145.41, sandbox_detail=0.64 / 144.51
dropped_polls: 0
harness: cpu 4.98 core-s over 60.00 s (8.3% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=146.85/s (8811 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=5406/5406, remaining=0, in_doubt=0, errors=0)

=== grid/view-1.1.jsonl ===
params: resources=10000 history=0 viewers=1 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route            n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  --  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  30    0    24.00   238.00   481.97   481.97    25.24   239.33   493.20   493.20    30.0  2110578.5  2698074  63317354.0
workers_list    30    0     2.94   300.49   346.33   346.33        -        -        -        -    30.0     2682.0     2682     80460.0
sandbox_detail  60    0    80.44   313.65   662.98   662.98        -        -        -        -    60.0      408.2      410     24490.0
list send lateness ms p50=1.62 p99=11.23 max=11.23; list reads checked=30
act_p50 ms by half of the window (first / second): sandboxes_list=17.58 / 138.68, workers_list=0.53 / 144.14, sandbox_detail=0.35 / 176.46
dropped_polls: 0
harness: cpu 4.68 core-s over 60.00 s (7.8% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=145.08/s (8705 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=14353/14353, remaining=0, in_doubt=0, errors=0)

=== grid/view-1.2.jsonl ===
params: resources=10000 history=0 viewers=1 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route            n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  --  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  30    0    29.32   444.94   585.74   585.74    31.36   445.39   587.19   587.19    30.0  2107647.6  2679064  63229428.0
workers_list    30    0    31.66   293.39   351.43   351.43        -        -        -        -    30.0     2682.0     2682     80460.0
sandbox_detail  60    0    11.87   402.50   527.68   527.68        -        -        -        -    60.0      408.2      410     24492.0
list send lateness ms p50=1.73 p99=19.94 max=19.94; list reads checked=30
act_p50 ms by half of the window (first / second): sandboxes_list=18.61 / 121.72, workers_list=1.01 / 141.53, sandbox_detail=0.46 / 110.54
dropped_polls: 0
harness: cpu 4.84 core-s over 60.00 s (8.1% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=142.33/s (8540 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=14270/14270, remaining=0, in_doubt=0, errors=0)

=== grid/view-1.3.jsonl ===
params: resources=10000 history=0 viewers=1 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route            n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  --  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  30    0    24.28   310.48   371.63   371.63    24.61   311.87   372.85   372.85    30.0  2117687.1  2717236  63530613.0
workers_list    30    0     3.49   336.64   415.32   415.32        -        -        -        -    30.0     2682.0     2682     80460.0
sandbox_detail  60    0     2.93   413.60   502.09   502.09        -        -        -        -    60.0      408.1      410     24488.0
list send lateness ms p50=1.39 p99=22.77 max=22.77; list reads checked=30
act_p50 ms by half of the window (first / second): sandboxes_list=16.19 / 141.31, workers_list=0.52 / 128.80, sandbox_detail=0.18 / 131.53
dropped_polls: 0
harness: cpu 4.77 core-s over 60.00 s (8.0% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=148.02/s (8881 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=14441/14441, remaining=0, in_doubt=0, errors=0)

=== grid/view-100.1.jsonl ===
params: resources=10000 history=0 viewers=100 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route              n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ----  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  3000    0   187.71  1049.36  2270.03  4573.63   234.84  4924.27  6558.38  8329.79    30.0  2091732.7  2672593  62751981.4
workers_list    2992    0   167.60   821.65  1857.66  4555.34        -        -        -        -    29.9     2682.0     2682     80245.4
sandbox_detail  5949    0   161.66   818.90  1722.89  4046.07        -        -        -        -    59.5      407.8      497     24262.0
list send lateness ms p50=1.59 p99=5941.56 max=7807.45; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=175.36 / 197.77, workers_list=164.48 / 170.77, sandbox_detail=152.40 / 168.04
dropped_polls: 0
harness: cpu 15.01 core-s over 60.00 s (25.0% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=134.63/s (8078 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=14039/14039, remaining=0, in_doubt=0, errors=0)

=== grid/view-100.2.jsonl ===
params: resources=10000 history=0 viewers=100 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route              n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ----  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  3000    0    25.79   430.26   666.11  1115.70    28.58   433.74   667.58  1116.77    30.0  2120277.2  2705457  63608316.8
workers_list    2993    0     4.48   409.39   664.11  1340.78        -        -        -        -    29.9     2682.0     2682     80272.3
sandbox_detail  5961    0     4.05   409.37   672.63  1824.88        -        -        -        -    59.6      408.0      410     24321.9
list send lateness ms p50=1.99 p99=10.82 max=334.19; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=17.65 / 197.32, workers_list=0.57 / 176.53, sandbox_detail=0.30 / 171.77
dropped_polls: 0
harness: cpu 14.49 core-s over 60.00 s (24.2% of one core)
seeding: retries=64 failures=0
churn: intended=175.00/s (10500 events), achieved=139.63/s (8378 ok, 0 failed)
exited_entries_first_list: 1
violations: duplicate=0, missing=0
cleanup: ok (terminated=14189/14189, remaining=0, in_doubt=0, errors=0)

=== grid/view-100.3.jsonl ===
params: resources=10000 history=0 viewers=100 duration=60.0s interval=2.0s detail=2 event_rate=100.0/s burst=10.0x/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route              n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ----  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  3000    0    25.31   457.58   656.16  1528.22    27.38   459.43   657.14  1528.92    30.0  2120348.6  2705724  63610458.2
workers_list    2994    0     4.23   421.07   641.53  1266.87        -        -        -        -    29.9     2682.0     2682     80299.1
sandbox_detail  5964    0     3.70   421.01   635.71  1176.32        -        -        -        -    59.6      408.0      499     24335.0
list send lateness ms p50=1.46 p99=9.05 max=298.66; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=17.84 / 202.55, workers_list=0.59 / 169.58, sandbox_detail=0.32 / 165.43
dropped_polls: 0
harness: cpu 14.26 core-s over 60.00 s (23.8% of one core)
seeding: retries=0 failures=0
churn: intended=175.00/s (10500 events), achieved=139.17/s (8350 ok, 0 failed)
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=14175/14175, remaining=0, in_doubt=0, errors=0)
```

</details>

## Dashboard read path after group commit: the same grid at rates the stack holds (`dashboard_load/grid.sh --calibrate`)

The grid of the section above, run again after the embedded log began committing in groups (#1767, `00866769`), for
#1588. The stack is `rvisor local up --mode real --worker null`, so jobs are placed and recorded and no guest runs.
This tracks the same harness over time on the same machine; it is not a paired comparison with the first grid, whose
numbers are from another day and from fixed rates.

- **Command:** `crates/rvisor-bench/dashboard_load/grid.sh --calibrate target/release ./dashboard-grid 3`, after
  the release build below, with `./dashboard-grid` a directory that does not exist yet
  (a calibration stage, then nine cells, three runs each, a fresh stack per run, 60 s measured per run). The
  calibration is `load.py --calibrate --resolve-in-doubt --resources 10000` in steps of 50 events/s held 5 s each,
  and gives the held rate C. Each run is one `load.py` invocation with `--duration 60 --interval 2
  --detail-per-poll 2 --burst-seconds 5 --resolve-in-doubt --check-viewers 2 --seed-concurrency 64
  --churn-concurrency 64 --seed <run>`, the cell's `--resources`, `--viewers` and `--history`, and rates derived
  from C: `--event-rate 0.50 C --burst-rate 1.25 C` for the base and axis cells, `0.10 C` and `0.50 C` for
  `rate-10`, `1.25 C` and `1.50 C` for `rate-1000`. The tables below are `report.py` over the 27 output files.
- **Commits:** harness and stack both `main` at `8cb92c5a`.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo build --release` of `rvisor`,
  `rvisor-infra-api`, `rvisor-infra-scheduler`, `rvisor-infra-data` and `rvisor-bench` (the null worker); Python 3.12.3.
- **Machine:** the shared x86-64 cloud virtual machine of the section above: 192 vCPUs (Intel Xeon 6975P-C, 2
  threads per core), 371 GiB RAM, Linux 7.0.0, ext4 on NVMe. Stack and harness on the same machine over loopback.
  Other leads' builds ran on it during the grid: the 1-minute load average at the start of a run was between 4.5
  and 34.7, and 20.0 at the start of the calibration. Not bare metal; the spread between the three runs is part of
  the result.

### Calibration

The stack held 1,546.4 creates and terminates per second (asked 1,550) for 5 s at 64 concurrent; the next step, asked
1,600, completed 1,403.2 with none failed and a growing backlog. So C is 1,546.4: the base cells run at 773.2 events
per second with a 5 s burst at 1,933.0 in the middle of the minute (869.85 on average), `rate-10` at 154.64 with a
burst at 773.2, `rate-1000` at 1,933.0 with a burst at 2,319.6.

### By half of the window

Every cell is `min .. max` over the three runs; latencies are milliseconds from the moment the request was sent,
the median over each half of the minute.

| cell | live / exited / viewers / events per s | list p50, first half | list p50, second half | detail p50, first half | detail p50, second half |
|---|---|---:|---:|---:|---:|
| `res-1k` | 1,000 / 0 / 10 / 773 | `15 .. 16` | `52 .. 56` | `0.37 .. 0.38` | `0.62 .. 0.77` |
| `base` | 10,000 / 0 / 10 / 773 | `32 .. 33` | `73 .. 75` | `0.44 .. 0.50` | `0.80 .. 0.88` |
| `res-100k` † | 100,000 / 0 / 10 / 773 | `222 .. 225` | `269 .. 272` | `0.74 .. 0.98` | `1.16 .. 1.42` |
| `view-1` | 10,000 / 0 / 1 / 773 | `30 .. 32` | `70 .. 83` | `0.33 .. 0.46` | `0.52 .. 0.78` |
| `view-100` | 10,000 / 0 / 100 / 773 | `32 .. 33` | `77 .. 80` | `0.58 .. 0.62` | `1.56 .. 1.70` |
| `rate-10` | 10,000 / 0 / 10 / 155 | `18 .. 19` | `28 .. 28` | `0.20 .. 0.21` | `0.33 .. 0.36` |
| `rate-1000` | 10,000 / 0 / 10 / 1,933 | `54 .. 57` | `124 .. 131` | `1.25 .. 1.43` | `1.14 .. 1.33` |
| `hist-10k` | 10,000 / 10,000 / 10 / 773 | `59 .. 62` | `106 .. 109` | `0.55 .. 0.63` | `0.86 .. 0.87` |
| `hist-100k` | 10,000 / 100,000 / 10 / 773 | `372 .. 386` | `406 .. 415` | `1.00 .. 1.42` | `2.20 .. 2.87` |

† Two of the three `res-100k` runs exited 1 at cleanup, after the measured minute (see "Correctness in the same
runs"). All three runs' measurements are in the row, in this table and the two below.

The median read of one sandbox (a response of about 410 bytes) is between 0.20 and 2.87 ms in every half of every
run, `rate-1000` included, which has a write backlog in all 61 seconds. These are medians of a half: a single read
took up to 261.53 ms (`hist-100k` run 1). The list gets slower through the minute in every cell, `rate-10`
included, which has a backlog in at most 6 seconds: the list is the unpaged route, exited sandboxes stay in it, and
a minute adds about 6,000 of them in `rate-10` and tens of thousands at the other rates (the `base` body averages
4.85 MB and is 8.1 MB at its largest).

### Whole-window figures

"From intended send" adds the time a poll waited behind the same viewer's previous poll (one connection per
viewer, 2 s interval).

| cell | live / exited / viewers / events per s | list p50 | list p99 | list p99 from intended send | detail p50 | detail p99 | list body MB | list MB per viewer-minute |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `res-1k` | 1,000 / 0 / 10 / 773 | `32 .. 34` | `71 .. 86` | `73 .. 88` | `0.45 .. 0.50` | `3.4 .. 4.3` | `3.32 .. 3.33` | `100 .. 100` |
| `base` | 10,000 / 0 / 10 / 773 | `50 .. 50` | `117 .. 119` | `119 .. 129` | `0.61 .. 0.65` | `3.0 .. 4.0` | `4.85 .. 4.85` | `145 .. 146` |
| `res-100k` † | 100,000 / 0 / 10 / 773 | `254 .. 260` | `395 .. 426` | `405 .. 436` | `1.00 .. 1.10` | `19.4 .. 23.5` | `20.13 .. 20.14` | `604 .. 604` |
| `view-1` | 10,000 / 0 / 1 / 773 | `44 .. 50` | `94 .. 155` | `97 .. 157` | `0.47 .. 0.57` | `2.1 .. 3.4` | `4.75 .. 4.76` | `143 .. 143` |
| `view-100` | 10,000 / 0 / 100 / 773 | `52 .. 55` | `140 .. 147` | `149 .. 157` | `0.94 .. 1.01` | `8.7 .. 9.7` | `4.74 .. 4.77` | `142 .. 143` |
| `rate-10` | 10,000 / 0 / 10 / 155 | `22 .. 23` | `32 .. 36` | `36 .. 38` | `0.24 .. 0.33` | `1.2 .. 1.3` | `2.42 .. 2.42` | `73 .. 73` |
| `rate-1000` | 10,000 / 0 / 10 / 1,933 | `87 .. 89` | `157 .. 176` | `182 .. 205` | `1.20 .. 1.32` | `4.9 .. 7.8` | `7.59 .. 7.72` | `228 .. 232` |
| `hist-10k` | 10,000 / 10,000 / 10 / 773 | `77 .. 84` | `136 .. 150` | `148 .. 161` | `0.65 .. 0.73` | `3.1 .. 3.5` | `7.31 .. 7.32` | `219 .. 220` |
| `hist-100k` | 10,000 / 100,000 / 10 / 773 | `403 .. 404` | `589 .. 622` | `684 .. 696` | `1.39 .. 1.62` | `40.8 .. 183.3` | `29.51 .. 29.53` | `885 .. 886` |

| cell | live / exited / viewers / events per s | churn intended per s | churn achieved per s | largest backlog | seconds with a backlog, of 61 | list send lateness p99 ms | harness CPU core-s per 60 s |
|---|---|---:|---:|---:|---:|---:|---:|
| `res-1k` | 1,000 / 0 / 10 / 773 | `870 .. 870` | `870 .. 870` | `350 .. 1358` | `17 .. 21` | `3 .. 4` | `29.5 .. 30.3` |
| `base` | 10,000 / 0 / 10 / 773 | `870 .. 870` | `870 .. 870` | `1212 .. 1367` | `14 .. 18` | `6 .. 7` | `31.6 .. 32.6` |
| `res-100k` † | 100,000 / 0 / 10 / 773 | `870 .. 870` | `870 .. 870` | `3626 .. 3749` | `36 .. 42` | `91 .. 123` | `47.5 .. 48.2` |
| `view-1` | 10,000 / 0 / 1 / 773 | `870 .. 870` | `870 .. 870` | `933 .. 1288` | `15 .. 21` | `37 .. 41` | `28.4 .. 30.4` |
| `view-100` | 10,000 / 0 / 100 / 773 | `870 .. 870` | `868 .. 870` | `4005 .. 4097` | `40 .. 41` | `27 .. 32` | `52.0 .. 53.0` |
| `rate-10` | 10,000 / 0 / 10 / 155 | `206 .. 206` | `206 .. 206` | `1 .. 1` | `3 .. 6` | `2 .. 3` | `8.6 .. 9.3` |
| `rate-1000` | 10,000 / 0 / 10 / 1,933 | `1965 .. 1965` | `1540 .. 1584` | `22896 .. 25572` | `61 .. 61` | `49 .. 57` | `62.9 .. 63.9` |
| `hist-10k` | 10,000 / 10,000 / 10 / 773 | `870 .. 870` | `870 .. 870` | `1559 .. 2191` | `14 .. 19` | `22 .. 42` | `33.6 .. 36.7` |
| `hist-100k` | 10,000 / 100,000 / 10 / 773 | `870 .. 870` | `870 .. 870` | `4136 .. 4429` | `45 .. 48` | `184 .. 191` | `53.5 .. 54.9` |

Intended churn is the average over the minute with the burst. A backlog is events the harness had due and had not
yet sent; in the burst cells it falls again after the burst, though the summary does not say when it is empty and
six of the 21 runs ended short, by up to 105 calls (`view-100` run 3 completed 52,086 of 52,191 intended, none
failed); `rate-1000` is asked
for more than the stack holds and has up to 25,572 queued.

### Correctness in the same runs

- No measured read and no churn call failed: 61,528 reads over the three routes, and 1,413,183 churn calls. No poll was dropped. Of the
  list responses checked for consistency (60 per run, 30 in the `view-1` runs), none had a duplicate `job_id` and
  none missed a sandbox it had to contain. Seeding at 64 concurrent creates needed no retry in any run.
- `res-100k` runs 1 and 3 are not clean: `load.py` exited 1 at cleanup, with 23,688 and 26,962 of 126,096
  sandboxes not terminated (run 2 terminated all of them). Their measurement records are complete and are in the
  tables. The harness counted the failed terminates and did not record what the API answered, so the cause is not
  known; recording the status and code is a harness change.
- An earlier attempt at this grid, the same command earlier that day, stopped in its calibration: in the step at
  1,700 events per second, 170 s into the stack's life, 259 terminates were answered `409` with code `stale_term`
  and the cleanup could not terminate 2,739 sandboxes. It did not happen in this grid, and its output is not part
  of this record. The follow-up below has later runs with the same status and the workers' side of three of them.

### What Is Decided vs Open

- **Observed: under a write backlog in every second, the median read of one sandbox is 1.14 to 1.43 ms**
  (`rate-1000`, both halves). The harness does not measure what a read waited on, and the first grid's 134 to
  163 ms is another day and another schedule, so this says what the medians are and not what changed them. In the
  24 runs that have seconds of both kinds (the three `rate-1000` runs have no second without a backlog), the
  median read in seconds with a backlog and in seconds without differ by at most 2.45 ms (`hist-100k` run 1, over
  all read routes).
- **Observed: this stack completes about 1,550 creates and terminates per second here.** 1,546 held in the
  calibration and 1,540 to 1,584 completed in `rate-1000`, asked for 1,965; the first grid completed 170 to 202.
  One API process and one log on one loaded machine with null workers; it says nothing about a deployed region.
- **Not recurred: a run slow from its first second.** Two of the first grid's 27 runs were; none of these is, as
  far as a first-half median shows (the largest, for the read of one sandbox, is 1.43 ms; a first-half median can
  hide a one-second stall).
- **Still decided, and the larger read cost in this grid: the dashboard does not poll the full list, and exited
  sandboxes have to leave it or be paged.** At these write rates one minute takes the `base` list from 32 to 33 ms
  to 73 to 75 ms and a viewer polling every 2 s reads 145 to 146 MB a minute. The harness reads the unpaged route
  only.
- **Open: `stale_term` on terminate** (one occurrence, above, not reproduced in this grid), and why cleanup after
  `res-100k` failed in two runs of three. Nothing of the workers' side of these runs was kept, so their cause is
  not verified. The follow-up below records later runs in which null workers had fenced themselves (#2198).
- **Nothing is decided from the difference between this grid and the first.** The rates differ and so does the
  day. Each grid's own tables stand for the stack they measured.

### Not Measured Here

- The paged list (#1442), a browser, a real worker, a second machine, TLS, or arm64.
- More than three runs per cell, or runs on an idle machine.
- The held rate on another day: one calibration is in this record. The follow-up below has six more, between
  1,546.6 and 1,840.0.

### Follow-up, 2026-12-02: null workers fence themselves in this cell

Six more invocations of the `res-100k` cell on one day, the last three with the null workers' lease events
recorded. In those three, every step that failed had workers that had fenced themselves. What the failures before
them were is not verified.

- **Commits:** two trees. In each, stack and harness are the same checkout: `grid.sh` runs the `load.py` beside it
  against the binaries it is given.
  - Grids 1 to 3: `ba3f6860`, a commit of #2161's branch on `main` at `bc3766b1`. Its `load.py` is not the one
    #2161 merged (`6bdeebff`).
  - Grids 4 to 6: `2af80bcf`, `main` at `15d3ac2a` plus the commit that makes `rvisor-bench null-worker` print its
    lease events and refusals to stderr (the first commit of #2199, which is on `main` as `441d2986`; the frames
    the worker sends are unchanged). Its harness is `main`'s at `15d3ac2a`: it records what a failed terminate
    was answered (#2004) and predates #2161.
  - `grid.sh` and `report.py` are the same files in `ba3f6860`, `2af80bcf` and `6bdeebff`.
- **Command:** at each tree, `cargo build --release -p rvisor -p rvisor-bench -p rvisor-infra-api -p
  rvisor-infra-scheduler -p rvisor-infra-data -p rvisor-worker`, then for each grid `bash
  crates/rvisor-bench/dashboard_load/grid.sh --calibrate target/release <out> 3 res-100k` with an `<out>` that
  does not exist yet (the driver reuses a calibration it finds there), back to back. A grid whose calibration
  exits 1 stops there, so only grids 2 and 5 have runs. In the first table the rates and exit statuses are the
  driver's status lines (raw below), the refused and cleanup counts are fields of the last line of each
  `<out>/*.jsonl`, and the fenced workers are from the workers' stderr, which is also the second table:
  `grep -h " self_fence cause=" <out>/*.logs/rvisor-bench-null-worker-*.err`.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, release; Python 3.12.3.
- **Machine:** the same as above (192 vCPUs, Intel Xeon 6975P-C, x86-64, Linux 7.0.0; its `MemTotal` is
  389,779,200 kB, 371.7 GiB), shared: the 1-minute load average at the start of a step was between 4.8 and 19.1,
  and 62.5 at the start of grid 6's calibration.
- **Stack:** one API, one scheduler (one voter), eight null workers; lease 30,000 ms and fence margin 5,000 ms, the
  scheduler's defaults, as each worker's join line records.
- **The worker's timers,** by reading `null_worker.rs`, all on the worker's clock: a grant is dated from the moment
  the worker sent the renewal it answers. The first renewal goes out 12,500 ms after that and another every
  2,000 ms while none is answered. At 25,000 ms the worker fences itself: it drops its jobs without reporting an
  exit for them, takes no later reply, and refuses every later terminate, which the API answers `409 stale_term`.
  These are deadlines: a fence line records how many renewals were pending and how long ago the last one went
  out, not when each was sent. At most seven fit between a grant and its fence, so more than seven pending means
  some were carried over a grant: the worker had sent a retry before it processed the reply to an older request,
  that is, it processed at least one grant 2,000 ms or more after sending the request for it. The lines do not say
  where a reply spent that time, nor when the scheduler received a renewal or answered it.

Every step, in order. "Refused" are terminates the API refused, with the second of the harness's window in which
the first was counted; "left" are sandboxes the cleanup could not terminate, of those the step created.

| step | tree | last held rate; the step that failed | exit | churn terminates refused | cleanup: left of created | workers that fenced |
|---|---|---|---:|---:|---:|---|
| grid 1, calibration | `ba3f6860` | 1,547.6/s; at 1,600: 2,892 writes failed, 1,020.2/s completed | 1 | 2,892, from second 157 | 12,909 of 75,998 | not recorded |
| grid 2, calibration | `ba3f6860` | 1,840.0/s; at 2,050: none failed, 1,814.4/s completed | 0 | 0 | 0 of 116,137 | not recorded |
| grid 2, `res-100k` run 1 | `ba3f6860` | | 0 | 0 | 0 of 130,536 | not recorded |
| grid 2, `res-100k` run 2 | `ba3f6860` | | 1 | 0 | 1,097 of 130,601 | not recorded |
| grid 2, `res-100k` run 3 | `ba3f6860` | | 1 | 0 | 57,367 of 129,929 | not recorded |
| grid 3, calibration | `ba3f6860` | 1,805.6/s; at 1,900: none failed, 1,703.0/s completed | 1 | 0 | 1 of 101,801 | not recorded |
| grid 4, calibration | `2af80bcf` | 1,546.6/s; at 1,600: 426 writes failed, 1,512.4/s completed | 1 | 426, from second 157 | 2,822 of 75,990 | 3 of 8 |
| grid 5, calibration | `2af80bcf` | 1,680.2/s; at 1,900: none failed, 1,597.2/s completed | 0 | 0 | 0 of 101,112 | none |
| grid 5, `res-100k` run 1 | `2af80bcf` | | 1 | 1,485, from second 56 | 101,485 of 128,353 | 8 of 8 |
| grid 5, `res-100k` run 2 | `2af80bcf` | | 1 | 0 | 29,120 of 128,353 | 8 of 8 |
| grid 5, `res-100k` run 3 | `2af80bcf` | | 1 | 0 | 41,644 of 128,353 | 8 of 8 |
| grid 6, calibration | `2af80bcf` | 1,646.0/s; at 1,700: 1,607 writes failed, 1,350.2/s completed | 1 | 1,607, from second 169 | 11,629 of 84,302 | 8 of 8 |

Every refusal counted is `409` with code `stale_term`, in the churn and in the cleanup, except in grid 2's run 3,
whose 57,367 are 47,994 of those, 7 `503 worker_not_found`, 4 `502 worker_unreachable` and 9,362 refused
connections. Every failed churn call was a terminate, and no step had a seed failure. Grid 3's calibration exited
1 for the one sandbox its cleanup left; its churn was clean.

The fences of grids 4 to 6, from the workers' stderr (raw lines below):

| step | workers that fenced | at, ms since the worker started | renewals pending | jobs dropped each |
|---|---|---|---|---|
| grid 4, calibration | 3 of 8 | 162,501 to 164,501 | 7, 8, 10 | 736 to 767 |
| grid 5, calibration | none | | | |
| grid 5, `res-100k` run 1 | 8 of 8 | 100,000 (one at 100,001) | 7 each | 12,431 to 12,554 |
| grid 5, `res-100k` run 2 | 8 of 8 | 125,000 (one at 125,001) | 7 each | 3,607 to 3,710 |
| grid 5, `res-100k` run 3 | 8 of 8 | 125,000 to 129,001 | 7 to 9 | 4,958 to 5,513 |
| grid 6, calibration | 8 of 8 | 175,001, all | 7 each | 1,224 to 1,299 |

All 35 lines say `cause=lease_expired` and `grant_age_ms=25000`, which is printed in whole milliseconds.

**What is decided from it**

- **Observed: in grids 4 to 6, the five steps that failed had fenced workers and the one that passed had none.**
  The two failed calibrations (3 of 8 workers, then 8 of 8) and all three `res-100k` runs (8 of 8 each). That is
  three `res-100k` runs of three with the diagnostics; it is not every run of the cell, since run 1 of grid 2
  and run 2 of this record's own grid terminated everything.
- **Not verified: what the failures without a workers' side were.** That is the earlier attempt's `stale_term`,
  this record's two failed cleanups (which have no status at all), and grids 1 to 3. The API answers `409
  stale_term` for a lease-term, leader-term or placement-epoch mismatch as well, so the status alone does not say
  that a worker had fenced. A fence is one way these symptoms arise; it is not shown to be what they were.
- **A failed calibration step is not by itself a write-path limit.** Four of these six calibrations exited 1:
  three with refused terminates in the failing step and one with a single sandbox left at cleanup. The two of the
  four that have a workers' side had fenced workers. The seven held rates on this machine, this record's own and
  then these six in order, are 1,546.4, 1,547.6, 1,840.0, 1,805.6, 1,546.6, 1,680.2 and 1,646.0 per second. So
  "about 1,550 per second" above is what one run held and not a ceiling of the stack. The machine is shared and
  the trees differ, so the spread says nothing about a difference between the trees either. A calibration is to
  be read with the workers' stderr before its rate is used.
- **Open, with control (#2198):** why a worker applies no usable grant in the 12,500 ms after its first renewal
  is due, which these lines cannot split into a scheduler that answers late, a reply that does not arrive and a
  worker that reads it late; and what should happen to the jobs of a worker that has fenced, since the null worker
  drops them without an exit report and the cleanup then cannot terminate them. The real worker has the same timer
  formulas by reading and was not measured under this load.

<details>
<summary>Raw output: the status lines of the six grids (click to expand)</summary>

The driver scripts' `###` lines and the calibration's two summary lines, in order; the per-second series of each
failing step and the build output are left out, and the kernel string is cut to its version.

```text
### tree ba3f6860 (main bc3766b1 + #2161) build start 2026-12-02T15:06:20Z load=10.35 16.40 16.90
### build exit=0 end 2026-12-02T15:07:22Z
### grid start 2026-12-02T15:07:22Z nproc=192 mem=372 GiB kernel=7.0.0 python=Python 3.12.3 rustc=rustc 1.100.0 (0ef1bc386 2026-11-09) load=20.37 18.74 17.70
### calibrate start 15:07:22 load=19.06 18.49 17.63
calibrate: last_held_rate=1547.60/s (intended=1550.00/s)
failing_step: step=31 rate=1600.00/s reason=write_failed_and_achieved_below_90pct (achieved=1020.20/s, succeeded=5101, failed=2892)
### calibrate exit=1 end 15:10:43
### calibrate failed (exit=1)
### grid exit=1 end 2026-12-02T15:10:43Z load=14.78 17.82 17.57
### done 2026-12-02T15:10:43Z
### grid 2 start 2026-12-02T15:31:28Z load=4.81 7.76 11.13
### calibrate start 15:31:28 load=4.81 7.76 11.13
calibrate: last_held_rate=1840.00/s (intended=2000.00/s)
failing_step: step=40 rate=2050.00/s reason=achieved_below_90pct (achieved=1814.40/s, succeeded=9072, failed=0)
### calibrate exit=0 end 15:35:03
### calibrate held_rate=1840.00/s
### res-100k.1 start 15:35:05 load=12.26 8.58 10.63
### res-100k.1 exit=0 end 15:37:19
### res-100k.2 start 15:37:20 load=6.87 7.96 10.14
### res-100k.2 exit=1 end 15:39:40
### res-100k.3 start 15:39:41 load=15.12 10.20 10.60
### res-100k.3 exit=1 end 15:44:19
### GRID DONE
### grid 2 exit=0 end 2026-12-02T15:44:19Z load=10.41 12.92 11.87
### grid 3 start 2026-12-02T15:44:19Z load=10.41 12.92 11.87
### calibrate start 15:44:19 load=10.41 12.92 11.87
calibrate: last_held_rate=1805.60/s (intended=1850.00/s)
failing_step: step=37 rate=1900.00/s reason=achieved_below_90pct (achieved=1703.00/s, succeeded=8515, failed=0)
### calibrate exit=1 end 15:47:39
### calibrate failed (exit=1)
### grid 3 exit=1 end 2026-12-02T15:47:39Z load=27.24 16.15 13.15
### done 2026-12-02T15:47:39Z
### tree main 15d3ac2a + null worker diagnostics build start 2026-12-02T16:01:14Z load=13.73 14.54 12.85 disk=59G
### build exit=0 end 2026-12-02T16:01:33Z
### grid 4 start 2026-12-02T16:01:33Z load=16.34 15.11 13.07
### calibrate start 16:01:33 load=16.34 15.11 13.07
calibrate: last_held_rate=1546.60/s (intended=1550.00/s)
failing_step: step=31 rate=1600.00/s reason=write_failed (achieved=1512.40/s, succeeded=7562, failed=426)
### calibrate exit=1 end 16:04:28
### calibrate failed (exit=1)
### grid 4 exit=1 end 2026-12-02T16:04:28Z load=16.96 16.17 13.87
### grid 5 start 2026-12-02T16:04:28Z load=16.96 16.17 13.87
### calibrate start 16:04:28 load=16.96 16.17 13.87
calibrate: last_held_rate=1680.20/s (intended=1850.00/s)
failing_step: step=37 rate=1900.00/s reason=achieved_below_90pct (achieved=1597.20/s, succeeded=7986, failed=0)
### calibrate exit=0 end 16:07:48
### calibrate held_rate=1680.20/s
### res-100k.1 start 16:07:49 load=12.79 15.32 14.02
### res-100k.1 exit=1 end 16:14:09
### res-100k.2 start 16:14:10 load=10.97 14.80 14.52
### res-100k.2 exit=1 end 16:17:34
### res-100k.3 start 16:17:34 load=13.32 14.83 14.68
### res-100k.3 exit=1 end 16:21:32
### GRID DONE
### grid 5 exit=0 end 2026-12-02T16:21:32Z load=62.45 35.70 22.75
### grid 6 start 2026-12-02T16:21:32Z load=62.45 35.70 22.75
### calibrate start 16:21:33 load=62.45 35.70 22.75
calibrate: last_held_rate=1646.00/s (intended=1650.00/s)
failing_step: step=33 rate=1700.00/s reason=write_failed_and_achieved_below_90pct (achieved=1350.20/s, succeeded=6751, failed=1607)
### calibrate exit=1 end 16:25:01
### calibrate failed (exit=1)
### grid 6 exit=1 end 2026-12-02T16:25:01Z load=18.31 26.44 21.66
### done 2026-12-02T16:25:01Z
```

</details>

<details>
<summary>Raw output: every `self_fence` line of the six steps (stack 2af80bcf, click to expand)</summary>

```text
=== grid 4, calibration ===
null-worker 3: t_ms=164501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=8 last_renew_ago_ms=499 dropped_jobs=767
null-worker 6: t_ms=162501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=742
null-worker 8: t_ms=164501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=10 last_renew_ago_ms=1320 dropped_jobs=736
=== grid 5, calibration ===
(no self_fence line)
=== grid 5, res-100k run 1 ===
null-worker 1: t_ms=100000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=12550
null-worker 2: t_ms=100000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=12554
null-worker 3: t_ms=100000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=12492
null-worker 4: t_ms=100001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=12539
null-worker 5: t_ms=100000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=12431
null-worker 6: t_ms=100000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=12493
null-worker 7: t_ms=100000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=12453
null-worker 8: t_ms=100000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=12487
=== grid 5, res-100k run 2 ===
null-worker 1: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3612
null-worker 2: t_ms=125001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3639
null-worker 3: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3616
null-worker 4: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3607
null-worker 5: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3656
null-worker 6: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3710
null-worker 7: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3669
null-worker 8: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3611
=== grid 5, res-100k run 3 ===
null-worker 1: t_ms=127000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=5224
null-worker 2: t_ms=127001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=5139
null-worker 3: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=5512
null-worker 4: t_ms=127001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=9 last_renew_ago_ms=499 dropped_jobs=5139
null-worker 5: t_ms=129001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=8 last_renew_ago_ms=1385 dropped_jobs=4958
null-worker 6: t_ms=127000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=5190
null-worker 7: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=5513
null-worker 8: t_ms=129000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=8 last_renew_ago_ms=1467 dropped_jobs=4969
=== grid 6, calibration ===
null-worker 1: t_ms=175001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1258
null-worker 2: t_ms=175001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1257
null-worker 3: t_ms=175001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1247
null-worker 4: t_ms=175001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1224
null-worker 5: t_ms=175001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1299
null-worker 6: t_ms=175001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1242
null-worker 7: t_ms=175001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1230
null-worker 8: t_ms=175001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1255
```

</details>

<details>
<summary>Raw output: the calibration, the grid's log, and `report.py` for the 27 runs (harness and stack 8cb92c5a, click to expand)</summary>

```text
=== calibrate.jsonl ===
params: resources=10000 history=0 viewers=1 duration=10.0s interval=2.0s detail=1 event_rate=0.0/s burst=1.0x/0.0s seed=1 calibrate=50.0+50.0/sx5.0s
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route  n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm  mean_B  max_B  B/vm
-----  -  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ------  -----  ----
(no request records)
list send lateness ms p50=- p99=- max=-; list reads checked=0
dropped_polls: 0
harness: cpu 71.84 core-s over 161.23 s (44.6% of one core)
seeding: retries=0 failures=0
churn: intended=818.69/s (132000 events), achieved=812.51/s (131003 ok, 0 failed)
calibrate: last_held=1546.40/s (intended=1550.00/s); failed step=31 at 1600.00/s (achieved_below_90pct, achieved=1403.20/s)
exited_entries_first_list: none
violations: duplicate=0, missing=0
cleanup: ok (terminated=75511/75511, remaining=0, in_doubt=0, errors=0)

calibrate: last_held_rate=1546.40/s (intended=1550.00/s)
failing_step: step=31 rate=1600.00/s reason=achieved_below_90pct (achieved=1403.20/s, succeeded=7016, failed=0)
failing_step per-second series:
sec  c_sent    c_ok  c_fail  t_sent    t_ok  t_fail  in_flt  backlog
  0     754     742       0     754     743       0      23       92
  1     768     740       0     767     777       0      41      157
  2     678     695       0     680     679       0      25      399
  3     672     650       0     670     671       0      46      657
  4     661     663       0     661     656       0      49      935
  5       0      43       0       0       6       0       0      935

### calibrate start 07:44:56 load=19.99 16.98 13.08
### calibrate exit=0 end 07:47:45
### calibrate held_rate=1546.40/s
### res-1k.1 start 07:47:49 load=34.69 19.93 14.54
### res-1k.1 exit=0 end 07:48:51
### base.1 start 07:48:51 load=18.42 18.05 14.24
### base.1 exit=0 end 07:49:58
### res-100k.1 start 07:49:59 load=14.41 17.02 14.16
### res-100k.1 exit=1 end 07:53:08
### view-1.1 start 07:53:09 load=6.93 12.59 12.97
### view-1.1 exit=0 end 07:54:17
### view-100.1 start 07:54:17 load=7.06 11.40 12.53
### view-100.1 exit=0 end 07:55:25
### rate-10.1 start 07:55:26 load=9.73 11.39 12.45
### rate-10.1 exit=0 end 07:56:34
### rate-1000.1 start 07:56:34 load=8.76 10.74 12.14
### rate-1000.1 exit=0 end 07:57:42
### hist-10k.1 start 07:57:43 load=6.70 9.72 11.69
### hist-10k.1 exit=0 end 07:58:59
### hist-100k.1 start 07:59:00 load=13.49 11.32 12.10
### hist-100k.1 exit=0 end 08:01:46
### res-1k.2 start 08:01:46 load=6.39 8.98 11.08
### res-1k.2 exit=0 end 08:02:48
### base.2 start 08:02:48 load=4.77 7.99 10.59
### base.2 exit=0 end 08:03:55
### res-100k.2 start 08:03:56 load=4.55 7.25 10.15
### res-100k.2 exit=0 end 08:06:10
### view-1.2 start 08:06:11 load=6.36 6.99 9.66
### view-1.2 exit=0 end 08:07:19
### view-100.2 start 08:07:19 load=9.94 7.74 9.71
### view-100.2 exit=0 end 08:08:27
### rate-10.2 start 08:08:28 load=10.89 8.44 9.80
### rate-10.2 exit=0 end 08:09:35
### rate-1000.2 start 08:09:36 load=6.13 7.56 9.41
### rate-1000.2 exit=0 end 08:10:44
### hist-10k.2 start 08:10:44 load=9.53 8.04 9.43
### hist-10k.2 exit=0 end 08:12:03
### hist-100k.2 start 08:12:03 load=10.18 8.80 9.59
### hist-100k.2 exit=0 end 08:14:53
### res-1k.3 start 08:14:54 load=10.63 8.99 9.47
### res-1k.3 exit=0 end 08:15:55
### base.3 start 08:15:56 load=10.09 9.12 9.49
### base.3 exit=0 end 08:17:04
### res-100k.3 start 08:17:04 load=9.74 9.21 9.49
### res-100k.3 exit=1 end 08:20:22
### view-1.3 start 08:20:23 load=6.69 8.99 9.45
### view-1.3 exit=0 end 08:21:30
### view-100.3 start 08:21:31 load=4.48 7.88 9.03
### view-100.3 exit=0 end 08:22:39
### rate-10.3 start 08:22:40 load=8.14 8.20 9.06
### rate-10.3 exit=0 end 08:23:47
### rate-1000.3 start 08:23:48 load=5.14 7.35 8.70
### rate-1000.3 exit=0 end 08:24:56
### hist-10k.3 start 08:24:56 load=5.34 6.97 8.48
### hist-10k.3 exit=0 end 08:26:12
### hist-100k.3 start 08:26:13 load=4.54 6.36 8.14
### hist-100k.3 exit=0 end 08:28:59
### GRID DONE

=== base.1.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  300    0    50.35    94.72   118.90   128.72    52.44    96.62   129.42   133.08    30.0  4850986.8  8103215  145529604.5
workers_list    300    0     1.11     2.73     3.64     4.46        -        -        -        -    30.0     2642.0     2642      79260.0
sandbox_detail  600    0     0.61     1.94     3.96     6.42        -        -        -        -    60.0      409.2      410      24553.6
list send lateness ms p50=1.99 p99=7.06 max=32.17; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=32.44 / 73.98, workers_list=0.85 / 1.40, sandbox_detail=0.44 / 0.81
dropped_polls: 0
harness: cpu 31.57 core-s over 60.00 s (52.6% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.53; max_backlog=1212 at s=34 (backlog_secs=14/61, first_backlog=s=7)
read latency ms (backlog secs / no-backlog secs): p50=1.28 / 0.94, max=118.61 / 128.72
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=36096/36096, remaining=0, in_doubt=0, errors=0)

=== base.2.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  300    0    50.12    94.41   117.35   121.47    51.84    95.84   119.20   123.59    30.0  4849689.6  8103609  145490687.8
workers_list    300    0     1.11     2.41     3.26     4.83        -        -        -        -    30.0     2642.0     2642      79260.0
sandbox_detail  600    0     0.65     2.17     3.24     4.13        -        -        -        -    60.0      409.1      410      24549.0
list send lateness ms p50=1.96 p99=5.75 max=45.75; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=32.71 / 73.02, workers_list=0.88 / 1.47, sandbox_detail=0.49 / 0.88
dropped_polls: 0
harness: cpu 32.47 core-s over 60.00 s (54.1% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.53; max_backlog=1367 at s=34 (backlog_secs=18/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.33 / 0.99, max=121.47 / 121.15
exited_entries_first_list: 1
violations: duplicate=0, missing=0
cleanup: ok (terminated=36096/36096, remaining=0, in_doubt=0, errors=0)

=== base.3.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  300    0    50.02    96.53   118.59   132.29    52.92    98.51   120.49   134.31    30.0  4848131.2  8103476  145443934.8
workers_list    300    0     1.33     2.87     4.41     8.85        -        -        -        -    30.0     2642.0     2642      79260.0
sandbox_detail  600    0     0.61     2.07     3.02     4.87        -        -        -        -    60.0      409.2      410      24554.6
list send lateness ms p50=2.01 p99=6.75 max=53.27; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=33.11 / 75.12, workers_list=1.16 / 1.54, sandbox_detail=0.50 / 0.80
dropped_polls: 0
harness: cpu 32.62 core-s over 60.00 s (54.4% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.00 / 966.57; max_backlog=1364 at s=34 (backlog_secs=16/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.46 / 1.02, max=124.14 / 132.29
exited_entries_first_list: 5
violations: duplicate=0, missing=0
cleanup: ok (terminated=36096/36096, remaining=0, in_doubt=0, errors=0)

=== hist-100k.1.jsonl ===
params: resources=10000 history=100000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   402.87   544.34   621.87   688.86   414.38   620.16   695.58   727.86    30.0  29530193.1  32853415  885905792.3
workers_list    299    0     2.45    28.80    35.91    63.82        -        -        -        -    29.9      2642.0      2642      78995.8
sandbox_detail  598    0     1.57    26.18   183.29   261.53        -        -        -        -    59.8       411.4       412      24599.2
list send lateness ms p50=2.64 p99=191.31 max=224.02; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=379.42 / 410.73, workers_list=2.20 / 3.57, sandbox_detail=1.19 / 2.87
dropped_polls: 0
harness: cpu 53.46 core-s over 60.00 s (89.1% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.00 / 966.27; max_backlog=4136 at s=34 (backlog_secs=45/61, first_backlog=s=0)
read latency ms (backlog secs / no-backlog secs): p50=4.68 / 2.23, max=639.16 / 688.86
exited_entries_first_list: 100001
violations: duplicate=0, missing=0
cleanup: ok (terminated=136096/136096, remaining=0, in_doubt=0, errors=0)

=== hist-100k.2.jsonl ===
params: resources=10000 history=100000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   403.53   547.98   602.23   667.02   412.86   623.60   695.85   740.13    30.0  29515437.4  32870629  885463123.0
workers_list    299    0     2.69    23.31    32.66   182.87        -        -        -        -    29.9      2642.0      2642      78995.8
sandbox_detail  598    0     1.39    25.38    40.83   227.92        -        -        -        -    59.8       412.0       412      24637.6
list send lateness ms p50=2.36 p99=183.94 max=237.93; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=386.23 / 406.08, workers_list=2.10 / 3.65, sandbox_detail=1.00 / 2.61
dropped_polls: 0
harness: cpu 54.19 core-s over 60.00 s (90.3% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.80/s (52188 ok, 0 failed)
series: completed/s (first / second)=772.97 / 966.23; max_backlog=4429 at s=34 (backlog_secs=48/61, first_backlog=s=0)
read latency ms (backlog secs / no-backlog secs): p50=3.95 / 2.33, max=667.02 / 568.06
exited_entries_first_list: 100000
violations: duplicate=0, missing=0
cleanup: ok (terminated=136094/136094, remaining=0, in_doubt=0, errors=0)

=== hist-100k.3.jsonl ===
params: resources=10000 history=100000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   404.42   556.73   588.85   611.48   419.24   620.44   684.09   749.26    30.0  29513004.2  32860545  885390124.9
workers_list    299    0     2.28    22.56    34.45    99.29        -        -        -        -    29.9      2642.0      2642      78995.8
sandbox_detail  598    0     1.62    24.17    63.95   202.35        -        -        -        -    59.8       411.9       412      24631.2
list send lateness ms p50=2.71 p99=188.72 max=218.26; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=371.50 / 414.55, workers_list=1.95 / 2.73, sandbox_detail=1.42 / 2.20
dropped_polls: 0
harness: cpu 54.85 core-s over 60.00 s (91.4% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.43; max_backlog=4299 at s=34 (backlog_secs=46/61, first_backlog=s=0)
read latency ms (backlog secs / no-backlog secs): p50=3.39 / 2.77, max=611.48 / 590.03
exited_entries_first_list: 100002
violations: duplicate=0, missing=0
cleanup: ok (terminated=136096/136096, remaining=0, in_doubt=0, errors=0)

=== hist-10k.1.jsonl ===
params: resources=10000 history=10000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  --------  -----------
sandboxes_list  300    0    83.57   129.33   142.80   180.79    85.47   133.58   148.25   182.51    30.0  7310799.1  10572463  219323972.9
workers_list    300    0     1.48     3.68     5.22    14.40        -        -        -        -    30.0     2642.0      2642      79260.0
sandbox_detail  600    0     0.73     2.12     3.24     9.18        -        -        -        -    60.0      410.0       410      24600.0
list send lateness ms p50=2.00 p99=24.10 max=52.77; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=61.76 / 109.24, workers_list=1.28 / 1.86, sandbox_detail=0.60 / 0.86
dropped_polls: 0
harness: cpu 36.69 core-s over 60.00 s (61.2% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.47; max_backlog=2191 at s=34 (backlog_secs=19/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.44 / 1.16, max=180.79 / 152.37
exited_entries_first_list: 10000
violations: duplicate=0, missing=0
cleanup: ok (terminated=46096/46096, remaining=0, in_doubt=0, errors=0)

=== hist-10k.2.jsonl ===
params: resources=10000 history=10000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  --------  -----------
sandboxes_list  300    0    79.45   121.10   150.40   161.85    82.30   126.15   160.90   174.84    30.0  7313026.0  10573717  219390781.5
workers_list    300    0     1.51     3.70     4.36     6.58        -        -        -        -    30.0     2642.0      2642      79260.0
sandbox_detail  600    0     0.73     2.33     3.49     8.86        -        -        -        -    60.0      410.0       410      24600.0
list send lateness ms p50=1.96 p99=41.52 max=48.31; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=60.36 / 107.29, workers_list=1.30 / 1.80, sandbox_detail=0.63 / 0.87
dropped_polls: 0
harness: cpu 35.96 core-s over 60.00 s (59.9% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.00 / 966.50; max_backlog=1930 at s=34 (backlog_secs=14/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.66 / 1.23, max=152.39 / 161.85
exited_entries_first_list: 10000
violations: duplicate=0, missing=0
cleanup: ok (terminated=46096/46096, remaining=0, in_doubt=0, errors=0)

=== hist-10k.3.jsonl ===
params: resources=10000 history=10000 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  --------  -----------
sandboxes_list  300    0    77.21   123.05   136.42   162.65    79.90   126.51   148.56   164.65    30.0  7317995.2  10573737  219539856.3
workers_list    300    0     1.34     3.25     4.10     6.77        -        -        -        -    30.0     2642.0      2642      79260.0
sandbox_detail  600    0     0.65     2.16     3.13     4.23        -        -        -        -    60.0      410.0       410      24600.0
list send lateness ms p50=1.93 p99=21.89 max=29.49; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=58.54 / 105.85, workers_list=1.14 / 1.80, sandbox_detail=0.55 / 0.87
dropped_polls: 0
harness: cpu 33.57 core-s over 60.00 s (56.0% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.50; max_backlog=1559 at s=34 (backlog_secs=15/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.44 / 1.14, max=162.65 / 135.17
exited_entries_first_list: 10000
violations: duplicate=0, missing=0
cleanup: ok (terminated=46096/46096, remaining=0, in_doubt=0, errors=0)

=== rate-10.1.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=154.64/s burst=773.2/s/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    23.06    31.19    35.84    38.12    24.97    33.19    38.02    61.53    30.0  2423330.5  3202051  72699914.7
workers_list    300    0     0.57     1.28     2.31     6.17        -        -        -        -    30.0     2642.0     2642     79260.0
sandbox_detail  600    0     0.24     0.81     1.20     1.53        -        -        -        -    60.0      408.4      410     24501.6
list send lateness ms p50=2.03 p99=2.48 max=36.90; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=18.70 / 27.83, workers_list=0.53 / 0.63, sandbox_detail=0.21 / 0.33
dropped_polls: 0
harness: cpu 9.30 core-s over 60.00 s (15.5% of one core)
seeding: retries=0 failures=0
churn: intended=206.19/s (12371 events), achieved=206.18/s (12371 ok, 0 failed)
series: completed/s (first / second)=154.63 / 257.70; max_backlog=1 at s=17 (backlog_secs=6/61, first_backlog=s=17)
read latency ms (backlog secs / no-backlog secs): p50=0.54 / 0.52, max=31.98 / 38.12
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=16186/16186, remaining=0, in_doubt=0, errors=0)

=== rate-10.2.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=154.64/s burst=773.2/s/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    22.38    30.43    32.15    34.02    24.33    32.54    35.55    51.76    30.0  2423345.5  3201974  72700364.7
workers_list    300    0     0.57     1.08     1.36     1.82        -        -        -        -    30.0     2642.0     2642     79260.0
sandbox_detail  600    0     0.33     0.92     1.25     1.50        -        -        -        -    60.0      408.3      410     24499.4
list send lateness ms p50=2.03 p99=2.41 max=28.57; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=18.65 / 27.68, workers_list=0.56 / 0.57, sandbox_detail=0.20 / 0.36
dropped_polls: 0
harness: cpu 8.59 core-s over 60.00 s (14.3% of one core)
seeding: retries=0 failures=0
churn: intended=206.19/s (12371 events), achieved=206.18/s (12371 ok, 0 failed)
series: completed/s (first / second)=154.60 / 257.70; max_backlog=1 at s=17 (backlog_secs=3/61, first_backlog=s=17)
read latency ms (backlog secs / no-backlog secs): p50=0.67 / 0.52, max=29.82 / 34.02
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=16186/16186, remaining=0, in_doubt=0, errors=0)

=== rate-10.3.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=154.64/s burst=773.2/s/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    22.39    32.01    35.07    37.93    24.15    34.05    38.01    50.45    30.0  2423339.4  3201974  72700181.5
workers_list    300    0     0.56     1.17     1.65     4.49        -        -        -        -    30.0     2642.0     2642     79260.0
sandbox_detail  600    0     0.28     0.90     1.32     1.73        -        -        -        -    60.0      408.3      410     24500.2
list send lateness ms p50=2.04 p99=2.57 max=26.27; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=18.25 / 28.11, workers_list=0.54 / 0.61, sandbox_detail=0.21 / 0.35
dropped_polls: 0
harness: cpu 8.90 core-s over 60.00 s (14.8% of one core)
seeding: retries=0 failures=0
churn: intended=206.19/s (12371 events), achieved=206.18/s (12371 ok, 0 failed)
series: completed/s (first / second)=154.60 / 257.73; max_backlog=1 at s=17 (backlog_secs=3/61, first_backlog=s=17)
read latency ms (backlog secs / no-backlog secs): p50=0.41 / 0.54, max=30.15 / 37.93
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=16186/16186, remaining=0, in_doubt=0, errors=0)

=== rate-1000.1.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=1933.0/s burst=2319.6/s/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  --------  -----------
sandboxes_list  300    0    87.84   154.05   174.45   200.12    91.42   167.40   205.43   231.70    30.0  7721782.9  13364141  231653486.9
workers_list    300    0     1.77     3.53     5.55    16.98        -        -        -        -    30.0     2642.0      2642      79260.0
sandbox_detail  600    0     1.31     3.20     4.92     8.54        -        -        -        -    60.0      409.5       410      24570.1
list send lateness ms p50=2.04 p99=57.14 max=60.67; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=57.37 / 130.58, workers_list=1.69 / 1.81, sandbox_detail=1.43 / 1.15
dropped_polls: 0
harness: cpu 63.46 core-s over 60.00 s (105.8% of one core)
seeding: retries=0 failures=0
churn: intended=1965.22/s (117913 events), achieved=1583.98/s (95039 ok, 0 failed)
series: completed/s (first / second)=1675.50 / 1491.23; max_backlog=22896 at s=59 (backlog_secs=61/61, first_backlog=s=0)
read latency ms (backlog secs / no-backlog secs): p50=1.85 / -, max=200.12 / -
exited_entries_first_list: 17
violations: duplicate=0, missing=0
cleanup: ok (terminated=57520/57520, remaining=0, in_doubt=0, errors=0)

=== rate-1000.2.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=1933.0/s burst=2319.6/s/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  --------  -----------
sandboxes_list  300    0    88.84   156.62   175.63   187.96    92.81   165.60   190.25   210.79    30.0  7632666.3  13060901  228979989.7
workers_list    300    0     1.68     3.87     4.92     5.68        -        -        -        -    30.0     2642.0      2642      79260.0
sandbox_detail  600    0     1.20     3.42     7.02    20.69        -        -        -        -    60.0      409.6       410      24575.0
list send lateness ms p50=2.15 p99=49.46 max=61.21; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=53.63 / 126.29, workers_list=1.74 / 1.65, sandbox_detail=1.25 / 1.14
dropped_polls: 0
harness: cpu 63.90 core-s over 60.00 s (106.5% of one core)
seeding: retries=0 failures=0
churn: intended=1965.22/s (117913 events), achieved=1546.03/s (92762 ok, 0 failed)
series: completed/s (first / second)=1650.10 / 1441.00; max_backlog=25173 at s=59 (backlog_secs=61/61, first_backlog=s=0)
read latency ms (backlog secs / no-backlog secs): p50=1.78 / -, max=187.96 / -
exited_entries_first_list: 8
violations: duplicate=0, missing=0
cleanup: ok (terminated=56381/56381, remaining=0, in_doubt=0, errors=0)

=== rate-1000.3.jsonl ===
params: resources=10000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=1933.0/s burst=2319.6/s/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  --------  -----------
sandboxes_list  300    0    87.06   147.63   156.84   162.50    90.15   157.34   182.13   226.61    30.0  7587691.7  13042761  227630751.8
workers_list    300    0     1.77     3.92     4.83    11.65        -        -        -        -    30.0     2642.0      2642      79260.0
sandbox_detail  600    0     1.32     3.44     7.76    17.12        -        -        -        -    60.0      409.6       410      24573.4
list send lateness ms p50=1.99 p99=55.58 max=88.01; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=55.44 / 124.48, workers_list=1.81 / 1.75, sandbox_detail=1.31 / 1.33
dropped_polls: 0
harness: cpu 62.89 core-s over 60.00 s (104.8% of one core)
seeding: retries=0 failures=0
churn: intended=1965.22/s (117913 events), achieved=1539.50/s (92370 ok, 0 failed)
series: completed/s (first / second)=1633.03 / 1444.63; max_backlog=25572 at s=59 (backlog_secs=61/61, first_backlog=s=0)
read latency ms (backlog secs / no-backlog secs): p50=1.84 / -, max=162.50 / -
exited_entries_first_list: 12
violations: duplicate=0, missing=0
cleanup: ok (terminated=56185/56185, remaining=0, in_doubt=0, errors=0)

=== res-100k.1.jsonl ===
params: resources=100000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   253.73   346.62   404.02   440.96   257.92   365.16   433.95   484.58    30.0  20138502.5  23455110  604155076.3
workers_list    299    0     1.83    12.08    21.51    23.64        -        -        -        -    29.9      2650.0      2650      79235.0
sandbox_detail  598    0     1.00     4.72    19.35    23.51        -        -        -        -    59.8       410.1       412      24523.6
list send lateness ms p50=1.98 p99=101.75 max=118.11; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=222.55 / 268.83, workers_list=2.34 / 1.57, sandbox_detail=0.74 / 1.31
dropped_polls: 0
harness: cpu 47.65 core-s over 60.00 s (79.4% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.00 / 966.47; max_backlog=3626 at s=34 (backlog_secs=37/61, first_backlog=s=0)
read latency ms (backlog secs / no-backlog secs): p50=1.98 / 1.73, max=440.96 / 347.90
exited_entries_first_list: 12
violations: duplicate=0, missing=0
cleanup: incomplete (terminated=102408/126096, remaining=23688, in_doubt=0, errors=23688)

=== res-100k.2.jsonl ===
params: resources=100000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   253.87   338.78   395.20   482.48   259.91   358.56   404.94   498.54    30.0  20134358.2  23455033  604030746.8
workers_list    299    0     2.13    15.09    28.82   122.99        -        -        -        -    29.9      2650.0      2650      79235.0
sandbox_detail  598    0     1.10     8.27    19.61    26.81        -        -        -        -    59.8       410.1       412      24523.2
list send lateness ms p50=2.06 p99=91.44 max=123.45; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=225.16 / 271.20, workers_list=2.59 / 1.77, sandbox_detail=0.88 / 1.42
dropped_polls: 0
harness: cpu 47.46 core-s over 60.00 s (79.1% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.43; max_backlog=3681 at s=34 (backlog_secs=42/61, first_backlog=s=0)
read latency ms (backlog secs / no-backlog secs): p50=2.23 / 1.76, max=482.48 / 336.08
exited_entries_first_list: 9
violations: duplicate=0, missing=0
cleanup: ok (terminated=126096/126096, remaining=0, in_doubt=0, errors=0)

=== res-100k.3.jsonl ===
params: resources=100000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm      mean_B     max_B         B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ----------  --------  -----------
sandboxes_list  300    0   260.02   358.69   426.15   497.09   266.15   378.91   435.51   518.01    30.0  20134826.0  23455573  604044780.3
workers_list    299    0     1.92    16.53    25.99    49.58        -        -        -        -    29.9      2650.0      2650      79235.0
sandbox_detail  598    0     1.06     7.90    23.52    38.33        -        -        -        -    59.8       410.1       412      24523.8
list send lateness ms p50=1.95 p99=123.33 max=133.30; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=222.41 / 272.06, workers_list=2.10 / 1.80, sandbox_detail=0.98 / 1.16
dropped_polls: 0
harness: cpu 48.19 core-s over 60.00 s (80.3% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.43; max_backlog=3749 at s=34 (backlog_secs=36/61, first_backlog=s=0)
read latency ms (backlog secs / no-backlog secs): p50=2.07 / 1.73, max=497.09 / 344.73
exited_entries_first_list: 11
violations: duplicate=0, missing=0
cleanup: incomplete (terminated=99134/126096, remaining=26962, in_doubt=0, errors=26962)

=== res-1k.1.jsonl ===
params: resources=1000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    32.11    69.69    74.93   103.09    34.69    71.31    77.01   105.11    30.0  3330108.7  6573730  99903261.7
workers_list    300    0     0.83     2.12     3.11     4.82        -        -        -        -    30.0     2634.0     2634     79020.0
sandbox_detail  600    0     0.46     1.80     3.40     4.63        -        -        -        -    60.0      408.2      410     24489.1
list send lateness ms p50=1.92 p99=3.39 max=25.79; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=16.33 / 52.19, workers_list=0.59 / 1.16, sandbox_detail=0.38 / 0.62
dropped_polls: 0
harness: cpu 29.53 core-s over 60.00 s (49.2% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.53; max_backlog=350 at s=34 (backlog_secs=17/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.16 / 0.70, max=103.09 / 80.80
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=27096/27096, remaining=0, in_doubt=0, errors=0)

=== res-1k.2.jsonl ===
params: resources=1000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    33.95    68.32    71.17    83.79    36.64    70.39    72.76    86.04    30.0  3323693.3  6573890  99710798.6
workers_list    300    0     0.91     2.37     3.15     4.66        -        -        -        -    30.0     2634.0     2634     79020.0
sandbox_detail  600    0     0.50     2.07     4.26     9.04        -        -        -        -    60.0      408.7      410     24521.0
list send lateness ms p50=2.02 p99=3.87 max=32.48; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=15.45 / 54.19, workers_list=0.62 / 1.27, sandbox_detail=0.38 / 0.77
dropped_polls: 0
harness: cpu 30.26 core-s over 60.00 s (50.4% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.07 / 966.43; max_backlog=1358 at s=34 (backlog_secs=17/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.21 / 0.82, max=83.79 / 76.82
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=27096/27096, remaining=0, in_doubt=0, errors=0)

=== res-1k.3.jsonl ===
params: resources=1000 history=0 viewers=10 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route             n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B        B/vm
--------------  ---  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  ----------
sandboxes_list  300    0    33.84    76.94    85.69    87.23    36.24    78.93    87.68    89.11    30.0  3327578.5  6573617  99827356.3
workers_list    300    0     0.89     2.66     3.87     4.57        -        -        -        -    30.0     2634.0     2634     79020.0
sandbox_detail  600    0     0.45     2.13     3.64     5.75        -        -        -        -    60.0      408.2      410     24494.4
list send lateness ms p50=2.01 p99=3.49 max=34.26; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=15.38 / 55.65, workers_list=0.59 / 1.34, sandbox_detail=0.37 / 0.67
dropped_polls: 0
harness: cpu 29.74 core-s over 60.00 s (49.6% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.53; max_backlog=833 at s=34 (backlog_secs=21/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.05 / 0.75, max=80.45 / 87.23
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=27096/27096, remaining=0, in_doubt=0, errors=0)

=== view-1.1.jsonl ===
params: resources=10000 history=0 viewers=1 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route            n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  --  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  30    0    49.76    95.88   106.16   106.16    58.33    97.78   107.28   107.28    30.0  4755906.2  7931664  142677186.0
workers_list    30    0     1.05     2.77     3.04     3.04        -        -        -        -    30.0     2642.0     2642      79260.0
sandbox_detail  60    0     0.57     1.73     3.42     3.42        -        -        -        -    60.0      409.1      410      24544.0
list send lateness ms p50=1.57 p99=36.57 max=36.57; list reads checked=30
act_p50 ms by half of the window (first / second): sandboxes_list=31.78 / 70.13, workers_list=0.86 / 1.42, sandbox_detail=0.45 / 0.78
dropped_polls: 0
harness: cpu 28.35 core-s over 60.00 s (47.2% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.83/s (52190 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.50; max_backlog=940 at s=34 (backlog_secs=15/61, first_backlog=s=7)
read latency ms (backlog secs / no-backlog secs): p50=1.29 / 0.86, max=94.78 / 106.16
exited_entries_first_list: 1
violations: duplicate=0, missing=0
cleanup: ok (terminated=36095/36095, remaining=0, in_doubt=0, errors=0)

=== view-1.2.jsonl ===
params: resources=10000 history=0 viewers=1 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route            n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  --  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  30    0    47.07    96.50   155.44   155.44    55.32    98.48   157.35   157.35    30.0  4753774.7  7931474  142613240.0
workers_list    30    0     1.16     3.45     3.64     3.64        -        -        -        -    30.0     2642.0     2642      79260.0
sandbox_detail  60    0     0.47     1.65     3.06     3.06        -        -        -        -    60.0      409.1      410      24546.0
list send lateness ms p50=1.98 p99=39.20 max=39.20; list reads checked=30
act_p50 ms by half of the window (first / second): sandboxes_list=32.50 / 82.74, workers_list=0.89 / 1.83, sandbox_detail=0.46 / 0.52
dropped_polls: 0
harness: cpu 30.38 core-s over 60.00 s (50.6% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.83/s (52190 ok, 0 failed)
series: completed/s (first / second)=773.07 / 966.47; max_backlog=1288 at s=34 (backlog_secs=21/61, first_backlog=s=7)
read latency ms (backlog secs / no-backlog secs): p50=1.34 / 0.89, max=84.78 / 155.44
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=36095/36095, remaining=0, in_doubt=0, errors=0)

=== view-1.3.jsonl ===
params: resources=10000 history=0 viewers=1 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route            n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  --  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  30    0    44.44    86.27    94.50    94.50    53.66    88.17    96.56    96.56    30.0  4757605.9  7931642  142728177.0
workers_list    30    0     1.16     2.75     3.09     3.09        -        -        -        -    30.0     2642.0     2642      79260.0
sandbox_detail  60    0     0.50     1.54     2.12     2.12        -        -        -        -    60.0      409.2      410      24554.0
list send lateness ms p50=1.92 p99=41.02 max=41.02; list reads checked=30
act_p50 ms by half of the window (first / second): sandboxes_list=29.91 / 74.38, workers_list=0.93 / 1.34, sandbox_detail=0.33 / 0.61
dropped_polls: 0
harness: cpu 28.47 core-s over 60.00 s (47.5% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.83/s (52190 ok, 0 failed)
series: completed/s (first / second)=773.10 / 966.37; max_backlog=933 at s=34 (backlog_secs=19/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.07 / 0.93, max=79.02 / 94.50
exited_entries_first_list: 6
violations: duplicate=0, missing=0
cleanup: ok (terminated=36095/36095, remaining=0, in_doubt=0, errors=0)

=== view-100.1.jsonl ===
params: resources=10000 history=0 viewers=100 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=1
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route              n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  ----  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  3000    0    53.31   107.50   147.46   234.33    55.97   116.32   156.88   238.00    30.0  4767050.2  8120660  143011505.0
workers_list    2998    0     1.33     4.28     8.05    88.95        -        -        -        -    30.0     2642.0     2642      79207.2
sandbox_detail  5996    0     0.94     4.93     9.65    45.46        -        -        -        -    60.0      409.1      410      24529.5
list send lateness ms p50=2.13 p99=26.95 max=77.30; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=32.77 / 77.48, workers_list=1.06 / 1.72, sandbox_detail=0.58 / 1.56
dropped_polls: 0
harness: cpu 52.05 core-s over 60.00 s (86.8% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.85/s (52191 ok, 0 failed)
series: completed/s (first / second)=773.07 / 966.43; max_backlog=4057 at s=34 (backlog_secs=40/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.91 / 0.97, max=234.33 / 147.25
exited_entries_first_list: 0
violations: duplicate=0, missing=0
cleanup: ok (terminated=36096/36096, remaining=0, in_doubt=0, errors=0)

=== view-100.2.jsonl ===
params: resources=10000 history=0 viewers=100 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=2
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route              n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  ----  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  3000    0    55.00   113.66   143.85   189.78    58.32   119.84   156.68   211.36    30.0  4757977.7  8120860  142739331.6
workers_list    2999    0     1.36     4.62     9.06    36.10        -        -        -        -    30.0     2642.0     2642      79233.6
sandbox_detail  5996    0     1.01     5.51     9.08    68.34        -        -        -        -    60.0      409.1      410      24531.9
list send lateness ms p50=2.09 p99=29.24 max=57.91; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=32.55 / 79.75, workers_list=1.03 / 1.83, sandbox_detail=0.62 / 1.70
dropped_polls: 0
harness: cpu 52.98 core-s over 60.00 s (88.3% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=869.83/s (52190 ok, 0 failed)
series: completed/s (first / second)=773.03 / 966.50; max_backlog=4005 at s=34 (backlog_secs=40/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=2.05 / 0.98, max=189.78 / 124.82
exited_entries_first_list: 9
violations: duplicate=0, missing=0
cleanup: ok (terminated=36095/36095, remaining=0, in_doubt=0, errors=0)

=== view-100.3.jsonl ===
params: resources=10000 history=0 viewers=100 duration=60.0s interval=2.0s detail=2 event_rate=773.2/s burst=1933.0/s/5.0s seed=3
latencies in ms (act = actual-send, int = intended-send); vm = viewer-minute
route              n  err  act_p50  act_p95  act_p99  act_max  int_p50  int_p95  int_p99  int_max  req/vm     mean_B    max_B         B/vm
--------------  ----  ---  -------  -------  -------  -------  -------  -------  -------  -------  ------  ---------  -------  -----------
sandboxes_list  3000    0    52.28   109.19   139.68   213.37    55.16   115.90   149.18   216.11    30.0  4744209.6  8103504  142326287.2
workers_list    2999    0     1.34     4.38     8.84    55.91        -        -        -        -    30.0     2642.0     2642      79233.6
sandbox_detail  5998    0     0.98     5.10     8.71    52.22        -        -        -        -    60.0      409.1      410      24539.9
list send lateness ms p50=2.08 p99=32.34 max=61.81; list reads checked=60
act_p50 ms by half of the window (first / second): sandboxes_list=32.43 / 78.23, workers_list=1.06 / 1.73, sandbox_detail=0.61 / 1.60
dropped_polls: 0
harness: cpu 52.87 core-s over 60.00 s (88.1% of one core)
seeding: retries=0 failures=0
churn: intended=869.85/s (52191 events), achieved=868.10/s (52086 ok, 0 failed)
series: completed/s (first / second)=773.03 / 961.73; max_backlog=4097 at s=34 (backlog_secs=41/61, first_backlog=s=2)
read latency ms (backlog secs / no-backlog secs): p50=1.89 / 1.01, max=213.37 / 132.98
exited_entries_first_list: 1
violations: duplicate=0, missing=0
cleanup: ok (terminated=36043/36043, remaining=0, in_doubt=0, errors=0)
```

</details>

### Follow-up, 2026-12-02: in three calibrations the scheduler's reader waited on a full session backlog before it read a renewal

Three more runs of the `res-100k` cell on the same day, each three grids back to back, to find where a renewal's
answer spends the time the follow-up above could not place. Two of the runs print, on each fence line, how long
the last frame the worker handled had waited and what was queued behind it: both fields print 0 on all 57. The third
run's scheduler could report its reader's waits: in each of its three calibrations, before the first renewal the
line reports for a worker, the reader had spent 26.8 to 42.6 s in all waiting for room in that worker's full
session backlog. No run here ran `res-100k` with that scheduler line, and none isolates the dashboard's reads.

- **Commits:** three trees. In each, stack and harness are the same checkout.
  - Run A: `main` at `256ab993`, which has the four lines of #2226 on the scheduler's standard error (a state wait,
    a hand-off into a full session backlog, a placement pass and a frame write, each printed when one of them took
    a second or more and returned).
  - Run B: `main` at `451417ed` plus the first null worker commit of #2413 (`cdea5f21` on its branch), which adds
    `inbound_wait_ms` and `inbound_backlog` to the null worker's `self_fence` and `renewal` lines.
  - Run C: the head of #2394, `11f358ec` (`main` at `216caaaf` plus a fifth scheduler line, below), merged with
    that commit and the next of #2413 (`3ab7c5dd`), which adds `sent_frames`. The two sides touch different
    crates. #2394 was not on `main` when run C ran; it merged afterwards as `3c56cb86`.
- **Command:** at each tree, `cargo build --release -p rvisor -p rvisor-bench -p rvisor-infra-api -p
  rvisor-infra-scheduler -p rvisor-infra-data -p rvisor-worker`, then for each grid `bash
  crates/rvisor-bench/dashboard_load/grid.sh --calibrate target/release <out> 3 res-100k` with an `<out>` that
  does not exist yet. A grid whose calibration exits 1 stops there. The tables are computed from the driver's status
  lines, `grep -h " self_fence " <out>/*.logs/rvisor-bench-null-worker-*.err`,
  `<out>/*.logs/rvisor-infra-scheduler.err` and, for the harness's write counts, the last record of
  `<out>/calibrate.jsonl`, all raw below. One row of the second table, "printed at", is not in those: it is from a
  watcher that stamped each line of the log files with the wall clock as it was written, with the stamp of the
  first worker's `join` line as zero. The watcher is not committed, so that row is a claim, and so is anything
  that compares it with a worker's own `t_ms`, which counts from that worker's start (the `join` lines of these
  runs say `t_ms` 0 to 10).
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, release; Python 3.12.3.
- **Machine:** the same as above (192 vCPUs, Intel Xeon 6975P-C, x86-64, Linux 7.0.0), shared: the 1-minute load
  average at the start of a step was between 10.4 and 58.3.
- **Stack:** one API, one scheduler (one voter), eight null workers; lease 30,000 ms and fence margin 5,000 ms.
- **The worker's fields,** by reading `null_worker.rs`. A reader thread reads whole frames from the control-plane
  socket, decodes them and queues them, stamping each after it is decoded. `inbound_wait_ms` is the time from that
  stamp to the main loop taking the frame, in whole milliseconds, so 0 is anything under 1 ms; it does not include
  time the bytes spent in the socket or the reader spent descheduled before the stamp. `inbound_backlog` is how
  many frames the reader had counted that the main loop had not yet taken, which can include one it has not
  queued yet. Both are a sample of one frame. A fence that a timer fires carries the sample of the last
  control-plane frame handled, however long ago that was, or the initial zeros; a fence inside a reply's handler
  carries that reply's. A timer expiry and an accepted reply that had already expired when it arrived both print
  `cause=lease_expired`, so that line does not say which of the two it was; a reply's handler that fences for
  another reason prints `renewal_refused` or `invalid_window`. `sent_frames` is cumulative: the frames handed to
  a flush towards the scheduler since the join, renewals included, counted before the batch is encoded and
  written, and a line carries the count before the flush that follows it.
- **The scheduler's fifth line** (#2394): one reader thread per worker takes frames off the socket in order,
  answers a renewal itself, and hands every other frame to that worker's session thread through a queue of 4,096
  frames, waiting when it is full. The reader sums the time it waited for room, and the frames it handed over that
  way, since the last renewal it read, and prints both when it reads a renewal and the sum is a second or more.
  The sum is of completed waits between two renewals read; it is not the time one renewal request spent in
  flight, and it can include waiting from before that request was sent.

Every step, in order. "Scheduler lines" counts the fifth line, then every other line on the scheduler's standard
error.

| run | step | last held rate; the step that failed | exit | workers that fenced | at, ms since the worker started | renewals pending | jobs dropped each | `inbound_wait_ms`; `inbound_backlog` | `sent_frames` each | scheduler lines |
|---|---|---|---:|---|---|---|---|---|---|---|
| A | grid 1, calibration | 1,298.2/s; 1,350/s | 1 | 1 of 8 | 137,503 | 7 | 1,192 | not printed | not printed | 0; 0 |
| A | grid 2, calibration | 1,818.6/s; 1,900/s | 0 | none |  |  |  |  |  | 0; 0 |
| A | grid 2, `res-100k` run 1 |  | 1 | 8 of 8 | 125,000 to 125,001 | 7 | 4,138 to 4,271 | not printed | not printed | 0; 0 |
| A | grid 2, `res-100k` run 2 |  | 0 | none |  |  |  |  |  | 0; 0 |
| A | grid 2, `res-100k` run 3 |  | 1 | 8 of 8 | 112,500 to 133,001 | 7 to 15 | 6,498 to 9,946 | not printed | not printed | 0; 1 |
| A | grid 3, calibration | 1,935.2/s; 2,200/s | 1 | 8 of 8 | 225,001 | 7 | 1,145 to 1,299 | not printed | not printed | 0; 0 |
| B | grid 1, calibration | 1,663.4/s; 1,850/s | 0 | none |  |  |  |  |  | 0; 1 |
| B | grid 1, `res-100k` run 1 |  | 1 | 8 of 8 | 91,500 to 93,500 | 12 to 13 | 12,451 to 12,592 | 0; 0 | not printed | 0; 2 |
| B | grid 1, `res-100k` run 2 |  | 1 | 8 of 8 | 125,002 to 137,503 | 7 to 13 | 2,991 to 3,936 | 0; 0 | not printed | 0; 0 |
| B | grid 1, `res-100k` run 3 |  | 1 | 8 of 8 | 125,000 to 125,001 | 7 | 2,840 to 3,000 | 0; 0 | not printed | 0; 2 |
| B | grid 2, calibration | 1,044.6/s; 1,100/s | 1 | 8 of 8 | 112,500 to 131,001 | 7 to 14 | 312 to 1,248 | 0; 0 | not printed | 0; 1 |
| B | grid 3, calibration | 749.4/s; 800/s | 1 | 1 of 8 | 87,500 | 7 | 1,183 | 0; 0 | not printed | 0; 3 |
| C | grid 1, calibration | 2,022.0/s; 2,200/s | 1 | 8 of 8 | 225,001 | 7 | 1,213 to 1,288 | 0; 0 | 81,350 to 84,081 | 23; 0 |
| C | grid 2, calibration | 1,797.0/s; 1,850/s | 1 | 8 of 8 | 187,501 | 7 | 1,228 to 1,296 | 0; 0 | 61,267 to 64,281 | 29; 0 |
| C | grid 3, calibration | 1,048.6/s; 1,100/s | 1 | 8 of 8 | 112,500 | 7 | 1,210 to 1,302 | 0; 0 | 34,259 to 37,421 | 39; 3 |

- **Run A:** workers fenced in four of six steps and the scheduler printed none of #2226's four lines. Its one line
  is a `slow wal batch` of 168 ms.
- **Run B:** all 33 fence lines over five steps say `inbound_wait_ms=0` and `inbound_backlog=0`, with 7 to 14
  renewals pending. That is what the lines say; they are one sample per fence and not a trace of each frame, so
  they do not by themselves show when an answer reached the worker's socket. The scheduler's nine lines are seven
  `slow wal batch` lines (100 to 269 ms) and two `slow log write append_exit` lines (288 and 317 ms) from the log
  path, and none of #2226's four.
- **Run C:** every calibration exited 1, so no `res-100k` step ran. All 24 fence lines again say
  `inbound_wait_ms=0` and `inbound_backlog=0`, and the fifth line printed for every worker in every grid:

| | grid 1 | grid 2 | grid 3 |
|---|---|---|---|
| fences, `t_ms` on each worker's own clock | 225,001 | 187,501 | 112,500 |
| first line of each worker printed at (watcher's clock; a claim) | 242.7 to 246.7 s | 199.4 to 207.3 s | 120.5 to 132.6 s |
| first line: frames ahead of the renewal | 6,596 to 7,621 | 4,235 to 6,107 | 3,700 to 5,461 |
| first line: waited for room | 37.8 to 42.6 s | 29.9 to 40.2 s | 26.8 to 42.1 s |
| first line: frames divided by that wait | 174 to 179 per s | 140 to 152 per s | 127 to 144 per s |
| later lines (15, 21, 31 of them): frames divided by their wait | 266 to 405 per s | 193 to 312 per s | 90 to 451 per s |
| harness writes in the whole step (`seeded_count` plus `churn_attempted_events`) | 254,976 | 185,154 | 73,241 |
| `sent_frames`, sum over the eight workers | 659,126 | 500,857 | 288,903 |

  The three other scheduler lines of run C are in grid 3: `slow wal batch` 116 ms and 152 ms, and `slow log write
  append_exit` 264 ms.

**What is decided.** Only this, for run C's three calibrations: all eight workers fenced in each, and for every
worker the scheduler's reader reported that, since the renewal it had read before, it had waited 26.8 to 42.6 s
in all for room in that worker's full session backlog, with 3,700 to 7,621 frames handed over ahead of the next
renewal. Each of those sums is longer than the 25 s a worker allows between a grant and its fence. That is enough
to make the full backlog the first thing to remove, and not enough to say it is the only cause.

**What is open.**

- Runs A and B ran `res-100k` and fenced, with no fifth line to print; nothing here says what their readers
  waited. Run C had the line and ran no `res-100k` step, on a busy host (load 19.7, 38.1 and 47.1 at its
  calibrations' starts), at a scheduler head that was not yet on `main`.
- The 57 zero samples of runs B and C are consistent with the worker handling frames promptly and do not prove
  it: each is the inbound sample printed at a fence, in whole milliseconds.
- The order of events across processes. By the watcher's stamps the first line of each worker appeared 8 to 22 s
  after the fences; that compares two clocks and an uncommitted watcher, and the scheduler queues the line for a
  separate writer after the renewal's handler has attempted to queue its reply (it does not look at whether the
  reply was accepted).
- The fifth line sums only the reader's waits for room. It does not time a renewal that is late with the backlog
  not full, the reply's way back, or one request.
- "Frames divided by wait" (127 to 179 a second on the first lines) is a ratio on the reader's side: the frames it
  handed over while the queue was full, over the time it waited to do so. It leaves out the time between waits
  and is not the session thread's throughput.
- Whether the cell holds once the reader no longer waits at 4,096 frames, and what this cell's failing steps
  measure about the dashboard's reads, which no run here separates from the backlog.

The last record of each `calibrate.jsonl` of run C, cut to the fields the second table uses:

```
out-1/calibrate: {"type": "complete", "window_s": 221.92405548109673, "seeded_count": 10000, "seed_failures": 0, "churn_intended_events": 247500, "churn_attempted_events": 244976, "churn_succeeded_events": 242647, "churn_failed_events": 2329}
out-2/calibrate: {"type": "complete", "window_s": 186.41969462181441, "seeded_count": 10000, "seed_failures": 0, "churn_intended_events": 175750, "churn_attempted_events": 175154, "churn_succeeded_events": 172298, "churn_failed_events": 2856}
out-3/calibrate: {"type": "complete", "window_s": 110.56780770304613, "seeded_count": 10000, "seed_failures": 0, "churn_intended_events": 63250, "churn_attempted_events": 63241, "churn_succeeded_events": 61023, "churn_failed_events": 2218}
```

Raw driver status lines, run A (`256ab993`):

```
### grid 1 start 2026-12-02T21:00:49Z load=20.22 18.80 18.18
### calibrate start 21:00:49 load=20.22 18.80 18.18
calibrate: last_held_rate=1298.20/s (intended=1300.00/s)
failing_step: step=26 rate=1350.00/s reason=write_failed (achieved=1277.00/s, succeeded=6385, failed=354)
### calibrate exit=1 end 21:03:16
### calibrate failed (exit=1)
### grid 1 exit=1 end 2026-12-02T21:03:16Z load=19.74 18.20 17.98
### grid 2 start 2026-12-02T21:03:16Z load=19.74 18.20 17.98
### calibrate start 21:03:17 load=20.16 18.31 18.02
calibrate: last_held_rate=1818.60/s (intended=1850.00/s)
failing_step: step=37 rate=1900.00/s reason=achieved_below_90pct (achieved=1692.20/s, succeeded=8461, failed=0)
### calibrate exit=0 end 21:06:35
### calibrate held_rate=1818.60/s
### res-100k.1 start 21:06:37 load=15.09 17.90 18.01
### res-100k.1 exit=1 end 21:10:13
### res-100k.2 start 21:10:14 load=26.49 19.03 18.18
### res-100k.2 exit=0 end 21:12:28
### res-100k.3 start 21:12:29 load=15.31 16.75 17.42
### res-100k.3 exit=1 end 21:17:04
### GRID DONE
### grid 2 exit=0 end 2026-12-02T21:17:04Z load=41.98 23.78 19.57
### grid 3 start 2026-12-02T21:17:04Z load=41.98 23.78 19.57
### calibrate start 21:17:05 load=41.98 23.78 19.57
calibrate: last_held_rate=1935.20/s (intended=2150.00/s)
failing_step: step=43 rate=2200.00/s reason=write_failed_and_achieved_below_90pct (achieved=1261.20/s, succeeded=6306, failed=3227)
### calibrate exit=1 end 21:21:29
### calibrate failed (exit=1)
### grid 3 exit=1 end 2026-12-02T21:21:29Z load=20.02 19.21 18.48
```

Raw fence lines, run A (`<out>/<step>: line`):

```
out-1/calibrate: null-worker 8: t_ms=137503 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1192
out-2/res-100k.1: null-worker 1: t_ms=125001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=4201
out-2/res-100k.1: null-worker 4: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=4225
out-2/res-100k.1: null-worker 2: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=4242
out-2/res-100k.1: null-worker 3: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=4218
out-2/res-100k.1: null-worker 5: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=4195
out-2/res-100k.1: null-worker 6: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=4138
out-2/res-100k.1: null-worker 7: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=4271
out-2/res-100k.1: null-worker 8: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=4224
out-2/res-100k.3: null-worker 1: t_ms=133001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=13 last_renew_ago_ms=1081 dropped_jobs=6550
out-2/res-100k.3: null-worker 2: t_ms=133001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=12 last_renew_ago_ms=245 dropped_jobs=6569
out-2/res-100k.3: null-worker 5: t_ms=133001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=15 last_renew_ago_ms=620 dropped_jobs=6562
out-2/res-100k.3: null-worker 3: t_ms=112501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=9946
out-2/res-100k.3: null-worker 7: t_ms=133000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=14 last_renew_ago_ms=669 dropped_jobs=6498
out-2/res-100k.3: null-worker 4: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=9924
out-2/res-100k.3: null-worker 6: t_ms=133001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=15 last_renew_ago_ms=1315 dropped_jobs=6500
out-2/res-100k.3: null-worker 8: t_ms=133001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=13 last_renew_ago_ms=1438 dropped_jobs=6578
out-3/calibrate: null-worker 7: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1270
out-3/calibrate: null-worker 2: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1258
out-3/calibrate: null-worker 1: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1220
out-3/calibrate: null-worker 4: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1286
out-3/calibrate: null-worker 3: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1271
out-3/calibrate: null-worker 6: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1269
out-3/calibrate: null-worker 5: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1145
out-3/calibrate: null-worker 8: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1299
```

Scheduler standard error, run A:

```
out-2/res-100k.3: rvisor-infra-log: shard 0 slow wal batch: 168 ms (records=1 ops=1 waiting=5)
```

Raw driver status lines, run B (`451417ed` plus the first null worker commit):

```
### grid 1 start 2026-12-02T21:21:39Z load=19.36 19.10 18.46
### calibrate start 21:21:40 load=19.36 19.10 18.46
calibrate: last_held_rate=1663.40/s (intended=1800.00/s)
failing_step: step=36 rate=1850.00/s reason=achieved_below_90pct (achieved=1425.00/s, succeeded=7125, failed=0)
### calibrate exit=0 end 21:24:54
### calibrate held_rate=1663.40/s
### res-100k.1 start 21:24:56 load=11.32 16.07 17.45
### res-100k.1 exit=1 end 21:30:55
### res-100k.2 start 21:30:56 load=10.38 14.62 16.42
### res-100k.2 exit=1 end 21:34:19
### res-100k.3 start 21:34:20 load=16.48 13.65 15.56
### res-100k.3 exit=1 end 21:37:28
### GRID DONE
### grid 1 exit=0 end 2026-12-02T21:37:28Z load=58.34 25.55 19.21
### grid 2 start 2026-12-02T21:37:28Z load=58.34 25.55 19.21
### calibrate start 21:37:29 load=58.34 25.55 19.21
calibrate: last_held_rate=1044.60/s (intended=1050.00/s)
failing_step: step=21 rate=1100.00/s reason=write_failed_and_achieved_below_90pct (achieved=849.60/s, succeeded=4248, failed=1245)
### calibrate exit=1 end 21:39:47
### calibrate failed (exit=1)
### grid 2 exit=1 end 2026-12-02T21:39:47Z load=56.38 32.18 22.26
### grid 3 start 2026-12-02T21:39:47Z load=56.38 32.18 22.26
### calibrate start 21:39:47 load=56.38 32.18 22.26
calibrate: last_held_rate=749.40/s (intended=750.00/s)
failing_step: step=15 rate=800.00/s reason=write_failed (achieved=788.40/s, succeeded=3942, failed=52)
### calibrate exit=1 end 21:41:21
### calibrate failed (exit=1)
### grid 3 exit=1 end 2026-12-02T21:41:21Z load=37.75 33.45 23.68
```

Raw fence lines, run B:

```
out-1/res-100k.1: null-worker 1: t_ms=91500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=12 last_renew_ago_ms=1334 dropped_jobs=12474 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.1: null-worker 2: t_ms=91500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=13 last_renew_ago_ms=1946 dropped_jobs=12462 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.1: null-worker 4: t_ms=93500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=12 last_renew_ago_ms=2 dropped_jobs=12477 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.1: null-worker 3: t_ms=91500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=13 last_renew_ago_ms=202 dropped_jobs=12515 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.1: null-worker 6: t_ms=93500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=12 last_renew_ago_ms=412 dropped_jobs=12521 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.1: null-worker 5: t_ms=91500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=13 last_renew_ago_ms=143 dropped_jobs=12592 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.1: null-worker 7: t_ms=93500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=12 last_renew_ago_ms=1849 dropped_jobs=12451 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.1: null-worker 8: t_ms=91500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=13 last_renew_ago_ms=1502 dropped_jobs=12513 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.2: null-worker 6: t_ms=125002 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3922 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.2: null-worker 7: t_ms=125002 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3908 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.2: null-worker 1: t_ms=125002 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3903 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.2: null-worker 8: t_ms=125002 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3936 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.2: null-worker 3: t_ms=137503 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=12 last_renew_ago_ms=499 dropped_jobs=3010 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.2: null-worker 2: t_ms=137503 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=13 last_renew_ago_ms=499 dropped_jobs=3013 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.2: null-worker 5: t_ms=137503 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=12 last_renew_ago_ms=499 dropped_jobs=2991 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.2: null-worker 4: t_ms=125002 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3897 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.3: null-worker 1: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=2901 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.3: null-worker 5: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=2886 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.3: null-worker 2: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=2893 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.3: null-worker 3: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=2875 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.3: null-worker 4: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=2849 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.3: null-worker 6: t_ms=125001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=2840 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.3: null-worker 7: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3000 inbound_wait_ms=0 inbound_backlog=0
out-1/res-100k.3: null-worker 8: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=2994 inbound_wait_ms=0 inbound_backlog=0
out-2/calibrate: null-worker 1: t_ms=129000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=12 last_renew_ago_ms=915 dropped_jobs=396 inbound_wait_ms=0 inbound_backlog=0
out-2/calibrate: null-worker 2: t_ms=131001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=11 last_renew_ago_ms=894 dropped_jobs=312 inbound_wait_ms=0 inbound_backlog=0
out-2/calibrate: null-worker 3: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1248 inbound_wait_ms=0 inbound_backlog=0
out-2/calibrate: null-worker 4: t_ms=129001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=13 last_renew_ago_ms=540 dropped_jobs=404 inbound_wait_ms=0 inbound_backlog=0
out-2/calibrate: null-worker 7: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1220 inbound_wait_ms=0 inbound_backlog=0
out-2/calibrate: null-worker 6: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1228 inbound_wait_ms=0 inbound_backlog=0
out-2/calibrate: null-worker 5: t_ms=129000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=14 last_renew_ago_ms=326 dropped_jobs=382 inbound_wait_ms=0 inbound_backlog=0
out-2/calibrate: null-worker 8: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1246 inbound_wait_ms=0 inbound_backlog=0
out-3/calibrate: null-worker 4: t_ms=87500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1183 inbound_wait_ms=0 inbound_backlog=0
```

Scheduler standard error, run B:

```
out-1/calibrate: rvisor-infra-log: shard 0 slow wal batch: 165 ms (records=27 ops=12 waiting=27)
out-1/res-100k.1: rvisor-infra-log: shard 0 slow wal batch: 269 ms (records=3 ops=3 waiting=34)
out-1/res-100k.1: rvisor-infra-scheduler: slow log write append_exit: 288 ms
out-1/res-100k.3: rvisor-infra-log: shard 0 slow wal batch: 263 ms (records=1 ops=2 waiting=6)
out-1/res-100k.3: rvisor-infra-scheduler: slow log write append_exit: 317 ms
out-2/calibrate: rvisor-infra-log: shard 0 slow wal batch: 157 ms (records=1 ops=1 waiting=7)
out-3/calibrate: rvisor-infra-log: shard 0 slow wal batch: 100 ms (records=8 ops=8 waiting=10)
out-3/calibrate: rvisor-infra-log: shard 0 slow wal batch: 110 ms (records=10 ops=7 waiting=23 suppressed=1)
out-3/calibrate: rvisor-infra-log: shard 0 slow wal batch: 189 ms (records=8 ops=10 waiting=54)
```

Raw driver status lines, run C (#2394 at `11f358ec` plus both null worker commits):

```
### grid 1 start 2026-12-02T21:53:55Z load=19.71 19.23 19.51
### calibrate start 21:53:55 load=19.71 19.23 19.51
calibrate: last_held_rate=2022.00/s (intended=2150.00/s)
failing_step: step=43 rate=2200.00/s reason=write_failed_and_achieved_below_90pct (achieved=1528.40/s, succeeded=7642, failed=2329)
### calibrate exit=1 end 21:58:15
### calibrate failed (exit=1)
### grid 1 exit=1 end 2026-12-02T21:58:15Z load=38.06 24.09 20.97
### grid 2 start 2026-12-02T21:58:15Z load=38.06 24.09 20.97
### calibrate start 21:58:16 load=38.06 24.09 20.97
calibrate: last_held_rate=1797.00/s (intended=1800.00/s)
failing_step: step=36 rate=1850.00/s reason=write_failed_and_achieved_below_90pct (achieved=1159.40/s, succeeded=5797, failed=2856)
### calibrate exit=1 end 22:02:01
### calibrate failed (exit=1)
### grid 2 exit=1 end 2026-12-02T22:02:01Z load=46.73 34.57 25.79
### grid 3 start 2026-12-02T22:02:01Z load=46.73 34.57 25.79
### calibrate start 22:02:02 load=47.07 34.84 25.92
calibrate: last_held_rate=1048.60/s (intended=1050.00/s)
failing_step: step=21 rate=1100.00/s reason=write_failed_and_achieved_below_90pct (achieved=655.20/s, succeeded=3276, failed=2218)
### calibrate exit=1 end 22:04:32
### calibrate failed (exit=1)
### grid 3 exit=1 end 2026-12-02T22:04:32Z load=48.72 41.74 29.87
```

Raw fence lines, run C:

```
out-1/calibrate: null-worker 1: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1265 inbound_wait_ms=0 inbound_backlog=0 sent_frames=81350
out-1/calibrate: null-worker 2: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1259 inbound_wait_ms=0 inbound_backlog=0 sent_frames=81941
out-1/calibrate: null-worker 3: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1256 inbound_wait_ms=0 inbound_backlog=0 sent_frames=81854
out-1/calibrate: null-worker 4: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1288 inbound_wait_ms=0 inbound_backlog=0 sent_frames=81667
out-1/calibrate: null-worker 5: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1213 inbound_wait_ms=0 inbound_backlog=0 sent_frames=84081
out-1/calibrate: null-worker 6: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1235 inbound_wait_ms=0 inbound_backlog=0 sent_frames=82794
out-1/calibrate: null-worker 7: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1276 inbound_wait_ms=0 inbound_backlog=0 sent_frames=82500
out-1/calibrate: null-worker 8: t_ms=225001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1217 inbound_wait_ms=0 inbound_backlog=0 sent_frames=82939
out-2/calibrate: null-worker 2: t_ms=187501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1273 inbound_wait_ms=0 inbound_backlog=0 sent_frames=61469
out-2/calibrate: null-worker 3: t_ms=187501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1228 inbound_wait_ms=0 inbound_backlog=0 sent_frames=64281
out-2/calibrate: null-worker 1: t_ms=187501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1241 inbound_wait_ms=0 inbound_backlog=0 sent_frames=63193
out-2/calibrate: null-worker 6: t_ms=187501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1239 inbound_wait_ms=0 inbound_backlog=0 sent_frames=62496
out-2/calibrate: null-worker 7: t_ms=187501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1269 inbound_wait_ms=0 inbound_backlog=0 sent_frames=63394
out-2/calibrate: null-worker 5: t_ms=187501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1296 inbound_wait_ms=0 inbound_backlog=0 sent_frames=61267
out-2/calibrate: null-worker 4: t_ms=187501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1234 inbound_wait_ms=0 inbound_backlog=0 sent_frames=62247
out-2/calibrate: null-worker 8: t_ms=187501 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1230 inbound_wait_ms=0 inbound_backlog=0 sent_frames=62510
out-3/calibrate: null-worker 2: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1210 inbound_wait_ms=0 inbound_backlog=0 sent_frames=36490
out-3/calibrate: null-worker 1: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1235 inbound_wait_ms=0 inbound_backlog=0 sent_frames=37421
out-3/calibrate: null-worker 3: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1235 inbound_wait_ms=0 inbound_backlog=0 sent_frames=36781
out-3/calibrate: null-worker 4: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1241 inbound_wait_ms=0 inbound_backlog=0 sent_frames=36785
out-3/calibrate: null-worker 5: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1302 inbound_wait_ms=0 inbound_backlog=0 sent_frames=34259
out-3/calibrate: null-worker 8: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1295 inbound_wait_ms=0 inbound_backlog=0 sent_frames=34554
out-3/calibrate: null-worker 6: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1250 inbound_wait_ms=0 inbound_backlog=0 sent_frames=36352
out-3/calibrate: null-worker 7: t_ms=112500 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1236 inbound_wait_ms=0 inbound_backlog=0 sent_frames=36261
```

Scheduler standard error, run C:

```
out-1/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 6596 frames ahead of it waited 37.81588768s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 6630 frames ahead of it waited 37.826698955s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 6772 frames ahead of it waited 38.855903601s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 6872 frames ahead of it waited 39.155499525s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 7079 frames ahead of it waited 40.047152751s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 7253 frames ahead of it waited 40.628868429s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 7480 frames ahead of it waited 41.849502097s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 7621 frames ahead of it waited 42.632810976s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1884 frames ahead of it waited 6.99944975s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 2017 frames ahead of it waited 7.570741884s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 2147 frames ahead of it waited 7.565910717s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 2124 frames ahead of it waited 7.607134611s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 2020 frames ahead of it waited 6.940482308s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 2035 frames ahead of it waited 6.797184735s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 2289 frames ahead of it waited 7.256722092s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 2115 frames ahead of it waited 6.955283353s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 2225 frames ahead of it waited 6.217497705s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 2247 frames ahead of it waited 5.857580865s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 2328 frames ahead of it waited 5.751030035s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 2223 frames ahead of it waited 6.04249024s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 2361 frames ahead of it waited 6.124543527s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 2291 frames ahead of it waited 5.893752027s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 2276 frames ahead of it waited 5.953983597s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 4235 frames ahead of it waited 29.931474702s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 4251 frames ahead of it waited 30.426600437s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 4582 frames ahead of it waited 32.128753054s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 5127 frames ahead of it waited 34.173447686s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 5065 frames ahead of it waited 34.219202287s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 5534 frames ahead of it waited 37.048145528s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 5476 frames ahead of it waited 37.282186252s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 1266 frames ahead of it waited 6.554995489s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1419 frames ahead of it waited 7.031603547s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 6107 frames ahead of it waited 40.241886044s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 1532 frames ahead of it waited 7.296642677s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1531 frames ahead of it waited 6.957400981s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 1652 frames ahead of it waited 6.814464875s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 1717 frames ahead of it waited 5.989577624s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1577 frames ahead of it waited 5.858093647s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 1606 frames ahead of it waited 5.81968381s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1729 frames ahead of it waited 5.539636229s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 1756 frames ahead of it waited 5.943172116s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 1836 frames ahead of it waited 6.827837352s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1660 frames ahead of it waited 6.575025842s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 1832 frames ahead of it waited 7.437578736s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 1697 frames ahead of it waited 7.805553566s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1674 frames ahead of it waited 7.615114081s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1712 frames ahead of it waited 7.2725605s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 2046 frames ahead of it waited 9.271601055s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 1711 frames ahead of it waited 7.941329099s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 1840 frames ahead of it waited 7.107345324s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1910 frames ahead of it waited 6.431706052s in all for room in its full session backlog of 4096 frames
out-2/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 2182 frames ahead of it waited 8.525161027s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-log: shard 0 slow wal batch: 116 ms (records=36 ops=32 waiting=40)
out-3/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 3700 frames ahead of it waited 26.842973957s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 4040 frames ahead of it waited 28.769817202s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-log: shard 0 slow wal batch: 152 ms (records=1 ops=3 waiting=5)
out-3/calibrate: rvisor-infra-scheduler: slow log write append_exit: 264 ms
out-3/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 4765 frames ahead of it waited 32.992339443s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1040 frames ahead of it waited 6.509052971s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 5215 frames ahead of it waited 38.153694154s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 1083 frames ahead of it waited 9.731737642s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 5451 frames ahead of it waited 41.781445477s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 5199 frames ahead of it waited 40.952856426s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 5461 frames ahead of it waited 41.988132799s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 5426 frames ahead of it waited 42.072207709s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 989 frames ahead of it waited 11.047423261s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 868 frames ahead of it waited 8.072938664s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1006 frames ahead of it waited 9.833919982s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 826 frames ahead of it waited 6.299851663s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 816 frames ahead of it waited 6.875517037s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1137 frames ahead of it waited 7.869287578s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 1147 frames ahead of it waited 8.345487311s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1299 frames ahead of it waited 7.525633942s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 796 frames ahead of it waited 4.288124096s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1056 frames ahead of it waited 4.223940091s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 986 frames ahead of it waited 3.327332322s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 961 frames ahead of it waited 3.524205774s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 1424 frames ahead of it waited 6.294482257s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 702 frames ahead of it waited 2.229865275s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1338 frames ahead of it waited 2.969513891s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 1176 frames ahead of it waited 3.431526652s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1491 frames ahead of it waited 4.549082918s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 939 frames ahead of it waited 2.643588194s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 858 frames ahead of it waited 2.678192167s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 843 frames ahead of it waited 2.463480261s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1199 frames ahead of it waited 3.961845271s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 1245 frames ahead of it waited 4.03535149s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1394 frames ahead of it waited 3.111550515s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1284 frames ahead of it waited 3.418359276s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 1444 frames ahead of it waited 3.44713982s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 1280 frames ahead of it waited 3.141479018s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 3: a lease renewal was read after 1341 frames ahead of it waited 3.658235257s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1404 frames ahead of it waited 3.474187943s in all for room in its full session backlog of 4096 frames
out-3/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 1608 frames ahead of it waited 4.405524215s in all for room in its full session backlog of 4096 frames
```

## Build-context upload: one tar stream against per-file digests, client and receiver on two machines (`context_upload/run.py`)

What it costs to get a build context from a client to the content store, for the two transports #1581 asks about:
one streamed tar (`PUT /v1/contexts/tar`, plain or zstd level 1 or 3) and per-file digests (`POST
/v1/contexts/missing`, `PUT /v1/contexts/files`, `POST /v1/contexts/commit`, without and with a stat cache on the
client). The receiver is storage's interim `serve-contexts` (`crates/rvisor-image/examples/serve-contexts/`) over
plain HTTP/1.1 with a local-directory store. This is a transport-only record: no image build follows the upload.

- **Command:** on the client machine, once per tree,
  `python3 crates/rvisor-bench/context_upload/run.py --tree small --repeats 3 --remote-shell 'ssh -o BatchMode=yes
  <receiver>' --remote-bin <path>/serve-contexts --remote-listen <the receiver's private address> --remote-dir <an
  absolute directory on the receiver> --run-dir <directory> --out <directory>/results.json`, and the same with
  `--tree mixed`, one after the other. Scale 1.0, seed 1. One invocation runs every variant on a fresh and on a
  warmed connection through every scenario, three times, each `(variant, connection, repeat)` against its own new
  receiver process and empty store, in an order that rotates between repeats; every upload is a new Python process.
  The receiver was built with `cargo build --release -p rvisor-image --example serve-contexts`.
- **Commit:** `3f9251f7` (`main`) for the harness and for the receiver.
- **Toolchain & profile:** Python 3.14.10 (standard library only, its own `compression.zstd`); `rustc 1.100.0
  (0ef1bc386 2026-11-09)`, release profile, for the receiver.
- **Machines:** two shared x86-64 cloud virtual machines on one private network, both Ubuntu 24.04.5, Linux 7.0.0,
  ext4 on NVMe. Client: 192 vCPUs (Intel Xeon 6975P-C, 2 threads per core), 371 GiB. Receiver: 96 vCPUs (the same
  CPU model, 1 thread per core), 743 GiB; the store is a directory on its disk. Between them: 0.21 to 0.45 ms
  round trip (five pings), and one TCP connection carries 4.96 Gbit/s (592 MiB/s; 2 GiB sent three times with a
  few lines of Python that are not committed, so that figure is context and not a result). Other leads' work ran
  on both: the client's 1-minute load average was 32 when the `small` run started, 30 when `mixed` started and 5
  when it ended; the receiver's was between 5 and 14. Not bare metal and not idle; the range over the runs is part
  of every figure.

The trees (`README.md` has the generator): `small` is 20,000 compressible text files of 1 to 8 KiB (78 MiB);
`mixed` is 40 incompressible files of 4 to 64 MiB and 2,000 text files (1.08 GiB). Scenarios run in this order on
one store: `cold` (empty store), `unchanged`, `small_edit` (one small file changed), `mtimes` (every modification
time changed, no content: what a fresh checkout looks like), and on `mixed` also `middle_edit` (bytes changed in
the middle of one large file) and `front_grow` (bytes added at the front of one). The harness reads the whole
tree once after generating it, after every mutation and after every restore, so no figure includes a cold page
cache.

### Wall, CPU and bytes per upload

Median (minimum..maximum) over six uploads: three repeats on a fresh connection and three on a warmed one, which
the raw output keeps apart. Wire bytes and store bytes were identical in all six in every cell. "Receiver CPU" is
the receiver process's own CPU time across the upload. "New in store" is what the receiver wrote to the store.

`small` tree, 120 uploads:

| scenario | variant | wall ms | client CPU ms | receiver CPU ms | sent | new in store | requests | files sent / skipped |
|---|---|---|---|---|---|---|---|---|
| cold | tar/none | 954 (928..988) | 773 (758..789) | 282 (276..295) | 92.9 MiB | 80.3 MiB | 1 | 20000 / 0 |
| unchanged | tar/none | 912 (904..937) | 772 (764..796) | 250 (236..257) | 92.9 MiB | 0 B | 1 | 20000 / 0 |
| small_edit | tar/none | 908 (902..949) | 764 (760..779) | 244 (229..257) | 92.9 MiB | 10.2 MiB | 1 | 20000 / 0 |
| mtimes | tar/none | 912 (903..928) | 770 (757..782) | 246 (237..257) | 92.9 MiB | 2.2 MiB | 1 | 20000 / 0 |
| cold | tar/zstd-1 | 1034 (1014..1041) | 854 (841..866) | 284 (281..292) | 7.4 MiB | 80.3 MiB | 1 | 20000 / 0 |
| unchanged | tar/zstd-1 | 1003 (984..1024) | 859 (846..866) | 253 (252..258) | 7.4 MiB | 0 B | 1 | 20000 / 0 |
| small_edit | tar/zstd-1 | 1005 (979..1015) | 860 (840..872) | 250 (246..253) | 7.4 MiB | 10.2 MiB | 1 | 20000 / 0 |
| mtimes | tar/zstd-1 | 1004 (988..1015) | 855 (846..874) | 251 (247..266) | 7.4 MiB | 2.2 MiB | 1 | 20000 / 0 |
| cold | tar/zstd-3 | 1061 (1037..1136) | 887 (866..960) | 284 (279..290) | 7.1 MiB | 80.3 MiB | 1 | 20000 / 0 |
| unchanged | tar/zstd-3 | 1022 (1004..1047) | 885 (867..905) | 253 (248..259) | 7.1 MiB | 0 B | 1 | 20000 / 0 |
| small_edit | tar/zstd-3 | 1033 (1009..1038) | 885 (868..895) | 252 (246..257) | 7.1 MiB | 10.2 MiB | 1 | 20000 / 0 |
| mtimes | tar/zstd-3 | 1029 (1020..1046) | 888 (875..906) | 250 (245..252) | 7.1 MiB | 2.2 MiB | 1 | 20000 / 0 |
| cold | digests/nocache | 1581 (1512..1836) | 947 (934..987) | 866 (850..880) | 82.5 MiB | 158.3 MiB | 3 | 20000 / 0 |
| unchanged | digests/nocache | 897 (863..904) | 634 (623..647) | 257 (231..267) | 4.4 MiB | 0 B | 2 | 0 / 20000 |
| small_edit | digests/nocache | 888 (869..933) | 629 (625..644) | 254 (236..270) | 4.4 MiB | 10.2 MiB | 3 | 1 / 19999 |
| mtimes | digests/nocache | 882 (866..904) | 625 (619..645) | 251 (243..264) | 4.4 MiB | 2.2 MiB | 2 | 0 / 20000 |
| cold | digests/cache | 1656 (1533..1771) | 969 (944..1038) | 871 (852..958) | 82.5 MiB | 158.3 MiB | 3 | 20000 / 0 |
| unchanged | digests/cache | 451 (443..461) | 199 (191..211) | 244 (234..262) | 4.4 MiB | 0 B | 2 | 0 / 20000 |
| small_edit | digests/cache | 456 (443..580) | 196 (191..211) | 249 (241..259) | 4.4 MiB | 10.2 MiB | 3 | 1 / 19999 |
| mtimes | digests/cache | 947 (927..1151) | 685 (682..895) | 249 (242..259) | 4.4 MiB | 2.2 MiB | 2 | 0 / 20000 |

`mixed` tree, 180 uploads:

| scenario | variant | wall ms | client CPU ms | receiver CPU ms | sent | new in store | requests | files sent / skipped |
|---|---|---|---|---|---|---|---|---|
| cold | tar/none | 1963 (1939..2201) | 582 (531..613) | 1163 (1099..1240) | 1.1 GiB | 1.1 GiB | 1 | 2040 / 0 |
| unchanged | tar/none | 1934 (1932..2217) | 576 (506..637) | 664 (615..753) | 1.1 GiB | 0 B | 1 | 2040 / 0 |
| small_edit | tar/none | 1939 (1937..1942) | 525 (503..550) | 675 (622..767) | 1.1 GiB | 8.1 MiB | 1 | 2040 / 0 |
| mtimes | tar/none | 1940 (1933..1953) | 581 (499..617) | 709 (635..768) | 1.1 GiB | 238.5 KiB | 1 | 2040 / 0 |
| middle_edit | tar/none | 1937 (1935..1950) | 545 (501..645) | 712 (635..797) | 1.1 GiB | 8.2 MiB | 1 | 2040 / 0 |
| front_grow | tar/none | 1936 (1933..1943) | 568 (544..611) | 697 (638..719) | 1.1 GiB | 13.6 MiB | 1 | 2040 / 0 |
| cold | tar/zstd-1 | 1954 (1943..1961) | 931 (865..1006) | 1214 (1112..1299) | 1.1 GiB | 1.1 GiB | 1 | 2040 / 0 |
| unchanged | tar/zstd-1 | 1947 (1940..2127) | 922 (909..1028) | 731 (659..809) | 1.1 GiB | 0 B | 1 | 2040 / 0 |
| small_edit | tar/zstd-1 | 1946 (1943..1949) | 927 (891..1021) | 734 (694..829) | 1.1 GiB | 8.1 MiB | 1 | 2040 / 0 |
| mtimes | tar/zstd-1 | 1945 (1941..1948) | 954 (881..987) | 765 (668..851) | 1.1 GiB | 238.5 KiB | 1 | 2040 / 0 |
| middle_edit | tar/zstd-1 | 1945 (1943..1951) | 908 (880..993) | 749 (662..880) | 1.1 GiB | 8.2 MiB | 1 | 2040 / 0 |
| front_grow | tar/zstd-1 | 1943 (1941..1964) | 918 (889..941) | 762 (672..917) | 1.1 GiB | 13.6 MiB | 1 | 2040 / 0 |
| cold | tar/zstd-3 | 1956 (1946..1961) | 1058 (1003..1284) | 1102 (1028..1270) | 1.1 GiB | 1.1 GiB | 1 | 2040 / 0 |
| unchanged | tar/zstd-3 | 1946 (1944..1949) | 1120 (1057..1454) | 743 (682..818) | 1.1 GiB | 0 B | 1 | 2040 / 0 |
| small_edit | tar/zstd-3 | 1952 (1948..1965) | 1144 (1064..1214) | 788 (700..834) | 1.1 GiB | 8.1 MiB | 1 | 2040 / 0 |
| mtimes | tar/zstd-3 | 1949 (1947..1971) | 1094 (1073..1205) | 737 (684..853) | 1.1 GiB | 238.5 KiB | 1 | 2040 / 0 |
| middle_edit | tar/zstd-3 | 1948 (1945..1952) | 1074 (1052..1373) | 735 (695..793) | 1.1 GiB | 8.2 MiB | 1 | 2040 / 0 |
| front_grow | tar/zstd-3 | 1949 (1944..2117) | 1103 (1046..1296) | 751 (697..803) | 1.1 GiB | 13.6 MiB | 1 | 2040 / 0 |
| cold | digests/nocache | 4220 (3969..4368) | 1436 (1391..1482) | 2479 (2346..2808) | 1.1 GiB | 2.1 GiB | 3 | 2040 / 0 |
| unchanged | digests/nocache | 1436 (1403..1694) | 923 (906..930) | 507 (482..533) | 463.1 KiB | 0 B | 2 | 0 / 2040 |
| small_edit | digests/nocache | 1439 (1399..1502) | 915 (897..933) | 509 (489..537) | 470.1 KiB | 8.1 MiB | 3 | 1 / 2039 |
| mtimes | digests/nocache | 1415 (1400..1489) | 923 (897..930) | 501 (479..552) | 463.1 KiB | 238.5 KiB | 2 | 0 / 2040 |
| middle_edit | digests/nocache | 1461 (1445..1777) | 925 (903..934) | 513 (499..542) | 13.6 MiB | 21.4 MiB | 3 | 1 / 2039 |
| front_grow | digests/nocache | 1476 (1448..1708) | 921 (901..939) | 514 (504..567) | 13.9 MiB | 27.0 MiB | 3 | 1 / 2039 |
| cold | digests/cache | 4088 (3984..5285) | 1445 (1424..1481) | 2401 (2340..3599) | 1.1 GiB | 2.1 GiB | 3 | 2040 / 0 |
| unchanged | digests/cache | 542 (500..635) | 19 (18..19) | 521 (479..605) | 463.1 KiB | 0 B | 2 | 0 / 2040 |
| small_edit | digests/cache | 537 (507..614) | 19 (19..19) | 517 (484..591) | 470.1 KiB | 8.1 MiB | 3 | 1 / 2039 |
| mtimes | digests/cache | 1471 (1416..1599) | 923 (905..938) | 549 (477..652) | 463.1 KiB | 238.5 KiB | 2 | 0 / 2040 |
| middle_edit | digests/cache | 548 (540..697) | 35 (34..35) | 506 (494..646) | 13.6 MiB | 21.4 MiB | 3 | 1 / 2039 |
| front_grow | digests/cache | 559 (543..721) | 36 (35..38) | 498 (495..659) | 13.9 MiB | 27.0 MiB | 3 | 1 / 2039 |

In all 300 uploads the listing fetched back from the receiver matched the tree's manifest, the context id was the
same across variants for the same scenario, and no connection was re-opened.

Update (2026-12-02). All 300 uploads above used the previous path-order layout for digest commits. With the hybrid digest layout from #1804, each transport reproduces its own context ID. Both must reproduce the source manifest. [Context ID decision](https://github.com/motivic-ai/rvisor/issues/2445)

### What Is Decided vs Open

Each comparison below is between variants inside one invocation, and "separate" means the six-run ranges of the
two variants do not overlap.

- **Supported: a repeat upload should use digests with the stat cache.** For an unchanged tree and for one small
  file changed, it took 451 and 456 ms against 912 and 908 ms for plain tar on `small` (0.50 of tar, separate),
  and 542 and 537 ms against 1,934 and 1,939 ms on `mixed` (0.28, separate). After an edit to one large file it
  took 548 and 559 ms against 1,937 and 1,936 ms. It sent 4.4 MiB where tar sent 92.9 MiB, and 463 KiB to
  13.9 MiB where tar sent 1.1 GiB.
- **Supported on this link: on `small` the gain is the stat cache, not the bytes.** Digests without the cache took as long as
  plain tar on `small` for every repeat scenario (0.97 to 0.98, ranges overlap) while sending 21 times fewer
  bytes: on this link reading and hashing 20,000 files costs what sending them costs. On `mixed` it took 0.73 to
  0.76 of tar (separate).
- **Supported on this link and a local store: the first upload is cheaper as one tar stream, with the receiver
  as it is.** Cold, digests took 1.66 to 1.74 times plain tar on `small` and 2.1 to 2.2 times on `mixed`
  (separate), with about three and two times the receiver CPU and twice the bytes written to the store (158.3
  against 80.3 MiB, 2.1 against 1.1 GiB).
  The doubled store and the re-read in `commit` are storage's to change (#1804), and this row is the baseline for
  that change.
- **Supported: a repeat upload's floor is the receiver's `commit`, not the client.** With the cache and nothing
  to send, the client used 19 ms of CPU on `mixed` and waited 524 ms (median, both requests together) for the
  receiver, which used 521 ms of CPU; on `small` 245 ms of 451 ms was that wait. Also #1804.
- **Supported: after a fresh checkout the stat cache gives nothing, and digests still send almost nothing.** With
  every modification time changed the cached variant took 947 ms against 882 ms without the cache on `small`
  (separate, the cache is slower) and 1,471 against 1,415 ms on `mixed` (overlap); both still sent 4.4 MiB and
  463 KiB.
- **On this link only: compression costs time and buys nothing.** zstd level 1 added 8 to 11% to tar's wall on
  `small` in every scenario (separate) while cutting the bytes from 92.9 to 7.4 MiB; level 3 added 11 to 14%
  over plain tar (separate) for 7.1 MiB, and its range overlaps level 1's in three of the four scenarios. On
  `mixed` every tar upload took 1.93 to 1.96 s at the median whatever the compression: 1.1 GiB at the
  rate one connection carries between these machines. Nothing here says what compression is worth on a slower
  link, which is where a developer's first upload happens.
- **Not visible here: a warmed connection.** The three fresh and the three warmed uploads overlap in 48 of the 50
  pairs (the two that do not: `small` `mtimes` plain tar, 912..928 against 903..912 ms, apart by under a
  millisecond; `mixed` `middle_edit` cached digests, 552..697 against 540..544 ms). With a third of a millisecond
  between the machines and no TLS there is little to save.
- **Open: the default for a first upload over a slow link.** Cold, the digest client sends the 78 MiB of text
  uncompressed (82.5 MiB) where compressed tar sends 7.4 MiB. A rate-limited link in this harness would say
  whether the digest client should compress file bodies or the first upload should be a tar. Devex's proposed
  default for the SDK goes on #1366 with this record.
- **Open: whether a tar upload leaves the per-file blobs a later digest upload would find.** Every variant here
  has its own store, so the harness cannot tell; a first upload by tar followed by repeats by digests depends on
  it.

### Not Measured Here

- An object store behind the receiver: there is no lasting bucket to measure against (asked on #1669). The store
  was a local directory, as storage asked for the first record.
- TLS, a slow or lossy link, a client on a laptop, arm64, Python before 3.14 (which has no zstd).
- A build after the upload, a rebuild on another worker, and the check of the resulting image: the submit route
  is not on `main`. #1581 asks for these and they are still owed.
- A cold page cache on the client, more than three repeats, idle machines.

<details>
<summary>Raw `run.py` output, `--tree small` (harness and receiver 3f9251f7, click to expand)</summary>

```text
tree=small scale=1.0 seed=1 repeats=3 python=3.14.10 receiver=remote(non-loopback)
scenario    variant          conn               wall(ms)           cli_cpu(ms)           srv_cpu(ms)                     wire_tx                      store_put  req  sent/skip  rss(MiB)    walk/read/hash/cmp/send/wait(ms)
----------  ---------------  -----  --------------------  --------------------  --------------------  --------------------------  -----------------------------  ---  ---------  --------  ----------------------------------
cold        tar/none         fresh  970.4 (934.0..988.1)  783.4 (762.4..789.0)  279.6 (276.3..291.7)  92.9MiB (92.9MiB..92.9MiB)     80.3MiB (80.3MiB..80.3MiB)    1    20000/0      98.2   100.2/240.7/0.00/0.00/448.5/180.8
cold        tar/none         warm   941.4 (927.7..966.9)  761.5 (758.4..782.6)  284.2 (276.4..295.4)  92.9MiB (92.9MiB..92.9MiB)     80.3MiB (80.3MiB..80.3MiB)    1    20000/0      98.2   101.3/232.8/0.00/0.00/432.3/179.6
cold        tar/zstd-1       fresh     1033 (1022..1041)  854.5 (854.4..857.2)  282.1 (280.9..292.5)     7.4MiB (7.4MiB..7.4MiB)     80.3MiB (80.3MiB..80.3MiB)    1    20000/0      98.2    98.7/237.2/0.00/99.5/418.6/176.7
cold        tar/zstd-1       warm      1035 (1014..1039)  845.7 (840.6..866.4)  285.3 (282.3..289.4)     7.4MiB (7.4MiB..7.4MiB)     80.3MiB (80.3MiB..80.3MiB)    1    20000/0      90.9   100.5/236.0/0.00/98.5/413.1/172.5
cold        tar/zstd-3       fresh     1069 (1037..1136)  894.6 (865.5..959.8)  285.0 (282.3..288.9)     7.1MiB (7.1MiB..7.1MiB)     80.3MiB (80.3MiB..80.3MiB)    1    20000/0      93.2   99.6/246.4/0.00/114.9/433.0/173.3
cold        tar/zstd-3       warm      1053 (1044..1081)  878.8 (878.1..909.2)  283.0 (279.4..289.9)     7.1MiB (7.1MiB..7.1MiB)     80.3MiB (80.3MiB..80.3MiB)    1    20000/0      94.0  101.0/242.6/0.00/114.7/425.1/171.7
cold        digests/nocache  fresh     1605 (1548..1836)  956.7 (934.2..986.6)  870.4 (858.1..875.0)  82.5MiB (82.5MiB..82.5MiB)  158.3MiB (158.3MiB..158.3MiB)    3    20000/0      94.8   300.5/392.3/93.7/0.00/454.6/332.9
cold        digests/nocache  warm      1558 (1512..1764)  937.4 (935.0..959.2)  862.5 (850.4..879.8)  82.5MiB (82.5MiB..82.5MiB)  158.3MiB (158.3MiB..158.3MiB)    3    20000/0      95.3   305.1/380.3/93.6/0.00/478.8/298.7
cold        digests/cache    fresh     1611 (1533..1717)   964.1 (944.4..1038)  862.2 (852.4..891.8)  82.5MiB (82.5MiB..82.5MiB)  158.3MiB (158.3MiB..158.3MiB)    3    20000/0      95.8   332.2/376.2/93.9/0.00/496.8/303.6
cold        digests/cache    warm      1701 (1572..1771)  973.6 (963.7..996.6)  877.5 (865.0..957.9)  82.5MiB (82.5MiB..82.5MiB)  158.3MiB (158.3MiB..158.3MiB)    3    20000/0      98.2   328.0/380.0/92.8/0.00/575.9/327.7
unchanged   tar/none         fresh  912.9 (910.8..916.0)  772.8 (771.1..775.1)  249.2 (235.6..257.3)  92.9MiB (92.9MiB..92.9MiB)                    0B (0B..0B)    1    20000/0      98.2   100.8/236.4/0.00/0.00/433.9/140.1
unchanged   tar/none         warm   910.2 (904.1..937.1)  766.0 (764.0..795.6)  249.8 (249.5..251.6)  92.9MiB (92.9MiB..92.9MiB)                    0B (0B..0B)    1    20000/0      98.2   101.5/234.9/0.00/0.00/428.5/141.7
unchanged   tar/zstd-1       fresh    1000 (983.7..1005)  857.3 (846.2..865.9)  252.1 (251.8..258.2)     7.4MiB (7.4MiB..7.4MiB)                    0B (0B..0B)    1    20000/0      98.2   100.2/240.1/0.00/98.7/418.7/138.8
unchanged   tar/zstd-1       warm      1005 (1000..1024)  860.0 (857.9..866.2)  253.4 (253.2..256.9)     7.4MiB (7.4MiB..7.4MiB)                    0B (0B..0B)    1    20000/0      91.7    99.3/236.9/0.00/99.0/422.7/140.2
unchanged   tar/zstd-3       fresh     1019 (1004..1026)  881.4 (867.0..888.6)  250.1 (248.0..251.3)     7.1MiB (7.1MiB..7.1MiB)                    0B (0B..0B)    1    20000/0      94.0   99.6/242.9/0.00/115.8/423.5/136.9
unchanged   tar/zstd-3       warm      1033 (1016..1047)  895.7 (878.3..904.7)  254.6 (254.1..259.0)     7.1MiB (7.1MiB..7.1MiB)                    0B (0B..0B)    1    20000/0      94.8  101.0/246.4/0.00/115.3/432.6/137.5
unchanged   digests/nocache  fresh  901.2 (863.4..904.3)  635.5 (627.4..638.9)  262.2 (231.3..262.8)     4.4MiB (4.4MiB..4.4MiB)                    0B (0B..0B)    2    0/20000      95.3    289.6/220.3/94.4/0.00/34.0/262.1
unchanged   digests/nocache  warm   892.5 (879.2..903.4)  631.5 (622.5..647.5)  252.7 (240.5..266.6)     4.4MiB (4.4MiB..4.4MiB)                    0B (0B..0B)    2    0/20000      95.3    288.2/220.2/93.8/0.00/35.9/253.1
unchanged   digests/cache    fresh  443.6 (442.8..459.2)  193.6 (191.2..205.6)  248.0 (234.1..262.0)     4.4MiB (4.4MiB..4.4MiB)                    0B (0B..0B)    2    0/20000      97.2     166.4/0.00/0.00/0.00/31.5/246.9
unchanged   digests/cache    warm   457.6 (445.1..460.9)  200.9 (196.3..210.6)  243.6 (240.8..245.0)     4.4MiB (4.4MiB..4.4MiB)                    0B (0B..0B)    2    0/20000      98.2     171.4/0.00/0.00/0.00/38.3/245.2
small_edit  tar/none         fresh  905.5 (901.6..922.6)  764.4 (760.3..779.4)  241.0 (229.1..245.1)  92.9MiB (92.9MiB..92.9MiB)     10.2MiB (10.2MiB..10.2MiB)    1    20000/0      98.2    99.0/233.2/0.00/0.00/433.0/141.2
small_edit  tar/none         warm   910.7 (902.3..948.8)  763.9 (763.0..766.6)  245.2 (242.8..256.8)  92.9MiB (92.9MiB..92.9MiB)     10.2MiB (10.2MiB..10.2MiB)    1    20000/0      98.2    99.2/234.1/0.00/0.00/430.7/147.0
small_edit  tar/zstd-1       fresh    1003 (978.7..1015)  857.6 (840.1..872.3)  249.6 (246.0..253.4)     7.4MiB (7.4MiB..7.4MiB)     10.2MiB (10.2MiB..10.2MiB)    1    20000/0      98.2   102.1/237.9/0.00/99.2/418.9/141.5
small_edit  tar/zstd-1       warm     1008 (993.7..1009)  863.2 (850.4..866.1)  250.6 (248.6..252.6)     7.4MiB (7.4MiB..7.4MiB)     10.2MiB (10.2MiB..10.2MiB)    1    20000/0      91.7    99.7/241.4/0.00/98.9/422.8/143.3
small_edit  tar/zstd-3       fresh     1033 (1013..1037)  884.0 (871.8..886.9)  254.1 (249.3..257.3)     7.1MiB (7.1MiB..7.1MiB)     10.2MiB (10.2MiB..10.2MiB)    1    20000/0      94.0  100.4/241.7/0.00/115.1/425.4/149.0
small_edit  tar/zstd-3       warm      1033 (1009..1038)  894.0 (868.4..894.8)  249.4 (245.7..254.3)     7.1MiB (7.1MiB..7.1MiB)     10.2MiB (10.2MiB..10.2MiB)    1    20000/0      94.8  101.4/245.3/0.00/116.4/427.0/140.8
small_edit  digests/nocache  fresh  886.8 (869.4..932.6)  626.8 (625.4..635.1)  255.1 (236.0..269.8)     4.4MiB (4.4MiB..4.4MiB)     10.2MiB (10.2MiB..10.2MiB)    3    1/19999      95.3    283.0/219.2/93.5/0.00/35.4/256.7
small_edit  digests/nocache  warm   889.2 (884.4..926.0)  629.8 (628.7..643.6)  252.8 (238.7..263.1)     4.4MiB (4.4MiB..4.4MiB)     10.2MiB (10.2MiB..10.2MiB)    3    1/19999      95.3    287.9/218.8/93.8/0.00/38.9/255.5
small_edit  digests/cache    fresh  464.1 (452.1..580.3)  194.2 (191.2..205.7)  255.1 (254.1..258.7)     4.4MiB (4.4MiB..4.4MiB)     10.2MiB (10.2MiB..10.2MiB)    3    1/19999      98.2     168.5/0.09/0.01/0.00/34.3/259.2
small_edit  digests/cache    warm   443.2 (443.2..460.4)  198.6 (192.9..210.8)  243.7 (240.6..243.8)     4.4MiB (4.4MiB..4.4MiB)     10.2MiB (10.2MiB..10.2MiB)    3    1/19999      98.2     170.4/0.09/0.01/0.00/30.6/245.0
mtimes      tar/none         fresh  915.0 (912.4..928.4)  773.6 (766.2..781.8)  246.7 (245.5..257.4)  92.9MiB (92.9MiB..92.9MiB)        2.2MiB (2.2MiB..2.2MiB)    1    20000/0      98.2   100.1/238.8/0.00/0.00/435.2/145.8
mtimes      tar/none         warm   906.2 (903.3..912.0)  766.4 (757.4..772.6)  241.2 (237.2..248.3)  92.9MiB (92.9MiB..92.9MiB)        2.2MiB (2.2MiB..2.2MiB)    1    20000/0      98.2   100.1/237.4/0.00/0.00/428.2/140.0
mtimes      tar/zstd-1       fresh   993.7 (988.4..1009)  850.6 (845.8..867.2)  250.2 (247.9..251.7)     7.4MiB (7.4MiB..7.4MiB)        2.2MiB (2.2MiB..2.2MiB)    1    20000/0      98.2    98.6/237.4/0.00/97.8/418.1/142.6
mtimes      tar/zstd-1       warm     1014 (998.3..1015)  856.7 (853.1..874.4)  256.0 (247.2..265.9)     7.4MiB (7.4MiB..7.4MiB)        2.2MiB (2.2MiB..2.2MiB)    1    20000/0      91.7    99.3/239.7/0.00/98.3/419.6/145.3
mtimes      tar/zstd-3       fresh     1025 (1022..1046)  881.7 (880.4..906.2)  248.5 (247.0..250.9)     7.1MiB (7.1MiB..7.1MiB)        2.2MiB (2.2MiB..2.2MiB)    1    20000/0      94.0  100.4/242.9/0.00/115.0/424.7/142.0
mtimes      tar/zstd-3       warm      1033 (1020..1043)  894.6 (874.9..903.1)  251.3 (244.6..251.9)     7.1MiB (7.1MiB..7.1MiB)        2.2MiB (2.2MiB..2.2MiB)    1    20000/0      94.8  100.9/246.0/0.00/115.6/429.3/140.0
mtimes      digests/nocache  fresh  885.2 (879.2..897.9)  626.5 (618.7..630.6)  251.6 (250.1..264.1)     4.4MiB (4.4MiB..4.4MiB)        2.2MiB (2.2MiB..2.2MiB)    2    0/20000      95.3    284.7/218.9/93.2/0.00/35.3/253.0
mtimes      digests/nocache  warm   874.5 (866.3..904.3)  623.8 (619.7..644.5)  246.8 (242.7..256.8)     4.4MiB (4.4MiB..4.4MiB)        2.2MiB (2.2MiB..2.2MiB)    2    0/20000      95.3    282.7/218.1/93.5/0.00/34.2/248.2
mtimes      digests/cache    fresh   944.7 (937.7..1151)  684.0 (682.2..895.4)  251.6 (248.9..259.1)     4.4MiB (4.4MiB..4.4MiB)        2.2MiB (2.2MiB..2.2MiB)    2    0/20000      98.2    342.1/219.4/93.1/0.00/33.7/251.9
mtimes      digests/cache    warm   948.7 (927.1..964.9)  686.1 (681.7..702.7)  242.1 (241.5..248.2)     4.4MiB (4.4MiB..4.4MiB)        2.2MiB (2.2MiB..2.2MiB)    2    0/20000      98.2    353.7/219.7/93.3/0.00/35.8/244.3
total_wall=314.23s  max_client_peak_rss=98.2 MiB  json=results.json
```

</details>

<details>
<summary>Raw `run.py` output, `--tree mixed` (harness and receiver 3f9251f7, click to expand)</summary>

```text
tree=mixed scale=1.0 seed=1 repeats=3 python=3.14.10 receiver=remote(non-loopback)
scenario     variant          conn               wall(ms)           cli_cpu(ms)              srv_cpu(ms)                        wire_tx                      store_put  req  sent/skip  rss(MiB)  walk/read/hash/cmp/send/wait(ms)
-----------  ---------------  -----  --------------------  --------------------  -----------------------  -----------------------------  -----------------------------  ---  ---------  --------  --------------------------------
cold         tar/none         fresh     1948 (1939..2109)  552.2 (531.0..612.5)  1126.0 (1098.5..1155.9)        1.1GiB (1.1GiB..1.1GiB)        1.1GiB (1.1GiB..1.1GiB)    1     2040/0      33.2    9.23/203.8/0.00/0.00/1720/20.8
cold         tar/none         warm      1973 (1953..2201)  589.5 (575.0..610.3)  1180.6 (1169.5..1240.1)        1.1GiB (1.1GiB..1.1GiB)        1.1GiB (1.1GiB..1.1GiB)    1     2040/0      33.2    9.62/221.4/0.00/0.00/1731/20.2
cold         tar/zstd-1       fresh     1956 (1950..1961)   998.5 (865.0..1006)  1248.1 (1111.6..1299.4)        1.1GiB (1.1GiB..1.1GiB)        1.1GiB (1.1GiB..1.1GiB)    1     2040/0      34.7   9.35/235.1/0.00/361.4/1322/21.5
cold         tar/zstd-1       warm      1953 (1943..1956)  917.9 (875.8..944.4)  1208.5 (1192.3..1219.6)        1.1GiB (1.1GiB..1.1GiB)        1.1GiB (1.1GiB..1.1GiB)    1     2040/0      34.6   8.76/220.6/0.00/339.4/1371/20.9
cold         tar/zstd-3       fresh     1959 (1950..1961)     1054 (1011..1061)  1042.1 (1027.7..1270.2)        1.1GiB (1.1GiB..1.1GiB)        1.1GiB (1.1GiB..1.1GiB)    1     2040/0      36.1   9.07/213.3/0.00/457.1/1239/22.6
cold         tar/zstd-3       warm      1953 (1946..1959)     1083 (1003..1284)  1127.5 (1075.9..1146.7)        1.1GiB (1.1GiB..1.1GiB)        1.1GiB (1.1GiB..1.1GiB)    1     2040/0      36.2   9.67/237.1/0.00/466.1/1219/21.3
cold         digests/nocache  fresh     4249 (3988..4331)     1440 (1391..1482)  2509.0 (2408.9..2807.9)        1.1GiB (1.1GiB..1.1GiB)        2.1GiB (2.1GiB..2.1GiB)    3     2040/0      33.2  77.2/400.4/646.1/0.00/1976/919.9
cold         digests/nocache  warm      4191 (3969..4368)     1432 (1416..1447)  2448.4 (2346.5..2518.0)        1.1GiB (1.1GiB..1.1GiB)        2.1GiB (2.1GiB..2.1GiB)    3     2040/0      33.2  77.1/436.3/646.6/0.00/2022/906.8
cold         digests/cache    fresh     4124 (3986..4231)     1456 (1432..1481)  2400.0 (2339.7..2519.6)        1.1GiB (1.1GiB..1.1GiB)        2.1GiB (2.1GiB..2.1GiB)    3     2040/0      33.2  84.7/392.7/647.0/0.00/2112/883.8
cold         digests/cache    warm      4051 (3984..5285)     1433 (1424..1472)  2401.7 (2362.4..3599.5)        1.1GiB (1.1GiB..1.1GiB)        2.1GiB (2.1GiB..2.1GiB)    3     2040/0      33.2  86.0/393.4/647.8/0.00/1950/992.1
unchanged    tar/none         fresh     1933 (1932..2217)  539.5 (506.2..637.0)     652.9 (641.5..753.0)        1.1GiB (1.1GiB..1.1GiB)                    0B (0B..0B)    1     2040/0      33.2    9.37/199.9/0.00/0.00/1708/14.8
unchanged    tar/none         warm      1935 (1932..1951)  577.7 (574.3..592.9)     675.2 (615.2..677.1)        1.1GiB (1.1GiB..1.1GiB)                    0B (0B..0B)    1     2040/0      33.2    9.70/212.8/0.00/0.00/1695/14.8
unchanged    tar/zstd-1       fresh     1962 (1947..2127)  915.5 (913.8..999.4)     730.7 (701.7..808.7)        1.1GiB (1.1GiB..1.1GiB)                    0B (0B..0B)    1     2040/0      34.6   9.58/217.6/0.00/315.6/1390/14.6
unchanged    tar/zstd-1       warm      1943 (1940..1947)   928.3 (909.0..1028)     731.3 (658.8..760.9)        1.1GiB (1.1GiB..1.1GiB)                    0B (0B..0B)    1     2040/0      34.7   9.13/213.8/0.00/329.5/1381/14.4
unchanged    tar/zstd-3       fresh     1946 (1944..1949)     1097 (1057..1171)     740.1 (682.1..813.9)        1.1GiB (1.1GiB..1.1GiB)                    0B (0B..0B)    1     2040/0      36.2   9.60/227.4/0.00/463.0/1223/14.4
unchanged    tar/zstd-3       warm      1945 (1944..1946)     1123 (1116..1454)     745.5 (726.7..818.5)        1.1GiB (1.1GiB..1.1GiB)                    0B (0B..0B)    1     2040/0      36.2   9.67/244.7/0.00/484.4/1203/14.8
unchanged    digests/nocache  fresh     1417 (1403..1438)  919.6 (910.0..928.5)     483.4 (481.8..505.8)  463.1KiB (463.1KiB..463.1KiB)                    0B (0B..0B)    2     0/2040      33.2  76.8/204.5/646.7/0.00/3.38/485.0
unchanged    digests/nocache  warm      1465 (1434..1694)  925.6 (906.2..929.8)     531.4 (507.3..532.7)  463.1KiB (463.1KiB..463.1KiB)                    0B (0B..0B)    2     0/2040      33.2  78.9/200.6/646.9/0.00/3.04/534.7
unchanged    digests/cache    fresh  552.6 (499.7..561.9)     18.7 (18.0..18.9)     531.9 (479.2..534.4)  463.1KiB (463.1KiB..463.1KiB)                    0B (0B..0B)    2     0/2040      33.2    15.6/0.00/0.00/0.00/3.01/534.0
unchanged    digests/cache    warm   531.9 (504.6..635.3)     18.5 (18.5..18.8)     509.7 (484.1..604.5)  463.1KiB (463.1KiB..463.1KiB)                    0B (0B..0B)    2     0/2040      33.2    15.8/0.00/0.00/0.00/2.59/513.2
small_edit   tar/none         fresh     1938 (1937..1939)  523.3 (503.1..534.4)     643.6 (622.2..767.3)        1.1GiB (1.1GiB..1.1GiB)        8.1MiB (8.1MiB..8.1MiB)    1     2040/0      33.2    9.63/196.3/0.00/0.00/1716/18.0
small_edit   tar/none         warm      1940 (1937..1942)  527.5 (515.2..550.0)     706.5 (624.8..749.2)        1.1GiB (1.1GiB..1.1GiB)        8.1MiB (8.1MiB..8.1MiB)    1     2040/0      33.2    9.68/196.4/0.00/0.00/1714/18.4
small_edit   tar/zstd-1       fresh     1947 (1944..1949)   948.4 (890.9..1021)     733.5 (732.1..761.4)        1.1GiB (1.1GiB..1.1GiB)        8.1MiB (8.1MiB..8.1MiB)    1     2040/0      34.6   8.95/225.0/0.00/327.5/1369/18.2
small_edit   tar/zstd-1       warm      1945 (1943..1947)  918.6 (895.5..935.5)     733.9 (694.1..829.1)        1.1GiB (1.1GiB..1.1GiB)        8.1MiB (8.1MiB..8.1MiB)    1     2040/0      34.6   8.83/217.8/0.00/319.5/1383/17.5
small_edit   tar/zstd-3       fresh     1952 (1951..1956)     1184 (1092..1214)     759.0 (700.4..785.5)        1.1GiB (1.1GiB..1.1GiB)        8.1MiB (8.1MiB..8.1MiB)    1     2040/0      36.2   9.62/240.0/0.00/493.2/1179/17.8
small_edit   tar/zstd-3       warm      1952 (1948..1965)     1109 (1064..1179)     829.3 (789.6..834.2)        1.1GiB (1.1GiB..1.1GiB)        8.1MiB (8.1MiB..8.1MiB)    1     2040/0      36.1   9.27/239.5/0.00/474.4/1208/17.1
small_edit   digests/nocache  fresh     1418 (1399..1457)  913.3 (908.1..925.3)     502.3 (488.9..529.0)  470.1KiB (470.1KiB..470.1KiB)        8.1MiB (8.1MiB..8.1MiB)    3     1/2039      33.2  76.4/186.3/646.6/0.00/3.63/504.0
small_edit   digests/nocache  warm      1472 (1422..1502)  917.6 (896.6..933.4)     516.6 (500.5..536.9)  470.1KiB (470.1KiB..470.1KiB)        8.1MiB (8.1MiB..8.1MiB)    3     1/2039      33.2  77.0/202.0/646.8/0.00/3.08/520.5
small_edit   digests/cache    fresh  529.9 (506.7..545.1)     19.2 (19.2..19.3)     509.3 (483.5..523.8)  470.1KiB (470.1KiB..470.1KiB)        8.1MiB (8.1MiB..8.1MiB)    3     1/2039      33.2    15.8/0.09/0.01/0.00/2.98/511.1
small_edit   digests/cache    warm   571.0 (510.6..613.8)     19.2 (19.0..19.2)     549.1 (489.5..591.3)  470.1KiB (470.1KiB..470.1KiB)        8.1MiB (8.1MiB..8.1MiB)    3     1/2039      33.2    15.7/0.08/0.02/0.00/2.76/552.4
mtimes       tar/none         fresh     1938 (1937..1953)  584.6 (566.8..589.3)     728.5 (649.0..768.2)        1.1GiB (1.1GiB..1.1GiB)  238.5KiB (238.5KiB..238.5KiB)    1     2040/0      33.2    9.66/210.4/0.00/0.00/1701/16.1
mtimes       tar/none         warm      1941 (1933..1946)  577.9 (499.0..617.1)     700.1 (635.2..718.8)        1.1GiB (1.1GiB..1.1GiB)  238.5KiB (238.5KiB..238.5KiB)    1     2040/0      33.2    9.77/210.3/0.00/0.00/1703/16.4
mtimes       tar/zstd-1       fresh     1944 (1941..1945)  898.6 (881.3..949.6)     812.7 (792.6..851.0)        1.1GiB (1.1GiB..1.1GiB)  238.5KiB (238.5KiB..238.5KiB)    1     2040/0      34.6   9.10/209.8/0.00/318.4/1391/13.4
mtimes       tar/zstd-1       warm      1945 (1944..1948)  963.4 (957.8..987.4)     686.8 (667.6..736.5)        1.1GiB (1.1GiB..1.1GiB)  238.5KiB (238.5KiB..238.5KiB)    1     2040/0      33.2   9.17/235.8/0.00/328.9/1357/14.8
mtimes       tar/zstd-3       fresh     1957 (1948..1971)     1096 (1093..1118)     719.9 (713.9..754.9)        1.1GiB (1.1GiB..1.1GiB)  238.5KiB (238.5KiB..238.5KiB)    1     2040/0      36.1   9.66/227.7/0.00/466.6/1236/15.2
mtimes       tar/zstd-3       warm      1949 (1947..1949)     1091 (1073..1205)     836.6 (683.5..853.4)        1.1GiB (1.1GiB..1.1GiB)  238.5KiB (238.5KiB..238.5KiB)    1     2040/0      36.2   8.74/235.0/0.00/466.6/1222/14.4
mtimes       digests/nocache  fresh     1419 (1400..1489)  919.3 (909.4..929.7)     500.6 (479.1..551.8)  463.1KiB (463.1KiB..463.1KiB)  238.5KiB (238.5KiB..238.5KiB)    2     0/2040      33.2  76.6/193.2/647.5/0.00/3.21/503.2
mtimes       digests/nocache  warm      1411 (1401..1465)  927.3 (896.7..929.4)     501.1 (481.6..532.9)  463.1KiB (463.1KiB..463.1KiB)  238.5KiB (238.5KiB..238.5KiB)    2     0/2040      33.2  78.0/198.4/647.4/0.00/2.96/503.6
mtimes       digests/cache    fresh     1515 (1424..1599)  927.0 (907.2..938.2)     581.2 (484.8..652.2)  463.1KiB (463.1KiB..463.1KiB)  238.5KiB (238.5KiB..238.5KiB)    2     0/2040      33.2  88.3/188.0/649.0/0.00/3.42/583.4
mtimes       digests/cache    warm      1426 (1416..1544)  918.9 (904.9..936.2)     517.1 (477.0..604.6)  463.1KiB (463.1KiB..463.1KiB)  238.5KiB (238.5KiB..238.5KiB)    2     0/2040      33.2  86.4/184.3/648.4/0.00/2.95/520.5
middle_edit  tar/none         fresh     1943 (1935..1950)  567.8 (522.1..644.6)     707.2 (664.5..796.9)        1.1GiB (1.1GiB..1.1GiB)        8.2MiB (8.2MiB..8.2MiB)    1     2040/0      33.2    9.33/210.7/0.00/0.00/1703/15.7
middle_edit  tar/none         warm      1936 (1936..1938)  517.4 (501.4..606.4)     716.2 (635.1..740.3)        1.1GiB (1.1GiB..1.1GiB)        8.2MiB (8.2MiB..8.2MiB)    1     2040/0      33.2    9.55/199.3/0.00/0.00/1711/15.8
middle_edit  tar/zstd-1       fresh     1944 (1944..1946)  914.1 (880.4..992.7)     753.1 (718.9..880.5)        1.1GiB (1.1GiB..1.1GiB)        8.2MiB (8.2MiB..8.2MiB)    1     2040/0      34.6   8.75/212.9/0.00/324.0/1382/16.5
middle_edit  tar/zstd-1       warm      1948 (1943..1951)  901.4 (894.2..953.5)     745.0 (661.7..785.2)        1.1GiB (1.1GiB..1.1GiB)        8.2MiB (8.2MiB..8.2MiB)    1     2040/0      34.7   9.42/215.1/0.00/320.2/1389/14.6
middle_edit  tar/zstd-3       fresh     1946 (1945..1952)     1062 (1052..1373)     730.7 (706.2..792.7)        1.1GiB (1.1GiB..1.1GiB)        8.2MiB (8.2MiB..8.2MiB)    1     2040/0      36.2   9.49/219.6/0.00/474.6/1241/14.9
middle_edit  tar/zstd-3       warm      1950 (1945..1951)     1078 (1069..1261)     739.6 (694.9..761.1)        1.1GiB (1.1GiB..1.1GiB)        8.2MiB (8.2MiB..8.2MiB)    1     2040/0      36.2   9.29/232.2/0.00/466.2/1227/14.9
middle_edit  digests/nocache  fresh     1455 (1445..1777)  923.8 (919.2..930.6)     511.2 (508.5..528.1)     13.6MiB (13.6MiB..13.6MiB)     21.4MiB (21.4MiB..21.4MiB)    3     1/2039      33.2  76.9/199.9/645.9/0.00/21.5/501.0
middle_edit  digests/nocache  warm      1468 (1454..1481)  926.3 (902.7..934.4)     514.0 (499.3..541.6)     13.6MiB (13.6MiB..13.6MiB)     21.4MiB (21.4MiB..21.4MiB)    3     1/2039      33.2  77.4/194.4/646.0/0.00/52.6/501.7
middle_edit  digests/cache    fresh  567.2 (551.9..697.0)     35.1 (34.2..35.1)     525.6 (493.6..645.6)     13.6MiB (13.6MiB..13.6MiB)     21.4MiB (21.4MiB..21.4MiB)    3     1/2039      33.2    16.6/3.57/7.69/0.00/29.4/518.8
middle_edit  digests/cache    warm   541.0 (540.2..544.3)     34.8 (34.5..35.2)     501.5 (495.5..509.8)     13.6MiB (13.6MiB..13.6MiB)     21.4MiB (21.4MiB..21.4MiB)    3     1/2039      33.2    16.3/3.57/7.66/0.00/22.4/492.7
front_grow   tar/none         fresh     1937 (1935..1941)  576.8 (544.3..611.2)     717.8 (637.5..718.6)        1.1GiB (1.1GiB..1.1GiB)     13.6MiB (13.6MiB..13.6MiB)    1     2040/0      33.2    9.63/201.6/0.00/0.00/1710/15.5
front_grow   tar/none         warm      1933 (1933..1943)  559.3 (556.7..591.0)     676.0 (662.5..719.1)        1.1GiB (1.1GiB..1.1GiB)     13.6MiB (13.6MiB..13.6MiB)    1     2040/0      33.2    9.80/204.7/0.00/0.00/1703/15.7
front_grow   tar/zstd-1       fresh     1943 (1941..1945)  902.3 (896.5..933.7)     726.8 (685.6..917.2)        1.1GiB (1.1GiB..1.1GiB)     13.6MiB (13.6MiB..13.6MiB)    1     2040/0      34.6   9.42/212.3/0.00/324.2/1389/15.2
front_grow   tar/zstd-1       warm      1944 (1942..1964)  937.3 (889.4..941.5)     796.3 (671.7..821.5)        1.1GiB (1.1GiB..1.1GiB)     13.6MiB (13.6MiB..13.6MiB)    1     2040/0      34.7   9.63/233.0/0.00/326.0/1360/14.7
front_grow   tar/zstd-3       fresh     1950 (1949..1950)     1078 (1057..1296)     799.2 (736.6..803.4)        1.1GiB (1.1GiB..1.1GiB)     13.6MiB (13.6MiB..13.6MiB)    1     2040/0      36.1   9.51/222.5/0.00/466.9/1235/15.2
front_grow   tar/zstd-3       warm      1945 (1944..2117)     1128 (1046..1139)     748.1 (696.7..753.2)        1.1GiB (1.1GiB..1.1GiB)     13.6MiB (13.6MiB..13.6MiB)    1     2040/0      36.2   9.40/240.5/0.00/470.6/1210/15.2
front_grow   digests/nocache  fresh     1463 (1448..1708)  927.9 (914.7..930.9)     505.0 (503.7..523.0)     13.9MiB (13.9MiB..13.9MiB)     27.0MiB (27.0MiB..27.0MiB)    3     1/2039      33.2  76.8/199.9/646.0/0.00/20.0/506.1
front_grow   digests/nocache  warm      1490 (1453..1566)  914.2 (901.4..938.5)     539.1 (505.6..566.5)     13.9MiB (13.9MiB..13.9MiB)     27.0MiB (27.0MiB..27.0MiB)    3     1/2039      33.2  75.8/186.2/646.7/0.00/21.5/539.0
front_grow   digests/cache    fresh  637.5 (543.1..720.8)     36.4 (35.2..37.7)     563.2 (496.2..658.8)     13.9MiB (13.9MiB..13.9MiB)     27.0MiB (27.0MiB..27.0MiB)    3     1/2039      33.2    16.5/4.13/7.83/0.00/21.4/559.1
front_grow   digests/cache    warm   545.6 (542.9..573.3)     35.6 (34.9..36.2)     495.3 (494.9..500.1)     13.9MiB (13.9MiB..13.9MiB)     27.0MiB (27.0MiB..27.0MiB)    3     1/2039      33.2    15.8/4.07/7.80/0.00/22.7/493.9
total_wall=695.40s  max_client_peak_rss=36.2 MiB  json=results.json
```

</details>
