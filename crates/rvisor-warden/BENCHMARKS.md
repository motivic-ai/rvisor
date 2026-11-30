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

---

## Pre-started Warden Pool vs Fresh Spawn (M3 Decision 2)

Head-to-head comparison of **fresh `rvisor-warden` process spawn** vs **pre-started idle `rvisor-warden` pool** (process already spawned, `--control-socket` listening, `Hello`/`HelloAck` negotiated, `QueryStatus -> Idle` verified) over the real `--control-socket` wire v2 protocol (`rvisor-warden-control` / `rvisor-protocol`), interleaved in the same invocation across 20 trials per mode (after 2 discarded warm-up trials per mode) for both:
- **Scenario A — Cold boot (`StartColdBoot -> Ready -> Exited`):** minimal static x86-64 ELF64 guest that writes 1 byte (`"!"`) to stdout and calls `exit_group(0)`. Fresh trials also break out `(a)` process spawn + socket bind (`100 us` connect poll), `(b)` wire `Hello`/`HelloAck` handshake, and `(c)` `StartColdBoot -> Ready`.
- **Scenario B — Clone restore (`StartFromManifest(Clone) -> Ready -> Exited`):** live `Fork` (`FS_AND_MEMORY`) snapshot of a 4 MiB (1,024 touched anonymous pages, `4,208,500 B` = `4.01 MiB` committed) static x86-64 guest stored in a local `LocalDirStore` (`--blob-dir`). After restore, the guest exits its `CLOCK_REALTIME` wait loop immediately, verifies page 0's canary, and calls `exit_group(0)`.
- **Scenario C — Idle pool memory cost:** `/proc/<pid>/smaps_rollup` (`Rss`, `Pss`, `Pss_Anon`, `Private_Dirty`) sampled across 10 simultaneously alive idle pre-started `rvisor-warden` processes.

- **Command:** `cargo build --release --bin rvisor-warden && timeout 240 cargo bench -p rvisor-warden --bench warden_spawn_vs_pool` (run 3 times back-to-back)
- **Commit:** `a51b8051f27ee8ccb32c9feff48ada0243ee5ed3` (`a51b8051`, all 3 runs, zero code diff)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`rvisor-warden`) + `bench` profile (`opt-level = 3`)
- **Platform backend:** `auto` default on x86-64 (`SeccompTrapPlatform`)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL2, **Linux `6.18.58.1-microsoft-standard-WSL2`**
- **Host load:** 1-minute load average `4.15 -> 3.52` (Run 1), `3.52 -> 3.23` (Run 2), `3.23 -> 2.97` (Run 3) on 32 hardware threads
- **Exit status:** `0` for all 3 runs

### Raw Output (Commit `a51b8051`, Run 1 of 3)

```text
=== rvisor-warden Pre-started Idle Pool vs Fresh Spawn Benchmark ===
binary=rvisor-warden  platform=auto (default)  trials=20  warmup=2  connect_poll=100us

=== Scenario A: Cold Boot (StartColdBoot -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.325 | 3.962 | 5.701 | 5.827 |
|   (a) spawn + socket bind | 0.795 | 0.742 | 1.033 | 1.102 |
|   (b) wire Hello handshake | 0.248 | 0.177 | 1.233 | 1.243 |
|   (c) Start -> Ready | 3.216 | 2.948 | 3.676 | 3.689 |
| Pooled (idle): Start -> Ready | 3.264 | 2.877 | 3.609 | 3.652 |
| Fresh: total request -> Exited | 7.532 | 6.952 | 8.692 | 8.839 |
| Pooled (idle): Start -> Exited | 6.388 | 5.675 | 6.909 | 7.361 |
Delta (Fresh - Pooled) at p50: Ready = +1.061 ms (+24.5%), Exited = +1.144 ms (+15.2%)

Scenario B template snapshot committed: bytes_written=4208500 (4.01 MiB)

=== Scenario B: Clone Restore (4 MiB Snapshot, StartFromManifest(Clone) -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.110 | 3.957 | 5.277 | 5.472 |
|   (a) spawn + socket bind | 0.773 | 0.699 | 1.012 | 1.031 |
|   (b) wire Hello handshake | 0.281 | 0.166 | 1.221 | 1.266 |
|   (c) Start -> Ready | 3.042 | 2.919 | 3.356 | 3.370 |
| Pooled (idle): Start -> Ready | 3.123 | 2.923 | 3.412 | 4.906 |
| Fresh: total request -> Exited | 8.003 | 7.536 | 9.463 | 10.913 |
| Pooled (idle): Start -> Exited | 7.023 | 6.475 | 7.793 | 9.173 |
Delta (Fresh - Pooled) at p50: Ready = +0.987 ms (+24.0%), Exited = +0.981 ms (+12.3%)

=== Scenario C: Idle Pool Memory (10 simultaneous idle rvisor-warden processes, /proc/<pid>/smaps_rollup) ===
| Metric | p50 (KiB) | min..max (KiB) | 10-warden total (MiB) |
|---|---:|---:|---:|
| Rss | 3540.0 | 3408..3604 | 34.43 (non-additive) |
| Pss | 508.5 | 479..555 | 4.99 |
| Pss_Anon | 304.0 | 300..304 | 2.96 |
| Private_Dirty | 304.0 | 300..304 | 2.96 |
```

