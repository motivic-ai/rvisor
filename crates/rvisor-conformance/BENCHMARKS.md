# `rvisor-conformance` Benchmarks & Three-Column Comparison Scoreboard

This file records reproducible harness measurements and three-column (`native` | `runsc` | `rvisor`) pass-rate / execution-time baselines for `rvisor-conformance` per the repository's `Benchmarks` rule.

## x86-64 `rvisor` column and kernel work queue (commit `31ff097`)

The first measurement of the `rvisor` column on x86-64. Every binary crashes before GoogleTest starts its first test, so the `rvisor` subtest count is `0/0`: no subtest ever runs, so no subtest result exists to count. These are the numbers as measured.

The raw output behind every number in this section is committed in [`benchmarks/x86_64-31ff097/`](benchmarks/x86_64-31ff097/). Local paths there are replaced with `<gvisor-checkout>` and `<out>`. The full-suite JSON (5 MB) is not committed; it is the `--matrix-json` output of the full-suite command below.

### Environment

- **Commit:** `31ff097`: `origin/main` `72e8c18` plus this branch's `rvisor-conformance` changes. The warden and kernel sources are those of `72e8c18`; the tree was clean.
- **gVisor test source commit:** `bed29d1` (`bed29d1f9a74a74d98c112c3f0308177a522621c`).
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 768 KiB L1d, 16 MiB L2, 96 MiB L3, ~78 GiB RAM), Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM).
- **Shared host:** about 8 other agents were building and testing at the same time. Load average was 19 at the start and 23 at the end of the sweep (32 threads), so the latency numbers include contention noise. Each sweep ran once, so there is no spread to report.
- **Rust toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`.
- **C++ toolchain (static test build):** `g++ 13.3.0`, `cmake 3.28.3`, `ninja 1.11.1`. Pinned `abseil-cpp 20260817.0`, `googletest 1.18.0`.
- **`runsc`:** `release-20261123.2`, `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet`).
- **`rvisor`:** `target/release/rvisor-warden --run <elf>` (direct mode) on `systrap` (`SeccompTrapPlatform`), the x86-64 default. The column header records the platform.
- **Census tool:** `strace 6.8`.

### Commands

```sh
cargo build --release --bin rvisor-warden -p rvisor-warden
cargo run --release -p rvisor-conformance -- build --gvisor-dir <gvisor-checkout> --arch x86_64

