# rvisor-kernel-sys benchmarks

## F5: dynamic exec (`f5_dynamic_exec`)

```sh
cargo bench -p rvisor-kernel-sys --bench f5_dynamic_exec
```

- Commit: `3c3da6e` (branch `kernel-dynamic-elf`, F5 merged with `origin/main` `7e57eda`).
- Toolchain: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised), `CARGO_INCREMENTAL=0`.
- Machine: x86-64 AMD Ryzen 9 9950X3D (16C/32T), Ubuntu 24.04 under WSL2, Linux
  `6.18.58.1-microsoft-standard-WSL2`. The host is shared with other builds, so expect noise
  (run 1 below was visibly disturbed).
- Platform: `SeccompTrapPlatform` (x86-64). Guests: C programs built in the run with the
  host's `musl-gcc -O2`, dynamically linked, run through the host's `/lib/ld-musl-x86_64.so.1`
  fed to `load_elf64`. `native` runs the same binary on the host kernel.
- vDSO: the platform's `build_x86_64_vdso_image` page plus one calibrated `vvar` snapshot
  (`calibrate_tsc_freq_hz`, `compute_mult_shift`), mapped through pool extents at
  `X86_64_VVAR_PAGE` / `X86_64_VDSO_PAGE`. The platform's `install_x86_64_vdso` is `unsafe`,
  and Rule 4 forbids that in this crate's test and bench roots.
- `clock_gettime` ns/call is measured by the guest itself over 1,000,000 calls (50,000 for the
  trapping column), between two `CLOCK_MONOTONIC` reads; 5 runs per column. "clock traps/run"
  is the number of `clock_gettime` syscalls the run loop saw.
- Copy vs map: 21 runs of a hello-world per row. "load" is the time inside `load_elf64`
  (exe + interpreter). "run" is the run loop until exit, so it includes every page fault the
  guest takes. For `Content`, the two `FileContent`s are built before timing, as a file
  already in the page cache would be.

### Raw output, run 1

```
invariant TSC: true

clock_gettime(CLOCK_MONOTONIC), ns per call, 5 runs
column                         median        min        max  clock traps/run
native                           31.6       20.9       42.8                0
rvisor systrap, no vDSO        2827.7     2387.8     9679.5            50002
rvisor systrap, vDSO             23.3       21.0       23.7                0

dynamic musl hello (exe + ld-musl), microseconds, 21 runs
loader input                load median     load min   run median      run min
Bytes (copy)                     2688.5       1227.9       2524.9       1024.2
Content (map)                     467.1        209.6      20311.9      15364.1
```

### Raw output, run 2 (same commit, back to back)

```
invariant TSC: true

clock_gettime(CLOCK_MONOTONIC), ns per call, 5 runs
column                         median        min        max  clock traps/run
native                           22.6       18.7       26.7                0
rvisor systrap, no vDSO        2566.0     2159.7     9341.8            50002
rvisor systrap, vDSO             20.9       20.9       21.0                0

dynamic musl hello (exe + ld-musl), microseconds, 21 runs
loader input                load median     load min   run median      run min
Bytes (copy)                      967.8        813.4        494.5        226.6
Content (map)                     121.9        102.1       1008.6        750.8
```

### Decided

- **Map the platform vDSO for every guest that has one.** With `AT_SYSINFO_EHDR`, musl's
  `clock_gettime` takes 20.9-23.3 ns per call (median) and never traps. Without it every call
  traps and costs 2.57-2.83 µs. That is more than 100 times slower, far outside the spread.
  With the vDSO, the guest is on par with native (22.6-31.6 ns, WSL2's own vDSO).

### Not decided (interim)

- **Copy (`ElfImage::Bytes`) vs map (`ElfImage::Content`).** Both are implemented. Mapping makes
  `load_elf64` about 6-8x cheaper (median 122-467 µs vs 968-2689 µs). The guest then traps on
  each first touch of a file page, so its run is slower (1.0-20.3 ms vs 0.5-2.5 ms). End to end,
  map wins run 2 (1.13 ms vs 1.46 ms) and copy wins run 1 (5.2 ms vs 20.8 ms). The spread is
  wider than the gap, so nothing is decided. Mapping is also the only option that shares pages
  between processes and with the page cache, which this benchmark does not measure. Interim
  rule: callers pass `Content` when the file has a `FileContent` (ExtentFs images) and `Bytes`
  otherwise. To settle it: re-measure on a quiet host once file pages can be installed eagerly
  (the anonymous-memory question is Issue #200), and add memory per sandbox for N processes
  sharing one libc.