### Raw Output (Commit `a51b8051`, Run 2 of 3)

```text
=== rvisor-warden Pre-started Idle Pool vs Fresh Spawn Benchmark ===
binary=rvisor-warden  platform=auto (default)  trials=20  warmup=2  connect_poll=100us

=== Scenario A: Cold Boot (StartColdBoot -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.483 | 3.934 | 5.638 | 5.663 |
|   (a) spawn + socket bind | 0.908 | 0.741 | 1.049 | 1.145 |
|   (b) wire Hello handshake | 0.222 | 0.136 | 1.251 | 1.285 |
|   (c) Start -> Ready | 3.235 | 3.009 | 3.464 | 3.540 |
| Pooled (idle): Start -> Ready | 3.260 | 3.014 | 3.570 | 3.914 |
| Fresh: total request -> Exited | 7.687 | 6.884 | 8.955 | 9.425 |
| Pooled (idle): Start -> Exited | 6.450 | 6.020 | 7.207 | 7.245 |
Delta (Fresh - Pooled) at p50: Ready = +1.222 ms (+27.3%), Exited = +1.237 ms (+16.1%)

Scenario B template snapshot committed: bytes_written=4208500 (4.01 MiB)

=== Scenario B: Clone Restore (4 MiB Snapshot, StartFromManifest(Clone) -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.400 | 3.975 | 5.453 | 5.888 |
|   (a) spawn + socket bind | 0.979 | 0.748 | 1.051 | 1.095 |
|   (b) wire Hello handshake | 0.254 | 0.147 | 1.228 | 1.239 |
|   (c) Start -> Ready | 3.096 | 2.944 | 3.554 | 3.582 |
| Pooled (idle): Start -> Ready | 3.184 | 2.864 | 3.402 | 3.792 |
| Fresh: total request -> Exited | 8.369 | 7.455 | 8.907 | 9.413 |
| Pooled (idle): Start -> Exited | 6.800 | 6.351 | 7.389 | 7.614 |
Delta (Fresh - Pooled) at p50: Ready = +1.215 ms (+27.6%), Exited = +1.570 ms (+18.8%)

=== Scenario C: Idle Pool Memory (10 simultaneous idle rvisor-warden processes, /proc/<pid>/smaps_rollup) ===
| Metric | p50 (KiB) | min..max (KiB) | 10-warden total (MiB) |
|---|---:|---:|---:|
| Rss | 3540.0 | 3536..3604 | 34.74 (non-additive) |
| Pss | 515.0 | 495..532 | 5.03 |
| Pss_Anon | 304.0 | 300..304 | 2.96 |
| Private_Dirty | 304.0 | 300..304 | 2.96 |
```

### Raw Output (Commit `a51b8051`, Run 3 of 3)

