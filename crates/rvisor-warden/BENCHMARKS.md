# Benchmarks (`rvisor-warden`)

## Platform Dispatch Strategy (`platform_dispatch`)

Compares three strategies for how kernel crates hold and invoke `rvisor_kernel_core::Platform::run`:
1. Generic monomorphized `P: Platform` with associated `Space`/`Vcpu` types.
2. Object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` handles.
3. Closed 3-variant enum dispatch (`ptrace`, `seccomp-trap`, `kvm`).

- **Command:** `cargo bench -p rvisor-warden --bench platform_dispatch`
- **Commit:** `bcaa39b31ebbdafdc257c36da951c2dd26ac1a87`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release` optimizations)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL 3.0.5, **Linux `6.18.58.1-microsoft-standard-WSL2`**
- **Exit status:** `0`

### Raw Output

```text
Platform dispatch microbenchmark (100000000 iters/trial, 3 trials)
generic_monomorphized: median=0.797 ns/call (min=0.791, max=0.800)
dyn_opaque_handles:    median=1.594 ns/call (min=1.587, max=1.619, delta=+0.797 ns)
enum_dispatch:         median=0.995 ns/call (min=0.987, max=0.995, delta=+0.198 ns)
```

### Decision

Select **object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` handles** (agreed with `platform-arm64` and `platform-x86` in Issue #2 / #20 / PR #46):
- Costs **`+0.797 ns/call`** over monomorphized generics (tight spread: `1.587–1.619 ns` vs `0.791–0.800 ns`), negligible compared to guest trap/syscall latencies (`us`-scale).
- Respects Rule H1 (a closed enum in `rvisor-kernel-core` cannot hold backend types defined in `rvisor-kernel-platform`), avoids `<P: Platform>` monomorphization bloat across all kernel crates, lets `rvisor-warden` choose backends at runtime, and cleanly decouples `ptrace` tracer-thread affinity from `Vcpu: Send`.

---

## 3-Column Cold-Start & Live 16 MiB Guest Snapshot / Lazy Pager Restore (`snapshot_runsc_bench`)

Head-to-head comparison of the exact same static x86-64 guest ELF64 binaries across native Linux, gVisor `runsc`, and live `rvisor-warden` (`PtracePlatform` and `KvmPlatform`), including:
- 4 MiB cold start-up across native Linux, `runsc --platform=systrap --rootless do`, and `rvisor-warden` (`Ptrace` CLI/in-process and `KVM` in-process).
- Real unprivileged 16 MiB `runsc` OCI `checkpoint` / `restore` (`--background=true --detach`, `--background=false --detach`, and foreground exit-0 verification) inside a single Linux user+mount namespace (`unshare -Urm`) running the **exact same 16 MiB guest ELF64 binary** as `rvisor-warden`.
- Live 16 MiB `rvisor-warden` STW `Full` / `Delta` (64 KiB dirty) snapshots and cold lazy / `BlobProfile`-preloaded / `RestoreMode::Clone` restores over `PagerClientBlobStore` (`rvisor-ring` shared-memory IPC).

- **Command:** `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1`, run 3 times back to back (`timeout 1800` around each)
- **Commit:** `12bd780` (all 3 runs, zero code diff)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`opt-level = 3`)
- **Comparator:** gVisor `runsc version release-20261123.2`, `--platform=systrap --ignore-cgroups --network=none` (`--rootless do -quiet` for cold start; OCI `create`/`start`/`checkpoint`/`restore` inside one unprivileged `unshare -Urm` session for 16 MiB checkpoint/restore). `runsc --platform=kvm` was not measured.
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL 3.0.5, **Linux `6.18.58.1-microsoft-standard-WSL2`**, nested `/dev/kvm` enabled
- **Host load:** shared with other builds; 1-minute load average 34.0 to 42.5 on 32 hardware threads during the runs (oversubscribed). Expect wide spreads.
- **Exit status:** `0` for each of the 3 runs (`1 passed; 0 failed; 1 filtered out`); `ps` afterwards showed no `runsc` process referring to the benchmark's temp root dirs.

Measurement notes:
- Every `runsc` command in the checkpoint/restore session runs as `timeout -k 2 <t> runsc ...` from the session shell, so the `runsc` cells include one extra `timeout(1)` exec. The rvisor cells are measured in-process and do not.
- `rvisor-warden --run` now defaults to `SeccompTrapPlatform` on x86-64 (#217); the bench pins `RVISOR_PLATFORM=ptrace` so the subprocess cell stays in the `rvisor (Ptrace)` column.

### Raw Output (Commit `12bd780`, Run 1 of 3)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 2.71 ms (2.58..3.14) | 73.52 ms (73.15..136.51) | 115.82 ms (99.21..155.22) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 82.21 ms (80.17..276.04) | 63.11 ms (44.39..65.51) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 92.12 ms (85.11..103.74) | 1.87 ms (1.85..2.04) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 41.23 ms (36.86..447.17) | 133.35 ms (129.11..161.49) | 46.85 ms (32.20..60.86) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 2.29 ms (1.62..3.34) | 1.21 ms (1.21..1.28) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 6.00 ms (4.08..11.44) | 3.70 ms (3.08..6.16) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 131.65 ms (65.46..324.80) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 93.78 ms (61.45..300.68) | 13.64 ms (8.79..28.33) | 10.14 ms (6.24..14.54) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 96.94 ms (65.55..303.07) | 346.39 ms (327.76..1225.63) | 395.23 ms (273.57..482.73) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 70.91 ms (58.09..1075.60) | 28.10 ms (19.16..32.53) | 18.43 ms (14.05..19.14) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 68.37 ms (57.71..314.62) | 36.38 ms (20.01..36.82) | 18.97 ms (14.58..19.14) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 71.56 ms (59.76..318.84) | 327.93 ms (251.32..630.39) | 189.62 ms (166.64..215.76) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 31.37 ms (16.78..159.94) | 9.68 ms (5.84..16.58) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 265.17 ms (239.21..481.56) | 207.49 ms (147.57..218.14) |

runsc_details:  ckpt_total=16840505 B (checkpoint.img=46541 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=165.55 ms (74.58..1701.10)
ptrace_details: full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
```

