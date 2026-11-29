# `rvisor-conformance` Benchmarks & Three-Column Comparison Scoreboard

This file records reproducible harness measurements and three-column (`native` | `runsc` | `rvisor`) pass-rate / execution-time baselines for `rvisor-conformance` per the repository's `Benchmarks` rule.

## x86-64 `rvisor` column and kernel work queue (commit `1f696ea`)

The first measurement of the `rvisor` column on x86-64. Every binary crashes before GoogleTest starts its first test, so the `rvisor` subtest count is `0/0`: no subtest ever runs, so no subtest result exists to count. These are the numbers as measured.

### Environment

- **Commit:** `1f696ea` (`origin/main` `0a18642` + this branch's `rvisor-conformance` change; the warden and kernel sources are those of `main` `0a18642`).
- **gVisor test source commit:** `bed29d1` (`bed29d1f9a74a74d98c112c3f0308177a522621c`, same as the earlier baseline).
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, x86-64, 768 KiB L1d, 16 MiB L2, 96 MiB L3, ~78 GiB RAM), Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM).
- **Shared host:** about 8 other agents were building and testing at the same time. Load average was 37 at the start and 61 at the end of the sweep (32 threads), so the latency numbers include contention noise. Each sweep ran once, so there is no spread to report.
- **Rust toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`.
- **C++ toolchain (static test build):** `g++ 13.3.0`, `cmake 3.28.3`, `ninja 1.11.1`. Pinned `abseil-cpp 20260817.0`, `googletest 1.18.0`.
- **`runsc`:** `release-20261123.2`, `--platform=systrap` (`--rootless --ignore-cgroups --network=none do -quiet`).
- **`rvisor`:** `target/release/rvisor-warden --run <elf>` (direct mode). The platform is `systrap` (`SeccompTrapPlatform`), the x86-64 default, and the column header records it.
- **Census tool:** `strace 6.8`.

### Commands

```sh
cargo build --release --bin rvisor-warden -p rvisor-warden
cargo run --release -p rvisor-conformance -- build --gvisor-dir <gvisor-checkout> --arch x86_64

# Tier 0
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 60
# Tier 1, Tier 2, full built suite
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset vfs-proc --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 25
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset threads-readiness-pty --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 25
cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 25 --matrix-json full.json