```text
=== rvisor-warden Pre-started Idle Pool vs Fresh Spawn Benchmark ===
binary=rvisor-warden  platform=auto (default)  trials=20  warmup=2  connect_poll=100us

=== Scenario A: Cold Boot (StartColdBoot -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.451 | 4.025 | 5.861 | 6.023 |
|   (a) spawn + socket bind | 0.815 | 0.753 | 1.060 | 1.149 |
|   (b) wire Hello handshake | 0.258 | 0.156 | 1.211 | 1.506 |
|   (c) Start -> Ready | 3.244 | 2.967 | 3.563 | 5.051 |
| Pooled (idle): Start -> Ready | 3.199 | 2.998 | 3.617 | 3.749 |
| Fresh: total request -> Exited | 7.712 | 7.103 | 9.180 | 11.325 |
| Pooled (idle): Start -> Exited | 6.499 | 5.979 | 7.214 | 40.497 |
Delta (Fresh - Pooled) at p50: Ready = +1.252 ms (+28.1%), Exited = +1.213 ms (+15.7%)

Scenario B template snapshot committed: bytes_written=4208500 (4.01 MiB)

=== Scenario B: Clone Restore (4 MiB Snapshot, StartFromManifest(Clone) -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.373 | 3.900 | 5.471 | 5.560 |
|   (a) spawn + socket bind | 0.918 | 0.744 | 1.230 | 1.369 |
|   (b) wire Hello handshake | 0.263 | 0.148 | 1.214 | 1.236 |
|   (c) Start -> Ready | 3.144 | 2.907 | 3.367 | 3.424 |
| Pooled (idle): Start -> Ready | 3.034 | 2.893 | 3.278 | 3.567 |
| Fresh: total request -> Exited | 8.099 | 7.333 | 9.305 | 11.894 |
| Pooled (idle): Start -> Exited | 6.692 | 6.370 | 7.129 | 8.709 |
Delta (Fresh - Pooled) at p50: Ready = +1.339 ms (+30.6%), Exited = +1.406 ms (+17.4%)

=== Scenario C: Idle Pool Memory (10 simultaneous idle rvisor-warden processes, /proc/<pid>/smaps_rollup) ===
| Metric | p50 (KiB) | min..max (KiB) | 10-warden total (MiB) |
|---|---:|---:|---:|
| Rss | 3582.0 | 3540..3604 | 34.90 (non-additive) |
| Pss | 516.5 | 496..557 | 5.04 |
| Pss_Anon | 304.0 | 300..304 | 2.96 |
| Private_Dirty | 304.0 | 300..304 | 2.96 |
```

### Run-to-Run Spread Across the 3 Runs (`a51b8051`)

| Metric | Run 1 | Run 2 | Run 3 | Spread (max - min) |
|---|---:|---:|---:|---:|
| Cold boot Fresh `request -> Ready` p50 | 4.325 ms | 4.483 ms | 4.451 ms | 0.158 ms |
| Cold boot Pooled `Start -> Ready` p50 | 3.264 ms | 3.260 ms | 3.199 ms | 0.065 ms |
| **Cold boot Delta (`Fresh - Pooled`) p50** | **+1.061 ms (+24.5%)** | **+1.222 ms (+27.3%)** | **+1.252 ms (+28.1%)** | **0.191 ms** |
| Cold boot Fresh `request -> Ready` p95 | 5.701 ms | 5.638 ms | 5.861 ms | 0.223 ms |
| Cold boot Pooled `Start -> Ready` p95 | 3.609 ms | 3.570 ms | 3.617 ms | 0.047 ms |
| Clone (4 MiB) Fresh `request -> Ready` p50 | 4.110 ms | 4.400 ms | 4.373 ms | 0.290 ms |
| Clone (4 MiB) Pooled `Start -> Ready` p50 | 3.123 ms | 3.184 ms | 3.034 ms | 0.150 ms |
| **Clone (4 MiB) Delta (`Fresh - Pooled`) p50** | **+0.987 ms (+24.0%)** | **+1.215 ms (+27.6%)** | **+1.339 ms (+30.6%)** | **0.352 ms** |
| Clone (4 MiB) Fresh `request -> Ready` p95 | 5.277 ms | 5.453 ms | 5.471 ms | 0.194 ms |
| Clone (4 MiB) Pooled `Start -> Ready` p95 | 3.412 ms | 3.402 ms | 3.278 ms | 0.134 ms |
| Idle warden `Pss` p50 (10-warden total) | 508.5 KiB (4.99 MiB) | 515.0 KiB (5.03 MiB) | 516.5 KiB (5.04 MiB) | 8.0 KiB (0.05 MiB) |
| Idle warden `Private_Dirty` p50 (10-warden total) | 304.0 KiB (2.96 MiB) | 304.0 KiB (2.96 MiB) | 304.0 KiB (2.96 MiB) | 0.0 KiB |

