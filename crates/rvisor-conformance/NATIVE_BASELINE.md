# `rvisor-conformance` Native Linux & `runsc` Syscall Conformance Baseline

This document records the verified x86-64 static ELF build and conformance pass-rate baseline of gVisor's `test/syscalls/linux/*_test` suite against **native Linux 6.18.58 (WSL2)** and **`runsc` (`--platform=systrap`)** from the same machine, same commit, and same invocation.

The `rvisor` column is intentionally empty because the `rvisor-warden` runtime is not yet merged on `main`. Per repository rules, empty cells state their reason and are never filled from another host.

This is a historical baseline. Its subtest totals use the old counting rule (native from GoogleTest JSON, the other columns from every stdout line), and four binaries in it were linked with no test cases and counted as passes. The current three columns, counted per case, are in [`BENCHMARKS.md`](BENCHMARKS.md).

## Environment & Provenance

- **Commit:** `5a188b5` (`devex-conformance`)
- **gVisor test source commit:** `bed29d1`
- **Machine / CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 768 KiB L1d, 16 MiB L2, 96 MiB L3, ~78.5 GiB RAM)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Rust toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **C++ toolchain (static test build):** `g++ 13.3.0`, `cmake 3.28.3`, `ninja 1.11.1`
- **`runsc` comparator:** `runsc version release-20261123.2` (`--rootless --ignore-cgroups --network=none --platform=systrap do -quiet`)

> **Not verified in this environment:**
> - `aarch64` static builds and arm64 Linux execution (only `x86_64` binaries were built and executed here).
> - `rvisor-warden` execution (`--runner rvisor`, both `--warden-mode direct` and `--warden-mode control-socket`) — blocked until `rvisor-warden` lands on `main`.
> - `runsc --platform=kvm` (not representative under WSL2 nested virtualization).
> - Bare-metal Linux with `CONFIG_IA32_EMULATION=y`, root capabilities, and gVisor's external gofer/host-connector test daemons.

## Static ELF Verification

Command:

```sh
cargo run --release -p rvisor-conformance -- verify target/conformance-bins/x86_64 --arch x86_64
```

Result:

- **Test binaries:** `263 / 263` verified as fully static `x86_64` ELF64 (`zero PT_INTERP`, `zero PT_DYNAMIC`, `PT_LOAD > 0`).
  - `1` additional target in gVisor's `BUILD` (`pointer_auth_test`) is arm64-only via `select_arch` and skipped on `x86_64` (`264` total `*_test` targets in catalog).
- **Helper workloads (`helpers/`):** `10 / 10` compiled C++ helpers verified as fully static `x86_64` ELF64 (`exec_assert_closed_workload`, `exec_basic_workload`, `exec_check_creds`, `exec_etxtbsy_workload`, `exec_large_stack_workload`, `exec_proc_exe_workload`, `exec_state_workload`, `priority_execve`, `rseq`, `sigaltstack_check`), plus `1` shell fixture (`exit_script`).

## Curated Kernel Work-Queue Presets (Issue #6)

### Tier 0 — `g1-adjacent` (`--timeout 60`, `--jobs 16`)

Requested syscalls: `brk`, `mmap`, `mprotect`, `sigaction`, `sigprocmask`, `sigaltstack`, `clock_gettime`, `clock_getres`, `nanosleep`, `getpid`, `write`.

Mapping notes to gVisor's `test/syscalls/linux/BUILD`:
- `mprotect` tests live inside `mmap_test`.
- `nanosleep` tests live inside `clock_nanosleep_test`.
- gVisor has no standalone `getpid_test` target (`getpid(2)` is exercised across `sigaction_test`, `sigprocmask_test`, `write_test`, and `processes_test`).

Command:

```sh
cargo run --release -p rvisor-conformance -- run \
  --bins-dir target/conformance-bins/x86_64 \
  --preset g1-adjacent \
  --compare-runners all \
  --runsc-platform systrap \
  --jobs 16 \
  --timeout 60
```