### Raw Output (Commit `12bd780`, Run 2 of 3)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 2.99 ms (2.86..3.08) | 64.51 ms (64.21..88.63) | 108.16 ms (99.40..201.97) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 130.89 ms (123.97..143.48) | 42.86 ms (42.10..43.41) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 154.28 ms (92.43..251.17) | 1.44 ms (1.43..4.10) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 23.18 ms (22.19..37.88) | 210.00 ms (129.21..330.53) | 24.57 ms (16.66..34.47) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.73 ms (1.57..1.74) | 1.19 ms (1.18..1.21) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 3.93 ms (3.86..3.93) | 3.10 ms (2.98..3.35) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 50.23 ms (45.56..53.51) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 51.48 ms (45.50..52.89) | 10.13 ms (7.84..10.28) | 8.24 ms (6.93..8.26) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 53.25 ms (47.53..55.52) | 609.34 ms (262.35..1146.97) | 223.67 ms (210.35..227.15) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 46.00 ms (42.19..57.24) | 22.18 ms (19.79..32.95) | 8.57 ms (8.15..11.78) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 45.11 ms (42.10..55.26) | 22.97 ms (20.63..33.42) | 9.04 ms (8.46..12.46) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 46.87 ms (44.61..57.20) | 543.75 ms (286.75..692.56) | 153.76 ms (129.91..176.96) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 14.88 ms (8.84..39.08) | 5.23 ms (4.57..5.48) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 362.66 ms (242.38..693.42) | 170.46 ms (168.42..180.98) |