### Decision (M3 Decision 2)

The gap is well outside run-to-run spread in all 3 runs (`+0.99 to +1.34 ms` p50 gap vs `0.07–0.29 ms` spread; `~2.0–2.1 ms` p95 gap with zero range overlap):

1. **Adopt a small per-worker pre-started idle `rvisor-warden` pool (4–16 idle wardens per worker, replenished asynchronously after dispatch) for sub-5 ms clone / function-burst workloads:**
   - Pre-starting eliminates process spawn + socket bind (`0.77–0.98 ms` p50) and the `Hello`/`HelloAck` wire handshake (`0.22–0.28 ms` p50, `1.21–1.25 ms` p95), cutting `StartFromManifest(Clone) -> Ready` by **`0.99–1.34 ms` (`24–31%`) at p50** (`4.11–4.40 ms -> 3.03–3.18 ms`) and **`~2.0 ms` (`~37–38%`) at p95** (`5.28–5.47 ms -> 3.28–3.41 ms`), with identical `1.06–1.25 ms` (`25–28%`) p50 savings on cold boot.
   - Idle RAM cost is tiny: **`~512 KiB` PSS (`304 KiB` `Private_Dirty`) per idle warden** because text and libc pages are shared across the pool. A pool of **8–16 idle wardens** costs only **`~4–8 MiB` PSS (`~2.4–4.9 MiB` private dirty)** per worker (`<0.02%` of host RAM), and even 64 idle wardens costs `~32 MiB` PSS.
   - Zero extra warden-side protocol complexity is needed: `rvisor-warden` already binds `--control-socket`, negotiates `Hello`/`HelloAck`, and waits in `WardenStatus::Idle` until `StartColdBoot` or `StartFromManifest` arrives.
2. **Keep fresh spawn as the automatic fallback when the pool is drained (or disabled on memory-constrained nodes / multi-tens-of-ms cold-boot workloads):**
   - Fresh spawn is already `4.1–4.5 ms` p50 to `Ready` when connect polling is tight (`100 us`); if the worker's fresh-spawn fallback uses coarse connect backoff (e.g., 5–15 ms), tightening that backoff recovers most of the avoidable fresh-spawn tail.
3. **Not measured on this host:** bare-metal Linux (non-WSL2), `arm64`, `KvmPlatform` / `PtracePlatform` (`auto` used `SeccompTrapPlatform`), or concurrent burst-clone contention across 32+ parallel spawns.

---

## Signal round trip with live vector registers (`signal_cost`, issue 384, PR 466)