| Metric | native | runsc | rvisor |
|---|---|---|---|
| Runner / Status | `platform=host` | `platform=systrap`, `runsc version release-20261123.2` | _(rvisor-warden not supplied (`--warden-bin` omitted))_ |
| Binaries passed | **9 / 9 (100.0%)** | **9 / 9 (100.0%)** | |
| Binaries failed / crashed / timed out | 0 / 0 / 0 | 0 / 0 / 0 | |
| Subtests passed | **200 / 201 (99.5%)** | **200 / 201 (99.5%)** | |
| Subtests failed / skipped / crashed | 0 / 1 / 0 | 0 / 1 / 0 | |
| Wall time | 21.00s | 21.09s | |

Per-binary Tier 0 results:

| Binary | Catalog Tier | native | runsc (`systrap`) | rvisor |
|---|---|---|---|---|
| `brk_test` | `g1-adjacent` | `passed` (1/1, 17ms) | `passed` (1/1, 66ms) | |
| `clock_getres_test` | `g1-adjacent` | `passed` (1/1, 18ms) | `passed` (1/1, 57ms) | |
| `clock_gettime_test` | `threaded` | `passed` (9/10, 1 skip, 20997ms) | `passed` (9/10, 1 skip, 21091ms) | |
| `clock_nanosleep_test` | `threaded` | `passed` (14/14, 18987ms) | `passed` (14/14, 19221ms) | |
| `mmap_test` | `g1-adjacent` | `passed` (119/119, 160ms) | `passed` (119/119, 219ms) | |
| `sigaction_test` | `g1-adjacent` | `passed` (7/7, 17ms) | `passed` (7/7, 65ms) | |
| `sigaltstack_test` | `threaded` | `passed` (5/5, 17ms) | `passed` (5/5, 88ms) | |
| `sigprocmask_test` | `g1-adjacent` | `passed` (8/8, 18ms) | `passed` (8/8, 79ms) | |
| `write_test` | `single-thread` | `passed` (36/36, 15ms) | `passed` (36/36, 75ms) | |

### Tier 1 — `vfs-proc` (`--timeout 25`, `--jobs 16`)

Command:

```sh
cargo run --release -p rvisor-conformance -- run \
  --bins-dir target/conformance-bins/x86_64 \
  --preset vfs-proc \
  --compare-runners all \
  --runsc-platform systrap \
  --jobs 16 \
  --timeout 25
```

| Metric | native | runsc | rvisor |
|---|---|---|---|
| Runner / Status | `platform=host` | `platform=systrap`, `runsc version release-20261123.2` | _(rvisor-warden not supplied (`--warden-bin` omitted))_ |
| Binaries passed | **9 / 11 (81.8%)** | **8 / 11 (72.7%)** | |
| Binaries failed / crashed / timed out | 0 / 0 / 2 | 1 / 0 / 2 | |
| Subtests passed | **369 / 406 (90.9%)** | **396 / 406 (97.5%)** | |
| Subtests failed / skipped / crashed | 0 / 35 / 2 | 4 / 4 / 2 | |
| Wall time | 25.02s | 25.03s | |

Per-binary Tier 1 results (`pipe_test` and `wait_test` hit the 25s cap on long blocking/sleep subtests; `exec_test` passes 60/78 with 18 capability-skipped subtests natively and runs 74/78 with 4 failures under rootless `runsc`):

