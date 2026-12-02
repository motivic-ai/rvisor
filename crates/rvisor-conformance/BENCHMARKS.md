# `rvisor-conformance` Benchmarks & Three-Column Comparison Scoreboard

This file records reproducible harness measurements and three-column (`native` | `runsc` | `rvisor`) pass rates for `rvisor-conformance` per the repository's `Benchmarks` rule.

## x86-64 Tier 0 / Tier 1 / Tier 2 / Tier 3 re-measurement (`main` `3e67bf19`)

Two-run back-to-back 3-column baseline across all four curated presets (`g1-adjacent`, `vfs-proc`, `threads-readiness-pty`, and `tier3` / `net-sockets`) plus per-tier `triage` on `origin/main` `3e67bf19`. Same counting rule, staged guest root, gVisor test source (`bed29d1`), machine, and toolchains as `9e836b29` and `a0036747` below. Raw output is in [`benchmarks/x86_64-3e67bf19/`](benchmarks/x86_64-3e67bf19/): `repeat-<name>.out` (run 1), `<name>.out` (run 2), run 2's `g1.json`, `tier1.md`, `tier2.md`, `net-sockets.md`, and `triage-tier{1,2,3}.out`. Local paths in committed files are replaced with `<repo>`, `<out>`, and `<gvisor-checkout>`.

### Environment

- **Tree:** `origin/main` `3e67bf19` (200 syscalls registered in `rvisor-kernel-sys` for `x86_64`, up from 179 at `9e836b29`).
- **gVisor test source commit:** `bed29d1` (44 preset test binaries + `helpers/` built statically and verified zero `PT_INTERP` / zero `PT_DYNAMIC`).
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 78 GiB RAM), Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM).
- **Host load** (1-minute average from `/proc/loadavg`, start and end of each run, 32 threads): `0.88` to `8.05` across all 8 sweep runs (`2.51` to `4.58` during triage).
- **Rust toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`.
- **C++ toolchain (static test build):** `g++ 13.3.0`, `cmake 3.28.3`, `ninja 1.11.1`, `strace 6.8`. Pinned `abseil-cpp 20260817.0`, `googletest 1.18.0`.
- **`runsc`:** `release-20261123.2`, `--platform=systrap`.
- **`rvisor`:** `target/release/rvisor-warden` (`v1`), `--rvisor-platform systrap`, direct mode with staged guest root (`--rootfs`, no `--nic-socket`; `NetSubsystem` boots with loopback `lo` up).

### Commands

```sh
cargo xtask fixtures --arch x86_64
cargo build --release -p rvisor-conformance -p rvisor-warden
target/release/rvisor-conformance build --gvisor-dir <gvisor-checkout> --arch x86_64 --preset g1-adjacent --jobs 12
target/release/rvisor-conformance build --gvisor-dir <gvisor-checkout> --arch x86_64 --preset vfs-proc --jobs 12
target/release/rvisor-conformance build --gvisor-dir <gvisor-checkout> --arch x86_64 --preset threads-readiness-pty --jobs 12
target/release/rvisor-conformance build --gvisor-dir <gvisor-checkout> --arch x86_64 --preset tier3 --jobs 12

# Run 1 (repeat-*.out) and Run 2 (*.out) back to back (each wrapped in timeout 300):
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset g1-adjacent --jobs 8 --timeout 60 --matrix-json <out>/g1.json
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset vfs-proc --jobs 8 --timeout 25 --matrix-json <out>/tier1.json --matrix-md <out>/tier1.md
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset threads-readiness-pty --jobs 8 --timeout 25 --matrix-json <out>/tier2.json --matrix-md <out>/tier2.md
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset tier3 --jobs 8 --timeout 25 --matrix-json <out>/net-sockets.json --matrix-md <out>/net-sockets.md

