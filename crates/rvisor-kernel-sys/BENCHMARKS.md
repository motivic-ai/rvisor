# rvisor-kernel-sys benchmarks

## F5: dynamic exec (`f5_dynamic_exec`)

```sh
cargo bench -p rvisor-kernel-sys --bench f5_dynamic_exec
```

- Commit: `89d623e` (branch `kernel-dynamic-elf`, F5 on top of `origin/main` `7e57eda`).
  At that commit the harness installed the vDSO with the platform's `install_x86_64_vdso`.
  Since `debfcb0` it maps the same `build_x86_64_vdso_image` page and a single calibrated
  `vvar` snapshot through pool extents instead, because Rule 4 forbids `unsafe` in test
  roots. The loader and guest code are unchanged. The re-run at `debfcb0` failed with ENOSPC
  (host disk full) and has **not** been run.
- Toolchain: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised), `CARGO_INCREMENTAL=0`.
- Machine: x86-64 AMD Ryzen 9 9950X3D (16C/32T), Ubuntu 24.04 under WSL2, Linux
  `6.18.58.1-microsoft-standard-WSL2`. Shared host with other builds running, so expect noise.
- Platform: `SeccompTrapPlatform` (x86-64). Guests: C programs built in the run with the
  host's `musl-gcc -O2`, dynamically linked, run through the host's `/lib/ld-musl-x86_64.so.1`
  fed to `load_elf64`. `native` runs the same binary on the host kernel.
- `clock_gettime` ns/call is measured by the guest itself over 1,000,000 calls (50,000 for the
  trapping column) between two `CLOCK_MONOTONIC` reads; 5 runs per column. "clock traps/run" is
  the number of `clock_gettime` syscalls the run loop saw.
- Copy vs map: 21 runs of a hello-world per row. "load" is the time inside `load_elf64`
  (exe + interpreter); "run" is the run loop until exit, so it includes every page fault the
  guest takes. For `Content`, the two `FileContent`s are built before timing, as a file already
  in the page cache would be.

### Raw output, run 1

```
invariant TSC: true

clock_gettime(CLOCK_MONOTONIC), ns per call, 5 runs
column                         median        min        max  clock traps/run
native                           19.8       19.3       20.1                0
rvisor systrap, no vDSO        2588.4     2249.3     2706.0            50002
rvisor systrap, vDSO             23.7       22.4       55.9                0

dynamic musl hello (exe + ld-musl), microseconds, 21 runs
loader input                load median     load min   run median      run min
Bytes (copy)                     1870.6       1258.9       2541.2        994.3
Content (map)                     364.8        141.2       8689.9       2028.3
```

### Raw output, run 2 (same commit, back to back)

```
invariant TSC: true

clock_gettime(CLOCK_MONOTONIC), ns per call, 5 runs
column                         median        min        max  clock traps/run
native                           20.1       19.3       32.0                0
rvisor systrap, no vDSO        2691.0     2484.1    10616.2            50002
rvisor systrap, vDSO             21.9       21.4       23.0                0

dynamic musl hello (exe + ld-musl), microseconds, 21 runs
loader input                load median     load min   run median      run min
Bytes (copy)                     1280.6        869.8        676.1        318.5
Content (map)                     161.2        107.7       2006.8        838.8
```

### Decided

- **Map the platform vDSO for every guest that has one.** With `AT_SYSINFO_EHDR`, musl's
  `clock_gettime` takes 22-24 ns per call and never traps, against 2.6-2.7 µs with a trap per
  call: more than 100 times faster, far outside the spread. It is close to native (20 ns),
  and native here is WSL2's own vDSO.

### Not decided (interim)

- **Copy (`ElfImage::Bytes`) vs map (`ElfImage::Content`).** Both are implemented. Mapping makes
  `load_elf64` 5-8x cheaper (161-365 µs vs 1281-1871 µs median), but the guest then takes a
  trap for each first touch of a file page, so the run is 3x slower (2.0-8.7 ms vs 0.7-2.5 ms).
  End to end, copying wins on both runs (1.96 ms vs 2.17 ms, and 4.4 ms vs 9.1 ms). The
  run-to-run spread, though, is as wide as the gap. Mapping is also the only option that
  shares pages between processes and with the page cache, which this benchmark does not
  measure. Interim rule: callers pass `Content` when the file has a `FileContent` (ExtentFs
  images) and `Bytes` otherwise. To settle it, re-measure once file pages can be installed
  eagerly (the anonymous-memory question is Issue #200), and add memory per sandbox for N
  processes sharing one libc.