# Tier 0 (g1.out, g1.json)
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 60 --matrix-json g1.json
# Tier 1, Tier 2, full built suite (vfs-proc.out, threads-readiness-pty.out, full.out)
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset vfs-proc --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 25
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset threads-readiness-pty --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 25
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 25 --matrix-json full.json
# Tier 0 on the other warden backends (g1-ptrace.out, g1-kvm.out)
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners rvisor --warden-bin target/release/rvisor-warden --rvisor-platform ptrace --jobs 16 --timeout 60
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners rvisor --warden-bin target/release/rvisor-warden --rvisor-platform kvm --jobs 16 --timeout 60
# Kernel work queue from the full-suite failures (triage.out)
cargo xtask conform triage --bins-dir target/conformance-bins/x86_64 --rvisor-json full.json --jobs 16 --timeout 25 --top 40
```

The runs above invoked `target/release/rvisor-conformance` directly with the same arguments, which is what `cargo xtask conform` runs. All of them exited `0`.

`--rvisor-platform` sets `RVISOR_PLATFORM` for the warden. It is validated per arch exactly as `rvisor-warden` resolves it: `auto|systrap|seccomp-trap|kvm|ptrace` on x86-64, and `auto|systrap|seccomp-trap|ptrace` on aarch64. The flag is rejected unless the rvisor runner is selected. Without it, the warden inherits `RVISOR_PLATFORM`, else `auto` (`systrap` on both arches).

### Three-column summary

| Suite / Preset | Timeout | native (`platform=host`) | runsc (`release-20261123.2`, `platform=systrap`) | rvisor (`platform=systrap`, `warden-mode=direct`) |
|---|---:|---|---|---|
| Tier 0 (`g1-adjacent`, 9 bins) | 60s | **9/9** (100.0%), 200/201 sub, **21.04s** | **9/9** (100.0%), 200/201 sub, **21.11s** | **0/9** (0.0%), 0/0 sub, **0.03s** (9 crashed) |
| Tier 1 (`vfs-proc`, 11 bins) | 25s | **9/11** (81.8%), 369/406 sub, **25.03s** | **8/11** (72.7%), 396/406 sub, **25.03s** | **0/11** (0.0%), 0/0 sub, **0.07s** (11 crashed) |
| Tier 2 (`threads-readiness-pty`, 7 bins) | 25s | **4/7** (57.1%), 170/179 sub, **25.03s** | **4/7** (57.1%), 231/239 sub, **25.02s** | **0/7** (0.0%), 0/0 sub, **0.03s** (7 crashed) |
| Full built suite (263 bins) | 25s | **196/263** (74.5%), 9,675/11,584 sub, **76.12s** | **173/263** (65.8%), 8,777/10,440 sub, **79.27s** | **0/263** (0.0%), 0/0 sub, **0.51s** (263 crashed) |

The status of every `rvisor` binary is `crashed`, with the guest's last line `The futex facility returned an unexpected error code.` The warden exits with `139` (guest `SIGSEGV`). Per-binary time to crash, from the `[run]` lines in the raw output: Tier 0 `22–27 ms`, Tier 1 `32–65 ms`, Tier 2 `23–26 ms`, full suite `16–56 ms`.

The other warden backends on Tier 0 behave the same way:
- `ptrace`: `0/9`, `wall=0.05s`.
- `kvm`: `0/9`, `wall=0.15s`. KVM here is nested under WSL2, so its timing is not representative.

#### Tier 0 per-binary latency (16 parallel workers, single run; from `g1.json`)

| Binary | native (ms) | runsc `systrap` (ms) | rvisor `systrap` (ms) |
|---|---:|---:|---:|
| `brk_test` | 22 | 75 | 25 (crashed) |
| `clock_getres_test` | 22 | 88 | 22 (crashed) |
| `sigprocmask_test` | 30 | 89 | 26 (crashed) |
| `sigaction_test` | 31 | 81 | 25 (crashed) |
| `write_test` | 32 | 103 | 26 (crashed) |
| `sigaltstack_test` | 77 | 112 | 25 (crashed) |
| `mmap_test` | 239 | 269 | 27 (crashed) |
| `clock_nanosleep_test` | 19,062 | 19,246 | 23 (crashed) |
| `clock_gettime_test` | 21,034 | 21,110 | 23 (crashed) |

The `rvisor` times measure warden start-up up to the guest's futex abort. They are not comparable to the other two columns, which run the whole test.

### Why every binary dies: the guest's syscall trace

Under `SeccompTrapPlatform` every guest syscall reaches the warden as a `SIGSYS`, so `strace` on the warden lists the guest's syscalls in order. Raw output: `sigsys-brk_test.txt`.

```text
brk brk arch_prctl set_tid_address set_robust_list rseq prlimit64 readlinkat getrandom clock_gettime clock_gettime brk brk brk mprotect futex writev mmap rt_sigprocmask gettid getpid tgkill rt_sigaction gettid getpid tgkill
```

None of `set_robust_list`, `rseq`, `prlimit64`, `readlinkat`, `getrandom`, `futex` or `tgkill` is registered in `rvisor-kernel-sys`, so each returns `ENOSYS`.
- The guest continues past the first five.
- After `futex` it writes the fatal message (`writev`) and starts glibc's `abort()` sequence (`rt_sigprocmask`, `tgkill`, `rt_sigaction`, `tgkill`).
- The guest then dies by `SIGSEGV`. Inference, not traced: because the `tgkill` that should raise `SIGABRT` returns `ENOSYS`, the abort falls through to a fault.

### Kernel work queue (`triage`, full suite)

How `triage` builds the table:
1. It first checks that `strace -f -c true` can trace on this host, and fails otherwise.
2. It runs each binary natively under `strace -f --kill-on-exit -c`, dropping the single `execve` that strace makes to start the tracee.
3. It subtracts the syscalls that have a handler in `rvisor-kernel-sys`'s x86-64 table (`52` at this commit).
4. It ranks the missing syscalls by how many binaries that fail under `rvisor` use them.

The last column counts the binaries whose every natively-used syscall would be registered once ranks `1..k` exist. That is an upper bound on what could start passing, because a registered handler can still have incomplete semantics. Raw output: `triage.out`.

```text
Conformance triage (263 binaries not passing under rvisor; native `strace -f -c` census vs 52 syscalls registered in rvisor-kernel-sys for x86_64):
  traced: 263 (29 hit the 25s timeout, partial census; no trace from: []; harness errors: [])
  failing although every syscall they use natively is registered: 0

rvisor failure signatures (status: last diagnostic line):
   263  crashed: The futex facility returned an unexpected error code.
