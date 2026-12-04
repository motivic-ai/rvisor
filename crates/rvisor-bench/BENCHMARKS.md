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

*Archived raw stdout block (158 lines) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw stdout block (232 lines) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

### 0e. 3-Column Runtime Scoreboard on `main` (post-#2856 ELF/fork prefaulting & #2861 ExtentPool 1 GiB slabs, `ef16a1fb5`, 3 Back-to-Back Runs, Issue #2886)

Updated 3-column (`native | runsc | rvisor` with `RVISOR_PLATFORM=auto` -> `systrap`) release measurement after adaptive fault-around (`16 -> 512` pages in `MmManager::fault_around_window`), ELF/fork prefaulting (`#2856`), and `ExtentPool` growing slabs up to 1 GiB (`#2861`) landed on `origin/main` (`ef16a1fb5`).

- **Commit:** `rvisor-warden` at `ef16a1fb5b573025fa786a416ed572d2158ffc1c` (`origin/main`); `rvisor-bench` harness at `89d2d5590` (adds `snapshot-verify`/`residency` modes to the freestanding probe without changing `runtime` measurement paths or `rvisor-warden`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_DEBUG=0`); freestanding zero-libc static ELF64 probe compiled on the fly with `gcc (Ubuntu 13.3.0-6ubuntu2~24.04.1) 13.3.0`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM (`53 GiB` available), Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`. Quiet host (`vmstat 1 2` reported `r=0, id=100%` immediately before run 1; 1-minute load average `4.80`, `4.41`, `4.41` decaying from the preceding release build on 32 threads).
- **gVisor comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet` for startup/syscall/fault/memory/TCP; `unshare -Urm` OCI for snapshot/restore)
- **Command:**

```bash
CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_DEBUG=0 cargo build --release -p rvisor-bench -p rvisor-warden
for r in 1 2 3; do
  echo "== runtime run $r $(date -u +%H:%M:%SZ) loadavg $(cut -d' ' -f1-3 /proc/loadavg)"
  timeout 600 target/release/rvisor-bench runtime --warden-bin target/release/rvisor-warden
  echo "exit=$?"
done
```

3-run min–max ranges (and median across the 3 runs; all 3 runs exited `0`, default flags `--startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024`, `RVISOR_PLATFORM=auto` -> `systrap`):

| Metric | `native` (host) | `runsc` `release-20261123.2` (`--platform=systrap`) | `rvisor` (`auto` -> `systrap`) |
|---|---|---|---|
| Start-up (p50) | `0.21–0.22 ms` (med `0.21`) | `36.44–37.41 ms` (med `36.55`) | `20.56–20.76 ms` (med `20.66`) |
| Syscall (`getpid`) | `79.58–82.21 ns/call` (med `79.76`) | `2,193.60–2,317.73 ns/call` (med `2,239.05`) | `1,486.58–1,554.91 ns/call` (med `1,516.24`) |
| Syscall (`getpid`, libc-shaped site) | `80.05–83.26 ns/call` (med `80.10`) | `402.23–436.87 ns/call` (med `435.15`) | `233.42–561.04 ns/call` (med `533.17`) |
| Page fault (4 KiB anon, 1,024 pages) | `1.27–1.40 us/4KiB` (med `1.36`) | `2.25–2.44 us/4KiB` (med `2.31`) | `2.45–2.47 us/4KiB` (med `2.46`) |
| Memory per sandbox (host PSS) | `52.00 KiB` (all 3 runs) | `46,964–51,825 KiB` (med `48,672`) | `7,797–7,975 KiB` (med `7,927`) |
| Snapshot (1,024 pages / 4 MiB) | *(no meaning for native)* | `11.86–12.58 ms` (med `12.47`) | `9.45–9.56 ms` (med `9.49`, stw `0.32–0.46 ms`) |
| Restore (1,024 pages / 4 MiB) | *(no meaning for native)* | `31.80–33.05 ms` (med `31.98`, `background=true`) | `2.70–2.88 ms` (med `2.78`, `lazy`) |
| Loopback TCP 64 B RTT (p50) | `10.41–10.58 us` (p99 `14.35–29.21 us`) | `78.16–83.91 us` (p99 `305.27–324.67 us`) | `13.64–13.73 us` (p99 `28.26–31.13 us`) |
| Loopback TCP bulk (16 MiB) | `33,656–39,027 Mbps` (`3.44–3.99 ms`) | `2,169–2,249 Mbps` (`59.69–61.87 ms`) | `6,263–6,947 Mbps` (`19.32–21.43 ms`) |

What the 3-run spreads settle (`rvisor` vs `runsc`, zero overlap across all 3 runs):

- **Page fault (4 KiB anon, 4 MiB):** `rvisor` (`2.45–2.47 us/4KiB`, tight `0.02 us` spread) is **~4.1x faster** than the pre-fault-around §0a baseline (`9.97–10.42 us` at `07a05b5`) and sits within `0.01–0.22 us` (`1.00–1.10x`) of `runsc` (`2.25–2.44 us/4KiB`). `runsc` remains narrowly faster on the 4 MiB (1,024-page) anonymous fault micro-benchmark with no overlap (`2.44` max vs `2.45` min).
- **Start-up (p50):** `rvisor` (`20.56–20.76 ms`) stays **1.76–1.82x faster** than `runsc` (`36.44–37.41 ms`), though notably higher than `9e836b29` (`5.34–5.56 ms` in §0d) — worth investigating as a separate kernel startup follow-up.
- **Unpatched `getpid`:** `rvisor` (`1,487–1,555 ns/call`) is **1.41–1.56x faster** than `runsc` (`2,194–2,318 ns/call`).
- **Memory per sandbox (host PSS):** `rvisor` (`7.6–7.8 MiB`) is **5.9–6.6x lower** than `runsc` (`45.9–50.6 MiB`), down ~1.3 MiB from `9e836b29` (`9.0–9.1 MiB`).
- **Snapshot & Restore (4 MiB):** `rvisor` snapshot (`9.45–9.56 ms`, stw `0.32–0.46 ms`) is **1.24–1.33x faster** than `runsc` (`11.86–12.58 ms`), and `rvisor` lazy restore (`2.70–2.88 ms`) is **11.0–12.2x faster** than `runsc` background restore (`31.80–33.05 ms`).
- **Loopback TCP:** `rvisor` p50 RTT (`13.64–13.73 us`) is **5.7–6.1x lower** than `runsc` (`78.16–83.91 us`), and bulk throughput (`6,263–6,947 Mbps`) is **2.8–3.2x higher** than `runsc` (`2,169–2,249 Mbps`).

Not settled / not measured here:

- **Libc-shaped `getpid`:** `rvisor` ranged `233.42–561.04 ns/call` across the 3 runs (vs `runsc` `402.23–436.87 ns/call`); because the `rvisor` spread overlaps `runsc` here, this single 3-run batch does not settle the libc-site ratio (in an immediately preceding unedited-`ef16a1fb5` 3-run check on the same host, `rvisor` measured `240.90–352.51 ns/call` vs `runsc` `387.26–456.14 ns/call`).
- **arm64 and bare-metal KVM:** not run on this x86-64 WSL2 host (`/dev/kvm` here is nested).

<details>
<summary>Verbatim raw 3-trial runtime scoreboard output (`ef16a1fb5` warden / `89d2d5590` harness)</summary>

```text
== runtime run 1 10:36:10Z loadavg 4.80 3.89 2.78
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | binary_version: v1 | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=auto) |
|---|---|---|---|
| Start-up (p50) | 0.21 ms (min=0.20, max=0.26) | 36.44 ms (min=35.44, max=37.77) | 20.66 ms (min=20.54, max=20.81) |
| Syscall (`getpid`) | 82.21 ns/call | 2317.73 ns/call | 1554.91 ns/call |
| Syscall (`getpid`, libc-shaped site) | 80.05 ns/call | 402.23 ns/call | 533.17 ns/call |
| Page fault (4 KiB anon) | 1.27 us/4KiB (mmap+fault=1.27 us/4KiB) | 2.44 us/4KiB (mmap+fault=2.58 us/4KiB) | 2.45 us/4KiB (mmap+fault=2.47 us/4KiB) |
| Memory per sandbox (host PSS) | 52.00 KiB (procs=1, anon=36 KiB, rss=52 KiB, guest_rss=48 KiB) | 51825.00 KiB (procs=8, anon=15488 KiB, rss=69984 KiB, guest_rss=164 KiB) | 7797.00 KiB (procs=3, anon=3460 KiB, rss=13444 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 12.58 ms (min=11.50, max=13.06, pages=1024, ckpt=4166 KiB, unshare -Urm) | 9.45 ms (min=8.79, max=9.95, pages=1024, stw=0.46 ms, data=4128 KiB) |
| Restore | (no meaning for native host process) | 33.05 ms (min=32.62, max=34.13, background=true, unshare -Urm) | 2.78 ms (min=2.67, max=2.98, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 10.57 us (p99=14.35 us, n=1000) | 80.00 us (p99=305.27 us, n=1000) | 13.64 us (p99=28.26 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 33655.92 Mbps (3.99 ms) | 2169.38 Mbps (61.87 ms) | 6262.90 Mbps (21.43 ms) |
exit=0
== runtime run 2 10:36:13Z loadavg 4.41 3.82 2.77
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | binary_version: v1 | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=auto) |
|---|---|---|---|
| Start-up (p50) | 0.22 ms (min=0.20, max=0.49) | 37.41 ms (min=36.25, max=38.49) | 20.76 ms (min=20.64, max=20.96) |
| Syscall (`getpid`) | 79.76 ns/call | 2239.05 ns/call | 1516.24 ns/call |
| Syscall (`getpid`, libc-shaped site) | 80.10 ns/call | 436.87 ns/call | 233.42 ns/call |
| Page fault (4 KiB anon) | 1.40 us/4KiB (mmap+fault=1.40 us/4KiB) | 2.31 us/4KiB (mmap+fault=2.44 us/4KiB) | 2.46 us/4KiB (mmap+fault=2.48 us/4KiB) |
| Memory per sandbox (host PSS) | 52.00 KiB (procs=1, anon=36 KiB, rss=52 KiB, guest_rss=48 KiB) | 46964.00 KiB (procs=8, anon=15304 KiB, rss=69632 KiB, guest_rss=1960 KiB) | 7927.00 KiB (procs=3, anon=3460 KiB, rss=13508 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 12.47 ms (min=12.13, max=12.97, pages=1024, ckpt=4166 KiB, unshare -Urm) | 9.56 ms (min=9.09, max=9.66, pages=1024, stw=0.32 ms, data=4128 KiB) |
| Restore | (no meaning for native host process) | 31.80 ms (min=31.09, max=32.08, background=true, unshare -Urm) | 2.88 ms (min=2.81, max=2.90, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 10.41 us (p99=29.21 us, n=1000) | 78.16 us (p99=313.93 us, n=1000) | 13.71 us (p99=29.82 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 37264.22 Mbps (3.60 ms) | 2248.55 Mbps (59.69 ms) | 6905.81 Mbps (19.44 ms) |
exit=0
== runtime run 3 10:36:15Z loadavg 4.41 3.82 2.77
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | binary_version: v1 | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=auto) |
|---|---|---|---|
| Start-up (p50) | 0.21 ms (min=0.20, max=0.25) | 36.55 ms (min=36.35, max=37.74) | 20.56 ms (min=19.74, max=22.17) |
| Syscall (`getpid`) | 79.58 ns/call | 2193.60 ns/call | 1486.58 ns/call |
| Syscall (`getpid`, libc-shaped site) | 83.26 ns/call | 435.15 ns/call | 561.04 ns/call |
| Page fault (4 KiB anon) | 1.36 us/4KiB (mmap+fault=1.36 us/4KiB) | 2.25 us/4KiB (mmap+fault=2.38 us/4KiB) | 2.47 us/4KiB (mmap+fault=2.48 us/4KiB) |
| Memory per sandbox (host PSS) | 52.00 KiB (procs=1, anon=36 KiB, rss=52 KiB, guest_rss=48 KiB) | 48672.00 KiB (procs=8, anon=15356 KiB, rss=70136 KiB, guest_rss=1928 KiB) | 7975.00 KiB (procs=3, anon=3460 KiB, rss=13688 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 11.86 ms (min=11.63, max=12.10, pages=1024, ckpt=4166 KiB, unshare -Urm) | 9.49 ms (min=9.35, max=9.66, pages=1024, stw=0.32 ms, data=4128 KiB) |
| Restore | (no meaning for native host process) | 31.98 ms (min=31.63, max=32.06, background=true, unshare -Urm) | 2.70 ms (min=2.67, max=3.02, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 10.58 us (p99=21.30 us, n=1000) | 83.91 us (p99=324.67 us, n=1000) | 13.73 us (p99=31.13 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 39027.24 Mbps (3.44 ms) | 2200.88 Mbps (60.98 ms) | 6947.20 Mbps (19.32 ms) |
exit=0
```

</details>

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

## Archived Verbatim Raw Outputs

The following historical verbatim raw stdout dumps (whose summary tables, commands, commits, and decisions remain in `## Summary Tables` above) were trimmed in Wave 2A (#2913) and remain in git history:

- Settled In-Sandbox Loopback TCP Scoreboard on `main` (Commit `d1fab880`)
- In-Sandbox Loopback TCP Rows (Commit `2274b13`)
- Quiet Rented x86-64 Machine (Commit `07a05b5`, Issue 272)
- First x86-64 `rvisor` Column, Platform Matrix (Commit `f5133cf`)
- Freestanding Runtime + `runsc` OCI Checkpoint/Restore (Commit `35910e6f881c380e8f0193264d979949a39c3be3`)
- Prior Freestanding Runtime Scoreboard (Commit `8819dc8120e3e7a4db93940c3b43284490d7ce90`)
- Live Arm64 `rvisor-warden` Runtime Scoreboard (Commit `0ce646b`, CI Run `46275996415`)
- Arm64 `rvisor-warden` `SeccompTrapPlatform` vs `PtracePlatform` (Commit `2d65b9c`, Docker VM)
- Native Arm64 Three-Column Run (Commit `ea8ca39`, Rented Arm64 VM, Issue 14)
- Historical Baseline (Commit `1b90afcce5d86dd623c273596eac4ff26148e569`)
- Post-#515 Runtime Scoreboard on `main` (Commit `9e836b29`, 3 Runs)
- `cargo xtask bench storage` (Commit `e5b8bfb`, 3 Runs)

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

*Archived raw output (verbatim raw output — server startup + client ping RTT & 3 back-to-back trials (Issue #859)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw output (Raw output (3 back-to-back trials each)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

### Multi-GiB CPU-Only Snapshot & Full-Scan Verified Restore vs `runsc` (`4 MiB` – `4 GiB`, Issues #2886 & #2097)

Apples-to-apples multi-GiB (`4 MiB`, `256 MiB`, `1 GiB`, `4 GiB`) CPU-only snapshot & restore comparison using the same freestanding zero-libc static probe (`probe snapshot-verify <pages>`). The probe allocates `pages * 4 KiB`, writes deterministic non-zero 64-bit tags at both the start (`offset 0`) and end (`offset 4088`) of every 4 KiB page while computing an order-dependent 64-bit checksum, prints `ready pages=<N> expected=<hex>`, and blocks awaiting restore wake. After snapshot/checkpoint and teardown of the source sandbox:

1. **Pre-restore cache residency (#2097):** Immediately before each restore, the harness runs `probe residency` (`mincore(2)` in 64 MiB windows) over every regular file in the checkpoint/blob directory and records exact `resident_pages / total_pages` (`residency_pct`). For `rvisor`, `/proc/<warden_pid>/io` `read_bytes` delta across the restore+scan window is also sampled. Both storage paths — default `/tmp` (`ext4 (/)`) and `--work-dir /dev/shm` (`tmpfs (/dev/shm)`) — were measured across 3 back-to-back trials each.
2. **Restore-to-ready (`restore-ready`):** For `runsc`, wall time of `runsc restore --background=true --detach`. For `rvisor`, wall time from `WardenStartFromManifest(SpawnMode::Resume)` on a freshly spawned control-socket warden until `WardenControlMessage::Ready`.
3. **Restore-to-full-scan-verified (`restore+verify` & guest `scan`):** Immediately upon ready, the harness wakes the restored guest (`runsc kill <cid> USR1` -> `rt_sigtimedwait` for `runsc`; `\n` on warden stdin -> `read(0)` for `rvisor`). The guest scans and verifies every single 4 KiB page, printing `verified pages=<N> mismatches=0 checksum=<expected> scan_ns=<dt>`. Every single trial across both runtimes and both storage paths verified 100% of pages with `mismatches=0` and exact checksum match.

- **Commit:** `rvisor-warden` at `ef16a1fb5b573025fa786a416ed572d2158ffc1c` (`origin/main`, including `#2856` and `#2861`); `rvisor-bench` at `89d2d5590`
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_DEBUG=0`); `gcc (Ubuntu 13.3.0-6ubuntu2~24.04.1) 13.3.0`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM (`53 GiB` available), Ubuntu 24.04 under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`. Quiet host (`vmstat 1 2` `r=0, id=100%` before start; 1-min loadavg `4.22 -> 2.06` during `ext4` trials and `2.06 -> 2.95` during `tmpfs` trials).
- **Comparator:** `runsc version release-20261123.2` (`spec: 1.2.1`), `--platform=systrap` (`unshare -Urm` rootless OCI `checkpoint` + `restore --background=true --detach`)
- **rvisor platform:** `RVISOR_PLATFORM=systrap`, `SnapshotMode::Stop` (`FS_AND_MEMORY`) + `SpawnMode::Resume` via `--control-socket` + `LocalDirStore`
- **Exact commands:**

```bash
CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_DEBUG=0 cargo build --release -p rvisor-bench -p rvisor-warden
# Path 1: ext4 (/)
for r in 1 2 3; do
  timeout 1200 target/release/rvisor-bench snapshot \
    --sizes 4m,256m,1g,4g --skip-density --verify-scan \
    --warden-bin target/release/rvisor-warden
done
# Path 2: tmpfs (/dev/shm)
for r in 1 2 3; do
  timeout 1200 target/release/rvisor-bench snapshot \
    --sizes 4m,256m,1g,4g --skip-density --verify-scan \
    --work-dir /dev/shm \
    --warden-bin target/release/rvisor-warden
done
```

#### 3-Trial Summary — `ext4 (/)` (default `/tmp`, pre-restore `mincore` residency `100.0%` on every run, `rvisor` `io_read = 0 KiB`)

| Dirty Size | `runsc` `ckpt` (ms) | `rvisor` `snap` stop (ms) | `runsc` `restore-ready` (ms) | `rvisor` `restore-ready` (ms) | `runsc` `restore+verify` / `scan` (ms) | `rvisor` `restore+verify` / `scan` (ms) |
|---|---:|---:|---:|---:|---:|---:|
| **4 MiB** (`1,024 p`) | `11.65–14.04` (med `12.38`) | `7.98–8.16` (med `8.04`) | `31.28–34.07` (med `31.40`) | `19.04–19.38` (med `19.16`) | `37.22–39.41` (`0.52–0.71`) | `23.71–24.11` (`3.83–4.06`) |
| **256 MiB** (`65,536 p`) | `112.08–203.74` (med `112.25`) | `174.56–264.16` (med `174.85`) | `33.34–35.69` (med `34.25`) | `19.19–19.50` (med `19.24`) | `83.04–88.09` (`40.13–46.21`) | `253.86–270.48` (`233.69–249.91`) |
| **1 GiB** (`262,144 p`) | `699.12–733.03` (med `730.41`) | `625.43–1,025.16` (med `646.56`) | `35.20–57.24` (med `37.69`) | `19.06–19.32` (med `19.11`) | `219.27–237.74` (`173.71–192.59`) | `1,010.20–1,043.88` (`990.16–1,023.78`) |
| **4 GiB** (`1,048,576 p`) | `2,561.43–2,660.32` (med `2,624.75`) | `4,087.50–4,153.98` (med `4,149.92`) | `35.37–37.70` (med `36.03`) | `19.10–19.17` (med `19.11`) | `729.13–749.77` (`683.36–707.83`) | `3,812.32–3,881.97` (`3,792.22–3,861.87`) |

On-disk sizes (`ext4` & `tmpfs` identical): `runsc` `4,170 / 262,218 / 1,048,650 / 4,194,378 KiB`; `rvisor` `4,155 / 262,205 / 1,048,644 / 4,194,397 KiB`. Pre-restore `mincore(2)` residency: `100.0%` on every size for both `runsc` (`1,044 / 65,556 / 262,164 / 1,048,596` pages) and `rvisor` (`1,049 / 65,561 / 262,174 / 1,048,618` pages); `rvisor` `/proc/<pid>/io` `read_bytes` delta was `0 KiB` across all 12 size runs.

#### 3-Trial Summary — `tmpfs (/dev/shm)` (pre-restore `mincore` residency `100.0%` on every run, `rvisor` `io_read = 0 KiB`)

| Dirty Size | `runsc` `ckpt` (ms) | `rvisor` `snap` stop (ms) | `runsc` `restore-ready` (ms) | `rvisor` `restore-ready` (ms) | `runsc` `restore+verify` / `scan` (ms) | `rvisor` `restore+verify` / `scan` (ms) |
|---|---:|---:|---:|---:|---:|---:|
| **4 MiB** (`1,024 p`) | `10.65–11.07` (med `10.67`) | `8.46–10.09` (med `8.51`) | `30.11–32.86` (med `32.81`) | `18.91–20.18` (med `19.06`) | `35.67–38.86` (`0.51–0.67`) | `23.73–26.86` (`4.26–5.79`) |
| **256 MiB** (`65,536 p`) | `155.47–161.13` (med `157.04`) | `198.25–241.03` (med `209.28`) | `31.25–36.19` (med `32.65`) | `18.94–19.54` (med `19.45`) | `82.91–91.45` (`44.84–47.18`) | `290.41–299.02` (`270.14–279.34`) |
| **1 GiB** (`262,144 p`) | `542.10–570.50` (med `549.37`) | `751.91–811.49` (med `763.43`) | `33.26–36.13` (med `34.01`) | `18.97–19.40` (med `19.38`) | `219.21–237.66` (`178.41–192.19`) | `1,088.89–1,181.39` (`1,069.10–1,160.85`) |
| **4 GiB** (`1,048,576 p`) | `2,640.01–3,380.80` (med `2,714.77`) | `3,270.46–3,603.16` (med `3,571.32`) | `32.16–37.79` (med `32.95`) | `19.43–19.53` (med `19.48`) | `675.80–781.49` (`636.93–734.60`) | `4,063.29–4,188.47` (`4,042.94–4,167.70`) |

#### What Is Settled vs Open (Multi-GiB CPU-Only Snapshot/Restore)

- **Settled (zero overlap across all 3 trials on both `ext4` and `tmpfs`):**
  - **Restore-to-ready scales O(1) for `rvisor` (`18.9–20.2 ms` from `4 MiB` through `4 GiB`)** and beats `runsc` (`30.1–57.2 ms`) by **1.6–1.9x** at every tested size up to `4 GiB`.
  - **Restore-to-full-scan-verified (100% working-set touch) scales linearly with dirty RAM on both runtimes, and `runsc` is ~5.2–5.5x faster than `rvisor` at multi-GiB scale:** at `4 GiB`, `runsc` finishes full-scan verification in `729–750 ms` (`ext4`, guest scan `683–708 ms` -> `~5.8 GiB/s` / `~0.66 us/page`) and `676–781 ms` (`tmpfs`), whereas `rvisor` takes `3,812–3,882 ms` (`ext4`, guest scan `3,792–3,862 ms` -> `~1.05 GiB/s` / `~3.66 us/page`) and `4,063–4,188 ms` (`tmpfs`, `~0.98 GiB/s` / `~3.86 us/page`). At `4 MiB`, `rvisor` (`23.7–26.9 ms`) still finishes full-scan verification faster than `runsc` (`35.7–39.4 ms`) because of its lower restore startup overhead.
  - **The `rvisor` full-scan bottleneck is CPU/fault-path/SHA-256 verification per restored window, not storage I/O:** `mincore(2)` confirmed `100.0%` warm page-cache residency before every restore on both `ext4 (/)` and `tmpfs (/dev/shm)`, `rvisor` `/proc/<pid>/io` `read_bytes` was `0 KiB` on every run, and `tmpfs` did not speed up `rvisor` `scan_ms` vs `ext4` (`4,043–4,168 ms` vs `3,792–3,862 ms` at `4 GiB`).
  - **Stop-snapshot throughput at `4 GiB`:** `rvisor` writes `4 GiB` in `4.09–4.15 s` on `ext4` (`~0.99 GiB/s`, `1.56–1.62x` slower than `runsc`'s `2.56–2.66 s` / `~1.56 GiB/s`) and `3.27–3.60 s` on `tmpfs` (`~1.12–1.25 GiB/s`, `1.07–1.36x` vs `runsc`'s `2.64–3.38 s`). At `4 MiB`, `rvisor` (`7.98–10.09 ms`) is faster than `runsc` (`10.65–14.04 ms`).
- **Not measured here / open follow-up:**
  - **Cold (evicted page-cache) disk restore:** all runs above were verified 100% warm in page cache (`mincore = 100.0%`, `io_read = 0 KiB`); cold network-volume / evicted-cache restore requires `POSIX_FADV_DONTNEED` or root `drop_caches` on a real block/network volume.
  - **arm64 Linux and bare-metal KVM:** not run on this x86-64 WSL2 host.
  - **Restored page-fault throughput gap (~3.66 us/page vs ~0.66 us/page):** `rvisor`'s demand-paged restore currently pays per-fault/chunk SHA-256 verification and host fault-handling overhead on 100% sequential scans; eager/background prefetching or larger verified chunks during sequential restore faults is a clear kernel/storage optimization target.

<details>
<summary>Verbatim raw 3-trial multi-GiB snapshot/restore output (`ext4 (/)` and `tmpfs (/dev/shm)`, commit `89d2d5590` / warden `ef16a1fb5`)</summary>

```text
================ PART 2: 3-TRIAL MULTI-GIB SNAPSHOT/RESTORE (ext4 /) ================
== snapshot-ext4 run 1 10:36:18Z loadavg 4.22 3.79 2.76
=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ===
host: linux/x86_64 (32 CPUs) | binary_version: v1 | mode: full-scan-verified | storage: ext4 (/) | workload: freestanding-static-elf (`probe snapshot-verify <pages>`) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap)

### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 4 MiB (1024 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 11.65 ms, restore-ready 31.40 ms, restore+verify 37.39 ms (scan 0.71 ms), img 4170 KiB, cache 100.0% (1044/1044p) | snap 8.16 ms (stop), lazy restore-ready 19.38 ms, restore+verify 24.11 ms (scan 4.06 ms), data 4155 KiB, cache 100.0% (1049/1049p), io_read 0 KiB |
| 256 MiB (65536 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 203.74 ms, restore-ready 34.25 ms, restore+verify 88.09 ms (scan 46.21 ms), img 262218 KiB, cache 100.0% (65556/65556p) | snap 264.16 ms (stop), lazy restore-ready 19.19 ms, restore+verify 267.59 ms (scan 247.48 ms), data 262205 KiB, cache 100.0% (65561/65561p), io_read 0 KiB |
| 1 GiB (262144 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 730.41 ms, restore-ready 35.20 ms, restore+verify 219.27 ms (scan 176.64 ms), img 1048650 KiB, cache 100.0% (262164/262164p) | snap 1025.16 ms (stop), lazy restore-ready 19.32 ms, restore+verify 1043.87 ms (scan 1023.71 ms), data 1048644 KiB, cache 100.0% (262174/262174p), io_read 0 KiB |
| 4 GiB (1048576 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 2561.43 ms, restore-ready 36.03 ms, restore+verify 733.42 ms (scan 690.74 ms), img 4194378 KiB, cache 100.0% (1048596/1048596p) | snap 4153.98 ms (stop), lazy restore-ready 19.11 ms, restore+verify 3856.96 ms (scan 3836.90 ms), data 4194397 KiB, cache 100.0% (1048618/1048618p), io_read 0 KiB |
exit=0
== snapshot-ext4 run 2 10:36:46Z loadavg 3.39 3.63 2.74
=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ===
host: linux/x86_64 (32 CPUs) | binary_version: v1 | mode: full-scan-verified | storage: ext4 (/) | workload: freestanding-static-elf (`probe snapshot-verify <pages>`) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap)

### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 4 MiB (1024 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 14.04 ms, restore-ready 31.28 ms, restore+verify 37.22 ms (scan 0.55 ms), img 4170 KiB, cache 100.0% (1044/1044p) | snap 8.04 ms (stop), lazy restore-ready 19.04 ms, restore+verify 23.85 ms (scan 3.94 ms), data 4155 KiB, cache 100.0% (1049/1049p), io_read 0 KiB |
| 256 MiB (65536 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 112.25 ms, restore-ready 35.69 ms, restore+verify 84.32 ms (scan 40.13 ms), img 262218 KiB, cache 100.0% (65556/65556p) | snap 174.56 ms (stop), lazy restore-ready 19.50 ms, restore+verify 270.48 ms (scan 249.91 ms), data 262205 KiB, cache 100.0% (65561/65561p), io_read 0 KiB |
| 1 GiB (262144 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 733.03 ms, restore-ready 57.24 ms, restore+verify 237.74 ms (scan 173.71 ms), img 1048650 KiB, cache 100.0% (262164/262164p) | snap 646.56 ms (stop), lazy restore-ready 19.11 ms, restore+verify 1010.20 ms (scan 990.16 ms), data 1048644 KiB, cache 100.0% (262174/262174p), io_read 0 KiB |
| 4 GiB (1048576 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 2660.32 ms, restore-ready 35.37 ms, restore+verify 749.77 ms (scan 707.83 ms), img 4194378 KiB, cache 100.0% (1048596/1048596p) | snap 4087.50 ms (stop), lazy restore-ready 19.17 ms, restore+verify 3881.97 ms (scan 3861.87 ms), data 4194397 KiB, cache 100.0% (1048618/1048618p), io_read 0 KiB |
exit=0
== snapshot-ext4 run 3 10:37:13Z loadavg 2.50 3.39 2.69
=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ===
host: linux/x86_64 (32 CPUs) | binary_version: v1 | mode: full-scan-verified | storage: ext4 (/) | workload: freestanding-static-elf (`probe snapshot-verify <pages>`) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap)

### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 4 MiB (1024 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 12.38 ms, restore-ready 34.07 ms, restore+verify 39.41 ms (scan 0.52 ms), img 4170 KiB, cache 100.0% (1044/1044p) | snap 7.98 ms (stop), lazy restore-ready 19.16 ms, restore+verify 23.71 ms (scan 3.83 ms), data 4155 KiB, cache 100.0% (1049/1049p), io_read 0 KiB |
| 256 MiB (65536 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 112.08 ms, restore-ready 33.34 ms, restore+verify 83.04 ms (scan 42.14 ms), img 262218 KiB, cache 100.0% (65556/65556p) | snap 174.85 ms (stop), lazy restore-ready 19.24 ms, restore+verify 253.86 ms (scan 233.69 ms), data 262205 KiB, cache 100.0% (65561/65561p), io_read 0 KiB |
| 1 GiB (262144 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 699.12 ms, restore-ready 37.69 ms, restore+verify 236.76 ms (scan 192.59 ms), img 1048650 KiB, cache 100.0% (262164/262164p) | snap 625.43 ms (stop), lazy restore-ready 19.06 ms, restore+verify 1043.88 ms (scan 1023.78 ms), data 1048644 KiB, cache 100.0% (262174/262174p), io_read 0 KiB |
| 4 GiB (1048576 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 2624.75 ms, restore-ready 37.70 ms, restore+verify 729.13 ms (scan 683.36 ms), img 4194378 KiB, cache 100.0% (1048596/1048596p) | snap 4149.92 ms (stop), lazy restore-ready 19.10 ms, restore+verify 3812.32 ms (scan 3792.22 ms), data 4194397 KiB, cache 100.0% (1048618/1048618p), io_read 0 KiB |
exit=0
== post-snapshot-ext4 loadavg 2.06 3.22 2.64

================ PART 3: 3-TRIAL MULTI-GIB SNAPSHOT/RESTORE (tmpfs /dev/shm) ================
== snapshot-tmpfs run 1 10:37:41Z loadavg 2.06 3.22 2.64
=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ===
host: linux/x86_64 (32 CPUs) | binary_version: v1 | mode: full-scan-verified | storage: tmpfs (/dev/shm) | workload: freestanding-static-elf (`probe snapshot-verify <pages>`) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap)

### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 4 MiB (1024 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 10.65 ms, restore-ready 30.11 ms, restore+verify 35.67 ms (scan 0.61 ms), img 4170 KiB, cache 100.0% (1044/1044p) | snap 8.46 ms (stop), lazy restore-ready 18.91 ms, restore+verify 23.73 ms (scan 4.26 ms), data 4155 KiB, cache 100.0% (1049/1049p), io_read 0 KiB |
| 256 MiB (65536 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 155.47 ms, restore-ready 32.65 ms, restore+verify 84.76 ms (scan 45.22 ms), img 262218 KiB, cache 100.0% (65556/65556p) | snap 209.28 ms (stop), lazy restore-ready 18.94 ms, restore+verify 299.02 ms (scan 279.34 ms), data 262205 KiB, cache 100.0% (65561/65561p), io_read 0 KiB |
| 1 GiB (262144 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 549.37 ms, restore-ready 34.01 ms, restore+verify 219.21 ms (scan 178.41 ms), img 1048650 KiB, cache 100.0% (262164/262164p) | snap 763.43 ms (stop), lazy restore-ready 19.40 ms, restore+verify 1094.72 ms (scan 1074.33 ms), data 1048644 KiB, cache 100.0% (262174/262174p), io_read 0 KiB |
| 4 GiB (1048576 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 3380.80 ms, restore-ready 32.95 ms, restore+verify 675.80 ms (scan 636.93 ms), img 4194378 KiB, cache 100.0% (1048596/1048596p) | snap 3603.16 ms (stop), lazy restore-ready 19.43 ms, restore+verify 4064.46 ms (scan 4044.15 ms), data 4194397 KiB, cache 100.0% (1048618/1048618p), io_read 0 KiB |
exit=0
== snapshot-tmpfs run 2 10:38:09Z loadavg 1.77 3.03 2.60
=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ===
host: linux/x86_64 (32 CPUs) | binary_version: v1 | mode: full-scan-verified | storage: tmpfs (/dev/shm) | workload: freestanding-static-elf (`probe snapshot-verify <pages>`) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap)

### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 4 MiB (1024 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 11.07 ms, restore-ready 32.81 ms, restore+verify 38.51 ms (scan 0.67 ms), img 4170 KiB, cache 100.0% (1044/1044p) | snap 10.09 ms (stop), lazy restore-ready 20.18 ms, restore+verify 26.86 ms (scan 5.79 ms), data 4155 KiB, cache 100.0% (1049/1049p), io_read 0 KiB |
| 256 MiB (65536 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 157.04 ms, restore-ready 31.25 ms, restore+verify 82.91 ms (scan 44.84 ms), img 262218 KiB, cache 100.0% (65556/65556p) | snap 198.25 ms (stop), lazy restore-ready 19.45 ms, restore+verify 290.41 ms (scan 270.14 ms), data 262205 KiB, cache 100.0% (65561/65561p), io_read 0 KiB |
| 1 GiB (262144 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 542.10 ms, restore-ready 33.26 ms, restore+verify 231.85 ms (scan 190.18 ms), img 1048650 KiB, cache 100.0% (262164/262164p) | snap 751.91 ms (stop), lazy restore-ready 18.97 ms, restore+verify 1088.89 ms (scan 1069.10 ms), data 1048644 KiB, cache 100.0% (262174/262174p), io_read 0 KiB |
| 4 GiB (1048576 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 2714.77 ms, restore-ready 37.79 ms, restore+verify 781.49 ms (scan 734.60 ms), img 4194378 KiB, cache 100.0% (1048596/1048596p) | snap 3571.32 ms (stop), lazy restore-ready 19.53 ms, restore+verify 4188.47 ms (scan 4167.70 ms), data 4194397 KiB, cache 100.0% (1048618/1048618p), io_read 0 KiB |
exit=0
== snapshot-tmpfs run 3 10:38:37Z loadavg 2.36 3.06 2.62
=== rvisor 3-column snapshot scaling & multi-clone density scoreboard (S7) ===
host: linux/x86_64 (32 CPUs) | binary_version: v1 | mode: full-scan-verified | storage: tmpfs (/dev/shm) | workload: freestanding-static-elf (`probe snapshot-verify <pages>`) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap)

### Part A: Snapshot & Restore Scaling by Dirty Memory Size

| Dirty Size | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) |
|---|---|---|---|
| 4 MiB (1024 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 10.67 ms, restore-ready 32.86 ms, restore+verify 38.86 ms (scan 0.51 ms), img 4170 KiB, cache 100.0% (1044/1044p) | snap 8.51 ms (stop), lazy restore-ready 19.06 ms, restore+verify 24.37 ms (scan 4.46 ms), data 4155 KiB, cache 100.0% (1049/1049p), io_read 0 KiB |
| 256 MiB (65536 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 161.13 ms, restore-ready 36.19 ms, restore+verify 91.45 ms (scan 47.18 ms), img 262218 KiB, cache 100.0% (65556/65556p) | snap 241.03 ms (stop), lazy restore-ready 19.54 ms, restore+verify 295.55 ms (scan 275.15 ms), data 262205 KiB, cache 100.0% (65561/65561p), io_read 0 KiB |
| 1 GiB (262144 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 570.50 ms, restore-ready 36.13 ms, restore+verify 237.66 ms (scan 192.19 ms), img 1048650 KiB, cache 100.0% (262164/262164p) | snap 811.49 ms (stop), lazy restore-ready 19.38 ms, restore+verify 1181.39 ms (scan 1160.85 ms), data 1048644 KiB, cache 100.0% (262174/262174p), io_read 0 KiB |
| 4 GiB (1048576 pages) | (n/a: native host process has no sandbox snapshot) | ckpt 2640.01 ms, restore-ready 32.16 ms, restore+verify 737.88 ms (scan 694.12 ms), img 4194378 KiB, cache 100.0% (1048596/1048596p) | snap 3270.46 ms (stop), lazy restore-ready 19.48 ms, restore+verify 4063.29 ms (scan 4042.94 ms), data 4194397 KiB, cache 100.0% (1048618/1048618p), io_read 0 KiB |
exit=0
== post-snapshot-tmpfs loadavg 2.95 3.15 2.67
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

*Archived raw output (Verbatim raw output from 3 back-to-back trials (commit ec8e617d)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

Source of the benchmark: `c84fa316`. Measured warden: integrated tree `8e7ccc37fbec044044d789300bb130bd1803e417` (base `70d1e597`, shell `16adff54`, guest exec `b12c8e57`, image restore `730803d6`), rustc 1.100.0 optimized. The public commits listed above reconstruct this tree. The output includes all five trials and the proportional size of the single guest-RAM mapping when it can be uniquely identified. [Raw JSONL](idle_footprint/idle-x86_64.jsonl)

After building the warden with `cargo build --release -p rvisor-warden`, run from the checkout on a Linux KVM host with a writable cgroup v2 subtree, GCC with static libc, util-linux and e2fsprogs:

```sh
sudo python3 crates/rvisor-bench/idle_footprint/bench.py \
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
sudo timeout 160 python3 crates/rvisor-bench/idle_footprint/bench.py \
  --warden "$WARDEN" --runsc "$RUNSC" --firecracker "$FIRECRACKER" \
  --kernel "$VMLINUX" --serial-ready --counts 8 --runs 5
```

All eight guests in each cohort remained live through the last marker. Each process-launch interval starts before launching the runtime, and ends when the host reads the guest's readiness marker. The cohort rate divides eight by elapsed time from the first launch to the eighth marker, including work between launches. Test artifacts were prepared once, and the scored run followed a one-guest warm-up per runtime. Direct rvisor used the optimized combined warden at `775bfc2a` (the earlier tree with full-capture streaming `32a942a8` and KVM clock frequency lookup `0f34a5d4`). Runsc used systrap. Firecracker booted a fresh operating system with a serial console on nested KVM. There was no restored VM template in this test. These rates are at runtime boundaries and exclude API/scheduling work. [Raw launch samples](idle_footprint/boot-x86_64.jsonl)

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

*Archived raw output (Raw output from the 3 back-to-back invocations, verbatim except that the checkout's absolute path is replaced by `<checkout>` (commit d0fc0a83)) trimmed in Wave 2A (#2913); summary table above, full verbatim log retained in git history.*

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

*Archived raw output (Raw output of the five record invocations, verbatim except that the checkout's and the output directory's absolute paths are replaced by `<checkout>` and `<out>` (commit ef921c66)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of the before and after invocations, with the same replacements and `<checkout-with-2042>` for the second checkout (commits 406c6bbf and 0d571839)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw output (Output of the checks before the invocations at each of the five commits (lines of test binaries with nothing selected left out; click to expand)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of the two 16 GiB attempts that failed in the harness (commit 22749e04) and of the 16 GiB invocations (commit 963f0507), with the same replacements) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of the 40 GiB invocations: the one that failed in the harness (72714864), kept and dropped (3cb5fc3a), and the Warden-only kept one with its residency series (3cb5fc3a)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of the invocations with the full-check and Pss rows (commit 075b4730; its native column still printed a `source_pss_bytes` read after the checkpoint was released, removed in 498c1aa5)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of the last two 40 GiB invocations, Warden only, with the residency series of the kept one (commit c7a5646a)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw output (Raw output of the eleven invocations in the order they ran, verbatim except that build-progress lines are left out and absolute paths are replaced by `<checkout>`, `<out>`, `<bound>` and `<answer>`; after each failed invocation, the values of its row in the `--json` file) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of the six invocations of the second chain, in the order they ran, with the same omissions and replacements and `<abandon>` for the third warden's directory; then the output of its checks and of the warden's build) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of the four invocations of the third chain, in the order they ran, with the same omissions and replacements and `<fad319c8>` for the warden's directory; then the output of the checks and of the warden's build) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of the four invocations of the fourth chain, in the order they ran, with the same omissions and replacements and `<206c3414>` for the second warden's directory; then the output of the checks at `89535f56` and of that warden's build) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw output (Raw output of commands 1 to 6 in the order they ran, verbatim except that build-progress lines are left out and absolute paths are replaced by `<checkout>` and `<out>`) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of commands 7 to 10 in the order they ran, with the same omissions and replacements; then the output of the checks at `757ccee0`) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of commands 11 to 16 in the order they ran, with the same omissions and replacements; then the output of the checks at `57b02f70`) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

*Archived raw output (Raw output of commands 17 and 18 in the order they ran, with the same omissions and replacements; then the output of the checks at `9a10e54d`) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw output (Raw `report.py` output for the 27 runs (harness 3e7cc562, stack 849b0a24)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw output (Raw output: the status lines of the six grids) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw output (Raw output: the calibration, the grid's log, and `report.py` for the 27 runs (harness and stack 8cb92c5a)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw stdout block (96 lines) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

### Follow-up, 2026-12-02: with the reader no longer held at 4,096 frames no worker fenced in 26 steps; the base fenced in two of three

Three calibrated runs of the `res-100k` cell the same evening and a fixed-rate comparison after them, around the
scheduler change of #2430, which lets a worker's reader go on reading while that worker's session thread is behind.
On both heads of #2430 no worker fenced: 24 calibrated steps (six calibrations, eighteen `res-100k` steps) and two
steps at the script's fixed rate. On its base, run between and beside them, all eight workers fenced in the one
calibration and in one of two fixed-rate steps. The runs do not say the change raises the rate the cell holds, and
they leave one scheduler line of the first head unexplained.

- **Commits:** one source tree, the scheduler's changed files (`src/scheduler.rs`,
  `src/scheduler/tests/renewal_stall.rs`, and at the second head `src/wire.rs`; the crate's `AGENTS.md`, which also
  differs there, was left) swapped and the scheduler rebuilt for each run; the other
  five binaries are one build throughout. No run is a clean checkout of one commit.
- Everything but the scheduler: `main` at `e598f3d6` with `null_worker.rs` of #2413 at `322c2d13` (the fields of the
  follow-up above; #2413's two later commits, before its squash onto `main` as `b8a6b82e`, changed a test and this
  record).
- Run D: the scheduler of #2430's first head, `574567f9`. Its reader queues decoded frames up to 262,144 a worker
  and waits beyond that.
- Run E: the scheduler of `e598f3d6`, #2430's base: the reader waits at 4,096 queued frames.
- Run F: the scheduler of #2430's second head, `fd945ee5`. Its reader queues undecoded frames up to a share of
  bytes, 16 MiB a connection at the default connection limit, and waits beyond that; a frame larger than the share
  is admitted to an empty queue. This is the head that was approved and queued.
- Run G: the same cell without `--calibrate`, one repetition a leg, in the order F's scheduler, E's, E's, F's, the
  scheduler rebuilt before each leg (two binaries by SHA-256, the same one each time a side was rebuilt).
- **Command:** `cargo build --release -p rvisor -p rvisor-bench -p rvisor-infra-api -p rvisor-infra-scheduler -p
  rvisor-infra-data -p rvisor-worker` once, then `cargo build --release -p rvisor-infra-scheduler` after each swap.
  Runs D and F: three grids each, `bash crates/rvisor-bench/dashboard_load/grid.sh --calibrate target/release <out>
  3 res-100k`. Run E: one such grid. Run G: `bash crates/rvisor-bench/dashboard_load/grid.sh target/release <out> 1
  res-100k` a leg, which uses the script's fixed rate (100 writes a second for 55 s and 1,000 for 5, which is 175 a
  second over the window). A grid whose calibration exits 1 stops there. The table is computed from the driver's
  status lines, the workers' `self_fence` lines, `<out>/*.logs/rvisor-infra-scheduler.err` and the last record of
  each `<out>/*.jsonl`, all raw below.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, release; Python 3.12.3.
- **Machine:** the same as above (192 vCPUs, Intel Xeon 6975P-C, x86-64, Linux 7.0.0), shared. The 1-minute load
  average at the start of a step: 12.5 to 28.1 in run D, 27.8 in run E, 4.3 to 16.7 in run F, 4.5 to 6.6 in run G.
  Low-priority builds of the author's overlapped grids 2 and 3 of run D, run E, and the first half minute of run F's
  first grid.
- **Stack:** one API, one scheduler (one voter), eight null workers; lease 30,000 ms and fence margin 5,000 ms.
- **Scheduler peak RSS** is the scheduler process's `VmHWM` from `/proc/<pid>/status`, read every 2 s by a loop
  beside the driver. The loop is not committed, so that column is a claim. It recorded nothing before grid 2's
  second `res-100k` step of run D.

Every step, in order. "Reader lines" are the scheduler's line of #2394 (a renewal read after frames ahead of it had
waited for room), with the bound it names, the frames and the waits; "other" counts every other line on the
scheduler's standard error. A calibration's rate is the last rate held and the step that failed; another step's is
what was achieved of what was intended.

| run | step | rate | exit | workers that fenced | reader lines | other | scheduler peak RSS (a claim) |
|---|---|---|---:|---|---|---:|---:|
| D | grid 1, calibration | held 1,591.6/s; failed at 1,750/s | 0 | none | none | 0 | not sampled |
| D | grid 1, `res-100k` run 1 | 895.3/s of 895.3/s | 0 | none | none | 0 | not sampled |
| D | grid 1, `res-100k` run 2 | 895.3/s of 895.3/s | 0 | none | none | 0 | not sampled |
| D | grid 1, `res-100k` run 3 | 895.3/s of 895.3/s | 0 | none | none | 0 | not sampled |
| D | grid 2, calibration | held 1,675.0/s; failed at 1,750/s | 0 | none | 1, of 262144 frames: 581 frames, 8.4 s | 2 | not sampled |
| D | grid 2, `res-100k` run 1 | 942.2/s of 942.2/s | 0 | none | none | 0 | not sampled |
| D | grid 2, `res-100k` run 2 | 942.2/s of 942.2/s | 0 | none | none | 0 | 2,284 MiB |
| D | grid 2, `res-100k` run 3 | 942.2/s of 942.2/s | 0 | none | none | 1 | 2,330 MiB |
| D | grid 3, calibration | held 1,973.2/s; failed at 2,150/s | 0 | none | none | 1 | 253 MiB |
| D | grid 3, `res-100k` run 1 | 1,048.3/s of 1,109.9/s | 0 | none | none | 0 | 2,398 MiB |
| D | grid 3, `res-100k` run 2 | 1,098.8/s of 1,109.9/s | 0 | none | none | 1 | 2,511 MiB |
| D | grid 3, `res-100k` run 3 | 1,038.7/s of 1,109.9/s | 0 | none | none | 0 | 2,294 MiB |
| E | grid 1, calibration | held 1,845.0/s; failed at 2,100/s | 1 | 8 of 8 at 212,502 to 229,002 ms; `sent_frames` 63,536 to 99,913 | 32, of 4096 frames: 322 to 3,551 frames, 2.2 to 25.8 s | 0 | 173 MiB |
| F | grid 1, calibration | held 1,762.6/s; failed at 1,900/s | 0 | none | none | 0 | 128 MiB |
| F | grid 1, `res-100k` run 1 | 989.0/s of 991.5/s | 0 | none | none | 0 | 2,236 MiB |
| F | grid 1, `res-100k` run 2 | 991.5/s of 991.5/s | 0 | none | none | 0 | 2,219 MiB |
| F | grid 1, `res-100k` run 3 | 977.8/s of 991.5/s | 0 | none | none | 0 | 2,264 MiB |
| F | grid 2, calibration | held 1,720.8/s; failed at 1,900/s | 0 | none | none | 0 | 124 MiB |
| F | grid 2, `res-100k` run 1 | 968.0/s of 968.0/s | 0 | none | none | 0 | 2,255 MiB |
| F | grid 2, `res-100k` run 2 | 968.0/s of 968.0/s | 0 | none | none | 0 | 2,230 MiB |
| F | grid 2, `res-100k` run 3 | 968.0/s of 968.0/s | 0 | none | none | 0 | 2,260 MiB |
| F | grid 3, calibration | held 1,702.6/s; failed at 1,900/s | 0 | none | none | 0 | 125 MiB |
| F | grid 3, `res-100k` run 1 | 957.7/s of 957.7/s | 0 | none | none | 0 | 2,222 MiB |
| F | grid 3, `res-100k` run 2 | 957.7/s of 957.7/s | 0 | none | none | 0 | 2,236 MiB |
| F | grid 3, `res-100k` run 3 | 957.7/s of 957.7/s | 0 | none | none | 0 | 2,244 MiB |
| G | fixed rate, `fd945ee5`, leg 1 | 175.0/s of 175.0/s | 0 | none | none | 0 | 1,102 MiB |
| G | fixed rate, base, leg 1 | 175.0/s of 175.0/s | 0 | none | 8, of 4096 frames: 1,932 to 2,067 frames, 10.0 to 10.6 s | 0 | 959 MiB |
| G | fixed rate, base, leg 2 | 175.0/s of 175.0/s | 1 | 8 of 8 at 125,000 to 125,001 ms; `sent_frames` 95,344 to 95,858 | 32, of 4096 frames: 4,079 to 5,723 frames, 19.0 to 25.5 s | 0 | 1,076 MiB |
| G | fixed rate, `fd945ee5`, leg 2 | 175.0/s of 175.0/s | 0 | none | none | 0 | 1,117 MiB |

- **Run D** (`574567f9`): twelve steps, exit 0, no fence; no worker printed anything after its `join` line. Each
  calibration's failing step failed on the completion rule (achieved under 90 % of intended) with no failed write.
  The scheduler's six lines are five `slow wal batch` lines (102 to 172 ms) and one reader line, in grid 2's
  calibration: 581 frames had waited 8.4 s in all for room in a backlog the line calls full at 262,144 frames. The
  line carries no time; by the uncommitted watcher's stamp (a claim, as in the follow-up above) it was written about
  3 s before the driver saw the step end. No fence followed. That calibration seeded 10,000 jobs and then made
  155,101 churn writes in a measurement window of 177.5 s, 165,101 writes in all, in a step the driver timed at 186
  s; the workers of run C's calibrations above handed 34,259 to 84,081 frames each to a flush in steps of 73,241 to
  254,976 writes. The control lead's reading is that exit reports re-sent while their acks are late can fill it;
  these runs have no per-worker count for a step without a fence, so it is open.
- **Run E** (the base): the calibration exited 1 at 2,100/s with 2,455 failed writes, all eight workers fenced at
  212.5 to 229.0 s, and the reader line printed 32 times for a backlog of 4,096 frames. No `res-100k` step ran.
- **Run F** (`fd945ee5`): twelve steps, exit 0, no fence, and nothing at all on the scheduler's standard error. The
  calibrations held 1,702.6 to 1,762.6/s and failed at 1,900/s on the completion rule with no failed write.
- **Run G:** at the fixed rate the base printed eight reader lines and no fence in one leg, and fenced all eight
  workers at 125.0 s in the other, whose step exited 1 (the grid script itself exited 0). `fd945ee5` printed nothing
  and fenced nobody in either leg.

**What was observed, and how far it goes.** On this shared host no worker fenced in the 26 steps on the two heads of
#2430. On the base, all eight workers fenced in its only calibration and in one of its two fixed-rate steps. Runs A
to C above fenced in 12 of 15 steps, on earlier trees. Nothing is settled by this under this file's rules: every
tree here is a composite, the base ran three steps, the two heads have different readers, and the load differed
between runs. Relying on #2430 to keep this cell from fencing is an interim choice until a run at one commit of
`main` repeats it.

**What is open.**

- The one reader line of run D. Whether 262,144 frames were queued for one worker in a calibration is not
  established: the workers print `sent_frames` only on a fence or on a sampled renewal reply out of the ordinary,
  and none printed either. The line did not recur in run F's three calibrations, whose share holds fewer exit
  reports (115,704 by the figures in #2430), so its absence there is three calibrations and not a bound.
- The rate. Calibrations held 1,591.6 to 1,973.2/s in run D and 1,702.6 to 1,762.6/s in run F, and 1,845.0/s on the
  base before the step that fenced; runs A to C held 749.4 to 2,022.0/s. The spread within a side is wider than any
  gap between sides, on a shared host whose load differed between runs, so nothing here says the change moves the
  rate. Under #2430 the session thread still handles a worker's reports one at a time; these runs do not isolate its
  speed.
- Memory. At the fixed rate the base's two legs peaked at 959 and 1,076 MiB and `fd945ee5`'s at 1,102 and 1,117 MiB:
  the base's own legs differ by more than the gap between the sides, and its larger leg is the one that fenced and
  ran longer. The calibrated `res-100k` steps peaked at 2,219 to 2,511 MiB on both heads and the calibrations, which
  seed a tenth of the jobs, at 124 to 253 MiB, with no base step at a calibrated rate to set beside them. All of it
  from an uncommitted sampler.
- What the cell's failing steps measure about the dashboard's reads, which no run here separates from the
  scheduler's write path.
- A quiet host, and arm64.

Raw driver status lines, run D (`574567f9`):

```
### build exit=0 end 2026-12-02T22:32:11Z
### null worker unit tests start 2026-12-02T22:32:11Z
### fmt exit=0
### null worker tests exit=0
### own verification finished 2026-12-02T22:32:37Z
### grid 1 start 2026-12-02T22:32:37Z load=12.97 14.95 19.19
### calibrate start 22:32:37 load=12.97 14.95 19.19
calibrate: last_held_rate=1591.60/s (intended=1700.00/s)
failing_step: step=34 rate=1750.00/s reason=achieved_below_90pct (achieved=1433.80/s, succeeded=7169, failed=0)
### calibrate exit=0 end 22:35:42
### calibrate held_rate=1591.60/s
### res-100k.1 start 22:35:45 load=28.05 18.73 19.71
### res-100k.1 exit=0 end 22:38:01
### res-100k.2 start 22:38:02 load=15.76 17.68 19.22
### res-100k.2 exit=0 end 22:40:16
### res-100k.3 start 22:40:16 load=20.62 18.12 19.11
### res-100k.3 exit=0 end 22:42:29
### GRID DONE
### grid 1 exit=0 end 2026-12-02T22:42:30Z load=12.48 16.06 18.23
### grid 2 start 2026-12-02T22:42:30Z load=12.48 16.06 18.23
### calibrate start 22:42:30 load=12.48 16.06 18.23
calibrate: last_held_rate=1675.00/s (intended=1700.00/s)
failing_step: step=34 rate=1750.00/s reason=achieved_below_90pct (achieved=1479.80/s, succeeded=7399, failed=0)
### calibrate exit=0 end 22:45:36
### calibrate held_rate=1675.00/s
### res-100k.1 start 22:45:39 load=21.87 20.64 19.67
### res-100k.1 exit=0 end 22:47:55
### res-100k.2 start 22:47:55 load=14.86 18.69 19.11
### res-100k.2 exit=0 end 22:50:12
### res-100k.3 start 22:50:13 load=25.01 20.01 19.46
### res-100k.3 exit=0 end 22:52:29
### GRID DONE
### grid 2 exit=0 end 2026-12-02T22:52:29Z load=16.38 19.45 19.40
### grid 3 start 2026-12-02T22:52:29Z load=16.38 19.45 19.40
### calibrate start 22:52:29 load=16.38 19.45 19.40
calibrate: last_held_rate=1973.20/s (intended=2100.00/s)
failing_step: step=42 rate=2150.00/s reason=achieved_below_90pct (achieved=1864.00/s, succeeded=9320, failed=0)
### calibrate exit=0 end 22:56:14
### calibrate held_rate=1973.20/s
### res-100k.1 start 22:56:16 load=14.81 15.55 17.72
### res-100k.1 exit=0 end 22:58:32
### res-100k.2 start 22:58:32 load=17.13 15.60 17.40
### res-100k.2 exit=0 end 23:00:50
### res-100k.3 start 23:00:50 load=14.64 15.07 16.95
### res-100k.3 exit=0 end 23:03:05
### GRID DONE
### grid 3 exit=0 end 2026-12-02T23:03:05Z load=14.98 15.36 16.83
### done 2026-12-02T23:03:07Z
```

Scheduler standard error, run D (`574567f9`):

```
out-2/calibrate: rvisor-infra-log: shard 0 slow wal batch: 125 ms (records=21 ops=24 waiting=48)
out-2/calibrate: rvisor-infra-log: shard 0 slow wal batch: 107 ms (records=24 ops=28 waiting=45)
out-2/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 581 frames ahead of it waited 8.427241933s in all for room in its full session backlog of 262144 frames
out-2/res-100k.3: rvisor-infra-log: shard 0 slow wal batch: 107 ms (records=71 ops=49 waiting=16)
out-3/calibrate: rvisor-infra-log: shard 0 slow wal batch: 102 ms (records=25 ops=10 waiting=24)
out-3/res-100k.2: rvisor-infra-log: shard 0 slow wal batch: 172 ms (records=39 ops=39 waiting=26)
```

The last record of each step's `.jsonl`, run D (`574567f9`), cut to the fields the table uses:

```
out-1/calibrate: {"type": "complete", "window_s": 176.83354573091492, "seeded_count": 10000, "seed_failures": 0, "churn_intended_rate_per_s": 890.6681102219457, "churn_achieved_rate_per_s": 878.9621864876001, "churn_attempted_events": 155430, "churn_succeeded_events": 155430, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-1/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 895.275, "churn_achieved_rate_per_s": 895.2666666666667, "churn_attempted_events": 53716, "churn_succeeded_events": 53716, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-1/res-100k.2: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 895.275, "churn_achieved_rate_per_s": 895.2666666666667, "churn_attempted_events": 53716, "churn_succeeded_events": 53716, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-1/res-100k.3: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 895.275, "churn_achieved_rate_per_s": 895.2666666666667, "churn_attempted_events": 53716, "churn_succeeded_events": 53716, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-2/calibrate: {"type": "complete", "window_s": 177.47611073590815, "seeded_count": 10000, "seed_failures": 0, "churn_intended_rate_per_s": 887.4433823624103, "churn_achieved_rate_per_s": 873.9260701447123, "churn_attempted_events": 155101, "churn_succeeded_events": 155101, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-2/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 942.1875, "churn_achieved_rate_per_s": 942.1833333333333, "churn_attempted_events": 56531, "churn_succeeded_events": 56531, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-2/res-100k.2: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 942.1875, "churn_achieved_rate_per_s": 942.1833333333333, "churn_attempted_events": 56531, "churn_succeeded_events": 56531, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-2/res-100k.3: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 942.1875, "churn_achieved_rate_per_s": 942.1833333333333, "churn_attempted_events": 56531, "churn_succeeded_events": 56531, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-3/calibrate: {"type": "complete", "window_s": 217.14422697690316, "seeded_count": 10000, "seed_failures": 0, "churn_intended_rate_per_s": 1089.1378660744024, "churn_achieved_rate_per_s": 1068.1794456578925, "churn_attempted_events": 231949, "churn_succeeded_events": 231949, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-3/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 1109.925, "churn_achieved_rate_per_s": 1048.3333333333333, "churn_attempted_events": 62900, "churn_succeeded_events": 62900, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-3/res-100k.2: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 1109.925, "churn_achieved_rate_per_s": 1098.8, "churn_attempted_events": 65928, "churn_succeeded_events": 65928, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-3/res-100k.3: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 1109.925, "churn_achieved_rate_per_s": 1038.7166666666667, "churn_attempted_events": 62323, "churn_succeeded_events": 62323, "churn_failed_events": 0, "cleanup_all_terminated": true}
```

Raw driver status lines, run E (the base):

```
### build exit=0 end 2026-12-02T23:03:24Z
### grid 1 start 2026-12-02T23:03:24Z load=27.76 18.31 17.77
### calibrate start 23:03:25 load=27.76 18.31 17.77
calibrate: last_held_rate=1845.00/s (intended=2050.00/s)
failing_step: step=41 rate=2100.00/s reason=write_failed_and_achieved_below_90pct (achieved=1285.80/s, succeeded=6429, failed=2455)
### calibrate exit=1 end 23:07:32
### calibrate failed (exit=1)
### grid 1 exit=1 end 2026-12-02T23:07:32Z load=13.38 15.38 16.65
### source put back: same
### done 2026-12-02T23:07:34Z
```

Raw fence lines, run E (the base) (`<out>/<step>: line`):

```
out-1/calibrate: null-worker 3: t_ms=225002 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=892 inbound_wait_ms=0 inbound_backlog=0 sent_frames=88049
out-1/calibrate: null-worker 8: t_ms=212502 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1209 inbound_wait_ms=0 inbound_backlog=0 sent_frames=64513
out-1/calibrate: null-worker 5: t_ms=212502 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1199 inbound_wait_ms=0 inbound_backlog=0 sent_frames=64381
out-1/calibrate: null-worker 4: t_ms=212502 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1199 inbound_wait_ms=0 inbound_backlog=1 sent_frames=64892
out-1/calibrate: null-worker 7: t_ms=229002 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=9 last_renew_ago_ms=1437 dropped_jobs=708 inbound_wait_ms=0 inbound_backlog=0 sent_frames=99913
out-1/calibrate: null-worker 2: t_ms=225002 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=897 inbound_wait_ms=0 inbound_backlog=0 sent_frames=89589
out-1/calibrate: null-worker 1: t_ms=212502 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1221 inbound_wait_ms=0 inbound_backlog=0 sent_frames=63536
out-1/calibrate: null-worker 6: t_ms=212502 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=1205 inbound_wait_ms=0 inbound_backlog=0 sent_frames=65158
```

Scheduler standard error, run E (the base):

```
out-1/calibrate: rvisor-infra-scheduler: worker 2: a lease renewal was read after 322 frames ahead of it waited 2.214195331s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 737 frames ahead of it waited 5.406284597s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 2592 frames ahead of it waited 20.143680444s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 2519 frames ahead of it waited 19.954774273s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 1643 frames ahead of it waited 13.14143762s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 2986 frames ahead of it waited 22.674958014s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 3389 frames ahead of it waited 24.906218394s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 3551 frames ahead of it waited 25.816496286s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1261 frames ahead of it waited 5.873781453s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 1268 frames ahead of it waited 6.007851614s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 7: a lease renewal was read after 1281 frames ahead of it waited 5.920284407s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1288 frames ahead of it waited 6.095563139s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 1315 frames ahead of it waited 5.932377767s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1196 frames ahead of it waited 5.514442892s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1397 frames ahead of it waited 6.437347607s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1163 frames ahead of it waited 4.949750526s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 1573 frames ahead of it waited 7.183174434s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 1363 frames ahead of it waited 5.875949955s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1298 frames ahead of it waited 5.434517848s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1383 frames ahead of it waited 5.375655355s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1523 frames ahead of it waited 6.228699742s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 1600 frames ahead of it waited 6.224337883s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 1496 frames ahead of it waited 5.776396668s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1567 frames ahead of it waited 5.912709808s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 975 frames ahead of it waited 3.391832732s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1394 frames ahead of it waited 4.943383965s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 1533 frames ahead of it waited 5.556344852s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 6: a lease renewal was read after 1519 frames ahead of it waited 5.314723025s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 4: a lease renewal was read after 1875 frames ahead of it waited 7.108629718s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 1: a lease renewal was read after 1599 frames ahead of it waited 5.658596846s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1972 frames ahead of it waited 7.611105153s in all for room in its full session backlog of 4096 frames
out-1/calibrate: rvisor-infra-scheduler: worker 8: a lease renewal was read after 1489 frames ahead of it waited 5.030928558s in all for room in its full session backlog of 4096 frames
```

The last record of each step's `.jsonl`, run E (the base), cut to the fields the table uses:

```
out-1/calibrate: {"type": "complete", "window_s": 212.5034173100721, "seeded_count": 10000, "seed_failures": 0, "churn_intended_rate_per_s": 1062.3358572657646, "churn_achieved_rate_per_s": 1027.1599523574077, "churn_attempted_events": 220730, "churn_succeeded_events": 218275, "churn_failed_events": 2455, "cleanup_all_terminated": false}
```

Raw driver status lines, runs F and G (`fd945ee5`, then the fixed-rate legs):

*Archived raw stdout block (70 lines) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

Raw fence lines, runs F and G (`fd945ee5`, then the fixed-rate legs) (`<out>/<step>: line`):

```
fixed-base-2/res-100k.1: null-worker 1: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3459 inbound_wait_ms=0 inbound_backlog=0 sent_frames=95575
fixed-base-2/res-100k.1: null-worker 8: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3500 inbound_wait_ms=0 inbound_backlog=0 sent_frames=95344
fixed-base-2/res-100k.1: null-worker 4: t_ms=125001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3482 inbound_wait_ms=0 inbound_backlog=0 sent_frames=95794
fixed-base-2/res-100k.1: null-worker 5: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3444 inbound_wait_ms=0 inbound_backlog=0 sent_frames=95858
fixed-base-2/res-100k.1: null-worker 2: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3447 inbound_wait_ms=0 inbound_backlog=0 sent_frames=95628
fixed-base-2/res-100k.1: null-worker 6: t_ms=125001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3432 inbound_wait_ms=0 inbound_backlog=0 sent_frames=95559
fixed-base-2/res-100k.1: null-worker 3: t_ms=125000 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3489 inbound_wait_ms=0 inbound_backlog=0 sent_frames=95503
fixed-base-2/res-100k.1: null-worker 7: t_ms=125001 self_fence cause=lease_expired grant_age_ms=25000 pending_renewals=7 last_renew_ago_ms=499 dropped_jobs=3518 inbound_wait_ms=0 inbound_backlog=0 sent_frames=95358
```

Scheduler standard error, runs F and G (`fd945ee5`, then the fixed-rate legs):

```
fixed-base-1/res-100k.1: rvisor-infra-scheduler: worker 2: a lease renewal was read after 1932 frames ahead of it waited 10.000234314s in all for room in its full session backlog of 4096 frames
fixed-base-1/res-100k.1: rvisor-infra-scheduler: worker 5: a lease renewal was read after 1939 frames ahead of it waited 10.171349201s in all for room in its full session backlog of 4096 frames
fixed-base-1/res-100k.1: rvisor-infra-scheduler: worker 4: a lease renewal was read after 2022 frames ahead of it waited 10.379388908s in all for room in its full session backlog of 4096 frames
fixed-base-1/res-100k.1: rvisor-infra-scheduler: worker 1: a lease renewal was read after 2014 frames ahead of it waited 10.398211109s in all for room in its full session backlog of 4096 frames
fixed-base-1/res-100k.1: rvisor-infra-scheduler: worker 8: a lease renewal was read after 2005 frames ahead of it waited 10.478876932s in all for room in its full session backlog of 4096 frames
fixed-base-1/res-100k.1: rvisor-infra-scheduler: worker 7: a lease renewal was read after 2035 frames ahead of it waited 10.515650471s in all for room in its full session backlog of 4096 frames
fixed-base-1/res-100k.1: rvisor-infra-scheduler: worker 6: a lease renewal was read after 2021 frames ahead of it waited 10.546561383s in all for room in its full session backlog of 4096 frames
fixed-base-1/res-100k.1: rvisor-infra-scheduler: worker 3: a lease renewal was read after 2067 frames ahead of it waited 10.588134965s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 2: a lease renewal was read after 4079 frames ahead of it waited 20.685269136s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 1: a lease renewal was read after 4110 frames ahead of it waited 20.715719792s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 6: a lease renewal was read after 4097 frames ahead of it waited 20.808905715s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 5: a lease renewal was read after 4193 frames ahead of it waited 20.99999872s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 7: a lease renewal was read after 4101 frames ahead of it waited 21.114186302s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 3: a lease renewal was read after 4169 frames ahead of it waited 21.29397189s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 8: a lease renewal was read after 4141 frames ahead of it waited 21.490606544s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 4: a lease renewal was read after 4243 frames ahead of it waited 21.923073409s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 7: a lease renewal was read after 4277 frames ahead of it waited 21.309013289s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 3: a lease renewal was read after 4313 frames ahead of it waited 21.567174104s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 1: a lease renewal was read after 4555 frames ahead of it waited 22.546822436s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 6: a lease renewal was read after 4464 frames ahead of it waited 22.26909732s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 5: a lease renewal was read after 4452 frames ahead of it waited 22.385598771s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 2: a lease renewal was read after 4586 frames ahead of it waited 22.957130554s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 4: a lease renewal was read after 4323 frames ahead of it waited 21.666905769s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 8: a lease renewal was read after 4508 frames ahead of it waited 22.904376252s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 7: a lease renewal was read after 4532 frames ahead of it waited 19.589748868s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 3: a lease renewal was read after 4909 frames ahead of it waited 20.795085022s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 2: a lease renewal was read after 4742 frames ahead of it waited 20.134279712s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 6: a lease renewal was read after 4909 frames ahead of it waited 20.760254243s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 1: a lease renewal was read after 4998 frames ahead of it waited 21.311168889s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 4: a lease renewal was read after 4944 frames ahead of it waited 21.028351569s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 8: a lease renewal was read after 4884 frames ahead of it waited 20.906206717s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 5: a lease renewal was read after 5163 frames ahead of it waited 22.608050141s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 2: a lease renewal was read after 4976 frames ahead of it waited 18.975393025s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 3: a lease renewal was read after 4903 frames ahead of it waited 19.880290302s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 7: a lease renewal was read after 5200 frames ahead of it waited 21.063400145s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 1: a lease renewal was read after 5155 frames ahead of it waited 21.784649518s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 5: a lease renewal was read after 4826 frames ahead of it waited 20.409587206s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 4: a lease renewal was read after 5516 frames ahead of it waited 23.027494384s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 8: a lease renewal was read after 5309 frames ahead of it waited 22.795134214s in all for room in its full session backlog of 4096 frames
fixed-base-2/res-100k.1: rvisor-infra-scheduler: worker 6: a lease renewal was read after 5723 frames ahead of it waited 25.539734401s in all for room in its full session backlog of 4096 frames
```

The last record of each step's `.jsonl`, runs F and G (`fd945ee5`, then the fixed-rate legs), cut to the fields the table uses:

```
fixed-base-1/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 175.0, "churn_achieved_rate_per_s": 175.0, "churn_attempted_events": 10500, "churn_succeeded_events": 10500, "churn_failed_events": 0, "cleanup_all_terminated": true}
fixed-base-2/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 175.0, "churn_achieved_rate_per_s": 175.0, "churn_attempted_events": 10500, "churn_succeeded_events": 10500, "churn_failed_events": 0, "cleanup_all_terminated": false}
fixed-fix-1/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 175.0, "churn_achieved_rate_per_s": 175.0, "churn_attempted_events": 10500, "churn_succeeded_events": 10500, "churn_failed_events": 0, "cleanup_all_terminated": true}
fixed-fix-2/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 175.0, "churn_achieved_rate_per_s": 175.0, "churn_attempted_events": 10500, "churn_succeeded_events": 10500, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-1/calibrate: {"type": "complete", "window_s": 191.0740042119287, "seeded_count": 10000, "seed_failures": 0, "churn_intended_rate_per_s": 969.5196411675707, "churn_achieved_rate_per_s": 957.4771866772787, "churn_attempted_events": 182949, "churn_succeeded_events": 182949, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-1/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 991.4625, "churn_achieved_rate_per_s": 989.0333333333333, "churn_attempted_events": 59342, "churn_succeeded_events": 59342, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-1/res-100k.2: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 991.4625, "churn_achieved_rate_per_s": 991.45, "churn_attempted_events": 59487, "churn_succeeded_events": 59487, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-1/res-100k.3: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 991.4625, "churn_achieved_rate_per_s": 977.7666666666667, "churn_attempted_events": 58666, "churn_succeeded_events": 58666, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-2/calibrate: {"type": "complete", "window_s": 190.99230189598165, "seeded_count": 10000, "seed_failures": 0, "churn_intended_rate_per_s": 969.9343803966035, "churn_achieved_rate_per_s": 956.6825373910228, "churn_attempted_events": 182719, "churn_succeeded_events": 182719, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-2/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 967.95, "churn_achieved_rate_per_s": 967.95, "churn_attempted_events": 58077, "churn_succeeded_events": 58077, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-2/res-100k.2: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 967.95, "churn_achieved_rate_per_s": 967.95, "churn_attempted_events": 58077, "churn_succeeded_events": 58077, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-2/res-100k.3: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 967.95, "churn_achieved_rate_per_s": 967.95, "churn_attempted_events": 58077, "churn_succeeded_events": 58077, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-3/calibrate: {"type": "complete", "window_s": 190.9527776071336, "seeded_count": 10000, "seed_failures": 0, "churn_intended_rate_per_s": 970.1351418994988, "churn_achieved_rate_per_s": 955.5294365782696, "churn_attempted_events": 182461, "churn_succeeded_events": 182461, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-3/res-100k.1: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 957.7125, "churn_achieved_rate_per_s": 957.7, "churn_attempted_events": 57462, "churn_succeeded_events": 57462, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-3/res-100k.2: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 957.7125, "churn_achieved_rate_per_s": 957.7166666666667, "churn_attempted_events": 57463, "churn_succeeded_events": 57463, "churn_failed_events": 0, "cleanup_all_terminated": true}
out-3/res-100k.3: {"type": "complete", "window_s": 60.0, "seeded_count": 100000, "seed_failures": 0, "churn_intended_rate_per_s": 957.7125, "churn_achieved_rate_per_s": 957.7166666666667, "churn_attempted_events": 57463, "churn_succeeded_events": 57463, "churn_failed_events": 0, "cleanup_all_terminated": true}
```

### Follow-up, 2026-12-03: frame totals from workers that did not fence; in `res-100k` three frames in four are exit reports sent again

One calibrated grid of the `res-100k` cell on `main` with #2430, with null workers that print what they sent when
the grid ends a step. No worker fenced and every step exited 0. "Frames" here are the frames a worker hands to a
control-plane flush after its join, a flush that fails included; replies sent straight to RPC peers are not in the
count. In the calibration 1.5% of them were exit reports sent again; in each of the three `res-100k` steps it was 72
to 74%, about eight re-sends for each exit, and at the end of a step the workers had handled acknowledgements for
at most 54.9 to 60.6% of the exits. Nothing is decided from this run; it is the count the scheduler's change to how
it takes exit reports (#2198) will be compared against.

- **Commit:** `c1cae6ae`, the first commit of the pull request that adds this section: `main` at `c576dee5`, which
  has #2430 as `ab0d0547`, plus the null worker's totals (the `frames` line, `sent_frames` on the exit line, and
  SIGTERM from `rvisor local up` to its null workers before it kills them). Nothing else differs from `main`.
- **Command:** `cargo build --release -p rvisor -p rvisor-bench -p rvisor-infra-api -p rvisor-infra-scheduler -p
  rvisor-infra-data -p rvisor-worker`, then `bash crates/rvisor-bench/dashboard_load/grid.sh --calibrate
  target/release <out> 3 res-100k`. The table is computed from the driver's status lines, each worker's exit and
  `frames` lines in `<out>/<step>.logs/rvisor-bench-null-worker-*.err`, `<out>/<step>.logs/rvisor-infra-scheduler.err`
  and the last record of each `<out>/<step>.jsonl`. The driver's lines, the workers' exit and `frames` lines and the
  completion fields are raw below. The two zero columns are read from the full logs and have no raw lines to show:
  no worker's log has a `self_fence` line, and the scheduler's stderr file is empty in every step.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, release; Python 3.12.3.
- **Machine:** the same as above (192 vCPUs, Intel Xeon 6975P-C, x86-64, Linux 7.0.0), shared. The 1-minute load
  average at the start of each step is in the table; the author's release build had ended as the calibration
  started, and other users' work ran throughout.
- **Stack:** one API, one scheduler (one voter), eight null workers; lease 30,000 ms and fence margin 5,000 ms. A
  null worker sends an exit report again every second until it is acknowledged (its default).

Sums over the eight workers of a step:

| step | rate | exit | workers fenced | scheduler stderr lines | frames sent | renewals | first exits | exits sent again | per first exit | share of frames | exit acks handled | `sent_frames` a worker | load at start |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|
| calibration | held 1,690.2/s, failed at 1,850/s | 0 | 0 | 0 | 295,260 | 120 | 96,887 | 4,479 | 0.05 | 1.5% | 91,440 | 36,397 to 37,340 | 17.29 |
| `res-100k` 1 | 950.7 of 950.7/s | 0 | 0 | 0 | 1,415,199 | 80 | 128,522 | 1,029,553 | 8.01 | 72.7% | 73,983 | 176,032 to 177,567 | 10.83 |
| `res-100k` 2 | 950.7 of 950.7/s | 0 | 0 | 0 | 1,463,391 | 80 | 128,522 | 1,077,745 | 8.39 | 73.6% | 70,542 | 181,149 to 184,054 | 8.48 |
| `res-100k` 3 | 950.7 of 950.7/s | 0 | 0 | 0 | 1,402,146 | 88 | 128,522 | 1,016,492 | 7.91 | 72.5% | 77,807 | 173,870 to 176,314 | 8.94 |

In every worker the six kinds of frame add up to `sent_frames`, and admits, readies and first exits are equal in
every step, in every worker. "Exit acks handled" counts acknowledgement frames, duplicates included, so it bounds
the exits whose acknowledgement a worker has handled from above: at most 57.6%, 54.9% and 60.6% of the first exits
in the three `res-100k` steps (94.4% in the calibration), which leaves at least 54,539, 57,980 and 50,715 of the
128,522 (42.4%, 45.1% and 39.4%) with none handled. An acknowledgement that was sent and not yet read counts as not
handled.

**What the totals cover, and what they do not show.** A worker prints its totals once, at the end of the step, so
they span the seed, the measurement window and the cleanup. In a `res-100k` step 28,522 terminations are the churn's,
requested inside the 60 s window, and the other 100,000 are the cleanup's, requested after it as fast as the harness
issues them; the record does not time a worker's exits against the window. The run does not say in which phase the
re-sends were sent. The calibration's ramp carried about the same exit rate on average as the
`res-100k` window (about 470 a second) with 0.05 re-sends an exit, but it held 10,000 live jobs where `res-100k`
holds 100,000, so the two are not a comparison of one thing. What the run shows is that at the end of a `res-100k`
step at least 39.4% of the exits have no acknowledgement that a worker has handled, and that over a step the workers
hand over more re-sent exit reports than all other frames together. The counters are the workers': they do not say
where between a worker's flush and its handling of the acknowledgement the time goes, in which phase, or what the
re-sends cost. All three steps achieved their intended rate with no failed write.

**Open.** The split of the re-sends between the window and the cleanup, which needs a totals line at an interval.
Whether the scheduler's memory in this cell (the peak RSS of the section above) is these queued re-sends. One run
on a shared host: the counts of jobs are fixed by the workload, the counts of re-sends are not, and their spread
over three steps is the only repeat here.

Raw driver status lines (the `grid start` and `grid exit` lines are the wrapper's around the command):

```text
### grid start 2026-12-03T03:09:10Z load=17.29 11.99 9.92
### calibrate start 03:09:10 load=17.29 11.99 9.92
calibrate: last_held_rate=1690.20/s (intended=1800.00/s)
failing_step: step=36 rate=1850.00/s reason=achieved_below_90pct (achieved=1658.60/s, succeeded=8293, failed=0)
failing_step per-second series:
sec  c_sent    c_ok  c_fail  t_sent    t_ok  t_fail  in_flt  backlog
  0     806     796       0     806     799       0      17      238
  1     817     817       0     816     815       0      18      455
  2     838     835       0     838     834       0      25      629
  3     822     829       0     823     829       0      12      834
  4     869     870       0     868     869       0      10      947
  5       0       5       0       0       5       0       0      947
### calibrate exit=0 end 03:12:24
### calibrate held_rate=1690.20/s
### res-100k.1 start 03:12:25 load=10.83 10.98 9.89
### res-100k.1 exit=0 end 03:14:39
### res-100k.2 start 03:14:40 load=8.48 9.82 9.59
### res-100k.2 exit=0 end 03:16:54
### res-100k.3 start 03:16:55 load=8.94 9.40 9.45
### res-100k.3 exit=0 end 03:19:13
### GRID DONE
### grid exit=0 end 2026-12-03T03:19:13Z load=12.49 10.67 9.92
```

Raw worker lines and the fields of each step's completion record used above (`<step>: line`):

*Archived raw stdout block (70 lines) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

### Follow-up, 2026-12-03: four-leg ABBA comparison of #2488 (batched exits) on `res-100k`

A paired four-leg ABBA sitting (`base-1`, `change-1`, `change-2`, `base-2`, `2026-12-03T19:27:18Z` to `20:08:48Z`)
comparing `main` before #2488 against #2488's approved head (`a63ae745`, since merged to `main` as `d90ed3a5`),
measuring the exit re-send storm and self-fences tracked in #2198.

- **Commits:**
  - `base`: `origin/main` at `c9cdd550` (`c9cdd550b0ac3cd0c52645ce0a9494009abc9783`).
  - `change`: `c9cdd550` merged with #2488 head `a63ae745` (`a63ae745ebe3521e11acdc0983725179012cd82e`, local merge
    commit `fe73b7f5`; #2488 merged to `main` as `d90ed3a5`).
  - Both trees use the same `grid.sh`, `load.py`, `report.py`, and `null_worker.rs` frame/fence diagnostics.
- **Build & command:** built once per tree before any timed leg via
  `cargo build --release -p rvisor -p rvisor-bench -p rvisor-infra-api -p rvisor-infra-scheduler -p rvisor-infra-data -p rvisor-worker`
  and copied the six binaries out; deleted the build directories before running the timed sitting. Each leg then ran
  `bash crates/rvisor-bench/dashboard_load/grid.sh --calibrate <bins> <out> 3 res-100k` sequentially back to back.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`; Python 3.12.3.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78.5 GiB RAM (`MemTotal: 82,357,372 kB`), Ubuntu
  24.04 under WSL2 (`Linux 6.18.58.1`), shared host. The 1-minute load average at step starts ranged from `9.00` to
  `27.96` (`29.09` at a leg boundary); no devex builds ran during the four timed legs.
- **Diagnostics integrity:** across all 128 worker logs (`16 steps × 8 workers`), `dropped_lines=0` and all six
  `renewal_*` error counters were `0`; in every step `renewals + admits + readies + exits_first + exits_resent + other
  == sent_frames` held exactly.

Every step, in execution order. Frame counts are summed across the 8 null workers from each worker's exit summary lines
(`frames ...` and `exit ... sent_frames=...`).

| leg / step | load (1m) | exit | held rate; failing step | cleanup left / created | workers fenced | `exits_first` | `exits_resent` | resent / 1st | % of sent | `exit_acks` |
|---|---:|---:|---|---:|---|---:|---:|---:|---:|---:|
| `base-1` / `calibrate` | 13.39 | 0 | 999.2/s; at 1,050: 0 failed, 936.6/s completed | 0 / 38,580 | 0 of 8 | 38,580 | 67 | 0.00 | 0.1% | 36,970 |
| `base-1` / `res-100k.1` | 9.76 | 0 | | 0 / 116,859 | 0 of 8 | 116,859 | 855,623 | 7.32 | 70.9% | 93,704 |
| `base-1` / `res-100k.2` | 13.32 | 0 | | 0 / 116,861 | 0 of 8 | 116,861 | 789,668 | 6.76 | 69.2% | 122,163 |
| `base-1` / `res-100k.3` | 12.67 | 1 | | 1,577 / 116,669 | 8 of 8 | 115,092 | 1,328,314 | 11.54 | 79.2% | 275,860 |
| `change-1` / `calibrate` | 27.96 | 0 | 1,929.4/s; at 2,150: 0 failed, 1,529.4/s completed | 0 / 126,016 | 0 of 8 | 126,016 | 0 | 0.00 | 0.0% | 126,016 |
| `change-1` / `res-100k.1` | 15.31 | 0 | | 0 / 126,204 | 0 of 8 | 126,204 | 0 | 0.00 | 0.0% | 126,204 |
| `change-1` / `res-100k.2` | 22.14 | 0 | | 0 / 130,257 | 0 of 8 | 130,257 | 0 | 0.00 | 0.0% | 130,257 |
| `change-1` / `res-100k.3` | 13.35 | 0 | | 0 / 127,606 | 0 of 8 | 127,606 | 0 | 0.00 | 0.0% | 127,606 |
| `change-2` / `calibrate` | 13.43 | 0 | 1,720.0/s; at 1,800: 0 failed, 1,470.6/s completed | 0 / 91,467 | 0 of 8 | 91,467 | 12 | 0.00 | 0.0% | 91,479 |
| `change-2` / `res-100k.1` | 23.60 | 0 | | 0 / 129,025 | 0 of 8 | 129,025 | 194 | 0.00 | 0.1% | 129,219 |
| `change-2` / `res-100k.2` | 11.70 | 0 | | 0 / 129,025 | 0 of 8 | 129,025 | 61 | 0.00 | 0.0% | 129,086 |
| `change-2` / `res-100k.3` | 9.00 | 0 | | 0 / 129,025 | 0 of 8 | 129,025 | 1,055 | 0.01 | 0.3% | 130,080 |
| `base-2` / `calibrate` | 10.30 | 0 | 2,032.6/s; at 2,100: 0 failed, 1,853.8/s completed | 0 / 121,566 | 0 of 8 | 121,566 | 0 | 0.00 | 0.0% | 119,121 |
| `base-2` / `res-100k.1` | 15.38 | 0 | | 0 / 118,922 | 0 of 8 | 118,922 | 1,153,256 | 9.70 | 76.4% | 83,241 |
| `base-2` / `res-100k.2` | 27.34 | 0 | | 0 / 134,300 | 0 of 8 | 134,300 | 738,298 | 5.50 | 64.7% | 136,921 |
| `base-2` / `res-100k.3` | 13.16 | 0 | | 0 / 126,053 | 0 of 8 | 126,053 | 806,352 | 6.40 | 68.1% | 123,379 |

In `base-1/res-100k.3`, the 1,577 uncleaned sandboxes failed with 1,513 `409 stale_term` (from second 122) and 64
`502 worker_unreachable` (from second 117); workers logged 4,730 `SelfFenced` and 1 `LeaseExpired` terminate refusals.
All other 15 steps had 0 viewer, churn, and cleanup errors and 0 refusals. In `rvisor-infra-scheduler.err`, the
batched `slow log write append_exits:` line appeared in `change-1/res-100k.2` (3 times) and `change-2/res-100k.{2,3}`
(1 and 2 times), confirming #2488's batched exit path ran under 100k cleanup load.

**What is decided from it**

- **Decided: #2488 eliminates the `res-100k` exit re-send storm (6/6 vs 6/6, non-overlapping by 2–3+ orders of
  magnitude).** Every `base` `res-100k` run sent `738,298` to `1,328,314` re-sent exits (`5.50` to `11.54` per first
  exit; `64.7%` to `79.2%` of all worker frames), and `exit_acks` fell far behind total exits sent (below `exits_first`
  in 3 of 6 runs). Every `change` `res-100k` run sent `0` to `1,055` re-sent exits (`0` in all 3 runs of `change-1`;
  `0.00` to `0.01` per first exit, `0.0%` to `0.3%` of sent frames), and `exit_acks == exits_first + exits_resent`
  held exactly in all 8 steps of both `change` legs.
- **Observed: `base` reproduced the 8/8 worker self-fence failure in `base-1/res-100k.3` even at the lower churn rate
  (`562.0/s`), whereas `change` had 0/8 fences in all 6 `res-100k` runs (at `967.5/s` and `1,085.3/s` intended churn).**
  Because 5 of 6 `base` runs exited 0 without fencing on this 32-thread WSL2 host, the fence incidence alone is 1/6 vs
  0/6 here; the underlying re-send storm and ack deficit are 6/6 vs 0/6.
- **Undecided on this shared host: calibrated held rate.** `base` held `999.2/s` (`base-1`) and `2,032.6/s` (`base-2`),
  bracketing `change`'s `1,929.4/s` (`change-1`) and `1,720.0/s` (`change-2`). The shared-host spread is wider than
  any gap.
- **Not measured here:** real workers (`rvisor-worker`), bare-metal or multi-machine Linux, arm64, or an idle host.

*Archived raw output (Raw output: status lines of the four ABBA legs (2026-12-03)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

<details>
<summary>Raw output: every `self_fence` line of the four ABBA legs (2026-12-03, click to expand)</summary>

```text
=== base-1, res-100k run 3 ===
null-worker 1: t_ms=165590 self_fence cause=lease_expired grant_age_ms=28086 pending_renewals=1 last_renew_ago_ms=8307 dropped_jobs=175 inbound_wait_ms=21042 inbound_backlog=17173 sent_frames=208955
null-worker 2: t_ms=166339 self_fence cause=lease_expired grant_age_ms=28838 pending_renewals=1 last_renew_ago_ms=7910 dropped_jobs=204 inbound_wait_ms=21857 inbound_backlog=17919 sent_frames=208087
null-worker 3: t_ms=167290 self_fence cause=lease_expired grant_age_ms=29786 pending_renewals=1 last_renew_ago_ms=8298 dropped_jobs=187 inbound_wait_ms=22691 inbound_backlog=18964 sent_frames=210693
null-worker 5: t_ms=164727 self_fence cause=lease_expired grant_age_ms=27224 pending_renewals=1 last_renew_ago_ms=10323 dropped_jobs=236 inbound_wait_ms=10090 inbound_backlog=6487 sent_frames=206212
null-worker 4: t_ms=166135 self_fence cause=lease_expired grant_age_ms=28628 pending_renewals=1 last_renew_ago_ms=6613 dropped_jobs=197 inbound_wait_ms=21088 inbound_backlog=17100 sent_frames=209168
null-worker 6: t_ms=167433 self_fence cause=lease_expired grant_age_ms=29931 pending_renewals=1 last_renew_ago_ms=9688 dropped_jobs=185 inbound_wait_ms=22611 inbound_backlog=18635 sent_frames=209712
null-worker 7: t_ms=171060 self_fence cause=lease_expired grant_age_ms=33549 pending_renewals=2 last_renew_ago_ms=8745 dropped_jobs=216 inbound_wait_ms=26064 inbound_backlog=21874 sent_frames=213889
null-worker 8: t_ms=166085 self_fence cause=lease_expired grant_age_ms=28583 pending_renewals=1 last_renew_ago_ms=6913 dropped_jobs=177 inbound_wait_ms=20923 inbound_backlog=17029 sent_frames=210125
=== all other 15 steps (base-1 calibrate/1/2, change-1, change-2, base-2) ===
(no self_fence line)
```

</details>

*Archived raw output (Raw output: `report.py` for all four ABBA legs (2026-12-03)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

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

*Archived raw output (Raw `run.py` output, `--tree mixed` (harness and receiver 3f9251f7)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*

## Live GPU Fork overlap before and after pull request 2887 (`rvisor-bench gpu-parity`, issues 2884 and 1978)

Same-session before-vs-after measurement verifying pull request `#2887` (`5d4a38a932d294832b371e06ff1580a4a6994af0`, Part of `#2884`), which runs `run_gpu_checkpoint_resume` immediately after Phase 1 CoW freeze on `SnapshotMode::Fork` so GPU restore overlaps with Phase 2 blob hashing and writes.

- **Commits compared:**
  - **Before (`ef16a1fb5`):** `ef16a1fb5b573025fa786a416ed572d2158ffc1c` (parent of `#2887`, `rvisor-warden` sha256 `7cde47870ea86d73b6cdf73c29d03bd34fe3d5f1b856f7b04bf3b3fd77f696bb`)
  - **After (`23ff04ac4`):** `23ff04ac4e5b31617d35e54351f585f7d65884fc` (`origin/main` including `#2887` `5d4a38a932d294832b371e06ff1580a4a6994af0`, `rvisor-warden` sha256 `770f457f386ea623c50c82882be45f019badc3383997d1357052a3c9f62bc536`)
  - Between `ef16a1fb5` and `23ff04ac4`, only `rvisor-warden` changed on the GPU checkpoint/restore path; all four legs ran with the same `rvisor-bench`, `rvisor-warden-gpuio`, `rvisor-gpu-checkpoint`, and CUDA probe (`sha256: fa955e2e34ff5c150302b4bf34f7f98b18f3046cb00cbb5c0675342207a962ba`), selecting the `ef16a1fb5` warden with `--warden`.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `nvcc` CUDA 13.0 (`V13.0.88`, `cuda_13.0.r13.0/compiler.36424714_0`), `--release` (`CARGO_INCREMENTAL=0`).
- **Machine:** Ubuntu 22.04.5 LTS x86-64 nested KVM VM, 15 vCPUs (AMD Ryzen 7 9700X 8-Core Processor), 47 GiB RAM, `Linux 6.8.0-59-generic x86_64`, `/proc/sys/vm/max_map_count = 65530`, 1× NVIDIA GeForce RTX 5090 (`32,607 MiB` VRAM), driver `580.178.04`. Card was idle (`0 MiB / 32607 MiB`, zero compute processes) before, after every leg, and at session end.
- **Commands** (interleaved back-to-back in one session, default `--runs 3` per leg, all four exited `0` with `0` errors):

```bash
# Build both commits in --release (ef16a1fb5 warden saved as <out>/rvisor-warden-ef16a1fb5; 23ff04ac4 left in target/release/)
CARGO_INCREMENTAL=0 cargo build --release -p rvisor-warden -p rvisor-warden-gpuio -p rvisor-image -p rvisor-bench

# Leg 1: before (#2887 absent), dropped page cache
target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 1GiB,4GiB --warden <out>/rvisor-warden-ef16a1fb5 --json <out>/before-dropped.json

# Leg 2: after (#2887 present), dropped page cache
target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 1GiB,4GiB --json <out>/after-dropped.json

# Leg 3: before (#2887 absent), kept page cache
target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 1GiB,4GiB --keep-cache --warden <out>/rvisor-warden-ef16a1fb5 --json <out>/before-kept.json

# Leg 4: after (#2887 present), kept page cache
target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 1GiB,4GiB --keep-cache --json <out>/after-kept.json
```

### Summary (`median [min .. max]`, `n=3` per cell)

| VRAM | Cache | `native live_interruption_ms` (before / after) | `warden live_interruption_ms` before (`ef16a1fb5`) | `warden live_interruption_ms` after (`23ff04ac4`) | Delta (`warden`) | `warden live_request_to_ack_ms` (before -> after) | `warden live_restore_to_verified_ms` (before -> after) | `warden restore_to_verified_ms` (before -> after) | `restore_disk_read_bytes` |
|---|---|---|---|---|---|---|---|---|---|
| 1 GiB | dropped | `1747.5 [1746.4 .. 1763.7]` / `1742.0 [1741.1 .. 1746.4]` | `1544.5 [1483.6 .. 1546.1]` | `755.4 [755.0 .. 757.5]` | `-789.1 ms (-51.1%)` | `1565.6 -> 1301.3` | `2973.9 -> 2973.0` | `2962.2 -> 2984.0` | `1043.3 MiB` |
| 1 GiB | kept | `1753.1 [1743.6 .. 1778.8]` / `1752.4 [1749.7 .. 1769.3]` | `1479.2 [1470.5 .. 1570.4]` | `781.8 [779.5 .. 784.9]` | `-697.4 ms (-47.1%)` | `1500.4 -> 1240.4` | `2391.5 -> 2389.6` | `2393.7 -> 2387.6` | `0.0 MiB` |
| 4 GiB | dropped | `2574.5 [2411.8 .. 2576.7]` / `2412.4 [2384.3 .. 2432.0]` | `4229.6 [4007.6 .. 4250.3]` | `2736.6 [2734.1 .. 2747.7]` | `-1493.0 ms (-35.3%)` | `4255.6 -> 3613.4` | `7521.4 -> 7538.3` | `7532.1 -> 7543.6` | `4115.3 MiB` |
| 4 GiB | kept | `2565.9 [2417.9 .. 2575.5]` / `2561.0 [2430.3 .. 2566.2]` | `4338.9 [3974.5 .. 4353.8]` | `2746.3 [2740.4 .. 2782.4]` | `-1592.6 ms (-36.7%)` | `4364.6 -> 4030.3` | `5431.4 -> 5431.7` | `5385.0 -> 5397.7` | `0.0 MiB` |

### Correctness, what was decided, and scope not run

- **Verification:** All `48/48` rows across the four legs exited `0` with `0` errors. Every restored sandbox (`24` live-snapshot restores and `24` stop-snapshot restores under `warden`) passed the probe's full byte-for-byte VRAM check (`FULL ... mismatches=0 ok`), and `nvidia-smi` reported `0 MiB / 32607 MiB` and zero compute processes after every leg.
- **Decision (`#2884`):** `#2887` delivers the expected overlap cleanly with wide, non-overlapping `min .. max` separation in every cell (`-51.1%` / `-47.1%` at 1 GiB, beating native by `2.24x–2.31x`; `-35.3%` / `-36.7%` at 4 GiB, bringing `warden` within `1.07x–1.13x` of native). GPU resume now completes `458.6–1284.0 ms` ahead of `SnapshotCommitted` ack (compared with `21.1–26.0 ms` before `#2887`), `live_request_to_ack_ms` itself drops by `260.0–642.2 ms`, and `stop_to_durable_ms`, `restore_to_ready_ms`, `restore_to_verified_ms`, `live_restore_to_verified_ms`, and `restore_disk_read_bytes` remain unchanged within run-to-run noise. `source_peak_rss_bytes` increases modestly (`+112.3 MiB` at 1 GiB dropped, `+194.9 MiB` at 4 GiB dropped) from transient CoW overlap while the resumed guest runs concurrently with Phase 2. This settles `#2884`.
- **Not run in this session:** `runsc` column (`--columns native,warden`), VRAM sizes above `4 GiB`, `--clone` mode, and bare-metal (non-nested KVM) hardware.

*Archived raw output (Verbatim raw output (all four legs, exit 0 each)) trimmed in Wave 2A (#2913); summary tables above, full verbatim log retained in git history.*


## GPU Checkpoint Restore: Selective 2 MiB `MADV_HUGEPAGE` Backing Slabs & 2 MiB Fetch Unit (`#2885`, `#1978`)

Paired before/after evaluation of opt-in 2 MiB-aligned `MADV_HUGEPAGE` backing slabs (`Host::alloc_backing_hugepage`, enabled strictly on GPU sandboxes for slabs `>= 4 MiB` so initial `2 MiB` slabs and all non-GPU sandboxes remain 4 KiB-granular) combined with a 2 MiB (`512`-page) guest-aligned restore fetch & fault-around unit for GPU checkpoint restores.

- **Commits compared:** baseline `fe8dc17dd` vs candidate `920624bfd` (`gpu/selective-hugepage-backing-2885`). Both sides used the exact same `rvisor-bench`, `rvisor-warden-gpuio`, `rvisor-gpu-checkpoint`, and CUDA probe (`sha256: fa955e2e34ff5c150302b4bf34f7f98b18f3046cb00cbb5c0675342207a962ba`), switching only `rvisor-warden` via `--warden`.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `nvcc` CUDA 13.0, `--release` (`CARGO_INCREMENTAL=0`).
- **Machine:** Ubuntu 22.04.5 LTS x86-64 nested KVM VM, 15 vCPUs (AMD Ryzen 7 9700X 8-Core Processor), 47 GiB RAM, `Linux 6.8.0-59-generic x86_64`, `/proc/sys/vm/max_map_count = 65530`, `transparent_hugepage/enabled = [madvise]`, 1× NVIDIA GeForce RTX 5090 (`32,607 MiB` VRAM), driver `580.178.04`. Card was idle (`0 MiB / 32607 MiB`) before and after all runs; `/sys/kernel/mm/transparent_hugepage/shmem_enabled` was restored to its default `[never]` immediately after the `advise` legs.
- **Commands** (paired back-to-back in one session, `--runs 3` per leg, all six legs exited `0` with `0` errors):

```bash
# Baseline warden (fe8dc17dd) saved as <out>/rvisor-warden-baseline; candidate (920624bfd) as <out>/rvisor-warden-2885
CARGO_INCREMENTAL=0 cargo build --release -p rvisor-warden -p rvisor-warden-gpuio -p rvisor-image -p rvisor-bench

# Default shmem_enabled=never: dropped & kept cache
target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 1GiB,4GiB --runs 3 --warden <out>/rvisor-warden-baseline --json <out>/base-dropped.json
target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 1GiB,4GiB --runs 3 --warden <out>/rvisor-warden-2885 --json <out>/pr-never-dropped.json
target/release/rvisor-bench gpu-parity --columns native,warden --vram-sizes 1GiB,4GiB --keep-cache --runs 3 --warden <out>/rvisor-warden-baseline --json <out>/base-kept.json
target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 1GiB,4GiB --keep-cache --runs 3 --warden <out>/rvisor-warden-2885 --json <out>/pr-never-kept.json

# With /sys/kernel/mm/transparent_hugepage/shmem_enabled = advise (restored to never afterwards):
target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 1GiB,4GiB --runs 3 --warden <out>/rvisor-warden-2885 --json <out>/pr-advise-dropped.json
target/release/rvisor-bench gpu-parity --columns warden --vram-sizes 1GiB,4GiB --keep-cache --runs 3 --warden <out>/rvisor-warden-2885 --json <out>/pr-advise-kept.json
```

### Summary (`median [min .. max]`, `n=3` per cell)

| VRAM | Cache | Native `driver_restore_ms` | Baseline `helper_resume_ms` (`never`) | PR `helper_resume_ms` (`never`) | PR `helper_resume_ms` (`advise`) | Baseline `restore_to_verified_ms` | PR `restore_to_verified_ms` (`never`) | PR `restore_to_verified_ms` (`advise`) | `backing_page_in_calls` (base -> PR) | `restore_pss_bytes` (base -> PR `advise`) |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 GiB | dropped | `1193.9 [1190.0 .. 1196.1]` | `1294.0 [1290.0 .. 1296.0]` | `860.0 [858.0 .. 875.0]` (`-33.5%`) | `706.0 [689.0 .. 720.0]` (`-45.4%`) | `2992.0 [2980.4 .. 2993.3]` | `2552.0 [2545.6 .. 2563.8]` (`-440.0 ms`) | `2393.6 [2378.5 .. 2411.9]` (`-598.4 ms`) | `4686 -> 1203` (`-74.3%`) | `1194.2 -> 1207.4 MiB` |
| 1 GiB | kept | `1193.5 [1193.3 .. 1197.8]` | `690.0 [687.0 .. 708.0]` | `671.0 [657.0 .. 672.0]` (`-2.8%`) | `490.0 [486.0 .. 492.0]` (`-29.0%`) | `2372.6 [2369.3 .. 2391.4]` | `2355.6 [2343.4 .. 2359.0]` (`-17.0 ms`) | `2172.8 [2169.2 .. 2178.6]` (`-199.8 ms`) | `4688 -> 1204` (`-74.3%`) | `1194.2 -> 1203.6 MiB` |
| 4 GiB | dropped | `1353.8 [1342.9 .. 1355.9]` | `3929.0 [3927.0 .. 3956.0]` | `2308.0 [2250.0 .. 2313.0]` (`-41.3%`) | `1692.0 [1655.0 .. 1720.0]` (`-56.9%`) | `7534.7 [7533.7 .. 7562.9]` | `5902.8 [5850.4 .. 5916.7]` (`-1631.9 ms`) | `5288.9 [5253.7 .. 5311.7]` (`-2245.8 ms`) | `16974 -> 3123` (`-81.6%`) | `4271.9 -> 4277.4 MiB` |
| 4 GiB | kept | `1359.1 [1341.4 .. 1366.5]` | `1817.0 [1793.0 .. 1825.0]` | `1630.0 [1579.0 .. 1658.0]` (`-10.3%`) | `957.0 [947.0 .. 990.0]` (`-47.3%`) | `5408.6 [5374.3 .. 5415.8]` | `5228.2 [5175.6 .. 5249.7]` (`-180.4 ms`) | `4552.3 [4539.7 .. 4589.4]` (`-856.3 ms`) | `16973 -> 3123` (`-81.6%`) | `4272.0 -> 4277.4 MiB` |

### Ablation (`4 GiB` kept cache, `n=2`, same host/session) & What Was Decided

| Variant (`4 GiB` kept cache) | `shmem_enabled` | `helper_resume_ms` | `restore_to_ready_ms` | `restore_to_verified_ms` |
|---|---|---|---|---|
| Baseline (`fe8dc17dd`, 256 KiB fetch) | `never` | `1807.0 [1791.0 .. 1807.0]` | `2835.7 [2818.5 .. 2835.7]` | `5403.6 [5375.6 .. 5403.6]` |
| 2 MiB fetch + 2 MiB fault-around only | `never` | `1705.0 [1680.0 .. 1705.0]` | `2736.1 [2706.7 .. 2736.1]` | `5312.1 [5264.7 .. 5312.1]` |
| 2 MiB fetch + 2 MiB align + `MADV_HUGEPAGE` | `never` | `1663.0 [1649.0 .. 1663.0]` | `2691.8 [2673.3 .. 2691.8]` | `5251.0 [5249.7 .. 5251.0]` |
| 2 MiB fetch + 2 MiB align + `MADV_COLLAPSE` | `never` | `1872.0 [1868.0 .. 1872.0]` | `2901.8 [2893.0 .. 2901.8]` | `5474.6 [5463.6 .. 5474.6]` |
| 256 KiB fetch + 2 MiB align + `MADV_HUGEPAGE` | `advise` | `1020.0 [1010.0 .. 1020.0]` | `2051.2 [2035.2 .. 2051.2]` | `4620.1 [4612.0 .. 4620.1]` |
| 2 MiB fetch + 2 MiB align + `MADV_HUGEPAGE` | `advise` | `992.0 [959.0 .. 992.0]` | `2019.4 [1983.4 .. 2019.4]` | `4591.1 [4541.8 .. 4591.1]` |

- **Decided (`#2885` GPU side):**
  1. **Ship opt-in 2 MiB-aligned `MADV_HUGEPAGE` slabs (`Host::alloc_backing_hugepage`, gated to GPU sandboxes for slabs `>= 4 MiB`) + 2 MiB (`512`-page) guest-aligned GPU restore fetch/fault-around.** Even under default Ubuntu `shmem_enabled=never`, 4 GiB dropped-cache `helper_resume_ms` drops `-41.3%` (`3929 -> 2308 ms`) and kept-cache drops `-10.3%` (`1817 -> 1630 ms`) with `backing_page_in_calls` cut `-81.6%` (`16974 -> 3123`). On GPU workers configured with `shmem_enabled=advise`, 4 GiB dropped-cache `helper_resume_ms` drops `-56.9%` (`3929 -> 1692 ms`) and kept-cache drops `-47.3%` (`1817 -> 957 ms`, `402 ms` faster than native `driver_restore_ms = 1359 ms`), bringing `restore_to_ready_ms` under 2 s (`1982.4 ms`) with `+0.13%` PSS (`4272.0 -> 4277.4 MiB`).
  2. **Reject `MADV_COLLAPSE` on default `shmem_enabled=never`:** post-fill synchronous collapse added `+209 ms` (`1872` vs `1663 ms`) due to 4 GiB page compaction/copy overhead on a single sequential DMA pass.
  3. **Sparse small-sandbox isolation verified:** non-GPU sandboxes do not opt into `alloc_backing_hugepage`, and `alloc_backing_hugepage_aligns_2m_and_preserves_sparse_alloc_backing` passed on the RTX 5090 host while `shmem_enabled=advise` was active, confirming standard `alloc_backing` keeps 4 KiB `dirty_pages` granularity.
- **Not measured here:** `runsc` column, arm64 Linux, bare-metal (non-nested KVM) Linux, VRAM sizes above `4 GiB`, and CPU-only multi-GiB dense snapshot restore.