# Kernel work queue from the full-suite failures
cargo xtask conform triage --bins-dir target/conformance-bins/x86_64 --rvisor-json full.json --jobs 16 --timeout 25 --top 25
```

`--rvisor-platform systrap|kvm|ptrace|auto` selects the warden backend (it sets `RVISOR_PLATFORM`). Without the flag the warden inherits `RVISOR_PLATFORM` from the environment, or uses the host default when it is unset.

All five commands exited `0`. `build` produced `263/263` static ELFs (`pointer_auth_test` is arm64-only and was skipped) in `92.22s`.

### Three-column summary

| Suite / Preset | Timeout | native (`platform=host`) | runsc (`release-20261123.2`, `platform=systrap`) | rvisor (`platform=systrap`, `warden-mode=direct`) |
|---|---:|---|---|---|
| Tier 0 (`g1-adjacent`, 9 bins) | 60s | **9/9** (100.0%), 200/201 sub, **21.02s** | **9/9** (100.0%), 200/201 sub, **21.15s** | **0/9** (0.0%), 0/0 sub, **0.03s** (9 crashed) |
| Tier 1 (`vfs-proc`, 11 bins) | 25s | **9/11** (81.8%), 369/406 sub, **25.02s** | **8/11** (72.7%), 396/406 sub, **25.03s** | **0/11** (0.0%), 0/0 sub, **0.05s** (11 crashed) |
| Tier 2 (`threads-readiness-pty`, 7 bins) | 25s | **4/7** (57.1%), 167/176 sub, **25.01s** | **4/7** (57.1%), 231/239 sub, **25.03s** | **0/7** (0.0%), 0/0 sub, **0.04s** (7 crashed) |
| Full built suite (263 bins) | 25s | **196/263** (74.5%), 9,686/11,595 sub, **77.23s** | **171/263** (65.0%), 8,563/10,205 sub, **87.55s** | **0/263** (0.0%), 0/0 sub, **3.11s** (263 crashed) |

The status of every `rvisor` binary in all four runs is `crashed`. The warden exits with `139` (guest `SIGSEGV`), and the guest's last line is glibc's `The futex facility returned an unexpected error code.` Per-binary time to crash: Tier 0 `22–26 ms`, Tier 1 `25–49 ms`, Tier 2 `22–36 ms`, full suite `23–293 ms` (median `73 ms`).

#### Tier 0 per-binary latency (16 parallel workers, single run)

| Binary | native (ms) | runsc `systrap` (ms) | rvisor `systrap` (ms) |
|---|---:|---:|---:|
| `brk_test` | 19 | 89 | 22 (crashed) |
| `clock_getres_test` | 22 | 85 | 22 (crashed) |
| `sigaction_test` | 18 | 97 | 24 (crashed) |
| `sigaltstack_test` | 28 | 155 | 24 (crashed) |
| `sigprocmask_test` | 18 | 89 | 25 (crashed) |
| `write_test` | 19 | 135 | 25 (crashed) |
| `mmap_test` | 237 | 445 | 26 (crashed) |
| `clock_nanosleep_test` | 20,035 | 19,307 | 23 (crashed) |
| `clock_gettime_test` | 21,020 | 21,147 | 23 (crashed) |

The `rvisor` times measure warden start-up up to the guest's futex abort. They are not comparable to the other two columns, which run the whole test.

### Why every binary dies: the guest's syscall trace

Under `SeccompTrapPlatform` every guest syscall reaches the warden as a `SIGSYS`, so `strace` on the warden prints the guest's syscalls in order:

```sh
strace -f -qq -e trace=none -e signal=SIGSYS -o trace.txt target/release/rvisor-warden --run target/conformance-bins/x86_64/brk_test
grep -o 'si_syscall=__NR_[a-z0-9_]*' trace.txt | sed 's/si_syscall=__NR_//'
```

```text
The futex facility returned an unexpected error code.
exit 139
brk brk arch_prctl set_tid_address set_robust_list rseq prlimit64 readlinkat getrandom clock_gettime clock_gettime brk brk brk mprotect futex writev mmap rt_sigprocmask gettid getpid tgkill rt_sigaction gettid getpid tgkill
```

`open_test` gives the identical sequence. glibc tolerates `ENOSYS` from `set_robust_list`, `rseq`, `prlimit64`, `readlinkat` and `getrandom`. The first `futex` that returns `ENOSYS` is fatal. `__libc_fatal` then calls `abort()`, which raises `SIGABRT` with `tgkill`. `tgkill` is not registered either, so the abort falls through to a `SIGSEGV`. That is why the exit code is `139` rather than `134`.

### Kernel work queue (`triage`, full suite)

`triage` runs each binary natively under `strace -f -c`, drops the single `execve` that strace itself makes to start the tracee, and subtracts the syscalls that have a handler in `rvisor-kernel-sys`'s x86-64 table (`52` at this commit). It then ranks the missing syscalls by how many binaries that fail under `rvisor` use them. The last column counts the binaries whose every natively-used syscall would be registered once ranks `1..k` exist. That is an upper bound on what could start passing, because a registered handler can still have incomplete semantics.

```text
Conformance triage (263 binaries not passing under rvisor; native `strace -f -c` census vs 52 syscalls registered in rvisor-kernel-sys for x86_64):
  traced: 263 (26 hit the 25s timeout, partial census; no trace from: [])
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
| 9 | `unlink` | 87 | 55 |
| 10 | `capget` | 84 | 77 |
| 11 | `newfstatat` | 82 | 78 |
| 12 | `clone` | 80 | 78 |
| 13 | `wait4` | 80 | 81 |
| 14 | `chmod` | 65 | 83 |
| 15 | `clone3` | 64 | 83 |
| 16 | `madvise` | 62 | 86 |
| 17 | `clock_nanosleep` | 55 | 97 |
| 18 | `pipe2` | 49 | 98 |
| 19 | `getdents64` | 36 | 98 |
| 20 | `mkdir` | 36 | 98 |
| 21 | `rmdir` | 36 | 98 |
| 22 | `prctl` | 35 | 98 |
| 23 | `kill` | 27 | 98 |
| 24 | `dup` | 26 | 98 |
| 25 | `lseek` | 26 | 99 |

Ranks 1–7 tie at 263 (every binary uses them) and are listed alphabetically. Read against the trace above, the order of work is:

1. **`futex`**: kills all 263 binaries today, before any test runs.
2. **`tgkill`**: 26 binaries, rank 25 in a second `--top 40` run at this commit. It is needed so that `abort()` delivers `SIGABRT` and guest failures report correctly.
3. **The rest of the glibc/GoogleTest start-up set** used by every binary: `fstat`, `getrandom`, `prlimit64`, `readlinkat`, `rseq`, `set_robust_list`, then `getcwd` (258). After ranks 1–8, `51` binaries have every syscall they use registered.
4. **Then by count:** `unlink`, `capget`, `newfstatat`, `clone`/`clone3` + `wait4` (fork-based tests), `chmod`, `madvise`, `clock_nanosleep` (it lifts coverage from `86` to `97`), `pipe2`, and the `getdents64`/`mkdir`/`rmdir` directory set.

Run to run, the census moves by about one binary per row. The second `--top 40` run traced 262/263: `sigstop_test` left no trace, and 27 binaries hit the timeout. Timing-dependent tests take different paths, and the signal tests occasionally take the tracer down with them. Further limits: it covers syscalls only, not ioctls, `/proc` files or flag-level semantics. For the 26 binaries that hit the 25s timeout under strace, the census is partial. Usage is measured natively, so a binary may take a different path under rvisor once it gets further.

### Raw output (commit `1f696ea`)