```

| Rank | Missing syscall | Binaries using it | Binaries fully covered through this rank |
|---:|---|---:|---:|
| 1 | `fstat` | 263 | 0 |
| 2 | `futex` | 263 | 0 |
| 3 | `getrandom` | 263 | 0 |
| 4 | `prlimit64` | 263 | 0 |
| 5 | `readlinkat` | 263 | 0 |
| 6 | `rseq` | 263 | 0 |
| 7 | `set_robust_list` | 263 | 5 |
| 8 | `getcwd` | 258 | 51 |
| 9 | `unlink` | 86 | 55 |
| 10 | `capget` | 84 | 77 |
| 11 | `newfstatat` | 81 | 78 |
| 12 | `clone` | 80 | 78 |
| 13 | `wait4` | 80 | 81 |
| 14 | `chmod` | 65 | 83 |
| 15 | `clone3` | 63 | 83 |
| 16 | `madvise` | 61 | 86 |
| 17 | `clock_nanosleep` | 56 | 97 |
| 18 | `pipe2` | 49 | 98 |
| 19 | `getdents64` | 36 | 98 |
| 20 | `mkdir` | 36 | 98 |
| 21 | `prctl` | 36 | 98 |
| 22 | `rmdir` | 36 | 98 |
| 23 | `kill` | 27 | 98 |
| 24 | `dup` | 26 | 98 |
| 25 | `lseek` | 26 | 99 |
| 26 | `tgkill` | 26 | 107 |

Ranks 27–40 are in `triage.out`. Ranks 1–7 tie at 263 (every binary uses them) and are listed alphabetically. Read against the trace above, the order of work is:

1. **`futex`**: kills all 263 binaries today, before any test runs.
2. **`tgkill`** (26 binaries, rank 26): `abort()` calls it to raise `SIGABRT`.
3. **The rest of the glibc/GoogleTest start-up set** used by every binary: `fstat`, `getrandom`, `prlimit64`, `readlinkat`, `rseq`, `set_robust_list`, then `getcwd` (258). After ranks 1–8, `51` binaries have every syscall they use registered.
4. **Then by count:** `unlink`, `capget`, `newfstatat`, `clone`/`clone3` + `wait4` (fork-based tests), `chmod`, `madvise`, `clock_nanosleep` (it lifts coverage from `86` to `97`), `pipe2`, and the `getdents64`/`mkdir`/`rmdir` directory set.

Limits of the census:
- It covers syscalls only, not ioctls, `/proc` files or flag-level semantics.
- It is partial for the 29 binaries that hit the 25s timeout under strace.
- Tests run differently under strace than under the runner: no `--gtest_output`, and `ptrace`, `seccomp` and `/proc` tests change behaviour when traced.
- Usage is measured natively, so a binary may take a different path under rvisor once it gets further.
- Runs at earlier revisions of this PR moved by about one binary per row, so expect the digits to move between runs.

### Decisions from these measurements

1. **The rvisor column records the warden platform.** The header and Markdown say `platform=<systrap|kvm|ptrace>, warden-mode=<direct|control-socket>`, resolved exactly as the warden resolves `RVISOR_PLATFORM` on the host arch.
2. **The kernel work queue is the `triage` table above**, headed by `futex`. The census is a committed subcommand, so the queue can be regenerated from any later commit with the one command above.
3. **Harness invocation is correct as is.** Every rvisor result parses (`gtest_stdout`, status `crashed`, signal `11` decoded from exit `139`, guest diagnostic captured), and nothing in the runner flags needed changing.

### Not run or not verified

- arm64: this machine is x86-64 only. The aarch64 platform labels are unit-tested only.
- Repeat runs and spread: each sweep ran once on a loaded shared host, so the latency columns are single samples.
- `runsc --platform=kvm`, and representative `rvisor` KVM timing: the KVM here is nested under WSL2.
- `--warden-mode control-socket` on real binaries.

## Earlier baseline (commit `5a188b5`, `rvisor` column empty)

### Environment

- **Commit:** `5a188b5` (`devex-conformance`)
- **gVisor test source commit:** `bed29d1`
- **Machine / CPU:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 768 KiB L1d, 16 MiB L2, 96 MiB L3, ~78.5 GiB RAM)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Rust toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (optimized)
- **`runsc` release & platform:** `runsc version release-20261123.2`, `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet`)

> **Not verified in this environment:**
> - `rvisor` (`rvisor-warden`) column is empty because the warden runtime is not yet merged on `main`.
> - `runsc --platform=kvm` was not measured (KVM timings under WSL2 nested virtualization are not representative).
> - `aarch64` Linux bare-metal / container timings were not measured on this `x86_64` host.

### Reproducible Commands

Precondition: static `x86_64` gVisor syscall test binaries built into `target/conformance-bins/x86_64` (`cargo run --release -p rvisor-conformance -- build --gvisor-dir <gvisor-checkout> --arch x86_64`).

1. **Static ELF verification:**
   ```sh
   cargo run --release -p rvisor-conformance -- verify target/conformance-bins/x86_64 --arch x86_64
   ```
2. **Tier 0 (`g1-adjacent`) 3-column comparison (60s per-binary timeout):**
   ```sh
   cargo run --release -p rvisor-conformance -- run \
     --bins-dir target/conformance-bins/x86_64 \
     --preset g1-adjacent \
     --compare-runners all \
     --runsc-platform systrap \
     --jobs 16 \
     --timeout 60
   ```
3. **Tier 1 (`vfs-proc`) and Tier 2 (`threads-readiness-pty`) 3-column comparisons (25s timeout):**
   ```sh
   cargo run --release -p rvisor-conformance -- run --bins-dir target/conformance-bins/x86_64 --preset vfs-proc --compare-runners all --runsc-platform systrap --jobs 16 --timeout 25
   cargo run --release -p rvisor-conformance -- run --bins-dir target/conformance-bins/x86_64 --preset threads-readiness-pty --compare-runners all --runsc-platform systrap --jobs 16 --timeout 25
   ```
4. **Full 263-binary 3-column comparison (25s per-binary timeout, 16 parallel workers):**
   ```sh
   cargo run --release -p rvisor-conformance -- run \
     --bins-dir target/conformance-bins/x86_64 \
     --compare-runners all \
     --runsc-platform systrap \
     --jobs 16 \
     --timeout 25
   ```

### Three-Column Summary (`native` | `runsc` | `rvisor`)

All `native` and `runsc` columns below were measured in the same invocation on the same host at commit `5a188b5`.

| Suite / Preset | Timeout | native (`platform=host`) | runsc (`release-20261123.2`, `platform=systrap`) | rvisor |
|---|---:|---|---|---|
| Tier 0 (`g1-adjacent`, 9 bins) | 60s | **9/9** (100.0%), 200/201 sub (99.5%), **21.00s** | **9/9** (100.0%), 200/201 sub (99.5%), **21.09s** | _(empty: `rvisor-warden` not supplied)_ |
| Tier 1 (`vfs-proc`, 11 bins) | 25s | **9/11** (81.8%), 369/406 sub (90.9%), **25.02s** | **8/11** (72.7%), 396/406 sub (97.5%), **25.03s** | _(empty: `rvisor-warden` not supplied)_ |
| Tier 2 (`threads-readiness-pty`, 7 bins) | 25s | **4/7** (57.1%), 167/176 sub (94.9%), **25.02s** | **4/7** (57.1%), 231/239 sub (96.7%), **25.02s** | _(empty: `rvisor-warden` not supplied)_ |
| Full built suite (263 bins) | 25s | **194/263** (73.8%), 9,677/11,597 sub (83.4%), **75.81s** | **173/263** (65.8%), 9,009/10,671 sub (84.4%), **78.67s** | _(empty: `rvisor-warden` not supplied)_ |

#### Per-Binary Latency on Tier 0 (`g1-adjacent`, 16 Parallel Workers)

| Binary | Subtests | native (ms) | runsc `systrap` (ms) | Delta (ms) | rvisor |
|---|---:|---:|---:|---:|---|
| `brk_test` | 1/1 | 17 | 66 | +49 | |
| `clock_getres_test` | 1/1 | 18 | 57 | +39 | |
| `sigaction_test` | 7/7 | 17 | 65 | +48 | |
| `sigaltstack_test` | 5/5 | 17 | 88 | +71 | |
| `sigprocmask_test` | 8/8 | 18 | 79 | +61 | |
| `write_test` | 36/36 | 15 | 75 | +60 | |
| `mmap_test` | 119/119 | 160 | 219 | +59 | |
| `clock_nanosleep_test` | 14/14 | 18,987 | 19,221 | +234 | |
| `clock_gettime_test` | 9/10 (1 skip) | 20,997 | 21,091 | +94 | |

The seven non-sleep Tier 0 binaries (`brk`, `clock_getres`, `sigaction`, `sigaltstack`, `sigprocmask`, `write`, `mmap`) measure a consistent **+39 ms to +71 ms** per-sandbox startup + execution overhead for `runsc --platform=systrap` over native host Linux (which includes per-invocation `runsc` container setup and teardown). Note: this per-binary table is a single-run baseline on virtualized WSL2; repeat runs reporting min–max spread will be taken once the `rvisor` column is populated before making latency-margin decisions.

### Raw Output (Commit `5a188b5`)

```text
$ cargo run --release -p rvisor-conformance -- verify target/conformance-bins/x86_64 --arch x86_64
Verified 263/263 binaries as fully static ELF (zero PT_INTERP, zero PT_DYNAMIC).