# Per-tier work queues (Run 2 JSONs):
target/release/rvisor-conformance triage --bins-dir target/conformance-bins/x86_64 --preset vfs-proc --rvisor-json <out>/tier1.json --jobs 8 --timeout 25 --top 40
target/release/rvisor-conformance triage --bins-dir target/conformance-bins/x86_64 --preset threads-readiness-pty --rvisor-json <out>/tier2.json --jobs 8 --timeout 25 --top 40
target/release/rvisor-conformance triage --bins-dir target/conformance-bins/x86_64 --preset tier3 --rvisor-json <out>/net-sockets.json --jobs 8 --timeout 25 --top 40
```

Every command exited `0`.

### Three-column summary

Passing binaries, passing cases of the listed total, `not_run`, wall time. Run 1 / run 2.

| Suite / Preset | Timeout | Load (start, end) | native (`platform=host`) | runsc (`release-20261123.2`, `systrap`) | rvisor (`systrap`, direct, guest root) |
|---|---:|---|---|---|---|
| Tier 0 (`g1-adjacent`, 9 bins) | 60s | 6.08, 6.49 / 8.05, 6.64 | 9/9, 200/201, not_run 0, 21.02s / same (21.02s) | 9/9, 200/201, not_run 0, 21.12s / same (21.16s) | **7/9, 198/201**, not_run 0, 21.07s / same (21.06s) |
| Tier 1 (`vfs-proc`, 11 bins) | 25s | 6.49, 6.52 / 6.64, 2.76 | 9/11, 369/521, not_run 115, 25.04s / same (25.05s) | 8/11, 396/521, not_run 115, 25.11s / same (25.11s) | **6/11, 353/521**, not_run 127, 25.08s / **6/11, 364/521**, not_run 116, 25.08s |
| Tier 2 (`threads-readiness-pty`, 7 bins) | 25s | 6.52, 7.25 / 2.76, 0.88 | 4/7, 169/277, not_run 99, 25.02s / 4/7, 171/277, not_run 97, 25.03s | 4/7, 231/277, not_run 38, 25.02s / same (25.03s) | **4/7, 226/277**, not_run 38, 25.02s / same (25.03s) |
| Tier 3 (`net-sockets`, 17 bins) | 25s | 7.25, 8.05 / 0.88, 2.51 | 14/17, 3,628/4,323, not_run 434, 37.22s / same (37.23s) | 8/17, 2,794/4,323, not_run 1,362, 39.31s / 8/17, 2,804/4,323, not_run 1,352, 39.26s | **6/17, 3,692/4,323**, not_run 349, 35.68s / **6/17, 3,693/4,323**, not_run 348, 35.68s |

Of the cases that pass natively in the same run:

| Suite | runsc | rvisor |
|---|---|---|
| Tier 0 | 200/200 (100.0%) / same | **198/200 (99.0%) / same** |
| Tier 1 | 365/369 (98.9%) / same | **349/369 (94.6%) / 360/369 (97.6%)** |
| Tier 2 | 167/169 (98.8%) / 168/171 (98.2%) | **168/169 (99.4%) / 169/171 (98.8%)** |
| Tier 3 | 2,755/3,628 (75.9%) / 2,765/3,628 (76.2%) | **3,564/3,628 (98.2%) / 3,565/3,628 (98.3%)** |

**2-run determinism / spread:**
- **Tier 0:** Zero spread across Run 1 and Run 2 in all three columns.
- **Tier 1:** Zero spread for `native` and `runsc`; `rvisor` moved by 11 cases (`353` -> `364`), entirely inside `wait_test` (`13` pass / `50 not_run` in Run 1 vs `24` pass / `39 not_run` in Run 2) which hits the 25s timeout in all three columns.
- **Tier 2:** Zero spread for `runsc` and `rvisor`; `native` moved by 2 cases (`169` -> `171`: `futex_test` 29->30, `pty_test` 60->61 before the 25s timeout).
- **Tier 3:** Zero spread for `native`; `runsc` moved by 10 cases (`2,794` -> `2,804`, timeout progress); `rvisor` moved by 1 case (`3,692` -> `3,693`: `socket_unix_dgram_local_test` 361->362 before the 25s timeout).

### Per-binary breakdown (run 2)

#### Tier 0 (`g1-adjacent`, 9 bins, 60s timeout)

| Binary | Tier | native | runsc (`systrap`) | rvisor (`systrap`, direct) |
|---|---|---|---|---|
| `brk_test` | `g1-adjacent` | `passed` (1/1) | `passed` (1/1) | `passed` (1/1) |
| `clock_getres_test` | `g1-adjacent` | `passed` (1/1) | `passed` (1/1) | `passed` (1/1) |
| `clock_gettime_test` | `threaded` | `passed` (9/10, 1 skip) | `passed` (9/10, 1 skip) | `passed` (9/10, 1 skip) |
| `clock_nanosleep_test` | `threaded` | `passed` (14/14) | `passed` (14/14) | `passed` (14/14) |
| `mmap_test` | `g1-adjacent` | `passed` (119/119) | `passed` (119/119) | `failed` (118/119, 1 fail) |
| `sigaction_test` | `g1-adjacent` | `passed` (7/7) | `passed` (7/7) | `passed` (7/7) |
| `sigaltstack_test` | `threaded` | `passed` (5/5) | `passed` (5/5) | `passed` (5/5) |
| `sigprocmask_test` | `g1-adjacent` | `passed` (8/8) | `passed` (8/8) | `passed` (8/8) |
| `write_test` | `single-thread` | `passed` (36/36) | `passed` (36/36) | `failed` (35/36, 1 fail) |

Only 2 failing cases remain in Tier 0 under `rvisor` (zero crashes, zero `not_run`): `MMapTest.ExceedLimitAS` in `mmap_test` and `WriteTest.WriteExceedsRLimit` in `write_test`.

#### Tier 1 (`vfs-proc`, 11 bins, 25s timeout)

| Binary | Tier | native | runsc (`systrap`) | rvisor (`systrap`, direct) |
|---|---|---|---|---|
| `dup_test` | `single-thread` | `passed` (10/11, 1 skip) | `passed` (11/11) | `passed` (11/11) |
| `exec_test` | `threaded` | `passed` (60/78, 18 skip) | `failed` (74/78, 4 fail) | `failed` (56/78, 21 fail, 1 skip) |
| `fork_test` | `threaded` | `passed` (25/26, 1 skip) | `passed` (26/26) | `failed` (21/26, 5 fail) |
| `mkdir_test` | `single-thread` | `passed` (7/7) | `passed` (7/7) | `passed` (7/7) |
| `open_test` | `threaded` | `passed` (41/41) | `passed` (41/41) | `passed` (41/41) |
| `pipe_test` | `threaded` | `timed_out` (82/160, 1 crash, 77 not_run) | `timed_out` (82/160, 1 crash, 77 not_run) | `timed_out` (82/160, 1 crash, 77 not_run) |
| `read_test` | `single-thread` | `passed` (8/8) | `passed` (8/8) | `passed` (8/8) |
| `rename_test` | `threaded` | `passed` (41/44, 3 skip) | `passed` (43/44, 1 skip) | `passed` (44/44) |
| `stat_test` | `single-thread` | `passed` (47/59, 12 skip) | `passed` (57/59, 2 skip) | `failed` (47/59, 12 fail) |
| `unlink_test` | `single-thread` | `passed` (23/23) | `passed` (23/23) | `passed` (23/23) |
| `wait_test` | `threaded` | `timed_out` (25/64, 1 crash, 38 not_run) | `timed_out` (24/64, 1 skip, 1 crash, 38 not_run) | `timed_out` (24/64, 1 crash, 39 not_run) |

#### Tier 2 (`threads-readiness-pty`, 7 bins, 25s timeout)

| Binary | Tier | native | runsc (`systrap`) | rvisor (`systrap`, direct) |
|---|---|---|---|---|
| `epoll_test` | `threaded` | `passed` (36/36) | `failed` (35/36, 1 fail) | `passed` (36/36) |
| `eventfd_test` | `threaded` | `passed` (9/11, 2 skip) | `passed` (8/11, 3 skip) | `passed` (8/11, 3 skip) |
| `futex_test` | `threaded` | `timed_out` (30/67, 1 crash, 36 not_run) | `timed_out` (29/67, 1 crash, 37 not_run) | `timed_out` (29/67, 1 crash, 37 not_run) |
| `poll_test` | `threaded` | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) |
| `ppoll_test` | `threaded` | `timed_out` (7/9, 1 crash, 1 not_run) | `timed_out` (7/9, 1 crash, 1 not_run) | `timed_out` (7/9, 1 crash, 1 not_run) |
| `pty_test` | `threaded` | `timed_out` (61/126, 4 skip, 1 crash, 60 not_run) | `passed` (124/126, 2 skip) | `failed` (118/126, 6 fail, 2 skip) |
| `tgkill_test` | `threaded` | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) |

#### Tier 3 (`net-sockets`, 17 bins, 25s timeout)

| Binary | Tier | native | runsc (`systrap`) | rvisor (`systrap`, direct) |
|---|---|---|---|---|
| `socket_blocking_local_test` | `threaded` | `passed` (18/18) | `passed` (18/18) | `passed` (18/18) |
| `socket_capability_test` | `single-thread` | `passed` (1/2, 1 skip) | `passed` (2/2) | `failed` (0/2, 2 fail) |
| `socket_domain_test` | `single-thread` | `passed` (612/636, 24 skip) | `failed` (588/636, 24 fail, 24 skip) | `failed` (588/636, 24 fail, 24 skip) |
| `socket_ip_tcp_loopback_test` | `single-thread` | `passed` (306/318, 12 skip) | `failed` (294/318, 12 fail, 12 skip) | `failed` (294/318, 12 fail, 12 skip) |
| `socket_ip_udp_loopback_test` | `single-thread` | `passed` (536/552, 16 skip) | `failed` (524/552, 12 fail, 16 skip) | `failed` (524/552, 12 fail, 16 skip) |
| `socket_ipv4_udp_unbound_loopback_test` | `single-thread` | `timed_out` (48/92, 4 skip, 1 crash, 39 not_run) | `timed_out` (48/92, 4 skip, 1 crash, 39 not_run) | `timed_out` (48/92, 4 skip, 1 crash, 39 not_run) |
| `socket_ipv6_udp_unbound_loopback_test` | `single-thread` | `passed` (4/4) | `passed` (4/4) | `passed` (4/4) |
| `socket_netlink_route_test` | `single-thread` | `passed` (44/120, 76 skip) | `timed_out` (68/120, 2 fail, 1 skip, 1 crash, 48 not_run) | `failed` (57/120, 54 fail, 9 skip) |
| `socket_netlink_uevent_test` | `single-thread` | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) |
| `socket_non_stream_blocking_local_test` | `threaded` | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) |
| `socket_test` | `single-thread` | `passed` (10/10) | `passed` (10/10) | `failed` (9/10, 1 fail) |
| `socket_unix_dgram_local_test` | `threaded` | `timed_out` (362/672, 1 crash, 309 not_run) | `timed_out` (298/672, 24 fail, 1 crash, 349 not_run) | `timed_out` (362/672, 1 crash, 309 not_run) |
| `socket_unix_pair_test` | `threaded` | `passed` (824/949, 125 skip) | `timed_out` (165/949, 24 skip, 1 crash, 759 not_run) | `failed` (849/949, 2 fail, 98 skip) |
| `socket_unix_seqpacket_local_test` | `threaded` | `passed` (348/348) | `passed` (348/348) | `passed` (348/348) |
| `socket_unix_stream_test` | `threaded` | `passed` (216/216) | `passed` (216/216) | `passed` (216/216) |
| `tcp_socket_test` | `threaded` | `timed_out` (107/194, 1 crash, 86 not_run) | `timed_out` (36/194, 1 crash, 157 not_run) | `failed` (188/194, 4 fail, 2 skip) |
| `udp_socket_test` | `threaded` | `passed` (164/164) | `failed` (157/164, 7 fail) | `failed` (160/164, 4 fail) |

### Delta vs `9e836b29` (Tier 0 / Tier 1 / Tier 2) and `a0036747` (Tier 3)

- **Tier 0 (`g1-adjacent`, vs `9e836b29`):** `rvisor` **+2 binaries, +101 cases** (`5/9, 97/201` -> **`7/9, 198/201`**; `97/200` -> **`198/200` (99.0%)** of native-passing; `not_run` `96` -> **`0`**). `clock_gettime_test` (0/10 crashed -> 9/10 passed) and `clock_nanosleep_test` (11/14 -> 14/14 passed) now pass; `mmap_test` jumped from 31/119 crashed to 118/119 (only `MMapTest.ExceedLimitAS` fails); `write_test` improved from 33/36 to 35/36 (only `WriteTest.WriteExceedsRLimit` fails).
- **Tier 1 (`vfs-proc`, vs `9e836b29`):** `rvisor` **+5 binaries, +89 to +100 cases** (`1/11, 264/521` -> **`6/11, 353–364/521`**; `255/369` -> **`349–360/369` (94.6%–97.6%)** of native-passing; `not_run` `196` -> **`116–127`**). Five newly passing binaries: `dup_test` (10/11 -> 11/11), `mkdir_test` (3/7 crashed -> 7/7), `open_test` (31/41 crashed -> 41/41), `rename_test` (23/44 crashed -> 44/44), and `unlink_test` (4/23 crashed -> 23/23). Zero crashes remain in Tier 1 (`stat_test` 25->47, `exec_test` 41->56, `fork_test` 17->21).
- **Tier 2 (`threads-readiness-pty`, vs `9e836b29`):** `rvisor` **+3 binaries, +200 cases** (`1/7, 26/277` -> **`4/7, 226/277`**; `26/167` -> **`168/169`–`169/171` (98.8%–99.4%)** of native-passing; `not_run` `71` -> **`38`**). Newly passing binaries: `epoll_test` (0/36 -> 36/36, beating `runsc`'s 35/36), `eventfd_test` (7/11 -> 8/11 passed), and `poll_test` (6/25 timed out -> 25/25). `pty_test` jumped from 2/126 to 118/126 (6 fail), `futex_test` from 2/67 crashed to 29/67 timed out (matching `runsc`), and `ppoll_test` from 6/9 to 7/9 timed out (matching `native` and `runsc`).
- **Tier 3 (`net-sockets`, vs `a0036747`):** `rvisor` **+6 binaries, +2,690 to +2,691 cases** (`0/17, 1,002/4,323` -> **`6/17, 3,692–3,693/4,323`**; `1,002/3,628` (27.6%) -> **`3,564–3,565/3,628` (98.2%–98.3%)** of native-passing; `not_run` `2,526` -> **`348–349`**). Six newly passing binaries: `socket_blocking_local_test` (12/18 -> 18/18), `socket_ipv6_udp_unbound_loopback_test` (0/4 -> 4/4), `socket_netlink_uevent_test` (0/3 -> 3/3), `socket_non_stream_blocking_local_test` (17/25 -> 25/25), `socket_unix_seqpacket_local_test` (120/348 -> 348/348), and `socket_unix_stream_test` (108/216 -> 216/216). All 4 previously crashing binaries (`socket_domain_test`, `socket_ip_tcp_loopback_test`, `socket_ip_udp_loopback_test`, `socket_unix_pair_test`) now run to completion without crashing; `rvisor` now passes more total and native-passing Tier 3 subtests than `runsc` (`3,693` vs `2,804`, and `98.3%` vs `76.2%` of native-passing).

### Updated triage summary (Run 2, vs 200 registered x86-64 syscalls)

- **Tier 1 (`triage-tier1.out`, 5 non-passing binaries; 2 hit 25s timeout):** 3 binaries fail despite all natively used syscalls being registered (`exec_test`, `fork_test`, `stat_test`, `pipe_test`, `wait_test` — 2 missing syscalls remain: `memfd_create` (1 binary) and `restart_syscall` (1 binary)).
- **Tier 2 (`triage-tier2.out`, 3 non-passing binaries; 3 hit 25s timeout):** **0 missing syscalls** (`sched_getparam`, `sched_getscheduler`, `epoll_create`, `capget`, `epoll_pwait2`, `signalfd4` from `9e836b29` are all now registered). All 3 remaining non-passing binaries (`pty_test`, `ppoll_test`, `futex_test`) fail or time out despite every natively used syscall being registered.
- **Tier 3 (`triage-tier3.out`, 11 non-passing binaries; 3 hit 25s timeout):** **0 missing syscalls**. All 11 non-passing binaries fail or time out on semantic/behavioral gaps (e.g. `SetSocketRecvBufForceAboveMax`, `SO_TIMESTAMP` ioctl, `netlink_route` memberships/routes, `PeerCredAcrossPIDNamespace`, `SocketTest.UnixSocketStat`, `socket_capability_test`) rather than unregistered syscalls.

### Not run here

- `arm64`, bare-metal KVM (`--rvisor-platform kvm`), `ptrace` backend, `--warden-mode control-socket`, and the full 263-binary suite.

## x86-64 Tier 0 / Tier 1 / Tier 2 re-measurement (`main` `9e836b29`)

Post-#430 (Ubuntu userland), #265 (sockets), and #515 (adaptive spin) two-run baseline for the three curated presets (`g1-adjacent`, `vfs-proc`, `threads-readiness-pty`). Same counting rule, staged guest root, gVisor test source (`bed29d1`), machine, and toolchains as `1b8be57` below. Raw output is in [`benchmarks/x86_64-9e836b29/`](benchmarks/x86_64-9e836b29/): `repeat-<name>.out` (run 1), `<name>.out` (run 2), run 2's `g1.json`, and `triage.out` (Tier 2). Local paths in committed files are replaced with `<repo>`, `<out>`, and `<gvisor-checkout>`.

### Environment

- **Tree:** `origin/main` `9e836b29` (179 syscalls registered in `rvisor-kernel-sys` for `x86_64`, up from 161 at `1b8be57`).
- **gVisor test source commit:** `bed29d1` (27 preset test binaries + `helpers/` built statically).
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 78 GiB RAM), Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM).
- **Host load** (1-minute average, start and end of each run, 32 threads): `2.5` to `7.5` (quiet compared to `1b8be57`'s `23` to `69`).
- **Rust toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`.
- **C++ toolchain (static test build):** `g++ 13.3.0`, `cmake 3.28.3`, `ninja 1.11.1`, `strace 6.8`.
- **`runsc`:** `release-20261123.2`, `--platform=systrap`.
- **`rvisor`:** `target/release/rvisor-warden` (`0.1.0`), `--rvisor-platform systrap`, direct mode with staged guest root (`--rootfs`).