| Binary | Catalog Tier | native | runsc (`systrap`) | rvisor |
|---|---|---|---|---|
| `dup_test` | `single-thread` | `passed` (10/11, 1 skip) | `passed` (11/11) | |
| `exec_test` | `threaded` | `passed` (60/78, 18 skip) | `failed` (74/78, 4 fail) | |
| `fork_test` | `threaded` | `passed` (25/26, 1 skip) | `passed` (26/26) | |
| `mkdir_test` | `single-thread` | `passed` (7/7) | `passed` (7/7) | |
| `open_test` | `threaded` | `passed` (41/41) | `passed` (41/41) | |
| `pipe_test` | `threaded` | `timed_out` (82/83, 1 fail) | `timed_out` (82/83, 1 fail) | |
| `read_test` | `single-thread` | `passed` (8/8) | `passed` (8/8) | |
| `rename_test` | `threaded` | `passed` (41/44, 3 skip) | `passed` (43/44, 1 skip) | |
| `stat_test` | `single-thread` | `passed` (47/59, 12 skip) | `passed` (57/59, 2 skip) | |
| `unlink_test` | `single-thread` | `passed` (23/23) | `passed` (23/23) | |
| `wait_test` | `threaded` | `timed_out` (25/26, 1 fail) | `timed_out` (24/26, 1 fail) | |

### Tier 2 — `threads-readiness-pty` (`--timeout 25`, `--jobs 16`)

Command:

```sh
cargo run --release -p rvisor-conformance -- run \
  --bins-dir target/conformance-bins/x86_64 \
  --preset threads-readiness-pty \
  --compare-runners all \
  --runsc-platform systrap \
  --jobs 16 \
  --timeout 25
```

| Metric | native | runsc | rvisor |
|---|---|---|---|
| Runner / Status | `platform=host` | `platform=systrap`, `runsc version release-20261123.2` | _(rvisor-warden not supplied (`--warden-bin` omitted))_ |
| Binaries passed | **4 / 7 (57.1%)** | **4 / 7 (57.1%)** | |
| Binaries failed / crashed / timed out | 0 / 0 / 3 | 1 / 0 / 2 | |
| Subtests passed | **167 / 176 (94.9%)** | **231 / 239 (96.7%)** | |
| Subtests failed / skipped / crashed | 0 / 6 / 3 | 1 / 5 / 2 | |
| Wall time | 25.02s | 25.02s | |

Per-binary Tier 2 results:

| Binary | Catalog Tier | native | runsc (`systrap`) | rvisor |
|---|---|---|---|---|
| `epoll_test` | `threaded` | `passed` (36/36) | `failed` (35/36, 1 fail) | |
| `eventfd_test` | `threaded` | `passed` (9/11, 2 skip) | `passed` (8/11, 3 skip) | |
| `futex_test` | `threaded` | `timed_out` (29/30, 1 fail) | `timed_out` (29/30, 1 fail) | |
| `poll_test` | `threaded` | `passed` (25/25) | `passed` (25/25) | |
| `ppoll_test` | `threaded` | `timed_out` (7/8, 1 fail) | `timed_out` (7/8, 1 fail) | |
| `pty_test` | `threaded` | `timed_out` (58/63, 1 fail) | `passed` (124/126, 2 skip) | |
| `tgkill_test` | `threaded` | `passed` (3/3) | `passed` (3/3) | |

## Full 263-Binary Built Suite (`--timeout 25`, `--jobs 16`)

Command:

```sh
cargo run --release -p rvisor-conformance -- run \
  --bins-dir target/conformance-bins/x86_64 \
  --compare-runners all \
  --runsc-platform systrap \
  --jobs 16 \
  --timeout 25
```

### Summary (3-Column)

| Metric | native | runsc | rvisor |
|---|---|---|---|
| Runner / Status | `platform=host` | `platform=systrap`, `runsc version release-20261123.2` | _(rvisor-warden not supplied (`--warden-bin` omitted))_ |
| Binaries passed | **194 / 263 (73.8%)** | **173 / 263 (65.8%)** | |
| Binaries skipped (all subtests skipped) | 28 | 26 | |
| Binaries failed | 13 | 33 | |
| Binaries crashed | 4 | 6 | |
| Binaries timed out (at 25s) | 24 | 25 | |
| Binaries error (harness/ELF) | **0** | **0** | |
| Subtests passed | **9,677 / 11,597 (83.4%)** | **9,009 / 10,671 (84.4%)** | |
| Subtests failed / skipped / crashed | 118 / 1,774 / 28 | 394 / 1,237 / 31 | |
| Wall time | **75.81s** | **78.67s** | |