$ cargo run --release -p rvisor-conformance -- run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners all --runsc-platform systrap --jobs 16 --timeout 60
[run 9/9] clock_gettime_test -> passed (pass=9 fail=0 skip=1 20997ms)
[run 9/9] clock_gettime_test -> passed (pass=9 fail=0 skip=1 21091ms)

Conformance 3-Column Pass Rate (native | runsc | rvisor):
  native  binaries=9/9 (100.0%) | subtests=200/201 (99.5%) | wall=21.00s [platform=host]
  runsc   binaries=9/9 (100.0%) | subtests=200/201 (99.5%) | wall=21.09s [platform=systrap, runsc version release-20261123.2]
  rvisor  (empty: rvisor-warden not supplied (`--warden-bin` omitted))

$ cargo run --release -p rvisor-conformance -- run --bins-dir target/conformance-bins/x86_64 --preset vfs-proc --compare-runners all --runsc-platform systrap --jobs 16 --timeout 25
Conformance 3-Column Pass Rate (native | runsc | rvisor):
  native  binaries=9/11 (81.8%) | subtests=369/406 (90.9%) | wall=25.02s [platform=host]
  runsc   binaries=8/11 (72.7%) | subtests=396/406 (97.5%) | wall=25.03s [platform=systrap, runsc version release-20261123.2]
  rvisor  (empty: rvisor-warden not supplied (`--warden-bin` omitted))