### Commands

```sh
cargo xtask fixtures --arch x86_64
cargo build --release -p rvisor-conformance -p rvisor-warden
target/release/rvisor-conformance build --gvisor-dir <gvisor-checkout> --arch x86_64 --preset g1-adjacent --jobs 12
target/release/rvisor-conformance build --gvisor-dir <gvisor-checkout> --arch x86_64 --preset vfs-proc --jobs 12
target/release/rvisor-conformance build --gvisor-dir <gvisor-checkout> --arch x86_64 --preset threads-readiness-pty --jobs 12

# Run 1 (repeat-*.out) and Run 2 (*.out, with g1.json) back to back:
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset g1-adjacent --jobs 9 --timeout 60 --matrix-json <out>/g1.json
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset vfs-proc --jobs 8 --timeout 25 --matrix-json <out>/tier1.json
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset threads-readiness-pty --jobs 8 --timeout 25 --matrix-json <out>/tier2.json

# Tier 2 work queue (run 2):
target/release/rvisor-conformance triage --bins-dir target/conformance-bins/x86_64 --preset threads-readiness-pty --rvisor-json <out>/tier2.json --jobs 8 --timeout 25 --top 40
```

Every command exited `0`.

### Three-column summary

Passing binaries, passing cases of the listed total, `not_run`, wall time. Run 1 / run 2.