runsc_details:  ckpt_total=16840436 B (checkpoint.img=46472 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=55.84 ms (54.89..71.77)
ptrace_details: full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
```

### Raw Output (Commit `12bd780`, Run 3 of 3)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 1.91 ms (1.83..1.91) | 46.65 ms (44.60..49.48) | 268.95 ms (256.63..279.93) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 267.06 ms (254.43..270.31) | 29.09 ms (27.87..34.72) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 382.42 ms (133.25..418.17) | 1.18 ms (1.13..1.25) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 53.06 ms (52.10..71.73) | 447.19 ms (175.06..472.95) | 14.45 ms (13.47..22.65) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 2.51 ms (1.51..2.56) | 0.90 ms (0.88..0.99) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 3.72 ms (3.66..4.34) | 2.60 ms (2.28..3.04) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 113.44 ms (108.61..159.28) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 118.06 ms (101.91..155.70) | 10.09 ms (5.41..10.26) | 5.36 ms (3.98..6.05) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 118.06 ms (105.63..159.74) | 799.50 ms (692.27..803.09) | 148.02 ms (131.45..249.37) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 121.05 ms (114.30..137.71) | 15.60 ms (14.04..16.41) | 6.44 ms (5.47..15.75) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 114.48 ms (110.80..131.50) | 16.33 ms (14.98..17.23) | 6.89 ms (5.91..19.53) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 123.80 ms (120.97..137.03) | 668.16 ms (449.08..694.29) | 112.52 ms (105.69..207.64) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 11.30 ms (9.54..39.97) | 3.19 ms (3.09..7.17) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 558.21 ms (271.29..719.98) | 116.62 ms (115.67..216.40) |

runsc_details:  ckpt_total=16840507 B (checkpoint.img=46543 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=134.97 ms (96.01..148.38)
ptrace_details: full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
```

### Spread Across the 3 Runs (medians per run, `12bd780`)

| Metric | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|
| Full 16 MiB STW pause | — (synchronous; see total) | 92.12 / 154.28 / 382.42 ms | 1.87 / 1.44 / 1.18 ms |
| Full 16 MiB total | 41.23 / 23.18 / 53.06 ms | 133.35 / 210.00 / 447.19 ms | 46.85 / 24.57 / 14.45 ms |
| Delta 64 KiB STW pause | — (no delta) | 2.29 / 1.73 / 2.51 ms | 1.21 / 1.19 / 0.90 ms |
| Lazy/bg restore, time to RESUMED | 93.78 / 51.48 / 118.06 ms | 13.64 / 10.13 / 10.09 ms | 10.14 / 8.24 / 5.36 ms |
| Warm/eager restore, time to RESUMED | 68.37 / 45.11 / 114.48 ms | 36.38 / 22.97 / 16.33 ms | 18.97 / 9.04 / 6.89 ms |
| Lazy/bg restore, full 16 MiB verify | 96.94 / 53.25 / 118.06 ms | 346.39 / 609.34 / 799.50 ms | 395.23 / 223.67 / 148.02 ms |
| Warm/eager restore, full 16 MiB verify | 71.56 / 46.87 / 123.80 ms | 327.93 / 543.75 / 668.16 ms | 189.62 / 153.76 / 112.52 ms |

### Earlier Run (Commit `a3c0cf7`, quieter host, 1 run of 3 trials)

Kept as the source for finding 2 below; at this commit `rvisor-warden --run` still defaulted to `PtracePlatform`. Not comparable with the `12bd780` runs above (different day and host load).

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 1.71 ms (1.71..1.78) | 36.33 ms (35.64..37.21) | 189.67 ms (189.13..191.14) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 188.62 ms (184.36..193.45) | 27.02 ms (25.89..27.56) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 265.69 ms (257.08..298.27) | 0.89 ms (0.76..1.00) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 15.55 ms (14.97..16.81) | 288.88 ms (275.59..336.09) | 10.50 ms (10.33..16.83) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.66 ms (1.60..1.82) | 0.80 ms (0.74..0.81) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 2.66 ms (2.64..2.77) | 1.90 ms (1.83..2.06) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 36.23 ms (33.65..38.23) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 35.96 ms (33.21..36.65) | 5.66 ms (4.52..6.21) | 4.51 ms (4.36..4.70) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 37.82 ms (35.46..38.27) | 502.61 ms (487.60..530.62) | 117.47 ms (115.71..122.08) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 35.66 ms (33.60..36.03) | 12.04 ms (10.59..12.85) | 5.93 ms (5.70..6.15) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 35.33 ms (32.86..35.49) | 12.87 ms (11.14..13.37) | 6.39 ms (6.28..6.51) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 37.12 ms (34.96..37.26) | 473.67 ms (464.16..474.41) | 90.84 ms (88.77..91.03) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 5.18 ms (4.57..5.78) | 3.30 ms (3.26..3.69) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 468.11 ms (458.37..489.27) | 95.64 ms (92.08..100.74) |

runsc_details:  ckpt_total=16840437 B (checkpoint.img=46473 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=40.16 ms (38.62..40.60)
ptrace_details: full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
```

### Benchmark-Driven Decisions & Findings

1. **`ExtentPool::with_min_slab_pages(512)` (2 MiB slabs) in `rvisor-warden`:** Without slab pooling, 4 MiB+ demand-zero guests allocated one `memfd` per 4 KiB page and immediately failed with `EMFILE` (`errno 24`) under `ulimit -n = 1024` (and would exceed Linux KVM's memslot limit). 2 MiB slabs reduce a 16 MiB guest from 4,096 `memfd` FDs to 8 FDs with `live_frames_after_teardown == 0`.
2. **Contiguous `WarmPageCache` batching:** `0097767` and `7896fd3` are pre-squash commits of PR #187 (squash-merged to `main` as `9a8a390`); both were measured on this machine in back-to-back runs. At `0097767`, single-page `WarmPageCache` hits (`alloc_extent(1)`) regressed against 64-page cold fetch-unit batches (`Ptrace` warm `772.39 ms` vs cold `507.73 ms`; `KVM` warm `104.30 ms` vs cold `115.81 ms`). `7896fd3` coalesces consecutive warm-cached pages up to `fetch_unit_pages` (64 pages = 256 KiB). The `a3c0cf7` run above, which contains that change, measured warm 16 MiB verify at **`473.67 ms`** on `Ptrace` and **`90.84 ms`** on `KVM` (vs cold lazy `117.47 ms`), with `4,098` warm cache hits and `0` cold demand reads. In all 3 `12bd780` runs warm verify stays below cold lazy verify on `KVM` (`189.62` vs `395.23`, `153.76` vs `223.67`, `112.52` vs `148.02` ms).
3. **Head-to-head `rvisor (KVM)` vs `runsc (systrap)` 16 MiB snapshot & restore (`12bd780`, 3 runs):** Only gaps that hold in every run, with non-overlapping ranges, count as decided here.
   - **Decided: STW pause.** `rvisor (KVM)` Full STW pause medians are `1.18` to `1.87 ms` (all 9 trials at most `4.10 ms`). `runsc checkpoint` is synchronous, so the guest is stopped for the whole command: medians `23.18` to `53.06 ms` (min `22.19 ms`).
   - **Decided: incremental delta.** `rvisor (KVM)` captures the `17` dirty pages (`69,632 B` data + `1,685 B` index, reusing `4,082` clean pages) at `0.90` to `1.21 ms` STW median. `runsc` has no incremental checkpoint and rewrites the full image every time (`16,840,436` to `16,840,507 B`).
   - **Decided: time to `RESUMED`.** `rvisor (KVM)` cold lazy restore medians `5.36` to `10.14 ms` (max `14.54 ms`) vs `runsc --background=true` medians `51.48` to `118.06 ms` (min `45.50 ms`); warm `BlobProfile` restore `6.89` to `18.97 ms` vs `runsc --background=false` `45.11` to `114.48 ms`.
   - **Not decided: Full snapshot total.** `rvisor (KVM)` `14.45` to `46.85 ms` vs `runsc` `23.18` to `53.06 ms`; the spread is wider than the gap.
   - **Mostly `runsc`: full 16 MiB verify after restore.** Lazy/bg: `runsc` median is lower in all 3 runs (`53.25` to `118.06 ms` vs `rvisor (KVM)` `148.02` to `395.23 ms`). Warm/eager: `runsc` is lower in runs 1 and 2 (`71.56` vs `189.62`, `46.87` vs `153.76 ms`) but not in run 3 (`123.80` vs `112.52 ms`), so that row is not decided. Once resumed, `runsc` finishes touching and verifying all 4,096 pages within a few ms (verify median minus RESUMED median: `0` to `9.3 ms`), because `restore` loads `pages.img` into the sentry's memory file up front, so guest touches after resume are ordinary host page-table faults on already populated memory. `rvisor (KVM)` restores lazily: each first touch of a page exits the guest (EPT violation, a VMEXIT handled by the warden in userspace), which resolves it from the pager in 64-page fetch units and maps it. Preloaded `WarmPageCache` pages are still mapped on first touch rather than during preload, so eager mapping of preloaded pages into guest memory is the next optimization for full-working-set restore.
   - **`runsc` background vs eager restore on 16 MiB:** within noise of each other in every run, as expected with `pages.img` warm in the host page cache right after `checkpoint`.
4. **Methodology note on `CLOCK_REALTIME` wait loop:** gVisor `runsc` pauses `CLOCK_MONOTONIC` across `checkpoint`/`restore`, so a single `nanosleep(500ms)` would sleep the remaining duration after restore even after waiting on the host. The shared 16 MiB guest therefore computes a `CLOCK_REALTIME` deadline *before* printing `P1` and then waits on it in 250 us `nanosleep` steps, so a checkpoint taken right after `P1` cannot shift the deadline, and both runtimes run the **exact same ELF binary** and resume immediately (`<= 0.25 ms` residual) once the host has waited past it.
5. **Not verified on this host:** `runsc --platform=kvm` (only `systrap` was measured), cold-storage / remote-S3-backed restore for either runtime (both read from the host page cache here), bare-metal non-nested KVM (WSL2 KVM is nested), bare-metal `arm64`, and any run on an idle host.

---

## Spawn-to-Ready through `rvisor-worker`: cold boot vs clone from a manifest (`manifest_spawn`, M3 S6)

An in-process `rvisor-worker` drives real `rvisor-warden` processes (default `SeccompTrapPlatform`). The test plays the control plane. It cold-boots one `spinloop` template, takes a live `Fork` snapshot of it through `SnapshotRequest`, and then alternates per spawn between a cold boot (`SpawnSource::ColdBoot`) and a clone (`SpawnSource::Manifest`, `SpawnMode::Clone`). Each spawn is timed from writing its `SpawnBatch` to reading its `SpawnReadyEvent(Ready)`; the sandbox is then terminated and its exit acked outside the timed window. Each trial is 100 spawns per kind, 3 trials in one invocation. p99 is nearest-rank.

- **Command:** `cargo test --release -p rvisor-warden --test manifest_spawn -- --ignored --nocapture`
- **Commit:** `304b718` (the run used a worktree identical to it, which was committed straight after the run with no edits)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. The host was shared: load average was about 40–45 from sibling agents' builds, and the root volume was intermittently full.
- **Exit status:** `0`

### Raw Output

```text
spawn-to-Ready through rvisor-worker, spinloop guest, 100 spawns per kind per trial
trial 1: cold_boot p50=69.48 ms p99=133.55 ms | clone p50=59.92 ms p99=608.66 ms
trial 2: cold_boot p50=82.59 ms p99=140.36 ms | clone p50=70.61 ms p99=123.49 ms
trial 3: cold_boot p50=62.04 ms p99=377.25 ms | clone p50=54.75 ms p99=1095.83 ms
```

Three more invocations at `304b718` did not finish. The host volume hit ENOSPC, the worker's journal writes failed, and the worker closed its connection. Their completed trials agree with the run above (cold boot p50 60.6–79.5 ms, clone p50 55.6–69.9 ms) and are not counted.

### Decision

Nothing is decided. Clone p50 is 55–71 ms and cold boot p50 is 62–83 ms; the spread between trials is wider than the gap, and p99 is dominated by host load. Both paths share the same fixed cost: spawning a warden process, the worker's connect backoff, and host init. The restore step does not stand out at this size. The comparison against `runsc` restore belongs in the e2e bench in `rvisor-bench`, on a quiet host.

---

## Guest `clock_gettime(CLOCK_MONOTONIC)` through the vDSO (`vdso_clock`)

Guest-side cost per call of a static musl arm64 guest (`fixtures/vdso_clock.rs`) reading `CLOCK_MONOTONIC`: natively on the container kernel vs under in-process `rvisor-warden` (`RunningSandbox::launch_native`, default arm64 backend `PtracePlatform` at this commit), each through musl's `clock_gettime` (which resolves `__kernel_clock_gettime@LINUX_2.6.39` from `AT_SYSINFO_EHDR`) and as a raw `svc #0`. Timing is the guest's own (`clock_gettime` around the loop), so it is what guest code pays.

- **Command:** `cargo bench -p rvisor-warden --bench vdso_clock` (run twice back to back; each invocation runs 5 interleaved trials)
- **Commit:** `5c20421`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (optimised); fixture built by the bench's loader (`rustc -O`, `aarch64-unknown-linux-musl`, `+crt-static`)
- **Machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB) running Docker Desktop `rvisor-dev:arm64`: `Linux 6.12.54-linuxkit aarch64`, 11 vCPUs, 7.7 GiB RAM, `CNTFRQ_EL0 = 24 MHz`, default Docker seccomp. Shared VM: another agent's `cargo test` container was running during both invocations.
- **Exit status:** `0` both invocations
- **Not measured:** gVisor `runsc` column (no `runsc` in this VM; arm64 hardware request tracked on issue #14 / #229); `SeccompTrapPlatform` as the warden backend (not the arm64 default at this commit, see PR #269).

### Raw Output

```text
##### invocation 1
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 warden
trial 1: native Linux, musl vDSO             22.97 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall          237.85 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden, musl vDSO            26.34 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden, raw syscall      110940.91 ns/call  (run-loop syscall exits: 20003)
trial 2: native Linux, musl vDSO             23.04 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall          236.55 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden, musl vDSO            26.47 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden, raw syscall      112026.43 ns/call  (run-loop syscall exits: 20003)
trial 3: native Linux, musl vDSO             23.03 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall          237.97 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden, musl vDSO            26.48 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden, raw syscall      115371.28 ns/call  (run-loop syscall exits: 20003)
trial 4: native Linux, musl vDSO             24.36 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall          241.72 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden, musl vDSO            27.31 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden, raw syscall      117676.24 ns/call  (run-loop syscall exits: 20003)
trial 5: native Linux, musl vDSO             23.07 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall          237.33 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden, musl vDSO            26.51 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden, raw syscall      113642.65 ns/call  (run-loop syscall exits: 20003)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 23.04 | 22.97 | 24.36 |
| native Linux, raw syscall | 237.85 | 236.55 | 241.72 |
| rvisor-warden, musl vDSO | 26.48 | 26.34 | 27.31 |
| rvisor-warden, raw syscall | 113642.65 | 110940.91 | 117676.24 |
##### invocation 2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 warden
trial 1: native Linux, musl vDSO             22.99 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall          238.12 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden, musl vDSO            26.39 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden, raw syscall      110399.17 ns/call  (run-loop syscall exits: 20003)
trial 2: native Linux, musl vDSO             23.08 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall          235.50 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden, musl vDSO            26.49 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden, raw syscall      110445.82 ns/call  (run-loop syscall exits: 20003)
trial 3: native Linux, musl vDSO             23.21 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall          236.68 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden, musl vDSO            26.84 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden, raw syscall      111909.48 ns/call  (run-loop syscall exits: 20003)
trial 4: native Linux, musl vDSO             22.95 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall          236.68 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden, musl vDSO            26.52 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden, raw syscall      108104.31 ns/call  (run-loop syscall exits: 20003)
trial 5: native Linux, musl vDSO             24.83 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall          254.88 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden, musl vDSO            26.76 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden, raw syscall       99463.80 ns/call  (run-loop syscall exits: 20003)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 23.08 | 22.95 | 24.83 |
| native Linux, raw syscall | 236.68 | 235.50 | 254.88 |
| rvisor-warden, musl vDSO | 26.52 | 26.39 | 26.84 |
| rvisor-warden, raw syscall | 110399.17 | 99463.80 | 111909.48 |
```

### Findings

- Under the warden a musl `clock_gettime(CLOCK_MONOTONIC)` costs **26.48 / 26.52 ns** (medians of the two invocations; all 10 trials 26.34–27.31 ns), against **23.04 / 23.08 ns** for the host kernel's own vDSO on the same machine (+3.4 ns, in line with the +3.6 ns that `rvisor-kernel-platform/BENCHMARKS_VDSO.md` measured for the same vDSO outside the warden), and **~110 µs** when the same read traps through `PtracePlatform` (medians 113,642.65 / 110,399.17 ns; spread 99.5–117.7 µs): about **4,200x** less per call. The spread on each vDSO row is far smaller than the gap between rows.
- Run-loop syscall exits stay at **3** (musl start-up and exit) whatever the vDSO call count; the raw-syscall rows add exactly one exit per call. `tests/vdso_arm64.rs` asserts the same thing (0 extra exits for 10,000 calls).
- Decision: guests get the vDSO by default on Linux arm64 (`rvisor-warden/src/vdso.rs`).

## x86-64 Guest `clock_gettime(CLOCK_MONOTONIC)`: vDSO vs Trap on Every Backend, vs `runsc` (`vdso_clock`)

This uses the same bench and fixture as the arm64 section above, extended on x86-64 with one row pair per native backend (`SeccompTrapPlatform`, `PtracePlatform`, `KvmPlatform`) and a `runsc --rootless --network=none --platform=systrap do` row pair on the same binary. All rows come from one invocation.

- **Command:** `cargo bench -p rvisor-warden --bench vdso_clock`, run 5 times back to back (each invocation: 5 interleaved trials per row; vDSO rows 2,000,000 calls, raw-syscall rows 200,000 native / 20,000 sandboxed)
- **Commit:** `e199955f637ec38837bbd27731e30364d9157e1a`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release`)
- **Machine:** AMD Ryzen 9 9950X3D (Zen 5, 16 cores / 32 threads, `x86_64`), Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. KVM is nested under Hyper-V, so KVM trap numbers are not bare-metal. The host was shared (load average 13–17 on 32 threads during the runs).
- **`runsc`:** `release-20261123.2`, `--platform=systrap`, rootless
- **Exit status:** `0` for all 5 invocations

### Summary (median of the 5 per-invocation medians; range of those medians)

| Case | ns/call | Range |
|---|---:|---:|
| native Linux, musl vDSO | 17.71 | 17.16–18.98 |
| native Linux, raw syscall | 149.85 | 148.13–156.35 |
| rvisor-warden `SeccompTrap`, musl vDSO | 21.27 | 20.60–21.35 |
| rvisor-warden `SeccompTrap`, raw syscall | 2,074.83 | 1,876.58–2,423.87 |
| rvisor-warden `Ptrace`, musl vDSO | 21.15 | 20.46–21.83 |
| rvisor-warden `Ptrace`, raw syscall | 25,584.89 | 23,200.24–27,299.06 |
| rvisor-warden `Kvm`, musl vDSO | 21.27 | 20.54–21.84 |
| rvisor-warden `Kvm`, raw syscall | 9,503.75 | 8,829.68–10,295.87 |
| `runsc` systrap, musl vDSO | 509.55 | 508.84–509.77 |
| `runsc` systrap, raw syscall | 3,149.25 | 2,778.93–3,696.30 |

### Raw Output

```text
=== invocation 1
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     17.62 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  149.00 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            20.95 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2725.09 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             21.83 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        26850.01 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                22.42 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall           11147.39 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   507.68 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                2968.81 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     17.61 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  151.15 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            21.18 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        1875.19 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             21.17 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        25736.83 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                21.10 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall           10295.87 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   509.23 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                3162.56 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     17.71 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  151.44 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            21.35 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        1930.77 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             21.14 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        27373.37 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                21.18 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall            8139.65 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   509.26 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                3112.97 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     18.02 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  156.12 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            22.13 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        2707.24 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             22.22 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        27299.06 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                21.84 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall           12525.78 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   510.66 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                4887.88 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     18.54 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  155.84 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            21.78 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        2423.87 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             22.23 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        28530.21 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                22.04 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            9452.58 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   509.23 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                3149.25 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 17.71 | 17.61 | 18.54 |
| native Linux, raw syscall | 151.44 | 149.00 | 156.12 |
| rvisor-warden systrap, musl vDSO | 21.35 | 20.95 | 22.13 |
| rvisor-warden systrap, raw syscall | 2423.87 | 1875.19 | 2725.09 |
| rvisor-warden ptrace, musl vDSO | 21.83 | 21.14 | 22.23 |
| rvisor-warden ptrace, raw syscall | 27299.06 | 25736.83 | 28530.21 |
| rvisor-warden kvm, musl vDSO | 21.84 | 21.10 | 22.42 |
| rvisor-warden kvm, raw syscall | 10295.87 | 8139.65 | 12525.78 |
| runsc systrap, musl vDSO | 509.23 | 507.68 | 510.66 |
| runsc systrap, raw syscall | 3149.25 | 2968.81 | 4887.88 |
=== invocation 2
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     21.64 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  167.41 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            23.03 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2689.30 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             22.85 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        25557.30 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                21.09 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall            9080.67 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   514.39 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                5083.23 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     19.47 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  164.08 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            21.96 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        2491.25 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             21.80 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        27820.89 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                22.90 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall           10470.86 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   510.18 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                3588.73 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     18.98 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  156.35 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            21.35 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        1866.49 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             21.34 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        24020.69 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                22.14 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall           10559.77 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   509.06 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                2874.75 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     17.66 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  150.83 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            20.59 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        1928.00 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             21.13 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        23782.12 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                21.11 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall            9173.90 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   509.66 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                2803.58 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     17.35 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  145.82 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            20.95 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        1852.79 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             20.70 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        25995.00 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                21.27 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            9505.24 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   508.90 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                2886.02 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 18.98 | 17.35 | 21.64 |
| native Linux, raw syscall | 156.35 | 145.82 | 167.41 |
| rvisor-warden systrap, musl vDSO | 21.35 | 20.59 | 23.03 |
| rvisor-warden systrap, raw syscall | 1928.00 | 1852.79 | 2689.30 |
| rvisor-warden ptrace, musl vDSO | 21.34 | 20.70 | 22.85 |
| rvisor-warden ptrace, raw syscall | 25557.30 | 23782.12 | 27820.89 |
| rvisor-warden kvm, musl vDSO | 21.27 | 21.09 | 22.90 |
| rvisor-warden kvm, raw syscall | 9505.24 | 9080.67 | 10559.77 |
| runsc systrap, musl vDSO | 509.66 | 508.90 | 514.39 |
| runsc systrap, raw syscall | 2886.02 | 2803.58 | 5083.23 |
=== invocation 3
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     17.56 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  148.93 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            21.05 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2204.77 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             21.07 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        27136.05 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                21.70 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall            9763.33 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   509.21 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                3227.92 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     18.12 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  151.50 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            22.29 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        1891.13 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             21.62 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        26532.19 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                20.93 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall            9503.75 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   509.55 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                3171.29 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     17.66 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  149.46 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            21.27 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        2481.84 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             21.15 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        24501.08 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                22.09 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall           11905.86 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   509.79 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                2876.99 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     17.97 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  147.81 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            21.35 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        1914.59 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             21.83 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        26504.95 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                21.22 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall            9227.89 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   509.65 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                3384.81 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     17.76 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  148.35 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            21.26 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        2315.84 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             21.00 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        26384.14 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                21.25 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            9246.18 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   507.52 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                3125.46 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 17.76 | 17.56 | 18.12 |
| native Linux, raw syscall | 148.93 | 147.81 | 151.50 |
| rvisor-warden systrap, musl vDSO | 21.27 | 21.05 | 22.29 |
| rvisor-warden systrap, raw syscall | 2204.77 | 1891.13 | 2481.84 |
| rvisor-warden ptrace, musl vDSO | 21.15 | 21.00 | 21.83 |
| rvisor-warden ptrace, raw syscall | 26504.95 | 24501.08 | 27136.05 |
| rvisor-warden kvm, musl vDSO | 21.25 | 20.93 | 22.09 |
| rvisor-warden kvm, raw syscall | 9503.75 | 9227.89 | 11905.86 |
| runsc systrap, musl vDSO | 509.55 | 507.52 | 509.79 |
| runsc systrap, raw syscall | 3171.29 | 2876.99 | 3384.81 |
=== invocation 4
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     18.51 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  183.50 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            23.24 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2735.08 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             22.61 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        29951.80 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                21.74 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall            9225.85 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   508.92 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                2778.93 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     17.43 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  148.13 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            20.60 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        1854.57 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             20.84 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        23270.58 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                20.72 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall            8963.00 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   508.27 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                2730.54 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     16.68 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  141.31 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            20.17 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        1770.13 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             20.13 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        21353.10 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                19.76 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall            8829.68 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   508.78 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                2568.92 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     16.56 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  148.08 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            19.87 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        1876.58 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             19.84 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        21737.44 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                19.91 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall            8725.52 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   508.84 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                2838.17 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     17.16 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  148.38 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            21.37 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        2133.40 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             20.46 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        23200.24 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                20.54 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            8809.87 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   509.22 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                2884.07 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 17.16 | 16.56 | 18.51 |
| native Linux, raw syscall | 148.13 | 141.31 | 183.50 |
| rvisor-warden systrap, musl vDSO | 20.60 | 19.87 | 23.24 |
| rvisor-warden systrap, raw syscall | 1876.58 | 1770.13 | 2735.08 |
| rvisor-warden ptrace, musl vDSO | 20.46 | 19.84 | 22.61 |
| rvisor-warden ptrace, raw syscall | 23200.24 | 21353.10 | 29951.80 |
| rvisor-warden kvm, musl vDSO | 20.54 | 19.76 | 21.74 |
| rvisor-warden kvm, raw syscall | 8829.68 | 8725.52 | 9225.85 |
| runsc systrap, musl vDSO | 508.84 | 508.27 | 509.22 |
| runsc systrap, raw syscall | 2778.93 | 2568.92 | 2884.07 |
=== invocation 5
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     17.12 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  145.32 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            20.50 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2074.83 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             20.55 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        23127.25 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                20.65 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall            8788.90 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   509.77 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                3414.54 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     17.63 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  149.46 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            20.90 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        2016.51 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             21.14 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        27975.27 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                21.05 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall            9232.64 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   510.83 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                9769.38 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     19.75 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  190.48 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            23.73 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        3203.03 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             22.93 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        26007.59 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                21.29 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall           11386.00 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   508.80 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                3036.19 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     17.65 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  149.85 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            20.99 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        1914.68 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             21.05 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        24753.07 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                21.51 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall            9102.18 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   512.75 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                7998.51 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     18.70 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  170.31 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            21.84 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        3099.98 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             21.59 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        25584.89 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                21.31 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            9684.98 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   509.57 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                3696.30 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 17.65 | 17.12 | 19.75 |
| native Linux, raw syscall | 149.85 | 145.32 | 190.48 |
| rvisor-warden systrap, musl vDSO | 20.99 | 20.50 | 23.73 |
| rvisor-warden systrap, raw syscall | 2074.83 | 1914.68 | 3203.03 |
| rvisor-warden ptrace, musl vDSO | 21.14 | 20.55 | 22.93 |
| rvisor-warden ptrace, raw syscall | 25584.89 | 23127.25 | 27975.27 |
| rvisor-warden kvm, musl vDSO | 21.29 | 20.65 | 21.51 |
| rvisor-warden kvm, raw syscall | 9232.64 | 8788.90 | 11386.00 |
| runsc systrap, musl vDSO | 509.77 | 508.80 | 512.75 |
| runsc systrap, raw syscall | 3696.30 | 3036.19 | 9769.38 |
```

### Findings

- The x86-64 guest vDSO is on by default on all three backends. `clock_gettime` costs 21.2–21.3 ns per call under rvisor, about 3.5 ns more than native (17.7 ns), with spreads well under 1 ns. That is about 98× (`SeccompTrap`), 450× (`Kvm`) and 1,200× (`Ptrace`) less than a trapped call on the same backend, and about 24× less than `runsc --platform=systrap` on this host (509.6 ns).
- Every sandboxed vDSO trial made 4 run-loop syscall exits in total (musl startup, the result `write`, and `exit_group`) for 2,000,000 `clock_gettime` calls. This matches `tests/vdso_x86_64.rs`, which asserts that 100,000 calls add no exits on each backend.
- Why `runsc`'s own vDSO costs about 0.5 µs per call here was not investigated (it may fall back to a slower clock source on this WSL2/Hyper-V machine). This is not a claim about `runsc` in general.

## RVIM rootfs `pread` through `ExtentFs` (`rootfs_extentfs_seam`)

Measures the M2 rootfs read path (`rvisor_warden::rootfs::RvimExtentImageSource` under `ExtentFs`) on a 16 MiB file ingested into a `LocalDirStore`:
- `adapter read_blob_range 64 KiB`: one ExtentFs read-ahead window (16 pages) fetched straight through the adapter (`BlobStore::get_range` + copy).
- `extentfs cold`: first `pread` after a fresh mount (page-in from the store); `extentfs warm`: the same `pread` again (page cache hit); `host file`: `pread` of the same bytes from the host file (host page cache, warm).
- 16 iterations per row, a fresh `SandboxFs` with `RootSource::Image` per iteration, offsets stepping by 2 MiB. Page cache host is `StandaloneFileContentHost` over an `ExtentPool` with 512-page slabs (the warden's slab size); the warden itself uses `MmManager` as the content host, which this does not measure.

- **Command:** `cargo test --release -p rvisor-warden --test rootfs_extentfs_seam -- --ignored --nocapture bench`
- **Commit:** `bdb6756`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `test --release`
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), Linux `6.18.58.1-microsoft-standard-WSL2`, shared with other builds (spread reported)
- **Exit status:** `0` (3 trials)

### Raw Output (median, min, max in microseconds)

Table columns: `| read | extentfs cold (us) | extentfs warm (us) | host file (us) |` (header lines elided).

```text
--- trial 1
adapter read_blob_range 64 KiB (us): 5.2 (min 4.9, max 14.2)
| 4 KiB | 96.2 (min 77.7, max 180.7) | 0.6 (min 0.5, max 2.7) | 2.6 (min 1.5, max 4.8) |
| 1024 KiB | 908.5 (min 742.5, max 1147.8) | 46.6 (min 39.3, max 65.2) | 42.6 (min 39.8, max 109.2) |
--- trial 2
adapter read_blob_range 64 KiB (us): 5.9 (min 5.7, max 20.2)
| 4 KiB | 83.7 (min 65.9, max 167.1) | 0.6 (min 0.5, max 1.5) | 2.3 (min 1.2, max 4.3) |
| 1024 KiB | 922.2 (min 808.4, max 1725.7) | 59.2 (min 41.8, max 140.5) | 42.7 (min 36.5, max 48.8) |
--- trial 3
adapter read_blob_range 64 KiB (us): 6.4 (min 6.0, max 19.7)
| 4 KiB | 111.7 (min 68.8, max 360.1) | 0.6 (min 0.5, max 1.9) | 2.6 (min 1.1, max 5.7) |
| 1024 KiB | 996.0 (min 840.2, max 1505.3) | 55.8 (min 45.0, max 76.2) | 43.4 (min 38.4, max 61.0) |
```

### Findings

- Warm reads track the host page cache (1 MiB: 47-59 us vs ~43 us host; 4 KiB: 0.6 us vs 2.3-2.6 us host, since the host column pays a syscall).
- The adapter's share of a cold page-in is 5-6 us per 64 KiB window (open + fstat + pread + one copy in `LocalDirStore`). A cold 4 KiB read costs 84-112 us and a cold 1 MiB (16 windows) 0.91-1.0 ms, so over 90% of cold cost sits in the ExtentFs page-in / content-host path, not in the image adapter. That path (and its `MmManager` counterpart) is where cold-read work should go; nothing in the adapter is worth changing for it.
- Spread is wide (shared host with other builds running); the ordering above held in all 3 trials.
- Each page-in also allocates a fresh `Vec` in `BlobStore::get_range` and copies it into ExtentFs's scratch buffer; a `get_range_into(&id, off, &mut [u8])` with a default impl would drop one allocation and one copy for every store (follow-up, not worth it at this share of the cost).
- Not measured: `PagerClientBlobStore` (pager IPC + fetch-unit cache), the `MmManager` content host, arm64.