$ cargo run --release -p rvisor-conformance -- run --bins-dir target/conformance-bins/x86_64 --preset threads-readiness-pty --compare-runners all --runsc-platform systrap --jobs 16 --timeout 25
Conformance 3-Column Pass Rate (native | runsc | rvisor):
  native  binaries=4/7 (57.1%) | subtests=167/176 (94.9%) | wall=25.02s [platform=host]
  runsc   binaries=4/7 (57.1%) | subtests=231/239 (96.7%) | wall=25.02s [platform=systrap, runsc version release-20261123.2]
  rvisor  (empty: rvisor-warden not supplied (`--warden-bin` omitted))

$ cargo run --release -p rvisor-conformance -- run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --jobs 16 --timeout 25
Conformance 3-Column Pass Rate (native | runsc | rvisor):
  native  binaries=194/263 (73.8%) | subtests=9677/11597 (83.4%) | wall=75.81s [platform=host]
  runsc   binaries=173/263 (65.8%) | subtests=9009/10671 (84.4%) | wall=78.67s [platform=systrap, runsc version release-20261123.2]
  rvisor  (empty: rvisor-warden not supplied (`--warden-bin` omitted))
```

### Decisions Made From These Measurements

1. **Rootless `runsc --platform=systrap` as the default `runsc` invocation:** Invoking `runsc` without `--rootless --ignore-cgroups` failed immediately on non-root hosts with `/sys/fs/cgroup/cgroup.subtree_control: permission denied`. Switching `RunnerKind::Runsc` to pass `--rootless --ignore-cgroups --network=none --platform=<platform> do -quiet` (defaulting `<platform>` to `systrap`) and canonicalizing binary/runfiles paths achieved `0` harness errors across all `263` binaries and matched native pass rates (`9/9`, `200/201`) on Tier 0.
2. **GoogleTest 1.18 stdout skipped-footer filtering:** Comparing `native` (`gtest_json`) against `runsc` (`gtest_stdout`, because `runsc do` mounts the host filesystem read-only with a tmpfs overlay) revealed that GoogleTest 1.18 prints a `[  SKIPPED ] N tests, listed below:` footer that previously double-counted skipped subtests. Filtering that footer brought `gtest_stdout` into exact agreement with `gtest_json` (`200/201` on Tier 0, `406` total subtests on Tier 1).
3. **Default timeout and Tier 0 guidance:** Keeping the CLI default timeout at `30s` covers all Tier 0 tests (`clock_gettime_test` finishes in `21.0s`, `clock_nanosleep_test` in `19.0s`), while a `25s` timeout keeps full 263-binary parallel sweeps under `80s` wall time on both `native` (`75.81s`) and `runsc` (`78.67s`).
4. **Pure-Rust ELF verification and parallel runner:** Verifying all `263` static ELFs takes `<20 ms`, and running `16` isolated worker threads with RAII `/proc/<pid>/task/*/children` cleanup cleanly reaps all `24`–`25` timed-out stress tests with zero leaked processes or temp directories.