| Suite / Preset | Timeout | Load (start, end) | native (`platform=host`) | runsc (`release-20261123.2`, `systrap`) | rvisor (`systrap`, direct, guest root) |
|---|---:|---|---|---|---|
| Tier 0 (`g1-adjacent`, 9 bins) | 60s | 4.16, 7.53 / 2.54, 5.36 | 9/9, 200/201, not_run 0, 21.02s / same (21.02s) | 9/9, 200/201, not_run 0, 21.18s / same (21.10s) | **5/9, 97/201**, not_run 96, 12.08s / same (12.07s) |
| Tier 1 (`vfs-proc`, 11 bins) | 25s | 7.53, 3.73 / 5.36, 5.93 | 9/11, 369/521, not_run 115, 25.05s / same (25.05s) | 8/11, 396/521, not_run 115, 25.11s / same (25.11s) | **1/11, 264/521**, not_run 196, 25.07s / same (25.07s) |
| Tier 2 (`threads-readiness-pty`, 7 bins) | 25s | 3.73, 2.54 / 5.93, 2.92 | 4/7, 167/277, not_run 101, 25.02s / same (25.02s) | 4/7, 231/277, not_run 38, 25.03s / same (25.02s) | **1/7, 26/277**, not_run 71, 25.03s / same (25.03s) |

Of the cases that pass natively in the same run:

| Suite | runsc | rvisor |
|---|---|---|
| Tier 0 | 200/200 / same | **97/200 / same** |
| Tier 1 | 365/369 / same | **255/369 / same** |
| Tier 2 | 165/167 / same | **26/167 / same** |

**2-run determinism / spread:** Zero spread across Run 1 and Run 2 in all three columns for all three presets (every binary pass count, subtest pass count, and `not_run` count matched identically between runs).

### Delta vs `1b8be57`

- **Tier 0 (`g1-adjacent`):** `rvisor` **+2 cases** (`95/201` -> `97/201`; `95/200` -> `97/200` of native-passing). In `g1.json`, `mmap_test` improved from 29 pass / 2 fail (`MMapDeathTest.TruncateAfterCOWBreak`, `MMapTest.MapLocked`) to **31 pass / 0 fail** before still crashing in `MMapTest.ProtWriteOnlyReadable` (87 `not_run`). The other 8 binaries are unchanged (`brk`, `clock_getres`, `sigaction`, `sigaltstack`, `sigprocmask` pass; `write` 33/36; `clock_nanosleep` 11/14; `clock_gettime` crashes in `ClockGettime.CputimeId` with 9 `not_run`).
- **Tier 1 (`vfs-proc`):** `rvisor` **+8 to +9 cases** (`255-256/521` -> `264/521`; `247/368-369` -> `255/369` of native-passing) and `not_run` fell from `205-206` to `196`. Driven by `fork_test` (`11 pass / 4 fail / 10 not_run` -> **`17 pass / 7 fail / 1 not_run`**, +6 cases) and `wait_test` (`18 pass / 19 fail` -> **`20 pass / 17 fail`**, +2 cases).
- **Tier 2 (`threads-readiness-pty`):** `rvisor` **+0** (`26/277`, `not_run 71`, unchanged). `triage.out` (6 non-passing Tier 2 binaries vs 179 registered x86-64 syscalls) lists the remaining missing syscalls blocking Tier 2: `sched_getparam` (4), `sched_getscheduler` (4), `epoll_create` (2), `capget` (1), `epoll_pwait2` (1), `signalfd4` (1), with 1 binary failing despite all native syscalls being registered.

### Not run here

- `arm64`, bare-metal KVM (`--rvisor-platform kvm`), `ptrace` backend, and `--warden-mode control-socket`.
- Full 263-binary suite, `tier3`, and `net-sockets` (recorded below from `#903`).

## Tier 3 (`net-sockets`) baseline on x86-64 (`main` `a0036747`)

First 3-column baseline for the curated networking preset `tier3` (`net-sockets`, 17 binaries; Issue #875 / network Phase 2 Step 8), measured on `main` `a0036747` (after PR #265 `NetSubsystem` with loopback `lo` up by default, PR #334, and PR #534). Raw output in [`benchmarks/x86_64-a0036747/`](benchmarks/x86_64-a0036747/) (`net-sockets.out` run 2, `repeat-net-sockets.out` run 1).

### Environment

- **Tree:** `main` `a0036747` with this PR's `Preset::NetSockets` (`tier3` / `net-sockets`) on top; `rvisor-warden` and `rvisor-conformance` built in `--release` from that tree.
- **gVisor test source commit:** `bed29d1` (17 static `tier3` binaries built and verified zero `PT_INTERP` / zero `PT_DYNAMIC` in 39.06s).
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, ~78 GiB RAM), Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM).
- **Host load** (1-minute average, start and end of each run, 32 threads): run 1 `8.10` → `4.07`; run 2 `4.07` → `3.80`.
- **Rust toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`.
- **C++ toolchain (static test build):** `g++ 13.3.0`, `cmake 3.28.3`, `ninja 1.11.1`. Pinned `abseil-cpp 20260817.0`, `googletest 1.18.0`.
- **`runsc`:** `release-20261123.2`, `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet`).
- **`rvisor`:** `target/release/rvisor-warden` (direct mode, staged guest root with `busybox` fixture, `systrap`, no `--nic-socket` — `NetSubsystem` boots with loopback `lo` up).

### Commands

```sh
cargo build --release --bin rvisor-warden -p rvisor-warden
cargo build --release -p rvisor-conformance
cargo xtask fixtures --arch x86_64
target/release/rvisor-conformance build --gvisor-dir <gvisor-checkout> --arch x86_64 --preset tier3 --jobs 16
target/release/rvisor-conformance run \
  --bins-dir target/conformance-bins/x86_64 \
  --compare-runners all \
  --runsc-platform systrap \
  --warden-bin target/release/rvisor-warden \
  --preset tier3 \
  --jobs 8 \
  --timeout 25 \
  --matrix-json <out>/net-sockets.json \
  --matrix-md <out>/net-sockets.md