```text
$ cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset g1-adjacent --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 60
[run 9/9] clock_gettime_test -> passed (pass=9 fail=0 skip=1 21020ms)
[run 9/9] clock_gettime_test -> passed (pass=9 fail=0 skip=1 21147ms)
[run 1/9] brk_test -> crashed (pass=0 fail=0 skip=0 22ms)
[run 2/9] clock_getres_test -> crashed (pass=0 fail=0 skip=0 22ms)
[run 3/9] clock_gettime_test -> crashed (pass=0 fail=0 skip=0 23ms)
[run 4/9] clock_nanosleep_test -> crashed (pass=0 fail=0 skip=0 23ms)
[run 5/9] sigaltstack_test -> crashed (pass=0 fail=0 skip=0 24ms)
[run 6/9] sigaction_test -> crashed (pass=0 fail=0 skip=0 24ms)
[run 7/9] sigprocmask_test -> crashed (pass=0 fail=0 skip=0 25ms)
[run 8/9] write_test -> crashed (pass=0 fail=0 skip=0 25ms)
[run 9/9] mmap_test -> crashed (pass=0 fail=0 skip=0 26ms)

Conformance 3-Column Pass Rate (native | runsc | rvisor):
  native  binaries=9/9 (100.0%) | subtests=200/201 (99.5%) | wall=21.02s [platform=host]
  runsc   binaries=9/9 (100.0%) | subtests=200/201 (99.5%) | wall=21.15s [platform=systrap, runsc version release-20261123.2]
  rvisor  binaries=0/9 (0.0%) | subtests=0/0 (n/a) | wall=0.03s [platform=systrap, warden-mode=direct, rvisor-warden 0.1.0]

$ cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset vfs-proc --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 25
Conformance 3-Column Pass Rate (native | runsc | rvisor):
  native  binaries=9/11 (81.8%) | subtests=369/406 (90.9%) | wall=25.02s [platform=host]
  runsc   binaries=8/11 (72.7%) | subtests=396/406 (97.5%) | wall=25.03s [platform=systrap, runsc version release-20261123.2]
  rvisor  binaries=0/11 (0.0%) | subtests=0/0 (n/a) | wall=0.05s [platform=systrap, warden-mode=direct, rvisor-warden 0.1.0]
$ cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --preset threads-readiness-pty --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 25
Conformance 3-Column Pass Rate (native | runsc | rvisor):
  native  binaries=4/7 (57.1%) | subtests=167/176 (94.9%) | wall=25.01s [platform=host]
  runsc   binaries=4/7 (57.1%) | subtests=231/239 (96.7%) | wall=25.03s [platform=systrap, runsc version release-20261123.2]
  rvisor  binaries=0/7 (0.0%) | subtests=0/0 (n/a) | wall=0.04s [platform=systrap, warden-mode=direct, rvisor-warden 0.1.0]
$ cargo xtask conform run --bins-dir target/conformance-bins/x86_64 --compare-runners all --runsc-platform systrap --warden-bin target/release/rvisor-warden --jobs 16 --timeout 25
Conformance 3-Column Pass Rate (native | runsc | rvisor):
  native  binaries=196/263 (74.5%) | subtests=9686/11595 (83.5%) | wall=77.23s [platform=host]
  runsc   binaries=171/263 (65.0%) | subtests=8563/10205 (83.9%) | wall=87.55s [platform=systrap, runsc version release-20261123.2]
  rvisor  binaries=0/263 (0.0%) | subtests=0/0 (n/a) | wall=3.11s [platform=systrap, warden-mode=direct, rvisor-warden 0.1.0]
```

Full-suite breakdown (binaries passed / failed / crashed / timed out / skipped; subtests passed / failed / skipped / crashed):

- native: 196 / 11 / 4 / 24 / 28; 9,686 / 106 / 1,775 / 28
- runsc: 171 / 32 / 6 / 28 / 26; 8,563 / 395 / 1,213 / 34
- rvisor: 0 / 0 / 263 / 0 / 0; 0 / 0 / 0 / 0

The `ptrace` and `kvm` backends were also checked on Tier 0 (`--compare-runners rvisor --rvisor-platform ptrace|kvm`), with the same command at the same commit. Both gave `0/9` with the same futex abort (`wall=0.08s` on ptrace, `0.23s` on kvm). KVM here is nested under WSL2, so its timing is not representative.

### Decisions from these measurements

1. **The rvisor column records the warden platform.** The header and Markdown now say `platform=<systrap|kvm|ptrace>, warden-mode=<direct|control-socket>`. The platform comes from `--rvisor-platform`, else from `RVISOR_PLATFORM`, else from the host default.
2. **The kernel work queue is the `triage` table above**, headed by `futex`. The census is a committed subcommand, so the queue can be regenerated from any later commit with the one command above.
3. **Harness invocation is correct as is.** Every rvisor result parses (`gtest_stdout`, status `crashed`, signal `11` decoded from exit `139`, guest diagnostic captured), and nothing in the runner flags needed changing.

### Not run or not verified

- arm64: this machine is x86-64 only.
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