`fixtures/xsave_signals.rs bench 10000` sends 10,000 `tgkill(SIGUSR1)` to itself from an inline site, with the widest vector registers live (`zmm0-31`, `k0-7` and MXCSR on this host). Each signal goes to an empty handler and returns through `rt_sigreturn`. The guest reports the mean nanoseconds per round trip from `CLOCK_MONOTONIC`. Each run measures, in this order:
- native;
- this tree's warden in process (systrap, ptrace);
- `before`: a release `rvisor-warden` built at `4b76af24` (the tip of PR 350's branch, i.e. main + syscall-site patching, without this change);
- `after`: a release `rvisor-warden` built at `959f2cfa` (this change on top of `4b76af24`).

- **Command:** `cargo build --release --bin rvisor-warden` at each of the two commits (copy each binary aside), then `cargo bench -p rvisor-warden --bench signal_cost -- --signals 10000 --runs <R> --warden before=<4b76af24 binary> --warden after=<959f2cfa binary>`
- **Commit of the bench:** `959f2cfa` (`a3ee3d7b` plus a merge of PR 350's branch)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`; `bench` profile in process, `release` for both `--warden` binaries
- **Machine:** AMD Ryzen 9 9950X3D (Zen 5, 16C/32T, AVX-512F/BW, no PKU), 80 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. Shared with seven other leads' builds: load average was 49–72 during run A, 72–118 during run B and 125–168 during run C.

### Raw output, run A (7 runs, load 49–72)

```
run 0: native 2366 | in-process systrap 14682 | in-process ptrace 53281 | before systrap 5178 | before ptrace 51821 | after systrap 65877 | after ptrace 49209
run 1: native 2050 | in-process systrap 5695 | in-process ptrace 47056 | before systrap 4844 | before ptrace 37758 | after systrap 6608 | after ptrace 42809
run 2: native 2055 | in-process systrap 13955 | in-process ptrace 61379 | before systrap 4851 | before ptrace 72026 | after systrap 5664 | after ptrace 71033
run 3: native 1680 | in-process systrap 6098 | in-process ptrace 77010 | before systrap 4996 | before ptrace 69831 | after systrap 6740 | after ptrace 80484
run 4: native 1644 | in-process systrap 4721 | in-process ptrace 78372 | before systrap 11425 | before ptrace 68782 | after systrap 4124 | after ptrace 81303
run 5: native 1527 | in-process systrap 4178 | in-process ptrace 71025 | before systrap 4255 | before ptrace 62229 | after systrap 7740 | after ptrace 84375
run 6: native 1833 | in-process systrap 5415 | in-process ptrace 61207 | before systrap 5937 | before ptrace 38000 | after systrap 9954 | after ptrace 46977
signal round trip, ns per signal (10000 signals, 7 runs): median (min-max)
                after ptrace:      71033 (42809-84375)
               after systrap:       6740 (4124-65877)
               before ptrace:      62229 (37758-72026)
              before systrap:       4996 (4255-11425)
           in-process ptrace:      61379 (47056-78372)
          in-process systrap:       5695 (4178-14682)
                      native:       1833 (1527-2366)
```

### Raw output, run B (15 runs, load 72–118)

```
run 0: native 3024 | in-process systrap 10385 | in-process ptrace 51540 | before systrap 61693 | before ptrace 38611 | after systrap 9670 | after ptrace 48367
run 1: native 2211 | in-process systrap 17279 | in-process ptrace 45072 | before systrap 5038 | before ptrace 55764 | after systrap 5021 | after ptrace 78846
run 2: native 1920 | in-process systrap 6960 | in-process ptrace 74204 | before systrap 4788 | before ptrace 65596 | after systrap 7443 | after ptrace 76737
run 3: native 2092 | in-process systrap 5929 | in-process ptrace 64449 | before systrap 5746 | before ptrace 54050 | after systrap 5979 | after ptrace 82648
run 4: native 1965 | in-process systrap 6272 | in-process ptrace 78458 | before systrap 4587 | before ptrace 51583 | after systrap 168303 | after ptrace 48885
run 5: native 5837 | in-process systrap 329304 | in-process ptrace 53144 | before systrap 138153 | before ptrace 34142 | after systrap 74647 | after ptrace 56279
run 6: native 5674 | in-process systrap 264050 | in-process ptrace 90852 | before systrap 140678 | before ptrace 38375 | after systrap 82091 | after ptrace 45687
run 7: native 2342 | in-process systrap 544890 | in-process ptrace 69843 | before systrap 15674 | before ptrace 47904 | after systrap 214350 | after ptrace 51448
run 8: native 2060 | in-process systrap 5814 | in-process ptrace 69508 | before systrap 18316 | before ptrace 42220 | after systrap 13448 | after ptrace 50784
run 9: native 2561 | in-process systrap 17509 | in-process ptrace 59936 | before systrap 5221 | before ptrace 54004 | after systrap 8070 | after ptrace 55571
run 10: native 4500 | in-process systrap 7467 | in-process ptrace 51573 | before systrap 68439 | before ptrace 38179 | after systrap 50548 | after ptrace 54255
run 11: native 2304 | in-process systrap 125941 | in-process ptrace 47700 | before systrap 5254 | before ptrace 33045 | after systrap 115892 | after ptrace 48413
run 12: native 2685 | in-process systrap 77036 | in-process ptrace 107067 | before systrap 461855 | before ptrace 52793 | after systrap 218209 | after ptrace 71028
run 13: native 12293 | in-process systrap 219489 | in-process ptrace 103493 | before systrap 550719 | before ptrace 63136 | after systrap 738763 | after ptrace 111309
run 14: native 4984 | in-process systrap 506830 | in-process ptrace 103178 | before systrap 1600127 | before ptrace 58096 | after systrap 212791 | after ptrace 50008
signal round trip, ns per signal (10000 signals, 15 runs): median (min-max)
                after ptrace:      54255 (45687-111309)
               after systrap:      74647 (5021-738763)
               before ptrace:      51583 (33045-65596)
              before systrap:      18316 (4587-1600127)
           in-process ptrace:      69508 (45072-107067)
          in-process systrap:      17509 (5814-544890)
                      native:       2561 (1920-12293)
```

### Raw output, run C (11 runs, load 125–168)

```
run 0: native 4531 | in-process systrap 59663 | in-process ptrace 41760 | before systrap 272984 | before ptrace 33325 | after systrap 50430 | after ptrace 42296
run 1: native 2678 | in-process systrap 79810 | in-process ptrace 47234 | before systrap 43500 | before ptrace 40557 | after systrap 87974 | after ptrace 43638
run 2: native 2376 | in-process systrap 162478 | in-process ptrace 43558 | before systrap 10065 | before ptrace 34992 | after systrap 47864 | after ptrace 47005
run 3: native 2812 | in-process systrap 348847 | in-process ptrace 48896 | before systrap 171315 | before ptrace 35604 | after systrap 122703 | after ptrace 54585
run 4: native 2439 | in-process systrap 118608 | in-process ptrace 42370 | before systrap 107721 | before ptrace 35799 | after systrap 173163 | after ptrace 48646
run 5: native 2865 | in-process systrap 89671 | in-process ptrace 48706 | before systrap 144951 | before ptrace 115513 | after systrap 1452221 | after ptrace 54311
run 6: native 33079 | in-process systrap 1817508 | in-process ptrace 57354 | before systrap 11608 | before ptrace 33846 | after systrap 21456 | after ptrace 48238
run 7: native 2369 | in-process systrap 80354 | in-process ptrace 61716 | before systrap 2073631 | before ptrace 76558 | after systrap 209150 | after ptrace 46560
run 8: native 2697 | in-process systrap 569680 | in-process ptrace 60242 | before systrap 149432 | before ptrace 50298 | after systrap 597947 | after ptrace 52997
run 9: native 5700 | in-process systrap 249914 | in-process ptrace 79824 | before systrap 259257 | before ptrace 41940 | after systrap 141509 | after ptrace 48483
run 10: native 3614 | in-process systrap 10729 | in-process ptrace 45287 | before systrap 85655 | before ptrace 36171 | after systrap 92520 | after ptrace 55108
signal round trip, ns per signal (10000 signals, 11 runs): median (min-max)
                after ptrace:      48483 (42296-55108)
               after systrap:     122703 (21456-1452221)
               before ptrace:      36171 (33325-115513)
              before systrap:     144951 (10065-2073631)
           in-process ptrace:      48706 (41760-79824)
          in-process systrap:     118608 (10729-1817508)
                      native:       2812 (2369-33079)
```

### Decision

- **systrap:** nothing is decided. In the quietest run (A) the medians are 5.0 µs before and 6.7 µs after, and the minima are 4.3 and 4.1 µs. One wake that falls back from spin to `futex` turns a run into hundreds of µs, so the spread in every run is wider than the gap. By construction the change adds no RPC and no syscall: FP state still moves only at delivery, handler entry and `rt_sigreturn`, as before. Each of those now copies the host image (2432 bytes here) instead of 512 bytes. This needs a quiet host to settle.
- **ptrace:** the change costs about 10 µs per round trip (roughly 15–25 %). In run C every `after` run (42–55 µs) sits above the `before` median (36 µs) and above 8 of the 11 `before` runs. Runs A and B show the same direction, with more overlap. Probable cause, not measured: `NT_X86_XSTATE` `PTRACE_SETREGSET` stages the caller's buffer in a kernel allocation (`vmalloc` in Linux's `xstateregs_set`, recalled from the kernel source, not checked or traced here), whereas the old `NT_PRFPREG` path did not. There are two such sets per signal. This is accepted: without them the guest's vector state is wrong, and ptrace is not the default backend.