### Breakdown by Automatic Catalog Tier

| Catalog Tier | native | runsc (`systrap`) | rvisor |
|---|---|---|---|
| `g1-adjacent` (19 bins) | 16/19 bins (224/228 subtests) | 16/19 bins (224/228 subtests) | |
| `single-thread` (137 bins) | 105/137 bins (3,568/4,461 subtests) | 97/137 bins (3,672/4,400 subtests) | |
| `threaded` (107 bins) | 73/107 bins (5,885/6,908 subtests) | 60/107 bins (5,113/6,043 subtests) | |

### Native Linux 6.18.58 (WSL2) Non-Passing Breakdown

Out of 263 binaries on native Linux 6.18.58 WSL2 (unprivileged user, `--timeout 25`):

- **194 passed** + **28 skipped** (unprivileged capability/cgroup/filesystem tests that cleanly call `GTEST_SKIP()`) = **222 / 263 (84.4%) clean exits** with zero failures.
- **13 failed** (mostly gVisor external-harness or privileged-networking fixtures):
  - External gofer / host-connector fixtures requiring gVisor's external daemon: `bind_external_test` (0/8), `connect_external_test` (0/11), `host_pty_test` (0/3), `pipe_external_test` (0/4).
  - Netdevice / `SO_BINDTODEVICE` / WSL2 network-stack fixtures: `socket_bind_to_device_distribution_test` (0/16), `socket_bind_to_device_sequence_test` (0/42), `socket_bind_to_device_test` (0/16), `socket_ipv4_udp_unbound_loopback_nogotsan_test` (0/4), `socket_ipv6_udp_unbound_external_networking_test` (4/8), `socket_netdevice_test` (6/14), `proc_net_test` (18/26, `ProcNetSnmp.TcpEstab` — sensitive to concurrent socket tests).
  - Host container/proc quirks: `prctl_test` (12/13, `PrctlTest.OrphansReparentedToSubreaper`), `proc_test` (150/166, `ProcSelfFd.GetdentsDuplicates` and `ProcSelfFdInfo.GetdentsDuplicates`).
- **4 crashed** (`SIGABRT` from `TEST_PCHECK` / WSL2 kernel configuration):
  - `32bit_test` (`Syscall32Bit.Int80` — `IA32_EMULATION` disabled on WSL2 kernel),
  - `exceptions_test` (`ExceptionTest.AlignmentCheck`, 11/12 passed before abort),
  - `ptrace_test` (`PtraceTest.Int3`, 23/28 passed before abort),
  - `concurrency_test` (`ConcurrencyTest.MultiProcessConcurrency`, 2/3 passed before abort).
- **24 timed out at 25s** (stress/long-sleep/socket-matrix tests cleanly reaped by the RAII `/proc/<pid>/task/*/children` process-tree guard):
  - `alarm_test`, `flock_test`, `futex_test`, `itimer_test`, `mmap_eternal_test`, `pipe_test`, `ppoll_test`, `pselect_test`, `pty_test`, `sigstop_test`, `sigtimedwait_test`, `socket_abstract_test` (778 passed in 25s), `socket_filesystem_test` (778 passed in 25s), `socket_inet_loopback_isolated_test`, `socket_inet_loopback_test` (272 passed), `socket_ip_tcp_generic_loopback_test` (105 passed), `socket_ipv4_udp_unbound_loopback_test`, `socket_stress_test`, `socket_unix_dgram_local_test` (362 passed), `tcp_socket_test` (107 passed), `timerfd_test`, `timers_test`, `vfork_test`, `wait_test`.