```

Both runs exited `0`.

### Three-column summary

Passing binaries, passing cases of the listed total (4,323), `not_run`, wall time. Run 1 / run 2.

| Suite / Preset | Timeout | Load (start, end) | native (`platform=host`) | runsc (`release-20261123.2`, `systrap`) | rvisor (`systrap`, direct, guest root) |
|---|---:|---|---|---|---|
| Tier 3 (`net-sockets`, 17 bins) | 25s | 8.10, 4.07 / 4.07, 3.80 | 14/17, 3,628/4,323, not_run 434, 37.22s / same (37.23s) | 8/17, 2,801/4,323, not_run 1,355, 39.26s / 8/17, 2,804/4,323, not_run 1,352, 39.26s | **0/17, 1,002/4,323**, not_run 2,526, 33.26s / same (33.27s) |

Of the 3,628 cases that pass natively in the same run:

- **`runsc`:** 2,762/3,628 (76.1%) / 2,765/3,628 (76.2%)
- **`rvisor`:** **1,002/3,628 (27.6%)** / **1,002/3,628 (27.6%)**

### Per-binary breakdown (run 2)

| Binary | Tier | native | runsc (`systrap`) | rvisor (`systrap`, direct) |
|---|---|---|---|---|
| `socket_blocking_local_test` | `threaded` | `passed` (18/18) | `passed` (18/18) | `failed` (12/18, 6 fail) |
| `socket_capability_test` | `single-thread` | `passed` (1/2, 1 skip) | `passed` (2/2) | `failed` (0/2, 2 fail) |
| `socket_domain_test` | `single-thread` | `passed` (612/636, 24 skip) | `failed` (588/636, 24 fail) | `crashed` (160/636, 68 fail, 12 skip, 1 crash, 395 not_run) |
| `socket_ip_tcp_loopback_test` | `single-thread` | `passed` (306/318, 12 skip) | `failed` (294/318, 12 fail) | `crashed` (66/318, 48 fail, 6 skip, 1 crash, 197 not_run) |
| `socket_ip_udp_loopback_test` | `single-thread` | `passed` (536/552, 16 skip) | `failed` (524/552, 12 fail) | `crashed` (64/552, 50 fail, 6 skip, 1 crash, 431 not_run) |
| `socket_ipv4_udp_unbound_loopback_test` | `single-thread` | `timed_out` (48/92, 4 skip, 39 not_run) | `timed_out` (48/92, 4 skip, 39 not_run) | `timed_out` (4/92, 44 fail, 4 skip, 39 not_run) |
| `socket_ipv6_udp_unbound_loopback_test` | `single-thread` | `passed` (4/4) | `passed` (4/4) | `failed` (0/4, 4 fail) |
| `socket_netlink_route_test` | `single-thread` | `passed` (44/120, 76 skip) | `timed_out` (68/120, 2 fail, 1 skip, 48 not_run) | `timed_out` (6/120, 10 fail, 103 not_run) |
| `socket_netlink_uevent_test` | `single-thread` | `passed` (3/3) | `passed` (3/3) | `failed` (0/3, 3 fail) |
| `socket_non_stream_blocking_local_test` | `threaded` | `passed` (25/25) | `passed` (25/25) | `failed` (17/25, 8 fail) |
| `socket_test` | `single-thread` | `passed` (10/10) | `passed` (10/10) | `timed_out` (2/10, 4 fail, 3 not_run) |
| `socket_unix_dgram_local_test` | `threaded` | `timed_out` (362/672, 309 not_run) | `timed_out` (298/672, 24 fail, 349 not_run) | `timed_out` (16/672, 128 fail, 527 not_run) |
| `socket_unix_pair_test` | `threaded` | `passed` (824/949, 125 skip) | `timed_out` (165/949, 24 skip, 759 not_run) | `crashed` (334/949, 149 fail, 22 skip, 1 crash, 443 not_run) |
| `socket_unix_seqpacket_local_test` | `threaded` | `passed` (348/348) | `passed` (348/348) | `timed_out` (120/348, 108 fail, 119 not_run) |
| `socket_unix_stream_test` | `threaded` | `passed` (216/216) | `passed` (216/216) | `timed_out` (108/216, 83 fail, 24 not_run) |
| `tcp_socket_test` | `threaded` | `timed_out` (107/194, 86 not_run) | `timed_out` (36/194, 157 not_run) | `timed_out` (26/194, 6 fail, 161 not_run) |
| `udp_socket_test` | `threaded` | `passed` (164/164) | `failed` (157/164, 7 fail) | `timed_out` (67/164, 12 fail, 84 not_run) |

### Not run or not verified

- arm64 (this host is x86-64 only); `--warden-mode control-socket`; the `kvm` and `ptrace` warden backends; Tier 0 / Tier 1 / Tier 2 / full suite at `a0036747`.

## x86-64 with a staged guest root (`main` `1b8be57`)

The current table. Same counting rule, binaries, machine and toolchains as the section below; what changed is the `rvisor` runner (issue 371). Raw output in [`benchmarks/x86_64-1b8be57/`](benchmarks/x86_64-1b8be57/), laid out as below (`<name>.out` run 2, `repeat-<name>.out` run 1, `triage.out`, run 2's `g1.json`).

### What each column sees

- **native:** the host filesystem. cwd, `TEST_TMPDIR` and `TMPDIR` are a fresh host directory per binary; `TEST_SRCDIR`/`RVISOR_RUNFILES_DIR` the bins dir.
- **runsc:** `runsc do` shows the guest the host filesystem at the same paths (read-only, with an in-memory overlay), with the same environment and cwd as native.
- **rvisor:** `rvisor-warden --rootfs <root> --run /conformance/<test>`. The runner stages `<root>` per binary inside its temporary directory, by hard link (copy as fallback): the test binary in `/conformance/`; `helpers/` in `/conformance/helpers/` for the binaries whose BUILD target has `data` deps (`exec_test`, `prctl_test`, `rseq_test`, `sigaltstack_test`); `busybox` (from `cargo xtask fixtures`, or `--busybox <path>`) as `/bin/busybox` with `sh`, `true`, `false`, `sleep`, `echo`, `cat`, `env`, `ls` linked to it; a one-line `/etc/passwd` (`lseek_test` opens it). `TEST_TMPDIR` and `TMPDIR` are `/tmp`, the warden's own tmpfs; `TEST_SRCDIR`/`RVISOR_RUNFILES_DIR` are `/conformance`; the guest cwd is `/` (the warden has no cwd option). The warden hands the guest its own whole environment, so the guest also gets the harness's `PATH`, `HOME`, `PWD`, `USER`, `RVISOR_PLATFORM` and the rest, some naming host paths that do not exist in the guest (`PWD` is the host directory the harness was started in). Without a busybox the rvisor column is not run: it is reported unavailable with the reason.

So the `rvisor` guest sees much less than the other two: no `/bin/bash` (`helpers/exit_script` is a `#!/bin/bash` script), no host `/usr`, `/etc` or `/lib`, and different paths for the binary, helpers and temporary directory. The only `/bin`, `/usr`, `/etc`, `/lib` or `/var` paths the gVisor test sources name (`test/syscalls/linux`, `test/util`) are `/bin/true`, `/bin/sleep`, `/bin/echo`, `/bin/cat` and `/etc/passwd`, all staged. `runsc` was left as it was. Helpers are staged only where needed because the warden copies the whole root into memory at every start: in a one-off shell loop (20 starts of `brk_test` each way, two rounds, load ~70, not a committed benchmark) the 16 MB of helpers added 27 and 44 ms per start, so this choice is interim.

### Environment

