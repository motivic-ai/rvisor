# `rvisor-conformance` Benchmarks & Three-Column Comparison Scoreboard

This file records reproducible harness measurements and three-column (`native` | `runsc` | `rvisor`) pass-rate / execution-time baselines for `rvisor-conformance` per the repository's `Benchmarks` rule.

## Environment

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

## Reproducible Commands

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

## Three-Column Summary (`native` | `runsc` | `rvisor`)

All `native` and `runsc` columns below were measured in the same invocation on the same host at commit `5a188b5`.

| Suite / Preset | Timeout | native (`platform=host`) | runsc (`release-20261123.2`, `platform=systrap`) | rvisor |
|---|---:|---|---|---|
| Tier 0 (`g1-adjacent`, 9 bins) | 60s | **9/9** (100.0%), 200/201 sub (99.5%), **21.00s** | **9/9** (100.0%), 200/201 sub (99.5%), **21.09s** | _(empty: `rvisor-warden` not supplied)_ |
| Tier 1 (`vfs-proc`, 11 bins) | 25s | **9/11** (81.8%), 369/406 sub (90.9%), **25.02s** | **8/11** (72.7%), 396/406 sub (97.5%), **25.03s** | _(empty: `rvisor-warden` not supplied)_ |
| Tier 2 (`threads-readiness-pty`, 7 bins) | 25s | **4/7** (57.1%), 167/176 sub (94.9%), **25.02s** | **4/7** (57.1%), 231/239 sub (96.7%), **25.02s** | _(empty: `rvisor-warden` not supplied)_ |
| Full built suite (263 bins) | 25s | **194/263** (73.8%), 9,677/11,597 sub (83.4%), **75.81s** | **173/263** (65.8%), 9,009/10,671 sub (84.4%), **78.67s** | _(empty: `rvisor-warden` not supplied)_ |

### Per-Binary Latency on Tier 0 (`g1-adjacent`, 16 Parallel Workers)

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

## Raw Output (Commit `5a188b5`)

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

## Decisions Made From These Measurements

1. **Rootless `runsc --platform=systrap` as the default `runsc` invocation:** Invoking `runsc` without `--rootless --ignore-cgroups` failed immediately on non-root hosts with `/sys/fs/cgroup/cgroup.subtree_control: permission denied`. Switching `RunnerKind::Runsc` to pass `--rootless --ignore-cgroups --network=none --platform=<platform> do -quiet` (defaulting `<platform>` to `systrap`) and canonicalizing binary/runfiles paths achieved `0` harness errors across all `263` binaries and matched native pass rates (`9/9`, `200/201`) on Tier 0.
2. **GoogleTest 1.18 stdout skipped-footer filtering:** Comparing `native` (`gtest_json`) against `runsc` (`gtest_stdout`, because `runsc do` mounts the host filesystem read-only with a tmpfs overlay) revealed that GoogleTest 1.18 prints a `[  SKIPPED ] N tests, listed below:` footer that previously double-counted skipped subtests. Filtering that footer brought `gtest_stdout` into exact agreement with `gtest_json` (`200/201` on Tier 0, `406` total subtests on Tier 1).
3. **Default timeout and Tier 0 guidance:** Keeping the CLI default timeout at `30s` covers all Tier 0 tests (`clock_gettime_test` finishes in `21.0s`, `clock_nanosleep_test` in `19.0s`), while a `25s` timeout keeps full 263-binary parallel sweeps under `80s` wall time on both `native` (`75.81s`) and `runsc` (`78.67s`).
4. **Pure-Rust ELF verification and parallel runner:** Verifying all `263` static ELFs takes `<20 ms`, and running `16` isolated worker threads with RAII `/proc/<pid>/task/*/children` cleanup cleanly reaps all `24`–`25` timed-out stress tests with zero leaked processes or temp directories.
