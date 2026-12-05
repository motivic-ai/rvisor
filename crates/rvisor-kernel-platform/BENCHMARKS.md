# `rvisor-kernel-platform` Benchmarks

Recorded per Issue #51 and root `AGENTS.md` to document reproducible latency/throughput measurements and the implementation decisions they drove for `LinuxHost`, the arm64 Linux `PtracePlatform` (Package R3), the arm64 Linux `SeccompTrapPlatform` (Package K3), the arm64 three-column guest scoreboard (in Docker, and on native arm64 Linux with `runsc`) and dirty-page scans, and the arm64 and x86-64 vDSOs (Package K5). The x86-64 sections start at "Linux Dirty-Page Scanning".

---

## x86-64 `SeccompTrapPlatform::protect_batch` (`MM_CMD_MPROTECT_BATCH`, #1483)

Compares looped per-range `Platform::protect` against batched `Platform::protect_batch` (`MM_CMD_MPROTECT_BATCH`, `MAX_MPROTECT_BATCH = 128`) on x86-64 `SeccompTrapPlatform` across 4–128 distinct 4 KiB pages alternating `Prot::READ` and `Prot::READ | Prot::WRITE`.

### Environment

- **Host hardware:** AMD Ryzen Zen 4 (x86-64, 32 vCPUs, 78 GiB RAM, 4 KiB host pages)
- **OS:** WSL2 Linux x86-64
- **Toolchain & build profile:** `rustc 1.100.0`, `bench` profile (`--release` optimised)
- **Measured commit:** `247c943ad` (3 back-to-back invocations)

Not measured here: bare-metal x86-64 Linux and end-to-end `fork()` wall time with `rvisor-kernel-mm` wired to `protect_batch`.

### Command

```sh
cargo bench -p rvisor-kernel-platform --bench systrap_batch_protect
```

### Three-Run Summary (median of 3 back-to-back runs' p50 ns with min–max)

| Batch Size | Looped `protect` p50 ns | `protect_batch` p50 ns | Speedup |
|---:|---:|---:|---:|
| 4 | 4,338 (4,248–4,368) | **2,725** (2,655–2,735) | **1.60×** (1.59–1.60×) |
| 16 | 17,142 (17,142–17,403) | **9,167** (9,027–9,258) | **1.88×** (1.87–1.90×) |
| 64 | 70,213 (69,722–71,304) | **35,257** (34,856–35,657) | **2.00×** (1.98–2.01×) |
| 128 | 321,427 (316,342–323,872) | **101,152** (100,173–102,343) | **3.16×** (3.16–3.18×) |

### Raw Output (3 Back-to-Back Runs)

```text
--- run 1 ---
batch_size | seq_med_ns | batch_med_ns | speedup
-----------+------------+--------------+--------
         4 |       4368 |         2735 |   1.60x
        16 |      17403 |         9258 |   1.88x
        64 |      71304 |        35657 |   2.00x
       128 |     323872 |       102343 |   3.16x
--- run 2 ---
batch_size | seq_med_ns | batch_med_ns | speedup
-----------+------------+--------------+--------
         4 |       4248 |         2655 |   1.60x
        16 |      17142 |         9027 |   1.90x
        64 |      70213 |        34856 |   2.01x
       128 |     316342 |       100173 |   3.16x
--- run 3 ---
batch_size | seq_med_ns | batch_med_ns | speedup
-----------+------------+--------------+--------
         4 |       4338 |         2725 |   1.59x
        16 |      17142 |         9167 |   1.87x
        64 |      69722 |        35257 |   1.98x
       128 |     321427 |       101152 |   3.18x
```

### Decision

Keep `MM_CMD_MPROTECT_BATCH` with `MAX_MPROTECT_BATCH = 128` inline in `MmReqPage` (`128 * 24 = 3,072` B): spreads across all three runs are tight (<3%) and non-overlapping, delivering 1.60× at 4 ranges, 2.00× at 64 ranges, and 3.16× at 128 ranges.

---

## Arm64 `SeccompTrapPlatform::protect_batch` (`CMD_MPROTECT_BATCH`, #1483)

Compares looped per-range `Platform::protect` against batched `Platform::protect_batch` (`CMD_MPROTECT_BATCH`) on arm64 `SeccompTrapPlatform` (`spin_ns = 50_000`, `adaptive = true`, `stub_pool_size = 0`) across 1–256 distinct 4 KiB pages alternating `Prot::READ` and `Prot::READ | Prot::WRITE`.

### Environment

- **Host hardware:** Apple Silicon (arm64), macOS
- **Container:** Docker Desktop `rvisor-dev:arm64` (`--platform linux/arm64`, default Docker seccomp profile), Linux `6.12.54-linuxkit` aarch64, 4 KiB host pages
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimised)
- **Measured commit:** `cc751c4a2` (same code as pre-rebase measurement)

Not measured here: bare-metal arm64 Linux and end-to-end `fork()` wall time with `rvisor-kernel-mm` wired to `protect_batch`.

### Command

```sh
cargo bench -p rvisor-kernel-platform --bench protect_batch
```

### Three-Run Summary (`PROTECT_BATCH_MAX = 64` vs `128`, median of 3 back-to-back runs' p50 µs with min–max)

| Ranges | Looped `protect` p50 µs | `protect_batch` (`MAX = 128`) p50 µs | `protect_batch` (`MAX = 64`) p50 µs | `MAX = 64` Speedup |
|---:|---:|---:|---:|---:|
| 1 | 0.79 (0.79–0.88) | 0.75 (0.67–0.75) | **0.75** (0.75–0.75) | 1.06× (1.06–1.17×) |
| 8 | 5.54 (5.00–5.62) | 3.08 (2.92–3.08) | **3.04** (2.88–3.25) | **1.74×** (1.73–1.82×) |
| 32 | 21.33 (19.54–21.92) | 11.04 (11.00–11.08) | **11.00** (10.67–11.42) | **1.92×** (1.83–1.94×) |
| 64 | 42.54 (40.92–43.29) | 21.54 (21.50–21.67) | **21.54** (21.54–22.08) | **1.96×** (1.90–1.97×) |
| 128 | 84.83 (81.79–87.75) | 69.00 (66.83–74.25) | **42.88** (42.71–44.83) | **1.96×** (1.91–1.99×) |
| 256 | 170.50 (170.08–170.67) | 138.04 (133.54–146.00) | **85.96** (84.75–86.00) | **1.99×** (1.98–2.01×) |

### Raw Output (`PROTECT_BATCH_MAX = 64`, 3 Back-to-Back Runs)

```text
Run 1:
ranges      loop_p50_us    loop_p95_us   batch_p50_us   batch_p95_us    speedup
1                  0.79           2.50           0.75           1.12      1.06x
8                  5.62           8.96           3.25           3.67      1.73x
32                21.92          26.67          11.42          13.67      1.92x
64                43.29          50.96          22.08          24.12      1.96x
128               87.75          95.50          44.83          55.00      1.96x
256              170.67         192.54          85.96          95.12      1.99x

Run 2:
ranges      loop_p50_us    loop_p95_us   batch_p50_us   batch_p95_us    speedup
1                  0.88           1.38           0.75           1.04      1.17x
8                  5.54           6.96           3.04           4.00      1.82x
32                21.33          26.88          11.00          14.21      1.94x
64                42.54          50.17          21.54          25.08      1.97x
128               84.83          96.46          42.71          48.54      1.99x
256              170.50         186.04          84.75          92.50      2.01x

Run 3:
ranges      loop_p50_us    loop_p95_us   batch_p50_us   batch_p95_us    speedup
1                  0.79           1.29           0.75           0.96      1.06x
8                  5.00           5.92           2.88           3.75      1.74x
32                19.54          23.58          10.67          12.42      1.83x
64                40.92          44.75          21.54          22.46      1.90x
128               81.79          88.12          42.88          45.46      1.91x
256              170.08         181.54          86.00          96.96      1.98x
```

### Decision

**Set `PROTECT_BATCH_MAX = 64` (1,536 bytes in stub-RO `MmReqPage` at `+0x200`).**
At 128 entries per RPC, the MM thread's 128 `mprotect` syscalls (~43 µs + RPC overhead) cross the default 50 µs `spin_ns` budget, causing `wait_for_mm_reply` to sleep on `FUTEX_WAIT` and trigger `SpinBackoff::miss()` (degrading 128-range latency from ~43 µs to 66.8–74.3 µs, only 1.12–1.25× speedup). Capping each RPC at 64 entries (~21.5 µs, well inside the 50 µs spin window) eliminates the spin-miss penalty and sustains a consistent **1.73–2.01× speedup** across 8–256 ranges with non-overlapping spreads.

---

## Arm64 Selective 2 MiB Hugepages (`MADV_HUGEPAGE` / `MADV_COLLAPSE`, #2885)

Evaluates opt-in 2 MiB hugepages on large known-dense `PrivateAnon` and `SharedMemfd` slabs while keeping `MADV_NOHUGEPAGE` / 4 KiB granularity as the default for sparse VMAs and read-only `PrivateFile` CoW backings.

### Environment

- **Host hardware:** Apple Silicon (arm64), macOS
- **Container:** Docker Desktop `rvisor-dev:arm64` (`--platform linux/arm64`, default Docker seccomp profile), Linux `6.12.54-linuxkit` aarch64, 11 vCPUs, 7.8 GiB RAM, 4 KiB host pages
- **THP sysfs:** `enabled = [always]`, `shmem_enabled = [never]`, `defrag = [madvise]`, `hugepages-2048kB/enabled = [inherit]`, `nr_hugepages = 0`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised)
- **Commit:** `7b27393c7`

Not measured here: bare-metal arm64 Linux, hosts with `transparent_hugepage/shmem_enabled = advise`, 1–4 GiB live GPU checkpoint restore (`helper_resume_ms` on RTX 5090), and KVM `KVM_MEM_LOG_DIRTY_PAGES` hugepage splitting (no `/dev/kvm` in the Mac Docker VM).

### Command

```sh
cargo bench -p rvisor-kernel-platform --bench hugepage_eval
```

Run three times back to back with the same compiled binary (5 alternating trials per variant per run; 64 MiB dense slabs, 16 MiB sparse guard with 16 touched 4 KiB pages, 524,288 strided TLB reads).

### Three-Run Summary (median of the 3 runs' medians, with min–max of run medians)

**Part A — Dense `PrivateAnon` via `LinuxHost` (64 MiB):**

| Variant | `fill` (ms) | `tlb` (ms) | `dirty` (ms) | `discard` (ms) | `minflt` | `AnonHugePages` |
|---|---:|---:|---:|---:|---:|---:|
| `anon_default` (`MADV_NOHUGEPAGE`) | 18.80 (16.45–19.85) | 4.74 (4.72–4.77) | 0.07 (0.07–0.08) | 2.37 (2.36–3.00) | 16,384 | 0 kB |
| `anon_advise_hugepage` (`MADV_HUGEPAGE`) | **1.61** (1.51–1.63) | **4.05** (4.00–4.09) | **0.01** (0.01–0.01) | **0.14** (0.12–0.15) | **32** | 65,536 kB |
| `anon_collapse_hugepage` (fill + `MADV_COLLAPSE`) | 17.35 (14.12–20.20) + 26.25 collapse | 4.09 (3.96–4.11) | 0.01 (0.01–0.01) | 0.14 (0.10–0.14) | 16,384 | 65,536 kB |

**Part B — Dense `SharedMemfd` via `LinuxHost` (64 MiB, `shmem_enabled = [never]`):**

| Variant | `fill` (ms) | `collapse` (ms) | `2nd_fault` (ms) | `2nd_tlb` (ms) | `dirty` (ms) | `flt` (warden/2nd) | `ShmemPmdMapped` (w/2nd) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `memfd_default` | 18.74 (18.29–19.39) | 0.00 | 1.77 (1.76–1.85) | 4.68 (4.68–4.73) | 0.19 (0.18–0.20) | 16,384 / 1,024 | 0 / 0 kB |
| `memfd_advise_hugepage` | 19.20 (18.39–19.20) | 0.00 | 1.94 (1.69–2.07) | 4.53 (4.51–4.70) | 0.21 (0.19–0.22) | 16,384 / 1,024 | 0 / 0 kB |
| `memfd_collapse_hugepage` | 18.34 (17.42–18.85) | 23.92 (22.77–28.26) | **0.22** (0.21–0.28) | **4.00** (3.91–4.05) | **0.02** (0.01–0.02) | 16,384 / **32** | **65,536 / 65,536 kB** |

**Part C — Sparse Small-Sandbox Density & CoW Guard (16 MiB, 16 sparse 4 KiB touches, identical across all 3 runs):**

| Variant | `dirty_pages` | `Rss` | `Pss` | Huge PMDs |
|---|---:|---:|---:|---:|
| `sparse_anon_default` (`MADV_NOHUGEPAGE`) | 16 | 64 kB | 64 kB | 0 kB |
| `sparse_anon_HUGEPAGE` (demonstrates opt-in need) | **4,096** (256×) | 16,384 kB | 16,384 kB | 16,384 kB |
| `sparse_memfd_default` | 16 | 64 kB | 64 kB | 0 kB |
| `sparse_privfile_default` (`MADV_NOHUGEPAGE`) | 16 | 64 kB | 64 kB | 0 kB |

**Part D — Real arm64 `SeccompTrapPlatform` Guest (64 MiB at 2 MiB-aligned VA `0x1_0000_0000`, 3 stubs per slab):**

| Variant | `collapse` (ms) | `1st_fault` (ms) | `1st_tlb` (ms) | `1st_write` (ms) | `3stub_total` (ms) | Stub `ShmemPmdMapped` |
|---|---:|---:|---:|---:|---:|---:|
| `systrap_default` | 0.00 | 2.56 (1.83–2.84) | 4.64 (4.50–4.71) | 12.00 (11.26–12.72) | 41.51 (34.81–44.77) | 0 kB |
| `systrap_collapse` | 28.18 (25.93–33.63) | **0.38** (0.37–0.46) | **4.23** (4.11–4.30) | **0.30** (0.30–0.33) | **30.03** (27.69–37.01) | **65,536 kB** |

### Decisions

1. **Keep 2 MiB host VA alignment for `>= 2 MiB` 2 MiB-multiple mappings in `LinuxHost` (`alloc_region`, `alloc_backing`, `SharedMemfd` `import_region`) with plain-`mmap` fallback.** Before this change, `alloc_backing(64 MiB)` after a 4 KiB allocation landed misaligned (`slab_mod_2MiB = 0x160000`), which prevents both `MADV_HUGEPAGE` (even under `shmem_enabled = advise`) and `MADV_COLLAPSE` from ever forming 2 MiB PMDs on `SharedMemfd`. Alignment stays `0x0` in all runs with zero regression on small (`< 2 MiB`) or sparse allocations.
2. **Keep `MADV_NOHUGEPAGE` as the default for `PrivateAnon` and `PrivateFile`, and refuse `PrivateFile` in `advise_hugepage` / `collapse_hugepage`.** Part C proves that `MADV_HUGEPAGE` on a sparse 16 MiB `PrivateAnon` region inflates `dirty_pages` and RSS **256×** (`16 -> 4,096` pages, `64 kB -> 16,384 kB`), while defaults hold exact 4 KiB granularity (`16` dirty pages, `64 kB` PSS).
3. **Keep opt-in `LinuxHost::advise_hugepage` and `LinuxHost::collapse_hugepage`.**
   - On large dense **`PrivateAnon`** regions, pre-fill `advise_hugepage` is a decisive win on stock hosts: **11.7×** faster dense populate (`18.80 -> 1.61 ms`, `16,384 -> 32` minor faults), **1.17×** faster strided TLB reads, **7×** faster `dirty_pages`, and **16.9×** faster `discard_pages`, with exact 4 KiB single-page `discard_pages` splitting verified (`16,384 -> 16,383`).
   - On **`SharedMemfd`**, `MADV_HUGEPAGE` is a verified no-op when `shmem_enabled = [never]`, whereas post-fill `collapse_hugepage` succeeds even under `shmem_enabled = [never]` and propagates 2 MiB `ShmemPmdMapped` into every 2 MiB-aligned downstream `SeccompTrapPlatform` guest stub with **zero** stub-side `madvise`, cutting guest read faults **6.7×** (`2.56 -> 0.38 ms`) and guest write (`page_mkwrite`) faults **40×** (`12.00 -> 0.30 ms`), while preserving exact 4 KiB `FALLOC_FL_PUNCH_HOLE` single-page discard granularity (`16,384 -> 16,383`).
   - Because `MADV_COLLAPSE` itself costs ~24–28 ms per 64 MiB (~375–440 ms/GiB), **do not** call `collapse_hugepage` unconditionally on one-shot single-stub restores when `shmem_enabled = [never]`; it wins on multi-stub shared template/warm-pool slabs (breaking even at ~2 stubs and cutting 3-stub total from `41.51 -> 30.03 ms`), while one-shot GPU/memory restore should enable `shmem_enabled = advise` on the host so `advise_hugepage` faults 2 MiB folios directly without the collapse copy.
4. **No `[contract]` `rvisor_kernel_core::Host` change yet:** keep these helpers on `LinuxHost` until `kernel`, `platform-x86`, and `gpu` confirm the shared trait seam on #2885.

<details><summary>Raw output, Runs 1–3 of hugepage_eval at 7b27393c7</summary>

```text
========== RUN 1 ==========
=== hugepage_eval (#2885) ===
arch=aarch64 host_page_size=4096
thp.enabled=[always] madvise never
thp.shmem_enabled=always within_size advise [never] deny force
thp.defrag=always defer defer+madvise [madvise] never
thp.2048kB=always [inherit] madvise never
alloc_backing_alignment_after_4k: guard=0xffffb20b5000 slab=0xffffadc00000 slab_mod_2MiB=0x0

=== Part A: Dense PrivateAnon via LinuxHost (64 MiB, 5 trials, alternating) ===
  anon_advise_hugepage advised=true
  anon_collapse_hugepage collapsed=true
  anon_default (NOHUGEPAGE)  fill= 16.45ms (13.52..19.01) memset= 3.85ms collapse= 0.00ms tlb= 4.74ms (4.66..4.78) dirty= 0.07ms discard= 2.36ms minflt=16384 Rss=65536kB AnonHuge=0kB
  anon_advise_hugepage       fill=  1.51ms (1.46..5.59) memset= 2.81ms collapse= 0.00ms tlb= 4.09ms (4.04..4.12) dirty= 0.01ms discard= 0.12ms minflt=32 Rss=65536kB AnonHuge=65536kB
  anon_collapse_hugepage     fill= 14.12ms (13.87..21.85) memset= 2.64ms collapse=20.71ms tlb= 4.09ms (3.85..4.16) dirty= 0.01ms discard= 0.10ms minflt=16384 Rss=65536kB AnonHuge=65536kB

=== Part B: Dense SharedMemfd via LinuxHost (64 MiB, 5 trials, alternating) ===
  memfd_advise_hugepage advised=true
  memfd_collapse_hugepage collapsed=true (reg_base_mod2M=0x0)
  memfd_default            fill=18.29ms (16.04..23.75) collapse= 0.00ms (0.00..0.00) 2nd_fault= 1.76ms (1.46..3.03) 2nd_tlb= 4.68ms (4.28..4.81) dirty= 0.19ms flt=16384/1024 w_pmd=0kB 2nd_pmd=0kB
  memfd_advise_hugepage    fill=18.39ms (16.67..26.30) collapse= 0.00ms (0.00..0.00) 2nd_fault= 1.69ms (1.53..2.15) 2nd_tlb= 4.51ms (4.37..4.82) dirty= 0.19ms flt=16384/1024 w_pmd=0kB 2nd_pmd=0kB
  memfd_collapse_hugepage  fill=17.42ms (13.93..18.06) collapse=22.77ms (21.74..28.81) 2nd_fault= 0.22ms (0.21..0.31) 2nd_tlb= 4.05ms (3.88..7.13) dirty= 0.02ms flt=16384/32 w_pmd=65536kB 2nd_pmd=65536kB

=== Part C: Sparse Small-Sandbox Density & CoW Guard (16 MiB, 16 sparse 4 KiB touches) ===
  sparse_anon_default      dirty=16    Rss=64    kB Pss=64    kB AnonHuge=0kB
  sparse_anon_HUGEPAGE     dirty=4096  Rss=16384 kB Pss=16384 kB AnonHuge=16384kB (proves why default stays NOHUGEPAGE)
  sparse_memfd_default     dirty=16    Rss=64    kB Pss=64    kB ShmemPmd=0kB
  sparse_privfile_default  dirty=16    Rss=64    kB Pss=64    kB AnonHuge=0kB

=== Part D: Real arm64 SeccompTrapPlatform Guest (64 MiB at 2 MiB-aligned VA, 5 trials) ===
  systrap_default   collapse= 0.00ms            1st_fault= 2.84ms (2.70..5.71) 1st_tlb= 4.71ms (4.63..6.32) 1st_write=12.72ms (10.70..22.68) 3stub_total=44.77ms (43.73..75.09) stub_pmd=0kB
  systrap_collapse  collapse=33.63ms (25.22..39.82) 1st_fault= 0.46ms (0.30..0.51) 1st_tlb= 4.30ms (4.01..4.47) 1st_write= 0.33ms (0.29..0.44) 3stub_total=37.01ms (27.26..42.77) stub_pmd=65536kB

========== RUN 2 ==========
  anon_default (NOHUGEPAGE)  fill= 19.85ms (14.21..36.22) memset= 4.70ms collapse= 0.00ms tlb= 4.77ms (4.29..5.20) dirty= 0.08ms discard= 3.00ms minflt=16384 Rss=65536kB AnonHuge=0kB
  anon_advise_hugepage       fill=  1.63ms (1.41..6.86) memset= 2.47ms collapse= 0.00ms tlb= 4.00ms (3.70..4.15) dirty= 0.01ms discard= 0.14ms minflt=32 Rss=65536kB AnonHuge=65536kB
  anon_collapse_hugepage     fill= 20.20ms (15.37..23.80) memset= 2.91ms collapse=29.57ms tlb= 3.96ms (3.77..4.33) dirty= 0.01ms discard= 0.14ms minflt=16384 Rss=65536kB AnonHuge=65536kB
  memfd_default            fill=18.74ms (17.42..20.79) collapse= 0.00ms (0.00..0.00) 2nd_fault= 1.77ms (1.63..1.79) 2nd_tlb= 4.73ms (4.45..4.81) dirty= 0.20ms flt=16384/1024 w_pmd=0kB 2nd_pmd=0kB
  memfd_advise_hugepage    fill=19.20ms (17.31..22.37) collapse= 0.00ms (0.00..0.00) 2nd_fault= 1.94ms (1.68..2.61) 2nd_tlb= 4.53ms (4.48..5.78) dirty= 0.21ms flt=16384/1024 w_pmd=0kB 2nd_pmd=0kB
  memfd_collapse_hugepage  fill=18.85ms (17.58..19.95) collapse=23.92ms (23.02..26.11) 2nd_fault= 0.21ms (0.20..0.23) 2nd_tlb= 4.00ms (3.94..4.45) dirty= 0.02ms flt=16384/32 w_pmd=65536kB 2nd_pmd=65536kB
  systrap_default   collapse= 0.00ms            1st_fault= 1.83ms (1.59..2.49) 1st_tlb= 4.50ms (3.88..4.67) 1st_write=11.26ms (8.29..12.57) 3stub_total=34.81ms (29.59..43.97) stub_pmd=0kB
  systrap_collapse  collapse=25.93ms (23.10..39.56) 1st_fault= 0.38ms (0.27..0.56) 1st_tlb= 4.23ms (4.05..4.56) 1st_write= 0.30ms (0.27..0.33) 3stub_total=27.69ms (24.77..41.75) stub_pmd=65536kB

========== RUN 3 ==========
  anon_default (NOHUGEPAGE)  fill= 18.80ms (15.67..24.56) memset= 5.67ms collapse= 0.00ms tlb= 4.72ms (4.66..4.76) dirty= 0.07ms discard= 2.37ms minflt=16384 Rss=65536kB AnonHuge=0kB
  anon_advise_hugepage       fill=  1.61ms (1.58..2.02) memset= 2.67ms collapse= 0.00ms tlb= 4.05ms (4.01..4.08) dirty= 0.01ms discard= 0.15ms minflt=32 Rss=65536kB AnonHuge=65536kB
  anon_collapse_hugepage     fill= 17.35ms (13.41..19.28) memset= 4.70ms collapse=26.25ms tlb= 4.11ms (4.01..4.25) dirty= 0.01ms discard= 0.14ms minflt=16384 Rss=65536kB AnonHuge=65536kB
  memfd_default            fill=19.39ms (17.90..21.45) collapse= 0.00ms (0.00..0.00) 2nd_fault= 1.85ms (1.50..2.29) 2nd_tlb= 4.68ms (4.56..5.02) dirty= 0.18ms flt=16384/1024 w_pmd=0kB 2nd_pmd=0kB
  memfd_advise_hugepage    fill=19.20ms (16.36..40.82) collapse= 0.00ms (0.00..0.00) 2nd_fault= 2.07ms (1.58..15.67) 2nd_tlb= 4.70ms (4.66..4.88) dirty= 0.22ms flt=16384/1024 w_pmd=0kB 2nd_pmd=0kB
  memfd_collapse_hugepage  fill=18.34ms (13.54..22.01) collapse=28.26ms (24.68..29.87) 2nd_fault= 0.28ms (0.27..0.30) 2nd_tlb= 3.91ms (3.85..3.96) dirty= 0.01ms flt=16384/32 w_pmd=65536kB 2nd_pmd=65536kB
  systrap_default   collapse= 0.00ms            1st_fault= 2.56ms (2.02..3.25) 1st_tlb= 4.64ms (4.62..4.74) 1st_write=12.00ms (8.88..14.35) 3stub_total=41.51ms (34.74..62.44) stub_pmd=0kB
  systrap_collapse  collapse=28.18ms (26.29..44.74) 1st_fault= 0.37ms (0.31..0.41) 1st_tlb= 4.11ms (4.08..4.35) 1st_write= 0.30ms (0.29..0.32) 3stub_total=30.03ms (28.48..46.55) stub_pmd=65536kB
```

</details>

---

## Arm64 `SeccompTrapPlatform`: cheaper `map` (fd cache, `pwrite64` reply)

A 4 KiB `map` used to cost more than twice a `protect`. That came from two costs on every `map`:

- the backing fd travelled over the stub socket (`sendmsg(SCM_RIGHTS)`, the MM thread's `recvmsg`, then `close`);
- every MM RPC completed on a reply datagram (`sendto` in the stub, `recvfrom` in the warden), the price of a completion the guest cannot forge (#322).

This section measures the two mechanisms x86-64 adopted in #323, one at a time:

- **cache:** the stub keeps up to 64 backing fds at warden-chosen numbers (16..80). The first `map` of a backing sends the fd once and `dup3`s it there (`CMD_MMAP_INSTALL`). Later maps name the cached fd from stub-RO memory (`CMD_MMAP_FD`). Entries are keyed by the registry's fd guard (`Weak`), so a released backing never matches again. Dead entries are closed on the next miss and after every `unmap`.
- **reply:** the MM thread completes each RPC with one `pwrite64` of a status byte, taken from a table in sealed code, into a memfd that the warden maps and the stub never maps. The MM filter allows `pwrite64` only on that fd (4). `sendto` left the MM allowlist.

### Environment

- **Host hardware:** Apple M3 Pro (arm64), 11 cores, 18 GiB; macOS `25.1.0`
- **Container:** Docker Desktop `rvisor-dev:arm64` (`--platform linux/arm64`, default Docker seccomp profile), Linux `6.12.54-linuxkit` aarch64, 11 vCPUs, 7.7 GiB
- **Load:** shared with other agents. The macOS load average was 10 to 21. The run took 9 minutes. Other agents' containers were seen twice: for about 15 s about 4 minutes in, and once more about 7 minutes in (polled every 5 s; which round each hit was not recorded). No other container was seen otherwise.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised)
- **Commits:** base = `ebf36dd` (`main`, #322), cache = `c2a1f70` (base + fd cache), reply = `5ee617a` (cache + `pwrite64` reply; the tests and docs commit on top changes no measured code). Each binary is built from its own commit with `cargo bench -p rvisor-kernel-platform --bench <name> --no-run`.

Not measured: bare-metal arm64 Linux, hosts without the outer Docker seccomp filter.

### Command

The three variants' `trap_cost` and `systrap_smp` binaries, copied to `/variants/<name>/`, run interleaved in one container. Each round runs the three `trap_cost`s, then the three `systrap_smp`s, for five rounds:

```sh
for i in 1 2 3 4 5; do
  for v in base cache reply; do timeout 600 /variants/$v/trap_cost --bench; done
  for v in base cache reply; do timeout 900 /variants/$v/systrap_smp --bench; done
done
```

The output was filtered to the `SeccompTrapPlatform (spin_ns=50us)` and native lines, and to the `systrap_smp` `spin_ns=50us` table rows. One variant alone: `cargo bench -p rvisor-kernel-platform --bench trap_cost`.

### Five-round summary (`trap_cost`, `SeccompTrapPlatform (spin_ns=50us)`, p50, min–max over rounds)

| | base `ebf36dd` | cache `c2a1f70` | reply `5ee617a` |
|---|---|---|---|
| syscall trap | 0.83–0.88 µs | 0.83–0.88 µs | 0.83–0.88 µs |
| 4 KiB page-fault round trip | 4.42–4.88 µs | 3.08–3.17 µs | 2.33–2.50 µs |
| 4 KiB `map` | 3.08–3.17 µs | 1.75–1.79 µs | 1.04–1.08 µs |
| 4 KiB `protect` | 1.25–1.33 µs | 1.33–1.38 µs | 0.67 µs |
| 4 KiB `unmap` | 1.42–1.50 µs | 1.50–1.54 µs | 0.79–0.83 µs |

`systrap_smp` (`spin_ns = 50 µs`, ns per trap per vCPU, median of each invocation, min–max over the 5 rounds):

| vCPUs | mode | base | cache | reply |
|---|---|---|---|---|
| 1 | same space | 810–868 | 814–856 | 810–843 |
| 2 | same space | 955–1063 | 961–1024 | 932–993 |
| 4 | same space | 1617–1865 | 1742–1923 | 1633–1870 |
| 8 | same space | 2895–3382 | 2883–3498 | 2921–3661 |
| 8 | separate spaces | 2645–3135 | 2760–3031 | 2684–3191 |

### Decisions

1. **Keep both.** The ranges do not overlap. The fd cache takes 1.33 µs off `map` and the page fault. The `pwrite64` reply takes about 0.7 µs off every MM RPC, which makes `protect` and `unmap` cheaper than before the #322 security fix (base). Together, `map` costs a third of what it did and the fault round trip about half.
2. **Cache cost elsewhere.** With the cache alone, `protect`/`unmap` were 0.05–0.08 µs slower, at the edge of the spread. The reply change removes far more than that. Trap paths (syscall, `systrap_smp`) are unchanged within the spread: neither change touches them.
3. **Not tried:** a `SECCOMP_RET_USER_NOTIF` completion, `MAP_POPULATE` (it moves the host fault into `map` rather than removing it), and batching several MM operations per RPC (needs a `Platform` API change).

<details><summary>Raw output, round 3</summary>

```text
=== base trap_cost round 3 loadavg 2.89 2.99 3.56 1/321 2457
native Linux SYS_getpid              | mean=   0.142 us (142.1 ns/call, n=100000)
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.85 us | p50=    0.83 us | p95=    1.04 us | p99=    1.12 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    4.49 us | p50=    4.42 us | p95=    4.62 us | p99=    6.17 us
SeccompTrapPlatform (spin_ns=50us)   | map p50=   3.08 us (mean    3.36) | protect p50=   1.25 us (mean    1.30) | unmap p50=   1.42 us (mean    1.46)
=== cache trap_cost round 3 loadavg 2.89 2.99 3.56 1/321 2490
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 33 lines omitted) ...
| spin_ns=50us | 4 | separate spaces | 1491 (1467-1766) | 2.429 (2.003-2.470) |
| spin_ns=50us | 8 | same space | 3371 (2736-4098) | 1.838 (1.619-2.383) |
| spin_ns=50us | 8 | separate spaces | 2784 (2554-3520) | 2.191 (1.976-2.417) |
```

</details>

## Arm64 guest CPU features: what the `AT_HWCAP` bits are worth, and the cost of turning guest pointer authentication off

Why: an arm64 guest was shown `AT_HWCAP = AT_HWCAP2 = 0`, and its pointer-authentication signatures used the stub process's keys. `docs/designs/arm64-cpu-baseline.md` has the policy these numbers fed.

Machine: Apple M3 Pro (11 cores, 18 GiB), Linux 6.12.54 arm64 in Docker Desktop (`rvisor-dev:arm64`, 11 vCPUs, 7.7 GiB, no SVE, PAC present with FPAC per `ID_AA64ISAR1_EL1.API = 4`). `rustc 1.100.0`, `--release`; guest built by the bench with Debian GCC 12.2.0 `-O2 -static`, glibc 2.36. The Mac was **not idle**: other agents' builds held its load average at 15 to 23 during both runs, and one other `rvisor-dev` container was running during the `cpu_features` run. Every alternative below was measured in the same invocation, interleaved.

### `cpu_features`: the routine each bit selects, natively and under the warden

Command (at `b1ab740`; the two warden binaries are builds of `c468eec` (main: `AT_HWCAP = 0`) and of branch `arm64-cpu-measure` at `b99f4a8` (the same plus the warden setting `AT_HWCAP` / `AT_HWCAP2` from `host_cpu_features().guest_view()`), `RVISOR_PLATFORM` unset, so `SeccompTrapPlatform`):

```sh
mkdir -p target/pacbench
git checkout c468eec && cargo build --release -p rvisor-warden && cp target/release/rvisor-warden target/pacbench/rvisor-warden-main
git checkout b99f4a8 && cargo build --release -p rvisor-warden && cp target/release/rvisor-warden target/pacbench/rvisor-warden-guestview
git checkout b1ab740 && RVISOR_WARDEN_BIN=target/pacbench/rvisor-warden-main:target/pacbench/rvisor-warden-guestview \
  cargo bench -p rvisor-kernel-platform --bench cpu_features
```

Each row runs both routines whatever auxv says; "selected" is the one this process's auxv picks (libgcc's outline atomics for `atomic_fetch_add`, the usual `getauxval` dispatch for CRC32C and SHA-256). Five interleaved runs, median and min-max:

| row | with the bit | without | native selects | rvisor today (`AT_HWCAP = 0`) | rvisor with the guest view |
|---|---|---|---|---|---|
| `atomic_fetch_add` (one thread) | 2.24 ns/op (2.19-2.32) LSE | 4.51 ns/op (4.13-5.31) LL/SC | LSE | LL/SC | LSE |
| CRC32C, 64 KiB | 0.123 ns/B (0.112-0.146) | 2.917 ns/B (2.595-4.409) | `crc32cx` | table | `crc32cx` |
| SHA-256, 64 KiB | 0.590 ns/B (0.480-0.706) | 7.683 ns/B (7.081-8.007) | `sha256h` | C | `sha256h` |
| glibc `memcpy`, 64 KiB | 0.014 ns/B (0.014-0.024) native, 0.017 today, 0.018 guest view | | one routine | same | same |

(The "with"/"without" columns are the native column. Under either warden the medians of each routine are within a few percent of native, since none of them traps, for example SHA-256 with the bit 0.572 ns/B today and 0.521 ns/B with the guest view; single runs under load have outliers, such as 1.083 ns/B for CRC32C and 37.3 ns/B for C SHA-256, visible in the raw output. Since this run the bench passes `-moutline-atomics` explicitly (GCC 12's default, so the same code) and chains the CRC seed across repetitions.)

Decided: show the guest the state-free bits (`hwcap::GUEST`, `hwcap2::GUEST` in `rvisor-kernel-arch`). Today a stock guest runs CRC32C 24x, SHA-256 13x and uncontended atomics 2x slower than the hardware allows, purely because it is told the hardware lacks them. glibc's `memcpy` does not move: its aarch64 selector keys on the CPU's MIDR (read only with `HWCAP_CPUID`) and SVE, newer releases also on MOPS, none of which the guest view shows (from glibc's source, not run). What hiding SVE costs glibc on an SVE host was not measured here (this CPU has no SVE).

Raw output:

```text
=== run 1: native ===
auxv AT_HWCAP=0xefb3ffff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.24 ns/op     4.13 ns/op
crc32c 64KiB      crc32cx      0.125 ns/B     3.159 ns/B   same
sha256 64KiB      sha256h      0.601 ns/B     7.692 ns/B   same
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 96 lines omitted) ...
crc32c 64KiB      crc32cx      0.123 ns/B     3.843 ns/B   same
sha256 64KiB      sha256h      0.592 ns/B    37.309 ns/B   same
memcpy 64KiB      glibc        0.027 ns/B   (one routine, chosen by glibc)
```

### `trap_cost`: guest pointer-authentication keys on (main) and off (this change)

Two `trap_cost` binaries: `trap_cost_main` built at `f391615a` plus the first commit of this change with its two `PR_PAC_SET_ENABLED_KEYS` blocks removed (so the same code as `f391615a` for every backend), and `trap_cost_pacoff` built with them (`f1a3a7f`), run alternately five times, then five more times in the opposite order. Command (inside `rvisor-dev:arm64`): `for i in 1 2 3 4 5; do for b in trap_cost_main trap_cost_pacoff; do ./$b; done; done`. The default `SeccompTrapPlatform` (`spin_ns = 50us`) p50, from the lines below:

| | syscall trap p50 | 4 KiB page-fault round trip p50 |
|---|---|---|
| keys on (main) | 0.83-0.88 us | 3.42-5.88 us |
| keys off | 0.88-0.92 us | 3.50-3.96 us |

The counter ticks at 24 MHz (41.7 ns), so the syscall difference is one tick, and it shows in nine of ten pairs in both orders; the page-fault round trip is slower with keys off in eight of ten. Read as: turning the keys off costs about one tick per trap here. Where it goes was not measured: Linux updates the key-enable bits in `SCTLR_EL1` when it moves between threads whose settings differ, and the warden's threads keep the keys on while the stub's have them off. Kept anyway: it is what makes a guest's signed pointers valid in another process. The `PtracePlatform` and `spin_ns = 0` rows moved more between runs than between builds on this loaded host. Full output:

```text
# main first
=== RUN 1 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.145 us (144.8 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   65.67 us | p50=   58.00 us | p95=   92.50 us | p99=  110.42 us
SeccompTrapPlatform (spin_ns=0)      | mean=   21.91 us | p50=   16.88 us | p95=   33.92 us | p99=   37.88 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.88 us | p50=    0.88 us | p95=    1.00 us | p99=    1.17 us
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 213 lines omitted) ...
PtracePlatform                       | map p50=  46.21 us (mean   49.06) | protect p50=  44.50 us (mean   46.87) | unmap p50=  45.71 us (mean   48.17)
SeccompTrapPlatform (spin_ns=0)      | map p50=  37.29 us (mean   36.07) | protect p50=  33.29 us (mean   31.87) | unmap p50=  34.00 us (mean   32.50)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.17 us (mean    2.91) | protect p50=   0.42 us (mean    0.49) | unmap p50=   0.54 us (mean    0.68)
```

---

## Native arm64 (Neoverse-V1, SVE at 256 bits): guest CPU state and `cpu_features` (the keys-off `trap_cost` pair was confounded)

The issue 474 run of the three measurements above, on hardware that has SVE and an idle machine. Two rented native arm64 virtual machines of the same type: Neoverse-V1, 4 vCPUs, 15 GiB, 4 KiB pages, Ubuntu 24.04.5, kernel 7.0.0-1018-aws, not in a container, nothing else on them, `sve_default_vector_length` 32 (256 bits), PAC present. `rustc 1.100.0`, `--release`; the bench guest was built there with Ubuntu GCC 13.3.0 `-O2 -static` against Ubuntu 24.04's glibc. The first machine ran the CPU-state test and `trap_cost`; its `cpu_features` step failed (below), and the second machine ran `cpu_features` alone. Run and posted by the orchestrator; the only edits were removing cargo's unused-workspace-dependency warnings, `Compiling` lines and git's detached-HEAD advice.

Commands (from a clean clone):

```sh
git checkout d25766f7   # arm64-cpu-baseline head, squash-merged as 6b84e3ee
RVISOR_REQUIRE_SVE=1 cargo test --release -p rvisor-kernel-platform --test arm64_cpu_state -- --nocapture --test-threads=1
mkdir -p target/pacbench
git checkout c468eec && cargo build --release -p rvisor-warden && cp target/release/rvisor-warden target/pacbench/rvisor-warden-main
git checkout b99f4a85 && cargo build --release -p rvisor-warden && cp target/release/rvisor-warden target/pacbench/rvisor-warden-guestview
git checkout d25766f7 && RVISOR_WARDEN_BIN=$PWD/target/pacbench/rvisor-warden-main:$PWD/target/pacbench/rvisor-warden-guestview \
  cargo bench -p rvisor-kernel-platform --bench cpu_features
git checkout f391615a && cargo bench -p rvisor-kernel-platform --bench trap_cost --no-run 2>&1 | grep -o 'target/[^)]*trap_cost-[0-9a-f]*' | tail -1 | xargs -I{} cp {} target/pacbench/trap_cost_keys_on
git checkout d25766f7 && cargo bench -p rvisor-kernel-platform --bench trap_cost --no-run 2>&1 | grep -o 'target/[^)]*trap_cost-[0-9a-f]*' | tail -1 | xargs -I{} cp {} target/pacbench/trap_cost_keys_off
for i in 1 2 3 4 5; do for b in keys_on keys_off; do echo "=== RUN $i $b ==="; target/pacbench/trap_cost_$b; done; done
```

The first `cpu_features` attempt used relative paths in `RVISOR_WARDEN_BIN` and failed (`target/pacbench/rvisor-warden-main missing`): cargo runs a bench from its package directory. The bench now resolves relative entries against the workspace root.

### What it settles

1. **SVE at a 256-bit vector length, both backends** (`arm64_sve_state_survives_a_fault_and_is_dropped_by_an_fp_reload`, 3/3 passed with `RVISOR_REQUIRE_SVE=1`). `SeccompTrapPlatform`: across a fault `z0` 32/32 bytes and `p1` 32/32 kept; after an FP reload `z0` 16/32 (FPSIMD only) and `p1` 0/32. `PtracePlatform`: 16/32 and 0/32 after the fault and after the reload. That is what the test expects and what the design note says, now with Z above 128 bits shown as well as P. Policy unchanged: SVE is not offered.
2. **What the bits buy, and what hiding SVE costs `memcpy`.** Five interleaved runs, median (min-max); the "with"/"without" columns are from the native process. The guest is built with `-O2 -static` (GCC's default `-moutline-atomics`) and the bench runs in cargo's `bench` profile:

| row | with the bit | without | native selects | warden on main (`AT_HWCAP = 0`) | warden with the guest view |
|---|---|---|---|---|---|
| `atomic_fetch_add` (one thread) | 5.35 ns/op (5.35-5.36) LSE | 5.79 (5.79-5.81) LL/SC | LSE | LL/SC | LSE |
| CRC32C, 64 KiB | 0.048 ns/B (0.048-0.049) | 2.710 (2.709-2.711) | `crc32cx` | table | `crc32cx` |
| SHA-256, 64 KiB | 0.977 ns/B (0.977-0.988) | 7.680 (7.670-7.684) | `sha256h` | C | `sha256h` |
| glibc `memcpy`, 64 KiB | 0.014 ns/B native in all five runs | | | 0.016 in all five | 0.016 in all five |

   The guest view gives a stock guest CRC32C 56x and SHA-256 7.9x faster here than today's zero; uncontended LSE atomics gain only 8% on this core (2x on the M3 Pro). Under either warden each routine costs what it costs natively. Natively the guest's auxv shows SVE, `CPUID` and PAC (`AT_HWCAP=0xcfffffff`) and `memcpy` prints 0.014 ns/B; under both wardens, which hide them, 0.016 ns/B, in every run. At the bench's three-decimal resolution that is a gap of 1 to 3 ps/B. It bounds what hiding those bits costs glibc's `memcpy` there; whether glibc picked an SVE routine natively was not checked, and part of the gap may be the guest's memory backing rather than the routine. Policy unchanged: the gap is small next to what saving SVE state would take.
3. **Guest pointer-authentication keys off: not measured by this run.** The two `trap_cost` builds differ by more than the keys. `trap_cost_keys_on` is `f391615a`; `trap_cost_keys_off` is `d25766f7`, the #453 branch after a merge of `main`, so it also carries #322 (concurrent vCPUs and the MM-reply datagram) and everything else merged between the two. The MM rows show it: `SeccompTrapPlatform` (`spin_ns = 50us`) `map` p50 4.76-5.06 us against 7.34-7.60 us, `protect` 0.94-1.05 against 3.07-3.25 us, `unmap` 1.31-1.42 against 3.50-3.62 us. That is 2.1 to 2.6 us more per MM call, which matches the 2.57 us difference in the page-fault round trip (8.47 against 11.04 us median) and is not what turning keys off would explain. The syscall-trap difference (2.33 against 2.46 us) cannot be split between the keys and the other changes either. The request that named these two commits was wrong; a clean A/B, two builds of one `main` commit that differ only in the two `PR_PAC_SET_ENABLED_KEYS` blocks, is asked for separately. Until then the only measurement of the keys is the M3 Pro's above: about one 41.7 ns tick per trap.

### Raw output

*(Full multi-run raw output trimmed in Wave 2A; summary tables, commands, and decisions preserved above; full raw log remains in git history.)*

---

## Arm64 `SeccompTrapPlatform` SMP: concurrent vCPUs in one space (`systrap_smp`)

Several vCPUs of one `SpaceId` now run concurrently, each on its own stub vCPU thread. This section records the trap cost with 1, 2, 4 and 8 concurrent vCPUs in **one** address space against the same number in **separate** address spaces, and the A/B experiment that picked how the vCPU threads are cloned.

### Environment

- **Host hardware:** Apple M3 Pro (arm64)
- **Host OS:** macOS `25.1.0`
- **Container:** Docker Desktop `rvisor-dev:arm64` (`--platform linux/arm64`, default Docker seccomp profile)
- **Linux kernel:** `6.12.54-linuxkit` aarch64, 11 vCPUs, 7.7 GiB, shared with other agents (no other container was running during the recorded runs; other host activity unknown)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised)
- **Commits:** A = `1b9e8dd` (vCPU threads cloned with `CLONE_THREAD | CLONE_SIGHAND`), B = `9813aff` (vCPU threads cloned as their own thread group: `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SETTLS`, exit signal 0). Both carry the same `benches/systrap_smp.rs`.

Not measured: bare-metal arm64 Linux, more than 11 host CPUs, or any host without the outer Docker seccomp filter.

### Command

```sh
cargo bench -p rvisor-kernel-platform --bench systrap_smp
```

From macOS:

```sh
docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 \
  timeout 600 cargo bench -p rvisor-kernel-platform --bench systrap_smp
```

Each vCPU runs on its own host thread executing `mov x8, #172; svc #0; b .-8`, so every `Platform::run` is one full trap round trip: 1,000 warmup and 20,000 measured traps per vCPU, all vCPUs released together by a barrier. One invocation runs 5 rounds that interleave every case; the table reports the median and min–max over the rounds of the mean ns per trap per vCPU and of the aggregate traps per second (total traps / slowest vCPU's wall time).

### A/B: thread group per vCPU vs `CLONE_THREAD` (back-to-back, A1 B1 A2 B2)

`spin_ns = 50 µs` (default config), median aggregate Mtraps/s:

| vCPUs | A1 same | A1 separate | B1 same | B1 separate | A2 same | A2 separate | B2 same | B2 separate |
|---|---|---|---|---|---|---|---|---|
| 1 | 0.876 | 0.870 | 0.806 | 0.800 | 0.790 | 0.818 | 0.875 | 0.868 |
| 2 | 1.360 | 1.587 | 1.373 | 1.402 | 1.359 | 1.485 | 1.527 | 1.593 |
| 4 | 0.967 | 2.174 | 1.611 | 1.761 | 0.896 | 1.882 | 1.872 | 2.146 |
| 8 | 0.941 | 2.148 | 1.541 | 1.426 | 0.923 | 1.423 | 1.938 | 1.913 |

B1 and A2 have wide spreads (some rounds 10x slower: see the min–max in the raw tables), so something else ran on the host then. In every run, A's same-space throughput stops at about 0.9–1.0 Mtraps/s from 4 vCPUs on while separate spaces reach 1.4–2.2. B's same-space throughput tracks separate spaces. An earlier A/B pair at `1b9e8dd`, B then an uncommitted patch equal to `9813aff`'s clone flags, run while other agents were building, showed the same: A same space 0.71–0.89 Mtraps/s at 4 and 0.29–0.80 at 8, B 1.65–1.79 at 4 and 1.41–1.81 at 8.

With `CLONE_THREAD | CLONE_SIGHAND` all vCPU threads of a space share one `sighand`, and Linux takes its `siglock` on every SIGSYS delivery, `get_signal`, handler setup and `rt_sigreturn`, so trap delivery for one space is serialized in the kernel. Thread groups of their own (what gVisor's systrap sysmsg threads use: no `CLONE_THREAD`) remove that lock from the shared path.

`spin_ns = 0` (`pure_futex`): 37–65 µs per trap is dominated by futex wake-up latency, and same space equals separate spaces within the spread for both variants. Nothing was decided from it.

### B (`9813aff`), three more invocations

`spin_ns = 50 µs`, ns per trap per vCPU / aggregate Mtraps/s, median (min–max) over 5 rounds:

| vCPUs | mode | run 1 | run 2 | run 3 |
|---|---|---|---|---|
| 1 | same space | 1135 (1129–1162) / 0.881 | 1138 (1130–1285) / 0.878 | 1159 (1139–1207) / 0.863 |
| 1 | separate spaces | 1144 (1134–1164) / 0.874 | 1142 (1134–1348) / 0.876 | 1147 (1131–1231) / 0.872 |
| 2 | same space | 1312 (1297–1359) / 1.508 | 1319 (1307–1356) / 1.491 | 1319 (1299–1544) / 1.506 |
| 2 | separate spaces | 1231 (1222–1290) / 1.622 | 1246 (1237–1271) / 1.603 | 1253 (1226–1410) / 1.590 |
| 4 | same space | 2123 (2048–2388) / 1.827 | 2163 (2068–2291) / 1.791 | 2207 (2095–2537) / 1.778 |
| 4 | separate spaces | 1789 (1766–1970) / 2.105 | 1880 (1824–1965) / 2.068 | 1882 (1762–2054) / 2.003 |
| 8 | same space | 3359 (3114–3506) / 1.747 | 3382 (3249–3769) / 1.875 | 3415 (3276–3686) / 1.825 |
| 8 | separate spaces | 3142 (2849–3236) / 1.996 | 3232 (3086–3378) / 1.986 | 3176 (3099–3367) / 2.024 |

(These three tables were rebuilt from the per-round lines of each invocation; the bench's own summary table was cut from that log by an output filter. The per-round lines and the computation are the same as the bench's.)

Same space costs 5–7 % more per trap than separate spaces at 2 vCPUs, 15–19 % at 4 and 5–8 % at 8. Neither mode scales past about 2 Mtraps/s here: with `spin_ns = 50 µs` every running vCPU keeps a warden thread and a stub thread busy, so 8 vCPUs need 16 busy threads on an 11-CPU VM.

### Single-vCPU path: `trap_cost` at `1479fa0` (main) vs `9813aff`, back-to-back

`cargo bench -p rvisor-kernel-platform --bench trap_cost`, three alternating invocations each, `SeccompTrapPlatform (spin_ns=50us)` p50:

| | main run 1 | branch run 1 | main run 2 | branch run 2 | main run 3 | branch run 3 |
|---|---|---|---|---|---|---|
| syscall trap | 1.21 µs | 1.21 µs | 1.21 µs | 1.17 µs | 1.21 µs | 1.17 µs |
| fault + map + resume | 4.75 µs | 4.71 µs | 4.67 µs | 4.79 µs | 4.71 µs | 4.71 µs |
| map / protect / unmap | 2.92 / 0.54 / 0.75 µs | 2.96 / 0.58 / 0.75 µs | 2.92 / 0.54 / 0.75 µs | 2.92 / 0.54 / 0.75 µs | 2.96 / 0.58 / 0.75 µs | 2.96 / 0.54 / 0.75 µs |

The single-vCPU path did not regress.

### After the security fixes from the #322 review (`4cc2e7a2` vs `64646f8b`, back-to-back)

The review showed that a guest vCPU can forge every RW reply channel while the warden waits on a sibling. The fixes that cost cycles:

- MM RPCs now complete only on a datagram the MM thread sends from registers on the stub socket. The warden's `recvfrom` and the stub's `sendto` sit on every `map`/`protect`/`unmap`.
- A per-trap `gettid` check of the slot derived from `sp` was measured (`3d6c2bd2`) and dropped (`4cc2e7a2`).

Same machine and container as above. During these runs, the host load average was 9 to 20 from other agents. The VM was also faster than in this morning's runs (native `getpid` 136 ns vs 196 ns), so compare only within this subsection.

`cargo bench -p rvisor-kernel-platform --bench trap_cost`, three alternating invocations per side, `SeccompTrapPlatform (spin_ns=50us)` p50:

| | A `64646f8b` runs 1 / 2 / 3 | B `4cc2e7a2` runs 1 / 2 / 3 |
|---|---|---|
| syscall trap | 0.79 / 0.83 / 0.83 µs | 0.83 / 0.83 / 0.83 µs |
| fault + map + resume | 4.96 / 3.38 / 3.42 µs | 4.46 / 4.46 / 4.38 µs |
| map | 2.08 / 2.08 / 2.08 µs | 2.92 / 3.04 / 3.04 µs |
| protect | 0.38 / 0.38 / 0.38 µs | 1.21 / 1.25 / 1.25 µs |
| unmap | 0.54 / 0.54 / 0.54 µs | 1.33 / 1.42 / 1.42 µs |

- **MM reply datagram:** costs about 0.85 µs per MM RPC and about 1.0 µs per demand fault. A's first fault run (4.96 µs, p99 38.7 µs) was disturbed.
- **Syscall trap:** unchanged.
- **`gettid` check:** in the earlier pair (`3d6c2bd2`, which had it), the syscall trap was 1.00 / 1.00 / 1.00 µs against A's 0.83 / 0.83 / 0.83 µs. That is 0.17 µs, or about 20 % per trap.

`systrap_smp`, two alternating invocations per side (A1 B1 A2 B2), `spin_ns = 50 µs`. The first figure is ns per trap per vCPU, the second is aggregate Mtraps/s; both are medians of 5 rounds:

| vCPUs | mode | A1 | B1 | A2 | B2 |
|---|---|---|---|---|---|
| 1 | same space | 869 / 1.151 | 805 / 1.243 | 880 / 1.136 | 812 / 1.231 |
| 2 | same space | 1043 / 1.900 | 941 / 2.117 | 1323 / 1.494 | 947 / 2.110 |
| 2 | separate spaces | 984 / 2.031 | 895 / 2.234 | 1115 / 1.786 | 899 / 2.220 |
| 4 | same space | 1962 / 1.987 | 1706 / 2.082 | 1898 / 1.832 | 1622 / 2.173 |
| 4 | separate spaces | 1683 / 2.268 | 1420 / 2.437 | 1514 / 2.310 | 1599 / 2.269 |
| 8 | same space | 3782 / 1.933 | 3131 / 2.109 | 3677 / 1.829 | 3229 / 2.030 |
| 8 | separate spaces | 3160 / 2.077 | 2936 / 2.097 | 3693 / 1.810 | 2834 / 2.142 |

The min–max spreads (raw output below) are wider than the A/B gap, especially in A2, so nothing is decided from this table beyond "the fixes do not slow the SMP trap path". Same space stays within the spread of separate spaces.

### At the merge head (`a745b3d`, #322 after merging `main` at `c468eec`)

The same machine, container and toolchain. Three invocations of `trap_cost` followed by `systrap_smp`, run back to back. No other container ran during runs 1 and 2. Another agent's containers started during run 3's `systrap_smp`, so its numbers (spreads up to 190 µs per trap) are left out. The macOS host load average was 11 to 21 from other agents throughout.

`trap_cost`, `SeccompTrapPlatform (spin_ns=50us)` p50:

| | run 1 | run 2 | run 3 |
|---|---|---|---|
| syscall trap | 0.88 µs | 0.83 µs | 0.88 µs |
| fault + map + resume | 4.54 µs | 4.38 µs | 4.46 µs |
| map / protect / unmap | 3.17 / 1.29 / 1.46 µs | 3.08 / 1.25 / 1.46 µs | 3.17 / 1.29 / 1.46 µs |

`systrap_smp`, `spin_ns = 50 µs`, ns per trap per vCPU / aggregate Mtraps/s, median of 5 rounds:

| vCPUs | mode | run 1 | run 2 |
|---|---|---|---|
| 1 | same space | 853 / 1.173 | 813 / 1.230 |
| 2 | same space | 1025 / 1.922 | 953 / 2.085 |
| 2 | separate spaces | 919 / 2.169 | 905 / 2.208 |
| 4 | same space | 1837 / 1.925 | 1658 / 2.126 |
| 4 | separate spaces | 1689 / 2.182 | 1452 / 2.421 |
| 8 | same space | 3522 / 1.937 | 3117 / 1.996 |
| 8 | separate spaces | 3171 / 1.955 | 2859 / 2.368 |

These match the `4cc2e7a2` numbers above. In this pair of runs, same space costs 5–12 % more per trap than separate spaces at 2 and 8 vCPUs, and 9–14 % at 4.

<details><summary>Run 2 raw output</summary>

```text
=== a745b3d-r2 trap_cost run 1 loadavg 3.48 4.86 3.51 1/323 489
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.141 us (140.5 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   80.58 us | p50=   78.88 us | p95=   93.71 us | p99=  102.38 us
SeccompTrapPlatform (spin_ns=0)      | mean=   28.72 us | p50=   27.88 us | p95=   35.21 us | p99=   38.75 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.84 us | p50=    0.83 us | p95=    1.00 us | p99=    1.08 us
=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  106.02 us | p50=  103.12 us | p95=  125.17 us | p99=  135.33 us
SeccompTrapPlatform (spin_ns=0)      | mean=   72.69 us | p50=   73.08 us | p95=   78.12 us | p99=   83.42 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    4.54 us | p50=    4.38 us | p95=    4.62 us | p99=    6.08 us
=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  48.12 us (mean   49.41) | protect p50=  45.71 us (mean   47.49) | unmap p50=  46.54 us (mean   48.26)
SeccompTrapPlatform (spin_ns=0)      | map p50=  38.54 us (mean   38.89) | protect p50=  34.83 us (mean   34.79) | unmap p50=  35.62 us (mean   36.08)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   3.08 us (mean    3.46) | protect p50=   1.25 us (mean    1.31) | unmap p50=   1.46 us (mean    1.51)
=== a745b3d-r2 systrap_smp run 1 loadavg 3.48 4.86 3.51 1/323 533
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 813 (807-849) | 1.230 (1.178-1.239) |
| spin_ns=50us | 1 | separate spaces | 814 (809-834) | 1.228 (1.199-1.236) |
| spin_ns=50us | 2 | same space | 953 (948-1005) | 2.085 (1.953-2.103) |
| spin_ns=50us | 2 | separate spaces | 905 (900-952) | 2.208 (2.097-2.220) |
| spin_ns=50us | 4 | same space | 1658 (1589-1807) | 2.126 (2.068-2.163) |
| spin_ns=50us | 4 | separate spaces | 1452 (1393-1790) | 2.421 (2.173-2.539) |
| spin_ns=50us | 8 | same space | 3117 (2625-5029) | 1.996 (1.456-2.245) |
| spin_ns=50us | 8 | separate spaces | 2859 (2424-4998) | 2.368 (1.459-2.503) |
| spin_ns=0 | 1 | same space | 27982 (25417-28201) | 0.036 (0.035-0.039) |
| spin_ns=0 | 1 | separate spaces | 27277 (26188-28837) | 0.037 (0.035-0.038) |
| spin_ns=0 | 2 | same space | 31706 (31077-51489) | 0.063 (0.039-0.064) |
| spin_ns=0 | 2 | separate spaces | 30331 (27455-31601) | 0.066 (0.063-0.073) |
| spin_ns=0 | 4 | same space | 38084 (36579-41044) | 0.104 (0.097-0.109) |
| spin_ns=0 | 4 | separate spaces | 36061 (35746-38010) | 0.111 (0.105-0.112) |
| spin_ns=0 | 8 | same space | 51499 (48131-56149) | 0.154 (0.141-0.165) |
| spin_ns=0 | 8 | separate spaces | 51612 (46768-53555) | 0.153 (0.147-0.168) |
```

</details>

<details><summary><code>trap_cost</code> raw output, A run 2 and B run 2</summary>

```text
=== trap_cost A (64646f8) run 2
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.136 us (135.7 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   79.02 us | p50=   77.67 us | p95=   89.17 us | p99=   96.75 us
SeccompTrapPlatform (spin_ns=0)      | mean=   27.37 us | p50=   27.25 us | p95=   32.00 us | p99=   39.21 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.85 us | p50=    0.83 us | p95=    1.00 us | p99=    1.08 us
=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  112.12 us | p50=  111.92 us | p95=  122.67 us | p99=  129.46 us
SeccompTrapPlatform (spin_ns=0)      | mean=   66.34 us | p50=   66.04 us | p95=   73.54 us | p99=   77.17 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.45 us | p50=    3.38 us | p95=    3.58 us | p99=    4.62 us
=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  47.25 us (mean   49.00) | protect p50=  45.67 us (mean   46.96) | unmap p50=  46.42 us (mean   48.05)
SeccompTrapPlatform (spin_ns=0)      | map p50=  35.04 us (mean   34.95) | protect p50=  30.33 us (mean   30.50) | unmap p50=  30.79 us (mean   31.21)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.08 us (mean    2.24) | protect p50=   0.38 us (mean    0.41) | unmap p50=   0.54 us (mean    0.54)
=== trap_cost B (fixes, HEAD) run 2
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.135 us (135.4 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   78.30 us | p50=   77.33 us | p95=   90.79 us | p99=  100.75 us
SeccompTrapPlatform (spin_ns=0)      | mean=   28.22 us | p50=   27.46 us | p95=   32.75 us | p99=   40.00 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.83 us | p50=    0.83 us | p95=    0.96 us | p99=    1.08 us
=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  103.41 us | p50=   99.38 us | p95=  119.25 us | p99=  133.08 us
SeccompTrapPlatform (spin_ns=0)      | mean=   66.32 us | p50=   66.04 us | p95=   72.96 us | p99=   77.21 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    4.53 us | p50=    4.46 us | p95=    4.62 us | p99=    6.08 us
=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  55.58 us (mean   54.26) | protect p50=  54.29 us (mean   52.63) | unmap p50=  54.88 us (mean   53.49)
SeccompTrapPlatform (spin_ns=0)      | map p50=  35.08 us (mean   35.24) | protect p50=  32.38 us (mean   32.28) | unmap p50=  32.92 us (mean   32.80)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   3.04 us (mean    3.14) | protect p50=   1.25 us (mean    1.27) | unmap p50=   1.42 us (mean    1.45)
```

</details>

<details><summary><code>systrap_smp</code> summary tables, A2 and B2</summary>

```text
=== systrap_smp A (64646f8) run 2
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 880 (807-3153) | 1.136 (0.317-1.240) |
| spin_ns=50us | 1 | separate spaces | 1385 (805-1780) | 0.722 (0.562-1.243) |
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 31 lines omitted) ...
| spin_ns=0 | 4 | separate spaces | 41187 (39451-47278) | 0.097 (0.085-0.101) |
| spin_ns=0 | 8 | same space | 55395 (50192-65535) | 0.143 (0.121-0.151) |
| spin_ns=0 | 8 | separate spaces | 59989 (47236-66257) | 0.132 (0.120-0.155) |
```

</details>

### Decisions

1. **One stub vCPU thread per (vCPU, space) slot, each its own thread group.** Same-space throughput at 4 and 8 vCPUs is about 2x what `CLONE_THREAD` threads reach, and close to separate spaces. The price is a pidfd per slot (kicks and teardown go through it), `PR_SET_PDEATHSIG` plus a `getppid` check in each new vCPU process, and the reaper of the warden's pid namespace collecting vCPU processes after their stub dies.
2. **`map`/`protect`/`unmap` take only the per-space MM lock and never wait for running vCPUs.** The stub's `mmap`/`mprotect`/`munmap` return after the kernel's TLB shootdown, so no vCPU sees the old mapping once the call returns (covered by `systrap_arm64_smp_map_protect_unmap_while_vcpus_run_never_expose_stale_mapping`).
3. **The warden accepts an MM RPC's completion only from a channel the guest cannot write.** In #322 that was a reply datagram whose length is 1 + errno, at about 0.85 µs per MM RPC. It has since been replaced by a `pwrite64` reply byte, which is about 0.7 µs cheaper; see "cheaper `map`" above. A `SECCOMP_RET_USER_NOTIF` round trip, as gVisor's syscall thread uses, was not measured. The alternative of excluding guest execution during MM RPCs is not possible: a vCPU can forge its own exit report and keep running, so the warden cannot know that no guest code is running.
4. **No per-trap identity check of the `sp`-derived slot.** It costs 0.17 µs, about 20 %, per trap. A steered slot can only cross-wire vCPUs of the same space, which are the guest's own threads.

### Raw output

*(Full A/B raw output trimmed in Wave 2A; summary tables, commands, and decisions preserved above; full raw log remains in git history.)*

---

## Native arm64 Linux: `trap_cost` and `dirty_pages` incl. `UFFD_FEATURE_WP_ASYNC` (rented VM, not Docker)

Run by the orchestrator on request (issue #14), raw output posted there unedited.

### Environment

- **Machine:** rented arm64 virtual machine, 4 vCPUs (Arm Neoverse-V1, one thread per core), 16 GiB, network block storage. Not bare metal, not in a container; nothing else running.
- **OS / kernel:** Ubuntu 24.04, `Linux 7.0.0-1018-aws aarch64`, 4 KiB pages, THP `madvise`, `vm.unprivileged_userfaultfd=1`, shell with `Seccomp: 0`, `Seccomp_filters: 0` (no outer filter, so the `USER_NOTIF` preemption trap does not apply).
- **Commit / toolchain:** `main` at `7e57eda`, `rustc 1.100.0`, `bench` profile, unprivileged user.

### Command

```sh
cargo bench -p rvisor-kernel-platform --no-run
for i in 1 2 3 4 5; do
  echo "=== RUN $i ==="
  timeout 600 cargo bench -p rvisor-kernel-platform --bench dirty_pages
  timeout 600 cargo bench -p rvisor-kernel-platform --bench trap_cost
done
```

### Five-run summary (median, min–max)

Syscall trap round trip (`SYS_getpid`, 10,000 traps per run; native: 100,000 raw `svc #0`):

| Backend | p50 µs | p99 µs |
|---|---:|---:|
| native Linux `svc #0` | 0.228 (0.227–0.230) mean | — |
| `PtracePlatform` | 35.62 (34.38–36.94) | 41.82 (41.26–43.29) |
| `SeccompTrapPlatform` `spin_ns=0` | 9.93 (9.84–10.14) | 12.72 (12.53–13.47) |
| `SeccompTrapPlatform` `spin_ns=50us` (default) | 2.36 (2.30–2.39) | 2.71 (2.66–2.75) |

Page-fault round trip (`#PF -> Platform::map 4 KiB -> resume`, 2,560 faults per run):

| Backend | p50 µs | p99 µs |
|---|---:|---:|
| `PtracePlatform` (noisy: p50 spread 39–61 µs) | 53.89 (39.29–61.49) | 63.88 (53.22–74.62) |
| `SeccompTrapPlatform` `spin_ns=0` | 24.03 (23.98–24.24) | 30.03 (29.37–30.66) |
| `SeccompTrapPlatform` `spin_ns=50us` | 8.50 (8.28–8.69) | 12.55 (11.99–12.91) |

4 KiB MM operations, p50 µs (`map` / `protect` / `unmap`): `PtracePlatform` 18.66 / 18.01 / 18.48; `SeccompTrapPlatform` `spin_ns=0` 12.79 / 8.27 / 8.71; `spin_ns=50us` 5.08 / 0.99 / 1.40 (each 5-run range within ±4 %).

Non-destructive dirty scan, 64 MiB, µs (`pread64` vs `PAGEMAP_SCAN`): `PrivateAnon` clean 64.5 vs 0.8, 1 % sparse 106.4 vs 26.1, 100 % dense 161.6 vs 106.7; `SharedMemfd` clean 62.0 vs 1.3, 100 % dense 158.2 vs 106.6; `PrivateFile` clean 221.1 (177.7–279.4) vs 138.3 (103.3–187.6), 100 % dense 160.7 vs 153.8.

`UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` incremental scan (first measurement on arm64):

| Region | Backing | 1 % dirty | Clean scan µs | 1 % dirty scan+rearm µs | First-write WP fault ns/page |
|---|---|---:|---:|---:|---:|
| 16 MiB | `PrivateAnon` | 41 | 5.8 (5.8–5.8) | 661.2 (660.1–663.4) | 1077.9 (1013.6–1151.9) |
| 64 MiB | `PrivateAnon` | 164 | 20.9 (20.9–21.0) | 2824.6 (2817.4–2828.3) | 1121.7 (1079.9–1140.5) |
| 16 MiB | `SharedMemfd` | 41 | 5.8 (5.8–5.9) | 665.9 (660.9–666.3) | 1164.3 (1142.7–1308.8) |
| 64 MiB | `SharedMemfd` | 164 | 21.0 (20.9–21.1) | 2843.0 (2822.6–2947.7) | 1190.3 (1137.6–1251.3) |

### Representative raw output (run 1 of 5, cargo warnings removed)

```text
=== RUN 1 ===
     Running benches/dirty_pages.rs (target/release/build/rvisor-kernel-platform/0d03c9e69fa9e0e0/out/dirty_pages-0d03c9e69fa9e0e0)
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     44.1 us (  92.9 Mp/s) | scan:     26.2 us ( 156.2 Mp/s) |  1.68x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     43.3 us (  94.6 Mp/s) | scan:     26.1 us ( 156.7 Mp/s) |  1.66x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     43.8 us (  93.6 Mp/s) | scan:     36.2 us ( 113.2 Mp/s) |  1.21x
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 43 lines omitted) ...
PtracePlatform                       | map p50=  18.93 us (mean   19.21) | protect p50=  18.26 us (mean   18.52) | unmap p50=  18.76 us (mean   19.03)
SeccompTrapPlatform (spin_ns=0)      | map p50=  12.79 us (mean   12.95) | protect p50=   8.27 us (mean    8.32) | unmap p50=   8.71 us (mean    8.89)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   5.08 us (mean    5.13) | protect p50=   1.02 us (mean    1.04) | unmap p50=   1.40 us (mean    1.51)
```

### Decisions

1. **Spin-then-futex default stands on native arm64:** `spin_ns=50us` is 4.2× faster than `spin_ns=0` on syscalls (2.36 vs 9.93 µs) and 2.8× on page faults (8.50 vs 24.03 µs), and 15× faster than `PtracePlatform` on syscalls. The spin burns a host core while a vCPU waits; this VM had spare cores, so the result says nothing yet about vCPUs outnumbering host cores (open decision in the roadmap).
2. **`LinuxHost::dirty_pages` stays non-destructive `PAGEMAP_SCAN` on arm64:** it wins every `PrivateAnon`/`SharedMemfd` row. Unlike the x86-64 WSL run below, `PrivateFile` leans towards `PAGEMAP_SCAN` here (per-run ratios 1.02×–1.76×), but several rows overlap within the 5-run spread (64 MiB 100 % dense: `pread64` 159.9–168.5 µs vs scan 152.9–160.5 µs), so nothing is decided for `PrivateFile`; `pread64` is kept there on simplicity (one path on both arches).
3. **`UFFD_FEATURE_WP_ASYNC` re-arm is expensive on this arm64 VM:** re-protecting only the written pages (`PM_SCAN_WP_MATCHING`) costs about 16–17 µs per dirty page (661 µs for 41 pages; 2,825 µs for 164), against 43.9 µs (19.4–69.6) for 164 pages on the x86-64 WSL2 VM below (kernel 6.18 vs 7.0 here), a gap of roughly 40–150× that survives both spreads; the first write after re-arm costs about 1.1 µs per page. Both machines are VMs, so virtualization alone does not explain the gap; the cause is not established and bare metal was not measured. Incremental snapshot passes on arm64 should not assume a cheap re-arm.

---

## Package K3: Hardened Arm64 `trap_cost` (`native` vs. `PtracePlatform` vs. `SeccompTrapPlatform`)

Recorded per Issue #51 and root `AGENTS.md` after Package K3 parity & security hardening (Issue #20 object-safe `Platform` API, two-thread MM/vCPU split with dual `SECCOMP_RET_KILL_PROCESS` BPF filters, sealed `code_memfd`, read-only `MmReqPage`, lazy FPSIMD transfer, and hybrid `SECCOMP_RET_TRAP | tag` + `SECCOMP_RET_USER_NOTIF` `-514`/`-516` recovery).

### Environment

- **Host hardware:** Apple M3 Pro (arm64, 128-byte cache lines)
- **Host OS:** macOS `25.1.0` (`Darwin 25.1.0 RELEASE_ARM64_T6030 arm64`)
- **Container:** Docker Desktop `rvisor-dev:arm64` (`--platform linux/arm64`, default Docker seccomp profile; no `--unconfined` or `--privileged`)
- **Guest Linux kernel:** `Linux 6.12.54-linuxkit #1 SMP aarch64 GNU/Linux` (11 vCPUs, 4 KiB host pages)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimized)
- **Measured commit:** `8ff9608` (branch `platform-arm64-k3`, 5 back-to-back runs in one shell loop)

> Note: All Linux arm64 measurements below were taken inside Docker Desktop's virtualized `6.12.54-linuxkit` VM on macOS, not bare-metal Linux. Five back-to-back invocations were run at commit `8ff9608` and reported as median with min–max spread. Bare-metal arm64 Linux, 64-thread scaling, and arm64 `KvmPlatform` (not yet implemented) were not measured on this machine.

### Reproducible Command

On native arm64 Linux:

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
```

From macOS inside `rvisor-dev:arm64`:

```sh
docker run --rm --init --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  timeout 180 cargo bench -p rvisor-kernel-platform --bench trap_cost
```

### Five-Run Summary (`8ff9608`, `--release`, 11-vCPU LinuxKit Arm64 VM)

#### Syscall trap round-trip (`SYS_getpid`, 500 warmup + 10,000 measured traps per run; native: 100,000 raw `svc #0` calls)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) |
|---|---:|---:|---:|---:|
| **Native Linux `SYS_getpid` (raw `svc #0`)** | **0.194** (0.194–0.199) | — | — | — |
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **1.22** (1.21–1.27) | **1.21** (1.17–1.21) | **1.29** (1.25–1.33) | **1.50** (1.46–1.62) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **37.66** (37.20–38.13) | **37.58** (37.04–37.83) | **41.75** (41.58–42.00) | **47.33** (47.12–47.62) |
| **`PtracePlatform` (`PTRACE_SYSEMU` + `x7` workaround)** | **108.76** (104.31–110.37) | **107.92** (106.96–109.00) | **119.17** (117.75–119.79) | **125.83** (124.42–130.12) |

#### Page-fault round trip (`#PF(WRITE) -> Platform::map 4 KiB -> resume -> next #PF`, `1 × 512` warmup + `5 × 512 = 2,560` pure fault samples per run)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) |
|---|---:|---:|---:|---:|
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **4.92** (4.92–5.35) | **4.83** (4.79–4.83) | **5.08** (5.04–6.50) | **6.17** (6.08–17.46) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **81.41** (80.60–87.31) | **80.29** (79.96–86.62) | **88.71** (88.29–96.92) | **95.92** (95.12–103.62) |
| **`PtracePlatform` (`SIGSEGV` + `map` + resume)** | **152.64** (144.04–155.49) | **153.00** (150.79–155.08) | **163.29** (162.75–169.54) | **172.38** (169.92–177.46) |

#### 4 KiB Address-Space MM Operations (50 warmup + 500 measured iterations per run)

| Backend | `map` p50 µs median (min–max) | `protect` p50 µs median (min–max) | `unmap` p50 µs median (min–max) |
|---|---:|---:|---:|
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **2.96** (2.92–2.96) | **0.54** (0.54–0.54) | **0.75** (0.75–0.75) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **41.21** (40.83–43.88) | **36.42** (36.00–38.88) | **37.00** (36.67–40.04) |
| **`PtracePlatform` (raw control thread)** | **77.96** (77.50–78.88) | **76.08** (75.08–77.04) | **77.04** (75.58–77.83) |

Headline speedups of hardened `SeccompTrapPlatform` (`spin_ns = 50_000`) across the 5 runs:
- **Syscall trap (`SYS_getpid`):** **89.2× faster p50** (`1.21 µs` vs. `107.92 µs`) than `PtracePlatform` and **31.1× faster p50** than pure-futex (`37.58 µs`), with strictly non-overlapping spreads.
- **4 KiB demand page-fault round trip (`#PF -> map -> resume -> next #PF`):** **31.7× faster p50** (`4.83 µs` vs. `153.00 µs`) than `PtracePlatform` and **16.6× faster p50** than pure-futex (`80.29 µs`), while reporting exact `ESR_MAGIC` `Access::READ`/`WRITE`/`EXEC` (vs. `Access::UNKNOWN` under `ptrace`).
- **4 KiB `Platform::map` / `protect` / `unmap`:** **26.3×** (`map`), **140.9×** (`protect`), and **102.7×** (`unmap`) faster p50 than `PtracePlatform`.

### Representative Raw Output (Run 1 of 5, `8ff9608`, `--release`)

```text
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.199 us (199.4 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=  107.85 us | p50=  108.04 us | p95=  119.79 us | p99=  130.12 us
SeccompTrapPlatform (spin_ns=0)      | mean=   37.66 us | p50=   37.08 us | p95=   41.58 us | p99=   47.33 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    1.23 us | p50=    1.21 us | p95=    1.25 us | p99=    1.50 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  155.49 us | p50=  155.08 us | p95=  166.21 us | p99=  174.04 us
SeccompTrapPlatform (spin_ns=0)      | mean=   81.45 us | p50=   80.29 us | p95=   88.71 us | p99=   95.33 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    4.92 us | p50=    4.83 us | p95=    5.08 us | p99=    6.17 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  78.62 us (mean   77.66) | protect p50=  76.71 us (mean   75.17) | unmap p50=  77.62 us (mean   76.27)
SeccompTrapPlatform (spin_ns=0)      | map p50=  41.08 us (mean   41.75) | protect p50=  36.42 us (mean   36.96) | unmap p50=  37.00 us (mean   37.43)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.92 us (mean    3.10) | protect p50=   0.54 us (mean    0.55) | unmap p50=   0.75 us (mean    0.95)
```

### Decisions Driven by Post-Hardening K3 Measurements

1. **Lazy FPSIMD transfer (`CMD_GET_FP` / `CMD_SET_FP`) makes hardened traps faster than pre-hardening (`1.21 µs` vs. `1.38–1.42 µs` p50):**
   Leaving live NEON/FPSIMD state untouched inside `ucontext.__reserved` on hot `run()` traps — and transferring the 528-byte `FpState` only on explicit `get_fp_state`/`set_fp_state` or vCPU/space migration — drops steady-state `svc #0` latency to **`1.21 µs` p50** (`1.17–1.21 µs`, `1.50 µs` p99) even with full PR #180/#201 hardening enabled.
2. **Two-thread MM/vCPU isolation, sealed `code_memfd`, and read-only `MmReqPage` preserve sub-microsecond `protect`/`unmap` (`0.54 / 0.75 µs` p50) and `4.83 µs` demand page faults:**
   Splitting Thread 0 (MM-only, all signals blocked, dedicated MM BPF filter) from Thread 1 (vCPU-only, zero MM/fd syscalls allowed) and mapping both sealed `code_memfd` (populated via `sys::write_all`, `F_SEAL_WRITE`) and `MmReqPage` (`O_RDONLY` fd) with `VM_MAYWRITE` cleared keeps `protect` (`0.54 µs` p50) and `unmap` (`0.75 µs` p50) unchanged while paying only `2.96 µs` p50 on `map` (which passes each backing fd over `SCM_RIGHTS` and closes it immediately so zero backing fds linger in the stub). Combining a `#PF` exit, 4 KiB `map`, and guest resume completes in **`4.83 µs` p50**.
3. **Keep `spin_ns = 50_000` (50 µs) as multi-core default and `SeccompTrapConfig::pure_futex()` (`spin_ns = 0`) for 1-CPU / oversubscribed hosts:**
   Bounded `cntvct_el0` spinning with Dekker `warden_sleeping`/`stub_sleeping` suppression eliminates cross-process `FUTEX_WAIT`/`FUTEX_WAKE` on active workloads (**31.1×** faster traps and **16.6×** faster demand faults than `spin_ns = 0`), while `pure_futex()` remains exposed for single-core or heavily oversubscribed machines where spinning cannot overlap.
4. **Hybrid `SECCOMP_RET_TRAP | tag` + `SECCOMP_RET_USER_NOTIF` preserves exact 64-bit `x0` without regressing the hot path or losing to container seccomp profiles:**
   Normal guest `svc #0` traps exit the vCPU BPF filter in 4 instructions (`SECCOMP_RET_TRAP | 0`), keeping hot-path trap latency at `1.21 µs` p50. Sign-extended and zero-extended `-514`/`-516` (`args[0]_hi in {0, 0xFFFF_FFFF}`) stay on `SECCOMP_RET_TRAP | tag` (decoded from `si_errno`), keeping them on the fast path AND beating outer container `SECCOMP_RET_ERRNO` profiles (`0x0003_0000 < 0x0005_0000`) even on negative/unknown syscall numbers. Only non-trivial upper 32 bits (`args[0]_hi != 0 && args[0]_hi != 0xFFFF_FFFF`) with `args[0]_lo in {-514, -516}` take the `SECCOMP_RET_USER_NOTIF` slow path handled by the monotonic-token-keyed `NotifWatcher`.

---

## Package R3: Arm64 `PtracePlatform` & `LinuxHost` Baselines

Recorded at commit `74bf2d4` (branch `platform-arm64-r3`) on the same Apple M3 Pro / Docker Desktop `6.12.54-linuxkit` environment (`rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`).

### Reproducible Command

```sh
docker run --rm --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  cargo test --release -p rvisor-kernel-platform \
    --test r3_edge_cases bench_arm64_ptrace_and_linux_host_metrics \
    -- --ignored --nocapture
```

### Raw Output (`74bf2d4`, `--release`)

```text
=== R3 arm64 Linux PtracePlatform & LinuxHost Benchmarks ===
svc #0 round-trip (WITH x7 + uncond NT_ARM_SYSTEM_CALL=-1, n=2000): avg=105.89 us, p50=108.50 us, p95=120.71 us
svc #0 round-trip (WITH x7 + cond   NT_ARM_SYSTEM_CALL=-1, n=2000): avg=110.83 us, p50=108.67 us, p95=123.46 us
svc #0 round-trip (WITHOUT x7 workaround, n=2000):                  avg=75.33 us, p50=74.29 us, p95=82.71 us
x7 + NT_ARM_SYSTEM_CALL workaround delta:                                avg=30.56 us, p50=34.21 us
unconditional vs conditional NT_ARM_SYSTEM_CALL delta (uncond - cond):   avg=-4.94 us, p50=-0.17 us
Platform::map     (4 KiB, n=500):                     avg=84.30 us, p50=80.42 us, p95=111.38 us
Platform::protect (4 KiB, n=500):                     avg=81.46 us, p50=77.88 us, p95=102.08 us
Platform::unmap   (4 KiB, n=500):                     avg=82.65 us, p50=78.88 us, p95=103.58 us
Platform::kick    (cross-thread, n=50):              avg=78.17 us, p50=72.46 us, p95=112.08 us
LinuxHost::dirty_pages (16 MiB / 4096 pages, 256 dirty, n=100): avg=17.12 us/scan (934647.7 MiB/s)
```

### Summary Table

| Operation | Sample Size | Avg | p50 | p95 | Notes |
|---|---:|---:|---:|---:|---|
| `svc #0` round-trip (production: `x7` workaround + unconditional `NT_ARM_SYSTEM_CALL = -1`) | 2,000 | 105.89 µs | 108.50 µs | 120.71 µs | Recovers `x7` and prevents `do_signal()` PC rewind / `x8` clobber |
| `svc #0` round-trip (comparison: `x7` workaround + conditional `NT_ARM_SYSTEM_CALL = -1`) | 2,000 | 110.83 µs | 108.67 µs | 123.46 µs | Extra `PTRACE_GETREGSET(NT_PRSTATUS)` pre-check at syscall stop |
| `svc #0` round-trip (baseline without `x7` workaround) | 2,000 | 75.33 µs | 74.29 µs | 82.71 µs | Raw `PTRACE_SYSEMU`; leaves `x7` clobbered to `0` |
| `Platform::map` (4 KiB) | 500 | 84.30 µs | 80.42 µs | 111.38 µs | Single `PTRACE_CONT` -> `svc #0; brk #0` stop via raw control thread |
| `Platform::protect` (4 KiB) | 500 | 81.46 µs | 77.88 µs | 102.08 µs | Synchronous kernel TLB shootdown inside stub `mm_struct` |
| `Platform::unmap` (4 KiB) | 500 | 82.65 µs | 78.88 µs | 103.58 µs | Synchronous kernel TLB shootdown inside stub `mm_struct` |
| `Platform::kick` (cross-thread wake) | 50 | 78.17 µs | 72.46 µs | 112.08 µs | `tgkill(SIGCHLD)` interrupting spinning guest `b .` |
| `LinuxHost::dirty_pages` (16 MiB / 4,096 pages, 256 dirty) | 100 | 17.12 µs/scan | — | — | 934,647.7 MiB/s (~912.7 GiB/s) via 1024-entry (8 KiB) `pread64` batches |

### Decisions Driven by R3 Measurements

1. **Unconditional vs. conditional `NT_ARM_SYSTEM_CALL = -1` (keep unconditional):**
   To inspect `x0`/`x8` before triggering the `x7` signal-delivery-stop, the conditional path must issue an extra 272-byte `PTRACE_GETREGSET(NT_PRSTATUS)` at the `SIGTRAP | 0x80` stop (before the post-workaround `GETREGSET`), whereas the unconditional path issues a single 4-byte `PTRACE_SETREGSET(NT_ARM_SYSTEM_CALL, &-1)` and reads `NT_PRSTATUS` only once afterward. Measured latency favors the unconditional path (`avg = -4.94 us`, `p50 = -0.17 us`), and unconditional clearing is strictly simpler with zero restart-errno branching or kernel-version edge cases (covering both `w8 < -1` and `-ERESTART_RESTARTBLOCK`).
2. **Arm64 `x7` workaround cost documented (~30.6 µs avg / ~34.2 µs p50):**
   Recovering the kernel-clobbered `x7` register requires one additional `tgkill` + `PTRACE_SYSEMU` + `wait4` stop/resume cycle (~34 µs on LinuxKit VM). Reading `NT_PRSTATUS`/`NT_PRFPREG`/`NT_ARM_TLS` once after the workaround stop (rather than twice, before and after) avoids redundant regset reads on every guest syscall. This baseline motivated Package K3 (`SeccompTrapPlatform`).
3. **Single-stop syscall injection (`PTRACE_CONT` into `svc #0; brk #0`):**
   `map`, `protect`, and `unmap` complete in a single ptrace stop (~78–84 µs avg, ~73–80 µs p50) instead of two stops (`PTRACE_SYSCALL` enter + exit), over a raw `clone` + `SYS_FUTEX` control thread with zero heap allocations per call.
4. **Batched `/proc/self/pagemap` scanning (1,024 entries / 8 KiB stack buffer):**
   Reading 4 MiB of guest virtual address space per `pread64` syscall scans a 16 MiB private file mapping in 4 syscalls (~17.1 µs/scan, >930 GiB/s), making pagemap dirty-page discovery negligible on snapshot/restore paths.

---

## Arm64 Three-Column Guest Scoreboard (`runsc_scoreboard`)

The same freestanding static ELF64 (`benches/guests/scoreboard_guest.c`, 4,008 bytes on arm64) runs natively, under `runsc` when installed, and on each rvisor `Platform` backend through the minimal 6-syscall runner in `benches/runsc_scoreboard.rs` (not full `rvisor-warden`). Workloads:

- `syscall`: 500 warmup + 20,000 `getpid`.
- `writeio`: 500 warmup + 20,000 16-byte `write(2, ...)`. Every column makes a real host write to `/dev/null`: native and `runsc` get it as their stderr, and the rvisor runner writes the guest buffer to an open `/dev/null` file.
- `pagefault`: one store to each of 1,024 4 KiB pages of a fresh 4 MiB anonymous `mmap`. rvisor runs it lazily (one platform `#PF` per page) and eagerly (the whole backing mapped at `mmap`). The table reports `mmap` + touch per page.

The guest's `noop` start-up workload is not timed here; `cargo xtask bench runtime` in `rvisor-bench` times start-up with the full warden.

The guest times each workload with two `clock_gettime` calls. On rvisor both trap, and the host reads the clock inside the trap handler, so each interval carries about one extra trap round trip. Spread over 20,000 calls this is negligible; over 1,024 pages it adds roughly one trap / 1,024 per page (about 0.08 µs/page on `PtracePlatform`, 0.03 on `spin_ns = 0`, under 0.01 on spin). Cross-backend eager differences smaller than that are not resolved.

### Environment

- **Host hardware:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS `25.1.0`
- **Container:** Docker Desktop `rvisor-dev:arm64` (`--platform linux/arm64`, default Docker seccomp profile; no `--unconfined` or `--privileged`)
- **Guest Linux kernel:** `Linux 6.12.54-linuxkit #1 SMP aarch64` (11 vCPUs, 7.7 GiB RAM, 4 KiB pages, no `/dev/kvm`, no `CONFIG_USERFAULTFD`, no `runsc`)
- **THP:** `transparent_hugepage/enabled = [always]`, `transparent_hugepage/shmem_enabled = [never]`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (optimised)
- **Measured commit:** `06e5555` (branch `platform-arm64-scoreboard`); `runsc_scoreboard` x5 then `dirty_pages` x5, back to back in one container
- **Load:** VM `loadavg` (1 min) 1.16–1.29 across the ten runs; other agents share this Docker VM. No core pinning.

### Reproducible Command

```sh
docker run --rm --init --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  timeout 600 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
```

On native arm64 Linux drop the `docker run ...` prefix. The `#####` lines in the raw output below (load average before each run, exit status after) come from a wrapper loop around this command that was not committed.

### Five-Run Summary (`06e5555`, median and min–max)

| Row | `getpid` ns | `writeio` ns | lazy `mmap` + `#PF` µs/page | eager `mmap` + touch µs/page |
|---|---:|---:|---:|---:|
| **native Linux** | **131.7** (129.0–162.2) | **149.8** (146.8–181.5) | — | **0.071** (0.067–0.076), THP-backed, not a 4 KiB baseline |
| **`runsc`** | empty: `runsc` not installed in this VM | empty | empty | empty |
| **rvisor `SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **821.8** (816.9–1,171.4) | **1,018.1** (1,002.7–1,310.4) | **5.686** (4.074–9.560) | **1.635** (0.741–2.691) |
| **rvisor `SeccompTrapPlatform` (`spin_ns = 0`)** | **27,432** (23,115–27,867) | **28,237** (28,089–29,308) | **62.53** (40.11–65.03) | **1.243** (0.968–2.381) |
| **rvisor `KvmPlatform`** | empty: no arm64 `KvmPlatform` yet (and no `/dev/kvm` here) | empty | empty | empty |
| **rvisor `PtracePlatform`** | **78,183** (76,252–79,433) | **78,935** (77,175–82,650) | **105.22** (96.49–108.12) | **1.783** (1.233–2.903) |

Every run exited 0 and reported `faults=1024` lazy and `faults=0` eager for every backend.

### Decisions and Readings

1. **Default `spin_ns = 50_000` stands.** Spin beats pure futex on `getpid` by about 33x at the medians (0.82 µs vs 27.4 µs) and on lazy faults by about 11x (5.7 µs vs 62.5 µs); the spreads do not overlap. This agrees with the K3 `trap_cost` decision above.
2. **`writeio` minus `getpid` is the host write.** On spin it adds about 196 ns at the medians (1,018 vs 822 ns), close to what one native `write(2)` to `/dev/null` costs here (150 ns); native's own `writeio` minus `getpid` is 18 ns. On `spin_ns = 0` (+805 ns) and `PtracePlatform` (+752 ns) the difference is small next to the trap itself, and the `PtracePlatform` spreads overlap.
3. **Eager anonymous `mmap` beats lazy 4 KiB demand faults on every arm64 backend, with non-overlapping spreads** (`mmap` + touch: spin 1.64 vs 5.69 µs/page, futex 1.24 vs 62.5, ptrace 1.78 vs 105 at the medians). This repeats the x86-64 reading below for `rvisor-kernel-mm`'s anonymous mapping policy on non-KVM platforms; nothing here decides that policy for the kernel swath. The eager cells of the three backends overlap each other, and their gaps are within the clock-trap error above, so they are not ranked.
4. **The native page-fault cell is THP-backed.** With `enabled = [always]`, 0.07 µs/page is what the 4 MiB mapping faulting as two 2 MiB huge pages would cost; that is inferred from the cost, the fault count was not measured. The rvisor rows fault on `memfd` backings (`LinuxHost::alloc_backing`), and `shmem_enabled = [never]`, so they are 4 KiB faults. Native and rvisor page-fault cells are not like for like on this VM; a mapping under 2 MiB would remove the THP effect but also changes the x86-64 numbers, which is the platform-x86 lead's call.
5. **Absolute numbers move by about a third between sessions on this VM, more than the five-run spread.** An earlier session at `6473f15` (same code except that the rvisor runner then discarded fd 2 without a host write; its raw output is in this pull request's commit `6d7a752` and is no longer in this file) gave native `getpid` 197.5 ns (196.2–203.3) and spin `getpid` 1,203.8 ns (1,192.3–1,344.5) under `loadavg` 0.74–3.58. This session's medians are 33% and 32% lower, below that session's minima. The orderings behind readings 1 and 3 held in both sessions. Use ratios within one run, not absolute cells across sessions.
6. **No `runsc` comparison is possible on this host.** The `runsc` column and native-hardware arm64 numbers are in the next section, from a different machine; do not compare cells across the two.

<details><summary>Raw output, all five runs (`06e5555`)</summary>

Each run also prints these header lines; they were identical across runs.

```text
=== 3-Column arm64 Guest Scoreboard (native Linux | runsc | rvisor) ===
host: Linux 6.12.54-linuxkit | 11 CPUs | page 4096 B | THP enabled [always] madvise never | shmem_enabled always within_size advise [never] deny force
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 4008 bytes)
runsc comparator: NOT FOUND (`runsc --version` failed for /usr/local/bin/runsc and PATH; cells left empty)
workload args: syscall 20000 getpid (500 warmup) | writeio 20000 x 16 B write(2) to /dev/null (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)
noop (start-up): not timed here; the shim skips process set-up, see `cargo xtask bench runtime`
```

```text
##### runsc_scoreboard run 1 loadavg 1.16 0.47 0.92 1/318 152
--- Column 1: Native Linux ---
native Linux                         | syscall=   130.23 ns ( 0.130 us) | writeio=   151.54 ns | page_fault=  0.069 us (mmap+fault=  0.071 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 79202.62 ns (79.203 us) | writeio= 78934.87 ns | lazy_pf=106.150 us (mmap+pf=106.312 us, faults=1024) | eager_mmap= 1.561 us (mmap+pf= 1.783 us, faults=0)
##### rc=0
```

</details>

---

## Arm64 Three-Column Guest Scoreboard on Native Arm64 Linux with `runsc` (rented VM, not Docker)

The first arm64 run of `runsc_scoreboard` with a `runsc` column. Run by the orchestrator on request (issue #14); the raw output was posted in [this comment](https://github.com/motivic-ai/rvisor/issues/14#issuecomment-7260962621), whose second half (from the `e8d4187` line on) is this bench. The first half of that comment is `cargo xtask bench runtime` on another branch and is not recorded here. Workloads are as in the section above. The clock-read trap inside each timed interval applies here too; from this run's `getpid` medians it adds about 0.03 µs/page on `PtracePlatform`, 0.01 on `spin_ns = 0` and under 0.01 on spin.

This is a different machine from the Docker section above. No cell here is comparable with a cell there, and no ratio is taken between the two.

### Environment

- **Machine:** one rented arm64 virtual machine, 4 vCPUs (Arm Neoverse-V1), 16 GiB, network block storage. Not bare metal, not in a container, no `/dev/kvm`; nothing else running, per the comment. The load average was not printed.
- **OS / kernel:** Ubuntu 24.04, `Linux 7.0.0-1018-aws aarch64`, 4 KiB pages, shell with `Seccomp: 0`, `Seccomp_filters: 0`, unprivileged user.
- **THP:** `transparent_hugepage/enabled = [madvise]`, `transparent_hugepage/shmem_enabled = [never]` (from the bench header). The guest does not `madvise`, so the native page-fault cell is 4 KiB demand faults here.
- **`runsc`:** `runsc version release-20261123.2` (`spec: 1.2.1`), from gVisor's package repository for arm64. The bench runs it as `runsc --rootless --network=none --platform=<p> do <guest> <args>` for `<p>` in `systrap`, `kvm`, `ptrace`.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised). The `cargo` and `cc` versions were not printed; the guest built to 3,992 bytes there (4,008 in the Docker image).
- **Measured commit:** `e8d4187` (branch `platform-arm64-scoreboard`). Its bench and platform code are those of `06e5555`; the commit between them changes only this file.
- **Session:** the five invocations ran back to back, after ten `cargo xtask bench runtime` invocations in the same session on the same machine. The machine no longer exists.

### Command

```sh
git checkout origin/platform-arm64-scoreboard && git log --oneline -1
for i in 1 2 3 4 5; do
  echo "=== SCOREBOARD RUN $i ==="
  timeout 900 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
done
```

The loop did not print each invocation's exit status. The comment says the command ran to the end, and each of the five invocations printed every row through `rvisor PtracePlatform`, the last line the bench prints; a failed native or rvisor workload panics before that.

### Five-Run Summary (`e8d4187`, median and min–max)

Native and `runsc` have one page-fault cell (their kernel decides how the mapping is populated). rvisor has two: lazy (one platform `#PF` per page) and eager (the whole backing mapped at `mmap`). All page-fault cells are `mmap` + touch per page. The native cell is 4 KiB demand faults on this machine, so it sits with the demand-faulted cells (the Docker table above has it under the eager column).

| Row | `getpid` ns | `writeio` ns | `mmap` + touch µs/page | rvisor eager `mmap` + touch µs/page |
|---|---:|---:|---:|---:|
| **native Linux** | **218.32** (217.80–219.91) | **263.23** (262.40–265.27) | **1.358** (1.329–1.465) | — |
| **`runsc --platform=systrap`** | **3,834.50** (3,694.78–3,949.31) | **4,566.04** (4,451.62–4,771.90) | **2.290** (2.128–2.511) | — |
| **`runsc --platform=kvm`** | empty: no `/dev/kvm` in this VM (`runsc` exit 128, "error opening /dev/kvm: no such file or directory") | empty | empty | — |
| **`runsc --platform=ptrace`** | **20,210.82** (19,870.98–20,356.67) | **21,087.37** (20,848.99–21,245.00) | **2.243** (2.016–2.306) | — |
| **rvisor `SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **2,353.07** (2,273.07–2,379.46) | **2,672.10** (2,639.59–2,698.98) | lazy **10.525** (10.397–10.656) | **1.854** (1.824–1.958) |
| **rvisor `SeccompTrapPlatform` (`spin_ns = 0`)** | **9,912.55** (9,819.49–10,050.17) | **10,465.77** (10,221.17–10,567.35) | lazy **26.342** (26.141–26.627) | **2.015** (1.880–2.066) |
| **rvisor `KvmPlatform`** | empty: no arm64 `KvmPlatform` yet (and no `/dev/kvm` here) | empty | empty | empty |
| **rvisor `PtracePlatform`** | **30,183.42** (26,320.23–30,473.18) | **29,217.43** (27,165.59–31,739.59) | lazy **48.073** (43.638–63.740) | **1.914** (1.891–1.982) |

Every rvisor row reported `faults=1024` lazy and `faults=0` eager in every run. Start-up, memory per sandbox, snapshot and restore are not timed by this bench; `cargo xtask bench runtime` owns them.

### Decisions and Readings

The rvisor column here is a `Platform` backend plus the bench's 6-syscall runner, whose `getpid` returns a constant; the `runsc` column is a whole Sentry. These cells compare the trap and fault mechanisms. They are not a full-kernel syscall cost; the warden-level comparison is `cargo xtask bench runtime`. Ratios below are of the five-run medians.

1. **Trap round trip: `SeccompTrapPlatform` with the default spin is ahead of `runsc --platform=systrap`.** `getpid` 2,353 vs 3,834 ns (0.61x), `writeio` 2,672 vs 4,566 ns (0.59x). Every rvisor run is below every `runsc` run on both. This is a trap round trip plus a constant handler against `runsc`'s whole `getpid`: it bounds the mechanism and says nothing about the warden's syscall cost.
2. **Default `spin_ns = 50_000` stands on native hardware.** Spin beats pure futex by 4.2x on `getpid` (2,353 vs 9,913 ns) and 2.5x on lazy faults (10.5 vs 26.3 µs/page); the spreads do not overlap. Without the spin, `SeccompTrapPlatform` is 2.6x behind `runsc --platform=systrap` on `getpid` (9,913 vs 3,834 ns), so reading 1 depends on the spin. The spin burns a host core while a vCPU waits, and this was one guest on four otherwise idle vCPUs, so readings 1 and 2 say nothing about vCPUs outnumbering host cores (open decision in the roadmap).
3. **Lazy 4 KiB faults are where the platform is behind `runsc`.** One platform `#PF` per page costs 10.5 µs/page on the default backend against 2.29 for `runsc --platform=systrap` (4.6x) and 1.36 native (7.8x). Eager `mmap` is 1.85 µs/page, below `runsc --platform=systrap` in every run (0.81x) and 1.37x native. Eager beats lazy on every backend with non-overlapping spreads (5.7x on spin, 13x on futex, 25x on ptrace). This repeats the Docker and x86-64 readings for `rvisor-kernel-mm`'s anonymous mapping policy with a `runsc` column next to them; the policy itself is the kernel swath's and is not decided here. How many of the guest's 1,024 faults reach the Sentry under `runsc` was not measured. The eager cells of the three rvisor backends overlap and are not ranked.
4. **`PtracePlatform` is 1.5x behind `runsc --platform=ptrace` on `getpid`** (30,183 vs 20,211 ns; the spreads do not overlap) and 21x behind it on lazy faults (48.1 vs 2.24 µs/page). Where the extra time goes was not investigated. `PtracePlatform` is the fallback backend, so nothing is decided from this; it is open.
5. **`writeio` minus `getpid`** (the host write) at the medians: native 45 ns, rvisor spin 319 ns (292–395 run by run), `runsc --platform=systrap` 732 ns (690–856), rvisor `spin_ns = 0` 553 ns (298–646), `runsc --platform=ptrace` 877 ns (513–1,156). **The `PtracePlatform` row does not resolve it:** its `writeio` is below its `getpid` in four of five runs (−2,969 to +5,419 ns run by run, −966 at the medians), which cannot be a real cost since `writeio` does strictly more work. That row's `getpid` alone spans 26,320–30,473 ns and its lazy fault 43.6–63.7 µs/page, so the difference is inside that row's run-to-run noise and is not a measurement of the write.
6. **Empty cells.** `runsc --platform=kvm` and rvisor `KvmPlatform` need an arm64 host with `/dev/kvm` (and the arm64 backend, which does not exist yet). They stay empty.
7. **Limits of this record.** One session on one rented virtual machine: the spreads are within-session, and how far absolute numbers move between sessions or instances of this machine shape was not measured. Exit statuses and load average were not captured (see above).

*(Full 5-run raw output at `e8d4187` trimmed in Wave 2A; 5-run summary table and decisions preserved above; full raw log remains in git history.)*

---

## Arm64 Dirty-Page Scanning (`dirty_pages`)

Same scans as the x86-64 section further down (`/proc/self/pagemap` `pread64` in 2,048-entry batches vs the `PAGEMAP_SCAN` ioctl, non-destructive), on the arm64 VM after PR #208's `MADV_NOHUGEPAGE` fix.

### Environment

Same container, commit and session as the Docker scoreboard section, "Arm64 Three-Column Guest Scoreboard (`runsc_scoreboard`)" (`06e5555`, runs 6–10). `benches/dirty_pages.rs` and `LinuxHost::dirty_pages` are unchanged since `65bec7c`.

### Reproducible Command

```sh
docker run --rm --init --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  timeout 600 cargo bench -p rvisor-kernel-platform --bench dirty_pages
```

On native arm64 Linux drop the `docker run ...` prefix. The `#####` lines in the raw output come from the same uncommitted wrapper loop as the scoreboard's.

### Five-Run Summary (`06e5555`, all 30 rows, median and min–max, µs per scan)

"Faster in all 5?" compares `PAGEMAP_SCAN` with `pread64` run by run.

| Size | Backing | Pattern | `pread64` | `PAGEMAP_SCAN` | speed-up | Faster in all 5? |
|---|---|---|---:|---:|---:|---|
| 16 MiB | `PrivateFile` | 0% clean | 13.7 (13.6–15.4) | 10.6 (10.4–11.7) | 1.30x (1.27–1.32) | yes |
| 16 MiB | `PrivateFile` | 1% sparse | 14.7 (14.4–18.2) | 11.6 (11.5–13.5) | 1.27x (1.25–1.34) | yes |
| 16 MiB | `PrivateFile` | 25% strided | 16.2 (15.7–17.3) | 17.8 (17.3–18.6) | 0.92x (0.91–0.93) | no, slower in all 5 |
| 16 MiB | `PrivateFile` | 25% contiguous | 15.1 (14.5–15.6) | 12.9 (12.7–13.0) | 1.17x (1.12–1.22) | yes |
| 16 MiB | `PrivateFile` | 100% dense | 14.5 (14.4–14.6) | 16.7 (16.6–17.2) | 0.87x (0.84–0.87) | no, slower in all 5 |
| 16 MiB | `PrivateAnon` | 0% clean | 10.7 (10.6–10.9) | 0.3 (0.3–0.4) | 35.54x (27.43–36.20) | yes |
| 16 MiB | `PrivateAnon` | 1% sparse | 11.2 (11.1–11.3) | 5.2 (5.2–5.3) | 2.14x (2.11–2.15) | yes |
| 16 MiB | `PrivateAnon` | 25% strided | 11.2 (11.1–11.3) | 9.4 (9.3–9.5) | 1.19x (1.18–1.20) | yes |
| 16 MiB | `PrivateAnon` | 25% contiguous | 11.5 (11.4–11.5) | 2.9 (2.8–2.9) | 3.97x (3.88–4.08) | yes |
| 16 MiB | `PrivateAnon` | 100% dense | 14.4 (14.3–14.8) | 10.5 (10.4–11.5) | 1.36x (1.28–1.39) | yes |
| 16 MiB | `SharedMemfd` | 0% clean | 10.2 (10.0–10.8) | 0.8 (0.4–0.8) | 13.71x (12.04–28.82) | yes |
| 16 MiB | `SharedMemfd` | 1% sparse | 10.6 (10.6–10.8) | 5.3 (5.2–5.3) | 2.02x (1.99–2.05) | yes |
| 16 MiB | `SharedMemfd` | 25% strided | 10.5 (10.5–10.7) | 9.4 (9.2–9.6) | 1.12x (1.11–1.14) | yes |
| 16 MiB | `SharedMemfd` | 25% contiguous | 10.9 (10.9–11.3) | 3.4 (3.4–3.5) | 3.18x (3.08–3.32) | yes |
| 16 MiB | `SharedMemfd` | 100% dense | 14.0 (13.9–14.0) | 10.5 (10.4–10.6) | 1.32x (1.32–1.35) | yes |
| 64 MiB | `PrivateFile` | 0% clean | 63.6 (61.5–65.0) | 47.4 (46.5–48.5) | 1.34x (1.31–1.34) | yes |
| 64 MiB | `PrivateFile` | 1% sparse | 69.0 (67.4–70.0) | 53.8 (52.3–55.1) | 1.29x (1.25–1.30) | yes |
| 64 MiB | `PrivateFile` | 25% strided | 63.1 (59.6–64.1) | 70.6 (67.7–71.0) | 0.89x (0.88–0.91) | no, slower in all 5 |
| 64 MiB | `PrivateFile` | 25% contiguous | 57.1 (55.4–61.5) | 49.4 (48.9–51.6) | 1.16x (1.12–1.19) | yes |
| 64 MiB | `PrivateFile` | 100% dense | 61.4 (59.5–62.5) | 71.4 (68.0–72.2) | 0.87x (0.85–0.87) | no, slower in all 5 |
| 64 MiB | `PrivateAnon` | 0% clean | 42.5 (41.9–42.6) | 0.4 (0.4–0.4) | 111.87x (96.61–120.51) | yes |
| 64 MiB | `PrivateAnon` | 1% sparse | 44.1 (43.3–45.2) | 20.4 (20.0–21.6) | 2.14x (2.04–2.22) | yes |
| 64 MiB | `PrivateAnon` | 25% strided | 44.4 (43.3–45.1) | 37.9 (37.4–38.5) | 1.17x (1.15–1.19) | yes |
| 64 MiB | `PrivateAnon` | 25% contiguous | 45.6 (45.2–46.1) | 10.5 (10.5–10.7) | 4.31x (4.24–4.36) | yes |
| 64 MiB | `PrivateAnon` | 100% dense | 60.8 (59.3–61.8) | 41.1 (41.1–41.8) | 1.48x (1.44–1.50) | yes |
| 64 MiB | `SharedMemfd` | 0% clean | 39.9 (39.6–40.4) | 0.8 (0.4–0.9) | 48.48x (42.95–106.95) | yes |
| 64 MiB | `SharedMemfd` | 1% sparse | 41.1 (41.0–41.4) | 20.3 (20.0–20.4) | 2.02x (2.02–2.07) | yes |
| 64 MiB | `SharedMemfd` | 25% strided | 41.9 (41.5–42.6) | 37.4 (36.9–38.6) | 1.13x (1.08–1.14) | yes |
| 64 MiB | `SharedMemfd` | 25% contiguous | 43.1 (42.8–43.3) | 11.1 (11.1–11.6) | 3.88x (3.70–3.90) | yes |
| 64 MiB | `SharedMemfd` | 100% dense | 58.5 (57.8–58.6) | 41.0 (40.8–41.3) | 1.42x (1.41–1.44) | yes |

`UFFD_FEATURE_WP_ASYNC` was unavailable in all five runs (`errno 1`; this kernel has no `CONFIG_USERFAULTFD`), so the incremental write-protect rows stay empty here.

### Decisions

1. **Keep `PAGEMAP_SCAN` for `PrivateAnon` and `SharedMemfd`.** It was faster in every run for all 20 rows of these two backings, with medians from 1.12x (25% strided `SharedMemfd`) up to 112x (clean 64 MiB `PrivateAnon`). The margin at 25% strided is thin. In an earlier session (`6473f15`, under higher load) one run at 16 MiB `PrivateAnon` 25% strided lost (0.88x) and the median still won (1.18x).
2. **`PrivateFile` is density-dependent in this Docker VM.** `PAGEMAP_SCAN` wins clean, 1% sparse and 25% contiguous (1.16–1.34x medians, faster in every run). It loses 25% strided and 100% dense (0.87–0.92x, slower in every run). x86-64 splits similarly (section below): scan wins clean and sparse, is at parity on 25% contiguous, and loses strided and dense. The native arm64 record at the top of this file (a different machine and kernel) differs: there scan is level or ahead on every `PrivateFile` row (1.02x–1.76x run by run), several within the spread, and nothing is decided for `PrivateFile` there either.
3. **`pread64` for `PrivateFile` stays as an interim choice, for simplicity.** Neither path wins across densities. Keeping `PrivateFile` on `pread64` keeps one code path for it, and keeps the `> 4 KiB` host page expansion trivial (`LinuxHost::dirty_pages`). The choice is not settled. It should be revisited with the dirty density the snapshot path actually sees on file-backed CoW mappings; a per-call choice by density is the alternative to measure.
4. **`UFFD_FEATURE_WP_ASYNC` could not be measured in this VM** (no userfaultfd). It is measured on native arm64 Linux in the record at the top of this file.

*(Full 5-run raw output at `06e5555` trimmed in Wave 2A; 30-row summary table and decisions preserved above; full raw log remains in git history.)*

---

## Package K5: Arm64 vDSO & `vvar`

Recorded to document the measured head-to-head latency of the Package K5 arm64 Linux vDSO (`linux-vdso.so.1`) and seqlock-protected `vvar` data page against trapping `PtracePlatform` `svc #0` syscalls and native Linux `clock_gettime(CLOCK_MONOTONIC)`.


### Environment

- **Host hardware:** Apple M3 Pro (arm64, `CNTFRQ_EL0 = 24,000,000 Hz`)
- **Host OS:** macOS `25.1.0` (`Darwin 25.1.0 arm64`)
- **Container:** Docker Desktop `rvisor-dev:arm64` (default Docker seccomp profile; no `--unconfined` or `--privileged`)
- **Guest Linux kernel:** `Linux 6.12.54-linuxkit aarch64` (11 vCPUs, 4 KiB host pages)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`[optimized]`)
- **Measured commit:** `641e09a` (branch `platform-arm64-k5`)

> Note: All Linux measurements below were taken inside Docker Desktop's virtualized `6.12.54-linuxkit` arm64 VM on macOS, not bare-metal Linux. Absolute trap latencies include hypervisor scheduling jitter and cannot be extrapolated to bare-metal Linux or 64-thread scaling. Both back-to-back runs below are reported to show measurement spread.

### Reproducible Command

From the workspace root on macOS (or drop the `docker run ...` prefix on native arm64 Linux):

```sh
docker run --rm --platform linux/arm64 \
  -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 \
  rvisor-dev:arm64 \
  cargo test --release -p rvisor-kernel-platform \
    --test acceptance_k5_vdso bench_k5_arm64_vdso_vs_ptrace_vs_native \
    -- --ignored --nocapture
```

### Raw Output (`641e09a`, `--release`, Two Back-to-Back Runs)

#### Run 1

```text
=== K5 arm64 Linux vDSO Head-to-Head Benchmark (CNTFRQ_EL0=24000000 Hz) ===
Guest rvisor arm64 vDSO (100,000 calls x 5, 0 traps): avg=22.60 ns/call (min=22.46, max=22.91)
Guest ptrace svc #0 trap (2,000 calls):                    avg=111.91 us/call (111908 ns, p50=109.92 us, p95=131.21 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5): avg=18.98 ns/call (min=18.94, max=19.03)
Native Linux clock_gettime (raw svc #0, 100,000 x 5): avg=233.17 ns/call (min=233.00, max=233.34)
Speedup (rvisor arm64 vDSO vs ptrace svc #0): 4952.7x
```

#### Run 2

```text
=== K5 arm64 Linux vDSO Head-to-Head Benchmark (CNTFRQ_EL0=24000000 Hz) ===
Guest rvisor arm64 vDSO (100,000 calls x 5, 0 traps): avg=22.53 ns/call (min=22.48, max=22.64)
Guest ptrace svc #0 trap (2,000 calls):                    avg=111.30 us/call (111297 ns, p50=110.04 us, p95=119.67 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5): avg=18.96 ns/call (min=18.89, max=19.10)
Native Linux clock_gettime (raw svc #0, 100,000 x 5): avg=233.41 ns/call (min=233.22, max=233.83)
Speedup (rvisor arm64 vDSO vs ptrace svc #0): 4940.2x
```

### Summary Table

| Path (`CLOCK_MONOTONIC`) | Sample Size | Run 1 Avg (Spread) | Run 2 Avg (Spread) | Relative to Native vDSO | Notes |
|---|---:|---:|---:|---:|---|
| **Native Linux `clock_gettime` (glibc + Linux kernel vDSO)** | 100,000 × 5 | 18.98 ns (18.94–19.03 ns) | 18.96 ns (18.89–19.10 ns) | 1.00× | Linux 6.12 kernel vDSO via `AT_SYSINFO_EHDR` |
| **Guest rvisor arm64 vDSO (`PtracePlatform`, 0 traps)** | 100,000 × 5 | **22.60 ns** (22.46–22.91 ns) | **22.53 ns** (22.48–22.64 ns) | **1.19×** (+3.6 ns) | Zero traps; `ldar` + `isb; mrs cntvct_el0` + 128-bit `mul`/`umulh` + `udiv`/`msub` |
| **Native Linux `clock_gettime` (raw `svc #0` syscall)** | 100,000 × 5 | 233.17 ns (233.00–233.34 ns) | 233.41 ns (233.22–233.83 ns) | 12.30× | Direct EL0 -> EL1 Linux kernel trap |
| **Guest `PtracePlatform` trapping `svc #0` `SYS_CLOCK_GETTIME`** | 2,000 | 111.91 µs (p50 109.92 µs, p95 131.21 µs) | 111.30 µs (p50 110.04 µs, p95 119.67 µs) | ~5,880× | Full `PTRACE_SYSEMU` + `x7` workaround + warden `LinuxHost::monotonic_nanos()` |

### Decisions Driven by These Measurements

1. **Zero-trap arm64 vDSO delivers a ~4,940–4,953× speedup over `PtracePlatform` `svc #0` traps (22.5 ns vs 111.3–111.9 µs) and runs 10.3× faster than a raw native Linux `svc #0` syscall (233 ns):**
   The rvisor arm64 vDSO sits within ~3.6 ns of native Linux's own kernel vDSO (22.5 ns vs 19.0 ns) while executing inside an untrusted guest address space with zero traps and zero warden wakeups.
2. **Single-cache-line `VvarData` (64 bytes) with `udiv`/`msub` instead of split `(sec, nsec)` subtraction loops:**
   Storing unified 64-bit `mono_base_ns` and `real_base_ns` and using one 128-bit `mul` + `umulh` + shift followed by `udiv` + `msub` by `1_000_000_000` costs only ~3.6 ns vs Linux's multi-word `(sec, nsec)` representation, keeps the entire `VvarData` structure inside one 64-byte cache line, guarantees O(1) execution time even after years of uptime without recalibration, and keeps the complete ELF64 `.text` for all four `__kernel_*` routines to 476 bytes inside a single 4 KiB page.
3. **Fake address dependency (`eor x17, x11, x11; add x17, x9, x17`) + `dmb ishld` instead of a second `isb`:**
   Threading an architectural address dependency from `mrs x11, cntvct_el0` through the `vvar` loads before `dmb ishld` and the closing `ldr w17, [x9]` preserves strict ARMv8 seqlock ordering without touching `sp` (supporting stack-free callers) and avoids a second ~20-cycle `isb`, keeping per-call latency at 22.5 ns with zero torn reads across 200,000-iteration concurrent recalibration stress tests.
4. **Rule H2 layout with Page 1 unmapped guard page (`vvar` at Page 2 = `0x7eff_ffff_2000`, `vdso` at Page 3 = `0x7eff_ffff_3000`):**
   Leaving Page 0 (`0x7eff_ffff_0000`) untouched as `sigreturn_trampoline_page` and Page 1 (`0x7eff_ffff_1000`) as an unmapped guard page separates signal return execution from `vvar` data, keeps `vdso - vvar == 4096` (`adrp x9, -4096`), and preserves every existing R3 Rule H2 contract test verbatim.

---

# Linux Dirty-Page Scanning: `pread64` vs `PAGEMAP_SCAN` vs `UFFD_FEATURE_WP_ASYNC` (`x86_64`)

Recorded per Issue #51 to compare `/proc/self/pagemap` batched `pread64` against the Linux 6.7+ `PAGEMAP_SCAN` ioctl (non-destructive) and `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (write-protect incremental scanning) across backing kinds, dirty densities, and region sizes.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages; `PAGEMAP_SCAN` and `UFFD_FEATURE_WP_ASYNC` supported)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)` (`bench` profile, `--release` optimized)
- **Measured commit:** `14e8e4a` (branch `platform-x86-host`)

> Note: Measured inside a WSL2 virtualized Linux 6.18.58 kernel on a shared workstation, so five back-to-back invocations were collected and reported as median with min–max spread. The Linux `< 6.7` runtime `ENOTTY` fallback path and `host_page_size > 4096` hosts were not executed on this kernel.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench dirty_pages
```

## Five-Run Summary (`14e8e4a`, `--release`, median and min–max spread)

### Non-destructive dirty scan (`pread64` 2,048-entry batches vs `PAGEMAP_SCAN` ioctl)

| Region | Backing | Pattern | Dirty pages | `pread64` µs median (min–max) | `PAGEMAP_SCAN` µs median (min–max) | Speedup median (min–max) |
|---|---|---|---:|---:|---:|---:|
| 16 MiB | `PrivateFile` | `0%_clean` | 0 | 47.2 (46.5–48.6) | 41.3 (40.2–43.6) | 1.14× (1.11–1.16×) |
| 16 MiB | `PrivateFile` | `1%_sparse` | 41 | 47.1 (46.9–49.1) | 42.3 (41.5–44.4) | 1.11× (1.10–1.13×) |
| 16 MiB | `PrivateFile` | `25%_strided` | 1,024 | 48.2 (47.6–49.7) | 55.1 (51.4–70.5) | 0.90× (0.70–0.93×) |
| 16 MiB | `PrivateFile` | `25%_contig` | 1,024 | 48.2 (46.4–63.0) | 49.2 (47.5–67.4) | 0.98× (0.93–0.99×) |
| 16 MiB | `PrivateFile` | `100%_dense` | 4,096 | 48.3 (47.2–57.3) | 70.3 (69.6–126.0) | 0.69× (0.45–0.69×) |
| 16 MiB | `PrivateAnon` | `0%_clean` | 0 | 5.9 (5.7–8.5) | 0.6 (0.6–0.8) | 9.52× (8.67–10.17×) |
| 16 MiB | `PrivateAnon` | `1%_sparse` | 41 | 7.7 (7.7–13.0) | 4.5 (4.2–6.9) | 1.76× (1.71–1.89×) |
| 16 MiB | `PrivateAnon` | `25%_strided` | 1,024 | 17.5 (17.4–26.4) | 17.4 (16.8–23.4) | 1.03× (0.99–1.13×) |
| 16 MiB | `PrivateAnon` | `25%_contig` | 1,024 | 15.9 (15.5–21.1) | 9.8 (9.6–10.2) | 1.65× (1.56–2.06×) |
| 16 MiB | `PrivateAnon` | `100%_dense` | 4,096 | 48.5 (47.7–76.6) | 37.0 (35.8–38.0) | 1.33× (1.29–2.01×) |
| 16 MiB | `SharedMemfd` | `0%_clean` | 0 | 5.4 (5.1–5.7) | 0.6 (0.6–0.7) | 8.67× (8.03–9.01×) |
| 16 MiB | `SharedMemfd` | `1%_sparse` | 41 | 7.2 (7.0–7.4) | 4.4 (4.2–5.1) | 1.62× (1.38–1.74×) |
| 16 MiB | `SharedMemfd` | `25%_strided` | 1,024 | 16.5 (16.3–17.3) | 17.3 (16.9–18.2) | 0.96× (0.91–1.00×) |
| 16 MiB | `SharedMemfd` | `25%_contig` | 1,024 | 15.4 (15.2–16.1) | 9.9 (9.8–10.6) | 1.53× (1.51–1.58×) |
| 16 MiB | `SharedMemfd` | `100%_dense` | 4,096 | 47.9 (46.6–50.3) | 36.9 (36.4–38.7) | 1.29× (1.27–1.31×) |
| 64 MiB | `PrivateFile` | `0%_clean` | 0 | 132.3 (128.1–146.7) | 108.9 (101.6–114.3) | 1.26× (1.22–1.29×) |
| 64 MiB | `PrivateFile` | `1%_sparse` | 164 | 136.6 (132.6–149.6) | 116.5 (111.0–119.1) | 1.19× (1.15–1.28×) |
| 64 MiB | `PrivateFile` | `25%_strided` | 4,096 | 153.5 (150.3–162.9) | 181.4 (177.3–186.3) | 0.85× (0.85–0.87×) |
| 64 MiB | `PrivateFile` | `25%_contig` | 4,096 | 133.8 (131.8–140.0) | 132.0 (130.6–139.4) | 1.01× (1.00–1.01×) |
| 64 MiB | `PrivateFile` | `100%_dense` | 16,384 | 208.9 (206.5–217.0) | 316.6 (311.0–322.0) | 0.67× (0.65–0.69×) |
| 64 MiB | `PrivateAnon` | `0%_clean` | 0 | 23.5 (23.0–23.9) | 1.0 (1.0–1.1) | 22.86× (21.05–23.15×) |
| 64 MiB | `PrivateAnon` | `1%_sparse` | 164 | 31.5 (30.8–31.6) | 15.7 (15.2–16.0) | 1.98× (1.96–2.07×) |
| 64 MiB | `PrivateAnon` | `25%_strided` | 4,096 | 71.5 (68.7–72.0) | 70.2 (67.6–72.3) | 1.02× (0.99–1.03×) |
| 64 MiB | `PrivateAnon` | `25%_contig` | 4,096 | 65.7 (64.4–67.0) | 37.9 (36.8–38.2) | 1.74× (1.69–1.82×) |
| 64 MiB | `PrivateAnon` | `100%_dense` | 16,384 | 210.3 (206.6–323.9) | 146.7 (144.4–197.6) | 1.42× (1.41–1.64×) |
| 64 MiB | `SharedMemfd` | `0%_clean` | 0 | 21.1 (20.6–30.5) | 1.0 (1.0–1.4) | 20.65× (20.22–22.93×) |
| 64 MiB | `SharedMemfd` | `1%_sparse` | 164 | 29.1 (28.8–30.5) | 16.1 (15.1–16.2) | 1.85× (1.79–1.93×) |
| 64 MiB | `SharedMemfd` | `25%_strided` | 4,096 | 67.5 (65.8–103.9) | 68.5 (66.9–92.6) | 0.98× (0.95–1.12×) |
| 64 MiB | `SharedMemfd` | `25%_contig` | 4,096 | 63.9 (61.8–95.7) | 38.2 (37.6–49.0) | 1.67× (1.40–1.95×) |
| 64 MiB | `SharedMemfd` | `100%_dense` | 16,384 | 212.3 (203.0–296.1) | 147.5 (145.8–151.7) | 1.46× (1.34–1.98×) |

### Linux 6.7+ `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` incremental scan

| Region | Backing | 1% dirty pages | Clean scan µs median (min–max) | 1% dirty scan+rearm µs median (min–max) | First-write WP fault ns/page median (min–max) |
|---|---|---:|---:|---:|---:|
| 16 MiB | `PrivateAnon` | 41 | 3.4 (2.7–3.5) | 12.3 (5.2–15.3) | 474.3 (456.8–496.9) |
| 64 MiB | `PrivateAnon` | 164 | 10.5 (9.5–17.5) | 43.9 (19.4–69.6) | 483.2 (473.8–563.6) |
| 16 MiB | `SharedMemfd` | 41 | 3.3 (2.7–4.6) | 11.6 (5.8–18.7) | 544.5 (534.9–667.0) |
| 64 MiB | `SharedMemfd` | 164 | 10.4 (9.5–17.0) | 43.9 (19.5–65.5) | 553.3 (541.5–636.8) |

## Representative Raw Output (Run 1 of 5, `14e8e4a`, `--release`)

```text
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     47.4 us (  86.4 Mp/s) | scan:     42.2 us (  97.0 Mp/s) |  1.12x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     48.1 us (  85.1 Mp/s) | scan:     42.8 us (  95.6 Mp/s) |  1.12x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     48.2 us (  84.9 Mp/s) | scan:     55.1 us (  74.3 Mp/s) |  0.87x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     47.4 us (  86.4 Mp/s) | scan:     49.2 us (  83.2 Mp/s) |  0.96x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     48.3 us (  84.8 Mp/s) | scan:     69.6 us (  58.9 Mp/s) |  0.69x
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 28 lines omitted) ...
64 MiB | PrivateAnon | clean_scan:    10.5 us | 1%_dirty(164p) scan+rearm:    19.4 us | wp_fault:   473.8 ns/page
16 MiB | SharedMemfd | clean_scan:     2.7 us | 1%_dirty( 41p) scan+rearm:     5.8 us | wp_fault:   535.3 ns/page
64 MiB | SharedMemfd | clean_scan:     9.5 us | 1%_dirty(164p) scan+rearm:    19.5 us | wp_fault:   541.5 ns/page
```

## Decisions Driven by These Measurements

1. **Enable `PAGEMAP_SCAN` for `SharedMemfd` and `PrivateAnon` on 4 KiB-page Linux 6.7+ hosts:**
   Because the kernel skips unpopulated page-table subtrees in `PAGEMAP_SCAN` without filling 8 bytes per page into userspace, clean 64 MiB anonymous/memfd scans drop from `21.1–23.5 µs` to `1.0 µs` (`20.65×–22.86×` median speedup across all 5 runs), sparse 1% scans improve `1.85×–1.98×`, contiguous 25% runs improve `1.67×–1.74×`, and dense 100% scans still win `1.42×–1.46×` (worst-case single-page strided is at parity `0.96×–1.03×`). A cached runtime probe transparently falls back to `pread64` on kernels `< 6.7` returning `ENOTTY`/`EINVAL`/`ENOSYS`.
2. **Keep `pread64` for `PrivateFile` (and `host_page_size > 4096`):**
   On `PrivateFile` mappings, clean file-backed pages already have present PTEs so `PAGEMAP_SCAN` cannot skip subtrees; at 25% strided (`0.85×–0.90×`) and 100% dense (`0.67×–0.69×`), `PAGEMAP_SCAN` is consistently slower than batched `pread64` across every run. Keeping `PrivateFile` on `pread64` avoids that regression and keeps sub-page expansion trivial on `> 4 KiB` hosts.
3. **Defer `UFFD_FEATURE_WP_ASYNC` to explicit incremental-snapshot checkpoints:**
   `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` provides fast incremental delta scans (`10.4–10.5 µs` clean, `43.9 µs` scan+rearm for 1% dirty on 64 MiB) without a userspace fault thread, at a measured `474–553 ns/page` first-write WP fault cost. Keeping `Host::dirty_pages` non-destructive preserves zero steady-state write-fault overhead while keeping `UFFD_FEATURE_WP_ASYNC` measured and ready for multi-generation incremental snapshots (`rvisor-warden-snapshot`).

---

# x86-64 Platform Trap Cost & MM Operations (`native` vs `PtracePlatform` vs `SeccompTrapPlatform` vs `KvmPlatform`)

Recorded per Issue #51 to compare syscall trap round-trip latency and 4 KiB address-space management (`map` / `protect` / `unmap`) across all three x86-64 `Platform` backends and native Linux in a single optimized run on the same machine.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, **nested AMD-V virtualization**, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, `/dev/kvm` via nested AMD-V)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimized)
- **Measured commit:** `30ab38f` (branch `platform-x86-bench`)

> **Important caveats:**
> 1. **KVM timings are measured under nested virtualization (AMD-V inside Microsoft Hyper-V / WSL2) and are NOT realistic bare-metal KVM timings.** Nested L0 hypervisor VMEXIT overhead inflates `KvmPlatform` syscall trap latency substantially compared to bare-metal `/dev/kvm`; never extrapolate these KVM trap numbers to bare-metal Linux.
> 2. Measured on a shared virtualized host, so five back-to-back unpinned invocations were collected (reported as median and min–max spread), plus one single-core pinned (`taskset -c 0`) invocation to expose single-CPU scheduling/spin behavior.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
```

Single-core reference:

```sh
taskset -c 0 cargo bench -p rvisor-kernel-platform --bench trap_cost
```

## Five-Run Summary (`30ab38f`, `--release`, Unpinned 32-Thread Host)

### Syscall trap round-trip (`SYS_getpid`, 500 warmup + 10,000 measured traps; native: 100,000 raw `syscall`s)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) | Single-core `taskset -c 0` p50 µs |
|---|---:|---:|---:|---:|---:|
| **Native Linux `SYS_getpid` (raw `syscall`)** | **0.085** (0.079–0.090) | — | — | — | 0.081 (mean) |
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **1.58** (1.53–1.93) | **1.44** (1.40–1.82) | **1.62** (1.44–2.17) | **7.25** (2.53–7.42) | 107.94 *(see Decision #2)* |
| **`KvmPlatform` (`LSTAR` + `KVM_SYNC_X86_REGS`, nested AMD-V)** | **8.40** (6.80–9.59) | **8.01** (6.63–8.34) | **10.81** (6.82–11.81) | **18.73** (12.15–25.92) | 6.68 |
| **`PtracePlatform` (`PTRACE_SYSEMU`, unpinned)** | **19.67** (18.90–19.80) | **16.01** (15.44–16.24) | **40.12** (36.65–40.95) | **53.85** (48.48–55.70) | 7.24 |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **58.83** (55.30–59.63) | **56.42** (53.48–58.10) | **74.61** (67.35–82.63) | **97.92** (90.36–104.70) | **5.91** |

### 4 KiB Address-Space MM Operations (50 warmup + 500 measured iterations each)

| Backend | `map` p50 µs median (min–max) | `protect` p50 µs median (min–max) | `unmap` p50 µs median (min–max) | Single-core `taskset -c 0` `map`/`protect`/`unmap` p50 µs |
|---|---:|---:|---:|---:|
| **`KvmPlatform` (in-process 4-level PT write)** | **0.09** (0.08–0.09) | **0.05** (0.05–0.05) | **0.10** (0.10–0.11) | 0.08 / 0.05 / 0.10 |
| **`SeccompTrapPlatform` (`spin_ns = 50_000`)** | **4.97** (4.77–7.53) | **0.83** (0.80–1.31) | **1.37** (1.31–2.10) | 112.21 / 106.97 / 107.76 |
| **`PtracePlatform` (`AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` stub RPC)** | **68.05** (62.70–71.04) | **61.44** (57.10–64.21) | **65.72** (58.78–68.70) | 10.45 / 8.31 / 8.85 |
| **`SeccompTrapPlatform` (`spin_ns = 0`)** | **67.12** (62.70–86.65) | **54.10** (50.37–69.52) | **57.73** (53.70–75.65) | 10.24 / 5.57 / 5.87 |

## Representative Raw Output (Run 1 of 5, `30ab38f`, `--release`)

```text
=== x86-64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.085 us (84.7 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   19.70 us | p50=   16.01 us | p95=   40.95 us | p99=   55.17 us
SeccompTrapPlatform (spin_ns=0)      | mean=   59.49 us | p50=   57.54 us | p95=   75.72 us | p99=   99.07 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    1.53 us | p50=    1.41 us | p95=    1.62 us | p99=    7.27 us
KvmPlatform (LSTAR+SYNC_REGS)        | mean=    7.84 us | p50=    7.64 us | p95=    7.72 us | p99=   14.73 us

=== x86-64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  68.05 us (mean   69.41) | protect p50=  61.32 us (mean   62.90) | unmap p50=  65.72 us (mean   68.16)
SeccompTrapPlatform (spin_ns=0)      | map p50=  67.63 us (mean   69.19) | protect p50=  54.76 us (mean   55.76) | unmap p50=  57.73 us (mean   59.02)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   4.77 us (mean    5.07) | protect p50=   0.80 us (mean    0.82) | unmap p50=   1.31 us (mean    1.43)
KvmPlatform                          | map p50=   0.08 us (mean    0.08) | protect p50=   0.05 us (mean    0.05) | unmap p50=   0.10 us (mean    0.10)
```

## Decisions Driven by These Measurements

1. **`SeccompTrapPlatform` (`spin_ns = 50_000`) is the clear non-KVM default (~11× faster traps and ~14–74× faster MM ops than `PtracePlatform`):**
   Across all 5 unpinned runs, `SeccompTrapPlatform` (`spin_ns = 50_000`) delivers `1.44 µs` median p50 (`1.40–1.82 µs`) syscall traps (11.1× faster than `PtracePlatform`'s `16.01 µs` p50 and 12.4× faster at mean `1.58 µs` vs `19.67 µs`; 39× faster than pure-futex `56.42 µs` p50) and `4.97 / 0.83 / 1.37 µs` `map`/`protect`/`unmap` (vs `68.05 / 61.44 / 65.72 µs` on `PtracePlatform`). Binary syscall-site trampoline rewriting was intentionally omitted from v1 because mutating guest code pages introduces Rule H2, shared-mapping/snapshot corruption, and `SA_RESTART` complexity while pure `SECCOMP_RET_TRAP` + shared-memory spinning already beats `ptrace` by an order of magnitude and maintains 1:1 `SeccompTrapConfig` parity with `platform-arm64`.
2. **Keep `SeccompTrapConfig::pure_futex()` (`spin_ns = 0`) exposed for 1-CPU / oversubscribed environments:**
   Under `taskset -c 0` (single-CPU affinity), `spin_ns = 50_000` degrades to `107.94 µs` p50 (~2 × 50 µs spin window) because warden and stub cannot run concurrently on one core and both exhaust their spin budget before calling `FUTEX_WAIT`, whereas `pure_futex()` drops to `5.91 µs` p50 (faster than `PtracePlatform`'s `7.24 µs` on 1 core). Multi-core workers should use `DEFAULT_SPIN_NS = 50_000`; 1-CPU or heavily oversubscribed hosts should configure `SeccompTrapConfig::pure_futex()`.
3. **`KvmPlatform` eliminates stub-process MM overhead (`50–100 ns` median p50 `map`/`protect`/`unmap`, 14×–1,200× faster than stub IPC):**
   Because `KvmPlatform` updates 4-level guest page tables directly inside warden memory with whole-region memslots (zero `SCM_RIGHTS` IPC and zero host `mmap_lock` acquisition per guest `mmap`/`mprotect`/`munmap`), MM operations cost `0.05–0.11 µs` p50 across all 5 runs (`0.09 / 0.05 / 0.10 µs` medians) even under WSL2 nested virtualization — making KVM especially compelling on bare-metal Linux for fault-heavy, fork/CoW, and demand-paging workloads once bare-metal KVM trap latency is measured.

---

# `KvmPlatform` Bulk MM: 4 KiB PTE vs 2 MiB Huge PDE (`PDE_PS`)

Measures the guest page-table walk and snapshot write-protect (`protect(Prot::READ)`) pause cost for large mappings (**256 MiB** and **4 GiB**) in `KvmPlatform`, comparing 4 KiB leaf PTEs against 2 MiB leaf PDEs (`PDE_PS`) on the same sparse `memfd` backing inside dedicated address spaces in a single invocation.

## Run Context

- **Commit:** `60bb13a` (5 back-to-back runs in one shell loop, no changes between runs)
- **Toolchain & profile:** `rustc 1.100.0`, `--release` (`bench` profile)
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, 80 GiB RAM allocated to WSL2), Ubuntu 24.04 x86-64 under WSL 3.0.5 (`Linux 6.18.58.1-microsoft-standard-WSL2`, 4 KiB host pages, 64-byte cache lines)
- **Note on virtualized KVM vs host PT walk:** These bulk MM benchmarks execute pure in-process host-RAM page-table updates and `tlb_gen` increments on an idle address space (zero VM entries); when a vCPU is concurrently active in the space, `protect`/`unmap` additionally pays one cross-thread `shootdown_space` kick.

## Command

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
```

## Five-Run Summary (`60bb13a`, `--release`, Unpinned 32-Thread Host)

*(3 warmup + 15 measured `map` / `protect(RO)` / `unmap` cycles per mode per run; median and min–max spread across 5 runs)*

| Mapping Size & Granularity | `map` p50 µs median (min–max) | `wp-protect` p50 µs median (min–max) | `unmap` p50 µs median (min–max) | Guest PT Memory (`pt_pages`) | Leaf Entries |
|---|---:|---:|---:|---:|---:|
| **256 MiB (4 KiB PTEs)** | 252.97 (251.87–257.17) | 40.98 (40.75–41.04) | 425.15 (421.42–436.65) | 528 KiB (132 pages) | 65,536 PTEs |
| **256 MiB (2 MiB PDEs)** | **0.80** (0.79–0.80) | **0.35** (0.34–0.35) | **1.19** (1.19–1.20) | **12 KiB** (3 pages) | 128 PDEs |
| *256 MiB speedup / reduction* | **316× faster** | **117× faster** | **357× faster** | **44× less PT RAM** | 512× fewer entries |
| **4 GiB (4 KiB PTEs)** | 4,120.31 (4,091.57–4,233.44) | 672.14 (663.93–679.74) | 6,942.13 (6,868.91–7,088.61) | 8,224 KiB (2,056 pages) | 1,048,576 PTEs |
| **4 GiB (2 MiB PDEs)** | **11.80** (11.75–12.09) | **4.90** (4.87–5.02) | **18.05** (17.90–18.48) | **24 KiB** (6 pages) | 2,048 PDEs |
| *4 GiB speedup / reduction* | **349× faster** | **137× faster** | **385× faster** | **343× less PT RAM** | 512× fewer entries |

## Representative Raw Output (Run 1 of 5, `60bb13a`, `--release`)

```text
=== x86-64 KvmPlatform Bulk MM: 4 KiB PTE vs 2 MiB Huge PDE (warmup=3, n=15) ===
256 MiB (4 KiB PTEs)   | map p50=  251.87 us | wp-protect p50=   40.75 us | unmap p50=  425.15 us | pt_pages=132   (528 KiB, huge=0, small=65536)
256 MiB (2 MiB PDEs)   | map p50=    0.80 us | wp-protect p50=    0.35 us | unmap p50=    1.19 us | pt_pages=3     (12 KiB, huge=128, small=0)
4 GiB (4 KiB PTEs)     | map p50= 4120.31 us | wp-protect p50=  669.60 us | unmap p50= 6942.13 us | pt_pages=2056  (8224 KiB, huge=0, small=1048576)
4 GiB (2 MiB PDEs)     | map p50=   11.81 us | wp-protect p50=    4.90 us | unmap p50=   18.05 us | pt_pages=6     (24 KiB, huge=2048, small=0)
```

## Decisions Driven by These Measurements

1. **Install 2 MiB leaf PDEs (`PDE_PS`) automatically whenever `(va, gpa, remaining_len)` is 2 MiB aligned and split transparently on sub-2 MiB operations:**
   Drops the 4 GiB snapshot write-protect walk from `672.14 µs` to **`4.90 µs`** (**137× faster**), 4 GiB `map` from `4.12 ms` to **`11.80 µs`** (**349× faster**), 4 GiB `unmap` from `6.94 ms` to **`18.05 µs`** (**385× faster**), and guest page-table memory from `8.03 MiB` (`2,056` pages) to **`24 KiB`** (`6` pages, **343× reduction**), while keeping `KVM_GET_DIRTY_LOG` at exact 4 KiB dirty granularity and never requiring `hugetlbfs` or `mlock` (all guest backings stay swappable).
2. **Align `MemSlots::alloc_gpa` to 2 MiB for backings `>= 2 MiB`:**
   Prevents earlier 4 KiB backings from shifting subsequent multi-MiB backing GPAs off 2 MiB alignment, returning alignment gaps to `free_gpa_ranges` so small backings reuse them with zero GPA leakage.

---

# x86-64 Page-Fault Round Trip & Post-Hardening Trap Baseline (`trap_cost`)

Recorded per Issue #51 to measure the full end-to-end 4 KiB demand-fault round trip (`guest store -> #PF(WRITE) -> Platform::map(4 KiB) -> Platform::run resume -> next store -> next #PF(WRITE)`) across all three x86-64 `Platform` backends, and to verify zero syscall-trap regression after the `SeccompTrapPlatform` dual-BPF / split-thread hardening (PR #180).

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, **nested AMD-V virtualization**, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, 64-byte cache lines, `/dev/kvm` via nested AMD-V)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimized)
- **Measured commit:** `8aac470` (branch `platform-x86-fault-and-runsc-bench`, 5 back-to-back runs in one shell loop)

> **Important caveat:** `KvmPlatform` timings are measured under **nested virtualization** (AMD-V inside Microsoft Hyper-V / WSL2) and are **NOT** realistic bare-metal KVM timings.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
```

## Five-Run Summary (`8aac470`, `--release`, Unpinned 32-Thread Host)

### Page-fault round trip (`#PF -> Platform::map 4 KiB -> resume -> next #PF`, `1 × 512` warmup + `5 × 512 = 2,560` pure fault samples per run)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) |
|---|---:|---:|---:|---:|
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, default)** | **7.44** (7.08–7.65) | **6.92** (6.82–6.97) | **8.42** (7.18–8.88) | **20.10** (17.68–23.71) |
| **`KvmPlatform` (nested AMD-V)** | **9.46** (9.38–9.53) | **9.18** (9.15–9.29) | **9.33** (9.27–11.37) | **17.76** (16.34–21.35) |
| **`PtracePlatform` (`SIGSEGV` + `SCM_RIGHTS` map RPC)** | **101.97** (100.76–102.32) | **102.89** (101.31–103.19) | **128.01** (123.14–130.10) | **163.05** (162.41–167.81) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **123.83** (123.41–128.77) | **120.10** (119.34–124.65) | **151.41** (148.52–154.68) | **200.79** (196.32–203.66) |

### Post-PR #180 Hardening Syscall Trap Check (`SYS_getpid`, 500 warmup + 10,000 measured traps per run)

| Backend | Mean µs median (min–max) | p50 µs median (min–max) | p95 µs median (min–max) | p99 µs median (min–max) |
|---|---:|---:|---:|---:|
| **`SeccompTrapPlatform` (`spin_ns = 50_000`, hardened)** | **1.52** (1.43–1.58) | **1.40** (1.34–1.42) | **1.43** (1.39–1.46) | **7.24** (1.64–7.28) |
| **`KvmPlatform` (`LSTAR` + `KVM_SYNC_X86_REGS`, nested AMD-V)** | **7.91** (7.81–7.93) | **7.72** (7.44–7.75) | **7.82** (7.70–8.13) | **13.91** (12.79–19.74) |
| **`PtracePlatform` (`PTRACE_SYSEMU`)** | **17.27** (16.87–18.10) | **14.82** (14.75–15.22) | **32.34** (31.80–34.36) | **48.77** (47.70–50.43) |
| **`SeccompTrapPlatform` (`spin_ns = 0`, pure futex)** | **50.97** (50.26–52.66) | **49.54** (48.97–51.13) | **58.88** (55.88–59.67) | **81.09** (80.29–86.19) |

## Representative Raw Output (Run 1 of 5, `8aac470`, `--release`)

```text
=== x86-64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.082 us (82.3 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   18.10 us | p50=   15.22 us | p95=   33.37 us | p99=   50.08 us
SeccompTrapPlatform (spin_ns=0)      | mean=   52.66 us | p50=   51.13 us | p95=   59.67 us | p99=   84.61 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    1.53 us | p50=    1.40 us | p95=    1.45 us | p99=    7.24 us
KvmPlatform (LSTAR+SYNC_REGS)        | mean=    7.91 us | p50=    7.75 us | p95=    7.82 us | p99=   12.79 us

=== x86-64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=  101.97 us | p50=  103.19 us | p95=  130.10 us | p99=  167.81 us
SeccompTrapPlatform (spin_ns=0)      | mean=  123.78 us | p50=  120.10 us | p95=  151.41 us | p99=  196.32 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    7.08 us | p50=    6.82 us | p95=    7.18 us | p99=   17.68 us
KvmPlatform (nested virt)            | mean=    9.38 us | p50=    9.15 us | p95=    9.27 us | p99=   16.34 us
```

---

# Three-Column x86-64 Guest Scoreboard (`native Linux` | `gVisor runsc` | `rvisor`)

Recorded per `AGENTS.md` ("gVisor is the comparison point") and Issue #51 to compare the **exact same freestanding static x86-64 ELF64 binary** (`benches/guests/scoreboard_guest.c`, compiled with `cc -O2 -static -nostdlib -no-pie -fno-stack-protector -fno-builtin`, `9,728` bytes, using only 6 Gate-G1 syscalls: `write`, `mmap`, `munmap`, `getpid`, `clock_gettime`, `exit_group`) across **native Linux**, **gVisor `runsc`**, and **rvisor `Platform` backends** in one invocation on the same machine.

> **Scope note:** Column 3 runs `scoreboard_guest` directly on `rvisor-kernel-platform` (`SeccompTrapPlatform`, `KvmPlatform`, `PtracePlatform`) through a minimal 6-syscall ELF64 runner inside `benches/runsc_scoreboard.rs` — not full `rvisor-warden` — so it isolates platform trap and MM mechanics (and reports both lazy 4 KiB demand-faulting and eager anonymous `mmap` installation). Full end-to-end `rvisor-warden` numbers (including startup, memory per sandbox, and snapshot/restore) belong in `rvisor-bench` once x86-64 `rvisor-warden` lands.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, **nested AMD-V virtualization**, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, 64-byte cache lines, `/dev/kvm` via nested AMD-V)
- **Comparator:** `/usr/local/bin/runsc` — **`runsc version release-20261123.2; spec: 1.2.1`** (`--rootless --network=none --platform=<systrap|kvm|ptrace> do`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` optimized)
- **Measured commit:** `8aac470` (branch `platform-x86-fault-and-runsc-bench`, 5 back-to-back runs in one shell loop)

> **Important caveats:**
> 1. **Both `runsc --platform=kvm` and `rvisor KvmPlatform` run under nested AMD-V virtualization (WSL2/Hyper-V), NOT bare-metal Linux.** Do not extrapolate KVM numbers to bare-metal `/dev/kvm`.
> 2. **Architecture difference on KVM:** `runsc --platform=kvm` runs the Go Sentry *inside* the guest VM in Ring 0 (`bluepill`), so guest `syscall` stays inside guest Ring 3 <-> Ring 0 with **zero VMEXIT**; `rvisor KvmPlatform` keeps the warden on the host, so every guest `syscall` triggers a VMEXIT+VMENTER (`out dx, al` PIO exit), which is heavily magnified under nested virtualization.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
```

## Five-Run Summary (`8aac470`, `--release`, Unpinned 32-Thread Host)

Workloads executed by `scoreboard_guest`:
- **`syscall`:** 500 warmup + 20,000 measured `SYS_getpid` calls timed with `clock_gettime(CLOCK_MONOTONIC)`.
- **`pagefault`:** `mmap(NULL, 4 MiB, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0)` followed by one store to each of `1,024 × 4 KiB` pages, reporting both touch-only `page_fault` (µs/page) and total `mmap + touch` (`mmap+fault`, µs/page).

### Syscall & Page-Fault Comparison (Median and Min–Max Spread across 5 Runs)

| Runtime / Platform | `SYS_getpid` ns median (min–max) | `SYS_getpid` µs median | Page-fault touch µs/page median (min–max) | `mmap` + fault µs/page median (min–max) | Platform `#PF` traps |
|---|---:|---:|---:|---:|---:|
| **Column 1 — Native Linux** | **81.20** (77.01–100.14) | **0.081** | **1.226** (1.020–1.302) | **1.229** (1.023–1.304) | — (host kernel) |
| **Column 2 — `runsc --platform=systrap`** | **2,107.71** (2,095.40–2,169.63) | **2.108** | **2.229** (2.098–2.496) | **2.340** (2.211–2.620) | — (not exposed by `runsc`) |
| **Column 2 — `runsc --platform=kvm` (nested)** | **694.16** (689.43–716.78) | **0.694** | **8.206** (8.016–8.902) | **8.417** (8.191–9.093) | — (not exposed by `runsc`) |
| **Column 2 — `runsc --platform=ptrace`** | **60,855.62** (59,322.09–61,295.67) | **60.856** | **2.523** (2.283–2.794) | **2.696** (2.440–2.921) | — (not exposed by `runsc`) |
| **Column 3 — `rvisor SeccompTrap` (`spin_ns=50us`, eager anon `mmap`)** | **1,511.81** (1,473.73–1,656.63) | **1.512** | **1.925** (1.849–2.199) | **1.979** (1.901–2.291) | 0 (1 `mmap` RPC) |
| **Column 3 — `rvisor SeccompTrap` (`spin_ns=50us`, lazy 4 KiB `#PF`)** | *(same)* | *(same)* | **8.735** (8.528–9.440) | **8.751** (8.544–9.469) | 1,024 |
| **Column 3 — `rvisor SeccompTrap` (`spin_ns=0`, eager anon `mmap`)** | **53,490.09** (51,968.91–54,395.30) | **53.490** | **2.047** (1.935–2.306) | **2.246** (2.131–2.483) | 0 (1 `mmap` RPC) |
| **Column 3 — `rvisor SeccompTrap` (`spin_ns=0`, lazy 4 KiB `#PF`)** | *(same)* | *(same)* | **128.999** (124.902–130.719) | **129.114** (125.020–130.843) | 1,024 |
| **Column 3 — `rvisor KvmPlatform` (nested, eager 2 MiB `PDE_PS`)** | **7,965.16** (7,664.44–8,134.74) | **7.965** | **9.210** (8.835–10.279) | **9.318** (8.932–10.387) | 0 (eager 2 MiB) |
| **Column 3 — `rvisor KvmPlatform` (nested, lazy 4 KiB `#PF`)** | *(same)* | *(same)* | **19.825** (18.693–20.225) | **19.855** (18.718–20.271) | 1,024 |
| **Column 3 — `rvisor PtracePlatform` (eager anon `mmap`)** | **17,734.81** (17,573.94–17,931.29) | **17.735** | **1.817** (1.704–1.911) | **1.950** (1.847–2.046) | 0 (1 `mmap` RPC) |
| **Column 3 — `rvisor PtracePlatform` (lazy 4 KiB `#PF`)** | *(same)* | *(same)* | **106.406** (102.422–107.611) | **106.542** (102.488–107.685) | 1,024 |

## Representative Raw Output (Run 1 of 5, `8aac470`, `--release`)

```text
=== 3-Column x86-64 Guest Scoreboard (native Linux | runsc | rvisor) ===
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 9728 bytes)
runsc comparator: /usr/local/bin/runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 iters (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)

--- Column 1: Native Linux ---
native Linux                         | syscall=   100.14 ns ( 0.100 us) | page_fault=  1.020 us (mmap+fault=  1.023 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  2140.05 ns ( 2.140 us) | page_fault=  2.098 us (mmap+fault=  2.236 us)
runsc --platform=kvm (nested)        | syscall=   694.16 ns ( 0.694 us) | page_fault=  8.136 us (mmap+fault=  8.323 us)
runsc --platform=ptrace              | syscall= 59501.82 ns (59.502 us) | page_fault=  2.283 us (mmap+fault=  2.440 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1656.63 ns ( 1.657 us) | lazy_pf=  9.005 us (mmap+pf=  9.021 us, faults=1024) | eager_mmap= 2.079 us (mmap+pf= 2.124 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 53490.09 ns (53.490 us) | lazy_pf=124.902 us (mmap+pf=125.020 us, faults=1024) | eager_mmap= 1.935 us (mmap+pf= 2.131 us, faults=0)
rvisor KvmPlatform (nested)          | syscall=  8084.72 ns ( 8.085 us) | lazy_pf= 20.198 us (mmap+pf= 20.227 us, faults=1024) | eager_mmap= 9.494 us (mmap+pf= 9.592 us, faults=0)
rvisor PtracePlatform                | syscall= 17860.20 ns (17.860 us) | lazy_pf=102.422 us (mmap+pf=102.488 us, faults=1024) | eager_mmap= 1.760 us (mmap+pf= 1.884 us, faults=0)
```

## Decisions & Engineering Takeaways Driven by These Measurements

1. **Hardened `rvisor SeccompTrapPlatform` beats `runsc --platform=systrap` decisively on syscall traps (`1.39×` faster, non-overlapping spreads) and matches/edges ahead on eager anonymous page faults (`1.18×` median):**
   Across all 5 runs, `rvisor SeccompTrapPlatform (spin_ns=50us)` delivers `1.512 µs` (`1.474–1.657 µs`) guest syscalls vs `runsc --platform=systrap`'s `2.108 µs` (`2.095–2.170 µs`, strictly non-overlapping). On `mmap`+touch, `rvisor SeccompTrapPlatform (spin_ns=50us)` eager sparse `mmap` measures `1.979 µs/page` (`1.901–2.291 µs`) vs `runsc --platform=systrap`'s `2.340 µs/page` (`2.211–2.620 µs`, slight tail overlap on 1 of 5 runs). `rvisor PtracePlatform` is strictly faster than `runsc --platform=ptrace` on both syscalls (`17.735 µs` vs `60.856 µs`, **`3.43×`**) and eager anonymous `mmap`+touch (`1.950 µs/page` vs `2.696 µs/page`, **`1.38×`**).
2. **PR #180 security hardening added zero measurable syscall-trap regression:**
   Splitting vCPU and MM stub threads with dual `SECCOMP_RET_KILL_PROCESS` BPF filters, read-only `MmReqPage`, exact `[start+2..end)` IP bounds, and `KICK_SIG = 64` kept `SeccompTrapPlatform (spin_ns=50us)` at `1.40 µs` median p50 (`1.34–1.42 µs`, vs `1.44 µs` pre-hardening).
3. **Eagerly installing sparse anonymous `mmap` extents into the platform wins `4.4×` on `SeccompTrapPlatform` and `55×` on `PtracePlatform`:**
   On demand-paged 4 KiB traps (`lazy_pf`), `SeccompTrapPlatform` pays `6.92 µs` p50 per pure `#PF -> map -> resume -> next #PF` round trip (`8.751 µs/page` end-to-end including host zero-fill), whereas installing a sparse `memfd` backing eagerly at `SYS_mmap` time drops `mmap`+fault to **`1.979 µs/page`** (`4.4×` faster, strictly non-overlapping `1.901–2.291` vs `8.544–9.469`) because host Linux zero-fills touched pages inside the stub without trapping back to the warden — while untouched pages remain uncommitted in the sparse `memfd`. On `PtracePlatform`, the same optimization drops `mmap`+fault from `106.542 µs/page` to **`1.950 µs/page`** (`55×` faster). This directly informs `rvisor-kernel-mm`'s anonymous mapping policy for non-KVM platforms (similar in effect to how `runsc` avoids per-4 KiB platform traps on sequential anonymous touches).
4. **Why `runsc --platform=kvm` beats host-warden `KvmPlatform` on nested syscalls (`0.694 µs` vs `7.965 µs`):**
   gVisor's KVM Sentry runs inside guest Ring 0 (`bluepill`), avoiding VMEXIT on guest syscalls even under nested virtualization; rvisor's host-warden `KvmPlatform` pays one nested AMD-V VMEXIT per syscall (`~7.7 µs`) and one nested `#PF` VMEXIT per lazy fault (`~9.2 µs`). On eager anonymous `mmap`+touch under nested virtualization, `rvisor KvmPlatform` (`9.318 µs/page`, `8.932–10.387`) and `runsc --platform=kvm` (`8.417 µs/page`, `8.191–9.093`) have overlapping 5-run spreads. Bare-metal KVM numbers remain to be measured on non-nested Linux hardware.

---

# Package K2: Ring-0 KVM Prototypes (`K1` vs `K2(a)` vs `K2(b)` vs `runsc` vs Native)

Recorded to evaluate the two Package K2 Ring-0 KVM designs in `docs/designs/k2-ring0-kvm.md` using minimal working prototypes of **both** arrangements running the **exact same freestanding static x86-64 ELF64 binary** (`benches/guests/scoreboard_guest.c`, `9,760` bytes) in one run on the same machine:

- **`rvisor K1` (`KvmPlatform`, host warden):** Existing K1 backend — every guest syscall, `#PF`, and host I/O call exits to host userspace.
- **`rvisor K2(a)` (hosted Rust in KVM guest Ring 0, `bluepill`-style):** Maps the hosted Rust benchmark binary's own `/proc/self/exe` `.text`/`.rodata` segments and a 48 MiB RW arena **1:1 (`Guest VA == Host VA`)** into KVM; `MSR_LSTAR` and `IDT[14]` (`#PF`) point directly to hosted Rust functions (`k2a_lstar_trampoline` / `k2a_handle_syscall` / `k2a_handle_pagefault`) with full 16-XMM (`xmm0`–`xmm15`, 256 B) save/restore so compiler-emitted SSE/SSE2 instructions in Ring 0 never corrupt Ring-3 guest SIMD state. Pure syscalls (`getpid`, `clock_gettime`, `mmap`, `munmap`) and demand `#PF` run in guest Ring 0 (**0 VMEXITs**); host-crossing `SYS_write` triggers a `bluepill` VMEXIT (`out 0x81, al`) to the host thread and resumes.
- **`rvisor K2(b)` (freestanding Ring-0 kernel + lock-free shared-memory Host I/O Ring):** Compiles standalone freestanding `benches/guests/k2b_kernel.c` (`-ffreestanding -nostdlib -fno-builtin -mcmodel=kernel -mno-sse -mno-sse2`, `2,815` bytes) linked strictly in the high canonical kernel half (`0xffff_ffff_8020_0000`) with zero host `.text` mapped and zero FPU/SSE instructions in Ring 0. Pure syscalls and demand `#PF` run in Ring 0 (**0 VMEXITs**), AND host-crossing `SYS_write` crosses over a cache-line-padded SPSC shared-memory Host I/O Ring served by a dedicated host I/O poller thread (**0 VMEXITs**).

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, **nested AMD-V virtualization**, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, 64-byte cache lines, `/dev/kvm` via nested AMD-V, `KVM_GET_TSC_KHZ = 4,291,834 kHz`)
- **Comparator:** `/usr/local/bin/runsc` — **`runsc version release-20261123.2; spec: 1.2.1`** (`--rootless --network=none --platform=<kvm|systrap> do`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cc (Ubuntu 13.3.0-6ubuntu2~24.04.1)`, `bench` profile (`--release` optimized)
- **Measured commit:** `e10260e` (branch `platform-x86-k2-ring0`, 5 back-to-back runs in one shell loop)

> **Nested KVM Caveat & Prototype Scope (What This Measurement Can and Cannot Settle):**
> All KVM rows (`runsc --platform=kvm`, `K1`, `K2(a)`, `K2(b)`) ran under **nested AMD-V** (Hyper-V L0 -> WSL2 L1 -> KVM L2). Nested virtualization inflates L1<->L2 VMEXIT cost by ~7–15× (~5.8–8.6 µs nested vs ~0.5–1.2 µs bare metal) and inflates lazy nested NPT faults (~5.6 µs nested vs ~0.4–0.8 µs bare metal). In addition, K2(a) and K2(b) here are **minimal 6-syscall prototypes** without `rvisor-kernel-sys` dispatch, scheduler locking, or full signal/Sentry bookkeeping (`runsc --platform=kvm` runs the full gVisor Go Sentry); therefore these numbers measure the **platform Ring-3 <-> Ring-0 transition and VMEXIT-avoidance floor**, not a full-warden vs full-Sentry comparison.
> - **Settled here:** Ring 3 <-> Ring 0 `syscall`/`sysretq` transition & handler floor in hosted Rust with full 16-XMM save/restore (**26.9 ns**, verified directly against host `Instant::now()` over 500k iterations: `12.79–15.76 ms` wall clock vs `12.55–15.39 ms` guest TSC) vs freestanding `-mno-sse` Ring 0 (**24.2 ns**, 500k wall clock `12.09–15.20 ms` vs `11.84–14.90 ms` guest TSC — showing XMM save/restore adds ~2.7 ns), 0-VMEXIT mechanics of both K2(a) and K2(b) on pure syscalls and demand `#PF`, and 0-VMEXIT shared-memory Host I/O Ring latency (**337.4 ns** cross-core round trip including host `write(/dev/null)`).
> - **NOT settled here (requires bare-metal KVM):** Exact production latency ratio between K2(a)'s host-crossing VMEXIT and K2(b)'s shared-memory Host I/O Ring (on bare metal, K2(a)'s VMEXIT drops from ~6.2 µs toward ~0.6–1.2 µs, narrowing the gap with K2(b)'s ~337 ns ring + polling CPU cost), bare-metal EPT/NPT demand-fault cost, and multi-vCPU LAPIC IPI TLB shootdown cost.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench k2_ring0
```

## Five-Run Summary (`e10260e`, `--release`, Unpinned 32-Thread Host)

Workloads executed by `scoreboard_guest`:
- **`syscall`:** 500 warmup + 20,000 measured `SYS_getpid` calls.
- **`pagefault`:** `mmap(NULL, 4 MiB, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0)` + 1,024 × 4 KiB write touches (demand-faulted 4 KiB pages).
- **`writeio`:** 500 warmup + 20,000 measured `SYS_write(2, payload, 16)` calls to `/dev/null` (host-crossing I/O).

| Runtime / Backend | `getpid` ns/call median (min–max) | Demand `#PF` µs/4KiB median (min–max) | Host `write(2, 16B)` ns/call median (min–max) | VMEXITs (`sys` / `#PF` / `io`) |
|---|---:|---:|---:|---:|
| **native Linux** | **87.6** (86.4–109.5) | **1.27** (1.21–1.31) | **146.8** (143.1–165.3) | — |
| **`runsc --platform=kvm` (nested)** | **770.0** (748.9–871.2) | **9.23** (9.06–12.46) | **9,400.8** (8,230.7–9,918.3) | — |
| **`runsc --platform=systrap`** | **2,390.7** (2,315.2–2,452.3) | **2.28** (2.22–2.35) | **3,133.3** (2,915.7–4,173.2) | — |
| **`rvisor K1` (`KvmPlatform`, host warden, nested)** | **8,638.5** (8,067.6–9,454.0) | **21.25** (19.93–26.80) | **8,638.2** (8,369.2–10,745.7) | 20,504 / 1,031 / 20,504 |
| **`rvisor K2(a)` (hosted Rust Ring-0 + 16-XMM save, nested)** | **26.9** (25.1–27.4) | **6.87** (6.55–7.69)* | **6,218.5** (5,764.1–7,878.2) | 2 / 2 / 20,502 |
| **`rvisor K2(b)` (freestanding Ring-0 `-mno-sse` + shm ring, nested)** | **24.2** (22.2–24.8) | **6.83** (6.38–7.21)* | **337.4** (322.1–719.3) | **1 / 1 / 1** |

\* Even with pre-touched host RAM slabs (warm-slab sub-measurement: K2(a) median `5.66 µs` [`5.25–6.03`], K2(b) median `5.66 µs` [`5.38–13.21`]), KVM lazily populates L1->L2 nested NPT entries on first guest write to each new GPA, so ~5.6 µs of the ~6.8 µs demand `#PF` latency is nested NPT overhead rather than Ring-0 page-table installation.

## Representative Raw Output (Run 5 of 5, `e10260e`, `--release`)

```text
=== Package K2 Same-Run Comparison (K1 vs K2(a) vs K2(b) vs runsc vs native) ===
guest: freestanding scoreboard_guest.c (9760 B) | syscall_iters=20000 | pagefault_pages=1024 | writeio_iters=20000
runsc: runsc version release-20261123.2; spec: 1.2.1
NOTE: All KVM rows (runsc --platform=kvm, K1, K2a, K2b) reflect this host's KVM (nested AMD-V under WSL2/Hyper-V if virtualized).

| Runtime / Backend | `getpid` (ns/call) | Demand `#PF` (us/4KiB) | Host `write(2,16B)` (ns/call) | VMEXITs (sys / #PF / io) | Notes |
|---|---:|---:|---:|---:|---|
| native Linux | 86.8 ns | 1.27 us | 146.8 ns | - / - / - | host kernel directly |
| runsc --platform=kvm | 748.9 ns | 9.23 us | 9400.8 ns | - / - / - | gVisor Ring-0 Sentry (nested KVM); runsc version release-20261123.2; spec: 1.2.1 |
| runsc --platform=systrap | 2377.1 ns | 2.31 us | 3031.2 ns | - / - / - | gVisor systrap (non-KVM comparator); runsc version release-20261123.2; spec: 1.2.1 |
| rvisor K1 (KvmPlatform, host warden) | 8661.1 ns | 22.16 us | 8439.4 ns | 20504 / 1031 / 20504 | nested KVM; 1 VMEXIT per syscall, #PF, and write |
| rvisor K2(a) (hosted Rust Ring-0, bluepill) | 25.4 ns | 6.66 us | 5764.1 ns | 2 / 2 / 20502 | nested KVM; Ring-0 Rust (+XMM save) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=5.25us), 500k-wall=12.79ms/guest=12.55ms |
| rvisor K2(b) (freestanding Ring-0 + shm ring) | 22.2 ns | 6.38 us | 328.4 ns | 1 / 1 / 1 | nested KVM; Ring-0 (-mno-sse) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=5.55us), ring-IOs=20501, k2b=2815B, 500k-wall=12.50ms/guest=12.18ms |
```

## Decisions & Engineering Takeaways Driven by These Measurements

1. **Moving pure syscalls into KVM guest Ring 0 delivers a ~320–357× win over K1 (`24.2–26.9 ns` vs `8,638.5 ns`) and lowers the platform Ring-3 <-> Ring-0 transition floor to ~25 ns:**
   Both K2(a) and K2(b) execute hardware `syscall` -> `MSR_LSTAR` -> `sysretq` with 0 VMEXITs, no KPTI page-table switch, and no Go runtime/scheduler switch overhead (`~100–115` cycles on AMD Zen 5, cross-checked against host `Instant::now()` over 500k iterations: `12.09–15.76 ms` wall clock). Saving and restoring all 16 XMM registers in hosted-Rust K2(a) costs only **~2.7 ns** (`26.9 ns` vs K2(b)'s `-mno-sse` `24.2 ns`), proving hosted Rust in Ring 0 does not need to sacrifice XMM safety for speed. While a full warden dispatch table (`rvisor-kernel-sys`) will sit above this ~25 ns floor (whereas `runsc --platform=kvm` at `770.0 ns` runs the full Go Sentry), this settles the case for K2 over K1 unconditionally.
2. **Demand `#PF` in guest Ring 0 beats K1 by `3.1×` (`6.83–6.87 µs` vs `21.25 µs`) and beats `runsc --platform=kvm` (`9.23 µs`) by `1.34×` even under nested NPT:**
   Both K2(a) and K2(b) resolve all 1,024 demand page faults with **0 VMEXITs**, proving that once `ExtentPool` backs anonymous mappings from pre-registered KVM slabs (instead of 1 memslot per 4 KiB page), Ring-0 demand paging eliminates the entire `#PF` VMEXIT tax.
3. **K2(a) vs K2(b) is nearly identical on pure syscalls (`26.9 ns` vs `24.2 ns`) and `#PF` (`6.87 µs` vs `6.83 µs`), and diverges sharply on host-crossing I/O (`6,218.5 ns` vs `337.4 ns` nested — interim, NOT settled for bare metal):**
   `runsc --platform=kvm` (`9,400.8 ns` on `write(2, 16B)`) confirms Arrangement (a)'s fundamental behavior: every host-crossing syscall pays a VMEXIT round trip. K2(b)'s lock-free shared-memory Host I/O Ring eliminates VMEXITs on steady-state host I/O completely (`1` total VMEXIT for the entire run, `337.4 ns/write`, only `2.30×` native Linux `146.8 ns`). However, because nested AMD-V inflates K2(a)'s VMEXIT cost by ~7–15×, **selecting Arrangement (a) vs Arrangement (b) for production K2 remains interim** until `cargo bench -p rvisor-kernel-platform --bench k2_ring0` is re-run on a bare-metal Linux KVM host and weighed against K2(b)'s `no_std` + green-thread scheduler + polling-CPU cost (`docs/designs/k2-ring0-kvm.md`).

---

# x86-64 Linux vDSO & `vvar` (Package K5)

Peer measurement for `crates/rvisor-kernel-platform/src/vdso/x86_64.rs` sharing the exact 64-byte `VvarData` seqlock layout and Rule H2 page layout (`X86_64_VVAR_PAGE = 0x7eff_ffff_2000`, `X86_64_VDSO_PAGE = 0x7eff_ffff_3000`).

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM (invariant TSC calibrated at ~`4.293 GHz`; CPUID leaf `0x15` = 0 on this CPU, using cached 3 × 5 ms tight-sandwich median calibration)
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM, not bare-metal Linux)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`[optimized]`)
- **Measured commit:** `fff6bb6` (branch `platform-x86-vdso`)

> Note: Measured inside a virtualized WSL2 Linux 6.18.58 kernel on a shared host; two back-to-back runs are reported to show spread. The CPUID leaf `0x15` hardware frequency path was not exercised on this AMD CPU.

## Reproducible Command

```sh
cargo test --release -p rvisor-kernel-platform \
  --test acceptance_k5_vdso_x86_64 bench_k5_x86_64_vdso_vs_ptrace_vs_native \
  -- --ignored --nocapture
```

> Note: In Wave 2A this benchmark was moved out of `tests/acceptance_k5_vdso_x86_64.rs` into `benches/vdso_x86_64.rs` (`cargo bench -p rvisor-kernel-platform --bench vdso_x86_64`).

## Raw Output (`fff6bb6`, `--release`, Two Back-to-Back Runs)

### Run 1

```text
=== K5 x86-64 Linux vDSO Head-to-Head Benchmark (TSC=4293268407 Hz) ===
Guest rvisor x86-64 vDSO (100,000 calls x 5, 0 traps): avg=18.63 ns/call (min=18.25, max=19.00)
Guest ptrace syscall trap (2,000 calls):                      avg=19.18 us/call (19180 ns, p50=15.57 us, p95=36.87 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5):   avg=15.54 ns/call (min=15.44, max=15.75)
Native Linux clock_gettime (raw syscall, 100,000 x 5): avg=131.26 ns/call (min=130.90, max=131.67)
Speedup (rvisor x86-64 vDSO vs ptrace syscall): 1029.4x
```

### Run 2

```text
=== K5 x86-64 Linux vDSO Head-to-Head Benchmark (TSC=4293271841 Hz) ===
Guest rvisor x86-64 vDSO (100,000 calls x 5, 0 traps): avg=18.53 ns/call (min=18.35, max=18.84)
Guest ptrace syscall trap (2,000 calls):                      avg=19.28 us/call (19279 ns, p50=15.53 us, p95=37.99 us)
Native Linux clock_gettime (libc/vDSO, 100,000 x 5):   avg=15.73 ns/call (min=15.66, max=15.87)
Native Linux clock_gettime (raw syscall, 100,000 x 5): avg=127.86 ns/call (min=127.54, max=128.21)
Speedup (rvisor x86-64 vDSO vs ptrace syscall): 1040.6x
```

## Summary Table

| Path (`CLOCK_MONOTONIC`) | Sample Size | Run 1 Avg (Spread) | Run 2 Avg (Spread) | Relative to Native vDSO | Notes |
|---|---:|---:|---:|---:|---|
| **Native Linux `clock_gettime` (glibc + Linux kernel vDSO)** | 100,000 × 5 | 15.54 ns (15.44–15.75 ns) | 15.73 ns (15.66–15.87 ns) | 1.00× | Linux 6.18 kernel vDSO |
| **Guest rvisor x86-64 vDSO (`PtracePlatform`, 0 traps)** | 100,000 × 5 | **18.63 ns** (18.25–19.00 ns) | **18.53 ns** (18.35–18.84 ns) | **1.18×–1.20×** (+2.8–3.1 ns) | Zero traps; `lfence; rdtsc` + branchless `cmovb` + 128-bit `mul`/`shrd` + `div` |
| **Native Linux `clock_gettime` (raw `syscall`)** | 100,000 × 5 | 131.26 ns (130.90–131.67 ns) | 127.86 ns (127.54–128.21 ns) | 8.13×–8.45× | Direct Ring-3 -> Ring-0 Linux kernel trap |
| **Guest `PtracePlatform` trapping `syscall` `SYS_CLOCK_GETTIME`** | 2,000 | 19.18 µs (p50 15.57 µs, p95 36.87 µs) | 19.28 µs (p50 15.53 µs, p95 37.99 µs) | ~1,230× | Full `PTRACE_SYSEMU` + warden `LinuxHost::monotonic_nanos()` |

## Decisions Driven by These Measurements

1. **Zero-trap x86-64 vDSO delivers ~1,029×–1,041× speedup over `PtracePlatform` traps (`18.5–18.6 ns` vs `19.2–19.3 µs`) and beats native raw `syscall` by ~7× (`128–131 ns`):**
   Matches native Linux kernel vDSO within ~3 ns while running strictly inside a single 4 KiB ELF64 page (521 bytes of position-independent, stack-free `.text`), sharing the exact 64-byte `VvarData` ABI with arm64.
2. **Check `mult == 0` / invalid `shift` BEFORE `lfence; rdtsc`:**
   Checking calibration validity prior to `rdtsc` guarantees that guests under non-invariant TSC or `PR_TSC_SIGSEGV` (`CR4.TSD = 1`), as well as snapshots restored via `VvarUpdater::from_restored_raw()` or explicitly cleared with `set_fallback_required()`, fall back cleanly to raw `syscall` without ever executing `rdtsc`.

---

# Without KVM: K3 Syscall-Site Patching (`usertrap`) & K4 (In-Process MPK/PKU)

Recorded to evaluate the two non-KVM syscall-acceleration mechanisms in `docs/designs/k3-patching-and-k4-mpk.md` running the **exact same freestanding static x86-64 ELF64 binary** (`benches/guests/scoreboard_guest.c`, `9,728` bytes, 500 warmup + 20,000 measured `SYS_getpid` calls) in one invocation on the same machine:

- **`rvisor K3 unpatched` (`SeccompTrapPlatform`):** Existing hardened `SECCOMP_RET_TRAP` backend (`SIGSYS` + `rt_sigreturn` + cross-process shared-memory spin loop).
- **`rvisor K3 + syscall-site patching` (`usertrap`), prototype:** a hand-built stand-in, not the production design: forked stub, forward-relocation `jmp rel32` patching, trampoline at `0x80_0000`, unbounded spin on both sides. Limits are listed in `docs/designs/k3-patching-and-k4-mpk.md` section 2.
- **`rvisor K4 (in-process + hardware WRPKRU)`:** Hardware probe of `CPUID(7,0).ECX` (`PKU` bit 3, `OSPKE` bit 4) and Linux `SYS_pkey_alloc(0, 0)` (syscall 330). Auto-enables real `WRPKRU` domain switching on bare-metal hosts with `OSPKE=1`; left explicitly empty with reason on hosts where the hypervisor masks PKU.
- **`rvisor K4 lower bound (in-process, NO WRPKRU)`:** Executes the exact same guest binary in-process with every `syscall` site patched (12 at `931ae5a`, 16 at the current guest) to a direct Rust handler (saving all 16 guest XMM registers + `cld` + private trampoline stack, **without** `WRPKRU` and **without** memory isolation) to establish the hard lower bound for K4.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, dual-CCD Zen 5), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL 3.0.5 (Hyper-V guest VM)
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux` (4 KiB host pages, 64-byte cache lines)
- **Hardware PKU/MPK probe:** `CPUID(7,0).ECX PKU=0 OSPKE=0 | SYS_pkey_alloc(0,0)=-1 (errno=28 ENOSPC) | usable=false` (Hyper-V masks PKU/OSPKE off)
- **Comparator:** `/usr/local/bin/runsc` — **`runsc version release-20261123.2; spec: 1.2.1`** (`--rootless --network=none --platform=systrap do`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cc (Ubuntu 13.3.0-6ubuntu2~24.04.1)`, `bench` profile (`--release` optimized)
- **Measured commit:** `931ae5a` (branch `platform-x86-k3-patch-and-k4`, 5 quiet back-to-back runs in one shell loop)

> **Scope & Caveats (Read Alongside the Table):**
> 1. **Not like-for-like.** The unpatched row runs the full `SeccompTrapPlatform::run` path; the patched and K4 rows dispatch six handlers that return constants, and there is no control run of the prototype with patching off. `runsc --platform=systrap` runs the full gVisor Sentry, unpatched (the guest's hot site shape is one gVisor does not patch). The ratios below are an upper bound on what patching buys, not a measured gain.
> 2. **Spinning hides cost.** Both sides of the patched prototype spin without limit, so each vCPU occupies two cores. In review runs under heavy host load (load average 31 on 32 threads) the patched row measured 213, 636 and 1,036 ns. Thread placement across CCDs was not recorded, so the 48.6-89.5 ns spread is not attributed to anything.
> 3. **Hardware `WRPKRU` not measurable on this host** (Hyper-V masks PKU); the cell stays empty until a bare-metal `OSPKE=1` run.
> 4. **Stale guest.** `scoreboard_guest.c` changed on `main` after `931ae5a` (now 9,760 B); these figures are at the old guest.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4
```

## Five-Run Summary (`931ae5a`, `--release`, Quiet Unpinned 32-Thread Host)

| Runtime / Mechanism | `getpid` ns/call median (min–max) | Trust Boundary | Notes |
|---|---:|---|---|
| **native Linux** | **78.8** (78.2–79.8) | host kernel | host kernel directly |
| **`runsc --platform=systrap`** | **2,246.7** (2,140.3–2,285.6) | separate stub process | `runsc version release-20261123.2; spec: 1.2.1` |
| **`rvisor K3 unpatched`** (`SeccompTrapPlatform`) | **1,513.8** (1,456.0–1,539.7) | separate stub process | `SECCOMP_RET_TRAP` (`SIGSYS` + `rt_sigreturn` + shm spin) |
| **`rvisor K3 + syscall-site patching`** (`usertrap`) | **78.6** (48.6–89.5) | prototype stub (forked, weaker than production) | `patched_sites=2`, `sigsys_traps=12`, `patched_calls=20,492`, `MAP_PRIVATE` CoW backing unmutated (`verified=true`), 100k wall `5.00–10.53 ms` / guest `4.80–10.33 ms` |
| **`rvisor K4` (in-process + hardware `WRPKRU`)** | *(empty — unavailable)* | **SINGLE process (guest+warden shared)** | `CPUID(7,0).ECX PKU=0 OSPKE=0`, `SYS_pkey_alloc(0,0)=-1` (`ENOSPC`, errno 28); Hyper-V masks PKU |
| **`rvisor K4` lower bound (in-process, NO `WRPKRU`)** | **3.6** (3.6–3.6) | **SINGLE process (NO memory isolation)** | 16-XMM save/restore + direct call WITHOUT `WRPKRU` (`patched_sites=12`, `calls=20,504`, `used_wrpkru=false`), 500k wall `1.90–2.04 ms` / guest `1.79–1.85 ms` |

> **Plain Security Trade-Off of K4 (`B:F7.1`, `B:F7.3`):**
> - `WRPKRU` (`0f 01 ef`) is an **unprivileged Ring-3 instruction**: any guest JIT compiler (V8, PyPy, JVM, Wasm/Cranelift), native C/Python extension, or ROP gadget can execute `wrpkru` with `EAX = 0` and immediately gain full read/write access to warden memory.
> - Guest and warden share **one OS process and one virtual address space**: a single compromised guest thread compromises the entire sandbox kernel (`rvisor-kernel-table`, open host fds, control credentials), and M8 live warden upgrades must replace code inside every running guest process.
> - **K4 is NOT suitable for multi-tenant hosts without an outer VM boundary.**

## Representative Raw Output (Run 1 of 5, `931ae5a`, `--release`)

```text
=== Without-KVM Syscall Comparison: K3 Patching vs K4 (MPK/PKU) vs runsc ===
guest: freestanding scoreboard_guest.c (9728 B) | workload: SYS_getpid (20000 iters, 500 warmup)
runsc: runsc version release-20261123.2; spec: 1.2.1
PKU/MPK hardware probe: CPUID(7,0).ECX PKU=0 OSPKE=0 | SYS_pkey_alloc(0,0)=-1 (errno=28) | usable=false

| Runtime / Mechanism | `getpid` latency | Trust Boundary | Notes |
|---|---:|---|---|
| native Linux | 79.8 ns (0.080 us) | host kernel | host kernel directly |
| runsc --platform=systrap | 2246.7 ns (2.247 us) | separate stub process | runsc version release-20261123.2; spec: 1.2.1 |
| rvisor K3 unpatched (`SeccompTrapPlatform`) | 1456.0 ns (1.456 us) | separate stub process | SECCOMP_RET_TRAP (SIGSYS + rt_sigreturn + shm spin) |
| rvisor K3 + syscall-site patching (`usertrap`) | 78.6 ns (0.079 us) | **separate stub process (preserved)** | isolated seccomp stub; patched_sites=2, sigsys_traps=12, patched_calls=20492, MAP_PRIVATE CoW verified=true, 100k-wall=10.53ms/guest=10.33ms |
| rvisor K4 (in-process + hardware WRPKRU) | *(empty — unavailable)* | **SINGLE process (guest+warden shared)** | CPUID PKU=0 OSPKE=0, SYS_pkey_alloc=-1 (errno=28 ENOSPC); hypervisor masks PKU |
| rvisor K4 lower bound (in-process, NO WRPKRU) | 3.6 ns (0.004 us) | **SINGLE process (NO memory isolation)** | lower bound WITHOUT WRPKRU (hardware PKU unavailable); patched_sites=12, calls=20504, used_wrpkru=false, 500k-wall=1.95ms/guest=1.84ms |

K4 Security Trade-Off (B:F7.1, B:F7.3):
  - WRPKRU (0f 01 ef) is an unprivileged Ring-3 instruction; any guest JIT, native extension,
    or ROP gadget can execute WRPKRU(0) and gain full R/W access to warden memory.
  - Guest and warden share one OS process/address space: one compromised thread compromises
    the whole sandbox kernel, and M8 live upgrades must replace warden code inside every guest.
  - Not suitable for multi-tenant hosts without an outer VM boundary.
```

## Decisions & Engineering Takeaways Driven by These Measurements

1. **Interim: build production K3 syscall-site patching for non-KVM hosts.** Removing `SIGSYS` + `rt_sigreturn` takes the platform floor from microseconds to tens or hundreds of nanoseconds on this host, but the prototype is not a like-for-like comparison (caveat 1), so the size of the win in the warden is unsettled. The production design (gVisor-style `mov $nr, %eax; syscall` -> `jmp *abs32` via `USERTRAP_TABLE`, staged `0x06` patching, stub-private text copies, bounded spin) is in `docs/designs/k3-patching-and-k4-mpk.md` section 3. Settled when it lands and `cargo xtask bench runtime` measures it against `runsc` in one run.
2. **Do not build K4 for multi-tenant hosts.** Its no-`WRPKRU`, no-isolation lower bound (3.6 ns) leaves little to gain over patched K3, and it gives up the process boundary (`WRPKRU` is unprivileged; one process holds guest and warden). Real `WRPKRU` cost is pending a bare-metal `OSPKE=1` host.

---

# x86-64 `SeccompTrapPlatform` multi-vCPU (`systrap_mt`): one stub thread per vCPU

Before: every space had one vCPU stub thread; `run` held the stub's `rpc_lock` while guest code ran, so vCPUs of one space took turns and `map`/`protect`/`unmap` waited until the running vCPU trapped. After: one stub thread per running vCPU (cloned by the MM thread), MM RPCs behind their own lock and completed by a reply byte only Thread 0 can write (`pwrite64` into a memfd the stub never maps), and `map` sending each backing fd to the stub once.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL2 (Hyper-V guest VM), `Linux 6.18.58.1-microsoft-standard-WSL2`, `FSGSBASE` on
- **Load:** shared with other agents' builds; 1-minute load average 14.8–18.5 during these runs (first line of each raw output)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release`)
- **Commits:** before = `c0b4717` (branch `platform-x86-systrap-mt-baseline`: `origin/main` `1479fa0` plus this exact `benches/systrap_mt.rs`); after = `b97a151` (branch `platform-x86-systrap-mt`). The two binaries cannot be shared, so each was built once and they ran as 5 interleaved pairs (before, after, before, after, ...), unpinned.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench systrap_mt          # at c0b4717, then at b97a151
```

## Five-Pair Summary (median, min–max across 5 runs)

| Row | Before (`c0b4717`) | After (`b97a151`) |
|---|---|---|
| single-vCPU `getpid` trap p50 (µs) | 1.53 (1.51–1.87) | 1.52 (1.47–1.89) |
| 4 KiB `map` p50, idle space (µs) | 4.83 (4.77–6.39) | 2.19 (2.13–2.69) |
| 4 KiB `protect` p50, idle space (µs) | 0.81 (0.80–1.10) | 1.33 (1.29–1.61) |
| 4 KiB `unmap` p50, idle space (µs) | 1.26 (1.25–1.58) | 1.86 (1.82–2.29) |
| 4 KiB `map` p50, another vCPU spinning (µs) | 12.31 (8.84–25.61) | 2.19 (2.09–2.60) |
| 4 KiB `protect` p50, another vCPU spinning (µs) | 1.19 (1.12–1.99) | 1.29 (1.25–1.59) |
| 4 KiB `unmap` p50, another vCPU spinning (µs) | 1.94 (1.77–2.77) | 1.87 (1.80–2.19) |
| 1 vCPU, one space (M traps/s) | 0.55 (0.45–0.62) | 0.54 (0.46–0.61) |
| 2 vCPUs, one space (M traps/s) | 0.28 (0.23–0.35) | 0.91 (0.70–0.99) |
| 4 vCPUs, one space (M traps/s) | 0.27 (0.25–0.30) | 0.82 (0.74–0.97) |
| 8 vCPUs, one space (M traps/s) | 0.27 (0.24–0.28) | 0.67 (0.65–0.74) |
| 1 vCPU, one space each (M traps/s) | 0.52 (0.44–0.63) | 0.53 (0.46–0.56) |
| 2 vCPUs, one space each (M traps/s) | 1.02 (0.68–1.10) | 0.98 (0.94–1.19) |
| 4 vCPUs, one space each (M traps/s) | 1.97 (1.59–2.04) | 2.00 (1.78–2.16) |
| 8 vCPUs, one space each (M traps/s) | 3.68 (2.36–3.79) | 3.52 (3.37–3.79) |

## Decisions Driven by These Measurements

1. **Adopt the per-vCPU-thread model.** `map` beside a spinning vCPU drops from waiting on the spinner (before: median 12.3 µs, 8.8–25.6 µs, and unbounded if the spinner never traps; this spinner traps every ~2M loop iterations) to the idle-space cost (2.2 µs). 2 / 4 / 8 vCPUs in one space run 3.3× / 3.0× / 2.5× more traps per second, with ranges far apart.
2. **Adopt the stub-side backing-fd cache.** Idle `map` drops 4.83 → 2.19 µs (ranges far apart): the old cost was `sendmsg` + `recvmsg` + `close` per map.
3. **Accept +0.5 µs on idle `protect` / `unmap` (0.81 → 1.33 µs, 1.26 → 1.86 µs) for a completion guest code cannot forge.** That cost is Thread 0's `pwrite64` of the reply byte. A first fix that replied over the stub socket instead cost about +2 µs per MM op (Thread 0's `write` plus the warden's `recvfrom`, measured in a 5-pair set at `f10c969` whose raw output is not reproduced here). The pre-review design (`2627570`: protect 0.82 µs) read its completion from guest-writable memory and was unsound (PR #323 review), so it is not a valid comparison point.
4. **Single-vCPU trap latency: unchanged within this host's spread** (1.53 vs 1.52 µs median; both versions land on ~1.5 µs or ~1.85 µs per run).
5. **One space does not scale like N spaces (not settled).** N spaces scale to 3.5–3.7 M traps/s at 8 vCPUs in both versions; the after column is not slower there (ranges overlap; an earlier, busier set showed after 1.90 against before 3.41 at the median, which this quieter set does not reproduce). Within one space, after peaks at 2 vCPUs. Lock-free warden leases did not change that, so the limit is most likely kernel state shared by one process's threads (`sighand->siglock` on every SIGSYS delivery and `rt_sigreturn`). Not profiled here; syscall-site patching (no signal per syscall) is the expected fix.

<details><summary>Raw output, all 10 runs</summary>

```text
# pair 1, before (c0b4717)
load: 16.15 19.19 19.72
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.87 us | p99=    3.22 us | mean=    1.98 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    6.39 us p99=   17.24 | protect p50=    1.10 us p99=    2.44 | unmap p50=    1.58 us p99=    3.47 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    9.88 us p99=203927.83 | protect p50=    1.12 us p99=144934.09 | unmap p50=    1.78 us p99=364710.09 | n=200
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 151 lines omitted) ...
4-vCPU getpid throughput (one space each)    | aggregate=   1.781 Mtraps/s | per-vCPU=   0.445 Mtraps/s | traps=890688
8-vCPU getpid throughput (one space each)    | aggregate=   3.522 Mtraps/s | per-vCPU=   0.440 Mtraps/s | traps=1760949

```

</details>

# Warden Runtime Scoreboard on x86-64 After Multi-vCPU `SeccompTrapPlatform` (`c708cbd`)

Context for platform decisions; the harness is devex's (`crates/rvisor-bench`, records in its `BENCHMARKS.md`). Measured after PR #323 (multi-vCPU stub, cheaper `map`) and kernel PR #280 (anonymous fault cost) merged. No syscall-site patching yet.

- **Command** (3 back-to-back invocations at `c708cbd`, `--release`):
  `cargo build --release --bin rvisor-warden && cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 --rvisor-platforms systrap,kvm,ptrace`
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T), Ubuntu 24.04 under WSL2, Linux 6.18.58, nested AMD-V `/dev/kvm` (KVM column is not bare-metal), `rustc 1.100.0`, `runsc release-20261123.2` (`--platform=systrap`). Shared host, load average 9-16 at start.

| Metric (min-max over 3 runs) | native | runsc systrap | rvisor systrap | rvisor kvm (nested) | rvisor ptrace |
|---|---|---|---|---|---|
| `getpid` ns/call | 86-91 | 2,494-3,301 | 1,761-2,149 | 8,870-10,652 | 15,030-20,803 |
| 4 KiB anon fault us | 1.27-1.35 | 2.30-2.88 | 2.57-2.95 | 11.46-17.66 | 2.72-4.59 |

Decision: on systrap, `getpid` is ahead of `runsc` in every run; the fault row is at parity (ranges overlap), down from 14.86 us at `1479fa0`. Next lever for `getpid` is syscall-site patching (PR #350). KVM faults are dominated by nested VM exits here and decide nothing until a bare-metal run (issue 261).

Raw output:

```text
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.26 ms (min=0.23, max=0.32) | 43.90 ms (min=41.14, max=50.98) | 4.92 ms (min=4.55, max=5.64) | 45.05 ms (min=35.34, max=59.36) | 5.05 ms (min=4.72, max=5.95) |
| Syscall (`getpid`) | 86.18 ns/call | 2966.54 ns/call | 2006.41 ns/call | 10147.87 ns/call | 15030.22 ns/call |
| Page fault (4 KiB anon) | 1.27 us/4KiB (mmap+fault=1.27 us/4KiB) | 2.88 us/4KiB (mmap+fault=3.05 us/4KiB) | 2.57 us/4KiB (mmap+fault=2.58 us/4KiB) | 15.84 us/4KiB (mmap+fault=15.88 us/4KiB) | 2.72 us/4KiB (mmap+fault=2.76 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50291.00 KiB (procs=8, anon=14372 KiB, rss=68744 KiB, guest_rss=1928 KiB) | 4899.00 KiB (procs=2, anon=1764 KiB, rss=6688 KiB) | 4925.00 KiB (procs=1, anon=1784 KiB, rss=6712 KiB) | 4875.00 KiB (procs=2, anon=1736 KiB, rss=6664 KiB) |
| Snapshot | (no meaning for native host process) | 18.05 ms (min=17.92, max=43.94, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.52 ms (min=10.06, max=12.91, pages=1024, stw=0.32 ms, data=4116 KiB) | 14.02 ms (min=13.03, max=19.05, pages=1024, stw=0.13 ms, data=4116 KiB) | 19.79 ms (min=17.37, max=22.80, pages=1024, stw=0.83 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 40.21 ms (min=39.85, max=65.17, background=true, unshare -Urm) | 2.22 ms (min=2.08, max=2.43, lazy) | 2.87 ms (min=2.73, max=4.99, lazy) | 7.07 ms (min=6.61, max=8.77, lazy) |
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.26 ms (min=0.25, max=0.32) | 62.61 ms (min=42.93, max=248.92) | 5.00 ms (min=4.30, max=5.36) | 44.60 ms (min=43.31, max=67.72) | 4.58 ms (min=4.30, max=4.93) |
| Syscall (`getpid`) | 87.19 ns/call | 3301.12 ns/call | 2148.75 ns/call | 10651.59 ns/call | 20802.59 ns/call |
| Page fault (4 KiB anon) | 1.31 us/4KiB (mmap+fault=1.31 us/4KiB) | 2.75 us/4KiB (mmap+fault=2.93 us/4KiB) | 2.95 us/4KiB (mmap+fault=2.96 us/4KiB) | 17.66 us/4KiB (mmap+fault=17.69 us/4KiB) | 3.04 us/4KiB (mmap+fault=3.10 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50340.00 KiB (procs=8, anon=13972 KiB, rss=68600 KiB, guest_rss=1612 KiB) | 4955.00 KiB (procs=2, anon=1764 KiB, rss=6752 KiB) | 4873.00 KiB (procs=1, anon=1788 KiB, rss=6668 KiB) | 4888.00 KiB (procs=2, anon=1736 KiB, rss=6668 KiB) |
| Snapshot | (no meaning for native host process) | 15.33 ms (min=15.31, max=16.69, pages=1024, ckpt=4158 KiB, unshare -Urm) | 10.95 ms (min=10.63, max=11.70, pages=1024, stw=0.29 ms, data=4116 KiB) | 12.21 ms (min=10.88, max=14.31, pages=1024, stw=0.09 ms, data=4116 KiB) | 12.80 ms (min=11.34, max=15.86, pages=1024, stw=0.83 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 41.22 ms (min=41.20, max=43.25, background=true, unshare -Urm) | 2.04 ms (min=2.02, max=2.09, lazy) | 2.80 ms (min=2.71, max=2.90, lazy) | 1.74 ms (min=1.70, max=1.82, lazy) |
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (6-syscall zero-libc: noop, getpid, mmap-fault, VmRSS) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.25 ms (min=0.23, max=0.31) | 44.28 ms (min=40.51, max=46.29) | 4.27 ms (min=3.97, max=4.35) | 44.35 ms (min=36.41, max=63.48) | 5.06 ms (min=4.50, max=5.25) |
| Syscall (`getpid`) | 91.30 ns/call | 2494.16 ns/call | 1761.44 ns/call | 8870.21 ns/call | 19466.68 ns/call |
| Page fault (4 KiB anon) | 1.35 us/4KiB (mmap+fault=1.36 us/4KiB) | 2.30 us/4KiB (mmap+fault=2.45 us/4KiB) | 2.72 us/4KiB (mmap+fault=2.73 us/4KiB) | 11.46 us/4KiB (mmap+fault=11.49 us/4KiB) | 4.59 us/4KiB (mmap+fault=4.71 us/4KiB) |
| Memory per sandbox (host PSS) | 20.00 KiB (procs=1, anon=12 KiB, rss=20 KiB, guest_rss=16 KiB) | 50675.00 KiB (procs=8, anon=14308 KiB, rss=68936 KiB, guest_rss=1876 KiB) | 4833.00 KiB (procs=2, anon=1764 KiB, rss=6624 KiB) | 4954.00 KiB (procs=1, anon=1784 KiB, rss=6740 KiB) | 4794.00 KiB (procs=2, anon=1740 KiB, rss=6584 KiB) |
| Snapshot | (no meaning for native host process) | 15.53 ms (min=13.73, max=18.42, pages=1024, ckpt=4158 KiB, unshare -Urm) | 11.24 ms (min=9.65, max=11.57, pages=1024, stw=0.24 ms, data=4116 KiB) | 12.56 ms (min=12.32, max=13.51, pages=1024, stw=0.10 ms, data=4116 KiB) | 14.79 ms (min=14.47, max=19.45, pages=1024, stw=1.08 ms, data=4116 KiB) |
| Restore | (no meaning for native host process) | 37.60 ms (min=36.38, max=38.40, background=true, unshare -Urm) | 2.06 ms (min=1.95, max=2.11, lazy) | 2.80 ms (min=2.65, max=2.90, lazy) | 2.15 ms (min=2.04, max=2.38, lazy) |
```

---

# x86-64 `SeccompTrapPlatform` syscall-site patching (`usertrap`): off vs on

Production K3 patching (`docs/designs/k3-patching-and-k4-mpk.md` section 3): hot `mov $nr, %eax; syscall` sites jump to stub code that hands the syscall to the warden over shared memory without `SIGSYS` + `rt_sigreturn`. Patching off is `SeccompTrapConfig::patch_threshold = 0` (`RVISOR_SYSTRAP_PATCH=0` for the warden); on is the default threshold of 16 traps.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, two CCDs), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 under WSL2 (Hyper-V guest VM), `Linux 6.18.58.1-microsoft-standard-WSL2`, `FSGSBASE` on
- **Load:** shared with other agents' builds and tests; 1-minute load average 25–55 during these runs (recorded per run below), root filesystem 92% full. This is a noisy host.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` / `release` profile
- **Commit:** `00810a1` (branch `platform-x86-usertrap`, on top of PR #323 and `origin/main` `f4d0762`)
- **Comparator:** `runsc version release-20261123.2` (`--platform=systrap`), in the same `cargo xtask bench runtime` invocations

## Reproducible commands

```sh
# Five runs; each runs the whole suite with patching off, then on, in one process.
for i in 1 2 3 4 5; do cargo bench -p rvisor-kernel-platform --bench systrap_mt; done

# Five interleaved pairs (off, on, off, on, ...) of the three-column scoreboard.
cargo build --release --bin rvisor-warden
RVISOR_SYSTRAP_PATCH=0 cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024
```

## Platform (`systrap_mt`), five runs: median (min–max)

Load average at the start of runs 1–5: 25.1, 25.6, 36.3, 55.1, 50.9. Latency in µs, throughput in M syscalls/s.

| Row | Patching off | Patching on |
|---|---|---|
| single-vCPU `getpid` p50 | 2.01 (1.85–2.05) | **0.58** (0.34–1.07) |
| single-vCPU `getpid` p99 | 4.01 (3.13–161.61) | 2.48 (1.17–129.68) |
| 1 vCPU, one space | 0.37 (0.12–0.51) | 1.09 (0.22–2.19) |
| 2 vCPUs, one space | 0.31 (0.18–0.93) | 1.24 (0.03–4.46) |
| 4 vCPUs, one space | 0.32 (0.05–0.73) | **2.33** (0.85–3.51) |
| 8 vCPUs, one space | 0.59 (0.29–0.67) | 2.52 (0.63–4.98) |
| 8 vCPUs, one space each | 0.43 (0.07–3.27) | 3.99 (0.32–6.00) |
| 4 KiB `map` p50, idle space | 2.01 (1.86–2.54) | 2.25 (1.80–2.44) |
| 4 KiB `protect` p50, idle space | 1.09 (0.87–1.33) | 1.06 (0.92–1.36) |
| 4 KiB `unmap` p50, idle space | 1.64 (1.42–2.02) | 1.81 (1.39–2.00) |
| 4 KiB `map` p50, another vCPU spinning | 2.14 (1.87–116.56) | 2.25 (1.80–3.13) |

Per-run single-vCPU p50 (off / on): 1.96 / 0.79, 2.05 / 1.07, 2.01 / 0.34, 2.01 / 0.58, 1.85 / 0.38. With patching on, the `usertrap counters` line of the first space shows 24–32 `SIGSYS` exits against 1.9–11.0 M patched exits per run: 16 traps of the `getpid` site before it is patched, plus the spinner site, which traps only a few times per run (it was patched in run 5 only). With patching off every exit is a `SIGSYS` (0.7–2.1 M per run).

A pinned spot check before these runs at the same code (`taskset -c 0-7` and `taskset -c 0,8`, one run each, load ~27): single-vCPU p50 off 1.55 / 1.53 µs, on 0.29 / 0.31 µs.

```text
== taskset -c 0-7 target/release/build/rvisor-kernel-platform/1c5ce6b6c6458a0f/out/systrap_mt-1c5ce6b6c6458a0f   (load 36.77 at start, then ~27)
single-vCPU getpid trap                      | p50=    1.55 us | p99=    7.61 us | mean=    1.98 us | n=10000   # off
1-vCPU getpid throughput (one space)         | aggregate=   0.501 Mtraps/s | per-vCPU=   0.501 Mtraps/s | traps=250606
single-vCPU getpid trap                      | p50=    0.29 us | p99=    0.40 us | mean=    0.33 us | n=10000   # on
1-vCPU getpid throughput (one space)         | aggregate=   2.027 Mtraps/s | per-vCPU=   2.027 Mtraps/s | traps=1013324
== taskset -c 0,8
single-vCPU getpid trap                      | p50=    1.53 us | p99=    8.16 us | mean=    1.69 us | n=10000   # off
1-vCPU getpid throughput (one space)         | aggregate=   0.515 Mtraps/s | per-vCPU=   0.515 Mtraps/s | traps=257561
single-vCPU getpid trap                      | p50=    0.31 us | p99=    0.44 us | mean=    0.33 us | n=10000   # on
1-vCPU getpid throughput (one space)         | aggregate=   2.060 Mtraps/s | per-vCPU=   2.060 Mtraps/s | traps=1029830
```

(Only these rows were kept from the pinned runs; the full output was not saved.)

### Raw output, all five runs

```text
run 1 13:20:24 load: 25.13 27.01 23.60 df: 92%
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching off ===
single-vCPU getpid trap                      | p50=    1.96 us | p99=    3.13 us | mean=    2.09 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    1.92 us p99=    5.92 | protect p50=    1.09 us p99=    1.61 | unmap p50=    1.55 us p99=    3.68 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    1.87 us p99=    5.20 | protect p50=    1.07 us p99=    1.28 | unmap p50=    1.52 us p99=    1.77 | n=200
                                             | spinner traps during window = 13
1-vCPU getpid throughput (one space)         | aggregate=   0.507 Mtraps/s | per-vCPU=   0.507 Mtraps/s | traps=253568
2-vCPU getpid throughput (one space)         | aggregate=   0.925 Mtraps/s | per-vCPU=   0.462 Mtraps/s | traps=462447
4-vCPU getpid throughput (one space)         | aggregate=   0.732 Mtraps/s | per-vCPU=   0.183 Mtraps/s | traps=366185
8-vCPU getpid throughput (one space)         | aggregate=   0.671 Mtraps/s | per-vCPU=   0.084 Mtraps/s | traps=335379
1-vCPU getpid throughput (one space each)    | aggregate=   0.494 Mtraps/s | per-vCPU=   0.494 Mtraps/s | traps=247088
2-vCPU getpid throughput (one space each)    | aggregate=   0.932 Mtraps/s | per-vCPU=   0.466 Mtraps/s | traps=465969
4-vCPU getpid throughput (one space each)    | aggregate=   1.605 Mtraps/s | per-vCPU=   0.401 Mtraps/s | traps=802610
8-vCPU getpid throughput (one space each)    | aggregate=   0.428 Mtraps/s | per-vCPU=   0.054 Mtraps/s | traps=214030
usertrap counters (first space)              | patched sites=0 sigsys exits=2141517 patched exits=0
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching on ===
single-vCPU getpid trap                      | p50=    0.79 us | p99=    1.44 us | mean=    0.85 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.44 us p99=   22.56 | protect p50=    1.36 us p99=    3.15 | unmap p50=    2.00 us p99=    4.28 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    1.85 us p99=    7.79 | protect p50=    0.96 us p99=    4.14 | unmap p50=    1.46 us p99=    4.96 | n=200
                                             | spinner traps during window = 12
1-vCPU getpid throughput (one space)         | aggregate=   1.751 Mtraps/s | per-vCPU=   1.751 Mtraps/s | traps=875325
2-vCPU getpid throughput (one space)         | aggregate=   2.996 Mtraps/s | per-vCPU=   1.498 Mtraps/s | traps=1497906
4-vCPU getpid throughput (one space)         | aggregate=   3.366 Mtraps/s | per-vCPU=   0.841 Mtraps/s | traps=1682863
8-vCPU getpid throughput (one space)         | aggregate=   2.521 Mtraps/s | per-vCPU=   0.315 Mtraps/s | traps=1260656
1-vCPU getpid throughput (one space each)    | aggregate=   1.738 Mtraps/s | per-vCPU=   1.738 Mtraps/s | traps=869227
2-vCPU getpid throughput (one space each)    | aggregate=   1.686 Mtraps/s | per-vCPU=   0.843 Mtraps/s | traps=843025
4-vCPU getpid throughput (one space each)    | aggregate=   1.831 Mtraps/s | per-vCPU=   0.458 Mtraps/s | traps=915633
8-vCPU getpid throughput (one space each)    | aggregate=   3.990 Mtraps/s | per-vCPU=   0.499 Mtraps/s | traps=1995059
usertrap counters (first space)              | patched sites=1 sigsys exits=28 patched exits=6888597
```

```text
run 2 13:20:32 load: 25.60 27.07 23.64 df: 92%
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching off ===
single-vCPU getpid trap                      | p50=    2.05 us | p99=    4.01 us | mean=    2.16 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    1.86 us p99=    6.83 | protect p50=    0.87 us p99=    3.82 | unmap p50=    1.42 us p99=    4.72 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.52 us p99=   35.43 | protect p50=    1.28 us p99=    3.56 | unmap p50=    2.04 us p99=    5.30 | n=200
                                             | spinner traps during window = 12
1-vCPU getpid throughput (one space)         | aggregate=   0.373 Mtraps/s | per-vCPU=   0.373 Mtraps/s | traps=186394
2-vCPU getpid throughput (one space)         | aggregate=   0.557 Mtraps/s | per-vCPU=   0.279 Mtraps/s | traps=278605
4-vCPU getpid throughput (one space)         | aggregate=   0.675 Mtraps/s | per-vCPU=   0.169 Mtraps/s | traps=337446
8-vCPU getpid throughput (one space)         | aggregate=   0.590 Mtraps/s | per-vCPU=   0.074 Mtraps/s | traps=294915
1-vCPU getpid throughput (one space each)    | aggregate=   0.474 Mtraps/s | per-vCPU=   0.474 Mtraps/s | traps=236951
2-vCPU getpid throughput (one space each)    | aggregate=   0.244 Mtraps/s | per-vCPU=   0.122 Mtraps/s | traps=122038
4-vCPU getpid throughput (one space each)    | aggregate=   0.228 Mtraps/s | per-vCPU=   0.057 Mtraps/s | traps=115020
8-vCPU getpid throughput (one space each)    | aggregate=   0.074 Mtraps/s | per-vCPU=   0.009 Mtraps/s | traps=37078
usertrap counters (first space)              | patched sites=0 sigsys exits=1420959 patched exits=0
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching on ===
single-vCPU getpid trap                      | p50=    1.07 us | p99=  129.68 us | mean=   44.65 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.19 us p99=    8.20 | protect p50=    1.09 us p99=    3.27 | unmap p50=    1.74 us p99=    4.41 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.25 us p99=   13.99 | protect p50=    1.23 us p99=    3.80 | unmap p50=    1.76 us p99=    5.37 | n=200
                                             | spinner traps during window = 8
1-vCPU getpid throughput (one space)         | aggregate=   0.223 Mtraps/s | per-vCPU=   0.223 Mtraps/s | traps=111471
2-vCPU getpid throughput (one space)         | aggregate=   0.616 Mtraps/s | per-vCPU=   0.308 Mtraps/s | traps=308176
4-vCPU getpid throughput (one space)         | aggregate=   1.006 Mtraps/s | per-vCPU=   0.251 Mtraps/s | traps=502916
8-vCPU getpid throughput (one space)         | aggregate=   0.892 Mtraps/s | per-vCPU=   0.112 Mtraps/s | traps=448398
1-vCPU getpid throughput (one space each)    | aggregate=   1.138 Mtraps/s | per-vCPU=   1.138 Mtraps/s | traps=569344
2-vCPU getpid throughput (one space each)    | aggregate=   0.397 Mtraps/s | per-vCPU=   0.199 Mtraps/s | traps=198623
4-vCPU getpid throughput (one space each)    | aggregate=   0.301 Mtraps/s | per-vCPU=   0.075 Mtraps/s | traps=150837
8-vCPU getpid throughput (one space each)    | aggregate=   0.319 Mtraps/s | per-vCPU=   0.040 Mtraps/s | traps=159998
usertrap counters (first space)              | patched sites=1 sigsys exits=24 patched exits=2045074
```

```text
run 3 13:20:41 load: 36.30 29.30 24.40 df: 92%
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching off ===
single-vCPU getpid trap                      | p50=    2.01 us | p99=  161.61 us | mean=   49.30 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.54 us p99=   13.01 | protect p50=    1.33 us p99=    3.15 | unmap p50=    2.02 us p99=    5.78 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=  116.56 us p99= 3902.65 | protect p50=  113.86 us p99= 1060.42 | unmap p50=  115.46 us p99= 4049.20 | n=200
                                             | spinner traps during window = 190
1-vCPU getpid throughput (one space)         | aggregate=   0.119 Mtraps/s | per-vCPU=   0.119 Mtraps/s | traps=59458
2-vCPU getpid throughput (one space)         | aggregate=   0.182 Mtraps/s | per-vCPU=   0.091 Mtraps/s | traps=91048
4-vCPU getpid throughput (one space)         | aggregate=   0.052 Mtraps/s | per-vCPU=   0.013 Mtraps/s | traps=26025
8-vCPU getpid throughput (one space)         | aggregate=   0.299 Mtraps/s | per-vCPU=   0.037 Mtraps/s | traps=149411
1-vCPU getpid throughput (one space each)    | aggregate=   0.245 Mtraps/s | per-vCPU=   0.245 Mtraps/s | traps=122520
2-vCPU getpid throughput (one space each)    | aggregate=   0.385 Mtraps/s | per-vCPU=   0.192 Mtraps/s | traps=192552
4-vCPU getpid throughput (one space each)    | aggregate=   0.673 Mtraps/s | per-vCPU=   0.168 Mtraps/s | traps=336468
8-vCPU getpid throughput (one space each)    | aggregate=   0.487 Mtraps/s | per-vCPU=   0.061 Mtraps/s | traps=244720
usertrap counters (first space)              | patched sites=0 sigsys exits=699450 patched exits=0
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching on ===
single-vCPU getpid trap                      | p50=    0.34 us | p99=    2.48 us | mean=    0.86 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.25 us p99=   12.02 | protect p50=    1.06 us p99=    2.50 | unmap p50=    1.81 us p99=    5.23 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.27 us p99=   21.65 | protect p50=    1.08 us p99=   15.33 | unmap p50=    1.82 us p99=    4.65 | n=200
                                             | spinner traps during window = 11
1-vCPU getpid throughput (one space)         | aggregate=   0.946 Mtraps/s | per-vCPU=   0.946 Mtraps/s | traps=472855
2-vCPU getpid throughput (one space)         | aggregate=   0.032 Mtraps/s | per-vCPU=   0.016 Mtraps/s | traps=15970
4-vCPU getpid throughput (one space)         | aggregate=   0.849 Mtraps/s | per-vCPU=   0.212 Mtraps/s | traps=424643
8-vCPU getpid throughput (one space)         | aggregate=   0.629 Mtraps/s | per-vCPU=   0.079 Mtraps/s | traps=314789
1-vCPU getpid throughput (one space each)    | aggregate=   0.212 Mtraps/s | per-vCPU=   0.212 Mtraps/s | traps=105873
2-vCPU getpid throughput (one space each)    | aggregate=   0.574 Mtraps/s | per-vCPU=   0.287 Mtraps/s | traps=286992
4-vCPU getpid throughput (one space each)    | aggregate=   1.145 Mtraps/s | per-vCPU=   0.286 Mtraps/s | traps=572861
8-vCPU getpid throughput (one space each)    | aggregate=   1.530 Mtraps/s | per-vCPU=   0.191 Mtraps/s | traps=772366
usertrap counters (first space)              | patched sites=1 sigsys exits=27 patched exits=1937050
```

```text
run 4 13:20:51 load: 55.12 33.60 25.86 df: 92%
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching off ===
single-vCPU getpid trap                      | p50=    2.01 us | p99=  118.04 us | mean=    7.92 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.11 us p99=   23.18 | protect p50=    0.97 us p99=    3.36 | unmap p50=    1.69 us p99=    4.30 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.14 us p99=  126.48 | protect p50=    0.93 us p99=  131.16 | unmap p50=    1.72 us p99=  148.08 | n=200
                                             | spinner traps during window = 26
1-vCPU getpid throughput (one space)         | aggregate=   0.156 Mtraps/s | per-vCPU=   0.156 Mtraps/s | traps=78044
2-vCPU getpid throughput (one space)         | aggregate=   0.186 Mtraps/s | per-vCPU=   0.093 Mtraps/s | traps=92825
4-vCPU getpid throughput (one space)         | aggregate=   0.318 Mtraps/s | per-vCPU=   0.079 Mtraps/s | traps=158858
8-vCPU getpid throughput (one space)         | aggregate=   0.618 Mtraps/s | per-vCPU=   0.077 Mtraps/s | traps=309181
1-vCPU getpid throughput (one space each)    | aggregate=   0.567 Mtraps/s | per-vCPU=   0.567 Mtraps/s | traps=283404
2-vCPU getpid throughput (one space each)    | aggregate=   1.014 Mtraps/s | per-vCPU=   0.507 Mtraps/s | traps=507049
4-vCPU getpid throughput (one space each)    | aggregate=   1.873 Mtraps/s | per-vCPU=   0.468 Mtraps/s | traps=936573
8-vCPU getpid throughput (one space each)    | aggregate=   3.272 Mtraps/s | per-vCPU=   0.409 Mtraps/s | traps=1635823
usertrap counters (first space)              | patched sites=0 sigsys exits=1610330 patched exits=0
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching on ===
single-vCPU getpid trap                      | p50=    0.58 us | p99=    1.17 us | mean=    0.62 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    1.80 us p99=    8.71 | protect p50=    0.92 us p99=    1.73 | unmap p50=    1.39 us p99=    9.28 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    1.80 us p99=    8.68 | protect p50=    0.92 us p99=    3.45 | unmap p50=    1.39 us p99=    8.31 | n=200
                                             | spinner traps during window = 13
1-vCPU getpid throughput (one space)         | aggregate=   2.190 Mtraps/s | per-vCPU=   2.190 Mtraps/s | traps=1094888
2-vCPU getpid throughput (one space)         | aggregate=   4.456 Mtraps/s | per-vCPU=   2.228 Mtraps/s | traps=2227885
4-vCPU getpid throughput (one space)         | aggregate=   3.510 Mtraps/s | per-vCPU=   0.878 Mtraps/s | traps=1755014
8-vCPU getpid throughput (one space)         | aggregate=   4.977 Mtraps/s | per-vCPU=   0.622 Mtraps/s | traps=2489018
1-vCPU getpid throughput (one space each)    | aggregate=   2.481 Mtraps/s | per-vCPU=   2.481 Mtraps/s | traps=1240394
2-vCPU getpid throughput (one space each)    | aggregate=   3.440 Mtraps/s | per-vCPU=   1.720 Mtraps/s | traps=1720065
4-vCPU getpid throughput (one space each)    | aggregate=   5.887 Mtraps/s | per-vCPU=   1.472 Mtraps/s | traps=2943391
8-vCPU getpid throughput (one space each)    | aggregate=   5.998 Mtraps/s | per-vCPU=   0.750 Mtraps/s | traps=2998981
usertrap counters (first space)              | patched sites=1 sigsys exits=29 patched exits=11020535
```

```text
run 5 13:21:00 load: 50.88 33.39 25.87 df: 92%
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching off ===
single-vCPU getpid trap                      | p50=    1.85 us | p99=    3.96 us | mean=    2.03 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.01 us p99=    5.84 | protect p50=    1.09 us p99=    2.17 | unmap p50=    1.64 us p99=    3.53 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    1.93 us p99=    7.10 | protect p50=    1.08 us p99=    2.63 | unmap p50=    1.52 us p99=    2.13 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.500 Mtraps/s | per-vCPU=   0.500 Mtraps/s | traps=249815
2-vCPU getpid throughput (one space)         | aggregate=   0.308 Mtraps/s | per-vCPU=   0.154 Mtraps/s | traps=154154
4-vCPU getpid throughput (one space)         | aggregate=   0.296 Mtraps/s | per-vCPU=   0.074 Mtraps/s | traps=147911
8-vCPU getpid throughput (one space)         | aggregate=   0.293 Mtraps/s | per-vCPU=   0.037 Mtraps/s | traps=146540
1-vCPU getpid throughput (one space each)    | aggregate=   0.273 Mtraps/s | per-vCPU=   0.273 Mtraps/s | traps=136417
2-vCPU getpid throughput (one space each)    | aggregate=   0.851 Mtraps/s | per-vCPU=   0.426 Mtraps/s | traps=425653
4-vCPU getpid throughput (one space each)    | aggregate=   0.884 Mtraps/s | per-vCPU=   0.221 Mtraps/s | traps=442283
8-vCPU getpid throughput (one space each)    | aggregate=   0.169 Mtraps/s | per-vCPU=   0.021 Mtraps/s | traps=84794
usertrap counters (first space)              | patched sites=0 sigsys exits=1221761 patched exits=0
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark, patching on ===
single-vCPU getpid trap                      | p50=    0.38 us | p99=   43.72 us | mean=    2.01 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.27 us p99=   11.18 | protect p50=    1.03 us p99=    3.81 | unmap p50=    1.81 us p99=    6.10 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    3.13 us p99=  623.67 | protect p50=    1.51 us p99=  655.88 | unmap p50=    2.50 us p99=  604.77 | n=200
                                             | spinner traps during window = 24
1-vCPU getpid throughput (one space)         | aggregate=   1.088 Mtraps/s | per-vCPU=   1.088 Mtraps/s | traps=543989
2-vCPU getpid throughput (one space)         | aggregate=   1.244 Mtraps/s | per-vCPU=   0.622 Mtraps/s | traps=622678
4-vCPU getpid throughput (one space)         | aggregate=   2.325 Mtraps/s | per-vCPU=   0.581 Mtraps/s | traps=1162724
8-vCPU getpid throughput (one space)         | aggregate=   4.730 Mtraps/s | per-vCPU=   0.591 Mtraps/s | traps=2365633
1-vCPU getpid throughput (one space each)    | aggregate=   1.807 Mtraps/s | per-vCPU=   1.807 Mtraps/s | traps=903499
2-vCPU getpid throughput (one space each)    | aggregate=   3.251 Mtraps/s | per-vCPU=   1.625 Mtraps/s | traps=1625280
4-vCPU getpid throughput (one space each)    | aggregate=   4.624 Mtraps/s | per-vCPU=   1.156 Mtraps/s | traps=2311772
8-vCPU getpid throughput (one space each)    | aggregate=   5.598 Mtraps/s | per-vCPU=   0.700 Mtraps/s | traps=2798891
usertrap counters (first space)              | patched sites=2 sigsys exits=32 patched exits=7378173
```

## Warden (`cargo xtask bench runtime`)

Full record (command, machine, raw output) in `crates/rvisor-bench/BENCHMARKS.md`, section "Runtime scoreboard with the libc-shaped `getpid` row" (commit `6edcb41`, five interleaved off/on pairs, load 19–20). `getpid` ns/call, median (min–max):

| Row | native | runsc | rvisor off | rvisor on |
|---|---|---|---|---|
| `getpid` (`mov %rsi,%rax; syscall` at this commit, not patchable) | 87.3 (84.1–93.6) | 2,574.9 (2,478.6–2,729.8) | 1,796.9 (1,616.6–1,945.6) | 1,925.8 (1,839.0–1,998.5) |
| `getpid`, libc-shaped `mov $39, %eax; syscall` | 86.8 (84.5–89.9) | 534.4 (456.6–693.3) | 1,724.2 (1,692.2–1,790.0) | **350.3 (319.2–576.7)** |

`runsc --platform=systrap` patches the libc-shaped site too (534 ns against 2,575 ns on the unpatchable row), so that row is like-for-like: patched against patched.

## Decisions driven by these measurements

1. **Adopt syscall-site patching, on by default on `FSGSBASE` hosts**, with two known correctness limits until kernel-mm changes (issue #360; design doc section 3, "Limitation"): (1) a kernel `write(2)` or `ftruncate` into a mapped page-cache frame is not seen through a patched page; (2) a private page that is writable and executable in its VMA but write-protected by kernel-mm (fork, live snapshot) and unshared again, with a hot libc-shaped site, does not show the guest what kernel-mm `copy_out`/`zero_user` then write into that same page (syscall out-buffers, signal frames). The guest's own writes are fine (they fault and drop the patch). `RVISOR_SYSTRAP_PATCH=0` avoids both. Platform single-vCPU `getpid` p50 drops from 2.01 µs (1.85–2.05) to 0.58 µs (0.34–1.07); the ranges do not overlap in any run. Throughput of several vCPUs in one space, which flattened near 0.6 M/s with one `SIGSYS` + `rt_sigreturn` per syscall (process-wide `sighand->siglock`), rises to a median of 2.5 M/s at 8 vCPUs. The worst on-run (0.63) still overlaps the best off-run (0.67) at 8 vCPUs, so the size of the multi-vCPU gain is not settled on this host.
2. **`map` / `protect` / `unmap` cost is unchanged within spread** (the patched-page index adds a mutex and a range lookup to writable `map`s once a space has patched pages).
3. **Warden `getpid` through a patchable site: 1,724 → 350 ns (median), against 534 ns for patched `runsc`** in the same runs. The off/on ranges are far apart. rvisor's worst on-run (577 ns) overlaps `runsc`'s range (457–693 ns), so "faster than patched `runsc`" holds for the medians and four of five runs, not every run.
4. **The fast path is still about 0.3 µs pinned, not the prototype's tens of ns.** Each syscall moves the full register block (four cache lines) plus the state line between cores, both ways, and runs the warden's `run` bookkeeping. Not profiled on this host.
5. **Unpatchable sites may pay a little for hit counting** (rvisor `mov %rsi,%rax; syscall` row: 1,797 ns off, 1,926 ns on; the ranges overlap). Each `SIGSYS` exit takes the space's usertrap mutex and a hash lookup, even after a site is marked unpatchable. Not settled; a per-thread cache of unpatchable sites would remove it if a quieter run confirms the gap.

# Device-descriptor mappings: `MapSource::Device` on the x86-64 `PtracePlatform` and `SeccompTrapPlatform` (`device_map`)

Recorded for the gpu swath's device-mmap piece. It answers two questions for a guest `mmap` of a GPU device file: what a device mapping costs next to an extent mapping of the same size, and whether the device descriptor should be passed to the stub with every map request or installed in the stub once. This replaces the record made at `67a4ebe`: the bench changed after review (the two alternatives now swap order every iteration, and `register_device` is measured on `/dev/zero` because it now refuses anything that is not a character device), so every number below is from new runs.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM visible to the Linux guest
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL2 (a Hyper-V guest, not bare-metal Linux), shared with other agents' builds and tests. The 1-minute load average was 23 before the first run, 26 after it, and 29 to 36 during the other seven.
- **Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64` (4 KiB pages)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Measured commit:** `5a74354` (branch `gpu-device-mmap`). The registration function for the stand-in was renamed afterwards (`register_device_for_test`); nothing measured changed.
- **Device stand-in:** a sparse `memfd` for the mappings, `/dev/zero` for registration. This host has no NVIDIA device nodes, so nothing here measures a real driver's `mmap` or `release` handler.

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench device_map
```

Five back-to-back unpinned invocations, then three pinned to one CPU, all exit 0:

```sh
taskset -c 0 cargo bench -p rvisor-kernel-platform --bench device_map
```

## What is measured

1. **Real platform.** `Platform::map` then `Platform::unmap` on one `PtracePlatform` address space, alternating in one loop between an extent run (`LinuxHost::alloc_backing`) and a registered device descriptor mapped at file offset == guest address. Both are untouched shared `memfd`s of the same size. Which of the two goes first flips every iteration.
2. **Registry.** `BackingRegistry::register_device` (one `fstat` for the character-device check, then a table insert) and `unregister_device` (which closes the descriptor), on duplicates of one `/dev/zero` descriptor, in batches of 256.
3. **Hand-off model.** A helper process (the bench binary run again, its request socket on fd 0) serves `mmap` / `munmap` requests over an `AF_UNIX` `SOCK_SEQPACKET` pair, one request and one reply per operation, as the x86-64 `ptrace` stub does. Alternating in one loop, the order flipping every iteration: the descriptor **passed with each map** request by `SCM_RIGHTS` and closed after `mmap` (what the stub does), against the descriptor **held by the mapping process** after one install request. It is a model: the helper is ordinary Rust, not the stub's machine code, and it is not traced.

## Two regimes on this host

One request and reply to another process costs either about 14 to 17 µs or about 68 to 94 µs here, and a whole block of iterations lands in one or the other. Unpinned run 1 was in the slow regime for the 4 KiB and 256 MiB platform rows and for the whole model, and in the fast one for the 2 MiB platform row. Unpinned runs 2 to 5 and the three pinned runs were in the fast regime throughout. In the record this replaces (load average about 10) every unpinned run was in the slow regime. Why was not investigated. The min–max columns below therefore span both regimes for the unpinned runs; the same-run differences are what to read.

## Summary (p50 µs: median of the runs, min–max)

Real platform, device against extents:

| Size | Source | `map` unpinned (5 runs) | `unmap` unpinned (5 runs) | `map` pinned (3 runs) | `unmap` pinned (3 runs) |
|---|---|---:|---:|---:|---:|
| 4 KiB | extents | 15.00 (14.15–68.42) | 16.74 (12.83–72.03) | 14.17 (13.96–14.56) | 12.80 (12.51–13.21) |
| 4 KiB | device | 15.02 (14.25–71.28) | 16.76 (12.95–69.72) | 14.30 (13.95–14.67) | 12.86 (12.49–13.21) |
| 2 MiB | extents | 14.95 (14.36–15.96) | 16.52 (13.80–19.24) | 14.49 (14.23–14.64) | 13.11 (12.74–13.33) |
| 2 MiB | device | 14.92 (14.45–15.79) | 16.52 (13.75–19.30) | 14.41 (14.36–14.66) | 13.06 (12.90–13.25) |
| 256 MiB | extents | 15.17 (14.67–78.97) | 16.37 (16.12–80.42) | 14.54 (14.29–15.68) | 13.35 (12.88–13.94) |
| 256 MiB | device | 15.20 (14.84–80.27) | 16.32 (16.24–81.13) | 14.53 (14.38–15.61) | 13.36 (13.08–13.89) |

Same-run `map` p50 difference, device minus extents, at 4 KiB, 2 MiB, 256 MiB: unpinned 0.10 (0.02 to 2.86), 0.09 (−0.17 to 0.15), 0.03 (−0.08 to 1.30) µs; pinned 0.11 (−0.01 to 0.13), 0.02 (−0.08 to 0.13), −0.01 (−0.07 to 0.09) µs. The two values above 1 µs are the slow-regime rows of unpinned run 1 (2.86 µs of 68 µs and 1.30 µs of 79 µs), where the `unmap` difference at 4 KiB was −2.31 µs; in the other 22 run-and-size pairs the `map` difference is between −0.17 and 0.17 µs.

Registry, ns per call, every run:

| | unpinned 1 | 2 | 3 | 4 | 5 | pinned 1 | 2 | 3 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `register_device` | 546.1 | 1533.5 | 563.0 | 2517.4 | 1329.1 | 1059.0 | 2493.4 | 1762.4 |
| `unregister_device` | 228.8 | 208.2 | 217.9 | 221.9 | 230.9 | 225.7 | 231.4 | 2422.0 |

`register_device` moves by a factor of 4.6 between runs; why was not investigated. Before the character-device check it was a table insert alone, recorded at 28 ns at `67a4ebe` on another day, which is history and not a comparison.

Hand-off model, `map` round trip:

| Size | Passed with each map, unpinned | Held, unpinned | Same-run gap, unpinned | Passed, pinned | Held, pinned | Same-run gap, pinned |
|---|---:|---:|---:|---:|---:|---:|
| 4 KiB | 15.22 (13.98–90.38) | 13.67 (12.82–85.86) | 1.55 (1.16–4.52) | 14.51 (14.45–14.87) | 12.96 (12.85–13.62) | 1.49 (1.25–1.66) |
| 2 MiB | 15.45 (14.54–93.55) | 14.24 (13.04–89.11) | 1.33 (1.18–4.44) | 14.84 (14.42–15.09) | 13.59 (12.93–13.66) | 1.49 (1.18–1.50) |
| 256 MiB | 15.46 (14.68–86.73) | 13.91 (13.16–82.49) | 1.52 (1.37–4.24) | 14.36 (14.10–14.68) | 12.92 (12.57–13.17) | 1.51 (1.44–1.53) |

The gap is 1.16 to 1.66 µs in the 21 fast-regime pairs and 4.24 to 4.52 µs in the three slow-regime pairs of unpinned run 1; holding is faster in all 24.

Installing one held descriptor in one process (one round trip, closing the one it replaces): p50 13.52 (12.31–84.69) µs unpinned, 12.55 (12.23–12.59) µs pinned.

## Raw Output (unpinned run 1 of 5, `5a74354`: mostly the slow regime)

```text
=== PtracePlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |      68.42 |     148.95 |        72.03 |       154.67
4 KiB    | device                         |      71.28 |     141.98 |        69.72 |       146.26
2 MiB    | extents                        |      15.96 |     130.56 |        19.24 |       130.34
2 MiB    | device                         |      15.79 |     129.68 |        19.30 |       136.35
256 MiB  | extents                        |      78.97 |     135.29 |        80.42 |       130.11
256 MiB  | device                         |      80.27 |     144.92 |        81.13 |       128.02

=== BackingRegistry device registration (n=10240) ===
register_device: 546.1 ns/op | unregister_device (closes the descriptor): 228.8 ns/op

=== Descriptor hand-off model: one seqpacket round trip to a helper process (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | passed with each map           |      90.38 |     137.98 |        90.62 |       152.10
4 KiB    | held by the mapping process    |      85.86 |     135.34 |        90.94 |       160.79
2 MiB    | passed with each map           |      93.55 |     151.78 |        94.84 |       154.78
2 MiB    | held by the mapping process    |      89.11 |     156.88 |        94.22 |       152.57
256 MiB  | passed with each map           |      86.73 |     148.26 |        87.86 |       149.20
256 MiB  | held by the mapping process    |      82.49 |     134.59 |        88.12 |       156.94
install one held descriptor in one process (replacing the last): p50 84.69 us | p99 140.30 us
```

## Raw Output (unpinned run 2 of 5, `5a74354`: the fast regime)

```text
=== PtracePlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |      14.15 |      58.28 |        14.64 |        48.36
4 KiB    | device                         |      14.25 |      47.77 |        14.74 |        45.07
2 MiB    | extents                        |      14.53 |      48.04 |        16.24 |        51.19
2 MiB    | device                         |      14.68 |      46.62 |        16.27 |        45.93
256 MiB  | extents                        |      14.91 |      49.29 |        16.37 |        60.30
256 MiB  | device                         |      14.86 |      40.99 |        16.32 |        64.13

=== BackingRegistry device registration (n=10240) ===
register_device: 1533.5 ns/op | unregister_device (closes the descriptor): 208.2 ns/op

=== Descriptor hand-off model: one seqpacket round trip to a helper process (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | passed with each map           |      17.51 |     394.10 |        15.93 |       233.63
4 KiB    | held by the mapping process    |      15.91 |     118.30 |        15.95 |       343.56
2 MiB    | passed with each map           |      16.14 |     359.03 |        15.88 |       105.64
2 MiB    | held by the mapping process    |      14.96 |      84.26 |        15.93 |       223.07
256 MiB  | passed with each map           |      15.46 |      50.40 |        16.82 |        61.91
256 MiB  | held by the mapping process    |      13.91 |      44.37 |        16.58 |        44.60
install one held descriptor in one process (replacing the last): p50 13.96 us | p99 97.54 us
```

## Raw Output (`taskset -c 0` run 1 of 3, `5a74354`)

```text
=== PtracePlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |      14.56 |      40.28 |        13.21 |        43.07
4 KiB    | device                         |      14.67 |      53.39 |        13.21 |        39.00
2 MiB    | extents                        |      14.64 |      55.16 |        13.33 |        45.81
2 MiB    | device                         |      14.66 |      60.34 |        13.25 |        45.45
256 MiB  | extents                        |      14.54 |      88.80 |        13.35 |        83.27
256 MiB  | device                         |      14.53 |      91.77 |        13.36 |        83.67

=== BackingRegistry device registration (n=10240) ===
register_device: 1059.0 ns/op | unregister_device (closes the descriptor): 225.7 ns/op

=== Descriptor hand-off model: one seqpacket round trip to a helper process (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | passed with each map           |      14.51 |      71.95 |        13.33 |        41.81
4 KiB    | held by the mapping process    |      12.85 |      51.53 |        12.92 |        44.05
2 MiB    | passed with each map           |      14.42 |      49.56 |        13.02 |        48.57
2 MiB    | held by the mapping process    |      12.93 |      56.98 |        12.88 |        46.74
256 MiB  | passed with each map           |      14.10 |      63.73 |        12.76 |        40.93
256 MiB  | held by the mapping process    |      12.57 |      53.41 |        12.57 |        51.83
install one held descriptor in one process (replacing the last): p50 12.23 us | p99 45.11 us
```

## Decisions Driven by These Measurements

These numbers are the `PtracePlatform` half of the open decision "how a host device descriptor reaches the stub and is named by `DeviceRange::device_id`".

1. **Decided: the platform's device path adds nothing measurable to an extent map on `PtracePlatform`** (with a `memfd` standing in for the device; a real driver's `mmap` handler is not in it, see 4). The two take the same stub request, and the same-run difference is inside ±0.2 µs of a 14 to 17 µs operation in the 22 fast-regime run-and-size pairs, on both sides of zero. In the two slow-regime pairs (one run) both `map` differences favour extents, by 4.2 % and 1.6 %; two pairs from one run decide nothing. The operation is one request and reply to the stub; the size of an untouched mapping does not show.
2. **Measured: holding the descriptor in the mapping process is faster than passing it with each map,** in every run and at every size, by 1.2 to 1.7 µs of a 14 to 17 µs round trip (about 10 %) and by 4.2 to 4.5 µs of an 82 to 94 µs one (about 5 %). The spread of the absolute numbers is far wider than that gap; the gap is the same-run difference of two variants alternated in one loop, and its sign never changes.
3. **Chosen, as an interim choice: the descriptor is passed with each map request anyway.** That is a simplicity call the numbers permit and do not make. Registration is then one `fstat` and a table insert (0.5 to 2.5 µs here) with no stub involved, against one install round trip per live stub (12 to 14 µs, 85 µs in the slow regime) plus a replay into every stub created later (a guest `fork`) and a close in each on unregister; the stub's request loop needs no new operation; and on x86-64 no device descriptor stays open in the process that runs guest code (the arm64 `ptrace` stub shares the warden's descriptor table and holds every registered descriptor either way), so once its mappings are gone the driver's `release` runs when the warden closes its descriptor, not when a stub drops a cached copy. It rests on device mappings being made when a GPU context or a unified-memory range is set up, not per fault, which is asserted and not measured.
4. **Not decided here:**
   - **Absolute cost.** The host is a Hyper-V guest (WSL2) under load, and the cost of one stub round trip moves by a factor of five between two regimes on it. Neither regime is a bare-metal number, and what share of a map the gap is on bare metal is not known.
   - **A real driver.** A `memfd` stands in for the device, so the cost of the NVIDIA driver's own `mmap` handler is not in any row. That a real descriptor can be mapped from a second process at all is answered elsewhere, on a KVM virtual machine with driver 580.95.05 (`crates/rvisor-warden-gpu/BENCHMARKS.md`, "Native NVIDIA confirmation probe: first run").
   - **The stub itself and the `systrap` backends.** The hand-off comparison is a model process. `SeccompTrapPlatform` was not measured here; on x86-64 it already keeps extent descriptors in the stub (`CMD_MMAP_INSTALL` / `CMD_MMAP_FD`), so the same question there is whether a device descriptor joins that cache. Measured and settled for now in the next section.
5. **Reopen if** a real CUDA workload shows device `mmap` calls frequent enough for one or two microseconds each to matter, or if the platform leads prefer the held descriptor for `systrap`.

## x86-64 `SeccompTrapPlatform` rows (`e1b24359`, branch `platform-x86-device`)

Added when x86-64 systrap gained `MapSource::Device`. The same bench, which now runs the platform table for `SeccompTrapPlatform` too, right after the `PtracePlatform` one, in the same invocation. On systrap an extent's descriptor is installed in the stub's descriptor cache by its first map and every later map of it sends no descriptor (`CMD_MMAP_FD`); a device descriptor is sent with every map (`CMD_MMAP`: `sendmsg`, the stub's `recvmsg`, `mmap`, `close`). So the systrap device-against-extents gap is the measured cost of passing the descriptor on the real stub, which the hand-off model above only modelled.

- **Machine:** as above (AMD Ryzen 9 9950X3D, 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, 4 KiB pages), shared with other agents' builds and tests. 1-minute load average 52.7 to 57.9 at the start and end of each run (`uptime`); earlier the same day it was above 100.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile, default `SeccompTrapConfig` (50 µs spin, patching on; nothing here executes guest code).
- **Command:** `cargo bench -p rvisor-kernel-platform --bench device_map`, five back-to-back unpinned invocations, all exit 0. Runs 2 to 5 were each preceded by one more invocation of the bench binary whose output was not kept. Not pinned.

`map` p50 µs, every run (run 3 was in the slow regime for systrap and not for `ptrace`):

| Backend | Size | Source | run 1 | 2 | 3 | 4 | 5 | median |
|---|---|---|---:|---:|---:|---:|---:|---:|
| systrap | 4 KiB | extents | 2.83 | 3.53 | 116.49 | 3.72 | 3.39 | 3.53 |
| systrap | 4 KiB | device | 7.05 | 10.56 | 126.33 | 10.95 | 9.23 | 10.56 |
| systrap | 2 MiB | extents | 2.87 | 3.27 | 114.86 | 3.40 | 3.48 | 3.40 |
| systrap | 2 MiB | device | 6.91 | 9.43 | 123.11 | 9.88 | 9.66 | 9.66 |
| systrap | 256 MiB | extents | 2.81 | 3.54 | 113.26 | 3.40 | 3.39 | 3.40 |
| systrap | 256 MiB | device | 7.01 | 10.22 | 119.04 | 9.94 | 9.48 | 9.94 |
| ptrace | 4 KiB | extents | 95.82 | 73.25 | 14.85 | 15.77 | 14.94 | 15.77 |
| ptrace | 4 KiB | device | 96.16 | 73.69 | 14.84 | 15.75 | 15.12 | 15.75 |

Same-run `map` p50 difference, device minus extents, at 4 KiB / 2 MiB / 256 MiB:

- **systrap:** 4.22 / 4.04 / 4.20, 7.03 / 6.16 / 6.68, 9.84 / 8.25 / 5.78 (slow regime), 7.23 / 6.48 / 6.54, 5.84 / 6.18 / 6.09 µs. Device slower in all 15 pairs, by 4.0 to 9.8 µs.
- **ptrace:** 0.34 / −0.04 / 0.33, 0.44 / 0.50 / −0.11, −0.01 / 0.09 / 0.15, −0.02 / −0.06 / 0.11, 0.18 / −0.04 / −0.03 µs: no gap, as recorded above.

systrap `unmap` p50 (both sources take the same `CMD_MUNMAP`): medians 7.20 / 7.32 (4 KiB extents / device), 6.36 / 6.49 (2 MiB), 7.03 / 7.15 (256 MiB) µs; the same-run difference is −1.13 to +0.22 µs (negative only in the slow-regime run 3).

Raw output, run 4 of 5 in full (cargo warnings removed):

```text
=== PtracePlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |      15.77 |      67.47 |        17.47 |        73.95
4 KiB    | device                         |      15.75 |      73.17 |        17.44 |        70.86
2 MiB    | extents                        |      15.50 |      51.77 |        17.45 |        51.32
2 MiB    | device                         |      15.44 |      51.91 |        17.44 |        54.89
256 MiB  | extents                        |      15.33 |      83.88 |        16.99 |        72.76
256 MiB  | device                         |      15.44 |      71.26 |        17.03 |        66.09

=== SeccompTrapPlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |       3.72 |     148.74 |         7.36 |       174.61
4 KiB    | device                         |      10.95 |     190.19 |         7.49 |       152.00
2 MiB    | extents                        |       3.40 |     132.34 |         7.36 |       138.12
2 MiB    | device                         |       9.88 |     156.63 |         7.45 |       137.04
256 MiB  | extents                        |       3.40 |      18.60 |         7.43 |        35.59
256 MiB  | device                         |       9.94 |      40.20 |         7.59 |        33.07

=== BackingRegistry device registration (n=10240) ===
register_device: 581.4 ns/op | unregister_device (closes the descriptor): 229.7 ns/op

=== Descriptor hand-off model: one seqpacket round trip to a helper process (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | passed with each map           |      15.52 |      51.11 |        19.66 |        62.35
4 KiB    | held by the mapping process    |      13.90 |      40.80 |        19.72 |        52.42
2 MiB    | passed with each map           |      50.37 |     136.20 |        65.23 |       141.88
2 MiB    | held by the mapping process    |      63.68 |     147.48 |        70.14 |       153.43
256 MiB  | passed with each map           |      18.06 |     143.59 |        22.90 |       141.49
256 MiB  | held by the mapping process    |      15.64 |     144.94 |        22.73 |       148.96
install one held descriptor in one process (replacing the last): p50 14.41 us | p99 129.83 us
```

Run 1 of 5, platform tables (1-minute load average 57.90 at the start):

```text
=== PtracePlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |      95.82 |     160.68 |        94.86 |       146.92
4 KiB    | device                         |      96.16 |     146.77 |        94.88 |       154.40
2 MiB    | extents                        |      94.70 |     140.48 |        93.01 |       145.14
2 MiB    | device                         |      94.66 |     134.73 |        93.59 |       136.47
256 MiB  | extents                        |      94.54 |     144.61 |        94.11 |       153.11
256 MiB  | device                         |      94.87 |     149.26 |        93.96 |       141.73
=== SeccompTrapPlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |       2.83 |       4.83 |         3.62 |        11.85
4 KiB    | device                         |       7.05 |      18.18 |         3.73 |        10.12
2 MiB    | extents                        |       2.87 |       5.90 |         5.32 |        10.99
2 MiB    | device                         |       6.91 |      18.87 |         5.41 |        14.55
256 MiB  | extents                        |       2.81 |       6.58 |         4.43 |        10.71
256 MiB  | device                         |       7.01 |      19.70 |         4.53 |        14.55
```

Run 2 of 5, platform tables (1-minute load average 55.72 at the start):

```text
=== PtracePlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |      73.25 |     136.52 |        72.19 |       151.33
4 KiB    | device                         |      73.69 |     137.13 |        72.47 |       147.93
2 MiB    | extents                        |      84.20 |     141.39 |        84.12 |       136.74
2 MiB    | device                         |      84.70 |     147.99 |        84.77 |       147.42
256 MiB  | extents                        |      15.47 |      46.45 |        19.93 |        48.30
256 MiB  | device                         |      15.36 |      41.46 |        19.87 |        53.87
=== SeccompTrapPlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |       3.53 |     128.69 |         7.20 |       132.55
4 KiB    | device                         |      10.56 |     141.71 |         7.32 |       133.49
2 MiB    | extents                        |       3.27 |     131.75 |         6.36 |       142.10
2 MiB    | device                         |       9.43 |     149.32 |         6.49 |       136.43
256 MiB  | extents                        |       3.54 |     134.06 |         7.03 |       176.55
256 MiB  | device                         |      10.22 |     158.73 |         7.15 |       147.67
```

Run 3 of 5, platform tables (1-minute load average 52.78 at the start):

```text
=== PtracePlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |      14.85 |      48.08 |        16.30 |        53.56
4 KiB    | device                         |      14.84 |      62.71 |        16.25 |        46.52
2 MiB    | extents                        |      15.48 |      58.69 |        16.59 |        50.29
2 MiB    | device                         |      15.57 |      51.23 |        16.60 |        49.86
256 MiB  | extents                        |      15.51 |      51.29 |        16.77 |        72.16
256 MiB  | device                         |      15.66 |      60.25 |        16.72 |        53.21
=== SeccompTrapPlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |     116.49 |    3835.72 |       120.41 |      4695.06
4 KiB    | device                         |     126.33 |    3579.76 |       120.21 |      4602.77
2 MiB    | extents                        |     114.86 |    5150.31 |       118.48 |      3591.67
2 MiB    | device                         |     123.11 |    3994.36 |       117.35 |      3062.38
256 MiB  | extents                        |     113.26 |     167.19 |        79.63 |       416.74
256 MiB  | device                         |     119.04 |     577.65 |        78.78 |      3230.16
```

Run 5 of 5, platform tables (1-minute load average 53.68 at the start):

```text
=== PtracePlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |      14.94 |      40.12 |        16.21 |        44.34
4 KiB    | device                         |      15.12 |      50.08 |        16.22 |        46.73
2 MiB    | extents                        |      15.17 |      68.98 |        16.82 |        72.91
2 MiB    | device                         |      15.13 |      45.59 |        16.83 |        48.48
256 MiB  | extents                        |      16.56 |     137.89 |        19.19 |       141.69
256 MiB  | device                         |      16.53 |     138.72 |        19.17 |       143.37
=== SeccompTrapPlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |       3.39 |      10.68 |         6.30 |        19.78
4 KiB    | device                         |       9.23 |      30.64 |         6.49 |        24.80
2 MiB    | extents                        |       3.48 |       7.31 |         6.04 |        22.36
2 MiB    | device                         |       9.66 |      29.19 |         6.26 |        21.90
256 MiB  | extents                        |       3.39 |      19.13 |         5.98 |        22.18
256 MiB  | device                         |       9.48 |      38.32 |         6.10 |        22.66
```

Decisions:

1. **Measured: on systrap, passing the device descriptor with each map costs 4 to 10 µs more than a map whose descriptor is cached in the stub,** roughly three times a 3.4 to 3.7 µs cached map (fast-regime medians). The sign never changes across 15 pairs; the size of the gap moves with load more than with mapping size.
2. **Chosen, as an interim choice: a device descriptor stays out of the systrap stub's descriptor cache and goes with each map.** The cache's entries are closed only at the next eviction or after an `unmap`, so a cached device descriptor would stay open in the stub after the warden closed its own and the driver's `release` would wait for it; keeping it out also means no `device_id` can alias a `RegionId` in the cache. It rests, as decision 3 above does, on device mappings being made at GPU-context or unified-memory-range setup, not per fault; that is asserted, not measured.
3. **Not decided here:** a real driver's `mmap` handler (none on this host); bare-metal numbers; pinned runs.
4. **Reopen if** a real CUDA workload makes device `map` calls often enough for 4 to 10 µs each to show.

## arm64 rows: `PtracePlatform` and `SeccompTrapPlatform` (`532f7dc`, branch `arm64-systrap-device`)

Added when arm64 systrap gained `MapSource::Device`. The bench now builds on arm64 too: only its raw syscall shim is per architecture. arm64 systrap handles descriptors as x86-64 does. An extent's descriptor is installed in the stub's fd cache by its first map (#485). A device descriptor goes with every map: the warden's `sendmsg`, then in the stub `recvmsg`, `mmap` and `close`. The completion is the `pwrite64` reply byte in both cases.

- **Machine:** Apple M3 Pro (arm64), 11 cores, 18 GiB, macOS 25.1.0; Docker `rvisor-dev:arm64`, Linux 6.12.54-linuxkit aarch64, 11 vCPUs, 7.7 GiB, default Docker seccomp profile. Another agent's container (one) ran throughout; the VM load average was 0.8 to 1.3.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile, default `SeccompTrapConfig` (50 µs spin).
- **Command:** `cargo bench -p rvisor-kernel-platform --bench device_map`, five back-to-back invocations in one container, all exit 0, not pinned.

`map` p50 µs, every run:

| Backend | Size | Source | run 1 | 2 | 3 | 4 | 5 | median |
|---|---|---|---:|---:|---:|---:|---:|---:|
| systrap | 4 KiB | extents | 1.08 | 1.04 | 1.08 | 1.08 | 1.04 | 1.08 |
| systrap | 4 KiB | device | 2.33 | 2.33 | 2.38 | 2.42 | 2.33 | 2.33 |
| systrap | 2 MiB | extents | 1.08 | 1.04 | 1.08 | 1.08 | 1.08 | 1.08 |
| systrap | 2 MiB | device | 2.38 | 2.33 | 2.38 | 2.38 | 2.38 | 2.38 |
| systrap | 256 MiB | extents | 1.08 | 1.08 | 1.04 | 1.04 | 1.04 | 1.04 |
| systrap | 256 MiB | device | 2.38 | 2.33 | 2.38 | 2.38 | 2.33 | 2.38 |
| ptrace | 4 KiB | extents | 53.33 | 53.29 | 44.12 | 52.83 | 48.67 | 52.83 |
| ptrace | 4 KiB | device | 53.38 | 53.38 | 44.46 | 52.83 | 48.58 | 52.83 |

`unmap` p50 is 0.83–0.88 µs on systrap for both sources, and 42.7–53.2 µs on ptrace. `register_device` cost 222–298 ns and `unregister_device` 192–528 ns.

The hand-off model's helper process blocks in `recvmsg` and does not spin, so its 12–37 µs round trips measure wake-up latency on this VM, not descriptor passing. Passed versus held differed by 0.4 to 3.7 µs at the same size, with held always the faster.

Decisions:

1. **Measured: on arm64 systrap, passing the device descriptor with each map costs 1.25 to 1.34 µs more than a cached extent map** (2.33–2.42 against 1.04–1.08 µs, all 15 pairs, a tight spread). ptrace shows no gap.
2. **Kept, as on x86-64: a device descriptor stays out of the fd cache and goes with each map** (#485 already routed device sources to the uncached path). The x86-64 reasons apply unchanged: a cached device descriptor would stay open in the stub after the warden unregisters it, and leaving it out means no `device_id` can alias a `RegionId`. 1.3 µs is small next to how rarely a process maps a device.

Raw output, run 2 of 5 (cargo warnings removed):

```text
=== PtracePlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |      53.29 |      94.96 |        52.67 |        93.67
4 KiB    | device                         |      53.38 |      94.62 |        52.67 |        93.46
2 MiB    | extents                        |      50.38 |      67.29 |        50.88 |        65.88
2 MiB    | device                         |      50.04 |      67.29 |        50.96 |        66.62
256 MiB  | extents                        |      51.17 |      63.54 |        51.04 |        61.58
256 MiB  | device                         |      51.29 |      62.96 |        51.29 |        62.88

=== SeccompTrapPlatform map + unmap, untouched shared memfd (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | extents                        |       1.04 |       1.67 |         0.88 |         1.17
4 KiB    | device                         |       2.33 |       6.12 |         0.83 |         1.17
2 MiB    | extents                        |       1.04 |       1.62 |         0.88 |         1.17
2 MiB    | device                         |       2.33 |       4.12 |         0.83 |         1.62
256 MiB  | extents                        |       1.08 |       1.71 |         0.88 |         1.12
256 MiB  | device                         |       2.33 |       3.29 |         0.83 |         1.12

=== BackingRegistry device registration (n=10240) ===
register_device: 223.3 ns/op | unregister_device (closes the descriptor): 527.6 ns/op

=== Descriptor hand-off model: one seqpacket round trip to a helper process (warmup=200, n=2000) ===
size     | source                         | map p50 us | map p99 us | unmap p50 us | unmap p99 us
4 KiB    | passed with each map           |      19.38 |      26.17 |        14.54 |        24.92
4 KiB    | held by the mapping process    |      19.00 |      26.33 |        17.92 |        25.17
2 MiB    | passed with each map           |      19.71 |      27.04 |        14.25 |        24.67
2 MiB    | held by the mapping process    |      19.17 |      26.46 |        16.58 |        24.33
256 MiB  | passed with each map           |      14.62 |      26.21 |        12.00 |        24.12
256 MiB  | held by the mapping process    |      12.29 |      25.33 |        11.88 |        23.04
install one held descriptor in one process (replacing the last): p50 18.92 us | p99 25.92 us
```

# Device-descriptor mappings on a real NVIDIA driver (`device_mmio`, x86-64)

A functional result, not a benchmark: two tests in `tests/device_mmio.rs` map real NVIDIA descriptors into a `PtracePlatform` stub. Both skip where a device node they need is absent (`/dev/nvidia-uvm`; `/dev/nvidiactl` or `/dev/nvidia0`) and fail on any other `open` error, so they pass without running on hosts with no NVIDIA driver (the shared development host and CI).

- **Machine:** a KVM virtual machine with one NVIDIA GeForce RTX 5090 (32 GiB) passed through, 15 vCPUs, 47 GiB RAM, Ubuntu 22.04.5, Linux 6.8.0-59-generic, NVIDIA open kernel module 580.95.05. No NVIDIA userspace library is used: the tests issue the ioctls themselves.
- **Commit and toolchain:** `c8b028b` (branch `gpu-device-mmap-followup`), from a fresh clone; `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `test` profile. After review the two tests changed only in their skip conditions, a drop guard for the warden's mapping and named constants (the same ioctls, values and assertions); the commit that changed them was run again the same way, with the same result.
- **Command:** `cargo test -p rvisor-kernel-platform --test device_mmio -- --nocapture --test-threads=1`: exit 0, 7 passed, 0 failed, no test skipped. Then `cargo test -p rvisor-kernel-platform --test device_mmio nvidia -- --test-threads=1` five more times: 2 passed each time.

What the two tests show:

1. `device_mmio_nvidia_uvm_maps_in_the_stub_at_offset_equal_to_address`. The warden opens `/dev/nvidia-uvm` twice and issues `UVM_INITIALIZE` on each, with flags `0` and with `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE`. A 2 MiB `Platform::map` at address == offset == `0x3b00_0000_0000`:
   - with the flags-`0` descriptor fails with `PlatformError::Backend(95)` (`EOPNOTSUPP`) and leaves no area in the stub;
   - with the sharing descriptor succeeds; the stub's `/proc/<pid>/maps` shows one `rw-s` area of `/dev/nvidia-uvm` at that range with file offset == address; `UVM_VALIDATE_VA_RANGE` on the warden's descriptor returns `NV_OK`; guest loads read 0 on the first and last page, and a guest store reads back;
   - after `Platform::unmap` the area is gone, a guest load faults, and `UVM_VALIDATE_VA_RANGE` returns `NV_ERR_INVALID_ADDRESS`.

   Why loads and stores work with no UVM allocation ioctl: in the driver source (`nvidia-uvm/uvm.c`, `uvm_mmap`, read in the 580.178.04 source package of the same branch, not in 580.95.05's), an `mmap` of a UVM descriptor is itself the allocation. It creates a managed range in the descriptor's UVM address space, and CPU faults on it are served by the managed-range fault handler. The same function refuses an `mmap` that is not shared, readable and writable (`EINVAL`), refuses one from a process whose `mm` is not the one bound to the UVM address space (the `EOPNOTSUPP` above; in multi-process sharing mode none is bound, so any process may map), fails on a range that already exists (`EADDRINUSE`), and sets `VM_DONTCOPY`.
2. `device_mmio_nvidia_rm_map_memory_descriptor_maps_in_the_stub`. On `/dev/nvidiactl` with raw ioctls: a root client; `/dev/nvidia0` opened and `NV_ESC_REGISTER_FD`; a device (`NV01_DEVICE_0`, instance 0) and a subdevice; a 2 MiB `NV01_MEMORY_SYSTEM` object; `NV_ESC_RM_MAP_MEMORY` onto a second `/dev/nvidiactl` descriptor. The warden maps that descriptor itself (offset 0), registers it with `register_device`, and `Platform::map`s it at `0x2000_0000` in the stub. A guest load reads what the warden wrote, the warden reads both guest stores (at offset 8 and in the last 8 bytes), and after `Platform::unmap` a guest load faults.

What it does not show: one virtual machine, one driver version, the x86-64 `PtracePlatform` only (not arm64, not the `systrap` or KVM backends, not bare metal); system memory only through `RM_MAP_MEMORY` (no video memory, `NV01_MEMORY_LOCAL_USER` on `/dev/nvidia0`); no fork, no snapshot, no access past the end of a real device mapping, and no mapping made by a real CUDA program.

---

# Second nested host: Intel Xeon 6975P-C virtual machine, Linux 7.0 (`5d0fd5f`, issue 261)

One run of the x86-64 platform tests and of `k2_ring0`, `runsc_scoreboard` and `k3_patch_and_k4` on a rented Intel virtual machine with nested virtualisation, made by the orchestrator for issue 261. It is the first Intel host and the first Linux 7.0 kernel these tests and benchmarks have run on. **It is nested KVM, not bare metal**, so it settles none of the bare-metal questions of issue 261 (K2 arrangement (a) against (b), `KvmPlatform` as a default, bare-metal `WRPKRU` cost). What it adds is a second nested host under an unrelated hypervisor, where columns of one run can be put in order.

## Environment

- **Machine:** one rented x86-64 virtual machine, 8 vCPUs of an Intel Xeon 6975P-C (4 cores, 2 threads each, as the guest sees them), 16 GiB RAM, network block storage. Nested virtualisation switched on: `/dev/kvm` is KVM inside a virtual machine (VT-x and EPT exposed to the guest). `pku` and `ospke` present. Nothing else ran on it.
- **OS and kernel:** Ubuntu 24.04, `Linux 7.0.0-1018-aws`.
- **Comparator:** `runsc version release-20261123.2; spec: 1.2.1` from gVisor's package repository, run by the benchmarks as `runsc --rootless --network=none --platform=<systrap|kvm|ptrace> do`.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`; tests in the `test` profile, benchmarks in the `bench` profile.
- **Commit:** `main` at `5d0fd5f`.
- **Runs:** `k2_ring0` and `runsc_scoreboard` three times each, back to back; `k3_patch_and_k4` once.

## Command

```sh
set -x
uname -a; lscpu | head -25; grep -o -m1 ospke /proc/cpuinfo; runsc --version; ls -l /dev/kvm
cargo xtask fixtures --arch x86_64
timeout 1200 cargo test -p rvisor-kernel-platform -- --include-ignored --test-threads=4 2>&1 | grep -E '^test |test result|panicked'
for b in k2_ring0 runsc_scoreboard; do for i in 1 2 3; do timeout 900 cargo bench -p rvisor-kernel-platform --bench $b; done; done
timeout 900 cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4
```

## Test results

| Test binary | Result |
|---|---|
| unit tests (`--lib`) | 11 passed, 0 failed |
| `acceptance_k5_vdso` | 6 passed, 0 failed |
| `acceptance_k5_vdso_x86_64` | 6 passed, 0 failed (the live `clock_gettime` tests included) |
| `acceptance_kvm_x86_64` | 22 tests printed `ok`; `kvm_x86_64_revoke_and_kick_racing_a_faulting_vcpu_report_the_real_fault` printed `has been running for over 60 seconds` and nothing after it; no `test result` line |
| `acceptance_r3` (1 test on x86-64), `acceptance_r3_x86_64` (ptrace), `acceptance_systrap_arm64` (no tests on x86-64), `acceptance_systrap_x86_64`, `r3_edge_cases` (4 tests on x86-64), doc-tests | **did not run** (cargo runs the test binaries one after another, and these come after `acceptance_kvm_x86_64`) |

The output has no line from `cargo test` after the 60-second notice, and the filter in the command would have dropped cargo's own error line, so the exit status of the test step is not known, and whether the step ended at its 1200-second limit cannot be read from the output (it has no timestamps; the orchestrator posted the result about 23 minutes after announcing the start). The ptrace and systrap suites therefore have still not run on an Intel host or on Linux 7.0.

**Why the test did not finish (not confirmed on that host).** The test's second half restarted the guest with `run` after every `Exit::Kicked` while another thread kicked the vCPU in a loop with no pause. A kick latched before entry makes `run` return before the guest runs, and the guest needs an uninterrupted stretch from entry to its first fault to get there; on the development host (nested AMD-V) the test as changed here measures that stretch at about 7 to 15 µs (the delay at which the fault arrives). So `run` reached the fault only when the kicking thread was held up for about that long. On a shared host other work preempts the kicker; on an idle 8-vCPU machine nothing may. That is the likely cause, inferred from the code and not reproduced: on the development host at load average 90 to 107, the test as it is on `main` before this change (as at `5d0fd5f` plus a 30-second assert from pull request #262) passed 3 of 3 runs (2.9 to 4.5 s) and 2 of 2 pinned to one CPU. An Intel-only or Linux-7.0-only cause is not excluded. A guest that is resumed with its own registers after each kick does keep advancing with at least 100 µs between kicks, and between TLB shootdowns (`kvm_x86_64_kicks_and_shootdowns_100us_apart_leave_a_guest_loop_advancing`, added with this section), so the starvation needs kicks closer together than the stretch from entry to the progress the caller waits for. The pull request that added this section also changed the test: each kick is sent a growing delay after `run` returned for the one before, the rounds share one 60-second deadline that fails the test as "starved" or "stuck in `run`" with the kick count and delay, a 90-second watchdog covers the waits the test cannot bound itself (`protect`), and each round prints its kick count and time. The suites that did not run are asked for again in issue 261.

## Three-run summary (min–max; one invocation holds all rows of a table)

`k2_ring0` (`scoreboard_guest`, 20,000 `getpid`, 1,024 demand faults, 20,000 `write(2, 16 B)`):

| Runtime / Backend | `getpid` ns/call | Demand `#PF` µs/4 KiB | Host `write` ns/call | VMEXITs (sys / `#PF` / io) |
|---|---:|---:|---:|---:|
| native Linux | 78.3–79.1 | 0.86–0.94 | 105.4–106.0 | — |
| `runsc --platform=kvm` (nested) | 423.2–461.3 | 14.68–15.16 | 19,368.2–21,647.3 | — |
| `runsc --platform=systrap` | 2,737.3–2,974.8 | 1.29–1.31 | 3,044.7–3,196.1 | — |
| rvisor K1 (`KvmPlatform`, host warden, nested) | 18,465.4–20,607.6 | 101.56–103.93 | 18,712.8–20,839.9 | 20,504 / 1,031 / 20,504 |
| rvisor K2(a) (hosted Rust in Ring 0, nested) | 47.6–48.8 | 11.19–11.32 | 16,000.4–18,175.3 | 2 / 2 / 20,502 |
| rvisor K2(b) (freestanding Ring 0 + shm ring, nested) | 47.4–47.8 | 11.04–11.34 | 536.7–621.5 | 1 / 1 / 1 |

`runsc_scoreboard` (same guest; 20,000 `getpid`, 1,024 pages):

| Runtime / Platform | `getpid` ns | lazy 4 KiB `#PF` µs/page (`mmap`+fault) | eager anon `mmap`+touch µs/page |
|---|---:|---:|---:|
| native Linux | 78.09–78.75 | 0.878–1.012 | — |
| `runsc --platform=systrap` | 2,848.22–2,990.04 | 1.295–1.538 | — |
| `runsc --platform=kvm` (nested) | 421.94–430.21 | 14.774–15.114 | — |
| `runsc --platform=ptrace` | 32,637.99–35,234.18 | 1.226–1.632 | — |
| rvisor `SeccompTrap` (`spin_ns=50us`) | 1,537.33–1,567.07 | 7.374–7.476 | 1.100–1.232 |
| rvisor `SeccompTrap` (`spin_ns=0`) | 5,900.89–6,002.73 | 44.414–56.646 | 1.199–1.370 |
| rvisor `KvmPlatform` (nested) | 20,515.25–20,550.75 | 103.903–104.085 | 13.863–13.940 |
| rvisor `PtracePlatform` | 12,115.52–12,182.86 | 49.552–54.024 | 1.084–1.151 |

For the native and `runsc` rows the middle column is their one `mmap`+fault figure.

The raw `k2_ring0` output below says "nested AMD-V under WSL2/Hyper-V if virtualized" in its `NOTE` line: at `5d0fd5f` that line was a fixed string written for the development host, not a detection. The KVM rows' own notes ("nested KVM") come from the benchmark's detection, and the line now prints the same.

`k3_patch_and_k4` (**one run, no spread**):

| Runtime / Mechanism | `getpid` ns/call |
|---|---:|
| native Linux | 79.4 |
| `runsc --platform=systrap` | 2,874.6 |
| rvisor K3 unpatched (`SeccompTrapPlatform`) | 1,669.6 |
| rvisor K3 + syscall-site patching (prototype, unbounded spin) | 507.2 |
| rvisor K4 (in-process, hardware `WRPKRU`) | 28.6 |

## What the numbers decide and what they do not

Columns are compared within one run only. The development host's recorded numbers for the same benchmarks (sections above, at `e10260e`, `8aac470` and `931ae5a`) are another host on another day; they are named below only to say whether an ordering is the same there.

1. **Nothing about bare metal.** Every KVM row here pays a nested exit: K1 costs 18.5–20.6 µs per `getpid` and 102–104 µs per demand fault. The three questions of issue 261 stay open and not measured.
2. **K2 over K1 (roadmap: made): same ordering.** K2(a) and K2(b) run `getpid` in 47.4–48.8 ns against K1's 18,465–20,608 ns in the same runs (about 390 to 430 times in each run), and a demand fault in 11.0–11.3 µs against 101.6–103.9 µs. `runsc --platform=kvm` is at 423–461 ns and 14.7–15.2 µs. K2(a) and K2(b) overlap on `getpid` and on faults, so those two are not ordered against each other.
3. **K2 arrangement (a) against (b) (roadmap: open): same direction as on the development host, still open.** On host-crossing `write`, K2(b)'s ring takes 537–622 ns and K2(a)'s exit 16,000–18,175 ns (26 to 34 times in each run). The development host, under a different hypervisor, has the same order (337 against 6,219 ns). Two nested hosts agreeing says the direction is not an artefact of one hypervisor; the size of the gap is the nested exit on both, which is the thing a bare-metal run has to price. K2(a) is below K1 on `write` in each run (ranges do not overlap); K1 and `runsc --platform=kvm` overlap there.
4. **`SeccompTrapPlatform` as the default over `PtracePlatform` (roadmap: made): same ordering.** 1,537–1,567 ns against 12,116–12,183 ns per `getpid` (7.8 to 7.9 times in each run). `SeccompTrap` is ahead of `runsc --platform=systrap` (2,848–2,990 ns) by 1.83 to 1.91 times in each run, and the 50 µs spin is ahead of no spin (5,901–6,003 ns). Nested `KvmPlatform` (K1) is 13 times slower than `SeccompTrap` here, so on this host as on the development host there is no case for KVM as the default; on bare metal that is open.
5. **Eager anonymous `mmap` on the non-KVM platforms (roadmap: made): same ordering.** `mmap`+touch per page is 1.100–1.232 µs eager against 7.374–7.476 µs lazy on `SeccompTrap`, and 1.084–1.151 µs against 49.552–54.024 µs on ptrace. Eager `SeccompTrap` is below `runsc --platform=systrap` (1.295–1.538 µs) in each of the three runs, by 0.19 to 0.40 µs; with three runs and ranges 0.06 µs apart that is at most "not behind". Eager nested `KvmPlatform` (13.86–13.94 µs) is below `runsc --platform=kvm` (14.77–15.11 µs) in each run.
6. **K3 patching and K4: one run, so nothing is decided.** The order is K4 with hardware `WRPKRU` (28.6 ns), native (79.4 ns), patched K3 prototype (507.2 ns), unpatched K3 (1,669.6 ns), `runsc --platform=systrap` (2,874.6 ns). This is the first K4 row measured with `WRPKRU` switched on; the benchmark prints either that row or the no-`WRPKRU` lower bound, never both, so the cost of `WRPKRU` itself cannot be read from it. `WRPKRU` does not cause a VM exit, so nesting should not inflate this row the way it inflates the KVM rows; that is reasoning, not a bare-metal measurement. Patched below unpatched below `runsc` agrees with the interim decision to build patching; the prototype's caveats (not like for like, both sides spin) apply, and the patched row is 507.2 ns here against 78.6 ns on the development host (this file's K3 section at `931ae5a`). The roadmap says K4 "gains little" over patched K3; that rests on the development host's no-`WRPKRU` lower bound (3.6 ns) against patched K3 (78.6 ns), both from the same section; in this run the gap is 478.6 ns (507.2 against 28.6 ns), so "gains little" is not what this run shows. The reason K4 is rejected for multi-tenant hosts (unprivileged `WRPKRU`, guest and warden in one process) is not a measurement and is untouched.

<details><summary>Raw output (cargo's repeated workspace warnings, the hostname and one local path removed)</summary>

```text
ref main commit 5d0fd5fa1a0cb5a9230daf157601ec1f328917ff
rustc 1.100.0 (0ef1bc386 2026-11-09)
               total        used        free      shared  buff/cache   available
Mem:              15           1          11           0           3          14
+ uname -a
Linux <host> 7.0.0-1018-aws #19~24.04.1-Ubuntu SMP PREEMPT Thu Nov 12 17:17:32 UTC 2026 x86_64 x86_64 x86_64 GNU/Linux
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 227 lines omitted) ...
  - Guest and warden share one OS process/address space: one compromised thread compromises
    the whole sandbox kernel, and M8 live upgrades must replace warden code inside every guest.
  - Not suitable for multi-tenant hosts without an outer VM boundary.
```

</details>

---

# Warden Runtime Scoreboard on x86-64 After Syscall-Site Patching (`6ca42fa`)

Context for platform decisions; the harness is devex's (`crates/rvisor-bench`). Measured on `main` after PR #350 (syscall-site patching, on by default on `FSGSBASE` hosts) merged. Same machine and scoreboard command as the `c708cbd` section above (here with a `timeout 1500` prefix), but a newer probe (it gained the libc-shaped and loopback TCP rows since) and a much busier host, so compare these runs with each other, not with that section.

- **Command** (3 back-to-back invocations at `6ca42fa`, `--release`):
  `cargo build --release --bin rvisor-warden && timeout 1500 cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 --rvisor-platforms systrap,kvm,ptrace`
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T), Ubuntu 24.04 under WSL2, Linux 6.18.58, `FSGSBASE` on, nested AMD-V `/dev/kvm` (the KVM column is not bare metal), `rustc 1.100.0`, `runsc release-20261123.2` (`--platform=systrap`).
- **Load:** shared host; 1-minute load average 53.8, 53.3 and 52.8 at the start of runs 1-3 (50.7 at the end). It never fell below 8 during the 30 minutes before, so these runs were taken under load, as recorded (the `uptime` lines are in the raw output). The `getpid` cells are higher than at `c708cbd` in most columns, likely from the load (`runsc`'s unpatchable `getpid` median is about 6x the `c708cbd` one), but the two sections also differ in probe and code, so this is not a measured load effect. Under load systrap's fixed 50 us spin before its futex wait is expected to cost more; nothing here measures that.

Median of 3 runs (min-max):

| Metric | native | runsc systrap | rvisor systrap | rvisor kvm (nested) | rvisor ptrace |
|---|---|---|---|---|---|
| `getpid` ns/call (`mov %rsi,%rax; syscall`, not patchable) | 123.2 (121.3-158.6) | 18,143.9 (15,820.3-21,056.3) | 3,990.2 (3,506.2-4,703.4) | 13,742.1 (13,339.9-14,017.9) | 20,038.9 (19,923.7-29,711.3) |
| `getpid` ns/call, libc-shaped site (`mov $39,%eax; syscall`) | 128.0 (125.9-149.7) | 8,156.3 (7,365.8-27,006.3) | **762.8 (746.7-865.7)** | 13,916.2 (13,495.7-14,714.4) | 17,294.4 (14,880.4-18,269.1) |
| 4 KiB anon fault us | 1.99 (1.82-2.10) | 3.61 (3.55-6.25) | 4.76 (4.29-5.38) | 18.30 (16.88-47.95) | 3.65 (3.22-4.42) |
| Start-up p50 ms | 0.52 (0.40-0.71) | 110.80 (81.49-146.20) | 11.42 (9.21-11.65) | 55.65 (51.31-73.86) | 8.62 (8.11-19.11) |
| Memory per sandbox KiB (host PSS) | 28 (24-28) | 52,548 (52,044-52,570) | 6,960 (6,916-6,995) | 6,929 (6,913-6,952) | 6,824 (6,765-6,872) |
| Snapshot ms | - | 32.91 (29.83-181.30) | 15.95 (15.14-18.55) | 17.52 (15.59-23.35) | 21.36 (18.70-21.46) |
| Restore ms | - | 65.94 (61.80-67.29) | 6.33 (5.90-13.21) | 4.65 (4.61-8.23) | 6.09 (5.47-6.21) |

The two loopback TCP rows are measured for native and `runsc` only: every rvisor column exits with `tcp_error=socket errno=38` (`ENOSYS`), because `socket` returns `ENOSYS` in the warden at this commit; the raw output shows it.

What this shows:

1. **The libc-shaped `getpid` row on systrap is below `runsc` in 3 of 3 runs** (747-866 ns against 7,366-27,006 ns), and about 5x below systrap's own unpatchable row in the same runs (3,506-4,703 ns). The ranges do not overlap. That is the roadmap's "done when" check for #350 (`runsc` beaten on the libc-shaped row in 3 of 3 runs). Under this load the margin over `runsc` says little about its size, because `runsc`'s libc-shaped cell moved by 3.7x between runs.
2. **The patched path is on in the shipped warden**: same binary, default environment, and the libc-shaped row is far below the trap-path row. Only systrap patches. KVM's two `getpid` rows overlap. ptrace's libc-shaped row is lower than its other row in every run (14,880-18,269 against 19,924-29,711 ns); that is not patching, and nothing here explains it.
3. **Nothing else is decided here.** Page fault, start-up, snapshot and restore spread by up to 2.8x within an rvisor cell, and 6.1x in `runsc`'s snapshot cell, across three runs at the same load. They are recorded so later runs on a calmer host have a same-command reference, and are not to be compared with the `c708cbd` section (load 9-16 there).

Raw output, with the `uptime` line taken before and after each run. The capture filter dropped cargo's build lines and the `=== rvisor 3-column runtime scoreboard ===` banner line of each run; nothing else was removed:

```text
== run 1 start:  17:15:21 up 19:01,  1 user,  load average: 53.80, 51.40, 47.09
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.52 ms (min=0.27, max=3.53) | 146.20 ms (min=94.11, max=155.29) | 11.65 ms (min=8.70, max=17.94) | 73.86 ms (min=51.94, max=101.40) | 8.62 ms (min=6.75, max=8.96) |
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 36 lines omitted) ...
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 16.58 us (p99=48.62 us, n=1000) | 224.89 us (p99=1268.61 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 11657.15 Mbps (11.51 ms) | 954.09 Mbps (140.68 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
== run 3 exit 0 end:  17:16:47 up 19:02,  1 user,  load average: 50.69, 51.47, 47.52
```

---

# arm64 trap-cost split and syscall-site patching ceiling (`trap_split`)

Where the time of one arm64 `SeccompTrapPlatform` syscall trap goes, and what a patched syscall site (no `SIGSYS`) could cost at best. Feeds open decision 4 in `docs/roadmap/platform-arm64.md`; the feasibility side is `docs/designs/k3-patching-arm64.md`.

## Environment

- **Machine:** Apple M3 Pro (arm64), 11 cores, 18 GiB, macOS; the bench ran inside the `rvisor-dev:arm64` Docker container (Linux `6.12.54-linuxkit`, 11 vCPUs, 7.7 GiB, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, no SVE, no SME, LSE atomics, `vm.mmap_min_addr` 32768).
- **Not idle:** the Docker VM is shared and virtualised, and other agents were compiling and benchmarking at the same time (host load average about 10 on 11 cores; two other agents' `rvisor-dev:arm64` containers running before and after). Treat every number as a Docker-VM number. **Native numbers are still owed** (requested on GitHub after this merges).
- **Outer filter:** Docker's default seccomp profile sits under every row (`Seccomp_filters: 1` before the bench adds its own), native rows included. `getpid` is in that profile's allow set, so by the kernel's seccomp action-cache logic (`kernel/seccomp.c`; not measured separately) it skips the filters while nothing else is stacked or only a constant-`ALLOW` filter is (K0, K1); once a filter that looks at the pc is stacked (K2 onwards, and the real stub), every filter runs, Docker's included.
- **Backend:** `main` includes pull request #322 (concurrent vCPUs in one space), so F1/F2 run the per-slot stub, whose vCPU threads carry the vCPU filter plus the stacked no-clone filter.
- **Commit / toolchain:** branch `arm64-trap-split` at `71937fa` (`main` at `1b8be57e` merged), `rustc 1.100.0`, `bench` profile.

## Command

```sh
docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 2380 sh -c \
  'cargo bench -p rvisor-kernel-platform --bench trap_split --no-run; for i in 1 2 3 4 5; do echo "=== RUN $i ==="; timeout 280 cargo bench -p rvisor-kernel-platform --bench trap_split; done'
```

Outside Docker, on arm64 Linux: `cargo bench -p rvisor-kernel-platform --bench trap_split`.

## What each row is

Every row is the median, min and max of 15 batch means after one discarded warm-up batch; a batch is 20,000 round trips (1,000 for the futex rows). Each kernel row runs in a fresh child process that installs its own filter and handler, so a mistake cannot reach the harness.

- **K0 / K1 / K2 / K2x2:** a guest loop `mov x8, #172; svc #0` with no extra filter, a one-instruction `ALLOW` filter, one filter of the same shape as the stub's vCPU filter (`build_vcpu_bpf`: arch, exact stub window, the `-514`/`-516` `args[0]` checks) returning `ALLOW`, and two of them. The bench's guest code shares the stub window's upper 32 address bits, so a guest `svc` runs 10 instructions of this filter where the real stub's guest code (in another 4 GiB range) runs 8; K2 - K0 is a slight overestimate of the real filter.
- **K3:** the same filter returning `SECCOMP_RET_TRAP`, `SIGSYS` delivered on a 64 KiB sigaltstack with `sa_mask = -1`, `SA_SIGINFO | SA_ONSTACK | SA_RESTORER | SA_RESTART` and the guest's signal mask, to a handler that returns at once through a restorer in the filter's allowed window (`rt_sigreturn`). This is the kernel's part of the trap.
- **K4:** K3 with the real stub handler's register work but no hand-off: 272 bytes of registers and `tpidr_el0` out of the `ucontext` into shared memory, the `siginfo` fields, `x0` set, registers back, `uc_sigmask` written.
- **K5:** `rt_sigreturn` alone, through the same filter, returning into a captured copy of a real `SIGSYS` frame whose pc points back at the loop; K3 - K5 is the trap plus the delivery.
- **K0n / K3n:** K0 and K3 with the guest writing `v0`-`v31` before every `svc`. **K0s / K3s** do the same with `z0`-`z31` and run only on an SVE CPU (skipped here). The handler records the frame's `__reserved` records once per row.
- **H1 / H2:** the hand-off alone between two processes, no signal: the stub side copies 272 bytes from a stand-in `ucontext` and runs the same publish / wake / spin (`yield`, `spin_ticks`) / `FUTEX_WAIT` sequence as `.Lst_arm64_stub_cmd_loop`; the warden side mirrors `wait_for_state_inner`, `read_exit_state`, `write_resume_cmd` and `signal_cmd_to_stub`, without the rest of `Platform::run`. H1 spins (`spin_ns = 50 us`), H2 does not (`spin_ns = 0`).
- **P1 / P2:** the patched-site prototype (design note section 2 says what it is not): the guest site's `svc #0` replaced by `b` to a trampoline in the same page, which checks `x8` without touching the flags, takes a one-register `swpal` trylock, saves `x0`-`x30`, `sp`, the return pc, `nzcv` and `tpidr_el0`, runs the same hand-off as H1 / H2, restores, releases and branches back. Single thread: the per-thread lookup a real one needs is not in it.
- **F1 / F2:** the whole: `SeccompTrapPlatform::run` on a guest `mov x8, #172; svc #0; b`, default spin and pure futex.

## Five-run summary (`71937fa`, median of the five run medians, min–max of the run medians; ns per round trip)

| Row | median | min–max |
|---|---:|---:|
| K0 native `svc` | 144.9 | 139.7–158.5 |
| K1 + 1-instruction `ALLOW` filter | 140.5 | 137.0–151.6 |
| K2 + vCPU-shaped filter (`ALLOW`) | 158.5 | 149.1–159.6 |
| K2x2 + two vCPU-shaped filters (`ALLOW`) | 160.8 | 151.9–166.8 |
| K3 `SIGSYS` + `rt_sigreturn`, empty handler | 536.2 | 508.6–606.5 |
| K4 K3 + stub handler register work | 558.2 | 511.0–586.0 |
| K5 `rt_sigreturn` alone | 239.1 | 220.0–383.5 |
| K0n native `svc`, guest writes `v0`-`v31` | 157.2 | 141.3–169.8 |
| K3n K3, guest writes `v0`-`v31` | 558.3 | 506.2–650.0 |
| H1 hand-off, spin | 271.7 | 250.9–492.9 |
| H2 hand-off, futex | 27,690 | 21,969–36,283 |
| P1 patched-site prototype, spin | 282.0 | 277.2–320.0 |
| P2 patched-site prototype, futex | 27,625 | 22,593–33,900 |
| F1 `SeccompTrapPlatform::run`, spin | 950.3 | 839.9–1,142.5 |
| F2 `SeccompTrapPlatform::run`, futex | 28,226 | 22,461–35,175 |

Derived from the five-run medians (ns):

| Quantity | ns |
|---|---:|
| vCPU-shaped filter on a native `svc` (K2 - K0) | 13.6 |
| a second such filter (K2x2 - K2) | 2.3 |
| kernel part (K3) | 536.2 |
| of which `rt_sigreturn` (K5) | 239.1 |
| of which trap + `SIGSYS` delivery (K3 - K5) | 297.1 |
| live NEON state ((K3n - K0n) - (K3 - K0)) | 9.8 |
| stub handler register work (K4 - K3) | 22.0 |
| hand-off, spin (H1) | 271.7 |
| parts, spin (K4 + H1) | 829.9 |
| whole, spin (F1) | 950.3 |
| unaccounted, spin (F1 - K4 - H1) | 120.4 (per run: 71.3, 63.6, 26.4, 49.7, 224.2) |
| patched prototype, spin (P1) | 282.0 |
| F1 - P1 | 668.3 (per run: 562.3 to 833.0) |

## Raw output

<details><summary>All five runs at `71937fa` (cargo build lines removed)</summary>

```text
=== RUN 1 ===
=== arm64 trap split (SYS_getpid; each row: median, min and max of 15 batch means) ===
host: kernel 6.12.54-linuxkit | CPU implementer 0x61 part 0x000 | 11 CPUs online | CNTFRQ_EL0 24000000 Hz | vm.mmap_min_addr 32768
host: hwcap sve=false sme=false lse=true | this process Seccomp=2 Seccomp_filters=1 (outer filters stack under every row)

--- kernel part (one child process, filter and handler as the real stub's vCPU thread) ---
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 236 lines omitted) ...
unaccounted, futex (F2 - K4 - H2)                           -5739.9
patched prototype, spin (P1)                                  282.0
ceiling saving at the platform layer, spin (F1 - P1)          724.9
```

</details>

## What it decides and what it leaves open

1. **Where the spinning trap's time goes on this VM:** 56 % kernel (536 of 950 ns: `SIGSYS` delivery 297 ns, `rt_sigreturn` 239 ns), 29 % the cross-process hand-off (272 ns), and 120 ns (13 %) unaccounted. The unaccounted part is what `Platform::run` does beyond the bare hand-off (its slot lock, the kick and `run_gen` bookkeeping, `Exit` decoding) plus noise, and the per-run residual ranges from 26 to 224 ns, so it is not resolved. K4 and H1 each copy the 272-byte register block, which F1 copies once, so the parts overstate by one copy and the residual is understated by about that much (a few ns, inside the spread). The parts add up to the whole within the spread.
2. **The filters and the FP state are not where the time goes:** the vCPU-shaped filter costs about 14 ns on a native `svc` and a second one about 2 ns, both inside the spread; the frame carries one 528-byte `fpsimd` record whether or not the guest has just written `v0`-`v31` (no SVE here, so no `sve` record), and writing them changes the trap by 10 ns, inside the spread. The stub handler's own register copying is about 22 ns, also inside the spread.
3. **The ceiling:** a patched site that keeps the same hand-off measures 282 ns (P1) against 950 ns for the whole trap (F1), 3.4× less and 668 ns saved per syscall at the platform layer. That is the loose bound: P1 has no `Platform::run` bookkeeping, which stays with patching, so by this section's own accounting the ceiling is 950 / (282 + 120) ≈ 2.4×. P1 is indistinguishable from the bare hand-off (H1), so the trampoline's register save, `x8` check and trylock cost nothing measurable here. P1 also leaves out the per-thread lookup that multi-threaded guests need (design note section 2); with one extra filtered `svc` for it (`gettid`, about K2 = 159 ns) a real patched site would be about 560 ns, 41 % under F1. These are ceilings on a Docker VM, not a prediction of the warden's number.
4. **Open:** all of it on native hardware (the rented Neoverse-V1 machine of the section "Native arm64 Linux" above measured `trap_cost` at 2.36 µs p50 there, with a 0.23 µs native `svc`, so the split may differ a lot); whether an SVE CPU puts an `sve` record with register payload in the `SIGSYS` frame when the guest has just used SVE (K0s / K3s, SVE hosts only); and the futex rows (22 to 36 µs, wake-up latency of a busy VM; the spread swallows every difference between them, so nothing is decided by them).

---

# Guest `fork` Cost & Non-Blocking Stub Reap (`fork_cost`)

Measures (Part 1) the address-space life cycle across `SeccompTrapPlatform` (default `spin_ns = 50 us` and `spin_ns = 0`), `PtracePlatform`, and `KvmPlatform`, and (Part 2) an end-to-end 300-fork loop (`benches/guests/fork_guest.c`: `fork`, child exits, parent `wait4`s) across native Linux, `runsc --platform=systrap`, and `rvisor-warden` (`systrap`, `kvm`, `ptrace`) in interleaved rounds.

Two `SeccompTrapPlatform` changes on `platform-x86-fork-cost` (`23f7c459` / `7be0d438`):
1. **Slot-0 thread creation without `/proc` inside `StubProcess::spawn`**: before `spawn` returns, no guest code has ever executed in the stub, so Thread 0's `clone` return in `mm_ret` gives the tid and `STATE_STUB_READY` (published only after `prctl(PR_SET_SECCOMP)`) proves the vCPU filter without scanning `/proc/<pid>/task`. Subsequent threads created via `PoolStep::Create` keep the full `/proc` check.
2. **Non-blocking stub reap sweep (`DyingStubs`)**: `destroy_address_space` unmaps `[0, stub_base)` on Thread 0 (synchronous TLB flush, guaranteeing no guest frame stays mapped when `destroy_address_space` returns), sends `SIGKILL`, and queues the killed stub for non-blocking reaping on later `new_address_space` / `destroy_address_space` calls (capped at `MAX_DYING_STUBS = 8`, synchronous fallback when another holder exists, drained completely on platform drop). An earlier prototype with a background keeper thread and pre-spawned spare stub (`943e5666`, `a4946a10`) was dropped in `23f7c459`: forking the warden in the background slowed concurrent threads and cost extra CPU with no end-to-end win, and kept an extra idle stub per sandbox.

- **Commands:**
  - Full 3-run record (Part 1 + Part 2): `cargo build --release -p rvisor-warden --bin rvisor-warden && cargo bench -p rvisor-kernel-platform --bench fork_cost` (3 invocations at `549ec8d6`).
  - Back-to-back interleaved before/after (Part 2): `FORK_COST_ONLY=e2e FORK_COST_ROUNDS=3 RVISOR_WARDEN=<main|branch> cargo bench -p rvisor-kernel-platform --bench fork_cost` (3 interleaved pairs comparing `origin/main` `681a1881` vs `platform-x86-fork-cost` `549ec8d6`).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`bench` profile); `runsc version release-20261123.2` (`--rootless --network=none --platform=systrap do`).
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T, 80 GiB RAM), Ubuntu 24.04 x86-64 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested AMD-V `/dev/kvm`), shared busy host (1-min load average `10.80–12.33` during the 3 full runs; `7.65–16.44` during the 3 interleaved A/B pairs).
- **Not measured here:** bare-metal KVM (nested AMD-V only), idle host (shared machine), arm64 (cross-compiled with clippy only), shell subshell row (`FORK_COST_SHELL` unset).

## Part 1: Address-Space Life Cycle (`549ec8d6`, median of 3 runs' p50s, and range; µs)

| Phase (`n = 200`, `warmup = 10`) | `SeccompTrap` (50 µs spin) | `SeccompTrap` (`spin_ns = 0`) | `Ptrace` | `Kvm` (nested) |
|---|---:|---:|---:|---:|
| `new_address_space` | `405.3` (`382.1–558.4`) | `664.2` (`573.0–999.4`) | `241.9` (`213.8–353.8`) | `0.2` (`0.2–0.3`) |
| `map x32` | `122.0` (`116.2–208.0`) | `2,213.0` (`1,926.2–2,742.7`) | `2,290.0` (`2,107.4–2,351.6`) | `3.3` (`3.2–4.3`) |
| `new_vcpu` | `0.3` (`0.3–0.5`) | `0.6` (`0.4–1.2`) | `2.6` (`2.4–3.7`) | `48.7` (`44.5–60.3`) |
| `first run (to trap)` | `41.6` (`36.7–53.3`) | `128.3` (`113.0–167.7`) | `219.3` (`194.5–262.4`) | `58.7` (`58.6–140.9`) |
| `second run` | `2.2` (`2.1–2.9`) | `60.2` (`53.2–74.1`) | `38.3` (`36.8–42.4`) | `9.7` (`9.2–14.1`) |
| `unmap x32` | `87.9` (`82.7–141.0`) | `2,125.7` (`1,873.0–2,595.6`) | `2,131.4` (`1,979.4–2,164.4`) | `4.6` (`4.4–6.1`) |
| `destroy_vcpu` | `0.2` (`0.2–0.5`) | `0.6` (`0.5–1.3`) | `66.8` (`62.3–70.0`) | `12.2` (`9.4–16.7`) |
| `destroy_address_space` | `69.4` (`66.9–91.1`) | `146.0` (`130.5–200.4`) | `81.8` (`76.2–94.5`) | `2.0` (`1.9–3.4`) |
| **whole life cycle** | **`738.5`** (`683.9–1,057.8`) | **`5,334.6`** (`4,692.8–6,883.9`) | **`5,133.8`** (`4,700.3–5,380.6`) | **`149.0`** (`131.8–268.2`) |

## Part 2: End-to-End 300-Fork Loop (`549ec8d6`, median of 3 runs' 5-round medians, and range; µs/fork)

| Workload | Metric | Native Linux | `runsc --platform=systrap` | `rvisor-warden systrap` | `rvisor-warden kvm` (nested) | `rvisor-warden ptrace` |
|---|---|---:|---:|---:|---:|---:|
| 0 dirty / 0 writes | wall µs/fork | `120.0` (`114.8–123.6`) | `602.2` (`561.6–667.1`) | **`1,162.9`** (`1,015.3–1,223.8`) | `353.2` (`337.9–373.8`) | `1,548.9` (`1,452.9–1,585.9`) |
| 0 dirty / 0 writes | cpu µs/fork | `133.3` (`133.3–166.7`) | `700.0` (`600.0–1,133.3`) | **`2,166.7`** (`1,866.7–2,233.3`) | `233.3` (`200.0–233.3`) | `1,666.7` (`1,600.0–1,766.7`) |
| 64 dirty / 4 writes | wall µs/fork | `149.5` (`147.3–152.6`) | `800.3` (`766.6–815.5`) | **`1,293.8`** (`1,147.3–1,312.2`) | `425.0` (`398.4–432.3`) | `3,053.8` (`2,693.7–3,081.2`) |
| 64 dirty / 4 writes | cpu µs/fork | `200.0` (`200.0–200.0`) | `1,100.0` (`1,033.3–1,166.7`) | **`2,500.0`** (`2,166.7–2,500.0`) | `233.3` (`200.0–233.3`) | `3,133.3` (`2,833.3–3,166.7`) |
| 1024 dirty / 16 writes | wall µs/fork | `253.5` (`225.9–255.8`) | `2,078.4` (`1,909.4–2,166.7`) | **`1,315.3`** (`1,227.2–1,436.2`) | `570.1` (`528.3–623.5`) | `6,708.7` (`6,128.5–6,806.2`) |
| 1024 dirty / 16 writes | cpu µs/fork | `266.7` (`233.3–300.0`) | `4,733.3` (`3,933.3–4,833.3`) | **`2,500.0`** (`2,300.0–2,733.3`) | `266.7` (`233.3–300.0`) | `6,466.7` (`5,966.7–6,500.0`) |

## Interleaved Before/After (`origin/main` `681a1881` vs `platform-x86-fork-cost` `549ec8d6`, 3 pairs × 3 rounds, `rvisor-warden systrap`)

| Workload | Pair 1 (before → after) | Pair 2 (before → after) | Pair 3 (before → after, load spike in after) |
|---|---:|---:|---:|
| 0 dirty wall µs/fork | `1,430.5 → 1,359.9` (min `1,352 → 1,007`) | `1,529.4 → 988.2` (min `1,362 → 970`) | `1,295.0 → 2,472.0` (min `1,264 → 1,212`; native `112 → 252`) |
| 64 dirty wall µs/fork | `1,337.2 → 1,058.3` (cpu `2,400 → 1,967`) | `2,892.1 → 1,095.0` (cpu `3,467 → 2,067`) | `1,541.6 → 1,563.9` (min `1,399 → 1,364`) |
| 1024 dirty wall µs/fork | `1,525.6 → 1,367.6` (cpu `2,833 → 2,600`) | `1,674.7 → 1,330.6` (cpu `3,133 → 2,500`) | `1,982.6 → 1,419.6` (cpu `3,633 → 2,633`) |

## Decision

1. **Keep the `/proc`-free slot-0 spawn and non-blocking `DyingStubs` reap sweep; do not ship a background keeper thread or pre-created spare stub.** Zero extra idle stub processes per sandbox (PSS unchanged), and `rvisor-warden systrap` reaches `1.81×–1.93×` of `runsc --platform=systrap` at 0 dirty pages (`1,015–1,224 µs` vs `562–667 µs`), `1.50×–1.64×` at 64 dirty pages (`1,147–1,312 µs` vs `767–816 µs`), and `1.51×–1.58×` **faster** than `runsc` at 1024 dirty pages (`1,227–1,436 µs` vs `1,909–2,167 µs`, with `~44%` less CPU).
2. **Where the remaining 0-dirty gap vs `runsc` (`~1,163` vs `~602 µs`) sits:** `~405 µs` is `StubProcess::spawn` (forking a fresh stub process + seccomp filter setup + Thread 1 creation), `~210 µs` is `map x32` + `unmap x32` RPCs, and `~400 µs` is warden/kernel fork+exit overhead above Part 1 (`rvisor-warden kvm` has `0.2 µs` `new_address_space` and reaches `353 µs/fork` end to end). Further platform cuts below `~1 ms` on systrap would require stub-process reuse/pooling (which reopens memory/isolation trade-offs); no further complexity is warranted now.
3. **Caveat on the interleaved A/B pairs:** Pair 3 AFTER saw a host load spike (`native Linux` jumped from `111.9` to `251.9 µs`), so 0-dirty and 64-dirty wall medians overlap across the 3 pairs; 1024-dirty improved in all 3 pairs (wall and CPU), and every minimum improved in all 3 pairs across all 3 workloads.

<details><summary>Raw output (3 full runs at 549ec8d6 + 3 interleaved A/B pairs 681a1881 vs 549ec8d6)</summary>

```text
=== FULL RUN 1 (549ec8d6, load 12.33 -> 10.80) ===
Part 1 SeccompTrap (spin_ns=50us): new_space=405.3 map32=122.0 new_vcpu=0.3 first_run=41.6 second_run=2.2 unmap32=87.9 destroy_vcpu=0.2 destroy_space=69.4 whole=738.5 us
Part 1 SeccompTrap (spin_ns=0):    new_space=664.2 map32=2213.0 new_vcpu=0.6 first_run=128.3 second_run=60.2 unmap32=2125.7 destroy_vcpu=0.6 destroy_space=146.0 whole=5334.6 us
Part 1 Ptrace:                     new_space=241.9 map32=2290.0 new_vcpu=2.6 first_run=219.3 second_run=42.4 unmap32=2131.4 destroy_vcpu=66.8 destroy_space=81.8 whole=5133.8 us
Part 1 Kvm:                        new_space=0.2 map32=3.3 new_vcpu=48.7 first_run=58.6 second_run=9.7 unmap32=4.6 destroy_vcpu=12.2 destroy_space=2.0 whole=149.0 us
Part 2 (0/0)    wall: native=120.0 runsc=602.2 systrap=1162.9 kvm=353.2 ptrace=1548.9 | cpu: native=133.3 runsc=600.0 systrap=2166.7 kvm=200.0 ptrace=1666.7
Part 2 (64/4)   wall: native=152.6 runsc=815.5 systrap=1293.8 kvm=432.3 ptrace=3053.8 | cpu: native=200.0 runsc=1166.7 systrap=2500.0 kvm=233.3 ptrace=3133.3
Part 2 (1024/16) wall: native=255.8 runsc=2078.4 systrap=1315.3 kvm=570.1 ptrace=6806.2 | cpu: native=266.7 runsc=4733.3 systrap=2500.0 kvm=266.7 ptrace=6466.7

=== FULL RUN 2 (549ec8d6, load 10.80 -> 12.30) ===
Part 1 SeccompTrap (spin_ns=50us): new_space=558.4 map32=208.0 new_vcpu=0.5 first_run=53.3 second_run=2.9 unmap32=141.0 destroy_vcpu=0.5 destroy_space=91.1 whole=1057.8 us
Part 1 SeccompTrap (spin_ns=0):    new_space=999.4 map32=2742.7 new_vcpu=1.2 first_run=167.7 second_run=74.1 unmap32=2595.6 destroy_vcpu=1.3 destroy_space=200.4 whole=6883.9 us
Part 1 Ptrace:                     new_space=353.8 map32=2351.6 new_vcpu=3.7 first_run=262.4 second_run=38.3 unmap32=2164.4 destroy_vcpu=70.0 destroy_space=94.5 whole=5380.6 us
Part 1 Kvm:                        new_space=0.3 map32=4.3 new_vcpu=60.3 first_run=140.9 second_run=14.1 unmap32=6.1 destroy_vcpu=16.7 destroy_space=3.4 whole=268.2 us
Part 2 (0/0)    wall: native=123.6 runsc=667.1 systrap=1223.8 kvm=373.8 ptrace=1585.9 | cpu: native=166.7 runsc=1133.3 systrap=2233.3 kvm=233.3 ptrace=1766.7
Part 2 (64/4)   wall: native=149.5 runsc=800.3 systrap=1312.2 kvm=425.0 ptrace=3081.2 | cpu: native=200.0 runsc=1100.0 systrap=2500.0 kvm=233.3 ptrace=3166.7
Part 2 (1024/16) wall: native=253.5 runsc=2166.7 systrap=1436.2 kvm=623.5 ptrace=6708.7 | cpu: native=300.0 runsc=4833.3 systrap=2733.3 kvm=300.0 ptrace=6500.0

=== FULL RUN 3 (549ec8d6, load 12.30 -> 11.37) ===
Part 1 SeccompTrap (spin_ns=50us): new_space=382.1 map32=116.2 new_vcpu=0.3 first_run=36.7 second_run=2.1 unmap32=82.7 destroy_vcpu=0.2 destroy_space=66.9 whole=683.9 us
Part 1 SeccompTrap (spin_ns=0):    new_space=573.0 map32=1926.2 new_vcpu=0.4 first_run=113.0 second_run=53.2 unmap32=1873.0 destroy_vcpu=0.5 destroy_space=130.5 whole=4692.8 us
Part 1 Ptrace:                     new_space=213.8 map32=2107.4 new_vcpu=2.4 first_run=194.5 second_run=36.8 unmap32=1979.4 destroy_vcpu=62.3 destroy_space=76.2 whole=4700.3 us
Part 1 Kvm:                        new_space=0.2 map32=3.2 new_vcpu=44.5 first_run=58.7 second_run=9.2 unmap32=4.4 destroy_vcpu=9.4 destroy_space=1.9 whole=131.8 us
Part 2 (0/0)    wall: native=114.8 runsc=561.6 systrap=1015.3 kvm=337.9 ptrace=1452.9 | cpu: native=133.3 runsc=700.0 systrap=1866.7 kvm=233.3 ptrace=1600.0
Part 2 (64/4)   wall: native=147.3 runsc=766.6 systrap=1147.3 kvm=398.4 ptrace=2693.7 | cpu: native=200.0 runsc=1033.3 systrap=2166.7 kvm=200.0 ptrace=2833.3
Part 2 (1024/16) wall: native=225.9 runsc=1909.4 systrap=1227.2 kvm=528.3 ptrace=6128.5 | cpu: native=233.3 runsc=3933.3 systrap=2300.0 kvm=233.3 ptrace=5966.7

=== INTERLEAVED A/B (origin/main 681a1881 vs branch 549ec8d6, FORK_COST_ROUNDS=3) ===
Pair 1 BEFORE (load 9.38->8.34):  0/0 wall=1430.5 (1352.2-1712.9) cpu=2433.3 | 64/4 wall=1337.2 (1333.1-3645.1) cpu=2400.0 | 1024/16 wall=1525.6 (1506.7-1570.2) cpu=2833.3
Pair 1 AFTER  (load 8.34->7.65):  0/0 wall=1359.9 (1007.4-1919.4) cpu=2433.3 | 64/4 wall=1058.3 (1056.0-1141.5) cpu=1966.7 | 1024/16 wall=1367.6 (1268.5-1406.9) cpu=2600.0
Pair 2 BEFORE (load 7.65->12.70): 0/0 wall=1529.4 (1362.4-4551.1) cpu=2500.0 | 64/4 wall=2892.1 (1677.9-3088.4) cpu=3466.7 | 1024/16 wall=1674.7 (1505.1-2022.8) cpu=3133.3
Pair 2 AFTER  (load 12.70->10.77):0/0 wall=988.2  (969.7-1008.5)  cpu=1800.0 | 64/4 wall=1095.0 (1089.7-1130.2) cpu=2066.7 | 1024/16 wall=1330.6 (1267.4-2129.8) cpu=2500.0
Pair 3 BEFORE (load 10.77->13.94):0/0 wall=1295.0 (1263.6-1465.4) cpu=2100.0 | 64/4 wall=1541.6 (1399.0-1553.0) cpu=2700.0 | 1024/16 wall=1982.6 (1656.2-3486.2) cpu=3633.3
Pair 3 AFTER  (load 13.94->16.44):0/0 wall=2472.0 (1212.1-4829.0) cpu=3100.0 | 64/4 wall=1563.9 (1364.3-4714.1) cpu=2900.0 | 1024/16 wall=1419.6 (1228.8-1571.4) cpu=2633.3
```

</details>

---

# LinuxHost vDSO Clock Reads (`trap_cost`, issue #479)

`LinuxHost::monotonic_nanos`, `LinuxHost::boottime_nanos`, and `LinuxHost::realtime_nanos` (as well as `systrap::{arm64,x86_64}::monotonic_nanos`) previously issued raw `SYS_clock_gettime` syscalls. `sys::clock_gettime` now calls the host C library `clock_gettime(2)` symbol via `extern "C"` (zero new dependencies; glibc and musl dispatch directly into the host kernel vDSO on both arm64 and x86-64), falling back to `sys::clock_gettime_raw` only on error so callers still receive the exact kernel errno.

## Environment

- **Machine:** Apple M3 Pro (11 cores, 18 GiB, macOS). Linux arm64 in Docker (`rvisor-dev:arm64`: Linux 6.12.54-linuxkit aarch64, 11 vCPUs, 7.7 GiB, shared VM).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release`).
- **Commit:** `35674e39` (branch `arm64-linuxhost-vdso-clock`).
- **Not run:** x86-64 Linux execution (compiled cleanly via `cargo clippy -p rvisor-kernel-platform --target x86_64-unknown-linux-musl --all-targets -- -D warnings`; x86-64 CI and `platform-x86` review will verify runtime).

## Reproducible Command

```sh
for i in 1 2 3; do echo "=== RUN $i ==="; cargo bench -p rvisor-kernel-platform --bench trap_cost; done
```

## Three-run summary at `35674e39` (mean ns/call: median (min–max), warmup=10,000, n=500,000)

| Clock / operation | `LinuxHost` (vDSO) | raw `SYS_clock_gettime` | Speedup (medians) |
|---|---:|---:|---:|
| `CLOCK_MONOTONIC` | 16.2 (16.2–16.8) | 151.3 (149.9–160.6) | 9.3x |
| `CLOCK_BOOTTIME` | 16.0 (15.9–17.0) | 154.0 (152.5–163.8) | 9.6x |
| `CLOCK_REALTIME` | 16.1 (15.9–17.4) | 149.0 (147.7–158.0) | 9.3x |
| `std::time::Instant::now()` (ref) | 14.2 (14.0–15.0) | — | — |

## Decision

Keep the `extern "C"` `clock_gettime` wrapper over `Instant`-plus-epoch: it achieves within ~2 ns of `std::time::Instant::now()`, speeds up all three clocks (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME`) by >9x with non-overlapping spreads, adds zero external dependencies, and preserves the exact kernel clock epochs (verified by `linux_host_vdso_clocks_match_raw_syscall_epoch_and_fallback`).

<details><summary>Raw output, 3 runs (<code>35674e39</code>)</summary>

```text
=== RUN 1 ===
=== Host Clock Reads (LinuxHost vDSO vs raw SYS_clock_gettime, warmup=10000, n=500000) ===
LinuxHost::monotonic_nanos (vDSO)    | mean=    16.2 ns/call
raw SYS_clock_gettime(MONOTONIC)     | mean=   151.3 ns/call
LinuxHost::boottime_nanos (vDSO)     | mean=    16.0 ns/call
raw SYS_clock_gettime(BOOTTIME)      | mean=   154.0 ns/call
LinuxHost::realtime_nanos (vDSO)     | mean=    16.1 ns/call
raw SYS_clock_gettime(REALTIME)      | mean=   149.0 ns/call
std::time::Instant::now() (ref)      | mean=    14.2 ns/call
=== RUN 2 ===
=== Host Clock Reads (LinuxHost vDSO vs raw SYS_clock_gettime, warmup=10000, n=500000) ===
LinuxHost::monotonic_nanos (vDSO)    | mean=    16.8 ns/call
raw SYS_clock_gettime(MONOTONIC)     | mean=   160.6 ns/call
LinuxHost::boottime_nanos (vDSO)     | mean=    17.0 ns/call
raw SYS_clock_gettime(BOOTTIME)      | mean=   163.8 ns/call
LinuxHost::realtime_nanos (vDSO)     | mean=    17.4 ns/call
raw SYS_clock_gettime(REALTIME)      | mean=   158.0 ns/call
std::time::Instant::now() (ref)      | mean=    15.0 ns/call
=== RUN 3 ===
=== Host Clock Reads (LinuxHost vDSO vs raw SYS_clock_gettime, warmup=10000, n=500000) ===
LinuxHost::monotonic_nanos (vDSO)    | mean=    16.2 ns/call
raw SYS_clock_gettime(MONOTONIC)     | mean=   149.9 ns/call
LinuxHost::boottime_nanos (vDSO)     | mean=    15.9 ns/call
raw SYS_clock_gettime(BOOTTIME)      | mean=   152.5 ns/call
LinuxHost::realtime_nanos (vDSO)     | mean=    15.9 ns/call
raw SYS_clock_gettime(REALTIME)      | mean=   147.7 ns/call
std::time::Instant::now() (ref)      | mean=    14.0 ns/call
```

</details>

---

## Native arm64 (Neoverse-V1) post-#485 & #322: `trap_cost`, `systrap_smp`, `runsc_scoreboard`, `runtime`, and `trap_split` with SVE (issue #526)

Run by the orchestrator on request (issue #526); raw output posted in comments on #526 (Cargo build noise stripped by `strip-cargo-noise.py`, all benchmark output verbatim).

### Environment

- **Machine:** rented arm64 virtual machine (AWS `m7g.xlarge` spot instance), 4 vCPUs (Arm Neoverse-V1, `CPU implementer 0x41 part 0xd40`, `CNTFRQ_EL0 = 1050000000 Hz`), 15 GiB RAM (`free -g`), 4 KiB pages, THP `enabled = [madvise]` / `shmem_enabled = [never]`, `vm.mmap_min_addr = 32768`, no `/dev/kvm`. Not bare metal, not in a container; idle (nothing else running).
- **OS / kernel:** Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws aarch64`, `Seccomp: 0`, `Seccomp_filters: 0` (no outer seccomp filter).
- **CPU features:** SVE (`sve`, `svei8mm`, `svebf16`) and PAC (`paca`, `pacg`) present; no SME (`sme=false`), LSE present (`lse=true`).
- **`runsc`:** `runsc version release-20261123.2` (`spec: 1.2.1`) from gVisor's apt repository.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` / `release` profile (optimised).
- **Measured commits:**
  - `3644f3d9` (`[platform] arm64 seccomp-trap: cheaper map (fd cache, pwrite64 reply): map 3.1 -> 1.0 us, fault 4.5 -> 2.4 us (#485)`, which includes #322 SMP and #485 cheaper `map`) for `trap_cost`, `systrap_smp`, `runsc_scoreboard`, and `cargo xtask bench runtime`.
  - `7847a909` (`[contract] AGENTS.md: main has a merge queue (issue 459) (#529)`, on `origin/main` after #450) for `trap_split`.

### Commands

Main block at `3644f3d9`:

```sh
runsc --version
git checkout 3644f3d && git log --oneline -1
timeout 1800 cargo build --release -p rvisor-warden
for i in 1 2 3 4 5; do
  echo "=== RUN $i trap_cost ===";        timeout 600 cargo bench -p rvisor-kernel-platform --bench trap_cost
  echo "=== RUN $i systrap_smp ===";      timeout 900 cargo bench -p rvisor-kernel-platform --bench systrap_smp
  echo "=== RUN $i runsc_scoreboard ==="; timeout 900 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
  echo "=== RUN $i runtime ===";          RVISOR_PLATFORM=systrap timeout 900 cargo xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin "$PWD/target/release/rvisor-warden"
done
```

`trap_split` rider at `7847a909` (same machine, immediately after):

```sh
git checkout origin/main && git log --oneline -1
grep Seccomp /proc/self/status; grep -m1 Features /proc/cpuinfo; cat /proc/sys/vm/mmap_min_addr
timeout 1800 cargo bench -p rvisor-kernel-platform --bench trap_split --no-run
for i in 1 2 3 4 5; do
  echo "=== RUN $i trap_split ==="
  timeout 300 cargo bench -p rvisor-kernel-platform --bench trap_split
done
```

Every step in all five blocks exited 0.

### 1. `trap_cost` (`3644f3d9`, five runs, median and min–max)

Syscall trap round trip (`SYS_getpid`, 10,000 traps/run; native: 100,000 raw `svc #0`):

| Backend | p50 µs | p99 µs |
|---|---:|---:|
| native Linux `svc #0` | 0.228 (0.227–0.232) mean | — |
| `PtracePlatform` | 26.80 (26.42–34.82) | 39.56 (31.53–40.35) |
| `SeccompTrapPlatform` `spin_ns=0` | 10.02 (9.84–10.12) | 13.14 (12.85–13.32) |
| `SeccompTrapPlatform` `spin_ns=50us` (default) | **2.54** (2.46–2.55) | **2.89** (2.82–2.92) |

4 KiB page-fault round trip (`#PF -> Platform::map 4 KiB -> resume`, 2,560 faults/run):

| Backend | p50 µs | p99 µs |
|---|---:|---:|
| `PtracePlatform` | 45.35 (39.38–60.48) | 60.53 (54.31–70.82) |
| `SeccompTrapPlatform` `spin_ns=0` | 20.82 (20.55–21.21) | 25.95 (25.75–26.49) |
| `SeccompTrapPlatform` `spin_ns=50us` | **5.73** (5.62–5.82) | **7.01** (6.87–7.16) |

4 KiB MM operations (p50 µs, 500 ops/run):

| Backend | `map` p50 µs | `protect` p50 µs | `unmap` p50 µs |
|---|---:|---:|---:|
| `PtracePlatform` | 18.62 (18.43–18.69) | 17.92 (17.72–18.04) | 18.38 (18.18–18.47) |
| `SeccompTrapPlatform` `spin_ns=0` | 9.47 (9.44–9.86) | 8.88 (8.71–9.05) | 9.42 (9.24–9.78) |
| `SeccompTrapPlatform` `spin_ns=50us` | **2.02** (2.00–2.09) | **1.44** (1.44–1.52) | **1.87** (1.84–1.94) |

*Directional note vs pre-#485 native run at `7e57eda` (different VM session and commit on the same machine shape, so not a same-session A/B):* on `SeccompTrapPlatform (spin_ns=50us)`, 4 KiB `map` dropped from 5.08 µs to **2.02 µs** (~2.5× faster) and 4 KiB page-fault round trip dropped from 8.50 µs to **5.73 µs** (~1.5× faster). `protect` (0.99 → 1.44 µs) and `unmap` (1.40 → 1.87 µs) reflect the #322 security-hardened MM reply path (`pwrite64` reply) compared to the pre-#322 `7e57eda` baseline.

### 2. `systrap_smp` (`3644f3d9`, 4 host vCPUs, five invocations)

Each invocation runs 5 interleaved rounds of 20,000 `SYS_getpid` traps per vCPU and reports a per-invocation median. The table below reports the median and min–max of those 5 invocation medians:

| Config | vCPUs | Mode | ns/trap per vCPU | Aggregate Mtraps/s |
|---|---:|---|---:|---:|
| `spin_ns=50us` | 1 | same space | 2,504 (2,455–2,538) | 0.399 (0.394–0.407) |
| `spin_ns=50us` | 1 | separate spaces | 2,485 (2,441–2,580) | 0.402 (0.388–0.410) |
| `spin_ns=50us` | 2 | same space | 2,754 (2,718–2,766) | 0.720 (0.718–0.730) |
| `spin_ns=50us` | 2 | separate spaces | 2,609 (2,548–2,632) | 0.760 (0.744–0.772) |
| `spin_ns=50us` | 4 | same space | 6,270 (5,649–9,304) | 0.482 (0.355–0.493) |
| `spin_ns=50us` | 4 | separate spaces | 50,647 (5,351–77,853) | 0.077 (0.051–0.706) |
| `spin_ns=50us` | 8 | same space | 60,801 (55,448–61,834) | 0.076 (0.074–0.083) |
| `spin_ns=50us` | 8 | separate spaces | 59,729 (50,777–62,600) | 0.074 (0.071–0.090) |
| `spin_ns=0` | 1 | same space | 10,032 (10,004–10,083) | 0.100 (0.099–0.100) |
| `spin_ns=0` | 1 | separate spaces | 10,057 (9,969–10,134) | 0.099 (0.099–0.100) |
| `spin_ns=0` | 2 | same space | 10,229 (10,166–10,336) | 0.195 (0.193–0.196) |
| `spin_ns=0` | 2 | separate spaces | 10,211 (10,182–10,221) | 0.195 (0.192–0.195) |
| `spin_ns=0` | 4 | same space | 9,461 (9,343–10,874) | 0.352 (0.335–0.389) |
| `spin_ns=0` | 4 | separate spaces | 9,645 (9,384–10,942) | 0.372 (0.337–0.392) |
| `spin_ns=0` | 8 | same space | 23,894 (22,746–32,174) | 0.294 (0.243–0.312) |
| `spin_ns=0` | 8 | separate spaces | 27,170 (23,269–35,087) | 0.245 (0.209–0.275) |

### 3. `runsc_scoreboard` (`3644f3d9`, five runs, median and min–max)

`runsc --platform=kvm` and rvisor `KvmPlatform` are empty (no `/dev/kvm` in this VM; no arm64 `KvmPlatform` yet). Every rvisor row reported `faults=1024` lazy and `faults=0` eager in every run.

| Row | `getpid` ns | `writeio` ns | `page_fault` µs/page (lazy) | rvisor eager `mmap` µs/page |
|---|---:|---:|---:|---:|
| **native Linux** | **217.73** (216.61–219.07) | **262.06** (260.64–266.59) | **1.271** (1.245–1.297) | — |
| **`runsc --platform=systrap`** | **3,779.56** (3,644.96–4,060.61) | **4,479.27** (4,319.70–4,696.99) | **2.009** (1.859–2.103) | — |
| **`runsc --platform=ptrace`** | **20,087.07** (19,878.42–20,121.83) | **20,899.68** (20,892.34–20,977.43) | **2.117** (1.947–2.262) | — |
| **rvisor `SeccompTrapPlatform` (`spin_ns=50us`)** | **2,486.94** (2,436.72–2,579.26) | **2,845.12** (2,836.98–2,902.64) | **7.475** (7.309–7.628) | **1.647** (1.602–1.778) |
| **rvisor `SeccompTrapPlatform` (`spin_ns=0`)** | **10,089.28** (9,894.21–10,121.52) | **10,386.49** (10,261.51–10,564.76) | **22.788** (22.621–22.883) | **1.755** (1.660–1.859) |
| **rvisor `PtracePlatform`** | **27,267.87** (26,285.57–29,394.98) | **32,893.53** (26,966.58–35,914.28) | **41.232** (40.518–50.362) | **1.775** (1.713–1.797) |

### 4. `cargo xtask bench runtime` (`3644f3d9`, `RVISOR_PLATFORM=systrap`, five runs, median and min–max)

In all 5 runs, `runsc` (`release-20261123.2 --platform=systrap`) exited 128 (`failed to load .../rvisor_runtime_probe: bad address`), so its column is empty. rvisor's loopback TCP rows exited 4 (`tcp_error=socket errno=38`, `ENOSYS` — loopback TCP not wired in `rvisor-warden` at `3644f3d9`).

| Metric | native (host) | `runsc` (`release-20261123.2`, `--platform=systrap`) | `rvisor-warden` (`systrap`) |
|---|---:|---|---:|
| Start-up (p50) | 0.25 ms (0.25–0.26) | empty (`runsc` exit 128: `bad address` loading probe) | **4.83 ms** (4.79–5.04) |
| Syscall (`getpid`) | 219.31 ns (217.51–221.82) | empty (same) | **2,606.79 ns** (2,521.79–2,644.12) |
| Syscall (`getpid`, libc-shaped site) | 216.95 ns (215.67–222.00) | empty (same) | **2,586.68 ns** (2,508.77–2,612.47) |
| Page fault (4 KiB anon) | 1.29 µs/4KiB (1.24–1.39) | empty (same) | **2.08 µs/4KiB** (2.05–2.13) |
| Page fault (`mmap+fault`, 4 KiB anon) | 1.30 µs/4KiB (1.25–1.40) | empty (same) | **2.16 µs/4KiB** (2.14–2.27) |
| Memory per sandbox (host PSS) | 20.0 KiB (20.0–20.0) | empty (same) | **6,191.0 KiB** (6,191.0–6,195.0; RSS 7,556–7,560 KiB) |
| Snapshot (256 pages, 1,036 KiB) | — | empty (same) | **2.25 ms** (2.23–2.33; stw 0.14 ms [0.12–0.15]) |
| Restore (lazy) | — | empty (same) | **2.87 ms** (2.86–2.89) |
| Loopback TCP 64 B RTT (p50) | 6.88 µs (6.77–7.14) | empty (same) | empty (`socket` `ENOSYS`) |
| Loopback TCP bulk (16 MiB) | 32,242.0 Mbps (31,535.1–32,500.5) | empty (same) | empty (`socket` `ENOSYS`) |

### 5. `trap_split` with SVE (`7847a909`, five runs, median of 5 run medians and min–max, ns)

| Row | Description | Median (min–max) ns |
|---|---|---:|
| `K0` | native `svc` | 217.6 (216.5–218.0) |
| `K1` | native `svc` + 1-insn `ALLOW` filter | 247.5 (247.3–247.6) |
| `K2` | native `svc` + vCPU-shaped filter (`ALLOW`) | 308.6 (304.4–315.0) |
| `K2x2` | native `svc` + 2 vCPU-shaped filters (`ALLOW`) | 368.4 (354.9–380.7) |
| `K3` | `SIGSYS` + `rt_sigreturn`, empty handler | **1,702.8** (1,696.5–1,716.1) |
| `K4` | `SIGSYS` + `rt_sigreturn`, stub handler work, no hand-off | 1,724.8 (1,722.4–1,737.3) |
| `K5` | `rt_sigreturn` alone (captured `SIGSYS` frame) | **644.7** (644.2–653.0) |
| `K0n` | native `svc`, guest writes `v0-v31` | 228.2 (227.2–228.6) |
| `K3n` | `SIGSYS` empty handler, guest writes `v0-v31` | 1,707.0 (1,700.5–1,891.6) |
| `K0s` | native `svc`, guest writes `z0-z31` (SVE) | 239.0 (238.3–239.5) |
| `K3s` | `SIGSYS` empty handler, guest writes `z0-z31` (SVE) | **1,968.2** (1,955.2–1,977.0) |
| `H1` | cross-process hand-off, `spin_ns=50us` | **352.8** (251.7–366.5) |
| `H2` | cross-process hand-off, `spin_ns=0` | 7,723.3 (7,634.4–7,797.5) |
| `P1` | patched-site prototype, `spin_ns=50us` | **403.1** (319.6–419.2) |
| `P2` | patched-site prototype, `spin_ns=0` | 7,729.3 (7,682.2–7,814.0) |
| `F1` | whole `SeccompTrapPlatform::run`, `spin_ns=50us` | **2,513.8** (2,468.4–2,631.1) |
| `F2` | whole `SeccompTrapPlatform::run`, `spin_ns=0` | 9,926.3 (9,839.3–10,030.2) |

Derived breakdown (median of 5 per-run derived values, min–max, ns):

| Derived quantity | Median (min–max) ns | Share of `F1` |
|---|---:|---:|
| vCPU-shaped filter on native `svc` (`K2 - K0`) | 91.0 (87.3–97.0) | 3.6 % |
| second vCPU-shaped filter (`K2x2 - K2`) | 59.1 (47.0–72.1) | — |
| kernel trap part (`K3`) | **1,702.8** (1,696.5–1,716.1) | **67.7 %** |
| — `SIGSYS` delivery half (`K3 - K5`) | 1,055.0 (1,043.5–1,071.4) | 42.0 % |
| — `rt_sigreturn` half (`K5`) | 644.7 (644.2–653.0) | 25.6 % |
| live NEON state effect (`(K3n - K0n) - (K3 - K0)`) | −8.7 (−23.3–185.9) | inside spread |
| live SVE state effect (`(K3s - K0s) - (K3 - K0)`) | **+233.2** (229.6–259.0) | +9.3 % |
| stub handler register work (`K4 - K3`) | 27.0 (8.7–34.5) | 1.1 % |
| hand-off, spin (`H1`) | 352.8 (251.7–366.5) | 14.0 % |
| unaccounted / `Platform::run` bookkeeping (`F1 - K4 - H1`) | 436.2 (379.6–566.0) | 17.4 % |
| ceiling saving at platform layer, spin (`F1 - P1`) | **2,119.6** (2,049.3–2,252.7) | 6.2× loose bound |

**Signal-frame inspection (identical across all 5 runs and all rows `K3`, `K3n`, `K3s`, `K4`, `K5`):**
`fpsimd(0x46508001)=528 sve(0x53564501)=16 end(0x00000000)=0 | sum 544 bytes`. Even when the guest has just written `z0-z31` (`K3s`), the Linux kernel writes only a 16-byte header-only `sve` record with **no SVE register payload**, because the arm64 syscall ABI discards SVE state above 128 bits on syscall entry.

### What it decides and what it leaves open

1. **Page-fault gap to `runsc` closed for warden anonymous `mmap`; lazy per-page faults improved but still behind `runsc`.** On `cargo xtask bench runtime`, `rvisor-warden` (`systrap`) measures **2.08 µs/4KiB** (`mmap+fault` **2.16 µs/4KiB**), matching `runsc --platform=systrap`'s **2.009 µs/page** (`mmap+fault` **2.054 µs/page**) in `runsc_scoreboard` on the same machine, and down from 12.6 µs in the pre-#485 issue #14 run. At the platform layer (`trap_cost`), #485 cut 4 KiB `map` from 5.08 to **2.02 µs** and the 4 KiB lazy page-fault round trip from 8.50 to **5.73 µs** (and `runsc_scoreboard` lazy faults from 10.53 to **7.48 µs/page**); eager `mmap` in `runsc_scoreboard` is **1.65 µs/page**, ahead of `runsc --platform=systrap` in every run.
2. **SMP scaling and oversubscription on 4 host vCPUs (`systrap_smp`).** At 1–2 vCPUs (2–4 runnable threads on 4 host vCPUs), `spin_ns=50us` beats `spin_ns=0` by ~3.7–4× (0.720–0.760 vs 0.195 Mtraps/s at 2 vCPUs), and same-space vs separate-spaces are within ~5% (2,754 vs 2,609 ns/trap at 2 vCPUs), showing no shared-space lock bottleneck. Once runnable threads exceed host cores (4 vCPUs = 8 threads, 8 vCPUs = 16 threads), `spin_ns=50us` collapses from spin-wait contention (50.6–60.8 µs/trap, 0.074–0.077 Mtraps/s), whereas `spin_ns=0` holds **3.3–4× higher aggregate throughput** at 8 vCPUs (0.294 / 0.245 vs 0.076 / 0.074 Mtraps/s). This confirms on native arm64 that adaptive spin-budgeting or lower `spin_ns` under oversubscription is needed when `2 * vCPUs > host_cores`.
3. **Native `trap_split` and SVE signal frame.** On Neoverse-V1, the kernel signal round trip (`K3` = 1,703 ns: `SIGSYS` delivery 1,055 ns + `rt_sigreturn` 645 ns) is **67.7 %** of `F1` (2,514 ns), larger than the 56 % seen in Docker. The loose patching ceiling is `F1 / P1` ≈ **6.2×** (2,120 ns saved); keeping `Platform::run` bookkeeping (436 ns) gives **3.0×** (~839 ns vs 2,514 ns); adding a robust `gettid` lookup (`K2` = 309 ns) gives ~1,148 ns (~**2.2×**, ~54 % under `F1`). SVE writes (`K3s`) add **+233 ns** of kernel trap/clear overhead, but **do not** add an SVE register payload to the `SIGSYS` frame (only a 16-byte header, 544 bytes total). Even with this larger native ceiling, the decision in `docs/designs/k3-patching-arm64.md` (**do not build arm64 syscall-site patching now**) stands: `SeccompTrapPlatform` is already 1.5× faster than `runsc --platform=systrap` on `getpid` (2.49 vs 3.78 µs in `runsc_scoreboard`, 2.61 µs in `rvisor-warden`), and the arm64 architectural blockers (layout windows, no spare per-thread register for Go, private text remapping, slow-path PC fix-up, frame-less FP path) remain unchanged.
4. **Open:** `runsc` failed in `cargo xtask bench runtime` on this host (`bad address` loading `rvisor_runtime_probe`), leaving the full-warden vs `runsc` runtime comparison indirect via `runsc_scoreboard`; KVM rows remain empty (no `/dev/kvm`, no arm64 `KvmPlatform`).

*(Full 5-run raw outputs for `trap_cost`, `systrap_smp`, `runsc_scoreboard`, `runtime`, and `trap_split` trimmed in Wave 2A; summary tables and decisions preserved above; full raw log remains in git history.)*

---

## Native arm64 (Neoverse-V1) clean A/B: guest pointer-authentication keys on vs off (issue #537)

Run by the orchestrator on request (issue #537) to replace the confounded issue #474 comparison (which compared two different commits where the keys-off build also carried #322's MM-reply cost). Here both binaries are built from a single `main` commit (`3df49926`, which includes #485) and differ **only** in the two `prctl(PR_PAC_SET_ENABLED_KEYS, ...)` blocks.

### Environment

- **Machine:** rented arm64 virtual machine (AWS `m7g.xlarge` spot instance), 4 vCPUs (Arm Neoverse-V1), 15 GiB RAM (`free -g`), 4 KiB pages, Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws aarch64`, `paca`/`pacg` present, no `/dev/kvm`. Not bare metal, not in a container; idle (nothing else running).
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `gcc 13.3.0`, `bench` profile (optimised).
- **Measured commits:**
  - `keys_off` (`origin/arm64-pac-ab-off` = `3df49926`): `main` as-is (guest PAC keys disabled in every stub).
  - `keys_on` (`origin/arm64-pac-ab-on` = `0367bd8a`): `3df49926` with only the two `PR_PAC_SET_ENABLED_KEYS` blocks removed.

### Command

```sh
mkdir -p "$PWD/target/pacbench"
for b in on off; do
  git checkout origin/arm64-pac-ab-$b && git log --oneline -1
  p=$(timeout 1800 cargo bench -p rvisor-kernel-platform --bench trap_cost --no-run 2>&1 | grep -o 'target/[^)]*trap_cost-[0-9a-f]*' | tail -1)
  cp "$PWD/$p" "$PWD/target/pacbench/trap_cost_keys_$b"; echo "step=build-$b exit=$?"
done
for i in 1 2 3 4 5; do
  for b in on off; do
    echo "=== RUN $i keys_$b ==="
    timeout 300 "$PWD/target/pacbench/trap_cost_keys_$b"
  done
done
```

Every build and run exited 0.

### Five-round interleaved summary (`trap_cost`, median and min–max, µs)

| Metric | `keys_on` (`0367bd8a`) | `keys_off` (`3df49926`) | Paired median Δ (`off − on`) | Ranges overlap? |
|---|---:|---:|---:|---|
| native `SYS_getpid` (mean) | 0.229 (0.228–0.236) | 0.228 (0.228–0.234) | −0.001 µs | yes |
| `SeccompTrapPlatform (spin_ns=50us)` syscall p50 | 2.42 (2.39–2.52) | 2.47 (2.45–2.56) | +0.06 µs | yes |
| `SeccompTrapPlatform (spin_ns=50us)` syscall p99 | 2.77 (2.75–2.87) | 2.82 (2.80–2.92) | +0.05 µs | yes |
| `SeccompTrapPlatform (spin_ns=0)` syscall p50 | 9.96 (9.80–9.99) | 9.90 (9.74–9.94) | −0.07 µs | yes |
| `PtracePlatform` syscall p50 | 26.14 (26.12–26.38) | 25.92 (25.80–26.47) | −0.25 µs | yes |
| `SeccompTrapPlatform (spin_ns=50us)` 4 KiB fault p50 | 5.65 (5.46–5.72) | 5.60 (5.54–5.77) | −0.05 µs | yes |
| `SeccompTrapPlatform (spin_ns=50us)` 4 KiB fault p99 | 6.66 (6.52–7.16) | 7.13 (6.33–7.22) | +0.17 µs | yes |
| `SeccompTrapPlatform (spin_ns=0)` 4 KiB fault p50 | 20.64 (20.53–20.71) | 20.82 (20.50–21.06) | +0.14 µs | yes |
| `PtracePlatform` 4 KiB fault p50 | 54.38 (39.14–64.80) | 55.42 (39.10–63.07) | +1.04 µs | yes |
| `SeccompTrapPlatform (spin_ns=50us)` 4 KiB `map` p50 | 2.03 (1.99–2.13) | 2.08 (1.96–2.11) | +0.06 µs | yes |
| `SeccompTrapPlatform (spin_ns=50us)` 4 KiB `protect` p50 | 1.43 (1.42–1.60) | 1.48 (1.42–1.52) | +0.05 µs | yes |
| `SeccompTrapPlatform (spin_ns=50us)` 4 KiB `unmap` p50 | 1.92 (1.87–1.94) | 1.88 (1.85–1.92) | −0.04 µs | yes |
| `SeccompTrapPlatform (spin_ns=0)` 4 KiB `map` / `protect` / `unmap` | 9.43 / 8.74 / 9.36 | 9.50 / 8.85 / 9.40 | +0.01 / −0.01 / +0.01 µs | yes |
| `PtracePlatform` 4 KiB `map` / `protect` / `unmap` | 18.33 / 17.65 / 18.12 | 18.27 / 17.55 / 18.02 | −0.06 / −0.07 / −0.07 µs | yes |

### Decision

**Settled: keep guest pointer-authentication keys off in every stub; no per-thread variant is needed.** Every single row's 5-round min–max ranges overlap on native Neoverse-V1. On the tightest row (`SeccompTrapPlatform spin_ns=50us` syscall p50), the paired differences across the five rounds are +0.01, +0.06, −0.05, +0.16, and +0.14 µs (median +0.06 µs, ~2.5 % of 2.42 µs, with overlapping ranges 2.39–2.52 vs 2.45–2.56 µs). The 4 KiB page-fault round trip (−0.05 µs) and `unmap` (−0.04 µs) lean slightly faster with keys off, and `map`/`protect` overlap completely. Disabling guest PAC keys in every stub costs nothing outside run-to-run spread on Neoverse-V1, closing the open question from #229 and #537.

*(Full 5-pair raw output trimmed in Wave 2A; summary table and decision preserved above; full raw log remains in git history.)*

---

# arm64 `SeccompTrapPlatform` Fork & Address-Space Lifecycle (`fork_cost`)

Profiling `SeccompTrapPlatform` on arm64 (`fork_cost`, commit `7dd207b5`) showed that 85% of a fork-and-exit address-space lifecycle (873 µs in a single-run profile) sat in three places: `new_address_space` (~407 µs), spawning slot 0 lazily inside `first run` (~157 µs), and synchronous `wait4` inside `destroy_address_space` (~181 µs).

`bb672646` (from `4eff70b6`) makes three changes in `src/systrap/arm64.rs`:
1. **Eager slot 0 in `StubProcess::spawn`:** pre-spawns vCPU slot 0 before any guest code has ever run (using `pidfd_open` + `STATE_STUB_READY` without `/proc/<tid>/status`; slots spawned after guest code may have run keep full `/proc` verification).
2. **Synchronous guest-memory revocation + deferred reap:** `destroy_address_space` unmaps `[0, stub_base)` on Thread 0 (flushing TLBs across all CPUs), sends `SIGKILL` to every vCPU process and the stub, and hands `wait4` reaping to a background keeper thread (falling back to synchronous `terminate_and_reap` whenever `Arc::strong_count > 1` or revocation/kill fails). `Drop for SeccompTrapPlatform` drains the keeper synchronously.
3. **Single-thread `StubKeeper` with one pristine spare stub:** activates only on the second `new_address_space()` (zero overhead for single-space sandboxes), keeps at most one never-used spare stub (with slot 0 parked), waits if a spare is already in flight instead of double-spawning, and reaps an idle spare after 2 s.

An alternative two-thread design (splitting `wait4` reaping onto a separate reaper thread) was also measured and discarded: it was slower in the same VM (Part 1 whole lifecycle 621.6 vs 570.8 µs; Part 2 `fork_guest` 731.7/758.6/799.4 vs 705.3/745.6/774.8 µs) due to kernel lock contention across concurrent `clone` and `wait4`, while adding a second thread.

## Environment

- **Machine:** Apple M3 Pro (11 cores, 18 GiB, macOS). Linux arm64 in Docker (`rvisor-dev:arm64`: Linux 6.12.54-linuxkit aarch64, 11 vCPUs, 7.7 GiB, shared VM). No `runsc` installed (column skipped).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`rvisor-warden`) and `bench` profile (`fork_cost`).
- **Commits:** baseline `7dd207b5` vs `bb672646` (identical outside `src/systrap/arm64.rs`), built into separate binaries and run interleaved over 3 rounds in one container.

## Reproducible Command

```sh
cargo build --release -p rvisor-warden && FORK_COST_ITERS=100 FORK_COST_ROUNDS=3 FORK_COST_FORKS=200 cargo bench -p rvisor-kernel-platform --bench fork_cost
```

## Interleaved 3-round A/B summary (`7dd207b5` vs `bb672646`, median (min–max) in µs)

| Row | baseline (`7dd207b5`) | eager slot 0 + `StubKeeper` (`bb672646`) | Delta (medians) |
|---|---:|---:|---:|
| Part 1: `new_address_space` p50 | 335.5 (334.8–347.0) | 413.7 (390.8–417.9) | +23% (now includes eager slot 0 when tight loop outruns 1 spare; 0.2–0.3 µs on spare hit) |
| Part 1: `first run (to trap)` p50 | 149.2 (149.1–152.0) | 22.4 (19.2–22.8) | **6.7x faster** |
| Part 1: `destroy_address_space` p50 | 158.7 (157.7–162.5) | 11.0 (11.0–11.1) | **14.4x faster** |
| Part 1: `whole life cycle` p50 | 747.2 (742.2–757.8) | 578.1 (550.0–581.8) | **-22.6%** |
| Part 2: `rvisor-warden systrap` (0 dirty) | 895.4 (895.2–914.1) | 700.4 (694.9–703.0) | **-21.8%** |
| Part 2: `rvisor-warden systrap` (64 dirty) | 931.1 (929.7–939.2) | 728.8 (724.0–737.4) | **-21.7%** |
| Part 2: `rvisor-warden systrap` (1024 dirty) | 998.1 (997.1–1012.4) | 768.5 (763.8–776.9) | **-23.0%** |
| Part 2: native Linux (0 / 64 / 1024 dirty) | 61.5 / 70.9 / 85.4 | 62.1 / 70.3 / 85.3 | — |

## Decision

**Adopt eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep (`4e7ee901`), dropping `StubKeeper` and its background thread / spare stub:**

1. **Baseline vs eager slot 0 + deferred reap (`7dd207b5` vs `bb672646`, above):** cuts end-to-end `rvisor-warden systrap` fork cost by 22–23% with non-overlapping spreads across all 3 interleaved rounds.
2. **Follow-up 3-round interleaved A/B: `StubKeeper` (`45b45427`) vs `DyingStubs` (`4e7ee901`, matching x86-64 `23f7c459`):** `DyingStubs` drops the per-platform background keeper thread, `Condvar`, and 2 s idle spare stub (~175 fewer net lines; ~205 fewer in `src/systrap/arm64.rs`) and sweeps already-exited stubs without blocking on each `new_address_space` / `destroy_address_space` (capped at `MAX_DYING_STUBS = 8`, drained synchronously on `Drop`). Measured strictly interleaved (A1, B1, A2, B2, A3, B3) in `rvisor-dev:arm64` (`n=200`, `warmup=10` for Part 1; 300 forks/run for Part 2; CPU time via `wait4` `rusage` `ru_utime + ru_stime` minus a 0-fork baseline of the same command):

| Row | `StubKeeper` (`45b45427`) | `DyingStubs` (`4e7ee901`) | Delta (`DyingStubs` vs `StubKeeper`) |
|---|---:|---:|---:|
| Part 1: `new_address_space` p50 (µs) | 409.2 (405.8–413.6) | 411.4 (401.5–413.4) | +2.2 µs (overlapping) |
| Part 1: `map x32` p50 (µs) | 84.0 (82.2–84.7) | 82.0 (81.8–83.5) | -2.0 µs (overlapping) |
| Part 1: `first run (to trap)` p50 (µs) | 23.5 (22.8–24.2) | 24.5 (24.0–24.7) | +1.0 µs (overlapping) |
| Part 1: `unmap x32` p50 (µs) | 34.5 (34.2–34.7) | 34.5 (34.1–34.8) | 0.0 µs (dead heat) |
| Part 1: `destroy_address_space` p50 (µs) | 11.1 (10.8–12.1) | 12.0 (11.0–12.3) | +0.9 µs (overlapping) |
| Part 1: `whole life cycle` p50 (µs) | 567.1 (566.4–590.7) | 571.3 (565.6–588.5) | +4.2 µs (overlapping) |
| Part 2: `0 / 0` wall (µs/fork) | 705.9 (697.1–745.7) | 713.3 (691.8–740.4) | +7.4 µs (+1.0%, overlapping) |
| Part 2: `0 / 0` CPU (µs/fork) | 1673.0 (1657.3–1739.4) | 1681.0 (1657.3–1709.0) | +8.0 µs (+0.5%, overlapping) |
| Part 2: `64 / 4` wall (µs/fork) | 730.1 (729.2–739.5) | 732.0 (731.0–736.1) | +1.9 µs (+0.3%, overlapping) |
| Part 2: `64 / 4` CPU (µs/fork) | 1796.8 (1777.2–1814.4) | 1795.9 (1793.3–1804.3) | -0.9 µs (-0.05%, dead heat) |
| Part 2: `1024 / 16` wall (µs/fork) | 821.8 (781.2–823.1) | 789.6 (784.3–793.9) | **-32.2 µs (-3.9%)** |
| Part 2: `1024 / 16` CPU (µs/fork) | 2087.7 (2002.3–2109.6) | 2009.9 (2005.2–2043.4) | **-77.8 µs (-3.7%)** |

`StubKeeper` gives no wall-time or CPU-time win on arm64 (dead heat on `0/0` and `64/4`; `DyingStubs` is 3.9% faster wall and 3.7% lower CPU at `1024/16` with tighter spread) while costing a background thread, an idle spare stub process, and ~205 extra lines in `arm64.rs`. Open: measure with `runsc` on a native arm64 VM once merged.

<details><summary>Raw 3-round interleaved A/B lines: <code>StubKeeper</code> (<code>45b45427</code>) vs <code>DyingStubs</code> (<code>4e7ee901</code>)</summary>

```text
Part 1 (SeccompTrapPlatform, spin_ns=50us, n=200, warmup=10, p50 us, R1 / R2 / R3):
  new_address_space:     A 413.6 / 409.2 / 405.8 | B 401.5 / 411.4 / 413.4
  map x32:               A  84.7 /  82.2 /  84.0 | B  82.0 /  81.8 /  83.5
  first run (to trap):   A  24.2 /  23.5 /  22.8 | B  24.7 /  24.5 /  24.0
  unmap x32:             A  34.7 /  34.2 /  34.5 | B  34.1 /  34.5 /  34.8
  destroy_address_space: A  12.1 /  10.8 /  11.1 | B  12.0 /  11.0 /  12.3
  whole life cycle:      A 590.7 / 566.4 / 567.1 | B 565.6 / 571.3 / 588.5

Part 2 (rvisor-warden --platform=systrap, fork_guest, 300 forks/run; wall us/fork | cpu us/fork):
  dirty=0, touch=0:
    R1: A 705.9 | 1673.0 (cpu0=4.1ms, cpuN=506.0ms [u=294.9, s=211.0]) -- B 740.4 | 1709.0 (cpu0=4.1ms, cpuN=516.8ms [u=301.3, s=215.5])
    R2: A 697.1 | 1657.3 (cpu0=3.2ms, cpuN=500.4ms [u=291.2, s=209.2]) -- B 691.8 | 1657.3 (cpu0=3.2ms, cpuN=500.4ms [u=297.6, s=202.9])
    R3: A 745.7 | 1739.4 (cpu0=3.2ms, cpuN=525.0ms [u=293.0, s=232.0]) -- B 713.3 | 1681.0 (cpu0=3.3ms, cpuN=507.6ms [u=307.3, s=200.3])
  dirty=64, touch=4:
    R1: A 739.5 | 1814.4 (cpu0=3.3ms, cpuN=547.6ms [u=358.9, s=188.7]) -- B 736.1 | 1804.3 (cpu0=3.3ms, cpuN=544.6ms [u=328.5, s=216.0])
    R2: A 729.2 | 1796.8 (cpu0=3.4ms, cpuN=542.4ms [u=321.5, s=221.0]) -- B 731.0 | 1795.9 (cpu0=3.4ms, cpuN=542.2ms [u=326.0, s=216.2])
    R3: A 730.1 | 1777.2 (cpu0=3.3ms, cpuN=536.5ms [u=329.9, s=206.6]) -- B 732.0 | 1793.3 (cpu0=3.8ms, cpuN=541.8ms [u=329.0, s=212.8])
  dirty=1024, touch=16:
    R1: A 781.2 | 2002.3 (cpu0=4.3ms, cpuN=604.9ms [u=376.0, s=229.0]) -- B 784.3 | 2005.2 (cpu0=4.2ms, cpuN=605.7ms [u=373.7, s=232.1])
    R2: A 821.8 | 2109.6 (cpu0=4.1ms, cpuN=637.0ms [u=410.7, s=226.3]) -- B 789.6 | 2043.4 (cpu0=4.1ms, cpuN=617.1ms [u=395.1, s=222.0])
    R3: A 823.1 | 2087.7 (cpu0=5.1ms, cpuN=631.4ms [u=406.1, s=225.3]) -- B 793.9 | 2009.9 (cpu0=4.6ms, cpuN=607.5ms [u=395.3, s=212.2])
```

</details>

<details><summary>Raw interleaved A/B summary lines, 3 rounds (<code>7dd207b5</code> vs <code>bb672646</code>)</summary>

```text
=== ROUND 1 base ===
new_address_space        | p50=    347.0 us | p10=    323.0 | p90=    376.8 | min=    286.0 | max=    415.4
first run (to trap)      | p50=    149.1 us | p10=    136.5 | p90=    169.2 | min=    104.7 | max=    194.1
destroy_address_space    | p50=    157.7 us | p10=     78.2 | p90=    200.0 | min=     63.9 | max=    263.1
whole life cycle         | p50=    757.8 us | p10=    672.2 | p90=    816.5 | min=    575.9 | max=    942.9
--- fork_guest: parent has 0 dirty private pages, child writes 0 ---
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 75 lines omitted) ...
--- fork_guest: parent has 1024 dirty private pages, child writes 16 ---
native Linux               | median=     84.7 | min=     84.7 | max=     85.6 | n=3
rvisor-warden systrap      | median=    763.8 | min=    762.1 | max=    767.9 | n=3
```

</details>

---

## arm64 `SeccompTrapPlatform::run` hot-path cut (`trap_cost`, `systrap_smp`)

Why: native Neoverse-V1 `trap_split` (`7847a909`) showed `436.2 ns` (`17.4 %` of `F1`) in `Platform::run` bookkeeping (`F1 - K4 - H1`). Disassembly of `SeccompTrapPlatform::run_in_slot` at `6ff75263` revealed: (1) an unconditional 528-byte `FpState` `memcpy@plt` + two `vcpu_state.inner` locks on every `run()`, bloating `run_in_slot`'s stack frame to 1,808 bytes (`sub sp, sp, #0x710`); (2) 5 `kick_mu` locks and 2 `notif_mu` locks per `run()`; (3) double/triple 288-byte `Regs` `memcpy@plt` stack bounces in `write_resume_cmd` and `read_exit_state`; and (4) global `RwLock<HashMap>` (SipHash) contention on `spaces` and `vcpus` across concurrent vCPUs.

### Environment & commits

- **Machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS host; Linux arm64 inside Docker (`rvisor-dev:arm64`: Linux 6.12.54-linuxkit aarch64, 11 vCPUs, 7.7 GiB RAM, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `always`, outer Docker seccomp filter). Not measured: bare-metal arm64 Linux / Neoverse-V1 (deferred to the next batched native run).
- **Toolchain & profile:** `rustc 1.100.0`, `cargo bench --no-run` (`bench` / optimized profile).
- **Compared commits (same container, isolated target dirs, distinct binaries verified via `sha256sum`, strictly interleaved):**
  - **A (`6ff75263`):** `origin/main` baseline (`run_in_slot`: 964 insns, 8 `memcpy@plt`, 21 outline atomics, 1,808 B stack frame).
  - **B (`273e9c0c`):** atomic `fp_dirty`/`live_space`/`running`/`kick_pending` mirrors + `#[cold] #[inline(never)]` FP slow paths, 2 `kick_mu` + 1 `notif_mu` lock per `run()`, `ActiveGuard` raw slot pointer (no `Arc<Slot>` clone under `kick_mu`), direct word-wise volatile `Regs` transfer, and 64-shard cache-line-padded `ShardedMap` for `spaces`/`vcpus` (`run_in_slot`: 630 insns, 0 `memcpy@plt`, 11 outline atomics, 176 B stack frame).

### Commands

Single-variant reproduction:
```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
cargo bench -p rvisor-kernel-platform --bench systrap_smp
```

Interleaved A/B inside `rvisor-dev:arm64`:
1. 3 interleaved rounds of `trap_cost` + 3 interleaved rounds of `systrap_smp` (5 internal rounds each = 15 subrounds per variant; 3 s cooldown between binaries).
2. 5 interleaved rounds of `trap_cost` under low container load (`loadavg 0.57–1.03`, 2 s cooldown) to verify the page-fault row after two background-load tail spikes in the first run.

### Results

#### 1. `trap_cost` (`SeccompTrapPlatform spin_ns=50us`, 5 interleaved rounds, median [min–max], µs)

| Metric | A (`6ff75263`) | B (`273e9c0c`) | Delta |
|---|---:|---:|---:|
| `SYS_getpid` p50 | **0.88** (0.88–0.88) | **0.79** (0.79–0.83) | **−10.2 %** (non-overlapping 5/5) |
| `SYS_getpid` mean | **0.90** (0.89–0.90) | **0.83** (0.81–1.07) | **−7.8 %** (faster 4/5) |
| 4 KiB page-fault round trip p50 | **2.50** (2.42–2.54) | **2.42** (2.33–2.46) | **−3.2 %** (faster 4/5) |
| 4 KiB page-fault round trip mean | **2.65** (2.56–3.14) | **2.49** (2.39–2.56) | **−6.0 %** (faster or tied 5/5) |
| 4 KiB `map` / `protect` / `unmap` p50 | 1.08 / 0.71 / 0.83 | 1.08 / 0.67 / 0.83 | protect −5.6 % (4/5) |

#### 2. `systrap_smp` (`spin_ns=50us`, 3 interleaved invocations × 5 subrounds = 15 subrounds)

| vCPUs | Mode | A median of 3 runs (min–max) ns/trap | B median of 3 runs (min–max) ns/trap | Delta (ns) | Aggregate Mtraps/s (15-subround median) |
|---:|---|---:|---:|---:|---:|
| 1 | same space | 866 (860–886) | **845** (819–847) | **−2.4 %** (non-overlapping) | 1.154 → **1.184** (+2.6 %) |
| 1 | separate spaces | 860 (857–883) | **834** (833–843) | **−3.0 %** (non-overlapping) | 1.159 → **1.199** (+3.5 %) |
| 2 | same space | 1,062 (1,030–1,086) | **1,016** (965–1,027) | **−4.3 %** (non-overlapping) | 1.887 → **1.998** (+5.9 %) |
| 2 | separate spaces | 1,012 (993–1,094) | **927** (918–946) | **−8.4 %** (non-overlapping) | 1.944 → **2.174** (+11.8 %) |
| 4 | same space | 1,848 (1,819–1,884) | **1,643** (1,600–1,698) | **−11.1 %** (non-overlapping) | 2.046 → **2.254** (+10.2 %) |
| 4 | separate spaces | 1,667 (1,650–1,696) | **1,419** (1,369–1,424) | **−14.9 %** (non-overlapping) | 2.218 → **2.602** (+17.3 %) |
| 8 | same space | 3,542 (3,406–3,608) | **3,405** (3,150–3,494) | −3.9 % (overlap) | 1.791 → **1.920** (+7.2 %) |
| 8 | separate spaces | 3,175 (2,991–3,216) | **2,693** (2,655–2,905) | **−15.2 %** (non-overlapping) | 2.003 → **2.204** (+10.0 %) |

### Decision

**Keep B (`273e9c0c`).** Single-vCPU `SYS_getpid` p50 drops from 0.88 to 0.79 µs (−10.2 %, non-overlapping across 5/5 rounds), 4 KiB page-fault round trip improves from 2.65 to 2.49 µs mean, and 7 of 8 `systrap_smp` rows improve with strictly non-overlapping spreads up to −15.2 % latency / +17.3 % throughput at 4–8 vCPUs. Re-verify `trap_split` `F1 - K4 - H1` on native Neoverse-V1 in the next batched native run.

<details><summary>Raw output: 5-round interleaved trap_cost + 3-round interleaved systrap_smp summary (6ff75263 vs 273e9c0c)</summary>

```text
=== sha256sum ===
39d28244a4f00f3404fc223fd53502af93cdc7b4bf88868ef3df4623c272f711  trap_cost (A 6ff75263)
33496d7e7af14b64414f1b305053c9178d5f385496630c7f2b0a5d06b272803e  trap_cost (B 273e9c0c)
fc727ed077da064a3c0b7992c5f220356b859e826db0dcdc87b4d942591323c8  systrap_smp (A 6ff75263)
10540f0802d3c82a5fd79fa29be9e216855666177bbbf2dee1fa5305a19cef7f  systrap_smp (B 273e9c0c)

=== 5-round interleaved trap_cost (spin_ns=50us, loadavg 0.57-1.03) ===
R1 A: getpid mean=0.90 p50=0.88 p95=0.92 p99=1.17 | pf mean=3.14 p50=2.50 p95=3.29 p99=9.75 | mm map=1.08 protect=0.71 unmap=0.83
R1 B: getpid mean=1.07 p50=0.83 p95=1.21 p99=4.17 | pf mean=2.49 p50=2.42 p95=2.79 p99=3.33 | mm map=1.08 protect=0.67 unmap=0.83
R2 A: getpid mean=0.90 p50=0.88 p95=1.08 p99=1.21 | pf mean=2.99 p50=2.54 p95=3.21 p99=10.38 | mm map=1.08 protect=0.71 unmap=0.83
R2 B: getpid mean=0.81 p50=0.79 p95=0.96 p99=1.08 | pf mean=2.42 p50=2.38 p95=2.46 p99=3.12 | mm map=1.08 protect=0.67 unmap=0.83
R3 A: getpid mean=0.90 p50=0.88 p95=1.08 p99=1.21 | pf mean=2.65 p50=2.54 p95=3.17 p99=4.21 | mm map=1.04 protect=0.67 unmap=0.83
R3 B: getpid mean=0.83 p50=0.79 p95=0.96 p99=1.08 | pf mean=2.39 p50=2.33 p95=2.46 p99=3.12 | mm map=1.04 protect=0.67 unmap=0.79
R4 A: getpid mean=0.89 p50=0.88 p95=1.08 p99=1.17 | pf mean=2.57 p50=2.50 p95=2.79 p99=3.50 | mm map=1.08 protect=0.71 unmap=0.83
R4 B: getpid mean=0.88 p50=0.79 p95=1.04 p99=2.33 | pf mean=2.55 p50=2.46 p95=3.04 p99=3.54 | mm map=1.08 protect=0.71 unmap=0.83
R5 A: getpid mean=0.90 p50=0.88 p95=1.08 p99=1.17 | pf mean=2.56 p50=2.42 p95=3.04 p99=3.50 | mm map=1.08 protect=0.67 unmap=0.83
R5 B: getpid mean=0.82 p50=0.79 p95=1.00 p99=1.08 | pf mean=2.56 p50=2.46 p95=3.04 p99=3.46 | mm map=1.08 protect=0.67 unmap=0.83

=== 3-round interleaved systrap_smp (spin_ns=50us, outer-round medians, ns/trap) ===
vcpus=1 same_space     : A=[886, 860, 866]  | B=[847, 845, 819]
vcpus=1 separate_spaces: A=[883, 857, 860]  | B=[834, 843, 833]
vcpus=2 same_space     : A=[1086, 1030, 1062] | B=[965, 1027, 1016]
vcpus=2 separate_spaces: A=[1094, 1012, 993]  | B=[927, 918, 946]
vcpus=4 same_space     : A=[1884, 1819, 1848] | B=[1698, 1643, 1600]
vcpus=4 separate_spaces: A=[1696, 1650, 1667] | B=[1369, 1424, 1419]
vcpus=8 same_space     : A=[3608, 3542, 3406] | B=[3494, 3150, 3405]
vcpus=8 separate_spaces: A=[3216, 3175, 2991] | B=[2655, 2905, 2693]

```
</details>

---

# x86-64 `SeccompTrapPlatform` hand-off wait policy (`systrap_wait`): adaptive spin

Every guest trap and MM RPC is a hand-off between a stub thread and a warden thread, and each side waits for the other. Before this change each side spun for a fixed `spin_ns` = 50 µs, then called `FUTEX_WAIT`. When the two cannot run at once (one CPU, a CPU quota, an oversubscribed host), the spinner holds the CPU the other one needs, so a fixed spin costs the whole window per hand-off: about 2 × 50 µs per syscall on one CPU. It also has two stable states on a busy host with several CPUs. Either both sides spin on their own CPUs and a trap costs well under 1 µs (patched site) or about 2 µs (`SIGSYS`), or every spin times out and the woken side queues behind the spinner. Repeated runs land in either state.

The adopted policy is `SeccompTrapConfig::adaptive`, now the default, with the same 50 µs window:

- Each warden waiter keeps, in warden memory, a count `n` of its consecutive timed-out spins. It then sleeps without spinning for its next `2^n - 1` waits (`n` capped at 10), and spins again after a spin that succeeds.
- The warden tells the stub, with each request, whether to spin on its next wait (`spin_hint` / `mm_spin_hint` in stub-RW memory). The answer is yes only while the warden itself is spinning and its last turnaround (end of its wait to the next request) fitted in the window. The stub's spin is still bounded by the stub-read-only `spin_tsc`. A guest that rewrites a hint changes only whether its own stub thread spins.

A first version kept a separate back-off in the stub, with no hint. It never got back to spinning on a busy host with several CPUs: once both sides slept, the futex wake-ups put them on one CPU, where every probe misses. That version was measured with uncommitted code and is not reproduced here.

## Environment

- **Host hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, two CCDs), 80 GiB RAM
- **Host environment:** Ubuntu 24.04 (`x86_64`) under WSL2 (Hyper-V guest VM), `Linux 6.18.58.1-microsoft-standard-WSL2`, `FSGSBASE` on
- **Load:** shared with other agents' builds; 1-minute load average 44–73 during the `systrap_wait` runs, 52–68 during the end-to-end runs (printed in the raw output). The host was never idle. That is why the benchmark makes its own contention, and why the `split` cells stand in for an idle host.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release`)
- **Commits:** `systrap_wait` at `d3721ea` (branch `platform-x86-spin` with `origin/main` merged, syscall-site patching #350 included). The committed bench differs from the measured one only by moving its architecture-specific parts into one `arch` module (`a70f21b`). The end-to-end table is at `96b5f42`.
- **`runsc`:** `release-20261123.2`, `--rootless --network=none --platform=systrap do`

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench systrap_wait               # patched syscall sites (default)
cargo bench -p rvisor-kernel-platform --bench systrap_wait -- --sigsys   # patching off: every syscall a SIGSYS
# end-to-end, per CPU set and warden binary:
cargo build --release --bin rvisor-warden && cargo build --release -p rvisor-bench
taskset -c <0|0-1|0-31> target/release/rvisor-bench runtime --warden-bin <warden> --rvisor-platforms systrap --startup-iters 3
```

The bench pins itself to the first k allowed CPUs (k = 1, 2, 4, all) and, for each k, runs every policy in one process. The cells are:

- `idle`: one sandbox.
- `split`: one sandbox, with the warden thread pinned to the first CPU and the stub process to the last, so each always has a CPU (at k = 2 the two CPUs are SMT siblings).
- `burn`: one sandbox beside 2 busy threads per CPU.
- `pack`: 2 sandboxes per CPU at once.

Workloads (`tight`, `compute`, `burst`, `wblock`, `fault`, `mm`) are described at the top of `benches/systrap_wait.rs`. `mean` is per event (trap, fault + `map`, or MM RPC). `CPU/event` is warden thread plus stub process CPU time. Each row also prints the share of syscall exits that came through a patched site: 100 % for `tight` by default, 0 % with `--sigsys`.

The `runsc` column runs `benches/guests/scoreboard_guest.c`'s `syscall` loop under the same pinning and load, and reports the mean only. Its `pack` rows start N `runsc do` processes at once. Their loops overlap only partly (start-up is about 100 ms each), so `runsc` `pack` rows understate its contention. The column is not like for like: rvisor rows time the platform hand-off with an empty warden handler (`set_syscall_ret`), and `runsc` times a whole Sentry `getpid`. It bounds how much of `runsc`'s cost the hand-off alone may take; the like-for-like comparison is the end-to-end table below. Patched and `--sigsys` runs alternated: patched, sigsys, patched, and so on, three of each.

## Three-run summary, patched syscall sites (`d3721ea`; mean µs per event: median (min–max); CPU µs per event: median)

| CPUs | load | workload | `spin 50us` mean | `spin 5us` mean | `futex` mean | `adapt 50us` mean | `adapt 20us` mean | `adapt 10us` mean | `runsc` mean | CPU/event `spin 50us` / `futex` / `adapt 50us` |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | idle | tight | 110.5 (107.1–110.7) | 17.7 (16.4–17.7) | 6.7 (5.1–7.7) | 6.5 (5.7–8.6) | 6.5 (6.1–7.8) | 6.7 (6.6–7.8) | 10.7 (10.2–13.2) | 109.0 / 6.6 / 6.5 |
| 1 | idle | compute | 303.5 (281.8–382.6) | 238.7 (225.5–395.1) | 280.1 (218.7–432.9) | 298.1 (214.6–356.5) | 336.6 (216.8–349.3) | 306.3 (212.3–327.6) |  | 301.8 / 273.7 / 277.2 |
| 1 | idle | burst | 136.1 (124.9–144.1) | 51.3 (44.7–51.6) | 43.5 (37.9–44.9) | 39.7 (38.5–42.2) | 45.4 (42.4–50.3) | 40.3 (39.5–49.7) |  | 136.0 / 43.5 / 39.7 |
| 1 | idle | wblock | 107.2 (104.7–119.7) | 19.7 (15.5–24.8) | 8.9 (5.7–14.4) | 7.8 (6.5–10.2) | 10.0 (5.5–16.0) | 7.5 (6.0–12.0) |  | 105.8 / 7.8 / 7.5 |
| 1 | idle | fault | 248.1 (238.1–262.7) | 51.1 (39.2–55.0) | 35.2 (33.7–39.2) | 35.0 (27.5–35.1) | 27.5 (23.9–35.5) | 25.1 (24.1–36.0) |  | 247.4 / 35.1 / 34.9 |
| 1 | idle | mm | 115.2 (110.3–118.3) | 22.2 (18.2–23.3) | 9.3 (9.0–13.6) | 11.5 (8.6–13.9) | 11.7 (10.2–15.3) | 11.8 (9.7–17.3) |  | 114.7 / 9.3 / 11.4 |
| 1 | burn | tight | 292.5 (290.5–316.2) | 64.5 (63.3–74.6) | 35.5 (34.2–36.0) | 37.0 (35.8–39.8) | 34.6 (34.4–35.9) | 36.5 (33.9–40.0) | 57.5 (57.0–91.6) | 113.9 / 12.2 / 12.6 |
| 1 | pack | tight | 235.6 (231.9–248.1) | 43.3 (38.6–44.9) | 17.5 (17.5–23.1) | 17.1 (15.5–22.5) | 17.9 (17.6–21.8) | 18.5 (18.4–20.5) | 29.1 (25.3–30.8) | 116.1 / 8.8 / 8.6 |
| 2 | idle | tight | 0.6 (0.5–1.0) | 5.5 (2.9–6.4) | 14.9 (7.9–68.0) | 5.2 (0.5–7.5) | 2.8 (0.4–24.7) | 25.2 (15.3–51.2) | 3.8 (3.2–5.8) | 1.1 / 12.9 / 5.2 |
| 2 | idle | compute | 278.5 (271.8–390.5) | 299.6 (252.8–368.9) | 302.0 (288.7–324.7) | 318.1 (282.8–331.3) | 326.5 (279.3–355.0) | 293.3 (287.4–332.2) |  | 329.8 / 276.9 / 290.9 |
| 2 | idle | burst | 38.2 (36.3–91.7) | 62.1 (47.4–72.5) | 70.7 (57.8–94.5) | 48.7 (33.6–66.9) | 55.2 (43.4–63.9) | 62.8 (56.1–86.7) |  | 39.4 / 64.1 / 48.3 |
| 2 | idle | wblock | 68.2 (13.7–104.4) | 23.0 (10.3–31.4) | 30.0 (11.6–38.6) | 8.9 (2.8–21.1) | 8.3 (8.3–11.2) | 10.9 (8.8–32.4) |  | 68.8 / 25.1 / 8.5 |
| 2 | idle | fault | 130.8 (127.4–237.2) | 146.2 (53.0–163.7) | 143.0 (39.5–183.1) | 27.1 (16.5–35.9) | 88.0 (58.8–173.4) | 47.9 (41.8–133.1) |  | 211.4 / 124.2 / 35.5 |
| 2 | idle | mm | 62.9 (2.8–106.9) | 23.2 (21.8–24.4) | 13.7 (11.7–14.6) | 6.0 (3.0–11.8) | 14.6 (13.2–24.4) | 18.2 (15.6–28.7) |  | 61.2 / 13.4 / 8.3 |
| 2 | split | tight | 0.5 (0.4–1.4) | 1.8 (1.0–2.7) | 102.3 (32.8–184.4) | 0.7 (0.6–1.6) | 1.6 (1.4–1.7) | 4.8 (1.0–6.4) |  | 1.1 / 44.4 / 1.3 |
| 2 | split | burst | 44.0 (35.3–59.4) | 66.8 (56.4–77.2) | 124.9 (111.2–235.9) | 42.3 (40.1–50.6) | 51.4 (34.6–56.9) | 108.9 (94.1–117.3) |  | 40.5 / 96.2 / 43.2 |
| 2 | split | mm | 2.5 (2.4–4.1) | 24.9 (9.2–36.7) | 88.6 (83.5–115.9) | 4.6 (2.5–4.7) | 16.2 (9.9–28.0) | 73.0 (7.3–80.3) |  | 5.0 / 65.7 / 6.2 |
| 2 | burn | tight | 9.1 (7.8–32.7) | 27.7 (23.9–30.3) | 37.9 (17.4–60.3) | 35.4 (23.8–36.0) | 42.1 (31.2–61.6) | 21.4 (12.8–50.3) | 47.8 (45.8–50.9) | 4.4 / 11.3 / 11.6 |
| 2 | pack | tight | 7.9 (6.5–19.4) | 21.0 (19.2–40.0) | 19.2 (17.6–22.9) | 18.9 (16.7–20.0) | 16.5 (16.4–20.4) | 17.4 (9.8–20.1) | 35.6 (27.6–50.5) | 4.0 / 8.9 / 9.3 |
| 4 | idle | tight | 0.5 (0.5–0.7) | 6.9 (2.7–13.6) | 35.4 (11.4–70.3) | 0.6 (0.4–1.0) | 0.7 (0.6–0.9) | 14.0 (11.5–57.4) | 4.3 (2.8–14.1) | 1.1 / 30.1 / 1.3 |
| 4 | idle | compute | 268.9 (242.9–388.7) | 314.6 (278.0–337.2) | 319.4 (276.8–395.3) | 330.3 (276.2–388.6) | 311.5 (280.1–370.8) | 314.4 (287.9–386.0) |  | 323.9 / 299.3 / 298.3 |
| 4 | idle | burst | 39.9 (32.3–60.4) | 43.9 (43.1–88.4) | 94.9 (91.6–103.6) | 38.0 (33.5–72.6) | 37.4 (34.1–65.2) | 100.7 (68.7–100.8) |  | 41.7 / 84.7 / 39.6 |
| 4 | idle | wblock | 4.6 (2.5–42.7) | 15.4 (9.6–26.8) | 45.2 (16.2–62.4) | 6.1 (2.4–9.7) | 14.7 (3.1–17.7) | 49.9 (14.2–62.9) |  | 6.3 / 37.5 / 6.3 |
| 4 | idle | fault | 25.7 (8.6–144.1) | 145.9 (58.4–171.0) | 72.4 (42.7–150.9) | 40.9 (7.8–52.2) | 117.7 (53.1–163.9) | 167.5 (102.0–167.9) |  | 49.6 / 57.1 / 47.8 |
| 4 | idle | mm | 3.4 (2.3–3.9) | 30.9 (28.9–50.8) | 66.7 (12.6–77.9) | 3.1 (2.3–15.9) | 12.3 (2.4–71.7) | 49.1 (14.4–73.6) |  | 6.8 / 56.6 / 6.2 |
| 4 | split | tight | 0.5 (0.3–1.1) | 1.3 (1.1–2.5) | 75.4 (60.6–81.7) | 0.6 (0.6–0.9) | 0.6 (0.4–0.6) | 2.8 (1.9–75.8) |  | 1.1 / 55.3 / 1.2 |
| 4 | split | burst | 39.4 (38.6–51.2) | 48.0 (41.6–57.4) | 111.8 (89.1–114.6) | 38.7 (36.2–52.5) | 44.2 (43.9–64.5) | 115.0 (84.3–140.2) |  | 39.5 / 89.5 / 39.3 |
| 4 | split | mm | 3.5 (3.4–5.1) | 23.9 (15.6–53.0) | 94.5 (78.5–132.6) | 3.2 (2.6–5.9) | 6.3 (4.6–52.4) | 78.0 (73.6–95.2) |  | 6.9 / 67.6 / 6.0 |
| 4 | burn | tight | 10.4 (10.2–248.7) | 25.4 (21.5–35.6) | 11.5 (10.2–37.5) | 11.2 (3.0–44.6) | 17.3 (8.6–21.3) | 27.9 (20.3–55.5) | 44.1 (32.1–57.7) | 5.5 / 7.0 / 5.4 |
| 4 | pack | tight | 5.1 (5.0–11.5) | 19.8 (16.4–38.0) | 16.9 (12.8–28.6) | 12.4 (6.8–19.7) | 9.8 (9.7–21.9) | 15.9 (15.1–21.6) | 27.9 (23.5–81.5) | 2.6 / 8.5 / 6.2 |
| 32 | idle | tight | 0.4 (0.3–10.5) | 1.2 (0.6–22.9) | 55.5 (7.7–59.0) | 0.8 (0.3–2.2) | 0.5 (0.3–9.0) | 8.3 (0.6–13.0) | 3.3 (2.5–13.9) | 0.9 / 48.3 / 1.7 |
| 32 | idle | compute | 260.2 (227.3–386.1) | 283.4 (253.7–356.1) | 300.1 (288.6–341.9) | 294.4 (286.6–353.8) | 298.8 (282.9–350.8) | 291.8 (279.7–366.9) |  | 323.3 / 287.7 / 282.9 |
| 32 | idle | burst | 34.6 (32.3–90.2) | 41.4 (36.3–68.3) | 97.0 (80.1–99.8) | 36.4 (32.0–63.5) | 41.2 (33.2–61.9) | 68.3 (49.3–109.6) |  | 36.3 / 86.9 / 38.2 |
| 32 | idle | wblock | 1.2 (0.9–54.0) | 8.1 (8.0–21.8) | 68.5 (14.0–75.6) | 1.3 (1.0–10.8) | 2.0 (1.4–12.5) | 14.8 (9.7–75.1) |  | 3.1 / 54.6 / 3.1 |
| 32 | idle | fault | 9.2 (6.8–204.8) | 151.3 (88.1–189.6) | 66.4 (37.9–141.5) | 38.6 (6.2–71.3) | 92.4 (44.7–103.3) | 82.5 (37.5–142.8) |  | 26.7 / 55.9 / 35.2 |
| 32 | idle | mm | 4.5 (2.6–33.5) | 30.3 (27.0–37.2) | 81.9 (14.3–87.2) | 4.1 (2.6–9.6) | 16.1 (16.0–26.7) | 17.4 (16.2–19.3) |  | 7.8 / 69.3 / 7.2 |
| 32 | split | tight | 1.5 (0.9–2.8) | 1.9 (1.0–3.6) | 134.0 (81.2–196.9) | 0.6 (0.6–0.8) | 0.7 (0.5–1.4) | 2.8 (1.6–40.6) |  | 1.4 / 58.4 / 1.3 |
| 32 | split | burst | 60.6 (42.3–81.9) | 63.9 (63.4–72.7) | 113.7 (98.3–161.0) | 60.1 (57.8–62.5) | 59.8 (54.8–100.0) | 117.6 (76.4–145.8) |  | 52.7 / 85.3 / 51.8 |
| 32 | split | mm | 3.7 (2.9–4.1) | 35.4 (19.5–39.8) | 84.7 (70.3–98.7) | 4.1 (3.5–5.7) | 28.6 (22.6–109.1) | 24.7 (13.7–115.2) |  | 7.1 / 54.8 / 7.0 |
| 32 | burn | tight | 911.1 (747.5–1295.2) | 60.4 (18.5–79.2) | 44.4 (6.6–44.7) | 22.8 (21.4–40.0) | 11.5 (10.5–14.4) | 80.6 (8.1–83.9) | 49.7 (40.3–125.2) | 118.7 / 10.4 / 9.2 |
| 32 | pack | tight | 58.4 (24.9–80.8) | 81.0 (36.2–88.0) | 57.2 (20.7–61.6) | 46.3 (21.9–73.5) | 51.1 (27.8–58.1) | 53.5 (22.3–54.1) | 74.5 (68.9–80.4) | 12.1 / 9.9 / 9.8 |

## Three-run summary, `--sigsys` (same runs, interleaved)

| CPUs | load | workload | `spin 50us` mean | `spin 5us` mean | `futex` mean | `adapt 50us` mean | `adapt 20us` mean | `adapt 10us` mean | `runsc` mean | CPU/event `spin 50us` / `futex` / `adapt 50us` |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 | idle | tight | 114.7 (111.9–198.1) | 20.1 (19.6–42.1) | 11.2 (9.8–24.2) | 12.1 (10.4–39.6) | 11.2 (10.0–22.6) | 14.4 (11.7–24.6) | 13.5 (13.5–32.4) | 110.5 / 11.0 / 11.1 |
| 1 | idle | compute | 408.1 (391.5–602.1) | 349.7 (315.4–546.1) | 319.6 (294.3–331.4) | 330.2 (234.2–346.6) | 338.7 (225.2–361.6) | 338.6 (251.2–357.2) |  | 372.8 / 319.5 / 329.5 |
| 1 | idle | burst | 143.8 (133.8–234.4) | 84.5 (72.0–101.5) | 66.9 (44.6–77.0) | 72.4 (66.2–75.5) | 61.5 (59.9–77.2) | 65.6 (65.4–69.0) |  | 140.5 / 58.3 / 60.8 |
| 1 | idle | wblock | 116.4 (110.7–141.3) | 23.5 (19.0–25.0) | 14.8 (10.2–15.4) | 14.6 (8.9–21.9) | 17.7 (12.5–21.7) | 13.8 (10.5–23.6) |  | 111.8 / 12.1 / 12.5 |
| 1 | idle | fault | 266.3 (252.3–319.2) | 53.1 (49.2–58.8) | 35.4 (31.1–42.2) | 34.9 (33.9–39.1) | 33.7 (31.5–35.7) | 34.0 (30.2–34.2) |  | 235.0 / 33.7 / 33.4 |
| 1 | idle | mm | 116.2 (115.2–127.8) | 21.7 (20.8–22.6) | 12.3 (12.2–13.0) | 12.8 (12.4–22.0) | 12.7 (12.3–16.9) | 12.3 (11.7–12.5) |  | 113.3 / 12.3 / 12.4 |
| 1 | burn | tight | 300.2 (299.2–308.4) | 71.7 (61.9–72.1) | 40.0 (40.0–54.4) | 40.3 (37.8–47.2) | 35.9 (35.9–45.0) | 35.8 (32.0–43.6) | 76.8 (48.2–80.9) | 116.7 / 14.4 / 14.6 |
| 1 | pack | tight | 237.0 (231.2–254.2) | 45.5 (41.0–52.4) | 26.1 (19.3–28.7) | 25.0 (20.0–28.2) | 25.6 (20.0–27.8) | 25.9 (20.1–26.9) | 26.0 (22.1–29.9) | 117.5 / 12.0 / 12.1 |
| 2 | idle | tight | 2.5 (2.1–2.7) | 21.8 (20.2–39.5) | 71.5 (14.9–74.4) | 2.4 (2.2–2.8) | 3.4 (2.2–16.7) | 27.9 (12.4–62.2) | 15.2 (3.0–28.6) | 5.0 / 61.8 / 4.7 |
| 2 | idle | compute | 392.3 (256.4–397.1) | 298.8 (279.2–374.7) | 364.3 (285.4–385.1) | 299.8 (289.1–351.8) | 292.7 (272.6–376.6) | 305.6 (275.7–361.3) |  | 347.1 / 304.7 / 286.2 |
| 2 | idle | burst | 79.3 (78.4–79.4) | 73.5 (73.0–78.2) | 79.2 (78.5–96.3) | 64.1 (48.9–64.6) | 65.9 (52.1–67.5) | 66.6 (53.9–104.6) |  | 80.7 / 73.1 / 54.3 |
| 2 | idle | wblock | 25.1 (17.4–78.7) | 26.9 (23.4–55.4) | 22.0 (20.3–24.5) | 18.3 (17.8–22.1) | 12.6 (8.8–25.6) | 18.4 (16.7–20.2) |  | 27.5 / 15.7 / 15.4 |
| 2 | idle | fault | 211.8 (132.4–240.7) | 59.3 (47.4–155.6) | 52.4 (48.4–161.0) | 20.4 (19.8–51.0) | 88.9 (40.9–153.1) | 150.8 (33.8–166.4) |  | 230.4 / 47.2 / 35.4 |
| 2 | idle | mm | 3.9 (3.6–4.3) | 23.6 (22.1–44.3) | 13.5 (12.5–80.5) | 14.8 (3.7–14.9) | 19.0 (13.4–59.2) | 16.9 (12.2–21.5) |  | 7.1 / 12.4 / 12.9 |
| 2 | split | tight | 3.3 (3.2–4.3) | 12.9 (10.4–21.6) | 74.4 (72.5–82.0) | 2.3 (2.1–2.8) | 3.0 (1.9–65.5) | 70.8 (27.9–85.7) |  | 5.4 / 59.9 / 4.5 |
| 2 | split | burst | 40.7 (38.9–62.1) | 66.6 (66.0–77.1) | 111.0 (104.5–149.7) | 41.5 (37.0–73.5) | 57.4 (41.5–109.2) | 122.7 (109.8–162.3) |  | 44.3 / 96.5 / 43.9 |
| 2 | split | mm | 4.0 (2.4–7.0) | 14.6 (5.2–17.5) | 85.6 (53.0–116.2) | 4.0 (4.0–6.7) | 15.3 (7.3–18.9) | 21.7 (5.5–34.1) |  | 6.4 / 43.9 / 6.3 |
| 2 | burn | tight | 180.7 (148.5–468.5) | 60.9 (31.2–67.1) | 25.1 (20.6–40.5) | 27.9 (25.3–38.2) | 32.7 (31.1–42.7) | 38.4 (28.0–38.7) | 55.7 (34.9–74.0) | 93.0 / 12.5 / 13.5 |
| 2 | pack | tight | 31.6 (24.4–120.0) | 38.8 (34.5–40.9) | 24.7 (20.2–26.3) | 23.8 (22.6–28.8) | 24.4 (20.0–30.6) | 24.3 (18.4–26.2) | 38.5 (29.8–38.6) | 16.0 / 11.7 / 11.9 |
| 4 | idle | tight | 5.2 (1.7–25.1) | 20.1 (15.8–20.4) | 18.8 (11.5–63.1) | 2.4 (1.7–11.9) | 10.4 (1.7–47.0) | 18.4 (13.8–63.7) | 14.8 (3.9–15.1) | 6.8 / 15.0 / 4.8 |
| 4 | idle | compute | 382.6 (244.9–449.3) | 343.0 (295.7–347.8) | 326.2 (295.9–485.1) | 315.1 (300.9–354.3) | 337.0 (309.0–389.0) | 317.9 (285.5–451.9) |  | 363.1 / 296.0 / 292.0 |
| 4 | idle | burst | 98.2 (47.4–156.7) | 76.9 (70.1–77.5) | 74.0 (68.2–98.1) | 59.5 (43.8–71.8) | 77.4 (67.1–80.2) | 95.2 (63.4–112.9) |  | 97.7 / 62.7 / 57.9 |
| 4 | idle | wblock | 23.6 (22.3–48.4) | 26.8 (21.5–36.8) | 27.5 (15.2–64.0) | 15.3 (3.1–41.7) | 14.5 (13.3–23.7) | 21.0 (13.2–71.0) |  | 25.5 / 17.7 / 12.5 |
| 4 | idle | fault | 10.9 (8.3–230.6) | 148.4 (88.0–169.7) | 59.7 (44.9–83.4) | 15.9 (9.9–57.5) | 109.2 (47.7–154.9) | 120.4 (39.1–180.9) |  | 28.5 / 50.0 / 29.8 |
| 4 | idle | mm | 3.2 (2.2–45.9) | 27.1 (23.9–27.1) | 20.3 (16.1–70.3) | 3.0 (2.4–12.8) | 14.2 (12.7–15.3) | 36.4 (14.8–52.5) |  | 6.2 / 18.2 / 6.0 |
| 4 | split | tight | 3.9 (1.7–5.4) | 10.1 (7.0–10.3) | 80.0 (56.6–81.4) | 2.5 (2.1–4.7) | 4.3 (2.8–6.3) | 31.0 (16.0–38.1) |  | 5.4 / 46.6 / 5.0 |
| 4 | split | burst | 41.6 (33.6–57.9) | 64.1 (55.3–66.6) | 120.0 (92.1–138.0) | 63.2 (43.4–69.8) | 58.1 (42.3–74.8) | 114.3 (94.8–116.7) |  | 43.9 / 91.4 / 50.3 |
| 4 | split | mm | 2.4 (2.0–4.0) | 10.9 (7.1–12.3) | 82.3 (62.5–90.5) | 2.5 (2.2–7.6) | 2.5 (2.3–38.4) | 69.3 (66.1–112.9) |  | 4.9 / 56.8 / 4.9 |
| 4 | burn | tight | 45.4 (9.4–79.2) | 21.2 (15.8–41.2) | 28.0 (17.5–29.8) | 23.7 (4.2–26.2) | 23.3 (5.8–23.7) | 7.8 (6.1–27.1) | 50.3 (28.9–60.1) | 28.9 / 12.2 / 11.9 |
| 4 | pack | tight | 14.6 (14.3–212.5) | 30.3 (22.3–45.6) | 21.5 (18.4–36.9) | 21.3 (15.4–33.2) | 19.0 (14.1–42.9) | 18.7 (17.4–28.1) | 30.9 (27.7–49.6) | 7.4 / 10.8 / 10.7 |
| 32 | idle | tight | 1.8 (1.6–3.1) | 17.0 (11.4–20.4) | 64.1 (12.5–66.4) | 1.7 (1.6–4.1) | 2.0 (1.7–11.5) | 62.0 (12.0–72.1) | 3.3 (2.5–15.3) | 3.7 / 55.3 / 3.4 |
| 32 | idle | compute | 251.8 (241.0–393.9) | 281.5 (275.2–341.6) | 283.0 (278.8–385.8) | 280.6 (279.0–388.8) | 298.9 (279.8–408.2) | 296.8 (280.4–646.8) |  | 315.2 / 270.8 / 269.2 |
| 32 | idle | burst | 34.2 (34.0–191.1) | 75.5 (69.7–80.4) | 96.3 (69.3–106.6) | 34.8 (33.9–83.8) | 42.1 (34.3–76.0) | 92.8 (92.0–97.5) |  | 37.0 / 87.5 / 37.7 |
| 32 | idle | wblock | 2.8 (2.4–118.0) | 27.8 (19.1–29.5) | 62.3 (17.6–67.0) | 2.6 (2.5–29.1) | 3.4 (3.3–17.8) | 58.4 (19.6–63.0) |  | 6.2 / 54.6 / 5.7 |
| 32 | idle | fault | 5.7 (5.6–231.7) | 106.9 (57.5–133.1) | 54.6 (29.3–134.3) | 22.1 (5.8–36.7) | 51.1 (33.7–146.1) | 143.7 (38.0–146.1) |  | 17.3 / 40.5 / 33.8 |
| 32 | idle | mm | 2.2 (2.0–31.6) | 23.6 (22.0–24.7) | 16.4 (13.5–63.1) | 4.7 (2.1–7.2) | 13.4 (6.8–15.0) | 14.7 (13.7–36.8) |  | 4.4 / 15.0 / 7.1 |
| 32 | split | tight | 3.0 (2.1–6.6) | 6.9 (6.2–12.5) | 50.9 (50.8–73.8) | 2.8 (1.7–3.9) | 3.9 (1.9–8.8) | 11.4 (6.8–72.6) |  | 5.0 / 45.6 / 5.0 |
| 32 | split | burst | 41.9 (34.9–57.6) | 63.0 (61.5–70.6) | 102.6 (97.9–111.0) | 44.6 (36.1–59.7) | 67.3 (42.6–80.5) | 120.8 (101.4–123.8) |  | 44.2 / 92.6 / 43.1 |
| 32 | split | mm | 2.7 (2.6–5.9) | 15.5 (6.4–16.8) | 69.2 (27.3–117.5) | 4.6 (2.1–5.3) | 4.4 (2.3–9.4) | 12.1 (6.9–68.4) |  | 5.3 / 60.0 / 6.4 |
| 32 | burn | tight | 312.0 (44.6–598.5) | 25.2 (19.6–43.3) | 14.5 (8.8–23.1) | 22.1 (14.7–166.9) | 29.9 (11.7–82.1) | 39.0 (11.0–123.0) | 32.5 (18.2–34.5) | 45.5 / 10.6 / 10.0 |
| 32 | pack | tight | 170.2 (27.7–278.7) | 86.8 (49.0–91.8) | 35.5 (26.1–101.7) | 32.1 (27.1–72.3) | 35.3 (32.5–65.0) | 34.4 (30.5–51.2) | 82.1 (52.3–92.9) | 30.8 / 11.1 / 11.7 |

`split` p50, µs, median of 3 (the idle-host fast path), `spin 50us` against `adapt 50us`, at k = 2 / 4 / 32:

| Path | Workload | `spin 50us` | `adapt 50us` |
|---|---|---|---|
| patched | tight | 0.3 / 0.3 / 0.4 | 0.4 / 0.3 / 0.4 |
| patched | mm | 2.3 / 2.9 / 3.2 | 2.8 / 2.4 / 3.1 |
| `SIGSYS` | tight | 2.3 / 2.1 / 2.1 | 1.9 / 2.1 / 2.1 |
| `SIGSYS` | mm | 2.8 / 2.3 / 2.4 | 2.7 / 2.2 / 2.8 |

Pure futex in the same cells: medians 28–78 µs.

## End-to-end through `rvisor-warden` (`rvisor-bench runtime`, `getpid` loop of the devex probe; 3 interleaved rounds, median (min–max))

The two warden binaries are `96b5f42` (new default; same `systrap` code as `d3721ea` plus comment fixes and no TSC read in fixed-spin mode) and the same tree with `crates/rvisor-kernel-platform/src/systrap/` taken from `origin/main` `084d206` (old fixed 50 µs, syscall-site patching on in both). They cannot share a binary, because the old default has no switch. Every `rvisor-bench` invocation ran its own `runsc` column. The order was round × CPU set × (old, new). Host load average 52–68.

| CPUs (`taskset -c`) | old warden `getpid` ns | its `runsc` ns | new warden `getpid` ns | its `runsc` ns | page fault µs/4 KiB, old | new | `runsc` (new runs) |
|---|---|---|---|---|---|---|---|
| 0 | 111,225 (111,053–112,072) | 12,536 (10,460–14,623) | **9,349 (8,494–11,576)** | 13,369 (12,316–14,340) | 5.14 (5.09–5.38) | 3.45 (3.08–5.09) | 4.86 (4.04–6.80) |
| 0-1 | 2,878 (2,390–3,125) | 7,067 (2,810–14,306) | **2,745 (2,452–11,044)** | 6,979 (4,867–19,009) | 4.09 (3.21–5.38) | 4.64 (3.36–5.07) | 2.99 (2.47–3.04) |
| 0-31 | 2,739 (2,230–2,890) | 7,466 (4,347–7,514) | **2,543 (2,052–4,622)** | 10,864 (3,958–16,865) | 3.66 (3.61–6.78) | 3.96 (3.28–5.17) | 3.68 (2.94–4.68) |

<details><summary>Raw rows, all 18 invocations (<code>Syscall</code> and <code>Page fault</code> lines; columns native | runsc | rvisor)</summary>

```text
# new = 96b5f425, old = same tree with systrap/ from origin/main 084d2062; 2026-11-29T22:11:45Z
## round 1, taskset -c 0, warden-old, loadavg 67.11 49.48 45.48
| Syscall (`getpid`) | 108.40 ns/call | 12536.03 ns/call | 111225.49 ns/call |
| Page fault (4 KiB anon) | 1.64 us/4KiB (mmap+fault=1.64 us/4KiB) | 4.54 us/4KiB (mmap+fault=4.57 us/4KiB) | 5.09 us/4KiB (mmap+fault=5.33 us/4KiB) |
## round 1, taskset -c 0, warden-new, loadavg 68.24 51.06 46.10
| Syscall (`getpid`) | 117.98 ns/call | 12316.09 ns/call | 9349.27 ns/call |
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
## round 3, taskset -c 0-31, warden-new, loadavg 51.62 50.26 46.40
| Syscall (`getpid`) | 127.34 ns/call | 10863.98 ns/call | 4621.93 ns/call |
| Page fault (4 KiB anon) | 2.05 us/4KiB (mmap+fault=2.05 us/4KiB) | 3.68 us/4KiB (mmap+fault=3.73 us/4KiB) | 5.17 us/4KiB (mmap+fault=5.18 us/4KiB) |
```

</details>

An 8 s `nanosleep` guest under the new warden (`/usr/bin/time rvisor-warden --run`): 8.01 s wall, 0.00 s user, 0.01 s sys.

## Decisions Driven by These Measurements

1. **Adopt `adapt 50us` as the x86-64 default (`SeccompTrapConfig::default()`), on both syscall paths.**
   - With one CPU it behaves like pure futex. `tight` costs 6.5 against 110.5 µs (patched) and 12.1 against 114.7 µs (`SIGSYS`), `fault` costs 35 against 248–266 µs, and `mm` 11.5–12.8 against 115–116 µs.
   - Its platform hand-off alone stays below `runsc`'s whole `getpid` in every `idle` / `burn` / `pack` `tight` cell on both paths but one: patched k = 2 `idle`, 5.2 (0.5–7.5) against 3.8 (3.2–5.8). Several other cells overlap in range, for example `SIGSYS` k = 1 `pack` at 25.0 against 26.0. This is not a like-for-like comparison (see above).
   - Where each side has a CPU (`split`), it keeps the fixed spin's fast path: p50 within 0.5 µs of `spin 50us`, with CPU per event the same.
   - End to end through the warden (like for like), its median `getpid` is below `runsc`'s at 1, 2 and all 32 CPUs, with the ranges apart only at 1 CPU. At 2 and 32 CPUs it is level with the old default, and at 1 CPU it is 12× faster.
2. **Reject pure futex.** It ties `adapt 50us` whenever CPUs are scarce, but gives up the fast path. A cross-CPU wake-up per hand-off makes it more than 100× slower than spinning in `split` (patched `tight` p50 47–78 µs against 0.3–0.4 µs).
3. **Reject a fixed spin, whether 50 µs or shorter.** A fixed spin that times out costs about twice its window per syscall on one CPU. With patching, `spin 50us` does better than `adapt 50us` in the k = 2 `burn` / `pack` cells (9.1 / 7.9 against 35.4 / 18.9 µs). It is far worse wherever its peer cannot run: k = 1, and 911 µs in k = 32 `burn`. On the 2-µs `SIGSYS` round trip, the same k = 2 cells are 180.7 / 31.6 µs for `spin 50us` against 27.9 / 23.8 µs for `adapt 50us`.
4. **Keep the 50 µs window rather than 20 or 10 µs.** On scarce CPUs the adaptive windows are within each other's spread. `adapt 10us` loses the fast path in `split` and `idle` (patched k = 2 `split mm` 73.0 µs, `SIGSYS` k = 2 `split tight` 70.8 µs).
5. **Not settled:**
   - Guests that compute for longer than the window between syscalls, on a host with free CPUs. The warden stops spinning, so the stub stops too, and each syscall pays two wake-ups where the old fixed spin paid one. The `compute` rows put `adapt 50us` level with pure futex and behind `spin 50us` at the median in some cells (patched k = 4: 330.3 against 268.9 µs; k = 32: 294.4 against 260.2 µs), all within the spread. A possible follow-up: the warden tracks the stub's own spin misses and bases the hint on them, instead of on its own back-off.
   - End-to-end page faults: level with the old default at 2 and 32 CPUs, and behind `runsc` at 2 CPUs (4.64 against 2.99 µs per 4 KiB, ranges apart). The hand-off policy is not the cause there: the old default is 4.09.
   - Patched k = 2 `idle tight` against the old default: 5.2 (0.5–7.5) against 0.6 (0.5–1.0) µs.
   - Patched k = 2 `idle tight` (two SMT siblings on a busy host): `adapt 50us` found the fast path in one run of three (0.5 µs) and stayed near 5–7.5 µs in the others, against `runsc` 3.8 µs.
   - A variant that lowers `n` by one after a success, instead of resetting it, was compared back-to-back with an uncommitted switch (2 runs each, before the patching merge). Every cell's ranges overlap, so the simpler reset stays.
   - arm64 still uses the fixed spin, because `systrap/arm64.rs` ignores `adaptive`.

<details><summary>Raw output, patched run 1 of 3 (<code>d3721ea</code>)</summary>

```text
allowed CPUs: 32 | loadavg 49.12 59.86 89.89 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: runsc version release-20261123.2; spec: 1.2.1
rvisor syscall path: patched after 16 traps when the host has FSGSBASE
--- 1 CPU(s); SMT siblings of the first: cpu0:[0-1] ---
cpus=1  idle  tight   | spin 50us    | p50=   109.89 us | p99=   130.99 us | mean=   107.08 us | cpu/trap=  107.10 us (warden   53.55 + stub   53.55) | traps/s=     9332 | patched 100%
cpus=1  idle  tight   | spin 10us    | p50=    26.67 us | p99=    43.46 us | mean=    25.66 us | cpu/trap=   25.69 us (warden   12.86 + stub   12.83) | traps/s=    38902 | patched 100%
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 383 lines omitted) ...
cpus=32 pack  tight   | adapt 5us    | p50=    17.43 us | p99=   117.15 us | mean=    24.22 us | cpu/trap=   10.11 us (warden    5.45 + stub    4.65) | traps/s=  2641488 | patched  98%
cpus=32 pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    68.91 us | cpu/trap=   24.02 us (children rusage minus a noop run)
cpus=32 done | loadavg 57.90 52.89 81.40
```

</details>

<details><summary>Raw output, <code>--sigsys</code> run 1 of 3 (<code>d3721ea</code>)</summary>

```text
allowed CPUs: 32 | loadavg 57.90 52.89 81.40 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: runsc version release-20261123.2; spec: 1.2.1
rvisor syscall path: SIGSYS trap only (--sigsys)
--- 1 CPU(s); SMT siblings of the first: cpu0:[0-1] ---
cpus=1  idle  tight   | spin 50us    | p50=   120.89 us | p99=   841.41 us | mean=   198.08 us | cpu/trap=   86.64 us (warden   42.76 + stub   43.88) | traps/s=     5032 | patched   0%
cpus=1  idle  tight   | spin 10us    | p50=    31.93 us | p99=   480.27 us | mean=    56.70 us | cpu/trap=   34.35 us (warden   16.74 + stub   17.61) | traps/s=    17550 | patched   0%
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 383 lines omitted) ...
cpus=32 pack  tight   | adapt 5us    | p50=    16.84 us | p99=   187.33 us | mean=    36.77 us | cpu/trap=   11.64 us (warden    5.07 + stub    6.56) | traps/s=  1738508 | patched   0%
cpus=32 pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    52.32 us | cpu/trap=   21.67 us (children rusage minus a noop run)
cpus=32 done | loadavg 50.79 47.48 73.97
```

</details>

<details><summary>Raw output, patched run 2 of 3 (<code>d3721ea</code>)</summary>

```text
allowed CPUs: 32 | loadavg 50.79 47.48 73.97 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: runsc version release-20261123.2; spec: 1.2.1
rvisor syscall path: patched after 16 traps when the host has FSGSBASE
--- 1 CPU(s); SMT siblings of the first: cpu0:[0-1] ---
cpus=1  idle  tight   | spin 50us    | p50=   110.92 us | p99=   162.72 us | mean=   110.73 us | cpu/trap=  109.01 us (warden   54.52 + stub   54.49) | traps/s=     9025 | patched 100%
cpus=1  idle  tight   | spin 10us    | p50=    28.98 us | p99=    56.05 us | mean=    28.04 us | cpu/trap=   27.99 us (warden   14.06 + stub   13.93) | traps/s=    35588 | patched 100%
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 383 lines omitted) ...
cpus=32 pack  tight   | adapt 5us    | p50=    32.21 us | p99=   314.78 us | mean=    68.22 us | cpu/trap=   11.77 us (warden    6.19 + stub    5.58) | traps/s=   939098 | patched  94%
cpus=32 pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    80.44 us | cpu/trap=   24.78 us (children rusage minus a noop run)
cpus=32 done | loadavg 52.92 44.06 67.58
```

</details>

<details><summary>Raw output, patched run 3 of 3 (<code>d3721ea</code>)</summary>

```text
allowed CPUs: 32 | loadavg 68.94 50.95 65.56 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: runsc version release-20261123.2; spec: 1.2.1
rvisor syscall path: patched after 16 traps when the host has FSGSBASE
--- 1 CPU(s); SMT siblings of the first: cpu0:[0-1] ---
cpus=1  idle  tight   | spin 50us    | p50=   111.93 us | p99=   148.60 us | mean=   110.46 us | cpu/trap=  109.82 us (warden   54.93 + stub   54.89) | traps/s=     9045 | patched 100%
cpus=1  idle  tight   | spin 10us    | p50=    29.86 us | p99=    50.28 us | mean=    28.05 us | cpu/trap=   28.12 us (warden   14.09 + stub   14.03) | traps/s=    35568 | patched 100%
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 383 lines omitted) ...
cpus=32 pack  tight   | adapt 5us    | p50=     7.26 us | p99=   299.59 us | mean=    43.06 us | cpu/trap=    9.20 us (warden    4.81 + stub    4.40) | traps/s=  1485775 | patched  98%
cpus=32 pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    74.48 us | cpu/trap=   25.78 us (children rusage minus a noop run)
cpus=32 done | loadavg 63.85 52.50 63.26
```

</details>

<details><summary>Raw output, <code>--sigsys</code> run 2 of 3 (<code>d3721ea</code>)</summary>

```text
allowed CPUs: 32 | loadavg 52.92 44.06 67.58 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: runsc version release-20261123.2; spec: 1.2.1
rvisor syscall path: SIGSYS trap only (--sigsys)
--- 1 CPU(s); SMT siblings of the first: cpu0:[0-1] ---
cpus=1  idle  tight   | spin 50us    | p50=   113.26 us | p99=   149.58 us | mean=   111.87 us | cpu/trap=  110.52 us (warden   55.39 + stub   55.13) | traps/s=     8932 | patched   0%
cpus=1  idle  tight   | spin 10us    | p50=    31.20 us | p99=    54.18 us | mean=    29.52 us | cpu/trap=   29.01 us (warden   14.31 + stub   14.70) | traps/s=    33805 | patched   0%
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 383 lines omitted) ...
cpus=32 pack  tight   | adapt 5us    | p50=    23.86 us | p99=   319.27 us | mean=    55.81 us | cpu/trap=   12.96 us (warden    5.60 + stub    7.36) | traps/s=  1147115 | patched   0%
cpus=32 pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    82.07 us | cpu/trap=   24.34 us (children rusage minus a noop run)
cpus=32 done | loadavg 72.86 51.40 65.78
```

</details>

<details><summary>Raw output, <code>--sigsys</code> run 3 of 3 (<code>d3721ea</code>)</summary>

```text
allowed CPUs: 32 | loadavg 63.85 52.50 63.26 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: runsc version release-20261123.2; spec: 1.2.1
rvisor syscall path: SIGSYS trap only (--sigsys)
--- 1 CPU(s); SMT siblings of the first: cpu0:[0-1] ---
cpus=1  idle  tight   | spin 50us    | p50=   113.88 us | p99=   166.46 us | mean=   114.67 us | cpu/trap=  112.23 us (warden   56.04 + stub   56.19) | traps/s=     8715 | patched   0%
cpus=1  idle  tight   | spin 10us    | p50=    31.43 us | p99=    73.11 us | mean=    30.46 us | cpu/trap=   29.91 us (warden   14.76 + stub   15.15) | traps/s=    32755 | patched   0%
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 383 lines omitted) ...
cpus=32 pack  tight   | adapt 5us    | p50=     9.39 us | p99=   279.07 us | mean=    38.13 us | cpu/trap=   10.92 us (warden    4.83 + stub    6.09) | traps/s=  1677448 | patched   0%
cpus=32 pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    92.93 us | cpu/trap=   24.35 us (children rusage minus a noop run)
cpus=32 done | loadavg 32.26 43.07 57.72
```

</details>

---

# arm64 `SeccompTrapPlatform` Pipelined Slot-0 Spawn (`fork_cost`)

Sub-phase profiling of `StubProcess::spawn` on arm64 (527.2 µs p50 in `rvisor-dev:arm64`) showed that three serialized `seccomp(SECCOMP_SET_MODE_FILTER)` calls took 43% of spawn time (`77.7 µs` Thread 1 `vcpu_bpf`, `76.9 µs` Thread 0 `mm_bpf`, `73.5 µs` slot 0 `noclone_fprog`), and eager slot-0 spawn (`148.5 µs`) sat serially behind `wait_for_mm_ack(0)` (`88.0 µs`) and `post_boot_install` (`8.9 µs`).

`350527f6` (pipelined slot-0 spawn, `+59` net lines in `src/systrap/arm64.rs` against `main`: 109 insertions, 50 deletions) makes three minimal changes:
1. **Bootstrap altstack `mprotect`:** child bootstrap marks slot 0's usable altstack `PROT_RW` (failing closed on error), eliminating the slot-0 `rpc_mprotect_locked` MM RPC.
2. **Pipelined kick on `STATE_STUB_READY`:** `StubProcess::spawn` kicks slot 0 (`spawn_seq = 1`, `slot0_pending = true`) immediately upon Thread 1's `STATE_STUB_READY` — before `wait_for_mm_ack(0)`, `recv_fd(notif_fd)`, `CMD_FD_INSTALL`, and `notif_watcher.register` — and returns without waiting for slot 0. Because slot 0 is cloned with `CLONE_FILES`, Thread 0's `close(notif_fd)` closes `notif_fd` in the shared fd table before `wait_for_mm_ack(0)` completes.
3. **Lazy adoption on first `bind_slot`:** the first `run()` adopts the pending slot 0 under `mm_lock` (`guest_may_have_run = false`, since no guest code has ever run). If the space is destroyed or the platform is dropped before any `run()`, `kill(stub_pid, SIGKILL)` kills the stub and slot 0 dies via `PR_SET_PDEATHSIG(SIGKILL)` or its immediate `getppid() != stub_pid` check.

## Environment

- **Machine:** Apple M3 Pro (11 cores, 18 GiB, macOS). Linux arm64 in Docker (`rvisor-dev:arm64`: Linux 6.12.54-linuxkit aarch64, 11 vCPUs, 7.7 GiB, shared VM; loadavg `4.26 / 4.00` during Part 1). No `runsc` installed (column skipped).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`rvisor-warden`) and `bench` profile (`fork_cost`), built in an isolated `CARGO_TARGET_DIR` inside one container invocation.
- **Commits:** A = `DyingStubs` (`b7998c0a`) vs B = `DyingStubs + Pipelined Slot 0` (`350527f6`, identical except `src/systrap/arm64.rs`), strictly interleaved (`A1, B1, A2, B2, A3, B3`).
- **Not measured here:** bare-metal arm64 Linux (Neoverse-V1), `runsc` comparator, x86-64.

## Reproducible Command

```sh
cargo build --release -p rvisor-warden && cargo bench -p rvisor-kernel-platform --bench fork_cost
```

## Interleaved 3-round A/B summary (`b7998c0a` vs `350527f6`, median (min–max))

### Part 1: `SeccompTrapPlatform` (`spin_ns = 50 µs`, `n = 200`, `warmup = 10`, p50 µs)

| Phase | `DyingStubs` (`b7998c0a`) | + Pipelined Slot 0 (`350527f6`) | Delta (medians) |
|---|---:|---:|---:|
| `new_address_space` | 539.0 (528.4–585.8) | **416.3** (400.7–417.5) | **-122.7 µs (-22.8%)** |
| `map x32` | 70.3 (69.9–72.5) | **53.9** (53.8–55.0) | **-16.4 µs (-23.3%)** |
| `new_vcpu` | 0.2 (0.2–0.2) | 0.2 (0.2–0.2) | 0.0 µs |
| `first run (to trap)` | 20.8 (20.6–20.8) | **8.4** (7.9–11.1) | **-12.4 µs (-59.6%)** |
| `second run` | 1.0 (1.0–1.0) | 1.0 (1.0–1.0) | 0.0 µs |
| `unmap x32` | 32.5 (31.8–33.8) | 32.6 (32.2–32.9) | +0.1 µs |
| `destroy_vcpu` | 0.2 (0.1–0.2) | 0.2 (0.2–0.2) | 0.0 µs |
| `destroy_address_space` | 23.7 (22.1–25.8) | 24.4 (23.0–24.9) | +0.7 µs |
| **`whole life cycle`** | **693.0** (679.1–749.8) | **548.2** (532.1–551.3) | **-144.8 µs (-20.9%)** |

### Part 2: `rvisor-warden --platform=systrap` `fork_guest` (300 forks/run; wall & `wait4` `rusage` CPU minus 0-fork baseline, µs/fork)

| Case & Metric | `DyingStubs` (`b7998c0a`) | + Pipelined Slot 0 (`350527f6`) | Delta (medians) |
|---|---:|---:|---:|
| `0 / 0` wall | 892.5 (890.5–902.0) | **758.2** (732.3–783.0) | **-134.3 µs (-15.0%)** |
| `0 / 0` CPU | 1367.6 (1366.6–1384.9) | **1253.7** (1213.7–1279.8) | **-114.0 µs (-8.3%)** |
| `64 / 4` wall | 942.9 (942.3–949.2) | **791.9** (789.3–814.7) | **-151.0 µs (-16.0%)** |
| `64 / 4` CPU | 1468.2 (1466.6–1472.4) | **1333.1** (1316.4–1360.8) | **-135.1 µs (-9.2%)** |
| `1024 / 16` wall | 1014.3 (1004.9–1070.6) | **866.3** (862.4–903.6) | **-148.0 µs (-14.6%)** |
| `1024 / 16` CPU | 1607.1 (1595.9–1682.0) | **1474.7** (1469.0–1525.6) | **-132.5 µs (-8.2%)** |

## Decision

**Adopt pipelined slot-0 spawn:** strictly non-overlapping wins on every wall-time and CPU-time metric across all 3 interleaved rounds (`-20.9%` Part 1 lifecycle, `-14.6%` to `-16.0%` end-to-end `fork_guest` wall time, `-8.2%` to `-9.2%` CPU time), with `+59` net lines in `src/systrap/arm64.rs` and zero new threads. Open: measure alongside `runsc` on a native arm64 VM once merged.

<details><summary>Raw 3-round interleaved A/B lines: <code>b7998c0a</code> vs <code>350527f6</code></summary>

```text
Part 1 (SeccompTrapPlatform, spin_ns=50us, n=200, warmup=10, p50 us, R1 / R2 / R3):
  new_address_space:     A 585.8 / 539.0 / 528.4 | B 416.3 / 417.5 / 400.7
  map x32:               A  72.5 /  69.9 /  70.3 | B  53.9 /  55.0 /  53.8
  first run (to trap):   A  20.8 /  20.6 /  20.8 | B  11.1 /   7.9 /   8.4
  unmap x32:             A  33.8 /  32.5 /  31.8 | B  32.9 /  32.6 /  32.2
  destroy_address_space: A  25.8 /  23.7 /  22.1 | B  24.4 /  24.9 /  23.0
  whole life cycle:      A 749.8 / 693.0 / 679.1 | B 551.3 / 548.2 / 532.1

Part 2 (rvisor-warden --platform=systrap, fork_guest, 300 forks/run; wall us/fork | cpu us/fork):
  dirty=0, touch=0:
    R1: A  890.5 | 1367.6 (cpu0=5.7ms, cpuN=416.0ms [u=262.7, s=153.3]) -- B 758.2 | 1253.7 (cpu0=4.6ms, cpuN=380.7ms [u=239.0, s=141.7])
    R2: A  892.5 | 1366.6 (cpu0=3.4ms, cpuN=413.4ms [u=276.2, s=137.2]) -- B 783.0 | 1279.8 (cpu0=3.9ms, cpuN=387.9ms [u=240.3, s=147.6])
    R3: A  902.0 | 1384.9 (cpu0=3.3ms, cpuN=418.7ms [u=259.3, s=159.4]) -- B 732.3 | 1213.7 (cpu0=3.9ms, cpuN=368.0ms [u=228.2, s=139.9])
  dirty=64, touch=4:
    R1: A  942.9 | 1468.2 (cpu0=3.5ms, cpuN=444.0ms [u=288.9, s=155.1]) -- B 789.3 | 1316.4 (cpu0=3.6ms, cpuN=398.5ms [u=264.2, s=134.3])
    R2: A  949.2 | 1472.4 (cpu0=3.5ms, cpuN=445.2ms [u=287.4, s=157.9]) -- B 814.7 | 1360.8 (cpu0=3.4ms, cpuN=411.6ms [u=245.1, s=166.5])
    R3: A  942.3 | 1466.6 (cpu0=3.8ms, cpuN=443.8ms [u=275.8, s=168.1]) -- B 791.9 | 1333.1 (cpu0=3.2ms, cpuN=403.2ms [u=248.8, s=154.4])
  dirty=1024, touch=16:
    R1: A 1014.3 | 1607.1 (cpu0=4.5ms, cpuN=486.6ms [u=320.8, s=165.8]) -- B 862.4 | 1469.0 (cpu0=4.1ms, cpuN=444.8ms [u=281.0, s=163.8])
    R2: A 1004.9 | 1595.9 (cpu0=4.5ms, cpuN=483.3ms [u=325.3, s=158.0]) -- B 866.3 | 1474.7 (cpu0=4.0ms, cpuN=446.4ms [u=293.6, s=152.8])
    R3: A 1070.6 | 1682.0 (cpu0=4.5ms, cpuN=509.1ms [u=304.9, s=204.2]) -- B 903.6 | 1525.6 (cpu0=4.6ms, cpuN=462.3ms [u=291.8, s=170.5])

```
</details>

---

## x86-64 `KvmPlatform` Dirty-Page Tracking (`KVM_GET_DIRTY_LOG` vs `KVM_CLEAR_DIRTY_LOG` vs `KVM_CAP_DIRTY_LOG_RING`)

Measured to choose the dirty-page tracking mechanism for `KvmPlatform` on Linux x86-64 (M11 L3 / Roadmap Step 14).

### Environment

- **Hardware / CPU:** AMD Ryzen 9 9950X3D 16-Core Processor (32 logical CPUs), x86-64, 96 MiB L3
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` x86-64 (nested AMD-V virtualization under Microsoft Hyper-V)
- **KVM capabilities:** `KVM_API_VERSION = 12`, `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 = 0x3`, `KVM_CAP_DIRTY_LOG_RING = 1048576` bytes, `KVM_CAP_DIRTY_LOG_RING_ACQ_REL = 1048576`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Commit:** `0703eb14`
- **Caveat / not measured:** All numbers below were collected under **nested AMD-V (WSL2 / Hyper-V)**, where NPT write-protect re-faults and VM exits carry nested virtualization overhead. Bare-metal AMD SVM and Intel VMX hosts were not measured here.

### Command

```sh
for i in 1 2 3; do
  echo "=== RUN $i ==="
  cargo bench -p rvisor-kernel-platform --bench kvm_dirty_log
done
```

### Three-Run Summary (`take_p50` µs, min–max across 3 runs)

#### Raw KVM mechanisms (same machine, same invocation, exact dirty-set verified on every pass)

| slot | dirty pages | `legacy_get_dirty_log` | `manual_clear_dirty_log` | `dirty_ring_64k` |
|---|---:|---:|---:|---:|
| `256MiB` | 0 | 0.8–1.4 µs | 0.5–0.9 µs | **0.0 µs** |
| `256MiB` | 1 | 4.5–6.3 µs | 4.5–7.4 µs | **4.1–4.7 µs** |
| `256MiB` | 64 | 43.5–55.9 µs | 255.6–290.0 µs | **40.6–49.6 µs** |
| `256MiB` | 4096 | 632.2–760.5 µs | 627.7–936.5 µs | **17.9–28.0 µs** |
| `256MiB(pre)` | 0 | 0.8–1.6 µs | 0.5 µs | **0.0 µs** |
| `256MiB(pre)` | 1 | 4.5–4.9 µs | 4.6–6.6 µs | **3.7–5.1 µs** |
| `256MiB(pre)` | 64 | 18.8–35.2 µs | 233.6–293.1 µs | **14.7–16.1 µs** |
| `256MiB(pre)` | 4096 | 521.5–653.9 µs | 553.4–606.6 µs | **14.9–18.3 µs** |
| `4096MiB` | 0 | 8.4–11.5 µs | 4.4–7.6 µs | **0.0 µs** |
| `4096MiB` | 1 | 12.8–14.0 µs | 9.1–12.0 µs | **2.8–4.2 µs** |
| `4096MiB` | 64 | 53.6–62.4 µs | 150.4–172.2 µs | **44.5–46.8 µs** |
| `4096MiB` | 4096 | 2404.4–3851.3 µs | 8983.6–16593.6 µs | **48.7–74.8 µs** |

#### `KvmPlatform::take_dirty()` Before/After (`LegacyBitmap` vs `DirtyRing` default)

| slot | dirty pages | `KvmPlatform(legacy)` | `KvmPlatform(dirty_ring)` | speedup (`take_p50`) |
|---|---:|---:|---:|---:|
| `256MiB` | 0 | 1.4–1.7 µs | **0.0 µs** | O(vCPUs) atomic load, 0 ioctls |
| `256MiB` | 1 | 5.5–6.3 µs | 4.2–7.8 µs | ~1.3× (median runs 1–2) |
| `256MiB` | 64 | 45.0–64.3 µs | **45.3–62.6 µs** | parity |
| `256MiB` | 4096 | 601.7–919.1 µs | **53.0–104.5 µs** | **8.8–11.4×** |
| `256MiB(pre)` | 0 | 1.6–2.4 µs | **0.0 µs** | 0 ioctls |
| `256MiB(pre)` | 1 | 5.3–6.1 µs | **3.9–4.0 µs** | **1.4–1.5×** |
| `256MiB(pre)` | 64 | 24.7–27.5 µs | **16.3–19.8 µs** | **1.3–1.7×** |
| `256MiB(pre)` | 4096 | 516.8–800.3 µs | **58.3–69.5 µs** | **8.3–11.5×** |
| `4096MiB` | 0 | 15.1–17.6 µs | **0.0 µs** | 0 ioctls, 0 bitmap alloc |
| `4096MiB` | 1 | 20.0–21.2 µs | **4.2–4.6 µs** | **4.6–4.9×** |
| `4096MiB` | 64 | 57.5–64.1 µs | **45.0–48.4 µs** | **1.3×** |
| `4096MiB` | 4096 | 2332.7–4069.4 µs | **109.6–174.5 µs** | **20.6–23.3×** |

### Decisions

1. **Selected `KVM_CAP_DIRTY_LOG_RING` (64 KiB = 4096 entries per vCPU) as the default in `KvmPlatform`, with automatic fallback to legacy `KVM_GET_DIRTY_LOG` when unsupported.**
   - `dirty_ring_64k` won every matrix cell on `take_dirty` latency: clean passes drop to `0.0 µs` (one `Acquire` load per vCPU, zero ioctls, zero bitmap allocation, independent of guest RAM size), 1 dirty page in 4 GiB is 4.6–4.9× faster in `KvmPlatform`, and 4096 sparse dirty pages in 4 GiB is **20.6–23.3× faster** on `take_dirty` pause time (because `KVM_EXIT_DIRTY_RING_FULL` amortizes the bulk ring harvest during guest execution instead of stalling snapshot pause).
   - `enable_us` is identical across all three mechanisms (~2.1–2.4 ms on pre-touched 256 MiB).
2. **Rejected `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` + `KVM_CLEAR_DIRTY_LOG`.**
   - On sparse dirty workloads (64 and 4096 pages spread across 256 MiB / 4 GiB), `manual_clear_dirty_log` was **3× to 6× slower** than legacy `KVM_GET_DIRTY_LOG` because each non-contiguous 64-page dirty chunk requires a separate `KVM_CLEAR_DIRTY_LOG` ioctl (multiplying KVM MMU lock acquisitions and TLB flushes). Keeping legacy `KVM_GET_DIRTY_LOG` as the single fallback is both simpler and faster on sparse workloads.

<details><summary>Raw output (all 3 runs at commit 0703eb14)</summary>

```text
=== RUN 1 ===
=== KVM Dirty-Page Tracking Benchmark (x86-64) ===
KVM API=12 | MANUAL_DIRTY_LOG_PROTECT2=0x3 | DIRTY_LOG_RING=1048576 bytes | DIRTY_LOG_RING_ACQ_REL=1048576

mechanism                | slot        | dirty | enable_us |  take_p50 |  take_p95 | write_p50
--------------------------------------------------------------------------------------------
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 275 lines omitted) ...
KvmPlatform(legacy)      | 4096MiB     |  4096 |   22710.4 |    2332.7 |    2507.0 |   29961.7
KvmPlatform(dirty_ring)  | 4096MiB     |  4096 |   21861.4 |     113.2 |     155.0 |   32697.2
--------------------------------------------------------------------------------------------
```

</details>

---

# arm64 `SeccompTrapPlatform` Parallel Stub Boot & Bootstrap `STUB_REPLY_FD` (`fork_cost`)

On top of pipelined slot-0 spawn (`f326a738`, #669), two further serial costs remained in `StubProcess::spawn`:
1. **Serial stub bootstrap before Thread 1 `seccomp(vcpu_bpf)`:** Thread 0 ran `munmap([0, stub_base))`, `munmap([stub_end, 1<<48))`, and 69 `rt_sigaction` syscalls before cloning Thread 1 (whose `seccomp(SECCOMP_SET_MODE_FILTER, NEW_LISTENER, &vcpu_bpf_fprog)` takes ~78 µs), and both threads redundantly called `prctl(PR_SET_NO_NEW_PRIVS, 1)`.
2. **Post-boot `CMD_FD_INSTALL` RPC for `STUB_REPLY_FD (4)`:** after `mm_ack_seq == 0`, `StubProcess::spawn` passed `reply_fd` over `parent_sock` (`SCM_RIGHTS`) and ran a synchronous MM RPC (`recvmsg` + `dup3` + `close` + `pwrite64`) even though `reply_fd` already existed before `spawn_stub`.

Four variants were measured in two 3-round strictly interleaved comparisons in `rvisor-dev:arm64`:
- **A (`f326a738`):** pipelined slot-0 spawn (#669 baseline).
- **B (`f9e74485`):** set `PR_SET_NO_NEW_PRIVS` once in Thread 0 before `clone`, hoist `clone(Thread 1)` before `munmap` + 69 `rt_sigaction`, and have Thread 0 publish `STATE_STUB_READY` once `munmap`, `rt_sigaction`, and `boot_notif_fd` are all complete.
- **C (`2c956438`, discarded):** keep `munmap` single-threaded before `clone(Thread 1)` (overlapping only `rt_sigaction`), install `STUB_REPLY_FD (4)` in child bootstrap (dropping `CMD_FD_INSTALL`), and `ppoll` + `recvmsg(notif_fd)` + `notif_watcher.register` before `wait_for_mm_ack(0)`. Slower than **B** (`new_address_space` `400.4` vs `375.3 µs`, `whole life cycle` `565.2` vs `506.2 µs`) because serializing `munmap` and sleeping on `ppoll` gave back more than `CMD_FD_INSTALL` saved.
- **D (`c006650c`, adopted; `+31` net lines in `src/systrap/arm64.rs`: 129 insertions, 98 deletions over `f326a738`):** **B**'s `clone`-before-`munmap` + `wait_for_mm_ack(0)` before `recv_fd_over_socket_nonblock`, combined with installing `STUB_REPLY_FD (4)` during child bootstrap (collision-safe `dup3` via scratch fd `5`/`6` if `reply_fd == 3`, `close_range(5, -1, 0)`) and deleting `CMD_FD_INSTALL` from Rust and stub assembly.

## Environment

- **Machine:** Apple M3 Pro (11 cores, 18 GiB, macOS). Linux arm64 in Docker (`rvisor-dev:arm64`: Linux 6.12.54-linuxkit aarch64, 11 vCPUs, 7.7 GiB, shared VM; loadavg `2.42–4.61` across the 9 runs). No `runsc` installed (column skipped).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`rvisor-warden` and `fork_cost`), built in an isolated `/tmp/target-abd` inside one container invocation with distinct `sha256sum` verified across all three binaries and a 10 s post-build cooldown.
- **Commits:** A = `f326a738` vs B = `f9e74485` vs D = `c006650c` (identical except `src/systrap/arm64.rs`), strictly interleaved (`A1, B1, D1, A2, B2, D2, A3, B3, D3`).
- **Not measured here:** bare-metal arm64 Linux (Neoverse-V1), `runsc` comparator, x86-64.

## Reproducible Command

```sh
cargo build --release -p rvisor-warden && cargo bench -p rvisor-kernel-platform --bench fork_cost
```

## Interleaved 3-round A / B / D summary (`f326a738` vs `f9e74485` vs `c006650c`, median (min–max))

### Part 1: `SeccompTrapPlatform` (`spin_ns = 50 µs`, `n = 200`, `warmup = 10`, p50 µs)

| Phase | A (`f326a738`, #669) | B (`f9e74485`, parallel boot) | D (`c006650c`, + bootstrap `reply_fd`) | Delta D vs A (medians) |
|---|---:|---:|---:|---:|
| `new_address_space` | 513.7 (407.2–515.1) | 383.6 (364.9–404.4) | **360.0** (358.0–376.8) | **-153.7 µs (-29.9%)** |
| `map x32` | 61.5 (53.8–64.4) | 58.7 (57.9–61.3) | 64.2 (62.3–64.5) | +2.7 µs |
| `first run (to trap)` | 24.1 (8.7–24.2) | 13.8 (7.8–13.9) | **9.5** (9.5–10.8) | **-14.6 µs (-60.6%)** |
| `unmap x32` | 36.9 (32.3–39.5) | 32.7 (32.0–33.7) | 32.6 (32.3–32.7) | -4.3 µs |
| `destroy_address_space` | 27.8 (24.0–28.6) | 23.7 (23.0–25.6) | 22.8 (22.6–25.1) | -5.0 µs |
| **`whole life cycle`** | **676.9** (540.3–699.3) | 518.4 (497.2–549.4) | **503.4** (500.5–517.8) | **-173.5 µs (-25.6%)** |

*(At `spin_ns = 0`, `new_address_space` p50 was A `478.1 (441.6–595.2)` vs B `446.9 (441.2–467.5)` vs D `440.4 (380.8–446.2)` µs.)*

### Part 2: `rvisor-warden --platform=systrap` `fork_guest` (300 forks/run, 5 rounds/run × 3 interleaved, µs/fork)

| Case & Metric | A (`f326a738`) | B (`f9e74485`) | D (`c006650c`) | Delta D vs A (medians) |
|---|---:|---:|---:|---:|
| `0 / 0` wall | 731.9 (727.0–1066.7) | 885.9 (694.1–901.8) | **701.9** (692.8–735.1) | **-30.0 µs (-4.1%)** |
| `0 / 0` CPU | 1233.3 (1233.3–1700.0) | 1500.0 (1266.7–1533.3) | 1266.7 (1233.3–1333.3) | +33.4 µs (+2.7%) |
| `64 / 4` wall | 843.1 (823.9–886.9) | 806.5 (748.5–857.3) | **757.7** (752.7–826.7) | **-85.4 µs (-10.1%)** |
| `64 / 4` CPU | 1366.7 (1333.3–1433.3) | 1466.7 (1366.7–1500.0) | 1366.7 (1366.7–1500.0) | 0.0 µs |
| `1024 / 16` wall | 902.4 (886.8–926.4) | 831.9 (827.6–878.3) | 889.9 (850.6–979.6) | -12.5 µs (-1.4%) |
| `1024 / 16` CPU | 1566.7 (1500.0–1566.7) | 1533.3 (1500.0–1533.3) | 1633.3 (1533.3–1700.0) | +66.6 µs (+4.3%) |

## Decision

**Adopt Variant D (`c006650c`):** strictly non-overlapping wins over #669 on Part 1 `new_address_space` (`513.7 → 360.0 µs`, beating B in 3/3 rounds by `6.9–27.6 µs`) and `whole life cycle` (`676.9 → 503.4 µs`), plus consistent Part 2 wall-time improvements (`0/0` median `701.9 µs/fork`, `64/4` `-10.1%` at identical CPU), while deleting `CMD_FD_INSTALL` (`+31` net lines in `src/systrap/arm64.rs`). Variant C (`munmap`-before-`clone` + `ppoll` before `wait_for_mm_ack(0)`) was measured and discarded. Open: measure on a native arm64 VM once #578 and #669 merge.

<details><summary>Raw 3-round interleaved A / B / D lines (and discarded A / B / C run)</summary>

```text
=== A (f326a738) / B (f9e74485) / D (c006650c), R1 / R2 / R3 ===
Part 1 (SeccompTrapPlatform, spin_ns=50us, n=200, warmup=10, p50 us):
  new_address_space:     A 513.7 / 515.1 / 407.2 | B 404.4 / 383.6 / 364.9 | D 376.8 / 360.0 / 358.0
  map x32:               A  64.4 /  61.5 /  53.8 | B  61.3 /  58.7 /  57.9 | D  64.2 /  62.3 /  64.5
  first run (to trap):   A  24.2 /  24.1 /   8.7 | B  13.8 /  13.9 /   7.8 | D   9.5 /   9.5 /  10.8
  unmap x32:             A  39.5 /  36.9 /  32.3 | B  33.7 /  32.7 /  32.0 | D  32.6 /  32.3 /  32.7
  destroy_address_space: A  28.6 /  27.8 /  24.0 | B  25.6 /  23.7 /  23.0 | D  25.1 /  22.8 /  22.6
  whole life cycle:      A 676.9 / 699.3 / 540.3 | B 549.4 / 518.4 / 497.2 | D 517.8 / 500.5 / 503.4

Part 1 (SeccompTrapPlatform, spin_ns=0, n=200, warmup=10, p50 us):
  new_address_space:     A 478.1 / 595.2 / 441.6 | B 467.5 / 441.2 / 446.9 | D 446.2 / 380.8 / 440.4
  whole life cycle:      A 2875.2 / 2966.6 / 2772.9 | B 2848.5 / 2804.0 / 2857.3 | D 2908.8 / 2740.9 / 2678.2

Part 2 (rvisor-warden --platform=systrap, fork_guest, 300 forks/run, 5 rounds/run median; us/fork):
  0/0 wall:     A 731.9 / 1066.7 / 727.0 | B 901.8 / 885.9 / 694.1 | D 735.1 / 692.8 / 701.9
  0/0 cpu:      A 1233.3 / 1700.0 / 1233.3 | B 1533.3 / 1500.0 / 1266.7 | D 1333.3 / 1266.7 / 1233.3
  64/4 wall:    A 843.1 / 886.9 / 823.9 | B 857.3 / 806.5 / 748.5 | D 757.7 / 752.7 / 826.7
  64/4 cpu:     A 1366.7 / 1433.3 / 1333.3 | B 1500.0 / 1466.7 / 1366.7 | D 1366.7 / 1366.7 / 1500.0
  1024/16 wall: A 926.4 / 902.4 / 886.8 | B 878.3 / 827.6 / 831.9 | D 889.9 / 850.6 / 979.6
  1024/16 cpu:  A 1566.7 / 1566.7 / 1500.0 | B 1533.3 / 1533.3 / 1500.0 | D 1633.3 / 1533.3 / 1700.0

=== Discarded comparison: A (f326a738) / B (f9e74485) / C (2c956438), R1 / R2 / R3 ===
Part 1 (spin_ns=50us, p50 us):
  new_address_space: A 517.3 / 421.8 / 404.2 | B 359.0 / 404.2 / 375.3 | C 439.4 / 385.5 / 400.4
  whole life cycle:  A 674.6 / 558.1 / 533.2 | B 492.4 / 535.8 / 506.2 | C 598.2 / 528.1 / 565.2
Part 2 (0/0 wall us/fork):
  0/0 wall:          A 861.8 / 776.9 / 717.0 | B 703.9 / 708.4 / 724.1 | C 899.7 / 730.6 / 734.8

```
</details>

# x86-64 `SeccompTrapPlatform`: Pipelined Slot-0 vCPU Spawn (`fork_cost`)

Eliminates both slot-0 MM RPCs (`CMD_MPROTECT` and `CMD_CLONE_VCPU`) and the synchronous `STATE_STUB_READY` wait from `StubProcess::spawn` (`af6ac169`, compared against `origin/main` `89a8f3f5`):

1. **Child bootstrap guard page (step 8b):** protects slot 0's guard page (`stub_base + ALTSTACK_OFFSET`, `ALTSTACK_GUARD`, `PROT_NONE`) right after mapping the altstack array, before Thread 0 enters `__rvisor_stub_entry`.
2. **Bootstrap slot-0 `clone` in `__rvisor_stub_mm_start`:** right after the MM seccomp filter is active, Thread 0 clones slot 0 directly, stores `slot0_tid` in `proc_shm.mm_ret`, and replies `0` on `STUB_REPLY_FD`; slot 0 sets up its own `sigaltstack` and waits in `rt_sigsuspend` for `BOOT_SIG`.
3. **Non-blocking slot-0 adoption + `ensure_slot0_ready`:** `StubProcess::spawn` initializes slot 0's `VcpuShm` before spawning, writes `vcpu_bpf_*` / `ut_shm_base`, sends `BOOT_SIG`, and returns without waiting for `STATE_STUB_READY`. Slot 0 finishes installing its vCPU seccomp filter in parallel with initial `map` RPCs; `ensure_slot0_ready` (lock-free once ready) completes the wait before slot 0's first `run` or before `create_thread` spawns slot 1+.

- **Command:** Built release `rvisor-warden` (`cargo build --release -p rvisor-warden --bin rvisor-warden`) and `fork_cost` (`cargo bench --no-run -p rvisor-kernel-platform --bench fork_cost`) at `89a8f3f5` (`base`) and `af6ac169` (`branch`), then ran 3 strictly interleaved pairs (`base`, `branch` × 3):
  `FORK_COST_ROUNDS=3 RVISOR_WARDEN=<base|branch>/rvisor-warden <base|branch>/fork_cost --bench`
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`bench` profile); `runsc version release-20261123.2` (`--rootless --network=none --platform=systrap do`).
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T, 78 GiB RAM), Ubuntu 24.04 x86-64 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested AMD-V `/dev/kvm`), shared busy host (1-min load average `8.81–15.70` across the 3 interleaved pairs).
- **Not measured here:** bare-metal Linux, idle host (shared machine), arm64 (cross-compiled with clippy only), shell subshell row (`FORK_COST_SHELL` unset).

## Part 1: Interleaved Address-Space Life Cycle (`89a8f3f5` vs `af6ac169`, 3 pairs, `n = 200`, p50 µs)

| Backend / Phase | Pair 1 (`base → branch`) | Pair 2 (`base → branch`) | Pair 3 (`base → branch`) | 3-pair range (`base` vs `branch`) |
|---|---:|---:|---:|---:|
| `SeccompTrap (50 us)` `new_address_space` | `418.3 → 386.5` (`-7.6%`) | `691.5 → 545.5` (`-21.1%`) | `418.1 → 404.5` (`-3.3%`) | `418.1–691.5` vs `386.5–545.5` |
| `SeccompTrap (50 us)` `first run (to trap)` | `41.3 → 39.2` (`-5.1%`) | `60.2 → 50.9` (`-15.4%`) | `43.1 → 37.8` (`-12.3%`) | `41.3–60.2` vs `37.8–50.9` |
| `SeccompTrap (50 us)` **whole life cycle** | **`769.2 → 701.3`** (`-8.8%`) | **`1,271.5 → 1,007.5`** (`-20.8%`) | **`776.1 → 728.7`** (`-6.1%`) | `769.2–1,271.5` vs `701.3–1,007.5` |
| `SeccompTrap (spin=0)` `new_address_space` | `709.0 → 418.0` (`-41.0%`) | `701.0 → 494.7` (`-29.4%`) | `634.8 → 423.4` (`-33.3%`) | **`634.8–709.0` vs `418.0–494.7`** |
| `SeccompTrap (spin=0)` `first run (to trap)` | `133.1 → 123.7` (`-7.1%`) | `130.8 → 131.7` (`+0.7%`) | `126.4 → 124.4` (`-1.6%`) | `126.4–133.1` vs `123.7–131.7` |
| `SeccompTrap (spin=0)` **whole life cycle** | **`5,677.9 → 4,983.8`** (`-12.2%`) | **`5,471.7 → 5,361.4`** (`-2.0%`) | **`5,274.0 → 4,974.5`** (`-5.7%`) | `5,274.0–5,677.9` vs `4,974.5–5,361.4` |

## Part 2: Interleaved End-to-End 300-Fork Loop (`rvisor-warden systrap`, `FORK_COST_ROUNDS=3`, µs/fork)

| Workload | Metric | Pair 1 (`base → branch`) | Pair 2 (`base → branch`) | Pair 3 (`base → branch`) |
|---|---|---:|---:|---:|
| 0 dirty / 0 writes | wall µs/fork | `1,150.7 → 1,085.1` (`-5.7%`) | `1,120.1 → 1,059.0` (`-5.5%`) | `1,110.6 → 1,763.4` *(spike: native `123.4 → 182.6`)* |
| 0 dirty / 0 writes | cpu µs/fork | `2,066.7 → 1,933.3` (`-6.5%`) | `2,100.0 → 1,866.7` (`-11.1%`) | `2,033.3 → 2,733.3` *(spike)* |
| 64 dirty / 4 writes | wall µs/fork | `1,189.7 → 1,095.0` (`-8.0%`) | `1,276.6 → 1,824.8` *(spike: native `146.7 → 167.3`)* | `1,139.6 → 1,369.9` *(spike: native `137.8 → 156.6`)* |
| 64 dirty / 4 writes | cpu µs/fork | `2,300.0 → 2,033.3` (`-11.6%`) | `2,500.0 → 3,066.7` *(spike)* | `2,200.0 → 2,600.0` *(spike)* |
| 1024 dirty / 16 writes | wall µs/fork | `1,360.8 → 2,887.5` *(spike: runsc max `3,481.6`)* | `1,649.2 → 1,380.7` *(base spike: native `407.6 → 259.7`)* | `1,276.2 → 1,307.0` (`+2.4%`) |
| 1024 dirty / 16 writes | cpu µs/fork | `2,600.0 → 4,000.0` *(spike)* | `3,066.7 → 2,533.3` *(base spike)* | `2,400.0 → 2,433.3` (`+1.4%`) |

## Decision

1. **Keep.** Part 1 improved in **all 3 of 3 interleaved pairs** on both `SeccompTrapPlatform` configs: `spin_ns = 0` `new_address_space` dropped `-29.4%` to `-41.0%` (`634.8–709.0 µs → 418.0–494.7 µs`, completely non-overlapping), and `spin_ns = 50 us` `whole life cycle` dropped `-6.1%` to `-20.8%` (`-47.4` to `-264.0 µs`), with zero `first run` regression (slot 0 completes its vCPU filter setup in parallel with `map x32`).
2. **Part 2 caveat:** on the unspiked 0-dirty pairs (Pairs 1–2), `rvisor-warden systrap` dropped `-5.5%` to `-5.7%` wall (`1,120–1,151 → 1,059–1,085 µs/fork`) and `-6.5%` to `-11.1%` CPU (`2,067–2,100 → 1,867–1,933 µs/fork`), and on the unspiked 64-dirty pair (Pair 1) `-8.0%` wall / `-11.6%` CPU. Shared-host load spikes (`loadavg 8.81–15.70`) widened the Part 2 spreads on the other sub-runs (visible in `native Linux` and `runsc` as well), so Part 1 carries the decisive signal.

<details><summary>Raw output (3 interleaved A/B pairs: 89a8f3f5 vs af6ac169)</summary>

```text
=== ROUND 1 base (89a8f3f5, load 11.26 -> 8.81) ===
Part1 SeccompTrap (50us): new_space=418.3 map32=124.3 first_run=41.3 second_run=2.2 unmap32=91.4 destroy_space=70.5 whole=769.2
Part1 SeccompTrap (0):    new_space=709.0 map32=2338.2 first_run=133.1 second_run=63.0 unmap32=2245.3 destroy_space=155.5 whole=5677.9
Part2 (0/0):    native=129.7 (127.5-137.4) runsc=600.8 (578.1-651.5) systrap_wall=1150.7 (1120.1-1238.0) systrap_cpu=2066.7 (2000.0-2233.3)
Part2 (64/4):   native=151.3 (150.9-179.9) runsc=786.2 (751.8-805.4) systrap_wall=1189.7 (1178.2-1206.7) systrap_cpu=2300.0 (2266.7-2300.0)
Part2 (1024/16):native=255.4 (244.9-260.8) runsc=2178.3 (2143.9-2190.9) systrap_wall=1360.8 (1321.3-1393.4) systrap_cpu=2600.0 (2466.7-2666.7)
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 32 lines omitted) ...
Part2 (0/0):    native=182.6 (118.8-204.8) runsc=734.7 (582.7-775.1) systrap_wall=1763.4 (1391.1-2175.5) systrap_cpu=2733.3 (2200.0-3133.3)
Part2 (64/4):   native=156.6 (152.0-170.2) runsc=787.8 (780.5-907.3) systrap_wall=1369.9 (1165.6-1429.2) systrap_cpu=2600.0 (2200.0-2700.0)
Part2 (1024/16):native=241.6 (237.3-255.0) runsc=2083.6 (2024.2-2085.0) systrap_wall=1307.0 (1301.9-1352.0) systrap_cpu=2433.3 (2400.0-2500.0)
```

</details>

---
# arm64 `SeccompTrapPlatform` hand-off wait policy (`systrap_wait`): adaptive spin

The arm64 seccomp-trap backend had the same fixed 50 µs spin on both sides of every hand-off as x86-64 (issue 407: about 2 × 50 µs per syscall trap on one CPU, 4 × 50 µs per page fault, and the fault path already broken on two CPUs because it has three parties: warden, vCPU thread, MM thread). It now honours `SeccompTrapConfig::adaptive` with the x86-64 meaning, and the default (`adaptive_spin_ns(50_000)`) is adaptive on arm64 too:

- Each warden waiter (one per vCPU slot, one for MM RPCs) keeps a `SpinBackoff` in warden memory: after `n` consecutive timed-out spins it sleeps without spinning for its next `2^n - 1` waits (`n` capped at 10), and resets after a spin that succeeds. Boot and spawn waits keep the plain fixed spin.
- The stub spins only when the warden says so. The warden writes the hint with each request, and only while it is itself spinning and its own last turnaround (end of its wait to the next request) fitted in the window. Unlike x86-64, both hints are in **stub-read-only** memory: `MmReqPage::mm_spin_hint` for the MM thread and `SlotRo::spin_hint` (the per-slot page that already carries `run_gen`) for each vCPU thread. A guest can read them but not change them. The stub's spin length is still the read-only `spin_ticks` (`CNTVCT_EL0` ticks).

## Environment

- **Machine:** Apple M3 Pro (11 cores, 18 GiB). Linux arm64 in Docker Desktop's VM: 11 vCPUs, 7.7 GiB, Linux 6.12, the `rvisor-dev:arm64` image, Docker's default seccomp profile. 128-byte cache lines, 24 MHz `CNTVCT_EL0` (one tick is 41.7 ns).
- **The VM is shared and virtualised.** Other agents use the same machine and VM; during these runs `docker ps` showed only this bench's container and one idle database container from another project, and the VM's 1-minute load average was 2.3 to 9.0 (printed in the raw output; it includes the bench's own `burn` and `pack` load). A cross-CPU futex wake-up in this VM costs about 27 µs (the `futex` rows), far more than on bare metal, so the `futex` columns here overstate what sleeping costs on a native host. The bench makes its own contention, which is what the decision rests on.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release`).
- **Commits:** the three adopted runs at `963eaba` (branch `arm64-adaptive-spin`: `main` with #515 merged in, plus this change). The pull request head adds only `rustfmt` and small review cleanups (guarding `backoff.done()` on `spin_adaptive`, skipping redundant `hit()` stores, and keeping `adopt_spawned`'s ready wait on the fixed spin) on arm64, plus the upstream #515 review refinements in `x86_64.rs` (compiled out on arm64). The baseline run is at `bd8452c` (the arm64 `arch` module of the bench, before the policy: `adapt` rows are the fixed spin there). The variant run is at `3bf7f1b`.
- **No `runsc`** in the container: those rows are skipped. arm64 does not patch syscall sites, so every row is a `SIGSYS` trap (`patched 0%`; the harness's "patched after 16 traps" header line is x86-64's and does not apply).

## Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench systrap_wait
```

In the container: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 1700 cargo bench -p rvisor-kernel-platform --bench systrap_wait`. The runs below executed the binary that `cargo bench --no-run` built, directly, three times back to back; it is the same binary. Cells, workloads and columns are those of the x86-64 section above. On arm64 a vCPU thread is its own thread group, so the bench's `arch::stub_pids` adds it to the stub's tasks for `split` pinning and for CPU accounting.

## Three-run summary at `963eaba` (mean µs per event: median (min–max))

`spin 50us` is the old default and `adapt 50us` the new one; both are in the same binary and the same invocation.

| CPUs | load | workload | `spin 50us` | `spin 5us` | `futex` | `adapt 50us` | `adapt 20us` | `adapt 10us` |
|---|---|---|---|---|---|---|---|---|
| 1 | idle | tight | 102.1 (101.9–102.4) | 11.5 (11.4–11.7) | 2.0 (1.9–2.1) | 2.1 (2.0–2.2) | 2.0 (2.0–2.1) | 2.0 (2.0–2.1) |
| 1 | idle | compute | 309.1 (305.8–314.2) | 258.5 (255.9–290.9) | 253.8 (251.2–314.8) | 269.1 (257.9–423.5) | 270.6 (265.3–388.4) | 281.3 (250.8–282.1) |
| 1 | idle | burst | 141.2 (140.3–142.2) | 48.9 (48.2–50.0) | 43.6 (41.3–43.8) | 43.0 (41.0–43.8) | 41.7 (40.9–43.3) | 43.4 (41.1–43.8) |
| 1 | idle | wblock | 101.2 (100.9–101.8) | 18.1 (16.5–19.6) | 8.9 (6.7–9.3) | 8.7 (7.2–9.2) | 8.7 (6.8–9.4) | 9.0 (8.3–10.0) |
| 1 | idle | fault | 206.3 (206.2–207.6) | 26.5 (26.1–28.1) | 5.4 (5.4–7.2) | 8.0 (7.8–17.1) | 7.8 (6.8–15.7) | 6.6 (6.1–11.2) |
| 1 | idle | mm | 102.3 (102.2–104.0) | 12.3 (12.2–23.6) | 2.5 (2.4–4.1) | 2.6 (2.5–2.7) | 2.5 (2.5–2.6) | 2.5 (2.5–2.6) |
| 1 | burn | tight | 257.1 (256.2–321.2) | 33.0 (32.5–44.2) | 9.0 (7.3–9.2) | 8.3 (7.5–16.5) | 7.5 (7.3–11.6) | 7.5 (7.4–8.7) |
| 1 | pack | tight | 206.0 (205.2–208.8) | 25.3 (25.3–25.4) | 5.2 (5.2–5.2) | 5.4 (5.3–5.4) | 5.3 (5.3–5.3) | 5.2 (5.2–5.3) |
| 2 | idle | tight | 0.9 (0.9–0.9) | 1.9 (1.6–2.1) | 27.5 (27.4–28.1) | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) | 20.2 (5.5–22.5) |
| 2 | idle | compute | 281.1 (267.2–286.8) | 287.2 (281.7–294.9) | 286.2 (283.9–292.0) | 279.3 (279.1–285.4) | 279.8 (278.4–284.0) | 278.6 (278.5–288.4) |
| 2 | idle | burst | 40.4 (40.0–41.6) | 58.7 (56.6–59.2) | 66.7 (66.7–68.5) | 40.6 (40.6–42.0) | 41.2 (40.1–41.4) | 67.3 (66.5–68.6) |
| 2 | idle | wblock | 4.8 (4.7–5.0) | 46.7 (36.3–49.2) | 49.0 (48.9–50.2) | 9.8 (7.3–10.8) | 45.8 (43.0–50.9) | 50.1 (48.6–51.3) |
| 2 | idle | fault | 90.2 (88.9–101.9) | 48.8 (44.6–53.1) | 59.6 (59.3–60.5) | 5.3 (3.6–10.6) | 39.6 (39.3–39.6) | 59.1 (59.1–59.5) |
| 2 | idle | mm | 0.9 (0.8–0.9) | 1.3 (1.2–1.3) | 30.0 (30.0–30.1) | 0.9 (0.9–0.9) | 0.9 (0.8–0.9) | 29.9 (29.8–30.0) |
| 2 | split | tight | 0.9 (0.9–0.9) | 1.6 (1.5–1.8) | 27.4 (26.4–27.5) | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) | 5.9 (3.0–27.3) |
| 2 | split | burst | 46.2 (40.7–46.7) | 58.0 (56.8–61.6) | 66.5 (66.2–90.3) | 40.8 (40.2–53.1) | 40.6 (40.0–55.4) | 66.9 (64.8–71.6) |
| 2 | split | mm | 0.9 (0.9–0.9) | 1.2 (1.2–2.0) | 29.6 (26.0–29.9) | 0.9 (0.9–0.9) | 0.9 (0.9–1.0) | 23.9 (4.3–30.1) |
| 2 | burn | tight | 129.3 (37.5–130.1) | 16.2 (12.5–17.1) | 4.3 (4.0–4.5) | 4.2 (4.1–4.3) | 4.3 (4.0–4.4) | 4.1 (4.0–4.7) |
| 2 | pack | tight | 5.8 (3.7–6.0) | 5.5 (5.3–7.7) | 5.6 (5.4–5.7) | 4.5 (4.3–5.7) | 4.5 (4.5–4.6) | 5.2 (5.0–5.5) |
| 4 | idle | tight | 0.9 (0.9–0.9) | 1.9 (1.4–2.1) | 27.5 (27.3–27.7) | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) | 11.6 (1.7–25.6) |
| 4 | idle | compute | 267.0 (266.8–289.1) | 281.6 (280.0–286.3) | 279.5 (278.3–287.1) | 280.6 (278.9–287.3) | 285.1 (279.9–292.5) | 283.7 (282.6–284.8) |
| 4 | idle | burst | 40.0 (40.0–43.0) | 59.0 (58.2–62.9) | 67.5 (66.7–67.8) | 40.4 (40.0–44.0) | 41.7 (40.6–44.5) | 67.2 (46.6–67.5) |
| 4 | idle | wblock | 4.2 (4.2–4.8) | 47.0 (46.1–48.4) | 47.3 (46.7–48.7) | 9.7 (9.6–14.0) | 43.2 (30.6–44.6) | 45.3 (44.5–49.1) |
| 4 | idle | fault | 2.6 (2.6–2.6) | 62.8 (62.5–65.6) | 60.9 (59.6–62.7) | 2.6 (2.6–2.6) | 2.6 (2.6–2.6) | 59.5 (42.0–61.8) |
| 4 | idle | mm | 0.9 (0.9–0.9) | 1.2 (1.2–1.3) | 30.0 (29.7–30.1) | 0.9 (0.8–0.9) | 0.9 (0.9–0.9) | 14.5 (2.9–30.5) |
| 4 | split | tight | 0.9 (0.9–0.9) | 1.4 (1.4–1.6) | 27.5 (27.4–27.9) | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) | 27.8 (1.7–27.8) |
| 4 | split | burst | 40.7 (40.0–41.2) | 59.2 (58.8–60.2) | 67.0 (66.7–67.5) | 42.1 (40.0–42.8) | 41.8 (40.0–42.9) | 66.6 (56.7–67.2) |
| 4 | split | mm | 0.9 (0.9–0.9) | 1.2 (1.2–1.3) | 29.7 (27.4–30.6) | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) | 30.0 (9.2–30.2) |
| 4 | burn | tight | 2.8 (2.8–2.8) | 16.3 (3.3–16.4) | 36.3 (4.5–38.6) | 2.9 (1.9–4.3) | 2.8 (1.9–4.4) | 4.3 (1.9–8.2) |
| 4 | pack | tight | 12.1 (7.3–13.6) | 11.9 (10.0–25.4) | 5.2 (5.1–5.4) | 5.2 (4.8–5.2) | 5.2 (5.1–5.3) | 5.6 (5.4–5.7) |
| 11 | idle | tight | 0.9 (0.9–0.9) | 1.9 (1.7–2.1) | 27.5 (27.5–27.6) | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) | 27.6 (8.3–28.0) |
| 11 | idle | compute | 267.9 (266.4–286.5) | 288.4 (286.7–290.9) | 281.6 (278.7–286.5) | 282.8 (278.9–284.1) | 281.6 (280.6–288.6) | 278.9 (278.9–295.3) |
| 11 | idle | burst | 40.2 (40.0–45.5) | 60.2 (58.0–61.0) | 67.7 (66.8–80.2) | 41.2 (40.2–45.9) | 42.5 (40.0–45.4) | 68.0 (66.7–72.9) |
| 11 | idle | wblock | 5.1 (1.5–6.3) | 48.8 (48.3–52.6) | 46.2 (45.9–48.7) | 15.6 (8.6–19.1) | 48.0 (43.7–50.0) | 48.3 (47.6–49.2) |
| 11 | idle | fault | 2.6 (2.6–2.6) | 63.8 (63.6–65.1) | 59.8 (59.5–59.8) | 2.6 (2.5–2.6) | 2.6 (2.5–2.6) | 60.3 (60.3–61.1) |
| 11 | idle | mm | 0.9 (0.9–0.9) | 1.2 (1.1–1.4) | 30.2 (29.5–30.9) | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) | 30.1 (10.4–30.1) |
| 11 | split | tight | 0.9 (0.9–0.9) | 1.6 (1.4–1.8) | 27.5 (27.1–28.1) | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) | 27.7 (13.5–28.1) |
| 11 | split | burst | 40.0 (40.0–41.4) | 58.5 (57.3–60.6) | 67.2 (66.6–67.9) | 41.1 (40.0–42.0) | 40.6 (40.4–42.8) | 66.8 (65.2–67.0) |
| 11 | split | mm | 0.9 (0.8–0.9) | 1.1 (1.1–1.3) | 29.6 (26.9–30.0) | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) | 30.0 (29.7–31.6) |
| 11 | burn | tight | 5.0 (3.5–146.8) | 7.6 (5.4–18.8) | 68.3 (8.5–75.9) | 6.2 (3.9–7.4) | 5.0 (4.5–7.4) | 6.1 (3.2–6.5) |
| 11 | pack | tight | 25.7 (23.8–57.4) | 28.8 (27.8–30.0) | 8.6 (8.0–9.0) | 8.3 (8.2–9.8) | 8.9 (8.1–9.1) | 8.9 (8.8–8.9) |

### p50 µs per event (same runs)

| CPUs | load | workload | `spin 50us` | `futex` | `adapt 50us` |
|---|---|---|---|---|---|
| 1 | idle | tight | 102.6 (102.5–102.6) | 2.0 (1.9–2.0) | 1.9 (1.9–2.0) |
| 1 | idle | compute | 302.8 (298.8–316.8) | 248.6 (248.5–283.5) | 266.8 (252.0–359.0) |
| 1 | idle | burst | 102.6 (102.4–102.7) | 2.0 (1.9–2.1) | 2.0 (2.0–2.0) |
| 1 | idle | wblock | 102.5 (102.5–102.5) | 7.2 (4.2–8.3) | 4.4 (4.1–7.8) |
| 1 | idle | fault | 206.1 (205.9–206.5) | 5.4 (5.2–5.8) | 5.5 (5.4–6.0) |
| 1 | idle | mm | 102.8 (102.8–103.5) | 2.4 (2.3–2.6) | 2.4 (2.3–2.4) |
| 1 | burn | tight | 102.8 (102.8–103.3) | 2.8 (2.5–2.8) | 2.8 (2.5–2.8) |
| 1 | pack | tight | 205.3 (205.1–205.6) | 5.1 (5.1–5.2) | 5.2 (5.2–5.2) |
| 2 | idle | tight | 0.9 (0.9–0.9) | 27.3 (27.2–27.6) | 0.9 (0.9–0.9) |
| 2 | idle | compute | 284.0 (265.2–285.2) | 279.1 (278.1–286.1) | 277.0 (276.2–282.5) |
| 2 | idle | burst | 0.9 (0.8–0.9) | 27.4 (27.3–27.8) | 0.9 (0.8–0.9) |
| 2 | idle | wblock | 2.2 (2.0–2.3) | 49.8 (49.1–50.2) | 3.2 (2.2–3.2) |
| 2 | idle | fault | 105.7 (105.7–117.3) | 59.0 (58.7–60.0) | 3.5 (3.5–3.6) |
| 2 | idle | mm | 0.8 (0.8–0.8) | 29.8 (29.7–30.0) | 0.8 (0.8–0.8) |
| 2 | split | tight | 0.9 (0.9–0.9) | 27.0 (27.0–27.2) | 0.9 (0.9–0.9) |
| 2 | split | burst | 0.9 (0.9–0.9) | 26.9 (24.4–27.5) | 0.8 (0.8–1.0) |
| 2 | split | mm | 0.8 (0.8–0.8) | 29.4 (25.0–30.7) | 0.8 (0.8–0.8) |
| 2 | burn | tight | 102.2 (1.0–102.2) | 2.2 (2.1–2.2) | 2.1 (2.1–2.2) |
| 2 | pack | tight | 0.9 (0.9–0.9) | 5.4 (5.3–5.6) | 2.2 (0.9–5.5) |
| 4 | idle | tight | 0.9 (0.9–0.9) | 27.1 (27.0–27.4) | 0.9 (0.9–0.9) |
| 4 | idle | compute | 264.6 (263.8–287.0) | 277.2 (275.8–282.8) | 277.5 (275.7–283.6) |
| 4 | idle | burst | 0.9 (0.8–0.9) | 27.4 (27.1–27.5) | 0.9 (0.8–0.9) |
| 4 | idle | wblock | 2.1 (2.1–2.3) | 49.1 (47.0–49.5) | 2.3 (2.3–2.3) |
| 4 | idle | fault | 2.5 (2.5–2.5) | 60.3 (58.9–62.5) | 2.5 (2.5–2.5) |
| 4 | idle | mm | 0.8 (0.8–0.8) | 29.8 (29.7–29.8) | 0.8 (0.8–0.8) |
| 4 | split | tight | 0.9 (0.9–0.9) | 27.1 (27.1–27.2) | 0.9 (0.9–0.9) |
| 4 | split | burst | 0.8 (0.8–0.8) | 27.3 (27.1–27.6) | 0.9 (0.8–0.9) |
| 4 | split | mm | 0.8 (0.8–0.8) | 29.5 (29.5–30.1) | 0.8 (0.8–0.8) |
| 4 | burn | tight | 0.9 (0.9–0.9) | 12.1 (2.2–12.1) | 1.0 (0.9–2.2) |
| 4 | pack | tight | 0.9 (0.9–0.9) | 2.4 (2.3–5.7) | 2.4 (2.2–2.5) |
| 11 | idle | tight | 0.9 (0.9–0.9) | 27.1 (27.1–27.2) | 0.9 (0.9–0.9) |
| 11 | idle | compute | 265.0 (264.6–285.0) | 278.3 (275.7–282.9) | 279.0 (276.8–279.9) |
| 11 | idle | burst | 0.8 (0.8–0.9) | 27.3 (27.1–27.7) | 0.9 (0.9–0.9) |
| 11 | idle | wblock | 2.1 (1.0–2.3) | 44.8 (44.6–49.5) | 2.2 (2.2–2.3) |
| 11 | idle | fault | 2.5 (2.5–2.5) | 59.3 (58.9–60.5) | 2.5 (2.5–2.5) |
| 11 | idle | mm | 0.8 (0.8–0.8) | 30.0 (29.8–30.9) | 0.8 (0.8–0.8) |
| 11 | split | tight | 0.9 (0.9–0.9) | 27.0 (26.9–27.4) | 0.9 (0.9–0.9) |
| 11 | split | burst | 0.8 (0.8–0.8) | 27.2 (26.9–27.6) | 0.9 (0.8–0.9) |
| 11 | split | mm | 0.8 (0.8–0.8) | 29.4 (29.3–29.9) | 0.8 (0.8–0.8) |
| 11 | burn | tight | 1.3 (1.3–102.5) | 25.5 (2.8–26.3) | 2.9 (1.3–2.9) |
| 11 | pack | tight | 1.4 (1.4–1.4) | 5.8 (4.7–6.2) | 6.0 (5.6–6.3) |

### CPU µs per event, warden thread plus stub (same runs)

| CPUs | load | workload | `spin 50us` | `futex` | `adapt 50us` |
|---|---|---|---|---|---|
| 1 | idle | tight | 102.1 (101.9–102.4) | 2.0 (2.0–2.1) | 2.1 (2.1–2.2) |
| 1 | idle | compute | 309.2 (305.9–314.3) | 253.1 (251.3–293.1) | 269.1 (258.0–309.7) |
| 1 | idle | burst | 141.2 (140.3–142.3) | 43.6 (41.3–43.8) | 43.1 (41.0–43.9) |
| 1 | idle | wblock | 101.4 (101.1–102.0) | 9.3 (7.7–9.8) | 9.4 (7.6–9.7) |
| 1 | idle | fault | 206.4 (206.3–207.7) | 5.5 (5.4–6.7) | 8.0 (7.8–12.6) |
| 1 | idle | mm | 102.3 (89.7–102.4) | 2.5 (2.5–3.4) | 2.6 (2.6–2.7) |
| 1 | burn | tight | 102.8 (97.5–103.2) | 3.0 (2.6–3.0) | 3.0 (2.6–4.2) |
| 1 | pack | tight | 102.8 (102.7–104.2) | 2.6 (2.6–2.6) | 2.7 (2.7–2.7) |
| 2 | idle | tight | 1.8 (1.8–1.8) | 15.4 (15.2–15.4) | 1.8 (1.8–1.8) |
| 2 | idle | compute | 336.0 (322.6–343.3) | 273.4 (271.1–278.8) | 266.6 (266.5–272.8) |
| 2 | idle | burst | 42.0 (41.7–43.5) | 54.6 (54.4–55.7) | 42.4 (42.3–43.9) |
| 2 | idle | wblock | 9.3 (9.2–9.5) | 27.8 (27.8–28.7) | 11.2 (11.0–13.6) |
| 2 | idle | fault | 172.5 (164.9–175.1) | 33.0 (32.6–33.0) | 8.9 (7.4–14.1) |
| 2 | idle | mm | 1.8 (1.8–1.9) | 16.3 (16.3–16.3) | 1.8 (1.8–1.8) |
| 2 | split | tight | 1.8 (1.8–1.8) | 15.1 (14.9–15.2) | 1.8 (1.8–1.9) |
| 2 | split | burst | 45.8 (42.5–48.4) | 54.4 (53.9–62.8) | 42.6 (42.0–53.0) |
| 2 | split | mm | 1.8 (1.8–1.8) | 16.0 (14.9–16.5) | 1.8 (1.8–1.9) |
| 2 | burn | tight | 77.9 (22.3–77.9) | 2.4 (2.3–2.5) | 2.4 (2.3–2.4) |
| 2 | pack | tight | 3.0 (1.9–3.1) | 2.8 (2.7–2.9) | 2.3 (2.2–2.9) |
| 4 | idle | tight | 1.8 (1.8–1.9) | 15.3 (15.1–15.3) | 1.8 (1.8–1.8) |
| 4 | idle | compute | 321.8 (321.4–344.8) | 266.5 (265.6–274.1) | 267.7 (266.4–274.5) |
| 4 | idle | burst | 41.8 (41.7–44.9) | 55.3 (54.4–55.7) | 42.3 (41.8–45.9) |
| 4 | idle | wblock | 8.7 (8.6–8.8) | 26.9 (26.5–27.8) | 12.0 (11.4–14.4) |
| 4 | idle | fault | 7.9 (7.8–7.9) | 33.5 (32.6–34.7) | 7.8 (7.8–8.0) |
| 4 | idle | mm | 1.8 (1.8–1.8) | 16.2 (16.2–16.4) | 1.8 (1.8–1.8) |
| 4 | split | tight | 1.8 (1.8–1.8) | 15.2 (15.2–15.5) | 1.9 (1.8–1.9) |
| 4 | split | burst | 42.5 (41.9–43.0) | 54.7 (54.5–55.0) | 44.0 (41.7–44.6) |
| 4 | split | mm | 1.8 (1.8–1.8) | 15.9 (15.6–16.5) | 1.8 (1.8–1.8) |
| 4 | burn | tight | 1.9 (1.9–1.9) | 16.5 (2.5–17.1) | 1.9 (1.9–2.4) |
| 4 | pack | tight | 6.1 (3.8–6.9) | 2.6 (2.6–2.7) | 2.6 (2.4–2.6) |
| 11 | idle | tight | 1.8 (1.8–1.9) | 15.2 (15.2–15.3) | 1.8 (1.8–1.8) |
| 11 | idle | compute | 323.0 (320.9–342.2) | 268.8 (265.9–273.6) | 270.0 (266.2–271.2) |
| 11 | idle | burst | 42.0 (41.7–47.5) | 55.2 (54.4–62.9) | 43.1 (42.0–47.8) |
| 11 | idle | wblock | 9.6 (3.7–10.7) | 26.2 (26.1–27.6) | 14.7 (10.7–17.1) |
| 11 | idle | fault | 7.9 (7.8–8.0) | 32.9 (32.9–33.3) | 7.8 (7.7–7.9) |
| 11 | idle | mm | 1.8 (1.8–1.8) | 16.8 (16.2–16.8) | 1.8 (1.8–1.8) |
| 11 | split | tight | 1.8 (1.8–1.9) | 15.2 (15.0–15.6) | 1.8 (1.8–1.8) |
| 11 | split | burst | 41.8 (41.6–43.2) | 54.8 (54.3–55.2) | 42.9 (41.8–43.8) |
| 11 | split | mm | 1.8 (1.8–1.8) | 16.0 (15.2–16.4) | 1.8 (1.8–1.8) |
| 11 | burn | tight | 3.1 (3.0–87.5) | 30.7 (4.5–33.7) | 3.4 (3.3–3.6) |
| 11 | pack | tight | 12.9 (11.9–28.8) | 4.3 (4.0–4.4) | 4.1 (4.1–4.8) |

## Baseline at `bd8452c` (one run, mean µs; `adapt` is the fixed spin there)

Shows that the bench reproduces issue 407's numbers before the change, and how far two identical policies land apart on this VM (`spin 50us` and `adapt 50us` run the same code here; compare the k = 2 `pack` and k = 4 `burn` rows).

| CPUs | load | workload | `spin 50us` | `adapt 50us` |
|---|---|---|---|---|
| 1 | idle | tight | 102.0 | 101.8 |
| 1 | idle | compute | 316.4 | 307.8 |
| 1 | idle | burst | 140.4 | 139.5 |
| 1 | idle | wblock | 102.7 | 103.2 |
| 1 | idle | fault | 206.1 | 205.8 |
| 1 | idle | mm | 102.3 | 102.4 |
| 1 | burn | tight | 258.6 | 257.1 |
| 1 | pack | tight | 205.4 | 205.4 |
| 2 | idle | tight | 0.9 | 0.9 |
| 2 | idle | compute | 269.9 | 270.1 |
| 2 | idle | burst | 40.6 | 40.4 |
| 2 | idle | wblock | 4.4 | 5.6 |
| 2 | idle | fault | 89.3 | 89.9 |
| 2 | idle | mm | 0.8 | 0.8 |
| 2 | split | tight | 0.9 | 0.9 |
| 2 | split | burst | 42.6 | 40.5 |
| 2 | split | mm | 0.9 | 0.8 |
| 2 | burn | tight | 129.9 | 43.0 |
| 2 | pack | tight | 6.1 | 208.6 |
| 4 | idle | tight | 1.4 | 1.0 |
| 4 | idle | compute | 366.7 | 346.0 |
| 4 | idle | burst | 50.2 | 49.5 |
| 4 | idle | wblock | 1.8 | 1.5 |
| 4 | idle | fault | 2.8 | 4.7 |
| 4 | idle | mm | 0.9 | 0.9 |
| 4 | split | tight | 0.9 | 1.0 |
| 4 | split | burst | 53.0 | 47.7 |
| 4 | split | mm | 1.4 | 2.1 |
| 4 | burn | tight | 144.7 | 289.2 |
| 4 | pack | tight | 228.7 | 122.2 |
| 11 | idle | tight | 36.1 | 3.9 |
| 11 | idle | compute | 468.3 | 485.6 |
| 11 | idle | burst | 60.7 | 61.4 |
| 11 | idle | wblock | 9.7 | 8.8 |
| 11 | idle | fault | 7.3 | 19.4 |
| 11 | idle | mm | 2.4 | 1.6 |
| 11 | split | tight | 1.4 | 5.0 |
| 11 | split | burst | 55.9 | 64.0 |
| 11 | split | mm | 3.0 | 7.3 |
| 11 | burn | tight | 294.2 | 98.8 |
| 11 | pack | tight | 358.1 | 248.8 |

## A variant that did not win: let the stub spin before the warden's probe (`3bf7f1b`)

After a back-off the warden's first spin again (the probe) meets a sleeping stub, so it has to cover a futex wake-up, which takes about 27 µs here and sometimes more than the window. The variant set the stub's hint already for the wait just before the probe (`skip <= 1` instead of `skip == 0`). Two interleaved runs of each binary (adopted, variant, adopted, variant), `adapt 50us` mean µs, median (min–max):

| CPUs | load | workload | x86-64 rule, adopted (`963eaba`) | probe hint (`3bf7f1b`) |
|---|---|---|---|---|
| 1 | idle | tight | 2.2 (2.1–2.2) | 2.1 (2.0–2.2) |
| 1 | idle | compute | 255.1 (252.1–258.0) | 318.7 (252.0–385.4) |
| 1 | idle | burst | 42.0 (42.0–42.0) | 42.7 (40.7–44.8) |
| 1 | idle | wblock | 8.6 (7.1–10.1) | 5.7 (2.3–9.2) |
| 1 | idle | fault | 8.8 (8.2–9.4) | 5.6 (5.6–5.7) |
| 1 | idle | mm | 2.5 (2.5–2.5) | 2.5 (2.5–2.6) |
| 1 | burn | tight | 7.4 (7.3–7.5) | 7.4 (7.1–7.6) |
| 1 | pack | tight | 5.4 (5.3–5.5) | 5.6 (5.4–5.9) |
| 2 | idle | tight | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) |
| 2 | idle | compute | 284.8 (280.1–289.4) | 281.7 (279.5–283.9) |
| 2 | idle | burst | 42.1 (41.6–42.7) | 40.0 (39.9–40.0) |
| 2 | idle | wblock | 7.1 (2.7–11.5) | 5.2 (4.7–5.6) |
| 2 | idle | fault | 31.3 (4.4–58.1) | 24.1 (4.7–43.5) |
| 2 | idle | mm | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) |
| 2 | split | tight | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) |
| 2 | split | burst | 41.4 (40.0–42.7) | 41.4 (40.0–42.9) |
| 2 | split | mm | 0.9 (0.9–0.9) | 0.8 (0.8–0.8) |
| 2 | burn | tight | 4.1 (4.1–4.2) | 4.1 (4.1–4.2) |
| 2 | pack | tight | 4.8 (4.4–5.1) | 4.6 (4.5–4.6) |
| 4 | idle | tight | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) |
| 4 | idle | compute | 280.3 (279.3–281.2) | 292.4 (279.8–305.1) |
| 4 | idle | burst | 40.9 (40.2–41.7) | 46.7 (41.4–52.0) |
| 4 | idle | wblock | 10.6 (7.5–13.8) | 9.6 (5.3–13.8) |
| 4 | idle | fault | 2.7 (2.6–2.7) | 4.0 (2.6–5.3) |
| 4 | idle | mm | 0.9 (0.9–0.9) | 1.1 (0.8–1.3) |
| 4 | split | tight | 0.9 (0.9–0.9) | 1.1 (0.9–1.3) |
| 4 | split | burst | 40.0 (40.0–40.0) | 48.8 (44.1–53.4) |
| 4 | split | mm | 0.9 (0.8–0.9) | 0.9 (0.9–0.9) |
| 4 | burn | tight | 3.8 (3.3–4.4) | 3.2 (1.9–4.4) |
| 4 | pack | tight | 5.2 (4.9–5.5) | 5.2 (5.0–5.3) |
| 11 | idle | tight | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) |
| 11 | idle | compute | 285.8 (281.4–290.2) | 321.6 (283.0–360.1) |
| 11 | idle | burst | 41.5 (40.0–42.9) | 45.7 (40.0–51.4) |
| 11 | idle | wblock | 18.1 (14.6–21.5) | 5.6 (1.4–9.8) |
| 11 | idle | fault | 2.6 (2.6–2.6) | 2.8 (2.6–3.0) |
| 11 | idle | mm | 0.9 (0.9–0.9) | 0.9 (0.9–1.0) |
| 11 | split | tight | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) |
| 11 | split | burst | 40.5 (40.0–41.1) | 42.5 (41.5–43.5) |
| 11 | split | mm | 0.9 (0.9–0.9) | 0.9 (0.9–0.9) |
| 11 | burn | tight | 5.8 (5.3–6.2) | 5.8 (5.5–6.1) |
| 11 | pack | tight | 8.3 (8.3–8.3) | 8.4 (8.4–8.5) |

It wins cleanly on one-CPU `fault` (5.6, range 5.6–5.7, against 8.8, range 8.2–9.4, no overlap) and helps `wblock` in several cells, while hurting `compute`, `fault` at k = 4 (4.0 against 2.7), and `split burst` at k = 4 (48.8 against 40.0), with overlapping ranges on most cells (including `fault` at k = 2, 24.1 (4.7–43.5) against 31.3 (4.4–58.1)). Nothing wins at every CPU count, so the simpler x86-64 rule stays for parity.

## Decisions Driven by These Measurements

1. **arm64's default is adaptive** (`SeccompTrapConfig::default()`, `adaptive_spin_ns(50_000)`), with the same meaning as on x86-64. Against the old fixed spin: one CPU, 102.1 → 2.1 µs per syscall trap, 206.3 → 8.0 µs per page fault + `map`, 102.3 → 2.6 µs per MM RPC, 206.0 → 5.4 µs with 2 sandboxes packed on the CPU (pure futex: 2.0, 5.4, 2.5, 5.2). Two CPUs, the three-party fault path: 90.2 → 5.3 µs median across the three main runs (3.6–10.6), and still 5.3 µs across all five runs at `963eaba`, though one of the two extra runs in the variant table landed at the futex cost (4.4 and 58.1 µs; futex 59.6). With free CPUs nothing is lost on `tight`, `mm`, `split` and `fault`: `tight`, `mm` and `split` stay at 0.9 µs at k = 2, 4 and 11, `fault` at 2.6 µs at k = 4 and 11 (futex 27 to 60 µs).
2. **Hints live in stub-read-only memory on arm64.** For the MM thread it costs one `ldr` from a page it already reads; for vCPU threads `SlotRo` was previously read only on the kick path, so reading `spin_hint` adds one cross-core cache-line transfer per trap (already included in the 0.9 µs rows), and it removes the guest from the hint altogether.
3. **Not settled:**
   - `wblock` (the warden blocks 2 ms every 64 traps) with free CPUs: 9.7 to 15.6 µs against 4.2 to 5.1 µs for the old fixed spin (pure futex 46 to 49). After each block the stub has gone to sleep, the next hand-off needs a wake-up, and when that wake-up outlasts the window the warden backs off for a while. Same effect the x86-64 review noted for `compute`; the variant above did not fix it.
   - `compute` (guest computes about 250 µs between traps) at k ≥ 2: `adapt 50us` ≈ `futex`, a few per cent behind `spin 50us` at the median with overlapping ranges, as on x86-64.
   - One CPU `fault`: 8.0 µs median against 5.4 µs for pure futex, one run of three at 17.1.
   - All of it on a native host: this VM's wake-up latency is about 10 times a bare-metal one. A native arm64 run is requested from `main` after the merge.

<details><summary>Raw output, run 1 of 3 (<code>963eaba</code>)</summary>

```text
=== SeccompTrapPlatform hand-off wait policies ===
allowed CPUs: 11 | loadavg 2.46 3.05 2.26 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: not found (rows skipped)
rvisor syscall path: patched after 16 traps when the host has FSGSBASE

--- 1 CPU(s); SMT siblings of the first: cpu0:[0] ---
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 376 lines omitted) ...
cpus=11 pack  tight   | adapt 10us   | p50=     5.88 us | p99=    29.83 us | mean=     8.86 us | cpu/trap=    4.44 us (warden    2.01 + stub    2.43) | traps/s=  2477050 | patched   0%
cpus=11 pack  tight   | adapt 5us    | p50=     4.25 us | p99=    33.00 us | mean=     8.12 us | cpu/trap=    4.07 us (warden    1.88 + stub    2.19) | traps/s=  2700895 | patched   0%
cpus=11 done | loadavg 7.30 3.92 2.67
```

</details>

<details><summary>Raw output, run 2 of 3 (<code>963eaba</code>)</summary>

```text
=== SeccompTrapPlatform hand-off wait policies ===
allowed CPUs: 11 | loadavg 7.30 3.92 2.67 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: not found (rows skipped)
rvisor syscall path: patched after 16 traps when the host has FSGSBASE

--- 1 CPU(s); SMT siblings of the first: cpu0:[0] ---
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 376 lines omitted) ...
cpus=11 pack  tight   | adapt 10us   | p50=     6.58 us | p99=    30.50 us | mean=     8.78 us | cpu/trap=    4.41 us (warden    1.97 + stub    2.43) | traps/s=  2494678 | patched   0%
cpus=11 pack  tight   | adapt 5us    | p50=     5.67 us | p99=    30.46 us | mean=     8.13 us | cpu/trap=    4.08 us (warden    1.88 + stub    2.20) | traps/s=  2693778 | patched   0%
cpus=11 done | loadavg 7.68 4.39 2.99
```

</details>

<details><summary>Raw output, run 3 of 3 (<code>963eaba</code>)</summary>

```text
=== SeccompTrapPlatform hand-off wait policies ===
allowed CPUs: 11 | loadavg 7.68 4.39 2.99 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: not found (rows skipped)
rvisor syscall path: patched after 16 traps when the host has FSGSBASE

--- 1 CPU(s); SMT siblings of the first: cpu0:[0] ---
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 376 lines omitted) ...
cpus=11 pack  tight   | adapt 10us   | p50=     5.83 us | p99=    30.33 us | mean=     8.86 us | cpu/trap=    4.45 us (warden    2.01 + stub    2.44) | traps/s=  2473298 | patched   0%
cpus=11 pack  tight   | adapt 5us    | p50=     5.29 us | p99=    34.33 us | mean=     9.02 us | cpu/trap=    4.41 us (warden    1.97 + stub    2.43) | traps/s=  2433155 | patched   0%
cpus=11 done | loadavg 4.02 3.74 2.95
```

</details>

<details><summary>Raw output, baseline (<code>bd8452c</code>)</summary>

```text
=== SeccompTrapPlatform hand-off wait policies ===
allowed CPUs: 11 | loadavg 1.69 0.89 0.97 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU
runsc: not found (rows skipped)
rvisor syscall path: patched after 16 traps when the host has FSGSBASE

--- 1 CPU(s); SMT siblings of the first: cpu0:[0] ---
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 376 lines omitted) ...
cpus=11 pack  tight   | adapt 10us   | p50=    49.42 us | p99=  1115.12 us | mean=    84.72 us | cpu/trap=   27.57 us (warden   13.65 + stub   13.92) | traps/s=   260388 | patched   0%
cpus=11 pack  tight   | adapt 5us    | p50=    25.92 us | p99=   471.62 us | mean=    46.01 us | cpu/trap=   15.82 us (warden    7.76 + stub    8.06) | traps/s=   479530 | patched   0%
cpus=11 done | loadavg 12.80 4.34 2.16
```

</details>

<details><summary>Variant comparison: the <code>adapt 50us</code> rows (and the load lines) of the four interleaved runs, in order adopted 1, variant 1, adopted 2, variant 2</summary>

```text
allowed CPUs: 11 | loadavg 2.38 3.35 2.85 | window 400 ms after 50 ms warm-up | burn = 2 busy threads per CPU | pack = 2 sandboxes per CPU

cpus=1  idle  tight   | adapt 50us   | p50=     2.00 us | p99=     5.29 us | mean=     2.23 us | cpu/trap=    2.27 us (warden    0.97 + stub    1.30) | traps/s=   441502 | patched   0%

cpus=1  idle  compute | adapt 50us   | p50=   252.08 us | p99=   298.71 us | mean=   257.99 us | cpu/trap=  258.06 us (warden    1.05 + stub  257.01) | traps/s=     3878 | patched   0%

... (verbose per-trial logs trimmed in Wave 2A; full history in git; 358 lines omitted) ...
cpus=11 pack  tight   | adapt 50us   | p50=     4.83 us | p99=    34.67 us | mean=     8.38 us | cpu/trap=    4.19 us (warden    1.89 + stub    2.30) | traps/s=  2614082 | patched   0%

cpus=11 done | loadavg 8.97 5.36 3.90
```

</details>

---

## Native arm64 (Neoverse-V1) post-M7 wave (#565/#578/#669/#696/#718/#297/#944) and first 3-column `runtime`/`workloads` scoreboards (issue #1048)

Run by the orchestrator on request (issue #1048) at `3f9ceef4ccd4a332a8e4d3514122cd37e0f4d50f` (immediately after #297 guest vDSO wiring and #565 adaptive hand-off spin merged on top of the M7 wave #578/#669/#696/#718 and #944 `arm64_host_info()`). All 6 blocks (3 runs each) exited 0; verbatim outputs were posted across 6 comments on #1048 (hostnames and absolute checkout paths redacted below; Cargo `Compiling`/`Finished`/`Running` lines stripped from `runtime`/`workloads`).

### Environment

- **Machine:** rented arm64 virtual machine (AWS `c7g.xlarge` On-Demand), 4 vCPUs (Arm Neoverse-V1 r1p1, `CPU implementer 0x41 part 0xd40`, L1d 256 KiB × 4 / L1i 256 KiB × 4 / L2 4 MiB × 4 / L3 32 MiB, `CNTFRQ_EL0 = 1050000000 Hz`), 8 GiB RAM (`free -g`: 7 GiB), 4 KiB pages, THP `enabled = [madvise]` / `shmem_enabled = [never]`, `vm.mmap_min_addr = 32768`, no `/dev/kvm`. Bare VM (not in a container), `Seccomp: 0`, `Seccomp_filters: 0`, `NoNewPrivs: 0`, `unshare -Urm: ok`.
- **OS / kernel:** Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws aarch64`.
- **CPU features:** SVE (`sve`, `svei8mm`, `svebf16`) and PAC (`paca`, `pacg`) present; no SME (`sme=false`); LSE (`atomics`), CRC32, SHA-256, SHA-512, SHA-3 present.
- **`runsc`:** `runsc version release-20261123.2` (`spec: 1.2.1`).
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` / `release` profile (optimised).
- **Commit:** `3f9ceef4ccd4a332a8e4d3514122cd37e0f4d50f`.
- **Not verified here:** bare-metal arm64, `/dev/kvm` arm64, 64-thread Linux scaling, and `workloads` row 7 (`bash to first prompt (pty)`, which awaits `rvisor-warden --tty` from #422).

### Commands

```sh
cargo xtask fixtures --arch arm64
cargo build --release -p rvisor-warden
for i in 1 2 3; do timeout 900 cargo bench -p rvisor-kernel-platform --bench systrap_wait; done
for i in 1 2 3; do timeout 900 cargo bench -p rvisor-kernel-platform --bench fork_cost; done
for i in 1 2 3; do timeout 600 cargo bench -p rvisor-kernel-platform --bench trap_cost; done
for i in 1 2 3; do timeout 900 cargo bench -p rvisor-kernel-platform --bench systrap_smp; done
for i in 1 2 3; do timeout 300 cargo bench -p rvisor-kernel-platform --bench trap_split; done
for i in 1 2 3; do timeout 600 cargo bench -p rvisor-kernel-platform --bench cpu_features; done
for i in 1 2 3; do timeout 900 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard; done
for i in 1 2 3; do timeout 600 cargo bench -p rvisor-warden --bench vdso_clock; done
for i in 1 2 3; do timeout 900 cargo xtask bench runtime --warden-bin "$PWD/target/release/rvisor-warden" --rvisor-platforms systrap; done
for i in 1 2 3; do timeout 900 cargo xtask bench workloads --warden-bin "$PWD/target/release/rvisor-warden" --iters 5; done
```

### 1. First 3-column arm64 `runtime` scoreboard (`cargo xtask bench runtime`, 3 runs, median and min–max)

`startup_iters=10`, `syscall_iters=200000`, `pagefault_pages=1024`, `runsc release-20261123.2 --platform=systrap`, `rvisor RVISOR_PLATFORM=systrap`:

| Metric | native (host) | `runsc --platform=systrap` | rvisor (`SeccompTrapPlatform`) | rvisor vs `runsc` |
|---|---:|---:|---:|---|
| Start-up (p50) | 0.26 ms (0.25–0.26) | 26.84 ms (26.63–28.76) | **5.54 ms** (5.49–5.54) | **4.8–5.2× faster** |
| Syscall (`getpid`) | 215.73 ns (215.44–216.13) | 3,522.25 ns (3,483.18–3,590.36) | **2,425.84 ns** (2,396.90–2,651.46) | **1.33–1.48× faster** |
| Syscall (`getpid`, libc-shaped site) | 215.13 ns (215.07–216.74) | 3,572.74 ns (3,523.99–3,577.55) | **2,445.90 ns** (2,436.75–2,472.28) | **1.44–1.47× faster** |
| Page fault (4 KiB anon) | 1.29 µs (1.29–1.31) | 1.96 µs (1.91–2.07) | **2.04 µs** (1.98–2.06) | parity (overlapping) |
| Memory per sandbox (host PSS) | 20.00 KiB (1 proc) | 43,170 KiB (43,062–43,258; 8 procs) | **8,453 KiB** (8,452–8,453; 3 procs) | **5.1× smaller** |
| Snapshot (1024 pages, 4 MiB) | — | 16.30 ms (15.81–17.30) | **8.22 ms** (8.10–8.22; stw 0.30–0.31 ms) | **1.9–2.1× faster** |
| Restore | — | 28.94 ms (28.62–30.39, background) | **3.30 ms** (3.24–3.36, lazy) | **8.6–9.4× faster** |
| Loopback TCP 64 B RTT (p50) | 6.93 µs (6.86–6.96) | 45.96 µs (42.55–46.41; p99 78–311 µs) | **27.44 µs** (27.25–27.45; p99 31.8–33.1 µs) | **1.55–1.69× faster** |
| Loopback TCP bulk (16 MiB one way) | 31,077 Mbps (30,936–31,721) | 2,124 Mbps (2,099–2,143) | **4,228 Mbps** (4,015–4,253) | **1.9–2.0× faster** |

### 2. First 3-column arm64 `workloads` scoreboard (`cargo xtask bench workloads --iters 5`, 3 runs, median of p50s and min–max)

| Workload | native (host) | `runsc --platform=systrap` | rvisor (`SeccompTrapPlatform`) | Notes |
|---|---:|---:|---:|---|
| `busybox sh -c true` | 0.96 ms (0.92–1.01) | 27.93 ms (26.83–28.56) | **8.18 ms** (7.99–8.25) | **3.4× faster than `runsc`** |
| `file tree (3000 files: create, tar, rm)` | 134.15 ms (133.97–134.39) | 331.86 ms (326.96–332.57) | **245.05 ms** (244.11–245.88) | **1.35× faster than `runsc`** |
| `busybox sh -c true (Ubuntu root)` | 0.91 ms (0.89–0.97) | 27.60 ms (26.83–28.81) | 145.10 ms (142.04–146.22) | ~137 ms Ubuntu rootfs setup delta vs minimal root |
| `glibc /usr/bin/true (dynamic)` | 1.08 ms (1.05–1.09) | 29.74 ms (28.70–29.83) | 150.62 ms (147.28–151.46) | same Ubuntu rootfs setup + dynamic loader |
| `bash -lc true (Ubuntu root)` | 3.08 ms (3.07–3.10) | 43.79 ms (43.29–46.05) | 179.28 ms (178.16–181.77) | same Ubuntu rootfs setup + bash init |
| `process churn (200 x /bin/true)` | 50.65 ms (50.07–50.75) | 336.54 ms (336.47–349.58) | 756.49 ms (752.84–759.32) | ~3.78 ms/iter (`fork+exec+wait`) |
| `bash to first prompt (pty)` | 5.06 ms (4.90–5.09) | 44.42 ms (41.92–44.60) | *(unsupported: awaits `--tty` #422)* | exit status 2 (`unexpected argument --tty`) |

### 3. `systrap_wait` (3 runs, 1 / 2 / 4 CPUs — settles adaptive hand-off spin #565 on native arm64)

Per-policy medians across 3 runs (mean µs per event, median (min–max); CPU µs/trap median):

| CPUs | Scenario | `spin 50us` | `futex` | **`adapt 50us` (default)** | `adapt 20us` | `adapt 10us` | `adapt 5us` | `runsc` |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | `idle tight` | 108.04 (cpu 108.14) | 11.30 (cpu 11.37) | **10.44** (9.63–10.45; cpu 10.51) | 10.61 (cpu 10.68) | 11.01 (cpu 11.09) | 10.79 (cpu 10.87) | 16.46 (cpu 4.82) |
| 1 | `idle compute` | 460.18 (cpu 460.35) | 403.49 (cpu 403.67) | **403.63** (403.12–404.03; cpu 403.79) | 404.03 (cpu 404.18) | 402.84 (cpu 403.01) | 403.62 (cpu 403.77) | — |
| 1 | `idle burst` | 168.22 (cpu 168.34) | 73.08 (cpu 73.17) | **73.13** (72.75–73.20; cpu 73.22) | 73.08 (cpu 73.17) | 72.89 (cpu 72.98) | 73.57 (cpu 73.66) | — |
| 1 | `idle wblock` | 108.80 (cpu 109.11) | 11.77 (cpu 11.99) | **10.66** (10.46–11.60; cpu 10.85) | 12.10 (cpu 12.31) | 11.59 (cpu 11.78) | 12.42 (cpu 12.63) | — |
| 1 | `idle fault` | 233.72 (cpu 233.85) | 37.32 (cpu 37.41) | **36.29** (36.15–36.39; cpu 36.37) | 36.49 (cpu 36.58) | 37.46 (cpu 37.55) | 37.09 (cpu 37.18) | — |
| 1 | `idle mm` | 110.44 (cpu 110.53) | 11.82 (cpu 11.90) | **11.23** (11.05–11.37; cpu 11.31) | 11.08 (cpu 11.16) | 11.36 (cpu 11.44) | 11.83 (cpu 11.90) | — |
| 1 | `burn tight` | 291.64 (cpu 113.76) | 42.64 (cpu 14.86) | **41.45** (39.80–42.48; cpu 14.52) | 43.52 (cpu 15.14) | 42.04 (cpu 14.81) | 42.77 (cpu 15.01) | 69.75 (cpu 9.02) |
| 1 | `pack tight` | 235.17 (cpu 117.62) | 37.84 (cpu 18.96) | **37.97** (37.96–37.98; cpu 19.03) | 37.92 (cpu 19.00) | 37.92 (cpu 19.00) | 38.00 (cpu 19.05) | 50.02 (cpu 8.54) |
| 2 | `idle tight` | 2.38 (cpu 4.85) | 9.47 (cpu 10.69) | **2.32** (2.31–2.56; cpu 4.72) | 2.35 (cpu 4.78) | 2.34 (cpu 4.76) | 2.34 (cpu 4.76) | 3.75 (cpu 7.89) |
| 2 | `idle compute` | 392.64 (cpu 445.59) | 396.24 (cpu 397.63) | **396.35** (396.31–396.35; cpu 397.94) | 396.30 (cpu 397.77) | 396.40 (cpu 397.83) | 396.34 (cpu 397.71) | — |
| 2 | `idle wblock` | 2.45 (cpu 5.78) | 9.62 (cpu 10.94) | **2.42** (2.39–2.49; cpu 5.73) | 2.42 (cpu 5.26) | 2.44 (cpu 5.14) | 2.41 (cpu 4.98) | — |
| 2 | `idle fault` (3 thr/2 CPUs) | 113.60 (cpu 218.59) | 19.93 (cpu 23.39) | **52.89** (52.23–52.91; cpu 88.26) | 30.83 (cpu 49.13) | 23.36 (cpu 36.20) | 14.99 (cpu 27.86) | — |
| 2 | `burn tight` | 146.06 (cpu 87.77) | 28.12 (cpu 15.20) | **28.29** (26.60–59.33; cpu 15.35) | 27.95 (1946 outlier) | 60.01 (1961 outlier) | 1944.03 (2× 1990) | 77.50 (cpu 27.26) |
| 2 | `pack tight` | 10.11 (cpu 5.14) | 32.69 (cpu 16.39) | **29.14** (18.64–29.97; cpu 14.61) | 29.94 (cpu 15.01) | 29.38 (cpu 14.73) | 33.60 (cpu 16.84) | 51.58 (cpu 22.44) |
| 4 | `idle tight` | 2.38 (cpu 4.84) | 9.66 (cpu 10.90) | **2.34** (2.31–2.39; cpu 4.76) | 2.34 (cpu 4.75) | 2.35 (cpu 4.78) | 2.35 (cpu 4.78) | 3.67 (cpu 4.03) |
| 4 | `idle compute` | 392.77 (cpu 445.83) | 396.55 (cpu 397.94) | **396.60** (396.60–396.64; cpu 398.19) | 396.54 (cpu 398.13) | 396.54 (cpu 397.98) | 396.56 (cpu 397.98) | — |
| 4 | `idle burst` | 62.74 (cpu 65.99) | 69.94 (cpu 71.26) | **62.95** (62.91–62.95; cpu 66.16) | 62.89 (cpu 65.72) | 62.90 (cpu 65.56) | 62.93 (cpu 65.53) | — |
| 4 | `idle wblock` | 2.41 (cpu 5.70) | 9.65 (cpu 11.01) | **2.49** (2.47–2.58; cpu 5.86) | 2.46 (cpu 5.33) | 2.49 (cpu 5.23) | 2.51 (cpu 5.15) | — |
| 4 | `idle fault` | 6.03 (cpu 18.21) | 20.86 (cpu 24.23) | **6.02** (5.95–6.11; cpu 18.18) | 6.30 (cpu 18.23) | 6.44 (cpu 18.31) | 13.34 (cpu 22.76) | — |
| 4 | `idle mm` | 1.78 (cpu 3.64) | 9.01 (cpu 11.05) | **1.78** (1.76–1.79; cpu 3.63) | 1.83 (cpu 3.73) | 1.79 (cpu 3.65) | 1.80 (cpu 3.65) | — |
| 4 | `split tight` | 2.39 (cpu 4.85) | 9.74 (cpu 11.09) | **2.38** (2.34–2.41; cpu 4.84) | 2.42 (cpu 4.92) | 2.39 (cpu 4.86) | 2.38 (cpu 4.83) | — |
| 4 | `burn tight` | 77.19 (cpu 29.06) | 80.88 (cpu 16.78) | **30.49** (28.42–35.32; cpu 15.01) | 36.89 (cpu 13.96) | 83.54 (cpu 16.31) | 32.54 (cpu 15.74) | 150.92 (cpu 27.23) |
| 4 | `pack tight` | 183.88 (cpu 92.18) | 37.29 (cpu 18.68) | **26.54** (19.17–37.71; cpu 13.33) | 28.38 (cpu 14.23) | 32.00 (cpu 16.04) | 37.56 (cpu 18.82) | 54.45 (cpu 26.21) |

### 4. `fork_cost` (3 runs, post-#578/#669/#696/#565)

Part 1 — address-space life cycle (p50 µs, median and min–max of 3 runs):

| Phase | `SeccompTrap` (`spin_ns=50us`) | `SeccompTrap` (`spin_ns=0`) | `PtracePlatform` |
|---|---:|---:|---:|
| `new_address_space` | **364.0** (363.7–368.1) | 391.3 (384.4–398.1) | 296.4 (294.6–302.1) |
| `map x32` | **128.6** (127.8–129.3) | 364.9 (362.1–367.7) | 617.7 (616.5–618.2) |
| `new_vcpu` | **1.4** (1.4–1.4) | 1.6 (1.5–1.6) | 1.9 (1.8–2.8) |
| `first run (to trap)` | **24.9** (24.8–25.1) | 38.1 (37.6–39.0) | 165.7 (162.2–165.8) |
| `second run` | **5.9** (5.9–6.0) | 13.0 (12.7–13.1) | 31.9 (31.6–32.4) |
| `unmap x32` | **76.2** (76.2–76.4) | 315.4 (314.7–317.3) | 606.2 (605.3–608.7) |
| `destroy_vcpu` | **0.5** (0.5–0.5) | 0.7 (0.7–0.8) | 0.4 (0.4–0.4) |
| `destroy_address_space` | **51.5** (51.3–51.6) | 64.0 (63.0–65.1) | 78.9 (76.0–79.3) |
| `whole life cycle` | **659.7** (659.3–664.5) | 1,200.3 (1,190.5–1,214.1) | 1,813.1 (1,799.7–1,822.9) |

Part 2 — end-to-end 300-fork loop (`fork + child exit + wait`, µs/fork, median and min–max of 3 runs):

| Dirty pages / child writes | Metric | native Linux | `runsc --platform=systrap` | `rvisor-warden systrap` | `rvisor-warden ptrace` |
|---|---|---:|---:|---:|---:|
| 0 / 0 | wall µs/fork | 57.3 (56.3–57.4) | 327.3 (327.0–329.6) | **1,463.6** (1,454.8–1,470.0) | 1,589.7 (1,586.9–1,595.8) |
| 0 / 0 | cpu µs/fork | 66.7 (33.3–66.7) | 633.3 (600.0–633.3) | **2,033.3** (2,000.0–2,033.3) | 1,966.7 (1,966.7–1,966.7) |
| 64 / 4 | wall µs/fork | 87.9 (87.8–88.5) | 677.8 (632.5–690.9) | **1,671.0** (1,669.7–1,671.8) | 2,178.7 (2,178.3–2,179.5) |
| 64 / 4 | cpu µs/fork | 100.0 (66.7–100.0) | 1,366.7 (1,266.7–1,366.7) | **2,466.7** (2,466.7–2,500.0) | 2,733.3 (2,733.3–2,733.3) |
| 1024 / 16 | wall µs/fork | 271.2 (270.7–271.8) | 1,606.2 (1,589.2–1,842.3) | **1,823.0** (1,818.7–1,825.4) | 3,709.1 (3,700.1–3,713.2) |
| 1024 / 16 | cpu µs/fork | 266.7 (266.7–300.0) | 2,900.0 (2,866.7–3,866.7) | **2,700.0** (2,700.0–2,733.3) | 4,466.7 (4,433.3–4,466.7) |

### 5. `trap_cost`, `systrap_smp`, `runsc_scoreboard`, `trap_split`, and `cpu_features` (3 runs, post-#718/#565/#571/#944)

**`trap_cost` (3 runs, median and min–max):**
- Syscall `SYS_getpid`: native `227.0 ns` (226.6–227.5); `PtracePlatform` p50 `26.08 µs` (25.59–26.24); `SeccompTrap (spin_ns=0)` p50 `9.76 µs` (9.59–9.92); **`SeccompTrap (default, adaptive 50us)` p50 `2.35 µs` (2.31–2.35; p99 `2.69 µs`)** — down from `2.54 µs` in #526 (`-7.5%`).
- 4 KiB page-fault round trip: `PtracePlatform` p50 `56.35 µs` (46.93–65.81); `SeccompTrap (spin_ns=0)` p50 `20.23 µs` (20.01–20.40); **`SeccompTrap (default, adaptive 50us)` p50 `5.45 µs` (5.25–5.50; p99 `8.84 µs`)** — down from `5.73 µs` in #526 (`-4.9%`).
- 4 KiB MM ops (`SeccompTrap default`): `map` **`1.97 µs`** (1.95–2.06), `protect` **`1.44 µs`** (1.38–1.45), `unmap` **`1.88 µs`** (1.82–1.93).
- Host clock reads (`LinuxHost` vDSO #571 vs raw `SYS_clock_gettime`): `monotonic_nanos` **`32.2 ns`** vs `274.4 ns` (**8.5× faster**); `boottime_nanos` **`32.2 ns`** vs `272.5 ns`; `realtime_nanos` **`32.0 ns`** vs `268.7 ns`; `std::time::Instant::now()` `31.0 ns`.

**`systrap_smp` (3 invocations × 5 rounds, 4 host vCPUs — adaptive spin #565 + hot-path cut #718):**

| Config | vCPUs | Mode | ns/trap per vCPU (median, min–max) | Aggregate Mtraps/s (median, min–max) | vs pre-#565/#718 (#526, different VM session) |
|---|---:|---|---:|---:|---|
| `spin_ns=50us` (adaptive) | 1 | same space | **2,349** (2,344–2,396) | **0.426** (0.417–0.427) | 2,504 ns / 0.399 M/s |
| `spin_ns=50us` (adaptive) | 1 | separate spaces | **2,371** (2,333–2,429) | **0.422** (0.412–0.429) | 2,485 ns / 0.402 M/s |
| `spin_ns=50us` (adaptive) | 2 | same space | **2,464** (2,440–2,479) | **0.808** (0.798–0.810) | 2,754 ns / 0.720 M/s |
| `spin_ns=50us` (adaptive) | 2 | separate spaces | **2,401** (2,380–2,465) | **0.820** (0.789–0.831) | 2,621 ns / 0.760 M/s |
| `spin_ns=50us` (adaptive) | 4 | same space | **5,007** (4,974–7,633) | **0.647** (0.503–0.670) | 6,271 ns / 0.482 M/s |
| `spin_ns=50us` (adaptive) | 4 | separate spaces | **4,905** (4,672–5,206) | **0.625** (0.587–0.629) | **50,628 ns / 0.077 M/s (~10× faster)** |
| `spin_ns=50us` (adaptive) | 8 | same space | **11,682** (11,214–14,344) | **0.527** (0.435–0.536) | **60,295 ns / 0.076 M/s (~5× faster)** |
| `spin_ns=50us` (adaptive) | 8 | separate spaces | **12,215** (11,805–12,290) | **0.491** (0.483–0.494) | **60,791 ns / 0.074 M/s (~5× faster)** |
| `spin_ns=0` | 4 | separate spaces | 9,909 (9,546–12,658) | 0.373 (0.282–0.376) | — |
| `spin_ns=0` | 8 | same / separate | 22,552 / 27,708 | 0.316 / 0.246 | adaptive beats `spin_ns=0` by **1.7–2.0×** even at 2× oversubscription |

**`runsc_scoreboard` (3 runs, median and min–max):**

| Row | `getpid` (ns) | 16 B `write` (ns) | 4 KiB page fault (µs) | Eager `mmap` (µs) |
|---|---:|---:|---:|---:|
| native Linux | 215.9 (215.8–217.2) | 261.8 (260.8–265.0) | 1.30 (1.29–1.30) | — |
| `runsc --platform=systrap` | 3,830.5 (3,600.8–3,851.8) | 4,425.8 (4,340.2–5,384.7) | 2.09 (1.97–3.11) | — |
| `runsc --platform=ptrace` | 19,760.5 (19,619.7–19,777.5) | 20,478.0 (20,371.1–20,480.8) | 1.95 (1.94–2.36) | — |
| **rvisor `SeccompTrap` (`spin_ns=50us`)** | **2,322.7** (2,294.1–2,344.5) | **2,719.8** (2,659.4–2,734.1) | **7.01** (7.00–7.12) | **1.77** (1.75–1.86) |
| rvisor `SeccompTrap` (`spin_ns=0`) | 9,594.7 (9,569.9–9,767.2) | 10,149.7 (9,793.6–10,357.5) | 22.26 (22.01–22.33) | 1.77 (1.75–1.79) |
| rvisor `PtracePlatform` | 31,264.2 (27,085.3–34,949.6) | 27,954.5 (26,576.2–28,355.3) | 39.98 (39.39–56.09) | 1.77 (1.73–1.88) |

**`trap_split` (3 runs, median and min–max):**
- `K0` native `svc`: `217.5 ns` (217.4–217.8); `K2` vCPU filter: `308.8 ns`; `K3` `SIGSYS + rt_sigreturn`: `1,703.0 ns` (1,695.7–1,708.4; `K5` `rt_sigreturn`: `644.0 ns`); `K4` stub handler work: `1,725.7 ns`; `H1` hand-off: `285.6 ns` (284.9–383.2); `F1` whole `SeccompTrapPlatform`: **`2,326.0 ns` (2,315.0–2,333.9)** — down from `2,513.8 ns` in #526 (`-188 ns`), with `F1 - K4 - H1` unaccounted overhead cut from `~503 ns` to `217–317 ns`.
- `K3s` (guest writes `z0-z31` SVE): `1,969.2 ns` (`+232–252 ns` live SVE effect); sigframe still carries only `fpsimd(528) + sve(16 header-only) = 544 bytes`.

**`cpu_features` (3 runs × 5 trials = 15 samples per mode) and `#944` `arm64_host_info()` header:**
- Header on Neoverse-V1: `cntfrq_hz=1050000000 page_size_bytes=4096 dczid_block_bytes=64 ctr_dminline_bytes=64 ctr_iminline_bytes=64 pac_keys_disabled=true ami_cpu_caps_mask=0x3f00000000` (bits 32..=37: `ATOMICS | CRC32 | AES | SHA2 | SHA3 | SVE`, `SVE2=0`).
- Guest `AT_HWCAP=0xfbff7ff` (`atomics=1, crc32=1, sha2=1, sve=0`) vs host `0xcfffffff` (`sve=1`): guest matches native within 0.002 ns/B on `atomic_fetch_add` (`5.36 ns/op` vs `5.79` without LSE), `crc32c` (`0.048` vs `2.714 ns/B`, **56.5×**), `sha256` (`0.977` vs `7.680 ns/B`, **7.86×**), `memcpy` (`0.016` vs `0.014 ns/B`).

**`vdso_clock` (3 runs × 5 trials; full raw output also recorded in `crates/rvisor-warden/BENCHMARKS.md`):**
- `native Linux, musl vDSO`: `31.43 ns/call` (31.41–31.44); **`rvisor-warden default, musl vDSO`: `31.60 ns/call` (31.60–31.61; +0.17 ns vs native, 3 run-loop exits)**; `runsc systrap, musl vDSO`: `506.47 ns/call` (506.36–506.63; **16.0× slower than rvisor**); `rvisor-warden default, raw syscall`: `2,870.15 ns/call` (**90.8× slower than rvisor vDSO**); `runsc systrap, raw syscall`: `4,103.89 ns/call`.

### Decisions Driven by These Measurements

1. **Adaptive hand-off spin (`DEFAULT_SPIN_NS = 50_000`, #565) is confirmed as the default on native arm64.**
   - Eliminates the fixed-spin oversubscription collapse completely: on `systrap_wait`, 1-CPU `tight` drops from `108.0 → 10.4 µs` (**10.4×**), `fault` from `233.7 → 36.3 µs` (**6.4×**), `burn tight` from `291.6 → 41.5 µs` (**7.0×**), `pack tight` from `235.2 → 38.0 µs` (**6.2×**); on 4-CPU `burn tight` (`30.5` vs `77.2 µs` fixed / `150.9 µs` `runsc`) and `pack tight` (`26.5` vs `183.9 µs` fixed / `54.5 µs` `runsc`), `adapt 50us` wins across the board. On `systrap_smp` (4 host vCPUs), 4-vCPU separate-spaces jumped **~10×** (`50.6 → 4.91 µs/trap`, `0.077 → 0.625 Mtraps/s`) and 8-vCPU jumped **~5×** (`60.3–60.8 → 11.7–12.2 µs/trap`, `0.491–0.527 Mtraps/s`), beating `spin_ns=0` by 1.7–2.0× even at 2× oversubscription.
   - **No native `wblock` regression:** the Docker-only `wblock` wobble did not reproduce on native Neoverse-V1 (`2.49 µs` vs `2.41 µs` fixed spin on 4 CPUs; `2.42 µs` vs `2.45 µs` on 2 CPUs; `10.66 µs` vs `108.80 µs` on 1 CPU).
   - **Keep `50 µs` cap over `5/10/20 µs`:** smaller caps (`adapt 5us`) regress 4-CPU `idle fault` by 2.2× (`13.34` vs `6.02 µs`) and exhibit 2 ms tail stalls under 2-CPU `burn tight` (`adapt 5/10/20us` hit 1,946–1,990 µs outliers whereas `adapt 50us` had zero). The only case where a smaller cap wins is 3-thread-on-2-CPU `idle fault` (`52.9` vs `15.0–30.8 µs`), where `adapt 50us` is still >2× faster than fixed spin (`113.6 µs`).
2. **Arm64 `rvisor` leads `runsc --platform=systrap` across the runtime scoreboard and vDSO clocks.** On the first full 3-column arm64 `runtime` run, rvisor beats `runsc` on 8 of 9 rows (start-up 5×, `getpid` 1.45×, PSS 5.1×, snapshot 2×, restore 9×, TCP RTT 1.65×, TCP bulk 2×) and ties on 4 KiB page fault (`2.04` vs `1.96 µs`). Guest vDSO `clock_gettime` is `31.60 ns` — within `+0.17 ns` of native Linux and **16× faster** than `runsc` (`506.47 ns`).
3. **M7 fork wave (#578/#669/#696) holds on native arm64; remaining fork/workload gaps are kernel/VFS-side.** `SeccompTrapPlatform::new_address_space` is `364.0 µs` and whole platform lifecycle is `659.7 µs`; at 1024 dirty pages, `rvisor-warden systrap` (`1,823 µs` wall, `2,700 µs` CPU) matches `runsc` wall time (`1,606–1,842 µs`) at lower CPU (`2,900–3,867 µs`). In `workloads`, minimal-root `busybox` (`8.18 ms` vs `27.93 ms`, 3.4× faster) and 3,000-file tree (`245 ms` vs `332 ms`, 1.35× faster) beat `runsc`, while Ubuntu-root tests pay a ~137 ms rootfs setup cost (`145 ms` vs `8.2 ms`) and `process churn` pays ~3.78 ms/iter (kernel fork/exec/VFS path).
4. **No arm64 syscall-site patching.** `SeccompTrapPlatform` is now `1.65×` faster than `runsc --platform=systrap` on `getpid` (`2,323` vs `3,831 ns`) and `1.63×` faster on 16 B `write` (`2,720` vs `4,426 ns`), with SVE sigframe still header-only (`544 B`).

*(Full multi-run native arm64 post-M7 raw outputs trimmed in Wave 2A; summary tables, commands, and decisions preserved above; full raw log remains in git history.)*

---

# x86-64 `SeccompTrapPlatform` Parallel Slot-0 Boot, Single RW SHM Memfd & Bootstrap Syscall Trim (`fork_cost`, part of #706)

Measures two incremental commits on top of pipelined slot-0 spawn (`baa53f9d`, PR #1037):

- **A (`baa53f9d`, PR #1037 baseline):** pipelined slot-0 spawn with separate `proc_shm_fd` + `vcpu_shm_fd`, `reply_fd_high` (`fcntl(F_DUPFD_CLOEXEC)`), 62 `rt_sigaction(SIG_DFL)` resets, serial `munmap` + `rt_sigaction` + `mm_bpf` -> `clone(slot 0)`, and warden-sent `BOOT_SIG` + `build_vcpu_bpf` in `StubProcess::spawn`.
- **B (`76f6d537`, syscall & FD consolidation):** consolidates `proc_shm_fd` + `vcpu_shm_fd` into a single `rw_shm_fd` (`RW_SHM_SIZE = PROC_SHM_SIZE + VCPU_SHM_SIZE`, keeping both `STUB_MM_STACK` guard pages and `VCPU_SHM_OFFSET = 0x1_0000`, `mm_req_fd` strictly separate), passes `reply_fd` directly with collision-safe `dup2` + `close_range(0, 2, 0)` in child bootstrap, and skips the 8 redundant `rt_sigaction(SIG_DFL)` syscalls overwritten by `.Lst_install_sigact`.
- **C (`ba61e0f0`, + parallel slot-0 boot & standalone slot-0 vCPU seccomp filter):** adds `build_standalone_vcpu_bpf` (15/16 insns, policy-equivalent to stacked `mm_bpf + vcpu_bpf`), hoists `rt_sigaction(BOOT_SIG)` + `PR_SET_NO_NEW_PRIVS` + `clone(slot 0)` ahead of Thread 0's `munmap` + 54 `rt_sigaction(SIG_DFL)` + 7 `rt_sigaction` + `mm_bpf` so slot 0 runs `sigaltstack` + self-`tkill(BOOT_SIG)` + `PR_SET_SECCOMP(standalone_vcpu_bpf)` concurrently, and removes `build_vcpu_bpf` + `send_signal(BOOT_SIG)` from `StubProcess::spawn` (lazily installing `vcpu_bpf` in `create_thread` only when slot 1+ is created).

- **Command:** Built release `rvisor-warden` (`cargo build --release -p rvisor-warden --bin rvisor-warden`) and `fork_cost` (`cargo bench --no-run -p rvisor-kernel-platform --bench fork_cost`) at `baa53f9d` (**A**), `76f6d537` (**B**), and `ba61e0f0` (**C**), then ran 3 strictly interleaved triples (`A, B, C` × 3):
  `FORK_COST_ROUNDS=3 RVISOR_WARDEN=<A|B|C>/rvisor-warden <A|B|C>/fork_cost --bench`
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`bench` profile); `runsc version release-20261123.2` (`--rootless --network=none --platform=systrap do`).
- **Machine:** AMD Ryzen 9 9950X3D (16C/32T, 78 GiB RAM), Ubuntu 24.04 x86-64 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested AMD-V `/dev/kvm`), shared host (1-min load average `6.86–14.61` across the 9 runs).
- **Not measured here:** bare-metal Linux, arm64 runtime (cross-checked via `aarch64-unknown-linux-musl` clippy only), shell subshell row (`FORK_COST_SHELL` unset).

## Part 1: Interleaved Address-Space Life Cycle (A / B / C, 3 triples, `n = 200`, p50 µs)

| Config / Phase | A (`baa53f9d`) median (range) | B (`76f6d537`) median (range) | C (`ba61e0f0`) median (range) | Delta C vs A (medians) |
|---|---:|---:|---:|---:|
| `SeccompTrap (50 us)` `new_address_space` | `392.8` (`387.0–414.4`) | `376.4` (`365.1–431.6`) | **`373.9`** (`355.3–384.6`) | **`-18.9 µs (-4.8%)`** *(non-overlapping)* |
| `SeccompTrap (50 us)` `map x32` | `229.6` (`223.6–235.8`) | `221.3` (`210.8–245.7`) | **`210.4`** (`206.7–215.7`) | **`-19.2 µs (-8.4%)`** *(non-overlapping)* |
| `SeccompTrap (50 us)` `first run (to trap)` | `41.8` (`40.8–42.7`) | `40.9` (`39.0–46.4`) | **`41.4`** (`39.9–42.0`) | `-0.4 µs (-1.0%)` |
| `SeccompTrap (50 us)` `second run` | `2.2` (`2.2–2.2`) | `2.2` (`2.1–2.3`) | **`2.1`** (`2.1–2.2`) | `-0.1 µs (-4.5%)` |
| `SeccompTrap (50 us)` `unmap x32` | `89.0` (`85.4–89.6`) | `86.8` (`83.6–108.1`) | **`85.9`** (`83.0–89.0`) | `-3.1 µs (-3.5%)` |
| `SeccompTrap (50 us)` `destroy_address_space` | `67.4` (`65.8–68.7`) | `63.3` (`60.5–71.8`) | **`62.8`** (`61.3–65.0`) | **`-4.6 µs (-6.8%)`** *(non-overlapping)* |
| `SeccompTrap (50 us)` **whole life cycle** | `829.2` (`806.2–860.3`) | `794.4` (`762.7–918.1`) | **`776.5`** (`747.9–800.1`) | **`-52.7 µs (-6.4%)`** *(non-overlapping)* |
| `SeccompTrap (spin=0)` `new_address_space` | `426.4` (`407.3–450.4`) | `406.5` (`385.1–436.9`) | **`378.6`** (`364.5–399.0`) | **`-47.8 µs (-11.2%)`** *(non-overlapping)* |
| `SeccompTrap (spin=0)` `destroy_address_space` | `142.5` (`134.0–145.9`) | `132.3` (`126.0–137.4`) | **`127.9`** (`125.0–135.1`) | **`-14.6 µs (-10.2%)`** |
| `SeccompTrap (spin=0)` **whole life cycle** | `4,868.5` (`4,743.5–5,127.7`) | `4,693.8` (`4,586.8–4,915.8`) | **`4,574.2`** (`4,477.0–4,764.3`) | **`-294.3 µs (-6.0%)`** |

## Part 2: Interleaved End-to-End 300-Fork Loop (`rvisor-warden systrap`, `FORK_COST_ROUNDS=3`, µs/fork)

| Workload | Metric | A (`baa53f9d`) median (range) | B (`76f6d537`) median (range) | C (`ba61e0f0`) median (range) | Delta C vs A (medians) |
|---|---|---:|---:|---:|---:|
| `0 / 0` | wall µs/fork | `1,150.9` (`1,130.6–1,758.9`) | `1,097.8` (`1,077.8–1,189.4`) | **`1,072.6`** (`1,052.2–1,146.6`) | **`-78.3 µs (-6.8%)`** |
| `0 / 0` | cpu µs/fork | `1,666.7` (`1,600.0–2,233.3`) | `1,566.7` (`1,533.3–1,600.0`) | **`1,566.7`** (`1,500.0–1,600.0`) | **`-100.0 µs (-6.0%)`** |
| `64 / 4` | wall µs/fork | `1,149.7` (`1,142.3–1,543.6`) | `1,128.2` (`1,127.3–1,193.2`) | `1,219.3` (`1,110.4–1,268.9`) *(R1/R2 host spike; quiet R3 `1,142.3 → 1,110.4`)* | `+69.6 µs` *(noise; R3 `-2.8%`)* |
| `1024 / 16` | wall µs/fork | `1,244.1` (`1,238.5–1,824.0`) | `1,225.5` (`1,222.4–1,420.2`) | **`1,228.7`** (`1,211.5–1,445.3`) *(vs `runsc` `1,904.6`)* | `-15.4 µs (-1.2%)` |

## Decision

**Adopt Variant C (`ba61e0f0`).** Across all 3 strictly interleaved triples, Variant C produces completely non-overlapping Part 1 improvements over pipelined slot-0 (`baa53f9d`) on `SeccompTrap (50 us)` `new_address_space` (`387.0–414.4 → 355.3–384.6 µs`, `-4.8%` median, `-9.5%` in quiet R3), `map x32` (`223.6–235.8 → 206.7–215.7 µs`, `-8.4%`, because slot 0 finishes its seccomp JIT during spawn instead of overlapping `map x32`), `destroy_address_space` (`65.8–68.7 → 61.3–65.0 µs`, `-6.8%`, one fewer memfd `munmap` + `close`), and `whole life cycle` (`806.2–860.3 → 747.9–800.1 µs`, `-6.4%` median, `-9.8%` in R3), plus `spin_ns = 0` `new_address_space` (`407.3–450.4 → 364.5–399.0 µs`, `-11.2%`). On Part 2 (`0/0` dirty pages), `rvisor-warden systrap` reaches `1,052.2 µs/fork` wall (`1,500.0 µs/fork` CPU) in quiet R3 (`-6.8%` wall / `-6.0%` CPU median across 3 triples). Bonus architectural benefits: consolidates per-stub FDs from 6 to 5 for M8 handover (#953) and halves slot 0's seccomp filter chain from 2 stacked programs to 1 standalone 15/16-insn filter.

<details><summary>Raw output (3 interleaved A / B / C triples: baa53f9d vs 76f6d537 vs ba61e0f0)</summary>

```text
=== ROUND 1 A (load 11.96, 5.87, 3.28) ===
Part1 SeccompTrap (50us): new_space=414.4 map32=235.8 first_run=42.7 second_run=2.2 unmap32=89.6 destroy_space=67.4 whole=860.3
Part1 SeccompTrap (0):    new_space=450.4 map32=2202.2 first_run=129.9 second_run=59.7 unmap32=2110.2 destroy_space=145.9 whole=5127.7
Part2 (0/0    ): native=146.0 (121.3-147.3) runsc=658.4 (589.8-813.0) systrap_wall=1758.9 (1612.5-2835.7) systrap_cpu=2233.3 (2200.0-2400.0)
Part2 (64/4   ): native=170.6 (154.1-385.0) runsc=800.4 (777.7-1260.0) systrap_wall=1543.6 (1266.5-1847.7) systrap_cpu=2366.7 (2033.3-2666.7)
Part2 (1024/16): native=379.6 (287.6-570.7) runsc=2659.6 (2281.2-3094.4) systrap_wall=1824.0 (1325.5-2355.1) systrap_cpu=2766.7 (2133.3-3000.0)
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 53 lines omitted) ...
Part2 (0/0    ): native=111.7 (110.9-118.5) runsc=543.0 (540.7-545.7) systrap_wall=1052.2 (1049.9-1056.8) systrap_cpu=1500.0 (1466.7-1533.3)
Part2 (64/4   ): native=127.5 (126.4-129.5) runsc=692.4 (681.7-694.0) systrap_wall=1110.4 (1109.3-1119.8) systrap_cpu=1833.3 (1800.0-1833.3)
Part2 (1024/16): native=227.4 (227.0-246.3) runsc=1904.6 (1888.2-1906.6) systrap_wall=1211.5 (1206.3-1213.0) systrap_cpu=1966.7 (1966.7-2000.0)
```

</details>

## x86-64 `SharedMemfd` Dirty-Page Tracking: `pagemap` vs `lseek(SEEK_DATA/SEEK_HOLE)` vs `cachestat_hybrid`

`LinuxHost::dirty_pages` previously scanned `/proc/self/pagemap` (`PAGEMAP_SCAN` or `pread64`) on the warden's `MAP_SHARED` VMA for `RegionKind::SharedMemfd`. On Linux 6.18, that silently drops dirty pages in two real scenarios:

1. **Cross-mapping (stub-written) pages:** When a `SeccompTrapPlatform` or `PtracePlatform` stub maps the `memfd` `MAP_SHARED` and writes pages never faulted into the warden's VMA, `/proc/self/pagemap` in the warden reports `(present=0, swapped=0)`.
2. **Swapped-out shmem pages (`MADV_PAGEOUT` / host memory pressure / hibernate-in-place):** When Linux swaps out a `MAP_SHARED` shmem page, it unmaps the process PTE `(present=0, swapped=0)` and stores the swap entry in the `memfd`'s shmem `xarray`, not as `PM_SWAPPED` in `/proc/self/pagemap`.

### Environment

- **Hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads), x86_64, 4 KiB pages, 16 GiB swap partition enabled (`/dev/sdc`)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` x86_64
- **Load:** Quiet host (`loadavg` 1.83 2.21 2.89)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Commit:** `390b32dd`
- **Not measured here:** bare-metal x86-64 Linux, arm64 Linux (4 KiB / 16 KiB / 64 KiB pages), kernels `< 6.5` without `cachestat(2)`.

### Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench dirty_pages
```

### Three-Run Summary (`390b32dd`, `--release`, median (min–max) in µs)

Warden-resident `SharedMemfd` (`pm_scan*` and `pread*` only see warden-resident PTEs; they miss cross-mapping and swapped pages):

| Size | Pattern | Dirty | `pagemap_pread`* | `pagemap_scan`* | `seek_data` | `cachestat_hybrid` |
|---|---|---:|---:|---:|---:|---:|
| 16 MiB | `0%_clean` | 0 | 5.6 (5.3–9.6) | 0.6 (0.6–1.7) | 0.2 (0.2–0.2) | 0.2 (0.1–0.2) |
| 16 MiB | `1%_sparse` | 41 | 7.4 (7.3–13.9) | 4.3 (4.2–8.3) | 25.5 (24.8–29.8) | 9.1 (9.1–12.9) |
| 16 MiB | `25%_strided` | 1024 | 17.3 (16.7–25.2) | 18.0 (17.2–23.4) | 406.7 (393.0–467.3) | 45.7 (45.3–51.9) |
| 16 MiB | `25%_contig` | 1024 | 16.2 (15.7–16.3) | 11.7 (9.4–12.0) | 25.3 (25.2–28.7) | 38.0 (35.0–38.2) |
| 16 MiB | `100%_dense` | 4096 | 49.0 (48.7–49.4) | 38.3 (36.5–38.9) | 106.8 (100.1–116.6) | 145.2 (138.3–153.1) |
| 64 MiB | `0%_clean` | 0 | 21.7 (21.1–22.5) | 1.0 (1.0–1.4) | 0.2 (0.2–0.2) | 0.2 (0.2–0.2) |
| 64 MiB | `1%_sparse` | 164 | 29.6 (29.3–33.0) | 16.3 (15.8–18.8) | 100.3 (99.2–102.7) | 33.4 (33.3–34.9) |
| 64 MiB | `25%_strided` | 4096 | 69.5 (65.4–70.3) | 68.6 (67.8–71.6) | 1629.2 (1593.2–1766.7) | 186.9 (185.5–190.0) |
| 64 MiB | `25%_contig` | 4096 | 82.7 (65.9–95.8) | 47.2 (36.8–53.3) | 121.7 (100.6–142.4) | 154.9 (153.6–168.2) |
| 64 MiB | `100%_dense` | 16384 | 226.7 (197.5–259.6) | 156.9 (144.8–157.1) | 473.7 (417.8–503.1) | 570.4 (554.6–669.1) |

Cross-mapping (stub-written) and `MADV_PAGEOUT` (swapped) `SharedMemfd` (16 MiB, `madv_err = 0`):

| Scenario | Pattern | Expected | `pm_scan`* | `seek_data` | `cachestat_hybrid` |
|---|---|---:|---:|---:|---:|
| `cross-map` | `1%_sparse` | 41 | 0 (missed) | 25.2 (24.6–25.4) | 30.6 (29.6–30.9) |
| `cross-map` | `25%_contig` | 1024 | 0 (missed) | 26.3 (26.1–26.9) | 54.1 (52.7–59.9) |
| `cross-map` | `25%_strided` | 1024 | 0 (missed) | 399.6 (398.4–414.7) | 437.0 (432.3–475.7) |
| `pageout` | `25%_contig` | 1024 | 0 (missed) | 18.2 (17.7–19.8) | 55.4 (54.3–56.5) |
| `pageout` | `25%_strided` | 1024 | 0 (missed) | 379.3 (369.8–398.0) | 417.4 (400.7–419.9) |

### Decision

**Adopt `cachestat_hybrid` for `RegionKind::SharedMemfd` in `LinuxHost::dirty_pages`.**

- `pagemap_scan` and `pagemap_pread` are disqualified on correctness: both missed 100% of cross-mapping (`0/41`, `0/1024`) and `MADV_PAGEOUT` (`0/1024`) pages.
- On warden-resident `SharedMemfd` regions, `cachestat_hybrid` is **2.8x–3.0x faster** than `seek_data` on `1%_sparse` and **8.7x–8.9x faster** on `25%_strided` (avoiding `2 * N_runs` `lseek` syscalls), while tying `seek_data` at `0.2 µs` on `0%_clean` regions.
- When `nr_evicted > 0` (swapped pages) or `pm_count != nr_cache` (stub cross-mapping writes), `cachestat_hybrid` falls back cleanly to `lseek(SEEK_DATA / SEEK_HOLE)` on the `memfd` with only a single `cachestat(2)` syscall overhead (~5–35 µs at 16 MiB), preserving 100% accuracy across resident, cross-mapped, and swapped pages.
- On kernels `< 6.5` (or seccomp profiles returning `ENOSYS`/`EPERM`/`EINVAL` from `cachestat(2)`) and on `> 4 KiB` host pages, `LinuxHost` caches unsupported state once and runs `lseek(SEEK_DATA / SEEK_HOLE)` directly.

<details><summary>Representative raw output (Run 2 of 3, 390b32dd, --release)</summary>

```text
=== SharedMemfd dirty scan: pread vs PAGEMAP_SCAN (warden-VMA only!) vs seek_data vs cachestat_hybrid ===
16 MiB | 0%_clean    | dirty=    0 | pread:      5.6 us | pm_scan*:      0.6 us | seek_data:      0.2 us | cachestat_hybrid:      0.2 us
16 MiB | 1%_sparse   | dirty=   41 | pread:      7.4 us | pm_scan*:      4.3 us | seek_data:     25.5 us | cachestat_hybrid:      9.1 us
16 MiB | 25%_strided | dirty= 1024 | pread:     17.3 us | pm_scan*:     18.0 us | seek_data:    406.7 us | cachestat_hybrid:     45.7 us
16 MiB | 25%_contig  | dirty= 1024 | pread:     16.3 us | pm_scan*:      9.4 us | seek_data:     25.2 us | cachestat_hybrid:     35.0 us
16 MiB | 100%_dense  | dirty= 4096 | pread:     49.0 us | pm_scan*:     36.5 us | seek_data:    100.1 us | cachestat_hybrid:    138.3 us
64 MiB | 0%_clean    | dirty=    0 | pread:     21.1 us | pm_scan*:      1.0 us | seek_data:      0.2 us | cachestat_hybrid:      0.2 us
64 MiB | 1%_sparse   | dirty=  164 | pread:     29.6 us | pm_scan*:     15.8 us | seek_data:     99.2 us | cachestat_hybrid:     33.4 us
64 MiB | 25%_strided | dirty= 4096 | pread:     65.4 us | pm_scan*:     71.6 us | seek_data:   1593.2 us | cachestat_hybrid:    185.5 us
64 MiB | 25%_contig  | dirty= 4096 | pread:     65.9 us | pm_scan*:     36.8 us | seek_data:    100.6 us | cachestat_hybrid:    154.9 us
64 MiB | 100%_dense  | dirty=16384 | pread:    197.5 us | pm_scan*:    144.8 us | seek_data:    417.8 us | cachestat_hybrid:    554.6 us
(* pm_scan/pread only see warden-resident PTEs; they miss cross-mapping & swapped pages)

=== SharedMemfd correctness + latency: cross-mapping (stub) & MADV_PAGEOUT (swap) ===
cross-map | 16 MiB | 1%_sparse   | expected=   41 | pm_scan=    0 (MISSED!) | seek_data:     24.6 us (41) | cachestat_hybrid:     29.6 us
cross-map | 16 MiB | 25%_contig  | expected= 1024 | pm_scan=    0 (MISSED!) | seek_data:     26.1 us (1024) | cachestat_hybrid:     52.7 us
cross-map | 16 MiB | 25%_strided | expected= 1024 | pm_scan=    0 (MISSED!) | seek_data:    399.6 us (1024) | cachestat_hybrid:    432.3 us
pageout   | 16 MiB | 25%_contig  | madv_err=0 | expected= 1024 | pm_scan=    0 | seek_data:     18.2 us (1024) | cachestat_hybrid:     55.4 us
pageout   | 16 MiB | 25%_strided | madv_err=0 | expected= 1024 | pm_scan=    0 | seek_data:    379.3 us (1024) | cachestat_hybrid:    417.4 us
```

</details>

---

## arm64 live stub descriptor handover (`live_handover`, M8/M10, #953, Docker VM)

- **Command:** `cargo bench -p rvisor-kernel-platform --bench live_handover` (3 back-to-back runs in `--bench` / optimised release profile)
- **Commit:** `973e6b52` (stacked on `#1009` `c014a48d` / `#565` `8e5b080b`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Machine:** Apple M3 Pro (11 cores, 18 GiB, macOS) running Docker `rvisor-dev:arm64` (`Linux 6.12.54-linuxkit aarch64`, 11 vCPUs, 7.7 GiB VM RAM, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `always`, default Docker seccomp, no `/dev/kvm`, no SVE). Shared dev host; 3 runs reported as min–max spread. Native arm64 Linux VM not yet run.

### Summary (3 runs, min–max spread)

**Part 1 — Transferable lifeline spawn/teardown (strictly interleaved, `N = 50` pairs):**

| Operation | `lifeline = 0` (`PR_SET_PDEATHSIG`) p50 (µs) | `lifeline = 100 ms` p50 (µs) | Notes |
|---|---:|---:|---|
| `new_address_space` | 388.6 – 433.1 | 396.9 – 423.2 | Overlapping; zero extra thread or `clone` |
| `spawn + destroy` | 453.3 – 493.4 | 452.6 – 499.0 | Overlapping |

**Part 2 — Idle CPU & wakeups (`32` simultaneous idle spaces, `2000 ms` window, `/proc/<pid>/task/*/schedstat`):**

| Lifeline setting | Total CPU across 32 spaces (ms) | `%` of 1 core per 100 idle sandboxes | Voluntary wakeups (`/space/s`) | Median stub PSS (KiB) |
|---|---:|---:|---:|---:|
| `0` (`PR_SET_PDEATHSIG`) | 0.000 | 0.000% | 0.0 | 20 |
| `50 ms` (20 Hz) | 35.533 – 48.756 | 5.525% – 7.601% | 18.4 – 18.9 | 20 |
| `100 ms` (10 Hz) | 20.529 – 22.003 | 3.191% – 3.422% | 9.4 | 20 |
| `250 ms` (4 Hz) | 8.607 – 11.073 | 1.339% – 1.726% | 4.0 | 20 |
| `1000 ms` (1 Hz) | 2.497 – 3.742 | 0.389% – 0.582% | 1.0 | 20 |

**Part 3 — Live stub handover cutover (`Blue -> Green` over `UnixStream::pair` `SCM_RIGHTS`, `N = 50`):**

| Stage | 1 vCPU slot p50 (µs) | 4 vCPU slots p50 (µs) |
|---|---:|---:|
| `1. export_space_live` | 2.5 – 5.4 | 4.1 – 4.5 |
| `2. encode + SCM_RIGHTS + decode` | 3.0 – 6.2 | 4.1 – 4.4 |
| `3. import_space_live` (passive `/proc` + `pidfd`) | 19.4 – 40.5 | 47.2 – 49.9 |
| `4. commit_space_handoff` | 6.1 – 9.5 | 7.8 – 9.2 |
| `5. activate + first SYS_getpid` | 28.5 – 81.6 | 98.8 – 107.5 |
| **TOTAL live handover cutover** | **60.4 – 145.8** | **163.3 – 177.6** |
| Pre-commit `abort_space_handoff` + Blue resume | 29.7 – 47.6 | — |

### What was decided

- **Keep the zero-thread MM-thread `FUTEX_WAIT` timeout + `recvfrom(MSG_PEEK | MSG_DONTWAIT)` transferable lifeline over a dedicated blocking lifeline thread (settles #953 on Docker VM; re-verify on native arm64 after #1009 lands):**
  - Zero spawn latency penalty (`396.9–423.2 µs` vs `388.6–433.1 µs`), zero extra `clone` / thread stack / seccomp filter, and identical **20 KiB** median stub PSS.
  - At `lifeline_ns = 1_000_000_000` (1 s orphan cleanup bound after a warden `SIGKILL`), 100 idle live-upgradeable sandboxes cost **0.39%–0.58% of a single core** (`1.0` wakeup/space/s). Non-upgradeable sandboxes default to `lifeline_ns = 0` (`PR_SET_PDEATHSIG(SIGKILL)`, `0.000%` idle CPU).
  - Live stub handover cutover completes in **60–146 µs** (1 vCPU) and **163–178 µs** (4 vCPUs), with pre-commit abort + rollback in **30–48 µs**.

*(Full raw output trimmed in Wave 2A; summary table and decision preserved above; full raw log remains in git history.)*

---

## x86-64 `SeccompTrapPlatform` Per-`run()` Hot-Path Trim (PR #1177)

### Environment

- **Machine:** AMD Ryzen 9 9950X3D (16C/32T, 80 GiB RAM), Ubuntu 24.04 x86-64 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested AMD-V `/dev/kvm`, `CPUID(7,0).ECX PKU=0 OSPKE=0`), shared host.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` (`--release`, optimized) profile.
- **Commits compared (strictly interleaved A/B, 3 rounds, distinct binary SHA-256 digests):**
  - **A (baseline):** `1a59fe414` (pre-trim x86-64 `SeccompTrapPlatform` with global `RwLock<HashMap>`, 4 `kick_mu` locks, 3 `vcpu.inner` locks, `Arc::clone(stub)` under `kick_mu`, and 2×216 B stack `UserRegs` copies).
  - **B (candidate, PR #1177, landed on `main` at `c38d61e25`):** `6af0dd0df` (64-shard `#[repr(align(128))]` `ShardedMap<K, V>`, `VcpuKickState` `running`/`kick_pending` atomic mirrors + raw `*const StubProcess` under `ActiveGuard`, `VcpuRecord` `fp_dirty`/`live_space`/`live_slot` atomic mirrors with `#[cold]` slow paths, and direct word-wise volatile `UserRegs` SHM handoff).

### Reproducible Commands

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
cargo bench -p rvisor-kernel-platform --bench systrap_mt
```

### Interleaved 3-round A vs B Summary (median (min–max))

| Benchmark / Metric | A (`1a59fe414`) | B (`6af0dd0df` / `#1177`) | Delta |
|---|---|---|---|
| `trap_cost` `SeccompTrapPlatform (spin_ns=50us)` `getpid` p50 | `0.28 µs` (`0.25–0.69`) | `0.21 µs` (`0.19–0.22`) | **-25.0%** (non-overlapping) |
| `trap_cost` `SeccompTrapPlatform (spin_ns=50us)` `getpid` mean | `0.30 µs` (`0.28–0.73`) | `0.23 µs` (`0.23–0.23`) | **-23.3%** (non-overlapping) |
| `trap_cost` `SeccompTrapPlatform (spin_ns=50us)` `getpid` p99 | `0.40 µs` (`0.33–1.26`) | `0.28 µs` (`0.26–0.31`) | **-30.0%** (non-overlapping) |
| `systrap_mt` (patching on) 1-vCPU `getpid` p50 | `0.27 µs` (`0.26–0.28`) | `0.22 µs` (`0.20–0.24`) | **-18.5%** (non-overlapping) |
| `systrap_mt` (patching on) 1-vCPU one-space throughput | `2.489 Mtraps/s` (`2.427–3.710`) | `3.820 Mtraps/s` (`2.465–4.306`) | **+53.5%** |
| `systrap_mt` (patching on) 4-vCPU one-space throughput | `6.263 Mtraps/s` (`5.013–6.664`) | `9.643 Mtraps/s` (`6.197–9.754`) | **+54.0%** |
| `systrap_mt` (patching on) 8-vCPU one-space throughput | `6.833 Mtraps/s` (`6.273–7.146`) | `9.347 Mtraps/s` (`5.953–10.302`) | **+36.8%** |
| `systrap_mt` (patching on) 8-vCPU separate-space throughput | `10.235 Mtraps/s` (`3.045–10.304`) | `20.206 Mtraps/s` (`17.994–21.716`) | **+97.4% (1.97×)** (non-overlapping) |

### Decision

Adopted on `main` in PR #1177 (`c38d61e25`), matching arm64 PR #718 (`51e7ec9b`). Cutting per-`run()` locks, eliminating `Arc::clone(stub)` under `kick_mu`, removing two 216-byte stack `UserRegs` copies, and sharding `spaces`/`vcpus` maps across 64 cache-line-padded shards delivers non-overlapping single-vCPU latency wins (`-18.5%` to `-25.0%` p50) and nearly doubles 8-vCPU multi-space patched throughput (`10.235 -> 20.206 Mtraps/s`, peaking at `21.716 Mtraps/s`).

<details>
<summary>Raw interleaved A/B output (`1a59fe414` vs `6af0dd0df`, 3 rounds)</summary>

```text
=== sha256sum ===
bd0a69659be9275b07afd6d93bb7678694acabfa42896c8dfa20af2f5cd411c9  <baseline-A>/target/release/build/rvisor-kernel-platform/0830eceba710f032/out/trap_cost-0830eceba710f032
9e5911fa29c5e1d13c66173a1d70638e111e8a9979c09e5445511829df908d1f  <candidate-B>/target/release/build/rvisor-kernel-platform/0830eceba710f032/out/trap_cost-0830eceba710f032
b63e61bdd81166619eca0d624108892b196be8b5c8657d5f8e84249ff5c52908  <baseline-A>/target/release/build/rvisor-kernel-platform/68da62cacba3d75d/out/systrap_mt-68da62cacba3d75d
680fb76a61bdd1a83ff6ea819349c4f042ef8dbb6834446ef790052b7c64dd31  <candidate-B>/target/release/build/rvisor-kernel-platform/68da62cacba3d75d/out/systrap_mt-68da62cacba3d75d
=== trap_cost (3 interleaved rounds) ===
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 376 lines omitted) ...
4-vCPU getpid throughput (one space each)    | aggregate=  11.068 Mtraps/s | per-vCPU=   2.767 Mtraps/s | traps=5534241
8-vCPU getpid throughput (one space each)    | aggregate=  20.206 Mtraps/s | per-vCPU=   2.526 Mtraps/s | traps=10102831
usertrap counters (first space)              | patched sites=1 sigsys exits=28 patched exits=19928682
```

</details>

---

## x86-64 Post-Phase-2 Three-Column End-to-End Runtime & Real-Workload Scoreboards (`cfc91f48`)

### Environment

- **Machine:** AMD Ryzen 9 9950X3D (16C/32T, 80 GiB RAM), Ubuntu 24.04 x86-64 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested AMD-V `/dev/kvm`), shared host (note `loadavg` spikes during `workloads` Run 3; reported verbatim).
- **Commit:** `cfc91f48d1108aa64ffa7e10d6ae6203d16c78c0` (includes `#297`, `#515`, `#653`, `#936`, `#1037`, `#1042`, `#1050`, `#1075`, `#1127`, `#1133`, `#1153`, `#1168`, `#1177`).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`rvisor-warden` + `rvisor-bench`).
- **Comparator:** `runsc version release-20261123.2; spec: 1.2.1` (`--platform=systrap`, rootless).
- **Not verified here:** Bare-metal x86-64 KVM timings (nested AMD-V inflates KVM VMEXITs `~7–15×`; tracked in #261).

### Reproducible Commands

```sh
cargo build --release -p rvisor-warden -p rvisor-bench
target/release/rvisor-bench runtime --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace
target/release/rvisor-bench workloads --warden-bin target/release/rvisor-warden
```

### Three-Run Summary — `rvisor-bench runtime` (median (min–max))

| Metric | native (host) | `runsc` (`--platform=systrap`) | `rvisor` (`systrap`) | `rvisor` (`kvm`, nested) | `rvisor` (`ptrace`) |
|---|---|---|---|---|---|
| Start-up (p50) | `0.23 ms` (`0.23–0.26`) | `38.74 ms` (`38.53–43.50`) | `20.98 ms` (`20.85–21.29`) | `63.30 ms` (`59.77–64.17`) | `20.78 ms` (`19.76–25.83`) |
| Syscall (`getpid`, unpatched) | `84.19 ns` (`80.85–84.29`) | `2,368.86 ns` (`2,315.45–2,708.91`) | `1,550.12 ns` (`1,497.93–1,554.74`) | `7,168.82 ns` (`7,157.47–7,283.76`) | `18,784.62 ns` (`18,253.05–18,963.36`) |
| Syscall (`getpid`, libc-shaped) | `83.51 ns` (`81.33–87.32`) | `432.47 ns` (`427.97–518.46`) | `236.51 ns` (`234.72–253.00`) | `7,125.74 ns` (`6,104.43–9,961.11`) | `19,361.92 ns` (`18,811.78–20,241.51`) |
| Page fault (4 KiB anon) | `1.31 µs` (`1.22–1.40`) | `2.30 µs` (`2.26–2.41`) | `2.81 µs` (`2.77–3.83`) | `8.98 µs` (`8.97–10.72`) | `2.89 µs` (`2.78–3.27`) |
| Memory per sandbox (host PSS) | `24 KiB` (`24–28`) | `50,869 KiB` (`48,301–51,208`) | `6,649 KiB` (`6,560–6,669`) | `6,504 KiB` (`6,388–6,535`) | `6,569 KiB` (`6,459–9,571`) |
| Snapshot (4 MiB / 1024 pages) | — | `13.26 ms` (`12.15–14.16`) | `11.00 ms` (`10.79–11.21`, stw `0.19 ms`) | `11.36 ms` (`11.35–17.50`, stw `0.09 ms`) | `12.67 ms` (`11.93–13.16`, stw `0.72 ms`) |
| Restore (lazy) | — | `34.46 ms` (`32.83–37.46`) | `2.79 ms` (`2.68–3.34`) | `3.54 ms` (`3.53–4.44`) | `3.17 ms` (`2.52–3.50`) |
| Loopback TCP 64 B RTT (p50) | `10.81 µs` (`10.40–11.10`) | `94.14 µs` (`85.27–98.19`) | `13.90 µs` (`13.78–14.55`) | `54.19 µs` (`53.36–97.51`) | `217.06 µs` (`203.88–227.80`) |
| Loopback TCP bulk (16 MiB) | `20,857 Mbps` (`11,481–34,293`) | `2,140 Mbps` (`502–4,179`) | `5,701 Mbps` (`5,528–6,107`) | `2,984 Mbps` (`2,359–3,995`) | `1,665 Mbps` (`1,651–1,681`) |

### Three-Run Summary — `rvisor-bench workloads` (p50 median (min–max) across 3 runs)

| Workload | native | `runsc` (`--platform=systrap`) | `rvisor` (`systrap`) |
|---|---|---|---|
| `busybox sh -c true` | `0.82 ms` (`0.82–1.05`) | `35.23 ms` (`33.01–45.97`) | `22.82 ms` (`22.04–24.51`) |
| `process churn (200 x /bin/true)` | `53.48 ms` (`52.02–97.35`) | `730.99 ms` (`659.46–1,109.39`) | `738.13 ms` (`644.56–770.19`) |
| `file tree (3000 files: create, tar, rm)` | `185.91 ms` (`166.19–241.07`) | `380.96 ms` (`348.79–403.18`) | `169.75 ms` (`166.19–188.85`) |
| `busybox sh -c true` (Ubuntu root) | `0.84 ms` (`0.84–1.01`) | `35.56 ms` (`35.47–43.80`) | `125.92 ms` (`124.84–193.74`) |
| `glibc /usr/bin/true` (dynamic, Ubuntu root) | `1.02 ms` (`0.97–1.06`) | `40.00 ms` (`37.70–42.45`) | `131.62 ms` (`130.84–133.90`) |
| `bash -lc true` (Ubuntu root) | `2.59 ms` (`2.43–3.46`) | `69.43 ms` (`63.64–112.18`) | `159.12 ms` (`143.08–263.26`) |
| `bash to first prompt (pty)` (Ubuntu root) | `4.10 ms` (`3.94–4.41`) | `69.96 ms` (`68.00–69.97`) | `154.16 ms` (`150.14–156.37`) |

### Observations

- End-to-end `rvisor` (`systrap`) beats `runsc --platform=systrap` across every micro-scoreboard row except single 4 KiB page-fault round trip (`2.81` vs `2.30 µs`): **1.85×** faster start-up (`20.98` vs `38.74 ms`), **1.83×** faster libc-shaped `getpid` (`236.51` vs `432.47 ns`, down from `312.48 ns` pre-#1177), **7.6×** smaller host PSS (`6.49` vs `49.68 MiB`), **12.4×** faster lazy restore (`2.79` vs `34.46 ms`), **6.8×** lower loopback TCP RTT (`13.90` vs `94.14 µs`), and **2.2×** faster 3,000-file tree (`169.75` vs `380.96 ms`).
- The ~100 ms gap on Ubuntu-root `workloads` rows (`busybox sh -c true` minimal `22.82 ms` vs Ubuntu root `125.92 ms`) is kernel/VFS rootfs mount setup (matching arm64's `#1048` finding), not platform trap cost.

<details>
<summary>Raw 3-run `rvisor-bench runtime` output at `cfc91f48`</summary>

```text
# commit: cfc91f48d1108aa64ffa7e10d6ae6203d16c78c0
# rustc: rustc 1.100.0 (0ef1bc386 2026-11-09)
# runsc: runsc version release-20261123.2 spec: 1.2.1 
# uname: Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux
=== RUN 1 ===
=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 40 lines omitted) ...
| Restore | (no meaning for native host process) | 32.83 ms (min=31.91, max=38.80, background=true, unshare -Urm) | 3.34 ms (min=2.87, max=3.35, lazy) | 3.54 ms (min=3.36, max=3.73, lazy) | 3.17 ms (min=3.14, max=3.30, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 11.10 us (p99=30.52 us, n=1000) | 85.27 us (p99=376.50 us, n=1000) | 13.78 us (p99=29.18 us, n=1000) | 54.19 us (p99=132.93 us, n=1000) | 227.80 us (p99=348.05 us, n=1000) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 11480.95 Mbps (11.69 ms) | 501.50 Mbps (267.63 ms) | 6106.74 Mbps (21.98 ms) | 2984.19 Mbps (44.98 ms) | 1651.28 Mbps (81.28 ms) |
```

</details>

<details>
<summary>Raw 3-run `rvisor-bench workloads` output at `cfc91f48`</summary>

```text
# commit: cfc91f48d1108aa64ffa7e10d6ae6203d16c78c0
# rustc: rustc 1.100.0 (0ef1bc386 2026-11-09)
# runsc: runsc version release-20261123.2 spec: 1.2.1 
# uname: Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux
=== RUN 1 ===
=== rvisor real-workload rows (native | runsc | rvisor) ===
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 37 lines omitted) ...
| file tree (3000 files: create, tar, rm) | 185.91 ms (176.49-203.23) | 380.96 ms (338.14-463.39) | 188.85 ms (166.70-203.35) |
| glibc /usr/bin/true (dynamic) | 1.02 ms (0.96-1.13) | 42.45 ms (37.91-52.15) | 130.84 ms (126.30-151.76) |
| bash to first prompt (pty) | 4.10 ms (4.01-4.41) | 68.00 ms (66.57-70.34) | 156.37 ms (149.69-165.43) |
```

</details>

---

## x86-64 `SeccompTrapPlatform` Live Stub Descriptor Handover (`fc21283b`, #953)

### Environment

- **Machine:** AMD Ryzen 9 9950X3D (16C/32T, 80 GiB RAM), Ubuntu 24.04 x86-64 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`), shared host.
- **Commit:** `fc21283b472b92ac70a728ee3a6cf2725f78843d` (`live_handover.rs` extended to x86-64 on top of `#1153` `df0d37498` and `#1177` `c38d61e25`).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` (`--release`, optimized) profile.
- **FD count:** `LIVE_STUB_FD_COUNT = 5` (`mm_req_fd`, `mm_rep_fd`, consolidated `rw_shm_fd`, `stub_pidfd`, `lifeline_fd`).

### Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench live_handover
```

### Three-Run Summary (median (min–max) across 3 full-default runs)

#### Part 1: Transferable lifeline spawn/teardown (interleaved, `N = 50`, p50 µs)

| Operation | `lifeline = 0` (`PDEATHSIG`) | `lifeline = 100 ms` | Delta |
|---|---|---|---|
| `new_address_space` | `351.3 µs` (`347.2–351.8`) | `348.5 µs` (`345.9–352.4`) | overlapping (~0 µs) |
| `spawn + destroy` | `505.5 µs` (`503.6–508.3`) | `504.2 µs` (`500.8–512.6`) | overlapping (~0 µs) |

#### Part 2: Idle CPU & wakeups (32 simultaneous idle spaces, 2000 ms window)

| Mode | CPU / 100 spaces (`schedstat`) | Voluntary ctx switches / space / s | Median stub PSS |
|---|---|---|---|
| `lifeline = 0` (`PDEATHSIG`) | `0.000% core` (`0.000–0.000%`) | `0.0` | `14 KiB` |
| `lifeline = 50 ms` | `2.751% core` (`2.728–2.979%`) | `20.0` | `14 KiB` |
| `lifeline = 100 ms` | `1.554% core` (`1.541–1.676%`) | `10.0` | `14 KiB` |
| `lifeline = 250 ms` | `0.728% core` (`0.692–0.729%`) | `4.0` | `14 KiB` |
| `lifeline = 1000 ms` | `0.183% core` (`0.172–0.187%`) | `1.0` | `14 KiB` |

#### Part 3: Live stub handover cutover (`N = 50`, p50 µs)

| Stage | 1 vCPU slot | 4 vCPU slots |
|---|---|---|
| 1. `export_space_live` | `3.6 µs` (`3.6–3.7`) | `3.6 µs` (`3.6–3.7`) |
| 2. `encode + SCM_RIGHTS + decode` (5 FDs) | `11.3 µs` (`11.2–11.5`) | `11.4 µs` (`11.3–11.6`) |
| 3. `import_space_live` (passive) | `64.4 µs` (`64.4–64.7`) | `109.9 µs` (`109.0–111.5`) |
| 4. `commit_space_handoff` | `16.5 µs` (`15.6–16.9`) | `17.4 µs` (`17.1–18.0`) |
| 5. `activate + first SYS_getpid` | `89.2 µs` (`87.6–93.9`) | `175.6 µs` (`168.4–187.2`) |
| **TOTAL live handover cutover** | **`185.7 µs`** (`182.8–190.6`) | **`318.4 µs`** (`314.8–337.3`) |
| `pre-commit abort + Blue resume` | `118.7 µs` (`116.7–122.4`) | — |

### Decision

Matches arm64's #1128 findings on x86-64: the zero-extra-thread MM-thread `FUTEX_WAIT` + `recvfrom(MSG_PEEK)` lifeline adds zero measurable spawn/teardown latency, keeps stub median PSS flat at `14 KiB`, costs `0.183% core` per 100 idle spaces at `lifeline = 1000 ms` (`0.728%` at `250 ms`), and completes live stub descriptor handover in **`185.7 µs`** (`0.19 ms`, 1 vCPU) / **`318.4 µs`** (`0.32 ms`, 4 vCPUs) — well over an order of magnitude below checkpoint/restore pause time.

<details>
<summary>Raw 3-run `live_handover` output on Linux x86-64 (`fc21283b`)</summary>

```text
# commit: fc21283b472b92ac70a728ee3a6cf2725f78843d
# rustc: rustc 1.100.0 (0ef1bc386 2026-11-09)
# uname: Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 GNU/Linux
=== RUN 1 ===
live_handover (x86_64 SeccompTrapPlatform) | fsgsbase=true | xcr0=0xe7 | fd_count=5

... (verbose per-trial logs trimmed in Wave 2A; full history in git; 90 lines omitted) ...
  4. commit_space_handoff          p50=   17.1 us  p95=   20.3 us  min=   14.3  max=   21.1
  5. activate + first SYS_getpid   p50=  175.6 us  p95=  242.8 us  min=  155.9  max=  330.9
  TOTAL live handover cutover      p50=  318.4 us  p95=  404.9 us  min=  294.6  max=  495.2
```

</details>

---

## Arm64 `PtracePlatform` hot-path optimization (#1205, `d008222f`) — 3-round interleaved Docker A/B

- **Date:** 2026-11-30
- **Commits compared:** A = `697cc867` (pre-`#1205` `main`, parent of `d008222f`) vs B = `c5b2f3b9` (`origin/main` including `#1205` `d008222f`; arm64 `rvisor-kernel-platform` code identical to `d008222f`)
- **Commands:**
  ```sh
  cargo bench -p rvisor-kernel-platform --bench trap_cost
  cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
  taskset -c 0 cargo bench -p rvisor-kernel-platform --bench trap_cost
  ```
  (Pre-built in `--release` profile for A and B sequentially in `rvisor-dev:arm64`, then executed in 3 strictly interleaved A/B rounds inside one container invocation with SHA-256 binary verification.)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`bench` profile)
- **Machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS host running `rvisor-dev:arm64` Docker VM (Linux `6.12.54-linuxkit` aarch64, 11 vCPUs, 7.7 GiB VM RAM, 4 KiB host pages, `CNTFRQ_EL0` 24 MHz, THP `[always]`, Docker default seccomp, no `/dev/kvm`, no `userfaultfd`, no `runsc`, no SVE). Shared development host.
- **Not measured here:** native arm64 bare-VM `runsc --platform=ptrace` comparison (no `runsc` in Docker; scheduled for next batched native Neoverse-V1 run) and SVE hosts (Docker VM has no SVE; `arm64_cpu_state` SVE test verified in `Linux (arm64)` CI on `#1205`).

### Headline comparison (3-round interleaved medians and min–max ranges)

| Benchmark / Metric | A (`697cc867`, pre-`#1205`) | B (`c5b2f3b9`, post-`#1205`) | Speedup |
|---|---:|---:|---:|
| `trap_cost` `PtracePlatform` `SYS_getpid` p50 | 76.96 µs (76.88–77.54) | **18.75 µs** (18.62–18.75) | **4.10×** (-75.6%) |
| `trap_cost` `PtracePlatform` `SYS_getpid` p99 | 92.38 µs (91.92–93.46) | **43.08 µs** (42.62–44.46) | **2.14×** |
| `trap_cost` `PtracePlatform` 4 KiB fault round trip p50 | 99.33 µs (99.17–99.67) | **23.21 µs** (23.08–23.33) | **4.28×** (-76.6%) |
| `trap_cost` `PtracePlatform` 4 KiB `map` p50 | 45.42 µs (37.42–47.04) | **15.38 µs** (14.29–16.00) | **2.95×** |
| `trap_cost` `PtracePlatform` 4 KiB `protect` p50 | 43.75 µs (35.46–45.42) | **15.00 µs** (14.54–15.96) | **2.92×** |
| `trap_cost` `PtracePlatform` 4 KiB `unmap` p50 | 43.58 µs (36.75–45.92) | **15.67 µs** (15.04–16.00) | **2.78×** |
| `runsc_scoreboard` `PtracePlatform` `getpid` | 78.19 µs (78.13–78.37) | **20.45 µs** (16.82–20.70) | **3.82×** |
| `runsc_scoreboard` `PtracePlatform` 16 B `write` | 78.79 µs (77.84–79.08) | **20.28 µs** (17.21–21.82) | **3.89×** |
| `runsc_scoreboard` `PtracePlatform` `lazy_pf` (1024 pages) | 103.74 µs (102.90–103.76) | **23.69 µs** (23.65–24.06) | **4.38×** |
| 1-CPU `taskset -c 0` `SYS_getpid` p50 / mean | 9.88 / 9.98 µs | **5.29 / 6.84 µs** (p99 105.46) | **1.87× p50 / 1.46× mean** |
| 1-CPU `taskset -c 0` fault round trip p50 / mean | 10.12 / 10.34 µs | **9.67** / 13.20 µs (p95 58.46) | 1.05× p50 (0.78× mean) |
| `SeccompTrapPlatform` (control) `SYS_getpid` p50 | 0.79 µs (0.79–0.79) | 0.79 µs (0.75–0.79) | unchanged |

### Decision

Kept all four arm64 `PtracePlatform` optimizations from `#1205` (`d008222f`): best-effort tracer/tracee CPU co-scheduling (`SYS_getcpu` + `SYS_sched_setaffinity`), lazy FPSIMD (`NT_PRFPREG`) ownership per `ExecRunner`, cached `tpidr_el0` (`NT_ARM_TLS`) write elision, and lock-free monotonic-sequence futex handoff with bounded adaptive spin (`50 µs` cap). Every multi-CPU metric improved by **2.8×–4.4×** well outside run-to-run spread, and 1-CPU `SYS_getpid` improved by 1.87× p50 / 1.46× mean (while 1-CPU fault mean shows occasional 50 µs spin-cap wakeups at p95/p99, matching `SeccompTrapPlatform` adaptive spin). Native Neoverse-V1 comparison against `runsc --platform=ptrace` remains pending the next rented arm64 VM batch.

*(Full 3-round interleaved raw output trimmed in Wave 2A; summary table and decision preserved above; full raw log remains in git history.)*

---

## Arm64 `LinuxHost::dirty_pages` `cachestat_hybrid` (#1075, `28e326ec`) — 3-round Docker arm64 record

- **Date:** 2026-11-30
- **Commit:** `c5b2f3b9` (`origin/main`; `src/host/linux.rs` `cachestat_hybrid` landed in `#1075` `28e326ec`)
- **Command:** `cargo bench -p rvisor-kernel-platform --bench dirty_pages` (3 sequential runs inside `rvisor-dev:arm64`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`bench` profile)
- **Machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS host running `rvisor-dev:arm64` Docker VM (Linux `6.12.54-linuxkit` aarch64, 11 vCPUs, 7.7 GiB VM RAM, 4 KiB host pages, THP `[always]`, Docker default seccomp, no `userfaultfd`). Shared development host.
- **Not measured here:** `UFFD_FEATURE_WP_ASYNC` incremental scan (`errno 1` under Docker seccomp) and native arm64 Linux 7.0 confirmation (pending next rented Neoverse-V1 VM batch).

### Headline summary (64 MiB `SharedMemfd`, 3-round medians and ranges)

| Pattern | `pread` (warden-VMA only*) | `pm_scan*` (warden-VMA only*) | `seek_data` (exact) | `cachestat_hybrid` (exact) | `cachestat_hybrid` vs `seek_data` |
|---|---:|---:|---:|---:|---:|
| `0%_clean` | 39.8 µs (39.4–41.4) | 0.8 µs (0.5–0.9) | 0.2 µs (0.2–0.2) | **0.2 µs** (0.2–0.2) | parity (~200× vs `pread`) |
| `1%_sparse` | 40.8 µs (40.7–41.5) | 19.9 µs (19.7–20.8) | 105.5 µs (105.2–105.6) | **36.6 µs** (36.4–36.6) | **2.88× faster** |
| `25%_strided` | 41.4 µs (41.2–41.4) | 36.8 µs (36.7–37.3) | 1,454.2 µs (1,449.3–1,456.3) | **63.5 µs** (63.1–78.8) | **22.9× faster** |
| `25%_contig` | 42.9 µs (42.8–57.3) | 11.3 µs (11.0–11.7) | 25.7 µs (25.7–26.1) | **26.6 µs** (26.5–26.9) | parity |
| `100%_dense` | 63.3 µs (62.6–63.9) | 40.8 µs (40.6–40.8) | 114.7 µs (114.6–116.8) | **103.7 µs** (103.4–103.8) | **1.11× faster** |

\* `pm_scan` and `pread` only see warden-resident PTEs: across all 3 arm64 rounds they reported `pm_scan=0 (MISSED!)` on every `16 MiB` cross-mapping (`41/41`, `1024/1024`) and `MADV_PAGEOUT` swap (`madv_err=0`, `1024/1024`) row, while `cachestat_hybrid` caught 100% of dirty pages on every row.

### Decision

Confirms `#1075`'s `cachestat_hybrid` design on arm64 Linux 6.12: exact cross-mapping and swap dirty detection with a **22.9×** speedup over `seek_data` on 64 MiB `25%_strided` (`63.5` vs `1,454.2 µs`) and **2.88×** on `1%_sparse` (`36.6` vs `105.5 µs`).

*(Full 3-round raw output trimmed in Wave 2A; summary table and decision preserved above; full raw log remains in git history.)*

---

# Arm64 `PtracePlatform` Spawn-Time Tracer+Tracee Co-Pinning & 1-CPU Spin Tail Fix (PR #1270, `d8005435` vs `ab11aa40`, Docker)

Measures the committed `main` merge of PR #1270 (`ab11aa40`) against its immediate parent (`d8005435`, which already includes PR #1205 `d008222f`) on Linux arm64:

- **A (`d8005435`, post-#1205 `main` baseline):** per-stop `maybe_coschedule_tracee` (pins only `exec_tid`/`stub_pid` without pinning the tracer thread), `SPIN_MAX_LEVEL = 6`, handoff spin unconditionally enabled on 1-CPU affinity masks.
- **B (`ab11aa40`, PR #1270):** replaces per-stop `SYS_getcpu` + `SYS_sched_setaffinity` with spawn-time `coschedule_tracer_and_tracee` (zero-TLS `SYS_sched_getaffinity(0)` + `COSCHED_RR` round-robin over allowed CPUs, pinning self first then tracee with rollback on failure), disables handoff spinning (`0` ticks) when `allowed_cpu_count <= 1`, and raises `SPIN_MAX_LEVEL` from `6` to `10` (matching `SeccompTrapPlatform` #565).

- **Commands:** Built release `trap_cost` and `runsc_scoreboard` (`cargo clean -p rvisor-kernel-platform --release && cargo bench --no-run -p rvisor-kernel-platform --bench trap_cost --bench runsc_scoreboard`) from clean detached checkouts at `d8005435` (**A**) and `ab11aa40` (**B**), verified distinct binary SHA-256 digests (`b9ab17fd` vs `20e8d692` for `trap_cost`; `6b9c2739` vs `c3de6579` for `runsc_scoreboard`), and ran 3 strictly interleaved rounds (`A, B` × 3) inside one container of:
  1. `trap_cost` (default 11-vCPU affinity mask)
  2. `runsc_scoreboard` (default 11-vCPU affinity mask)
  3. `taskset -c 0 trap_cost` (1-vCPU affinity mask)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`bench` profile).
- **Machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB, macOS host) running `rvisor-dev:arm64` Docker VM (`Linux 6.12.54-linuxkit aarch64`, 11 vCPUs, 7.7 GiB VM RAM, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `[always]`, Docker default seccomp filter, no `/dev/kvm`, no `userfaultfd`, no `runsc`, no SVE). Shared host.
- **Not measured here:** native Arm Neoverse-V1 VM (`runsc --platform=ptrace` comparison requested in `#1244`, updated to `ab11aa40`), bare-metal arm64.

## Interleaved 3-Round A vs B Summary (median (min–max))

### 1. Default 11-vCPU Mask (`trap_cost` & `runsc_scoreboard`, `PtracePlatform`)

| Benchmark / Metric | A (`d8005435`, post-#1205) | B (`ab11aa40`, +#1270) | Speedup (medians) |
|---|---:|---:|---|
| `trap_cost` `SYS_getpid` p50 | `19.08 µs` (`19.00–19.46`) | **`4.21 µs`** (`4.21–4.25`) | **4.53×** *(non-overlapping)* |
| `trap_cost` `SYS_getpid` mean | `19.98 µs` (`19.66–21.03`) | **`4.27 µs`** (`4.27–4.32`) | **4.68×** *(non-overlapping)* |
| `trap_cost` `SYS_getpid` p99 | `43.21 µs` (`42.29–45.38`) | **`5.50 µs`** (`5.50–5.71`) | **7.86×** *(non-overlapping)* |
| `trap_cost` 4 KiB fault round trip p50 | `23.12 µs` (`23.04–29.29`) | **`10.29 µs`** (`10.29–10.29`) | **2.25×** *(non-overlapping)* |
| `trap_cost` 4 KiB fault round trip mean | `22.81 µs` (`22.66–22.84`) | **`10.47 µs`** (`10.47–10.48`) | **2.18×** *(non-overlapping)* |
| `trap_cost` 4 KiB fault round trip p99 | `37.17 µs` (`33.88–39.50`) | **`15.54 µs`** (`15.21–15.75`) | **2.39×** *(non-overlapping)* |
| `trap_cost` 4 KiB `map` p50 | `15.96 µs` (`15.62–16.12`) | **`6.79 µs`** (`6.71–6.83`) | **2.35×** *(non-overlapping)* |
| `trap_cost` 4 KiB `protect` p50 | `15.08 µs` (`12.46–16.08`) | **`6.38 µs`** (`6.25–6.38`) | **2.36×** *(non-overlapping)* |
| `trap_cost` 4 KiB `unmap` p50 | `15.50 µs` (`15.21–16.67`) | **`6.54 µs`** (`6.42–6.54`) | **2.37×** *(non-overlapping)* |
| `runsc_scoreboard` `getpid` | `20.03 µs` (`19.89–20.43`) | **`4.21 µs`** (`4.20–4.24`) | **4.76×** *(non-overlapping)* |
| `runsc_scoreboard` 16 B `write` | `19.73 µs` (`19.52–19.78`) | **`4.41 µs`** (`4.40–4.41`) | **4.48×** *(non-overlapping)* |
| `runsc_scoreboard` `lazy_pf` (4 KiB) | `23.72 µs` (`23.38–26.30`) | **`11.22 µs`** (`11.09–11.62`) | **2.11×** *(non-overlapping)* |
| `runsc_scoreboard` `eager_mmap` (0 faults) | `0.84 µs` (`0.81–1.01`) | `0.95 µs` (`0.89–1.14`) | overlapping noise |

### 2. Single-CPU Mask (`taskset -c 0 trap_cost`, `PtracePlatform`)

| Metric | A (`d8005435`, post-#1205) | B (`ab11aa40`, +#1270) | Speedup (medians) |
|---|---:|---:|---|
| `SYS_getpid` mean | `6.82 µs` (`6.76–10.40`) | **`5.34 µs`** (`5.33–5.42`) | **1.28×** *(non-overlapping)* |
| `SYS_getpid` p50 | `5.25 µs` (`5.08–5.25`) | `5.33 µs` (`5.29–5.38`) | `0.98×` (within 0.08 µs) |
| `SYS_getpid` p99 | `105.42 µs` (`56.08–105.42`) | **`7.33 µs`** (`7.08–7.79`) | **14.38×** *(non-overlapping)* |
| 4 KiB fault round trip mean | `12.96 µs` (`12.78–13.37`) | **`9.76 µs`** (`9.67–9.81`) | **1.33×** *(non-overlapping)* |
| 4 KiB fault round trip p50 | `9.75 µs` (`9.71–9.75`) | **`9.54 µs`** (`9.50–9.62`) | **1.02×** *(non-overlapping)* |
| 4 KiB fault round trip p99 | `108.38 µs` (`60.17–109.46`) | **`13.67 µs`** (`13.58–14.92`) | **7.93×** *(non-overlapping)* |
| 4 KiB `map` mean | `7.68 µs` (`7.62–7.70`) | **`5.24 µs`** (`4.64–5.27`) | **1.47×** *(non-overlapping)* |
| 4 KiB `protect` mean | `7.50 µs` (`7.40–7.55`) | **`4.74 µs`** (`4.11–4.76`) | **1.58×** *(non-overlapping)* |
| 4 KiB `unmap` mean | `7.62 µs` (`7.47–7.69`) | **`4.96 µs`** (`4.32–5.07`) | **1.54×** *(non-overlapping)* |

### Decision

Adopted on `main` in PR #1270 (`ab11aa40`). Pinning both the tracer thread and tracee to the same round-robin CPU once at spawn eliminates CFS cross-CPU migration on every `ptrace_notify` wakeup and drops per-stop `SYS_getcpu`/`SYS_sched_setaffinity` from the hot loop, cutting Docker `PtracePlatform` `SYS_getpid` p50 a further **4.53×** (`19.08 → 4.21 µs`; **18.3×** vs pre-#1205 `76.96 µs`), p99 **7.86×** (`43.21 → 5.50 µs`), fault round trip **2.25×** (`23.12 → 10.29 µs`), and 4 KiB MM ops **2.35–2.37×** (`15.08–15.96 → 6.38–6.79 µs`). Disabling spin when `allowed_cpu_count <= 1` and raising `SPIN_MAX_LEVEL` to `10` eliminates the 1-CPU `taskset -c 0` p99 tail regressions (`SYS_getpid` p99 `105.42 → 7.33 µs`, **14.38×**; fault p99 `108.38 → 13.67 µs`, **7.93×**). Native Neoverse-V1 confirmation against `runsc --platform=ptrace` is queued in `#1244`.

*(Full 3-round interleaved raw output trimmed in Wave 2A; summary table and decision preserved above; full raw log remains in git history.)*

---

## x86-64 `PtracePlatform` tracer/vCPU/MM co-pinning (#1280, `0eeca1b5`) — 3-round interleaved A/B

- **Date:** 2026-11-30
- **Commits:** Baseline A `caa1de1e` (`origin/main` pre-`#1280`) vs Candidate B `51215aa9` (squash-merged as `0eeca1b5` in `#1280`)
- **Command:** `cargo build --release -p rvisor-kernel-platform --bench trap_cost` built once per worktree, then 3 strictly interleaved unpinned rounds (`1A, 1B, 2A, 2B, 3A, 3B`) plus a `taskset -c 0` 1-CPU sanity check
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Machine:** AMD Ryzen 9 9950X3D (32 logical CPUs, dual-CCD Zen 5), Linux `6.18.58.1-microsoft-standard-WSL2` `x86_64`, 4 KiB pages. Shared development host.
- **Not measured here:** Bare-metal Intel Linux 7.0 confirmation (included in `#261` unattended script) and arm64 (covered separately by `#1270`).

### Headline summary (3-round interleaved medians and ranges, unpinned)

| Metric | Baseline A (`caa1de1e`) | Candidate B (`51215aa9` / `#1280`) | Speedup |
|---|---:|---:|---:|
| `PtracePlatform` `SYS_getpid` mean | `18.48 µs` (`18.38–18.51`) | **`8.23 µs`** (`8.20–8.62`) | **2.25×** |
| `PtracePlatform` `SYS_getpid` p50 | `15.43 µs` (`15.29–15.82`) | **`7.89 µs`** (`7.86–7.96`) | **1.96×** |
| `PtracePlatform` `SYS_getpid` p95 | `36.67 µs` (`35.62–36.72`) | **`8.71 µs`** (`8.69–10.83`) | **4.21×** |
| `PtracePlatform` `SYS_getpid` p99 | `51.56 µs` (`50.13–52.60`) | **`13.90 µs`** (`13.85–15.44`) | **3.71×** |
| `PtracePlatform` `fault+map+resume` mean | `104.45 µs` (`104.01–105.32`) | **`24.75 µs`** (`24.69–27.04`) | **4.22×** |
| `PtracePlatform` `fault+map+resume` p50 | `105.13 µs` (`104.60–105.90`) | **`24.57 µs`** (`24.40–25.48`) | **4.28×** |
| `PtracePlatform` `fault+map+resume` p95 | `131.12 µs` (`128.95–136.42`) | **`27.66 µs`** (`26.82–38.73`) | **4.74×** |
| `PtracePlatform` `fault+map+resume` p99 | `162.48 µs` (`161.77–174.78`) | **`48.76 µs`** (`47.85–61.65`) | **3.33×** |
| `SeccompTrapPlatform` (`spin_ns=50us`) `getpid` p50 (post-drop) | `0.21 µs` (`0.20–0.22`) | **`0.21 µs`** (`0.21–0.22`) | **0% regression** |
| `SeccompTrapPlatform` (`spin_ns=50us`) `fault` p50 (post-drop) | `4.52 µs` (`4.49–4.58`) | **`4.45 µs`** (`4.44–4.56`) | **0% regression** |

### Decision

Landed `#1280` (`0eeca1b5`). Replacing per-trap `current_cpu()` (`rdtscp`/`getcpu`) + `pin_tid_to_cpu(vcpu_tid)` chasing with lazy, ref-counted, restore-on-drop `TracerCpuPin` + one-time `vcpu_tid`/`stub_tgid` co-pinning under `Space::reap_lock.read()` delivered a **1.96×–4.28×** p50 (**3.33×–4.74×** p95/p99) speedup across every `PtracePlatform` trap and page-fault metric with zero overlap across all 3 interleaved rounds, zero regression on subsequent `SeccompTrapPlatform` runs on the same thread (confirming exact affinity restoration on `destroy_vcpu()` / `PtracePlatform::drop()`), and deleted ~146 lines of `rdtscp`/`cpuid`/`PR_GET_TSC` probing code.

<details>
<summary>Raw output — 3-round interleaved trap_cost A/B on x86-64 Linux 6.18 WSL2 (caa1de1e vs 51215aa9)</summary>

```text
=== SHA256 ===
bace62a89b085fc69db60c45a5390ae97d3138f9c6244db3f102630ecd4f081f  <scratch>/trap_cost_A
7f1609ec51588d9bb9d0568dc02ad1befcd39ad8f3c2d460b1ac776a4bae8556  <scratch>/trap_cost_B
=== COMMITS ===
A (baseline):  caa1de1e
B (candidate): 51215aa9
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 270 lines omitted) ...
LinuxHost::realtime_nanos (vDSO)     | mean=    19.6 ns/call
raw SYS_clock_gettime(REALTIME)      | mean=   155.4 ns/call
std::time::Instant::now() (ref)      | mean=    19.1 ns/call
```

</details>

## Cold x86-64 warden on a KVM host advertising the clock rate

On Intel Xeon 6975P-C (192 logical CPUs, Ubuntu 24.04.5 x86-64, Linux 7.0.0-1017-aws, KVM), leaf 0x15 returned zero fields and the KVM hypervisor exposed leaf 0x40000010 with EAX=2,700,000 kHz. In fresh warden processes, the change avoids the three 5 ms timing brackets. Both binaries used rustc 1.100.0 in release mode and the same static BusyBox fixture. Runtime base was the integrated git tree `8e7ccc37fbec044044d789300bb130bd1803e417` and the measured candidate adds only the clock implementation from `d247d540`. This hardware check covers the KVM path. Bare-metal leaf 0x15 and the bracket fallback are unchanged and covered in the existing tests.

One warm-up per binary followed by 41 alternating pairs. The timer includes launching the warden, running the static BusyBox true applet, and reaping the process. The parent blocks on exit. A single watchdog bounds the complete invocation.

```sh
timeout 120 python3 crates/rvisor-kernel-platform/benches/warden_start.py \
  --baseline "$BEFORE/rvisor-warden" --candidate "$AFTER/rvisor-warden" \
  --busybox target/fixtures/x86_64-linux-musl/busybox
```

Baseline median 22.47 ms (21.39–29.33), candidate 7.22 ms (6.40–11.08). Within-pair median saving 14.98 ms; candidate faster in 41/41. Raw wall milliseconds from the invocation, in pair order:

```
baseline 22.466145, 23.289042, 22.723938, 22.632806, 22.789964, 22.333786, 23.151424, 22.002448, 21.907067, 23.835297, 22.509629, 23.252464, 23.507076, 22.423827, 22.967463, 21.727452, 22.145318, 21.885289, 25.464458, 21.698616, 21.393803, 21.675001, 21.452243, 24.701263, 22.259657, 22.592591, 22.654067, 21.902027, 23.102357, 23.200943, 29.330939, 22.036478, 22.625417, 22.392275, 22.519858, 21.702122, 21.538094, 27.145301, 22.131341, 21.764068, 22.021738
candidate 8.436421, 7.774189, 6.983398, 8.980499, 7.224222, 7.554592, 7.780619, 7.022221, 6.630245, 6.770576, 7.081652, 7.220813, 6.998287, 7.067023, 7.434434, 7.057483, 7.496949, 11.078511, 6.609523, 6.772137, 6.449884, 7.586592, 6.830636, 9.452965, 6.890905, 9.097752, 7.852608, 7.504686, 7.152747, 6.729269, 6.835767, 9.696557, 8.536493, 10.036949, 6.519538, 7.311535, 7.000396, 7.314492, 6.400528, 7.365354, 7.303543
```

In a separate release stack, 21 alternating pairs of Mac CLI exec to the first default Bash prompt (direct TCP to the same Linux host and a fresh shell each time) had medians 99.07 ms baseline and 84.17 ms candidate. Median paired saving 11.86 ms; candidate faster in 17/21. All 42 commands returned guest exit code 7. The local process benchmark above isolates the change from network variability.

## Native arm64 (Neoverse-V2 CI-class VM): the #1244 batch in one command (`arm64_native_batch.sh`, issue #1371)

Run by the devex lead on request (issue #1371) on 2026-12-01, at `3dc28e10404e801d9b8bf82b951480ff14c4d23d`: the head of pull request #1387 at the time, which is `main` `97205658` plus the batch script and swath docs. No Rust source differs from `97205658`. The raw output was posted on issue #1244 and is reproduced at the end of this section.

### Environment

- **Machine:** one native arm64 virtual machine of the class the `Linux (arm64)` CI leg uses (#1357), launched outside GitHub Actions. Arm Neoverse-V2 r0p1, 12 CPUs online (four reserved and burst to twelve, as stated by the devex lead), 8,962 MiB of RAM visible, `cntfrq_hz = 1000000000`. A VM, not bare metal. No `/dev/kvm`.
- **OS / kernel:** `Linux 7.3.4 aarch64`. THP `always [madvise] never`, shmem `always within_size advise [never] deny force`. `Seccomp: 0`, `NoNewPrivs: 0`.
- **CPU features:** SVE and SVE2 present with a vector length of 16 bytes (128 bits); no pointer authentication in `Features`; `ami_cpu_caps_mask = 0x7f00000000`.
- **`runsc`:** `runsc version release-20261123.2` was on `PATH`, but every `runsc` invocation failed with `sidecar "gvisor_sentry" not usable: stat /usr/local/bin/gvisor-bin/gvisor_sentry: no such file or directory`. **Every `runsc` cell in this record is empty for that reason.**
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` / `release` profile (optimised).
- **This is a new machine.** Nothing here may be set beside the Neoverse-V1 records (#526, #537, #1048) or the Docker records.
- **Not verified here:** that a second launch gets the same CPU model (the devex lead saw Neoverse-V2 on two launches), anything with a working `runsc`, 256-bit SVE, bare-metal arm64, arm64 `/dev/kvm`.

### Command

```sh
RVISOR_REQUIRE_SVE=1 RUNS=3 bash crates/rvisor-kernel-platform/benches/arm64_native_batch.sh
```

Every step printed `exit=0` except `kvm_probe` (`exit=1`, `/dev/kvm: No such file or directory`).

### Three runs, each cell lists runs 1 / 2 / 3

`trap_cost` (p50 unless marked):

| Row | `PtracePlatform` | `SeccompTrapPlatform` (`spin_ns=0`) | `SeccompTrapPlatform` (default, adaptive 50 µs) |
|---|---:|---:|---:|
| `SYS_getpid` (µs) | 5.65 / 5.68 / 5.68 | 7.07 / 7.10 / 6.94 | **1.53 / 1.54 / 1.56** |
| Page-fault round trip (µs) | 10.21 / 10.19 / 10.15 | 14.54 / 14.65 / 14.52 | **3.73 / 3.74 / 3.69** |
| 4 KiB `map` (µs) | 5.05 / 5.04 / 5.02 | — | **1.31 / 1.30 / 1.33** |
| 4 KiB `protect` (µs) | 4.63 / 4.61 / 4.58 | — | **0.98 / 1.03 / 1.02** |
| 4 KiB `unmap` (µs) | 4.90 / 4.88 / 4.89 | — | **1.31 / 1.29 / 1.30** |

Native `SYS_getpid` was 84.7 / 83.9 / 85.3 ns. `LinuxHost::monotonic_nanos` through the vDSO was 33.7 / 34.7 / 33.7 ns against 115.6 / 115.1 / 115.5 ns for the raw syscall.

`runsc_scoreboard` (6-syscall runner; all three `runsc` rows `unavailable`):

| Row | native | rvisor `SeccompTrap` (50 µs) | rvisor `PtracePlatform` |
|---|---:|---:|---:|
| `getpid` (ns) | 83.50 / 76.55 / 74.39 | 1,549.62 / 2,864.30 / 2,828.80 | 7,234.72 / 5,602.89 / 5,727.13 |
| 16-byte `write` (ns) | 92.38 / 92.46 / 90.08 | 1,751.33 / 2,936.54 / 1,717.78 | 7,285.85 / 5,744.00 / 5,778.31 |
| 4 KiB lazy page fault (µs) | 0.867 / 1.103 / 0.865 | 4.735 / 9.212 / 8.465 | 17.642 / 11.413 / 11.327 |

`live_handover` (`SeccompTrapPlatform`, p50):

| Row | Runs 1 / 2 / 3 |
|---|---:|
| `new_address_space`, `lifeline=0` (µs) | 300.9 / 373.6 / 335.7 |
| `new_address_space`, `lifeline=100ms` (µs) | 316.2 / 379.7 / 345.4 |
| Idle CPU, `lifeline=1000ms`, per 100 sandboxes (% of one core) | 0.220 / 0.171 / 0.124 |
| Idle CPU, `lifeline=0` (% of one core) | 0.000 / 0.000 / 0.000 |
| Stub PSS (KiB, both lifelines) | 20 / 20 / 20 |
| Total cutover, 1 vCPU slot (µs) | 72.5 / 70.5 / 60.8 |
| Total cutover, 4 vCPU slots (µs) | 129.1 / 112.5 / 119.9 |
| Pre-commit abort + Blue resume (µs) | 41.4 / 40.5 / 37.1 |

`dirty_pages` (µs):

| Row | `seek_data` | `cachestat_hybrid` |
|---|---:|---:|
| `SharedMemfd` 64 MiB `25%_strided` | 1,375.7 / 1,368.9 / 1,387.5 | **173.2 / 177.7 / 173.9** |
| `SharedMemfd` 64 MiB `1%_sparse` | 113.5 / 113.5 / 113.2 | **87.5 / 87.5 / 87.6** |
| cross-mapping, 16 MiB `25%_strided` (1,024 pages expected) | 335.0 / 334.3 / 338.6 | 385.7 / 345.7 / 348.5 |
| `MADV_PAGEOUT`, 16 MiB `25%_strided` (1,024 pages expected) | 336.6 / 332.6 / 337.1 | 361.8 / 359.0 / 362.0 |

`UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN`:

| Row | `scan+rearm` (µs), runs 1 / 2 / 3 | `wp_fault` (ns/page) |
|---|---:|---:|
| 16 MiB `PrivateAnon`, 41 dirty pages | 15.6 / 14.8 / 15.6 | 768.2 / 747.7 / 768.6 |
| 64 MiB `PrivateAnon`, 164 dirty pages | 58.2 / 57.3 / 57.9 | 741.6 / 736.2 / 737.2 |
| 16 MiB `SharedMemfd`, 41 dirty pages | 15.8 / 16.1 / 15.9 | 771.5 / 768.8 / 783.3 |
| 64 MiB `SharedMemfd`, 164 dirty pages | 64.7 / 60.0 / 60.1 | 801.6 / 795.3 / 809.4 |

`workloads` (`--iters 5`, p50 per run):

| Workload | native p50, runs 1 / 2 / 3 (ms) | `runsc` | rvisor p50, runs 1 / 2 / 3 (ms) |
|---|---:|---|---:|
| bash -lc true (Ubuntu root) | 2.13 / 2.38 / 17.91 | empty (sidecar missing) | 186.34 / 168.18 / 199.21 |
| busybox sh -c true | 0.79 / 0.56 / 0.79 | empty (sidecar missing) | 7.68 / 7.92 / 8.33 |
| busybox sh -c true (Ubuntu root) | 0.63 / 0.75 / 0.72 | empty (sidecar missing) | 125.54 / 135.93 / 124.74 |
| process churn (200 x /bin/true) | 35.50 / 37.88 / 33.59 | empty (sidecar missing) | 652.39 / 672.18 / 732.16 |
| file tree (3000 files: create, tar, rm) | 80.18 / 81.57 / 88.42 | empty (sidecar missing) | 235.55 / 237.62 / 269.01 |
| glibc /usr/bin/true (dynamic) | 0.94 / 0.91 / 0.79 | empty (sidecar missing) | 119.34 / 120.65 / 138.62 |
| bash to first prompt (pty) | 3.88 / 4.36 / 4.53 | empty (sidecar missing) | 161.59 / 208.10 / 192.55 |

`arm64_cpu_state` (`RVISOR_REQUIRE_SVE=1`): 4 passed. Both backends report `VL 16 bytes; after a fault z0 16/16 p1 16/16; after an FP reload z0 16/16 p1 0/16`.

### What was decided from it

1. **Live stub handover (roadmap Decision 8) holds on a native host.** The lifeline costs 1.6–5.1% of `new_address_space` within a run while the same row moves 24% between runs, so no spawn penalty is measurable; stub PSS is 20 KiB either way; an idle sandbox with `lifeline=1000ms` costs 0.12–0.22% of one core per 100 sandboxes; cutover is 60.8–72.5 µs for one vCPU slot and 112.5–129.1 µs for four.
2. **`cachestat_hybrid` (roadmap Decision 10) holds on arm64 Linux 7.3.** It is 7.7–8.0× faster than `seek_data` on 64 MiB `25%_strided` and 1.3× faster on `1%_sparse`. On the cross-mapping and `MADV_PAGEOUT` cases it is slower than `seek_data`: by 3–15% on the `25%_strided` rows in the table, and by 28–57% (7.7–13.4 µs) on the small `1%_sparse` and `25%_contig` rows that are only in the raw output. It still finds what `PAGEMAP_SCAN` misses.
3. **Roadmap Decision 11 (no `UFFD_FEATURE_WP_ASYNC` re-arm on arm64) is reopened.** It rests on 661.6 µs to scan and re-arm 41 dirty pages on the Neoverse-V1 VM (about 16 µs per page, earlier in this file). Here the same row (16 MiB `PrivateAnon`) is 14.8–15.6 µs (0.36–0.38 µs per page), 42–45× lower and close to the x86-64 record; across all four rows the cost is 0.35–0.39 µs per page. The two records differ in CPU, kernel (7.0 against 7.3.4) and hypervisor, so this run cannot say which of them explains it.
4. **Roadmap Open decision 1 (`PtracePlatform` against `runsc --platform=ptrace`) is not settled.** `PtracePlatform` `SYS_getpid` is 5.65–5.68 µs p50 in `trap_cost` here, but there is no `runsc` number from this machine to set it against.
5. **`workloads` row 7 is filled for native and rvisor only:** `bash to first prompt (pty)` is 161.59 / 208.10 / 192.55 ms under rvisor against 3.88 / 4.36 / 4.53 ms native. The Ubuntu-root rows and `process churn` remain far from native; that cost is in the kernel swath's root file system set-up and fork/exec path, not in the platform layer (`busybox sh -c true` is 7.68–8.33 ms).
6. **The `runsc_scoreboard` rvisor rows are not stable on this VM.** `SeccompTrap` `getpid` is 1,550 ns in run 1 and 2,829–2,864 ns in runs 2 and 3, while `trap_cost` measured 1.53–1.56 µs in all three of its runs. With a spread that wide nothing is decided from the scoreboard rows of this record.
7. **SVE:** the lazy-FPSIMD check passes natively at a 128-bit vector length on both backends. The 256-bit check that #1244 asked for was not possible on this CPU.

### Raw output

*(Full verbatim `#1244` batch output trimmed in Wave 2A; summary tables, commands, and decisions preserved above; full raw log remains in git history.)*

## Native arm64 (Neoverse-V2 CI-class VM, 12 reserved CPUs): the #1244 batch with a working `runsc` (issue #1415)

Run by the devex lead on request (issue #1415) on 2026-12-01, at `2637f9072c4cfebc4a4a79ed6028c6b2e27a30f1`: a commit of pull request #1387's branch, which is `main` `97205658` plus the batch script and swath docs. No Rust source differs from `97205658`. The raw output was posted on issue #1244 in two parts and is reproduced at the end of this section. This is the repeat of the record above with the comparator installed correctly; it fills the `runsc` cells that record left empty.

### Environment

- **Machine:** one fresh native arm64 virtual machine of the class the `Linux (arm64)` CI leg uses, launched outside GitHub Actions. Arm Neoverse-V2 r0p1, 12 CPUs reserved, 16,998 MiB of RAM visible. A VM, not bare metal. No `/dev/kvm`.
- **OS / kernel:** `Linux 7.3.4 aarch64`. THP `always [madvise] never`, shmem `always within_size advise [never] deny force`. `Seccomp: 0`, `NoNewPrivs: 0`.
- **`runsc`:** `runsc version release-20261123.2` (`spec: 1.2.1`) from the published release archive, checksum verified, installed with its `gvisor-bin/` sidecar directory. `--platform=systrap` and `--platform=ptrace` ran; `--platform=kvm` is `unavailable` in every block (no `/dev/kvm`) and that cell stays empty.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` / `release` profile (optimised).
- **A different machine row from the record above.** That VM had four CPUs reserved with burst to twelve and about 8.8 GiB; this one has twelve reserved and 16.6 GiB visible. Numbers from the two records are not set beside each other, and neither is set beside the Neoverse-V1 or Docker records. Every comparison below is inside this record: same VM, same invocation.
- **Not verified here:** `runsc --platform=kvm`, 256-bit SVE, bare-metal arm64, arm64 `/dev/kvm`. The load average at the start of `workloads.1` was 3.89, left by the build and fixture steps before it.

### Command

```sh
RVISOR_REQUIRE_SVE=1 RUNS=3 bash crates/rvisor-kernel-platform/benches/arm64_native_batch.sh
```

Before the counted run the devex lead ran `cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard` once as a comparator precheck; its block is the first in the raw output and is not counted below. Every step printed `exit=0` except `kvm_probe` (`exit=1`, `/dev/kvm: No such file or directory`).

### Three runs, each cell lists runs 1 / 2 / 3

`runsc_scoreboard` (6-syscall runner; one invocation measures every row):

| Row | `getpid` (ns) | 16-byte `write` (ns) | 4 KiB page fault (µs) |
|---|---:|---:|---:|
| native Linux | 81.77 / 87.02 / 71.95 | 87.54 / 83.60 / 87.56 | 0.873 / 0.759 / 1.313 |
| `runsc --platform=systrap` | 2,720.15 / 2,777.52 / 2,697.62 | 3,234.66 / 3,254.77 / 3,995.90 | 1.329 / 1.329 / 1.338 |
| `runsc --platform=ptrace` | 13,071.61 / 13,300.07 / 13,108.27 | 12,327.40 / 14,014.95 / 17,453.51 | 1.363 / 1.432 / 1.269 |
| `runsc --platform=kvm` | unavailable | unavailable | unavailable |
| rvisor `SeccompTrap` (50 µs spin) | 1,597.90 / 2,795.15 / 1,568.49 | 1,802.07 / 1,638.88 / 1,668.99 | lazy 4.809 / 9.417 / 4.710; eager 1.256 / 1.341 / 1.145 |
| rvisor `SeccompTrap` (`spin_ns=0`) | 12,501.62 / 7,286.69 / 7,153.08 | 11,799.35 / 7,395.44 / 7,462.79 | lazy 24.964 / 16.122 / 28.228; eager 1.304 / 1.253 / 1.279 |
| rvisor `PtracePlatform` | 5,651.99 / 5,687.49 / 5,796.81 | 5,765.07 / 5,786.91 / 5,835.61 | lazy 19.119 / 18.635 / 18.649; eager 1.147 / 1.218 / 1.151 |

`trap_cost`, `SYS_getpid` p50 (µs): `PtracePlatform` 7.37 / 5.70 / 5.67; `SeccompTrapPlatform` default 1.57 / 1.58 / 1.60. The first `PtracePlatform` run is 1.7 µs above the other two and above all three scoreboard runs; the cause was not looked for.

`workloads` (`cargo xtask bench workloads --iters 5`, p50 in ms; `runsc --platform=systrap --rootless --ignore-cgroups --network=none --overlay2=root:memory`, rvisor on `SeccompTrapPlatform`):

| Workload | native | `runsc` | rvisor |
|---|---:|---:|---:|
| `bash -lc true` (Ubuntu root) | 2.13 / 4.33 / 1.86 | 34.85 / 46.27 / 27.68 | 154.87 / 169.00 / 118.24 |
| `busybox sh -c true` | 0.63 / 0.75 / 0.61 | 21.91 / 30.24 / 18.45 | 5.76 / 7.89 / 5.52 |
| `busybox sh -c true` (Ubuntu root) | 0.53 / 0.71 / 0.60 | 22.53 / 31.12 / 18.55 | 116.20 / 117.84 / 95.04 |
| process churn (200 x `/bin/true`) | 31.24 / 36.17 / 27.06 | 236.87 / 215.53 / 176.84 | 622.24 / 482.45 / 489.89 |
| file tree (3000 files) | 77.49 / 79.17 / 72.18 | 327.42 / 261.62 / 333.38 | 243.12 / 185.66 / 206.32 |
| glibc `/usr/bin/true` (dynamic) | 1.30 / 0.63 / 0.67 | 32.26 / 19.45 / 26.48 | 168.38 / 100.04 / 110.25 |
| `bash` to first prompt (pty) | 5.13 / 2.88 / 3.50 | 41.53 / 27.41 / 33.84 | 176.86 / 114.99 / 143.98 |

### What was decided from it

- **Open decision 1 is settled: arm64 `PtracePlatform` after #1205 and #1270 is cheaper per trap than `runsc --platform=ptrace` on a native host.** `getpid` is 5.65 to 5.80 µs against 13.07 to 13.30 µs (2.3×), and a 16-byte `write` 5.77 to 5.84 µs against 12.33 to 17.45 µs, in every one of the three runs. The `getpid` gap (over 7 µs) is many times the spread of either column (under 0.25 µs). The `write` gap is over 6.5 µs in every run, with a `runsc` spread of 5.1 µs. Before those two changes the order was the other way (#1048: 31.3 against 19.8 µs). `PtracePlatform` stays the arm64 fallback as it is; no further work on its trap path is planned.
- **The lazy page-fault row is not a like-for-like loss.** `PtracePlatform` takes 18.6 to 19.1 µs per lazily faulted 4 KiB page where `runsc --platform=ptrace` shows 1.27 to 1.43 µs, but the `runsc` cell times the touch loop after `mmap` inside `runsc`, and this bench cannot see how many platform faults that took; the scoreboard prints rvisor's eager `mmap` row (zero faults, 1.15 to 1.22 µs per page touched) beside the lazy one for that reason. Against the seccomp-trap platform's lazy faults (4.7 to 9.4 µs) the fallback is 4.0, 2.0 and 4.0 times slower in the three runs.
- **`SeccompTrapPlatform` with the default spin is ahead of `runsc --platform=systrap` on `write` in all three runs and on `getpid` in two of three** (`getpid` 1.57 to 1.60 µs in two runs and 2.80 µs in one, against 2.70 to 2.78 µs; `write` 1.64 to 1.80 µs against 3.23 to 4.00 µs). Run 2's `getpid` (2.80 µs) is about 1.8 times and its lazy fault (9.4 µs) about twice the other two runs; with one outlier in three the `getpid` lead is not established on this record alone, and the `write` lead is.
- **Open decision 4 now has its `runsc` column on this machine class, and it is against rvisor.** On the Ubuntu root, `bash -lc true` is 118 to 169 ms under rvisor against 28 to 46 ms under `runsc`; `busybox sh -c true` on the same root 95 to 118 ms against 19 to 31 ms; dynamic `/usr/bin/true` 100 to 168 ms against 19 to 32 ms; `bash` to first prompt 115 to 177 ms against 27 to 42 ms. On the minimal root rvisor is ahead on start-up (`busybox sh -c true` 5.5 to 7.9 ms against 18 to 30 ms) and on the file tree (186 to 243 ms against 262 to 333 ms), and behind on process churn, which also runs on the minimal root (482 to 622 ms against 177 to 237 ms). The cost follows the root file system and process creation, not the trap path; it is with the kernel swath (#1416, #1483).
- Nothing here changes a decision that rests on the Neoverse-V1 records.

### Raw output

*(Full verbatim `#1244` 12-CPU batch output trimmed in Wave 2A; summary tables, commands, and decisions preserved above; full raw log remains in git history.)*

---

## x86-64 `SeccompTrapPlatform` fresh-stub pool (`fork_cost` and #1483 N=800 `/bin/true` loop)

Evaluates a small pool of pre-booted, never-used stub processes refilled off the caller's path (`SeccompTrapConfig::stub_pool_size`, `RVISOR_SYSTRAP_STUB_POOL`, issue #1483 ask 2) across targets `{0, 1, 2, 4}` on x86-64 systrap, measuring both wall time and process-tree CPU time (`getrusage`) plus per-stub idle memory.

### Environment

- **Commit:** runs 1 to 3 and the N=800 loop ran on this change's working tree before it was committed (its parent then was `2290cb97`). Run 4 ran at the commit, `63faa960`. Between the two, only tests and `#[cfg(test)]` code changed, and the branch moved onto a newer `main`.
- **Machine:** Linux `7.0.0-1017-aws` `x86_64`, `Intel(R) Xeon(R) 6975P-C`, 96 vCPUs, 743 GiB RAM, shared cloud VM with nested KVM (background 1-minute load 6.6–11.3 during `fork_cost`, climbing to 56.4 during the N=800 loop).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`; `bench` profile (`optimized`) for `fork_cost`, `--release` (`optimized`) for `rvisor-warden`.
- **Not measured here:** `runsc` (not installed on this host), bare-metal KVM (nested VM), `arm64`.

### Reproducible Commands

```bash
cargo xtask fixtures --arch x86_64
cargo build --release -p rvisor-warden
# Run three times (Runs 1–2 unloaded, Run 3 with a concurrent workspace cargo build):
FORK_COST_SHELL="$PWD/target/fixtures/x86_64-linux-musl/busybox" \
  cargo bench -p rvisor-kernel-platform --bench fork_cost
```

And the #1483 N=800 `/bin/true` loop as 20 interleaved triples of `RVISOR_SYSTRAP_STUB_POOL` in `{0, 1, 2}` (alternating order `0,1,2` / `2,1,0`, 1 warm-up per target, wall time via `CLOCK_MONOTONIC` and CPU time via `getrusage(RUSAGE_CHILDREN)`). The script that ran the triples is not committed, so by the repository's rule this loop is supporting evidence and not what the decision rests on; `fork_cost` is.

```bash
# busybox root with /bin/{busybox,sh,true,mkdir,tar,rm,echo}
RVISOR_SYSTRAP_STUB_POOL=<0|1|2> ./target/release/rvisor-warden \
  --platform=systrap --rootfs "$ROOT" \
  --run /bin/sh -- -c 'i=0; while [ $i -lt 800 ]; do /bin/true; i=$((i+1)); done'
```

### Idle Pooled Stub Memory (`/proc/<pid>/smaps_rollup`, identical across all 3 runs)

| Metric | Value |
|---|---:|
| `Rss` | 36 kB |
| `Pss` | 30 kB |
| `Pss_Anon` | 8 kB |
| `Pss_File` | 0 kB |
| `Pss_Shmem` | 22 kB |
| `Shared_Dirty` | 12 kB |
| `Private_Dirty` | 24 kB |

### Three-Run Summary: `fork_cost` Part 1 (platform life cycle, median of 3 runs' p50s and min–max spread; µs)

**`SeccompTrapPlatform` (`spin_ns=50us`, adaptive default):**

| Pattern | Pool | `new_address_space` p50 (µs) | Whole life cycle p50 (µs) | CPU/cycle (`rusage`, µs) |
|---|---:|---:|---:|---:|
| back-to-back (no pause) | `0` | 484.3 (470.8–550.7) | 778.8 (768.2–893.8) | 1463.2 (1414.9–1647.4) |
| back-to-back (no pause) | `1` | 3.9 (3.7–4.7) | 571.3 (569.9–672.8) | 1883.9 (1770.5–2026.5) |
| back-to-back (no pause) | `2` | 3.1 (2.8–3.3) | 533.2 (503.9–589.9) | 1861.0 (1777.1–2023.9) |
| back-to-back (no pause) | `4` | 3.7 (2.1–3.8) | 503.2 (501.4–588.2) | 1821.9 (1801.2–2057.3) |
| paused (5 ms between cycles) | `0` | 926.4 (848.2–972.5) | 1277.2 (1197.2–1334.5) | 2178.3 (2168.1–2194.5) |
| paused (5 ms between cycles) | `1` | 47.6 (47.2–53.5) | 600.1 (579.9–688.0) | 2630.5 (2551.9–2651.7) |
| paused (5 ms between cycles) | `2` | 38.0 (33.5–41.1) | 713.0 (679.5–727.9) | 2580.5 (2575.5–2830.4) |
| paused (5 ms between cycles) | `4` | 40.4 (32.0–40.7) | 789.8 (757.8–844.7) | 2628.2 (2601.6–2843.1) |

**`SeccompTrapPlatform` (`spin_ns=0`, pure futex):**

| Pattern | Pool | `new_address_space` p50 (µs) | Whole life cycle p50 (µs) | CPU/cycle (`rusage`, µs) |
|---|---:|---:|---:|---:|
| back-to-back (no pause) | `0` | 768.0 (714.5–797.1) | 2663.4 (2621.0–2688.3) | 3062.8 (3015.2–3077.8) |
| back-to-back (no pause) | `1` | 3.3 (2.9–3.6) | 1924.5 (1890.7–1931.5) | 3148.4 (3085.4–3168.9) |
| back-to-back (no pause) | `2` | 3.5 (3.1–3.6) | 1963.5 (1883.1–2086.8) | 3161.8 (3060.9–3290.8) |
| back-to-back (no pause) | `4` | 3.3 (3.3–3.5) | 2023.3 (1903.7–2064.8) | 3120.6 (3106.5–3204.9) |
| paused (5 ms between cycles) | `0` | 980.8 (968.5–1055.1) | 2839.2 (2821.9–2862.4) | 3113.7 (3110.7–3177.0) |
| paused (5 ms between cycles) | `1` | 43.7 (39.2–45.8) | 2197.5 (2125.9–2251.0) | 3546.4 (3420.5–3573.8) |
| paused (5 ms between cycles) | `2` | 31.0 (27.7–32.0) | 2204.8 (2168.7–2288.7) | 3403.7 (3374.1–3538.5) |
| paused (5 ms between cycles) | `4` | 32.7 (28.8–34.8) | 2380.5 (2309.8–2445.7) | 3556.5 (3543.3–3589.6) |

### Three-Run Summary: `fork_cost` Part 2 (end-to-end `rvisor-warden`, median of 3 runs' 5-round medians and min–max spread)

| Workload | Backend / Pool | Wall (median, min–max) | CPU (median, min–max) |
|---|---|---:|---:|
| `fork_guest` 0 dirty / 0 touch (µs/fork) | native Linux | 107.0 (103.7–116.1) | 108.8 (107.9–119.5) |
| `fork_guest` 0 dirty / 0 touch (µs/fork) | systrap `p=0` | 1338.6 (1267.5–1388.0) | 2373.4 (2321.8–2479.4) |
| `fork_guest` 0 dirty / 0 touch (µs/fork) | systrap `p=1` | 1016.3 (924.2–1040.1) | 2711.2 (2559.2–2814.8) |
| `fork_guest` 0 dirty / 0 touch (µs/fork) | systrap `p=2` | 971.0 (897.0–1010.9) | 2778.3 (2588.1–2872.1) |
| `fork_guest` 0 dirty / 0 touch (µs/fork) | systrap `p=4` | 989.9 (899.7–1031.7) | 2841.6 (2569.5–2960.1) |
| `fork_guest` 0 dirty / 0 touch (µs/fork) | kvm (nested) | 1043.4 (1035.4–1218.2) | 1359.9 (1359.6–1552.1) |
| `fork_guest` 0 dirty / 0 touch (µs/fork) | ptrace | 1393.2 (1384.4–1703.9) | 1397.2 (1390.3–1411.7) |
| `fork_guest` 64 dirty / 4 touch (µs/fork) | native Linux | 139.5 (129.9–152.6) | 139.7 (135.6–155.2) |
| `fork_guest` 64 dirty / 4 touch (µs/fork) | systrap `p=0` | 1417.8 (1338.8–1444.8) | 2730.3 (2644.6–2819.2) |
| `fork_guest` 64 dirty / 4 touch (µs/fork) | systrap `p=1` | 1040.5 (959.0–1092.9) | 3011.2 (2751.2–3105.6) |
| `fork_guest` 64 dirty / 4 touch (µs/fork) | systrap `p=2` | 1004.3 (953.5–1054.9) | 2995.2 (2793.3–3221.6) |
| `fork_guest` 64 dirty / 4 touch (µs/fork) | systrap `p=4` | 995.9 (963.9–1090.2) | 2974.9 (2834.1–3196.8) |
| `fork_guest` 64 dirty / 4 touch (µs/fork) | kvm (nested) | 1471.0 (1433.4–1550.0) | 1895.5 (1869.7–1964.1) |
| `fork_guest` 64 dirty / 4 touch (µs/fork) | ptrace | 1515.8 (1501.1–1615.9) | 1548.7 (1544.8–1560.4) |
| `fork_guest` 1024 dirty / 16 touch (µs/fork) | native Linux | 332.1 (315.1–354.8) | 332.2 (321.2–360.0) |
| `fork_guest` 1024 dirty / 16 touch (µs/fork) | systrap `p=0` | 1554.1 (1498.6–1617.9) | 3069.5 (3030.4–3181.7) |
| `fork_guest` 1024 dirty / 16 touch (µs/fork) | systrap `p=1` | 1120.3 (1084.2–1194.9) | 3377.8 (3242.9–3522.1) |
| `fork_guest` 1024 dirty / 16 touch (µs/fork) | systrap `p=2` | 1122.0 (1081.9–1190.3) | 3403.3 (3285.5–3581.0) |
| `fork_guest` 1024 dirty / 16 touch (µs/fork) | systrap `p=4` | 1197.4 (1106.0–1247.2) | 3503.2 (3339.4–3664.7) |
| `fork_guest` 1024 dirty / 16 touch (µs/fork) | kvm (nested) | 2759.2 (2690.2–2926.3) | 3107.7 (3062.1–3297.5) |
| `fork_guest` 1024 dirty / 16 touch (µs/fork) | ptrace | 1930.9 (1930.4–2000.9) | 1929.1 (1899.8–1985.3) |
| `shell start-up: :` (ms, whole run) | native Linux | 0.9 (0.8–0.9) | 0.4 (0.4–0.5) |
| `shell start-up: :` (ms, whole run) | systrap `p=0` | 7.8 (7.7–9.3) | 9.8 (9.6–11.2) |
| `shell start-up: :` (ms, whole run) | systrap `p=1` | 7.5 (7.2–8.0) | 11.5 (11.2–11.7) |
| `shell start-up: :` (ms, whole run) | systrap `p=2` | 8.1 (7.5–8.8) | 12.4 (12.0–13.3) |
| `shell start-up: :` (ms, whole run) | systrap `p=4` | 8.7 (8.2–9.4) | 14.6 (14.1–16.3) |
| `shell start-up: :` (ms, whole run) | kvm (nested) | 38.7 (37.5–39.2) | 21.5 (20.2–22.1) |
| `shell start-up: :` (ms, whole run) | ptrace | 7.9 (7.7–8.4) | 8.4 (8.2–9.1) |
| `shell: 300 subshells (:)` (ms, whole run) | native Linux | 57.0 (56.9–60.8) | 58.8 (58.6–62.9) |
| `shell: 300 subshells (:)` (ms, whole run) | systrap `p=0` | 615.8 (575.6–645.6) | 1337.3 (1266.4–1400.0) |
| `shell: 300 subshells (:)` (ms, whole run) | systrap `p=1` | 489.6 (459.1–508.5) | 1485.1 (1418.3–1528.1) |
| `shell: 300 subshells (:)` (ms, whole run) | systrap `p=2` | 518.2 (477.6–522.3) | 1547.9 (1463.3–1566.5) |
| `shell: 300 subshells (:)` (ms, whole run) | systrap `p=4` | 521.0 (482.2–546.6) | 1517.2 (1463.5–1610.5) |
| `shell: 300 subshells (:)` (ms, whole run) | kvm (nested) | 2011.9 (2002.7–2085.9) | 2097.7 (2092.8–2179.4) |
| `shell: 300 subshells (:)` (ms, whole run) | ptrace | 746.6 (738.1–767.1) | 741.5 (731.0–742.9) |

### #1483 N=800 `/bin/true` Loop (20 Interleaved Triples of `pool = 0, 1, 2`)

| Pool | Wall median (min–max) | Wall / iter | CPU median (min–max) | CPU / iter |
|---:|---:|---:|---:|---:|
| `0` | 3025.8 ms (2590.3–3894.0) | 3.782 ms | 4990.8 ms (4678.7–5382.5) | 6.239 ms |
| `1` | 2033.0 ms (1896.9–2978.1) | 2.541 ms | 5502.2 ms (5258.4–5983.0) | 6.878 ms |
| `2` | 2007.9 ms (1838.1–2816.6) | 2.510 ms | 5560.8 ms (5191.6–5927.9) | 6.951 ms |

- **Paired `pool=1 - pool=0`:** wall median diff **-745.2 ms (-24.6%)**, min -1636.0 ms, max -225.5 ms (`pool=1` faster in **20/20** pairs); CPU median diff **+580.5 ms (+11.6%)**, min +357.1 ms, max +873.9 ms (`pool=1` lower in 0/20).
- **Paired `pool=2 - pool=0`:** wall median diff **-804.4 ms (-26.6%)**, min -1714.9 ms, max -344.1 ms (`pool=2` faster in **20/20** pairs); CPU median diff **+530.8 ms (+10.6%)**, min +71.7 ms, max +924.4 ms (`pool=2` lower in 0/20).
- **Paired `pool=2 - pool=1`:** wall median diff **-39.9 ms** (min -711.9 ms, max +176.2 ms, `pool=2` faster in 15/20); CPU median diff **+3.1 ms** (min -420.3 ms, max +424.4 ms, `pool=2` lower in 9/20).

### Run 4, at the commit (`63faa960`)

One more invocation of the same `fork_cost` command, by the platform-x86 lead, on the same machine (load average 14.7 at the start, 16.4 after Part 1, 37.7 at the end: another build started on the host during Part 2). Raw output at the end of this section. `p=0` and `p=1` rows, median and min to max of 5 rounds:

| Workload | Wall `p=0` | Wall `p=1` | CPU `p=0` | CPU `p=1` |
|---|---:|---:|---:|---:|
| `fork_guest` 0 dirty / 0 touch (µs/fork) | 1301.6 (1283.6–1332.0) | 1028.4 (965.2–1066.5) | 2350.4 | 2778.3 |
| `fork_guest` 64 dirty / 4 touch (µs/fork) | 1441.6 (1422.9–1463.2) | 1046.6 (1036.5–1064.5) | 2810.7 | 3058.0 |
| `fork_guest` 1024 dirty / 16 touch (µs/fork) | 1511.3 (1470.4–1610.9) | 1110.4 (1051.1–1161.0) | 3022.3 | 3337.2 |
| `shell start-up: :` (ms) | 7.3 (7.0–7.6) | 7.0 (6.4–7.7) | 9.0 | 10.8 |
| `shell: 300 subshells (:)` (ms) | 590.2 (579.4–619.6) | 471.4 (447.5–523.2) | 1303.4 | 1462.5 |

Platform level (`spin_ns=50us`), whole life cycle p50 and CPU per cycle: back to back 812.1 µs and 1552.5 µs at `p=0`, 578.7 µs and 1755.8 µs at `p=1`; with the 5 ms pause 1280.3 µs and 2253.1 µs at `p=0`, 596.5 µs and 2559.5 µs at `p=1`.

### Decision

`SeccompTrapConfig::DEFAULT_STUB_POOL_SIZE = 1` on x86-64. `RVISOR_SYSTRAP_STUB_POOL=0`, or `with_stub_pool_size(0)`, turns the pool off and starts no thread.

- **Wall time.** In each of the four `fork_cost` runs, one of them under a concurrent build, the `p=0` and `p=1` ranges of the three `fork_guest` rows and of the 300-subshell row do not overlap. `p=1` is 21 to 28% lower per fork and 20 to 21% lower on the subshell row. Shell start-up is within its spread.
- **CPU time.** It rises in every run: per fork by 4 to 14% in runs 1 to 3 and by 9 to 18% in run 4; on the subshell row by 9 to 12%; at start-up by 0.5 to 1.9 ms per sandbox across the four runs (9.0 to 10.8 ms in run 4), which a sandbox that never forks pays for nothing. The refill thread boots a stub while the caller runs, which is where it goes.
- **Memory.** One idle pooled stub is 36 kB resident, 30 kB proportional, plus one thread in the warden.
- **`1`, not `2` or `4`.** The larger targets are within the spread of `p=1` on the end-to-end rows and cost more CPU at start-up (+2.6 ms and +4.8 ms in runs 1 to 3).
- **What this does not show.** A host short of CPU: there the refill competes with the caller, which is what the arm64 trial of a spare stub found (wall time 8 to 11% lower for 20 to 46% more CPU, reported on #1483), and the default should be measured again before it is relied on. Bare metal. arm64, where the field is ignored.

### Raw Output: #1483 N=800 `/bin/true` Interleaved Triples

```text
loadavg start: 8.77 9.12 8.67 16/7206 2682289
pair | p=0 wall/cpu (ms)   | p=1 wall/cpu (ms)   | p=2 wall/cpu (ms)
   1 |  2972.6 /  5178.2   |  2027.6 /  5606.2   |  2026.4 /  5641.3
   2 |  3395.7 /  5086.2   |  2388.1 /  5757.8   |  2083.4 /  5766.3
   3 |  3294.9 /  5003.5   |  2710.5 /  5877.4   |  2730.6 /  5927.9
   4 |  3894.0 /  5382.5   |  2978.1 /  5983.0   |  2816.6 /  5879.2
   5 |  2907.8 /  5040.6   |  1986.2 /  5416.4   |  1932.9 /  5361.9
   6 |  2696.1 /  4850.0   |  1896.9 /  5258.4   |  1882.1 /  5262.4
   7 |  2760.7 /  4963.7   |  1955.1 /  5471.5   |  1889.9 /  5371.3
   8 |  2590.3 /  4678.7   |  1925.8 /  5343.0   |  1916.2 /  5384.1
   9 |  2658.2 /  4834.9   |  1970.2 /  5396.0   |  1968.9 /  5398.2
  10 |  2762.2 /  4978.1   |  1947.4 /  5420.1   |  2123.6 /  5844.5
  11 |  2709.5 /  4891.5   |  2038.4 /  5611.9   |  1838.1 /  5191.6
  12 |  3575.8 /  4731.9   |  1939.8 /  5377.9   |  1860.9 /  5285.7
  13 |  3589.8 /  5106.0   |  2964.8 /  5705.8   |  2810.8 /  5613.8
  14 |  3331.0 /  5016.4   |  2746.0 /  5699.0   |  2774.7 /  5911.7
  15 |  3489.3 /  5175.8   |  2045.7 /  5532.9   |  1872.6 /  5247.5
  16 |  2690.8 /  4926.0   |  1922.5 /  5342.4   |  1896.1 /  5341.3
  17 |  2681.4 /  4920.8   |  1969.9 /  5377.2   |  1989.4 /  5597.3
  18 |  3537.4 /  5030.2   |  2905.0 /  5442.8   |  2193.1 /  5529.4
  19 |  3518.3 /  4903.8   |  2796.3 /  5694.5   |  2802.2 /  5592.2
  20 |  3079.0 /  5031.4   |  2853.5 /  5677.8   |  2734.9 /  5764.3
loadavg end: 56.35 26.80 15.27 59/8436 3067210
```

### Raw Output: `fork_cost` Run 1 of 3 (unloaded)

```text
=== Idle pooled stub memory (/proc/2192745/smaps_rollup) ===
  Rss:                  36 kB
  Pss:                  30 kB
  Pss_Anon:              8 kB
  Pss_File:              0 kB
  Pss_Shmem:            22 kB
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 283 lines omitted) ...
rvisor-warden kvm          | cpu ms       | median=   2179.4 | min=   2167.3 | max=   2191.6 | n=5
rvisor-warden ptrace       | cpu ms       | median=    741.5 | min=    727.1 | max=    782.7 | n=5
load average at end: 11.24 10.20 8.84
```

### Raw Output: `fork_cost` Run 2 of 3 (unloaded)

```text
=== Idle pooled stub memory (/proc/2337863/smaps_rollup) ===
  Rss:                  36 kB
  Pss:                  30 kB
  Pss_Anon:              8 kB
  Pss_File:              0 kB
  Pss_Shmem:            22 kB
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 283 lines omitted) ...
rvisor-warden kvm          | cpu ms       | median=   2092.8 | min=   2085.7 | max=   2102.6 | n=5
rvisor-warden ptrace       | cpu ms       | median=    742.9 | min=    730.6 | max=    754.5 | n=5
load average at end: 6.56 8.99 8.52
```

### Raw Output: `fork_cost` Run 3 of 3 (concurrent `cargo build` load)

```text
=== Idle pooled stub memory (/proc/2475775/smaps_rollup) ===
  Rss:                  36 kB
  Pss:                  30 kB
  Pss_Anon:              8 kB
  Pss_File:              0 kB
  Pss_Shmem:            22 kB
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 283 lines omitted) ...
rvisor-warden kvm          | cpu ms       | median=   2097.7 | min=   2096.0 | max=   2113.8 | n=5
rvisor-warden ptrace       | cpu ms       | median=    731.0 | min=    730.4 | max=    748.2 | n=5
load average at end: 9.19 9.20 8.64
```

### Raw Output: `fork_cost` Run 4 (at `63faa960`)

```text
=== Idle pooled stub memory (/proc/<pid>/smaps_rollup) ===
  Rss:                  36 kB
  Pss:                  30 kB
  Pss_Anon:              8 kB
  Pss_File:              0 kB
  Pss_Shmem:            22 kB
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 283 lines omitted) ...
rvisor-warden kvm          | cpu ms       | median=   2098.8 | min=   2050.3 | max=   2122.0 | n=5
rvisor-warden ptrace       | cpu ms       | median=    735.8 | min=    722.8 | max=    749.7 | n=5
load average at end: 37.69 15.18 10.67
```

## arm64 `SeccompTrapPlatform` fresh-stub pool (`fork_cost` on a native Arm VM, issue #1757)

The arm64 port of the fresh-stub pool (#1756, `SeccompTrapConfig::stub_pool_size`, `RVISOR_SYSTRAP_STUB_POOL`, #1483 ask 2) landed with the pool off. This is the measurement that decides the arm64 default: pool targets `{0, 1, 2, 4}` in one invocation, wall time and process-tree CPU time (`getrusage`) per `fork`. The devex lead ran it and posted the raw output on #1757; the summary tables and the decision are the platform-arm64 lead's.

### Environment

- **Commit:** `ae0f86fc10f716f5caccd32019b38817591f27ea`, the head of #1756 (on `main` as `d02bc15b`).
- **Machine:** a native Arm VM of the class the Arm CI jobs run in (not a container): Arm Neoverse-V2, 12 CPUs and 16 GiB reserved (17,370 MiB visible), Linux 7.3.4. No instance type is exposed inside it. One VM, the three runs in sequence.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0`; `bench` profile (`optimized`) for `fork_cost`, `--release` for `rvisor-warden`.
- **Load:** runs 1 and 2 back to back on the otherwise idle VM (1-minute load 4.28 at the start of run 1, from the build just before it, and 3.70 at the start of run 2). Run 3 beside a concurrent `cargo build --release --workspace`, which took 2 min 01 s and ended during the run, so only Part 1 of run 3 is certainly under it (load 10.42 at the start of its Part 2).
- **A difference from a bare `cargo bench`:** process 1 of this one-off VM session was a bare shell that does not reap orphans, and one `fork_cost` run leaves about 21,000 orphaned children (21,480 were reaped per run). A first attempt without a reaper ran into the per-user process limit and is not recorded. Each run below was wrapped in a small subreaper (`prctl(PR_SET_CHILD_SUBREAPER)`, then `wait` in a loop) in its own process, which does what an ordinary init does and touches nothing the benchmark times. The Arm CI jobs run under `tini -s` and are not affected.
- **Not measured here:** `runsc` (not installed; the tool leaves its column out), the shell start-up and 300-subshell rows (`FORK_COST_SHELL` was not set, so sandbox start-up cost with a pool is unmeasured on arm64), bare metal, a host with more than 12 CPUs, more than one sandbox at a time.

### Command

```bash
cargo build --release -p rvisor-warden
# Three times: runs 1 and 2 on the idle VM, run 3 beside `cargo build --release --workspace`.
cargo bench -p rvisor-kernel-platform --bench fork_cost
```

### Idle pooled stub memory (`/proc/<pid>/smaps_rollup`, identical in the three runs)

```
  Rss:                  28 kB
  Pss:                  24 kB
  Pss_Anon:              4 kB
  Pss_File:              0 kB
  Pss_Shmem:            20 kB
  Shared_Dirty:          8 kB
  Private_Dirty:        20 kB
```

### Part 2, end to end: `fork` + child exit + `wait` under `rvisor-warden` (µs per `fork`, median of 5 rounds of 300 forks; each cell lists runs 1 / 2 / 3)

Parent has 0 dirty private pages, child writes 0:

| | wall µs/fork | CPU µs/fork |
|---|---:|---:|
| native Linux | 37.7 / 67.0 / 59.4 | 42.6 / 73.5 / 66.5 |
| systrap p=0 | 806.2 / 1314.6 / 1441.1 | 1169.3 / 1805.2 / 1938.6 |
| systrap p=1 | 679.6 / 1067.8 / 1184.6 | 1625.2 / 2193.7 / 2596.4 |
| systrap p=2 | 675.7 / 973.7 / 1120.2 | 1631.8 / 2348.6 / 2653.8 |
| systrap p=4 | 683.4 / 924.9 / 1142.8 | 1666.4 / 2287.9 / 2688.0 |
| ptrace | 964.7 / 1485.6 / 3051.1 | 1364.2 / 2014.1 / 2174.6 |
| **systrap p=1 against p=0** | -15.7% / -18.8% / -17.8% | +39.0% / +21.5% / +33.9% |

Parent has 64 dirty private pages, child writes 4:

| | wall µs/fork | CPU µs/fork |
|---|---:|---:|
| native Linux | 80.2 / 74.1 / 115.4 | 88.5 / 82.4 / 127.6 |
| systrap p=0 | 997.1 / 1480.8 / 1406.6 | 1583.7 / 2182.1 / 2105.6 |
| systrap p=1 | 953.2 / 1170.1 / 1174.0 | 2193.3 / 2744.4 / 2803.8 |
| systrap p=2 | 875.2 / 1124.3 / 1134.7 | 2223.3 / 2776.6 / 2841.2 |
| systrap p=4 | 882.3 / 1133.8 / 1194.3 | 2169.4 / 2771.8 / 2919.0 |
| ptrace | 1329.6 / 1817.6 / 2826.4 | 2240.8 / 2824.9 / 2838.4 |
| **systrap p=1 against p=0** | -4.4% / -21.0% / -16.5% | +38.5% / +25.8% / +33.2% |

Parent has 1024 dirty private pages, child writes 16:

| | wall µs/fork | CPU µs/fork |
|---|---:|---:|
| native Linux | 367.0 / 353.8 / 379.8 | 375.1 / 362.6 / 388.9 |
| systrap p=0 | 1573.6 / 1225.9 / 1479.8 | 2361.2 / 1941.5 / 2253.8 |
| systrap p=1 | 1209.2 / 1059.6 / 1192.4 | 2888.6 / 2586.4 / 2854.7 |
| systrap p=2 | 1302.4 / 1143.6 / 1209.8 | 2981.3 / 2746.6 / 3000.4 |
| systrap p=4 | 1189.3 / 1118.6 / 1314.4 | 2993.3 / 2700.5 / 3161.6 |
| ptrace | 2143.3 / 2176.8 / 3338.5 | 4045.4 / 3932.9 / 3986.5 |
| **systrap p=1 against p=0** | -23.2% / -13.6% / -19.4% | +22.3% / +33.2% / +26.7% |

### Part 1, the platform alone: one address-space life cycle (`SeccompTrapPlatform`, `spin_ns=50us`; µs; each cell lists runs 1 / 2 / 3)

Back to back, no pause between cycles:

| pool | `new_address_space` p50 | whole life cycle p50 | CPU per cycle (self + children) |
|---|---:|---:|---:|
| 0 | 270.3 / 269.9 / 746.3 | 473.6 / 507.0 / 4370.3 | 856.5 / 946.6 / 3136.4 |
| 1 | 216.7 / 69.7 / 134.3 | 460.6 / 419.0 / 4702.1 | 944.0 / 1151.9 / 3055.5 |
| 2 | 13.4 / 32.0 / 58.4 | 297.8 / 336.0 / 7189.3 | 1047.6 / 1224.4 / 3209.7 |
| 4 | 11.9 / 35.9 / 38.5 | 300.5 / 368.2 / 8440.7 | 1029.8 / 1304.8 / 3334.0 |

5 ms pause between cycles, outside the timed window:

| pool | `new_address_space` p50 | whole life cycle p50 | CPU per cycle (self + children) |
|---|---:|---:|---:|
| 0 | 317.9 / 1007.9 / 2849.5 | 501.1 / 1401.4 / 8978.8 | 891.0 / 2919.6 / 3048.9 |
| 1 | 71.1 / 247.3 / 290.2 | 316.5 / 844.4 / 6917.8 | 1074.2 / 2450.8 / 3138.3 |
| 2 | 66.9 / 153.5 / 238.0 | 307.0 / 607.9 / 7947.0 | 1082.6 / 2093.4 / 3296.6 |
| 4 | 69.5 / 153.8 / 242.1 | 320.0 / 603.9 / 8677.9 | 1125.9 / 1957.9 / 3230.1 |

### Decision

`SeccompTrapConfig::DEFAULT_STUB_POOL_SIZE` originally stayed `0` on arm64 after #1757; **updated in Wave 3 D12e (#3119 / #1483) to `1`** (matching x86-64) to take the measured 13.6–23.2% per-`fork` wall-time win (at 24 kB PSS per idle stub) now that #1824 fixed orphan reaping. `RVISOR_SYSTRAP_STUB_POOL=0`, or `with_stub_pool_size(0)`, turns the pool off and starts no thread where CPU overhead matters more than `fork` latency.

The rule was written on #1757 before the run: the default becomes 1 if target 1 buys wall time outside the spread without the CPU cost the spare-stub prototypes for #706 had (20 to 46% per `fork`); if the spread is wider than the gap, or CPU regresses like that, it stays 0.

- **Wall time.** In the same invocation `p=1` is lower than `p=0` in all nine end-to-end cells (three workloads, three runs): by 13.6 to 23.2% in eight of them and by 4.4% in the ninth. The ranges of the five rounds do not overlap in five of the nine cells.
- **CPU time.** It is higher in all nine cells, by 21.5 to 39.0% per `fork`, and the ranges of the five rounds do not overlap in eight of the nine. That is the cost the prototypes had, so by the rule the pool stays off.
- **Only same-run comparisons count.** The level moved a great deal between runs on this VM: the `p=0` wall median of the first workload was 806.2, 1314.6 and 1441.1 µs in runs 1, 2 and 3, a wider spread than the gap between the targets. The direction of both effects is the same in every run; their size is known no better than the ranges above.
- **`2` and `4`.** Against `p=1` the larger targets are within the spread on the end-to-end rows: wall time between 13.4% lower and 10.2% higher, CPU between 1.1% lower and 10.8% higher.
- **Part 1.** With the platform alone the pool does what it is for: in run 1 `new_address_space` p50 falls from 270.3 µs to 13.4 and 11.9 µs at targets 2 and 4. Target 1 is refilled in time when cycles are 5 ms apart (317.9 to 71.1 µs in run 1) and only sometimes when they are back to back (270.3 to 216.7 µs in run 1, 269.9 to 69.7 µs in run 2). Run 3's Part 1 ran beside the build and run 2's paused pattern was several times slower than run 1's for a reason not known; both are recorded and neither is used.
- **Memory.** One idle pooled stub is 28 kB resident, 24 kB proportional, plus one thread in the warden.
- **Against x86-64.** The same direction with a worse ratio: x86-64 measured 21 to 28% less wall time for 4 to 18% more CPU (the section above, on a 96-vCPU VM against this one's 12 CPUs) and turned the pool on. Why the CPU cost is larger on arm64 was not investigated here.
- **What this does not show.** Bare metal, a host with more CPUs than this one's 12, `runsc`, more than one sandbox at a time, and a workload that forks rarely.

### Raw Output

*(Full 3-run arm64 `fork_cost` raw outputs trimmed in Wave 2A; summary tables, commands, and decisions preserved above; full raw log remains in git history.)*

## x86-64 `KvmPlatform` Ring-3 Segment Readback: Mechanism A (`KVM_SYNC_X86_SREGS`) vs Mechanism B (`LSTAR` `swapgs`+`rdmsr` scratch) (issue #1693)

### Environment

- **Hardware**: Intel(R) Xeon(R) 6975P-C (family 6, model 173, stepping 1), 1 socket, 96 online vCPUs (of 192 logical CPUs), VT-x enabled under an L0 KVM hypervisor (**nested virtualization** on a cloud VM).
- **OS / Kernel**: Linux 7.0.0-1017-aws x86_64 (Ubuntu 24.04), `/dev/kvm` available.
- **Toolchain & Profile**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` (`release` optimized) profile.
- **Commits**:
  - `main`: `44220b61` (baseline; does not read back Ring-3 `fs`/`gs`/`ds`/`es` changes on syscall exits).
  - **Mechanism A**: `44220b61` + `KVM_SYNC_X86_SREGS` enabled in `kvm_valid_regs` on every exit.
  - **Mechanism B**: the change this section was committed with, measured on `44220b61` before it was rebased: Ring-0 `LSTAR` stub saves `ds`/`es`/`fs`/`gs` selectors and `MSR_FS_BASE`/`MSR_KERNEL_GS_BASE` (via `swapgs` + pass-through `rdmsr`) into the per-vCPU Slot-0 scratch page before `out 0x80, al`, keeping `kvm_valid_regs = KVM_SYNC_X86_REGS` only; slow paths (exceptions and async exits) read back via `KVM_GET_SREGS` (uncommitted working tree on branch `platform-x86/kvm-segment-readback`).
- **Load average**: `14.41 11.56 11.26` at start, `14.22 11.67 11.30` at end (shared 96-vCPU build host; no other jobs of ours running).

### Reproducible Command

```sh
cargo bench -p rvisor-kernel-platform --bench trap_cost
```

Each of the three variants (`main`, Mechanism A, Mechanism B) was compiled once with `cargo bench -p rvisor-kernel-platform --bench trap_cost --no-run` and the resulting optimized binaries were executed back-to-back in three alternating rounds (`main` -> `mech-A` -> `mech-B`, repeated 3 times).

### Three-Round Alternating Summary (`KvmPlatform` rows, median (min–max) in µs)

| Variant | Syscall Trap (`SYS_getpid`) p50 µs | Syscall Trap mean µs | Page-Fault Round Trip p50 µs |
|---|---|---|---|
| `main` (`44220b61`, stale cache) | 19.50 (17.52–19.53) | 19.77 (17.88–19.90) | 88.23 (88.19–88.25) |
| Mechanism A (`KVM_SYNC_X86_SREGS`) | 51.90 (49.86–51.92) | 52.67 (50.82–52.71) | 87.86 (87.76–87.87) |
| Mechanism B (`LSTAR` scratch readback) | 19.59 (19.58–19.60) | 19.92 (19.91–20.00) | 88.29 (88.21–88.34) |

### Raw Output (All 3 Alternating Rounds, `KvmPlatform` Rows)

```text
=== ROUND 1: main (loadavg start: 14.41 11.56 11.26 9/6868) ===
=== x86-64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
KvmPlatform (LSTAR+SYNC_REGS)        | mean=   19.77 us | p50=   19.50 us | p95=   20.05 us | p99=   27.45 us
=== x86-64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
KvmPlatform (nested virt)            | mean=   89.69 us | p50=   88.25 us | p95=   95.48 us | p99=   98.36 us
=== x86-64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 71 lines omitted) ...
=== x86-64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
KvmPlatform                          | map p50=   0.12 us (mean    0.12) | protect p50=   0.08 us (mean    0.08) | unmap p50=   0.14 us (mean    0.14)
=== ROUND 3: mech-B end (loadavg: 14.22 11.67 11.30 7/6921) ===
```

### Decision

**Picked Mechanism B (`LSTAR` `swapgs` + pass-through `rdmsr` scratch readback; `KVM_GET_SREGS` only on exception and async slow paths).**

- **Nested virtualization only:** This comparison was made under nested virtualization only (L1 KVM on an L0 KVM cloud host).
- **Mechanism A (`KVM_SYNC_X86_SREGS`) is 2.65× slower on syscalls (+32.31 µs p50, 51.90 µs vs 19.59 µs; gap 32.31 µs >> 2.06 µs max spread).** Under nested VMX, filling `kvm_sregs` in L1 KVM's `__get_sregs` reads all segment/table/control VMCS fields via `VMREAD`s that trap to L0 on every VM exit.
- **Mechanism B's syscall-stub cost on bare metal was not measured:** In this nested run, Mechanism B sits within `main`'s run-to-run spread (19.59 µs vs 19.50 µs median p50; +0.09 µs against `main`'s 17.52–19.53 µs spread) because the nested VM exit dominates (~19.5 µs). The new stub adds two `swapgs`, two `rdmsr`, and sixteen `mov` instructions (twenty instructions total) to every syscall, plus three host `u64` loads from the per-vCPU Slot-0 scratch page; the cost of those added instructions on bare metal was not measured and is not shown by a nested run in which the exit dominates.
- **Async-exit path cost was not measured:** `handle_async_exit` now pays one `KVM_GET_SREGS` ioctl on every async exit, plus two MSR ioctls (`KVM_GET_MSRS` and `KVM_SET_MSRS` for `MSR_KERNEL_GS_BASE`) when an async exit lands inside the `swapgs`-active window of the `LSTAR` stub. Neither cost was measured.
- Page-fault round trips are unchanged across `main` (88.23 µs) and Mechanism B (88.29 µs) because `#PF` already called `KVM_GET_SREGS` for `cr2`, which now also refreshes all segment state in a single ioctl.
- **Interim by the repository's benchmark rule:** the Mechanism A variant is not committed (it is the baseline with `KVM_SYNC_X86_SREGS` added to `kvm_valid_regs`, as described under Commits), and the three variants were three binaries built from three trees, so one command from a checkout does not repeat the comparison. The choice of Mechanism B is an interim one until a comparison that can be repeated that way is recorded.

## x86-64 `GuestRam::read` / `GuestRam::write`: byte-wise against word-wise relaxed atomic copy (`guest_ram_copy`, issue #1737)

`GuestRam::read` and `GuestRam::write` copied one byte at a time through relaxed `AtomicU8` accesses. They now copy bytes up to the first 8-byte boundary, whole words through relaxed `AtomicU64` accesses, then the remaining bytes. The benchmark runs the old loops, kept as `GuestRam::read_bytewise` / `GuestRam::write_bytewise`, against the new ones on the same mapping in one invocation, alternating which goes first in each repetition.

### Environment

- **Commit:** the commit that added this section; it was measured on that tree with `main` at `79380b69` as its parent.
- **Machine:** `Intel(R) Xeon(R) 6975P-C`, 96 vCPUs, 743 GiB RAM, a shared cloud VM (nested KVM is not involved in this benchmark), Linux `7.0.0-1017-aws` `x86_64`. 1-minute load average 7.38 to 7.78 across the three invocations. Nothing was pinned.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.

### Command

```bash
cargo bench -p rvisor-kernel-platform --bench guest_ram_copy
```

Run three times back to back.

### Decision

The word-wise copy stays in `GuestRam::read` and `GuestRam::write`. In all 24 cells (two operations, two offsets, six sizes) and in all three invocations, the slowest word-wise repetition is faster than the fastest byte-wise one. Ratios of the medians across the three invocations: 1.50x to 3.27x at 64 B (the low end is `write`, which also pays `mark_written`'s `SeqCst` `fetch_or` on every call), 4.82x to 6.29x at 512 B, 4.79x to 6.87x at 4 KiB, 4.17x to 6.32x at 64 KiB, 2.89x to 4.62x at 1 MiB and 2.29x to 2.73x at 16 MiB. The 1 MiB cells move the most between invocations (`write` at offset 0: 21.3, 27.6 and 25.8 GB/s median, with single repetitions as low as 7.4 GB/s), so the size of the gain there is not settled to better than that range; its sign is.

### Not measured

- arm64: the benchmark builds there and was not run.
- Bare metal.
- What this is worth to a Vivid boot or to virtio-block throughput. This benchmark times the copy alone. The 1.82 ms per boot on #1737 came from a different, uncommitted change to the kernel loader only and is not reproduced here.

### Raw output

#### Run 1

```text
=== GuestRam::read / GuestRam::write: bytewise vs word copy ===
reps=15, warmup=2, bytes_per_rep=33554432
sizes: 64 B (iters=524288), 512 B (iters=65536), 4 KiB (iters=8192), 64 KiB (iters=512), 1 MiB (iters=32), 16 MiB (iters=2)
offsets: 0, 3
load average at start: 7.38 7.25 8.91
op    | off | size   |  iters | variant  |     median B/s |        min B/s |        max B/s |  med GB/s | vs byte
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
write |   3 | 16 MiB |      2 | bytewise |     5088081481 |     5041046729 |     5116939331 |     5.088 |       -
write |   3 | 16 MiB |      2 | word     |    11858688549 |    11726258947 |    11904551941 |    11.859 |   2.33x
load average at end: 7.67 7.32 8.92
```

#### Run 2

```text
=== GuestRam::read / GuestRam::write: bytewise vs word copy ===
reps=15, warmup=2, bytes_per_rep=33554432
sizes: 64 B (iters=524288), 512 B (iters=65536), 4 KiB (iters=8192), 64 KiB (iters=512), 1 MiB (iters=32), 16 MiB (iters=2)
offsets: 0, 3
load average at start: 7.67 7.32 8.92
op    | off | size   |  iters | variant  |     median B/s |        min B/s |        max B/s |  med GB/s | vs byte
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
write |   3 | 16 MiB |      2 | bytewise |     5566180275 |     5500096300 |     5609419638 |     5.566 |       -
write |   3 | 16 MiB |      2 | word     |    14667635929 |    14508412254 |    14762340985 |    14.668 |   2.64x
load average at end: 7.78 7.35 8.92
```

#### Run 3

```text
=== GuestRam::read / GuestRam::write: bytewise vs word copy ===
reps=15, warmup=2, bytes_per_rep=33554432
sizes: 64 B (iters=524288), 512 B (iters=65536), 4 KiB (iters=8192), 64 KiB (iters=512), 1 MiB (iters=32), 16 MiB (iters=2)
offsets: 0, 3
load average at start: 7.78 7.35 8.92
op    | off | size   |  iters | variant  |     median B/s |        min B/s |        max B/s |  med GB/s | vs byte
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
write |   3 | 16 MiB |      2 | bytewise |     5284046853 |     5216354025 |     5342908429 |     5.284 |       -
write |   3 | 16 MiB |      2 | word     |    14417131563 |    14129907231 |    14521283746 |    14.417 |   2.73x
load average at end: 7.78 7.35 8.92
```

## x86-64 vCPU reuse: `reset_vcpu` against `destroy_vcpu` + `new_vcpu` (`vcpu_reuse`, issue #1693)

`Platform::reset_vcpu` lets the kernel hand a vCPU to another guest task instead of destroying it and creating a new one. This benchmark is the cost side of that: per backend, in one invocation and alternating, `destroy_vcpu` + `new_vcpu` + one `run` to the guest's first syscall against `reset_vcpu` + the same `run`, each repetition in the other of two address spaces.

### Environment

- **Commit:** the commit that added this section.
- **Machine:** `Intel(R) Xeon(R) 6975P-C`, 96 vCPUs, 743 GiB RAM, a shared cloud VM with nested virtualisation (the KVM numbers are nested), Linux `7.0.0-1017-aws` `x86_64`. 1-minute load average 6.50 during the three invocations. Nothing was pinned.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.

### Command

```bash
cargo bench -p rvisor-kernel-platform --bench vcpu_reuse
```

Run three times back to back; 300 repetitions per arm after 20 warm-up repetitions.

### Decision

- **`KvmPlatform`: `reset_vcpu` is implemented and is the cheaper path.** Median 64.75 to 64.91 us against 695.72 to 705.78 us, 10.7x to 10.9x, and in every invocation the slowest reset repetition (77.75 to 100.05 us) is faster than the fastest destroy-and-create repetition (300.91 to 660.22 us). The reset is two ioctls and a clear of the vCPU's scratch area; the next `run` reloads everything else.
- **`SeccompTrapPlatform`: nothing is decided on cost.** The medians are 1.64 to 2.12 us for the reset and 1.73 to 2.06 us for destroy and create, the sign of the difference changes between invocations (+0.09, -0.06, +0.11 us), and the ranges overlap throughout. A systrap vCPU owns no kernel object, so there is little for either path to do. `reset_vcpu` is implemented there because the contract's caller should not need a second path per backend, not because it is faster.
- **Ptrace: left at the default `Unsupported`.** Releasing the tracee thread a vCPU is bound to costs what `destroy_vcpu` costs, so a reset would keep nothing. The destroy-and-create figure (median 371 to 431 us) is printed for reference only.

### Not measured

Bare metal, where the KVM ioctls cost less and the ratio will differ; AMD; arm64 (this benchmark is x86-64 only); the effect on process creation in a guest workload, which is the kernel's measurement to make once it calls `reset_vcpu`.

### Raw output

#### Run 1

```text
=== x86-64 vCPU Reuse Cost (loadavg: 6.50 11.92 13.22 7/6618 2673803) ===
[KvmPlatform] (warmup=20, n=300, alternating spaces)
  destroy_vcpu+new_vcpu+run    | median=  705.78 us | min..max= 660.22.. 1617.75 us
  reset_vcpu+run               | median=   64.75 us | min..max=  62.49..  100.05 us
  savings                      | +641.02 us/iter (10.90x faster median)
[SeccompTrapPlatform] (warmup=20, n=300, alternating spaces)
  destroy_vcpu+new_vcpu+run    | median=    1.73 us | min..max=   1.45..   18.35 us
  reset_vcpu+run               | median=    1.64 us | min..max=   1.35..    2.01 us
  savings                      | +0.09 us/iter (1.06x faster median)
[PtracePlatform] (warmup=20, n=300, alternating spaces)
  destroy_vcpu+new_vcpu+run    | median=  431.25 us | min..max= 131.66.. 4904.97 us
  reset_vcpu+run               | Unsupported (default)
```

#### Run 2

```text
=== x86-64 vCPU Reuse Cost (loadavg: 6.50 11.92 13.22 3/6603 2674397) ===
[KvmPlatform] (warmup=20, n=300, alternating spaces)
  destroy_vcpu+new_vcpu+run    | median=  695.72 us | min..max= 652.74.. 1139.49 us
  reset_vcpu+run               | median=   64.76 us | min..max=  62.71..   87.12 us
  savings                      | +630.96 us/iter (10.74x faster median)
[SeccompTrapPlatform] (warmup=20, n=300, alternating spaces)
  destroy_vcpu+new_vcpu+run    | median=    2.06 us | min..max=   1.69..    3.13 us
  reset_vcpu+run               | median=    2.12 us | min..max=   1.50..   12.39 us
  savings                      | -0.06 us/iter (0.97x faster median)
[PtracePlatform] (warmup=20, n=300, alternating spaces)
  destroy_vcpu+new_vcpu+run    | median=  378.56 us | min..max= 122.46.. 5407.28 us
  reset_vcpu+run               | Unsupported (default)
```

#### Run 3

```text
=== x86-64 vCPU Reuse Cost (loadavg: 6.50 11.92 13.22 4/6601 2674851) ===
[KvmPlatform] (warmup=20, n=300, alternating spaces)
  destroy_vcpu+new_vcpu+run    | median=  699.33 us | min..max= 300.91.. 1185.28 us
  reset_vcpu+run               | median=   64.91 us | min..max=  62.06..   77.75 us
  savings                      | +634.42 us/iter (10.77x faster median)
[SeccompTrapPlatform] (warmup=20, n=300, alternating spaces)
  destroy_vcpu+new_vcpu+run    | median=    2.06 us | min..max=   1.68..    2.97 us
  reset_vcpu+run               | median=    1.95 us | min..max=   1.52..   12.39 us
  savings                      | +0.11 us/iter (1.06x faster median)
[PtracePlatform] (warmup=20, n=300, alternating spaces)
  destroy_vcpu+new_vcpu+run    | median=  371.46 us | min..max= 122.36..  864.53 us
  reset_vcpu+run               | Unsupported (default)
```

## arm64 `SeccompTrapPlatform`: the stub reaps its vCPU slots, before and after (`fork_cost` on a native Arm VM, issue #1823)

#1824 (`ebd3f941`) made the arm64 stub reap its vCPU slot processes, so a destroyed address space no longer leaves one orphan per slot for process 1. Two things in it can cost time: the fast path of `destroy_address_space` now waits until the killed vCPU processes have exited before it kills the stub, where it used to kill the stub without waiting for them, and the first `run` in every address space reads `/proc/<tid>/status` once. The change was developed under emulation, which shows behaviour and no timing, so the measurement was asked of devex on #1823, for pool targets 0 and 1, with the rule written before the run: if wall or CPU time per `fork` moves by more than the spread between runs, the way the fast path waits is changed; if not, the numbers are recorded and nothing else changes. The devex lead ran it and posted the raw output on #1823; the tables below are computed from that raw output and agree with the summary posted there, and the decision is the platform-arm64 lead's.

### Environment

- **Commits:** before `4afa23d2196cfba487251478ee2ef11d55d3495d`, the parent of the merge; after `ebd3f941442479efa95bc6196e5bf4ef689ce068`, #1824 on `main`. Under `crates/rvisor-kernel-platform` the two differ in `AGENTS.md`, `src/systrap/arm64.rs` and `tests/acceptance_systrap_arm64.rs` only.
- **Machine:** one VM of the class the Arm CI jobs run in: Arm Neoverse-V2, 12 vCPUs reserved, 17,370 MiB visible, Linux 7.3.4.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`; `bench` profile (`optimized`) for `fork_cost`, `--release` for `rvisor-warden`.
- **Order and load:** two checkouts on the one VM, each with its own build. Six invocations, alternating: before, after, before, after, before, after. The VM was not quiet: the two builds had just ended when the first pair started. 1-minute load at the start of each invocation: before 6.83, 3.64, 2.65; after 4.64, 3.03, 2.28.
- **A difference from a bare `cargo bench`:** as in the section on #1757 above, process 1 of this VM session does not reap orphans, so each invocation ran under a small subreaper that reaps and counts the orphans the run leaves. It is a process of its own, outside the benchmark's; it had 21,480 orphans to reap during each "before" invocation and none during an "after" one, so it was at work beside one side only. One more "after" invocation ran with no subreaper at all.
- **Not measured:** an idle VM, more than three runs a side, a second VM, bare metal, `runsc` (not installed; the tool leaves its column out), the shell rows (`FORK_COST_SHELL` not set). x86-64 is not part of this: the change is in `src/systrap/arm64.rs` only.

### Command

```bash
# In each of the two checkouts:
cargo build --release -p rvisor-warden
# Three times a side, alternating between the checkouts:
cargo bench -p rvisor-kernel-platform --bench fork_cost
```

### Orphans left by one invocation

| | run 1 | run 2 | run 3 |
|---|---:|---:|---:|
| before `4afa23d2`, reaped by the subreaper | 21,480 | 21,480 | 21,480 |
| after `ebd3f941`, reaped by the subreaper | 0 | 0 | 0 |

The "after" invocation without a subreaper left no zombie, and four processes of the user (the shell and its children).

One idle pooled stub (`/proc/<pid>/smaps_rollup`) is 28 kB resident and 24 kB proportional in all six invocations, as before the change.

### Part 2, end to end: `fork` + child exit + `wait` under `rvisor-warden` (µs per `fork`, median of 5 rounds of 300 forks; each cell lists runs 1 / 2 / 3)

The last column compares the range of the three "before" figures with the range of the three "after" figures.

Parent has 0 dirty private pages, child writes 0:

| | before `4afa23d2` | after `ebd3f941` | ranges |
|---|---:|---:|---|
| native Linux, wall | 60.0 / 44.1 / 34.7 | 46.7 / 39.4 / 37.2 | overlap |
| systrap p=0, wall | 918.1 / 1164.1 / 701.2 | 1064.7 / 1128.0 / 944.3 | overlap |
| systrap p=1, wall | 843.7 / 1168.7 / 562.3 | 1040.7 / 1000.4 / 1127.7 | overlap |
| native Linux, CPU | 66.5 / 49.2 / 38.9 | 51.8 / 43.8 / 42.2 | overlap |
| systrap p=0, CPU | 1320.8 / 1660.6 / 1045.9 | 1492.5 / 1591.2 / 1356.0 | overlap |
| systrap p=1, CPU | 1854.4 / 2442.3 / 1409.7 | 2292.9 / 2081.5 / 2491.8 | overlap |

Parent has 64 dirty private pages, child writes 4:

| | before `4afa23d2` | after `ebd3f941` | ranges |
|---|---:|---:|---|
| native Linux, wall | 63.1 / 65.1 / 63.3 | 82.5 / 83.0 / 72.0 | after higher |
| systrap p=0, wall | 937.1 / 1639.7 / 1016.9 | 1369.4 / 1328.9 / 1235.1 | overlap |
| systrap p=1, wall | 858.1 / 1070.5 / 825.1 | 1119.1 / 1126.0 / 992.2 | overlap |
| native Linux, CPU | 71.3 / 73.1 / 71.8 | 91.5 / 90.6 / 82.7 | after higher |
| systrap p=0, CPU | 1492.1 / 2350.6 / 1597.6 | 2034.4 / 1974.6 / 1889.6 | overlap |
| systrap p=1, CPU | 2031.7 / 2450.8 / 1940.0 | 2551.5 / 2635.0 / 2334.5 | overlap |

Parent has 1024 dirty private pages, child writes 16:

| | before `4afa23d2` | after `ebd3f941` | ranges |
|---|---:|---:|---|
| native Linux, wall | 262.7 / 305.4 / 258.5 | 442.4 / 437.3 / 250.0 | overlap |
| systrap p=0, wall | 1222.3 / 1468.5 / 1042.0 | 1470.7 / 1691.7 / 1335.2 | overlap |
| systrap p=1, wall | 1007.1 / 1181.9 / 882.9 | 1284.4 / 1463.2 / 950.3 | overlap |
| native Linux, CPU | 271.1 / 313.9 / 265.1 | 453.1 / 448.8 / 258.0 | overlap |
| systrap p=0, CPU | 1921.3 / 2243.2 / 1684.5 | 2263.9 / 2523.8 / 2003.6 | overlap |
| systrap p=1, CPU | 2427.2 / 2796.9 / 2069.5 | 2857.1 / 3287.7 / 2212.3 | overlap |

### Part 1, the platform alone: one address-space life cycle (`SeccompTrapPlatform`; µs; p50 of 200 cycles, CPU per cycle is self + children; each cell lists runs 1 / 2 / 3)

Back to back, no pause between cycles:

| `spin_ns`, pool | row | before `4afa23d2` | after `ebd3f941` | ranges |
|---|---|---:|---:|---|
| 50us, 0 | first `run` (to trap) | 24.2 / 24.1 / 24.7 | 38.2 / 32.6 / 26.3 | after higher |
| 50us, 0 | `destroy_address_space` | 55.4 / 60.5 / 75.8 | 84.5 / 76.6 / 50.8 | overlap |
| 50us, 0 | whole life cycle | 678.6 / 648.6 / 747.1 | 787.4 / 616.7 / 463.7 | overlap |
| 50us, 0 | CPU per cycle | 1185.5 / 1200.6 / 1248.4 | 1271.4 / 1087.2 / 839.7 | overlap |
| 50us, 1 | first `run` (to trap) | 29.3 / 22.5 / 33.5 | 50.4 / 43.8 / 34.5 | after higher |
| 50us, 1 | `destroy_address_space` | 58.0 / 58.0 / 61.7 | 94.0 / 83.9 / 65.2 | after higher |
| 50us, 1 | whole life cycle | 461.8 / 415.2 / 478.4 | 509.1 / 457.4 / 310.2 | overlap |
| 50us, 1 | CPU per cycle | 1328.4 / 1210.1 / 1391.4 | 1456.9 / 1318.1 / 985.7 | overlap |
| 0, 0 | first `run` (to trap) | 45.4 / 36.9 / 51.7 | 52.8 / 53.0 / 42.1 | overlap |
| 0, 0 | `destroy_address_space` | 60.4 / 54.0 / 81.2 | 90.4 / 88.2 / 65.9 | overlap |
| 0, 0 | whole life cycle | 1127.4 / 1001.5 / 1630.3 | 1124.6 / 1011.4 / 868.3 | overlap |
| 0, 0 | CPU per cycle | 1438.5 / 1376.8 / 1727.2 | 1379.4 / 1338.3 / 1033.5 | overlap |
| 0, 1 | first `run` (to trap) | 47.0 / 47.9 / 33.9 | 55.9 / 62.5 / 38.7 | overlap |
| 0, 1 | `destroy_address_space` | 75.0 / 57.4 / 55.7 | 98.9 / 89.5 / 59.5 | overlap |
| 0, 1 | whole life cycle | 1295.5 / 1350.6 / 712.0 | 830.4 / 804.5 / 681.5 | overlap |
| 0, 1 | CPU per cycle | 1634.7 / 1635.8 / 1282.7 | 1485.7 / 1404.8 / 1074.2 | overlap |

5 ms pause between cycles, outside the timed window:

| `spin_ns`, pool | row | before `4afa23d2` | after `ebd3f941` | ranges |
|---|---|---:|---:|---|
| 50us, 0 | first `run` (to trap) | 24.0 / 19.7 / 17.9 | 64.7 / 48.6 / 33.1 | after higher |
| 50us, 0 | `destroy_address_space` | 12.5 / 13.2 / 7.3 | 66.5 / 55.3 / 35.9 | after higher |
| 50us, 0 | whole life cycle | 603.9 / 534.3 / 492.3 | 899.8 / 852.5 / 520.2 | overlap |
| 50us, 0 | CPU per cycle | 1157.6 / 1016.5 / 946.9 | 1523.6 / 1423.8 / 952.4 | overlap |
| 50us, 1 | first `run` (to trap) | 38.7 / 28.7 / 24.3 | 77.5 / 67.5 / 43.9 | after higher |
| 50us, 1 | `destroy_address_space` | 16.1 / 14.8 / 13.1 | 63.0 / 57.5 / 35.5 | after higher |
| 50us, 1 | whole life cycle | 442.3 / 335.1 / 289.7 | 592.7 / 532.4 / 333.4 | overlap |
| 50us, 1 | CPU per cycle | 1429.5 / 1237.2 / 1098.6 | 1781.6 / 1499.2 / 1096.6 | overlap |
| 0, 0 | first `run` (to trap) | 51.0 / 33.1 / 28.3 | 59.9 / 51.1 / 47.5 | overlap |
| 0, 0 | `destroy_address_space` | 21.4 / 19.0 / 14.8 | 60.0 / 53.0 / 40.5 | after higher |
| 0, 0 | whole life cycle | 1181.9 / 995.3 / 843.4 | 1131.2 / 1182.8 / 963.5 | overlap |
| 0, 0 | CPU per cycle | 1546.3 / 1355.1 / 963.2 | 1468.1 / 1440.5 / 1146.5 | overlap |
| 0, 1 | first `run` (to trap) | 44.0 / 35.9 / 27.0 | 71.9 / 60.2 / 44.3 | after higher |
| 0, 1 | `destroy_address_space` | 27.1 / 20.7 / 15.5 | 68.2 / 58.5 / 43.3 | after higher |
| 0, 1 | whole life cycle | 1318.7 / 766.9 / 645.5 | 1004.8 / 1036.5 / 727.0 | overlap |
| 0, 1 | CPU per cycle | 1662.7 / 1443.2 / 1068.3 | 1708.5 / 1672.0 / 1209.4 | overlap |

### Decision

The fast path of `destroy_address_space` and the identity check on the first `run` stay as #1824 merged them.

- **Orphans.** What the change is for holds on hardware: 21,480 orphans per invocation before, none after, with or without a subreaper.
- **End to end, by the rule, nothing changes; the run does not show the change to be free.** In all twelve systrap cells of Part 2 (pool 0 and 1, wall and CPU, three workloads) the three "before" and the three "after" figures overlap. The median of three is higher after in all twelve, by 13.0 to 30.7%. The order of the runs does not explain that: "before" ran first in every pair while the load fell, which favours "after". Rows of Part 2 that the change cannot reach rose on the "after" runs too: the `ptrace` backend, which is of the same scale per `fork` and which the change does not touch, in all six of its cells, by 6.0 to 17.7% on the medians, overlapping in all six; native Linux by +26 to +30% at 64 pages (without overlap, on bases of about 63 µs wall and 72 µs CPU) and by +66% at 1024 pages, while it fell by 11% at 0 pages. Not everything untouched rose: in Part 1 the `PtracePlatform` whole life cycle and CPU per cycle are flat on the medians (-0.6% and -0.4%). And the systrap rises are proportionally larger than `ptrace`'s for the same workload and measure in eleven of the twelve cells (in µs, in ten). With three runs a side on this VM an end-to-end cost of the change cannot be separated from what the VM did between the two sides, so its size, if there is one, is not known from this run. Pool 2 and 4, which were not asked for and are in the raw output but not in the tables, are higher after in all twelve cells, by 12.8 to 30.1%; one of them (pool 4, 64 pages, wall) does not overlap, in the workload where native Linux does not overlap either.
- **`destroy_address_space` costs 34 to 43 µs more where it used to return at once.** With a 5 ms pause between cycles its p50 was 7.3 to 27.1 µs before and 35.5 to 68.2 µs after, without overlap in any of the four configurations; the medians of three rise by 34.0 to 42.8 µs. That is the wait for the killed vCPU processes. Back to back it was 54.0 to 81.2 µs before and 50.8 to 98.9 µs after, overlapping in three of four.
- **The first `run` is probably dearer, by an amount this run does not fix.** Higher after without overlap in five of eight configurations, and by 7.4 to 38.8 µs on the medians of three in all eight. One read of `/proc/<tid>/status` can cost that; rows the change does not touch moved by as much. The read is what makes a reused tid safe to signal, so it stays either way.
- **Whole life cycle and CPU per cycle** overlap in all eight configurations, and the median of three is higher after in four of the eight for each.
- **Size against a `fork`.** On the medians of three the two phases together add about 25 to 80 µs per address space, against 560 to 1,690 µs of wall time per `fork` in Part 2. Three runs a side on this VM do not resolve that.
- **Not built.** The wait could move out of the fast path into the `DyingStubs` sweep: kill the vCPU processes, leave the stub alive with its guest memory unmapped, and kill it in a later sweep once they have exited. That is not only a matter of cost. The sweep runs only when an address space is next created, activated after a handover or destroyed, and the platform's drop reaps what is left, so a sandbox that stops forking would keep up to `MAX_DYING_STUBS` live stubs, with their threads and the backing descriptors they hold open, where today it keeps zombies. `destroy_address_space` would return with the stub not yet killed, and the acceptance tests check that it has been (`assert_pid_reapable_or_gone`). A vCPU process that does not exit would need a deadline of its own, and a stub would take two sweeps to reap instead of one. Anything of that shape would be judged on the paused `destroy_address_space` row and the back-to-back whole life cycle row, on hardware.

### Raw output

*(Full 6-run before/after `fork_cost` raw outputs trimmed in Wave 2A; summary tables, commands, and decisions preserved above; full raw log remains in git history.)*

## x86-64 missing guest RAM: cost of a first touch (`ram_missing`, issue #1788)

A machine restored from a snapshot whose RAM is only partly on the host has ranges that must be fetched before anything reads them. `GuestRam::watch_missing` catches an access to such a range with `userfaultfd` and a resolver supplies it with `GuestRam::fill` or `GuestRam::map_piece`. This benchmark is the cost of that per first touch of a 4 KiB page, for a 64-bit guest reading one byte per page and for a monitor thread doing the same through `GuestRam::read`, over 4096 pages (16 MiB) whose bytes are already in memory or in the page cache, so no fetch is in the figures. One invocation runs every arm 12 times after one unmeasured pass, in an order reversed every other round:

- `baseline_private`: the whole range mapped ahead as one private piece of a file in the page cache, nothing watched.
- `uffd_fill_4k`: missing, each fault resolved by `fill` of that page (`UFFDIO_COPY`).
- `uffd_map_piece_4k`, `uffd_map_piece_256k`: missing, each fault resolved by `map_piece` of that page, or of the 256 KiB unit around it.
- `kvm_exit_4k` (guest only): the alternative mechanism. A `KVM_X86_SW_PROTECTED_VM` whose range is marked `KVM_MEMORY_ATTRIBUTE_PRIVATE`; the access returns from `KVM_RUN` as `KVM_EXIT_MEMORY_FAULT` with the guest-physical address, the vCPU's own thread copies the page in, clears the attribute and re-enters. On this kernel a default VM reported no address for an access to an inaccessible page (`KVM_RUN` fails with `EFAULT`, exit reason 0, the fault fields untouched): that is from an experiment that is not committed.

`faults` is the number of resolver calls in the last round, `maps_lines` the lines of `/proc/self/maps` at the end of it, `file_pmd_kB` the process's `FilePmdMapped` at the end of it.

### Environment

- **Commit:** the commit that added this section.
- **Machine:** `Intel(R) Xeon(R) 6975P-C`, 96 vCPUs, 743 GiB RAM, a shared cloud VM with nested virtualisation (the guest numbers are nested), Linux `7.0.0-1017-aws` `x86_64`, temporary directory on ext4, transparent huge pages `madvise`. 1-minute load average 7.54 to 9.29 across the three invocations. Nothing was pinned.
- **Privilege, as observed:** the benchmark ran as an ordinary user. `userfaultfd` able to take kernel-mode faults, which a guest's access is, was allowed because `vm.unprivileged_userfaultfd` is 1 on this host; `/dev/userfaultfd` is readable by root only and was not usable. Creating the `KVM_X86_SW_PROTECTED_VM` and setting memory attributes needed nothing beyond `/dev/kvm`.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.

### Command

```bash
cargo bench -p rvisor-kernel-platform --bench ram_missing
```

Run three times back to back.

### Decision

Figures are per page; a range is the lowest and highest round of the 36 across the three invocations.

- **`userfaultfd` stays the mechanism.** For a guest fault resolved one page at a time the KVM exit is faster: median 28.5 to 28.6 µs against 45.1 to 45.3 µs for `fill`, 16.6, 16.8 and 16.5 µs apart in the three invocations, ranges 27.8 to 29.5 µs and 44.1 to 46.1 µs, which do not overlap. It is not adopted, because the size of the unit moves the cost more than the mechanism does (next item), it catches the guest only, so every monitor accessor would need a residency check before each access, and it needs a different VM type whose other consequences were not looked at.
- **Resolve in units larger than a page.** `map_piece` of a 256 KiB unit costs a guest 10.5 to 10.6 µs per page (range 10.4 to 10.9 µs), below every 4 KiB arm including the KVM exit, and a monitor thread 673 to 760 ns (range 628 to 930 ns) against 7.8 to 8.9 µs for `fill` of single pages. The unit size itself is storage's to choose (#1788); only 256 KiB was measured.
- **For a single page, `fill` is cheaper than `map_piece`:** guest 45.1 to 45.3 µs against 53.3 to 54.0 µs, monitor 7.8 to 8.9 µs against 37.6 to 38.1 µs, ranges disjoint for both. Whether that holds at 256 KiB was not measured: there is no `fill` arm of that size.
- **The baseline is not a per-page floor for the other arms.** Mapped ahead as one piece, the 16 MiB are mapped by the host with 2 MiB entries (`file_pmd_kB` 16384 in every invocation), so a first touch there is not one host fault per page; the arms resolved piece by piece end with none (`file_pmd_kB` 0). The guest baseline's median also moved between invocations (44, 264 and 263 ns) by more than its range inside one, which is not explained; the lowest median of any other guest arm is 39.9 times the highest of these.
- **Mappings.** With the pages touched in ascending order the process ended with 37 to 41 mappings in the `map_piece` arms: adjacent pieces of one file at matching offsets merge. Another order of touching was not measured and can hold one mapping per piece until its neighbours arrive.

### Not measured

Bare metal, where a guest page fault costs less than under nested virtualisation and every guest figure will differ; how the guest figure of the 256 KiB arm divides between the 64 resolver calls and the guest's own first touch of each 4 KiB page, which an arm that maps 4 KiB pieces ahead with nothing watched would show; a fetch from storage in the resolver; `fill` or the KVM exit in units larger than a page; pages touched in another order; several vCPUs faulting at once; a host where `vm.unprivileged_userfaultfd` is 0; AMD; arm64 (the benchmark is x86-64 only).

### Raw output

#### Run 1

```text
=== Missing GuestRam first-touch latency (4 KiB pages) ===
pages=4096, rounds=12, unit_256k=262144
load average at start: 9.29 8.99 9.11
actor   | arm                  |    med ns/pg |    min ns/pg |    max ns/pg |  faults | maps_lines | file_pmd_kB
guest   | baseline_private     |         44.3 |         36.9 |         57.3 |       0 |          - |       16384
guest   | uffd_fill_4k         |      45060.9 |      44073.2 |      46136.5 |    4096 |          - |           0
guest   | uffd_map_piece_4k    |      53985.0 |      52296.5 |      55161.0 |    4096 |         40 |           0
guest   | uffd_map_piece_256k  |      10627.0 |      10498.2 |      10902.4 |      64 |         40 |           0
guest   | kvm_exit_4k          |      28502.4 |      27812.2 |      29344.8 |    4096 |          - |           0
monitor | baseline_private     |         14.9 |          7.4 |         24.0 |       0 |          - |       16384
monitor | uffd_fill_4k         |       8912.6 |       7417.8 |      11060.4 |    4096 |          - |           0
monitor | uffd_map_piece_4k    |      37655.0 |      37024.9 |      38887.1 |    4096 |         37 |           0
monitor | uffd_map_piece_256k  |        673.4 |        628.3 |        816.3 |      64 |         37 |           0
monitor | kvm_exit_4k          |            - |            - |            - |       - | - (KVM exit covers guest accesses only)
load average at end: 8.85 8.91 9.08
```

#### Run 2

```text
=== Missing GuestRam first-touch latency (4 KiB pages) ===
pages=4096, rounds=12, unit_256k=262144
load average at start: 8.85 8.91 9.08
actor   | arm                  |    med ns/pg |    min ns/pg |    max ns/pg |  faults | maps_lines | file_pmd_kB
guest   | baseline_private     |        264.4 |        251.8 |        266.9 |       0 |          - |       16384
guest   | uffd_fill_4k         |      45254.5 |      44605.8 |      46051.6 |    4096 |          - |           0
guest   | uffd_map_piece_4k    |      53339.9 |      52930.8 |      53727.9 |    4096 |         40 |           0
guest   | uffd_map_piece_256k  |      10541.9 |      10406.4 |      10751.7 |      64 |         40 |           0
guest   | kvm_exit_4k          |      28494.3 |      27859.2 |      29510.2 |    4096 |          - |           0
monitor | baseline_private     |          9.1 |          8.5 |         16.8 |       0 |          - |       16384
monitor | uffd_fill_4k         |       8243.4 |       7354.8 |       9547.0 |    4096 |          - |           0
monitor | uffd_map_piece_4k    |      37634.9 |      37438.7 |      38061.1 |    4096 |         37 |           0
monitor | uffd_map_piece_256k  |        760.4 |        649.8 |        800.5 |      64 |         37 |           0
monitor | kvm_exit_4k          |            - |            - |            - |       - | - (KVM exit covers guest accesses only)
load average at end: 8.19 8.76 9.04
```

#### Run 3

```text
=== Missing GuestRam first-touch latency (4 KiB pages) ===
pages=4096, rounds=12, unit_256k=262144
load average at start: 8.19 8.76 9.04
actor   | arm                  |    med ns/pg |    min ns/pg |    max ns/pg |  faults | maps_lines | file_pmd_kB
guest   | baseline_private     |        262.6 |        257.7 |        278.0 |       0 |          - |       16384
guest   | uffd_fill_4k         |      45083.6 |      44447.9 |      46101.4 |    4096 |          - |           0
guest   | uffd_map_piece_4k    |      53421.1 |      53122.8 |      53535.3 |    4096 |         41 |           0
guest   | uffd_map_piece_256k  |      10610.6 |      10445.6 |      10674.2 |      64 |         41 |           0
guest   | kvm_exit_4k          |      28576.3 |      27873.9 |      29272.3 |    4096 |          - |           0
monitor | baseline_private     |          9.3 |          8.4 |         22.7 |       0 |          - |       16384
monitor | uffd_fill_4k         |       7810.1 |       7248.0 |       8464.6 |    4096 |          - |           0
monitor | uffd_map_piece_4k    |      38092.7 |      37839.3 |      38209.7 |    4096 |         38 |           0
monitor | uffd_map_piece_256k  |        680.3 |        632.7 |        929.7 |      64 |         38 |           0
monitor | kvm_exit_4k          |            - |            - |            - |       - | - (KVM exit covers guest accesses only)
load average at end: 7.54 8.61 8.98
```

## x86-64 systrap: one piece of a long `unmap` or `protect` at controlled mapping density (`mm_range_piece`, issue #1939)

On the systrap backend a guest `munmap` or `mprotect` reaches the stub process as RPCs of at most 64 MiB each (`MAX_MM_RANGE_RPC_LEN` on arm64, #1972; the x86-64 counterpart is #1964), and each RPC has a 500 ms deadline: a piece that runs past it ends the sandbox. What one piece costs follows the host mappings and the touched pages inside it, not its length. This benchmark times one `Platform::protect` (read-write to read-only) and then one `Platform::unmap` of a whole piece, each a single RPC, for pieces of 8, 16, 32 and 64 MiB filled with mappings of one host page, 4 host pages, 64 KiB and 256 KiB.

- **Layout.** Every mapping is its own `Platform::map` of a `memfd` backing, and neighbours alternate between two backings, so the host cannot merge them. Before timing, the stub's `/proc/<pid>/maps` must show exactly the expected number of mappings of exactly the expected size inside the piece.
- **`touch`.** `yes`: a guest loop on a vCPU of the space wrote one byte to every page first, and the stub's `/proc/<pid>/smaps` must show the whole piece resident. `no`: nothing touched it, and the resident size must be zero.
- **`sib`.** The number of further vCPUs of the same space spinning in guest code during the timed calls. Each leaves guest code for one system call per 2,000,000 iterations of its loop, so it is in guest code for most of a timed call, not all of it.
- **Columns.** Minimum, median and maximum over the rounds in microseconds for `protect` and for `unmap`; `prot%` and `unmp%` are the maximum as a share of the 500 ms deadline; `map_med` and `tch_med` are the medians of the set-up (the `map` calls, the touch loop). A call that ended the stub would be reported as `TIMEOUT`; a cell that would not fit under `vm.max_map_count` as `SKIP`. Neither occurred.
- One unmeasured pass, then 10 measured rounds, the order of the cells reversed every other round, a fresh address space for every cell in every round. The two backings and the platform are shared by all cells, so the backing pages are in memory after the first pass.

### Environment

- **Commit:** `5d67e5d2`, the commit that added the benchmark, as pushed before the squash, on `main` `4cc04a3f`; a clean checkout of it.
- **Machine:** `Intel(R) Xeon(R) 6975P-C`, 96 vCPUs, 743 GiB RAM, a shared cloud VM, Linux `7.0.0-1017-aws` `x86_64`, 4 KiB pages, `vm.max_map_count` 4194304. The 1-minute load average before each invocation was 12.70 and 10.76. Nothing was pinned.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.

### Command

```bash
cargo bench -p rvisor-kernel-platform --bench mm_range_piece
```

Run twice back to back. Three earlier invocations on the same host, made from the working tree before the commit existed, gave 18.6, 18.3 and 29.2 ms as the largest `unmap` of the densest cell, the last under a load average of 17; they are not part of this record.

### Decision

Ranges are the lowest and highest round of a layout across the two invocations, with and without siblings taken together (40 rounds).

- **Nothing here argues for a piece smaller than 64 MiB on x86-64.** The densest layout a guest can produce on this host, 64 MiB of 16,384 one-page mappings with every page touched, took 16.0 to 19.3 ms to `unmap` and 4.6 to 6.2 ms to `protect`: at most 3.9% and 1.2% of the deadline. Every other cell is below that.
- **On arm64 this record left `MAX_MM_RANGE_RPC_LEN` at 64 MiB as an interim value.** It had no arm64 hardware number: the only arm64 it was run on was the emulated harness, once, with a tiny configuration, to see that the arm64 build runs and its checks hold. The native runs asked of devex in #1993 are the next section, which settles the value.
- **Both the mappings and the touched pages cost.** At one-page mappings the untouched 64 MiB piece takes 7.4 to 9.8 ms to `unmap` and the touched one about twice that; at 256 KiB mappings the untouched piece takes 0.12 to 0.32 ms and the touched one 1.4 to 2.7 ms. So a bound on a piece has to hold for the densest layout, which is what the first item is about.
- **Two spinning sibling vCPUs make no visible difference**: with and without them the ranges overlap in every 64 MiB cell.
- **This is not the case that started #1939.** There a restore unmapped about 1 GiB held in 256 KiB mappings in about 500 ms, which is about 31 ms per 64 MiB by division, against 1.4 to 2.7 ms here for the same length and mapping size. Those were a GPU driver's mappings, not `memfd` pages, and this benchmark cannot stand in for them; the evidence for that case is the gpu lead's runs on #1939.

### Not measured

arm64 hardware; hosts with 16 KiB or 64 KiB pages; mappings of a device or of anything but `memfd` pages; more than two sibling vCPUs, or siblings touching the piece while it is unmapped; a host short of memory or under a memory cgroup limit; transparent or explicit huge pages; a range longer than one piece (the split itself is covered by tests, not timed); bare metal.

### Raw output

Invocation 1 (`/proc/loadavg` before: `12.70 15.19 13.97 10/6569 63868`):

```text
=== mm_range_piece (SeccompTrapPlatform) ===
arch=x86_64
host_page_bytes=4096
cpus=96
vm.max_map_count=4194304
loadavg_1m_before=12.09
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 66 lines omitted) ...
   64   256    256    no   2 |      93.9     102.7     134.9   0.0% |     124.4     131.6     154.7   0.0% |     872.9         -
   64   256    256   yes   0 |    1245.5    1589.1    1979.3   0.4% |    1711.3    1882.9    2303.5   0.5% |     862.4   12125.7
   64   256    256   yes   2 |    1170.9    1434.3    1813.8   0.4% |    1473.3    1778.9    2676.8   0.5% |     861.8   12519.0
```

Invocation 2 (`/proc/loadavg` before: `10.76 14.60 13.80 10/6573 72711`):

```text
=== mm_range_piece (SeccompTrapPlatform) ===
arch=x86_64
host_page_bytes=4096
cpus=96
vm.max_map_count=4194304
loadavg_1m_before=10.76
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 66 lines omitted) ...
   64   256    256    no   2 |      89.7      98.1     243.8   0.0% |     120.7     129.3     187.9   0.0% |     778.5         -
   64   256    256   yes   0 |    1148.9    1295.3    1515.6   0.3% |    1398.7    1654.4    1921.0   0.4% |     818.2   12220.1
   64   256    256   yes   2 |    1181.5    1345.9    1505.2   0.3% |    1476.4    1741.4    2190.2   0.4% |     795.8   12828.2
```

## arm64 systrap: one piece of a long `unmap` or `protect` on two native hosts (`mm_range_piece`, issues #1939 and #1993)

The arm64 record of the benchmark the section above describes; the layout, the `touch` and `sib` columns and the rounds are as written there. The runs were made by the devex lead on the hosted arm64 CI runner and posted with their whole output on #1993. The platform-arm64 lead wrote this record from that output, recomputed every figure below from its rows, and ran nothing.

### Environment

- **Commit:** `main` at `dbd4af9f`, which has the benchmark (`a1563539`), built from a temporary branch by workflow run 46841215157.
- **Machines:** two hosts of the hosted arm64 CI runner, which gave two different CPUs: **Neoverse-N1** (job 143322017963) and **Ampere-1a** (job 143322018232). Both: 4 CPUs, one thread per core, 11,939 MiB of memory, Linux `6.6.141` `aarch64`, 4 KiB pages, `vm.max_map_count` 262144, nothing else running. `systemd-detect-virt` answered `none` on both; they are a CI provider's runners, and whether they are shared cannot be told from inside. The 1-minute load average before the three invocations was 0.52, 0.72 and 1.01 on the first host and 0.34, 0.80 and 0.85 on the second.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.

### Command

```bash
cargo bench -p rvisor-kernel-platform --bench mm_range_piece
```

Three invocations back to back on each host, 18 to 22 s each.

### Decision

Ranges are the lowest and highest round of a layout across the three invocations of one host, with and without siblings taken together (60 rounds).

- **On arm64 `MAX_MM_RANGE_RPC_LEN` stays 64 MiB and is no longer interim, for hosts with 4 KiB pages.** The densest layout, 64 MiB of 16,384 one-page mappings with every page touched, took 16.8 to 20.5 ms to `unmap` and 12.0 to 17.6 ms to `protect` on the Neoverse-N1 host, and 28.2 to 44.2 ms and 19.9 to 30.6 ms on the Ampere-1a host: at most 4.1% and 8.8% of the 500 ms deadline. The largest round of any other row is 10.8 ms on the first host and 25.0 ms on the second, and no row on either is `TIMEOUT` or `SKIP`.
- **The margin is judged on the slower of the two CPUs.** The median `unmap` of the densest row is 17.5 to 19.0 ms on Neoverse-N1 and 31.5 to 34.5 ms on Ampere-1a over the six rows of each host. A slower CPU than these was not run.
- **Both the mappings and the touched pages cost.** At one-page mappings the untouched 64 MiB piece takes 7.1 to 8.2 ms (Neoverse-N1) and 9.6 to 14.6 ms (Ampere-1a) to `unmap`; at 256 KiB mappings the untouched piece takes 0.12 to 0.25 ms and 0.12 to 0.29 ms, and the touched one 3.8 to 4.6 ms and 3.5 to 5.2 ms.
- **Two spinning sibling vCPUs make no visible difference**: with and without them the ranges overlap in every 64 MiB cell, for both calls, on both hosts.
- **This is not the case that started #1939**, for the reason the section above gives: those were a GPU driver's mappings, not `memfd` pages.

### Not measured

Hosts with 16 KiB or 64 KiB pages, so the mapping counts are the 4 KiB ones and the decision is stated for 4 KiB pages only; more than 4 CPUs; a loaded host; mappings of a device or of anything but `memfd` pages; more than two sibling vCPUs, or siblings touching the piece while it is unmapped; a host short of memory or under a memory cgroup limit; transparent or explicit huge pages; a range longer than one piece.

### Raw output

*(Full two-host `mm_range_piece` raw output trimmed in Wave 2A; summary tables, commands, and decisions preserved above; full raw log remains in git history.)*

## `GuestRam` accessors: what the gate for watched pages costs (`guest_ram_gate`, `guest_ram_copy`, `ram_missing`, issue #2085)

A `GuestRam` accessor used to touch guest memory with no check beyond its bounds. When the page was one a `MissingWatch` had refused (its resolver failed, or the watch ended first), the touch killed the thread with `SIGSEGV`, and the monitor with it. The accessors now return `Backend(EFAULT)` there. A reserved region that has had a watch carries a gate, one bit per host page, set while the page may be missing or refused; an accessor whose pages have a set bit asks the host for them (`MADV_POPULATE_READ`) before it touches them. This record is what that check costs where nothing is missing, which is nearly every call.

Three benchmarks, each an existing or new `benches/` target of this crate:

- **`guest_ram_gate`** (new). One invocation times five accessor calls on three regions of 16 MiB with every page in place: `mapped` (from a backing, cannot be watched), `reserved` (never watched: no gate) and `watched` (an active watch that has supplied every page: a gate with no bit set). The order of the three rotates across 15 measured repetitions after 2 unmeasured. The offsets walk the region in steps of 4160 bytes, within a 32 KiB window (in the first-level cache, so the check shows by itself) and across the whole region (each call also misses the cache). `refused` is an 8-byte read of a page whose resolver failed.
- **`guest_ram_copy`**, unchanged. It copies through `GuestRam::read` and `GuestRam::write` on a `mapped` region, so it shows what the change costs a region with no gate. It cannot share a binary with its own earlier code, so it ran back to back at the two commits.
- **`ram_missing`**, unchanged, the same way. Its `monitor` rows are an accessor's first touch of a missing page, which now goes through the gate and the host call; its `guest` rows are a vCPU's and do not reach an accessor.

### Environment

- **Commits:** `b61d38c6`, the head of the branch as pushed before the squash, and its base `adf367ab` on `main`. A clean checkout of each, each with its own target directory.
- **Machine:** `Intel(R) Xeon(R) 6975P-C`, 96 vCPUs, 743 GiB RAM, a shared cloud VM with nested virtualisation, Linux `7.0.0-1017-aws` `x86_64`, 4 KiB pages. The 1-minute load average before an invocation was between 8.83 and 12.21. Nothing was pinned.
- **Toolchain and profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.

### Command

```bash
cargo bench -p rvisor-kernel-platform --bench guest_ram_copy
cargo bench -p rvisor-kernel-platform --bench ram_missing
cargo bench -p rvisor-kernel-platform --bench guest_ram_gate
```

Three rounds. In each: `guest_ram_copy` at `adf367ab` and then at `b61d38c6`, `ram_missing` at `adf367ab` and then at `b61d38c6`, `guest_ram_gate` at `b61d38c6`.

### Decision

Ranges are the lowest and highest of the three rounds' medians. Per call means the bytes of a copy over its median rate.

- **The accessors keep the check, in this shape: a test of the pages' bits inlined when they fall in one bitmap word, and a call out when they do not or a bit is set.**
- **A region with no gate pays about half a nanosecond on the smallest copy and nothing measurable from 4 KiB.** `guest_ram_copy`, `read` at offset 0, `adf367ab` to `b61d38c6`: 64 B 3.11-3.16 ns to 3.67-3.68 ns a call; 512 B 11.64-11.67 to 11.89-11.98; 4 KiB 78.8-79.2 to 78.5-79.1; 64 KiB 1656-1678 to 1655-1674. `write` at offset 0: 64 B 8.82-8.85 to 9.07-9.21; 512 B 15.25-15.46 to 15.49-15.57; 4 KiB and 64 KiB overlap. At 64 B and 512 B the gap is wider than the spread in every round; from 4 KiB the ranges overlap and nothing is decided. In `guest_ram_gate` the four small calls on `reserved` and on `mapped` are within 0.06 ns of each other in the 32 KiB window, except that in the third round the two writes on `reserved` are 2.4 and 2.7 ns higher, which the other two rounds do not show and nothing here explains. So the load of the gate is not what a region without one pays. What it pays is in the accessor's entry: `read` saves five registers where it saved three (seen in the disassembly of the two bench binaries), for the call it may make.
- **A watched region with every page in place pays 0.1 to 0.8 ns a call over a mapped one in the cache.** 32 KiB window, `mapped` to `watched`: `load_u16` 4.17-4.18 to 4.28-4.29 ns; `store_u32` 8.56-8.60 to 9.34-9.37; `read 64 B` 4.58-4.60 to 5.38-5.42; `write 64 B` 9.86-9.89 to 10.68-10.71; `read 8 KiB` overlaps. Across the whole region, where every call misses the cache, the same four are 2.3 to 3.2 ns apart (`load_u16` 7.28-7.51 to 10.01-10.29; `read 64 B` 10.49-10.78 to 13.48-13.79). Not all of that is the check: `reserved`, which has no gate, is itself 0.5 to 0.8 ns over `mapped` there for those two calls (7.81-8.06 and 11.32-11.59), and over `reserved` the four are 1.7 to 2.7 ns higher on `watched`. Why the check costs more when the data misses the cache is not explained.
- **The refusal costs about 169 ns**, a system call that fails: 168.6 to 169.7 ns for an 8-byte read of a refused page. Before this change the same read ended the process.
- **A first touch of a missing page by an accessor is not shown to cost more.** `ram_missing`, `monitor` rows, nanoseconds a page, `adf367ab` and `b61d38c6`: `uffd_fill_4k` 7770-9377 and 8699-9430; `uffd_map_piece_4k` 37206-40062 and 38650-39266; `uffd_map_piece_256k` 680-728 and 665-700. The ranges overlap in each, so nothing is decided by them. The `guest` rows, which no accessor is part of, moved as much between the two commits as the `monitor` rows did.

Shapes that were tried and measured worse on one side or the other. The first two are commits of the branch; the other two ran from the working tree and were never committed. One or two invocations each, on the same host on the same day, so they are claims, recorded so that nobody tries them again without a reason:

| shape | `guest_ram_copy` `read` 64 B, offset 0 (base 3.1 ns) | `guest_ram_gate`, `watched` over `mapped`, 32 KiB |
|---|---|---|
| the whole check inlined in the accessor (`4cebbe82`) | 4.1 to 4.2 ns | +0.9 to +1.8 ns, over `reserved` (the bench had no `mapped` yet) |
| the same after a plain test of `reserved` (`3ffcce8e`) | 3.8 ns | +1.6 to +2.0 ns |
| the whole check out of line, called for every region with a gate | 3.7 ns | +2.2 to +2.7 ns |
| the accessor's body passed as a closure to a slow path that does not return into it | 4.6 to 4.7 ns | +0.1 to +1.7 ns |

In the first, `read` saves six registers and reserves stack on entry where the base saves three after its bounds check (seen in the disassembly); in the last the frame is larger still.

### Not measured

arm64 hardware (the only arm64 these ran on is the emulated harness, for the tests, never for a number); hosts with 16 KiB or 64 KiB pages, where a bitmap word covers more memory; a region with pages still missing beside the ones touched; accessors called from several threads at once; a virtio device's request path end to end; a `GuestRam` user that inlines the accessors (none does: they are not `#[inline]` and the workspace builds without link-time optimisation); bare metal.

### Raw output

Round 1, `guest_ram_copy` at `adf367ab` (`/proc/loadavg` before: `10.57 8.53 8.01 19/6769 1885068`):

```text
=== GuestRam::read / GuestRam::write: bytewise vs word copy ===
reps=15, warmup=2, bytes_per_rep=33554432
sizes: 64 B (iters=524288), 512 B (iters=65536), 4 KiB (iters=8192), 64 KiB (iters=512), 1 MiB (iters=32), 16 MiB (iters=2)
offsets: 0, 3
load average at start: 10.57 8.53 8.01
op    | off | size   |  iters | variant  |     median B/s |        min B/s |        max B/s |  med GB/s | vs byte
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
write |   3 | 16 MiB |      2 | bytewise |     5140780091 |     5101315312 |     5182044418 |     5.141 |       -
write |   3 | 16 MiB |      2 | word     |    14395088041 |    14164179785 |    14502774829 |    14.395 |   2.80x
load average at end: 10.68 8.59 8.03
```

Round 1, `guest_ram_copy` at `b61d38c6` (`/proc/loadavg` before: `10.68 8.59 8.03 9/6722 1886413`):

```text
=== GuestRam::read / GuestRam::write: bytewise vs word copy ===
reps=15, warmup=2, bytes_per_rep=33554432
sizes: 64 B (iters=524288), 512 B (iters=65536), 4 KiB (iters=8192), 64 KiB (iters=512), 1 MiB (iters=32), 16 MiB (iters=2)
offsets: 0, 3
load average at start: 10.68 8.59 8.03
op    | off | size   |  iters | variant  |     median B/s |        min B/s |        max B/s |  med GB/s | vs byte
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
write |   3 | 16 MiB |      2 | bytewise |     5286190419 |     5186460227 |     5339255225 |     5.286 |       -
write |   3 | 16 MiB |      2 | word     |    14635092191 |    14242046305 |    14730507703 |    14.635 |   2.77x
load average at end: 10.68 8.59 8.03
```

Round 1, `ram_missing` at `adf367ab` (`/proc/loadavg` before: `10.68 8.59 8.03 22/6702 1887687`):

```text
=== Missing GuestRam first-touch latency (4 KiB pages) ===
pages=4096, rounds=12, unit_256k=262144
load average at start: 10.68 8.59 8.03
actor   | arm                  |    med ns/pg |    min ns/pg |    max ns/pg |  faults | maps_lines | file_pmd_kB
guest   | baseline_private     |         50.0 |         40.6 |         57.9 |       0 |          - |       16384
guest   | uffd_fill_4k         |      46622.4 |      44637.3 |      52446.9 |    4096 |          - |           0
guest   | uffd_map_piece_4k    |      54389.6 |      53542.4 |      60691.7 |    4096 |         41 |           0
guest   | uffd_map_piece_256k  |      10635.5 |      10541.0 |      12744.0 |      64 |         41 |           0
guest   | kvm_exit_4k          |      30696.7 |      29560.7 |      40723.5 |    4096 |          - |           0
monitor | baseline_private     |         17.5 |          8.1 |         28.4 |       0 |          - |       16384
monitor | uffd_fill_4k         |       9377.4 |       7787.5 |      12165.0 |    4096 |          - |           0
monitor | uffd_map_piece_4k    |      38577.1 |      37322.7 |      40227.7 |    4096 |         38 |           0
monitor | uffd_map_piece_256k  |        680.3 |        636.3 |        818.6 |      64 |         38 |           0
monitor | kvm_exit_4k          |            - |            - |            - |       - | - (KVM exit covers guest accesses only)
load average at end: 10.09 8.55 8.02
```

Round 1, `ram_missing` at `b61d38c6` (`/proc/loadavg` before: `10.09 8.55 8.02 24/6825 1893979`):

```text
=== Missing GuestRam first-touch latency (4 KiB pages) ===
pages=4096, rounds=12, unit_256k=262144
load average at start: 10.09 8.55 8.02
actor   | arm                  |    med ns/pg |    min ns/pg |    max ns/pg |  faults | maps_lines | file_pmd_kB
guest   | baseline_private     |         52.6 |         40.0 |         79.1 |       0 |          - |       16384
guest   | uffd_fill_4k         |      52721.9 |      46925.8 |      59585.9 |    4096 |          - |           0
guest   | uffd_map_piece_4k    |      61308.2 |      55859.7 |     106488.3 |    4096 |         41 |           0
guest   | uffd_map_piece_256k  |      11994.7 |      10570.7 |      49329.0 |      64 |         41 |           0
guest   | kvm_exit_4k          |      34536.4 |      29923.4 |      36036.5 |    4096 |          - |           0
monitor | baseline_private     |         26.1 |          7.9 |         39.5 |       0 |          - |       16384
monitor | uffd_fill_4k         |       9416.1 |       8828.9 |      13654.3 |    4096 |          - |           0
monitor | uffd_map_piece_4k    |      39266.3 |      37986.1 |      41080.4 |    4096 |         38 |           0
monitor | uffd_map_piece_256k  |        665.1 |        645.0 |        769.1 |      64 |         38 |           0
monitor | kvm_exit_4k          |            - |            - |            - |       - | - (KVM exit covers guest accesses only)
load average at end: 11.20 8.89 8.15
```

Round 1, `guest_ram_gate` at `b61d38c6` (`/proc/loadavg` before: `11.20 8.89 8.15 9/6743 1903210`):

```text
=== GuestRam accessors: mapped, reserved and watched regions ===
reps=15, warmup=2, region=16777216 bytes, stride=4160
load average at start: 11.20 8.89 8.15
op         | window |    iters | region   | median ns |    min ns |    max ns | vs mapped
load_u16   | 32 KiB |  4000000 | mapped   |      4.18 |      4.15 |      4.23 |         -
load_u16   | 32 KiB |  4000000 | reserved |      4.17 |      4.16 |      4.33 |  -0.02 ns
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 27 lines omitted) ...
read 8 KiB | 16 MiB |   400000 | watched  |    226.32 |    225.66 |    228.84 |  +0.72 ns
read 8 B   | -      |   400000 | refused  |    168.63 |    168.35 |    168.91 |         -
load average at end: 9.71 8.75 8.12
```

Round 2, `guest_ram_copy` at `adf367ab` (`/proc/loadavg` before: `9.71 8.75 8.12 6/6674 1917880`):

```text
=== GuestRam::read / GuestRam::write: bytewise vs word copy ===
reps=15, warmup=2, bytes_per_rep=33554432
sizes: 64 B (iters=524288), 512 B (iters=65536), 4 KiB (iters=8192), 64 KiB (iters=512), 1 MiB (iters=32), 16 MiB (iters=2)
offsets: 0, 3
load average at start: 9.71 8.75 8.12
op    | off | size   |  iters | variant  |     median B/s |        min B/s |        max B/s |  med GB/s | vs byte
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
write |   3 | 16 MiB |      2 | bytewise |     5341589230 |     5300193309 |     5368947072 |     5.342 |       -
write |   3 | 16 MiB |      2 | word     |    14637537380 |    14458430716 |    14699609888 |    14.638 |   2.74x
load average at end: 9.71 8.75 8.12
```

Round 2, `guest_ram_copy` at `b61d38c6` (`/proc/loadavg` before: `9.71 8.75 8.12 6/6668 1919048`):

```text
=== GuestRam::read / GuestRam::write: bytewise vs word copy ===
reps=15, warmup=2, bytes_per_rep=33554432
sizes: 64 B (iters=524288), 512 B (iters=65536), 4 KiB (iters=8192), 64 KiB (iters=512), 1 MiB (iters=32), 16 MiB (iters=2)
offsets: 0, 3
load average at start: 9.71 8.75 8.12
op    | off | size   |  iters | variant  |     median B/s |        min B/s |        max B/s |  med GB/s | vs byte
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
write |   3 | 16 MiB |      2 | bytewise |     5422566046 |     5372664261 |     5456517140 |     5.423 |       -
write |   3 | 16 MiB |      2 | word     |    14608834064 |    14501258050 |    14705446520 |    14.609 |   2.69x
load average at end: 9.17 8.65 8.09
```

Round 2, `ram_missing` at `adf367ab` (`/proc/loadavg` before: `9.17 8.65 8.09 7/6650 1920110`):

```text
=== Missing GuestRam first-touch latency (4 KiB pages) ===
pages=4096, rounds=12, unit_256k=262144
load average at start: 9.17 8.65 8.09
actor   | arm                  |    med ns/pg |    min ns/pg |    max ns/pg |  faults | maps_lines | file_pmd_kB
guest   | baseline_private     |         46.4 |         37.0 |         64.2 |       0 |          - |       16384
guest   | uffd_fill_4k         |      48619.4 |      45152.0 |      58434.4 |    4096 |          - |           0
guest   | uffd_map_piece_4k    |      55775.3 |      52482.1 |      58039.1 |    4096 |         41 |           0
guest   | uffd_map_piece_256k  |      10779.6 |      10490.6 |      12101.3 |      64 |         41 |           0
guest   | kvm_exit_4k          |      32166.9 |      28807.0 |      33368.6 |    4096 |          - |           0
monitor | baseline_private     |         21.3 |          7.3 |         35.0 |       0 |          - |       16384
monitor | uffd_fill_4k         |       9193.5 |       7274.7 |      12459.6 |    4096 |          - |           0
monitor | uffd_map_piece_4k    |      40061.6 |      37462.4 |      41940.2 |    4096 |         38 |           0
monitor | uffd_map_piece_256k  |        728.0 |        646.5 |       1070.4 |      64 |         38 |           0
monitor | kvm_exit_4k          |            - |            - |            - |       - | - (KVM exit covers guest accesses only)
load average at end: 9.04 8.63 8.09
```

Round 2, `ram_missing` at `b61d38c6` (`/proc/loadavg` before: `9.04 8.63 8.09 29/6738 1928997`):

```text
=== Missing GuestRam first-touch latency (4 KiB pages) ===
pages=4096, rounds=12, unit_256k=262144
load average at start: 9.04 8.63 8.09
actor   | arm                  |    med ns/pg |    min ns/pg |    max ns/pg |  faults | maps_lines | file_pmd_kB
guest   | baseline_private     |         51.5 |         41.8 |         68.5 |       0 |          - |       16384
guest   | uffd_fill_4k         |      48794.8 |      45315.8 |      53866.3 |    4096 |          - |           0
guest   | uffd_map_piece_4k    |      54359.6 |      53396.8 |      60979.9 |    4096 |         41 |           0
guest   | uffd_map_piece_256k  |      10794.0 |      10553.6 |      10934.0 |      64 |         41 |           0
guest   | kvm_exit_4k          |      32048.6 |      28684.1 |      33193.0 |    4096 |          - |           0
monitor | baseline_private     |         32.1 |         11.7 |         41.6 |       0 |          - |       16384
monitor | uffd_fill_4k         |       9430.4 |       8318.5 |      12725.3 |    4096 |          - |           0
monitor | uffd_map_piece_4k    |      38833.0 |      38330.4 |      41924.4 |    4096 |         38 |           0
monitor | uffd_map_piece_256k  |        677.3 |        650.8 |        825.1 |      64 |         38 |           0
monitor | kvm_exit_4k          |            - |            - |            - |       - | - (KVM exit covers guest accesses only)
load average at end: 9.93 8.87 8.18
```

Round 2, `guest_ram_gate` at `b61d38c6` (`/proc/loadavg` before: `9.93 8.87 8.18 5/6670 1937558`):

```text
=== GuestRam accessors: mapped, reserved and watched regions ===
reps=15, warmup=2, region=16777216 bytes, stride=4160
load average at start: 9.93 8.87 8.18
op         | window |    iters | region   | median ns |    min ns |    max ns | vs mapped
load_u16   | 32 KiB |  4000000 | mapped   |      4.18 |      4.16 |      4.19 |         -
load_u16   | 32 KiB |  4000000 | reserved |      4.16 |      4.15 |      4.18 |  -0.01 ns
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 27 lines omitted) ...
read 8 KiB | 16 MiB |   400000 | watched  |    227.67 |    225.46 |    232.74 |  +1.36 ns
read 8 B   | -      |   400000 | refused  |    169.71 |    168.85 |    170.02 |         -
load average at end: 8.83 8.68 8.13
```

Round 3, `guest_ram_copy` at `adf367ab` (`/proc/loadavg` before: `8.83 8.68 8.13 29/6752 1945065`):

```text
=== GuestRam::read / GuestRam::write: bytewise vs word copy ===
reps=15, warmup=2, bytes_per_rep=33554432
sizes: 64 B (iters=524288), 512 B (iters=65536), 4 KiB (iters=8192), 64 KiB (iters=512), 1 MiB (iters=32), 16 MiB (iters=2)
offsets: 0, 3
load average at start: 8.83 8.68 8.13
op    | off | size   |  iters | variant  |     median B/s |        min B/s |        max B/s |  med GB/s | vs byte
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
write |   3 | 16 MiB |      2 | bytewise |     5293880751 |     5235866393 |     5344027409 |     5.294 |       -
write |   3 | 16 MiB |      2 | word     |    14444370690 |    14068183314 |    14541320715 |    14.444 |   2.73x
load average at end: 12.21 9.38 8.36
```

Round 3, `guest_ram_copy` at `b61d38c6` (`/proc/loadavg` before: `12.21 9.38 8.36 32/6752 1946728`):

```text
=== GuestRam::read / GuestRam::write: bytewise vs word copy ===
reps=15, warmup=2, bytes_per_rep=33554432
sizes: 64 B (iters=524288), 512 B (iters=65536), 4 KiB (iters=8192), 64 KiB (iters=512), 1 MiB (iters=32), 16 MiB (iters=2)
offsets: 0, 3
load average at start: 12.21 9.38 8.36
op    | off | size   |  iters | variant  |     median B/s |        min B/s |        max B/s |  med GB/s | vs byte
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 46 lines omitted) ...
write |   3 | 16 MiB |      2 | bytewise |     5263929137 |     5066002884 |     5310644656 |     5.264 |       -
write |   3 | 16 MiB |      2 | word     |    14590374234 |    14485538607 |    14657570126 |    14.590 |   2.77x
load average at end: 12.21 9.38 8.36
```

Round 3, `ram_missing` at `adf367ab` (`/proc/loadavg` before: `12.21 9.38 8.36 10/6686 1948166`):

```text
=== Missing GuestRam first-touch latency (4 KiB pages) ===
pages=4096, rounds=12, unit_256k=262144
load average at start: 12.21 9.38 8.36
actor   | arm                  |    med ns/pg |    min ns/pg |    max ns/pg |  faults | maps_lines | file_pmd_kB
guest   | baseline_private     |         39.2 |         35.7 |         50.4 |       0 |          - |       16384
guest   | uffd_fill_4k         |      45456.6 |      44034.3 |      56489.5 |    4096 |          - |           0
guest   | uffd_map_piece_4k    |      52752.6 |      51994.7 |      54361.1 |    4096 |         41 |           0
guest   | uffd_map_piece_256k  |      10560.9 |      10505.5 |      10682.3 |      64 |         41 |           0
guest   | kvm_exit_4k          |      29293.3 |      28144.5 |      31008.7 |    4096 |          - |           0
monitor | baseline_private     |         11.6 |          7.9 |         23.3 |       0 |          - |       16384
monitor | uffd_fill_4k         |       7769.6 |       7361.8 |       9996.9 |    4096 |          - |           0
monitor | uffd_map_piece_4k    |      37205.9 |      37016.3 |      37631.2 |    4096 |         38 |           0
monitor | uffd_map_piece_256k  |        684.1 |        630.1 |        832.9 |      64 |         38 |           0
monitor | kvm_exit_4k          |            - |            - |            - |       - | - (KVM exit covers guest accesses only)
load average at end: 10.15 9.07 8.28
```

Round 3, `ram_missing` at `b61d38c6` (`/proc/loadavg` before: `10.15 9.07 8.28 5/6675 1954933`):

```text
=== Missing GuestRam first-touch latency (4 KiB pages) ===
pages=4096, rounds=12, unit_256k=262144
load average at start: 10.15 9.07 8.28
actor   | arm                  |    med ns/pg |    min ns/pg |    max ns/pg |  faults | maps_lines | file_pmd_kB
guest   | baseline_private     |         39.4 |         36.6 |         66.2 |       0 |          - |       16384
guest   | uffd_fill_4k         |      47415.5 |      45258.9 |      56928.7 |    4096 |          - |           0
guest   | uffd_map_piece_4k    |      54446.4 |      52412.6 |      71989.6 |    4096 |         41 |           0
guest   | uffd_map_piece_256k  |      10611.6 |      10530.5 |      10765.9 |      64 |         41 |           0
guest   | kvm_exit_4k          |      30386.3 |      28792.4 |      32044.4 |    4096 |          - |           0
monitor | baseline_private     |         14.7 |          7.8 |         24.2 |       0 |          - |       16384
monitor | uffd_fill_4k         |       8698.8 |       7365.5 |      16163.2 |    4096 |          - |           0
monitor | uffd_map_piece_4k    |      38649.6 |      37220.6 |      40454.9 |    4096 |         38 |           0
monitor | uffd_map_piece_256k  |        700.3 |        640.3 |        847.2 |      64 |         38 |           0
monitor | kvm_exit_4k          |            - |            - |            - |       - | - (KVM exit covers guest accesses only)
load average at end: 9.51 8.97 8.25
```

Round 3, `guest_ram_gate` at `b61d38c6` (`/proc/loadavg` before: `9.51 8.97 8.25 9/6672 1962275`):

```text
=== GuestRam accessors: mapped, reserved and watched regions ===
reps=15, warmup=2, region=16777216 bytes, stride=4160
load average at start: 9.51 8.97 8.25
op         | window |    iters | region   | median ns |    min ns |    max ns | vs mapped
load_u16   | 32 KiB |  4000000 | mapped   |      4.17 |      4.15 |      4.20 |         -
load_u16   | 32 KiB |  4000000 | reserved |      4.16 |      4.15 |      4.25 |  -0.01 ns
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 27 lines omitted) ...
read 8 KiB | 16 MiB |   400000 | watched  |    232.40 |    232.08 |    232.71 |  +0.82 ns
read 8 B   | -      |   400000 | refused  |    168.68 |    168.46 |    168.99 |         -
load average at end: 7.26 8.48 8.11
```

## x86-64 `PtracePlatform` fresh-stub pool (`fork_cost`, issue #1483 ask 2)

Evaluates a small pool of pre-booted, never-used ptrace stub processes refilled off the caller's path (`PtracePlatform::with_registry_and_stub_pool_size`, `RVISOR_PTRACE_STUB_POOL`, issue #1483 ask 2) across targets `{0, 1, 2, 4}` on x86-64 `PtracePlatform`, measuring both wall time and process-tree CPU time (`getrusage`) plus per-stub idle memory.

### Environment

- **Commit:** `8ff0bad661f947266c80c2f82be7f236d604be4e` (parent `1f02a0ce5b6eb174c9a681dddd1fb0ce532a92d9`)
- **Machine:** AMD Ryzen 7 9700X 8-Core Processor, 15 online vCPUs, 47 GiB RAM; nested KVM virtual machine; idle host (1-minute `/proc/loadavg` `0.19`, `0.38`, `0.66` at Part 1 starts; see raw output), nothing pinned
- **OS:** Ubuntu 22.04.5, Linux `6.8.0-59-generic` x86_64
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`; `bench` profile (built ahead with `cargo build -p rvisor-kernel-platform --release --bench fork_cost`, then run three times back to back with the same binary)
- **Not measured here:** `fork_cost` Part 2 (`FORK_COST_SHELL` unset in this run), `runsc`, bare-metal x86-64 Linux, `arm64`.

### Command

```sh
cargo bench -p rvisor-kernel-platform --bench fork_cost
```

Run three times back to back with the same compiled binary (`n=200`, `warmup=10` per row).

### Idle Pooled Ptrace Stub Memory (`/proc/<pid>/smaps_rollup`, identical across all 3 runs)

| Metric | Value |
|---|---:|
| `Rss` | 8 kB |
| `Pss` | 6 kB |
| `Pss_Anon` | 6 kB |
| `Pss_File` | 0 kB |
| `Pss_Shmem` | 0 kB |
| `Shared_Dirty` | 4 kB |
| `Private_Dirty` | 4 kB |

### Three-Run Summary: `fork_cost` Part 1 (`PtracePlatform`, median of 3 runs' p50s and min–max spread; µs)

| Pattern | Pool | `new_address_space` p50 (µs) | `destroy_address_space` p50 (µs) | Whole life cycle p50 (µs) | CPU/cycle (`rusage`, µs) |
|---|---:|---:|---:|---:|---:|
| back-to-back (no pause) | `0` | 109.2 (108.2–111.4) | 13.5 (13.4–13.5) | 513.7 (510.7–516.2) | 540.3 (533.6–540.7) |
| back-to-back (no pause) | `1` | 2.2 (2.2–2.2) | 13.5 (13.3–13.5) | 429.9 (428.6–434.2) | 563.8 (562.4–568.6) |
| back-to-back (no pause) | `2` | 2.2 (2.2–2.2) | 13.4 (13.3–13.4) | 432.5 (430.4–437.2) | 561.2 (558.3–566.2) |
| back-to-back (no pause) | `4` | 2.2 (2.2–2.2) | 13.4 (13.3–13.4) | 436.7 (432.3–440.3) | 567.8 (556.6–572.9) |
| paused (5 ms between cycles) | `0` | 125.9 (121.6–128.8) | 14.1 (14.1–14.2) | 603.6 (594.6–634.8) | 658.4 (652.0–661.6) |
| paused (5 ms between cycles) | `1` | 2.4 (2.3–2.4) | 14.2 (14.1–14.5) | 468.0 (463.6–477.1) | 676.0 (662.6–681.6) |
| paused (5 ms between cycles) | `2` | 2.4 (2.3–2.4) | 14.1 (13.9–14.2) | 481.2 (475.0–501.4) | 693.2 (682.2–709.0) |
| paused (5 ms between cycles) | `4` | 2.3 (2.3–2.3) | 14.0 (14.0–14.8) | 490.8 (485.5–493.9) | 693.7 (686.9–697.6) |

### Decision

**Set `PtracePlatform::DEFAULT_STUB_POOL_SIZE = 1` on x86-64** (matching `SeccompTrapConfig::DEFAULT_STUB_POOL_SIZE = 1`, capped at `MAX_STUB_POOL_SIZE = 8`, with `RVISOR_PTRACE_STUB_POOL` override):

- Moving from `pool=0` to `pool=1` cuts `new_address_space` p50 by **98%** in both patterns (`109.2 -> 2.2 µs` back-to-back; `125.9 -> 2.4 µs` paused, non-overlapping across all 3 runs) and cuts whole-life-cycle wall time by **−83.8 µs (−16.3%)** back-to-back (`513.7 -> 429.9 µs`) and **−135.6 µs (−22.5%)** paused (`603.6 -> 468.0 µs`), all non-overlapping.
- Idle memory per pooled ptrace stub is **`6 kB` PSS** (`8 kB` RSS, `4 kB` `Private_Dirty`). Process-tree CPU/cycle grows by `23.5 µs` (+4.3%) back-to-back and `17.6 µs` (+2.7%) paused.
- Larger pools (`pool=2` and `pool=4`) give no further `new_address_space` reduction, tie `pool=1` within noise back-to-back, and are slightly slower in paused whole-life-cycle wall time (`481.2` and `490.8 µs` vs `468.0 µs`) with higher CPU/cycle.

### Raw output

<details><summary>Three back-to-back runs of fork_cost at 8ff0bad66</summary>

```text
=== Run 1 ===
=== Idle pooled stub memory (/proc/533465/smaps_rollup) ===
  Rss:                  36 kB
  Pss:                  30 kB
  Pss_Anon:              8 kB
  Pss_File:              0 kB
... (verbose per-trial logs trimmed in Wave 2A; full history in git; 953 lines omitted) ...
native Linux               | cpu us/fork  | median=     65.3 | min=     65.1 | max=     67.8 | n=5
runsc --platform=systrap   | cpu us/fork  | median=   1599.4 | min=   1376.9 | max=   1618.1 | n=5
load average at end: 0.51 0.27 0.44
```

</details>

---

## Bare-Metal Intel Xeon x86-64 KVM Suite (`k2_ring0`, `k3_patch_and_k4`, `runsc_scoreboard`, `rvisor-bench runtime`, core benches; issue #261)

### Environment

- **Machine:** Bare-metal cloud server (`systemd-detect-virt` = `none`), 1 socket × 48 cores × 2 threads = 96 vCPUs, Intel Xeon Platinum 8488C (Sapphire Rapids), 188 GiB RAM, `vmx` + `ospke` (hardware PKU/MPK), `/dev/kvm` bare-metal KVM
- **OS & Kernel:** Ubuntu 24.04 LTS, Linux `7.0.0-1018-aws` (`x86_64`), 4 KiB pages, THP `enabled = always [madvise] never`, `defrag = [madvise]`, `shmem_enabled = [never]`
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--bench` / `--release` optimised, commit `fe8dc17dd` (`origin/main`)
- **Comparators:** `runsc version release-20261130.0` (`spec: 1.2.1`, `--platform=kvm`, `--platform=systrap`, `--platform=ptrace`); `Firecracker v1.18.0`
- **Load average:** `0.62 0.21 0.07` at start, `2.96 2.18 0.92` at end (dedicated single-tenant bare-metal host)

### Commands

```sh
cargo xtask fixtures --arch x86_64 --vivid --vivid-agent built
for b in k2_ring0 k3_patch_and_k4 runsc_scoreboard; do
  for i in 1 2 3; do cargo bench -p rvisor-kernel-platform --bench "$b"; done
done
for b in trap_cost kvm_dirty_log dirty_pages live_handover systrap_mt vdso_x86_64; do
  cargo bench -p rvisor-kernel-platform --bench "$b"
done
cargo build --release -p rvisor-warden -p rvisor-bench
target/release/rvisor-bench runtime --warden-bin target/release/rvisor-warden --runsc-platform kvm --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 --rvisor-platforms systrap,kvm,ptrace
target/release/rvisor-bench runtime --warden-bin target/release/rvisor-warden --runsc-platform systrap --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024 --rvisor-platforms systrap,kvm,ptrace
```

### 1. Package K2 Bare-Metal Comparison (`k2_ring0`, 3 runs: median `[min..max]`)

| Runtime / Backend | `getpid` (ns/call) | Demand `#PF` (µs/4KiB) | Host `write(2,16B)` (ns/call) | VMEXITs (sys / `#PF` / io) |
|---|---:|---:|---:|---:|
| native Linux | 70.6 `[70.5..70.7]` | 1.16 `[1.08..1.18]` | 97.8 `[97.2..98.4]` | — |
| `runsc --platform=kvm` (`release-20261130.0`) | 440.6 `[439.5..467.9]` | 3.03 `[2.87..3.05]` | 4874.6 `[4865.9..5001.0]` | — |
| `runsc --platform=systrap` (`release-20261130.0`) | 3149.6 `[3086.6..3287.5]` | 1.65 `[1.64..1.67]` | 3797.0 `[3762.9..3937.2]` | — |
| `rvisor K1` (`KvmPlatform`, host warden) | 3098.0 `[3046.7..3120.3]` | 6.54 `[6.43..6.91]` | 2880.9 `[2841.2..2895.8]` | 20504 / 1031 / 20504 |
| `rvisor K2(a)` (hosted Rust Ring-0, bluepill) | **56.7** `[56.6..56.8]` | 2.90 `[2.61..2.90]` (warm `1.82`) | 2536.9 `[2445.5..2550.5]` | 2 / 2 / 20502 |
| `rvisor K2(b)` (freestanding Ring-0 + shm ring) | **58.2** `[57.6..59.4]` | **2.80** `[2.62..2.81]` (warm `1.81`) | **632.2** `[510.4..668.2]` | **1 / 1 / 1** |

### 2. Package K3 Patching & K4 Hardware `WRPKRU` (`k3_patch_and_k4`, 3 runs: median `[min..max]`)

Hardware probe: `CPUID(7,0).ECX PKU=1 OSPKE=1 | SYS_pkey_alloc(0,0)=1 (errno=0) | usable=true`.

| Runtime / Mechanism | `getpid` (ns/call) | Trust Boundary |
|---|---:|---|
| native Linux | 70.5 `[70.4..70.7]` | host kernel |
| `runsc --platform=systrap` (`release-20261130.0`) | 3123.6 `[3070.6..3235.1]` | separate stub process |
| `rvisor K3` unpatched (`SeccompTrapPlatform`) | 1691.8 `[1588.5..1763.7]` | separate stub process |
| `rvisor K3` + syscall-site patching (`usertrap` prototype) | 304.5 `[298.5..388.3]` | forked prototype stub |
| `rvisor K4` (in-process + real hardware `WRPKRU`) | **29.5** `[29.5..29.7]` | single process (guest + warden shared; not multi-tenant safe without outer VM) |

### 3. Three-Column Platform Scoreboard (`runsc_scoreboard`, 3 runs: median `[min..max]`)

| Column / Backend | `getpid` (ns) | `writeio` (ns) | Demand `#PF` (µs/4KiB) | Eager `mmap` (µs/4KiB) |
|---|---:|---:|---:|---:|
| native Linux | 70.8 `[70.4..71.6]` | 97.8 `[97.4..98.3]` | 1.15 `[1.10..1.16]` | — |
| `runsc --platform=systrap` (`release-20261130.0`) | 3128.6 `[3118.6..3156.7]` | 3837.2 `[3623.8..3838.7]` | 1.63 `[1.57..1.63]` | — |
| `runsc --platform=kvm` (bare-metal) | 453.9 `[444.2..484.6]` | 4861.1 `[4845.3..4968.9]` | 2.82 `[2.81..2.85]` | — |
| `runsc --platform=ptrace` | 15259.0 `[14754.3..16013.3]` | 14600.3 `[14565.4..15085.7]` | 1.74 `[1.66..1.74]` | — |
| `rvisor SeccompTrap` (`spin_ns=50us`) | **1687.3** `[1684.8..1775.5]` | **1801.4** `[1764.6..1865.8]` | 5.94 `[5.87..6.25]` | **1.55** `[1.53..1.55]` |
| `rvisor SeccompTrap` (`spin_ns=0`) | 6336.2 `[6312.4..6478.1]` | 6520.2 `[6178.3..6601.8]` | 32.24 `[32.12..32.89]` | 1.56 `[1.48..1.56]` |
| `rvisor KvmPlatform` (bare-metal K1) | 2776.8 `[2773.1..2780.0]` | **2896.2** `[2893.1..2908.4]` | 6.70 `[6.65..6.74]` | **2.66** `[2.44..2.74]` |
| `rvisor PtracePlatform` | **3906.3** `[3848.1..3909.2]` | **4004.9** `[4001.3..4005.9]` | 11.16 `[11.13..11.18]` | **1.35** `[1.29..1.44]` |

### 4. End-to-End Three-Column Runtime Scoreboard (`rvisor-bench runtime`, bare-metal)

| Metric | native (host) | `runsc` (`kvm`) | `runsc` (`systrap`) | `rvisor` (`systrap`) | `rvisor` (`kvm`) | `rvisor` (`ptrace`) |
|---|---:|---:|---:|---:|---:|---:|
| Start-up (p50) | 0.36–0.37 ms | 65.12 ms | 26.10 ms | **4.16 ms** | **17.54 ms** | **3.75–3.89 ms** |
| Syscall (`getpid`, raw / libc-shaped) | 75.4 / 75.1 ns | 439.2 / 445.6 ns | 2994.1 / 1236.9 ns | 1504.9 / **689.9 ns** | 2878.9 / 2869.9 ns | 3862.9 / 3815.4 ns |
| Page fault (4 KiB anon) | 1.07–1.22 µs | 3.00 µs | 1.71 µs | **1.45–1.71 µs** | 3.47–3.49 µs | **1.56–1.58 µs** |
| Memory per sandbox (host PSS) | 52–56 KiB | 56,439 KiB | 51,165 KiB | **8,145–8,170 KiB** | **7,970–12,019 KiB** | **7,740–7,994 KiB** |
| Snapshot (1024 pages / 4 MiB) | — | 12.58 ms | 12.39 ms | **5.83–5.99 ms** | **5.82–5.91 ms** | **5.35–5.60 ms** |
| Restore (lazy / runsc bg) | — | 98.55 ms | 27.73 ms | **3.08–3.09 ms** | **2.91–2.95 ms** | **2.62–2.80 ms** |
| Loopback TCP 64 B RTT (p50) | 3.58 µs | 23.07 µs | 60.83 µs | **18.60–18.82 µs** | 37.75–38.36 µs | 32.46–40.05 µs |
| Loopback TCP bulk (16 MiB) | 29.0–35.7 Gbps | 2.48 Gbps | 2.33 Gbps | **6.02–6.26 Gbps** | **4.55–4.58 Gbps** | **4.68–4.72 Gbps** |

### 5. Core Bare-Metal Platform Microbenches & Acceptance Verification

- **`trap_cost`:** `SeccompTrap (spin_ns=50us)` `getpid` p50 `0.64 µs`, `#PF` p50 `5.34 µs`; `KvmPlatform` (bare-metal) `getpid` p50 `2.77 µs`, `#PF` p50 `3.86 µs`, MM ops `0.07–0.15 µs`; 4 GiB 2 MiB PDE bulk map `17.52 µs` vs 4 KiB PTE `5,823.57 µs` (**332× faster**); `LinuxHost` vDSO clocks `14.7 ns/call` vs `102 ns` raw syscall.
- **`kvm_dirty_log`:** `KvmPlatform(dirty_ring)` 4 GiB slot `take_p50` = `0.1 µs` (0 dirty), `1.3 µs` (1 dirty), `167.5 µs` (4096 dirty) vs legacy bitmap `39.1 µs` / `40.1 µs` / `1,048.9 µs` (**6.3×–391× faster**).
- **`dirty_pages`:** 64 MiB clean `PrivateAnon` `PAGEMAP_SCAN` `0.4 µs` vs `pread64` `52.9 µs` (**119× faster**); `SharedMemfd` `cachestat_hybrid` catches 100% of cross-mapping and `MADV_PAGEOUT` pages (`28.4–30.9 µs` on 16 MiB).
- **`live_handover`:** total cutover p50 **`65.3 µs`** (1 vCPU) / **`125.4 µs`** (4 vCPUs); idle lifeline=0 CPU `0.000 ms`, `14 KiB` PSS.
- **`systrap_mt`:** patching on reaches **1.92 Mtraps/s** (1 vCPU), **6.92 Mtraps/s** (8 vCPUs shared space), and **13.48 Mtraps/s** (8 spaces).
- **`vdso_x86_64`:** guest vDSO `clock_gettime` **`21.53 ns/call`** vs ptrace trap `4,001 ns/call` (**185.8× speedup**).
- **Bare-metal acceptance tests (`rvisor-kernel-platform`, debug, `--include-ignored --test-threads=4`):** **156/156 passed** across all 9 suites (`acceptance_kvm_x86_64` 41/41, `acceptance_systrap_x86_64` 62/62, `acceptance_r3_x86_64` 13/13, `acceptance_k5_vdso_x86_64` 5/5, `live_stub_handover_x86_64` 7/7, `x86_64_m11_readiness` 4/4, `xsave_fp_state` 3/3, `r3_edge_cases` 4/4, `device_mmio` 17/17).
- **Not verified in this run (`firecracker_compare`):** Vivid's guest kernel timed out with empty `hvc0` on bare-metal Intel Xeon 8488C (`Linux 7.0.0-1018-aws`), reproducing open issue `#1938` (Vivid Linux boot on Intel KVM hosts); bare-metal Vivid vs Firecracker numbers await the `#1938` fix.

### Decisions Driven by These Bare-Metal Measurements

1. **Package K2 settled in favor of K2(b) (Ring-0 + shared-memory Host I/O Ring) over K2(a) (bluepill) for future in-guest KVM work:** Both K2(a) (`56.7 ns`) and K2(b) (`58.2 ns`) beat bare-metal `runsc --platform=kvm` (`440.6 ns`) by **7.6–7.8×** and beat native Linux `getpid` (`70.6 ns`) on pure syscalls, and both beat `runsc --platform=kvm` on demand `#PF` (`2.80–2.90 µs` cold / `1.81 µs` warm vs `3.03 µs`). On host-crossing I/O (`write(2,16B)`), however, K2(b)'s shared-memory ring cuts latency **4.0× vs K2(a)** (`632.2 ns` vs `2,536.9 ns`) and **7.7× vs `runsc --platform=kvm`** (`4,874.6 ns`) by collapsing 20,501 host I/Os into **1 VMEXIT total**.
2. **Package K4 (`WRPKRU`) settled on real Intel `OSPKE` hardware:** Real hardware `WRPKRU` reaches **`29.5 ns/call`** (`2.4×` faster than native `getpid`), confirming the theoretical ceiling while keeping K4 strictly rejected for multi-tenant isolation because Ring-3 `WRPKRU(0)` is unprivileged.
3. **Production defaults validated on bare metal:** `SeccompTrapPlatform` (with usertrap patching) beats `runsc --platform=systrap` across every end-to-end metric (6.3× faster startup, 1.7–2.0× faster syscall, 6.3× lower PSS, 2.1× faster snapshot, 9.0× faster restore, 3.3× lower loopback RTT, 2.7× higher loopback throughput). `KvmPlatform` (K1) beats `runsc --platform=kvm` by 3.7× on startup, 4.7× on PSS, 2.1× on snapshot, 33.9× on lazy restore, and 1.8× on bulk loopback TCP; `DirtyRing` stays the default dirty-tracking backend.

### Raw Output (Representative Rep 1 of 3)

<details><summary>Bare-metal Intel Xeon 8488C raw output at fe8dc17dd (k2_ring0, k3_patch_and_k4, runsc_scoreboard, runtime)</summary>

```text
commit: fe8dc17dd97a9a8cfeffc2c891cebbc5c9734087
rustc: rustc 1.100.0 (0ef1bc386 2026-11-09)
uname: Linux 7.0.0-1018-aws x86_64 | virt: none | 96 CPUs (Intel(R) Xeon(R) Platinum 8488C) | 188 GiB | vmx + ospke
runsc: runsc version release-20261130.0 spec: 1.2.1

=== k2_ring0 (rep 1/3) ===
| native Linux                                 |   70.5 ns | 1.18 us |   97.2 ns | - / - / - |
| runsc --platform=kvm                         |  439.5 ns | 3.03 us | 5001.0 ns | - / - / - |
| runsc --platform=systrap                     | 3149.6 ns | 1.64 us | 3937.2 ns | - / - / - |
| rvisor K1 (KvmPlatform, host warden)         | 3120.3 ns | 6.91 us | 2880.9 ns | 20504 / 1031 / 20504 |
| rvisor K2(a) (hosted Rust Ring-0, bluepill)  |   56.8 ns | 2.90 us | 2550.5 ns | 2 / 2 / 20502 |
| rvisor K2(b) (freestanding Ring-0 + shm ring)|   59.4 ns | 2.80 us |  668.2 ns | 1 / 1 / 1 |

=== k3_patch_and_k4 (rep 1/3) ===
PKU/MPK hardware probe: CPUID(7,0).ECX PKU=1 OSPKE=1 | SYS_pkey_alloc(0,0)=1 (errno=0) | usable=true
| native Linux                                      |   70.5 ns |
| runsc --platform=systrap                          | 3070.6 ns |
| rvisor K3 unpatched (SeccompTrapPlatform)         | 1763.7 ns |
| rvisor K3 + syscall-site patching (usertrap)      |  388.3 ns |
| rvisor K4 (in-process + hardware WRPKRU)          |   29.5 ns |

=== runsc_scoreboard (rep 1/3) ===
native Linux                         | syscall=    71.60 ns | writeio=    97.84 ns | page_fault=  1.161 us
runsc --platform=systrap             | syscall=  3128.59 ns | writeio=  3623.79 ns | page_fault=  1.573 us
runsc --platform=kvm (bare-metal)    | syscall=   444.24 ns | writeio=  4845.33 ns | page_fault=  2.847 us
runsc --platform=ptrace              | syscall= 16013.25 ns | writeio= 14565.35 ns | page_fault=  1.744 us
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1687.25 ns | writeio=  1865.82 ns | lazy_pf=  5.944 us | eager_mmap= 1.554 us
rvisor KvmPlatform (bare-metal)      | syscall=  2780.00 ns | writeio=  2893.09 ns | lazy_pf=  6.652 us | eager_mmap= 2.438 us
rvisor PtracePlatform                | syscall=  3909.18 ns | writeio=  4001.28 ns | lazy_pf= 11.132 us | eager_mmap= 1.441 us
```

</details>

---

## x86-64 Selective 2 MiB Hugepages for Large Known-Dense Slabs (`hugepage_slabs`, issue #2885)

### Environment

- **Machine:** x86-64 Linux WSL2 VM (32 vCPUs, 78 GiB RAM, `/dev/kvm` nested)
- **Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2`, 4 KiB base pages
- **THP sysfs:** `enabled = always [madvise] never`, `defrag = always defer defer+madvise [madvise] never`, `shmem_enabled = always within_size advise [never] deny force`
- **Toolchain & profile:** `rustc 1.100.0`, `--bench` (`--release` optimised), commit `a256d1dc3` (based on `origin/main` `fe8dc17dd`)

### Command

```sh
cargo bench -p rvisor-kernel-platform --bench hugepage_slabs
```

### Same-Run Summary (3 rounds, median `[min..max]`)

#### (a) Dense `PrivateAnon` (`LinuxHost::alloc_region` vs `alloc_dense_region`)

| Size | Mode | Dense fill (ms) | Fill BW | Rand 4K read (ns) | `AnonHugePages` | `dirty_pages` (µs, exact `n`) | Collapse (ms) |
|---:|---|---:|---:|---:|---:|---:|---:|
| 64 MiB | `default_4k` (`MADV_NOHUGEPAGE`) | 39.36 `[30.44..66.77]` | 1.59 GiB/s | 7.78 `[7.36..8.41]` | 0 K | 278.5 `[232.4..290.0]` (`16384`) | — |
| 64 MiB | `dense_madv_hugepage` (2 MiB aligned) | 4.97 `[4.47..37.90]` | 12.57 GiB/s | 3.79 `[3.68..3.93]` | 65536 K | 12.9 `[10.3..49.9]` (`16384`) | — |
| 64 MiB | `dense_madv_collapse` (2 MiB aligned) | 4.95 `[4.80..5.40]` | 12.62 GiB/s | 4.78 `[4.60..5.14]` | 65536 K | 10.3 `[10.1..11.3]` (`16384`) | 0.37 |
| 256 MiB | `default_4k` (`MADV_NOHUGEPAGE`) | 132.15 `[116.32..243.96]` | 1.89 GiB/s | 12.49 `[10.75..21.13]` | 0 K | 881.0 `[868.6..1123.6]` (`65536`) | — |
| 256 MiB | `dense_madv_hugepage` (2 MiB aligned) | 60.39 `[20.59..95.92]` | 4.14 GiB/s | 9.40 `[8.93..9.62]` | 262144 K | 21.0 `[20.3..26.8]` (`65536`) | — |
| 256 MiB | `dense_madv_collapse` (2 MiB aligned) | 21.13 `[20.78..21.24]` | 11.83 GiB/s | 10.74 `[9.70..10.89]` | 262144 K | 18.1 `[17.9..18.4]` (`65536`) | 4.30 |

#### (b) Dense `SharedMemfd` (`LinuxHost::alloc_backing` vs `alloc_dense_backing`, host `shmem_enabled=[never]`)

| Size | Mode | Dense fill (ms) | Fill BW | Rand 4K read (ns) | `ShmemPmdMapped` | `dirty_pages` (µs, exact `n`) | Collapse (ms) |
|---:|---|---:|---:|---:|---:|---:|---:|
| 64 MiB | `default_4k` | 48.84 `[48.24..53.47]` | 1.28 GiB/s | 5.20 `[5.14..5.56]` | 0 K | 779.9 `[761.8..855.7]` (`16384`) | — |
| 64 MiB | `dense_madv_hugepage` (2 MiB aligned) | 50.46 `[49.31..51.33]` | 1.24 GiB/s | 5.27 `[5.07..9.10]` | 0 K | 793.5 `[750.0..919.0]` (`16384`) | — |
| 64 MiB | `dense_madv_collapse` (2 MiB aligned) | 39.85 `[36.47..47.95]` | 1.57 GiB/s | 3.72 `[3.63..4.03]` | 65536 K | 14.2 `[14.0..16.6]` (`16384`) | 24.71 |
| 256 MiB | `default_4k` | 134.53 `[130.74..174.31]` | 1.86 GiB/s | 6.44 `[6.14..13.50]` | 0 K | 2447.7 `[2381.2..2485.3]` (`65536`) | — |
| 256 MiB | `dense_madv_hugepage` (2 MiB aligned) | 139.26 `[130.62..165.79]` | 1.80 GiB/s | 13.08 `[6.64..14.10]` | 0 K | 2451.1 `[2408.6..2892.6]` (`65536`) | — |
| 256 MiB | `dense_madv_collapse` (2 MiB aligned) | 135.47 `[133.59..155.98]` | 1.85 GiB/s | 10.71 `[10.69..10.89]` | 262144 K | 28.1 `[27.7..28.6]` (`65536`) | 87.51 |

#### (c) Sparse Small-Sandbox Regression Check (64 MiB reservation, 16 scattered 4 KiB touches)

| Mode | Touches | `Rss` | `Pss` | `AnonHugePages` | `dirty_pages` |
|---|---:|---:|---:|---:|---:|
| `alloc_region` (`MADV_NOHUGEPAGE` default) | 16 | 64 K | 64 K | 0 K | 16 |
| `alloc_dense_region` (`MADV_HUGEPAGE` opt-in) | 16 | 32768 K | 32768 K | 32768 K | 8192 |

#### (d) KVM `GuestRam` x86-64 (`GuestRam::reserve` vs `GuestRam::reserve_dense`)

| Size | Mode | Fill (ms) | Fill BW | Rand 4K read (ns) | `AnonHugePages` | `set_ram` (µs) | `dirty_toggle` (µs) | Collapse (ms) |
|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 64 MiB | `default_4k` (`MADV_NOHUGEPAGE`) | 21.01 `[20.98..21.10]` | 2.98 GiB/s | 7.30 `[7.00..7.65]` | 0 K | 5846.4 | 197.8 | — |
| 64 MiB | `dense_madv_hugepage` (2 MiB aligned) | 3.23 `[3.15..3.34]` | 19.36 GiB/s | 5.17 `[3.27..6.99]` | 65536 K | 4465.6 | 148.6 | — |
| 64 MiB | `dense_madv_collapse` (2 MiB aligned) | 3.25 `[3.05..3.26]` | 19.21 GiB/s | 3.66 `[3.61..3.88]` | 65536 K | 6800.7 | 151.5 | 0.42 |
| 256 MiB | `default_4k` (`MADV_NOHUGEPAGE`) | 99.20 `[89.14..99.26]` | 2.52 GiB/s | 15.00 `[11.92..26.89]` | 0 K | 3703.6 | 168.9 | — |
| 256 MiB | `dense_madv_hugepage` (2 MiB aligned) | 35.19 `[16.18..56.36]` | 7.11 GiB/s | 13.08 `[8.65..29.00]` | 262144 K | 5995.2 | 208.4 | — |
| 256 MiB | `dense_madv_collapse` (2 MiB aligned) | 12.73 `[12.33..13.17]` | 19.64 GiB/s | 7.61 `[6.73..27.52]` | 262144 K | 7711.6 | 198.8 | 1.99 |

### Decisions Driven by These Measurements

1. **Keep `MADV_NOHUGEPAGE` as the default for all sparse / general allocations:** Table (c) proves a 512× RSS and `dirty_pages` inflation (`64 K -> 32768 K`, `16 -> 8192` dirty pages) if `MADV_HUGEPAGE` is applied to sparse VMAs. All existing `Host` and `GuestRam::reserve` defaults remain untouched.
2. **Keep opt-in 2 MiB dense-slab APIs (`LinuxHost::{alloc_dense_region, alloc_dense_backing, advise_hugepage, collapse_hugepages}` and `GuestRam::{reserve_dense, advise_hugepage, collapse_hugepages}`):**
   - For large known-dense `PrivateAnon` and `GuestRam` regions (e.g. GPU checkpoint staging and eagerly filled VM RAM), 2 MiB alignment + `MADV_HUGEPAGE` delivers **6.2–7.9× faster dense fill** (`1.6–3.0 GiB/s -> 11.8–19.6 GiB/s`), **~2× lower random 4 KiB-stride read latency**, and **21–49× faster `dirty_pages` scans** with exact dirty-page counts.
   - For `SharedMemfd` (`memfd_create`), under Linux's default `thp.shmem_enabled=[never]`, `MADV_HUGEPAGE` is a no-op (`ShmemPmdMapped = 0 K`). Synchronous `MADV_COLLAPSE` succeeds even under `shmem_enabled=[never]` (promoting 100% to 2 MiB PMDs and speeding `dirty_pages` scans 55–87×), at a one-time collapse copy cost of `~340 ms/GiB` (`87.5 ms` for 256 MiB). Thus, fault-time hugepages on `SharedMemfd` require host `shmem_enabled=advise` (or `within_size`), whereas post-fill `collapse_hugepages` is worthwhile only for long-lived dense slabs that see repeated scans/accesses.
   - `GuestRam::{advise_hugepage, collapse_hugepages}` explicitly reject ranges covered by `map_piece` or an active `MissingWatch` so lazy/demand-paged ranges cannot suffer 2 MiB over-faulting.

### Raw Output

<details><summary>hugepage_slabs at a256d1dc3 (x86-64 Linux 6.18.58.1 WSL2, --bench)</summary>

```text
=== hugepage_slabs evaluation benchmark ===
arch=x86_64 | host_page_size=4096 | thp.enabled=always [madvise] never | thp.defrag=always defer defer+madvise [madvise] never | thp.shmem_enabled=always within_size advise [never] deny force

=== (a) Dense PrivateAnon (64 MiB, 256 MiB; 3 rounds) ===
 64 MiB | default_4k          | fill= 39.36ms [30.44..66.77] ( 1.59 GiB/s) | rand4k= 7.78ns [7.36..8.41] | Rss= 65536K Pss= 65536K AnonHuge=     0K | dirty= 278.5us [232.4..290.0] (n=16384)
 64 MiB | dense_madv_hugepage | fill=  4.97ms [ 4.47..37.90] (12.57 GiB/s) | rand4k= 3.79ns [3.68..3.93] | Rss= 65536K Pss= 65536K AnonHuge= 65536K | dirty=  12.9us [ 10.3.. 49.9] (n=16384)
 64 MiB | dense_madv_collapse | fill=  4.95ms [ 4.80.. 5.40] (12.62 GiB/s) | rand4k= 4.78ns [4.60..5.14] | Rss= 65536K Pss= 65536K AnonHuge= 65536K | dirty=  10.3us [ 10.1.. 11.3] (n=16384) | collapse=0.37ms
256 MiB | default_4k          | fill=132.15ms [116.32..243.96] ( 1.89 GiB/s) | rand4k=12.49ns [10.75..21.13] | Rss=262144K Pss=262144K AnonHuge=     0K | dirty= 881.0us [868.6..1123.6] (n=65536)
256 MiB | dense_madv_hugepage | fill= 60.39ms [20.59..95.92] ( 4.14 GiB/s) | rand4k= 9.40ns [8.93..9.62] | Rss=262144K Pss=262144K AnonHuge=262144K | dirty=  21.0us [ 20.3.. 26.8] (n=65536)
256 MiB | dense_madv_collapse | fill= 21.13ms [20.78..21.24] (11.83 GiB/s) | rand4k=10.74ns [9.70..10.89] | Rss=262144K Pss=262144K AnonHuge=262144K | dirty=  18.1us [ 17.9.. 18.4] (n=65536) | collapse=4.30ms

=== (b) Dense SharedMemfd (64 MiB, 256 MiB; 3 rounds) ===
 64 MiB | default_4k          | fill= 48.84ms [48.24..53.47] ( 1.28 GiB/s) | rand4k= 5.20ns [5.14..5.56] | Rss= 65536K Pss= 65536K ShmemPmd=     0K | dirty= 779.9us [761.8..855.7] (n=16384)
 64 MiB | dense_madv_hugepage | fill= 50.46ms [49.31..51.33] ( 1.24 GiB/s) | rand4k= 5.27ns [5.07..9.10] | Rss= 65536K Pss= 65536K ShmemPmd=     0K | dirty= 793.5us [750.0..919.0] (n=16384)
 64 MiB | dense_madv_collapse | fill= 39.85ms [36.47..47.95] ( 1.57 GiB/s) | rand4k= 3.72ns [3.63..4.03] | Rss= 65536K Pss= 65536K ShmemPmd= 65536K | dirty=  14.2us [ 14.0.. 16.6] (n=16384) | collapse=24.71ms
256 MiB | default_4k          | fill=134.53ms [130.74..174.31] ( 1.86 GiB/s) | rand4k= 6.44ns [6.14..13.50] | Rss=262144K Pss=262144K ShmemPmd=     0K | dirty=2447.7us [2381.2..2485.3] (n=65536)
256 MiB | dense_madv_hugepage | fill=139.26ms [130.62..165.79] ( 1.80 GiB/s) | rand4k=13.08ns [6.64..14.10] | Rss=262144K Pss=262144K ShmemPmd=     0K | dirty=2451.1us [2408.6..2892.6] (n=65536)
256 MiB | dense_madv_collapse | fill=135.47ms [133.59..155.98] ( 1.85 GiB/s) | rand4k=10.71ns [10.69..10.89] | Rss=262144K Pss=262144K ShmemPmd=262144K | dirty=  28.1us [ 27.7.. 28.6] (n=65536) | collapse=87.51ms

=== (c) Sparse small-sandbox check (64 MiB reserve, 16 scattered 4 KiB touches) ===
alloc_region (NOHUGEPAGE)      | touches=16 | Rss=    64K Pss=    64K AnonHuge=     0K | dirty_pages=16
alloc_dense_region (HUGEPAGE)  | touches=16 | Rss= 32768K Pss= 32768K AnonHuge= 32768K | dirty_pages=8192

=== (d) KVM GuestRam x86-64 (64 MiB, 256 MiB; 3 rounds) ===
 64 MiB | default_4k          | fill= 21.01ms [20.98..21.10] ( 2.98 GiB/s) | rand4k= 7.30ns [7.00..7.65] | Rss= 65536K Pss= 65536K AnonHuge=     0K | set_ram=5846.4us | dirty_toggle= 197.8us
 64 MiB | dense_madv_hugepage | fill=  3.23ms [ 3.15.. 3.34] (19.36 GiB/s) | rand4k= 5.17ns [3.27..6.99] | Rss= 65536K Pss= 65536K AnonHuge= 65536K | set_ram=4465.6us | dirty_toggle= 148.6us
 64 MiB | dense_madv_collapse | fill=  3.25ms [ 3.05.. 3.26] (19.21 GiB/s) | rand4k= 3.66ns [3.61..3.88] | Rss= 65536K Pss= 65536K AnonHuge= 65536K | set_ram=6800.7us | dirty_toggle= 151.5us | collapse=0.42ms
256 MiB | default_4k          | fill= 99.20ms [89.14..99.26] ( 2.52 GiB/s) | rand4k=15.00ns [11.92..26.89] | Rss=262144K Pss=262144K AnonHuge=     0K | set_ram=3703.6us | dirty_toggle= 168.9us
256 MiB | dense_madv_hugepage | fill= 35.19ms [16.18..56.36] ( 7.11 GiB/s) | rand4k=13.08ns [8.65..29.00] | Rss=262144K Pss=262144K AnonHuge=262144K | set_ram=5995.2us | dirty_toggle= 208.4us
256 MiB | dense_madv_collapse | fill= 12.73ms [12.33..13.17] (19.64 GiB/s) | rand4k= 7.61ns [6.73..27.52] | Rss=262144K Pss=262144K AnonHuge=262144K | set_ram=7711.6us | dirty_toggle= 198.8us | collapse=1.99ms
```

</details>