- **Tree:** `main` `1b8be57` (after #404, `execveat` and `#!` scripts) with #493's and this change's `rvisor-conformance` on top (#493, the per-case counting, merged after `1b8be57`); `rvisor-warden` built from that tree. At the head, `rvisor-conformance` also refuses to run the rvisor column without a busybox, which changes nothing in these runs (the fixture was present). `main` has since moved (`rvisor-kernel-fs`, `rvisor-kernel-net` sources among others); that was not measured.
- **Host load** (1-minute average, start and end of each run, 32 threads): 23 to 69. Lower than for the section below.
- Everything else as in the section below.

### Commands

As below, with `--warden-bin target/release/rvisor-warden` and the busybox fixture in place first:

```sh
cargo xtask fixtures --arch x86_64
```

### Three-column summary

Passing binaries, passing cases of the listed total, `not_run`. Run 1 / run 2.

| Suite / Preset | Timeout | Load (start, end) | native | runsc (`systrap`) | rvisor (`systrap`, direct, guest root) |
|---|---:|---|---|---|---|
| Tier 0 (`g1-adjacent`, 9 bins) | 60s | 69, 55 / 23, 24 | 9/9, 200/201, not_run 0 / same | 9/9, 200/201, not_run 0 / same | **5/9, 95/201**, not_run 96 / same |
| Tier 1 (`vfs-proc`, 11 bins) | 25s | 55, 46 / 24, 25 | 9/11, 369/521, not_run 115 / 368/521, not_run 116 | 8/11, 396/521, not_run 115 / same | **1/11, 255/521**, not_run 206 / **256/521**, not_run 205 |
| Tier 2 (`threads-readiness-pty`, 7 bins) | 25s | 46, 60 / 25, 25 | 4/7, 188/277, not_run 80 / 169/277, not_run 99 | 4/7, 231/277, not_run 38 / same | **1/7, 26/277**, not_run 71 / same |
| Full built suite (263 bins) | 25s | 60, 23 / 25, 43 | 194/263, 9,766/14,853 / 194/263, 9,700 | 172/263, 8,846 / 170/263, 8,849 | **28/263, 739/14,853**, not_run 2,431 / **28/263, 727**, not_run 2,455 |

Of the cases that pass natively in the same run:

| Suite | runsc | rvisor |
|---|---|---|
| Tier 0 | 200/200 / 200/200 | **95/200 / 95/200** |
| Tier 1 | 365/369 / 364/368 | **247/369 / 247/368** |
| Tier 2 | 185/188 / 167/169 | **26/188 / 26/169** |
| Full | 8,101/9,766 / 8,076/9,700 | **727/9,766 / 724/9,700** |

Against the column without a guest root (section below, `e0866d8`): Tier 0 69 to 95 passing cases, Tier 1 89 to 255-256, Tier 2 26 to 26, full suite 331-332 to 727-739. The two measurements are on different `main` commits (`e0866d8` and `1b8be57`, with #404 between them) and at different load, so the change is not all the guest root's. The kernel scout's 138/201 (Tier 0) and 300/521 (Tier 1) were measured with kernel PRs that are not all on `main`.

Tier 0 `rvisor` per binary (run 2, `g1.json`): `brk`, `clock_getres`, `sigaction`, `sigaltstack`, `sigprocmask` pass; `write` 33/36 (`WriteExceedsRLimit`, `PartialWriteSIGSEGV`, `PartialWriteSIGBUS`); `clock_nanosleep` 11/14; `clock_gettime` aborts in `ClockGettime.CputimeId` (9 not run); `mmap` 29 passes, 2 failures (`MMapDeathTest.TruncateAfterCOWBreak`, `MMapTest.MapLocked`), then crashes in `MMapTest.ProtWriteOnlyReadable` (87 not run).

### Kernel work queue (`triage`, run 2)

```text
Conformance triage (216 binaries not passing under rvisor; native `strace -f -c` census vs 161 syscalls registered in rvisor-kernel-sys for x86_64):
  traced: 216 (30 hit the 25s timeout, partial census; no trace from: []; harness errors: [])
  failing although every syscall they use natively is registered: 80
```

| Rank | Missing syscall | Binaries using it | Binaries fully covered through this rank |
|---:|---|---:|---:|
| 1 | `capget` | 83 | 42 |
| 2 | `unshare` | 21 | 50 |
| 3 | `sched_getparam` | 15 | 50 |
| 4 | `sched_getscheduler` | 15 | 54 |
| 5 | `epoll_create` | 7 | 55 |
| 6 | `pselect6` | 7 | 62 |
| 7 | `ptrace` | 7 | 65 |
| 8 | `memfd_create` | 6 | 68 |
| 9 | `recvmmsg` | 6 | 69 |
| 10 | `setitimer` | 6 | 73 |
| 11 | `mremap` | 5 | 74 |
| 12 | `msync` | 5 | 78 |
| 13 | `sendmmsg` | 5 | 83 |
| 14 | `restart_syscall` | 4 | 86 |
| 15 | `signalfd4` | 4 | 88 |

Ranks 16-40 are in `triage.out`. Interim, from a one-off reading of run 2's uncommitted `full.json` per-case messages: `socket`/`socketpair` `ENOSYS` is the `Actual:` line of 8,842 of the 10,948 failing cases, `capget` of 691, `/dev/pts` `ENOENT` of 113; no failing case reports `ENOENT` under `/tmp` any more.

### Decisions

1. **The rvisor runner stages a guest root** as described above and passes `/tmp` as the temporary directory. Helpers only for binaries with `data` deps (interim, see above).
2. **`runsc` keeps the host view.** The difference is stated here rather than removed: aligning it would mean an OCI bundle per binary instead of `runsc do`.

### Not run or not verified

- arm64; `--warden-mode control-socket` (it has no root option, so it is unchanged and still passes host paths); the `kvm` and `ptrace` warden backends.
- The `rvisor` column at a later `main` than `1b8be57`.

## x86-64, counted per case (`main` `e0866d8`)

The raw output behind every number in this section is in [`benchmarks/x86_64-e0866d8/`](benchmarks/x86_64-e0866d8/): `<name>.out` is run 2, `repeat-<name>.out` is run 1, `old-rule-<name>.out` is `main`'s harness on the same binaries, `triage.out` is the work queue, and `g1.json` is run 2's Tier 0 matrix with per-case messages. Local paths there are replaced with `<repo>`, `<out>`, `<cache>` and `<gvisor-checkout>`. The other `--matrix-json` files (13 MB for the full suite) are not committed; the commands below write them.

### Environment

- **Tree:** `main` `e0866d8` (warden VFS, PR 299) with this change's `rvisor-conformance` on top, at a local commit that was rebased away and not pushed. `e0866d8` does not build (duplicate `rustix` key in the root `Cargo.toml`); PR 436's one-entry fix of that file was applied for the build. At the merged commit `rvisor-conformance` differs only in labelling a binary whose `--gtest_list_tests` fails (`*_unlisted`), which did not happen in these runs (every binary has the same total in all three columns, and only `socketopt_test` has none). `rvisor-warden` and the kernel crates (`-sys`, `-fs`, `-mm`, `-arch`, `-platform`; among them #404's `execveat` and `#!` scripts) changed on `main` after `e0866d8`; the `rvisor` column was not measured with those changes.
- **gVisor test source commit:** `bed29d1`. 263 test binaries and the `helpers/` workloads, built and linked by this commit's builder.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, ~78 GiB RAM), Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM).
- **Shared host, heavily loaded:** other agents were building and testing. The 1-minute load average at the start and end of each run (32 threads) is in the tables below and in the first and last line of every `.out` file: 63 to 183. Each suite ran twice with this branch's harness, back to back, and once with `main`'s.
- **Rust toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`.
- **C++ toolchain (static test build):** `g++ 13.3.0`, `cmake 3.28.3`, `ninja 1.11.1`. Pinned `abseil-cpp 20260817.0`, `googletest 1.18.0`.
- **`runsc`:** `release-20261123.2`, `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet`).
- **`rvisor`:** `target/release/rvisor-warden --run <elf>` (direct mode) on `systrap`, no `--rootfs`. The warden copies the ELF into the guest at its host path; the guest cwd is `/`; `TEST_TMPDIR`/`TMPDIR` and the helper paths name host directories that do not exist in the guest (issue 371, the next harness change).
- **Census tool:** `strace 6.8`.

### Commands

```sh
cargo build --release --bin rvisor-warden -p rvisor-warden
cargo build --release -p rvisor-conformance
target/release/rvisor-conformance build --gvisor-dir <gvisor-checkout> --arch x86_64 --jobs 12

# Tier 0, Tier 1, Tier 2, full built suite
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset g1-adjacent --jobs 9 --timeout 60 --matrix-json g1.json
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset vfs-proc --jobs 8 --timeout 25 --matrix-json vfs-proc.json
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --preset threads-readiness-pty --jobs 8 --timeout 25 --matrix-json threads-readiness-pty.json
target/release/rvisor-conformance run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 8 --timeout 25 --matrix-json full.json
# Kernel work queue from the full-suite failures (run 2's full.json)
target/release/rvisor-conformance triage --bins-dir target/conformance-bins/x86_64 --rvisor-json full.json --jobs 8 --timeout 25 --top 40
```

`cargo xtask conform <args>` runs the same binary with the same arguments. `--jobs` is 8 or 9 rather than 16 because of the host load. Every command exited `0`. The `old-rule-*` runs used `main`'s (`e0866d8`) `rvisor-conformance`, built separately, with the same arguments and `--compare-runners native,runsc`.

### Counting rule

- Every column is counted the same way. A binary's cases are its `--gtest_list_tests` list, run natively with the same `--gtest_filter` (disabled cases excluded, as GoogleTest decides). Each listed case counts once, by name; a case with no result is `not_run`, so a crash or timeout no longer shrinks the total. Every column has the same per-binary total (14,853 cases in the full suite).
- The builder links a small GoogleTest event listener into every test binary. It prints `[rvisor-case] <pid> run|ok|failed|skipped <case> <ms>` with one `write(1)` per case start and end, and only lines from the first pid seen count. A forked child that returns into the GoogleTest loop (it printed a second copy of later cases in `exec_test`) is no longer counted. This adds one `getpid` and one `write` per case start and end to the binaries under test. A bins directory linked by an older builder has no markers; the parser then falls back to plain GoogleTest lines, last result per name.
- Native no longer uses `--gtest_output=json`, so all three columns read stdout.
- A binary passes only when the run exits `0`, no case failed, crashed or timed out, and no listed case is `not_run`. A binary with no cases (`socketopt_test`, empty upstream on purpose) is `skipped`, not passed.
- The text summary also prints how many of the cases that pass natively pass in `runsc` and in `rvisor` ("of native-passing" below).

### Four binaries had no test cases in every earlier baseline

The BUILD parser read `select_system(linux = [...])` as a placeholder, so `partial_bad_buffer_test`, `semaphore_test`, `sync_test` and `utimes_test` were linked with no sources and printed "This test program does NOT link in any test case". In every earlier baseline (`5a188b5`, `31ff097`, and the tables in `NATIVE_BASELINE.md`) they counted as passed binaries in `native` and `runsc`, together with `socketopt_test`: 5 of the 196 native and 5 of the 173 `runsc` passes at `31ff097` ran no case. Their 71 cases (20 + 30 + 5 + 16) were missing from every subtest total. Linked with their sources, all four pass natively; under `runsc`, `semaphore_test` times out (1 of 30 cases passes) in both runs. The builder now also relinks a binary when its list of link inputs changes, so an existing bins directory picks the fix up.

### Three-column summary

Passing binaries, passing cases of the listed total, `not_run`, wall time. Run 1 / run 2.

| Suite / Preset | Timeout | Load (start, end) | native (`platform=host`) | runsc (`release-20261123.2`, `systrap`) | rvisor (`systrap`, direct) |
|---|---:|---|---|---|---|
| Tier 0 (`g1-adjacent`, 9 bins) | 60s | 97, 111 / 168, 141 | 9/9, 200/201, not_run 0, 28.69s / 9/9, 200/201, not_run 0, 22.38s | 9/9, 200/201, not_run 0, 22.38s / 9/9, 200/201, not_run 0, 21.72s | **4/9, 69/201**, not_run 96, 12.37s / **4/9, 69/201**, not_run 96, 12.16s |
| Tier 1 (`vfs-proc`, 11 bins) | 25s | 115, 126 / 141, 122 | 9/11, 356/521, not_run 128 / 9/11, 357/521, not_run 127 | 8/11, 396/521, not_run 115 / same | **0/11, 89/521**, not_run 176 / same |
| Tier 2 (`threads-readiness-pty`, 7 bins) | 25s | 126, 90 / 122, 168 | 4/7, 189/277, not_run 79 / 4/7, 183/277, not_run 85 | 4/7, 231/277, not_run 38 / 3/7, 195/277, not_run 74 | **1/7, 26/277**, not_run 71 / same |
| Full built suite (263 bins) | 25s | 90, 183 / 168, 111 | 195/263, 9,724/14,853, not_run 3,241, 139.5s / 194/263, 9,763/14,853, not_run 3,201, 147.9s | 170/263, 8,596, not_run 4,617, 158.5s / 169/263, 8,611, not_run 4,604, 169.0s | **23/263, 331/14,853**, not_run 2,355, 95.5s / **23/263, 332**, not_run 2,351, 72.2s |

Of the cases that pass natively in the same run:

| Suite | runsc | rvisor |
|---|---|---|
| Tier 0 | 200/200 / 200/200 | **69/200 / 69/200** |
| Tier 1 | 352/356 / 353/357 | **85/356 / 85/357** |
| Tier 2 | 187/189 / 181/183 | **26/189 / 26/183** |
| Full | 7,837/9,724 / 7,854/9,763 | **324/9,724 / 323/9,763** |

The `rvisor` column moved by at most one case between the runs. `native` and `runsc` moved more, by load: the not-run cases are mostly the ones after a 25 s timeout (`pipe_test`, `wait_test` and other long tests), and how far a binary gets before it is stopped depends on the load. `runsc` Tier 2 is the widest: 231 against 195 passing cases, 4 against 3 binaries. These two columns' spreads are wider than any gap between them that a decision could rest on; only the `rvisor` numbers are stable across the two runs.

Tier 0 `rvisor` per binary (run 2, `g1.json`): `brk`, `clock_getres`, `sigaction`, `sigprocmask` pass; `clock_nanosleep` 11/14, `sigaltstack` 4/5 (`ResetByExecve`), `write` 9/36 (27 failures, for example `ENOENT` creating files under the host `TEST_TMPDIR`); `clock_gettime` aborts (`SIGABRT`) in `ClockGettime.CputimeId` (9 not run); `mmap` dies by `SIGSEGV` in `MMapTest.ProtWriteOnlyReadable` after 28 passes and 3 failures (87 not run). The kernel scout's 138/201 (Tier 0) and 300/521 (Tier 1) were measured with the missing temporary directory and helper paths worked around by hand and with kernel PRs that are not on `main`; they are not comparable with these.

### Old counting rule against the new one (`native`, `runsc`)

The new rule changes what the `native` and `runsc` columns mean, so the totals are not comparable with earlier tables. `main`'s harness ran on the same binaries right after run 2 (load 111 at the start, 63 to 117 during, lower than runs 1 and 2):

| Suite | native, old rule | native, new rule (run 1 / run 2) | runsc, old rule | runsc, new rule (run 1 / run 2) |
|---|---|---|---|---|
| Tier 0 | 9/9, 200/201 | 9/9, 200/201 / same | 9/9, 200/201 | 9/9, 200/201 / same |
| Tier 1 | 9/11, 353/390 | 9/11, 356/521 / 357/521 | 8/11, 396/406 | 8/11, 396/521 / same |
| Tier 2 | 4/7, 225/235 | 4/7, 189/277 / 183/277 | 4/7, 231/239 | 4/7, 231/277 / 3/7, 195/277 |
| Full | 196/263, 9,740/11,650 | 195/263, 9,724/14,853 / 194/263, 9,763/14,853 | 170/263, 8,582/10,219 | 170/263, 8,596/14,853 / 169/263, 8,611/14,853 |

- The **pass counts** of the full suite agree within the load spread (native 9,740 old against 9,724 and 9,763 new). Tier 2 native does not: 225 old against 189 and 183 new, a gap wider than the spread. Almost all of it is `pty_test`, which hits the 25 s timeout natively in every run, so its pass count is how far it got: 116 in the old-rule Tier 2 run (load 63-70) against 80 and 74 (load 90-168), and the other way round in the full suite (71 old, 93 and 93 new). The old-rule run is one sample at lower load, and no per-case diff between the rules is committed, so this table does not show that the counting changed no pass; it shows the full-suite totals agree.
- The **totals** grew because a case after a timeout or crash now counts as `not_run` instead of being absent, and because the four rebuilt binaries add 71 cases. The old native total also counted `DISABLED_` cases as skipped (23 in the full suite, from the JSON); the new one excludes them, as stdout never shows them. The percentages therefore fell (native full suite 83.6% to 65.7%): that is the denominator, not a regression.
- **Binary counts**: `socketopt_test` is `skipped` now, not passed (−1 in each column). Against run 2, the only other differences are native and moved with the load: `clock_gettime_test` and `clock_nanosleep_test` (about 21 s and 19 s of sleeping) hit the 25 s timeout in run 2, and `proc_net_test` passed in run 2 and failed in the old-rule run.

### Kernel work queue (`triage`, full suite)

How `triage` builds the table:
1. It checks that `strace -f -c true` can trace on this host, and fails otherwise.
2. It runs each binary that does not pass under `rvisor` natively under `strace -f --kill-on-exit -c`, dropping the single `execve` strace makes to start the tracee.
3. It subtracts the syscalls that have a handler in `rvisor-kernel-sys`'s x86-64 table (160 at this commit).
4. It ranks the missing syscalls by how many of those binaries use them. The last column counts the binaries whose every natively used syscall is registered once ranks `1..k` exist: an upper bound, because a registered handler can still be incomplete.

```text
Conformance triage (221 binaries not passing under rvisor; native `strace -f -c` census vs 160 syscalls registered in rvisor-kernel-sys for x86_64):
  traced: 221 (31 hit the 25s timeout, partial census; no trace from: []; harness errors: [])
  failing although every syscall they use natively is registered: 84
```

| Rank | Missing syscall | Binaries using it | Binaries fully covered through this rank |
|---:|---|---:|---:|
| 1 | `capget` | 83 | 42 |
| 2 | `unshare` | 20 | 50 |
| 3 | `sched_getparam` | 15 | 50 |
| 4 | `sched_getscheduler` | 15 | 55 |
| 5 | `epoll_create` | 7 | 56 |
| 6 | `pselect6` | 7 | 63 |
| 7 | `ptrace` | 7 | 66 |
| 8 | `memfd_create` | 6 | 69 |
| 9 | `recvmmsg` | 6 | 70 |
| 10 | `setitimer` | 6 | 74 |
| 11 | `mremap` | 5 | 75 |
| 12 | `msync` | 5 | 79 |
| 13 | `sendmmsg` | 5 | 84 |
| 14 | `restart_syscall` | 4 | 87 |
| 15 | `signalfd4` | 4 | 89 |
| 16 | `timer_create` | 4 | 89 |
| 17 | `timer_delete` | 4 | 89 |
| 18 | `timer_settime` | 4 | 90 |
| 19 | `fallocate` | 3 | 91 |
| 20 | `getxattr` | 3 | 91 |

Ranks 21-40 are in `triage.out`. The 221 binaries are the 240 that do not pass less the 19 whose every case was skipped.

What the table does not show:
- **84 of the 221 failing binaries use only registered syscalls.** Their failures are semantics, or the guest environment: the missing temporary directory and helpers of issue 371 (796 failing cases in 59 binaries report `ENOENT` for a path under the host `TEST_TMPDIR`), and `/dev/pts` (113 cases)*.
- **`socket` and `socketpair` are registered but return `ENOSYS` for the families the tests use** (`AF_UNIX`, `AF_INET`, `AF_INET6`). In run 2 they are the `Actual:` line of 8,803 of the 11,447 failing cases, ahead of `capget` (686 cases in 56 binaries)*.
- \* Interim: these case tallies come from a one-off reading of run 2's uncommitted `full.json` per-case messages, not from a committed command; they rank causes for the kernel queue and decide nothing here.
- The "failure signatures" section of `triage.out` is one line per binary now: it keys on the last diagnostic line, which is the binary's failed-case list.

Limits of the census, unchanged: syscalls only (no ioctls, `/proc` files or flag semantics); partial for the 31 binaries that hit the timeout under strace; `ptrace`, `seccomp` and `/proc` tests behave differently when traced; usage is measured natively, so a binary may take another path under rvisor.

### Decisions from these measurements

1. **One counting rule for the three columns**, per case by name against the native case list, from the top-level process, with `not_run`. Totals are comparable across columns and runs.
2. **A binary with no cases, or with a listed case that never reported, is not a pass.**
3. **The kernel work queue is the `triage` table above**, headed by `capget`. The causes outside it (socket families, the issue-371 guest environment) are interim tallies.

### Not run or not verified

- arm64: this machine is x86-64 only.
- The `rvisor` column with a staged guest root (`--rootfs`, issue 371): the next harness change.
- `--warden-mode control-socket` on real binaries; the `kvm` and `ptrace` warden backends were not rerun at this commit.
- `runsc --platform=kvm`, and representative KVM timing: KVM here is nested under WSL2.
- The timing columns are two samples each on a host at load 63-183; they decide nothing.

## History

- `31ff097` (raw output in [`benchmarks/x86_64-31ff097/`](benchmarks/x86_64-31ff097/)): the first `rvisor` column. Every binary died at start-up on the `futex` `ENOSYS`, so `rvisor` was 0/263 with no case run, and `triage` put `futex` first. `native` 196/263, 9,675/11,584 cases; `runsc` 173/263, 8,777/10,440 cases, old counting rule, four empty binaries counted as passes.
- `5a188b5`: `native` and `runsc` only, before the warden was on `main` (detail in `NATIVE_BASELINE.md`). It set the rootless `runsc --platform=systrap` invocation and the filter for GoogleTest 1.18's skipped/failed footer, which the new parser keeps.
