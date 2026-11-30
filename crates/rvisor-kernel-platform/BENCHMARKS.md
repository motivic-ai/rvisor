# `rvisor-kernel-platform` Benchmarks

Recorded per Issue #51 and root `AGENTS.md` to document reproducible latency/throughput measurements and the implementation decisions they drove for `LinuxHost`, the arm64 Linux `PtracePlatform` (Package R3), the arm64 Linux `SeccompTrapPlatform` (Package K3), the arm64 three-column guest scoreboard (in Docker, and on native arm64 Linux with `runsc`) and dirty-page scans, and the arm64 and x86-64 vDSOs (Package K5). The x86-64 sections start at "Linux Dirty-Page Scanning".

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
native Linux SYS_getpid              | mean=   0.138 us (138.2 ns/call, n=100000)
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.88 us | p50=    0.88 us | p95=    0.92 us | p99=    1.12 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.23 us | p50=    3.12 us | p95=    3.25 us | p99=    4.42 us
SeccompTrapPlatform (spin_ns=50us)   | map p50=   1.75 us (mean    3.92) | protect p50=   1.33 us (mean    1.37) | unmap p50=   1.50 us (mean    1.70)
=== reply trap_cost round 3 loadavg 2.66 2.94 3.54 1/321 2523
native Linux SYS_getpid              | mean=   0.136 us (136.2 ns/call, n=100000)
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.86 us | p50=    0.83 us | p95=    1.04 us | p99=    1.12 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.45 us | p50=    2.38 us | p95=    2.71 us | p99=    3.21 us
SeccompTrapPlatform (spin_ns=50us)   | map p50=   1.04 us (mean    1.10) | protect p50=   0.67 us (mean    0.67) | unmap p50=   0.79 us (mean    0.88)
=== base systrap_smp round 3 loadavg 2.66 2.94 3.54 1/321 2556
| spin_ns=50us | 1 | same space | 810 (805-830) | 1.235 (1.204-1.242) |
| spin_ns=50us | 1 | separate spaces | 814 (803-828) | 1.228 (1.208-1.246) |
| spin_ns=50us | 2 | same space | 957 (948-971) | 2.085 (2.045-2.101) |
| spin_ns=50us | 2 | separate spaces | 898 (890-912) | 2.226 (2.187-2.245) |
| spin_ns=50us | 4 | same space | 1672 (1583-1781) | 2.220 (2.122-2.282) |
| spin_ns=50us | 4 | separate spaces | 1505 (1457-1548) | 2.488 (2.408-2.531) |
| spin_ns=50us | 8 | same space | 3382 (2754-3945) | 2.015 (1.796-2.394) |
| spin_ns=50us | 8 | separate spaces | 2658 (2544-3570) | 2.060 (1.796-2.355) |
=== cache systrap_smp round 3 loadavg 3.19 3.03 3.54 1/321 2931
| spin_ns=50us | 1 | same space | 856 (811-874) | 1.168 (1.145-1.233) |
| spin_ns=50us | 1 | separate spaces | 852 (818-869) | 1.174 (1.151-1.222) |
| spin_ns=50us | 2 | same space | 995 (954-1288) | 1.989 (1.547-2.092) |
| spin_ns=50us | 2 | separate spaces | 928 (896-931) | 2.149 (2.100-2.229) |
| spin_ns=50us | 4 | same space | 1750 (1659-1971) | 2.139 (1.945-2.191) |
| spin_ns=50us | 4 | separate spaces | 1555 (1474-1692) | 2.427 (2.219-2.521) |
| spin_ns=50us | 8 | same space | 3498 (2912-4979) | 1.814 (1.276-2.033) |
| spin_ns=50us | 8 | separate spaces | 2955 (2555-3661) | 2.275 (1.713-2.401) |
=== reply systrap_smp round 3 loadavg 2.64 2.92 3.49 2/322 3306
| spin_ns=50us | 1 | same space | 816 (811-827) | 1.225 (1.210-1.233) |
| spin_ns=50us | 1 | separate spaces | 817 (808-865) | 1.224 (1.156-1.238) |
| spin_ns=50us | 2 | same space | 939 (927-958) | 2.126 (2.082-2.156) |
| spin_ns=50us | 2 | separate spaces | 928 (917-953) | 2.138 (2.084-2.174) |
| spin_ns=50us | 4 | same space | 1668 (1625-1748) | 2.229 (2.190-2.292) |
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
memcpy 64KiB      glibc        0.014 ns/B   (one routine, chosen by glibc)
=== run 1: /work/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         2.26 ns/op     3.95 ns/op
crc32c 64KiB      table        1.083 ns/B     8.217 ns/B   same
sha256 64KiB      c            0.585 ns/B    10.165 ns/B   same
memcpy 64KiB      glibc        0.017 ns/B   (one routine, chosen by glibc)
=== run 1: /work/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfb3f7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.16 ns/op     4.75 ns/op
crc32c 64KiB      crc32cx      0.124 ns/B     2.685 ns/B   same
sha256 64KiB      sha256h      0.521 ns/B     9.023 ns/B   same
memcpy 64KiB      glibc        0.018 ns/B   (one routine, chosen by glibc)
=== run 2: native ===
auxv AT_HWCAP=0xefb3ffff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.22 ns/op     4.25 ns/op
crc32c 64KiB      crc32cx      0.112 ns/B     2.759 ns/B   same
sha256 64KiB      sha256h      0.535 ns/B     7.683 ns/B   same
memcpy 64KiB      glibc        0.014 ns/B   (one routine, chosen by glibc)
=== run 2: /work/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         2.39 ns/op     4.59 ns/op
crc32c 64KiB      table        0.117 ns/B     2.597 ns/B   same
sha256 64KiB      c            0.572 ns/B     7.353 ns/B   same
memcpy 64KiB      glibc        0.019 ns/B   (one routine, chosen by glibc)
=== run 2: /work/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfb3f7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.34 ns/op     4.56 ns/op
crc32c 64KiB      crc32cx      0.111 ns/B     2.795 ns/B   same
sha256 64KiB      sha256h      0.513 ns/B     7.268 ns/B   same
memcpy 64KiB      glibc        0.017 ns/B   (one routine, chosen by glibc)
=== run 3: native ===
auxv AT_HWCAP=0xefb3ffff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.25 ns/op     4.85 ns/op
crc32c 64KiB      crc32cx      0.123 ns/B     4.409 ns/B   same
sha256 64KiB      sha256h      0.706 ns/B     7.081 ns/B   same
memcpy 64KiB      glibc        0.014 ns/B   (one routine, chosen by glibc)
=== run 3: /work/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         2.43 ns/op     5.20 ns/op
crc32c 64KiB      table        0.163 ns/B     3.022 ns/B   same
sha256 64KiB      c            0.532 ns/B     7.095 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)
=== run 3: /work/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfb3f7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.38 ns/op     4.43 ns/op
crc32c 64KiB      crc32cx      0.116 ns/B     2.576 ns/B   same
sha256 64KiB      sha256h      0.475 ns/B     7.061 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)
=== run 4: native ===
auxv AT_HWCAP=0xefb3ffff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.19 ns/op     4.51 ns/op
crc32c 64KiB      crc32cx      0.116 ns/B     2.595 ns/B   same
sha256 64KiB      sha256h      0.480 ns/B     8.007 ns/B   same
memcpy 64KiB      glibc        0.018 ns/B   (one routine, chosen by glibc)
=== run 4: /work/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         2.32 ns/op     4.10 ns/op
crc32c 64KiB      table        0.122 ns/B     2.589 ns/B   same
sha256 64KiB      c            0.431 ns/B     7.180 ns/B   same
memcpy 64KiB      glibc        0.015 ns/B   (one routine, chosen by glibc)
=== run 4: /work/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfb3f7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.17 ns/op     4.34 ns/op
crc32c 64KiB      crc32cx      0.116 ns/B     2.649 ns/B   same
sha256 64KiB      sha256h      0.551 ns/B     7.633 ns/B   same
memcpy 64KiB      glibc        0.019 ns/B   (one routine, chosen by glibc)
=== run 5: native ===
auxv AT_HWCAP=0xefb3ffff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.32 ns/op     5.31 ns/op
crc32c 64KiB      crc32cx      0.146 ns/B     2.917 ns/B   same
sha256 64KiB      sha256h      0.590 ns/B     7.591 ns/B   same
memcpy 64KiB      glibc        0.024 ns/B   (one routine, chosen by glibc)
=== run 5: /work/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         2.39 ns/op     5.41 ns/op
crc32c 64KiB      table        0.140 ns/B     3.037 ns/B   same
sha256 64KiB      c            0.591 ns/B     9.572 ns/B   same
memcpy 64KiB      glibc        0.023 ns/B   (one routine, chosen by glibc)
=== run 5: /work/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfb3f7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           2.36 ns/op     5.15 ns/op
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
PtracePlatform (fault+map+resume)    | mean=  110.06 us | p50=  101.83 us | p95=  150.75 us | p99=  310.62 us
SeccompTrapPlatform (spin_ns=0)      | mean=   59.68 us | p50=   65.17 us | p95=   79.04 us | p99=   90.92 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.57 us | p50=    3.46 us | p95=    3.67 us | p99=    5.50 us
PtracePlatform                       | map p50=  41.42 us (mean   44.34) | protect p50=  39.46 us (mean   43.04) | unmap p50=  39.75 us (mean   43.14)
SeccompTrapPlatform (spin_ns=0)      | map p50=  19.08 us (mean   25.06) | protect p50=  16.25 us (mean   21.31) | unmap p50=  16.38 us (mean   21.75)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.12 us (mean    2.45) | protect p50=   0.42 us (mean    0.42) | unmap p50=   0.54 us (mean    0.72)
=== RUN 1 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.142 us (142.4 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   67.98 us | p50=   62.29 us | p95=   98.12 us | p99=  139.04 us
SeccompTrapPlatform (spin_ns=0)      | mean=   23.52 us | p50=   26.29 us | p95=   35.08 us | p99=   43.50 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.93 us | p50=    0.92 us | p95=    1.00 us | p99=    1.21 us
PtracePlatform (fault+map+resume)    | mean=  105.66 us | p50=  101.79 us | p95=  137.62 us | p99=  195.62 us
SeccompTrapPlatform (spin_ns=0)      | mean=   54.94 us | p50=   52.21 us | p95=   74.75 us | p99=   84.83 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    5.04 us | p50=    3.71 us | p95=    5.62 us | p99=   36.88 us
PtracePlatform                       | map p50=  46.54 us (mean   47.55) | protect p50=  45.04 us (mean   45.71) | unmap p50=  45.96 us (mean   46.82)
SeccompTrapPlatform (spin_ns=0)      | map p50=  36.92 us (mean   36.11) | protect p50=  31.67 us (mean   31.81) | unmap p50=  33.00 us (mean   32.14)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.21 us (mean    2.42) | protect p50=   0.42 us (mean    0.46) | unmap p50=   0.54 us (mean    0.67)
=== RUN 2 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.141 us (141.1 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   70.26 us | p50=   77.54 us | p95=   92.12 us | p99=  105.21 us
SeccompTrapPlatform (spin_ns=0)      | mean=   27.09 us | p50=   27.50 us | p95=   35.12 us | p99=   41.50 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.88 us | p50=    0.88 us | p95=    0.96 us | p99=    1.12 us
PtracePlatform (fault+map+resume)    | mean=  100.07 us | p50=  100.75 us | p95=  123.75 us | p99=  132.58 us
SeccompTrapPlatform (spin_ns=0)      | mean=   61.42 us | p50=   66.71 us | p95=   76.08 us | p99=   81.08 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.61 us | p50=    3.50 us | p95=    4.33 us | p99=    4.92 us
PtracePlatform                       | map p50=  58.29 us (mean   54.99) | protect p50=  56.54 us (mean   53.27) | unmap p50=  57.58 us (mean   54.04)
SeccompTrapPlatform (spin_ns=0)      | map p50=  36.08 us (mean   32.49) | protect p50=  30.50 us (mean   28.33) | unmap p50=  31.38 us (mean   28.98)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.12 us (mean    2.27) | protect p50=   0.38 us (mean    0.40) | unmap p50=   0.54 us (mean    0.54)
=== RUN 2 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.139 us (139.3 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   67.32 us | p50=   62.50 us | p95=   92.54 us | p99=  105.04 us
SeccompTrapPlatform (spin_ns=0)      | mean=   22.26 us | p50=   17.29 us | p95=   34.62 us | p99=   40.00 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.94 us | p50=    0.92 us | p95=    1.00 us | p99=    1.17 us
PtracePlatform (fault+map+resume)    | mean=   94.77 us | p50=   89.50 us | p95=  132.12 us | p99=  196.79 us
SeccompTrapPlatform (spin_ns=0)      | mean=   58.95 us | p50=   65.46 us | p95=   77.25 us | p99=   87.04 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    7.82 us | p50=    3.92 us | p95=   16.75 us | p99=  123.38 us
PtracePlatform                       | map p50=  40.08 us (mean   43.69) | protect p50=  39.92 us (mean   42.53) | unmap p50=  39.46 us (mean   43.43)
SeccompTrapPlatform (spin_ns=0)      | map p50=  31.17 us (mean   28.67) | protect p50=  27.83 us (mean   24.95) | unmap p50=  28.92 us (mean   25.58)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.17 us (mean    2.50) | protect p50=   0.42 us (mean    0.44) | unmap p50=   0.58 us (mean    0.59)
=== RUN 3 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.140 us (139.9 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   64.84 us | p50=   54.29 us | p95=   91.83 us | p99=  136.33 us
SeccompTrapPlatform (spin_ns=0)      | mean=   26.83 us | p50=   27.54 us | p95=   37.21 us | p99=   43.46 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.91 us | p50=    0.83 us | p95=    1.08 us | p99=    2.25 us
PtracePlatform (fault+map+resume)    | mean=  101.23 us | p50=  101.04 us | p95=  138.50 us | p99=  154.62 us
SeccompTrapPlatform (spin_ns=0)      | mean=   54.18 us | p50=   49.08 us | p95=   74.00 us | p99=   80.00 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.61 us | p50=    3.54 us | p95=    3.79 us | p99=    4.71 us
PtracePlatform                       | map p50=  34.79 us (mean   36.92) | protect p50=  33.96 us (mean   36.02) | unmap p50=  34.21 us (mean   36.16)
SeccompTrapPlatform (spin_ns=0)      | map p50=  18.42 us (mean   22.46) | protect p50=  16.00 us (mean   19.29) | unmap p50=  16.21 us (mean   19.62)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.12 us (mean    2.27) | protect p50=   0.42 us (mean    0.41) | unmap p50=   0.54 us (mean    0.63)
=== RUN 3 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.141 us (141.3 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   63.97 us | p50=   56.38 us | p95=   88.08 us | p99=   97.33 us
SeccompTrapPlatform (spin_ns=0)      | mean=   23.18 us | p50=   26.42 us | p95=   34.46 us | p99=   38.08 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.91 us | p50=    0.88 us | p95=    1.08 us | p99=    1.21 us
PtracePlatform (fault+map+resume)    | mean=  104.34 us | p50=  101.92 us | p95=  127.21 us | p99=  140.54 us
SeccompTrapPlatform (spin_ns=0)      | mean=   66.17 us | p50=   68.62 us | p95=   75.54 us | p99=   79.46 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.61 us | p50=    3.50 us | p95=    4.33 us | p99=    4.79 us
PtracePlatform                       | map p50=  48.75 us (mean   50.63) | protect p50=  46.46 us (mean   47.79) | unmap p50=  47.33 us (mean   48.70)
SeccompTrapPlatform (spin_ns=0)      | map p50=  32.79 us (mean   28.10) | protect p50=  29.12 us (mean   24.14) | unmap p50=  29.79 us (mean   24.72)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.12 us (mean    2.37) | protect p50=   0.42 us (mean    0.43) | unmap p50=   0.54 us (mean    0.55)
=== RUN 4 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.138 us (137.9 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   77.43 us | p50=   78.46 us | p95=   93.79 us | p99=  108.42 us
SeccompTrapPlatform (spin_ns=0)      | mean=   26.14 us | p50=   27.33 us | p95=   34.88 us | p99=   41.00 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.87 us | p50=    0.83 us | p95=    1.04 us | p99=    1.17 us
PtracePlatform (fault+map+resume)    | mean=  105.72 us | p50=  102.67 us | p95=  123.83 us | p99=  135.12 us
SeccompTrapPlatform (spin_ns=0)      | mean=   68.04 us | p50=   69.04 us | p95=   76.21 us | p99=   80.96 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.49 us | p50=    3.42 us | p95=    3.62 us | p99=    4.79 us
PtracePlatform                       | map p50=  48.92 us (mean   50.24) | protect p50=  46.88 us (mean   47.96) | unmap p50=  47.92 us (mean   48.79)
SeccompTrapPlatform (spin_ns=0)      | map p50=  36.33 us (mean   36.04) | protect p50=  30.33 us (mean   30.70) | unmap p50=  31.67 us (mean   31.77)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.08 us (mean    2.23) | protect p50=   0.42 us (mean    0.41) | unmap p50=   0.54 us (mean    0.54)
=== RUN 4 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.138 us (138.4 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   75.63 us | p50=   78.08 us | p95=   90.54 us | p99=   99.54 us
SeccompTrapPlatform (spin_ns=0)      | mean=   27.81 us | p50=   27.42 us | p95=   33.04 us | p99=   39.42 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.91 us | p50=    0.88 us | p95=    1.08 us | p99=    1.21 us
PtracePlatform (fault+map+resume)    | mean=  103.72 us | p50=  101.54 us | p95=  124.71 us | p99=  135.71 us
SeccompTrapPlatform (spin_ns=0)      | mean=   66.68 us | p50=   66.17 us | p95=   72.83 us | p99=   77.50 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.64 us | p50=    3.58 us | p95=    3.79 us | p99=    5.00 us
PtracePlatform                       | map p50=  47.92 us (mean   49.24) | protect p50=  46.17 us (mean   47.46) | unmap p50=  47.29 us (mean   48.03)
SeccompTrapPlatform (spin_ns=0)      | map p50=  35.71 us (mean   35.29) | protect p50=  30.21 us (mean   30.41) | unmap p50=  30.83 us (mean   31.14)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.12 us (mean    2.35) | protect p50=   0.42 us (mean    0.44) | unmap p50=   0.54 us (mean    0.64)
=== RUN 5 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.135 us (135.2 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   80.11 us | p50=   78.38 us | p95=   91.67 us | p99=   99.96 us
SeccompTrapPlatform (spin_ns=0)      | mean=   27.07 us | p50=   27.25 us | p95=   33.62 us | p99=   40.46 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.88 us | p50=    0.88 us | p95=    1.08 us | p99=    1.17 us
PtracePlatform (fault+map+resume)    | mean=  105.50 us | p50=  101.08 us | p95=  137.42 us | p99=  187.88 us
SeccompTrapPlatform (spin_ns=0)      | mean=   65.33 us | p50=   67.83 us | p95=   78.12 us | p99=   88.12 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.78 us | p50=    3.46 us | p95=    4.50 us | p99=    6.25 us
PtracePlatform                       | map p50=  43.29 us (mean   48.50) | protect p50=  40.96 us (mean   49.72) | unmap p50=  42.33 us (mean   48.67)
SeccompTrapPlatform (spin_ns=0)      | map p50=  29.00 us (mean   27.62) | protect p50=  26.00 us (mean   24.10) | unmap p50=  24.88 us (mean   24.69)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.17 us (mean    2.59) | protect p50=   0.42 us (mean    0.45) | unmap p50=   0.54 us (mean    0.59)
=== RUN 5 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.144 us (144.0 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   80.32 us | p50=   78.92 us | p95=   92.96 us | p99=  100.96 us
SeccompTrapPlatform (spin_ns=0)      | mean=   20.73 us | p50=   16.83 us | p95=   31.33 us | p99=   37.79 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.95 us | p50=    0.92 us | p95=    1.17 us | p99=    1.25 us
PtracePlatform (fault+map+resume)    | mean=  104.89 us | p50=  101.92 us | p95=  127.08 us | p99=  139.88 us
SeccompTrapPlatform (spin_ns=0)      | mean=   65.54 us | p50=   67.71 us | p95=   74.29 us | p99=   80.25 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.68 us | p50=    3.62 us | p95=    4.12 us | p99=    4.96 us
PtracePlatform                       | map p50=  47.17 us (mean   48.67) | protect p50=  45.46 us (mean   46.44) | unmap p50=  45.88 us (mean   46.57)
SeccompTrapPlatform (spin_ns=0)      | map p50=  36.54 us (mean   36.32) | protect p50=  30.92 us (mean   31.42) | unmap p50=  31.96 us (mean   32.12)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.12 us (mean    2.24) | protect p50=   0.42 us (mean    0.45) | unmap p50=   0.54 us (mean    0.56)
# keys-off first
=== RUN 1 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.191 us (191.0 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   93.30 us | p50=   80.88 us | p95=  180.17 us | p99=  325.71 us
SeccompTrapPlatform (spin_ns=0)      | mean=   29.09 us | p50=   22.79 us | p95=   47.50 us | p99=  105.58 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    1.09 us | p50=    0.92 us | p95=    1.17 us | p99=    1.62 us
PtracePlatform (fault+map+resume)    | mean=  201.86 us | p50=  114.38 us | p95=  536.75 us | p99= 2245.79 us
SeccompTrapPlatform (spin_ns=0)      | mean=  121.33 us | p50=   66.17 us | p95=  281.92 us | p99=  949.75 us
SeccompTrapPlatform (spin_ns=50us)   | mean=   14.55 us | p50=    3.96 us | p95=   19.46 us | p99=  220.67 us
PtracePlatform                       | map p50=  69.71 us (mean   75.45) | protect p50=  67.33 us (mean   72.13) | unmap p50=  69.33 us (mean   75.86)
SeccompTrapPlatform (spin_ns=0)      | map p50=  29.75 us (mean   34.83) | protect p50=  24.79 us (mean   28.56) | unmap p50=  25.96 us (mean   29.23)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.25 us (mean    2.96) | protect p50=   0.42 us (mean    0.45) | unmap p50=   0.58 us (mean    0.81)
=== RUN 1 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.154 us (154.3 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=  113.43 us | p50=   76.71 us | p95=  270.42 us | p99=  699.17 us
SeccompTrapPlatform (spin_ns=0)      | mean=   42.77 us | p50=   28.62 us | p95=   88.96 us | p99=  267.00 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.92 us | p50=    0.88 us | p95=    1.08 us | p99=    1.25 us
PtracePlatform (fault+map+resume)    | mean=  147.00 us | p50=  131.46 us | p95=  218.38 us | p99=  467.79 us
SeccompTrapPlatform (spin_ns=0)      | mean=   72.95 us | p50=   67.79 us | p95=  142.71 us | p99=  217.08 us
SeccompTrapPlatform (spin_ns=50us)   | mean=   15.80 us | p50=    5.88 us | p95=   63.46 us | p99=  249.12 us
PtracePlatform                       | map p50=  55.25 us (mean   68.57) | protect p50=  54.12 us (mean   65.50) | unmap p50=  54.12 us (mean   66.68)
SeccompTrapPlatform (spin_ns=0)      | map p50=  21.29 us (mean   31.45) | protect p50=  16.92 us (mean   26.51) | unmap p50=  17.33 us (mean   26.25)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.29 us (mean    5.98) | protect p50=   0.42 us (mean    1.35) | unmap p50=   0.58 us (mean    1.19)
=== RUN 2 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.159 us (158.6 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   95.55 us | p50=   82.50 us | p95=  198.83 us | p99=  321.54 us
SeccompTrapPlatform (spin_ns=0)      | mean=   55.68 us | p50=   34.96 us | p95=  118.21 us | p99=  402.50 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    1.30 us | p50=    0.92 us | p95=    2.17 us | p99=    6.29 us
PtracePlatform (fault+map+resume)    | mean=  180.84 us | p50=  141.71 us | p95=  328.75 us | p99=  703.12 us
SeccompTrapPlatform (spin_ns=0)      | mean=   68.27 us | p50=   69.21 us | p95=   92.62 us | p99=  148.92 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    5.13 us | p50=    3.71 us | p95=    8.79 us | p99=   22.12 us
PtracePlatform                       | map p50=  37.50 us (mean   55.08) | protect p50=  35.96 us (mean   54.90) | unmap p50=  36.50 us (mean   55.43)
SeccompTrapPlatform (spin_ns=0)      | map p50=  56.96 us (mean   91.85) | protect p50=  46.88 us (mean   69.38) | unmap p50=  48.25 us (mean   80.08)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   4.38 us (mean    6.93) | protect p50=   0.67 us (mean    1.92) | unmap p50=   0.88 us (mean    2.10)
=== RUN 2 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.154 us (153.8 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   92.95 us | p50=   80.46 us | p95=  182.08 us | p99=  354.71 us
SeccompTrapPlatform (spin_ns=0)      | mean=   28.60 us | p50=   27.96 us | p95=   39.62 us | p99=   63.67 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.93 us | p50=    0.88 us | p95=    1.08 us | p99=    1.25 us
PtracePlatform (fault+map+resume)    | mean=  102.68 us | p50=   95.88 us | p95=  132.58 us | p99=  171.75 us
SeccompTrapPlatform (spin_ns=0)      | mean=   61.90 us | p50=   64.08 us | p95=   76.96 us | p99=   94.79 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    4.51 us | p50=    3.46 us | p95=    4.62 us | p99=   23.46 us
PtracePlatform                       | map p50=  49.00 us (mean   57.07) | protect p50=  46.88 us (mean   57.43) | unmap p50=  47.12 us (mean   59.38)
SeccompTrapPlatform (spin_ns=0)      | map p50=  17.92 us (mean   22.71) | protect p50=  15.50 us (mean   19.79) | unmap p50=  15.75 us (mean   19.86)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.12 us (mean    2.23) | protect p50=   0.42 us (mean    0.41) | unmap p50=   0.54 us (mean    0.61)
=== RUN 3 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.141 us (141.3 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   76.74 us | p50=   77.67 us | p95=   92.21 us | p99=  103.92 us
SeccompTrapPlatform (spin_ns=0)      | mean=   29.31 us | p50=   27.83 us | p95=   38.21 us | p99=   48.54 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.90 us | p50=    0.88 us | p95=    1.04 us | p99=    1.17 us
PtracePlatform (fault+map+resume)    | mean=  102.34 us | p50=   97.58 us | p95=  125.79 us | p99=  157.04 us
SeccompTrapPlatform (spin_ns=0)      | mean=   70.39 us | p50=   68.75 us | p95=  104.67 us | p99=  190.88 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    5.59 us | p50=    3.67 us | p95=   11.83 us | p99=   34.38 us
PtracePlatform                       | map p50=  57.67 us (mean   64.28) | protect p50=  53.75 us (mean   61.17) | unmap p50=  55.12 us (mean   68.80)
SeccompTrapPlatform (spin_ns=0)      | map p50=  36.88 us (mean   36.46) | protect p50=  32.21 us (mean   32.01) | unmap p50=  33.71 us (mean   33.37)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.33 us (mean    3.90) | protect p50=   0.46 us (mean    0.61) | unmap p50=   0.58 us (mean    0.98)
=== RUN 3 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.146 us (146.4 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   70.95 us | p50=   76.54 us | p95=   95.75 us | p99=  153.96 us
SeccompTrapPlatform (spin_ns=0)      | mean=   26.79 us | p50=   27.33 us | p95=   33.04 us | p99=   39.71 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.91 us | p50=    0.88 us | p95=    1.08 us | p99=    1.96 us
PtracePlatform (fault+map+resume)    | mean=  105.08 us | p50=  100.67 us | p95=  134.04 us | p99=  225.83 us
SeccompTrapPlatform (spin_ns=0)      | mean=   67.74 us | p50=   67.33 us | p95=   74.75 us | p99=   82.75 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.48 us | p50=    3.42 us | p95=    3.58 us | p99=    4.83 us
PtracePlatform                       | map p50=  47.54 us (mean   48.68) | protect p50=  45.62 us (mean   46.52) | unmap p50=  46.79 us (mean   47.55)
SeccompTrapPlatform (spin_ns=0)      | map p50=  36.54 us (mean   35.68) | protect p50=  31.04 us (mean   31.10) | unmap p50=  32.42 us (mean   32.00)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.12 us (mean    2.30) | protect p50=   0.42 us (mean    0.41) | unmap p50=   0.54 us (mean    0.58)
=== RUN 4 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.141 us (140.9 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   82.34 us | p50=   78.54 us | p95=  100.79 us | p99=  124.21 us
SeccompTrapPlatform (spin_ns=0)      | mean=   28.38 us | p50=   27.83 us | p95=   35.29 us | p99=   42.62 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.92 us | p50=    0.92 us | p95=    0.96 us | p99=    1.21 us
PtracePlatform (fault+map+resume)    | mean=  100.50 us | p50=   97.25 us | p95=  126.00 us | p99=  162.17 us
SeccompTrapPlatform (spin_ns=0)      | mean=   64.09 us | p50=   68.04 us | p95=   76.71 us | p99=   97.79 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    4.08 us | p50=    3.58 us | p95=    4.42 us | p99=   14.79 us
PtracePlatform                       | map p50=  47.25 us (mean   49.23) | protect p50=  45.83 us (mean   47.66) | unmap p50=  46.42 us (mean   47.95)
SeccompTrapPlatform (spin_ns=0)      | map p50=  37.75 us (mean   36.96) | protect p50=  33.62 us (mean   32.60) | unmap p50=  34.38 us (mean   33.46)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.21 us (mean    2.55) | protect p50=   0.42 us (mean    0.43) | unmap p50=   0.54 us (mean    0.58)
=== RUN 4 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.140 us (139.9 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   80.29 us | p50=   78.25 us | p95=  109.46 us | p99=  163.08 us
SeccompTrapPlatform (spin_ns=0)      | mean=   24.74 us | p50=   21.46 us | p95=   44.75 us | p99=   80.83 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    1.00 us | p50=    0.88 us | p95=    1.12 us | p99=    2.04 us
PtracePlatform (fault+map+resume)    | mean=  101.60 us | p50=   97.21 us | p95=  133.04 us | p99=  202.58 us
SeccompTrapPlatform (spin_ns=0)      | mean=   66.44 us | p50=   69.42 us | p95=   79.58 us | p99=  105.17 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.57 us | p50=    3.46 us | p95=    4.33 us | p99=    4.92 us
PtracePlatform                       | map p50=  46.96 us (mean   49.82) | protect p50=  45.38 us (mean   47.31) | unmap p50=  45.92 us (mean   48.24)
SeccompTrapPlatform (spin_ns=0)      | map p50=  37.67 us (mean   38.21) | protect p50=  33.17 us (mean   34.30) | unmap p50=  34.12 us (mean   34.35)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.12 us (mean    2.21) | protect p50=   0.42 us (mean    0.40) | unmap p50=   0.54 us (mean    0.68)
=== RUN 5 trap_cost_pacoff ===
native Linux SYS_getpid              | mean=   0.159 us (158.8 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   80.19 us | p50=   77.92 us | p95=   94.83 us | p99=  112.88 us
SeccompTrapPlatform (spin_ns=0)      | mean=   27.73 us | p50=   27.12 us | p95=   35.29 us | p99=   45.00 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.94 us | p50=    0.92 us | p95=    1.12 us | p99=    1.25 us
PtracePlatform (fault+map+resume)    | mean=  105.10 us | p50=  101.04 us | p95=  124.88 us | p99=  139.71 us
SeccompTrapPlatform (spin_ns=0)      | mean=   51.60 us | p50=   43.21 us | p95=   72.54 us | p99=   76.54 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.69 us | p50=    3.62 us | p95=    3.79 us | p99=    4.88 us
PtracePlatform                       | map p50=  40.75 us (mean   42.36) | protect p50=  38.83 us (mean   40.97) | unmap p50=  40.67 us (mean   41.04)
SeccompTrapPlatform (spin_ns=0)      | map p50=  35.96 us (mean   35.71) | protect p50=  30.46 us (mean   30.85) | unmap p50=  31.42 us (mean   31.73)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   2.17 us (mean    2.42) | protect p50=   0.42 us (mean    0.44) | unmap p50=   0.54 us (mean    0.60)
=== RUN 5 trap_cost_main ===
native Linux SYS_getpid              | mean=   0.136 us (135.6 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   72.37 us | p50=   77.33 us | p95=   88.96 us | p99=  100.96 us
SeccompTrapPlatform (spin_ns=0)      | mean=   26.26 us | p50=   26.92 us | p95=   33.04 us | p99=   40.88 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    0.89 us | p50=    0.88 us | p95=    0.96 us | p99=    1.12 us
PtracePlatform (fault+map+resume)    | mean=  100.49 us | p50=   97.75 us | p95=  116.88 us | p99=  127.92 us
SeccompTrapPlatform (spin_ns=0)      | mean=   68.86 us | p50=   68.92 us | p95=   73.33 us | p99=   76.00 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    3.59 us | p50=    3.50 us | p95=    4.25 us | p99=    4.79 us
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

Setup (first machine):

```text
step=rustup exit=0
step=clone exit=0
step=toolchain exit=0
PRETTY_NAME="Ubuntu 24.04.5 LTS"
4096
CPU(s):                                  4
Model name:                              Neoverse-V1
               total        used        free      shared  buff/cache   available
Mem:              15           0          11           0           3          14
Linux bench 7.0.0-1018-aws #19~24.04.1-Ubuntu SMP PREEMPT Thu Nov 12 17:51:09 UTC 2026 aarch64 aarch64 aarch64 GNU/Linux
4
Features	: fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp cpuid asimdrdm jscvt fcma lrcpc dcpop sha3 sm3 sm4 asimddp sha512 sve asimdfhm dit uscat ilrcpc flagm paca pacg dcpodp svei8mm svebf16 i8mm bf16 dgh rng
32
rustc 1.100.0 (0ef1bc386 2026-11-09)
gcc (Ubuntu 13.3.0-6ubuntu2~24.04.1) 13.3.0
```

CPU-state test (first machine):

```text

HEAD is now at d25766f7 Merge origin/main into arm64-cpu-baseline
d25766f7 Merge origin/main into arm64-cpu-baseline
    Finished `release` profile [optimized] target(s) in 3.24s
     Running tests/arm64_cpu_state.rs (target/release/build/rvisor-kernel-platform/4985c711fffd2a73/out/arm64_cpu_state-4985c711fffd2a73)

running 3 tests
test arm64_guest_pointer_authentication_does_not_depend_on_the_host_process ... ok
test arm64_host_cpu_features_describe_this_host ... host: CpuFeatures {
    hwcap: 0xcfffffff,
    hwcap2: 0x1f201,
    id_aa64isar0: 0x1011111110212120,
    id_aa64isar1: 0x11100001211032,
    id_aa64pfr0: 0x1000100110011,
    id_aa64pfr1: 0x0,
    id_aa64mmfr0: 0x111ff000000,
    id_aa64mmfr1: 0x0,
    dczid_el0: 0x4,
    ctr_el0: 0xb444c004,
}
ok
test arm64_sve_state_survives_a_fault_and_is_dropped_by_an_fp_reload ... systrap: VL 32 bytes; after a fault z0 32/32 p1 32/32; after an FP reload z0 16/32 p1 0/32
ptrace: VL 32 bytes; after a fault z0 16/32 p1 0/32; after an FP reload z0 16/32 p1 0/32
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

step=arm64_cpu_state exit=0
```

The failed `cpu_features` step (first machine):

```text
HEAD is now at c468eec3 [contract] Compute-primitive job kinds, batch tier and cron firing id in rvisor-protocol (#260)
    Finished `release` profile [optimized] target(s) in 51.81s
step=warden-main exit=0
HEAD is now at b99f4a85 measure only: warden shows the guest view of AT_HWCAP
    Finished `release` profile [optimized] target(s) in 30.98s
step=warden-guestview exit=0
HEAD is now at d25766f7 Merge origin/main into arm64-cpu-baseline
    Finished `bench` profile [optimized] target(s) in 2.74s
     Running benches/cpu_features.rs (target/release/build/rvisor-kernel-platform/7d0b626e350d25f1/out/cpu_features-7d0b626e350d25f1)

thread 'main' (4613) panicked at crates/rvisor-kernel-platform/benches/cpu_features.rs:49:9:
target/pacbench/rvisor-warden-main missing: cargo build --release -p rvisor-warden
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
error: bench failed, to rerun pass `-p rvisor-kernel-platform --bench cpu_features`
step=cpu_features exit=101
```

`trap_cost` (first machine):

```text
HEAD is now at f391615a [gpu][platform] Device-descriptor mappings: MapSource::Device on PtracePlatform (#364)
step=trap_cost_keys_on exit=0
HEAD is now at d25766f7 Merge origin/main into arm64-cpu-baseline
step=trap_cost_keys_off exit=0
total 14008
-rwxrwxr-x 1 ubuntu ubuntu 6411712 Nov 29 21:16 rvisor-warden-guestview
-rwxrwxr-x 1 ubuntu ubuntu 6410096 Nov 29 21:15 rvisor-warden-main
-rwxrwxr-x 1 ubuntu ubuntu  840432 Nov 29 21:17 trap_cost_keys_off
-rwxrwxr-x 1 ubuntu ubuntu  767064 Nov 29 21:17 trap_cost_keys_on
=== RUN 1 keys_on ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.228 us (227.9 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   26.57 us | p50=   26.39 us | p95=   27.15 us | p99=   31.28 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.73 us | p50=    9.67 us | p95=   10.02 us | p99=   12.88 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.35 us | p50=    2.33 us | p95=    2.38 us | p99=    2.67 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   66.83 us | p50=   66.41 us | p95=   72.69 us | p99=   76.87 us
SeccompTrapPlatform (spin_ns=0)      | mean=   23.92 us | p50=   23.75 us | p95=   24.62 us | p99=   29.07 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    8.60 us | p50=    8.52 us | p95=    9.02 us | p99=   12.06 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  18.36 us (mean   18.49) | protect p50=  17.75 us (mean   17.93) | unmap p50=  18.15 us (mean   18.36)
SeccompTrapPlatform (spin_ns=0)      | map p50=  12.35 us (mean   12.44) | protect p50=   7.93 us (mean    7.99) | unmap p50=   8.42 us (mean    8.67)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   5.06 us (mean    5.15) | protect p50=   1.05 us (mean    1.07) | unmap p50=   1.42 us (mean    1.48)
step=run-1-keys_on exit=0
=== RUN 1 keys_off ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.228 us (228.4 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   32.96 us | p50=   35.22 us | p95=   36.42 us | p99=   40.64 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.95 us | p50=    9.87 us | p95=   10.23 us | p99=   13.01 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.44 us | p50=    2.42 us | p95=    2.47 us | p99=    2.77 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   46.83 us | p50=   45.54 us | p95=   51.83 us | p99=   55.19 us
SeccompTrapPlatform (spin_ns=0)      | mean=   25.63 us | p50=   25.46 us | p95=   26.40 us | p99=   30.98 us
SeccompTrapPlatform (spin_ns=50us)   | mean=   11.28 us | p50=   11.18 us | p95=   11.79 us | p99=   15.07 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  17.84 us (mean   18.09) | protect p50=  17.12 us (mean   17.26) | unmap p50=  17.65 us (mean   17.75)
SeccompTrapPlatform (spin_ns=0)      | map p50=  14.35 us (mean   14.54) | protect p50=   9.81 us (mean    9.92) | unmap p50=  10.15 us (mean   10.28)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   7.34 us (mean    7.57) | protect p50=   3.09 us (mean    3.15) | unmap p50=   3.59 us (mean    3.66)
step=run-1-keys_off exit=0
=== RUN 2 keys_on ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.229 us (228.6 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   27.24 us | p50=   25.89 us | p95=   35.65 us | p99=   36.54 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.91 us | p50=    9.85 us | p95=   10.06 us | p99=   12.71 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.34 us | p50=    2.31 us | p95=    2.38 us | p99=    2.68 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   38.43 us | p50=   38.18 us | p95=   40.40 us | p99=   43.85 us
SeccompTrapPlatform (spin_ns=0)      | mean=   23.83 us | p50=   23.68 us | p95=   24.50 us | p99=   29.01 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    8.52 us | p50=    8.36 us | p95=    8.98 us | p99=   12.22 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  18.43 us (mean   18.64) | protect p50=  17.80 us (mean   17.92) | unmap p50=  18.26 us (mean   18.37)
SeccompTrapPlatform (spin_ns=0)      | map p50=  12.34 us (mean   12.56) | protect p50=   8.00 us (mean    8.03) | unmap p50=   8.43 us (mean    8.57)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   4.94 us (mean    5.07) | protect p50=   0.94 us (mean    0.95) | unmap p50=   1.31 us (mean    1.36)
step=run-2-keys_on exit=0
=== RUN 2 keys_off ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.228 us (227.9 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   26.19 us | p50=   26.00 us | p95=   26.71 us | p99=   30.84 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.95 us | p50=    9.86 us | p95=   10.13 us | p99=   12.88 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.48 us | p50=    2.46 us | p95=    2.51 us | p99=    2.82 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   51.66 us | p50=   52.46 us | p95=   57.05 us | p99=   62.84 us
SeccompTrapPlatform (spin_ns=0)      | mean=   25.96 us | p50=   25.73 us | p95=   26.86 us | p99=   31.74 us
SeccompTrapPlatform (spin_ns=50us)   | mean=   11.14 us | p50=   11.04 us | p95=   11.55 us | p99=   14.91 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  18.30 us (mean   18.48) | protect p50=  17.60 us (mean   17.80) | unmap p50=  18.12 us (mean   18.31)
SeccompTrapPlatform (spin_ns=0)      | map p50=  14.84 us (mean   15.01) | protect p50=  10.09 us (mean   10.23) | unmap p50=  10.57 us (mean   10.65)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   7.60 us (mean    7.78) | protect p50=   3.25 us (mean    3.35) | unmap p50=   3.62 us (mean    3.68)
step=run-2-keys_off exit=0
=== RUN 3 keys_on ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.231 us (231.3 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   26.16 us | p50=   25.96 us | p95=   26.65 us | p99=   30.79 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.86 us | p50=    9.79 us | p95=   10.10 us | p99=   12.88 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.39 us | p50=    2.33 us | p95=    2.54 us | p99=    2.69 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   48.50 us | p50=   53.58 us | p95=   56.80 us | p99=   63.54 us
SeccompTrapPlatform (spin_ns=0)      | mean=   23.72 us | p50=   23.53 us | p95=   24.37 us | p99=   28.99 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    8.52 us | p50=    8.47 us | p95=    8.89 us | p99=   11.85 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  18.48 us (mean   18.77) | protect p50=  17.84 us (mean   17.97) | unmap p50=  18.28 us (mean   18.49)
SeccompTrapPlatform (spin_ns=0)      | map p50=  12.52 us (mean   12.81) | protect p50=   8.00 us (mean    8.04) | unmap p50=   8.40 us (mean    8.45)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   4.76 us (mean    4.99) | protect p50=   1.01 us (mean    1.02) | unmap p50=   1.39 us (mean    1.42)
step=run-3-keys_on exit=0
=== RUN 3 keys_off ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.220 us (220.0 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   35.59 us | p50=   35.36 us | p95=   36.52 us | p99=   41.27 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.89 us | p50=    9.81 us | p95=   10.15 us | p99=   12.79 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.44 us | p50=    2.42 us | p95=    2.46 us | p99=    2.77 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   39.62 us | p50=   39.31 us | p95=   41.81 us | p99=   45.31 us
SeccompTrapPlatform (spin_ns=0)      | mean=   26.16 us | p50=   25.95 us | p95=   27.00 us | p99=   31.67 us
SeccompTrapPlatform (spin_ns=50us)   | mean=   11.20 us | p50=   11.04 us | p95=   11.84 us | p99=   15.06 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  18.29 us (mean   18.50) | protect p50=  17.58 us (mean   17.75) | unmap p50=  18.08 us (mean   18.24)
SeccompTrapPlatform (spin_ns=0)      | map p50=  14.39 us (mean   14.57) | protect p50=   9.82 us (mean    9.93) | unmap p50=  10.22 us (mean   10.31)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   7.51 us (mean    7.67) | protect p50=   3.17 us (mean    3.24) | unmap p50=   3.55 us (mean    3.61)
step=run-3-keys_off exit=0
=== RUN 4 keys_on ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.233 us (233.5 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   35.87 us | p50=   37.07 us | p95=   38.41 us | p99=   43.61 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.72 us | p50=    9.65 us | p95=    9.99 us | p99=   12.60 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.44 us | p50=    2.42 us | p95=    2.48 us | p99=    2.78 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   49.84 us | p50=   49.60 us | p95=   53.30 us | p99=   58.59 us
SeccompTrapPlatform (spin_ns=0)      | mean=   23.75 us | p50=   23.48 us | p95=   24.44 us | p99=   29.06 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    8.43 us | p50=    8.36 us | p95=    8.79 us | p99=   11.59 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  17.97 us (mean   18.12) | protect p50=  17.36 us (mean   17.56) | unmap p50=  17.80 us (mean   17.91)
SeccompTrapPlatform (spin_ns=0)      | map p50=  12.53 us (mean   12.71) | protect p50=   8.00 us (mean    8.08) | unmap p50=   8.47 us (mean    8.58)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   4.97 us (mean    5.10) | protect p50=   0.96 us (mean    0.97) | unmap p50=   1.39 us (mean    1.44)
step=run-4-keys_on exit=0
=== RUN 4 keys_off ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.228 us (228.2 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   26.89 us | p50=   26.25 us | p95=   32.82 us | p99=   35.90 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.98 us | p50=    9.89 us | p95=   10.26 us | p99=   12.97 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.56 us | p50=    2.53 us | p95=    2.58 us | p99=    2.89 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   44.90 us | p50=   45.36 us | p95=   50.29 us | p99=   53.23 us
SeccompTrapPlatform (spin_ns=0)      | mean=   25.95 us | p50=   25.75 us | p95=   26.76 us | p99=   31.59 us
SeccompTrapPlatform (spin_ns=50us)   | mean=   11.15 us | p50=   10.99 us | p95=   11.73 us | p99=   15.11 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  18.12 us (mean   18.33) | protect p50=  17.45 us (mean   17.63) | unmap p50=  17.89 us (mean   18.13)
SeccompTrapPlatform (spin_ns=0)      | map p50=  14.34 us (mean   14.59) | protect p50=   9.71 us (mean    9.80) | unmap p50=  10.09 us (mean   10.23)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   7.49 us (mean    7.58) | protect p50=   3.07 us (mean    3.10) | unmap p50=   3.50 us (mean    3.64)
step=run-4-keys_off exit=0
=== RUN 5 keys_on ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.234 us (234.0 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   26.38 us | p50=   26.16 us | p95=   26.81 us | p99=   30.87 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.74 us | p50=    9.68 us | p95=    9.83 us | p99=   12.55 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.41 us | p50=    2.38 us | p95=    2.46 us | p99=    2.75 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   49.63 us | p50=   54.03 us | p95=   57.91 us | p99=   64.45 us
SeccompTrapPlatform (spin_ns=0)      | mean=   23.82 us | p50=   23.67 us | p95=   24.47 us | p99=   28.61 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    8.60 us | p50=    8.54 us | p95=    8.99 us | p99=   11.72 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  18.52 us (mean   18.78) | protect p50=  17.82 us (mean   17.97) | unmap p50=  18.30 us (mean   18.46)
SeccompTrapPlatform (spin_ns=0)      | map p50=  12.77 us (mean   13.12) | protect p50=   8.28 us (mean    8.31) | unmap p50=   8.70 us (mean    8.74)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   4.94 us (mean    5.15) | protect p50=   0.97 us (mean    0.98) | unmap p50=   1.39 us (mean    1.43)
step=run-5-keys_on exit=0
=== RUN 5 keys_off ===
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.227 us (227.0 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   25.97 us | p50=   25.78 us | p95=   26.43 us | p99=   30.85 us
SeccompTrapPlatform (spin_ns=0)      | mean=    9.92 us | p50=    9.80 us | p95=   10.17 us | p99=   12.84 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.48 us | p50=    2.46 us | p95=    2.49 us | p99=    2.81 us

=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   44.49 us | p50=   45.67 us | p95=   51.74 us | p99=   54.77 us
SeccompTrapPlatform (spin_ns=0)      | mean=   25.74 us | p50=   25.49 us | p95=   26.65 us | p99=   31.56 us
SeccompTrapPlatform (spin_ns=50us)   | mean=   11.11 us | p50=   10.96 us | p95=   11.70 us | p99=   14.90 us

=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
PtracePlatform                       | map p50=  18.07 us (mean   18.20) | protect p50=  17.39 us (mean   17.57) | unmap p50=  17.93 us (mean   18.08)
SeccompTrapPlatform (spin_ns=0)      | map p50=  14.49 us (mean   14.69) | protect p50=   9.82 us (mean    9.91) | unmap p50=  10.23 us (mean   10.36)
SeccompTrapPlatform (spin_ns=50us)   | map p50=   7.52 us (mean    7.61) | protect p50=   3.08 us (mean    3.13) | unmap p50=   3.50 us (mean    3.67)
step=run-5-keys_off exit=0
```

`cpu_features` (second machine, absolute paths):

```text

HEAD is now at c468eec3 [contract] Compute-primitive job kinds, batch tier and cron firing id in rvisor-protocol (#260)
    Finished `release` profile [optimized] target(s) in 54.25s
step=warden-main exit=0
HEAD is now at b99f4a85 measure only: warden shows the guest view of AT_HWCAP
    Finished `release` profile [optimized] target(s) in 32.09s
step=warden-guestview exit=0
HEAD is now at d25766f7 Merge origin/main into arm64-cpu-baseline
    Finished `bench` profile [optimized] target(s) in 2.89s
     Running benches/cpu_features.rs (target/release/build/rvisor-kernel-platform/7d0b626e350d25f1/out/cpu_features-7d0b626e350d25f1)
=== run 1: native ===
auxv AT_HWCAP=0xcfffffff (atomics 1, crc32 1, sha2 1, sve 1); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.35 ns/op     5.79 ns/op
crc32c 64KiB      crc32cx      0.048 ns/B     2.711 ns/B   same
sha256 64KiB      sha256h      0.977 ns/B     7.680 ns/B   same
memcpy 64KiB      glibc        0.014 ns/B   (one routine, chosen by glibc)

=== run 1: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         5.35 ns/op     5.79 ns/op
crc32c 64KiB      table        0.049 ns/B     2.715 ns/B   same
sha256 64KiB      c            0.988 ns/B     7.666 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

=== run 1: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfbff7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.36 ns/op     5.79 ns/op
crc32c 64KiB      crc32cx      0.049 ns/B     2.716 ns/B   same
sha256 64KiB      sha256h      0.977 ns/B     7.691 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

=== run 2: native ===
auxv AT_HWCAP=0xcfffffff (atomics 1, crc32 1, sha2 1, sve 1); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.35 ns/op     5.79 ns/op
crc32c 64KiB      crc32cx      0.048 ns/B     2.709 ns/B   same
sha256 64KiB      sha256h      0.977 ns/B     7.684 ns/B   same
memcpy 64KiB      glibc        0.014 ns/B   (one routine, chosen by glibc)

=== run 2: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         5.37 ns/op     5.80 ns/op
crc32c 64KiB      table        0.049 ns/B     2.715 ns/B   same
sha256 64KiB      c            0.977 ns/B     7.666 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

=== run 2: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfbff7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.35 ns/op     5.79 ns/op
crc32c 64KiB      crc32cx      0.049 ns/B     2.715 ns/B   same
sha256 64KiB      sha256h      0.977 ns/B     7.674 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

=== run 3: native ===
auxv AT_HWCAP=0xcfffffff (atomics 1, crc32 1, sha2 1, sve 1); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.36 ns/op     5.79 ns/op
crc32c 64KiB      crc32cx      0.048 ns/B     2.710 ns/B   same
sha256 64KiB      sha256h      0.977 ns/B     7.670 ns/B   same
memcpy 64KiB      glibc        0.014 ns/B   (one routine, chosen by glibc)

=== run 3: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         5.38 ns/op     5.79 ns/op
crc32c 64KiB      table        0.049 ns/B     2.715 ns/B   same
sha256 64KiB      c            0.977 ns/B     7.684 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

=== run 3: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfbff7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.34 ns/op     5.79 ns/op
crc32c 64KiB      crc32cx      0.049 ns/B     2.715 ns/B   same
sha256 64KiB      sha256h      0.977 ns/B     7.671 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

=== run 4: native ===
auxv AT_HWCAP=0xcfffffff (atomics 1, crc32 1, sha2 1, sve 1); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.35 ns/op     5.79 ns/op
crc32c 64KiB      crc32cx      0.048 ns/B     2.709 ns/B   same
sha256 64KiB      sha256h      0.988 ns/B     7.682 ns/B   same
memcpy 64KiB      glibc        0.014 ns/B   (one routine, chosen by glibc)

=== run 4: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         5.34 ns/op     5.79 ns/op
crc32c 64KiB      table        0.049 ns/B     2.715 ns/B   same
sha256 64KiB      c            0.977 ns/B     7.680 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

=== run 4: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfbff7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.35 ns/op     5.79 ns/op
crc32c 64KiB      crc32cx      0.049 ns/B     2.718 ns/B   same
sha256 64KiB      sha256h      0.977 ns/B     7.686 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

=== run 5: native ===
auxv AT_HWCAP=0xcfffffff (atomics 1, crc32 1, sha2 1, sve 1); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.35 ns/op     5.81 ns/op
crc32c 64KiB      crc32cx      0.049 ns/B     2.710 ns/B   same
sha256 64KiB      sha256h      0.977 ns/B     7.671 ns/B   same
memcpy 64KiB      glibc        0.014 ns/B   (one routine, chosen by glibc)

=== run 5: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-main --run ===
auxv AT_HWCAP=0 (atomics 0, crc32 0, sha2 0, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  ll/sc         5.35 ns/op     5.79 ns/op
crc32c 64KiB      table        0.049 ns/B     2.718 ns/B   same
sha256 64KiB      c            0.977 ns/B     7.681 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

=== run 5: /home/ubuntu/rvisor/target/pacbench/rvisor-warden-guestview --run ===
auxv AT_HWCAP=0xfbff7ff (atomics 1, crc32 1, sha2 1, sve 0); hardware lse 1 crc 1 sha2 1
row               selected   with-bit      without-bit
atomic_fetch_add  lse           5.36 ns/op     5.79 ns/op
crc32c 64KiB      crc32cx      0.049 ns/B     2.715 ns/B   same
sha256 64KiB      sha256h      0.977 ns/B     7.670 ns/B   same
memcpy 64KiB      glibc        0.016 ns/B   (one routine, chosen by glibc)

step=cpu_features exit=0
```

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
| spin_ns=50us | 2 | same space | 1323 (948-2802) | 1.494 (0.560-2.085) |
| spin_ns=50us | 2 | separate spaces | 1115 (901-7434) | 1.786 (0.265-2.216) |
| spin_ns=50us | 4 | same space | 1898 (1616-6547) | 1.832 (0.466-2.229) |
| spin_ns=50us | 4 | separate spaces | 1514 (1493-4887) | 2.310 (0.772-2.483) |
| spin_ns=50us | 8 | same space | 3677 (2587-5746) | 1.829 (1.081-2.122) |
| spin_ns=50us | 8 | separate spaces | 3693 (2629-9089) | 1.810 (0.599-2.209) |
| spin_ns=0 | 1 | same space | 29001 (27160-54386) | 0.034 (0.018-0.037) |
| spin_ns=0 | 1 | separate spaces | 28879 (25256-34434) | 0.035 (0.029-0.040) |
| spin_ns=0 | 2 | same space | 45354 (29350-58539) | 0.044 (0.034-0.068) |
| spin_ns=0 | 2 | separate spaces | 41047 (30642-104590) | 0.049 (0.019-0.065) |
| spin_ns=0 | 4 | same space | 54378 (37415-117355) | 0.073 (0.034-0.107) |
| spin_ns=0 | 4 | separate spaces | 46240 (37388-52599) | 0.086 (0.076-0.107) |
| spin_ns=0 | 8 | same space | 79802 (54506-142579) | 0.097 (0.054-0.144) |
| spin_ns=0 | 8 | separate spaces | 72717 (47149-147331) | 0.109 (0.052-0.155) |
=== systrap_smp B (fixes, HEAD) run 2
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 812 (808-872) | 1.231 (1.147-1.237) |
| spin_ns=50us | 1 | separate spaces | 811 (805-888) | 1.234 (1.126-1.243) |
| spin_ns=50us | 2 | same space | 947 (940-1150) | 2.110 (1.721-2.119) |
| spin_ns=50us | 2 | separate spaces | 899 (893-1012) | 2.220 (1.966-2.236) |
| spin_ns=50us | 4 | same space | 1622 (1592-2005) | 2.173 (1.907-2.216) |
| spin_ns=50us | 4 | separate spaces | 1599 (1382-1721) | 2.269 (2.101-2.563) |
| spin_ns=50us | 8 | same space | 3229 (2885-4333) | 2.030 (1.495-2.249) |
| spin_ns=50us | 8 | separate spaces | 2834 (2431-3299) | 2.142 (2.094-2.321) |
| spin_ns=0 | 1 | same space | 27434 (26938-29675) | 0.036 (0.034-0.037) |
| spin_ns=0 | 1 | separate spaces | 27415 (24593-28535) | 0.036 (0.035-0.041) |
| spin_ns=0 | 2 | same space | 31727 (30794-32962) | 0.063 (0.061-0.065) |
| spin_ns=0 | 2 | separate spaces | 31678 (30863-32314) | 0.063 (0.062-0.065) |
| spin_ns=0 | 4 | same space | 45473 (38013-47724) | 0.088 (0.084-0.105) |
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

<details><summary>B, <code>9813aff</code>, A/B invocation B2</summary>

```text
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
round=1 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1164.4 aggregate_mtraps_s=0.859
round=1 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1155.5 aggregate_mtraps_s=0.865
round=1 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1305.2 aggregate_mtraps_s=1.524
round=1 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1241.4 aggregate_mtraps_s=1.609
round=1 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2090.0 aggregate_mtraps_s=1.816
round=1 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1711.8 aggregate_mtraps_s=2.265
round=1 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=3085.2 aggregate_mtraps_s=1.938
round=1 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2756.8 aggregate_mtraps_s=2.139
round=1 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37222.7 aggregate_mtraps_s=0.027
round=1 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37576.0 aggregate_mtraps_s=0.027
round=1 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37590.4 aggregate_mtraps_s=0.053
round=1 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=37399.6 aggregate_mtraps_s=0.053
round=1 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=46242.9 aggregate_mtraps_s=0.086
round=1 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=46439.0 aggregate_mtraps_s=0.086
round=1 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=63005.9 aggregate_mtraps_s=0.124
round=1 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=64196.5 aggregate_mtraps_s=0.123
round=2 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1142.8 aggregate_mtraps_s=0.875
round=2 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1146.1 aggregate_mtraps_s=0.873
round=2 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1303.5 aggregate_mtraps_s=1.527
round=2 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1253.6 aggregate_mtraps_s=1.592
round=2 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2048.4 aggregate_mtraps_s=1.923
round=2 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1811.2 aggregate_mtraps_s=2.088
round=2 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=3288.1 aggregate_mtraps_s=1.968
round=2 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=3234.1 aggregate_mtraps_s=1.895
round=2 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37235.2 aggregate_mtraps_s=0.027
round=2 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=34745.9 aggregate_mtraps_s=0.029
round=2 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=39413.1 aggregate_mtraps_s=0.051
round=2 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=40249.7 aggregate_mtraps_s=0.050
round=2 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=57699.9 aggregate_mtraps_s=0.069
round=2 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=53854.5 aggregate_mtraps_s=0.074
round=2 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=69765.0 aggregate_mtraps_s=0.113
round=2 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=73695.5 aggregate_mtraps_s=0.107
round=3 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1152.7 aggregate_mtraps_s=0.868
round=3 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1152.4 aggregate_mtraps_s=0.868
round=3 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1303.9 aggregate_mtraps_s=1.524
round=3 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1264.1 aggregate_mtraps_s=1.578
round=3 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2160.2 aggregate_mtraps_s=1.731
round=3 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1937.9 aggregate_mtraps_s=1.988
round=3 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=3880.8 aggregate_mtraps_s=1.650
round=3 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=4738.3 aggregate_mtraps_s=1.333
round=3 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=38656.8 aggregate_mtraps_s=0.026
round=3 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=38084.9 aggregate_mtraps_s=0.026
round=3 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37405.5 aggregate_mtraps_s=0.053
round=3 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=37391.7 aggregate_mtraps_s=0.053
round=3 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=46600.9 aggregate_mtraps_s=0.086
round=3 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=46107.6 aggregate_mtraps_s=0.086
round=3 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=60351.7 aggregate_mtraps_s=0.132
round=3 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=61433.6 aggregate_mtraps_s=0.130
round=4 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1138.9 aggregate_mtraps_s=0.878
round=4 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1144.0 aggregate_mtraps_s=0.874
round=4 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1298.2 aggregate_mtraps_s=1.528
round=4 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1241.1 aggregate_mtraps_s=1.611
round=4 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2029.8 aggregate_mtraps_s=1.872
round=4 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1832.0 aggregate_mtraps_s=2.146
round=4 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=3383.0 aggregate_mtraps_s=1.797
round=4 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2801.3 aggregate_mtraps_s=2.004
round=4 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37090.2 aggregate_mtraps_s=0.027
round=4 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=35067.2 aggregate_mtraps_s=0.029
round=4 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=40206.1 aggregate_mtraps_s=0.050
round=4 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=38792.5 aggregate_mtraps_s=0.052
round=4 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=46256.2 aggregate_mtraps_s=0.086
round=4 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=45990.3 aggregate_mtraps_s=0.087
round=4 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=54532.6 aggregate_mtraps_s=0.135
round=4 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=61879.5 aggregate_mtraps_s=0.128
round=5 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1133.5 aggregate_mtraps_s=0.882
round=5 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1181.8 aggregate_mtraps_s=0.846
round=5 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1297.4 aggregate_mtraps_s=1.536
round=5 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1247.3 aggregate_mtraps_s=1.593
round=5 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=2001.0 aggregate_mtraps_s=1.948
round=5 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1700.6 aggregate_mtraps_s=2.212
round=5 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=2970.0 aggregate_mtraps_s=2.073
round=5 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2976.0 aggregate_mtraps_s=1.913
round=5 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=36958.3 aggregate_mtraps_s=0.027
round=5 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37187.8 aggregate_mtraps_s=0.027
round=5 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37597.2 aggregate_mtraps_s=0.053
round=5 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=38939.2 aggregate_mtraps_s=0.051
round=5 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=50636.2 aggregate_mtraps_s=0.079
round=5 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=47584.9 aggregate_mtraps_s=0.084
round=5 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=60457.7 aggregate_mtraps_s=0.131
round=5 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=57786.2 aggregate_mtraps_s=0.136
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 1143 (1133-1164) | 0.875 (0.859-0.882) |
| spin_ns=50us | 1 | separate spaces | 1152 (1144-1182) | 0.868 (0.846-0.874) |
| spin_ns=50us | 2 | same space | 1304 (1297-1305) | 1.527 (1.524-1.536) |
| spin_ns=50us | 2 | separate spaces | 1247 (1241-1264) | 1.593 (1.578-1.611) |
| spin_ns=50us | 4 | same space | 2048 (2001-2160) | 1.872 (1.731-1.948) |
| spin_ns=50us | 4 | separate spaces | 1811 (1701-1938) | 2.146 (1.988-2.265) |
| spin_ns=50us | 8 | same space | 3288 (2970-3881) | 1.938 (1.650-2.073) |
| spin_ns=50us | 8 | separate spaces | 2976 (2757-4738) | 1.913 (1.333-2.139) |
| spin_ns=0 | 1 | same space | 37223 (36958-38657) | 0.027 (0.026-0.027) |
| spin_ns=0 | 1 | separate spaces | 37188 (34746-38085) | 0.027 (0.026-0.029) |
| spin_ns=0 | 2 | same space | 37597 (37405-40206) | 0.053 (0.050-0.053) |
| spin_ns=0 | 2 | separate spaces | 38792 (37392-40250) | 0.052 (0.050-0.053) |
| spin_ns=0 | 4 | same space | 46601 (46243-57700) | 0.086 (0.069-0.086) |
| spin_ns=0 | 4 | separate spaces | 46439 (45990-53854) | 0.086 (0.074-0.087) |
| spin_ns=0 | 8 | same space | 60458 (54533-69765) | 0.131 (0.113-0.135) |
| spin_ns=0 | 8 | separate spaces | 61880 (57786-73696) | 0.128 (0.107-0.136) |
```

</details>

<details><summary>A, <code>1b9e8dd</code>, A/B invocation A1</summary>

```text
systrap_smp: 20000 SYS_getpid traps per vCPU after 1000 warmup, 5 interleaved rounds, 11 host CPUs
round=1 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1132.9 aggregate_mtraps_s=0.883
round=1 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1150.6 aggregate_mtraps_s=0.869
round=1 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1547.4 aggregate_mtraps_s=1.289
round=1 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1258.0 aggregate_mtraps_s=1.587
round=1 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4115.7 aggregate_mtraps_s=0.968
round=1 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1772.9 aggregate_mtraps_s=2.195
round=1 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=6866.2 aggregate_mtraps_s=0.941
round=1 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2766.1 aggregate_mtraps_s=2.216
round=1 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=36801.6 aggregate_mtraps_s=0.027
round=1 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=39053.9 aggregate_mtraps_s=0.026
round=1 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=38551.2 aggregate_mtraps_s=0.052
round=1 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=41168.7 aggregate_mtraps_s=0.048
round=1 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=61880.9 aggregate_mtraps_s=0.065
round=1 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=46620.4 aggregate_mtraps_s=0.086
round=1 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=67190.2 aggregate_mtraps_s=0.118
round=1 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=67407.2 aggregate_mtraps_s=0.116
round=2 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1146.0 aggregate_mtraps_s=0.873
round=2 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1150.1 aggregate_mtraps_s=0.870
round=2 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1430.4 aggregate_mtraps_s=1.386
round=2 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1273.3 aggregate_mtraps_s=1.557
round=2 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4047.8 aggregate_mtraps_s=0.985
round=2 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1912.8 aggregate_mtraps_s=1.950
round=2 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=7731.8 aggregate_mtraps_s=0.896
round=2 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=3284.4 aggregate_mtraps_s=1.768
round=2 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37096.0 aggregate_mtraps_s=0.027
round=2 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37607.4 aggregate_mtraps_s=0.027
round=2 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37773.5 aggregate_mtraps_s=0.053
round=2 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=37784.4 aggregate_mtraps_s=0.053
round=2 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=46240.7 aggregate_mtraps_s=0.086
round=2 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=45935.3 aggregate_mtraps_s=0.087
round=2 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=66443.4 aggregate_mtraps_s=0.119
round=2 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=66290.5 aggregate_mtraps_s=0.120
round=3 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1141.5 aggregate_mtraps_s=0.876
round=3 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1142.8 aggregate_mtraps_s=0.875
round=3 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1465.6 aggregate_mtraps_s=1.360
round=3 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1245.3 aggregate_mtraps_s=1.603
round=3 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4115.8 aggregate_mtraps_s=0.967
round=3 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1757.3 aggregate_mtraps_s=2.203
round=3 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=7089.7 aggregate_mtraps_s=0.937
round=3 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=3020.9 aggregate_mtraps_s=2.136
round=3 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=34876.0 aggregate_mtraps_s=0.029
round=3 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37546.8 aggregate_mtraps_s=0.027
round=3 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=38152.3 aggregate_mtraps_s=0.052
round=3 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=38135.6 aggregate_mtraps_s=0.052
round=3 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=45434.3 aggregate_mtraps_s=0.088
round=3 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=46077.6 aggregate_mtraps_s=0.087
round=3 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=65197.9 aggregate_mtraps_s=0.122
round=3 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=67068.5 aggregate_mtraps_s=0.119
round=4 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1186.1 aggregate_mtraps_s=0.843
round=4 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1171.5 aggregate_mtraps_s=0.854
round=4 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1521.9 aggregate_mtraps_s=1.311
round=4 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1270.6 aggregate_mtraps_s=1.560
round=4 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4169.2 aggregate_mtraps_s=0.955
round=4 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1767.9 aggregate_mtraps_s=2.174
round=4 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=6088.2 aggregate_mtraps_s=0.991
round=4 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2867.5 aggregate_mtraps_s=2.182
round=4 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=37533.1 aggregate_mtraps_s=0.027
round=4 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=37455.3 aggregate_mtraps_s=0.027
round=4 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=38267.3 aggregate_mtraps_s=0.052
round=4 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=37818.4 aggregate_mtraps_s=0.053
round=4 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=45077.1 aggregate_mtraps_s=0.089
round=4 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=44414.0 aggregate_mtraps_s=0.090
round=4 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=63763.6 aggregate_mtraps_s=0.125
round=4 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=64350.8 aggregate_mtraps_s=0.124
round=5 config=spin_ns=50us vcpus=1 mode=same_space ns_per_trap=1132.5 aggregate_mtraps_s=0.883
round=5 config=spin_ns=50us vcpus=1 mode=separate_spaces ns_per_trap=1139.6 aggregate_mtraps_s=0.877
round=5 config=spin_ns=50us vcpus=2 mode=same_space ns_per_trap=1417.2 aggregate_mtraps_s=1.409
round=5 config=spin_ns=50us vcpus=2 mode=separate_spaces ns_per_trap=1246.7 aggregate_mtraps_s=1.604
round=5 config=spin_ns=50us vcpus=4 mode=same_space ns_per_trap=4462.0 aggregate_mtraps_s=0.893
round=5 config=spin_ns=50us vcpus=4 mode=separate_spaces ns_per_trap=1792.0 aggregate_mtraps_s=2.146
round=5 config=spin_ns=50us vcpus=8 mode=same_space ns_per_trap=6513.3 aggregate_mtraps_s=0.961
round=5 config=spin_ns=50us vcpus=8 mode=separate_spaces ns_per_trap=2954.7 aggregate_mtraps_s=2.148
round=5 config=spin_ns=0 vcpus=1 mode=same_space ns_per_trap=35487.4 aggregate_mtraps_s=0.028
round=5 config=spin_ns=0 vcpus=1 mode=separate_spaces ns_per_trap=32562.0 aggregate_mtraps_s=0.031
round=5 config=spin_ns=0 vcpus=2 mode=same_space ns_per_trap=37662.9 aggregate_mtraps_s=0.053
round=5 config=spin_ns=0 vcpus=2 mode=separate_spaces ns_per_trap=38096.8 aggregate_mtraps_s=0.052
round=5 config=spin_ns=0 vcpus=4 mode=same_space ns_per_trap=45988.0 aggregate_mtraps_s=0.087
round=5 config=spin_ns=0 vcpus=4 mode=separate_spaces ns_per_trap=45918.8 aggregate_mtraps_s=0.087
round=5 config=spin_ns=0 vcpus=8 mode=same_space ns_per_trap=55025.3 aggregate_mtraps_s=0.136
round=5 config=spin_ns=0 vcpus=8 mode=separate_spaces ns_per_trap=62800.9 aggregate_mtraps_s=0.127
| config | vCPUs | mode | ns/trap per vCPU, median (min-max) | aggregate Mtraps/s, median (min-max) |
|---|---|---|---|---|
| spin_ns=50us | 1 | same space | 1142 (1132-1186) | 0.876 (0.843-0.883) |
| spin_ns=50us | 1 | separate spaces | 1150 (1140-1172) | 0.870 (0.854-0.877) |
| spin_ns=50us | 2 | same space | 1466 (1417-1547) | 1.360 (1.289-1.409) |
| spin_ns=50us | 2 | separate spaces | 1258 (1245-1273) | 1.587 (1.557-1.604) |
| spin_ns=50us | 4 | same space | 4116 (4048-4462) | 0.967 (0.893-0.985) |
| spin_ns=50us | 4 | separate spaces | 1773 (1757-1913) | 2.174 (1.950-2.203) |
| spin_ns=50us | 8 | same space | 6866 (6088-7732) | 0.941 (0.896-0.991) |
| spin_ns=50us | 8 | separate spaces | 2955 (2766-3284) | 2.148 (1.768-2.216) |
| spin_ns=0 | 1 | same space | 36802 (34876-37533) | 0.027 (0.027-0.029) |
| spin_ns=0 | 1 | separate spaces | 37547 (32562-39054) | 0.027 (0.026-0.031) |
| spin_ns=0 | 2 | same space | 38152 (37663-38551) | 0.052 (0.052-0.053) |
| spin_ns=0 | 2 | separate spaces | 38097 (37784-41169) | 0.052 (0.048-0.053) |
| spin_ns=0 | 4 | same space | 45988 (45077-61881) | 0.087 (0.065-0.089) |
| spin_ns=0 | 4 | separate spaces | 45935 (44414-46620) | 0.087 (0.086-0.090) |
| spin_ns=0 | 8 | same space | 65198 (55025-67190) | 0.122 (0.118-0.136) |
| spin_ns=0 | 8 | separate spaces | 66290 (62801-67407) | 0.120 (0.116-0.127) |
```

</details>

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
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     45.7 us (  89.7 Mp/s) | scan:     32.1 us ( 127.6 Mp/s) |  1.42x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     43.0 us (  95.3 Mp/s) | scan:     42.1 us (  97.3 Mp/s) |  1.02x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     16.2 us ( 253.1 Mp/s) | scan:      0.7 us (5816.1 Mp/s) | 22.98x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     26.7 us ( 153.4 Mp/s) | scan:      7.0 us ( 585.8 Mp/s) |  3.82x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     27.9 us ( 147.0 Mp/s) | scan:     17.2 us ( 238.1 Mp/s) |  1.62x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     22.9 us ( 179.0 Mp/s) | scan:      7.4 us ( 554.4 Mp/s) |  3.10x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     43.9 us (  93.4 Mp/s) | scan:     27.2 us ( 150.8 Mp/s) |  1.62x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     15.8 us ( 259.8 Mp/s) | scan:      0.9 us (4413.6 Mp/s) | 16.99x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     26.0 us ( 157.5 Mp/s) | scan:      7.0 us ( 581.3 Mp/s) |  3.69x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     27.1 us ( 150.9 Mp/s) | scan:     17.3 us ( 237.1 Mp/s) |  1.57x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     27.2 us ( 150.4 Mp/s) | scan:      8.1 us ( 504.7 Mp/s) |  3.36x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     42.6 us (  96.2 Mp/s) | scan:     27.3 us ( 150.2 Mp/s) |  1.56x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:    279.4 us (  58.6 Mp/s) | scan:    187.6 us (  87.4 Mp/s) |  1.49x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:    210.5 us (  77.8 Mp/s) | scan:    132.8 us ( 123.4 Mp/s) |  1.59x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:    172.0 us (  95.3 Mp/s) | scan:    148.3 us ( 110.5 Mp/s) |  1.16x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:    167.5 us (  97.8 Mp/s) | scan:    111.0 us ( 147.5 Mp/s) |  1.51x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:    162.6 us ( 100.8 Mp/s) | scan:    153.8 us ( 106.5 Mp/s) |  1.06x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     64.6 us ( 253.6 Mp/s) | scan:      0.8 us (19903.5 Mp/s) | 78.48x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:    106.5 us ( 153.8 Mp/s) | scan:     26.1 us ( 628.6 Mp/s) |  4.09x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:    110.4 us ( 148.4 Mp/s) | scan:     69.6 us ( 235.5 Mp/s) |  1.59x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     88.3 us ( 185.6 Mp/s) | scan:     27.3 us ( 600.1 Mp/s) |  3.23x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:    161.6 us ( 101.4 Mp/s) | scan:    106.7 us ( 153.6 Mp/s) |  1.52x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     61.6 us ( 266.2 Mp/s) | scan:      1.1 us (15565.3 Mp/s) | 58.47x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:    103.8 us ( 157.8 Mp/s) | scan:     26.0 us ( 630.1 Mp/s) |  3.99x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:    107.5 us ( 152.4 Mp/s) | scan:     69.4 us ( 236.1 Mp/s) |  1.55x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     86.8 us ( 188.8 Mp/s) | scan:     28.1 us ( 583.7 Mp/s) |  3.09x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:    158.7 us ( 103.2 Mp/s) | scan:    106.7 us ( 153.5 Mp/s) |  1.49x
=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
16 MiB | PrivateAnon | clean_scan:     5.8 us | 1%_dirty( 41p) scan+rearm:   661.6 us | wp_fault:  1077.9 ns/page
64 MiB | PrivateAnon | clean_scan:    20.9 us | 1%_dirty(164p) scan+rearm:  2826.5 us | wp_fault:  1121.7 ns/page
16 MiB | SharedMemfd | clean_scan:     5.8 us | 1%_dirty( 41p) scan+rearm:   665.2 us | wp_fault:  1142.7 ns/page
64 MiB | SharedMemfd | clean_scan:    21.1 us | 1%_dirty(164p) scan+rearm:  2843.0 us | wp_fault:  1190.3 ns/page
     Running benches/trap_cost.rs (target/release/build/rvisor-kernel-platform/c93fce79987b362e/out/trap_cost-c93fce79987b362e)
=== arm64 Syscall Trap Cost (SYS_getpid, warmup=500, n=10000) ===
native Linux SYS_getpid              | mean=   0.228 us (227.9 ns/call, n=100000)
PtracePlatform (PTRACE_SYSEMU)       | mean=   32.15 us | p50=   34.38 us | p95=   37.23 us | p99=   41.26 us
SeccompTrapPlatform (spin_ns=0)      | mean=   10.25 us | p50=   10.14 us | p95=   10.51 us | p99=   13.47 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    2.32 us | p50=    2.30 us | p95=    2.35 us | p99=    2.66 us
=== arm64 Page-Fault Round Trip (#PF -> Platform::map 4 KiB -> resume, warmup=1x512, n=2560 faults) ===
PtracePlatform (fault+map+resume)    | mean=   54.49 us | p50=   61.49 us | p95=   67.75 us | p99=   74.62 us
SeccompTrapPlatform (spin_ns=0)      | mean=   24.26 us | p50=   24.02 us | p95=   25.10 us | p99=   30.66 us
SeccompTrapPlatform (spin_ns=50us)   | mean=    8.62 us | p50=    8.38 us | p95=    9.20 us | p99=   12.55 us
=== arm64 Platform MM Operations (4 KiB, warmup=50, n=500) ===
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
rvisor SeccompTrap (spin_ns=50us)    | syscall=   835.05 ns ( 0.835 us) | writeio=  1018.08 ns | lazy_pf=  4.067 us (mmap+pf=  4.074 us, faults=1024) | eager_mmap= 0.749 us (mmap+pf= 0.757 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 27466.34 ns (27.466 us) | writeio= 28210.29 ns | lazy_pf= 62.429 us (mmap+pf= 62.490 us, faults=1024) | eager_mmap= 0.877 us (mmap+pf= 0.968 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 78122.60 ns (78.123 us) | writeio= 77175.19 ns | lazy_pf= 96.385 us (mmap+pf= 96.490 us, faults=1024) | eager_mmap= 1.006 us (mmap+pf= 1.233 us, faults=0)
##### rc=0
##### runsc_scoreboard run 2 loadavg 1.23 0.50 0.93 1/318 221
--- Column 1: Native Linux ---
native Linux                         | syscall=   131.81 ns ( 0.132 us) | writeio=   149.78 ns | page_fault=  0.065 us (mmap+fault=  0.067 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1171.37 ns ( 1.171 us) | writeio=  1310.36 ns | lazy_pf=  9.529 us (mmap+pf=  9.560 us, faults=1024) | eager_mmap= 2.649 us (mmap+pf= 2.691 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 23114.78 ns (23.115 us) | writeio= 29307.54 ns | lazy_pf= 40.044 us (mmap+pf= 40.109 us, faults=1024) | eager_mmap= 2.280 us (mmap+pf= 2.381 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 79432.60 ns (79.433 us) | writeio= 80377.33 ns | lazy_pf=107.959 us (mmap+pf=108.123 us, faults=1024) | eager_mmap= 2.699 us (mmap+pf= 2.903 us, faults=0)
##### rc=0
##### runsc_scoreboard run 3 loadavg 1.29 0.52 0.93 1/318 290
--- Column 1: Native Linux ---
native Linux                         | syscall=   129.00 ns ( 0.129 us) | writeio=   148.55 ns | page_fault=  0.074 us (mmap+fault=  0.076 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=   818.91 ns ( 0.819 us) | writeio=  1007.88 ns | lazy_pf=  5.680 us (mmap+pf=  5.686 us, faults=1024) | eager_mmap= 1.625 us (mmap+pf= 1.635 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 27400.62 ns (27.401 us) | writeio= 28236.69 ns | lazy_pf= 64.966 us (mmap+pf= 65.025 us, faults=1024) | eager_mmap= 2.137 us (mmap+pf= 2.233 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 76251.93 ns (76.252 us) | writeio= 82650.03 ns | lazy_pf=105.061 us (mmap+pf=105.217 us, faults=1024) | eager_mmap= 1.668 us (mmap+pf= 1.874 us, faults=0)
##### rc=0
##### runsc_scoreboard run 4 loadavg 1.27 0.53 0.93 1/318 359
--- Column 1: Native Linux ---
native Linux                         | syscall=   162.15 ns ( 0.162 us) | writeio=   181.49 ns | page_fault=  0.066 us (mmap+fault=  0.068 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=   821.83 ns ( 0.822 us) | writeio=  1028.95 ns | lazy_pf=  6.917 us (mmap+pf=  6.923 us, faults=1024) | eager_mmap= 1.772 us (mmap+pf= 1.781 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 27866.68 ns (27.867 us) | writeio= 28089.36 ns | lazy_pf= 62.478 us (mmap+pf= 62.534 us, faults=1024) | eager_mmap= 0.891 us (mmap+pf= 0.978 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 78182.51 ns (78.183 us) | writeio= 77825.14 ns | lazy_pf=103.439 us (mmap+pf=103.594 us, faults=1024) | eager_mmap= 1.352 us (mmap+pf= 1.552 us, faults=0)
##### rc=0
##### runsc_scoreboard run 5 loadavg 1.25 0.54 0.93 1/318 428
--- Column 1: Native Linux ---
native Linux                         | syscall=   131.70 ns ( 0.132 us) | writeio=   146.77 ns | page_fault=  0.069 us (mmap+fault=  0.071 us)
--- Column 2: gVisor runsc ---
runsc                                | empty (runsc not installed on this host)
--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=   816.86 ns ( 0.817 us) | writeio=  1002.67 ns | lazy_pf=  4.547 us (mmap+pf=  4.553 us, faults=1024) | eager_mmap= 0.715 us (mmap+pf= 0.741 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 27432.43 ns (27.432 us) | writeio= 28287.26 ns | lazy_pf= 62.914 us (mmap+pf= 62.972 us, faults=1024) | eager_mmap= 1.153 us (mmap+pf= 1.243 us, faults=0)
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

<details><summary>Raw output, all five runs (`e8d4187`), verbatim from the comment</summary>

```text
e8d4187 [platform] BENCHMARKS.md: re-record arm64 scoreboard and dirty_pages at 06e5555 after review
=== SCOREBOARD RUN 1 ===
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:49:1
   |
49 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
   | ^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
warning: unused workspace dependency `rvisor-warden-gpu`
  --> Cargo.toml:35:1
   |
35 | rvisor-warden-gpu = { path = "crates/rvisor-warden-gpu" }
   | ^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-gpu`
warning: unused workspace dependency `rvisor-warden-guestfs`
  --> Cargo.toml:36:1
   |
36 | rvisor-warden-guestfs = { path = "crates/rvisor-warden-guestfs" }
   | ^^^^^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-guestfs`
warning: workspace (manifest) generated 3 warnings
    Finished `bench` profile [optimized] target(s) in 1.04s
     Running benches/runsc_scoreboard.rs (target/release/build/rvisor-kernel-platform/53473434e8eaba67/out/runsc_scoreboard-53473434e8eaba67)
=== 3-Column arm64 Guest Scoreboard (native Linux | runsc | rvisor) ===
host: Linux 7.0.0-1018-aws | 4 CPUs | page 4096 B | THP enabled always [madvise] never | shmem_enabled always within_size advise [never] deny force
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 3992 bytes)
runsc comparator: runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 getpid (500 warmup) | writeio 20000 x 16 B write(2) to /dev/null (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)
noop (start-up): not timed here; the shim skips process set-up, see `cargo xtask bench runtime`

--- Column 1: Native Linux ---
native Linux                         | syscall=   219.91 ns ( 0.220 us) | writeio=   265.27 ns | page_fault=  1.336 us (mmap+fault=  1.340 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  3944.04 ns ( 3.944 us) | writeio=  4674.78 ns | page_fault=  2.075 us (mmap+fault=  2.128 us)
runsc --platform=kvm (nesting unknown (no arm64 check)) | unavailable (syscall=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"), writeio=Err("exit status 128"), pagefault=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"))
runsc --platform=ptrace              | syscall= 20210.82 ns (20.211 us) | writeio= 21245.00 ns | page_fault=  1.952 us (mmap+fault=  2.016 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  2273.07 ns ( 2.273 us) | writeio=  2639.59 ns | lazy_pf= 10.520 us (mmap+pf= 10.533 us, faults=1024) | eager_mmap= 1.932 us (mmap+pf= 1.958 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall=  9819.49 ns ( 9.819 us) | writeio= 10465.77 ns | lazy_pf= 26.140 us (mmap+pf= 26.182 us, faults=1024) | eager_mmap= 1.832 us (mmap+pf= 1.880 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 30473.18 ns (30.473 us) | writeio= 27508.28 ns | lazy_pf= 47.997 us (mmap+pf= 48.073 us, faults=1024) | eager_mmap= 1.868 us (mmap+pf= 1.982 us, faults=0)
=== SCOREBOARD RUN 2 ===
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:49:1
   |
49 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
   | ^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
warning: unused workspace dependency `rvisor-warden-gpu`
  --> Cargo.toml:35:1
   |
35 | rvisor-warden-gpu = { path = "crates/rvisor-warden-gpu" }
   | ^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-gpu`
warning: unused workspace dependency `rvisor-warden-guestfs`
  --> Cargo.toml:36:1
   |
36 | rvisor-warden-guestfs = { path = "crates/rvisor-warden-guestfs" }
   | ^^^^^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-guestfs`
warning: workspace (manifest) generated 3 warnings
    Finished `bench` profile [optimized] target(s) in 0.03s
     Running benches/runsc_scoreboard.rs (target/release/build/rvisor-kernel-platform/53473434e8eaba67/out/runsc_scoreboard-53473434e8eaba67)
=== 3-Column arm64 Guest Scoreboard (native Linux | runsc | rvisor) ===
host: Linux 7.0.0-1018-aws | 4 CPUs | page 4096 B | THP enabled always [madvise] never | shmem_enabled always within_size advise [never] deny force
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 3992 bytes)
runsc comparator: runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 getpid (500 warmup) | writeio 20000 x 16 B write(2) to /dev/null (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)
noop (start-up): not timed here; the shim skips process set-up, see `cargo xtask bench runtime`

--- Column 1: Native Linux ---
native Linux                         | syscall=   217.80 ns ( 0.218 us) | writeio=   262.55 ns | page_fault=  1.354 us (mmap+fault=  1.358 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  3949.31 ns ( 3.949 us) | writeio=  4771.90 ns | page_fault=  2.115 us (mmap+fault=  2.179 us)
runsc --platform=kvm (nesting unknown (no arm64 check)) | unavailable (syscall=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"), writeio=Err("exit status 128"), pagefault=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"))
runsc --platform=ptrace              | syscall= 20080.31 ns (20.080 us) | writeio= 21236.48 ns | page_fault=  2.185 us (mmap+fault=  2.243 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  2362.76 ns ( 2.363 us) | writeio=  2655.14 ns | lazy_pf= 10.453 us (mmap+pf= 10.474 us, faults=1024) | eager_mmap= 1.818 us (mmap+pf= 1.848 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall=  9976.10 ns ( 9.976 us) | writeio= 10567.35 ns | lazy_pf= 26.308 us (mmap+pf= 26.342 us, faults=1024) | eager_mmap= 1.959 us (mmap+pf= 2.015 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 30134.32 ns (30.134 us) | writeio= 27165.59 ns | lazy_pf= 63.650 us (mmap+pf= 63.740 us, faults=1024) | eager_mmap= 1.800 us (mmap+pf= 1.914 us, faults=0)
=== SCOREBOARD RUN 3 ===
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:49:1
   |
49 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
   | ^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
warning: unused workspace dependency `rvisor-warden-gpu`
  --> Cargo.toml:35:1
   |
35 | rvisor-warden-gpu = { path = "crates/rvisor-warden-gpu" }
   | ^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-gpu`
warning: unused workspace dependency `rvisor-warden-guestfs`
  --> Cargo.toml:36:1
   |
36 | rvisor-warden-guestfs = { path = "crates/rvisor-warden-guestfs" }
   | ^^^^^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-guestfs`
warning: workspace (manifest) generated 3 warnings
    Finished `bench` profile [optimized] target(s) in 0.03s
     Running benches/runsc_scoreboard.rs (target/release/build/rvisor-kernel-platform/53473434e8eaba67/out/runsc_scoreboard-53473434e8eaba67)
=== 3-Column arm64 Guest Scoreboard (native Linux | runsc | rvisor) ===
host: Linux 7.0.0-1018-aws | 4 CPUs | page 4096 B | THP enabled always [madvise] never | shmem_enabled always within_size advise [never] deny force
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 3992 bytes)
runsc comparator: runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 getpid (500 warmup) | writeio 20000 x 16 B write(2) to /dev/null (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)
noop (start-up): not timed here; the shim skips process set-up, see `cargo xtask bench runtime`

--- Column 1: Native Linux ---
native Linux                         | syscall=   218.64 ns ( 0.219 us) | writeio=   263.23 ns | page_fault=  1.399 us (mmap+fault=  1.402 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  3761.68 ns ( 3.762 us) | writeio=  4451.62 ns | page_fault=  2.207 us (mmap+fault=  2.368 us)
runsc --platform=kvm (nesting unknown (no arm64 check)) | unavailable (syscall=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"), writeio=Err("exit status 128"), pagefault=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"))
runsc --platform=ptrace              | syscall= 20356.67 ns (20.357 us) | writeio= 21087.37 ns | page_fault=  2.249 us (mmap+fault=  2.306 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  2379.46 ns ( 2.379 us) | writeio=  2672.10 ns | lazy_pf= 10.371 us (mmap+pf= 10.397 us, faults=1024) | eager_mmap= 1.800 us (mmap+pf= 1.824 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall=  9912.55 ns ( 9.913 us) | writeio= 10221.17 ns | lazy_pf= 26.593 us (mmap+pf= 26.627 us, faults=1024) | eager_mmap= 2.012 us (mmap+pf= 2.065 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 30183.42 ns (30.183 us) | writeio= 29217.43 ns | lazy_pf= 55.291 us (mmap+pf= 55.383 us, faults=1024) | eager_mmap= 1.802 us (mmap+pf= 1.908 us, faults=0)
=== SCOREBOARD RUN 4 ===
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:49:1
   |
49 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
   | ^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
warning: unused workspace dependency `rvisor-warden-gpu`
  --> Cargo.toml:35:1
   |
35 | rvisor-warden-gpu = { path = "crates/rvisor-warden-gpu" }
   | ^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-gpu`
warning: unused workspace dependency `rvisor-warden-guestfs`
  --> Cargo.toml:36:1
   |
36 | rvisor-warden-guestfs = { path = "crates/rvisor-warden-guestfs" }
   | ^^^^^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-guestfs`
warning: workspace (manifest) generated 3 warnings
    Finished `bench` profile [optimized] target(s) in 0.03s
     Running benches/runsc_scoreboard.rs (target/release/build/rvisor-kernel-platform/53473434e8eaba67/out/runsc_scoreboard-53473434e8eaba67)
=== 3-Column arm64 Guest Scoreboard (native Linux | runsc | rvisor) ===
host: Linux 7.0.0-1018-aws | 4 CPUs | page 4096 B | THP enabled always [madvise] never | shmem_enabled always within_size advise [never] deny force
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 3992 bytes)
runsc comparator: runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 getpid (500 warmup) | writeio 20000 x 16 B write(2) to /dev/null (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)
noop (start-up): not timed here; the shim skips process set-up, see `cargo xtask bench runtime`

--- Column 1: Native Linux ---
native Linux                         | syscall=   218.11 ns ( 0.218 us) | writeio=   262.40 ns | page_fault=  1.325 us (mmap+fault=  1.329 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  3694.78 ns ( 3.695 us) | writeio=  4551.16 ns | page_fault=  2.245 us (mmap+fault=  2.290 us)
runsc --platform=kvm (nesting unknown (no arm64 check)) | unavailable (syscall=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"), writeio=Err("exit status 128"), pagefault=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"))
runsc --platform=ptrace              | syscall= 19870.98 ns (19.871 us) | writeio= 20927.97 ns | page_fault=  2.216 us (mmap+fault=  2.285 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  2291.61 ns ( 2.292 us) | writeio=  2686.56 ns | lazy_pf= 10.505 us (mmap+pf= 10.525 us, faults=1024) | eager_mmap= 1.922 us (mmap+pf= 1.948 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall=  9866.37 ns ( 9.866 us) | writeio= 10490.41 ns | lazy_pf= 26.112 us (mmap+pf= 26.141 us, faults=1024) | eager_mmap= 2.014 us (mmap+pf= 2.066 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 26320.23 ns (26.320 us) | writeio= 31739.59 ns | lazy_pf= 44.292 us (mmap+pf= 44.375 us, faults=1024) | eager_mmap= 1.829 us (mmap+pf= 1.929 us, faults=0)
=== SCOREBOARD RUN 5 ===
warning: unused workspace dependency `rvisor-infra-data`
  --> Cargo.toml:49:1
   |
49 | rvisor-infra-data = { path = "crates/rvisor-infra-data" }
   | ^^^^^^^^^^^^^^^^^
   |
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
warning: unused workspace dependency `rvisor-warden-gpu`
  --> Cargo.toml:35:1
   |
35 | rvisor-warden-gpu = { path = "crates/rvisor-warden-gpu" }
   | ^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-gpu`
warning: unused workspace dependency `rvisor-warden-guestfs`
  --> Cargo.toml:36:1
   |
36 | rvisor-warden-guestfs = { path = "crates/rvisor-warden-guestfs" }
   | ^^^^^^^^^^^^^^^^^^^^^
   |
help: consider removing the workspace dependency `rvisor-warden-guestfs`
warning: workspace (manifest) generated 3 warnings
    Finished `bench` profile [optimized] target(s) in 0.03s
     Running benches/runsc_scoreboard.rs (target/release/build/rvisor-kernel-platform/53473434e8eaba67/out/runsc_scoreboard-53473434e8eaba67)
=== 3-Column arm64 Guest Scoreboard (native Linux | runsc | rvisor) ===
host: Linux 7.0.0-1018-aws | 4 CPUs | page 4096 B | THP enabled always [madvise] never | shmem_enabled always within_size advise [never] deny force
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 3992 bytes)
runsc comparator: runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 getpid (500 warmup) | writeio 20000 x 16 B write(2) to /dev/null (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)
noop (start-up): not timed here; the shim skips process set-up, see `cargo xtask bench runtime`

--- Column 1: Native Linux ---
native Linux                         | syscall=   218.32 ns ( 0.218 us) | writeio=   263.28 ns | page_fault=  1.462 us (mmap+fault=  1.465 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  3834.50 ns ( 3.834 us) | writeio=  4566.04 ns | page_fault=  2.204 us (mmap+fault=  2.511 us)
runsc --platform=kvm (nesting unknown (no arm64 check)) | unavailable (syscall=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"), writeio=Err("exit status 128"), pagefault=Err("exit status 128: creating container: cannot create sandbox: cannot create sandbox process: opening device file for platform \"kvm\": error opening /dev/kvm: no such file or directory"))
runsc --platform=ptrace              | syscall= 20336.00 ns (20.336 us) | writeio= 20848.99 ns | page_fault=  2.168 us (mmap+fault=  2.226 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  2353.07 ns ( 2.353 us) | writeio=  2698.98 ns | lazy_pf= 10.631 us (mmap+pf= 10.656 us, faults=1024) | eager_mmap= 1.829 us (mmap+pf= 1.854 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall= 10050.17 ns (10.050 us) | writeio= 10347.72 ns | lazy_pf= 26.385 us (mmap+pf= 26.419 us, faults=1024) | eager_mmap= 1.941 us (mmap+pf= 1.994 us, faults=0)
rvisor KvmPlatform                   | skipped (no arm64 KvmPlatform yet)
rvisor PtracePlatform                | syscall= 30398.86 ns (30.399 us) | writeio= 29985.09 ns | lazy_pf= 43.562 us (mmap+pf= 43.638 us, faults=1024) | eager_mmap= 1.792 us (mmap+pf= 1.891 us, faults=0)
```

</details>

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

<details><summary>Raw output, all five runs (`06e5555`)</summary>

```text
##### dirty_pages run 1 loadavg 1.23 0.55 0.93 1/318 497
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     15.4 us ( 265.2 Mp/s) | scan:     11.7 us ( 348.8 Mp/s) |  1.32x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     18.2 us ( 225.1 Mp/s) | scan:     13.5 us ( 302.5 Mp/s) |  1.34x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     15.7 us ( 260.1 Mp/s) | scan:     17.3 us ( 236.7 Mp/s) |  0.91x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     14.5 us ( 282.6 Mp/s) | scan:     12.9 us ( 316.5 Mp/s) |  1.12x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     14.5 us ( 283.2 Mp/s) | scan:     17.2 us ( 237.7 Mp/s) |  0.84x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     10.9 us ( 375.8 Mp/s) | scan:      0.3 us (13606.2 Mp/s) | 36.20x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     11.2 us ( 364.7 Mp/s) | scan:      5.2 us ( 784.1 Mp/s) |  2.15x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     11.3 us ( 362.6 Mp/s) | scan:      9.5 us ( 431.5 Mp/s) |  1.19x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     11.4 us ( 358.3 Mp/s) | scan:      2.9 us (1420.6 Mp/s) |  3.96x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     14.3 us ( 285.7 Mp/s) | scan:     10.5 us ( 388.9 Mp/s) |  1.36x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     10.3 us ( 399.2 Mp/s) | scan:      0.4 us (11504.2 Mp/s) | 28.82x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     10.6 us ( 386.1 Mp/s) | scan:      5.3 us ( 768.6 Mp/s) |  1.99x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     10.5 us ( 390.4 Mp/s) | scan:      9.2 us ( 443.0 Mp/s) |  1.13x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     11.3 us ( 363.8 Mp/s) | scan:      3.4 us (1207.9 Mp/s) |  3.32x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     14.0 us ( 291.6 Mp/s) | scan:     10.4 us ( 393.0 Mp/s) |  1.35x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     65.0 us ( 252.2 Mp/s) | scan:     48.5 us ( 337.6 Mp/s) |  1.34x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:     67.4 us ( 243.0 Mp/s) | scan:     52.3 us ( 313.5 Mp/s) |  1.29x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:     59.6 us ( 275.0 Mp/s) | scan:     67.7 us ( 242.0 Mp/s) |  0.88x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:     55.4 us ( 295.9 Mp/s) | scan:     49.4 us ( 331.9 Mp/s) |  1.12x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:     61.4 us ( 266.8 Mp/s) | scan:     72.2 us ( 227.0 Mp/s) |  0.85x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     42.6 us ( 384.8 Mp/s) | scan:      0.4 us (42099.9 Mp/s) | 109.39x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     44.7 us ( 366.4 Mp/s) | scan:     20.9 us ( 783.6 Mp/s) |  2.14x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     44.4 us ( 369.1 Mp/s) | scan:     37.9 us ( 432.0 Mp/s) |  1.17x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     45.6 us ( 359.2 Mp/s) | scan:     10.5 us (1556.4 Mp/s) |  4.33x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:     61.7 us ( 265.4 Mp/s) | scan:     41.8 us ( 392.4 Mp/s) |  1.48x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     40.4 us ( 405.8 Mp/s) | scan:      0.4 us (43401.3 Mp/s) | 106.95x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     41.0 us ( 399.2 Mp/s) | scan:     20.3 us ( 805.7 Mp/s) |  2.02x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     41.5 us ( 394.5 Mp/s) | scan:     37.8 us ( 433.1 Mp/s) |  1.10x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     43.1 us ( 380.4 Mp/s) | scan:     11.1 us (1475.2 Mp/s) |  3.88x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:     58.6 us ( 279.8 Mp/s) | scan:     40.9 us ( 400.2 Mp/s) |  1.43x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
##### dirty_pages run 2 loadavg 1.23 0.55 0.93 1/318 511
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     13.7 us ( 299.1 Mp/s) | scan:     10.7 us ( 381.3 Mp/s) |  1.27x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     15.0 us ( 273.7 Mp/s) | scan:     11.7 us ( 351.5 Mp/s) |  1.28x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     17.3 us ( 236.1 Mp/s) | scan:     18.6 us ( 220.1 Mp/s) |  0.93x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     15.6 us ( 263.3 Mp/s) | scan:     12.7 us ( 322.2 Mp/s) |  1.22x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     14.6 us ( 281.0 Mp/s) | scan:     16.8 us ( 244.5 Mp/s) |  0.87x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     10.8 us ( 380.5 Mp/s) | scan:      0.4 us (10435.7 Mp/s) | 27.43x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     11.1 us ( 368.6 Mp/s) | scan:      5.2 us ( 785.6 Mp/s) |  2.13x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     11.2 us ( 364.9 Mp/s) | scan:      9.5 us ( 432.9 Mp/s) |  1.19x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     11.5 us ( 355.9 Mp/s) | scan:      2.9 us (1419.6 Mp/s) |  3.99x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     14.4 us ( 283.9 Mp/s) | scan:     10.4 us ( 393.7 Mp/s) |  1.39x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     10.2 us ( 402.1 Mp/s) | scan:      0.8 us (5349.9 Mp/s) | 13.31x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     10.6 us ( 386.9 Mp/s) | scan:      5.3 us ( 776.9 Mp/s) |  2.01x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     10.7 us ( 381.3 Mp/s) | scan:      9.4 us ( 436.1 Mp/s) |  1.14x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     10.9 us ( 374.9 Mp/s) | scan:      3.5 us (1168.9 Mp/s) |  3.12x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     14.0 us ( 293.1 Mp/s) | scan:     10.5 us ( 388.3 Mp/s) |  1.32x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     63.6 us ( 257.5 Mp/s) | scan:     47.4 us ( 345.6 Mp/s) |  1.34x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:     70.0 us ( 234.2 Mp/s) | scan:     53.8 us ( 304.6 Mp/s) |  1.30x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:     64.1 us ( 255.4 Mp/s) | scan:     70.6 us ( 232.1 Mp/s) |  0.91x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:     56.9 us ( 287.9 Mp/s) | scan:     48.9 us ( 334.7 Mp/s) |  1.16x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:     60.5 us ( 271.0 Mp/s) | scan:     69.7 us ( 235.0 Mp/s) |  0.87x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     41.9 us ( 390.8 Mp/s) | scan:      0.4 us (43836.8 Mp/s) | 112.18x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     43.3 us ( 378.2 Mp/s) | scan:     20.3 us ( 807.4 Mp/s) |  2.13x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     43.8 us ( 374.3 Mp/s) | scan:     37.4 us ( 437.8 Mp/s) |  1.17x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     45.3 us ( 362.0 Mp/s) | scan:     10.7 us (1535.0 Mp/s) |  4.24x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:     61.8 us ( 265.2 Mp/s) | scan:     41.1 us ( 398.5 Mp/s) |  1.50x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     39.9 us ( 410.2 Mp/s) | scan:      0.8 us (19889.5 Mp/s) | 48.48x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     41.4 us ( 395.6 Mp/s) | scan:     20.0 us ( 819.3 Mp/s) |  2.07x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     41.7 us ( 392.6 Mp/s) | scan:     38.6 us ( 424.1 Mp/s) |  1.08x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     42.8 us ( 382.8 Mp/s) | scan:     11.6 us (1415.2 Mp/s) |  3.70x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:     58.2 us ( 281.4 Mp/s) | scan:     41.3 us ( 397.0 Mp/s) |  1.41x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
##### dirty_pages run 3 loadavg 1.23 0.55 0.93 1/318 525
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     13.7 us ( 298.9 Mp/s) | scan:     10.6 us ( 388.1 Mp/s) |  1.30x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     14.7 us ( 279.5 Mp/s) | scan:     11.6 us ( 354.0 Mp/s) |  1.27x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     16.8 us ( 243.7 Mp/s) | scan:     18.1 us ( 226.3 Mp/s) |  0.93x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     15.2 us ( 268.9 Mp/s) | scan:     13.0 us ( 314.0 Mp/s) |  1.17x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     14.5 us ( 281.7 Mp/s) | scan:     16.7 us ( 246.0 Mp/s) |  0.87x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     10.6 us ( 387.8 Mp/s) | scan:      0.3 us (13531.3 Mp/s) | 34.89x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     11.2 us ( 366.5 Mp/s) | scan:      5.2 us ( 784.3 Mp/s) |  2.14x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     11.2 us ( 365.8 Mp/s) | scan:      9.3 us ( 439.4 Mp/s) |  1.20x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     11.5 us ( 356.5 Mp/s) | scan:      2.8 us (1453.6 Mp/s) |  4.08x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     14.8 us ( 277.6 Mp/s) | scan:     11.5 us ( 355.5 Mp/s) |  1.28x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     10.8 us ( 380.3 Mp/s) | scan:      0.8 us (5215.0 Mp/s) | 13.71x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     10.6 us ( 386.8 Mp/s) | scan:      5.2 us ( 793.3 Mp/s) |  2.05x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     10.5 us ( 391.7 Mp/s) | scan:      9.3 us ( 440.1 Mp/s) |  1.12x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     10.9 us ( 374.1 Mp/s) | scan:      3.4 us (1191.0 Mp/s) |  3.18x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     14.0 us ( 292.1 Mp/s) | scan:     10.5 us ( 389.5 Mp/s) |  1.33x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     62.4 us ( 262.8 Mp/s) | scan:     46.5 us ( 352.2 Mp/s) |  1.34x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:     69.0 us ( 237.3 Mp/s) | scan:     55.1 us ( 297.2 Mp/s) |  1.25x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:     63.3 us ( 258.9 Mp/s) | scan:     71.0 us ( 230.7 Mp/s) |  0.89x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:     57.2 us ( 286.4 Mp/s) | scan:     49.9 us ( 328.6 Mp/s) |  1.15x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:     59.5 us ( 275.6 Mp/s) | scan:     68.0 us ( 240.8 Mp/s) |  0.87x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     42.1 us ( 389.2 Mp/s) | scan:      0.4 us (43545.5 Mp/s) | 111.87x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     43.4 us ( 377.9 Mp/s) | scan:     20.0 us ( 819.4 Mp/s) |  2.17x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     44.6 us ( 367.3 Mp/s) | scan:     38.5 us ( 425.9 Mp/s) |  1.16x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     45.7 us ( 358.7 Mp/s) | scan:     10.5 us (1562.1 Mp/s) |  4.36x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:     59.3 us ( 276.4 Mp/s) | scan:     41.1 us ( 398.4 Mp/s) |  1.44x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     40.2 us ( 407.6 Mp/s) | scan:      0.9 us (18591.8 Mp/s) | 45.61x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     41.3 us ( 397.2 Mp/s) | scan:     20.4 us ( 803.6 Mp/s) |  2.02x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     42.6 us ( 384.8 Mp/s) | scan:     37.4 us ( 438.5 Mp/s) |  1.14x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     43.1 us ( 379.9 Mp/s) | scan:     11.4 us (1438.5 Mp/s) |  3.79x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:     58.6 us ( 279.6 Mp/s) | scan:     40.8 us ( 401.3 Mp/s) |  1.44x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
##### dirty_pages run 4 loadavg 1.23 0.55 0.93 1/318 539
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     13.7 us ( 299.4 Mp/s) | scan:     10.4 us ( 392.9 Mp/s) |  1.31x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     14.4 us ( 283.8 Mp/s) | scan:     11.5 us ( 355.1 Mp/s) |  1.25x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     16.2 us ( 253.0 Mp/s) | scan:     17.6 us ( 232.1 Mp/s) |  0.92x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     15.1 us ( 271.9 Mp/s) | scan:     12.9 us ( 317.3 Mp/s) |  1.17x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     14.5 us ( 282.6 Mp/s) | scan:     16.6 us ( 247.2 Mp/s) |  0.87x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     10.6 us ( 384.8 Mp/s) | scan:      0.3 us (13914.2 Mp/s) | 36.16x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     11.3 us ( 363.4 Mp/s) | scan:      5.3 us ( 779.4 Mp/s) |  2.15x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     11.1 us ( 370.5 Mp/s) | scan:      9.4 us ( 435.7 Mp/s) |  1.18x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     11.4 us ( 358.2 Mp/s) | scan:      2.9 us (1391.3 Mp/s) |  3.88x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     14.3 us ( 286.3 Mp/s) | scan:     10.6 us ( 388.1 Mp/s) |  1.36x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     10.2 us ( 402.6 Mp/s) | scan:      0.8 us (4846.2 Mp/s) | 12.04x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     10.8 us ( 380.9 Mp/s) | scan:      5.3 us ( 769.5 Mp/s) |  2.02x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     10.6 us ( 386.1 Mp/s) | scan:      9.6 us ( 427.1 Mp/s) |  1.11x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     10.9 us ( 376.8 Mp/s) | scan:      3.4 us (1207.2 Mp/s) |  3.20x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     13.9 us ( 294.5 Mp/s) | scan:     10.5 us ( 390.2 Mp/s) |  1.32x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     61.5 us ( 266.6 Mp/s) | scan:     47.0 us ( 348.4 Mp/s) |  1.31x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:     68.7 us ( 238.4 Mp/s) | scan:     53.2 us ( 308.1 Mp/s) |  1.29x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:     63.1 us ( 259.7 Mp/s) | scan:     70.6 us ( 231.9 Mp/s) |  0.89x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:     57.1 us ( 287.1 Mp/s) | scan:     49.2 us ( 332.8 Mp/s) |  1.16x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:     62.5 us ( 262.0 Mp/s) | scan:     71.9 us ( 228.0 Mp/s) |  0.87x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     42.5 us ( 385.4 Mp/s) | scan:      0.4 us (37236.4 Mp/s) | 96.61x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     45.2 us ( 362.2 Mp/s) | scan:     20.4 us ( 803.8 Mp/s) |  2.22x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     43.3 us ( 378.5 Mp/s) | scan:     37.5 us ( 436.9 Mp/s) |  1.15x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     45.2 us ( 362.4 Mp/s) | scan:     10.5 us (1560.9 Mp/s) |  4.31x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:     60.8 us ( 269.4 Mp/s) | scan:     41.3 us ( 397.0 Mp/s) |  1.47x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     39.9 us ( 410.7 Mp/s) | scan:      0.9 us (17640.9 Mp/s) | 42.95x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     41.0 us ( 399.3 Mp/s) | scan:     20.3 us ( 805.5 Mp/s) |  2.02x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     42.0 us ( 390.2 Mp/s) | scan:     36.9 us ( 443.5 Mp/s) |  1.14x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     43.2 us ( 379.6 Mp/s) | scan:     11.1 us (1475.8 Mp/s) |  3.89x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:     58.5 us ( 280.0 Mp/s) | scan:     41.3 us ( 396.5 Mp/s) |  1.42x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
##### dirty_pages run 5 loadavg 1.23 0.55 0.93 1/318 553
=== Non-destructive dirty scan: /proc/self/pagemap pread(2048) vs PAGEMAP_SCAN ioctl ===
16 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     13.6 us ( 300.9 Mp/s) | scan:     10.5 us ( 388.9 Mp/s) |  1.29x
16 MiB | PrivateFile | 1%_sparse   | dirty=   41 | pread:     14.6 us ( 280.3 Mp/s) | scan:     11.6 us ( 354.5 Mp/s) |  1.26x
16 MiB | PrivateFile | 25%_strided | dirty= 1024 | pread:     16.2 us ( 253.3 Mp/s) | scan:     17.8 us ( 230.1 Mp/s) |  0.91x
16 MiB | PrivateFile | 25%_contig  | dirty= 1024 | pread:     15.1 us ( 271.3 Mp/s) | scan:     12.8 us ( 320.7 Mp/s) |  1.18x
16 MiB | PrivateFile | 100%_dense  | dirty= 4096 | pread:     14.4 us ( 284.1 Mp/s) | scan:     16.7 us ( 244.8 Mp/s) |  0.86x
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     10.7 us ( 383.6 Mp/s) | scan:      0.3 us (13634.2 Mp/s) | 35.54x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:     11.2 us ( 365.8 Mp/s) | scan:      5.3 us ( 773.2 Mp/s) |  2.11x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     11.2 us ( 365.4 Mp/s) | scan:      9.4 us ( 434.9 Mp/s) |  1.19x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     11.5 us ( 357.2 Mp/s) | scan:      2.9 us (1417.0 Mp/s) |  3.97x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     14.4 us ( 283.6 Mp/s) | scan:     10.5 us ( 389.0 Mp/s) |  1.37x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     10.0 us ( 408.1 Mp/s) | scan:      0.6 us (6523.2 Mp/s) | 15.98x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:     10.6 us ( 385.6 Mp/s) | scan:      5.2 us ( 785.6 Mp/s) |  2.04x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     10.5 us ( 388.9 Mp/s) | scan:      9.4 us ( 434.4 Mp/s) |  1.12x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     10.9 us ( 377.2 Mp/s) | scan:      3.5 us (1162.9 Mp/s) |  3.08x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     14.0 us ( 293.3 Mp/s) | scan:     10.6 us ( 386.9 Mp/s) |  1.32x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:     63.7 us ( 257.2 Mp/s) | scan:     47.5 us ( 344.6 Mp/s) |  1.34x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:     69.9 us ( 234.5 Mp/s) | scan:     54.6 us ( 300.3 Mp/s) |  1.28x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:     62.1 us ( 263.9 Mp/s) | scan:     70.0 us ( 234.1 Mp/s) |  0.89x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:     61.5 us ( 266.4 Mp/s) | scan:     51.6 us ( 317.5 Mp/s) |  1.19x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:     61.9 us ( 264.7 Mp/s) | scan:     71.4 us ( 229.6 Mp/s) |  0.87x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     42.6 us ( 384.8 Mp/s) | scan:      0.4 us (46370.2 Mp/s) | 120.51x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     44.1 us ( 371.7 Mp/s) | scan:     21.6 us ( 759.5 Mp/s) |  2.04x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     45.1 us ( 363.0 Mp/s) | scan:     38.0 us ( 431.2 Mp/s) |  1.19x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     46.1 us ( 355.5 Mp/s) | scan:     10.7 us (1531.6 Mp/s) |  4.31x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:     60.6 us ( 270.4 Mp/s) | scan:     41.1 us ( 399.0 Mp/s) |  1.48x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     39.6 us ( 414.0 Mp/s) | scan:      0.7 us (23918.2 Mp/s) | 57.77x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     41.1 us ( 398.7 Mp/s) | scan:     20.1 us ( 813.4 Mp/s) |  2.04x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     41.9 us ( 391.4 Mp/s) | scan:     36.9 us ( 444.0 Mp/s) |  1.13x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     43.3 us ( 378.3 Mp/s) | scan:     11.1 us (1474.1 Mp/s) |  3.90x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:     57.8 us ( 283.7 Mp/s) | scan:     41.0 us ( 399.9 Mp/s) |  1.41x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)
##### rc=0
```

</details>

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
16 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:      6.0 us ( 681.9 Mp/s) | scan:      0.6 us (6772.4 Mp/s) |  9.93x
16 MiB | PrivateAnon | 1%_sparse   | dirty=   41 | pread:      7.7 us ( 533.3 Mp/s) | scan:      4.5 us ( 910.5 Mp/s) |  1.71x
16 MiB | PrivateAnon | 25%_strided | dirty= 1024 | pread:     17.5 us ( 234.7 Mp/s) | scan:     17.6 us ( 233.3 Mp/s) |  0.99x
16 MiB | PrivateAnon | 25%_contig  | dirty= 1024 | pread:     15.9 us ( 257.9 Mp/s) | scan:      9.6 us ( 424.7 Mp/s) |  1.65x
16 MiB | PrivateAnon | 100%_dense  | dirty= 4096 | pread:     48.5 us (  84.4 Mp/s) | scan:     35.8 us ( 114.5 Mp/s) |  1.36x
16 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:      5.1 us ( 802.3 Mp/s) | scan:      0.6 us (6831.8 Mp/s) |  8.51x
16 MiB | SharedMemfd | 1%_sparse   | dirty=   41 | pread:      7.2 us ( 569.4 Mp/s) | scan:      4.4 us ( 922.0 Mp/s) |  1.62x
16 MiB | SharedMemfd | 25%_strided | dirty= 1024 | pread:     16.4 us ( 250.1 Mp/s) | scan:     17.3 us ( 236.7 Mp/s) |  0.95x
16 MiB | SharedMemfd | 25%_contig  | dirty= 1024 | pread:     15.4 us ( 266.2 Mp/s) | scan:     10.2 us ( 402.5 Mp/s) |  1.51x
16 MiB | SharedMemfd | 100%_dense  | dirty= 4096 | pread:     48.0 us (  85.4 Mp/s) | scan:     37.2 us ( 110.0 Mp/s) |  1.29x
64 MiB | PrivateFile | 0%_clean    | dirty=    0 | pread:    132.3 us ( 123.8 Mp/s) | scan:    108.9 us ( 150.5 Mp/s) |  1.22x
64 MiB | PrivateFile | 1%_sparse   | dirty=  164 | pread:    137.5 us ( 119.1 Mp/s) | scan:    119.1 us ( 137.6 Mp/s) |  1.15x
64 MiB | PrivateFile | 25%_strided | dirty= 4096 | pread:    162.9 us ( 100.6 Mp/s) | scan:    186.3 us (  88.0 Mp/s) |  0.87x
64 MiB | PrivateFile | 25%_contig  | dirty= 4096 | pread:    140.0 us ( 117.1 Mp/s) | scan:    139.4 us ( 117.5 Mp/s) |  1.00x
64 MiB | PrivateFile | 100%_dense  | dirty=16384 | pread:    217.0 us (  75.5 Mp/s) | scan:    316.6 us (  51.8 Mp/s) |  0.69x
64 MiB | PrivateAnon | 0%_clean    | dirty=    0 | pread:     23.5 us ( 696.6 Mp/s) | scan:      1.0 us (15731.8 Mp/s) | 22.58x
64 MiB | PrivateAnon | 1%_sparse   | dirty=  164 | pread:     31.5 us ( 520.4 Mp/s) | scan:     15.2 us (1078.2 Mp/s) |  2.07x
64 MiB | PrivateAnon | 25%_strided | dirty= 4096 | pread:     71.8 us ( 228.3 Mp/s) | scan:     72.3 us ( 226.7 Mp/s) |  0.99x
64 MiB | PrivateAnon | 25%_contig  | dirty= 4096 | pread:     67.0 us ( 244.7 Mp/s) | scan:     36.8 us ( 445.3 Mp/s) |  1.82x
64 MiB | PrivateAnon | 100%_dense  | dirty=16384 | pread:    214.4 us (  76.4 Mp/s) | scan:    144.4 us ( 113.4 Mp/s) |  1.48x
64 MiB | SharedMemfd | 0%_clean    | dirty=    0 | pread:     21.1 us ( 778.3 Mp/s) | scan:      1.0 us (15840.2 Mp/s) | 20.35x
64 MiB | SharedMemfd | 1%_sparse   | dirty=  164 | pread:     29.1 us ( 562.6 Mp/s) | scan:     15.1 us (1088.1 Mp/s) |  1.93x
64 MiB | SharedMemfd | 25%_strided | dirty= 4096 | pread:     67.5 us ( 242.7 Mp/s) | scan:     71.0 us ( 230.8 Mp/s) |  0.95x
64 MiB | SharedMemfd | 25%_contig  | dirty= 4096 | pread:     63.9 us ( 256.6 Mp/s) | scan:     38.2 us ( 428.4 Mp/s) |  1.67x
64 MiB | SharedMemfd | 100%_dense  | dirty=16384 | pread:    203.0 us (  80.7 Mp/s) | scan:    151.7 us ( 108.0 Mp/s) |  1.34x

=== Linux 6.7+ UFFD_FEATURE_WP_ASYNC + PAGEMAP_SCAN incremental scan ===
16 MiB | PrivateAnon | clean_scan:     3.4 us | 1%_dirty( 41p) scan+rearm:     5.2 us | wp_fault:   456.8 ns/page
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
                                             | spinner traps during window = 7643
1-vCPU getpid throughput (one space)         | aggregate=   0.551 Mtraps/s | per-vCPU=   0.551 Mtraps/s | traps=275276
2-vCPU getpid throughput (one space)         | aggregate=   0.330 Mtraps/s | per-vCPU=   0.165 Mtraps/s | traps=164814
4-vCPU getpid throughput (one space)         | aggregate=   0.294 Mtraps/s | per-vCPU=   0.074 Mtraps/s | traps=147223
8-vCPU getpid throughput (one space)         | aggregate=   0.273 Mtraps/s | per-vCPU=   0.034 Mtraps/s | traps=136711
1-vCPU getpid throughput (one space each)    | aggregate=   0.516 Mtraps/s | per-vCPU=   0.516 Mtraps/s | traps=258249
2-vCPU getpid throughput (one space each)    | aggregate=   1.087 Mtraps/s | per-vCPU=   0.544 Mtraps/s | traps=543745
4-vCPU getpid throughput (one space each)    | aggregate=   2.028 Mtraps/s | per-vCPU=   0.507 Mtraps/s | traps=1014033
8-vCPU getpid throughput (one space each)    | aggregate=   3.792 Mtraps/s | per-vCPU=   0.474 Mtraps/s | traps=1895981

# pair 1, after (b97a151)
load: 15.13 18.88 19.61
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.47 us | p99=    7.75 us | mean=    1.60 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.13 us p99=    8.29 | protect p50=    1.29 us p99=    3.16 | unmap p50=    1.82 us p99=   11.34 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.09 us p99=    8.60 | protect p50=    1.25 us p99=    7.25 | unmap p50=    1.80 us p99=    7.32 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.592 Mtraps/s | per-vCPU=   0.592 Mtraps/s | traps=295953
2-vCPU getpid throughput (one space)         | aggregate=   0.909 Mtraps/s | per-vCPU=   0.454 Mtraps/s | traps=454432
4-vCPU getpid throughput (one space)         | aggregate=   0.969 Mtraps/s | per-vCPU=   0.242 Mtraps/s | traps=484496
8-vCPU getpid throughput (one space)         | aggregate=   0.740 Mtraps/s | per-vCPU=   0.093 Mtraps/s | traps=370022
1-vCPU getpid throughput (one space each)    | aggregate=   0.527 Mtraps/s | per-vCPU=   0.527 Mtraps/s | traps=263394
2-vCPU getpid throughput (one space each)    | aggregate=   1.188 Mtraps/s | per-vCPU=   0.594 Mtraps/s | traps=594145
4-vCPU getpid throughput (one space each)    | aggregate=   2.079 Mtraps/s | per-vCPU=   0.520 Mtraps/s | traps=1039332
8-vCPU getpid throughput (one space each)    | aggregate=   3.787 Mtraps/s | per-vCPU=   0.473 Mtraps/s | traps=1893338

# pair 2, before (c0b4717)
load: 15.36 18.86 19.60
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.51 us | p99=    5.66 us | mean=    1.65 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    4.77 us p99=   20.60 | protect p50=    0.80 us p99=    1.92 | unmap p50=    1.25 us p99=    2.98 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    8.84 us p99=14187.86 | protect p50=    1.17 us p99=210558.55 | unmap p50=    1.77 us p99=68561.44 | n=200
                                             | spinner traps during window = 4807
1-vCPU getpid throughput (one space)         | aggregate=   0.619 Mtraps/s | per-vCPU=   0.619 Mtraps/s | traps=309622
2-vCPU getpid throughput (one space)         | aggregate=   0.348 Mtraps/s | per-vCPU=   0.174 Mtraps/s | traps=174159
4-vCPU getpid throughput (one space)         | aggregate=   0.296 Mtraps/s | per-vCPU=   0.074 Mtraps/s | traps=147934
8-vCPU getpid throughput (one space)         | aggregate=   0.279 Mtraps/s | per-vCPU=   0.035 Mtraps/s | traps=139615
1-vCPU getpid throughput (one space each)    | aggregate=   0.626 Mtraps/s | per-vCPU=   0.626 Mtraps/s | traps=313218
2-vCPU getpid throughput (one space each)    | aggregate=   1.099 Mtraps/s | per-vCPU=   0.549 Mtraps/s | traps=549332
4-vCPU getpid throughput (one space each)    | aggregate=   2.044 Mtraps/s | per-vCPU=   0.511 Mtraps/s | traps=1021948
8-vCPU getpid throughput (one space each)    | aggregate=   3.683 Mtraps/s | per-vCPU=   0.460 Mtraps/s | traps=1841486

# pair 2, after (b97a151)
load: 14.77 18.68 19.54
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.82 us | p99=    3.62 us | mean=    1.96 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.67 us p99=    8.14 | protect p50=    1.61 us p99=    2.81 | unmap p50=    2.25 us p99=    4.54 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.33 us p99=    7.12 | protect p50=    1.33 us p99=    7.84 | unmap p50=    1.99 us p99=    8.91 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.607 Mtraps/s | per-vCPU=   0.607 Mtraps/s | traps=303414
2-vCPU getpid throughput (one space)         | aggregate=   0.987 Mtraps/s | per-vCPU=   0.493 Mtraps/s | traps=493264
4-vCPU getpid throughput (one space)         | aggregate=   0.819 Mtraps/s | per-vCPU=   0.205 Mtraps/s | traps=409737
8-vCPU getpid throughput (one space)         | aggregate=   0.667 Mtraps/s | per-vCPU=   0.083 Mtraps/s | traps=334282
1-vCPU getpid throughput (one space each)    | aggregate=   0.472 Mtraps/s | per-vCPU=   0.472 Mtraps/s | traps=235966
2-vCPU getpid throughput (one space each)    | aggregate=   1.080 Mtraps/s | per-vCPU=   0.540 Mtraps/s | traps=539904
4-vCPU getpid throughput (one space each)    | aggregate=   1.814 Mtraps/s | per-vCPU=   0.454 Mtraps/s | traps=907049
8-vCPU getpid throughput (one space each)    | aggregate=   3.465 Mtraps/s | per-vCPU=   0.433 Mtraps/s | traps=1732606

# pair 3, before (c0b4717)
load: 16.07 18.88 19.60
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.56 us | p99=    4.84 us | mean=    1.82 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    5.72 us p99=   10.77 | protect p50=    1.09 us p99=    1.41 | unmap p50=    1.56 us p99=    2.10 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=   25.61 us p99=111479.96 | protect p50=    1.36 us p99=114190.33 | unmap p50=    2.17 us p99=96600.98 | n=200
                                             | spinner traps during window = 2986
1-vCPU getpid throughput (one space)         | aggregate=   0.452 Mtraps/s | per-vCPU=   0.452 Mtraps/s | traps=226180
2-vCPU getpid throughput (one space)         | aggregate=   0.233 Mtraps/s | per-vCPU=   0.116 Mtraps/s | traps=116261
4-vCPU getpid throughput (one space)         | aggregate=   0.259 Mtraps/s | per-vCPU=   0.065 Mtraps/s | traps=129502
8-vCPU getpid throughput (one space)         | aggregate=   0.266 Mtraps/s | per-vCPU=   0.033 Mtraps/s | traps=133092
1-vCPU getpid throughput (one space each)    | aggregate=   0.478 Mtraps/s | per-vCPU=   0.478 Mtraps/s | traps=238961
2-vCPU getpid throughput (one space each)    | aggregate=   0.681 Mtraps/s | per-vCPU=   0.340 Mtraps/s | traps=340401
4-vCPU getpid throughput (one space each)    | aggregate=   1.588 Mtraps/s | per-vCPU=   0.397 Mtraps/s | traps=794065
8-vCPU getpid throughput (one space each)    | aggregate=   3.714 Mtraps/s | per-vCPU=   0.464 Mtraps/s | traps=1857248

# pair 3, after (b97a151)
load: 18.15 19.27 19.72
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.52 us | p99=    7.82 us | mean=    1.66 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.15 us p99=    8.42 | protect p50=    1.30 us p99=    7.92 | unmap p50=    1.84 us p99=    7.31 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.15 us p99=    7.75 | protect p50=    1.29 us p99=    7.63 | unmap p50=    1.84 us p99=    8.60 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.526 Mtraps/s | per-vCPU=   0.526 Mtraps/s | traps=263111
2-vCPU getpid throughput (one space)         | aggregate=   0.855 Mtraps/s | per-vCPU=   0.428 Mtraps/s | traps=427740
4-vCPU getpid throughput (one space)         | aggregate=   0.772 Mtraps/s | per-vCPU=   0.193 Mtraps/s | traps=386104
8-vCPU getpid throughput (one space)         | aggregate=   0.649 Mtraps/s | per-vCPU=   0.081 Mtraps/s | traps=324729
1-vCPU getpid throughput (one space each)    | aggregate=   0.459 Mtraps/s | per-vCPU=   0.459 Mtraps/s | traps=229736
2-vCPU getpid throughput (one space each)    | aggregate=   0.972 Mtraps/s | per-vCPU=   0.486 Mtraps/s | traps=486185
4-vCPU getpid throughput (one space each)    | aggregate=   2.160 Mtraps/s | per-vCPU=   0.540 Mtraps/s | traps=1080052
8-vCPU getpid throughput (one space each)    | aggregate=   3.369 Mtraps/s | per-vCPU=   0.421 Mtraps/s | traps=1684326

# pair 4, before (c0b4717)
load: 18.54 19.33 19.74
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.53 us | p99=    7.77 us | mean=    1.66 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    4.81 us p99=   17.26 | protect p50=    0.80 us p99=    1.77 | unmap p50=    1.25 us p99=    1.96 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=   25.40 us p99=172118.67 | protect p50=    1.99 us p99=336715.68 | unmap p50=    2.77 us p99=171385.21 | n=200
                                             | spinner traps during window = 12308
1-vCPU getpid throughput (one space)         | aggregate=   0.470 Mtraps/s | per-vCPU=   0.470 Mtraps/s | traps=235246
2-vCPU getpid throughput (one space)         | aggregate=   0.276 Mtraps/s | per-vCPU=   0.138 Mtraps/s | traps=138071
4-vCPU getpid throughput (one space)         | aggregate=   0.271 Mtraps/s | per-vCPU=   0.068 Mtraps/s | traps=135673
8-vCPU getpid throughput (one space)         | aggregate=   0.245 Mtraps/s | per-vCPU=   0.031 Mtraps/s | traps=122785
1-vCPU getpid throughput (one space each)    | aggregate=   0.439 Mtraps/s | per-vCPU=   0.439 Mtraps/s | traps=219497
2-vCPU getpid throughput (one space each)    | aggregate=   0.681 Mtraps/s | per-vCPU=   0.340 Mtraps/s | traps=340538
4-vCPU getpid throughput (one space each)    | aggregate=   1.640 Mtraps/s | per-vCPU=   0.410 Mtraps/s | traps=820042
8-vCPU getpid throughput (one space each)    | aggregate=   2.363 Mtraps/s | per-vCPU=   0.295 Mtraps/s | traps=1181967

# pair 4, after (b97a151)
load: 17.77 19.16 19.68
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.89 us | p99=    3.51 us | mean=    2.15 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.69 us p99=    7.54 | protect p50=    1.58 us p99=    3.43 | unmap p50=    2.29 us p99=    6.18 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.60 us p99=    6.63 | protect p50=    1.59 us p99=    2.11 | unmap p50=    2.19 us p99=    2.92 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.456 Mtraps/s | per-vCPU=   0.456 Mtraps/s | traps=228139
2-vCPU getpid throughput (one space)         | aggregate=   0.703 Mtraps/s | per-vCPU=   0.351 Mtraps/s | traps=351390
4-vCPU getpid throughput (one space)         | aggregate=   0.744 Mtraps/s | per-vCPU=   0.186 Mtraps/s | traps=372158
8-vCPU getpid throughput (one space)         | aggregate=   0.659 Mtraps/s | per-vCPU=   0.082 Mtraps/s | traps=329693
1-vCPU getpid throughput (one space each)    | aggregate=   0.533 Mtraps/s | per-vCPU=   0.533 Mtraps/s | traps=266587
2-vCPU getpid throughput (one space each)    | aggregate=   0.939 Mtraps/s | per-vCPU=   0.469 Mtraps/s | traps=469326
4-vCPU getpid throughput (one space each)    | aggregate=   2.001 Mtraps/s | per-vCPU=   0.500 Mtraps/s | traps=1000419
8-vCPU getpid throughput (one space each)    | aggregate=   3.643 Mtraps/s | per-vCPU=   0.455 Mtraps/s | traps=1821464

# pair 5, before (c0b4717)
load: 17.87 19.16 19.68
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.53 us | p99=    7.61 us | mean=    1.65 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    4.83 us p99=   11.57 | protect p50=    0.81 us p99=    1.85 | unmap p50=    1.26 us p99=    3.38 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=   12.31 us p99=128143.95 | protect p50=    1.19 us p99=159475.31 | unmap p50=    1.94 us p99=238018.67 | n=200
                                             | spinner traps during window = 8735
1-vCPU getpid throughput (one space)         | aggregate=   0.578 Mtraps/s | per-vCPU=   0.578 Mtraps/s | traps=288984
2-vCPU getpid throughput (one space)         | aggregate=   0.273 Mtraps/s | per-vCPU=   0.136 Mtraps/s | traps=136482
4-vCPU getpid throughput (one space)         | aggregate=   0.250 Mtraps/s | per-vCPU=   0.062 Mtraps/s | traps=124959
8-vCPU getpid throughput (one space)         | aggregate=   0.239 Mtraps/s | per-vCPU=   0.030 Mtraps/s | traps=119290
1-vCPU getpid throughput (one space each)    | aggregate=   0.529 Mtraps/s | per-vCPU=   0.529 Mtraps/s | traps=264332
2-vCPU getpid throughput (one space each)    | aggregate=   1.021 Mtraps/s | per-vCPU=   0.511 Mtraps/s | traps=510703
4-vCPU getpid throughput (one space each)    | aggregate=   1.973 Mtraps/s | per-vCPU=   0.493 Mtraps/s | traps=986595
8-vCPU getpid throughput (one space each)    | aggregate=   3.522 Mtraps/s | per-vCPU=   0.440 Mtraps/s | traps=1760830

# pair 5, after (b97a151)
load: 16.55 18.82 19.56
=== SeccompTrapPlatform (spin_ns=50us) multi-vCPU benchmark ===
single-vCPU getpid trap                      | p50=    1.51 us | p99=    8.04 us | mean=    1.70 us | n=10000
4 KiB mm ops, no vCPU running                | map p50=    2.19 us p99=    8.37 | protect p50=    1.33 us p99=    3.88 | unmap p50=    1.86 us p99=    7.79 | n=500
4 KiB mm ops, another vCPU spinning          | map p50=    2.19 us p99=    8.87 | protect p50=    1.29 us p99=    7.15 | unmap p50=    1.87 us p99=   21.54 | n=200
                                             | spinner traps during window = 14
1-vCPU getpid throughput (one space)         | aggregate=   0.540 Mtraps/s | per-vCPU=   0.540 Mtraps/s | traps=269921
2-vCPU getpid throughput (one space)         | aggregate=   0.906 Mtraps/s | per-vCPU=   0.453 Mtraps/s | traps=453086
4-vCPU getpid throughput (one space)         | aggregate=   0.829 Mtraps/s | per-vCPU=   0.207 Mtraps/s | traps=414445
8-vCPU getpid throughput (one space)         | aggregate=   0.679 Mtraps/s | per-vCPU=   0.085 Mtraps/s | traps=339357
1-vCPU getpid throughput (one space each)    | aggregate=   0.560 Mtraps/s | per-vCPU=   0.560 Mtraps/s | traps=279902
2-vCPU getpid throughput (one space each)    | aggregate=   0.978 Mtraps/s | per-vCPU=   0.489 Mtraps/s | traps=489218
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

1. **Decided: a device mapping costs what an extent mapping costs on `PtracePlatform`.** The two take the same stub request, and the same-run difference is inside ±0.2 µs of a 14 to 17 µs operation in 22 of 24 run-and-size pairs, with no consistent sign in the two slow-regime pairs. The operation is one request and reply to the stub; the size of an untouched mapping does not show.
2. **Measured: holding the descriptor in the mapping process is faster than passing it with each map,** in every run and at every size, by 1.2 to 1.7 µs of a 14 to 17 µs round trip (about 10 %) and by 4.2 to 4.5 µs of an 82 to 94 µs one (about 5 %). The spread of the absolute numbers is far wider than that gap; the gap is the same-run difference of two variants alternated in one loop, and its sign never changes.
3. **Chosen, as an interim choice: the descriptor is passed with each map request anyway.** That is a simplicity call the numbers permit and do not make. Registration is then one `fstat` and a table insert (0.5 to 2.5 µs here) with no stub involved, against one install round trip per live stub (12 to 14 µs, 85 µs in the slow regime) plus a replay into every stub created later (a guest `fork`) and a close in each on unregister; the stub's request loop needs no new operation; and no device descriptor stays open in the process that runs guest code, so once its mappings are gone the driver's `release` runs when the warden closes its descriptor, not when a stub drops a cached copy. It rests on device mappings being made when a GPU context or a unified-memory range is set up, not per fault, which is asserted and not measured.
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
+ lscpu
+ head -25
Architecture:                            x86_64
CPU op-mode(s):                          32-bit, 64-bit
Address sizes:                           48 bits physical, 48 bits virtual
Byte Order:                              Little Endian
CPU(s):                                  8
On-line CPU(s) list:                     0-7
Vendor ID:                               GenuineIntel
Model name:                              Intel(R) Xeon(R) 6975P-C
CPU family:                              6
Model:                                   173
Thread(s) per core:                      2
Core(s) per socket:                      4
Socket(s):                               1
Stepping:                                1
BogoMIPS:                                5400.00
Flags:                                   fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 ss ht syscall nx pdpe1gb rdtscp lm constant_tsc arch_perfmon rep_good nopl xtopology nonstop_tsc cpuid aperfmperf tsc_known_freq pni pclmulqdq monitor vmx ssse3 fma cx16 pdcm pcid sse4_1 sse4_2 x2apic movbe popcnt tsc_deadline_timer aes xsave avx f16c rdrand hypervisor lahf_lm abm 3dnowprefetch cpuid_fault ssbd ibrs ibpb stibp ibrs_enhanced tpr_shadow flexpriority ept vpid ept_ad fsgsbase tsc_adjust bmi1 avx2 smep bmi2 erms invpcid avx512f avx512dq rdseed adx smap avx512ifma clflushopt clwb avx512cd sha_ni avx512bw avx512vl xsaveopt xsavec xgetbv1 xsaves avx_vnni avx512_bf16 wbnoinvd ida arat vnmi avx512vbmi umip pku ospke waitpkg avx512_vbmi2 gfni vaes vpclmulqdq avx512_vnni avx512_bitalg tme avx512_vpopcntdq rdpid bus_lock_detect cldemote movdiri movdir64b md_clear serialize amx_bf16 avx512_fp16 amx_tile amx_int8 flush_l1d arch_capabilities
Virtualization:                          VT-x
Hypervisor vendor:                       KVM
Virtualization type:                     full
L1d cache:                               192 KiB (4 instances)
L1i cache:                               256 KiB (4 instances)
L2 cache:                                8 MiB (4 instances)
L3 cache:                                480 MiB (1 instance)
NUMA node(s):                            1
NUMA node0 CPU(s):                       0-7
+ grep -o -m1 ospke /proc/cpuinfo
ospke
+ runsc --version
runsc version release-20261123.2
spec: 1.2.1
+ ls -l /dev/kvm
crw-rw-rw- 1 root kvm 10, 232 Nov 29 18:57 /dev/kvm
+ cargo xtask fixtures --arch x86_64
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.37s
     Running `target/debug/xtask fixtures --arch x86_64`
==> Built musl-static x86_64 fixtures
+ timeout 1200 cargo test -p rvisor-kernel-platform -- --include-ignored --test-threads=4
+ grep -E '^test |test result|panicked'
test host::linux::tests::pagemap_scan_enotty_caches_unsupported_state ... ok
test ptrace::tests::validate_guest_range_enforces_rule_h2 ... ok
test systrap::tests::config_constructors_and_default ... ok
test systrap::x86_64::tests::decode_rpc_i64_and_stub_dead_error_handle_hostile_extremes ... ok
test systrap::x86_64::tests::mm_bpf_enforces_exact_ip_bounds_and_kills_on_any_violation ... ok
test vdso::x86_64::tests::cpuid_leaf15_crystal_clock_hz_exact_and_edge_cases ... ok
test systrap::x86_64::tests::vcpu_bpf_enforces_exact_ip_bounds_and_disallows_mm_syscalls ... ok
test vdso::x86_64::tests::resolve_tsc_freq_hz_injection_covers_leaf15_non_invariant_and_brackets ... ok
test vdso::x86_64::tests::vvar_x86_64_non_invariant_tsc_fallback_preserves_cntvct_and_skips_rdtsc ... ok
test systrap::x86_64::tests::drain_kick_loop_drains_multiple_queued_rt_kicks_in_one_rpc ... ok
test host::linux::tests::dirty_pages_pread64_fallback_matches_live_pagemap_scan_byte_for_byte ... ok
test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
test k5_rule_h2_vdso_reserved_layout_and_range_validation ... ok
test k5_vvar_calibration_precision_and_overflow_across_frequencies ... ok
test k5_vdso_elf64_headers_dynamic_hash_and_symbol_resolution ... ok
test k5_vvar_cross_host_snapshot_restore_prevents_clock_corruption ... ok
test k5_vvar_monotonic_clamping_never_steps_backward ... ok
test k5_vvar_clone_generation_and_odd_seqlock_torn_read_prevention ... ok
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
test k5_x86_64_rule_h2_vdso_reserved_layout_and_range_validation ... ok
test k5_x86_64_vdso_elf64_headers_dynamic_hash_and_symbol_resolution ... ok
test x86_64_live_tests::k5_x86_64_live_clock_gettime_monotonic_10000_zero_traps ... ok
test x86_64_live_tests::k5_x86_64_live_realtime_coarse_time_getres_gettimeofday_and_fallbacks ... ok
test x86_64_live_tests::k5_x86_64_live_concurrent_recalibration_and_clone_gen_stress ... ok
test x86_64_live_tests::bench_k5_x86_64_vdso_vs_ptrace_vs_native ... ok
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.15s
test kvm_x86_64_cve_2012_0217_noncanonical_and_high_canonical_rip_after_syscall ... ok
test kvm_x86_64_cpuid_feature_masking_and_fxsave_xcr0_cap ... ok
test kvm_x86_64_concurrent_multi_vcpu_shared_space_isolation ... ok
test kvm_x86_64_cross_thread_kick_inflight_and_prelatched ... ok
test kvm_x86_64_dirty_tracking_nonzero_extent_offset ... ok
test kvm_x86_64_fp_state_round_trip_xmm_paddq ... ok
test kvm_x86_64_gs_base_read_write_and_preservation_across_syscalls_and_faults ... ok
test kvm_x86_64_huge_2m_concurrent_vcpu_live_split_and_promote_stress ... ok
test kvm_x86_64_huge_2m_dirty_tracking_and_readonly_private_file_invariant ... ok
test kvm_x86_64_huge_2m_mapping_execution_protect_unmap_and_reclaim ... ok
test kvm_x86_64_huge_2m_transparent_split_on_sub_2m_protect_unmap_remap_and_promote ... ok
test kvm_x86_64_huge_2m_edge_cases_prot_none_split_ro_split_and_mixed_alignment ... ok
test kvm_x86_64_precise_pf_fault_access_and_signals ... ok
test kvm_x86_64_native_dirty_tracking_two_regions ... ok
test kvm_x86_64_no_sync_regs_ioctl_fallback_full_lifecycle ... ok
test kvm_x86_64_protect_rejects_write_on_readonly_private_file_after_prot_none ... ok
test kvm_x86_64_protect_unmap_tlb_invalidation_and_shootdown ... ok
test kvm_x86_64_rflags_sanitization_strips_privileged_bits_and_blocks_port_io ... ok
test kvm_x86_64_rule_h2_layout_readonly_sources_and_sigreturn_trampoline ... ok
test kvm_x86_64_set_fp_state_sanitizes_invalid_upper_mxcsr_bits ... ok
test kvm_x86_64_syscall_trap_fs_base_tls_and_thread_movability ... ok
test kvm_x86_64_multi_space_isolation_recycling_and_concurrent_destroy_stress ... ok
test kvm_x86_64_revoke_and_kick_racing_a_faulting_vcpu_report_the_real_fault has been running for over 60 seconds
+ for b in k2_ring0 runsc_scoreboard
+ for i in 1 2 3
+ timeout 900 cargo bench -p rvisor-kernel-platform --bench k2_ring0
    Finished `bench` profile [optimized] target(s) in 2.61s
     Running benches/k2_ring0.rs (target/release/build/rvisor-kernel-platform/791566fe8b50ed15/out/k2_ring0-791566fe8b50ed15)
=== Package K2 Same-Run Comparison (K1 vs K2(a) vs K2(b) vs runsc vs native) ===
guest: freestanding scoreboard_guest.c (9760 B) | syscall_iters=20000 | pagefault_pages=1024 | writeio_iters=20000
runsc: runsc version release-20261123.2; spec: 1.2.1
NOTE: All KVM rows (runsc --platform=kvm, K1, K2a, K2b) reflect this host's KVM (nested AMD-V under WSL2/Hyper-V if virtualized).

| Runtime / Backend | `getpid` (ns/call) | Demand `#PF` (us/4KiB) | Host `write(2,16B)` (ns/call) | VMEXITs (sys / #PF / io) | Notes |
|---|---:|---:|---:|---:|---|
| native Linux | 78.3 ns | 0.93 us | 106.0 ns | - / - / - | host kernel directly |
| runsc --platform=kvm | 437.1 ns | 15.16 us | 21642.6 ns | - / - / - | gVisor Ring-0 Sentry (nested KVM); runsc version release-20261123.2; spec: 1.2.1 |
| runsc --platform=systrap | 2737.3 ns | 1.29 us | 3196.1 ns | - / - / - | gVisor systrap (non-KVM comparator); runsc version release-20261123.2; spec: 1.2.1 |
| rvisor K1 (KvmPlatform, host warden) | 18465.4 ns | 101.56 us | 18712.8 ns | 20504 / 1031 / 20504 | nested KVM; 1 VMEXIT per syscall, #PF, and write |
| rvisor K2(a) (hosted Rust Ring-0, bluepill) | 47.6 ns | 11.24 us | 16000.4 ns | 2 / 2 / 20502 | nested KVM; Ring-0 Rust (+XMM save) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=10.21us), 500k-wall=24.16ms/guest=23.38ms |
| rvisor K2(b) (freestanding Ring-0 + shm ring) | 47.4 ns | 11.04 us | 621.5 ns | 1 / 1 / 1 | nested KVM; Ring-0 (-mno-sse) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=10.10us), ring-IOs=20501, k2b=2815B, 500k-wall=24.35ms/guest=23.68ms |
+ for i in 1 2 3
+ timeout 900 cargo bench -p rvisor-kernel-platform --bench k2_ring0
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/k2_ring0.rs (target/release/build/rvisor-kernel-platform/791566fe8b50ed15/out/k2_ring0-791566fe8b50ed15)
=== Package K2 Same-Run Comparison (K1 vs K2(a) vs K2(b) vs runsc vs native) ===
guest: freestanding scoreboard_guest.c (9760 B) | syscall_iters=20000 | pagefault_pages=1024 | writeio_iters=20000
runsc: runsc version release-20261123.2; spec: 1.2.1
NOTE: All KVM rows (runsc --platform=kvm, K1, K2a, K2b) reflect this host's KVM (nested AMD-V under WSL2/Hyper-V if virtualized).

| Runtime / Backend | `getpid` (ns/call) | Demand `#PF` (us/4KiB) | Host `write(2,16B)` (ns/call) | VMEXITs (sys / #PF / io) | Notes |
|---|---:|---:|---:|---:|---|
| native Linux | 79.1 ns | 0.86 us | 105.6 ns | - / - / - | host kernel directly |
| runsc --platform=kvm | 461.3 ns | 14.74 us | 21647.3 ns | - / - / - | gVisor Ring-0 Sentry (nested KVM); runsc version release-20261123.2; spec: 1.2.1 |
| runsc --platform=systrap | 2957.0 ns | 1.31 us | 3119.6 ns | - / - / - | gVisor systrap (non-KVM comparator); runsc version release-20261123.2; spec: 1.2.1 |
| rvisor K1 (KvmPlatform, host warden) | 20607.6 ns | 103.70 us | 20839.9 ns | 20504 / 1031 / 20504 | nested KVM; 1 VMEXIT per syscall, #PF, and write |
| rvisor K2(a) (hosted Rust Ring-0, bluepill) | 47.9 ns | 11.19 us | 18175.3 ns | 2 / 2 / 20502 | nested KVM; Ring-0 Rust (+XMM save) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=10.31us), 500k-wall=24.07ms/guest=23.37ms |
| rvisor K2(b) (freestanding Ring-0 + shm ring) | 47.8 ns | 11.34 us | 612.4 ns | 1 / 1 / 1 | nested KVM; Ring-0 (-mno-sse) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=10.09us), ring-IOs=20501, k2b=2815B, 500k-wall=24.39ms/guest=23.74ms |
+ for i in 1 2 3
+ timeout 900 cargo bench -p rvisor-kernel-platform --bench k2_ring0
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/k2_ring0.rs (target/release/build/rvisor-kernel-platform/791566fe8b50ed15/out/k2_ring0-791566fe8b50ed15)
=== Package K2 Same-Run Comparison (K1 vs K2(a) vs K2(b) vs runsc vs native) ===
guest: freestanding scoreboard_guest.c (9760 B) | syscall_iters=20000 | pagefault_pages=1024 | writeio_iters=20000
runsc: runsc version release-20261123.2; spec: 1.2.1
NOTE: All KVM rows (runsc --platform=kvm, K1, K2a, K2b) reflect this host's KVM (nested AMD-V under WSL2/Hyper-V if virtualized).

| Runtime / Backend | `getpid` (ns/call) | Demand `#PF` (us/4KiB) | Host `write(2,16B)` (ns/call) | VMEXITs (sys / #PF / io) | Notes |
|---|---:|---:|---:|---:|---|
| native Linux | 78.7 ns | 0.94 us | 105.4 ns | - / - / - | host kernel directly |
| runsc --platform=kvm | 423.2 ns | 14.68 us | 19368.2 ns | - / - / - | gVisor Ring-0 Sentry (nested KVM); runsc version release-20261123.2; spec: 1.2.1 |
| runsc --platform=systrap | 2974.8 ns | 1.30 us | 3044.7 ns | - / - / - | gVisor systrap (non-KVM comparator); runsc version release-20261123.2; spec: 1.2.1 |
| rvisor K1 (KvmPlatform, host warden) | 20574.1 ns | 103.93 us | 20838.8 ns | 20504 / 1031 / 20504 | nested KVM; 1 VMEXIT per syscall, #PF, and write |
| rvisor K2(a) (hosted Rust Ring-0, bluepill) | 48.8 ns | 11.32 us | 18161.3 ns | 2 / 2 / 20502 | nested KVM; Ring-0 Rust (+XMM save) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=10.42us), 500k-wall=24.16ms/guest=23.38ms |
| rvisor K2(b) (freestanding Ring-0 + shm ring) | 47.7 ns | 11.27 us | 536.7 ns | 1 / 1 / 1 | nested KVM; Ring-0 (-mno-sse) syscalls=20504/7/20504, #PFs=1024 (warm-slab #PF=10.23us), ring-IOs=20501, k2b=2815B, 500k-wall=24.38ms/guest=23.71ms |
+ for b in k2_ring0 runsc_scoreboard
+ for i in 1 2 3
+ timeout 900 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
    Finished `bench` profile [optimized] target(s) in 0.60s
     Running benches/runsc_scoreboard.rs (target/release/build/rvisor-kernel-platform/7caf8c2d331e2967/out/runsc_scoreboard-7caf8c2d331e2967)
=== 3-Column x86-64 Guest Scoreboard (native Linux | runsc | rvisor) ===
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 9760 bytes)
runsc comparator: runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 iters (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)

--- Column 1: Native Linux ---
native Linux                         | syscall=    78.69 ns ( 0.079 us) | page_fault=  1.011 us (mmap+fault=  1.012 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  2990.04 ns ( 2.990 us) | page_fault=  1.259 us (mmap+fault=  1.295 us)
runsc --platform=kvm (nested)        | syscall=   430.21 ns ( 0.430 us) | page_fault= 14.724 us (mmap+fault= 15.114 us)
runsc --platform=ptrace              | syscall= 35234.18 ns (35.234 us) | page_fault=  1.188 us (mmap+fault=  1.226 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1567.07 ns ( 1.567 us) | lazy_pf=  7.467 us (mmap+pf=  7.476 us, faults=1024) | eager_mmap= 1.085 us (mmap+pf= 1.100 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall=  6002.73 ns ( 6.003 us) | lazy_pf= 44.236 us (mmap+pf= 44.414 us, faults=1024) | eager_mmap= 1.114 us (mmap+pf= 1.199 us, faults=0)
rvisor KvmPlatform (nested)          | syscall= 20518.53 ns (20.519 us) | lazy_pf=103.856 us (mmap+pf=103.903 us, faults=1024) | eager_mmap=13.813 us (mmap+pf=13.885 us, faults=0)
rvisor PtracePlatform                | syscall= 12162.91 ns (12.163 us) | lazy_pf= 49.497 us (mmap+pf= 49.552 us, faults=1024) | eager_mmap= 1.067 us (mmap+pf= 1.151 us, faults=0)
+ for i in 1 2 3
+ timeout 900 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/runsc_scoreboard.rs (target/release/build/rvisor-kernel-platform/7caf8c2d331e2967/out/runsc_scoreboard-7caf8c2d331e2967)
=== 3-Column x86-64 Guest Scoreboard (native Linux | runsc | rvisor) ===
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 9760 bytes)
runsc comparator: runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 iters (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)

--- Column 1: Native Linux ---
native Linux                         | syscall=    78.09 ns ( 0.078 us) | page_fault=  0.935 us (mmap+fault=  0.936 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  2869.92 ns ( 2.870 us) | page_fault=  1.467 us (mmap+fault=  1.538 us)
runsc --platform=kvm (nested)        | syscall=   422.45 ns ( 0.422 us) | page_fault= 14.404 us (mmap+fault= 14.774 us)
runsc --platform=ptrace              | syscall= 33233.69 ns (33.234 us) | page_fault=  1.576 us (mmap+fault=  1.632 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1537.33 ns ( 1.537 us) | lazy_pf=  7.441 us (mmap+pf=  7.450 us, faults=1024) | eager_mmap= 1.124 us (mmap+pf= 1.138 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall=  5903.17 ns ( 5.903 us) | lazy_pf= 56.586 us (mmap+pf= 56.646 us, faults=1024) | eager_mmap= 1.264 us (mmap+pf= 1.363 us, faults=0)
rvisor KvmPlatform (nested)          | syscall= 20550.75 ns (20.551 us) | lazy_pf=104.026 us (mmap+pf=104.085 us, faults=1024) | eager_mmap=13.776 us (mmap+pf=13.863 us, faults=0)
rvisor PtracePlatform                | syscall= 12115.52 ns (12.116 us) | lazy_pf= 50.005 us (mmap+pf= 50.061 us, faults=1024) | eager_mmap= 1.049 us (mmap+pf= 1.126 us, faults=0)
+ for i in 1 2 3
+ timeout 900 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
    Finished `bench` profile [optimized] target(s) in 0.02s
     Running benches/runsc_scoreboard.rs (target/release/build/rvisor-kernel-platform/7caf8c2d331e2967/out/runsc_scoreboard-7caf8c2d331e2967)
=== 3-Column x86-64 Guest Scoreboard (native Linux | runsc | rvisor) ===
guest binary: scoreboard_guest.c (-O2 -static -nostdlib -no-pie, 9760 bytes)
runsc comparator: runsc (runsc version release-20261123.2; spec: 1.2.1)
workload args: syscall 20000 iters (500 warmup) | pagefault 1024 pages (4 MiB anonymous mmap)

--- Column 1: Native Linux ---
native Linux                         | syscall=    78.75 ns ( 0.079 us) | page_fault=  0.876 us (mmap+fault=  0.878 us)

--- Column 2: gVisor runsc ---
runsc --platform=systrap             | syscall=  2848.22 ns ( 2.848 us) | page_fault=  1.370 us (mmap+fault=  1.419 us)
runsc --platform=kvm (nested)        | syscall=   421.94 ns ( 0.422 us) | page_fault= 14.577 us (mmap+fault= 14.986 us)
runsc --platform=ptrace              | syscall= 32637.99 ns (32.638 us) | page_fault=  1.408 us (mmap+fault=  1.519 us)

--- Column 3: rvisor (Platform + minimal 6-syscall ELF64 runner) ---
rvisor SeccompTrap (spin_ns=50us)    | syscall=  1559.51 ns ( 1.560 us) | lazy_pf=  7.366 us (mmap+pf=  7.374 us, faults=1024) | eager_mmap= 1.207 us (mmap+pf= 1.232 us, faults=0)
rvisor SeccompTrap (spin_ns=0)       | syscall=  5900.89 ns ( 5.901 us) | lazy_pf= 56.155 us (mmap+pf= 56.225 us, faults=1024) | eager_mmap= 1.279 us (mmap+pf= 1.370 us, faults=0)
rvisor KvmPlatform (nested)          | syscall= 20515.25 ns (20.515 us) | lazy_pf=103.912 us (mmap+pf=103.962 us, faults=1024) | eager_mmap=13.846 us (mmap+pf=13.940 us, faults=0)
rvisor PtracePlatform                | syscall= 12182.86 ns (12.183 us) | lazy_pf= 53.975 us (mmap+pf= 54.024 us, faults=1024) | eager_mmap= 1.002 us (mmap+pf= 1.084 us, faults=0)
+ timeout 900 cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4
    Finished `bench` profile [optimized] target(s) in 0.72s
     Running benches/k3_patch_and_k4.rs (target/release/build/rvisor-kernel-platform/05eff6d094bdbc9e/out/k3_patch_and_k4-05eff6d094bdbc9e)
=== Without-KVM Syscall Comparison: K3 Patching vs K4 (MPK/PKU) vs runsc ===
guest: freestanding scoreboard_guest.c (9760 B) | workload: SYS_getpid (20000 iters, 500 warmup)
runsc: runsc version release-20261123.2; spec: 1.2.1
PKU/MPK hardware probe: CPUID(7,0).ECX PKU=1 OSPKE=1 | SYS_pkey_alloc(0,0)=1 (errno=0) | usable=true

| Runtime / Mechanism | `getpid` latency | Trust Boundary | Notes |
|---|---:|---|---|
| native Linux | 79.4 ns (0.079 us) | host kernel | host kernel directly |
| runsc --platform=systrap | 2874.6 ns (2.875 us) | separate stub process | runsc version release-20261123.2; spec: 1.2.1 |
| rvisor K3 unpatched (`SeccompTrapPlatform`) | 1669.6 ns (1.670 us) | separate stub process | SECCOMP_RET_TRAP (SIGSYS + rt_sigreturn + shm spin) |
| rvisor K3 + syscall-site patching (`usertrap`) | 507.2 ns (0.507 us) | forked prototype stub (not production isolation) | prototype (not like-for-like, unbounded spin); patched_sites=2, sigsys_traps=12, patched_calls=20492, MAP_PRIVATE CoW verified=true, 100k-wall=52.21ms/guest=50.86ms |
| rvisor K4 (in-process + hardware WRPKRU) | 28.6 ns (0.029 us) | **SINGLE process (guest+warden shared)** | in-process patched trampoline WITH hardware WRPKRU; patched_sites=16, calls=20504, 500k-wall=14.51ms/guest=14.43ms |

K4 Security Trade-Off (B:F7.1, B:F7.3):
  - WRPKRU (0f 01 ef) is an unprivileged Ring-3 instruction; any guest JIT, native extension,
    or ROP gadget can execute WRPKRU(0) and gain full R/W access to warden memory.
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
| Syscall (`getpid`) | 123.20 ns/call | 21056.32 ns/call | 3990.23 ns/call | 13339.86 ns/call | 20038.92 ns/call |
| Syscall (`getpid`, libc-shaped site) | 128.02 ns/call | 27006.32 ns/call | 746.68 ns/call | 13916.22 ns/call | 17294.35 ns/call |
| Page fault (4 KiB anon) | 2.10 us/4KiB (mmap+fault=2.11 us/4KiB) | 3.55 us/4KiB (mmap+fault=3.72 us/4KiB) | 4.76 us/4KiB (mmap+fault=4.77 us/4KiB) | 18.30 us/4KiB (mmap+fault=18.34 us/4KiB) | 4.42 us/4KiB (mmap+fault=4.55 us/4KiB) |
| Memory per sandbox (host PSS) | 28.00 KiB (procs=1, anon=16 KiB, rss=28 KiB, guest_rss=24 KiB) | 52548.00 KiB (procs=8, anon=16060 KiB, rss=70588 KiB, guest_rss=784 KiB) | 6995.00 KiB (procs=2, anon=2052 KiB, rss=8808 KiB, guest_rss=0 KiB) | 6952.00 KiB (procs=1, anon=2072 KiB, rss=8760 KiB, guest_rss=0 KiB) | 6872.00 KiB (procs=2, anon=2024 KiB, rss=8672 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 181.30 ms (min=33.68, max=276.82, pages=1024, ckpt=4158 KiB, unshare -Urm) | 15.95 ms (min=15.12, max=17.36, pages=1024, stw=0.96 ms, data=4120 KiB) | 17.52 ms (min=14.72, max=19.99, pages=1024, stw=0.10 ms, data=4120 KiB) | 21.36 ms (min=21.25, max=23.01, pages=1024, stw=0.71 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 61.80 ms (min=61.54, max=97.90, background=true, unshare -Urm) | 13.21 ms (min=12.08, max=24.27, lazy) | 4.61 ms (min=4.59, max=5.16, lazy) | 6.21 ms (min=5.15, max=6.57, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 15.12 us (p99=83.45 us, n=1000) | 346.34 us (p99=1175.53 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 5551.14 Mbps (24.18 ms) | 844.54 Mbps (158.92 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
== run 1 exit 0 end:  17:15:56 up 19:02,  1 user,  load average: 53.28, 51.78, 47.39
== run 2 start:  17:15:56 up 19:02,  1 user,  load average: 53.28, 51.78, 47.39
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.40 ms (min=0.35, max=0.47) | 81.49 ms (min=52.60, max=111.80) | 9.21 ms (min=8.22, max=10.26) | 51.31 ms (min=44.04, max=57.94) | 19.11 ms (min=12.38, max=21.84) |
| Syscall (`getpid`) | 121.32 ns/call | 15820.33 ns/call | 3506.18 ns/call | 13742.12 ns/call | 19923.71 ns/call |
| Syscall (`getpid`, libc-shaped site) | 125.89 ns/call | 7365.83 ns/call | 762.82 ns/call | 14714.36 ns/call | 14880.37 ns/call |
| Page fault (4 KiB anon) | 1.82 us/4KiB (mmap+fault=1.82 us/4KiB) | 3.61 us/4KiB (mmap+fault=3.84 us/4KiB) | 4.29 us/4KiB (mmap+fault=4.31 us/4KiB) | 47.95 us/4KiB (mmap+fault=48.02 us/4KiB) | 3.22 us/4KiB (mmap+fault=3.26 us/4KiB) |
| Memory per sandbox (host PSS) | 28.00 KiB (procs=1, anon=16 KiB, rss=28 KiB, guest_rss=24 KiB) | 52570.00 KiB (procs=8, anon=16140 KiB, rss=70588 KiB, guest_rss=1804 KiB) | 6916.00 KiB (procs=2, anon=2056 KiB, rss=8728 KiB, guest_rss=0 KiB) | 6913.00 KiB (procs=1, anon=2072 KiB, rss=8720 KiB, guest_rss=0 KiB) | 6765.00 KiB (procs=2, anon=2024 KiB, rss=8568 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 32.91 ms (min=27.92, max=38.61, pages=1024, ckpt=4158 KiB, unshare -Urm) | 15.14 ms (min=14.25, max=17.70, pages=1024, stw=0.67 ms, data=4120 KiB) | 23.35 ms (min=21.42, max=24.23, pages=1024, stw=0.12 ms, data=4120 KiB) | 18.70 ms (min=17.67, max=20.00, pages=1024, stw=0.51 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 65.94 ms (min=52.72, max=75.43, background=true, unshare -Urm) | 6.33 ms (min=6.26, max=6.44, lazy) | 8.23 ms (min=4.92, max=11.58, lazy) | 5.47 ms (min=5.31, max=6.42, lazy) |
| Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback) | 16.03 us (p99=47.35 us, n=1000) | 230.69 us (p99=954.48 us, n=1000) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
| Loopback TCP bulk (16 MiB one way, in-sandbox) | 17370.30 Mbps (7.73 ms) | 1330.71 Mbps (100.86 ms) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) | (exited with exit status: 4: tcp_error=socket errno=38) |
== run 2 exit 0 end:  17:16:19 up 19:02,  1 user,  load average: 52.75, 51.80, 47.49
== run 3 start:  17:16:19 up 19:02,  1 user,  load average: 52.75, 51.80, 47.49
host: linux/x86_64 (32 CPUs) | workload: freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP) | startup_iters=10 | syscall_iters=200000 | pagefault_pages=1024

| Metric | native (host) | runsc (runsc version release-20261123.2, --platform=systrap) | rvisor (RVISOR_PLATFORM=systrap) | rvisor (RVISOR_PLATFORM=kvm) | rvisor (RVISOR_PLATFORM=ptrace) |
|---|---|---|---|---|---|
| Start-up (p50) | 0.71 ms (min=0.25, max=4.76) | 110.80 ms (min=67.17, max=154.06) | 11.42 ms (min=9.01, max=18.52) | 55.65 ms (min=47.90, max=68.50) | 8.11 ms (min=7.21, max=9.34) |
| Syscall (`getpid`) | 158.64 ns/call | 18143.88 ns/call | 4703.39 ns/call | 14017.94 ns/call | 29711.26 ns/call |
| Syscall (`getpid`, libc-shaped site) | 149.65 ns/call | 8156.33 ns/call | 865.74 ns/call | 13495.68 ns/call | 18269.06 ns/call |
| Page fault (4 KiB anon) | 1.99 us/4KiB (mmap+fault=1.99 us/4KiB) | 6.25 us/4KiB (mmap+fault=6.51 us/4KiB) | 5.38 us/4KiB (mmap+fault=5.40 us/4KiB) | 16.88 us/4KiB (mmap+fault=16.92 us/4KiB) | 3.65 us/4KiB (mmap+fault=3.68 us/4KiB) |
| Memory per sandbox (host PSS) | 24.00 KiB (procs=1, anon=12 KiB, rss=24 KiB, guest_rss=20 KiB) | 52044.00 KiB (procs=8, anon=15864 KiB, rss=70444 KiB, guest_rss=496 KiB) | 6960.00 KiB (procs=2, anon=2052 KiB, rss=8772 KiB, guest_rss=0 KiB) | 6929.00 KiB (procs=1, anon=2076 KiB, rss=8736 KiB, guest_rss=0 KiB) | 6824.00 KiB (procs=2, anon=2024 KiB, rss=8628 KiB, guest_rss=0 KiB) |
| Snapshot | (no meaning for native host process) | 29.83 ms (min=28.05, max=39.38, pages=1024, ckpt=4158 KiB, unshare -Urm) | 18.55 ms (min=16.34, max=20.62, pages=1024, stw=1.14 ms, data=4120 KiB) | 15.59 ms (min=11.96, max=20.16, pages=1024, stw=0.10 ms, data=4120 KiB) | 21.46 ms (min=21.26, max=27.37, pages=1024, stw=1.16 ms, data=4120 KiB) |
| Restore | (no meaning for native host process) | 67.29 ms (min=58.19, max=87.62, background=true, unshare -Urm) | 5.90 ms (min=5.79, max=6.41, lazy) | 4.65 ms (min=4.20, max=5.10, lazy) | 6.09 ms (min=5.99, max=6.46, lazy) |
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
K0 native svc                                              | median     146.8 ns | min     143.2 | max     177.3 | 15 x 20000
K1 native svc + 1-insn ALLOW filter                        | median     151.6 ns | min     143.8 | max     204.6 | 15 x 20000
K2 native svc + vCPU-shaped filter (ALLOW)                 | median     158.5 ns | min     156.3 | max     240.5 | 15 x 20000
K2x2 native svc + 2 vCPU-shaped filters (ALLOW)            | median     164.4 ns | min     159.8 | max     208.2 | 15 x 20000
K3 SIGSYS + rt_sigreturn, empty handler                    | median     583.9 ns | min     555.5 | max     702.9 | 15 x 20000
sigframe records, K3: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K4 SIGSYS + rt_sigreturn, stub handler work, no hand-off   | median     583.4 ns | min     549.3 | max     720.5 | 15 x 20000
sigframe records, K4: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K5 rt_sigreturn alone (captured SIGSYS frame, same filter) | median     257.1 ns | min     238.0 | max     321.1 | 15 x 20000
sigframe records, K5: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0n native svc, guest writes v0-v31                        | median     157.2 ns | min     148.0 | max     201.2 | 15 x 20000
K3n SIGSYS empty handler, guest writes v0-v31              | median     650.0 ns | min     559.5 | max    1056.2 | 15 x 20000
sigframe records, K3n: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0s/K3s (SVE register writes) skipped: no SVE on this CPU

--- hand-off alone and patched-site prototype (two processes, no signal) ---
H1 hand-off, spin_ns=50us                                  | median     295.6 ns | min     255.8 | max     564.2 | 15 x 20000
H2 hand-off, spin_ns=0                                     | median   36283.2 ns | min   22146.8 | max   56653.8 | 15 x 1000
P1 patched-site prototype, spin_ns=50us                    | median     320.0 ns | min     277.5 | max     554.0 | 15 x 20000
P2 patched-site prototype, spin_ns=0                       | median   33899.7 ns | min   28074.8 | max   51933.6 | 15 x 1000

--- whole: SeccompTrapPlatform::run, guest `mov x8, #172; svc #0; b` ---
F1 SeccompTrapPlatform, spin_ns=50us                       | median     950.3 ns | min     915.7 | max    1253.2 | 15 x 20000
F2 SeccompTrapPlatform, spin_ns=0                          | median   24992.3 ns | min   19119.1 | max   40054.3 | 15 x 1000

--- derived from the medians above (ns) ---
vCPU-shaped filter on a native svc (K2 - K0)                   11.7
second vCPU-shaped filter (K2x2 - K2)                           5.8
kernel trap part: SIGSYS delivery + rt_sigreturn (K3)         583.9
  beyond a filtered native svc (K3 - K2)                      425.4
  rt_sigreturn half (K5)                                      257.1
  trap + SIGSYS delivery half (K3 - K5)                       326.9
  live NEON state effect ((K3n - K0n) - (K3 - K0))             55.7
stub handler register work (K4 - K3)                           -0.5
hand-off, spin (H1)                                           295.6
parts, spin (K4 + H1)                                         879.0
whole, spin (F1)                                              950.3
unaccounted, spin (F1 - K4 - H1)                               71.2
parts, futex (K4 + H2)                                      36866.6
whole, futex (F2)                                           24992.3
unaccounted, futex (F2 - K4 - H2)                          -11874.3
patched prototype, spin (P1)                                  320.0
ceiling saving at the platform layer, spin (F1 - P1)          630.3
=== RUN 2 ===
=== arm64 trap split (SYS_getpid; each row: median, min and max of 15 batch means) ===
host: kernel 6.12.54-linuxkit | CPU implementer 0x61 part 0x000 | 11 CPUs online | CNTFRQ_EL0 24000000 Hz | vm.mmap_min_addr 32768
host: hwcap sve=false sme=false lse=true | this process Seccomp=2 Seccomp_filters=1 (outer filters stack under every row)

--- kernel part (one child process, filter and handler as the real stub's vCPU thread) ---
K0 native svc                                              | median     144.9 ns | min     141.8 | max     165.9 | 15 x 20000
K1 native svc + 1-insn ALLOW filter                        | median     150.2 ns | min     144.1 | max     170.6 | 15 x 20000
K2 native svc + vCPU-shaped filter (ALLOW)                 | median     159.6 ns | min     154.9 | max     176.2 | 15 x 20000
K2x2 native svc + 2 vCPU-shaped filters (ALLOW)            | median     166.8 ns | min     159.7 | max     182.5 | 15 x 20000
K3 SIGSYS + rt_sigreturn, empty handler                    | median     606.5 ns | min     541.5 | max     761.0 | 15 x 20000
sigframe records, K3: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K4 SIGSYS + rt_sigreturn, stub handler work, no hand-off   | median     586.0 ns | min     553.1 | max     658.7 | 15 x 20000
sigframe records, K4: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K5 rt_sigreturn alone (captured SIGSYS frame, same filter) | median     239.1 ns | min     230.6 | max     258.4 | 15 x 20000
sigframe records, K5: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0n native svc, guest writes v0-v31                        | median     158.7 ns | min     142.8 | max     181.9 | 15 x 20000
K3n SIGSYS empty handler, guest writes v0-v31              | median     615.8 ns | min     528.4 | max     839.2 | 15 x 20000
sigframe records, K3n: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0s/K3s (SVE register writes) skipped: no SVE on this CPU

--- hand-off alone and patched-site prototype (two processes, no signal) ---
H1 hand-off, spin_ns=50us                                  | median     492.9 ns | min     354.2 | max     678.5 | 15 x 20000
H2 hand-off, spin_ns=0                                     | median   21968.7 ns | min   18693.0 | max   44222.4 | 15 x 1000
P1 patched-site prototype, spin_ns=50us                    | median     309.5 ns | min     263.6 | max     680.3 | 15 x 20000
P2 patched-site prototype, spin_ns=0                       | median   24569.8 ns | min   16123.0 | max   29777.9 | 15 x 1000

--- whole: SeccompTrapPlatform::run, guest `mov x8, #172; svc #0; b` ---
F1 SeccompTrapPlatform, spin_ns=50us                       | median    1142.5 ns | min     910.1 | max    2124.8 | 15 x 20000
F2 SeccompTrapPlatform, spin_ns=0                          | median   35175.1 ns | min   17790.4 | max   82413.6 | 15 x 1000

--- derived from the medians above (ns) ---
vCPU-shaped filter on a native svc (K2 - K0)                   14.7
second vCPU-shaped filter (K2x2 - K2)                           7.2
kernel trap part: SIGSYS delivery + rt_sigreturn (K3)         606.5
  beyond a filtered native svc (K3 - K2)                      446.9
  rt_sigreturn half (K5)                                      239.1
  trap + SIGSYS delivery half (K3 - K5)                       367.4
  live NEON state effect ((K3n - K0n) - (K3 - K0))             -4.5
stub handler register work (K4 - K3)                          -20.5
hand-off, spin (H1)                                           492.9
parts, spin (K4 + H1)                                        1078.9
whole, spin (F1)                                             1142.5
unaccounted, spin (F1 - K4 - H1)                               63.6
parts, futex (K4 + H2)                                      22554.7
whole, futex (F2)                                           35175.1
unaccounted, futex (F2 - K4 - H2)                           12620.4
patched prototype, spin (P1)                                  309.5
ceiling saving at the platform layer, spin (F1 - P1)          833.0
=== RUN 3 ===
=== arm64 trap split (SYS_getpid; each row: median, min and max of 15 batch means) ===
host: kernel 6.12.54-linuxkit | CPU implementer 0x61 part 0x000 | 11 CPUs online | CNTFRQ_EL0 24000000 Hz | vm.mmap_min_addr 32768
host: hwcap sve=false sme=false lse=true | this process Seccomp=2 Seccomp_filters=1 (outer filters stack under every row)

--- kernel part (one child process, filter and handler as the real stub's vCPU thread) ---
K0 native svc                                              | median     158.5 ns | min     142.8 | max     244.4 | 15 x 20000
K1 native svc + 1-insn ALLOW filter                        | median     140.5 ns | min     136.9 | max     146.4 | 15 x 20000
K2 native svc + vCPU-shaped filter (ALLOW)                 | median     158.8 ns | min     151.8 | max     185.1 | 15 x 20000
K2x2 native svc + 2 vCPU-shaped filters (ALLOW)            | median     160.8 ns | min     153.5 | max     178.7 | 15 x 20000
K3 SIGSYS + rt_sigreturn, empty handler                    | median     528.1 ns | min     507.3 | max     572.4 | 15 x 20000
sigframe records, K3: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K4 SIGSYS + rt_sigreturn, stub handler work, no hand-off   | median     558.2 ns | min     541.6 | max     731.6 | 15 x 20000
sigframe records, K4: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K5 rt_sigreturn alone (captured SIGSYS frame, same filter) | median     383.5 ns | min     238.4 | max     550.8 | 15 x 20000
sigframe records, K5: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0n native svc, guest writes v0-v31                        | median     169.8 ns | min     153.3 | max     304.3 | 15 x 20000
K3n SIGSYS empty handler, guest writes v0-v31              | median     558.3 ns | min     534.0 | max     595.9 | 15 x 20000
sigframe records, K3n: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0s/K3s (SVE register writes) skipped: no SVE on this CPU

--- hand-off alone and patched-site prototype (two processes, no signal) ---
H1 hand-off, spin_ns=50us                                  | median     262.4 ns | min     243.1 | max     285.9 | 15 x 20000
H2 hand-off, spin_ns=0                                     | median   30651.5 ns | min   23080.0 | max   45684.5 | 15 x 1000
P1 patched-site prototype, spin_ns=50us                    | median     277.2 ns | min     246.8 | max     620.3 | 15 x 20000
P2 patched-site prototype, spin_ns=0                       | median   27624.8 ns | min   24746.9 | max   28291.2 | 15 x 1000

--- whole: SeccompTrapPlatform::run, guest `mov x8, #172; svc #0; b` ---
F1 SeccompTrapPlatform, spin_ns=50us                       | median     847.0 ns | min     839.9 | max    1219.0 | 15 x 20000
F2 SeccompTrapPlatform, spin_ns=0                          | median   28500.9 ns | min   18015.0 | max   29313.6 | 15 x 1000

--- derived from the medians above (ns) ---
vCPU-shaped filter on a native svc (K2 - K0)                    0.2
second vCPU-shaped filter (K2x2 - K2)                           2.0
kernel trap part: SIGSYS delivery + rt_sigreturn (K3)         528.1
  beyond a filtered native svc (K3 - K2)                      369.3
  rt_sigreturn half (K5)                                      383.5
  trap + SIGSYS delivery half (K3 - K5)                       144.6
  live NEON state effect ((K3n - K0n) - (K3 - K0))             18.9
stub handler register work (K4 - K3)                           30.1
hand-off, spin (H1)                                           262.4
parts, spin (K4 + H1)                                         820.6
whole, spin (F1)                                              847.0
unaccounted, spin (F1 - K4 - H1)                               26.3
parts, futex (K4 + H2)                                      31209.7
whole, futex (F2)                                           28500.9
unaccounted, futex (F2 - K4 - H2)                           -2708.9
patched prototype, spin (P1)                                  277.2
ceiling saving at the platform layer, spin (F1 - P1)          569.7
=== RUN 4 ===
=== arm64 trap split (SYS_getpid; each row: median, min and max of 15 batch means) ===
host: kernel 6.12.54-linuxkit | CPU implementer 0x61 part 0x000 | 11 CPUs online | CNTFRQ_EL0 24000000 Hz | vm.mmap_min_addr 32768
host: hwcap sve=false sme=false lse=true | this process Seccomp=2 Seccomp_filters=1 (outer filters stack under every row)

--- kernel part (one child process, filter and handler as the real stub's vCPU thread) ---
K0 native svc                                              | median     140.6 ns | min     137.8 | max     143.1 | 15 x 20000
K1 native svc + 1-insn ALLOW filter                        | median     137.0 ns | min     135.2 | max     138.2 | 15 x 20000
K2 native svc + vCPU-shaped filter (ALLOW)                 | median     149.1 ns | min     147.9 | max     150.4 | 15 x 20000
K2x2 native svc + 2 vCPU-shaped filters (ALLOW)            | median     151.9 ns | min     150.7 | max     153.0 | 15 x 20000
K3 SIGSYS + rt_sigreturn, empty handler                    | median     536.2 ns | min     501.4 | max     562.1 | 15 x 20000
sigframe records, K3: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K4 SIGSYS + rt_sigreturn, stub handler work, no hand-off   | median     539.3 ns | min     527.2 | max     651.5 | 15 x 20000
sigframe records, K4: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K5 rt_sigreturn alone (captured SIGSYS frame, same filter) | median     224.3 ns | min     220.4 | max     229.0 | 15 x 20000
sigframe records, K5: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0n native svc, guest writes v0-v31                        | median     141.3 ns | min     138.3 | max     144.2 | 15 x 20000
K3n SIGSYS empty handler, guest writes v0-v31              | median     507.1 ns | min     503.6 | max     535.2 | 15 x 20000
sigframe records, K3n: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0s/K3s (SVE register writes) skipped: no SVE on this CPU

--- hand-off alone and patched-site prototype (two processes, no signal) ---
H1 hand-off, spin_ns=50us                                  | median     250.9 ns | min     248.6 | max     292.6 | 15 x 20000
H2 hand-off, spin_ns=0                                     | median   27384.8 ns | min   17714.4 | max   28411.3 | 15 x 1000
P1 patched-site prototype, spin_ns=50us                    | median     277.6 ns | min     250.0 | max     290.0 | 15 x 20000
P2 patched-site prototype, spin_ns=0                       | median   22593.4 ns | min   17986.2 | max   29315.4 | 15 x 1000

--- whole: SeccompTrapPlatform::run, guest `mov x8, #172; svc #0; b` ---
F1 SeccompTrapPlatform, spin_ns=50us                       | median     839.9 ns | min     837.1 | max     868.2 | 15 x 20000
F2 SeccompTrapPlatform, spin_ns=0                          | median   28225.7 ns | min   25197.1 | max   29233.1 | 15 x 1000

--- derived from the medians above (ns) ---
vCPU-shaped filter on a native svc (K2 - K0)                    8.5
second vCPU-shaped filter (K2x2 - K2)                           2.8
kernel trap part: SIGSYS delivery + rt_sigreturn (K3)         536.2
  beyond a filtered native svc (K3 - K2)                      387.1
  rt_sigreturn half (K5)                                      224.3
  trap + SIGSYS delivery half (K3 - K5)                       311.9
  live NEON state effect ((K3n - K0n) - (K3 - K0))            -29.7
stub handler register work (K4 - K3)                            3.1
hand-off, spin (H1)                                           250.9
parts, spin (K4 + H1)                                         790.1
whole, spin (F1)                                              839.9
unaccounted, spin (F1 - K4 - H1)                               49.8
parts, futex (K4 + H2)                                      27924.0
whole, futex (F2)                                           28225.7
unaccounted, futex (F2 - K4 - H2)                             301.6
patched prototype, spin (P1)                                  277.6
ceiling saving at the platform layer, spin (F1 - P1)          562.3
=== RUN 5 ===
=== arm64 trap split (SYS_getpid; each row: median, min and max of 15 batch means) ===
host: kernel 6.12.54-linuxkit | CPU implementer 0x61 part 0x000 | 11 CPUs online | CNTFRQ_EL0 24000000 Hz | vm.mmap_min_addr 32768
host: hwcap sve=false sme=false lse=true | this process Seccomp=2 Seccomp_filters=1 (outer filters stack under every row)

--- kernel part (one child process, filter and handler as the real stub's vCPU thread) ---
K0 native svc                                              | median     139.7 ns | min     137.0 | max     147.5 | 15 x 20000
K1 native svc + 1-insn ALLOW filter                        | median     137.7 ns | min     135.7 | max     143.8 | 15 x 20000
K2 native svc + vCPU-shaped filter (ALLOW)                 | median     156.4 ns | min     146.9 | max     166.3 | 15 x 20000
K2x2 native svc + 2 vCPU-shaped filters (ALLOW)            | median     152.0 ns | min     151.3 | max     153.3 | 15 x 20000
K3 SIGSYS + rt_sigreturn, empty handler                    | median     508.6 ns | min     499.2 | max     536.2 | 15 x 20000
sigframe records, K3: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K4 SIGSYS + rt_sigreturn, stub handler work, no hand-off   | median     511.0 ns | min     509.8 | max     513.7 | 15 x 20000
sigframe records, K4: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K5 rt_sigreturn alone (captured SIGSYS frame, same filter) | median     220.0 ns | min     219.1 | max     221.4 | 15 x 20000
sigframe records, K5: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0n native svc, guest writes v0-v31                        | median     143.8 ns | min     138.0 | max     151.8 | 15 x 20000
K3n SIGSYS empty handler, guest writes v0-v31              | median     506.2 ns | min     502.6 | max     559.6 | 15 x 20000
sigframe records, K3n: fpsimd(0x46508001)=528 end(0x00000000)=0 | sum 528 bytes
K0s/K3s (SVE register writes) skipped: no SVE on this CPU

--- hand-off alone and patched-site prototype (two processes, no signal) ---
H1 hand-off, spin_ns=50us                                  | median     271.7 ns | min     242.5 | max     366.3 | 15 x 20000
H2 hand-off, spin_ns=0                                     | median   27690.2 ns | min   16847.7 | max   30185.4 | 15 x 1000
P1 patched-site prototype, spin_ns=50us                    | median     282.0 ns | min     259.4 | max     296.3 | 15 x 20000
P2 patched-site prototype, spin_ns=0                       | median   27663.9 ns | min   17477.5 | max   28833.8 | 15 x 1000

--- whole: SeccompTrapPlatform::run, guest `mov x8, #172; svc #0; b` ---
F1 SeccompTrapPlatform, spin_ns=50us                       | median    1006.9 ns | min     878.1 | max    1499.4 | 15 x 20000
F2 SeccompTrapPlatform, spin_ns=0                          | median   22461.3 ns | min   16915.8 | max   28527.9 | 15 x 1000

--- derived from the medians above (ns) ---
vCPU-shaped filter on a native svc (K2 - K0)                   16.6
second vCPU-shaped filter (K2x2 - K2)                          -4.4
kernel trap part: SIGSYS delivery + rt_sigreturn (K3)         508.6
  beyond a filtered native svc (K3 - K2)                      352.2
  rt_sigreturn half (K5)                                      220.0
  trap + SIGSYS delivery half (K3 - K5)                       288.5
  live NEON state effect ((K3n - K0n) - (K3 - K0))             -6.4
stub handler register work (K4 - K3)                            2.4
hand-off, spin (H1)                                           271.7
parts, spin (K4 + H1)                                         782.7
whole, spin (F1)                                             1006.9
unaccounted, spin (F1 - K4 - H1)                              224.2
parts, futex (K4 + H2)                                      28201.2
whole, futex (F2)                                           22461.3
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
| Page fault (4 KiB anon) | 1.85 us/4KiB (mmap+fault=1.86 us/4KiB) | 6.80 us/4KiB (mmap+fault=6.87 us/4KiB) | 3.08 us/4KiB (mmap+fault=3.20 us/4KiB) |
## round 1, taskset -c 0-1, warden-old, loadavg 67.82 51.25 46.19
| Syscall (`getpid`) | 93.19 ns/call | 14306.23 ns/call | 3124.70 ns/call |
| Page fault (4 KiB anon) | 1.62 us/4KiB (mmap+fault=1.62 us/4KiB) | 3.78 us/4KiB (mmap+fault=3.85 us/4KiB) | 5.38 us/4KiB (mmap+fault=5.57 us/4KiB) |
## round 1, taskset -c 0-1, warden-new, loadavg 66.31 51.22 46.21
| Syscall (`getpid`) | 113.20 ns/call | 19008.79 ns/call | 2452.28 ns/call |
| Page fault (4 KiB anon) | 2.18 us/4KiB (mmap+fault=2.18 us/4KiB) | 2.99 us/4KiB (mmap+fault=3.22 us/4KiB) | 3.36 us/4KiB (mmap+fault=3.41 us/4KiB) |
## round 1, taskset -c 0-31, warden-old, loadavg 62.40 50.89 46.16
| Syscall (`getpid`) | 88.26 ns/call | 4346.85 ns/call | 2739.29 ns/call |
| Page fault (4 KiB anon) | 1.36 us/4KiB (mmap+fault=1.36 us/4KiB) | 3.19 us/4KiB (mmap+fault=3.42 us/4KiB) | 3.61 us/4KiB (mmap+fault=3.63 us/4KiB) |
## round 1, taskset -c 0-31, warden-new, loadavg 62.40 50.89 46.16
| Syscall (`getpid`) | 98.81 ns/call | 3958.04 ns/call | 2051.64 ns/call |
| Page fault (4 KiB anon) | 1.70 us/4KiB (mmap+fault=1.70 us/4KiB) | 2.94 us/4KiB (mmap+fault=3.11 us/4KiB) | 3.28 us/4KiB (mmap+fault=3.29 us/4KiB) |
## round 2, taskset -c 0, warden-old, loadavg 60.12 50.61 46.09
| Syscall (`getpid`) | 98.23 ns/call | 10459.60 ns/call | 111053.39 ns/call |
| Page fault (4 KiB anon) | 1.39 us/4KiB (mmap+fault=1.39 us/4KiB) | 3.33 us/4KiB (mmap+fault=3.46 us/4KiB) | 5.38 us/4KiB (mmap+fault=5.58 us/4KiB) |
## round 2, taskset -c 0, warden-new, loadavg 59.32 50.98 46.32
| Syscall (`getpid`) | 131.39 ns/call | 13369.26 ns/call | 8493.86 ns/call |
| Page fault (4 KiB anon) | 2.20 us/4KiB (mmap+fault=2.20 us/4KiB) | 4.86 us/4KiB (mmap+fault=4.91 us/4KiB) | 3.45 us/4KiB (mmap+fault=3.58 us/4KiB) |
## round 2, taskset -c 0-1, warden-old, loadavg 56.33 50.50 46.19
| Syscall (`getpid`) | 90.62 ns/call | 2810.46 ns/call | 2389.55 ns/call |
| Page fault (4 KiB anon) | 1.25 us/4KiB (mmap+fault=1.25 us/4KiB) | 2.61 us/4KiB (mmap+fault=2.78 us/4KiB) | 3.21 us/4KiB (mmap+fault=3.38 us/4KiB) |
## round 2, taskset -c 0-1, warden-new, loadavg 53.34 49.98 46.04
| Syscall (`getpid`) | 109.12 ns/call | 6979.28 ns/call | 11043.57 ns/call |
| Page fault (4 KiB anon) | 1.91 us/4KiB (mmap+fault=1.92 us/4KiB) | 2.47 us/4KiB (mmap+fault=2.50 us/4KiB) | 5.07 us/4KiB (mmap+fault=5.26 us/4KiB) |
## round 2, taskset -c 0-31, warden-old, loadavg 51.95 49.74 45.99
| Syscall (`getpid`) | 114.20 ns/call | 7513.89 ns/call | 2229.89 ns/call |
| Page fault (4 KiB anon) | 1.95 us/4KiB (mmap+fault=1.96 us/4KiB) | 2.73 us/4KiB (mmap+fault=2.96 us/4KiB) | 3.66 us/4KiB (mmap+fault=3.67 us/4KiB) |
## round 2, taskset -c 0-31, warden-new, loadavg 52.60 49.91 46.07
| Syscall (`getpid`) | 119.70 ns/call | 16865.26 ns/call | 2542.66 ns/call |
| Page fault (4 KiB anon) | 1.90 us/4KiB (mmap+fault=1.91 us/4KiB) | 4.68 us/4KiB (mmap+fault=4.82 us/4KiB) | 3.96 us/4KiB (mmap+fault=3.97 us/4KiB) |
## round 3, taskset -c 0, warden-old, loadavg 53.99 50.25 46.19
| Syscall (`getpid`) | 124.57 ns/call | 14623.48 ns/call | 112072.04 ns/call |
| Page fault (4 KiB anon) | 1.86 us/4KiB (mmap+fault=1.86 us/4KiB) | 5.89 us/4KiB (mmap+fault=6.06 us/4KiB) | 5.14 us/4KiB (mmap+fault=5.35 us/4KiB) |
## round 3, taskset -c 0, warden-new, loadavg 52.49 50.30 46.32
| Syscall (`getpid`) | 121.02 ns/call | 14339.81 ns/call | 11576.37 ns/call |
| Page fault (4 KiB anon) | 1.80 us/4KiB (mmap+fault=1.81 us/4KiB) | 4.04 us/4KiB (mmap+fault=4.10 us/4KiB) | 5.09 us/4KiB (mmap+fault=5.21 us/4KiB) |
## round 3, taskset -c 0-1, warden-old, loadavg 51.83 50.23 46.35
| Syscall (`getpid`) | 133.04 ns/call | 7067.33 ns/call | 2878.16 ns/call |
| Page fault (4 KiB anon) | 1.78 us/4KiB (mmap+fault=1.79 us/4KiB) | 4.07 us/4KiB (mmap+fault=4.11 us/4KiB) | 4.09 us/4KiB (mmap+fault=4.24 us/4KiB) |
## round 3, taskset -c 0-1, warden-new, loadavg 51.83 50.23 46.35
| Syscall (`getpid`) | 120.51 ns/call | 4866.55 ns/call | 2745.17 ns/call |
| Page fault (4 KiB anon) | 2.22 us/4KiB (mmap+fault=2.22 us/4KiB) | 3.04 us/4KiB (mmap+fault=3.09 us/4KiB) | 4.64 us/4KiB (mmap+fault=4.71 us/4KiB) |
## round 3, taskset -c 0-31, warden-old, loadavg 52.72 50.45 46.44
| Syscall (`getpid`) | 120.21 ns/call | 7465.70 ns/call | 2889.74 ns/call |
| Page fault (4 KiB anon) | 1.64 us/4KiB (mmap+fault=1.64 us/4KiB) | 5.04 us/4KiB (mmap+fault=5.12 us/4KiB) | 6.78 us/4KiB (mmap+fault=6.79 us/4KiB) |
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
cpus=1  idle  tight   | spin 5us     | p50=    16.77 us | p99=    31.99 us | mean=    16.43 us | cpu/trap=   16.48 us (warden    8.28 + stub    8.20) | traps/s=    60685 | patched 100%
cpus=1  idle  tight   | spin 2us     | p50=     9.73 us | p99=    21.02 us | mean=     9.58 us | cpu/trap=    9.60 us (warden    4.82 + stub    4.78) | traps/s=   103992 | patched 100%
cpus=1  idle  tight   | futex        | p50=     4.53 us | p99=    11.21 us | mean=     5.12 us | cpu/trap=    5.14 us (warden    2.59 + stub    2.55) | traps/s=   193705 | patched 100%
cpus=1  idle  tight   | adapt 50us   | p50=     5.29 us | p99=    12.24 us | mean=     5.65 us | cpu/trap=    5.69 us (warden    2.87 + stub    2.83) | traps/s=   175605 | patched 100%
cpus=1  idle  tight   | adapt 20us   | p50=     5.74 us | p99=    15.71 us | mean=     6.13 us | cpu/trap=    6.16 us (warden    3.12 + stub    3.04) | traps/s=   161905 | patched 100%
cpus=1  idle  tight   | adapt 10us   | p50=     6.05 us | p99=    15.23 us | mean=     6.66 us | cpu/trap=    6.66 us (warden    3.38 + stub    3.28) | traps/s=   149125 | patched 100%
cpus=1  idle  tight   | adapt 5us    | p50=     5.60 us | p99=    13.84 us | mean=     5.91 us | cpu/trap=    5.95 us (warden    3.01 + stub    2.94) | traps/s=   168048 | patched 100%
cpus=1  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    10.66 us | cpu/trap=    4.71 us (children rusage minus a noop run)
cpus=1  idle  compute | spin 50us    | p50=   270.85 us | p99=   417.02 us | mean=   281.76 us | cpu/trap=  281.50 us (warden   57.87 + stub  223.63) | traps/s=     3550 | patched  99%
cpus=1  idle  compute | spin 10us    | p50=   231.35 us | p99=   301.51 us | mean=   235.08 us | cpu/trap=  235.05 us (warden   17.42 + stub  217.63) | traps/s=     4252 | patched  99%
cpus=1  idle  compute | spin 5us     | p50=   219.91 us | p99=   323.97 us | mean=   225.48 us | cpu/trap=  225.09 us (warden   10.84 + stub  214.25) | traps/s=     4435 | patched  99%
cpus=1  idle  compute | spin 2us     | p50=   207.52 us | p99=   261.37 us | mean=   214.12 us | cpu/trap=  214.15 us (warden    7.15 + stub  206.99) | traps/s=     4670 | patched  99%
cpus=1  idle  compute | futex        | p50=   215.81 us | p99=   282.05 us | mean=   218.71 us | cpu/trap=  218.50 us (warden    6.12 + stub  212.38) | traps/s=     4572 | patched  99%
cpus=1  idle  compute | adapt 50us   | p50=   205.29 us | p99=   278.62 us | mean=   214.63 us | cpu/trap=  213.95 us (warden    5.82 + stub  208.13) | traps/s=     4660 | patched  99%
cpus=1  idle  compute | adapt 20us   | p50=   205.75 us | p99=   285.40 us | mean=   216.80 us | cpu/trap=  216.52 us (warden    5.93 + stub  210.59) | traps/s=     4612 | patched  99%
cpus=1  idle  compute | adapt 10us   | p50=   204.85 us | p99=   272.71 us | mean=   212.34 us | cpu/trap=  211.73 us (warden    5.27 + stub  206.45) | traps/s=     4710 | patched  99%
cpus=1  idle  compute | adapt 5us    | p50=   205.03 us | p99=   290.44 us | mean=   214.49 us | cpu/trap=  213.52 us (warden    5.53 + stub  207.98) | traps/s=     4662 | patched  99%
cpus=1  idle  burst   | spin 50us    | p50=   106.61 us | p99=  2082.46 us | mean=   124.89 us | cpu/trap=  124.86 us (warden   53.23 + stub   71.63) | traps/s=     8005 | patched 100%
cpus=1  idle  burst   | spin 10us    | p50=    15.93 us | p99=  2027.64 us | mean=    52.49 us | cpu/trap=   52.34 us (warden   13.80 + stub   38.54) | traps/s=    19040 | patched 100%
cpus=1  idle  burst   | spin 5us     | p50=    11.00 us | p99=  2029.84 us | mean=    44.70 us | cpu/trap=   44.74 us (warden    8.74 + stub   36.00) | traps/s=    22360 | patched 100%
cpus=1  idle  burst   | spin 2us     | p50=     7.95 us | p99=  2034.27 us | mean=    43.17 us | cpu/trap=   43.09 us (warden    5.90 + stub   37.19) | traps/s=    23200 | patched 100%
cpus=1  idle  burst   | futex        | p50=     5.65 us | p99=  2027.80 us | mean=    37.94 us | cpu/trap=   37.83 us (warden    3.45 + stub   34.38) | traps/s=    26400 | patched 100%
cpus=1  idle  burst   | adapt 50us   | p50=     5.67 us | p99=  2058.68 us | mean=    39.70 us | cpu/trap=   39.70 us (warden    3.84 + stub   35.86) | traps/s=    25280 | patched 100%
cpus=1  idle  burst   | adapt 20us   | p50=     6.84 us | p99=  2248.24 us | mean=    45.39 us | cpu/trap=   45.36 us (warden    4.54 + stub   40.82) | traps/s=    22080 | patched 100%
cpus=1  idle  burst   | adapt 10us   | p50=     5.70 us | p99=  2044.55 us | mean=    39.46 us | cpu/trap=   39.46 us (warden    3.74 + stub   35.73) | traps/s=    25318 | patched 100%
cpus=1  idle  burst   | adapt 5us    | p50=     6.38 us | p99=  2157.64 us | mean=    42.72 us | cpu/trap=   42.50 us (warden    4.11 + stub   38.39) | traps/s=    23388 | patched 100%
cpus=1  idle  wblock  | spin 50us    | p50=   107.71 us | p99=   155.50 us | mean=   107.20 us | cpu/trap=  105.79 us (warden   52.80 + stub   52.99) | traps/s=     7118 | patched 100%
cpus=1  idle  wblock  | spin 10us    | p50=    26.76 us | p99=    53.99 us | mean=    26.27 us | cpu/trap=   25.65 us (warden   12.70 + stub   12.94) | traps/s=    16795 | patched 100%
cpus=1  idle  wblock  | spin 5us     | p50=    16.37 us | p99=    41.09 us | mean=    15.53 us | cpu/trap=   15.61 us (warden    7.92 + stub    7.69) | traps/s=    20638 | patched 100%
cpus=1  idle  wblock  | spin 2us     | p50=     9.74 us | p99=    37.34 us | mean=    10.13 us | cpu/trap=   10.01 us (warden    5.13 + stub    4.88) | traps/s=    23245 | patched 100%
cpus=1  idle  wblock  | futex        | p50=     4.58 us | p99=    23.15 us | mean=     5.67 us | cpu/trap=    5.63 us (warden    2.99 + stub    2.64) | traps/s=    25825 | patched 100%
cpus=1  idle  wblock  | adapt 50us   | p50=     4.79 us | p99=    23.53 us | mean=     6.48 us | cpu/trap=    6.02 us (warden    3.20 + stub    2.82) | traps/s=    25092 | patched 100%
cpus=1  idle  wblock  | adapt 20us   | p50=     4.38 us | p99=    22.83 us | mean=     5.55 us | cpu/trap=    5.60 us (warden    2.97 + stub    2.63) | traps/s=    25922 | patched 100%
cpus=1  idle  wblock  | adapt 10us   | p50=     5.62 us | p99=    47.64 us | mean=     7.46 us | cpu/trap=    7.04 us (warden    3.75 + stub    3.29) | traps/s=    24652 | patched 100%
cpus=1  idle  wblock  | adapt 5us    | p50=     5.44 us | p99=    39.58 us | mean=     7.27 us | cpu/trap=    6.58 us (warden    3.49 + stub    3.09) | traps/s=    24000 | patched 100%
cpus=1  idle  fault   | spin 50us    | p50=   247.55 us | p99=   322.28 us | mean=   248.07 us | cpu/trap=  247.40 us (warden  117.44 + stub  129.96) | traps/s=     4030 | patched  41%
cpus=1  idle  fault   | spin 10us    | p50=    64.65 us | p99=   119.43 us | mean=    69.83 us | cpu/trap=   69.57 us (warden   30.98 + stub   38.59) | traps/s=    14310 | patched  84%
cpus=1  idle  fault   | spin 5us     | p50=    52.63 us | p99=    95.55 us | mean=    54.96 us | cpu/trap=   55.02 us (warden   21.83 + stub   33.19) | traps/s=    18162 | patched  87%
cpus=1  idle  fault   | spin 2us     | p50=    45.23 us | p99=    83.28 us | mean=    46.16 us | cpu/trap=   46.20 us (warden   18.33 + stub   27.87) | traps/s=    21618 | patched  89%
cpus=1  idle  fault   | futex        | p50=    34.44 us | p99=    73.11 us | mean=    35.21 us | cpu/trap=   35.13 us (warden   13.58 + stub   21.55) | traps/s=    28332 | patched  92%
cpus=1  idle  fault   | adapt 50us   | p50=    33.50 us | p99=    72.32 us | mean=    34.99 us | cpu/trap=   35.04 us (warden   13.58 + stub   21.47) | traps/s=    28508 | patched  92%
cpus=1  idle  fault   | adapt 20us   | p50=    24.12 us | p99=    61.40 us | mean=    27.51 us | cpu/trap=   27.57 us (warden   10.81 + stub   16.77) | traps/s=    36275 | patched  93%
cpus=1  idle  fault   | adapt 10us   | p50=    23.02 us | p99=    57.74 us | mean=    24.06 us | cpu/trap=   24.10 us (warden    9.49 + stub   14.61) | traps/s=    41492 | patched  94%
cpus=1  idle  fault   | adapt 5us    | p50=    23.70 us | p99=    61.93 us | mean=    26.43 us | cpu/trap=   26.48 us (warden   10.46 + stub   16.02) | traps/s=    37770 | patched  94%
cpus=1  idle  mm      | spin 50us    | p50=   125.48 us | p99=   157.38 us | mean=   118.30 us | cpu/trap=  117.80 us (warden   58.76 + stub   59.04) | traps/s=     8445 | patched   0%
cpus=1  idle  mm      | spin 10us    | p50=    32.21 us | p99=    58.42 us | mean=    32.73 us | cpu/trap=   32.79 us (warden   16.08 + stub   16.71) | traps/s=    30485 | patched   0%
cpus=1  idle  mm      | spin 5us     | p50=    22.27 us | p99=    55.69 us | mean=    23.26 us | cpu/trap=   23.27 us (warden   11.19 + stub   12.08) | traps/s=    42855 | patched   0%
cpus=1  idle  mm      | spin 2us     | p50=    12.17 us | p99=    29.04 us | mean=    13.04 us | cpu/trap=   13.07 us (warden    6.20 + stub    6.87) | traps/s=    76448 | patched   0%
cpus=1  idle  mm      | futex        | p50=     8.64 us | p99=    25.60 us | mean=     9.35 us | cpu/trap=    9.32 us (warden    4.07 + stub    5.25) | traps/s=   106538 | patched   0%
cpus=1  idle  mm      | adapt 50us   | p50=     7.97 us | p99=    23.80 us | mean=     8.61 us | cpu/trap=    8.62 us (warden    3.78 + stub    4.84) | traps/s=   115660 | patched   0%
cpus=1  idle  mm      | adapt 20us   | p50=     9.63 us | p99=    34.02 us | mean=    11.73 us | cpu/trap=   11.67 us (warden    5.06 + stub    6.61) | traps/s=    84842 | patched   0%
cpus=1  idle  mm      | adapt 10us   | p50=     8.42 us | p99=    29.48 us | mean=     9.66 us | cpu/trap=    9.67 us (warden    4.19 + stub    5.47) | traps/s=   103068 | patched   0%
cpus=1  idle  mm      | adapt 5us    | p50=     8.74 us | p99=    23.61 us | mean=     9.93 us | cpu/trap=    9.95 us (warden    4.35 + stub    5.60) | traps/s=   100308 | patched   0%
cpus=1  burn  tight   | spin 50us    | p50=   111.51 us | p99=  5253.72 us | mean=   290.48 us | cpu/trap=  113.86 us (warden   57.28 + stub   56.58) | traps/s=     3442 | patched  99%
cpus=1  burn  tight   | spin 10us    | p50=    31.53 us | p99=  2853.70 us | mean=    89.06 us | cpu/trap=   33.12 us (warden   17.48 + stub   15.64) | traps/s=    11270 | patched 100%
cpus=1  burn  tight   | spin 5us     | p50=    21.23 us | p99=  1558.87 us | mean=    74.61 us | cpu/trap=   22.51 us (warden   11.98 + stub   10.53) | traps/s=    13658 | patched 100%
cpus=1  burn  tight   | spin 2us     | p50=    14.78 us | p99=    43.86 us | mean=    42.39 us | cpu/trap=   15.23 us (warden    8.41 + stub    6.82) | traps/s=    23788 | patched 100%
cpus=1  burn  tight   | futex        | p50=    11.10 us | p99=    47.71 us | mean=    34.25 us | cpu/trap=   12.19 us (warden    6.49 + stub    5.70) | traps/s=    29432 | patched 100%
cpus=1  burn  tight   | adapt 50us   | p50=    11.48 us | p99=   141.24 us | mean=    39.80 us | cpu/trap=   12.64 us (warden    6.72 + stub    5.93) | traps/s=    25090 | patched 100%
cpus=1  burn  tight   | adapt 20us   | p50=    10.81 us | p99=    39.31 us | mean=    34.42 us | cpu/trap=   11.64 us (warden    6.18 + stub    5.46) | traps/s=    29005 | patched 100%
cpus=1  burn  tight   | adapt 10us   | p50=    11.24 us | p99=    36.75 us | mean=    33.93 us | cpu/trap=   12.02 us (warden    6.39 + stub    5.63) | traps/s=    29430 | patched 100%
cpus=1  burn  tight   | adapt 5us    | p50=    11.19 us | p99=    36.05 us | mean=    33.67 us | cpu/trap=   11.97 us (warden    6.32 + stub    5.65) | traps/s=    29678 | patched 100%
cpus=1  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    91.63 us | cpu/trap=   19.82 us (children rusage minus a noop run)
cpus=1  pack  tight   | spin 50us    | p50=   227.50 us | p99=   466.34 us | mean=   235.64 us | cpu/trap=  116.13 us (warden   58.80 + stub   57.33) | traps/s=     8488 | patched  99%
cpus=1  pack  tight   | spin 10us    | p50=    61.30 us | p99=   123.02 us | mean=    63.77 us | cpu/trap=   31.92 us (warden   16.14 + stub   15.78) | traps/s=    31338 | patched 100%
cpus=1  pack  tight   | spin 5us     | p50=    40.53 us | p99=    95.57 us | mean=    43.32 us | cpu/trap=   21.23 us (warden   10.84 + stub   10.39) | traps/s=    46115 | patched 100%
cpus=1  pack  tight   | spin 2us     | p50=    28.22 us | p99=    70.80 us | mean=    29.73 us | cpu/trap=   14.84 us (warden    7.71 + stub    7.13) | traps/s=    67140 | patched 100%
cpus=1  pack  tight   | futex        | p50=    16.12 us | p99=    47.64 us | mean=    17.53 us | cpu/trap=    8.78 us (warden    4.63 + stub    4.15) | traps/s=   113808 | patched 100%
cpus=1  pack  tight   | adapt 50us   | p50=    15.67 us | p99=    46.99 us | mean=    17.06 us | cpu/trap=    8.55 us (warden    4.50 + stub    4.05) | traps/s=   116948 | patched 100%
cpus=1  pack  tight   | adapt 20us   | p50=    16.29 us | p99=    50.48 us | mean=    17.94 us | cpu/trap=    8.99 us (warden    4.79 + stub    4.20) | traps/s=   111238 | patched 100%
cpus=1  pack  tight   | adapt 10us   | p50=    16.49 us | p99=    55.47 us | mean=    18.53 us | cpu/trap=    9.19 us (warden    4.87 + stub    4.32) | traps/s=   107668 | patched 100%
cpus=1  pack  tight   | adapt 5us    | p50=    15.61 us | p99=    52.78 us | mean=    16.98 us | cpu/trap=    8.45 us (warden    4.49 + stub    3.96) | traps/s=   117488 | patched 100%
cpus=1  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    29.15 us | cpu/trap=   10.11 us (children rusage minus a noop run)
cpus=1  done | loadavg 40.19 56.45 87.64
--- 2 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] ---
cpus=2  idle  tight   | spin 50us    | p50=     0.35 us | p99=     1.37 us | mean=     0.56 us | cpu/trap=    1.15 us (warden    0.57 + stub    0.57) | traps/s=  1680095 | patched 100%
cpus=2  idle  tight   | spin 10us    | p50=     0.30 us | p99=     1.24 us | mean=     0.48 us | cpu/trap=    0.95 us (warden    0.48 + stub    0.47) | traps/s=  1951438 | patched 100%
cpus=2  idle  tight   | spin 5us     | p50=     0.32 us | p99=    78.57 us | mean=     2.91 us | cpu/trap=    3.24 us (warden    1.65 + stub    1.59) | traps/s=   339748 | patched 100%
cpus=2  idle  tight   | spin 2us     | p50=     0.69 us | p99=    86.70 us | mean=    13.27 us | cpu/trap=   12.29 us (warden    6.36 + stub    5.93) | traps/s=    75090 | patched 100%
cpus=2  idle  tight   | futex        | p50=    70.95 us | p99=   101.91 us | mean=    67.98 us | cpu/trap=   55.94 us (warden   28.95 + stub   26.99) | traps/s=    14682 | patched 100%
cpus=2  idle  tight   | adapt 50us   | p50=     0.33 us | p99=     1.30 us | mean=     0.51 us | cpu/trap=    1.08 us (warden    0.54 + stub    0.54) | traps/s=  1848125 | patched 100%
cpus=2  idle  tight   | adapt 20us   | p50=     0.30 us | p99=     1.17 us | mean=     0.40 us | cpu/trap=    0.84 us (warden    0.42 + stub    0.42) | traps/s=  2351490 | patched 100%
cpus=2  idle  tight   | adapt 10us   | p50=    67.06 us | p99=   118.50 us | mean=    51.22 us | cpu/trap=   42.12 us (warden   22.04 + stub   20.07) | traps/s=    19485 | patched 100%
cpus=2  idle  tight   | adapt 5us    | p50=    68.81 us | p99=   107.13 us | mean=    55.11 us | cpu/trap=   45.44 us (warden   23.74 + stub   21.70) | traps/s=    18108 | patched 100%
cpus=2  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     3.20 us | cpu/trap=    5.87 us (children rusage minus a noop run)
cpus=2  idle  compute | spin 50us    | p50=   255.42 us | p99=   401.05 us | mean=   271.77 us | cpu/trap=  323.30 us (warden   64.95 + stub  258.35) | traps/s=     3678 | patched  99%
cpus=2  idle  compute | spin 10us    | p50=   269.78 us | p99=   391.50 us | mean=   273.13 us | cpu/trap=  274.60 us (warden   27.04 + stub  247.56) | traps/s=     3660 | patched  99%
cpus=2  idle  compute | spin 5us     | p50=   244.70 us | p99=   399.72 us | mean=   252.78 us | cpu/trap=  251.56 us (warden   13.20 + stub  238.36) | traps/s=     3955 | patched  99%
cpus=2  idle  compute | spin 2us     | p50=   263.76 us | p99=   412.19 us | mean=   272.05 us | cpu/trap=  267.36 us (warden   11.31 + stub  256.05) | traps/s=     3675 | patched  99%
cpus=2  idle  compute | futex        | p50=   258.04 us | p99=  1040.83 us | mean=   302.04 us | cpu/trap=  264.25 us (warden    9.34 + stub  254.91) | traps/s=     3310 | patched  99%
cpus=2  idle  compute | adapt 50us   | p50=   278.27 us | p99=   768.10 us | mean=   318.15 us | cpu/trap=  290.95 us (warden   13.57 + stub  277.37) | traps/s=     3142 | patched  99%
cpus=2  idle  compute | adapt 20us   | p50=   301.50 us | p99=   613.55 us | mean=   326.52 us | cpu/trap=  312.58 us (warden   18.22 + stub  294.36) | traps/s=     3062 | patched  99%
cpus=2  idle  compute | adapt 10us   | p50=   273.82 us | p99=   507.83 us | mean=   287.39 us | cpu/trap=  278.60 us (warden   19.03 + stub  259.57) | traps/s=     3480 | patched  99%
cpus=2  idle  compute | adapt 5us    | p50=   277.86 us | p99=   468.47 us | mean=   288.29 us | cpu/trap=  273.26 us (warden   31.88 + stub  241.38) | traps/s=     3468 | patched  99%
cpus=2  idle  burst   | spin 50us    | p50=     0.42 us | p99=  2078.10 us | mean=    36.34 us | cpu/trap=   37.92 us (warden    2.02 + stub   35.90) | traps/s=    27520 | patched 100%
cpus=2  idle  burst   | spin 10us    | p50=     0.75 us | p99=  2341.08 us | mean=    49.49 us | cpu/trap=   48.70 us (warden    6.40 + stub   42.30) | traps/s=    20325 | patched 100%
cpus=2  idle  burst   | spin 5us     | p50=    12.29 us | p99=  2683.51 us | mean=    62.08 us | cpu/trap=   59.89 us (warden    9.45 + stub   50.44) | traps/s=    16160 | patched 100%
cpus=2  idle  burst   | spin 2us     | p50=    10.90 us | p99=  2508.25 us | mean=    70.57 us | cpu/trap=   66.33 us (warden   14.52 + stub   51.82) | traps/s=    14240 | patched 100%
cpus=2  idle  burst   | futex        | p50=     7.81 us | p99=  2540.33 us | mean=    57.76 us | cpu/trap=   54.59 us (warden    7.77 + stub   46.82) | traps/s=    17295 | patched 100%
cpus=2  idle  burst   | adapt 50us   | p50=     1.19 us | p99=  2414.62 us | mean=    48.71 us | cpu/trap=   48.29 us (warden    5.29 + stub   43.01) | traps/s=    20548 | patched 100%
cpus=2  idle  burst   | adapt 20us   | p50=     5.19 us | p99=  2389.13 us | mean=    55.23 us | cpu/trap=   52.71 us (warden    7.96 + stub   44.75) | traps/s=    18085 | patched 100%
cpus=2  idle  burst   | adapt 10us   | p50=     7.83 us | p99=  2585.49 us | mean=    56.08 us | cpu/trap=   54.56 us (warden    7.28 + stub   47.28) | traps/s=    17812 | patched 100%
cpus=2  idle  burst   | adapt 5us    | p50=     6.73 us | p99=  2434.65 us | mean=    61.12 us | cpu/trap=   56.65 us (warden    9.58 + stub   47.07) | traps/s=    16438 | patched 100%
cpus=2  idle  wblock  | spin 50us    | p50=   107.62 us | p99=   147.70 us | mean=    68.23 us | cpu/trap=   68.76 us (warden   34.35 + stub   34.42) | traps/s=     9920 | patched 100%
cpus=2  idle  wblock  | spin 10us    | p50=    28.11 us | p99=   144.75 us | mean=    30.03 us | cpu/trap=   22.10 us (warden   11.21 + stub   10.90) | traps/s=    15785 | patched 100%
cpus=2  idle  wblock  | spin 5us     | p50=    18.01 us | p99=    56.14 us | mean=    23.03 us | cpu/trap=   17.86 us (warden    9.16 + stub    8.69) | traps/s=    17328 | patched 100%
cpus=2  idle  wblock  | spin 2us     | p50=    14.98 us | p99=    98.22 us | mean=    39.45 us | cpu/trap=   35.55 us (warden   18.39 + stub   17.16) | traps/s=    13890 | patched 100%
cpus=2  idle  wblock  | futex        | p50=     5.67 us | p99=   100.28 us | mean=    29.98 us | cpu/trap=   25.06 us (warden   12.98 + stub   12.09) | traps/s=    15948 | patched 100%
cpus=2  idle  wblock  | adapt 50us   | p50=     5.63 us | p99=   110.27 us | mean=    21.06 us | cpu/trap=   17.93 us (warden    9.38 + stub    8.54) | traps/s=    18505 | patched 100%
cpus=2  idle  wblock  | adapt 20us   | p50=     5.89 us | p99=    88.13 us | mean=    11.16 us | cpu/trap=    9.81 us (warden    5.21 + stub    4.60) | traps/s=    22560 | patched 100%
cpus=2  idle  wblock  | adapt 10us   | p50=     6.03 us | p99=    84.61 us | mean=    10.91 us | cpu/trap=    9.94 us (warden    5.25 + stub    4.68) | traps/s=    22760 | patched 100%
cpus=2  idle  wblock  | adapt 5us    | p50=     6.04 us | p99=    94.26 us | mean=    13.50 us | cpu/trap=   11.59 us (warden    6.13 + stub    5.45) | traps/s=    20988 | patched 100%
cpus=2  idle  fault   | spin 50us    | p50=   122.00 us | p99=   243.09 us | mean=   130.75 us | cpu/trap=  211.44 us (warden   80.14 + stub  131.30) | traps/s=     7642 | patched  69%
cpus=2  idle  fault   | spin 10us    | p50=   161.68 us | p99=   224.68 us | mean=   154.08 us | cpu/trap=  171.09 us (warden   78.52 + stub   92.58) | traps/s=     6485 | patched  64%
cpus=2  idle  fault   | spin 5us     | p50=   163.45 us | p99=   226.04 us | mean=   163.67 us | cpu/trap=  159.73 us (warden   74.05 + stub   85.68) | traps/s=     6105 | patched  62%
cpus=2  idle  fault   | spin 2us     | p50=   162.37 us | p99=   240.62 us | mean=   142.52 us | cpu/trap=  129.12 us (warden   58.84 + stub   70.27) | traps/s=     7010 | patched  66%
cpus=2  idle  fault   | futex        | p50=   184.40 us | p99=   284.63 us | mean=   183.09 us | cpu/trap=  158.77 us (warden   66.63 + stub   92.14) | traps/s=     5458 | patched  64%
cpus=2  idle  fault   | adapt 50us   | p50=    13.69 us | p99=   194.58 us | mean=    27.15 us | cpu/trap=   46.54 us (warden   16.96 + stub   29.58) | traps/s=    36790 | patched  93%
cpus=2  idle  fault   | adapt 20us   | p50=   174.96 us | p99=   249.34 us | mean=   173.41 us | cpu/trap=  151.13 us (warden   68.33 + stub   82.80) | traps/s=     5762 | patched  59%
cpus=2  idle  fault   | adapt 10us   | p50=    28.06 us | p99=   212.33 us | mean=    41.79 us | cpu/trap=   38.97 us (warden   16.32 + stub   22.65) | traps/s=    23898 | patched  89%
cpus=2  idle  fault   | adapt 5us    | p50=    27.10 us | p99=   127.34 us | mean=    36.18 us | cpu/trap=   30.95 us (warden   11.87 + stub   19.07) | traps/s=    27602 | patched  91%
cpus=2  idle  mm      | spin 50us    | p50=    64.05 us | p99=   144.45 us | mean=    62.94 us | cpu/trap=   61.25 us (warden   30.46 + stub   30.79) | traps/s=    15902 | patched   0%
cpus=2  idle  mm      | spin 10us    | p50=    31.24 us | p99=   179.62 us | mean=    32.79 us | cpu/trap=   27.98 us (warden   13.65 + stub   14.33) | traps/s=    30425 | patched   0%
cpus=2  idle  mm      | spin 5us     | p50=    20.19 us | p99=    53.07 us | mean=    23.17 us | cpu/trap=   20.60 us (warden   10.02 + stub   10.59) | traps/s=    43060 | patched   0%
cpus=2  idle  mm      | spin 2us     | p50=    13.61 us | p99=   102.27 us | mean=    20.18 us | cpu/trap=   17.55 us (warden    8.27 + stub    9.27) | traps/s=    49415 | patched   0%
cpus=2  idle  mm      | futex        | p50=    10.22 us | p99=    38.11 us | mean=    11.74 us | cpu/trap=   11.65 us (warden    5.06 + stub    6.60) | traps/s=    84800 | patched   0%
cpus=2  idle  mm      | adapt 50us   | p50=    10.20 us | p99=    37.98 us | mean=    11.81 us | cpu/trap=   11.65 us (warden    5.06 + stub    6.59) | traps/s=    84252 | patched   0%
cpus=2  idle  mm      | adapt 20us   | p50=    10.18 us | p99=   122.35 us | mean=    24.43 us | cpu/trap=   21.70 us (warden    9.89 + stub   11.81) | traps/s=    40810 | patched   0%
cpus=2  idle  mm      | adapt 10us   | p50=    10.74 us | p99=   115.65 us | mean=    28.71 us | cpu/trap=   25.30 us (warden   11.55 + stub   13.75) | traps/s=    34742 | patched   0%
cpus=2  idle  mm      | adapt 5us    | p50=    80.14 us | p99=   138.63 us | mean=    62.06 us | cpu/trap=   53.18 us (warden   24.85 + stub   28.33) | traps/s=    16085 | patched   0%
cpus=2  split tight   | spin 50us    | p50=     0.33 us | p99=     1.46 us | mean=     0.52 us | cpu/trap=    1.08 us (warden    0.54 + stub    0.54) | traps/s=  1834348 | patched 100%
cpus=2  split tight   | spin 10us    | p50=     0.31 us | p99=     1.25 us | mean=     0.47 us | cpu/trap=    0.93 us (warden    0.47 + stub    0.47) | traps/s=  2009690 | patched 100%
cpus=2  split tight   | spin 5us     | p50=     0.32 us | p99=    79.55 us | mean=     2.66 us | cpu/trap=    3.02 us (warden    1.55 + stub    1.47) | traps/s=   371278 | patched 100%
cpus=2  split tight   | spin 2us     | p50=     0.62 us | p99=   101.01 us | mean=    21.99 us | cpu/trap=   18.65 us (warden    9.65 + stub    8.99) | traps/s=    45345 | patched 100%
cpus=2  split tight   | futex        | p50=    81.14 us | p99=   370.18 us | mean=   102.29 us | cpu/trap=   62.28 us (warden   31.07 + stub   31.21) | traps/s=     9812 | patched 100%
cpus=2  split tight   | adapt 50us   | p50=     0.37 us | p99=     1.51 us | mean=     0.59 us | cpu/trap=    1.23 us (warden    0.62 + stub    0.62) | traps/s=  1618560 | patched 100%
cpus=2  split tight   | adapt 20us   | p50=     0.35 us | p99=     1.82 us | mean=     1.69 us | cpu/trap=    1.21 us (warden    0.61 + stub    0.60) | traps/s=   579902 | patched 100%
cpus=2  split tight   | adapt 10us   | p50=     0.41 us | p99=    93.28 us | mean=     6.40 us | cpu/trap=    4.20 us (warden    2.18 + stub    2.02) | traps/s=   155460 | patched 100%
cpus=2  split tight   | adapt 5us    | p50=    71.16 us | p99=   166.54 us | mean=    68.03 us | cpu/trap=   54.60 us (warden   28.33 + stub   26.27) | traps/s=    14672 | patched 100%
cpus=2  split burst   | spin 50us    | p50=     0.61 us | p99=  2311.06 us | mean=    43.99 us | cpu/trap=   40.46 us (warden    1.84 + stub   38.62) | traps/s=    22720 | patched 100%
cpus=2  split burst   | spin 10us    | p50=     0.36 us | p99=  2483.36 us | mean=    55.38 us | cpu/trap=   42.30 us (warden    2.12 + stub   40.18) | traps/s=    18242 | patched 100%
cpus=2  split burst   | spin 5us     | p50=     0.35 us | p99=  2564.76 us | mean=    56.40 us | cpu/trap=   45.89 us (warden    3.41 + stub   42.48) | traps/s=    17758 | patched 100%
cpus=2  split burst   | spin 2us     | p50=    58.98 us | p99=  2482.84 us | mean=    95.83 us | cpu/trap=   80.39 us (warden   22.26 + stub   58.12) | traps/s=    10425 | patched 100%
cpus=2  split burst   | futex        | p50=    75.79 us | p99=  2189.01 us | mean=   111.19 us | cpu/trap=   95.57 us (warden   31.77 + stub   63.80) | traps/s=     8982 | patched 100%
cpus=2  split burst   | adapt 50us   | p50=     0.41 us | p99=  2550.22 us | mean=    42.27 us | cpu/trap=   43.25 us (warden    2.33 + stub   40.92) | traps/s=    23680 | patched 100%
cpus=2  split burst   | adapt 20us   | p50=     0.69 us | p99=  2528.88 us | mean=    56.88 us | cpu/trap=   53.34 us (warden    7.34 + stub   45.99) | traps/s=    17600 | patched 100%
cpus=2  split burst   | adapt 10us   | p50=    62.50 us | p99=  2663.25 us | mean=   108.91 us | cpu/trap=   86.41 us (warden   24.06 + stub   62.35) | traps/s=     9190 | patched 100%
cpus=2  split burst   | adapt 5us    | p50=    68.73 us | p99=  2230.27 us | mean=   109.35 us | cpu/trap=   94.85 us (warden   29.90 + stub   64.95) | traps/s=     9135 | patched 100%
cpus=2  split mm      | spin 50us    | p50=     2.31 us | p99=     6.16 us | mean=     2.48 us | cpu/trap=    4.98 us (warden    2.49 + stub    2.49) | traps/s=   398172 | patched   0%
cpus=2  split mm      | spin 10us    | p50=     2.20 us | p99=    58.67 us | mean=     3.28 us | cpu/trap=    5.73 us (warden    2.81 + stub    2.92) | traps/s=   302268 | patched   0%
cpus=2  split mm      | spin 5us     | p50=     3.03 us | p99=   143.58 us | mean=    36.73 us | cpu/trap=   35.90 us (warden   17.07 + stub   18.83) | traps/s=    27170 | patched   0%
cpus=2  split mm      | spin 2us     | p50=    62.66 us | p99=   130.90 us | mean=    62.59 us | cpu/trap=   57.00 us (warden   26.67 + stub   30.32) | traps/s=    15952 | patched   0%
cpus=2  split mm      | futex        | p50=    86.44 us | p99=   163.88 us | mean=    88.61 us | cpu/trap=   72.45 us (warden   34.41 + stub   38.04) | traps/s=    11268 | patched   0%
cpus=2  split mm      | adapt 50us   | p50=     2.75 us | p99=     9.39 us | mean=     4.64 us | cpu/trap=    6.21 us (warden    3.11 + stub    3.10) | traps/s=   213628 | patched   0%
cpus=2  split mm      | adapt 20us   | p50=     2.98 us | p99=   109.51 us | mean=    16.16 us | cpu/trap=   10.31 us (warden    5.00 + stub    5.31) | traps/s=    61710 | patched   0%
cpus=2  split mm      | adapt 10us   | p50=     3.18 us | p99=  1458.38 us | mean=    72.97 us | cpu/trap=   23.81 us (warden   11.01 + stub   12.80) | traps/s=    13720 | patched   0%
cpus=2  split mm      | adapt 5us    | p50=    29.96 us | p99=  2008.48 us | mean=   116.22 us | cpu/trap=   42.22 us (warden   19.51 + stub   22.71) | traps/s=     8600 | patched   0%
cpus=2  burn  tight   | spin 50us    | p50=     0.39 us | p99=   114.36 us | mean=     9.11 us | cpu/trap=    3.17 us (warden    1.62 + stub    1.55) | traps/s=   109822 | patched 100%
cpus=2  burn  tight   | spin 10us    | p50=    27.76 us | p99=    67.61 us | mean=    59.44 us | cpu/trap=   26.31 us (warden   12.54 + stub   13.77) | traps/s=    16808 | patched 100%
cpus=2  burn  tight   | spin 5us     | p50=    18.80 us | p99=    42.89 us | mean=    30.27 us | cpu/trap=   18.71 us (warden    9.56 + stub    9.15) | traps/s=    33100 | patched 100%
cpus=2  burn  tight   | spin 2us     | p50=    14.62 us | p99=    41.82 us | mean=    40.41 us | cpu/trap=   14.67 us (warden    7.75 + stub    6.92) | traps/s=    24955 | patched 100%
cpus=2  burn  tight   | futex        | p50=    11.26 us | p99=    35.19 us | mean=    37.86 us | cpu/trap=   11.34 us (warden    5.95 + stub    5.39) | traps/s=    26380 | patched 100%
cpus=2  burn  tight   | adapt 50us   | p50=    11.47 us | p99=    39.02 us | mean=    35.97 us | cpu/trap=   11.60 us (warden    6.18 + stub    5.42) | traps/s=    27765 | patched 100%
cpus=2  burn  tight   | adapt 20us   | p50=    11.68 us | p99=    71.28 us | mean=    42.12 us | cpu/trap=   12.76 us (warden    6.80 + stub    5.96) | traps/s=    23832 | patched 100%
cpus=2  burn  tight   | adapt 10us   | p50=     7.32 us | p99=    23.45 us | mean=    12.77 us | cpu/trap=    8.12 us (warden    4.26 + stub    3.85) | traps/s=    77995 | patched 100%
cpus=2  burn  tight   | adapt 5us    | p50=     6.38 us | p99=    20.98 us | mean=    18.17 us | cpu/trap=    8.20 us (warden    4.25 + stub    3.95) | traps/s=    56258 | patched 100%
cpus=2  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    45.78 us | cpu/trap=   19.87 us (children rusage minus a noop run)
cpus=2  pack  tight   | spin 50us    | p50=     0.33 us | p99=   221.24 us | mean=     6.45 us | cpu/trap=    3.26 us (warden    1.62 + stub    1.64) | traps/s=   610448 | patched  99%
cpus=2  pack  tight   | spin 10us    | p50=    29.67 us | p99=   170.27 us | mean=    38.99 us | cpu/trap=   19.46 us (warden    9.84 + stub    9.61) | traps/s=   102498 | patched 100%
cpus=2  pack  tight   | spin 5us     | p50=    20.38 us | p99=   152.05 us | mean=    40.05 us | cpu/trap=   18.85 us (warden    9.55 + stub    9.30) | traps/s=    99780 | patched 100%
cpus=2  pack  tight   | spin 2us     | p50=    15.87 us | p99=   129.47 us | mean=    29.74 us | cpu/trap=   13.65 us (warden    6.96 + stub    6.70) | traps/s=   134268 | patched 100%
cpus=2  pack  tight   | futex        | p50=    14.38 us | p99=    74.24 us | mean=    19.21 us | cpu/trap=    8.91 us (warden    4.63 + stub    4.27) | traps/s=   208290 | patched  99%
cpus=2  pack  tight   | adapt 50us   | p50=    17.64 us | p99=    53.12 us | mean=    18.91 us | cpu/trap=    9.46 us (warden    5.01 + stub    4.45) | traps/s=   211065 | patched 100%
cpus=2  pack  tight   | adapt 20us   | p50=    14.68 us | p99=    56.85 us | mean=    16.49 us | cpu/trap=    8.26 us (warden    4.37 + stub    3.90) | traps/s=   241885 | patched 100%
cpus=2  pack  tight   | adapt 10us   | p50=    15.82 us | p99=    52.97 us | mean=    17.38 us | cpu/trap=    8.71 us (warden    4.66 + stub    4.05) | traps/s=   229512 | patched 100%
cpus=2  pack  tight   | adapt 5us    | p50=    15.30 us | p99=    50.68 us | mean=    16.84 us | cpu/trap=    8.41 us (warden    4.47 + stub    3.94) | traps/s=   236965 | patched 100%
cpus=2  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    35.59 us | cpu/trap=   20.18 us (children rusage minus a noop run)
cpus=2  done | loadavg 44.22 54.67 85.38
--- 4 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=4  idle  tight   | spin 50us    | p50=     0.32 us | p99=     1.37 us | mean=     0.48 us | cpu/trap=    1.02 us (warden    0.51 + stub    0.51) | traps/s=  1958920 | patched 100%
cpus=4  idle  tight   | spin 10us    | p50=     0.30 us | p99=     1.28 us | mean=     0.47 us | cpu/trap=    0.92 us (warden    0.46 + stub    0.46) | traps/s=  2006015 | patched 100%
cpus=4  idle  tight   | spin 5us     | p50=     0.33 us | p99=    75.31 us | mean=     2.72 us | cpu/trap=    3.18 us (warden    1.63 + stub    1.55) | traps/s=   362688 | patched 100%
cpus=4  idle  tight   | spin 2us     | p50=     0.63 us | p99=    90.63 us | mean=    19.72 us | cpu/trap=   17.95 us (warden    9.25 + stub    8.70) | traps/s=    50562 | patched 100%
cpus=4  idle  tight   | futex        | p50=    70.37 us | p99=   104.44 us | mean=    70.31 us | cpu/trap=   57.50 us (warden   29.89 + stub   27.62) | traps/s=    14198 | patched 100%
cpus=4  idle  tight   | adapt 50us   | p50=     0.31 us | p99=     1.16 us | mean=     0.41 us | cpu/trap=    0.86 us (warden    0.43 + stub    0.43) | traps/s=  2311400 | patched 100%
cpus=4  idle  tight   | adapt 20us   | p50=     0.56 us | p99=     1.54 us | mean=     0.60 us | cpu/trap=    1.25 us (warden    0.62 + stub    0.62) | traps/s=  1596542 | patched 100%
cpus=4  idle  tight   | adapt 10us   | p50=    71.28 us | p99=   105.66 us | mean=    57.35 us | cpu/trap=   47.42 us (warden   24.86 + stub   22.57) | traps/s=    17400 | patched 100%
cpus=4  idle  tight   | adapt 5us    | p50=    71.61 us | p99=   106.31 us | mean=    70.62 us | cpu/trap=   58.36 us (warden   30.39 + stub   27.96) | traps/s=    14135 | patched 100%
cpus=4  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     2.76 us | cpu/trap=    5.90 us (children rusage minus a noop run)
cpus=4  idle  compute | spin 50us    | p50=   236.35 us | p99=   315.39 us | mean=   242.93 us | cpu/trap=  305.43 us (warden   63.32 + stub  242.11) | traps/s=     4115 | patched  99%
cpus=4  idle  compute | spin 10us    | p50=   269.50 us | p99=   336.38 us | mean=   272.59 us | cpu/trap=  279.81 us (warden   40.67 + stub  239.14) | traps/s=     3668 | patched  99%
cpus=4  idle  compute | spin 5us     | p50=   272.29 us | p99=   354.43 us | mean=   277.99 us | cpu/trap=  273.87 us (warden   37.07 + stub  236.80) | traps/s=     3598 | patched  99%
cpus=4  idle  compute | spin 2us     | p50=   273.41 us | p99=   409.36 us | mean=   280.27 us | cpu/trap=  270.67 us (warden   33.99 + stub  236.68) | traps/s=     3568 | patched  99%
cpus=4  idle  compute | futex        | p50=   270.71 us | p99=   421.71 us | mean=   276.83 us | cpu/trap=  262.83 us (warden   31.56 + stub  231.27) | traps/s=     3612 | patched  99%
cpus=4  idle  compute | adapt 50us   | p50=   271.19 us | p99=   362.65 us | mean=   276.23 us | cpu/trap=  263.40 us (warden   31.75 + stub  231.65) | traps/s=     3620 | patched  99%
cpus=4  idle  compute | adapt 20us   | p50=   275.14 us | p99=   352.02 us | mean=   280.05 us | cpu/trap=  265.87 us (warden   32.25 + stub  233.63) | traps/s=     3570 | patched  99%
cpus=4  idle  compute | adapt 10us   | p50=   278.66 us | p99=   372.00 us | mean=   287.93 us | cpu/trap=  273.85 us (warden   32.92 + stub  240.94) | traps/s=     3472 | patched  99%
cpus=4  idle  compute | adapt 5us    | p50=   272.48 us | p99=   352.12 us | mean=   278.47 us | cpu/trap=  265.06 us (warden   31.10 + stub  233.96) | traps/s=     3590 | patched  99%
cpus=4  idle  burst   | spin 50us    | p50=     0.33 us | p99=  2023.47 us | mean=    32.34 us | cpu/trap=   33.89 us (warden    1.52 + stub   32.36) | traps/s=    31040 | patched 100%
cpus=4  idle  burst   | spin 10us    | p50=     0.31 us | p99=  2057.11 us | mean=    34.25 us | cpu/trap=   35.14 us (warden    1.57 + stub   33.57) | traps/s=    29280 | patched 100%
cpus=4  idle  burst   | spin 5us     | p50=     0.30 us | p99=  2052.76 us | mean=    43.09 us | cpu/trap=   43.58 us (warden    6.02 + stub   37.56) | traps/s=    23200 | patched 100%
cpus=4  idle  burst   | spin 2us     | p50=    72.89 us | p99=  2197.63 us | mean=    94.85 us | cpu/trap=   87.64 us (warden   26.69 + stub   60.95) | traps/s=    10568 | patched 100%
cpus=4  idle  burst   | futex        | p50=    69.61 us | p99=  2195.49 us | mean=    91.61 us | cpu/trap=   81.30 us (warden   23.97 + stub   57.33) | traps/s=    10902 | patched 100%
cpus=4  idle  burst   | adapt 50us   | p50=     0.59 us | p99=  2227.53 us | mean=    37.98 us | cpu/trap=   39.56 us (warden    2.09 + stub   37.48) | traps/s=    26400 | patched 100%
cpus=4  idle  burst   | adapt 20us   | p50=     0.55 us | p99=  2137.72 us | mean=    37.40 us | cpu/trap=   38.48 us (warden    1.91 + stub   36.56) | traps/s=    26720 | patched 100%
cpus=4  idle  burst   | adapt 10us   | p50=    71.22 us | p99=  2089.70 us | mean=   100.84 us | cpu/trap=   89.24 us (warden   29.64 + stub   59.60) | traps/s=     9905 | patched 100%
cpus=4  idle  burst   | adapt 5us    | p50=    76.30 us | p99=  2139.72 us | mean=   102.21 us | cpu/trap=   90.12 us (warden   28.75 + stub   61.38) | traps/s=     9772 | patched 100%
cpus=4  idle  wblock  | spin 50us    | p50=     0.63 us | p99=   118.04 us | mean=     4.61 us | cpu/trap=    6.32 us (warden    3.08 + stub    3.24) | traps/s=    26718 | patched 100%
cpus=4  idle  wblock  | spin 10us    | p50=     0.56 us | p99=    81.64 us | mean=     4.95 us | cpu/trap=    6.07 us (warden    3.17 + stub    2.89) | traps/s=    26560 | patched 100%
cpus=4  idle  wblock  | spin 5us     | p50=     0.33 us | p99=    87.51 us | mean=    15.41 us | cpu/trap=   15.88 us (warden    8.35 + stub    7.53) | traps/s=    20640 | patched 100%
cpus=4  idle  wblock  | spin 2us     | p50=    18.04 us | p99=   104.53 us | mean=    43.83 us | cpu/trap=   36.26 us (warden   18.69 + stub   17.56) | traps/s=    12800 | patched 100%
cpus=4  idle  wblock  | futex        | p50=    59.32 us | p99=   113.47 us | mean=    45.18 us | cpu/trap=   37.48 us (warden   19.61 + stub   17.87) | traps/s=    12778 | patched 100%
cpus=4  idle  wblock  | adapt 50us   | p50=     0.98 us | p99=   108.95 us | mean=     9.72 us | cpu/trap=    9.86 us (warden    5.13 + stub    4.73) | traps/s=    23040 | patched 100%
cpus=4  idle  wblock  | adapt 20us   | p50=     5.67 us | p99=   103.01 us | mean=    17.69 us | cpu/trap=   14.23 us (warden    7.54 + stub    6.69) | traps/s=    19515 | patched 100%
cpus=4  idle  wblock  | adapt 10us   | p50=    67.05 us | p99=   119.17 us | mean=    49.91 us | cpu/trap=   40.10 us (warden   20.91 + stub   19.19) | traps/s=    12055 | patched 100%
cpus=4  idle  wblock  | adapt 5us    | p50=     6.46 us | p99=   112.38 us | mean=    24.89 us | cpu/trap=   17.61 us (warden    9.19 + stub    8.42) | traps/s=    17120 | patched 100%
cpus=4  idle  fault   | spin 50us    | p50=     7.65 us | p99=   246.04 us | mean=    25.69 us | cpu/trap=   49.63 us (warden   18.05 + stub   31.58) | traps/s=    38845 | patched  93%
cpus=4  idle  fault   | spin 10us    | p50=   133.60 us | p99=  2098.93 us | mean=   185.78 us | cpu/trap=  144.26 us (warden   63.48 + stub   80.78) | traps/s=     5388 | patched  57%
cpus=4  idle  fault   | spin 5us     | p50=    48.47 us | p99=   200.69 us | mean=    58.35 us | cpu/trap=   54.42 us (warden   21.76 + stub   32.66) | traps/s=    17120 | patched  87%
cpus=4  idle  fault   | spin 2us     | p50=    37.79 us | p99=   219.20 us | mean=    49.65 us | cpu/trap=   46.34 us (warden   18.89 + stub   27.44) | traps/s=    20145 | patched  88%
cpus=4  idle  fault   | futex        | p50=    32.19 us | p99=   281.89 us | mean=    72.38 us | cpu/trap=   57.13 us (warden   23.90 + stub   33.23) | traps/s=    13802 | patched  85%
cpus=4  idle  fault   | adapt 50us   | p50=    24.36 us | p99=   274.91 us | mean=    40.86 us | cpu/trap=   47.80 us (warden   18.48 + stub   29.31) | traps/s=    24432 | patched  91%
cpus=4  idle  fault   | adapt 20us   | p50=    29.78 us | p99=   358.14 us | mean=    53.08 us | cpu/trap=   41.10 us (warden   16.65 + stub   24.45) | traps/s=    18820 | patched  88%
cpus=4  idle  fault   | adapt 10us   | p50=   177.68 us | p99=   555.98 us | mean=   167.50 us | cpu/trap=  136.95 us (warden   61.98 + stub   74.97) | traps/s=     5968 | patched  63%
cpus=4  idle  fault   | adapt 5us    | p50=   181.70 us | p99=   356.21 us | mean=   184.81 us | cpu/trap=  155.65 us (warden   71.46 + stub   84.19) | traps/s=     5408 | patched  57%
cpus=4  idle  mm      | spin 50us    | p50=     2.84 us | p99=    35.05 us | mean=     3.88 us | cpu/trap=    7.50 us (warden    3.75 + stub    3.75) | traps/s=   255268 | patched   0%
cpus=4  idle  mm      | spin 10us    | p50=     2.38 us | p99=   101.27 us | mean=     7.32 us | cpu/trap=   10.28 us (warden    5.00 + stub    5.28) | traps/s=   135900 | patched   0%
cpus=4  idle  mm      | spin 5us     | p50=    72.55 us | p99=   129.23 us | mean=    50.75 us | cpu/trap=   50.69 us (warden   24.16 + stub   26.53) | traps/s=    19668 | patched   0%
cpus=4  idle  mm      | spin 2us     | p50=    14.75 us | p99=   158.56 us | mean=    29.22 us | cpu/trap=   25.78 us (warden   12.18 + stub   13.60) | traps/s=    34145 | patched   0%
cpus=4  idle  mm      | futex        | p50=    82.02 us | p99=   195.96 us | mean=    66.67 us | cpu/trap=   56.62 us (warden   26.85 + stub   29.77) | traps/s=    14970 | patched   0%
cpus=4  idle  mm      | adapt 50us   | p50=     2.71 us | p99=     9.01 us | mean=     3.09 us | cpu/trap=    6.19 us (warden    3.09 + stub    3.10) | traps/s=   319828 | patched   0%
cpus=4  idle  mm      | adapt 20us   | p50=    85.53 us | p99=   143.22 us | mean=    71.65 us | cpu/trap=   61.56 us (warden   29.16 + stub   32.39) | traps/s=    13932 | patched   0%
cpus=4  idle  mm      | adapt 10us   | p50=    47.55 us | p99=   123.66 us | mean=    49.09 us | cpu/trap=   42.33 us (warden   19.76 + stub   22.57) | traps/s=    20332 | patched   0%
cpus=4  idle  mm      | adapt 5us    | p50=    10.26 us | p99=   128.71 us | mean=    35.52 us | cpu/trap=   30.57 us (warden   14.16 + stub   16.41) | traps/s=    28100 | patched   0%
cpus=4  split tight   | spin 50us    | p50=     0.34 us | p99=     1.51 us | mean=     0.54 us | cpu/trap=    1.14 us (warden    0.57 + stub    0.57) | traps/s=  1754388 | patched 100%
cpus=4  split tight   | spin 10us    | p50=     0.30 us | p99=     1.39 us | mean=     0.47 us | cpu/trap=    0.91 us (warden    0.46 + stub    0.45) | traps/s=  1994260 | patched 100%
cpus=4  split tight   | spin 5us     | p50=     0.30 us | p99=    73.58 us | mean=     2.47 us | cpu/trap=    2.77 us (warden    1.42 + stub    1.35) | traps/s=   399745 | patched 100%
cpus=4  split tight   | spin 2us     | p50=     0.81 us | p99=   104.45 us | mean=    25.61 us | cpu/trap=   22.45 us (warden   11.64 + stub   10.81) | traps/s=    38948 | patched 100%
cpus=4  split tight   | futex        | p50=    73.27 us | p99=   159.14 us | mean=    75.38 us | cpu/trap=   58.29 us (warden   30.68 + stub   27.61) | traps/s=    13242 | patched 100%
cpus=4  split tight   | adapt 50us   | p50=     0.35 us | p99=     1.36 us | mean=     0.55 us | cpu/trap=    1.16 us (warden    0.58 + stub    0.58) | traps/s=  1715878 | patched 100%
cpus=4  split tight   | adapt 20us   | p50=     0.31 us | p99=     1.23 us | mean=     0.43 us | cpu/trap=    0.91 us (warden    0.46 + stub    0.46) | traps/s=  2172032 | patched 100%
cpus=4  split tight   | adapt 10us   | p50=     0.33 us | p99=    67.72 us | mean=     1.89 us | cpu/trap=    2.08 us (warden    1.06 + stub    1.02) | traps/s=   519782 | patched 100%
cpus=4  split tight   | adapt 5us    | p50=    73.82 us | p99=   425.03 us | mean=    91.22 us | cpu/trap=   56.13 us (warden   31.34 + stub   24.79) | traps/s=    10945 | patched 100%
cpus=4  split burst   | spin 50us    | p50=     0.42 us | p99=  2134.03 us | mean=    38.56 us | cpu/trap=   38.78 us (warden    2.09 + stub   36.69) | traps/s=    25920 | patched 100%
cpus=4  split burst   | spin 10us    | p50=     0.40 us | p99=  2411.23 us | mean=    42.66 us | cpu/trap=   41.80 us (warden    2.35 + stub   39.46) | traps/s=    23520 | patched 100%
cpus=4  split burst   | spin 5us     | p50=     0.37 us | p99=  2467.45 us | mean=    47.95 us | cpu/trap=   45.71 us (warden    4.15 + stub   41.57) | traps/s=    20960 | patched 100%
cpus=4  split burst   | spin 2us     | p50=    49.36 us | p99=  2520.29 us | mean=    85.29 us | cpu/trap=   77.21 us (warden   21.23 + stub   55.98) | traps/s=    11712 | patched 100%
cpus=4  split burst   | futex        | p50=    62.48 us | p99=  2545.74 us | mean=   111.79 us | cpu/trap=   92.61 us (warden   28.93 + stub   63.69) | traps/s=     8960 | patched 100%
cpus=4  split burst   | adapt 50us   | p50=     0.36 us | p99=  2092.97 us | mean=    36.20 us | cpu/trap=   36.74 us (warden    2.07 + stub   34.68) | traps/s=    27680 | patched 100%
cpus=4  split burst   | adapt 20us   | p50=     0.65 us | p99=  2531.49 us | mean=    44.22 us | cpu/trap=   44.22 us (warden    2.76 + stub   41.45) | traps/s=    22720 | patched 100%
cpus=4  split burst   | adapt 10us   | p50=    68.85 us | p99=  2598.65 us | mean=   114.97 us | cpu/trap=   91.80 us (warden   27.27 + stub   64.53) | traps/s=     8688 | patched 100%
cpus=4  split burst   | adapt 5us    | p50=    68.58 us | p99=  2569.17 us | mean=   118.79 us | cpu/trap=   92.26 us (warden   27.93 + stub   64.34) | traps/s=     8412 | patched 100%
cpus=4  split mm      | spin 50us    | p50=     2.80 us | p99=    10.60 us | mean=     3.42 us | cpu/trap=    6.82 us (warden    3.40 + stub    3.42) | traps/s=   289475 | patched   0%
cpus=4  split mm      | spin 10us    | p50=     2.05 us | p99=    10.10 us | mean=     2.78 us | cpu/trap=    4.90 us (warden    2.41 + stub    2.49) | traps/s=   372755 | patched   0%
cpus=4  split mm      | spin 5us     | p50=     2.42 us | p99=   128.59 us | mean=    23.92 us | cpu/trap=   24.07 us (warden   12.64 + stub   11.43) | traps/s=    41680 | patched   0%
cpus=4  split mm      | spin 2us     | p50=    75.76 us | p99=   145.08 us | mean=    76.43 us | cpu/trap=   68.29 us (warden   37.02 + stub   31.27) | traps/s=    13062 | patched   0%
cpus=4  split mm      | futex        | p50=    75.28 us | p99=   145.02 us | mean=    78.53 us | cpu/trap=   67.60 us (warden   32.09 + stub   35.51) | traps/s=    12715 | patched   0%
cpus=4  split mm      | adapt 50us   | p50=     2.38 us | p99=    23.48 us | mean=     3.18 us | cpu/trap=    6.02 us (warden    3.00 + stub    3.02) | traps/s=   311360 | patched   0%
cpus=4  split mm      | adapt 20us   | p50=     2.09 us | p99=    79.22 us | mean=     4.64 us | cpu/trap=    6.82 us (warden    3.49 + stub    3.33) | traps/s=   213688 | patched   0%
cpus=4  split mm      | adapt 10us   | p50=    73.91 us | p99=   126.82 us | mean=    73.58 us | cpu/trap=   62.92 us (warden   30.47 + stub   32.45) | traps/s=    13570 | patched   0%
cpus=4  split mm      | adapt 5us    | p50=    77.96 us | p99=   335.53 us | mean=    90.58 us | cpu/trap=   68.28 us (warden   36.03 + stub   32.25) | traps/s=    11025 | patched   0%
cpus=4  burn  tight   | spin 50us    | p50=     0.74 us | p99=   123.94 us | mean=    10.40 us | cpu/trap=    4.93 us (warden    2.48 + stub    2.45) | traps/s=    94860 | patched 100%
cpus=4  burn  tight   | spin 10us    | p50=     0.29 us | p99=    28.62 us | mean=     2.19 us | cpu/trap=    2.30 us (warden    1.16 + stub    1.15) | traps/s=   450510 | patched 100%
cpus=4  burn  tight   | spin 5us     | p50=    16.37 us | p99=    31.11 us | mean=    21.47 us | cpu/trap=   15.23 us (warden    7.89 + stub    7.34) | traps/s=    46502 | patched 100%
cpus=4  burn  tight   | spin 2us     | p50=     9.64 us | p99=    20.85 us | mean=    12.13 us | cpu/trap=    9.78 us (warden    5.00 + stub    4.78) | traps/s=    82182 | patched 100%
cpus=4  burn  tight   | futex        | p50=     5.92 us | p99=    17.02 us | mean=    10.21 us | cpu/trap=    6.57 us (warden    3.40 + stub    3.17) | traps/s=    97618 | patched 100%
cpus=4  burn  tight   | adapt 50us   | p50=     5.22 us | p99=    18.75 us | mean=    11.18 us | cpu/trap=    5.37 us (warden    2.80 + stub    2.57) | traps/s=    89135 | patched 100%
cpus=4  burn  tight   | adapt 20us   | p50=     6.76 us | p99=    20.39 us | mean=    17.28 us | cpu/trap=    7.99 us (warden    4.21 + stub    3.78) | traps/s=    57730 | patched 100%
cpus=4  burn  tight   | adapt 10us   | p50=     8.96 us | p99=    26.25 us | mean=    27.88 us | cpu/trap=    9.84 us (warden    5.22 + stub    4.61) | traps/s=    35818 | patched 100%
cpus=4  burn  tight   | adapt 5us    | p50=     5.98 us | p99=    17.07 us | mean=    10.02 us | cpu/trap=    6.64 us (warden    3.44 + stub    3.20) | traps/s=    99868 | patched 100%
cpus=4  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    32.11 us | cpu/trap=   16.06 us (children rusage minus a noop run)
cpus=4  pack  tight   | spin 50us    | p50=     0.30 us | p99=   111.26 us | mean=     5.12 us | cpu/trap=    2.64 us (warden    1.33 + stub    1.30) | traps/s=  1534465 | patched  99%
cpus=4  pack  tight   | spin 10us    | p50=     0.31 us | p99=    87.38 us | mean=    11.82 us | cpu/trap=    5.93 us (warden    3.01 + stub    2.91) | traps/s=   675020 | patched 100%
cpus=4  pack  tight   | spin 5us     | p50=     0.91 us | p99=    99.85 us | mean=    16.45 us | cpu/trap=    8.24 us (warden    4.20 + stub    4.04) | traps/s=   485475 | patched  99%
cpus=4  pack  tight   | spin 2us     | p50=    21.74 us | p99=    70.58 us | mean=    22.02 us | cpu/trap=   10.98 us (warden    5.66 + stub    5.32) | traps/s=   362708 | patched 100%
cpus=4  pack  tight   | futex        | p50=    12.62 us | p99=    40.78 us | mean=    12.77 us | cpu/trap=    6.40 us (warden    3.41 + stub    2.99) | traps/s=   624822 | patched 100%
cpus=4  pack  tight   | adapt 50us   | p50=     0.77 us | p99=    39.05 us | mean=     6.76 us | cpu/trap=    3.42 us (warden    1.78 + stub    1.64) | traps/s=  1175968 | patched 100%
cpus=4  pack  tight   | adapt 20us   | p50=     9.56 us | p99=    33.98 us | mean=     9.67 us | cpu/trap=    4.87 us (warden    2.62 + stub    2.25) | traps/s=   824398 | patched  99%
cpus=4  pack  tight   | adapt 10us   | p50=    13.33 us | p99=    49.74 us | mean=    15.05 us | cpu/trap=    7.48 us (warden    3.99 + stub    3.49) | traps/s=   530330 | patched 100%
cpus=4  pack  tight   | adapt 5us    | p50=    12.73 us | p99=    44.94 us | mean=    13.47 us | cpu/trap=    6.75 us (warden    3.59 + stub    3.16) | traps/s=   592605 | patched 100%
cpus=4  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    27.93 us | cpu/trap=   14.83 us (children rusage minus a noop run)
cpus=4  done | loadavg 34.64 50.60 82.54
--- 32 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=32 idle  tight   | spin 50us    | p50=     0.30 us | p99=     1.46 us | mean=     0.44 us | cpu/trap=    0.94 us (warden    0.47 + stub    0.47) | traps/s=  2126825 | patched 100%
cpus=32 idle  tight   | spin 10us    | p50=     0.28 us | p99=     1.04 us | mean=     0.36 us | cpu/trap=    0.75 us (warden    0.38 + stub    0.37) | traps/s=  2598122 | patched 100%
cpus=32 idle  tight   | spin 5us     | p50=     0.28 us | p99=    53.56 us | mean=     1.17 us | cpu/trap=    1.59 us (warden    0.81 + stub    0.78) | traps/s=   837325 | patched 100%
cpus=32 idle  tight   | spin 2us     | p50=     0.30 us | p99=    72.71 us | mean=     6.45 us | cpu/trap=    6.33 us (warden    3.25 + stub    3.08) | traps/s=   154202 | patched 100%
cpus=32 idle  tight   | futex        | p50=    57.09 us | p99=    96.80 us | mean=    59.04 us | cpu/trap=   50.66 us (warden   26.40 + stub   24.27) | traps/s=    16902 | patched 100%
cpus=32 idle  tight   | adapt 50us   | p50=     0.77 us | p99=     1.60 us | mean=     0.84 us | cpu/trap=    1.72 us (warden    0.86 + stub    0.85) | traps/s=  1160402 | patched 100%
cpus=32 idle  tight   | adapt 20us   | p50=     0.31 us | p99=     1.20 us | mean=     0.49 us | cpu/trap=    1.02 us (warden    0.51 + stub    0.51) | traps/s=  1946438 | patched 100%
cpus=32 idle  tight   | adapt 10us   | p50=     0.33 us | p99=    95.25 us | mean=    13.03 us | cpu/trap=   11.03 us (warden    5.69 + stub    5.34) | traps/s=    76472 | patched 100%
cpus=32 idle  tight   | adapt 5us    | p50=    68.94 us | p99=   110.72 us | mean=    69.64 us | cpu/trap=   58.10 us (warden   30.42 + stub   27.67) | traps/s=    14332 | patched 100%
cpus=32 idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     3.29 us | cpu/trap=    6.78 us (children rusage minus a noop run)
cpus=32 idle  compute | spin 50us    | p50=   256.05 us | p99=   351.85 us | mean=   260.16 us | cpu/trap=  323.31 us (warden   64.34 + stub  258.97) | traps/s=     3842 | patched  99%
cpus=32 idle  compute | spin 10us    | p50=   266.27 us | p99=   395.27 us | mean=   270.28 us | cpu/trap=  280.58 us (warden   38.25 + stub  242.32) | traps/s=     3698 | patched  99%
cpus=32 idle  compute | spin 5us     | p50=   274.43 us | p99=   417.34 us | mean=   283.37 us | cpu/trap=  281.76 us (warden   37.34 + stub  244.42) | traps/s=     3528 | patched  99%
cpus=32 idle  compute | spin 2us     | p50=   295.73 us | p99=   525.94 us | mean=   310.01 us | cpu/trap=  299.79 us (warden   39.09 + stub  260.70) | traps/s=     3225 | patched  99%
cpus=32 idle  compute | futex        | p50=   280.75 us | p99=   386.66 us | mean=   288.57 us | cpu/trap=  275.27 us (warden   35.36 + stub  239.91) | traps/s=     3465 | patched  99%
cpus=32 idle  compute | adapt 50us   | p50=   277.70 us | p99=   392.46 us | mean=   286.58 us | cpu/trap=  273.31 us (warden   34.41 + stub  238.91) | traps/s=     3490 | patched  99%
cpus=32 idle  compute | adapt 20us   | p50=   275.57 us | p99=   374.25 us | mean=   282.94 us | cpu/trap=  269.97 us (warden   33.52 + stub  236.45) | traps/s=     3535 | patched  99%
cpus=32 idle  compute | adapt 10us   | p50=   283.69 us | p99=   414.62 us | mean=   291.83 us | cpu/trap=  276.92 us (warden   34.58 + stub  242.34) | traps/s=     3425 | patched  99%
cpus=32 idle  compute | adapt 5us    | p50=   281.08 us | p99=   405.76 us | mean=   289.63 us | cpu/trap=  276.13 us (warden   34.14 + stub  241.98) | traps/s=     3452 | patched  99%
cpus=32 idle  burst   | spin 50us    | p50=     0.31 us | p99=  2026.12 us | mean=    32.33 us | cpu/trap=   33.74 us (warden    1.38 + stub   32.36) | traps/s=    31040 | patched 100%
cpus=32 idle  burst   | spin 10us    | p50=     0.29 us | p99=  2015.36 us | mean=    33.00 us | cpu/trap=   33.80 us (warden    1.40 + stub   32.40) | traps/s=    30400 | patched 100%
cpus=32 idle  burst   | spin 5us     | p50=     0.30 us | p99=  2055.59 us | mean=    41.36 us | cpu/trap=   41.87 us (warden    5.22 + stub   36.65) | traps/s=    24160 | patched 100%
cpus=32 idle  burst   | spin 2us     | p50=    60.14 us | p99=  2049.00 us | mean=    80.70 us | cpu/trap=   75.76 us (warden   23.16 + stub   52.60) | traps/s=    12378 | patched 100%
cpus=32 idle  burst   | futex        | p50=    68.44 us | p99=  2090.24 us | mean=    99.78 us | cpu/trap=   88.55 us (warden   29.08 + stub   59.47) | traps/s=    10010 | patched 100%
cpus=32 idle  burst   | adapt 50us   | p50=     0.60 us | p99=  2153.00 us | mean=    36.41 us | cpu/trap=   38.19 us (warden    1.93 + stub   36.26) | traps/s=    27520 | patched 100%
cpus=32 idle  burst   | adapt 20us   | p50=     0.58 us | p99=  2147.78 us | mean=    41.16 us | cpu/trap=   40.46 us (warden    3.09 + stub   37.37) | traps/s=    24320 | patched 100%
cpus=32 idle  burst   | adapt 10us   | p50=    74.25 us | p99=  2213.39 us | mean=   109.59 us | cpu/trap=   92.32 us (warden   29.82 + stub   62.50) | traps/s=     9120 | patched 100%
cpus=32 idle  burst   | adapt 5us    | p50=    72.44 us | p99=  2130.54 us | mean=   102.47 us | cpu/trap=   88.61 us (warden   29.05 + stub   59.57) | traps/s=     9748 | patched 100%
cpus=32 idle  wblock  | spin 50us    | p50=     0.41 us | p99=    38.78 us | mean=     1.25 us | cpu/trap=    3.12 us (warden    1.50 + stub    1.62) | traps/s=    29440 | patched 100%
cpus=32 idle  wblock  | spin 10us    | p50=     0.54 us | p99=    72.68 us | mean=     2.18 us | cpu/trap=    3.39 us (warden    1.85 + stub    1.55) | traps/s=    28645 | patched 100%
cpus=32 idle  wblock  | spin 5us     | p50=     0.30 us | p99=    83.28 us | mean=     8.12 us | cpu/trap=    8.66 us (warden    4.58 + stub    4.07) | traps/s=    24488 | patched 100%
cpus=32 idle  wblock  | spin 2us     | p50=    67.80 us | p99=   116.02 us | mean=    52.93 us | cpu/trap=   47.33 us (warden   24.57 + stub   22.76) | traps/s=    11680 | patched 100%
cpus=32 idle  wblock  | futex        | p50=    74.17 us | p99=   130.79 us | mean=    75.58 us | cpu/trap=   62.42 us (warden   32.74 + stub   29.68) | traps/s=     9190 | patched 100%
cpus=32 idle  wblock  | adapt 50us   | p50=     0.37 us | p99=    40.60 us | mean=     1.30 us | cpu/trap=    3.15 us (warden    1.56 + stub    1.59) | traps/s=    29440 | patched 100%
cpus=32 idle  wblock  | adapt 20us   | p50=     0.38 us | p99=    47.84 us | mean=     2.00 us | cpu/trap=    3.35 us (warden    1.92 + stub    1.44) | traps/s=    28800 | patched 100%
cpus=32 idle  wblock  | adapt 10us   | p50=    73.18 us | p99=   131.90 us | mean=    75.09 us | cpu/trap=   61.55 us (warden   32.05 + stub   29.50) | traps/s=     9255 | patched 100%
cpus=32 idle  wblock  | adapt 5us    | p50=    74.78 us | p99=   126.10 us | mean=    75.48 us | cpu/trap=   62.72 us (warden   32.90 + stub   29.81) | traps/s=     9212 | patched 100%
cpus=32 idle  fault   | spin 50us    | p50=     7.23 us | p99=    43.99 us | mean=     9.22 us | cpu/trap=   26.70 us (warden    8.97 + stub   17.73) | traps/s=   107968 | patched  98%
cpus=32 idle  fault   | spin 10us    | p50=   174.29 us | p99=   293.57 us | mean=   182.97 us | cpu/trap=  194.93 us (warden   89.79 + stub  105.13) | traps/s=     5462 | patched  57%
cpus=32 idle  fault   | spin 5us     | p50=   181.96 us | p99=   373.47 us | mean=   189.62 us | cpu/trap=  173.88 us (warden   79.61 + stub   94.27) | traps/s=     5270 | patched  56%
cpus=32 idle  fault   | spin 2us     | p50=   179.57 us | p99=   344.43 us | mean=   176.47 us | cpu/trap=  153.93 us (warden   70.46 + stub   83.46) | traps/s=     5662 | patched  59%
cpus=32 idle  fault   | futex        | p50=    29.40 us | p99=   294.85 us | mean=    66.41 us | cpu/trap=   55.90 us (warden   24.00 + stub   31.90) | traps/s=    15042 | patched  87%
cpus=32 idle  fault   | adapt 50us   | p50=    26.20 us | p99=   210.97 us | mean=    38.62 us | cpu/trap=   35.17 us (warden   14.09 + stub   21.08) | traps/s=    25862 | patched  92%
cpus=32 idle  fault   | adapt 20us   | p50=    35.06 us | p99=   847.45 us | mean=   103.29 us | cpu/trap=   62.79 us (warden   25.52 + stub   37.27) | traps/s=     9672 | patched  78%
cpus=32 idle  fault   | adapt 10us   | p50=    29.89 us | p99=  1966.01 us | mean=    82.53 us | cpu/trap=   42.26 us (warden   17.21 + stub   25.05) | traps/s=    12220 | patched  82%
cpus=32 idle  fault   | adapt 5us    | p50=    28.90 us | p99=   210.63 us | mean=    39.22 us | cpu/trap=   36.45 us (warden   14.61 + stub   21.84) | traps/s=    25458 | patched  90%
cpus=32 idle  mm      | spin 50us    | p50=     2.88 us | p99=    64.07 us | mean=     4.53 us | cpu/trap=    7.80 us (warden    3.88 + stub    3.92) | traps/s=   218708 | patched   0%
cpus=32 idle  mm      | spin 10us    | p50=     2.65 us | p99=    90.78 us | mean=     5.74 us | cpu/trap=    8.68 us (warden    4.22 + stub    4.46) | traps/s=   173050 | patched   0%
cpus=32 idle  mm      | spin 5us     | p50=     3.09 us | p99=   121.15 us | mean=    37.21 us | cpu/trap=   38.06 us (warden   18.02 + stub   20.04) | traps/s=    26818 | patched   0%
cpus=32 idle  mm      | spin 2us     | p50=    80.79 us | p99=   129.21 us | mean=    74.65 us | cpu/trap=   67.88 us (warden   32.01 + stub   35.86) | traps/s=    13372 | patched   0%
cpus=32 idle  mm      | futex        | p50=    85.76 us | p99=   145.59 us | mean=    87.19 us | cpu/trap=   74.80 us (warden   35.52 + stub   39.28) | traps/s=    11452 | patched   0%
cpus=32 idle  mm      | adapt 50us   | p50=     2.41 us | p99=     7.39 us | mean=     2.65 us | cpu/trap=    5.34 us (warden    2.67 + stub    2.67) | traps/s=   372322 | patched   0%
cpus=32 idle  mm      | adapt 20us   | p50=     7.62 us | p99=   107.97 us | mean=    16.01 us | cpu/trap=   15.08 us (warden    7.04 + stub    8.05) | traps/s=    62628 | patched   0%
cpus=32 idle  mm      | adapt 10us   | p50=     9.98 us | p99=   110.66 us | mean=    19.33 us | cpu/trap=   17.95 us (warden    8.10 + stub    9.85) | traps/s=    51585 | patched   0%
cpus=32 idle  mm      | adapt 5us    | p50=    10.18 us | p99=   112.70 us | mean=    16.24 us | cpu/trap=   13.91 us (warden    6.10 + stub    7.82) | traps/s=    61380 | patched   0%
cpus=32 split tight   | spin 50us    | p50=     0.36 us | p99=     2.48 us | mean=     2.78 us | cpu/trap=    1.35 us (warden    0.69 + stub    0.66) | traps/s=   351202 | patched 100%
cpus=32 split tight   | spin 10us    | p50=     0.43 us | p99=     2.30 us | mean=     2.36 us | cpu/trap=    1.54 us (warden    0.77 + stub    0.77) | traps/s=   415752 | patched 100%
cpus=32 split tight   | spin 5us     | p50=     0.35 us | p99=     5.87 us | mean=     3.63 us | cpu/trap=    1.73 us (warden    0.88 + stub    0.85) | traps/s=   306862 | patched 100%
cpus=32 split tight   | spin 2us     | p50=     0.35 us | p99=   283.42 us | mean=    21.84 us | cpu/trap=    6.14 us (warden    3.14 + stub    3.00) | traps/s=    45448 | patched 100%
cpus=32 split tight   | futex        | p50=    77.87 us | p99=  3829.02 us | mean=   196.90 us | cpu/trap=   58.44 us (warden   29.72 + stub   28.72) | traps/s=     5068 | patched  99%
cpus=32 split tight   | adapt 50us   | p50=     0.37 us | p99=     1.68 us | mean=     0.61 us | cpu/trap=    1.27 us (warden    0.63 + stub    0.63) | traps/s=  1562008 | patched 100%
cpus=32 split tight   | adapt 20us   | p50=     0.32 us | p99=     1.34 us | mean=     0.53 us | cpu/trap=    1.08 us (warden    0.55 + stub    0.53) | traps/s=  1799455 | patched 100%
cpus=32 split tight   | adapt 10us   | p50=     0.77 us | p99=   141.10 us | mean=    40.64 us | cpu/trap=   30.27 us (warden   15.67 + stub   14.59) | traps/s=    24555 | patched 100%
cpus=32 split tight   | adapt 5us    | p50=    72.80 us | p99=   134.16 us | mean=    75.86 us | cpu/trap=   60.18 us (warden   31.61 + stub   28.58) | traps/s=    13160 | patched 100%
cpus=32 split burst   | spin 50us    | p50=     0.39 us | p99=  2374.53 us | mean=    42.32 us | cpu/trap=   41.82 us (warden    1.87 + stub   39.95) | traps/s=    23680 | patched 100%
cpus=32 split burst   | spin 10us    | p50=     0.74 us | p99=  2481.12 us | mean=    43.94 us | cpu/trap=   43.41 us (warden    2.15 + stub   41.26) | traps/s=    22880 | patched 100%
cpus=32 split burst   | spin 5us     | p50=     0.57 us | p99=  2635.48 us | mean=    63.44 us | cpu/trap=   46.95 us (warden    3.56 + stub   43.39) | traps/s=    15840 | patched 100%
cpus=32 split burst   | spin 2us     | p50=     0.39 us | p99=  3208.57 us | mean=   113.05 us | cpu/trap=   62.06 us (warden   11.21 + stub   50.85) | traps/s=     8842 | patched 100%
cpus=32 split burst   | futex        | p50=    28.03 us | p99=  3644.63 us | mean=   160.99 us | cpu/trap=   85.29 us (warden   25.05 + stub   60.24) | traps/s=     6215 | patched  99%
cpus=32 split burst   | adapt 50us   | p50=     0.36 us | p99=  2471.81 us | mean=    62.54 us | cpu/trap=   43.21 us (warden    2.59 + stub   40.61) | traps/s=    16160 | patched 100%
cpus=32 split burst   | adapt 20us   | p50=     0.74 us | p99=  2741.60 us | mean=    99.96 us | cpu/trap=   45.70 us (warden    2.92 + stub   42.78) | traps/s=    10088 | patched 100%
cpus=32 split burst   | adapt 10us   | p50=     1.10 us | p99=  3913.24 us | mean=   145.79 us | cpu/trap=   63.13 us (warden   13.25 + stub   49.87) | traps/s=     6880 | patched  99%
cpus=32 split burst   | adapt 5us    | p50=    79.79 us | p99=  2806.83 us | mean=   160.89 us | cpu/trap=  100.94 us (warden   34.10 + stub   66.84) | traps/s=     6240 | patched  99%
cpus=32 split mm      | spin 50us    | p50=     2.43 us | p99=     8.82 us | mean=     2.85 us | cpu/trap=    5.65 us (warden    2.82 + stub    2.84) | traps/s=   346830 | patched   0%
cpus=32 split mm      | spin 10us    | p50=     2.28 us | p99=    16.69 us | mean=     3.07 us | cpu/trap=    5.53 us (warden    2.73 + stub    2.80) | traps/s=   322170 | patched   0%
cpus=32 split mm      | spin 5us     | p50=     3.07 us | p99=   168.35 us | mean=    35.40 us | cpu/trap=   29.75 us (warden   14.44 + stub   15.32) | traps/s=    28195 | patched   0%
cpus=32 split mm      | spin 2us     | p50=    80.64 us | p99=   291.66 us | mean=    93.38 us | cpu/trap=   73.04 us (warden   35.58 + stub   37.46) | traps/s=    10695 | patched   0%
cpus=32 split mm      | futex        | p50=    74.81 us | p99=   361.61 us | mean=    98.71 us | cpu/trap=   66.02 us (warden   33.53 + stub   32.49) | traps/s=    10118 | patched   0%
cpus=32 split mm      | adapt 50us   | p50=     2.98 us | p99=    18.77 us | mean=     5.74 us | cpu/trap=    7.06 us (warden    3.54 + stub    3.52) | traps/s=   172872 | patched   0%
cpus=32 split mm      | adapt 20us   | p50=     3.12 us | p99=   445.17 us | mean=    28.56 us | cpu/trap=   14.37 us (warden    7.17 + stub    7.19) | traps/s=    34962 | patched   0%
cpus=32 split mm      | adapt 10us   | p50=     2.96 us | p99=    83.30 us | mean=    13.68 us | cpu/trap=    9.66 us (warden    4.87 + stub    4.79) | traps/s=    72550 | patched   0%
cpus=32 split mm      | adapt 5us    | p50=    48.35 us | p99=  1032.46 us | mean=   103.98 us | cpu/trap=   53.89 us (warden   27.86 + stub   26.03) | traps/s=     9608 | patched   0%
cpus=32 burn  tight   | spin 50us    | p50=   116.64 us | p99= 16067.69 us | mean=  1295.25 us | cpu/trap=  118.72 us (warden   60.33 + stub   58.39) | traps/s=      795 | patched  97%
cpus=32 burn  tight   | spin 10us    | p50=    27.71 us | p99=    61.60 us | mean=    39.32 us | cpu/trap=   24.34 us (warden   12.27 + stub   12.07) | traps/s=    25505 | patched 100%
cpus=32 burn  tight   | spin 5us     | p50=    19.12 us | p99=   278.27 us | mean=    79.18 us | cpu/trap=   19.08 us (warden    9.98 + stub    9.10) | traps/s=    12742 | patched 100%
cpus=32 burn  tight   | spin 2us     | p50=    14.34 us | p99=  2110.98 us | mean=    73.73 us | cpu/trap=   15.50 us (warden    8.16 + stub    7.34) | traps/s=    13872 | patched 100%
cpus=32 burn  tight   | futex        | p50=     9.82 us | p99=    38.90 us | mean=    44.40 us | cpu/trap=   10.40 us (warden    5.54 + stub    4.86) | traps/s=    22498 | patched 100%
cpus=32 burn  tight   | adapt 50us   | p50=     9.64 us | p99=   405.53 us | mean=    39.96 us | cpu/trap=   10.55 us (warden    5.64 + stub    4.91) | traps/s=    25028 | patched 100%
cpus=32 burn  tight   | adapt 20us   | p50=     5.67 us | p99=    21.62 us | mean=    10.51 us | cpu/trap=    6.63 us (warden    3.41 + stub    3.22) | traps/s=    95590 | patched 100%
cpus=32 burn  tight   | adapt 10us   | p50=     9.69 us | p99=  2895.13 us | mean=    80.62 us | cpu/trap=   11.44 us (warden    6.23 + stub    5.21) | traps/s=    12398 | patched 100%
cpus=32 burn  tight   | adapt 5us    | p50=     6.83 us | p99=    65.96 us | mean=    19.78 us | cpu/trap=    8.04 us (warden    4.28 + stub    3.77) | traps/s=    50512 | patched 100%
cpus=32 burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    49.68 us | cpu/trap=   19.84 us (children rusage minus a noop run)
cpus=32 pack  tight   | spin 50us    | p50=     0.65 us | p99=   700.58 us | mean=    24.95 us | cpu/trap=    7.62 us (warden    3.83 + stub    3.79) | traps/s=  2567210 | patched  96%
cpus=32 pack  tight   | spin 10us    | p50=     0.47 us | p99=   351.23 us | mean=    24.46 us | cpu/trap=    8.75 us (warden    4.41 + stub    4.34) | traps/s=  2613340 | patched  98%
cpus=32 pack  tight   | spin 5us     | p50=    18.89 us | p99=   184.60 us | mean=    36.17 us | cpu/trap=   15.43 us (warden    7.85 + stub    7.57) | traps/s=  1767400 | patched  98%
cpus=32 pack  tight   | spin 2us     | p50=    12.15 us | p99=   166.87 us | mean=    29.50 us | cpu/trap=   12.27 us (warden    6.33 + stub    5.94) | traps/s=  2166628 | patched  98%
cpus=32 pack  tight   | futex        | p50=     8.74 us | p99=   103.46 us | mean=    20.70 us | cpu/trap=    8.83 us (warden    4.75 + stub    4.08) | traps/s=  3085910 | patched  99%
cpus=32 pack  tight   | adapt 50us   | p50=    12.12 us | p99=   115.48 us | mean=    21.86 us | cpu/trap=    9.44 us (warden    5.09 + stub    4.36) | traps/s=  2921548 | patched  95%
cpus=32 pack  tight   | adapt 20us   | p50=    12.45 us | p99=   155.13 us | mean=    27.81 us | cpu/trap=    9.52 us (warden    5.08 + stub    4.45) | traps/s=  2297255 | patched  98%
cpus=32 pack  tight   | adapt 10us   | p50=    12.13 us | p99=   126.30 us | mean=    22.26 us | cpu/trap=    9.45 us (warden    5.10 + stub    4.35) | traps/s=  2870918 | patched  98%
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
cpus=1  idle  tight   | spin 5us     | p50=    19.56 us | p99=   444.21 us | mean=    42.09 us | cpu/trap=   20.49 us (warden    9.87 + stub   10.63) | traps/s=    23650 | patched   0%
cpus=1  idle  tight   | spin 2us     | p50=    12.54 us | p99=   357.81 us | mean=    28.85 us | cpu/trap=   14.87 us (warden    7.02 + stub    7.85) | traps/s=    34458 | patched   0%
cpus=1  idle  tight   | futex        | p50=     8.99 us | p99=   386.94 us | mean=    24.23 us | cpu/trap=   11.48 us (warden    4.99 + stub    6.49) | traps/s=    40998 | patched   0%
cpus=1  idle  tight   | adapt 50us   | p50=    10.11 us | p99=   366.31 us | mean=    39.58 us | cpu/trap=   21.18 us (warden    9.77 + stub   11.41) | traps/s=    25185 | patched   0%
cpus=1  idle  tight   | adapt 20us   | p50=     8.79 us | p99=   366.35 us | mean=    22.64 us | cpu/trap=   10.99 us (warden    4.83 + stub    6.16) | traps/s=    43908 | patched   0%
cpus=1  idle  tight   | adapt 10us   | p50=     8.42 us | p99=   432.43 us | mean=    24.55 us | cpu/trap=   10.53 us (warden    4.58 + stub    5.96) | traps/s=    40355 | patched   0%
cpus=1  idle  tight   | adapt 5us    | p50=     8.07 us | p99=   316.71 us | mean=    20.04 us | cpu/trap=    9.98 us (warden    4.36 + stub    5.62) | traps/s=    49625 | patched   0%
cpus=1  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    32.39 us | cpu/trap=    6.42 us (children rusage minus a noop run)
cpus=1  idle  compute | spin 50us    | p50=   392.42 us | p99=  2584.22 us | mean=   602.07 us | cpu/trap=  307.75 us (warden   50.97 + stub  256.79) | traps/s=     1660 | patched   0%
cpus=1  idle  compute | spin 10us    | p50=   327.74 us | p99=  3498.86 us | mean=   677.11 us | cpu/trap=  277.79 us (warden   18.13 + stub  259.66) | traps/s=     1478 | patched   0%
cpus=1  idle  compute | spin 5us     | p50=   282.87 us | p99=  2601.14 us | mean=   546.09 us | cpu/trap=  242.50 us (warden   12.02 + stub  230.48) | traps/s=     1830 | patched   0%
cpus=1  idle  compute | spin 2us     | p50=   360.35 us | p99=  3695.63 us | mean=   676.64 us | cpu/trap=  260.77 us (warden   10.82 + stub  249.95) | traps/s=     1478 | patched   0%
cpus=1  idle  compute | futex        | p50=   238.15 us | p99=  1869.50 us | mean=   294.31 us | cpu/trap=  240.15 us (warden    7.08 + stub  233.07) | traps/s=     3398 | patched   0%
cpus=1  idle  compute | adapt 50us   | p50=   229.34 us | p99=   318.07 us | mean=   234.20 us | cpu/trap=  233.86 us (warden    7.32 + stub  226.54) | traps/s=     4270 | patched   0%
cpus=1  idle  compute | adapt 20us   | p50=   218.59 us | p99=   319.30 us | mean=   225.17 us | cpu/trap=  224.69 us (warden    6.39 + stub  218.30) | traps/s=     4440 | patched   0%
cpus=1  idle  compute | adapt 10us   | p50=   244.66 us | p99=   377.02 us | mean=   251.25 us | cpu/trap=  250.05 us (warden    8.08 + stub  241.97) | traps/s=     3980 | patched   0%
cpus=1  idle  compute | adapt 5us    | p50=   259.84 us | p99=  3739.67 us | mean=   344.34 us | cpu/trap=  275.24 us (warden    9.54 + stub  265.70) | traps/s=     2905 | patched   0%
cpus=1  idle  burst   | spin 50us    | p50=   113.67 us | p99=  4061.54 us | mean=   234.36 us | cpu/trap=  144.42 us (warden   55.35 + stub   89.07) | traps/s=     4308 | patched   0%
cpus=1  idle  burst   | spin 10us    | p50=    23.61 us | p99=  3061.51 us | mean=   116.96 us | cpu/trap=   73.05 us (warden   15.79 + stub   57.26) | traps/s=     8640 | patched   0%
cpus=1  idle  burst   | spin 5us     | p50=    15.31 us | p99=  2816.61 us | mean=    84.53 us | cpu/trap=   62.63 us (warden   10.79 + stub   51.83) | traps/s=    11840 | patched   0%
cpus=1  idle  burst   | spin 2us     | p50=    12.32 us | p99=  2825.37 us | mean=   102.80 us | cpu/trap=   58.50 us (warden    8.08 + stub   50.43) | traps/s=     9760 | patched   0%
cpus=1  idle  burst   | futex        | p50=     7.96 us | p99=  2124.38 us | mean=    44.56 us | cpu/trap=   44.55 us (warden    4.30 + stub   40.26) | traps/s=    22560 | patched   0%
cpus=1  idle  burst   | adapt 50us   | p50=     9.33 us | p99=  2473.58 us | mean=    75.52 us | cpu/trap=   51.01 us (warden    5.29 + stub   45.72) | traps/s=    13280 | patched   0%
cpus=1  idle  burst   | adapt 20us   | p50=     9.49 us | p99=  2676.21 us | mean=    77.23 us | cpu/trap=   52.80 us (warden    5.33 + stub   47.47) | traps/s=    12960 | patched   0%
cpus=1  idle  burst   | adapt 10us   | p50=     9.53 us | p99=  2628.15 us | mean=    65.36 us | cpu/trap=   52.21 us (warden    4.93 + stub   47.29) | traps/s=    15288 | patched   0%
cpus=1  idle  burst   | adapt 5us    | p50=     9.38 us | p99=  2561.43 us | mean=    62.20 us | cpu/trap=   51.36 us (warden    5.05 + stub   46.31) | traps/s=    16142 | patched   0%
cpus=1  idle  wblock  | spin 50us    | p50=   109.65 us | p99=   149.67 us | mean=   110.66 us | cpu/trap=  109.89 us (warden   54.83 + stub   55.05) | traps/s=     6818 | patched   0%
cpus=1  idle  wblock  | spin 10us    | p50=    28.38 us | p99=    52.72 us | mean=    26.60 us | cpu/trap=   26.77 us (warden   13.30 + stub   13.47) | traps/s=    16958 | patched   0%
cpus=1  idle  wblock  | spin 5us     | p50=    17.38 us | p99=    63.32 us | mean=    19.04 us | cpu/trap=   17.31 us (warden    8.42 + stub    8.89) | traps/s=    18968 | patched   0%
cpus=1  idle  wblock  | spin 2us     | p50=    10.65 us | p99=    36.27 us | mean=    14.14 us | cpu/trap=   11.71 us (warden    5.70 + stub    6.01) | traps/s=    20800 | patched   0%
cpus=1  idle  wblock  | futex        | p50=     7.55 us | p99=    37.74 us | mean=    10.24 us | cpu/trap=    8.94 us (warden    4.09 + stub    4.85) | traps/s=    23040 | patched   0%
cpus=1  idle  wblock  | adapt 50us   | p50=     6.94 us | p99=    47.77 us | mean=     8.91 us | cpu/trap=    8.61 us (warden    3.96 + stub    4.65) | traps/s=    23200 | patched   0%
cpus=1  idle  wblock  | adapt 20us   | p50=     7.72 us | p99=    47.62 us | mean=    12.50 us | cpu/trap=    9.38 us (warden    4.27 + stub    5.11) | traps/s=    20640 | patched   0%
cpus=1  idle  wblock  | adapt 10us   | p50=     7.14 us | p99=    39.20 us | mean=    10.52 us | cpu/trap=    8.89 us (warden    4.08 + stub    4.81) | traps/s=    22240 | patched   0%
cpus=1  idle  wblock  | adapt 5us    | p50=     9.21 us | p99=    90.34 us | mean=    16.68 us | cpu/trap=   11.18 us (warden    5.17 + stub    6.01) | traps/s=    19680 | patched   0%
cpus=1  idle  fault   | spin 50us    | p50=   244.46 us | p99=   706.12 us | mean=   266.33 us | cpu/trap=  234.99 us (warden  109.48 + stub  125.52) | traps/s=     3755 | patched   0%
cpus=1  idle  fault   | spin 10us    | p50=    76.88 us | p99=   320.65 us | mean=    95.22 us | cpu/trap=   88.99 us (warden   37.52 + stub   51.48) | traps/s=    10490 | patched   0%
cpus=1  idle  fault   | spin 5us     | p50=    47.52 us | p99=   215.71 us | mean=    58.75 us | cpu/trap=   54.85 us (warden   21.50 + stub   33.35) | traps/s=    16990 | patched   0%
cpus=1  idle  fault   | spin 2us     | p50=    34.51 us | p99=   131.64 us | mean=    42.02 us | cpu/trap=   38.09 us (warden   14.92 + stub   23.17) | traps/s=    23762 | patched   0%
cpus=1  idle  fault   | futex        | p50=    27.60 us | p99=    83.69 us | mean=    31.10 us | cpu/trap=   29.57 us (warden   11.26 + stub   18.32) | traps/s=    32098 | patched   0%
cpus=1  idle  fault   | adapt 50us   | p50=    25.84 us | p99=    78.60 us | mean=    39.15 us | cpu/trap=   28.24 us (warden   10.51 + stub   17.73) | traps/s=    25508 | patched   0%
cpus=1  idle  fault   | adapt 20us   | p50=    27.25 us | p99=    72.81 us | mean=    31.46 us | cpu/trap=   29.29 us (warden   11.14 + stub   18.15) | traps/s=    31738 | patched   0%
cpus=1  idle  fault   | adapt 10us   | p50=    25.72 us | p99=    73.21 us | mean=    30.24 us | cpu/trap=   28.75 us (warden   10.70 + stub   18.05) | traps/s=    32998 | patched   0%
cpus=1  idle  fault   | adapt 5us    | p50=    27.10 us | p99=    91.23 us | mean=    30.87 us | cpu/trap=   29.81 us (warden   11.34 + stub   18.48) | traps/s=    32332 | patched   0%
cpus=1  idle  mm      | spin 50us    | p50=   116.24 us | p99=   367.66 us | mean=   127.81 us | cpu/trap=  113.30 us (warden   56.39 + stub   56.91) | traps/s=     7820 | patched   0%
cpus=1  idle  mm      | spin 10us    | p50=    31.39 us | p99=    68.17 us | mean=    34.05 us | cpu/trap=   30.39 us (warden   14.96 + stub   15.43) | traps/s=    29320 | patched   0%
cpus=1  idle  mm      | spin 5us     | p50=    20.32 us | p99=    53.08 us | mean=    20.78 us | cpu/trap=   20.72 us (warden    9.99 + stub   10.73) | traps/s=    47998 | patched   0%
cpus=1  idle  mm      | spin 2us     | p50=    13.21 us | p99=    54.45 us | mean=    15.70 us | cpu/trap=   14.84 us (warden    6.99 + stub    7.85) | traps/s=    63458 | patched   0%
cpus=1  idle  mm      | futex        | p50=    10.28 us | p99=    33.28 us | mean=    12.25 us | cpu/trap=   11.40 us (warden    4.92 + stub    6.48) | traps/s=    81272 | patched   0%
cpus=1  idle  mm      | adapt 50us   | p50=     9.97 us | p99=   172.43 us | mean=    21.97 us | cpu/trap=   12.00 us (warden    5.09 + stub    6.91) | traps/s=    45932 | patched   0%
cpus=1  idle  mm      | adapt 20us   | p50=     9.89 us | p99=    41.37 us | mean=    16.92 us | cpu/trap=   11.03 us (warden    4.72 + stub    6.31) | traps/s=    58912 | patched   0%
cpus=1  idle  mm      | adapt 10us   | p50=    10.01 us | p99=    36.19 us | mean=    11.67 us | cpu/trap=   11.18 us (warden    4.79 + stub    6.39) | traps/s=    85352 | patched   0%
cpus=1  idle  mm      | adapt 5us    | p50=     9.93 us | p99=    46.37 us | mean=    12.30 us | cpu/trap=   11.11 us (warden    4.73 + stub    6.38) | traps/s=    81005 | patched   0%
cpus=1  burn  tight   | spin 50us    | p50=   116.52 us | p99=  6066.98 us | mean=   299.17 us | cpu/trap=  114.03 us (warden   56.16 + stub   57.87) | traps/s=     3372 | patched   0%
cpus=1  burn  tight   | spin 10us    | p50=    33.90 us | p99=  3451.10 us | mean=    92.77 us | cpu/trap=   34.92 us (warden   16.81 + stub   18.11) | traps/s=    10918 | patched   0%
cpus=1  burn  tight   | spin 5us     | p50=    22.43 us | p99=    57.94 us | mean=    61.90 us | cpu/trap=   22.48 us (warden   10.72 + stub   11.77) | traps/s=    16622 | patched   0%
cpus=1  burn  tight   | spin 2us     | p50=    16.18 us | p99=    57.87 us | mean=    44.92 us | cpu/trap=   16.58 us (warden    7.43 + stub    9.15) | traps/s=    22440 | patched   0%
cpus=1  burn  tight   | futex        | p50=    13.14 us | p99=    53.29 us | mean=    39.99 us | cpu/trap=   13.78 us (warden    6.18 + stub    7.60) | traps/s=    24950 | patched   0%
cpus=1  burn  tight   | adapt 50us   | p50=    13.24 us | p99=    47.08 us | mean=    40.33 us | cpu/trap=   14.55 us (warden    6.47 + stub    8.08) | traps/s=    24760 | patched   0%
cpus=1  burn  tight   | adapt 20us   | p50=    12.67 us | p99=    38.83 us | mean=    35.85 us | cpu/trap=   12.82 us (warden    5.72 + stub    7.10) | traps/s=    28128 | patched   0%
cpus=1  burn  tight   | adapt 10us   | p50=    11.33 us | p99=    37.44 us | mean=    35.84 us | cpu/trap=   12.75 us (warden    5.72 + stub    7.03) | traps/s=    28142 | patched   0%
cpus=1  burn  tight   | adapt 5us    | p50=    13.51 us | p99=    57.77 us | mean=    39.65 us | cpu/trap=   13.66 us (warden    6.09 + stub    7.58) | traps/s=    25300 | patched   0%
cpus=1  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    48.18 us | cpu/trap=   15.74 us (children rusage minus a noop run)
cpus=1  pack  tight   | spin 50us    | p50=   231.29 us | p99=   413.78 us | mean=   237.02 us | cpu/trap=  117.50 us (warden   57.93 + stub   59.57) | traps/s=     8440 | patched   0%
cpus=1  pack  tight   | spin 10us    | p50=    64.51 us | p99=   152.27 us | mean=    71.63 us | cpu/trap=   33.82 us (warden   16.30 + stub   17.51) | traps/s=    27905 | patched   0%
cpus=1  pack  tight   | spin 5us     | p50=    42.99 us | p99=    93.73 us | mean=    45.47 us | cpu/trap=   22.63 us (warden   10.58 + stub   12.05) | traps/s=    43942 | patched   0%
cpus=1  pack  tight   | spin 2us     | p50=    31.66 us | p99=    87.89 us | mean=    39.59 us | cpu/trap=   16.99 us (warden    7.64 + stub    9.35) | traps/s=    50452 | patched   0%
cpus=1  pack  tight   | futex        | p50=    22.18 us | p99=    67.88 us | mean=    26.09 us | cpu/trap=   12.04 us (warden    5.02 + stub    7.02) | traps/s=    76890 | patched   0%
cpus=1  pack  tight   | adapt 50us   | p50=    22.21 us | p99=    75.09 us | mean=    24.98 us | cpu/trap=   12.07 us (warden    5.00 + stub    7.07) | traps/s=    79930 | patched   0%
cpus=1  pack  tight   | adapt 20us   | p50=    23.18 us | p99=    65.77 us | mean=    25.64 us | cpu/trap=   12.42 us (warden    5.12 + stub    7.30) | traps/s=    77850 | patched   0%
cpus=1  pack  tight   | adapt 10us   | p50=    23.08 us | p99=    67.64 us | mean=    25.91 us | cpu/trap=   12.70 us (warden    5.29 + stub    7.41) | traps/s=    77045 | patched   0%
cpus=1  pack  tight   | adapt 5us    | p50=    23.56 us | p99=    60.59 us | mean=    25.31 us | cpu/trap=   12.65 us (warden    5.26 + stub    7.39) | traps/s=    78872 | patched   0%
cpus=1  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    26.01 us | cpu/trap=    5.66 us (children rusage minus a noop run)
cpus=1  done | loadavg 56.11 52.82 80.31
--- 2 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] ---
cpus=2  idle  tight   | spin 50us    | p50=     2.20 us | p99=     5.80 us | mean=     2.55 us | cpu/trap=    5.04 us (warden    2.52 + stub    2.52) | traps/s=   386108 | patched   0%
cpus=2  idle  tight   | spin 10us    | p50=     2.22 us | p99=    86.41 us | mean=     6.25 us | cpu/trap=    8.14 us (warden    4.00 + stub    4.14) | traps/s=   159735 | patched   0%
cpus=2  idle  tight   | spin 5us     | p50=    17.15 us | p99=    94.94 us | mean=    20.22 us | cpu/trap=   19.26 us (warden    9.57 + stub    9.70) | traps/s=    49332 | patched   0%
cpus=2  idle  tight   | spin 2us     | p50=    12.31 us | p99=    84.05 us | mean=    15.14 us | cpu/trap=   14.31 us (warden    6.89 + stub    7.42) | traps/s=    65805 | patched   0%
cpus=2  idle  tight   | futex        | p50=     9.24 us | p99=   101.39 us | mean=    14.95 us | cpu/trap=   13.55 us (warden    6.21 + stub    7.34) | traps/s=    66632 | patched   0%
cpus=2  idle  tight   | adapt 50us   | p50=     2.07 us | p99=     5.35 us | mean=     2.36 us | cpu/trap=    4.74 us (warden    2.38 + stub    2.37) | traps/s=   416075 | patched   0%
cpus=2  idle  tight   | adapt 20us   | p50=     1.67 us | p99=    79.87 us | mean=     3.38 us | cpu/trap=    5.15 us (warden    2.55 + stub    2.60) | traps/s=   292825 | patched   0%
cpus=2  idle  tight   | adapt 10us   | p50=     8.93 us | p99=   112.82 us | mean=    27.94 us | cpu/trap=   24.34 us (warden   11.55 + stub   12.79) | traps/s=    35708 | patched   0%
cpus=2  idle  tight   | adapt 5us    | p50=     8.95 us | p99=    90.05 us | mean=    11.88 us | cpu/trap=   11.46 us (warden    5.26 + stub    6.19) | traps/s=    83765 | patched   0%
cpus=2  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    28.63 us | cpu/trap=   11.86 us (children rusage minus a noop run)
cpus=2  idle  compute | spin 50us    | p50=   336.40 us | p99=   967.09 us | mean=   397.11 us | cpu/trap=  347.15 us (warden   61.08 + stub  286.07) | traps/s=     2520 | patched   0%
cpus=2  idle  compute | spin 10us    | p50=   294.83 us | p99=  3664.29 us | mean=   375.29 us | cpu/trap=  314.25 us (warden   21.46 + stub  292.79) | traps/s=     2665 | patched   0%
cpus=2  idle  compute | spin 5us     | p50=   285.91 us | p99=   454.69 us | mean=   298.82 us | cpu/trap=  297.20 us (warden   15.36 + stub  281.84) | traps/s=     3348 | patched   0%
cpus=2  idle  compute | spin 2us     | p50=   296.99 us | p99=  5353.75 us | mean=   441.61 us | cpu/trap=  304.68 us (warden   15.98 + stub  288.70) | traps/s=     2265 | patched   0%
cpus=2  idle  compute | futex        | p50=   296.31 us | p99=  3357.19 us | mean=   364.32 us | cpu/trap=  304.69 us (warden   27.10 + stub  277.60) | traps/s=     2745 | patched   0%
cpus=2  idle  compute | adapt 50us   | p50=   289.55 us | p99=   529.51 us | mean=   299.81 us | cpu/trap=  286.23 us (warden   31.40 + stub  254.83) | traps/s=     3335 | patched   0%
cpus=2  idle  compute | adapt 20us   | p50=   258.27 us | p99=   418.34 us | mean=   272.62 us | cpu/trap=  272.16 us (warden    9.13 + stub  263.04) | traps/s=     3668 | patched   0%
cpus=2  idle  compute | adapt 10us   | p50=   296.46 us | p99=   476.04 us | mean=   305.62 us | cpu/trap=  290.79 us (warden   29.45 + stub  261.35) | traps/s=     3272 | patched   0%
cpus=2  idle  compute | adapt 5us    | p50=   287.65 us | p99=   421.87 us | mean=   293.61 us | cpu/trap=  282.87 us (warden   26.75 + stub  256.12) | traps/s=     3405 | patched   0%
cpus=2  idle  burst   | spin 50us    | p50=     3.11 us | p99=  2645.20 us | mean=    79.29 us | cpu/trap=   80.91 us (warden   24.41 + stub   56.50) | traps/s=    12640 | patched   0%
cpus=2  idle  burst   | spin 10us    | p50=    23.68 us | p99=  2884.28 us | mean=    78.93 us | cpu/trap=   72.89 us (warden   15.12 + stub   57.76) | traps/s=    12675 | patched   0%
cpus=2  idle  burst   | spin 5us     | p50=    15.98 us | p99=  2760.36 us | mean=    72.99 us | cpu/trap=   65.07 us (warden   11.91 + stub   53.16) | traps/s=    13688 | patched   0%
cpus=2  idle  burst   | spin 2us     | p50=    69.59 us | p99=  2231.57 us | mean=   104.12 us | cpu/trap=   97.78 us (warden   30.27 + stub   67.50) | traps/s=     9618 | patched   0%
cpus=2  idle  burst   | futex        | p50=    10.52 us | p99=  2589.16 us | mean=    79.22 us | cpu/trap=   73.09 us (warden   15.42 + stub   57.67) | traps/s=    12640 | patched   0%
cpus=2  idle  burst   | adapt 50us   | p50=     9.81 us | p99=  2361.94 us | mean=    64.63 us | cpu/trap=   54.30 us (warden    6.82 + stub   47.48) | traps/s=    15520 | patched   0%
cpus=2  idle  burst   | adapt 20us   | p50=     2.77 us | p99=  2349.64 us | mean=    52.14 us | cpu/trap=   52.51 us (warden    6.84 + stub   45.67) | traps/s=    19200 | patched   0%
cpus=2  idle  burst   | adapt 10us   | p50=    75.91 us | p99=  2282.24 us | mean=   104.62 us | cpu/trap=   93.94 us (warden   27.76 + stub   66.17) | traps/s=     9548 | patched   0%
cpus=2  idle  burst   | adapt 5us    | p50=    70.19 us | p99=  2134.58 us | mean=    99.38 us | cpu/trap=   89.08 us (warden   27.29 + stub   61.79) | traps/s=    10050 | patched   0%
cpus=2  idle  wblock  | spin 50us    | p50=     1.83 us | p99=   121.49 us | mean=    17.44 us | cpu/trap=   19.66 us (warden    9.70 + stub    9.96) | traps/s=    20000 | patched   0%
cpus=2  idle  wblock  | spin 10us    | p50=     2.08 us | p99=    81.31 us | mean=    11.75 us | cpu/trap=   13.77 us (warden    6.87 + stub    6.90) | traps/s=    22518 | patched   0%
cpus=2  idle  wblock  | spin 5us     | p50=    18.09 us | p99=    92.98 us | mean=    23.39 us | cpu/trap=   21.17 us (warden   10.41 + stub   10.76) | traps/s=    17452 | patched   0%
cpus=2  idle  wblock  | spin 2us     | p50=    14.37 us | p99=   125.28 us | mean=    34.82 us | cpu/trap=   32.01 us (warden   15.56 + stub   16.45) | traps/s=    14578 | patched   0%
cpus=2  idle  wblock  | futex        | p50=     9.20 us | p99=   105.55 us | mean=    22.00 us | cpu/trap=   18.55 us (warden    8.79 + stub    9.76) | traps/s=    16422 | patched   0%
cpus=2  idle  wblock  | adapt 50us   | p50=     9.05 us | p99=    96.26 us | mean=    17.77 us | cpu/trap=   15.44 us (warden    7.32 + stub    8.12) | traps/s=    19585 | patched   0%
cpus=2  idle  wblock  | adapt 20us   | p50=     7.56 us | p99=    30.45 us | mean=     8.85 us | cpu/trap=    9.09 us (warden    4.21 + stub    4.88) | traps/s=    24000 | patched   0%
cpus=2  idle  wblock  | adapt 10us   | p50=     9.26 us | p99=    98.17 us | mean=    16.69 us | cpu/trap=   14.68 us (warden    6.89 + stub    7.78) | traps/s=    19840 | patched   0%
cpus=2  idle  wblock  | adapt 5us    | p50=    63.37 us | p99=   121.35 us | mean=    51.32 us | cpu/trap=   43.53 us (warden   20.77 + stub   22.76) | traps/s=    11812 | patched   0%
cpus=2  idle  fault   | spin 50us    | p50=   121.52 us | p99=   245.48 us | mean=   132.37 us | cpu/trap=  209.15 us (warden   76.47 + stub  132.68) | traps/s=     7548 | patched   0%
cpus=2  idle  fault   | spin 10us    | p50=    74.36 us | p99=   208.60 us | mean=    89.65 us | cpu/trap=   88.03 us (warden   37.93 + stub   50.10) | traps/s=    11145 | patched   0%
cpus=2  idle  fault   | spin 5us     | p50=    46.84 us | p99=    93.09 us | mean=    47.37 us | cpu/trap=   47.35 us (warden   18.46 + stub   28.90) | traps/s=    21082 | patched   0%
cpus=2  idle  fault   | spin 2us     | p50=    39.38 us | p99=   246.24 us | mean=    67.12 us | cpu/trap=   62.52 us (warden   26.37 + stub   36.15) | traps/s=    14885 | patched   0%
cpus=2  idle  fault   | futex        | p50=   169.24 us | p99=   293.37 us | mean=   161.03 us | cpu/trap=  138.95 us (warden   62.61 + stub   76.34) | traps/s=     6205 | patched   0%
cpus=2  idle  fault   | adapt 50us   | p50=    11.71 us | p99=   136.41 us | mean=    20.43 us | cpu/trap=   34.42 us (warden   11.35 + stub   23.07) | traps/s=    48850 | patched   0%
cpus=2  idle  fault   | adapt 20us   | p50=   154.51 us | p99=   220.94 us | mean=   153.13 us | cpu/trap=  135.29 us (warden   61.85 + stub   73.44) | traps/s=     6525 | patched   0%
cpus=2  idle  fault   | adapt 10us   | p50=   145.99 us | p99=   236.01 us | mean=   150.83 us | cpu/trap=  131.86 us (warden   59.07 + stub   72.79) | traps/s=     6625 | patched   0%
cpus=2  idle  fault   | adapt 5us    | p50=   141.48 us | p99=   228.42 us | mean=   112.47 us | cpu/trap=   96.61 us (warden   42.64 + stub   53.97) | traps/s=     8882 | patched   0%
cpus=2  idle  mm      | spin 50us    | p50=     2.73 us | p99=    14.46 us | mean=     3.64 us | cpu/trap=    6.53 us (warden    3.26 + stub    3.28) | traps/s=   272088 | patched   0%
cpus=2  idle  mm      | spin 10us    | p50=     2.52 us | p99=    79.46 us | mean=     5.24 us | cpu/trap=    7.90 us (warden    3.84 + stub    4.06) | traps/s=   189412 | patched   0%
cpus=2  idle  mm      | spin 5us     | p50=    23.19 us | p99=   125.03 us | mean=    44.30 us | cpu/trap=   42.85 us (warden   20.06 + stub   22.79) | traps/s=    22528 | patched   0%
cpus=2  idle  mm      | spin 2us     | p50=    70.58 us | p99=   124.31 us | mean=    71.06 us | cpu/trap=   66.28 us (warden   30.69 + stub   35.59) | traps/s=    14050 | patched   0%
cpus=2  idle  mm      | futex        | p50=    82.44 us | p99=   138.63 us | mean=    80.53 us | cpu/trap=   70.34 us (warden   31.99 + stub   38.35) | traps/s=    12395 | patched   0%
cpus=2  idle  mm      | adapt 50us   | p50=     2.77 us | p99=    18.45 us | mean=     3.74 us | cpu/trap=    7.00 us (warden    3.48 + stub    3.52) | traps/s=   264505 | patched   0%
cpus=2  idle  mm      | adapt 20us   | p50=    76.24 us | p99=   146.87 us | mean=    59.25 us | cpu/trap=   51.15 us (warden   23.53 + stub   27.62) | traps/s=    16848 | patched   0%
cpus=2  idle  mm      | adapt 10us   | p50=     9.71 us | p99=   110.67 us | mean=    21.53 us | cpu/trap=   19.80 us (warden    8.81 + stub   10.99) | traps/s=    46315 | patched   0%
cpus=2  idle  mm      | adapt 5us    | p50=     9.96 us | p99=    99.78 us | mean=    14.35 us | cpu/trap=   13.67 us (warden    5.98 + stub    7.69) | traps/s=    69422 | patched   0%
cpus=2  split tight   | spin 50us    | p50=     2.21 us | p99=     5.45 us | mean=     4.31 us | cpu/trap=    5.16 us (warden    2.58 + stub    2.58) | traps/s=   232765 | patched   0%
cpus=2  split tight   | spin 10us    | p50=     2.14 us | p99=    21.12 us | mean=     4.96 us | cpu/trap=    5.47 us (warden    2.71 + stub    2.76) | traps/s=   200070 | patched   0%
cpus=2  split tight   | spin 5us     | p50=     2.10 us | p99=    94.01 us | mean=    10.40 us | cpu/trap=   10.25 us (warden    5.02 + stub    5.22) | traps/s=    95818 | patched   0%
cpus=2  split tight   | spin 2us     | p50=    71.10 us | p99=   127.60 us | mean=    57.85 us | cpu/trap=   51.46 us (warden   25.05 + stub   26.41) | traps/s=    17255 | patched   0%
cpus=2  split tight   | futex        | p50=    69.98 us | p99=   111.17 us | mean=    72.52 us | cpu/trap=   59.89 us (warden   28.73 + stub   31.16) | traps/s=    13768 | patched   0%
cpus=2  split tight   | adapt 50us   | p50=     1.94 us | p99=     4.30 us | mean=     2.09 us | cpu/trap=    4.27 us (warden    2.12 + stub    2.14) | traps/s=   470852 | patched   0%
cpus=2  split tight   | adapt 20us   | p50=     1.54 us | p99=     7.92 us | mean=     1.87 us | cpu/trap=    3.69 us (warden    1.85 + stub    1.85) | traps/s=   524970 | patched   0%
cpus=2  split tight   | adapt 10us   | p50=    74.58 us | p99=   118.42 us | mean=    70.75 us | cpu/trap=   59.15 us (warden   28.77 + stub   30.38) | traps/s=    14110 | patched   0%
cpus=2  split tight   | adapt 5us    | p50=    73.10 us | p99=   120.23 us | mean=    76.39 us | cpu/trap=   62.14 us (warden   30.35 + stub   31.79) | traps/s=    13120 | patched   0%
cpus=2  split burst   | spin 50us    | p50=     1.98 us | p99=  2098.04 us | mean=    38.91 us | cpu/trap=   41.24 us (warden    3.33 + stub   37.92) | traps/s=    25760 | patched   0%
cpus=2  split burst   | spin 10us    | p50=     1.67 us | p99=  2086.44 us | mean=    40.90 us | cpu/trap=   40.56 us (warden    3.60 + stub   36.97) | traps/s=    24480 | patched   0%
cpus=2  split burst   | spin 5us     | p50=     2.19 us | p99=  2536.17 us | mean=    65.95 us | cpu/trap=   53.99 us (warden    7.96 + stub   46.03) | traps/s=    15198 | patched   0%
cpus=2  split burst   | spin 2us     | p50=    76.34 us | p99=  2121.03 us | mean=   102.78 us | cpu/trap=   95.61 us (warden   30.16 + stub   65.45) | traps/s=     9715 | patched   0%
cpus=2  split burst   | futex        | p50=    72.51 us | p99=  2093.88 us | mean=   104.46 us | cpu/trap=   93.16 us (warden   29.52 + stub   63.63) | traps/s=     9600 | patched   0%
cpus=2  split burst   | adapt 50us   | p50=     1.74 us | p99=  2075.66 us | mean=    37.05 us | cpu/trap=   40.06 us (warden    3.74 + stub   36.32) | traps/s=    27040 | patched   0%
cpus=2  split burst   | adapt 20us   | p50=     1.56 us | p99=  2064.87 us | mean=    41.45 us | cpu/trap=   41.72 us (warden    4.33 + stub   37.40) | traps/s=    24160 | patched   0%
cpus=2  split burst   | adapt 10us   | p50=    75.75 us | p99=  2273.49 us | mean=   122.73 us | cpu/trap=  100.69 us (warden   31.37 + stub   69.31) | traps/s=     8190 | patched   0%
cpus=2  split burst   | adapt 5us    | p50=    67.97 us | p99=  3084.76 us | mean=   152.95 us | cpu/trap=   99.93 us (warden   28.17 + stub   71.76) | traps/s=     6560 | patched   0%
cpus=2  split mm      | spin 50us    | p50=     2.83 us | p99=    10.05 us | mean=     3.98 us | cpu/trap=    6.42 us (warden    3.21 + stub    3.21) | traps/s=   248995 | patched   0%
cpus=2  split mm      | spin 10us    | p50=     2.81 us | p99=    17.81 us | mean=     5.23 us | cpu/trap=    6.53 us (warden    3.27 + stub    3.27) | traps/s=   189788 | patched   0%
cpus=2  split mm      | spin 5us     | p50=     2.73 us | p99=    34.71 us | mean=     5.25 us | cpu/trap=    7.25 us (warden    3.55 + stub    3.69) | traps/s=   189285 | patched   0%
cpus=2  split mm      | spin 2us     | p50=    18.48 us | p99=   433.41 us | mean=    58.71 us | cpu/trap=   39.88 us (warden   20.92 + stub   18.96) | traps/s=    17012 | patched   0%
cpus=2  split mm      | futex        | p50=    22.71 us | p99=   161.09 us | mean=    52.95 us | cpu/trap=   41.20 us (warden   18.86 + stub   22.35) | traps/s=    18860 | patched   0%
cpus=2  split mm      | adapt 50us   | p50=     2.69 us | p99=     9.69 us | mean=     3.97 us | cpu/trap=    6.00 us (warden    3.00 + stub    3.00) | traps/s=   251338 | patched   0%
cpus=2  split mm      | adapt 20us   | p50=     3.00 us | p99=    20.37 us | mean=     7.34 us | cpu/trap=    7.02 us (warden    3.53 + stub    3.49) | traps/s=   137238 | patched   0%
cpus=2  split mm      | adapt 10us   | p50=     2.79 us | p99=    25.52 us | mean=     5.54 us | cpu/trap=    6.79 us (warden    3.39 + stub    3.40) | traps/s=   179372 | patched   0%
cpus=2  split mm      | adapt 5us    | p50=    20.42 us | p99=   208.37 us | mean=    49.94 us | cpu/trap=   38.67 us (warden   18.03 + stub   20.63) | traps/s=    20010 | patched   0%
cpus=2  burn  tight   | spin 50us    | p50=   109.00 us | p99=  3353.28 us | mean=   148.54 us | cpu/trap=   93.02 us (warden   47.86 + stub   45.16) | traps/s=     6730 | patched   0%
cpus=2  burn  tight   | spin 10us    | p50=    22.65 us | p99=    54.15 us | mean=    44.65 us | cpu/trap=   25.96 us (warden   12.17 + stub   13.79) | traps/s=    22585 | patched   0%
cpus=2  burn  tight   | spin 5us     | p50=    14.04 us | p99=    51.92 us | mean=    31.21 us | cpu/trap=   17.32 us (warden    8.64 + stub    8.68) | traps/s=    31998 | patched   0%
cpus=2  burn  tight   | spin 2us     | p50=    14.24 us | p99=    60.56 us | mean=    34.33 us | cpu/trap=   19.94 us (warden    8.92 + stub   11.02) | traps/s=    29055 | patched   0%
cpus=2  burn  tight   | futex        | p50=    10.52 us | p99=    46.67 us | mean=    25.15 us | cpu/trap=   11.92 us (warden    5.19 + stub    6.73) | traps/s=    39692 | patched   0%
cpus=2  burn  tight   | adapt 50us   | p50=    10.77 us | p99=    34.94 us | mean=    25.34 us | cpu/trap=   12.02 us (warden    5.25 + stub    6.76) | traps/s=    39400 | patched   0%
cpus=2  burn  tight   | adapt 20us   | p50=    10.90 us | p99=    35.55 us | mean=    32.70 us | cpu/trap=   11.97 us (warden    5.24 + stub    6.73) | traps/s=    30540 | patched   0%
cpus=2  burn  tight   | adapt 10us   | p50=    10.71 us | p99=    26.48 us | mean=    27.96 us | cpu/trap=   10.56 us (warden    4.64 + stub    5.92) | traps/s=    36072 | patched   0%
cpus=2  burn  tight   | adapt 5us    | p50=     7.50 us | p99=    25.35 us | mean=    15.58 us | cpu/trap=    8.52 us (warden    3.53 + stub    4.99) | traps/s=    64015 | patched   0%
cpus=2  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    34.87 us | cpu/trap=    7.13 us (children rusage minus a noop run)
cpus=2  pack  tight   | spin 50us    | p50=     1.61 us | p99=   328.83 us | mean=    31.58 us | cpu/trap=   15.97 us (warden    7.92 + stub    8.05) | traps/s=   125880 | patched   0%
cpus=2  pack  tight   | spin 10us    | p50=    57.40 us | p99=   107.87 us | mean=    59.46 us | cpu/trap=   29.74 us (warden   14.33 + stub   15.41) | traps/s=    67248 | patched   0%
cpus=2  pack  tight   | spin 5us     | p50=    36.95 us | p99=   111.63 us | mean=    34.45 us | cpu/trap=   17.24 us (warden    8.16 + stub    9.09) | traps/s=   116010 | patched   0%
cpus=2  pack  tight   | spin 2us     | p50=    25.43 us | p99=    63.49 us | mean=    27.51 us | cpu/trap=   13.78 us (warden    6.27 + stub    7.51) | traps/s=   145175 | patched   0%
cpus=2  pack  tight   | futex        | p50=    18.82 us | p99=    47.30 us | mean=    20.19 us | cpu/trap=   10.11 us (warden    4.17 + stub    5.94) | traps/s=   197800 | patched   0%
cpus=2  pack  tight   | adapt 50us   | p50=    20.72 us | p99=    55.44 us | mean=    22.59 us | cpu/trap=   11.29 us (warden    4.67 + stub    6.63) | traps/s=   176798 | patched   0%
cpus=2  pack  tight   | adapt 20us   | p50=    18.39 us | p99=    62.26 us | mean=    20.00 us | cpu/trap=    9.99 us (warden    4.27 + stub    5.72) | traps/s=   199620 | patched   0%
cpus=2  pack  tight   | adapt 10us   | p50=    17.93 us | p99=    41.04 us | mean=    18.37 us | cpu/trap=    9.20 us (warden    3.72 + stub    5.48) | traps/s=   217418 | patched   0%
cpus=2  pack  tight   | adapt 5us    | p50=    16.84 us | p99=    40.12 us | mean=    17.24 us | cpu/trap=    8.64 us (warden    3.54 + stub    5.10) | traps/s=   231540 | patched   0%
cpus=2  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    29.83 us | cpu/trap=   13.40 us (children rusage minus a noop run)
cpus=2  done | loadavg 43.37 49.91 77.88
--- 4 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=4  idle  tight   | spin 50us    | p50=     1.54 us | p99=     4.69 us | mean=     1.70 us | cpu/trap=    3.46 us (warden    1.73 + stub    1.73) | traps/s=   576980 | patched   0%
cpus=4  idle  tight   | spin 10us    | p50=     1.56 us | p99=     8.61 us | mean=     2.04 us | cpu/trap=    3.88 us (warden    1.93 + stub    1.95) | traps/s=   482608 | patched   0%
cpus=4  idle  tight   | spin 5us     | p50=     1.74 us | p99=    93.70 us | mean=    15.81 us | cpu/trap=   16.96 us (warden    8.22 + stub    8.75) | traps/s=    63045 | patched   0%
cpus=4  idle  tight   | spin 2us     | p50=    66.83 us | p99=   125.55 us | mean=    63.65 us | cpu/trap=   58.49 us (warden   28.59 + stub   29.90) | traps/s=    15685 | patched   0%
cpus=4  idle  tight   | futex        | p50=    60.34 us | p99=   128.88 us | mean=    63.10 us | cpu/trap=   53.67 us (warden   25.98 + stub   27.69) | traps/s=    15818 | patched   0%
cpus=4  idle  tight   | adapt 50us   | p50=     1.53 us | p99=     7.50 us | mean=     1.74 us | cpu/trap=    3.53 us (warden    1.77 + stub    1.76) | traps/s=   564805 | patched   0%
cpus=4  idle  tight   | adapt 20us   | p50=     1.54 us | p99=     7.91 us | mean=     1.72 us | cpu/trap=    3.47 us (warden    1.73 + stub    1.73) | traps/s=   571912 | patched   0%
cpus=4  idle  tight   | adapt 10us   | p50=    62.21 us | p99=   107.66 us | mean=    63.73 us | cpu/trap=   55.33 us (warden   25.97 + stub   29.36) | traps/s=    15665 | patched   0%
cpus=4  idle  tight   | adapt 5us    | p50=    63.34 us | p99=   112.78 us | mean=    65.78 us | cpu/trap=   56.64 us (warden   27.02 + stub   29.62) | traps/s=    15175 | patched   0%
cpus=4  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     3.94 us | cpu/trap=    7.86 us (children rusage minus a noop run)
cpus=4  idle  compute | spin 50us    | p50=   235.85 us | p99=   347.91 us | mean=   244.89 us | cpu/trap=  306.40 us (warden   62.42 + stub  243.98) | traps/s=     4082 | patched   0%
cpus=4  idle  compute | spin 10us    | p50=   262.71 us | p99=   425.32 us | mean=   272.16 us | cpu/trap=  278.95 us (warden   36.22 + stub  242.73) | traps/s=     3672 | patched   0%
cpus=4  idle  compute | spin 5us     | p50=   266.82 us | p99=   835.77 us | mean=   295.74 us | cpu/trap=  273.22 us (warden   19.51 + stub  253.70) | traps/s=     3382 | patched   0%
cpus=4  idle  compute | spin 2us     | p50=   268.57 us | p99=   460.61 us | mean=   285.21 us | cpu/trap=  279.59 us (warden   11.87 + stub  267.72) | traps/s=     3505 | patched   0%
cpus=4  idle  compute | futex        | p50=   274.73 us | p99=   484.09 us | mean=   295.86 us | cpu/trap=  284.63 us (warden    9.79 + stub  274.84) | traps/s=     3380 | patched   0%
cpus=4  idle  compute | adapt 50us   | p50=   277.77 us | p99=   714.18 us | mean=   300.90 us | cpu/trap=  278.01 us (warden   18.53 + stub  259.48) | traps/s=     3322 | patched   0%
cpus=4  idle  compute | adapt 20us   | p50=   292.45 us | p99=   598.56 us | mean=   309.04 us | cpu/trap=  288.15 us (warden   33.86 + stub  254.29) | traps/s=     3235 | patched   0%
cpus=4  idle  compute | adapt 10us   | p50=   271.34 us | p99=   509.12 us | mean=   285.54 us | cpu/trap=  271.77 us (warden   31.63 + stub  240.14) | traps/s=     3502 | patched   0%
cpus=4  idle  compute | adapt 5us    | p50=   279.35 us | p99=   432.34 us | mean=   288.54 us | cpu/trap=  275.06 us (warden   32.57 + stub  242.49) | traps/s=     3465 | patched   0%
cpus=4  idle  burst   | spin 50us    | p50=     2.07 us | p99=  2146.23 us | mean=    47.37 us | cpu/trap=   50.17 us (warden    7.86 + stub   42.31) | traps/s=    21120 | patched   0%
cpus=4  idle  burst   | spin 10us    | p50=     1.97 us | p99=  2132.33 us | mean=    43.37 us | cpu/trap=   45.40 us (warden    5.51 + stub   39.90) | traps/s=    23040 | patched   0%
cpus=4  idle  burst   | spin 5us     | p50=    15.79 us | p99=  2545.61 us | mean=    70.07 us | cpu/trap=   68.06 us (warden   14.44 + stub   53.62) | traps/s=    14322 | patched   0%
cpus=4  idle  burst   | spin 2us     | p50=    12.11 us | p99=  2389.24 us | mean=    60.51 us | cpu/trap=   57.95 us (warden   10.24 + stub   47.72) | traps/s=    16510 | patched   0%
cpus=4  idle  burst   | futex        | p50=    74.67 us | p99=  2389.36 us | mean=    98.07 us | cpu/trap=   88.46 us (warden   24.32 + stub   64.14) | traps/s=    10240 | patched   0%
cpus=4  idle  burst   | adapt 50us   | p50=     2.77 us | p99=  2218.71 us | mean=    43.77 us | cpu/trap=   45.36 us (warden    4.59 + stub   40.77) | traps/s=    22880 | patched   0%
cpus=4  idle  burst   | adapt 20us   | p50=     9.95 us | p99=  2383.15 us | mean=    67.12 us | cpu/trap=   60.81 us (warden   10.69 + stub   50.13) | traps/s=    14885 | patched   0%
cpus=4  idle  burst   | adapt 10us   | p50=    74.54 us | p99=  2298.91 us | mean=    95.19 us | cpu/trap=   86.07 us (warden   24.27 + stub   61.80) | traps/s=    10492 | patched   0%
cpus=4  idle  burst   | adapt 5us    | p50=    75.64 us | p99=  2314.56 us | mean=    97.05 us | cpu/trap=   87.50 us (warden   24.33 + stub   63.17) | traps/s=    10340 | patched   0%
cpus=4  idle  wblock  | spin 50us    | p50=     2.12 us | p99=   129.08 us | mean=    22.34 us | cpu/trap=   25.35 us (warden   12.66 + stub   12.69) | traps/s=    18182 | patched   0%
cpus=4  idle  wblock  | spin 10us    | p50=     1.96 us | p99=    92.45 us | mean=     9.25 us | cpu/trap=   11.17 us (warden    5.61 + stub    5.57) | traps/s=    23468 | patched   0%
cpus=4  idle  wblock  | spin 5us     | p50=    18.52 us | p99=   115.53 us | mean=    26.78 us | cpu/trap=   24.81 us (warden   12.28 + stub   12.53) | traps/s=    16175 | patched   0%
cpus=4  idle  wblock  | spin 2us     | p50=    13.49 us | p99=   147.66 us | mean=    36.52 us | cpu/trap=   30.95 us (warden   15.11 + stub   15.84) | traps/s=    13995 | patched   0%
cpus=4  idle  wblock  | futex        | p50=    73.19 us | p99=   142.44 us | mean=    64.04 us | cpu/trap=   53.68 us (warden   25.95 + stub   27.73) | traps/s=    10240 | patched   0%
cpus=4  idle  wblock  | adapt 50us   | p50=     1.57 us | p99=    45.40 us | mean=     3.10 us | cpu/trap=    6.15 us (warden    3.04 + stub    3.11) | traps/s=    28000 | patched   0%
cpus=4  idle  wblock  | adapt 20us   | p50=     1.73 us | p99=    95.86 us | mean=    14.54 us | cpu/trap=   15.12 us (warden    7.63 + stub    7.49) | traps/s=    21188 | patched   0%
cpus=4  idle  wblock  | adapt 10us   | p50=    69.23 us | p99=   132.78 us | mean=    70.99 us | cpu/trap=   60.53 us (warden   29.16 + stub   31.37) | traps/s=     9650 | patched   0%
cpus=4  idle  wblock  | adapt 5us    | p50=    15.08 us | p99=   125.35 us | mean=    43.91 us | cpu/trap=   36.68 us (warden   17.52 + stub   19.16) | traps/s=    12892 | patched   0%
cpus=4  idle  fault   | spin 50us    | p50=     6.99 us | p99=   122.29 us | mean=    10.86 us | cpu/trap=   28.46 us (warden    9.55 + stub   18.90) | traps/s=    91775 | patched   0%
cpus=4  idle  fault   | spin 10us    | p50=   158.84 us | p99=   251.02 us | mean=   156.43 us | cpu/trap=  173.83 us (warden   78.85 + stub   94.99) | traps/s=     6388 | patched   0%
cpus=4  idle  fault   | spin 5us     | p50=   163.74 us | p99=   270.84 us | mean=   148.39 us | cpu/trap=  143.92 us (warden   64.45 + stub   79.48) | traps/s=     6735 | patched   0%
cpus=4  idle  fault   | spin 2us     | p50=    37.47 us | p99=   239.82 us | mean=    72.75 us | cpu/trap=   67.52 us (warden   28.88 + stub   38.64) | traps/s=    13732 | patched   0%
cpus=4  idle  fault   | futex        | p50=    26.98 us | p99=   258.81 us | mean=    59.74 us | cpu/trap=   50.05 us (warden   21.44 + stub   28.61) | traps/s=    16722 | patched   0%
cpus=4  idle  fault   | adapt 50us   | p50=     6.85 us | p99=    99.87 us | mean=     9.95 us | cpu/trap=   26.40 us (warden    9.32 + stub   17.08) | traps/s=   100172 | patched   0%
cpus=4  idle  fault   | adapt 20us   | p50=   153.61 us | p99=   234.43 us | mean=   154.93 us | cpu/trap=  134.79 us (warden   62.17 + stub   72.62) | traps/s=     6450 | patched   0%
cpus=4  idle  fault   | adapt 10us   | p50=   177.97 us | p99=   346.26 us | mean=   180.87 us | cpu/trap=  148.02 us (warden   67.03 + stub   80.99) | traps/s=     5525 | patched   0%
cpus=4  idle  fault   | adapt 5us    | p50=   179.56 us | p99=   323.62 us | mean=   165.81 us | cpu/trap=  136.82 us (warden   61.69 + stub   75.14) | traps/s=     6028 | patched   0%
cpus=4  idle  mm      | spin 50us    | p50=     2.62 us | p99=    12.13 us | mean=     3.23 us | cpu/trap=    6.20 us (warden    3.11 + stub    3.09) | traps/s=   306218 | patched   0%
cpus=4  idle  mm      | spin 10us    | p50=     2.54 us | p99=    71.05 us | mean=     4.01 us | cpu/trap=    6.95 us (warden    3.39 + stub    3.56) | traps/s=   247115 | patched   0%
cpus=4  idle  mm      | spin 5us     | p50=     3.41 us | p99=   118.76 us | mean=    23.91 us | cpu/trap=   24.70 us (warden   11.61 + stub   13.09) | traps/s=    41715 | patched   0%
cpus=4  idle  mm      | spin 2us     | p50=    77.22 us | p99=   135.63 us | mean=    60.72 us | cpu/trap=   55.55 us (warden   26.17 + stub   29.38) | traps/s=    16440 | patched   0%
cpus=4  idle  mm      | futex        | p50=     9.53 us | p99=   111.40 us | mean=    20.26 us | cpu/trap=   18.25 us (warden    8.17 + stub   10.08) | traps/s=    49218 | patched   0%
cpus=4  idle  mm      | adapt 50us   | p50=     2.67 us | p99=     8.96 us | mean=     3.02 us | cpu/trap=    6.03 us (warden    3.01 + stub    3.02) | traps/s=   326948 | patched   0%
cpus=4  idle  mm      | adapt 20us   | p50=     3.97 us | p99=   108.62 us | mean=    14.18 us | cpu/trap=   13.88 us (warden    6.48 + stub    7.40) | traps/s=    70302 | patched   0%
cpus=4  idle  mm      | adapt 10us   | p50=    11.45 us | p99=   132.93 us | mean=    36.39 us | cpu/trap=   30.81 us (warden   14.03 + stub   16.77) | traps/s=    27422 | patched   0%
cpus=4  idle  mm      | adapt 5us    | p50=     9.90 us | p99=    51.60 us | mean=    11.99 us | cpu/trap=   11.19 us (warden    4.76 + stub    6.43) | traps/s=    83072 | patched   0%
cpus=4  split tight   | spin 50us    | p50=     2.10 us | p99=     9.03 us | mean=     5.38 us | cpu/trap=    5.40 us (warden    2.70 + stub    2.70) | traps/s=   180422 | patched   0%
cpus=4  split tight   | spin 10us    | p50=     2.31 us | p99=    18.64 us | mean=     9.24 us | cpu/trap=    5.69 us (warden    2.85 + stub    2.85) | traps/s=   107762 | patched   0%
cpus=4  split tight   | spin 5us     | p50=     2.09 us | p99=    32.69 us | mean=    10.33 us | cpu/trap=    5.52 us (warden    2.75 + stub    2.77) | traps/s=    97240 | patched   0%
cpus=4  split tight   | spin 2us     | p50=    54.95 us | p99=   392.89 us | mean=    53.80 us | cpu/trap=   40.84 us (warden   20.46 + stub   20.38) | traps/s=    18555 | patched   0%
cpus=4  split tight   | futex        | p50=    74.29 us | p99=   225.65 us | mean=    81.39 us | cpu/trap=   61.44 us (warden   30.94 + stub   30.50) | traps/s=    12265 | patched   0%
cpus=4  split tight   | adapt 50us   | p50=     1.84 us | p99=     5.08 us | mean=     2.12 us | cpu/trap=    4.29 us (warden    2.15 + stub    2.15) | traps/s=   463408 | patched   0%
cpus=4  split tight   | adapt 20us   | p50=     1.67 us | p99=    79.64 us | mean=     4.29 us | cpu/trap=    5.51 us (warden    2.75 + stub    2.76) | traps/s=   231052 | patched   0%
cpus=4  split tight   | adapt 10us   | p50=     2.00 us | p99=   144.60 us | mean=    30.96 us | cpu/trap=   24.91 us (warden   12.16 + stub   12.75) | traps/s=    32220 | patched   0%
cpus=4  split tight   | adapt 5us    | p50=    15.99 us | p99=   803.29 us | mean=    59.82 us | cpu/trap=   29.38 us (warden   15.29 + stub   14.09) | traps/s=    16822 | patched   0%
cpus=4  split burst   | spin 50us    | p50=     2.02 us | p99=  2379.91 us | mean=    41.57 us | cpu/trap=   43.91 us (warden    3.51 + stub   40.40) | traps/s=    24160 | patched   0%
cpus=4  split burst   | spin 10us    | p50=     1.57 us | p99=  2096.38 us | mean=    38.32 us | cpu/trap=   39.35 us (warden    3.24 + stub   36.11) | traps/s=    26080 | patched   0%
cpus=4  split burst   | spin 5us     | p50=     1.57 us | p99=  2041.27 us | mean=    55.30 us | cpu/trap=   56.13 us (warden   12.01 + stub   44.12) | traps/s=    18062 | patched   0%
cpus=4  split burst   | spin 2us     | p50=    60.24 us | p99=  2049.19 us | mean=    86.02 us | cpu/trap=   81.92 us (warden   24.74 + stub   57.18) | traps/s=    11610 | patched   0%
cpus=4  split burst   | futex        | p50=    64.32 us | p99=  2275.07 us | mean=   119.96 us | cpu/trap=   91.36 us (warden   30.58 + stub   60.77) | traps/s=     8328 | patched   0%
cpus=4  split burst   | adapt 50us   | p50=     2.13 us | p99=  2677.40 us | mean=    63.20 us | cpu/trap=   50.27 us (warden    4.93 + stub   45.34) | traps/s=    15840 | patched   0%
cpus=4  split burst   | adapt 20us   | p50=     2.02 us | p99=  2520.04 us | mean=    58.06 us | cpu/trap=   47.78 us (warden    4.82 + stub   42.97) | traps/s=    17295 | patched   0%
cpus=4  split burst   | adapt 10us   | p50=    16.85 us | p99=  2969.65 us | mean=   114.31 us | cpu/trap=   73.41 us (warden   17.90 + stub   55.51) | traps/s=     8742 | patched   0%
cpus=4  split burst   | adapt 5us    | p50=    73.38 us | p99=  2212.92 us | mean=   114.21 us | cpu/trap=   99.26 us (warden   30.75 + stub   68.50) | traps/s=     8745 | patched   0%
cpus=4  split mm      | spin 50us    | p50=     2.26 us | p99=     7.02 us | mean=     2.44 us | cpu/trap=    4.88 us (warden    2.43 + stub    2.45) | traps/s=   404845 | patched   0%
cpus=4  split mm      | spin 10us    | p50=     2.08 us | p99=     8.06 us | mean=     2.70 us | cpu/trap=    5.02 us (warden    2.47 + stub    2.55) | traps/s=   366845 | patched   0%
cpus=4  split mm      | spin 5us     | p50=     2.06 us | p99=    82.16 us | mean=    12.28 us | cpu/trap=   14.05 us (warden    6.62 + stub    7.44) | traps/s=    81745 | patched   0%
cpus=4  split mm      | spin 2us     | p50=    22.81 us | p99=   470.15 us | mean=    59.48 us | cpu/trap=   39.24 us (warden   18.50 + stub   20.74) | traps/s=    16792 | patched   0%
cpus=4  split mm      | futex        | p50=    75.09 us | p99=   192.86 us | mean=    90.54 us | cpu/trap=   65.61 us (warden   30.82 + stub   34.79) | traps/s=    11030 | patched   0%
cpus=4  split mm      | adapt 50us   | p50=     1.99 us | p99=     5.59 us | mean=     2.17 us | cpu/trap=    4.34 us (warden    2.16 + stub    2.18) | traps/s=   455115 | patched   0%
cpus=4  split mm      | adapt 20us   | p50=     2.08 us | p99=     6.66 us | mean=     2.49 us | cpu/trap=    4.67 us (warden    2.31 + stub    2.35) | traps/s=   396902 | patched   0%
cpus=4  split mm      | adapt 10us   | p50=    65.56 us | p99=   161.86 us | mean=    66.12 us | cpu/trap=   54.35 us (warden   25.53 + stub   28.82) | traps/s=    15100 | patched   0%
cpus=4  split mm      | adapt 5us    | p50=    67.26 us | p99=   161.49 us | mean=    85.54 us | cpu/trap=   60.56 us (warden   27.14 + stub   33.42) | traps/s=    11675 | patched   0%
cpus=4  burn  tight   | spin 50us    | p50=     2.05 us | p99=   145.48 us | mean=    79.20 us | cpu/trap=   32.34 us (warden   16.02 + stub   16.32) | traps/s=    12620 | patched   0%
cpus=4  burn  tight   | spin 10us    | p50=    31.00 us | p99=    63.54 us | mean=    64.35 us | cpu/trap=   28.38 us (warden   14.40 + stub   13.98) | traps/s=    15530 | patched   0%
cpus=4  burn  tight   | spin 5us     | p50=    20.85 us | p99=    42.74 us | mean=    41.23 us | cpu/trap=   15.34 us (warden    7.39 + stub    7.95) | traps/s=    24710 | patched   0%
cpus=4  burn  tight   | spin 2us     | p50=    17.76 us | p99=    46.21 us | mean=    47.03 us | cpu/trap=   17.00 us (warden    7.65 + stub    9.35) | traps/s=    21448 | patched   0%
cpus=4  burn  tight   | futex        | p50=    12.60 us | p99=    34.66 us | mean=    29.84 us | cpu/trap=   12.20 us (warden    5.35 + stub    6.85) | traps/s=    33462 | patched   0%
cpus=4  burn  tight   | adapt 50us   | p50=    10.31 us | p99=    34.22 us | mean=    23.70 us | cpu/trap=   11.86 us (warden    5.12 + stub    6.74) | traps/s=    42100 | patched   0%
cpus=4  burn  tight   | adapt 20us   | p50=    10.25 us | p99=    37.95 us | mean=    23.27 us | cpu/trap=   11.40 us (warden    4.93 + stub    6.47) | traps/s=    42895 | patched   0%
cpus=4  burn  tight   | adapt 10us   | p50=     6.95 us | p99=    20.31 us | mean=     7.81 us | cpu/trap=    7.81 us (warden    3.48 + stub    4.33) | traps/s=   127422 | patched   0%
cpus=4  burn  tight   | adapt 5us    | p50=     7.30 us | p99=    21.46 us | mean=    11.79 us | cpu/trap=    7.89 us (warden    3.43 + stub    4.46) | traps/s=    84592 | patched   0%
cpus=4  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    50.29 us | cpu/trap=   18.64 us (children rusage minus a noop run)
cpus=4  pack  tight   | spin 50us    | p50=     2.09 us | p99=   117.41 us | mean=    14.56 us | cpu/trap=    7.33 us (warden    3.68 + stub    3.65) | traps/s=   545002 | patched   0%
cpus=4  pack  tight   | spin 10us    | p50=     2.40 us | p99=   182.25 us | mean=    32.12 us | cpu/trap=   16.09 us (warden    7.75 + stub    8.33) | traps/s=   248925 | patched   0%
cpus=4  pack  tight   | spin 5us     | p50=    24.12 us | p99=   115.28 us | mean=    30.26 us | cpu/trap=   15.07 us (warden    7.12 + stub    7.94) | traps/s=   264155 | patched   0%
cpus=4  pack  tight   | spin 2us     | p50=    26.10 us | p99=    73.70 us | mean=    26.76 us | cpu/trap=   13.40 us (warden    6.10 + stub    7.30) | traps/s=   298608 | patched   0%
cpus=4  pack  tight   | futex        | p50=    18.70 us | p99=    66.32 us | mean=    21.49 us | cpu/trap=   10.76 us (warden    4.59 + stub    6.16) | traps/s=   371548 | patched   0%
cpus=4  pack  tight   | adapt 50us   | p50=    19.92 us | p99=    55.64 us | mean=    21.29 us | cpu/trap=   10.73 us (warden    4.46 + stub    6.27) | traps/s=   374958 | patched   0%
cpus=4  pack  tight   | adapt 20us   | p50=    17.51 us | p99=    61.14 us | mean=    19.00 us | cpu/trap=    9.58 us (warden    4.08 + stub    5.49) | traps/s=   420262 | patched   0%
cpus=4  pack  tight   | adapt 10us   | p50=     7.74 us | p99=    60.62 us | mean=    17.38 us | cpu/trap=    8.70 us (warden    3.76 + stub    4.94) | traps/s=   459340 | patched   0%
cpus=4  pack  tight   | adapt 5us    | p50=    19.68 us | p99=    46.97 us | mean=    20.58 us | cpu/trap=   10.31 us (warden    4.24 + stub    6.07) | traps/s=   387970 | patched   0%
cpus=4  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    30.90 us | cpu/trap=   14.07 us (children rusage minus a noop run)
cpus=4  done | loadavg 32.35 45.74 74.98
--- 32 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=32 idle  tight   | spin 50us    | p50=     1.57 us | p99=     7.00 us | mean=     1.83 us | cpu/trap=    3.72 us (warden    1.86 + stub    1.86) | traps/s=   537540 | patched   0%
cpus=32 idle  tight   | spin 10us    | p50=     1.56 us | p99=     8.27 us | mean=     2.05 us | cpu/trap=    3.93 us (warden    1.95 + stub    1.97) | traps/s=   480202 | patched   0%
cpus=32 idle  tight   | spin 5us     | p50=     1.58 us | p99=    85.29 us | mean=    11.36 us | cpu/trap=   12.94 us (warden    6.36 + stub    6.59) | traps/s=    87655 | patched   0%
cpus=32 idle  tight   | spin 2us     | p50=    58.81 us | p99=   115.36 us | mean=    44.43 us | cpu/trap=   41.72 us (warden   20.04 + stub   21.67) | traps/s=    22465 | patched   0%
cpus=32 idle  tight   | futex        | p50=    61.30 us | p99=   105.67 us | mean=    64.11 us | cpu/trap=   55.27 us (warden   26.60 + stub   28.67) | traps/s=    15570 | patched   0%
cpus=32 idle  tight   | adapt 50us   | p50=     1.54 us | p99=     7.56 us | mean=     1.69 us | cpu/trap=    3.42 us (warden    1.72 + stub    1.70) | traps/s=   582020 | patched   0%
cpus=32 idle  tight   | adapt 20us   | p50=     1.55 us | p99=     8.03 us | mean=     2.01 us | cpu/trap=    3.83 us (warden    1.91 + stub    1.92) | traps/s=   491618 | patched   0%
cpus=32 idle  tight   | adapt 10us   | p50=    71.95 us | p99=   119.31 us | mean=    72.09 us | cpu/trap=   61.34 us (warden   29.57 + stub   31.77) | traps/s=    13848 | patched   0%
cpus=32 idle  tight   | adapt 5us    | p50=    81.15 us | p99=   141.01 us | mean=    78.32 us | cpu/trap=   66.34 us (warden   32.29 + stub   34.05) | traps/s=    12745 | patched   0%
cpus=32 idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     3.26 us | cpu/trap=    7.08 us (children rusage minus a noop run)
cpus=32 idle  compute | spin 50us    | p50=   243.96 us | p99=   346.66 us | mean=   251.75 us | cpu/trap=  315.20 us (warden   64.35 + stub  250.85) | traps/s=     3970 | patched   0%
cpus=32 idle  compute | spin 10us    | p50=   271.25 us | p99=   446.50 us | mean=   276.03 us | cpu/trap=  286.44 us (warden   37.23 + stub  249.21) | traps/s=     3622 | patched   0%
cpus=32 idle  compute | spin 5us     | p50=   275.41 us | p99=   400.02 us | mean=   281.48 us | cpu/trap=  280.45 us (warden   37.84 + stub  242.60) | traps/s=     3552 | patched   0%
cpus=32 idle  compute | spin 2us     | p50=   278.29 us | p99=   414.19 us | mean=   284.76 us | cpu/trap=  277.29 us (warden   35.26 + stub  242.02) | traps/s=     3510 | patched   0%
cpus=32 idle  compute | futex        | p50=   276.97 us | p99=   373.48 us | mean=   283.03 us | cpu/trap=  270.82 us (warden   32.19 + stub  238.63) | traps/s=     3532 | patched   0%
cpus=32 idle  compute | adapt 50us   | p50=   272.80 us | p99=   485.05 us | mean=   280.62 us | cpu/trap=  269.20 us (warden   31.09 + stub  238.11) | traps/s=     3562 | patched   0%
cpus=32 idle  compute | adapt 20us   | p50=   272.65 us | p99=   436.40 us | mean=   279.81 us | cpu/trap=  268.74 us (warden   31.25 + stub  237.49) | traps/s=     3572 | patched   0%
cpus=32 idle  compute | adapt 10us   | p50=   273.92 us | p99=   379.95 us | mean=   280.44 us | cpu/trap=  269.42 us (warden   31.29 + stub  238.12) | traps/s=     3565 | patched   0%
cpus=32 idle  compute | adapt 5us    | p50=   275.52 us | p99=   518.56 us | mean=   284.91 us | cpu/trap=  273.26 us (warden   32.03 + stub  241.23) | traps/s=     3510 | patched   0%
cpus=32 idle  burst   | spin 50us    | p50=     1.53 us | p99=  2057.64 us | mean=    34.25 us | cpu/trap=   37.04 us (warden    2.77 + stub   34.27) | traps/s=    29280 | patched   0%
cpus=32 idle  burst   | spin 10us    | p50=     1.57 us | p99=  2066.27 us | mean=    37.05 us | cpu/trap=   39.36 us (warden    3.16 + stub   36.21) | traps/s=    27040 | patched   0%
cpus=32 idle  burst   | spin 5us     | p50=    56.76 us | p99=  2082.53 us | mean=    69.67 us | cpu/trap=   71.29 us (warden   18.65 + stub   52.63) | traps/s=    14400 | patched   0%
cpus=32 idle  burst   | spin 2us     | p50=    61.26 us | p99=  2045.59 us | mean=    90.61 us | cpu/trap=   86.29 us (warden   26.56 + stub   59.73) | traps/s=    11038 | patched   0%
cpus=32 idle  burst   | futex        | p50=    61.76 us | p99=  2069.86 us | mean=    96.29 us | cpu/trap=   87.45 us (warden   27.20 + stub   60.25) | traps/s=    10372 | patched   0%
cpus=32 idle  burst   | adapt 50us   | p50=     1.51 us | p99=  1992.68 us | mean=    33.90 us | cpu/trap=   36.64 us (warden    3.09 + stub   33.55) | traps/s=    29600 | patched   0%
cpus=32 idle  burst   | adapt 20us   | p50=     1.51 us | p99=  1993.35 us | mean=    34.30 us | cpu/trap=   36.58 us (warden    2.87 + stub   33.71) | traps/s=    29128 | patched   0%
cpus=32 idle  burst   | adapt 10us   | p50=    60.06 us | p99=  2012.90 us | mean=    92.75 us | cpu/trap=   84.66 us (warden   25.84 + stub   58.81) | traps/s=    10770 | patched   0%
cpus=32 idle  burst   | adapt 5us    | p50=    58.08 us | p99=  1997.51 us | mean=    89.50 us | cpu/trap=   82.27 us (warden   24.58 + stub   57.69) | traps/s=    11160 | patched   0%
cpus=32 idle  wblock  | spin 50us    | p50=     1.48 us | p99=    36.60 us | mean=     2.44 us | cpu/trap=    5.48 us (warden    2.63 + stub    2.85) | traps/s=    28480 | patched   0%
cpus=32 idle  wblock  | spin 10us    | p50=     1.48 us | p99=    66.40 us | mean=     3.59 us | cpu/trap=    5.98 us (warden    3.05 + stub    2.93) | traps/s=    27680 | patched   0%
cpus=32 idle  wblock  | spin 5us     | p50=     2.00 us | p99=    89.96 us | mean=    27.78 us | cpu/trap=   30.24 us (warden   14.29 + stub   15.95) | traps/s=    16602 | patched   0%
cpus=32 idle  wblock  | spin 2us     | p50=    55.05 us | p99=    97.64 us | mean=    51.20 us | cpu/trap=   50.44 us (warden   23.95 + stub   26.48) | traps/s=    11968 | patched   0%
cpus=32 idle  wblock  | futex        | p50=    59.24 us | p99=   112.62 us | mean=    62.26 us | cpu/trap=   54.63 us (warden   26.28 + stub   28.34) | traps/s=    10498 | patched   0%
cpus=32 idle  wblock  | adapt 50us   | p50=     1.54 us | p99=    37.11 us | mean=     2.61 us | cpu/trap=    5.73 us (warden    2.78 + stub    2.96) | traps/s=    28480 | patched   0%
cpus=32 idle  wblock  | adapt 20us   | p50=     1.53 us | p99=    57.38 us | mean=     3.34 us | cpu/trap=    5.74 us (warden    3.01 + stub    2.73) | traps/s=    27840 | patched   0%
cpus=32 idle  wblock  | adapt 10us   | p50=    56.09 us | p99=    96.38 us | mean=    58.37 us | cpu/trap=   53.26 us (warden   24.70 + stub   28.56) | traps/s=    10965 | patched   0%
cpus=32 idle  wblock  | adapt 5us    | p50=    57.91 us | p99=   115.26 us | mean=    61.20 us | cpu/trap=   54.43 us (warden   26.21 + stub   28.22) | traps/s=    10655 | patched   0%
cpus=32 idle  fault   | spin 50us    | p50=     4.98 us | p99=    21.02 us | mean=     5.73 us | cpu/trap=   17.27 us (warden    5.76 + stub   11.51) | traps/s=   173500 | patched   0%
cpus=32 idle  fault   | spin 10us    | p50=   121.64 us | p99=   210.23 us | mean=   126.43 us | cpu/trap=  154.78 us (warden   71.43 + stub   83.35) | traps/s=     7905 | patched   0%
cpus=32 idle  fault   | spin 5us     | p50=   117.66 us | p99=   221.58 us | mean=   106.88 us | cpu/trap=  110.90 us (warden   48.67 + stub   62.23) | traps/s=     9348 | patched   0%
cpus=32 idle  fault   | spin 2us     | p50=    40.86 us | p99=   191.86 us | mean=    60.48 us | cpu/trap=   65.67 us (warden   25.40 + stub   40.27) | traps/s=    16520 | patched   0%
cpus=32 idle  fault   | futex        | p50=    25.41 us | p99=    75.49 us | mean=    29.34 us | cpu/trap=   29.52 us (warden   10.96 + stub   18.56) | traps/s=    34022 | patched   0%
cpus=32 idle  fault   | adapt 50us   | p50=    14.33 us | p99=   128.68 us | mean=    22.13 us | cpu/trap=   36.03 us (warden   10.16 + stub   25.87) | traps/s=    45090 | patched   0%
cpus=32 idle  fault   | adapt 20us   | p50=    22.63 us | p99=   366.53 us | mean=    51.06 us | cpu/trap=   46.97 us (warden   17.81 + stub   29.16) | traps/s=    19612 | patched   0%
cpus=32 idle  fault   | adapt 10us   | p50=   144.32 us | p99=   321.97 us | mean=   146.09 us | cpu/trap=  120.13 us (warden   52.90 + stub   67.23) | traps/s=     6840 | patched   0%
cpus=32 idle  fault   | adapt 5us    | p50=   128.52 us | p99=   210.90 us | mean=   135.09 us | cpu/trap=  118.21 us (warden   52.36 + stub   65.85) | traps/s=     7398 | patched   0%
cpus=32 idle  mm      | spin 50us    | p50=     1.95 us | p99=     4.05 us | mean=     2.05 us | cpu/trap=    4.13 us (warden    2.06 + stub    2.07) | traps/s=   481188 | patched   0%
cpus=32 idle  mm      | spin 10us    | p50=     1.96 us | p99=     5.20 us | mean=     2.25 us | cpu/trap=    4.37 us (warden    2.14 + stub    2.22) | traps/s=   439615 | patched   0%
cpus=32 idle  mm      | spin 5us     | p50=     2.54 us | p99=   103.42 us | mean=    23.65 us | cpu/trap=   25.45 us (warden   11.84 + stub   13.61) | traps/s=    42172 | patched   0%
cpus=32 idle  mm      | spin 2us     | p50=    71.26 us | p99=   119.72 us | mean=    71.36 us | cpu/trap=   67.21 us (warden   31.04 + stub   36.17) | traps/s=    13992 | patched   0%
cpus=32 idle  mm      | futex        | p50=     9.77 us | p99=    88.74 us | mean=    16.41 us | cpu/trap=   15.00 us (warden    6.53 + stub    8.47) | traps/s=    60758 | patched   0%
cpus=32 idle  mm      | adapt 50us   | p50=     2.79 us | p99=    20.27 us | mean=     4.69 us | cpu/trap=    7.13 us (warden    3.50 + stub    3.64) | traps/s=   211670 | patched   0%
cpus=32 idle  mm      | adapt 20us   | p50=     9.27 us | p99=    96.54 us | mean=    15.01 us | cpu/trap=   14.38 us (warden    6.70 + stub    7.68) | traps/s=    66405 | patched   0%
cpus=32 idle  mm      | adapt 10us   | p50=     9.78 us | p99=    87.77 us | mean=    13.68 us | cpu/trap=   12.69 us (warden    5.49 + stub    7.21) | traps/s=    72848 | patched   0%
cpus=32 idle  mm      | adapt 5us    | p50=     9.75 us | p99=    90.14 us | mean=    15.16 us | cpu/trap=   13.55 us (warden    6.14 + stub    7.42) | traps/s=    65718 | patched   0%
cpus=32 split tight   | spin 50us    | p50=     2.10 us | p99=     5.48 us | mean=     3.01 us | cpu/trap=    5.03 us (warden    2.52 + stub    2.52) | traps/s=   328790 | patched   0%
cpus=32 split tight   | spin 10us    | p50=     1.99 us | p99=    28.93 us | mean=     3.83 us | cpu/trap=    5.48 us (warden    2.73 + stub    2.75) | traps/s=   263398 | patched   0%
cpus=32 split tight   | spin 5us     | p50=     2.09 us | p99=    75.05 us | mean=     6.21 us | cpu/trap=    6.59 us (warden    3.28 + stub    3.32) | traps/s=   160098 | patched   0%
cpus=32 split tight   | spin 2us     | p50=    43.16 us | p99=   149.93 us | mean=    47.79 us | cpu/trap=   43.34 us (warden   21.05 + stub   22.28) | traps/s=    20885 | patched   0%
cpus=32 split tight   | futex        | p50=    28.79 us | p99=   155.30 us | mean=    50.77 us | cpu/trap=   45.56 us (warden   22.87 + stub   22.69) | traps/s=    19665 | patched   0%
cpus=32 split tight   | adapt 50us   | p50=     2.08 us | p99=     5.71 us | mean=     2.81 us | cpu/trap=    4.96 us (warden    2.48 + stub    2.47) | traps/s=   352052 | patched   0%
cpus=32 split tight   | adapt 20us   | p50=     2.05 us | p99=    21.09 us | mean=     3.87 us | cpu/trap=    5.30 us (warden    2.67 + stub    2.63) | traps/s=   255822 | patched   0%
cpus=32 split tight   | adapt 10us   | p50=     2.34 us | p99=    95.54 us | mean=    11.36 us | cpu/trap=   11.31 us (warden    5.37 + stub    5.95) | traps/s=    87690 | patched   0%
cpus=32 split tight   | adapt 5us    | p50=    56.91 us | p99=   171.71 us | mean=    67.09 us | cpu/trap=   54.44 us (warden   32.90 + stub   21.54) | traps/s=    14880 | patched   0%
cpus=32 split burst   | spin 50us    | p50=     2.09 us | p99=  2305.27 us | mean=    41.90 us | cpu/trap=   44.19 us (warden    3.50 + stub   40.69) | traps/s=    23845 | patched   0%
cpus=32 split burst   | spin 10us    | p50=     1.88 us | p99=  2188.36 us | mean=    42.77 us | cpu/trap=   42.47 us (warden    3.62 + stub   38.86) | traps/s=    23360 | patched   0%
cpus=32 split burst   | spin 5us     | p50=     2.67 us | p99=  2166.00 us | mean=    70.57 us | cpu/trap=   67.53 us (warden   16.15 + stub   51.38) | traps/s=    14158 | patched   0%
cpus=32 split burst   | spin 2us     | p50=    61.47 us | p99=  2096.39 us | mean=    93.93 us | cpu/trap=   86.59 us (warden   26.68 + stub   59.91) | traps/s=    10672 | patched   0%
cpus=32 split burst   | futex        | p50=    55.13 us | p99=  2216.80 us | mean=   102.60 us | cpu/trap=   92.63 us (warden   34.25 + stub   58.37) | traps/s=     9735 | patched   0%
cpus=32 split burst   | adapt 50us   | p50=     1.99 us | p99=  2274.53 us | mean=    44.59 us | cpu/trap=   43.11 us (warden    3.90 + stub   39.21) | traps/s=    22720 | patched   0%
cpus=32 split burst   | adapt 20us   | p50=     1.78 us | p99=  2082.38 us | mean=    42.65 us | cpu/trap=   42.64 us (warden    4.72 + stub   37.92) | traps/s=    23422 | patched   0%
cpus=32 split burst   | adapt 10us   | p50=    62.63 us | p99=  2133.11 us | mean=   101.41 us | cpu/trap=   91.45 us (warden   28.51 + stub   62.93) | traps/s=     9850 | patched   0%
cpus=32 split burst   | adapt 5us    | p50=    51.41 us | p99=  2538.12 us | mean=   111.56 us | cpu/trap=   92.27 us (warden   32.47 + stub   59.80) | traps/s=     8955 | patched   0%
cpus=32 split mm      | spin 50us    | p50=     2.35 us | p99=     7.26 us | mean=     2.60 us | cpu/trap=    5.18 us (warden    2.60 + stub    2.58) | traps/s=   380022 | patched   0%
cpus=32 split mm      | spin 10us    | p50=     2.33 us | p99=    12.93 us | mean=     3.15 us | cpu/trap=    5.57 us (warden    2.75 + stub    2.82) | traps/s=   314418 | patched   0%
cpus=32 split mm      | spin 5us     | p50=     2.71 us | p99=    31.36 us | mean=     6.36 us | cpu/trap=    6.81 us (warden    3.33 + stub    3.48) | traps/s=   157405 | patched   0%
cpus=32 split mm      | spin 2us     | p50=    41.85 us | p99=   149.60 us | mean=    53.90 us | cpu/trap=   48.92 us (warden   24.68 + stub   24.24) | traps/s=    18522 | patched   0%
cpus=32 split mm      | futex        | p50=    17.11 us | p99=    68.63 us | mean=    27.27 us | cpu/trap=   30.21 us (warden   13.86 + stub   16.36) | traps/s=    36708 | patched   0%
cpus=32 split mm      | adapt 50us   | p50=     2.83 us | p99=    10.83 us | mean=     4.60 us | cpu/trap=    6.39 us (warden    3.20 + stub    3.19) | traps/s=   215845 | patched   0%
cpus=32 split mm      | adapt 20us   | p50=     2.65 us | p99=    18.80 us | mean=     4.37 us | cpu/trap=    6.34 us (warden    3.13 + stub    3.21) | traps/s=   227982 | patched   0%
cpus=32 split mm      | adapt 10us   | p50=     2.88 us | p99=    66.40 us | mean=     6.94 us | cpu/trap=    9.26 us (warden    4.78 + stub    4.48) | traps/s=   143322 | patched   0%
cpus=32 split mm      | adapt 5us    | p50=    27.31 us | p99=   116.32 us | mean=    40.61 us | cpu/trap=   44.70 us (warden   24.81 + stub   19.89) | traps/s=    24570 | patched   0%
cpus=32 burn  tight   | spin 50us    | p50=   111.87 us | p99= 16099.78 us | mean=   598.45 us | cpu/trap=   79.56 us (warden   41.05 + stub   38.51) | traps/s=     1738 | patched   0%
cpus=32 burn  tight   | spin 10us    | p50=    24.17 us | p99=  3087.37 us | mean=   117.68 us | cpu/trap=   28.08 us (warden   13.62 + stub   14.45) | traps/s=     8910 | patched   0%
cpus=32 burn  tight   | spin 5us     | p50=    15.39 us | p99=   102.75 us | mean=    43.33 us | cpu/trap=   18.95 us (warden    9.19 + stub    9.76) | traps/s=    23045 | patched   0%
cpus=32 burn  tight   | spin 2us     | p50=    13.84 us | p99=   442.22 us | mean=    56.02 us | cpu/trap=   15.40 us (warden    7.07 + stub    8.33) | traps/s=    17870 | patched   0%
cpus=32 burn  tight   | futex        | p50=     9.14 us | p99=    32.02 us | mean=    23.07 us | cpu/trap=   10.57 us (warden    4.42 + stub    6.14) | traps/s=    43672 | patched   0%
cpus=32 burn  tight   | adapt 50us   | p50=     8.52 us | p99=    27.48 us | mean=    14.70 us | cpu/trap=    9.38 us (warden    4.21 + stub    5.17) | traps/s=    80852 | patched   0%
cpus=32 burn  tight   | adapt 20us   | p50=     8.23 us | p99=    30.57 us | mean=    11.73 us | cpu/trap=    9.21 us (warden    4.13 + stub    5.08) | traps/s=    85035 | patched   0%
cpus=32 burn  tight   | adapt 10us   | p50=     9.98 us | p99=    45.74 us | mean=    38.98 us | cpu/trap=   12.43 us (warden    5.83 + stub    6.60) | traps/s=    25620 | patched   0%
cpus=32 burn  tight   | adapt 5us    | p50=     9.06 us | p99=    31.45 us | mean=    20.77 us | cpu/trap=   10.61 us (warden    4.39 + stub    6.22) | traps/s=    47962 | patched   0%
cpus=32 burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    18.24 us | cpu/trap=    6.23 us (children rusage minus a noop run)
cpus=32 pack  tight   | spin 50us    | p50=     2.56 us | p99=  3093.89 us | mean=   170.22 us | cpu/trap=   30.75 us (warden   15.25 + stub   15.50) | traps/s=   378540 | patched   0%
cpus=32 pack  tight   | spin 10us    | p50=    20.34 us | p99=   612.44 us | mean=    77.12 us | cpu/trap=   20.13 us (warden    9.76 + stub   10.36) | traps/s=   830112 | patched   0%
cpus=32 pack  tight   | spin 5us     | p50=    46.13 us | p99=   566.91 us | mean=    86.76 us | cpu/trap=   21.91 us (warden   10.31 + stub   11.61) | traps/s=   738018 | patched   0%
cpus=32 pack  tight   | spin 2us     | p50=    24.46 us | p99=   400.88 us | mean=    70.60 us | cpu/trap=   15.91 us (warden    7.39 + stub    8.52) | traps/s=   906788 | patched   0%
cpus=32 pack  tight   | futex        | p50=     9.60 us | p99=   206.90 us | mean=    35.53 us | cpu/trap=   11.05 us (warden    4.90 + stub    6.15) | traps/s=  1799832 | patched   0%
cpus=32 pack  tight   | adapt 50us   | p50=    11.00 us | p99=   208.55 us | mean=    32.06 us | cpu/trap=   11.68 us (warden    5.13 + stub    6.55) | traps/s=  1994345 | patched   0%
cpus=32 pack  tight   | adapt 20us   | p50=    17.81 us | p99=   169.21 us | mean=    35.28 us | cpu/trap=   11.79 us (warden    5.16 + stub    6.64) | traps/s=  1812410 | patched   0%
cpus=32 pack  tight   | adapt 10us   | p50=    15.87 us | p99=   167.24 us | mean=    34.39 us | cpu/trap=   11.65 us (warden    5.08 + stub    6.56) | traps/s=  1858778 | patched   0%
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
cpus=1  idle  tight   | spin 5us     | p50=    18.60 us | p99=    41.44 us | mean=    17.74 us | cpu/trap=   17.54 us (warden    8.81 + stub    8.73) | traps/s=    56210 | patched 100%
cpus=1  idle  tight   | spin 2us     | p50=    10.20 us | p99=    25.77 us | mean=    10.81 us | cpu/trap=   10.79 us (warden    5.44 + stub    5.36) | traps/s=    92022 | patched 100%
cpus=1  idle  tight   | futex        | p50=     5.92 us | p99=    15.46 us | mean=     6.65 us | cpu/trap=    6.63 us (warden    3.38 + stub    3.25) | traps/s=   149250 | patched 100%
cpus=1  idle  tight   | adapt 50us   | p50=     6.01 us | p99=    16.04 us | mean=     6.46 us | cpu/trap=    6.48 us (warden    3.28 + stub    3.20) | traps/s=   153820 | patched 100%
cpus=1  idle  tight   | adapt 20us   | p50=     6.07 us | p99=    14.34 us | mean=     6.48 us | cpu/trap=    6.53 us (warden    3.30 + stub    3.23) | traps/s=   153212 | patched 100%
cpus=1  idle  tight   | adapt 10us   | p50=     6.15 us | p99=    15.86 us | mean=     6.61 us | cpu/trap=    6.64 us (warden    3.36 + stub    3.28) | traps/s=   150175 | patched 100%
cpus=1  idle  tight   | adapt 5us    | p50=     6.15 us | p99=    14.49 us | mean=     6.58 us | cpu/trap=    6.61 us (warden    3.34 + stub    3.27) | traps/s=   150908 | patched 100%
cpus=1  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    10.21 us | cpu/trap=   10.66 us (children rusage minus a noop run)
cpus=1  idle  compute | spin 50us    | p50=   293.80 us | p99=   446.21 us | mean=   303.47 us | cpu/trap=  301.75 us (warden   58.08 + stub  243.67) | traps/s=     3295 | patched  99%
cpus=1  idle  compute | spin 10us    | p50=   241.59 us | p99=   389.79 us | mean=   248.36 us | cpu/trap=  246.90 us (warden   17.48 + stub  229.42) | traps/s=     4028 | patched  99%
cpus=1  idle  compute | spin 5us     | p50=   226.61 us | p99=   379.74 us | mean=   238.69 us | cpu/trap=  238.72 us (warden   11.58 + stub  227.14) | traps/s=     4190 | patched  99%
cpus=1  idle  compute | spin 2us     | p50=   247.25 us | p99=   570.91 us | mean=   268.09 us | cpu/trap=  261.77 us (warden   10.99 + stub  250.77) | traps/s=     3730 | patched  99%
cpus=1  idle  compute | futex        | p50=   258.48 us | p99=   442.15 us | mean=   280.14 us | cpu/trap=  273.69 us (warden    9.55 + stub  264.13) | traps/s=     3572 | patched  99%
cpus=1  idle  compute | adapt 50us   | p50=   263.23 us | p99=   498.28 us | mean=   298.10 us | cpu/trap=  277.19 us (warden   10.15 + stub  267.05) | traps/s=     3355 | patched  99%
cpus=1  idle  compute | adapt 20us   | p50=   267.96 us | p99=  2141.84 us | mean=   349.34 us | cpu/trap=  311.41 us (warden   10.66 + stub  300.76) | traps/s=     2862 | patched  99%
cpus=1  idle  compute | adapt 10us   | p50=   260.24 us | p99=   646.92 us | mean=   306.26 us | cpu/trap=  274.60 us (warden    9.85 + stub  264.75) | traps/s=     3265 | patched  99%
cpus=1  idle  compute | adapt 5us    | p50=   256.55 us | p99=   808.65 us | mean=   283.84 us | cpu/trap=  266.58 us (warden    9.13 + stub  257.45) | traps/s=     3522 | patched  99%
cpus=1  idle  burst   | spin 50us    | p50=   110.08 us | p99=  2623.09 us | mean=   144.08 us | cpu/trap=  136.61 us (warden   53.30 + stub   83.31) | traps/s=     6938 | patched  99%
cpus=1  idle  burst   | spin 10us    | p50=    18.32 us | p99=  2572.57 us | mean=    65.92 us | cpu/trap=   64.05 us (warden   15.28 + stub   48.77) | traps/s=    15200 | patched 100%
cpus=1  idle  burst   | spin 5us     | p50=    12.45 us | p99=  2261.74 us | mean=    51.28 us | cpu/trap=   50.01 us (warden    9.52 + stub   40.49) | traps/s=    19520 | patched 100%
cpus=1  idle  burst   | spin 2us     | p50=     8.32 us | p99=  2192.78 us | mean=    46.06 us | cpu/trap=   45.71 us (warden    6.20 + stub   39.51) | traps/s=    21760 | patched 100%
cpus=1  idle  burst   | futex        | p50=     6.99 us | p99=  2292.49 us | mean=    44.92 us | cpu/trap=   44.14 us (warden    4.08 + stub   40.06) | traps/s=    22322 | patched 100%
cpus=1  idle  burst   | adapt 50us   | p50=     5.68 us | p99=  2013.44 us | mean=    38.47 us | cpu/trap=   38.51 us (warden    3.65 + stub   34.86) | traps/s=    26080 | patched 100%
cpus=1  idle  burst   | adapt 20us   | p50=     5.95 us | p99=  2023.37 us | mean=    42.39 us | cpu/trap=   42.38 us (warden    3.98 + stub   38.40) | traps/s=    23680 | patched 100%
cpus=1  idle  burst   | adapt 10us   | p50=     7.47 us | p99=  2541.81 us | mean=    49.72 us | cpu/trap=   48.38 us (warden    4.49 + stub   43.90) | traps/s=    20160 | patched 100%
cpus=1  idle  burst   | adapt 5us    | p50=     7.54 us | p99=  2481.17 us | mean=    50.28 us | cpu/trap=   47.93 us (warden    4.75 + stub   43.18) | traps/s=    20000 | patched 100%
cpus=1  idle  wblock  | spin 50us    | p50=   110.67 us | p99=   176.85 us | mean=   119.74 us | cpu/trap=  108.52 us (warden   54.29 + stub   54.23) | traps/s=     6570 | patched  99%
cpus=1  idle  wblock  | spin 10us    | p50=    29.32 us | p99=    89.76 us | mean=    32.34 us | cpu/trap=   28.58 us (warden   14.52 + stub   14.07) | traps/s=    14818 | patched 100%
cpus=1  idle  wblock  | spin 5us     | p50=    18.57 us | p99=   129.14 us | mean=    24.76 us | cpu/trap=   18.70 us (warden    9.60 + stub    9.10) | traps/s=    16938 | patched 100%
cpus=1  idle  wblock  | spin 2us     | p50=    10.43 us | p99=   131.60 us | mean=    16.60 us | cpu/trap=   12.24 us (warden    6.28 + stub    5.96) | traps/s=    19520 | patched 100%
cpus=1  idle  wblock  | futex        | p50=     6.48 us | p99=    39.66 us | mean=     8.88 us | cpu/trap=    8.04 us (warden    4.30 + stub    3.74) | traps/s=    23632 | patched 100%
cpus=1  idle  wblock  | adapt 50us   | p50=     6.39 us | p99=    26.35 us | mean=     7.79 us | cpu/trap=    7.70 us (warden    4.10 + stub    3.60) | traps/s=    24558 | patched 100%
cpus=1  idle  wblock  | adapt 20us   | p50=     6.22 us | p99=   106.87 us | mean=     9.96 us | cpu/trap=    7.53 us (warden    4.04 + stub    3.50) | traps/s=    23200 | patched 100%
cpus=1  idle  wblock  | adapt 10us   | p50=     4.86 us | p99=    24.88 us | mean=     6.05 us | cpu/trap=    6.04 us (warden    3.20 + stub    2.84) | traps/s=    25760 | patched 100%
cpus=1  idle  wblock  | adapt 5us    | p50=     4.89 us | p99=    26.58 us | mean=     6.44 us | cpu/trap=    5.93 us (warden    3.15 + stub    2.78) | traps/s=    24372 | patched 100%
cpus=1  idle  fault   | spin 50us    | p50=   237.31 us | p99=   279.32 us | mean=   238.06 us | cpu/trap=  238.13 us (warden  114.33 + stub  123.79) | traps/s=     4200 | patched  45%
cpus=1  idle  fault   | spin 10us    | p50=    68.24 us | p99=   105.16 us | mean=    69.81 us | cpu/trap=   69.81 us (warden   31.19 + stub   38.62) | traps/s=    14315 | patched  84%
cpus=1  idle  fault   | spin 5us     | p50=    36.68 us | p99=    73.68 us | mean=    39.24 us | cpu/trap=   39.26 us (warden   15.49 + stub   23.78) | traps/s=    25455 | patched  91%
cpus=1  idle  fault   | spin 2us     | p50=    32.38 us | p99=    70.75 us | mean=    34.43 us | cpu/trap=   34.48 us (warden   13.77 + stub   20.72) | traps/s=    29002 | patched  92%
cpus=1  idle  fault   | futex        | p50=    28.50 us | p99=    80.95 us | mean=    33.74 us | cpu/trap=   30.32 us (warden   11.97 + stub   18.36) | traps/s=    29590 | patched  92%
cpus=1  idle  fault   | adapt 50us   | p50=    25.17 us | p99=    66.00 us | mean=    27.49 us | cpu/trap=   27.53 us (warden   10.90 + stub   16.64) | traps/s=    36315 | patched  94%
cpus=1  idle  fault   | adapt 20us   | p50=    23.13 us | p99=    51.16 us | mean=    23.87 us | cpu/trap=   23.91 us (warden    9.56 + stub   14.35) | traps/s=    41832 | patched  94%
cpus=1  idle  fault   | adapt 10us   | p50=    23.40 us | p99=    53.94 us | mean=    25.14 us | cpu/trap=   25.16 us (warden    9.96 + stub   15.20) | traps/s=    39715 | patched  94%
cpus=1  idle  fault   | adapt 5us    | p50=    22.84 us | p99=    55.00 us | mean=    23.42 us | cpu/trap=   23.33 us (warden    9.30 + stub   14.03) | traps/s=    42640 | patched  95%
cpus=1  idle  mm      | spin 50us    | p50=   111.97 us | p99=   137.13 us | mean=   110.27 us | cpu/trap=  110.30 us (warden   55.10 + stub   55.20) | traps/s=     9065 | patched   0%
cpus=1  idle  mm      | spin 10us    | p50=    29.45 us | p99=    49.61 us | mean=    27.91 us | cpu/trap=   27.90 us (warden   13.81 + stub   14.09) | traps/s=    35780 | patched   0%
cpus=1  idle  mm      | spin 5us     | p50=    18.36 us | p99=    37.30 us | mean=    18.20 us | cpu/trap=   18.24 us (warden    8.85 + stub    9.39) | traps/s=    54828 | patched   0%
cpus=1  idle  mm      | spin 2us     | p50=    11.67 us | p99=    26.58 us | mean=    12.04 us | cpu/trap=   12.07 us (warden    5.69 + stub    6.38) | traps/s=    82798 | patched   0%
cpus=1  idle  mm      | futex        | p50=     8.29 us | p99=    23.00 us | mean=     9.04 us | cpu/trap=    9.03 us (warden    3.95 + stub    5.08) | traps/s=   110232 | patched   0%
cpus=1  idle  mm      | adapt 50us   | p50=     9.77 us | p99=    36.16 us | mean=    11.52 us | cpu/trap=   11.43 us (warden    4.96 + stub    6.47) | traps/s=    86420 | patched   0%
cpus=1  idle  mm      | adapt 20us   | p50=     9.33 us | p99=    26.02 us | mean=    10.16 us | cpu/trap=   10.20 us (warden    4.44 + stub    5.76) | traps/s=    98022 | patched   0%
cpus=1  idle  mm      | adapt 10us   | p50=     9.99 us | p99=    34.80 us | mean=    11.75 us | cpu/trap=   11.19 us (warden    4.89 + stub    6.30) | traps/s=    84758 | patched   0%
cpus=1  idle  mm      | adapt 5us    | p50=    10.21 us | p99=    32.58 us | mean=    11.51 us | cpu/trap=   11.40 us (warden    4.98 + stub    6.42) | traps/s=    86502 | patched   0%
cpus=1  burn  tight   | spin 50us    | p50=   113.88 us | p99=  6089.74 us | mean=   292.54 us | cpu/trap=  114.74 us (warden   56.40 + stub   58.34) | traps/s=     3418 | patched  99%
cpus=1  burn  tight   | spin 10us    | p50=    32.26 us | p99=  3434.53 us | mean=    93.04 us | cpu/trap=   33.48 us (warden   17.21 + stub   16.27) | traps/s=    10845 | patched 100%
cpus=1  burn  tight   | spin 5us     | p50=    21.98 us | p99=   173.05 us | mean=    64.52 us | cpu/trap=   22.80 us (warden   12.03 + stub   10.77) | traps/s=    15622 | patched 100%
cpus=1  burn  tight   | spin 2us     | p50=    16.46 us | p99=  1042.79 us | mean=    46.89 us | cpu/trap=   16.88 us (warden    8.88 + stub    8.00) | traps/s=    21315 | patched 100%
cpus=1  burn  tight   | futex        | p50=    11.07 us | p99=   161.73 us | mean=    35.46 us | cpu/trap=   12.17 us (warden    6.41 + stub    5.77) | traps/s=    28638 | patched 100%
cpus=1  burn  tight   | adapt 50us   | p50=    11.72 us | p99=    74.24 us | mean=    36.97 us | cpu/trap=   13.24 us (warden    6.92 + stub    6.32) | traps/s=    27008 | patched 100%
cpus=1  burn  tight   | adapt 20us   | p50=    11.43 us | p99=    54.11 us | mean=    34.58 us | cpu/trap=   12.13 us (warden    6.51 + stub    5.62) | traps/s=    28880 | patched 100%
cpus=1  burn  tight   | adapt 10us   | p50=    11.64 us | p99=    45.24 us | mean=    36.49 us | cpu/trap=   12.99 us (warden    6.87 + stub    6.12) | traps/s=    27365 | patched 100%
cpus=1  burn  tight   | adapt 5us    | p50=    11.18 us | p99=    51.49 us | mean=    33.16 us | cpu/trap=   11.76 us (warden    6.24 + stub    5.52) | traps/s=    30250 | patched 100%
cpus=1  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    57.03 us | cpu/trap=   16.60 us (children rusage minus a noop run)
cpus=1  pack  tight   | spin 50us    | p50=   226.40 us | p99=   389.74 us | mean=   231.87 us | cpu/trap=  115.03 us (warden   57.90 + stub   57.14) | traps/s=     8625 | patched  99%
cpus=1  pack  tight   | spin 10us    | p50=    58.47 us | p99=   125.66 us | mean=    61.51 us | cpu/trap=   30.71 us (warden   15.62 + stub   15.09) | traps/s=    32470 | patched 100%
cpus=1  pack  tight   | spin 5us     | p50=    35.89 us | p99=    82.61 us | mean=    38.63 us | cpu/trap=   19.28 us (warden    9.80 + stub    9.48) | traps/s=    51730 | patched 100%
cpus=1  pack  tight   | spin 2us     | p50=    23.89 us | p99=    55.25 us | mean=    25.24 us | cpu/trap=   12.64 us (warden    6.50 + stub    6.14) | traps/s=    79130 | patched 100%
cpus=1  pack  tight   | futex        | p50=    16.28 us | p99=    48.80 us | mean=    17.50 us | cpu/trap=    8.73 us (warden    4.59 + stub    4.14) | traps/s=   113970 | patched 100%
cpus=1  pack  tight   | adapt 50us   | p50=    14.47 us | p99=    43.77 us | mean=    15.48 us | cpu/trap=    7.70 us (warden    4.08 + stub    3.62) | traps/s=   128885 | patched 100%
cpus=1  pack  tight   | adapt 20us   | p50=    15.98 us | p99=    49.47 us | mean=    17.58 us | cpu/trap=    8.80 us (warden    4.64 + stub    4.17) | traps/s=   113532 | patched 100%
cpus=1  pack  tight   | adapt 10us   | p50=    17.28 us | p99=    49.62 us | mean=    18.38 us | cpu/trap=    9.21 us (warden    4.86 + stub    4.34) | traps/s=   108568 | patched 100%
cpus=1  pack  tight   | adapt 5us    | p50=    16.19 us | p99=    45.55 us | mean=    17.26 us | cpu/trap=    8.64 us (warden    4.58 + stub    4.06) | traps/s=   115590 | patched 100%
cpus=1  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    25.26 us | cpu/trap=   12.88 us (children rusage minus a noop run)
cpus=1  done | loadavg 46.05 46.82 72.78
--- 2 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] ---
cpus=2  idle  tight   | spin 50us    | p50=     0.30 us | p99=     1.23 us | mean=     0.46 us | cpu/trap=    0.97 us (warden    0.49 + stub    0.48) | traps/s=  2049280 | patched 100%
cpus=2  idle  tight   | spin 10us    | p50=     0.29 us | p99=     1.17 us | mean=     0.47 us | cpu/trap=    0.94 us (warden    0.47 + stub    0.47) | traps/s=  1993905 | patched 100%
cpus=2  idle  tight   | spin 5us     | p50=     0.34 us | p99=    39.33 us | mean=     5.47 us | cpu/trap=    5.77 us (warden    2.91 + stub    2.87) | traps/s=   181482 | patched 100%
cpus=2  idle  tight   | spin 2us     | p50=    10.05 us | p99=    73.16 us | mean=    12.02 us | cpu/trap=   11.32 us (warden    5.73 + stub    5.59) | traps/s=    82725 | patched 100%
cpus=2  idle  tight   | futex        | p50=     6.14 us | p99=    47.11 us | mean=     7.86 us | cpu/trap=    7.46 us (warden    3.76 + stub    3.70) | traps/s=   126508 | patched 100%
cpus=2  idle  tight   | adapt 50us   | p50=     5.56 us | p99=    34.53 us | mean=     5.24 us | cpu/trap=    5.20 us (warden    2.66 + stub    2.54) | traps/s=   190405 | patched 100%
cpus=2  idle  tight   | adapt 20us   | p50=     0.39 us | p99=    65.97 us | mean=     2.75 us | cpu/trap=    2.91 us (warden    1.48 + stub    1.43) | traps/s=   359328 | patched 100%
cpus=2  idle  tight   | adapt 10us   | p50=     5.57 us | p99=    99.13 us | mean=    25.20 us | cpu/trap=   20.27 us (warden   10.43 + stub    9.85) | traps/s=    39582 | patched 100%
cpus=2  idle  tight   | adapt 5us    | p50=     5.83 us | p99=   104.28 us | mean=    22.41 us | cpu/trap=   18.40 us (warden    9.57 + stub    8.84) | traps/s=    44520 | patched 100%
cpus=2  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     3.76 us | cpu/trap=    7.39 us (children rusage minus a noop run)
cpus=2  idle  compute | spin 50us    | p50=   268.43 us | p99=   445.81 us | mean=   278.53 us | cpu/trap=  329.80 us (warden   63.26 + stub  266.54) | traps/s=     3590 | patched  99%
cpus=2  idle  compute | spin 10us    | p50=   267.22 us | p99=   693.12 us | mean=   288.15 us | cpu/trap=  282.86 us (warden   24.89 + stub  257.98) | traps/s=     3470 | patched  99%
cpus=2  idle  compute | spin 5us     | p50=   292.36 us | p99=   537.01 us | mean=   299.58 us | cpu/trap=  290.73 us (warden   34.74 + stub  256.00) | traps/s=     3338 | patched  99%
cpus=2  idle  compute | spin 2us     | p50=   281.06 us | p99=   400.12 us | mean=   282.31 us | cpu/trap=  272.62 us (warden   29.97 + stub  242.65) | traps/s=     3542 | patched  99%
cpus=2  idle  compute | futex        | p50=   285.52 us | p99=   485.15 us | mean=   288.69 us | cpu/trap=  276.92 us (warden   23.82 + stub  253.10) | traps/s=     3462 | patched  99%
cpus=2  idle  compute | adapt 50us   | p50=   282.38 us | p99=   441.10 us | mean=   282.81 us | cpu/trap=  273.13 us (warden   26.42 + stub  246.71) | traps/s=     3535 | patched  99%
cpus=2  idle  compute | adapt 20us   | p50=   273.79 us | p99=   431.00 us | mean=   279.27 us | cpu/trap=  268.23 us (warden   27.19 + stub  241.04) | traps/s=     3580 | patched  99%
cpus=2  idle  compute | adapt 10us   | p50=   266.81 us | p99=   687.22 us | mean=   293.27 us | cpu/trap=  277.08 us (warden   10.00 + stub  267.08) | traps/s=     3410 | patched  99%
cpus=2  idle  compute | adapt 5us    | p50=   268.25 us | p99=   415.78 us | mean=   271.26 us | cpu/trap=  265.52 us (warden   16.88 + stub  248.64) | traps/s=     3688 | patched  99%
cpus=2  idle  burst   | spin 50us    | p50=     0.57 us | p99=  2185.74 us | mean=    38.21 us | cpu/trap=   39.35 us (warden    2.75 + stub   36.60) | traps/s=    26240 | patched 100%
cpus=2  idle  burst   | spin 10us    | p50=     0.55 us | p99=  2162.69 us | mean=    36.85 us | cpu/trap=   37.74 us (warden    2.15 + stub   35.60) | traps/s=    27200 | patched 100%
cpus=2  idle  burst   | spin 5us     | p50=     0.34 us | p99=  2065.75 us | mean=    47.39 us | cpu/trap=   47.30 us (warden    7.94 + stub   39.36) | traps/s=    21078 | patched 100%
cpus=2  idle  burst   | spin 2us     | p50=    57.05 us | p99=  2055.19 us | mean=    74.83 us | cpu/trap=   70.89 us (warden   20.33 + stub   50.56) | traps/s=    13348 | patched 100%
cpus=2  idle  burst   | futex        | p50=    62.56 us | p99=  2066.33 us | mean=    94.53 us | cpu/trap=   84.40 us (warden   27.36 + stub   57.05) | traps/s=    10565 | patched 100%
cpus=2  idle  burst   | adapt 50us   | p50=     0.58 us | p99=  2044.71 us | mean=    33.63 us | cpu/trap=   35.31 us (warden    1.97 + stub   33.33) | traps/s=    29760 | patched 100%
cpus=2  idle  burst   | adapt 20us   | p50=     0.73 us | p99=  2083.66 us | mean=    43.37 us | cpu/trap=   41.97 us (warden    4.78 + stub   37.19) | traps/s=    23035 | patched 100%
cpus=2  idle  burst   | adapt 10us   | p50=    61.83 us | p99=  2105.98 us | mean=    86.70 us | cpu/trap=   77.59 us (warden   23.47 + stub   54.13) | traps/s=    11520 | patched 100%
cpus=2  idle  burst   | adapt 5us    | p50=    65.42 us | p99=  2108.61 us | mean=    93.14 us | cpu/trap=   82.82 us (warden   25.89 + stub   56.94) | traps/s=    10725 | patched 100%
cpus=2  idle  wblock  | spin 50us    | p50=     0.60 us | p99=   117.23 us | mean=    13.70 us | cpu/trap=   15.16 us (warden    7.45 + stub    7.71) | traps/s=    21440 | patched 100%
cpus=2  idle  wblock  | spin 10us    | p50=     0.73 us | p99=    75.34 us | mean=     8.33 us | cpu/trap=    9.05 us (warden    4.67 + stub    4.38) | traps/s=    24320 | patched 100%
cpus=2  idle  wblock  | spin 5us     | p50=     0.52 us | p99=    81.85 us | mean=    10.34 us | cpu/trap=   10.57 us (warden    5.55 + stub    5.02) | traps/s=    23040 | patched 100%
cpus=2  idle  wblock  | spin 2us     | p50=    45.87 us | p99=   103.20 us | mean=    37.58 us | cpu/trap=   33.49 us (warden   17.35 + stub   16.14) | traps/s=    14162 | patched 100%
cpus=2  idle  wblock  | futex        | p50=    53.15 us | p99=   132.42 us | mean=    38.56 us | cpu/trap=   32.08 us (warden   16.87 + stub   15.20) | traps/s=    14052 | patched 100%
cpus=2  idle  wblock  | adapt 50us   | p50=     0.30 us | p99=    66.27 us | mean=     2.80 us | cpu/trap=    4.07 us (warden    2.08 + stub    1.99) | traps/s=    28170 | patched 100%
cpus=2  idle  wblock  | adapt 20us   | p50=     0.96 us | p99=    84.24 us | mean=     8.29 us | cpu/trap=    7.37 us (warden    3.93 + stub    3.44) | traps/s=    24350 | patched 100%
cpus=2  idle  wblock  | adapt 10us   | p50=     6.45 us | p99=   144.36 us | mean=    32.43 us | cpu/trap=   26.05 us (warden   13.55 + stub   12.50) | traps/s=    15360 | patched 100%
cpus=2  idle  wblock  | adapt 5us    | p50=    54.20 us | p99=   112.10 us | mean=    41.00 us | cpu/trap=   34.67 us (warden   17.89 + stub   16.78) | traps/s=    13600 | patched 100%
cpus=2  idle  fault   | spin 50us    | p50=   112.55 us | p99=   219.63 us | mean=   127.39 us | cpu/trap=  198.75 us (warden   68.84 + stub  129.90) | traps/s=     7845 | patched  70%
cpus=2  idle  fault   | spin 10us    | p50=   113.35 us | p99=   192.44 us | mean=   110.68 us | cpu/trap=  140.34 us (warden   60.46 + stub   79.88) | traps/s=     9028 | patched  74%
cpus=2  idle  fault   | spin 5us     | p50=   152.81 us | p99=   251.55 us | mean=   146.15 us | cpu/trap=  142.97 us (warden   65.86 + stub   77.11) | traps/s=     6838 | patched  66%
cpus=2  idle  fault   | spin 2us     | p50=   146.40 us | p99=   345.95 us | mean=   143.66 us | cpu/trap=  125.16 us (warden   56.50 + stub   68.66) | traps/s=     6955 | patched  67%
cpus=2  idle  fault   | futex        | p50=   139.98 us | p99=   213.41 us | mean=   143.03 us | cpu/trap=  124.15 us (warden   55.35 + stub   68.79) | traps/s=     6988 | patched  67%
cpus=2  idle  fault   | adapt 50us   | p50=    12.77 us | p99=   108.64 us | mean=    16.52 us | cpu/trap=   30.94 us (warden    8.93 + stub   22.02) | traps/s=    60382 | patched  96%
cpus=2  idle  fault   | adapt 20us   | p50=    38.03 us | p99=   285.68 us | mean=    88.01 us | cpu/trap=   74.65 us (warden   33.15 + stub   41.49) | traps/s=    11355 | patched  81%
cpus=2  idle  fault   | adapt 10us   | p50=   143.34 us | p99=   260.75 us | mean=   133.14 us | cpu/trap=  115.14 us (warden   52.00 + stub   63.14) | traps/s=     7508 | patched  69%
cpus=2  idle  fault   | adapt 5us    | p50=   139.94 us | p99=   336.77 us | mean=   144.88 us | cpu/trap=  121.70 us (warden   54.43 + stub   67.27) | traps/s=     6898 | patched  66%
cpus=2  idle  mm      | spin 50us    | p50=     2.44 us | p99=     8.48 us | mean=     2.84 us | cpu/trap=    5.60 us (warden    2.79 + stub    2.82) | traps/s=   348402 | patched   0%
cpus=2  idle  mm      | spin 10us    | p50=     2.28 us | p99=    71.67 us | mean=     3.65 us | cpu/trap=    6.17 us (warden    3.02 + stub    3.15) | traps/s=   272042 | patched   0%
cpus=2  idle  mm      | spin 5us     | p50=    20.31 us | p99=    91.66 us | mean=    24.39 us | cpu/trap=   24.16 us (warden   11.63 + stub   12.53) | traps/s=    40902 | patched   0%
cpus=2  idle  mm      | spin 2us     | p50=    13.51 us | p99=   108.48 us | mean=    20.82 us | cpu/trap=   17.15 us (warden    7.86 + stub    9.28) | traps/s=    47900 | patched   0%
cpus=2  idle  mm      | futex        | p50=    10.07 us | p99=    98.11 us | mean=    14.61 us | cpu/trap=   13.68 us (warden    6.00 + stub    7.68) | traps/s=    68210 | patched   0%
cpus=2  idle  mm      | adapt 50us   | p50=     2.69 us | p99=     9.31 us | mean=     3.05 us | cpu/trap=    6.02 us (warden    3.02 + stub    3.01) | traps/s=   323895 | patched   0%
cpus=2  idle  mm      | adapt 20us   | p50=     8.83 us | p99=    99.71 us | mean=    13.20 us | cpu/trap=   12.72 us (warden    5.73 + stub    6.99) | traps/s=    75458 | patched   0%
cpus=2  idle  mm      | adapt 10us   | p50=    10.71 us | p99=   145.14 us | mean=    18.23 us | cpu/trap=   12.29 us (warden    5.16 + stub    7.12) | traps/s=    54658 | patched   0%
cpus=2  idle  mm      | adapt 5us    | p50=    11.08 us | p99=   149.91 us | mean=    34.05 us | cpu/trap=   28.38 us (warden   12.85 + stub   15.53) | traps/s=    29312 | patched   0%
cpus=2  split tight   | spin 50us    | p50=     0.31 us | p99=     1.10 us | mean=     0.38 us | cpu/trap=    0.81 us (warden    0.40 + stub    0.40) | traps/s=  2470178 | patched 100%
cpus=2  split tight   | spin 10us    | p50=     0.30 us | p99=     1.11 us | mean=     0.42 us | cpu/trap=    0.86 us (warden    0.43 + stub    0.43) | traps/s=  2242512 | patched 100%
cpus=2  split tight   | spin 5us     | p50=     0.34 us | p99=    56.30 us | mean=     1.83 us | cpu/trap=    1.90 us (warden    0.96 + stub    0.94) | traps/s=   538158 | patched 100%
cpus=2  split tight   | spin 2us     | p50=     0.35 us | p99=    85.74 us | mean=     8.85 us | cpu/trap=    6.26 us (warden    3.26 + stub    3.00) | traps/s=   113495 | patched 100%
cpus=2  split tight   | futex        | p50=    47.06 us | p99=  3987.24 us | mean=   184.39 us | cpu/trap=   44.35 us (warden   19.99 + stub   24.36) | traps/s=     5420 | patched  99%
cpus=2  split tight   | adapt 50us   | p50=     0.38 us | p99=     1.49 us | mean=     0.67 us | cpu/trap=    1.26 us (warden    0.63 + stub    0.63) | traps/s=  1427165 | patched 100%
cpus=2  split tight   | adapt 20us   | p50=     0.35 us | p99=     1.57 us | mean=     1.64 us | cpu/trap=    1.33 us (warden    0.66 + stub    0.66) | traps/s=   592008 | patched 100%
cpus=2  split tight   | adapt 10us   | p50=     0.67 us | p99=    31.73 us | mean=     4.80 us | cpu/trap=    2.28 us (warden    1.17 + stub    1.10) | traps/s=   206855 | patched 100%
cpus=2  split tight   | adapt 5us    | p50=     0.61 us | p99=    56.77 us | mean=     3.96 us | cpu/trap=    2.59 us (warden    1.36 + stub    1.23) | traps/s=   250420 | patched 100%
cpus=2  split burst   | spin 50us    | p50=     0.54 us | p99=  2097.76 us | mean=    35.29 us | cpu/trap=   36.61 us (warden    1.78 + stub   34.83) | traps/s=    28320 | patched 100%
cpus=2  split burst   | spin 10us    | p50=     0.35 us | p99=  2311.74 us | mean=    50.96 us | cpu/trap=   40.90 us (warden    1.95 + stub   38.95) | traps/s=    19680 | patched 100%
cpus=2  split burst   | spin 5us     | p50=     0.37 us | p99=  2779.24 us | mean=    66.75 us | cpu/trap=   44.79 us (warden    1.90 + stub   42.89) | traps/s=    15040 | patched 100%
cpus=2  split burst   | spin 2us     | p50=     0.39 us | p99=  3377.47 us | mean=   118.12 us | cpu/trap=   62.48 us (warden   10.09 + stub   52.39) | traps/s=     8480 | patched 100%
cpus=2  split burst   | futex        | p50=    75.29 us | p99=  2471.51 us | mean=   124.88 us | cpu/trap=   96.18 us (warden   30.28 + stub   65.90) | traps/s=     8000 | patched 100%
cpus=2  split burst   | adapt 50us   | p50=     0.42 us | p99=  2291.95 us | mean=    40.08 us | cpu/trap=   41.28 us (warden    2.17 + stub   39.11) | traps/s=    24960 | patched 100%
cpus=2  split burst   | adapt 20us   | p50=     0.56 us | p99=  2064.09 us | mean=    34.57 us | cpu/trap=   35.34 us (warden    1.74 + stub   33.60) | traps/s=    28960 | patched 100%
cpus=2  split burst   | adapt 10us   | p50=    69.44 us | p99=  2099.36 us | mean=    94.07 us | cpu/trap=   82.93 us (warden   26.74 + stub   56.19) | traps/s=    10618 | patched 100%
cpus=2  split burst   | adapt 5us    | p50=    77.71 us | p99=  2339.62 us | mean=   128.14 us | cpu/trap=   97.26 us (warden   32.11 + stub   65.15) | traps/s=     7795 | patched 100%
cpus=2  split mm      | spin 50us    | p50=     2.28 us | p99=     5.93 us | mean=     2.41 us | cpu/trap=    4.84 us (warden    2.42 + stub    2.43) | traps/s=   409352 | patched   0%
cpus=2  split mm      | spin 10us    | p50=     2.01 us | p99=     6.72 us | mean=     2.44 us | cpu/trap=    4.65 us (warden    2.30 + stub    2.35) | traps/s=   404875 | patched   0%
cpus=2  split mm      | spin 5us     | p50=     2.69 us | p99=   135.00 us | mean=    24.93 us | cpu/trap=   22.21 us (warden   10.46 + stub   11.75) | traps/s=    40032 | patched   0%
cpus=2  split mm      | spin 2us     | p50=    78.46 us | p99=   134.87 us | mean=    83.14 us | cpu/trap=   71.22 us (warden   33.61 + stub   37.61) | traps/s=    12010 | patched   0%
cpus=2  split mm      | futex        | p50=    78.24 us | p99=   327.01 us | mean=    83.50 us | cpu/trap=   65.74 us (warden   31.13 + stub   34.61) | traps/s=    11958 | patched   0%
cpus=2  split mm      | adapt 50us   | p50=     2.27 us | p99=     6.85 us | mean=     2.51 us | cpu/trap=    5.00 us (warden    2.48 + stub    2.52) | traps/s=   393570 | patched   0%
cpus=2  split mm      | adapt 20us   | p50=     2.49 us | p99=    97.15 us | mean=    28.04 us | cpu/trap=   25.74 us (warden   12.16 + stub   13.58) | traps/s=    35582 | patched   0%
cpus=2  split mm      | adapt 10us   | p50=    78.02 us | p99=   118.46 us | mean=    80.34 us | cpu/trap=   67.11 us (warden   31.19 + stub   35.91) | traps/s=    12430 | patched   0%
cpus=2  split mm      | adapt 5us    | p50=    81.91 us | p99=   145.69 us | mean=    84.09 us | cpu/trap=   70.77 us (warden   33.20 + stub   37.57) | traps/s=    11872 | patched   0%
cpus=2  burn  tight   | spin 50us    | p50=     0.29 us | p99=   108.41 us | mean=     7.85 us | cpu/trap=    4.40 us (warden    2.16 + stub    2.23) | traps/s=   126790 | patched 100%
cpus=2  burn  tight   | spin 10us    | p50=    26.12 us | p99=    44.19 us | mean=    35.19 us | cpu/trap=   23.40 us (warden   11.60 + stub   11.80) | traps/s=    28505 | patched 100%
cpus=2  burn  tight   | spin 5us     | p50=    11.92 us | p99=    30.07 us | mean=    23.85 us | cpu/trap=   13.76 us (warden    6.79 + stub    6.98) | traps/s=    41870 | patched 100%
cpus=2  burn  tight   | spin 2us     | p50=     8.23 us | p99=    20.77 us | mean=    16.26 us | cpu/trap=    9.24 us (warden    5.43 + stub    3.82) | traps/s=    61378 | patched 100%
cpus=2  burn  tight   | futex        | p50=     7.52 us | p99=    17.73 us | mean=    17.44 us | cpu/trap=    7.92 us (warden    4.16 + stub    3.76) | traps/s=    57460 | patched 100%
cpus=2  burn  tight   | adapt 50us   | p50=     9.62 us | p99=    31.02 us | mean=    23.75 us | cpu/trap=    9.40 us (warden    4.95 + stub    4.45) | traps/s=    42032 | patched 100%
cpus=2  burn  tight   | adapt 20us   | p50=     8.99 us | p99=    28.98 us | mean=    31.19 us | cpu/trap=    9.86 us (warden    5.22 + stub    4.64) | traps/s=    32330 | patched 100%
cpus=2  burn  tight   | adapt 10us   | p50=     8.69 us | p99=    26.43 us | mean=    21.45 us | cpu/trap=    8.94 us (warden    4.72 + stub    4.22) | traps/s=    46512 | patched 100%
cpus=2  burn  tight   | adapt 5us    | p50=     5.96 us | p99=    18.16 us | mean=    12.58 us | cpu/trap=    6.82 us (warden    3.52 + stub    3.30) | traps/s=    79698 | patched 100%
cpus=2  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    47.80 us | cpu/trap=   18.31 us (children rusage minus a noop run)
cpus=2  pack  tight   | spin 50us    | p50=     0.33 us | p99=   336.48 us | mean=    19.37 us | cpu/trap=    9.24 us (warden    4.68 + stub    4.57) | traps/s=   206342 | patched 100%
cpus=2  pack  tight   | spin 10us    | p50=    12.02 us | p99=   131.14 us | mean=    31.73 us | cpu/trap=   15.82 us (warden    7.98 + stub    7.84) | traps/s=   125912 | patched  99%
cpus=2  pack  tight   | spin 5us     | p50=     1.11 us | p99=   101.45 us | mean=    19.21 us | cpu/trap=    9.61 us (warden    4.90 + stub    4.70) | traps/s=   207832 | patched 100%
cpus=2  pack  tight   | spin 2us     | p50=    17.76 us | p99=    90.15 us | mean=    20.84 us | cpu/trap=   10.35 us (warden    5.35 + stub    5.00) | traps/s=   191628 | patched 100%
cpus=2  pack  tight   | futex        | p50=    16.26 us | p99=    47.00 us | mean=    17.60 us | cpu/trap=    8.82 us (warden    4.75 + stub    4.06) | traps/s=   226732 | patched 100%
cpus=2  pack  tight   | adapt 50us   | p50=    13.94 us | p99=    57.28 us | mean=    16.72 us | cpu/trap=    8.02 us (warden    4.29 + stub    3.73) | traps/s=   238620 | patched 100%
cpus=2  pack  tight   | adapt 20us   | p50=     7.59 us | p99=    69.06 us | mean=    16.43 us | cpu/trap=    8.16 us (warden    4.28 + stub    3.88) | traps/s=   242762 | patched 100%
cpus=2  pack  tight   | adapt 10us   | p50=     4.68 us | p99=    51.80 us | mean=     9.79 us | cpu/trap=    4.91 us (warden    2.56 + stub    2.35) | traps/s=   407315 | patched 100%
cpus=2  pack  tight   | adapt 5us    | p50=    14.54 us | p99=    41.85 us | mean=    15.42 us | cpu/trap=    7.72 us (warden    4.15 + stub    3.57) | traps/s=   258775 | patched 100%
cpus=2  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    27.64 us | cpu/trap=   10.30 us (children rusage minus a noop run)
cpus=2  done | loadavg 36.91 44.17 70.65
--- 4 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=4  idle  tight   | spin 50us    | p50=     0.32 us | p99=     1.42 us | mean=     0.49 us | cpu/trap=    1.05 us (warden    0.53 + stub    0.53) | traps/s=  1891895 | patched 100%
cpus=4  idle  tight   | spin 10us    | p50=     0.32 us | p99=     2.71 us | mean=     0.72 us | cpu/trap=    1.22 us (warden    0.62 + stub    0.60) | traps/s=  1328582 | patched 100%
cpus=4  idle  tight   | spin 5us     | p50=    13.64 us | p99=    45.97 us | mean=    13.55 us | cpu/trap=   13.17 us (warden    6.63 + stub    6.54) | traps/s=    73560 | patched 100%
cpus=4  idle  tight   | spin 2us     | p50=    10.37 us | p99=    87.93 us | mean=    13.49 us | cpu/trap=   12.98 us (warden    6.62 + stub    6.36) | traps/s=    73832 | patched 100%
cpus=4  idle  tight   | futex        | p50=     6.44 us | p99=    94.50 us | mean=    11.37 us | cpu/trap=    9.86 us (warden    5.16 + stub    4.71) | traps/s=    87542 | patched 100%
cpus=4  idle  tight   | adapt 50us   | p50=     0.34 us | p99=     8.09 us | mean=     0.96 us | cpu/trap=    1.44 us (warden    0.73 + stub    0.71) | traps/s=  1007442 | patched 100%
cpus=4  idle  tight   | adapt 20us   | p50=     0.33 us | p99=     4.23 us | mean=     0.66 us | cpu/trap=    1.17 us (warden    0.59 + stub    0.58) | traps/s=  1453452 | patched 100%
cpus=4  idle  tight   | adapt 10us   | p50=     0.31 us | p99=    88.96 us | mean=    11.54 us | cpu/trap=    9.73 us (warden    5.05 + stub    4.69) | traps/s=    86342 | patched 100%
cpus=4  idle  tight   | adapt 5us    | p50=     6.13 us | p99=   154.89 us | mean=    29.50 us | cpu/trap=   23.25 us (warden   12.17 + stub   11.08) | traps/s=    33815 | patched 100%
cpus=4  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     4.28 us | cpu/trap=    8.82 us (children rusage minus a noop run)
cpus=4  idle  compute | spin 50us    | p50=   261.15 us | p99=   394.11 us | mean=   268.93 us | cpu/trap=  323.95 us (warden   63.96 + stub  259.99) | traps/s=     3718 | patched  99%
cpus=4  idle  compute | spin 10us    | p50=   278.24 us | p99=  2945.56 us | mean=   356.89 us | cpu/trap=  289.86 us (warden   24.45 + stub  265.41) | traps/s=     2802 | patched  99%
cpus=4  idle  compute | spin 5us     | p50=   269.30 us | p99=  1231.62 us | mean=   314.65 us | cpu/trap=  276.68 us (warden   15.26 + stub  261.42) | traps/s=     3178 | patched  99%
cpus=4  idle  compute | spin 2us     | p50=   288.56 us | p99=   512.43 us | mean=   298.97 us | cpu/trap=  286.84 us (warden   24.93 + stub  261.91) | traps/s=     3345 | patched  99%
cpus=4  idle  compute | futex        | p50=   308.21 us | p99=   540.02 us | mean=   319.38 us | cpu/trap=  299.26 us (warden   34.26 + stub  265.00) | traps/s=     3130 | patched  99%
cpus=4  idle  compute | adapt 50us   | p50=   306.60 us | p99=   744.58 us | mean=   330.28 us | cpu/trap=  298.27 us (warden   31.54 + stub  266.72) | traps/s=     3028 | patched  99%
cpus=4  idle  compute | adapt 20us   | p50=   300.26 us | p99=   505.60 us | mean=   311.48 us | cpu/trap=  296.18 us (warden   33.40 + stub  262.77) | traps/s=     3210 | patched  99%
cpus=4  idle  compute | adapt 10us   | p50=   300.04 us | p99=   480.52 us | mean=   314.38 us | cpu/trap=  292.81 us (warden   32.04 + stub  260.77) | traps/s=     3180 | patched  99%
cpus=4  idle  compute | adapt 5us    | p50=   301.42 us | p99=   448.84 us | mean=   309.07 us | cpu/trap=  295.52 us (warden   32.88 + stub  262.64) | traps/s=     3235 | patched  99%
cpus=4  idle  burst   | spin 50us    | p50=     0.67 us | p99=  2229.75 us | mean=    39.89 us | cpu/trap=   41.69 us (warden    3.21 + stub   38.48) | traps/s=    25120 | patched 100%
cpus=4  idle  burst   | spin 10us    | p50=     0.37 us | p99=  2213.65 us | mean=    39.63 us | cpu/trap=   40.25 us (warden    2.60 + stub   37.65) | traps/s=    25280 | patched 100%
cpus=4  idle  burst   | spin 5us     | p50=     0.31 us | p99=  2099.15 us | mean=    43.87 us | cpu/trap=   43.62 us (warden    5.56 + stub   38.06) | traps/s=    22880 | patched 100%
cpus=4  idle  burst   | spin 2us     | p50=    60.68 us | p99=  2164.79 us | mean=    82.34 us | cpu/trap=   74.82 us (warden   21.09 + stub   53.73) | traps/s=    12132 | patched 100%
cpus=4  idle  burst   | futex        | p50=    70.37 us | p99=  2112.64 us | mean=   103.56 us | cpu/trap=   90.75 us (warden   30.01 + stub   60.74) | traps/s=     9645 | patched 100%
cpus=4  idle  burst   | adapt 50us   | p50=     0.40 us | p99=  2061.87 us | mean=    33.52 us | cpu/trap=   35.17 us (warden    1.84 + stub   33.33) | traps/s=    29920 | patched 100%
cpus=4  idle  burst   | adapt 20us   | p50=     0.37 us | p99=  2060.90 us | mean=    34.13 us | cpu/trap=   35.23 us (warden    1.54 + stub   33.69) | traps/s=    29280 | patched 100%
cpus=4  idle  burst   | adapt 10us   | p50=    70.43 us | p99=  2093.95 us | mean=   100.71 us | cpu/trap=   88.67 us (warden   29.51 + stub   59.16) | traps/s=     9920 | patched 100%
cpus=4  idle  burst   | adapt 5us    | p50=    73.19 us | p99=  2121.72 us | mean=   106.64 us | cpu/trap=   92.60 us (warden   31.54 + stub   61.05) | traps/s=     9365 | patched 100%
cpus=4  idle  wblock  | spin 50us    | p50=     0.59 us | p99=   106.67 us | mean=     2.51 us | cpu/trap=    4.34 us (warden    2.10 + stub    2.24) | traps/s=    28480 | patched 100%
cpus=4  idle  wblock  | spin 10us    | p50=     0.31 us | p99=    71.31 us | mean=     2.89 us | cpu/trap=    3.99 us (warden    2.13 + stub    1.86) | traps/s=    28160 | patched 100%
cpus=4  idle  wblock  | spin 5us     | p50=     0.32 us | p99=    84.25 us | mean=     9.58 us | cpu/trap=   10.01 us (warden    5.33 + stub    4.68) | traps/s=    23360 | patched 100%
cpus=4  idle  wblock  | spin 2us     | p50=    12.31 us | p99=   166.61 us | mean=    37.76 us | cpu/trap=   31.55 us (warden   16.47 + stub   15.09) | traps/s=    14092 | patched 100%
cpus=4  idle  wblock  | futex        | p50=    68.28 us | p99=   142.15 us | mean=    62.41 us | cpu/trap=   50.80 us (warden   26.47 + stub   24.33) | traps/s=    10548 | patched 100%
cpus=4  idle  wblock  | adapt 50us   | p50=     0.60 us | p99=    68.27 us | mean=     2.44 us | cpu/trap=    4.12 us (warden    2.10 + stub    2.02) | traps/s=    28480 | patched 100%
cpus=4  idle  wblock  | adapt 20us   | p50=     0.57 us | p99=    78.14 us | mean=     3.10 us | cpu/trap=    4.27 us (warden    2.29 + stub    1.98) | traps/s=    27840 | patched 100%
cpus=4  idle  wblock  | adapt 10us   | p50=    71.87 us | p99=   128.18 us | mean=    62.86 us | cpu/trap=   54.13 us (warden   27.84 + stub   26.29) | traps/s=    10470 | patched 100%
cpus=4  idle  wblock  | adapt 5us    | p50=    74.06 us | p99=   130.56 us | mean=    70.96 us | cpu/trap=   60.37 us (warden   33.77 + stub   26.60) | traps/s=     9648 | patched 100%
cpus=4  idle  fault   | spin 50us    | p50=     6.42 us | p99=    44.50 us | mean=     8.55 us | cpu/trap=   24.48 us (warden    8.22 + stub   16.26) | traps/s=   116510 | patched  98%
cpus=4  idle  fault   | spin 10us    | p50=   167.00 us | p99=   249.62 us | mean=   162.70 us | cpu/trap=  180.49 us (warden   81.96 + stub   98.53) | traps/s=     6142 | patched  62%
cpus=4  idle  fault   | spin 5us     | p50=   169.00 us | p99=   273.85 us | mean=   171.00 us | cpu/trap=  161.20 us (warden   74.23 + stub   86.97) | traps/s=     5845 | patched  60%
cpus=4  idle  fault   | spin 2us     | p50=   166.94 us | p99=   317.03 us | mean=   169.83 us | cpu/trap=  145.94 us (warden   67.23 + stub   78.71) | traps/s=     5885 | patched  60%
cpus=4  idle  fault   | futex        | p50=   160.14 us | p99=   399.87 us | mean=   150.89 us | cpu/trap=  120.02 us (warden   54.54 + stub   65.49) | traps/s=     6622 | patched  64%
cpus=4  idle  fault   | adapt 50us   | p50=     6.24 us | p99=    35.67 us | mean=     7.81 us | cpu/trap=   22.56 us (warden    7.69 + stub   14.87) | traps/s=   127485 | patched  98%
cpus=4  idle  fault   | adapt 20us   | p50=   162.28 us | p99=   226.27 us | mean=   163.90 us | cpu/trap=  140.74 us (warden   65.19 + stub   75.54) | traps/s=     6098 | patched  62%
cpus=4  idle  fault   | adapt 10us   | p50=   164.96 us | p99=   230.24 us | mean=   167.95 us | cpu/trap=  142.51 us (warden   65.42 + stub   77.09) | traps/s=     5950 | patched  61%
cpus=4  idle  fault   | adapt 5us    | p50=   164.18 us | p99=   232.77 us | mean=   166.51 us | cpu/trap=  141.63 us (warden   64.75 + stub   76.88) | traps/s=     6002 | patched  61%
cpus=4  idle  mm      | spin 50us    | p50=     2.20 us | p99=     5.67 us | mean=     2.30 us | cpu/trap=    4.63 us (warden    2.32 + stub    2.31) | traps/s=   430170 | patched   0%
cpus=4  idle  mm      | spin 10us    | p50=     2.05 us | p99=    16.62 us | mean=     2.79 us | cpu/trap=    5.10 us (warden    2.52 + stub    2.59) | traps/s=   354412 | patched   0%
cpus=4  idle  mm      | spin 5us     | p50=     2.48 us | p99=    97.44 us | mean=    28.85 us | cpu/trap=   30.38 us (warden   14.45 + stub   15.93) | traps/s=    34578 | patched   0%
cpus=4  idle  mm      | spin 2us     | p50=    79.03 us | p99=   122.30 us | mean=    79.55 us | cpu/trap=   72.52 us (warden   34.24 + stub   38.28) | traps/s=    12552 | patched   0%
cpus=4  idle  mm      | futex        | p50=    77.72 us | p99=   118.22 us | mean=    77.94 us | cpu/trap=   66.91 us (warden   31.43 + stub   35.48) | traps/s=    12810 | patched   0%
cpus=4  idle  mm      | adapt 50us   | p50=     2.07 us | p99=     5.54 us | mean=     2.27 us | cpu/trap=    4.56 us (warden    2.28 + stub    2.28) | traps/s=   435202 | patched   0%
cpus=4  idle  mm      | adapt 20us   | p50=     2.02 us | p99=     5.89 us | mean=     2.39 us | cpu/trap=    4.54 us (warden    2.26 + stub    2.28) | traps/s=   414285 | patched   0%
cpus=4  idle  mm      | adapt 10us   | p50=    72.97 us | p99=   109.10 us | mean=    73.63 us | cpu/trap=   63.76 us (warden   30.29 + stub   33.47) | traps/s=    13558 | patched   0%
cpus=4  idle  mm      | adapt 5us    | p50=    68.96 us | p99=   103.76 us | mean=    70.77 us | cpu/trap=   61.73 us (warden   28.75 + stub   32.98) | traps/s=    14108 | patched   0%
cpus=4  split tight   | spin 50us    | p50=     0.30 us | p99=     0.94 us | mean=     0.35 us | cpu/trap=    0.76 us (warden    0.38 + stub    0.38) | traps/s=  2621442 | patched 100%
cpus=4  split tight   | spin 10us    | p50=     0.30 us | p99=     1.09 us | mean=     0.41 us | cpu/trap=    0.84 us (warden    0.42 + stub    0.42) | traps/s=  2309488 | patched 100%
cpus=4  split tight   | spin 5us     | p50=     0.30 us | p99=    59.44 us | mean=     1.31 us | cpu/trap=    1.68 us (warden    0.85 + stub    0.83) | traps/s=   745522 | patched 100%
cpus=4  split tight   | spin 2us     | p50=     0.34 us | p99=    88.56 us | mean=    16.41 us | cpu/trap=   14.27 us (warden    7.43 + stub    6.83) | traps/s=    60752 | patched 100%
cpus=4  split tight   | futex        | p50=    71.42 us | p99=   290.64 us | mean=    81.65 us | cpu/trap=   55.30 us (warden   28.68 + stub   26.62) | traps/s=    12228 | patched 100%
cpus=4  split tight   | adapt 50us   | p50=     0.34 us | p99=     2.11 us | mean=     0.55 us | cpu/trap=    1.15 us (warden    0.58 + stub    0.58) | traps/s=  1725772 | patched 100%
cpus=4  split tight   | adapt 20us   | p50=     0.34 us | p99=     1.47 us | mean=     0.56 us | cpu/trap=    1.15 us (warden    0.58 + stub    0.58) | traps/s=  1705562 | patched 100%
cpus=4  split tight   | adapt 10us   | p50=    72.14 us | p99=   225.33 us | mean=    75.76 us | cpu/trap=   57.79 us (warden   30.49 + stub   27.30) | traps/s=    13178 | patched 100%
cpus=4  split tight   | adapt 5us    | p50=    70.21 us | p99=   192.00 us | mean=    74.04 us | cpu/trap=   53.63 us (warden   28.11 + stub   25.51) | traps/s=    13482 | patched 100%
cpus=4  split burst   | spin 50us    | p50=     0.58 us | p99=  2255.64 us | mean=    39.42 us | cpu/trap=   39.45 us (warden    2.01 + stub   37.44) | traps/s=    25440 | patched 100%
cpus=4  split burst   | spin 10us    | p50=     0.58 us | p99=  2085.08 us | mean=    36.44 us | cpu/trap=   36.00 us (warden    1.91 + stub   34.10) | traps/s=    27520 | patched 100%
cpus=4  split burst   | spin 5us     | p50=     0.30 us | p99=  2096.80 us | mean=    41.63 us | cpu/trap=   41.03 us (warden    4.53 + stub   36.50) | traps/s=    24000 | patched 100%
cpus=4  split burst   | spin 2us     | p50=    61.38 us | p99=  2098.79 us | mean=    79.57 us | cpu/trap=   71.43 us (warden   20.84 + stub   50.60) | traps/s=    12558 | patched 100%
cpus=4  split burst   | futex        | p50=    71.25 us | p99=  2167.28 us | mean=   114.64 us | cpu/trap=   89.45 us (warden   29.85 + stub   59.60) | traps/s=     8715 | patched 100%
cpus=4  split burst   | adapt 50us   | p50=     0.38 us | p99=  2267.68 us | mean=    38.74 us | cpu/trap=   39.28 us (warden    2.16 + stub   37.12) | traps/s=    25920 | patched 100%
cpus=4  split burst   | adapt 20us   | p50=     0.42 us | p99=  2364.36 us | mean=    43.85 us | cpu/trap=   41.24 us (warden    2.36 + stub   38.88) | traps/s=    22880 | patched 100%
cpus=4  split burst   | adapt 10us   | p50=    74.38 us | p99=  2487.81 us | mean=   140.23 us | cpu/trap=   93.90 us (warden   30.15 + stub   63.75) | traps/s=     7125 | patched 100%
cpus=4  split burst   | adapt 5us    | p50=    45.24 us | p99=  3163.73 us | mean=   153.03 us | cpu/trap=   73.58 us (warden   19.41 + stub   54.17) | traps/s=     6675 | patched  99%
cpus=4  split mm      | spin 50us    | p50=     2.88 us | p99=    14.13 us | mean=     5.06 us | cpu/trap=    6.91 us (warden    3.47 + stub    3.44) | traps/s=   196185 | patched   0%
cpus=4  split mm      | spin 10us    | p50=     2.83 us | p99=   102.84 us | mean=    13.47 us | cpu/trap=    7.66 us (warden    3.76 + stub    3.90) | traps/s=    73920 | patched   0%
cpus=4  split mm      | spin 5us     | p50=     2.81 us | p99=   112.94 us | mean=    15.61 us | cpu/trap=   11.67 us (warden    5.45 + stub    6.23) | traps/s=    63882 | patched   0%
cpus=4  split mm      | spin 2us     | p50=    80.71 us | p99=   403.42 us | mean=    96.00 us | cpu/trap=   66.08 us (warden   31.48 + stub   34.60) | traps/s=    10402 | patched   0%
cpus=4  split mm      | futex        | p50=    77.97 us | p99=   421.38 us | mean=    94.52 us | cpu/trap=   65.73 us (warden   30.78 + stub   34.95) | traps/s=    10565 | patched   0%
cpus=4  split mm      | adapt 50us   | p50=     2.33 us | p99=     7.33 us | mean=     2.60 us | cpu/trap=    5.16 us (warden    2.58 + stub    2.58) | traps/s=   380485 | patched   0%
cpus=4  split mm      | adapt 20us   | p50=     2.28 us | p99=    87.31 us | mean=     6.35 us | cpu/trap=    7.89 us (warden    3.86 + stub    4.03) | traps/s=   156572 | patched   0%
cpus=4  split mm      | adapt 10us   | p50=    75.54 us | p99=   158.48 us | mean=    78.05 us | cpu/trap=   63.38 us (warden   30.19 + stub   33.19) | traps/s=    12792 | patched   0%
cpus=4  split mm      | adapt 5us    | p50=    68.74 us | p99=   326.92 us | mean=    78.89 us | cpu/trap=   60.49 us (warden   28.12 + stub   32.38) | traps/s=    12658 | patched   0%
cpus=4  burn  tight   | spin 50us    | p50=     0.31 us | p99=   117.42 us | mean=    10.19 us | cpu/trap=    5.46 us (warden    2.77 + stub    2.69) | traps/s=    97892 | patched 100%
cpus=4  burn  tight   | spin 10us    | p50=    19.39 us | p99=    46.30 us | mean=    32.39 us | cpu/trap=   18.92 us (warden    9.31 + stub    9.62) | traps/s=    30840 | patched 100%
cpus=4  burn  tight   | spin 5us     | p50=    18.13 us | p99=    45.77 us | mean=    35.64 us | cpu/trap=   17.50 us (warden    9.26 + stub    8.24) | traps/s=    28020 | patched 100%
cpus=4  burn  tight   | spin 2us     | p50=     0.33 us | p99=    16.41 us | mean=     5.98 us | cpu/trap=    3.87 us (warden    1.97 + stub    1.90) | traps/s=   166202 | patched 100%
cpus=4  burn  tight   | futex        | p50=     5.99 us | p99=    14.40 us | mean=    11.48 us | cpu/trap=    6.99 us (warden    3.62 + stub    3.37) | traps/s=    86818 | patched 100%
cpus=4  burn  tight   | adapt 50us   | p50=     0.30 us | p99=    11.64 us | mean=     3.01 us | cpu/trap=    1.48 us (warden    0.76 + stub    0.72) | traps/s=   328918 | patched 100%
cpus=4  burn  tight   | adapt 20us   | p50=     5.51 us | p99=    14.06 us | mean=     8.61 us | cpu/trap=    4.98 us (warden    2.60 + stub    2.38) | traps/s=   115730 | patched 100%
cpus=4  burn  tight   | adapt 10us   | p50=     8.10 us | p99=    23.32 us | mean=    20.34 us | cpu/trap=    9.06 us (warden    4.78 + stub    4.28) | traps/s=    49272 | patched 100%
cpus=4  burn  tight   | adapt 5us    | p50=     8.23 us | p99=    32.49 us | mean=    20.96 us | cpu/trap=    8.98 us (warden    4.75 + stub    4.24) | traps/s=    47610 | patched 100%
cpus=4  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    44.06 us | cpu/trap=   16.88 us (children rusage minus a noop run)
cpus=4  pack  tight   | spin 50us    | p50=     0.31 us | p99=   163.25 us | mean=     4.99 us | cpu/trap=    2.55 us (warden    1.29 + stub    1.26) | traps/s=  1577045 | patched 100%
cpus=4  pack  tight   | spin 10us    | p50=     0.33 us | p99=    71.15 us | mean=     6.59 us | cpu/trap=    3.31 us (warden    1.68 + stub    1.63) | traps/s=  1208100 | patched 100%
cpus=4  pack  tight   | spin 5us     | p50=    10.78 us | p99=   129.16 us | mean=    19.84 us | cpu/trap=    9.92 us (warden    5.03 + stub    4.89) | traps/s=   402575 | patched 100%
cpus=4  pack  tight   | spin 2us     | p50=    20.37 us | p99=    70.55 us | mean=    21.45 us | cpu/trap=   10.73 us (warden    5.54 + stub    5.19) | traps/s=   372450 | patched 100%
cpus=4  pack  tight   | futex        | p50=    15.89 us | p99=    48.68 us | mean=    16.95 us | cpu/trap=    8.49 us (warden    4.49 + stub    4.00) | traps/s=   471125 | patched 100%
cpus=4  pack  tight   | adapt 50us   | p50=     8.85 us | p99=    46.73 us | mean=    12.40 us | cpu/trap=    6.24 us (warden    3.27 + stub    2.97) | traps/s=   645245 | patched  99%
cpus=4  pack  tight   | adapt 20us   | p50=     4.32 us | p99=    43.05 us | mean=     9.84 us | cpu/trap=    4.93 us (warden    2.59 + stub    2.34) | traps/s=   809790 | patched  99%
cpus=4  pack  tight   | adapt 10us   | p50=    12.25 us | p99=    67.01 us | mean=    15.87 us | cpu/trap=    7.85 us (warden    4.12 + stub    3.73) | traps/s=   502732 | patched 100%
cpus=4  pack  tight   | adapt 5us    | p50=    12.15 us | p99=    44.29 us | mean=    13.00 us | cpu/trap=    6.48 us (warden    3.42 + stub    3.06) | traps/s=   614218 | patched 100%
cpus=4  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    23.53 us | cpu/trap=   15.16 us (children rusage minus a noop run)
cpus=4  done | loadavg 29.76 41.20 68.25
--- 32 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=32 idle  tight   | spin 50us    | p50=     0.28 us | p99=     0.40 us | mean=     0.31 us | cpu/trap=    0.67 us (warden    0.33 + stub    0.33) | traps/s=  3003895 | patched 100%
cpus=32 idle  tight   | spin 10us    | p50=     0.28 us | p99=     0.94 us | mean=     0.34 us | cpu/trap=    0.72 us (warden    0.36 + stub    0.36) | traps/s=  2710200 | patched 100%
cpus=32 idle  tight   | spin 5us     | p50=     0.27 us | p99=     2.19 us | mean=     0.64 us | cpu/trap=    1.05 us (warden    0.52 + stub    0.53) | traps/s=  1493918 | patched 100%
cpus=32 idle  tight   | spin 2us     | p50=     0.38 us | p99=    71.45 us | mean=    10.02 us | cpu/trap=    9.78 us (warden    4.96 + stub    4.82) | traps/s=    99358 | patched 100%
cpus=32 idle  tight   | futex        | p50=    54.58 us | p99=    93.49 us | mean=    55.54 us | cpu/trap=   48.31 us (warden   25.05 + stub   23.27) | traps/s=    17970 | patched 100%
cpus=32 idle  tight   | adapt 50us   | p50=     0.28 us | p99=     0.81 us | mean=     0.32 us | cpu/trap=    0.69 us (warden    0.34 + stub    0.34) | traps/s=  2901390 | patched 100%
cpus=32 idle  tight   | adapt 20us   | p50=     0.27 us | p99=     0.77 us | mean=     0.32 us | cpu/trap=    0.68 us (warden    0.34 + stub    0.34) | traps/s=  2939550 | patched 100%
cpus=32 idle  tight   | adapt 10us   | p50=     0.27 us | p99=     0.93 us | mean=     0.61 us | cpu/trap=    0.93 us (warden    0.47 + stub    0.46) | traps/s=  1584395 | patched 100%
cpus=32 idle  tight   | adapt 5us    | p50=    55.46 us | p99=    88.07 us | mean=    56.53 us | cpu/trap=   48.64 us (warden   25.50 + stub   23.14) | traps/s=    17655 | patched 100%
cpus=32 idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     2.52 us | cpu/trap=    5.67 us (children rusage minus a noop run)
cpus=32 idle  compute | spin 50us    | p50=   224.90 us | p99=   268.89 us | mean=   227.28 us | cpu/trap=  287.75 us (warden   60.61 + stub  227.14) | traps/s=     4398 | patched  99%
cpus=32 idle  compute | spin 10us    | p50=   243.29 us | p99=   311.26 us | mean=   242.40 us | cpu/trap=  256.76 us (warden   29.95 + stub  226.81) | traps/s=     4125 | patched  99%
cpus=32 idle  compute | spin 5us     | p50=   246.52 us | p99=   419.21 us | mean=   253.68 us | cpu/trap=  256.19 us (warden   30.52 + stub  225.67) | traps/s=     3942 | patched  99%
cpus=32 idle  compute | spin 2us     | p50=   254.78 us | p99=   463.63 us | mean=   263.17 us | cpu/trap=  257.81 us (warden   30.60 + stub  227.21) | traps/s=     3800 | patched  99%
cpus=32 idle  compute | futex        | p50=   288.86 us | p99=   414.19 us | mean=   300.14 us | cpu/trap=  287.66 us (warden   33.33 + stub  254.34) | traps/s=     3332 | patched  99%
cpus=32 idle  compute | adapt 50us   | p50=   284.80 us | p99=   448.26 us | mean=   294.45 us | cpu/trap=  282.87 us (warden   32.64 + stub  250.23) | traps/s=     3395 | patched  99%
cpus=32 idle  compute | adapt 20us   | p50=   290.31 us | p99=   408.76 us | mean=   298.76 us | cpu/trap=  285.31 us (warden   34.74 + stub  250.57) | traps/s=     3348 | patched  99%
cpus=32 idle  compute | adapt 10us   | p50=   272.13 us | p99=   426.87 us | mean=   279.69 us | cpu/trap=  267.29 us (warden   31.66 + stub  235.64) | traps/s=     3575 | patched  99%
cpus=32 idle  compute | adapt 5us    | p50=   268.04 us | p99=   391.87 us | mean=   272.86 us | cpu/trap=  262.55 us (warden   30.34 + stub  232.21) | traps/s=     3665 | patched  99%
cpus=32 idle  burst   | spin 50us    | p50=     0.37 us | p99=  2081.60 us | mean=    34.63 us | cpu/trap=   36.26 us (warden    1.65 + stub   34.62) | traps/s=    28960 | patched 100%
cpus=32 idle  burst   | spin 10us    | p50=     0.30 us | p99=  2037.61 us | mean=    33.31 us | cpu/trap=   34.17 us (warden    1.38 + stub   32.79) | traps/s=    30080 | patched 100%
cpus=32 idle  burst   | spin 5us     | p50=     0.29 us | p99=  2007.91 us | mean=    36.27 us | cpu/trap=   36.86 us (warden    2.82 + stub   34.04) | traps/s=    27680 | patched 100%
cpus=32 idle  burst   | spin 2us     | p50=    57.41 us | p99=  2023.08 us | mean=    81.86 us | cpu/trap=   78.04 us (warden   24.08 + stub   53.95) | traps/s=    12200 | patched 100%
cpus=32 idle  burst   | futex        | p50=    64.53 us | p99=  2074.31 us | mean=    96.99 us | cpu/trap=   86.86 us (warden   28.85 + stub   58.00) | traps/s=    10298 | patched 100%
cpus=32 idle  burst   | adapt 50us   | p50=     0.28 us | p99=  1993.22 us | mean=    32.04 us | cpu/trap=   33.47 us (warden    1.60 + stub   31.87) | traps/s=    31200 | patched 100%
cpus=32 idle  burst   | adapt 20us   | p50=     0.28 us | p99=  2005.93 us | mean=    33.16 us | cpu/trap=   34.14 us (warden    1.33 + stub   32.81) | traps/s=    30240 | patched 100%
cpus=32 idle  burst   | adapt 10us   | p50=     0.31 us | p99=  2002.01 us | mean=    49.27 us | cpu/trap=   47.42 us (warden    8.90 + stub   38.51) | traps/s=    20272 | patched 100%
cpus=32 idle  burst   | adapt 5us    | p50=    56.53 us | p99=  2050.18 us | mean=    90.62 us | cpu/trap=   82.15 us (warden   26.69 + stub   55.47) | traps/s=    11040 | patched 100%
cpus=32 idle  wblock  | spin 50us    | p50=     0.29 us | p99=    31.87 us | mean=     0.95 us | cpu/trap=    2.52 us (warden    1.16 + stub    1.36) | traps/s=    29760 | patched 100%
cpus=32 idle  wblock  | spin 10us    | p50=     0.29 us | p99=    59.43 us | mean=     1.53 us | cpu/trap=    2.48 us (warden    1.33 + stub    1.15) | traps/s=    29280 | patched 100%
cpus=32 idle  wblock  | spin 5us     | p50=     0.31 us | p99=    84.58 us | mean=     8.00 us | cpu/trap=    8.67 us (warden    4.51 + stub    4.16) | traps/s=    24640 | patched 100%
cpus=32 idle  wblock  | spin 2us     | p50=    63.55 us | p99=   196.27 us | mean=    64.61 us | cpu/trap=   48.67 us (warden   25.28 + stub   23.38) | traps/s=    10140 | patched 100%
cpus=32 idle  wblock  | futex        | p50=    63.23 us | p99=   149.55 us | mean=    68.51 us | cpu/trap=   54.64 us (warden   28.30 + stub   26.33) | traps/s=     9775 | patched 100%
cpus=32 idle  wblock  | adapt 50us   | p50=     0.30 us | p99=    33.03 us | mean=     1.04 us | cpu/trap=    2.65 us (warden    1.24 + stub    1.41) | traps/s=    29760 | patched 100%
cpus=32 idle  wblock  | adapt 20us   | p50=     0.29 us | p99=    36.24 us | mean=     1.36 us | cpu/trap=    2.45 us (warden    1.37 + stub    1.08) | traps/s=    29440 | patched 100%
cpus=32 idle  wblock  | adapt 10us   | p50=     0.29 us | p99=    72.34 us | mean=     9.69 us | cpu/trap=    9.34 us (warden    5.07 + stub    4.27) | traps/s=    23672 | patched 100%
cpus=32 idle  wblock  | adapt 5us    | p50=    55.61 us | p99=    96.07 us | mean=    56.38 us | cpu/trap=   48.73 us (warden   26.03 + stub   22.70) | traps/s=    11225 | patched 100%
cpus=32 idle  fault   | spin 50us    | p50=     5.77 us | p99=    28.62 us | mean=     6.75 us | cpu/trap=   20.19 us (warden    6.73 + stub   13.45) | traps/s=   147550 | patched  98%
cpus=32 idle  fault   | spin 10us    | p50=   159.19 us | p99=   215.78 us | mean=   160.28 us | cpu/trap=  177.91 us (warden   83.00 + stub   94.91) | traps/s=     6235 | patched  63%
cpus=32 idle  fault   | spin 5us     | p50=   144.66 us | p99=   238.67 us | mean=   151.30 us | cpu/trap=  151.58 us (warden   69.02 + stub   82.57) | traps/s=     6605 | patched  64%
cpus=32 idle  fault   | spin 2us     | p50=   135.76 us | p99=   212.65 us | mean=   140.39 us | cpu/trap=  130.73 us (warden   59.36 + stub   71.38) | traps/s=     7118 | patched  67%
cpus=32 idle  fault   | futex        | p50=   135.95 us | p99=   212.96 us | mean=   141.48 us | cpu/trap=  122.47 us (warden   55.70 + stub   66.77) | traps/s=     7062 | patched  67%
cpus=32 idle  fault   | adapt 50us   | p50=     5.18 us | p99=    26.73 us | mean=     6.18 us | cpu/trap=   18.41 us (warden    6.18 + stub   12.23) | traps/s=   160975 | patched  99%
cpus=32 idle  fault   | adapt 20us   | p50=    90.88 us | p99=   178.45 us | mean=    92.39 us | cpu/trap=  106.30 us (warden   65.89 + stub   40.40) | traps/s=    10812 | patched  78%
cpus=32 idle  fault   | adapt 10us   | p50=   137.99 us | p99=   214.82 us | mean=   142.81 us | cpu/trap=  123.90 us (warden   56.08 + stub   67.82) | traps/s=     6998 | patched  67%
cpus=32 idle  fault   | adapt 5us    | p50=   158.76 us | p99=   228.84 us | mean=   160.48 us | cpu/trap=  137.63 us (warden   62.22 + stub   75.42) | traps/s=     6228 | patched  63%
cpus=32 idle  mm      | spin 50us    | p50=     2.45 us | p99=     6.38 us | mean=     2.60 us | cpu/trap=    5.24 us (warden    2.62 + stub    2.62) | traps/s=   380588 | patched   0%
cpus=32 idle  mm      | spin 10us    | p50=     2.18 us | p99=     7.26 us | mean=     2.67 us | cpu/trap=    5.04 us (warden    2.49 + stub    2.55) | traps/s=   370310 | patched   0%
cpus=32 idle  mm      | spin 5us     | p50=    17.49 us | p99=   118.67 us | mean=    27.02 us | cpu/trap=   27.54 us (warden   13.06 + stub   14.48) | traps/s=    36920 | patched   0%
cpus=32 idle  mm      | spin 2us     | p50=    86.61 us | p99=   137.50 us | mean=    79.38 us | cpu/trap=   73.21 us (warden   34.60 + stub   38.60) | traps/s=    12572 | patched   0%
cpus=32 idle  mm      | futex        | p50=    85.06 us | p99=   138.01 us | mean=    81.87 us | cpu/trap=   69.26 us (warden   32.19 + stub   37.06) | traps/s=    12208 | patched   0%
cpus=32 idle  mm      | adapt 50us   | p50=     3.06 us | p99=    27.03 us | mean=     4.14 us | cpu/trap=    7.19 us (warden    3.48 + stub    3.71) | traps/s=   238940 | patched   0%
cpus=32 idle  mm      | adapt 20us   | p50=    10.94 us | p99=   101.44 us | mean=    16.05 us | cpu/trap=   15.45 us (warden    6.75 + stub    8.70) | traps/s=    62095 | patched   0%
cpus=32 idle  mm      | adapt 10us   | p50=    11.00 us | p99=   108.73 us | mean=    16.25 us | cpu/trap=   14.68 us (warden    6.48 + stub    8.21) | traps/s=    61325 | patched   0%
cpus=32 idle  mm      | adapt 5us    | p50=    11.45 us | p99=   128.75 us | mean=    29.63 us | cpu/trap=   26.26 us (warden   12.08 + stub   14.18) | traps/s=    33662 | patched   0%
cpus=32 split tight   | spin 50us    | p50=     0.67 us | p99=     1.42 us | mean=     0.90 us | cpu/trap=    1.48 us (warden    0.74 + stub    0.74) | traps/s=  1077228 | patched 100%
cpus=32 split tight   | spin 10us    | p50=     0.40 us | p99=     1.37 us | mean=     0.84 us | cpu/trap=    1.25 us (warden    0.62 + stub    0.62) | traps/s=  1130842 | patched 100%
cpus=32 split tight   | spin 5us     | p50=     0.40 us | p99=     2.54 us | mean=     1.94 us | cpu/trap=    1.64 us (warden    0.82 + stub    0.82) | traps/s=   506348 | patched 100%
cpus=32 split tight   | spin 2us     | p50=     0.68 us | p99=   119.35 us | mean=    22.69 us | cpu/trap=   19.61 us (warden   10.17 + stub    9.44) | traps/s=    43950 | patched 100%
cpus=32 split tight   | futex        | p50=    82.18 us | p99=   155.31 us | mean=    81.23 us | cpu/trap=   64.66 us (warden   34.40 + stub   30.25) | traps/s=    12288 | patched 100%
cpus=32 split tight   | adapt 50us   | p50=     0.38 us | p99=     1.40 us | mean=     0.55 us | cpu/trap=    1.15 us (warden    0.57 + stub    0.58) | traps/s=  1720645 | patched 100%
cpus=32 split tight   | adapt 20us   | p50=     0.40 us | p99=     1.29 us | mean=     0.66 us | cpu/trap=    1.14 us (warden    0.58 + stub    0.57) | traps/s=  1458228 | patched 100%
cpus=32 split tight   | adapt 10us   | p50=     0.38 us | p99=     1.54 us | mean=     2.83 us | cpu/trap=    1.19 us (warden    0.58 + stub    0.62) | traps/s=   352152 | patched 100%
cpus=32 split tight   | adapt 5us    | p50=     0.38 us | p99=     2.47 us | mean=     2.24 us | cpu/trap=    1.42 us (warden    0.69 + stub    0.72) | traps/s=   434928 | patched 100%
cpus=32 split burst   | spin 50us    | p50=     0.39 us | p99=  3288.00 us | mean=    81.93 us | cpu/trap=   52.66 us (warden    1.90 + stub   50.76) | traps/s=    12320 | patched 100%
cpus=32 split burst   | spin 10us    | p50=     0.43 us | p99=  3325.43 us | mean=    72.66 us | cpu/trap=   54.30 us (warden    1.62 + stub   52.68) | traps/s=    13760 | patched 100%
cpus=32 split burst   | spin 5us     | p50=     0.68 us | p99=  3122.54 us | mean=    63.86 us | cpu/trap=   55.03 us (warden    3.29 + stub   51.74) | traps/s=    15680 | patched 100%
cpus=32 split burst   | spin 2us     | p50=     0.49 us | p99=  3178.11 us | mean=    85.83 us | cpu/trap=   66.82 us (warden   10.72 + stub   56.09) | traps/s=    11680 | patched 100%
cpus=32 split burst   | futex        | p50=    46.46 us | p99=  3229.28 us | mean=   113.65 us | cpu/trap=   90.51 us (warden   25.57 + stub   64.93) | traps/s=     8842 | patched 100%
cpus=32 split burst   | adapt 50us   | p50=     0.48 us | p99=  3213.51 us | mean=    57.82 us | cpu/trap=   55.19 us (warden    2.31 + stub   52.88) | traps/s=    17450 | patched 100%
cpus=32 split burst   | adapt 20us   | p50=     0.71 us | p99=  3212.45 us | mean=    59.75 us | cpu/trap=   54.15 us (warden    2.03 + stub   52.12) | traps/s=    16795 | patched 100%
cpus=32 split burst   | adapt 10us   | p50=     0.38 us | p99=  3296.38 us | mean=    76.41 us | cpu/trap=   55.54 us (warden    2.70 + stub   52.84) | traps/s=    13115 | patched 100%
cpus=32 split burst   | adapt 5us    | p50=    59.64 us | p99=  3075.53 us | mean=   128.25 us | cpu/trap=   86.24 us (warden   23.47 + stub   62.77) | traps/s=     7802 | patched 100%
cpus=32 split mm      | spin 50us    | p50=     3.19 us | p99=    14.53 us | mean=     4.12 us | cpu/trap=    7.07 us (warden    3.52 + stub    3.55) | traps/s=   240368 | patched   0%
cpus=32 split mm      | spin 10us    | p50=     2.77 us | p99=    73.05 us | mean=     4.25 us | cpu/trap=    7.16 us (warden    3.53 + stub    3.63) | traps/s=   232935 | patched   0%
cpus=32 split mm      | spin 5us     | p50=     3.66 us | p99=   144.16 us | mean=    39.82 us | cpu/trap=   39.96 us (warden   19.32 + stub   20.64) | traps/s=    25062 | patched   0%
cpus=32 split mm      | spin 2us     | p50=    20.95 us | p99=   637.83 us | mean=    72.20 us | cpu/trap=   43.62 us (warden   19.84 + stub   23.77) | traps/s=    13968 | patched   0%
cpus=32 split mm      | futex        | p50=    58.15 us | p99=   227.36 us | mean=    70.29 us | cpu/trap=   54.79 us (warden   26.50 + stub   28.29) | traps/s=    14205 | patched   0%
cpus=32 split mm      | adapt 50us   | p50=     3.06 us | p99=    19.04 us | mean=     4.08 us | cpu/trap=    6.95 us (warden    3.43 + stub    3.52) | traps/s=   242550 | patched   0%
cpus=32 split mm      | adapt 20us   | p50=     3.26 us | p99=   105.34 us | mean=    22.58 us | cpu/trap=   12.76 us (warden    5.89 + stub    6.86) | traps/s=    44525 | patched   0%
cpus=32 split mm      | adapt 10us   | p50=     3.44 us | p99=    70.97 us | mean=    24.73 us | cpu/trap=   11.13 us (warden    5.16 + stub    5.97) | traps/s=    40365 | patched   0%
cpus=32 split mm      | adapt 5us    | p50=    24.21 us | p99=  2921.99 us | mean=    83.83 us | cpu/trap=   37.67 us (warden   17.52 + stub   20.15) | traps/s=    11920 | patched   0%
cpus=32 burn  tight   | spin 50us    | p50=   116.52 us | p99= 11928.59 us | mean=   911.14 us | cpu/trap=  121.91 us (warden   61.87 + stub   60.04) | traps/s=     1185 | patched 100%
cpus=32 burn  tight   | spin 10us    | p50=    32.33 us | p99=  7033.05 us | mean=   242.03 us | cpu/trap=   34.30 us (warden   17.66 + stub   16.63) | traps/s=     4212 | patched  99%
cpus=32 burn  tight   | spin 5us     | p50=    18.14 us | p99=    41.40 us | mean=    18.46 us | cpu/trap=   17.33 us (warden    8.65 + stub    8.68) | traps/s=    53998 | patched 100%
cpus=32 burn  tight   | spin 2us     | p50=    10.26 us | p99=    28.40 us | mean=    11.11 us | cpu/trap=   10.90 us (warden    5.45 + stub    5.45) | traps/s=    89580 | patched 100%
cpus=32 burn  tight   | futex        | p50=     5.50 us | p99=    13.90 us | mean=     6.61 us | cpu/trap=    6.13 us (warden    3.10 + stub    3.03) | traps/s=   150172 | patched 100%
cpus=32 burn  tight   | adapt 50us   | p50=     7.75 us | p99=    27.92 us | mean=    22.76 us | cpu/trap=    9.17 us (warden    4.82 + stub    4.36) | traps/s=    43848 | patched 100%
cpus=32 burn  tight   | adapt 20us   | p50=     6.11 us | p99=    26.09 us | mean=    14.40 us | cpu/trap=    7.21 us (warden    3.68 + stub    3.53) | traps/s=    69208 | patched 100%
cpus=32 burn  tight   | adapt 10us   | p50=     6.08 us | p99=    15.14 us | mean=     8.08 us | cpu/trap=    6.66 us (warden    3.40 + stub    3.26) | traps/s=   123565 | patched 100%
cpus=32 burn  tight   | adapt 5us    | p50=    10.50 us | p99=    40.73 us | mean=    40.02 us | cpu/trap=   11.07 us (warden    5.90 + stub    5.17) | traps/s=    25688 | patched 100%
cpus=32 burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    40.31 us | cpu/trap=    9.90 us (children rusage minus a noop run)
cpus=32 pack  tight   | spin 50us    | p50=     0.38 us | p99=  1356.36 us | mean=    80.79 us | cpu/trap=   17.68 us (warden    8.87 + stub    8.81) | traps/s=   793685 | patched  92%
cpus=32 pack  tight   | spin 10us    | p50=    30.07 us | p99=   475.70 us | mean=    85.96 us | cpu/trap=   20.37 us (warden   10.34 + stub   10.03) | traps/s=   745108 | patched  95%
cpus=32 pack  tight   | spin 5us     | p50=    22.45 us | p99=   415.92 us | mean=    88.04 us | cpu/trap=   18.26 us (warden    9.26 + stub    8.99) | traps/s=   727342 | patched  96%
cpus=32 pack  tight   | spin 2us     | p50=    26.88 us | p99=   294.76 us | mean=    67.81 us | cpu/trap=   14.14 us (warden    7.25 + stub    6.89) | traps/s=   945368 | patched  97%
cpus=32 pack  tight   | futex        | p50=     9.47 us | p99=   393.85 us | mean=    61.63 us | cpu/trap=    9.89 us (warden    5.15 + stub    4.74) | traps/s=  1039740 | patched  97%
cpus=32 pack  tight   | adapt 50us   | p50=    31.30 us | p99=   385.06 us | mean=    73.51 us | cpu/trap=   11.22 us (warden    5.89 + stub    5.32) | traps/s=   871722 | patched  94%
cpus=32 pack  tight   | adapt 20us   | p50=    26.76 us | p99=   252.75 us | mean=    58.12 us | cpu/trap=   10.97 us (warden    5.76 + stub    5.21) | traps/s=  1101038 | patched  96%
cpus=32 pack  tight   | adapt 10us   | p50=    30.73 us | p99=   192.32 us | mean=    54.11 us | cpu/trap=   10.75 us (warden    5.69 + stub    5.06) | traps/s=  1182358 | patched  97%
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
cpus=1  idle  tight   | spin 5us     | p50=    18.21 us | p99=    40.79 us | mean=    17.66 us | cpu/trap=   17.60 us (warden    8.83 + stub    8.78) | traps/s=    56448 | patched 100%
cpus=1  idle  tight   | spin 2us     | p50=    10.66 us | p99=    31.00 us | mean=    11.60 us | cpu/trap=   11.22 us (warden    5.64 + stub    5.58) | traps/s=    85835 | patched 100%
cpus=1  idle  tight   | futex        | p50=     6.67 us | p99=    25.05 us | mean=     7.66 us | cpu/trap=    7.43 us (warden    3.75 + stub    3.68) | traps/s=   129612 | patched 100%
cpus=1  idle  tight   | adapt 50us   | p50=     6.65 us | p99=    54.12 us | mean=     8.58 us | cpu/trap=    7.81 us (warden    3.94 + stub    3.88) | traps/s=   115812 | patched 100%
cpus=1  idle  tight   | adapt 20us   | p50=     6.62 us | p99=    32.22 us | mean=     7.85 us | cpu/trap=    7.58 us (warden    3.85 + stub    3.73) | traps/s=   126492 | patched 100%
cpus=1  idle  tight   | adapt 10us   | p50=     6.90 us | p99=    21.73 us | mean=     7.78 us | cpu/trap=    7.71 us (warden    3.91 + stub    3.80) | traps/s=   127640 | patched 100%
cpus=1  idle  tight   | adapt 5us    | p50=     6.92 us | p99=    26.59 us | mean=     7.69 us | cpu/trap=    7.69 us (warden    3.88 + stub    3.81) | traps/s=   129200 | patched 100%
cpus=1  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    13.19 us | cpu/trap=    6.19 us (children rusage minus a noop run)
cpus=1  idle  compute | spin 50us    | p50=   358.47 us | p99=   636.00 us | mean=   382.58 us | cpu/trap=  375.88 us (warden   61.36 + stub  314.52) | traps/s=     2615 | patched  99%
cpus=1  idle  compute | spin 10us    | p50=   336.14 us | p99=  2507.25 us | mean=   409.54 us | cpu/trap=  346.13 us (warden   22.71 + stub  323.41) | traps/s=     2442 | patched  99%
cpus=1  idle  compute | spin 5us     | p50=   318.79 us | p99=  3680.54 us | mean=   395.13 us | cpu/trap=  330.56 us (warden   17.27 + stub  313.29) | traps/s=     2530 | patched  99%
cpus=1  idle  compute | spin 2us     | p50=   324.79 us | p99=   960.36 us | mean=   371.16 us | cpu/trap=  330.30 us (warden   13.98 + stub  316.32) | traps/s=     2695 | patched  99%
cpus=1  idle  compute | futex        | p50=   350.49 us | p99=  2127.36 us | mean=   432.87 us | cpu/trap=  354.92 us (warden   12.56 + stub  342.36) | traps/s=     2310 | patched  98%
cpus=1  idle  compute | adapt 50us   | p50=   325.64 us | p99=   932.79 us | mean=   356.51 us | cpu/trap=  333.55 us (warden   13.16 + stub  320.39) | traps/s=     2805 | patched  99%
cpus=1  idle  compute | adapt 20us   | p50=   330.61 us | p99=   456.96 us | mean=   336.59 us | cpu/trap=  336.47 us (warden   11.78 + stub  324.68) | traps/s=     2972 | patched  99%
cpus=1  idle  compute | adapt 10us   | p50=   320.93 us | p99=   439.36 us | mean=   327.55 us | cpu/trap=  327.55 us (warden   11.13 + stub  316.42) | traps/s=     3052 | patched  99%
cpus=1  idle  compute | adapt 5us    | p50=   316.76 us | p99=   698.98 us | mean=   349.70 us | cpu/trap=  335.68 us (warden   10.16 + stub  325.52) | traps/s=     2860 | patched  99%
cpus=1  idle  burst   | spin 50us    | p50=   108.03 us | p99=  3033.79 us | mean=   136.11 us | cpu/trap=  136.01 us (warden   55.95 + stub   80.05) | traps/s=     7360 | patched 100%
cpus=1  idle  burst   | spin 10us    | p50=    19.20 us | p99=  2877.89 us | mean=    69.77 us | cpu/trap=   69.42 us (warden   14.88 + stub   54.55) | traps/s=    14400 | patched 100%
cpus=1  idle  burst   | spin 5us     | p50=    12.84 us | p99=  2278.20 us | mean=    51.65 us | cpu/trap=   51.70 us (warden    9.51 + stub   42.19) | traps/s=    19360 | patched 100%
cpus=1  idle  burst   | spin 2us     | p50=     8.47 us | p99=  2173.44 us | mean=    46.26 us | cpu/trap=   46.32 us (warden    6.24 + stub   40.07) | traps/s=    21600 | patched 100%
cpus=1  idle  burst   | futex        | p50=     6.01 us | p99=  2141.48 us | mean=    43.48 us | cpu/trap=   43.52 us (warden    3.97 + stub   39.55) | traps/s=    23040 | patched 100%
cpus=1  idle  burst   | adapt 50us   | p50=     6.02 us | p99=  2124.85 us | mean=    42.23 us | cpu/trap=   42.18 us (warden    3.97 + stub   38.22) | traps/s=    23680 | patched 100%
cpus=1  idle  burst   | adapt 20us   | p50=     7.32 us | p99=  2560.54 us | mean=    50.32 us | cpu/trap=   50.15 us (warden    4.31 + stub   45.83) | traps/s=    19858 | patched 100%
cpus=1  idle  burst   | adapt 10us   | p50=     5.79 us | p99=  2068.61 us | mean=    40.31 us | cpu/trap=   40.35 us (warden    3.72 + stub   36.64) | traps/s=    24782 | patched 100%
cpus=1  idle  burst   | adapt 5us    | p50=     5.79 us | p99=  2053.37 us | mean=    40.07 us | cpu/trap=   40.08 us (warden    3.62 + stub   36.47) | traps/s=    24962 | patched 100%
cpus=1  idle  wblock  | spin 50us    | p50=   107.04 us | p99=   131.24 us | mean=   104.68 us | cpu/trap=  104.92 us (warden   52.44 + stub   52.48) | traps/s=     7180 | patched 100%
cpus=1  idle  wblock  | spin 10us    | p50=    26.78 us | p99=    69.31 us | mean=    28.90 us | cpu/trap=   26.29 us (warden   13.08 + stub   13.21) | traps/s=    16000 | patched 100%
cpus=1  idle  wblock  | spin 5us     | p50=    16.79 us | p99=    63.87 us | mean=    19.70 us | cpu/trap=   17.49 us (warden    8.93 + stub    8.56) | traps/s=    17950 | patched 100%
cpus=1  idle  wblock  | spin 2us     | p50=    10.22 us | p99=    40.04 us | mean=    13.74 us | cpu/trap=   11.65 us (warden    6.01 + stub    5.64) | traps/s=    20640 | patched 100%
cpus=1  idle  wblock  | futex        | p50=     6.20 us | p99=    36.09 us | mean=    14.36 us | cpu/trap=    7.78 us (warden    4.18 + stub    3.61) | traps/s=    19958 | patched 100%
cpus=1  idle  wblock  | adapt 50us   | p50=     6.20 us | p99=    25.83 us | mean=    10.21 us | cpu/trap=    7.49 us (warden    4.04 + stub    3.45) | traps/s=    21950 | patched 100%
cpus=1  idle  wblock  | adapt 20us   | p50=     6.58 us | p99=   106.19 us | mean=    16.02 us | cpu/trap=    8.63 us (warden    4.81 + stub    3.82) | traps/s=    20000 | patched 100%
cpus=1  idle  wblock  | adapt 10us   | p50=     6.65 us | p99=    80.99 us | mean=    11.99 us | cpu/trap=    8.27 us (warden    4.43 + stub    3.83) | traps/s=    21482 | patched 100%
cpus=1  idle  wblock  | adapt 5us    | p50=     6.69 us | p99=   143.64 us | mean=    14.92 us | cpu/trap=    8.46 us (warden    4.57 + stub    3.89) | traps/s=    20622 | patched 100%
cpus=1  idle  fault   | spin 50us    | p50=   248.28 us | p99=   650.18 us | mean=   262.72 us | cpu/trap=  249.46 us (warden  117.93 + stub  131.53) | traps/s=     3805 | patched  36%
cpus=1  idle  fault   | spin 10us    | p50=    70.62 us | p99=   142.29 us | mean=    74.90 us | cpu/trap=   74.55 us (warden   32.73 + stub   41.83) | traps/s=    13342 | patched  82%
cpus=1  idle  fault   | spin 5us     | p50=    48.03 us | p99=   119.28 us | mean=    51.13 us | cpu/trap=   50.75 us (warden   20.09 + stub   30.66) | traps/s=    19535 | patched  88%
cpus=1  idle  fault   | spin 2us     | p50=    39.00 us | p99=    90.16 us | mean=    41.36 us | cpu/trap=   41.26 us (warden   16.45 + stub   24.81) | traps/s=    24140 | patched  90%
cpus=1  idle  fault   | futex        | p50=    33.09 us | p99=   165.00 us | mean=    39.17 us | cpu/trap=   35.56 us (warden   13.99 + stub   21.57) | traps/s=    25495 | patched  91%
cpus=1  idle  fault   | adapt 50us   | p50=    33.29 us | p99=    81.02 us | mean=    35.15 us | cpu/trap=   34.89 us (warden   13.79 + stub   21.10) | traps/s=    28398 | patched  92%
cpus=1  idle  fault   | adapt 20us   | p50=    33.15 us | p99=    80.59 us | mean=    35.49 us | cpu/trap=   35.40 us (warden   13.91 + stub   21.49) | traps/s=    28130 | patched  92%
cpus=1  idle  fault   | adapt 10us   | p50=    32.56 us | p99=    86.22 us | mean=    35.99 us | cpu/trap=   34.80 us (warden   13.58 + stub   21.22) | traps/s=    27740 | patched  92%
cpus=1  idle  fault   | adapt 5us    | p50=    31.74 us | p99=    78.68 us | mean=    33.94 us | cpu/trap=   33.72 us (warden   13.36 + stub   20.36) | traps/s=    29415 | patched  92%
cpus=1  idle  mm      | spin 50us    | p50=   116.90 us | p99=   180.53 us | mean=   115.19 us | cpu/trap=  114.71 us (warden   57.30 + stub   57.40) | traps/s=     8678 | patched   0%
cpus=1  idle  mm      | spin 10us    | p50=    32.35 us | p99=    62.54 us | mean=    31.03 us | cpu/trap=   30.99 us (warden   15.19 + stub   15.80) | traps/s=    32178 | patched   0%
cpus=1  idle  mm      | spin 5us     | p50=    21.48 us | p99=    56.61 us | mean=    22.24 us | cpu/trap=   22.09 us (warden   10.67 + stub   11.42) | traps/s=    44842 | patched   0%
cpus=1  idle  mm      | spin 2us     | p50=    14.46 us | p99=    42.33 us | mean=    15.83 us | cpu/trap=   15.90 us (warden    7.48 + stub    8.42) | traps/s=    62892 | patched   0%
cpus=1  idle  mm      | futex        | p50=    11.24 us | p99=    37.77 us | mean=    13.64 us | cpu/trap=   12.45 us (warden    5.46 + stub    6.99) | traps/s=    73008 | patched   0%
cpus=1  idle  mm      | adapt 50us   | p50=    11.28 us | p99=    51.63 us | mean=    13.91 us | cpu/trap=   12.95 us (warden    5.65 + stub    7.30) | traps/s=    71612 | patched   0%
cpus=1  idle  mm      | adapt 20us   | p50=    11.51 us | p99=    69.83 us | mean=    15.28 us | cpu/trap=   13.07 us (warden    5.68 + stub    7.39) | traps/s=    65202 | patched   0%
cpus=1  idle  mm      | adapt 10us   | p50=    11.19 us | p99=    94.20 us | mean=    17.29 us | cpu/trap=   12.98 us (warden    5.63 + stub    7.35) | traps/s=    57658 | patched   0%
cpus=1  idle  mm      | adapt 5us    | p50=    10.87 us | p99=    56.85 us | mean=    14.09 us | cpu/trap=   12.41 us (warden    5.41 + stub    7.01) | traps/s=    70685 | patched   0%
cpus=1  burn  tight   | spin 50us    | p50=   114.68 us | p99=  6020.85 us | mean=   316.17 us | cpu/trap=  109.28 us (warden   55.76 + stub   53.52) | traps/s=     3162 | patched  99%
cpus=1  burn  tight   | spin 10us    | p50=    32.84 us | p99=  3254.37 us | mean=    92.96 us | cpu/trap=   32.66 us (warden   16.33 + stub   16.33) | traps/s=    10750 | patched 100%
cpus=1  burn  tight   | spin 5us     | p50=    22.68 us | p99=   162.81 us | mean=    63.32 us | cpu/trap=   22.31 us (warden   11.25 + stub   11.06) | traps/s=    15780 | patched 100%
cpus=1  burn  tight   | spin 2us     | p50=    16.66 us | p99=   169.72 us | mean=    55.11 us | cpu/trap=   17.09 us (warden    8.84 + stub    8.24) | traps/s=    18135 | patched 100%
cpus=1  burn  tight   | futex        | p50=    12.26 us | p99=    53.10 us | mean=    36.05 us | cpu/trap=   12.66 us (warden    6.73 + stub    5.93) | traps/s=    27698 | patched 100%
cpus=1  burn  tight   | adapt 50us   | p50=    12.23 us | p99=    41.58 us | mean=    35.77 us | cpu/trap=   12.57 us (warden    6.72 + stub    5.85) | traps/s=    27918 | patched 100%
cpus=1  burn  tight   | adapt 20us   | p50=    12.36 us | p99=   547.41 us | mean=    35.85 us | cpu/trap=   12.87 us (warden    6.83 + stub    6.04) | traps/s=    27855 | patched 100%
cpus=1  burn  tight   | adapt 10us   | p50=    12.62 us | p99=   562.93 us | mean=    40.03 us | cpu/trap=   12.63 us (warden    6.70 + stub    5.93) | traps/s=    24948 | patched 100%
cpus=1  burn  tight   | adapt 5us    | p50=    13.20 us | p99=    41.17 us | mean=    39.95 us | cpu/trap=   13.97 us (warden    7.29 + stub    6.68) | traps/s=    25095 | patched 100%
cpus=1  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    57.47 us | cpu/trap=   19.07 us (children rusage minus a noop run)
cpus=1  pack  tight   | spin 50us    | p50=   232.61 us | p99=   579.81 us | mean=   248.11 us | cpu/trap=  119.95 us (warden   60.56 + stub   59.39) | traps/s=     8060 | patched  99%
cpus=1  pack  tight   | spin 10us    | p50=    63.96 us | p99=   120.98 us | mean=    65.88 us | cpu/trap=   32.98 us (warden   16.76 + stub   16.22) | traps/s=    30330 | patched 100%
cpus=1  pack  tight   | spin 5us     | p50=    43.04 us | p99=    95.96 us | mean=    44.85 us | cpu/trap=   22.41 us (warden   11.43 + stub   10.98) | traps/s=    44528 | patched 100%
cpus=1  pack  tight   | spin 2us     | p50=    29.41 us | p99=    70.89 us | mean=    31.53 us | cpu/trap=   15.30 us (warden    7.94 + stub    7.37) | traps/s=    63330 | patched 100%
cpus=1  pack  tight   | futex        | p50=    22.04 us | p99=    63.71 us | mean=    23.07 us | cpu/trap=   11.50 us (warden    6.05 + stub    5.45) | traps/s=    86470 | patched 100%
cpus=1  pack  tight   | adapt 50us   | p50=    21.20 us | p99=    60.73 us | mean=    22.50 us | cpu/trap=   11.23 us (warden    5.89 + stub    5.33) | traps/s=    88672 | patched 100%
cpus=1  pack  tight   | adapt 20us   | p50=    20.67 us | p99=    57.01 us | mean=    21.78 us | cpu/trap=   10.89 us (warden    5.72 + stub    5.18) | traps/s=    91630 | patched 100%
cpus=1  pack  tight   | adapt 10us   | p50=    19.16 us | p99=    52.27 us | mean=    20.47 us | cpu/trap=   10.22 us (warden    5.39 + stub    4.83) | traps/s=    97460 | patched 100%
cpus=1  pack  tight   | adapt 5us    | p50=    19.78 us | p99=    54.79 us | mean=    21.14 us | cpu/trap=   10.43 us (warden    5.49 + stub    4.94) | traps/s=    94365 | patched 100%
cpus=1  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    30.78 us | cpu/trap=   11.55 us (children rusage minus a noop run)
cpus=1  done | loadavg 59.47 50.51 64.86
--- 2 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] ---
cpus=2  idle  tight   | spin 50us    | p50=     0.37 us | p99=     1.46 us | mean=     1.02 us | cpu/trap=    1.61 us (warden    0.81 + stub    0.80) | traps/s=   947260 | patched 100%
cpus=2  idle  tight   | spin 10us    | p50=     0.41 us | p99=     2.39 us | mean=     0.89 us | cpu/trap=    1.45 us (warden    0.73 + stub    0.72) | traps/s=  1075845 | patched 100%
cpus=2  idle  tight   | spin 5us     | p50=     0.67 us | p99=    96.85 us | mean=     6.40 us | cpu/trap=    6.41 us (warden    3.24 + stub    3.17) | traps/s=   155208 | patched 100%
cpus=2  idle  tight   | spin 2us     | p50=     8.94 us | p99=   108.98 us | mean=    15.48 us | cpu/trap=   14.40 us (warden    7.40 + stub    7.00) | traps/s=    64378 | patched 100%
cpus=2  idle  tight   | futex        | p50=     7.00 us | p99=   117.03 us | mean=    14.92 us | cpu/trap=   12.87 us (warden    6.60 + stub    6.26) | traps/s=    66735 | patched 100%
cpus=2  idle  tight   | adapt 50us   | p50=     6.54 us | p99=    64.86 us | mean=     7.55 us | cpu/trap=    7.53 us (warden    3.83 + stub    3.69) | traps/s=   131488 | patched 100%
cpus=2  idle  tight   | adapt 20us   | p50=     7.10 us | p99=   142.26 us | mean=    24.68 us | cpu/trap=   20.67 us (warden   10.43 + stub   10.23) | traps/s=    40398 | patched 100%
cpus=2  idle  tight   | adapt 10us   | p50=     6.90 us | p99=   116.83 us | mean=    15.35 us | cpu/trap=   13.33 us (warden    6.83 + stub    6.50) | traps/s=    64872 | patched 100%
cpus=2  idle  tight   | adapt 5us    | p50=     7.02 us | p99=   105.21 us | mean=    14.37 us | cpu/trap=   12.72 us (warden    6.56 + stub    6.16) | traps/s=    69285 | patched 100%
cpus=2  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     5.80 us | cpu/trap=   11.35 us (children rusage minus a noop run)
cpus=2  idle  compute | spin 50us    | p50=   370.68 us | p99=   710.08 us | mean=   390.53 us | cpu/trap=  405.99 us (warden   66.05 + stub  339.94) | traps/s=     2560 | patched  99%
cpus=2  idle  compute | spin 10us    | p50=   357.25 us | p99=   709.26 us | mean=   371.61 us | cpu/trap=  360.20 us (warden   34.22 + stub  325.98) | traps/s=     2690 | patched  99%
cpus=2  idle  compute | spin 5us     | p50=   363.23 us | p99=   645.95 us | mean=   368.89 us | cpu/trap=  357.96 us (warden   33.47 + stub  324.49) | traps/s=     2710 | patched  99%
cpus=2  idle  compute | spin 2us     | p50=   366.22 us | p99=   561.24 us | mean=   369.66 us | cpu/trap=  360.24 us (warden   24.62 + stub  335.62) | traps/s=     2705 | patched  99%
cpus=2  idle  compute | futex        | p50=   300.46 us | p99=   624.57 us | mean=   324.73 us | cpu/trap=  317.89 us (warden   12.31 + stub  305.58) | traps/s=     3080 | patched  99%
cpus=2  idle  compute | adapt 50us   | p50=   308.64 us | p99=   563.41 us | mean=   331.30 us | cpu/trap=  321.72 us (warden   11.35 + stub  310.37) | traps/s=     3018 | patched  99%
cpus=2  idle  compute | adapt 20us   | p50=   339.38 us | p99=   582.03 us | mean=   354.96 us | cpu/trap=  347.30 us (warden   14.80 + stub  332.50) | traps/s=     2818 | patched  99%
cpus=2  idle  compute | adapt 10us   | p50=   315.58 us | p99=   511.64 us | mean=   332.22 us | cpu/trap=  325.99 us (warden   12.85 + stub  313.14) | traps/s=     3010 | patched  99%
cpus=2  idle  compute | adapt 5us    | p50=   331.04 us | p99=   519.79 us | mean=   342.12 us | cpu/trap=  336.25 us (warden   20.67 + stub  315.58) | traps/s=     2922 | patched  99%
cpus=2  idle  burst   | spin 50us    | p50=    18.95 us | p99=  3141.41 us | mean=    91.67 us | cpu/trap=   91.48 us (warden   28.35 + stub   63.13) | traps/s=    10950 | patched 100%
cpus=2  idle  burst   | spin 10us    | p50=     0.59 us | p99=  2531.36 us | mean=    52.02 us | cpu/trap=   52.91 us (warden    3.88 + stub   49.03) | traps/s=    19208 | patched 100%
cpus=2  idle  burst   | spin 5us     | p50=    14.29 us | p99=  2802.51 us | mean=    72.48 us | cpu/trap=   70.63 us (warden   12.93 + stub   57.70) | traps/s=    13785 | patched 100%
cpus=2  idle  burst   | spin 2us     | p50=    10.91 us | p99=  2934.26 us | mean=    72.00 us | cpu/trap=   67.83 us (warden   11.16 + stub   56.67) | traps/s=    13920 | patched 100%
cpus=2  idle  burst   | futex        | p50=     8.66 us | p99=  3085.39 us | mean=    70.65 us | cpu/trap=   64.07 us (warden    8.88 + stub   55.19) | traps/s=    14140 | patched 100%
cpus=2  idle  burst   | adapt 50us   | p50=     8.62 us | p99=  3191.52 us | mean=    66.87 us | cpu/trap=   59.81 us (warden    5.71 + stub   54.11) | traps/s=    15040 | patched 100%
cpus=2  idle  burst   | adapt 20us   | p50=     8.52 us | p99=  3077.98 us | mean=    63.88 us | cpu/trap=   57.55 us (warden    5.64 + stub   51.91) | traps/s=    15640 | patched 100%
cpus=2  idle  burst   | adapt 10us   | p50=     8.57 us | p99=  3068.95 us | mean=    62.75 us | cpu/trap=   58.46 us (warden    5.58 + stub   52.88) | traps/s=    16000 | patched 100%
cpus=2  idle  burst   | adapt 5us    | p50=     8.83 us | p99=  3058.90 us | mean=    69.60 us | cpu/trap=   58.45 us (warden    5.85 + stub   52.60) | traps/s=    14438 | patched 100%
cpus=2  idle  wblock  | spin 50us    | p50=   111.37 us | p99=   291.70 us | mean=   104.39 us | cpu/trap=   91.32 us (warden   45.60 + stub   45.73) | traps/s=     6902 | patched  99%
cpus=2  idle  wblock  | spin 10us    | p50=    29.71 us | p99=   324.50 us | mean=    36.77 us | cpu/trap=   29.15 us (warden   14.78 + stub   14.37) | traps/s=    14238 | patched 100%
cpus=2  idle  wblock  | spin 5us     | p50=    19.53 us | p99=   200.67 us | mean=    31.41 us | cpu/trap=   20.26 us (warden   10.35 + stub    9.91) | traps/s=    15192 | patched 100%
cpus=2  idle  wblock  | spin 2us     | p50=    11.11 us | p99=    73.78 us | mean=    22.42 us | cpu/trap=   13.41 us (warden    7.01 + stub    6.39) | traps/s=    14530 | patched 100%
cpus=2  idle  wblock  | futex        | p50=     6.79 us | p99=    59.25 us | mean=    11.61 us | cpu/trap=    8.68 us (warden    4.66 + stub    4.02) | traps/s=    20825 | patched 100%
cpus=2  idle  wblock  | adapt 50us   | p50=     6.64 us | p99=    37.66 us | mean=     8.94 us | cpu/trap=    8.46 us (warden    4.42 + stub    4.04) | traps/s=    23528 | patched 100%
cpus=2  idle  wblock  | adapt 20us   | p50=     6.73 us | p99=    26.57 us | mean=     8.34 us | cpu/trap=    8.27 us (warden    4.38 + stub    3.89) | traps/s=    24160 | patched 100%
cpus=2  idle  wblock  | adapt 10us   | p50=     6.72 us | p99=    30.76 us | mean=     8.76 us | cpu/trap=    8.31 us (warden    4.41 + stub    3.89) | traps/s=    23040 | patched 100%
cpus=2  idle  wblock  | adapt 5us    | p50=     6.89 us | p99=    86.30 us | mean=    11.72 us | cpu/trap=    8.68 us (warden    4.60 + stub    4.07) | traps/s=    22260 | patched 100%
cpus=2  idle  fault   | spin 50us    | p50=   237.38 us | p99=   654.88 us | mean=   237.21 us | cpu/trap=  236.33 us (warden  102.13 + stub  134.19) | traps/s=     4215 | patched  43%
cpus=2  idle  fault   | spin 10us    | p50=    73.47 us | p99=   177.53 us | mean=    82.00 us | cpu/trap=   79.75 us (warden   34.92 + stub   44.82) | traps/s=    12185 | patched  81%
cpus=2  idle  fault   | spin 5us     | p50=    48.82 us | p99=   119.82 us | mean=    52.97 us | cpu/trap=   52.33 us (warden   20.54 + stub   31.79) | traps/s=    18858 | patched  88%
cpus=2  idle  fault   | spin 2us     | p50=    38.41 us | p99=   122.69 us | mean=    42.32 us | cpu/trap=   42.23 us (warden   16.88 + stub   25.35) | traps/s=    23602 | patched  90%
cpus=2  idle  fault   | futex        | p50=    32.60 us | p99=   111.12 us | mean=    39.48 us | cpu/trap=   38.51 us (warden   15.15 + stub   23.36) | traps/s=    25285 | patched  91%
cpus=2  idle  fault   | adapt 50us   | p50=    32.92 us | p99=   103.17 us | mean=    35.94 us | cpu/trap=   35.45 us (warden   14.17 + stub   21.27) | traps/s=    27785 | patched  92%
cpus=2  idle  fault   | adapt 20us   | p50=    33.64 us | p99=   468.78 us | mean=    58.80 us | cpu/trap=   49.98 us (warden   20.67 + stub   29.30) | traps/s=    16985 | patched  87%
cpus=2  idle  fault   | adapt 10us   | p50=    32.64 us | p99=   231.68 us | mean=    47.94 us | cpu/trap=   43.92 us (warden   18.13 + stub   25.79) | traps/s=    20830 | patched  89%
cpus=2  idle  fault   | adapt 5us    | p50=    31.74 us | p99=    97.51 us | mean=    35.78 us | cpu/trap=   34.87 us (warden   13.61 + stub   21.26) | traps/s=    27900 | patched  92%
cpus=2  idle  mm      | spin 50us    | p50=   116.03 us | p99=   256.03 us | mean=   106.91 us | cpu/trap=   97.13 us (warden   48.48 + stub   48.64) | traps/s=     9350 | patched   0%
cpus=2  idle  mm      | spin 10us    | p50=    22.11 us | p99=    88.33 us | mean=    19.99 us | cpu/trap=   21.36 us (warden   10.42 + stub   10.94) | traps/s=    49912 | patched   0%
cpus=2  idle  mm      | spin 5us     | p50=    21.41 us | p99=    52.10 us | mean=    21.81 us | cpu/trap=   21.78 us (warden   10.54 + stub   11.24) | traps/s=    45718 | patched   0%
cpus=2  idle  mm      | spin 2us     | p50=    14.88 us | p99=   119.78 us | mean=    24.93 us | cpu/trap=   22.39 us (warden   10.44 + stub   11.95) | traps/s=    40002 | patched   0%
cpus=2  idle  mm      | futex        | p50=    12.04 us | p99=    41.30 us | mean=    13.72 us | cpu/trap=   13.38 us (warden    5.87 + stub    7.50) | traps/s=    72605 | patched   0%
cpus=2  idle  mm      | adapt 50us   | p50=     3.31 us | p99=    29.17 us | mean=     5.99 us | cpu/trap=    8.34 us (warden    3.96 + stub    4.38) | traps/s=   165802 | patched   0%
cpus=2  idle  mm      | adapt 20us   | p50=    11.25 us | p99=    95.31 us | mean=    14.55 us | cpu/trap=   13.83 us (warden    6.07 + stub    7.76) | traps/s=    68480 | patched   0%
cpus=2  idle  mm      | adapt 10us   | p50=    11.50 us | p99=    92.55 us | mean=    15.55 us | cpu/trap=   13.40 us (warden    5.79 + stub    7.61) | traps/s=    64090 | patched   0%
cpus=2  idle  mm      | adapt 5us    | p50=    11.30 us | p99=    46.94 us | mean=    13.42 us | cpu/trap=   12.80 us (warden    5.54 + stub    7.26) | traps/s=    74260 | patched   0%
cpus=2  split tight   | spin 50us    | p50=     0.66 us | p99=     2.41 us | mean=     1.41 us | cpu/trap=    1.65 us (warden    0.82 + stub    0.82) | traps/s=   692102 | patched 100%
cpus=2  split tight   | spin 10us    | p50=     0.86 us | p99=     2.71 us | mean=     1.83 us | cpu/trap=    2.17 us (warden    1.09 + stub    1.08) | traps/s=   534378 | patched 100%
cpus=2  split tight   | spin 5us     | p50=     0.36 us | p99=     1.85 us | mean=     1.01 us | cpu/trap=    1.30 us (warden    0.63 + stub    0.67) | traps/s=   944920 | patched 100%
cpus=2  split tight   | spin 2us     | p50=     0.38 us | p99=    23.84 us | mean=     1.48 us | cpu/trap=    1.92 us (warden    0.98 + stub    0.94) | traps/s=   660592 | patched 100%
cpus=2  split tight   | futex        | p50=    20.90 us | p99=   202.79 us | mean=    32.80 us | cpu/trap=   32.28 us (warden   16.92 + stub   15.35) | traps/s=    30435 | patched 100%
cpus=2  split tight   | adapt 50us   | p50=     0.67 us | p99=     2.13 us | mean=     1.63 us | cpu/trap=    1.72 us (warden    0.85 + stub    0.87) | traps/s=   599220 | patched 100%
cpus=2  split tight   | adapt 20us   | p50=     0.38 us | p99=     1.95 us | mean=     1.45 us | cpu/trap=    1.45 us (warden    0.72 + stub    0.73) | traps/s=   660482 | patched 100%
cpus=2  split tight   | adapt 10us   | p50=     0.37 us | p99=     2.10 us | mean=     0.98 us | cpu/trap=    1.26 us (warden    0.64 + stub    0.62) | traps/s=   984088 | patched 100%
cpus=2  split tight   | adapt 5us    | p50=     0.39 us | p99=    59.50 us | mean=     3.93 us | cpu/trap=    2.61 us (warden    1.34 + stub    1.27) | traps/s=   251648 | patched 100%
cpus=2  split burst   | spin 50us    | p50=     0.65 us | p99=  3141.49 us | mean=    59.41 us | cpu/trap=   53.45 us (warden    2.41 + stub   51.04) | traps/s=    16960 | patched 100%
cpus=2  split burst   | spin 10us    | p50=     0.41 us | p99=  3259.67 us | mean=    62.69 us | cpu/trap=   53.57 us (warden    1.93 + stub   51.64) | traps/s=    16005 | patched 100%
cpus=2  split burst   | spin 5us     | p50=     0.58 us | p99=  3288.72 us | mean=    77.20 us | cpu/trap=   64.98 us (warden    7.46 + stub   57.52) | traps/s=    12960 | patched 100%
cpus=2  split burst   | spin 2us     | p50=    80.25 us | p99=  3171.57 us | mean=   116.25 us | cpu/trap=  104.41 us (warden   28.34 + stub   76.06) | traps/s=     8592 | patched 100%
cpus=2  split burst   | futex        | p50=    72.34 us | p99=  4549.58 us | mean=   235.93 us | cpu/trap=  115.89 us (warden   35.92 + stub   79.97) | traps/s=     4235 | patched  99%
cpus=2  split burst   | adapt 50us   | p50=     0.66 us | p99=  2969.89 us | mean=    50.59 us | cpu/trap=   50.60 us (warden    2.28 + stub   48.32) | traps/s=    19840 | patched 100%
cpus=2  split burst   | adapt 20us   | p50=     0.49 us | p99=  3068.52 us | mean=    51.44 us | cpu/trap=   52.69 us (warden    1.92 + stub   50.77) | traps/s=    19520 | patched 100%
cpus=2  split burst   | adapt 10us   | p50=    56.40 us | p99=  3140.99 us | mean=   117.27 us | cpu/trap=  104.33 us (warden   37.84 + stub   66.50) | traps/s=     8518 | patched 100%
cpus=2  split burst   | adapt 5us    | p50=    56.50 us | p99=  3054.76 us | mean=   110.40 us | cpu/trap=  107.97 us (warden   39.94 + stub   68.03) | traps/s=     9045 | patched 100%
cpus=2  split mm      | spin 50us    | p50=     3.17 us | p99=    21.03 us | mean=     4.06 us | cpu/trap=    7.39 us (warden    3.67 + stub    3.73) | traps/s=   243792 | patched   0%
cpus=2  split mm      | spin 10us    | p50=     3.16 us | p99=   116.69 us | mean=     8.20 us | cpu/trap=   11.20 us (warden    5.43 + stub    5.77) | traps/s=   121218 | patched   0%
cpus=2  split mm      | spin 5us     | p50=     3.05 us | p99=    92.78 us | mean=     9.23 us | cpu/trap=    9.82 us (warden    4.75 + stub    5.07) | traps/s=   107892 | patched   0%
cpus=2  split mm      | spin 2us     | p50=    25.45 us | p99=   292.86 us | mean=    43.77 us | cpu/trap=   43.83 us (warden   21.38 + stub   22.45) | traps/s=    22832 | patched   0%
cpus=2  split mm      | futex        | p50=    57.76 us | p99=  1619.76 us | mean=   115.87 us | cpu/trap=   57.97 us (warden   25.06 + stub   32.91) | traps/s=     8645 | patched   0%
cpus=2  split mm      | adapt 50us   | p50=     3.22 us | p99=    18.64 us | mean=     4.70 us | cpu/trap=    7.33 us (warden    3.65 + stub    3.68) | traps/s=   211490 | patched   0%
cpus=2  split mm      | adapt 20us   | p50=     3.29 us | p99=    81.95 us | mean=     9.94 us | cpu/trap=    8.62 us (warden    4.25 + stub    4.37) | traps/s=   100208 | patched   0%
cpus=2  split mm      | adapt 10us   | p50=     3.06 us | p99=    70.88 us | mean=     7.29 us | cpu/trap=    8.65 us (warden    4.25 + stub    4.40) | traps/s=   135320 | patched   0%
cpus=2  split mm      | adapt 5us    | p50=    25.30 us | p99=  1897.35 us | mean=    73.75 us | cpu/trap=   41.12 us (warden   19.26 + stub   21.85) | traps/s=    13545 | patched   0%
cpus=2  burn  tight   | spin 50us    | p50=     0.85 us | p99=   133.28 us | mean=    32.72 us | cpu/trap=   10.49 us (warden    5.25 + stub    5.23) | traps/s=    30602 | patched 100%
cpus=2  burn  tight   | spin 10us    | p50=    30.29 us | p99=    73.06 us | mean=    42.61 us | cpu/trap=   28.87 us (warden   14.82 + stub   14.05) | traps/s=    23432 | patched 100%
cpus=2  burn  tight   | spin 5us     | p50=    19.34 us | p99=   111.12 us | mean=    27.74 us | cpu/trap=   18.85 us (warden    9.53 + stub    9.32) | traps/s=    35970 | patched 100%
cpus=2  burn  tight   | spin 2us     | p50=    17.52 us | p99=  2903.38 us | mean=    79.72 us | cpu/trap=   18.49 us (warden    9.58 + stub    8.91) | traps/s=    12800 | patched 100%
cpus=2  burn  tight   | futex        | p50=    13.54 us | p99=    67.32 us | mean=    60.26 us | cpu/trap=   14.14 us (warden    7.52 + stub    6.62) | traps/s=    16762 | patched 100%
cpus=2  burn  tight   | adapt 50us   | p50=    12.62 us | p99=    47.84 us | mean=    35.38 us | cpu/trap=   12.58 us (warden    6.68 + stub    5.90) | traps/s=    28495 | patched 100%
cpus=2  burn  tight   | adapt 20us   | p50=    12.40 us | p99=   793.93 us | mean=    61.58 us | cpu/trap=   13.56 us (warden    7.24 + stub    6.32) | traps/s=    16225 | patched 100%
cpus=2  burn  tight   | adapt 10us   | p50=    12.55 us | p99=   942.88 us | mean=    50.30 us | cpu/trap=   13.60 us (warden    7.27 + stub    6.33) | traps/s=    19938 | patched 100%
cpus=2  burn  tight   | adapt 5us    | p50=    12.37 us | p99=   578.66 us | mean=    38.35 us | cpu/trap=   12.60 us (warden    6.70 + stub    5.90) | traps/s=    26038 | patched 100%
cpus=2  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    50.93 us | cpu/trap=    9.78 us (children rusage minus a noop run)
cpus=2  pack  tight   | spin 50us    | p50=     0.40 us | p99=   226.01 us | mean=     7.92 us | cpu/trap=    4.02 us (warden    2.01 + stub    2.01) | traps/s=   494302 | patched 100%
cpus=2  pack  tight   | spin 10us    | p50=     0.40 us | p99=   171.90 us | mean=    18.92 us | cpu/trap=    9.26 us (warden    4.69 + stub    4.57) | traps/s=   210995 | patched 100%
cpus=2  pack  tight   | spin 5us     | p50=     0.93 us | p99=   153.12 us | mean=    20.99 us | cpu/trap=   10.17 us (warden    5.16 + stub    5.01) | traps/s=   190175 | patched 100%
cpus=2  pack  tight   | spin 2us     | p50=    27.06 us | p99=   105.71 us | mean=    29.12 us | cpu/trap=   14.18 us (warden    7.38 + stub    6.80) | traps/s=   137162 | patched 100%
cpus=2  pack  tight   | futex        | p50=    19.37 us | p99=    77.02 us | mean=    22.88 us | cpu/trap=   10.25 us (warden    5.37 + stub    4.88) | traps/s=   174448 | patched 100%
cpus=2  pack  tight   | adapt 50us   | p50=     8.28 us | p99=    90.84 us | mean=    19.97 us | cpu/trap=    9.32 us (warden    4.82 + stub    4.50) | traps/s=   199930 | patched 100%
cpus=2  pack  tight   | adapt 20us   | p50=    11.95 us | p99=    99.99 us | mean=    20.39 us | cpu/trap=    9.51 us (warden    4.92 + stub    4.59) | traps/s=   195780 | patched 100%
cpus=2  pack  tight   | adapt 10us   | p50=    16.57 us | p99=    75.25 us | mean=    20.12 us | cpu/trap=    9.82 us (warden    5.14 + stub    4.68) | traps/s=   198350 | patched 100%
cpus=2  pack  tight   | adapt 5us    | p50=     8.79 us | p99=    92.05 us | mean=    19.84 us | cpu/trap=    9.69 us (warden    5.04 + stub    4.65) | traps/s=   201065 | patched 100%
cpus=2  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    50.54 us | cpu/trap=   22.84 us (children rusage minus a noop run)
cpus=2  done | loadavg 52.40 49.76 63.92
--- 4 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=4  idle  tight   | spin 50us    | p50=     0.42 us | p99=     1.42 us | mean=     0.70 us | cpu/trap=    1.32 us (warden    0.66 + stub    0.66) | traps/s=  1337525 | patched 100%
cpus=4  idle  tight   | spin 10us    | p50=     0.41 us | p99=    31.52 us | mean=     1.62 us | cpu/trap=    2.12 us (warden    1.07 + stub    1.05) | traps/s=   601495 | patched 100%
cpus=4  idle  tight   | spin 5us     | p50=     0.44 us | p99=    97.92 us | mean=     6.89 us | cpu/trap=    6.97 us (warden    3.56 + stub    3.42) | traps/s=   143930 | patched 100%
cpus=4  idle  tight   | spin 2us     | p50=     8.62 us | p99=   106.65 us | mean=    15.15 us | cpu/trap=   14.16 us (warden    7.24 + stub    6.93) | traps/s=    65760 | patched 100%
cpus=4  idle  tight   | futex        | p50=     7.11 us | p99=   131.55 us | mean=    35.37 us | cpu/trap=   30.05 us (warden   15.55 + stub   14.50) | traps/s=    28200 | patched 100%
cpus=4  idle  tight   | adapt 50us   | p50=     0.42 us | p99=     1.43 us | mean=     0.60 us | cpu/trap=    1.28 us (warden    0.64 + stub    0.64) | traps/s=  1559502 | patched 100%
cpus=4  idle  tight   | adapt 20us   | p50=     0.42 us | p99=     7.51 us | mean=     0.90 us | cpu/trap=    1.50 us (warden    0.77 + stub    0.73) | traps/s=  1069165 | patched 100%
cpus=4  idle  tight   | adapt 10us   | p50=     6.76 us | p99=   111.21 us | mean=    14.03 us | cpu/trap=   12.22 us (warden    6.29 + stub    5.94) | traps/s=    71020 | patched 100%
cpus=4  idle  tight   | adapt 5us    | p50=     6.86 us | p99=   135.31 us | mean=    24.08 us | cpu/trap=   20.09 us (warden   10.42 + stub    9.67) | traps/s=    41408 | patched 100%
cpus=4  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    14.09 us | cpu/trap=    9.02 us (children rusage minus a noop run)
cpus=4  idle  compute | spin 50us    | p50=   358.72 us | p99=   671.42 us | mean=   388.69 us | cpu/trap=  411.51 us (warden   69.29 + stub  342.22) | traps/s=     2572 | patched  99%
cpus=4  idle  compute | spin 10us    | p50=   339.45 us | p99=   556.61 us | mean=   355.83 us | cpu/trap=  351.23 us (warden   23.04 + stub  328.19) | traps/s=     2810 | patched  99%
cpus=4  idle  compute | spin 5us     | p50=   319.78 us | p99=   569.58 us | mean=   337.23 us | cpu/trap=  329.25 us (warden   15.12 + stub  314.13) | traps/s=     2965 | patched  99%
cpus=4  idle  compute | spin 2us     | p50=   332.59 us | p99=   572.75 us | mean=   351.38 us | cpu/trap=  345.03 us (warden   15.47 + stub  329.55) | traps/s=     2845 | patched  99%
cpus=4  idle  compute | futex        | p50=   381.86 us | p99=   697.86 us | mean=   395.30 us | cpu/trap=  368.31 us (warden   31.18 + stub  337.13) | traps/s=     2530 | patched  99%
cpus=4  idle  compute | adapt 50us   | p50=   378.49 us | p99=   712.27 us | mean=   388.56 us | cpu/trap=  367.19 us (warden   40.60 + stub  326.59) | traps/s=     2575 | patched  99%
cpus=4  idle  compute | adapt 20us   | p50=   368.51 us | p99=   586.62 us | mean=   370.84 us | cpu/trap=  354.59 us (warden   33.01 + stub  321.59) | traps/s=     2698 | patched  99%
cpus=4  idle  compute | adapt 10us   | p50=   380.00 us | p99=   593.15 us | mean=   386.03 us | cpu/trap=  366.98 us (warden   40.88 + stub  326.10) | traps/s=     2590 | patched  99%
cpus=4  idle  compute | adapt 5us    | p50=   384.66 us | p99=   659.99 us | mean=   391.73 us | cpu/trap=  369.37 us (warden   38.19 + stub  331.18) | traps/s=     2552 | patched  99%
cpus=4  idle  burst   | spin 50us    | p50=     0.75 us | p99=  3020.16 us | mean=    60.40 us | cpu/trap=   61.75 us (warden    7.41 + stub   54.34) | traps/s=    16640 | patched 100%
cpus=4  idle  burst   | spin 10us    | p50=     0.45 us | p99=  3069.73 us | mean=    56.51 us | cpu/trap=   56.88 us (warden    4.18 + stub   52.70) | traps/s=    17760 | patched 100%
cpus=4  idle  burst   | spin 5us     | p50=    12.37 us | p99=  3032.01 us | mean=    88.38 us | cpu/trap=   84.60 us (warden   18.46 + stub   66.14) | traps/s=    11370 | patched 100%
cpus=4  idle  burst   | spin 2us     | p50=    13.11 us | p99=  2901.06 us | mean=    90.57 us | cpu/trap=   83.74 us (warden   18.78 + stub   64.96) | traps/s=    11058 | patched 100%
cpus=4  idle  burst   | futex        | p50=     9.21 us | p99=  3134.96 us | mean=    94.93 us | cpu/trap=   84.70 us (warden   18.81 + stub   65.89) | traps/s=    10522 | patched 100%
cpus=4  idle  burst   | adapt 50us   | p50=     8.74 us | p99=  3192.08 us | mean=    72.64 us | cpu/trap=   67.83 us (warden   10.07 + stub   57.76) | traps/s=    13760 | patched 100%
cpus=4  idle  burst   | adapt 20us   | p50=     6.72 us | p99=  2832.93 us | mean=    65.16 us | cpu/trap=   61.87 us (warden    7.87 + stub   54.00) | traps/s=    15360 | patched 100%
cpus=4  idle  burst   | adapt 10us   | p50=     8.10 us | p99=  2661.71 us | mean=    68.71 us | cpu/trap=   65.48 us (warden   10.19 + stub   55.29) | traps/s=    14560 | patched 100%
cpus=4  idle  burst   | adapt 5us    | p50=     8.66 us | p99=  3009.25 us | mean=    66.03 us | cpu/trap=   63.14 us (warden    7.82 + stub   55.32) | traps/s=    15200 | patched 100%
cpus=4  idle  wblock  | spin 50us    | p50=     0.95 us | p99=   162.14 us | mean=    42.74 us | cpu/trap=   41.40 us (warden   20.77 + stub   20.62) | traps/s=    13280 | patched 100%
cpus=4  idle  wblock  | spin 10us    | p50=     0.75 us | p99=   104.09 us | mean=    10.71 us | cpu/trap=   11.33 us (warden    5.96 + stub    5.37) | traps/s=    22880 | patched 100%
cpus=4  idle  wblock  | spin 5us     | p50=    16.58 us | p99=   161.58 us | mean=    26.84 us | cpu/trap=   24.14 us (warden   12.55 + stub   11.59) | traps/s=    16640 | patched 100%
cpus=4  idle  wblock  | spin 2us     | p50=    12.17 us | p99=   211.67 us | mean=    31.53 us | cpu/trap=   24.01 us (warden   12.36 + stub   11.65) | traps/s=    15360 | patched 100%
cpus=4  idle  wblock  | futex        | p50=     7.01 us | p99=   109.93 us | mean=    16.25 us | cpu/trap=   12.10 us (warden    6.42 + stub    5.68) | traps/s=    19375 | patched 100%
cpus=4  idle  wblock  | adapt 50us   | p50=     0.92 us | p99=    71.30 us | mean=     6.11 us | cpu/trap=    6.33 us (warden    3.37 + stub    2.96) | traps/s=    25760 | patched 100%
cpus=4  idle  wblock  | adapt 20us   | p50=     6.66 us | p99=   124.03 us | mean=    14.69 us | cpu/trap=   12.40 us (warden    6.60 + stub    5.80) | traps/s=    20780 | patched 100%
cpus=4  idle  wblock  | adapt 10us   | p50=     7.22 us | p99=   106.18 us | mean=    14.22 us | cpu/trap=   11.57 us (warden    6.14 + stub    5.42) | traps/s=    20960 | patched 100%
cpus=4  idle  wblock  | adapt 5us    | p50=     7.12 us | p99=   114.86 us | mean=    16.76 us | cpu/trap=   13.52 us (warden    7.00 + stub    6.52) | traps/s=    20092 | patched 100%
cpus=4  idle  fault   | spin 50us    | p50=   132.46 us | p99=   541.45 us | mean=   144.08 us | cpu/trap=  187.79 us (warden   71.60 + stub  116.18) | traps/s=     6935 | patched  64%
cpus=4  idle  fault   | spin 10us    | p50=   168.40 us | p99=   717.21 us | mean=   179.25 us | cpu/trap=  170.90 us (warden   75.84 + stub   95.06) | traps/s=     5575 | patched  59%
cpus=4  idle  fault   | spin 5us     | p50=   151.11 us | p99=   625.27 us | mean=   145.90 us | cpu/trap=  126.37 us (warden   56.26 + stub   70.11) | traps/s=     6850 | patched  68%
cpus=4  idle  fault   | spin 2us     | p50=   197.87 us | p99=   526.95 us | mean=   206.02 us | cpu/trap=  172.51 us (warden   78.88 + stub   93.63) | traps/s=     4852 | patched  52%
cpus=4  idle  fault   | futex        | p50=    33.15 us | p99=   219.66 us | mean=    42.73 us | cpu/trap=   39.78 us (warden   16.10 + stub   23.68) | traps/s=    23370 | patched  90%
cpus=4  idle  fault   | adapt 50us   | p50=    17.22 us | p99=   292.42 us | mean=    52.20 us | cpu/trap=   63.88 us (warden   26.30 + stub   37.58) | traps/s=    19130 | patched  88%
cpus=4  idle  fault   | adapt 20us   | p50=   101.75 us | p99=   542.10 us | mean=   117.74 us | cpu/trap=   96.20 us (warden   46.06 + stub   50.15) | traps/s=     8485 | patched  76%
cpus=4  idle  fault   | adapt 10us   | p50=    37.08 us | p99=  1248.32 us | mean=   102.03 us | cpu/trap=   70.11 us (warden   30.34 + stub   39.77) | traps/s=     9792 | patched  78%
cpus=4  idle  fault   | adapt 5us    | p50=   165.59 us | p99=  1957.72 us | mean=   195.66 us | cpu/trap=  125.37 us (warden   55.36 + stub   70.02) | traps/s=     5108 | patched  54%
cpus=4  idle  mm      | spin 50us    | p50=     3.17 us | p99=     8.47 us | mean=     3.41 us | cpu/trap=    6.83 us (warden    3.40 + stub    3.42) | traps/s=   289408 | patched   0%
cpus=4  idle  mm      | spin 10us    | p50=     3.20 us | p99=   104.45 us | mean=    10.16 us | cpu/trap=   12.53 us (warden    6.09 + stub    6.44) | traps/s=    98005 | patched   0%
cpus=4  idle  mm      | spin 5us     | p50=    21.34 us | p99=    58.50 us | mean=    30.89 us | cpu/trap=   21.82 us (warden   10.49 + stub   11.33) | traps/s=    32315 | patched   0%
cpus=4  idle  mm      | spin 2us     | p50=    14.19 us | p99=    38.22 us | mean=    15.59 us | cpu/trap=   15.39 us (warden    7.27 + stub    8.12) | traps/s=    63938 | patched   0%
cpus=4  idle  mm      | futex        | p50=    11.14 us | p99=    38.72 us | mean=    12.60 us | cpu/trap=   12.33 us (warden    5.36 + stub    6.97) | traps/s=    79035 | patched   0%
cpus=4  idle  mm      | adapt 50us   | p50=    11.63 us | p99=   108.48 us | mean=    15.88 us | cpu/trap=   14.22 us (warden    6.19 + stub    8.03) | traps/s=    62935 | patched   0%
cpus=4  idle  mm      | adapt 20us   | p50=    10.86 us | p99=    66.10 us | mean=    12.32 us | cpu/trap=   11.61 us (warden    5.16 + stub    6.45) | traps/s=    80860 | patched   0%
cpus=4  idle  mm      | adapt 10us   | p50=    11.25 us | p99=    74.12 us | mean=    14.42 us | cpu/trap=   14.35 us (warden    6.60 + stub    7.75) | traps/s=    69055 | patched   0%
cpus=4  idle  mm      | adapt 5us    | p50=    11.15 us | p99=    64.50 us | mean=    14.03 us | cpu/trap=   13.20 us (warden    5.68 + stub    7.53) | traps/s=    70992 | patched   0%
cpus=4  split tight   | spin 50us    | p50=     0.39 us | p99=     1.49 us | mean=     1.08 us | cpu/trap=    1.25 us (warden    0.62 + stub    0.62) | traps/s=   895752 | patched 100%
cpus=4  split tight   | spin 10us    | p50=     0.39 us | p99=     1.71 us | mean=     1.27 us | cpu/trap=    1.32 us (warden    0.66 + stub    0.66) | traps/s=   750322 | patched 100%
cpus=4  split tight   | spin 5us     | p50=     0.39 us | p99=     1.99 us | mean=     1.07 us | cpu/trap=    1.36 us (warden    0.67 + stub    0.68) | traps/s=   900878 | patched 100%
cpus=4  split tight   | spin 2us     | p50=     0.40 us | p99=    31.03 us | mean=     2.55 us | cpu/trap=    2.36 us (warden    1.21 + stub    1.15) | traps/s=   385890 | patched 100%
cpus=4  split tight   | futex        | p50=    44.97 us | p99=   398.37 us | mean=    60.65 us | cpu/trap=   44.40 us (warden   21.68 + stub   22.72) | traps/s=    16460 | patched 100%
cpus=4  split tight   | adapt 50us   | p50=     0.79 us | p99=     1.93 us | mean=     0.86 us | cpu/trap=    1.75 us (warden    0.87 + stub    0.87) | traps/s=  1116168 | patched 100%
cpus=4  split tight   | adapt 20us   | p50=     0.41 us | p99=     1.38 us | mean=     0.59 us | cpu/trap=    1.15 us (warden    0.58 + stub    0.58) | traps/s=  1602308 | patched 100%
cpus=4  split tight   | adapt 10us   | p50=     0.38 us | p99=    75.77 us | mean=     2.78 us | cpu/trap=    2.27 us (warden    1.18 + stub    1.08) | traps/s=   354720 | patched 100%
cpus=4  split tight   | adapt 5us    | p50=     0.39 us | p99=   228.85 us | mean=    28.37 us | cpu/trap=   17.75 us (warden   10.13 + stub    7.62) | traps/s=    35168 | patched 100%
cpus=4  split burst   | spin 50us    | p50=     0.47 us | p99=  3016.16 us | mean=    51.20 us | cpu/trap=   50.55 us (warden    2.08 + stub   48.47) | traps/s=    19520 | patched 100%
cpus=4  split burst   | spin 10us    | p50=     0.46 us | p99=  3110.87 us | mean=    60.83 us | cpu/trap=   51.34 us (warden    2.43 + stub   48.90) | traps/s=    16480 | patched 100%
cpus=4  split burst   | spin 5us     | p50=     0.52 us | p99=  2994.92 us | mean=    57.39 us | cpu/trap=   51.36 us (warden    2.17 + stub   49.19) | traps/s=    17440 | patched 100%
cpus=4  split burst   | spin 2us     | p50=     0.74 us | p99=  2980.26 us | mean=    76.03 us | cpu/trap=   64.50 us (warden   10.65 + stub   53.85) | traps/s=    13142 | patched 100%
cpus=4  split burst   | futex        | p50=    15.22 us | p99=  2976.41 us | mean=    89.14 us | cpu/trap=   73.89 us (warden   15.78 + stub   58.12) | traps/s=    11240 | patched 100%
cpus=4  split burst   | adapt 50us   | p50=     0.38 us | p99=  2910.39 us | mean=    52.46 us | cpu/trap=   50.02 us (warden    2.53 + stub   47.49) | traps/s=    19200 | patched 100%
cpus=4  split burst   | adapt 20us   | p50=     0.77 us | p99=  2958.53 us | mean=    64.51 us | cpu/trap=   52.66 us (warden    3.31 + stub   49.35) | traps/s=    15520 | patched 100%
cpus=4  split burst   | adapt 10us   | p50=     1.94 us | p99=  2968.18 us | mean=    84.26 us | cpu/trap=   72.86 us (warden   17.45 + stub   55.41) | traps/s=    11858 | patched 100%
cpus=4  split burst   | adapt 5us    | p50=    48.73 us | p99=  3160.44 us | mean=   112.50 us | cpu/trap=   91.06 us (warden   27.21 + stub   63.84) | traps/s=     8948 | patched 100%
cpus=4  split mm      | spin 50us    | p50=     3.19 us | p99=     9.20 us | mean=     3.47 us | cpu/trap=    6.95 us (warden    3.46 + stub    3.49) | traps/s=   284525 | patched   0%
cpus=4  split mm      | spin 10us    | p50=     3.01 us | p99=   101.36 us | mean=     6.09 us | cpu/trap=    9.38 us (warden    4.54 + stub    4.84) | traps/s=   163080 | patched   0%
cpus=4  split mm      | spin 5us     | p50=    61.97 us | p99=   169.51 us | mean=    52.99 us | cpu/trap=   50.55 us (warden   23.87 + stub   26.68) | traps/s=    18838 | patched   0%
cpus=4  split mm      | spin 2us     | p50=    93.73 us | p99=   610.53 us | mean=   116.33 us | cpu/trap=   83.47 us (warden   39.20 + stub   44.27) | traps/s=     8585 | patched   0%
cpus=4  split mm      | futex        | p50=    91.15 us | p99=  1794.57 us | mean=   132.55 us | cpu/trap=   77.46 us (warden   36.55 + stub   40.91) | traps/s=     7608 | patched   0%
cpus=4  split mm      | adapt 50us   | p50=     3.07 us | p99=    17.71 us | mean=     5.89 us | cpu/trap=    7.05 us (warden    3.51 + stub    3.54) | traps/s=   168970 | patched   0%
cpus=4  split mm      | adapt 20us   | p50=     3.73 us | p99=   532.19 us | mean=    52.37 us | cpu/trap=   31.04 us (warden   14.90 + stub   16.14) | traps/s=    19062 | patched   0%
cpus=4  split mm      | adapt 10us   | p50=    68.66 us | p99=   575.57 us | mean=    95.17 us | cpu/trap=   61.32 us (warden   29.92 + stub   31.39) | traps/s=    10522 | patched   0%
cpus=4  split mm      | adapt 5us    | p50=    89.93 us | p99=   624.66 us | mean=   115.44 us | cpu/trap=   72.64 us (warden   34.29 + stub   38.35) | traps/s=     8652 | patched   0%
cpus=4  burn  tight   | spin 50us    | p50=   113.53 us | p99=  5519.22 us | mean=   248.65 us | cpu/trap=  105.16 us (warden   52.69 + stub   52.47) | traps/s=     4020 | patched 100%
cpus=4  burn  tight   | spin 10us    | p50=    25.87 us | p99=    71.36 us | mean=    51.57 us | cpu/trap=   26.94 us (warden   13.56 + stub   13.37) | traps/s=    19365 | patched 100%
cpus=4  burn  tight   | spin 5us     | p50=    17.13 us | p99=    39.24 us | mean=    25.35 us | cpu/trap=   17.86 us (warden    9.19 + stub    8.67) | traps/s=    39570 | patched 100%
cpus=4  burn  tight   | spin 2us     | p50=    10.84 us | p99=    26.28 us | mean=    13.88 us | cpu/trap=   11.48 us (warden    5.92 + stub    5.56) | traps/s=    71772 | patched 100%
cpus=4  burn  tight   | futex        | p50=    12.76 us | p99=    40.27 us | mean=    37.46 us | cpu/trap=   13.76 us (warden    7.20 + stub    6.56) | traps/s=    26920 | patched 100%
cpus=4  burn  tight   | adapt 50us   | p50=    12.86 us | p99=    70.21 us | mean=    44.61 us | cpu/trap=   13.65 us (warden    7.23 + stub    6.42) | traps/s=    22565 | patched 100%
cpus=4  burn  tight   | adapt 20us   | p50=     8.87 us | p99=    32.63 us | mean=    21.27 us | cpu/trap=   10.59 us (warden    5.54 + stub    5.05) | traps/s=    47345 | patched 100%
cpus=4  burn  tight   | adapt 10us   | p50=    12.94 us | p99=    39.25 us | mean=    55.49 us | cpu/trap=   13.29 us (warden    7.06 + stub    6.23) | traps/s=    18002 | patched 100%
cpus=4  burn  tight   | adapt 5us    | p50=    12.49 us | p99=    37.94 us | mean=    43.89 us | cpu/trap=   12.70 us (warden    6.76 + stub    5.94) | traps/s=    22850 | patched 100%
cpus=4  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    57.74 us | cpu/trap=   23.94 us (children rusage minus a noop run)
cpus=4  pack  tight   | spin 50us    | p50=     0.44 us | p99=   291.02 us | mean=    11.51 us | cpu/trap=    5.35 us (warden    2.69 + stub    2.66) | traps/s=   692855 | patched  99%
cpus=4  pack  tight   | spin 10us    | p50=    31.91 us | p99=   221.49 us | mean=    57.75 us | cpu/trap=   27.19 us (warden   13.76 + stub   13.43) | traps/s=   138422 | patched  99%
cpus=4  pack  tight   | spin 5us     | p50=    20.12 us | p99=   198.16 us | mean=    38.03 us | cpu/trap=   18.33 us (warden    9.28 + stub    9.05) | traps/s=   210132 | patched 100%
cpus=4  pack  tight   | spin 2us     | p50=    26.72 us | p99=   131.79 us | mean=    32.63 us | cpu/trap=   15.93 us (warden    8.24 + stub    7.69) | traps/s=   244790 | patched 100%
cpus=4  pack  tight   | futex        | p50=    23.04 us | p99=   119.09 us | mean=    28.64 us | cpu/trap=   12.44 us (warden    6.62 + stub    5.82) | traps/s=   278890 | patched 100%
cpus=4  pack  tight   | adapt 50us   | p50=     8.82 us | p99=   110.68 us | mean=    19.71 us | cpu/trap=    8.94 us (warden    4.73 + stub    4.21) | traps/s=   404808 | patched 100%
cpus=4  pack  tight   | adapt 20us   | p50=    19.17 us | p99=    75.20 us | mean=    21.91 us | cpu/trap=   10.82 us (warden    5.74 + stub    5.08) | traps/s=   364240 | patched  99%
cpus=4  pack  tight   | adapt 10us   | p50=    18.71 us | p99=    77.86 us | mean=    21.61 us | cpu/trap=   10.74 us (warden    5.70 + stub    5.04) | traps/s=   369298 | patched 100%
cpus=4  pack  tight   | adapt 5us    | p50=     8.00 us | p99=   145.38 us | mean=    21.45 us | cpu/trap=    9.43 us (warden    4.91 + stub    4.51) | traps/s=   372885 | patched 100%
cpus=4  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    81.47 us | cpu/trap=   27.69 us (children rusage minus a noop run)
cpus=4  done | loadavg 46.41 48.45 62.72
--- 32 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=32 idle  tight   | spin 50us    | p50=     0.39 us | p99=   118.33 us | mean=    10.46 us | cpu/trap=    7.55 us (warden    3.76 + stub    3.79) | traps/s=    95142 | patched 100%
cpus=32 idle  tight   | spin 10us    | p50=     0.83 us | p99=    44.41 us | mean=    11.78 us | cpu/trap=   12.17 us (warden    6.10 + stub    6.07) | traps/s=    84500 | patched 100%
cpus=32 idle  tight   | spin 5us     | p50=    19.04 us | p99=    93.71 us | mean=    22.92 us | cpu/trap=   18.62 us (warden    9.37 + stub    9.26) | traps/s=    43528 | patched 100%
cpus=32 idle  tight   | spin 2us     | p50=    11.06 us | p99=    39.10 us | mean=    13.38 us | cpu/trap=   12.05 us (warden    6.08 + stub    5.97) | traps/s=    74460 | patched 100%
cpus=32 idle  tight   | futex        | p50=     6.89 us | p99=    17.97 us | mean=     7.67 us | cpu/trap=    7.69 us (warden    3.91 + stub    3.78) | traps/s=   129245 | patched 100%
cpus=32 idle  tight   | adapt 50us   | p50=     0.69 us | p99=    12.38 us | mean=     2.22 us | cpu/trap=    2.54 us (warden    1.27 + stub    1.27) | traps/s=   442055 | patched 100%
cpus=32 idle  tight   | adapt 20us   | p50=     6.86 us | p99=    29.20 us | mean=     8.96 us | cpu/trap=    7.73 us (warden    3.95 + stub    3.78) | traps/s=   111205 | patched 100%
cpus=32 idle  tight   | adapt 10us   | p50=     6.75 us | p99=    46.03 us | mean=     8.29 us | cpu/trap=    8.04 us (warden    4.05 + stub    4.00) | traps/s=   119850 | patched 100%
cpus=32 idle  tight   | adapt 5us    | p50=     6.82 us | p99=    24.02 us | mean=     8.67 us | cpu/trap=    7.68 us (warden    3.89 + stub    3.78) | traps/s=   114642 | patched 100%
cpus=32 idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    13.88 us | cpu/trap=   14.88 us (children rusage minus a noop run)
cpus=32 idle  compute | spin 50us    | p50=   362.31 us | p99=   657.91 us | mean=   386.15 us | cpu/trap=  371.83 us (warden   60.51 + stub  311.32) | traps/s=     2590 | patched  99%
cpus=32 idle  compute | spin 10us    | p50=   329.61 us | p99=   970.53 us | mean=   377.72 us | cpu/trap=  341.41 us (warden   22.39 + stub  319.02) | traps/s=     2715 | patched  99%
cpus=32 idle  compute | spin 5us     | p50=   334.81 us | p99=   572.18 us | mean=   356.06 us | cpu/trap=  348.13 us (warden   16.64 + stub  331.49) | traps/s=     2808 | patched  99%
cpus=32 idle  compute | spin 2us     | p50=   315.93 us | p99=  1233.86 us | mean=   357.52 us | cpu/trap=  323.77 us (warden   16.24 + stub  307.53) | traps/s=     2798 | patched  99%
cpus=32 idle  compute | futex        | p50=   312.62 us | p99=   850.24 us | mean=   341.94 us | cpu/trap=  337.28 us (warden   10.99 + stub  326.28) | traps/s=     2925 | patched  99%
cpus=32 idle  compute | adapt 50us   | p50=   313.40 us | p99=   913.82 us | mean=   353.78 us | cpu/trap=  344.67 us (warden   11.25 + stub  333.42) | traps/s=     2828 | patched  99%
cpus=32 idle  compute | adapt 20us   | p50=   316.72 us | p99=   874.15 us | mean=   350.76 us | cpu/trap=  330.63 us (warden   10.52 + stub  320.10) | traps/s=     2852 | patched  99%
cpus=32 idle  compute | adapt 10us   | p50=   286.62 us | p99=  3565.59 us | mean=   366.86 us | cpu/trap=  306.58 us (warden   11.62 + stub  294.95) | traps/s=     2725 | patched  99%
cpus=32 idle  compute | adapt 5us    | p50=   289.49 us | p99=  4353.30 us | mean=   398.85 us | cpu/trap=  311.65 us (warden    9.91 + stub  301.74) | traps/s=     2508 | patched  99%
cpus=32 idle  burst   | spin 50us    | p50=     0.91 us | p99=  3173.14 us | mean=    90.23 us | cpu/trap=   88.56 us (warden   23.26 + stub   65.29) | traps/s=    11138 | patched 100%
cpus=32 idle  burst   | spin 10us    | p50=     0.67 us | p99=  2914.66 us | mean=    53.25 us | cpu/trap=   53.87 us (warden    3.62 + stub   50.24) | traps/s=    18880 | patched 100%
cpus=32 idle  burst   | spin 5us     | p50=    13.77 us | p99=  3146.50 us | mean=    68.30 us | cpu/trap=   66.28 us (warden    9.35 + stub   56.93) | traps/s=    14720 | patched 100%
cpus=32 idle  burst   | spin 2us     | p50=    11.26 us | p99=  3319.86 us | mean=    80.58 us | cpu/trap=   69.40 us (warden    9.41 + stub   59.99) | traps/s=    12480 | patched 100%
cpus=32 idle  burst   | futex        | p50=     8.89 us | p99=  3310.84 us | mean=    80.11 us | cpu/trap=   72.00 us (warden   11.15 + stub   60.86) | traps/s=    12470 | patched 100%
cpus=32 idle  burst   | adapt 50us   | p50=     8.31 us | p99=  3330.26 us | mean=    63.54 us | cpu/trap=   60.79 us (warden    5.41 + stub   55.37) | traps/s=    15840 | patched 100%
cpus=32 idle  burst   | adapt 20us   | p50=     8.52 us | p99=  2991.42 us | mean=    61.85 us | cpu/trap=   56.73 us (warden    5.50 + stub   51.22) | traps/s=    16160 | patched 100%
cpus=32 idle  burst   | adapt 10us   | p50=     8.97 us | p99=  3100.63 us | mean=    68.27 us | cpu/trap=   58.78 us (warden    5.71 + stub   53.07) | traps/s=    14720 | patched 100%
cpus=32 idle  burst   | adapt 5us    | p50=     8.58 us | p99=  2929.33 us | mean=    63.73 us | cpu/trap=   57.99 us (warden    6.09 + stub   51.91) | traps/s=    15680 | patched 100%
cpus=32 idle  wblock  | spin 50us    | p50=     0.42 us | p99=   171.78 us | mean=    54.02 us | cpu/trap=   49.60 us (warden   24.61 + stub   24.99) | traps/s=    11370 | patched 100%
cpus=32 idle  wblock  | spin 10us    | p50=    29.71 us | p99=    76.14 us | mean=    29.37 us | cpu/trap=   26.74 us (warden   13.46 + stub   13.29) | traps/s=    15758 | patched 100%
cpus=32 idle  wblock  | spin 5us     | p50=    19.30 us | p99=    61.19 us | mean=    21.76 us | cpu/trap=   19.36 us (warden    9.89 + stub    9.47) | traps/s=    18395 | patched 100%
cpus=32 idle  wblock  | spin 2us     | p50=    11.21 us | p99=    73.19 us | mean=    18.25 us | cpu/trap=   13.58 us (warden    7.09 + stub    6.50) | traps/s=    19270 | patched 100%
cpus=32 idle  wblock  | futex        | p50=     7.06 us | p99=    93.27 us | mean=    14.02 us | cpu/trap=    8.82 us (warden    4.68 + stub    4.15) | traps/s=    20640 | patched 100%
cpus=32 idle  wblock  | adapt 50us   | p50=     6.97 us | p99=    74.58 us | mean=    10.78 us | cpu/trap=    8.56 us (warden    4.49 + stub    4.07) | traps/s=    22400 | patched 100%
cpus=32 idle  wblock  | adapt 20us   | p50=     7.00 us | p99=    48.13 us | mean=    12.54 us | cpu/trap=    8.46 us (warden    4.47 + stub    3.99) | traps/s=    21600 | patched 100%
cpus=32 idle  wblock  | adapt 10us   | p50=     6.88 us | p99=    68.45 us | mean=    14.84 us | cpu/trap=    9.90 us (warden    5.13 + stub    4.77) | traps/s=    20480 | patched 100%
cpus=32 idle  wblock  | adapt 5us    | p50=     6.95 us | p99=   106.24 us | mean=    13.40 us | cpu/trap=   10.56 us (warden    5.58 + stub    4.98) | traps/s=    21440 | patched 100%
cpus=32 idle  fault   | spin 50us    | p50=   233.26 us | p99=   349.15 us | mean=   204.82 us | cpu/trap=  243.59 us (warden  108.03 + stub  135.56) | traps/s=     4880 | patched  52%
cpus=32 idle  fault   | spin 10us    | p50=    78.64 us | p99=   272.62 us | mean=   103.80 us | cpu/trap=  103.15 us (warden   44.98 + stub   58.17) | traps/s=     9625 | patched  75%
cpus=32 idle  fault   | spin 5us     | p50=    54.13 us | p99=   284.10 us | mean=    88.11 us | cpu/trap=   81.97 us (warden   34.65 + stub   47.32) | traps/s=    11342 | patched  81%
cpus=32 idle  fault   | spin 2us     | p50=    44.65 us | p99=   267.24 us | mean=    68.13 us | cpu/trap=   61.09 us (warden   25.40 + stub   35.68) | traps/s=    14662 | patched  84%
cpus=32 idle  fault   | futex        | p50=    33.88 us | p99=   102.85 us | mean=    37.86 us | cpu/trap=   35.96 us (warden   14.21 + stub   21.75) | traps/s=    26370 | patched  91%
cpus=32 idle  fault   | adapt 50us   | p50=    34.03 us | p99=   499.08 us | mean=    71.30 us | cpu/trap=   52.29 us (warden   21.36 + stub   30.93) | traps/s=    14012 | patched  85%
cpus=32 idle  fault   | adapt 20us   | p50=    33.20 us | p99=   151.86 us | mean=    44.73 us | cpu/trap=   40.88 us (warden   16.80 + stub   24.08) | traps/s=    22328 | patched  89%
cpus=32 idle  fault   | adapt 10us   | p50=    30.74 us | p99=   111.82 us | mean=    37.55 us | cpu/trap=   34.17 us (warden   13.31 + stub   20.86) | traps/s=    26592 | patched  91%
cpus=32 idle  fault   | adapt 5us    | p50=    31.07 us | p99=   116.23 us | mean=    42.34 us | cpu/trap=   39.64 us (warden   15.93 + stub   23.71) | traps/s=    23782 | patched  90%
cpus=32 idle  mm      | spin 50us    | p50=     3.23 us | p99=   158.62 us | mean=    33.45 us | cpu/trap=   34.19 us (warden   16.93 + stub   17.26) | traps/s=    29855 | patched   0%
cpus=32 idle  mm      | spin 10us    | p50=    33.06 us | p99=   170.46 us | mean=    37.29 us | cpu/trap=   32.79 us (warden   16.09 + stub   16.70) | traps/s=    26775 | patched   0%
cpus=32 idle  mm      | spin 5us     | p50=    21.83 us | p99=   176.84 us | mean=    30.31 us | cpu/trap=   23.54 us (warden   11.15 + stub   12.39) | traps/s=    32920 | patched   0%
cpus=32 idle  mm      | spin 2us     | p50=    14.91 us | p99=   160.57 us | mean=    22.18 us | cpu/trap=   17.06 us (warden    7.86 + stub    9.20) | traps/s=    44972 | patched   0%
cpus=32 idle  mm      | futex        | p50=    11.65 us | p99=    38.19 us | mean=    14.28 us | cpu/trap=   13.02 us (warden    5.67 + stub    7.34) | traps/s=    69752 | patched   0%
cpus=32 idle  mm      | adapt 50us   | p50=     3.96 us | p99=    99.88 us | mean=     9.59 us | cpu/trap=   10.78 us (warden    5.02 + stub    5.76) | traps/s=   103790 | patched   0%
cpus=32 idle  mm      | adapt 20us   | p50=    11.75 us | p99=   147.85 us | mean=    26.67 us | cpu/trap=   22.29 us (warden    9.89 + stub   12.39) | traps/s=    37390 | patched   0%
cpus=32 idle  mm      | adapt 10us   | p50=    11.67 us | p99=   115.65 us | mean=    17.42 us | cpu/trap=   16.19 us (warden    7.15 + stub    9.04) | traps/s=    57205 | patched   0%
cpus=32 idle  mm      | adapt 5us    | p50=    11.39 us | p99=   103.38 us | mean=    14.61 us | cpu/trap=   14.13 us (warden    6.24 + stub    7.90) | traps/s=    68175 | patched   0%
cpus=32 split tight   | spin 50us    | p50=     0.39 us | p99=     2.22 us | mean=     1.48 us | cpu/trap=    1.33 us (warden    0.66 + stub    0.67) | traps/s=   655362 | patched 100%
cpus=32 split tight   | spin 10us    | p50=     0.38 us | p99=     1.38 us | mean=     0.82 us | cpu/trap=    1.09 us (warden    0.55 + stub    0.55) | traps/s=  1159665 | patched 100%
cpus=32 split tight   | spin 5us     | p50=     0.38 us | p99=     1.91 us | mean=     0.96 us | cpu/trap=    1.17 us (warden    0.57 + stub    0.60) | traps/s=  1003012 | patched 100%
cpus=32 split tight   | spin 2us     | p50=     0.39 us | p99=   114.11 us | mean=    13.51 us | cpu/trap=   11.33 us (warden    5.99 + stub    5.34) | traps/s=    73905 | patched 100%
cpus=32 split tight   | futex        | p50=    47.08 us | p99=  3516.94 us | mean=   133.98 us | cpu/trap=   47.66 us (warden   26.26 + stub   21.40) | traps/s=     7480 | patched 100%
cpus=32 split tight   | adapt 50us   | p50=     0.41 us | p99=     1.64 us | mean=     0.78 us | cpu/trap=    1.35 us (warden    0.67 + stub    0.68) | traps/s=  1217968 | patched 100%
cpus=32 split tight   | adapt 20us   | p50=     0.41 us | p99=     1.74 us | mean=     1.36 us | cpu/trap=    1.51 us (warden    0.75 + stub    0.76) | traps/s=   711975 | patched 100%
cpus=32 split tight   | adapt 10us   | p50=     0.39 us | p99=    12.56 us | mean=     1.63 us | cpu/trap=    1.79 us (warden    0.88 + stub    0.90) | traps/s=   600065 | patched 100%
cpus=32 split tight   | adapt 5us    | p50=     0.45 us | p99=    66.79 us | mean=     4.45 us | cpu/trap=    3.52 us (warden    1.67 + stub    1.85) | traps/s=   222648 | patched 100%
cpus=32 split burst   | spin 50us    | p50=     0.40 us | p99=  3094.32 us | mean=    60.58 us | cpu/trap=   52.67 us (warden    2.06 + stub   50.61) | traps/s=    16495 | patched 100%
cpus=32 split burst   | spin 10us    | p50=     0.45 us | p99=  3027.86 us | mean=    57.03 us | cpu/trap=   51.27 us (warden    1.81 + stub   49.46) | traps/s=    17600 | patched 100%
cpus=32 split burst   | spin 5us     | p50=     0.41 us | p99=  3244.46 us | mean=    72.73 us | cpu/trap=   55.96 us (warden    3.14 + stub   52.82) | traps/s=    13920 | patched 100%
cpus=32 split burst   | spin 2us     | p50=     0.58 us | p99=  3187.34 us | mean=    88.21 us | cpu/trap=   68.31 us (warden   11.43 + stub   56.88) | traps/s=    11360 | patched 100%
cpus=32 split burst   | futex        | p50=    15.86 us | p99=  3117.11 us | mean=    98.31 us | cpu/trap=   79.18 us (warden   16.30 + stub   62.88) | traps/s=    10240 | patched 100%
cpus=32 split burst   | adapt 50us   | p50=     0.40 us | p99=  3055.38 us | mean=    60.13 us | cpu/trap=   51.81 us (warden    2.70 + stub   49.12) | traps/s=    16640 | patched 100%
cpus=32 split burst   | adapt 20us   | p50=     0.67 us | p99=  2984.21 us | mean=    54.81 us | cpu/trap=   51.95 us (warden    2.75 + stub   49.20) | traps/s=    18240 | patched 100%
cpus=32 split burst   | adapt 10us   | p50=    73.98 us | p99=  2930.54 us | mean=   117.58 us | cpu/trap=  105.85 us (warden   35.54 + stub   70.31) | traps/s=     8495 | patched 100%
cpus=32 split burst   | adapt 5us    | p50=    89.02 us | p99=  2800.28 us | mean=   136.69 us | cpu/trap=  114.70 us (warden   37.86 + stub   76.84) | traps/s=     7308 | patched 100%
cpus=32 split mm      | spin 50us    | p50=     3.19 us | p99=    13.76 us | mean=     3.67 us | cpu/trap=    7.08 us (warden    3.54 + stub    3.53) | traps/s=   269340 | patched   0%
cpus=32 split mm      | spin 10us    | p50=     3.15 us | p99=   105.26 us | mean=     7.11 us | cpu/trap=    9.96 us (warden    4.87 + stub    5.09) | traps/s=   139682 | patched   0%
cpus=32 split mm      | spin 5us     | p50=     3.37 us | p99=   169.72 us | mean=    19.46 us | cpu/trap=   17.96 us (warden    8.97 + stub    8.99) | traps/s=    51235 | patched   0%
cpus=32 split mm      | spin 2us     | p50=    24.87 us | p99=   381.38 us | mean=    47.79 us | cpu/trap=   43.75 us (warden   20.86 + stub   22.89) | traps/s=    20895 | patched   0%
cpus=32 split mm      | futex        | p50=    42.45 us | p99=  1124.04 us | mean=    84.70 us | cpu/trap=   54.34 us (warden   27.78 + stub   26.57) | traps/s=    11842 | patched   0%
cpus=32 split mm      | adapt 50us   | p50=     3.22 us | p99=     9.49 us | mean=     3.55 us | cpu/trap=    7.05 us (warden    3.52 + stub    3.53) | traps/s=   278712 | patched   0%
cpus=32 split mm      | adapt 20us   | p50=    99.73 us | p99=   284.27 us | mean=   109.14 us | cpu/trap=   86.34 us (warden   42.20 + stub   44.14) | traps/s=     9148 | patched   0%
cpus=32 split mm      | adapt 10us   | p50=    98.38 us | p99=   502.33 us | mean=   115.24 us | cpu/trap=   82.22 us (warden   41.01 + stub   41.20) | traps/s=     8668 | patched   0%
cpus=32 split mm      | adapt 5us    | p50=    99.94 us | p99=   348.04 us | mean=   110.61 us | cpu/trap=   83.19 us (warden   39.79 + stub   43.40) | traps/s=     9028 | patched   0%
cpus=32 burn  tight   | spin 50us    | p50=   116.09 us | p99= 16000.64 us | mean=   747.48 us | cpu/trap=  118.43 us (warden   60.32 + stub   58.11) | traps/s=     1378 | patched  98%
cpus=32 burn  tight   | spin 10us    | p50=    17.23 us | p99=    53.46 us | mean=    23.63 us | cpu/trap=   14.92 us (warden    7.82 + stub    7.09) | traps/s=    42572 | patched 100%
cpus=32 burn  tight   | spin 5us     | p50=    22.26 us | p99=   133.64 us | mean=    60.41 us | cpu/trap=   20.85 us (warden   10.54 + stub   10.31) | traps/s=    16540 | patched 100%
cpus=32 burn  tight   | spin 2us     | p50=    15.83 us | p99=    72.68 us | mean=    45.29 us | cpu/trap=   16.11 us (warden    8.39 + stub    7.72) | traps/s=    22052 | patched 100%
cpus=32 burn  tight   | futex        | p50=    10.94 us | p99=    55.20 us | mean=    44.66 us | cpu/trap=   11.66 us (warden    6.24 + stub    5.43) | traps/s=    22475 | patched 100%
cpus=32 burn  tight   | adapt 50us   | p50=     7.38 us | p99=    82.64 us | mean=    21.42 us | cpu/trap=    8.88 us (warden    4.67 + stub    4.21) | traps/s=    46582 | patched 100%
cpus=32 burn  tight   | adapt 20us   | p50=     6.88 us | p99=    39.08 us | mean=    11.50 us | cpu/trap=    7.51 us (warden    3.91 + stub    3.60) | traps/s=    87448 | patched 100%
cpus=32 burn  tight   | adapt 10us   | p50=    11.08 us | p99=   134.66 us | mean=    83.86 us | cpu/trap=   11.66 us (warden    6.30 + stub    5.36) | traps/s=    12480 | patched 100%
cpus=32 burn  tight   | adapt 5us    | p50=    11.32 us | p99=   256.33 us | mean=    62.85 us | cpu/trap=   12.04 us (warden    6.36 + stub    5.67) | traps/s=    16055 | patched 100%
cpus=32 burn  tight   | runsc        | p50=        - us | p99=        - us | mean=   125.16 us | cpu/trap=   25.84 us (children rusage minus a noop run)
cpus=32 pack  tight   | spin 50us    | p50=     0.42 us | p99=  1655.92 us | mean=    58.42 us | cpu/trap=   12.06 us (warden    6.04 + stub    6.02) | traps/s=  1096415 | patched  95%
cpus=32 pack  tight   | spin 10us    | p50=    30.81 us | p99=   612.25 us | mean=    95.47 us | cpu/trap=   23.34 us (warden   11.81 + stub   11.53) | traps/s=   670888 | patched  96%
cpus=32 pack  tight   | spin 5us     | p50=    31.20 us | p99=   474.63 us | mean=    80.99 us | cpu/trap=   19.81 us (warden   10.07 + stub    9.73) | traps/s=   790148 | patched  97%
cpus=32 pack  tight   | spin 2us     | p50=    44.47 us | p99=   371.94 us | mean=    81.52 us | cpu/trap=   14.73 us (warden    7.54 + stub    7.19) | traps/s=   784912 | patched  94%
cpus=32 pack  tight   | futex        | p50=    21.01 us | p99=   322.09 us | mean=    57.24 us | cpu/trap=   10.56 us (warden    5.52 + stub    5.03) | traps/s=  1120595 | patched  95%
cpus=32 pack  tight   | adapt 50us   | p50=    13.39 us | p99=   263.04 us | mean=    46.32 us | cpu/trap=    9.79 us (warden    5.13 + stub    4.66) | traps/s=  1380965 | patched  92%
cpus=32 pack  tight   | adapt 20us   | p50=    24.15 us | p99=   265.53 us | mean=    51.07 us | cpu/trap=   10.59 us (warden    5.56 + stub    5.03) | traps/s=  1252452 | patched  96%
cpus=32 pack  tight   | adapt 10us   | p50=    29.79 us | p99=   238.11 us | mean=    53.51 us | cpu/trap=   10.81 us (warden    5.71 + stub    5.10) | traps/s=  1196492 | patched  97%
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
cpus=1  idle  tight   | spin 5us     | p50=    18.93 us | p99=    46.86 us | mean=    19.60 us | cpu/trap=   19.47 us (warden    9.44 + stub   10.03) | traps/s=    50878 | patched   0%
cpus=1  idle  tight   | spin 2us     | p50=    12.58 us | p99=    35.45 us | mean=    13.94 us | cpu/trap=   13.71 us (warden    6.55 + stub    7.15) | traps/s=    71442 | patched   0%
cpus=1  idle  tight   | futex        | p50=     9.46 us | p99=    23.84 us | mean=     9.81 us | cpu/trap=    9.85 us (warden    4.43 + stub    5.43) | traps/s=   101430 | patched   0%
cpus=1  idle  tight   | adapt 50us   | p50=     9.48 us | p99=    30.75 us | mean=    10.40 us | cpu/trap=   10.23 us (warden    4.60 + stub    5.63) | traps/s=    95665 | patched   0%
cpus=1  idle  tight   | adapt 20us   | p50=     9.43 us | p99=    26.47 us | mean=     9.97 us | cpu/trap=   10.02 us (warden    4.50 + stub    5.52) | traps/s=    99818 | patched   0%
cpus=1  idle  tight   | adapt 10us   | p50=    10.02 us | p99=    38.77 us | mean=    14.39 us | cpu/trap=   11.28 us (warden    5.02 + stub    6.26) | traps/s=    69258 | patched   0%
cpus=1  idle  tight   | adapt 5us    | p50=     9.88 us | p99=    38.26 us | mean=    11.87 us | cpu/trap=   10.98 us (warden    4.93 + stub    6.04) | traps/s=    83840 | patched   0%
cpus=1  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    13.52 us | cpu/trap=    6.54 us (children rusage minus a noop run)
cpus=1  idle  compute | spin 50us    | p50=   371.55 us | p99=  1120.76 us | mean=   408.07 us | cpu/trap=  387.45 us (warden   60.73 + stub  326.72) | traps/s=     2452 | patched   0%
cpus=1  idle  compute | spin 10us    | p50=   310.54 us | p99=   521.03 us | mean=   337.01 us | cpu/trap=  329.85 us (warden   20.17 + stub  309.68) | traps/s=     2968 | patched   0%
cpus=1  idle  compute | spin 5us     | p50=   297.01 us | p99=   454.90 us | mean=   315.42 us | cpu/trap=  314.11 us (warden   14.34 + stub  299.77) | traps/s=     3170 | patched   0%
cpus=1  idle  compute | spin 2us     | p50=   300.95 us | p99=   442.84 us | mean=   318.70 us | cpu/trap=  318.20 us (warden   10.74 + stub  307.47) | traps/s=     3138 | patched   0%
cpus=1  idle  compute | futex        | p50=   313.75 us | p99=   553.83 us | mean=   331.35 us | cpu/trap=  326.97 us (warden    9.79 + stub  317.18) | traps/s=     3018 | patched   0%
cpus=1  idle  compute | adapt 50us   | p50=   309.69 us | p99=   523.82 us | mean=   330.17 us | cpu/trap=  329.46 us (warden    9.86 + stub  319.60) | traps/s=     3030 | patched   0%
cpus=1  idle  compute | adapt 20us   | p50=   302.76 us | p99=  3592.05 us | mean=   361.60 us | cpu/trap=  315.17 us (warden   10.09 + stub  305.08) | traps/s=     2765 | patched   0%
cpus=1  idle  compute | adapt 10us   | p50=   304.60 us | p99=   776.30 us | mean=   338.58 us | cpu/trap=  325.82 us (warden    9.69 + stub  316.13) | traps/s=     2955 | patched   0%
cpus=1  idle  compute | adapt 5us    | p50=   322.27 us | p99=  3933.61 us | mean=   422.80 us | cpu/trap=  339.32 us (warden   10.84 + stub  328.48) | traps/s=     2365 | patched   0%
cpus=1  idle  burst   | spin 50us    | p50=    62.52 us | p99=  3204.21 us | mean=   133.84 us | cpu/trap=  128.72 us (warden   55.91 + stub   72.81) | traps/s=     7470 | patched   0%
cpus=1  idle  burst   | spin 10us    | p50=    21.94 us | p99=  3088.65 us | mean=    83.68 us | cpu/trap=   74.64 us (warden   15.77 + stub   58.86) | traps/s=    12000 | patched   0%
cpus=1  idle  burst   | spin 5us     | p50=    16.68 us | p99=  3353.66 us | mean=   101.47 us | cpu/trap=   68.75 us (warden   11.19 + stub   57.56) | traps/s=     9850 | patched   0%
cpus=1  idle  burst   | spin 2us     | p50=    13.31 us | p99=  3236.52 us | mean=    83.76 us | cpu/trap=   63.36 us (warden    8.02 + stub   55.34) | traps/s=    12000 | patched   0%
cpus=1  idle  burst   | futex        | p50=    10.30 us | p99=  2988.10 us | mean=    76.98 us | cpu/trap=   58.28 us (warden    5.55 + stub   52.72) | traps/s=    12992 | patched   0%
cpus=1  idle  burst   | adapt 50us   | p50=    11.08 us | p99=  3258.82 us | mean=    72.39 us | cpu/trap=   63.63 us (warden    5.63 + stub   58.00) | traps/s=    13920 | patched   0%
cpus=1  idle  burst   | adapt 20us   | p50=    10.86 us | p99=  2951.48 us | mean=    59.92 us | cpu/trap=   59.98 us (warden    5.45 + stub   54.54) | traps/s=    16800 | patched   0%
cpus=1  idle  burst   | adapt 10us   | p50=    10.93 us | p99=  3184.92 us | mean=    65.63 us | cpu/trap=   62.53 us (warden    5.40 + stub   57.13) | traps/s=    15360 | patched   0%
cpus=1  idle  burst   | adapt 5us    | p50=    10.86 us | p99=  3077.41 us | mean=    61.87 us | cpu/trap=   61.59 us (warden    5.55 + stub   56.04) | traps/s=    16160 | patched   0%
cpus=1  idle  wblock  | spin 50us    | p50=   114.71 us | p99=   645.76 us | mean=   141.26 us | cpu/trap=  111.76 us (warden   55.35 + stub   56.41) | traps/s=     5585 | patched   0%
cpus=1  idle  wblock  | spin 10us    | p50=    31.57 us | p99=   174.96 us | mean=    37.05 us | cpu/trap=   31.57 us (warden   15.71 + stub   15.86) | traps/s=    14240 | patched   0%
cpus=1  idle  wblock  | spin 5us     | p50=    19.34 us | p99=    78.38 us | mean=    25.04 us | cpu/trap=   20.91 us (warden   10.17 + stub   10.74) | traps/s=    16640 | patched   0%
cpus=1  idle  wblock  | spin 2us     | p50=    13.56 us | p99=    77.97 us | mean=    17.70 us | cpu/trap=   16.27 us (warden    7.82 + stub    8.45) | traps/s=    19355 | patched   0%
cpus=1  idle  wblock  | futex        | p50=    10.22 us | p99=    77.95 us | mean=    14.83 us | cpu/trap=   12.38 us (warden    5.59 + stub    6.79) | traps/s=    20480 | patched   0%
cpus=1  idle  wblock  | adapt 50us   | p50=    10.90 us | p99=    98.42 us | mean=    21.92 us | cpu/trap=   13.40 us (warden    5.95 + stub    7.45) | traps/s=    17760 | patched   0%
cpus=1  idle  wblock  | adapt 20us   | p50=    11.26 us | p99=   102.89 us | mean=    21.66 us | cpu/trap=   13.63 us (warden    6.14 + stub    7.49) | traps/s=    17718 | patched   0%
cpus=1  idle  wblock  | adapt 10us   | p50=    10.47 us | p99=   105.84 us | mean=    23.59 us | cpu/trap=   12.55 us (warden    5.73 + stub    6.82) | traps/s=    16782 | patched   0%
cpus=1  idle  wblock  | adapt 5us    | p50=    10.44 us | p99=   574.89 us | mean=    47.08 us | cpu/trap=   14.78 us (warden    6.67 + stub    8.11) | traps/s=    11560 | patched   0%
cpus=1  idle  fault   | spin 50us    | p50=   287.50 us | p99=   914.74 us | mean=   319.24 us | cpu/trap=  208.49 us (warden   89.80 + stub  118.69) | traps/s=     3125 | patched   0%
cpus=1  idle  fault   | spin 10us    | p50=    74.81 us | p99=   366.65 us | mean=    90.47 us | cpu/trap=   78.79 us (warden   33.71 + stub   45.08) | traps/s=    11045 | patched   0%
cpus=1  idle  fault   | spin 5us     | p50=    48.44 us | p99=   100.66 us | mean=    49.16 us | cpu/trap=   49.07 us (warden   18.95 + stub   30.12) | traps/s=    20318 | patched   0%
cpus=1  idle  fault   | spin 2us     | p50=    36.34 us | p99=    95.85 us | mean=    40.62 us | cpu/trap=   39.72 us (warden   15.36 + stub   24.36) | traps/s=    24588 | patched   0%
cpus=1  idle  fault   | futex        | p50=    30.99 us | p99=   233.16 us | mean=    42.21 us | cpu/trap=   33.70 us (warden   12.78 + stub   20.91) | traps/s=    23658 | patched   0%
cpus=1  idle  fault   | adapt 50us   | p50=    30.83 us | p99=    95.12 us | mean=    34.88 us | cpu/trap=   33.77 us (warden   12.63 + stub   21.14) | traps/s=    28615 | patched   0%
cpus=1  idle  fault   | adapt 20us   | p50=    31.52 us | p99=   101.63 us | mean=    35.69 us | cpu/trap=   34.85 us (warden   13.08 + stub   21.77) | traps/s=    27970 | patched   0%
cpus=1  idle  fault   | adapt 10us   | p50=    30.51 us | p99=    95.44 us | mean=    34.03 us | cpu/trap=   33.76 us (warden   12.67 + stub   21.09) | traps/s=    29330 | patched   0%
cpus=1  idle  fault   | adapt 5us    | p50=    29.29 us | p99=    89.07 us | mean=    32.56 us | cpu/trap=   32.33 us (warden   12.17 + stub   20.16) | traps/s=    30655 | patched   0%
cpus=1  idle  mm      | spin 50us    | p50=   117.07 us | p99=   178.10 us | mean=   115.22 us | cpu/trap=  113.59 us (warden   56.63 + stub   56.96) | traps/s=     8675 | patched   0%
cpus=1  idle  mm      | spin 10us    | p50=    31.77 us | p99=    62.91 us | mean=    30.83 us | cpu/trap=   30.71 us (warden   15.13 + stub   15.58) | traps/s=    32380 | patched   0%
cpus=1  idle  mm      | spin 5us     | p50=    21.02 us | p99=    51.63 us | mean=    21.66 us | cpu/trap=   21.47 us (warden   10.30 + stub   11.17) | traps/s=    46050 | patched   0%
cpus=1  idle  mm      | spin 2us     | p50=    14.41 us | p99=    49.08 us | mean=    16.17 us | cpu/trap=   16.12 us (warden    7.56 + stub    8.55) | traps/s=    61620 | patched   0%
cpus=1  idle  mm      | futex        | p50=    11.29 us | p99=    34.93 us | mean=    12.32 us | cpu/trap=   12.32 us (warden    5.30 + stub    7.02) | traps/s=    80842 | patched   0%
cpus=1  idle  mm      | adapt 50us   | p50=    11.05 us | p99=    39.13 us | mean=    12.37 us | cpu/trap=   12.39 us (warden    5.33 + stub    7.06) | traps/s=    80498 | patched   0%
cpus=1  idle  mm      | adapt 20us   | p50=    11.19 us | p99=    36.74 us | mean=    12.26 us | cpu/trap=   12.20 us (warden    5.26 + stub    6.94) | traps/s=    81222 | patched   0%
cpus=1  idle  mm      | adapt 10us   | p50=    11.40 us | p99=    37.07 us | mean=    12.54 us | cpu/trap=   12.53 us (warden    5.42 + stub    7.12) | traps/s=    79395 | patched   0%
cpus=1  idle  mm      | adapt 5us    | p50=    11.04 us | p99=    35.21 us | mean=    12.37 us | cpu/trap=   12.23 us (warden    5.29 + stub    6.94) | traps/s=    80508 | patched   0%
cpus=1  burn  tight   | spin 50us    | p50=   117.16 us | p99=  5680.23 us | mean=   300.21 us | cpu/trap=  116.71 us (warden   58.72 + stub   57.99) | traps/s=     3330 | patched   0%
cpus=1  burn  tight   | spin 10us    | p50=    36.19 us | p99=  3431.87 us | mean=   107.15 us | cpu/trap=   38.08 us (warden   18.02 + stub   20.06) | traps/s=     9362 | patched   0%
cpus=1  burn  tight   | spin 5us     | p50=    25.58 us | p99=   430.39 us | mean=    72.09 us | cpu/trap=   25.90 us (warden   12.11 + stub   13.79) | traps/s=    14078 | patched   0%
cpus=1  burn  tight   | spin 2us     | p50=    19.43 us | p99=  1143.35 us | mean=    62.94 us | cpu/trap=   20.96 us (warden    9.75 + stub   11.21) | traps/s=    15875 | patched   0%
cpus=1  burn  tight   | futex        | p50=    15.45 us | p99=  1114.83 us | mean=    54.35 us | cpu/trap=   16.40 us (warden    7.34 + stub    9.06) | traps/s=    18380 | patched   0%
cpus=1  burn  tight   | adapt 50us   | p50=    15.15 us | p99=  1086.45 us | mean=    47.18 us | cpu/trap=   16.02 us (warden    7.11 + stub    8.91) | traps/s=    21228 | patched   0%
cpus=1  burn  tight   | adapt 20us   | p50=    14.96 us | p99=    70.94 us | mean=    45.02 us | cpu/trap=   15.77 us (warden    7.01 + stub    8.76) | traps/s=    22265 | patched   0%
cpus=1  burn  tight   | adapt 10us   | p50=    15.16 us | p99=    47.33 us | mean=    43.63 us | cpu/trap=   15.37 us (warden    6.87 + stub    8.49) | traps/s=    22890 | patched   0%
cpus=1  burn  tight   | adapt 5us    | p50=    15.37 us | p99=    51.13 us | mean=    45.55 us | cpu/trap=   16.05 us (warden    7.19 + stub    8.86) | traps/s=    22020 | patched   0%
cpus=1  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    80.89 us | cpu/trap=   20.98 us (children rusage minus a noop run)
cpus=1  pack  tight   | spin 50us    | p50=   230.96 us | p99=   804.68 us | mean=   254.16 us | cpu/trap=  121.30 us (warden   59.61 + stub   61.69) | traps/s=     7872 | patched   0%
cpus=1  pack  tight   | spin 10us    | p50=    66.86 us | p99=   158.83 us | mean=    72.88 us | cpu/trap=   35.59 us (warden   16.96 + stub   18.63) | traps/s=    27425 | patched   0%
cpus=1  pack  tight   | spin 5us     | p50=    46.71 us | p99=   133.78 us | mean=    52.42 us | cpu/trap=   25.78 us (warden   11.92 + stub   13.86) | traps/s=    38110 | patched   0%
cpus=1  pack  tight   | spin 2us     | p50=    34.80 us | p99=    92.73 us | mean=    38.16 us | cpu/trap=   19.01 us (warden    8.45 + stub   10.55) | traps/s=    52335 | patched   0%
cpus=1  pack  tight   | futex        | p50=    26.84 us | p99=    67.10 us | mean=    28.66 us | cpu/trap=   14.33 us (warden    5.91 + stub    8.42) | traps/s=    69648 | patched   0%
cpus=1  pack  tight   | adapt 50us   | p50=    26.10 us | p99=    73.68 us | mean=    28.20 us | cpu/trap=   13.99 us (warden    5.82 + stub    8.17) | traps/s=    70788 | patched   0%
cpus=1  pack  tight   | adapt 20us   | p50=    25.45 us | p99=    67.73 us | mean=    27.77 us | cpu/trap=   13.71 us (warden    5.67 + stub    8.04) | traps/s=    71890 | patched   0%
cpus=1  pack  tight   | adapt 10us   | p50=    25.20 us | p99=    63.32 us | mean=    26.88 us | cpu/trap=   13.42 us (warden    5.56 + stub    7.87) | traps/s=    74255 | patched   0%
cpus=1  pack  tight   | adapt 5us    | p50=    25.24 us | p99=    62.68 us | mean=    26.75 us | cpu/trap=   13.40 us (warden    5.54 + stub    7.87) | traps/s=    74625 | patched   0%
cpus=1  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    29.95 us | cpu/trap=   16.15 us (children rusage minus a noop run)
cpus=1  done | loadavg 47.71 43.71 66.59
--- 2 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] ---
cpus=2  idle  tight   | spin 50us    | p50=     2.46 us | p99=     5.79 us | mean=     2.68 us | cpu/trap=    5.36 us (warden    2.68 + stub    2.68) | traps/s=   366915 | patched   0%
cpus=2  idle  tight   | spin 10us    | p50=     2.32 us | p99=    83.07 us | mean=     3.95 us | cpu/trap=    6.44 us (warden    3.17 + stub    3.27) | traps/s=   249842 | patched   0%
cpus=2  idle  tight   | spin 5us     | p50=     2.54 us | p99=   154.16 us | mean=    21.82 us | cpu/trap=   20.91 us (warden   10.21 + stub   10.70) | traps/s=    45685 | patched   0%
cpus=2  idle  tight   | spin 2us     | p50=    76.88 us | p99=   141.52 us | mean=    56.87 us | cpu/trap=   51.68 us (warden   25.07 + stub   26.60) | traps/s=    17550 | patched   0%
cpus=2  idle  tight   | futex        | p50=    87.23 us | p99=   177.90 us | mean=    74.41 us | cpu/trap=   62.69 us (warden   29.85 + stub   32.84) | traps/s=    13415 | patched   0%
cpus=2  idle  tight   | adapt 50us   | p50=     2.41 us | p99=     5.87 us | mean=     2.75 us | cpu/trap=    5.42 us (warden    2.71 + stub    2.71) | traps/s=   357742 | patched   0%
cpus=2  idle  tight   | adapt 20us   | p50=    10.17 us | p99=   102.96 us | mean=    16.68 us | cpu/trap=   15.24 us (warden    6.93 + stub    8.30) | traps/s=    59735 | patched   0%
cpus=2  idle  tight   | adapt 10us   | p50=    10.24 us | p99=    45.02 us | mean=    12.43 us | cpu/trap=   11.67 us (warden    5.27 + stub    6.40) | traps/s=    80110 | patched   0%
cpus=2  idle  tight   | adapt 5us    | p50=    10.11 us | p99=    40.60 us | mean=    12.09 us | cpu/trap=   11.24 us (warden    5.08 + stub    6.16) | traps/s=    82370 | patched   0%
cpus=2  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    15.23 us | cpu/trap=   15.96 us (children rusage minus a noop run)
cpus=2  idle  compute | spin 50us    | p50=   363.90 us | p99=   814.99 us | mean=   392.27 us | cpu/trap=  382.06 us (warden   61.21 + stub  320.84) | traps/s=     2550 | patched   0%
cpus=2  idle  compute | spin 10us    | p50=   338.80 us | p99=  2248.56 us | mean=   421.64 us | cpu/trap=  350.40 us (warden   20.54 + stub  329.87) | traps/s=     2372 | patched   0%
cpus=2  idle  compute | spin 5us     | p50=   331.08 us | p99=   938.13 us | mean=   374.71 us | cpu/trap=  336.64 us (warden   16.13 + stub  320.51) | traps/s=     2670 | patched   0%
cpus=2  idle  compute | spin 2us     | p50=   343.58 us | p99=  1085.29 us | mean=   393.71 us | cpu/trap=  350.19 us (warden   13.52 + stub  336.67) | traps/s=     2542 | patched   0%
cpus=2  idle  compute | futex        | p50=   335.01 us | p99=   959.44 us | mean=   385.08 us | cpu/trap=  342.93 us (warden   11.23 + stub  331.71) | traps/s=     2598 | patched   0%
cpus=2  idle  compute | adapt 50us   | p50=   317.74 us | p99=   889.87 us | mean=   351.78 us | cpu/trap=  333.88 us (warden   12.19 + stub  321.69) | traps/s=     2842 | patched   0%
cpus=2  idle  compute | adapt 20us   | p50=   315.25 us | p99=  1027.13 us | mean=   376.60 us | cpu/trap=  325.32 us (warden   10.99 + stub  314.32) | traps/s=     2655 | patched   0%
cpus=2  idle  compute | adapt 10us   | p50=   327.83 us | p99=   692.78 us | mean=   361.31 us | cpu/trap=  337.10 us (warden   11.25 + stub  325.85) | traps/s=     2768 | patched   0%
cpus=2  idle  compute | adapt 5us    | p50=   323.53 us | p99=   825.98 us | mean=   358.06 us | cpu/trap=  328.43 us (warden   10.42 + stub  318.01) | traps/s=     2792 | patched   0%
cpus=2  idle  burst   | spin 50us    | p50=     2.96 us | p99=  3105.80 us | mean=    78.37 us | cpu/trap=   80.72 us (warden   19.03 + stub   61.69) | traps/s=    12828 | patched   0%
cpus=2  idle  burst   | spin 10us    | p50=     2.62 us | p99=  2955.02 us | mean=    66.09 us | cpu/trap=   67.27 us (warden    9.52 + stub   57.75) | traps/s=    15118 | patched   0%
cpus=2  idle  burst   | spin 5us     | p50=    17.26 us | p99=  2842.28 us | mean=    78.15 us | cpu/trap=   76.71 us (warden   15.55 + stub   61.16) | traps/s=    12800 | patched   0%
cpus=2  idle  burst   | spin 2us     | p50=    13.72 us | p99=  3161.91 us | mean=    81.56 us | cpu/trap=   74.34 us (warden   11.88 + stub   62.46) | traps/s=    12320 | patched   0%
cpus=2  idle  burst   | futex        | p50=    10.92 us | p99=  2672.14 us | mean=    78.49 us | cpu/trap=   71.92 us (warden   13.23 + stub   58.69) | traps/s=    12728 | patched   0%
cpus=2  idle  burst   | adapt 50us   | p50=    11.05 us | p99=  3087.53 us | mean=    64.12 us | cpu/trap=   62.76 us (warden    5.95 + stub   56.82) | traps/s=    15680 | patched   0%
cpus=2  idle  burst   | adapt 20us   | p50=    11.20 us | p99=  3186.19 us | mean=    65.88 us | cpu/trap=   62.81 us (warden    5.87 + stub   56.94) | traps/s=    15172 | patched   0%
cpus=2  idle  burst   | adapt 10us   | p50=    11.47 us | p99=  3207.45 us | mean=    66.60 us | cpu/trap=   64.16 us (warden    5.62 + stub   58.54) | traps/s=    15040 | patched   0%
cpus=2  idle  burst   | adapt 5us    | p50=    11.14 us | p99=  2747.13 us | mean=    58.58 us | cpu/trap=   58.56 us (warden    5.66 + stub   52.90) | traps/s=    17055 | patched   0%
cpus=2  idle  wblock  | spin 50us    | p50=     2.58 us | p99=   155.71 us | mean=    25.06 us | cpu/trap=   27.51 us (warden   13.58 + stub   13.93) | traps/s=    17042 | patched   0%
cpus=2  idle  wblock  | spin 10us    | p50=     2.38 us | p99=   103.24 us | mean=    15.49 us | cpu/trap=   17.72 us (warden    8.75 + stub    8.97) | traps/s=    20668 | patched   0%
cpus=2  idle  wblock  | spin 5us     | p50=    66.63 us | p99=   169.78 us | mean=    55.41 us | cpu/trap=   53.15 us (warden   25.87 + stub   27.28) | traps/s=    11295 | patched   0%
cpus=2  idle  wblock  | spin 2us     | p50=    13.40 us | p99=   116.44 us | mean=    21.09 us | cpu/trap=   19.01 us (warden    9.20 + stub    9.81) | traps/s=    18312 | patched   0%
cpus=2  idle  wblock  | futex        | p50=    10.89 us | p99=   253.33 us | mean=    24.46 us | cpu/trap=   14.12 us (warden    6.47 + stub    7.65) | traps/s=    17120 | patched   0%
cpus=2  idle  wblock  | adapt 50us   | p50=    10.33 us | p99=   212.09 us | mean=    22.10 us | cpu/trap=   12.49 us (warden    5.66 + stub    6.83) | traps/s=    17760 | patched   0%
cpus=2  idle  wblock  | adapt 20us   | p50=    10.95 us | p99=   268.52 us | mean=    25.62 us | cpu/trap=   14.19 us (warden    6.59 + stub    7.61) | traps/s=    16302 | patched   0%
cpus=2  idle  wblock  | adapt 10us   | p50=    10.88 us | p99=   155.87 us | mean=    20.21 us | cpu/trap=   13.76 us (warden    6.30 + stub    7.46) | traps/s=    17625 | patched   0%
cpus=2  idle  wblock  | adapt 5us    | p50=    10.24 us | p99=    90.10 us | mean=    16.30 us | cpu/trap=   12.14 us (warden    5.61 + stub    6.52) | traps/s=    19445 | patched   0%
cpus=2  idle  fault   | spin 50us    | p50=   217.11 us | p99=   595.57 us | mean=   211.76 us | cpu/trap=  230.39 us (warden   94.99 + stub  135.39) | traps/s=     4722 | patched   0%
cpus=2  idle  fault   | spin 10us    | p50=    74.48 us | p99=   342.36 us | mean=    92.53 us | cpu/trap=   87.91 us (warden   37.74 + stub   50.18) | traps/s=    10822 | patched   0%
cpus=2  idle  fault   | spin 5us     | p50=    50.69 us | p99=   182.57 us | mean=    59.32 us | cpu/trap=   55.64 us (warden   21.46 + stub   34.18) | traps/s=    16835 | patched   0%
cpus=2  idle  fault   | spin 2us     | p50=    39.78 us | p99=   192.78 us | mean=    58.49 us | cpu/trap=   53.51 us (warden   20.51 + stub   33.01) | traps/s=    17078 | patched   0%
cpus=2  idle  fault   | futex        | p50=    32.08 us | p99=   251.45 us | mean=    48.43 us | cpu/trap=   41.61 us (warden   16.64 + stub   24.97) | traps/s=    20620 | patched   0%
cpus=2  idle  fault   | adapt 50us   | p50=    31.89 us | p99=   330.30 us | mean=    50.97 us | cpu/trap=   41.80 us (warden   17.60 + stub   24.20) | traps/s=    19595 | patched   0%
cpus=2  idle  fault   | adapt 20us   | p50=    31.75 us | p99=   123.91 us | mean=    40.86 us | cpu/trap=   37.30 us (warden   13.75 + stub   23.55) | traps/s=    24560 | patched   0%
cpus=2  idle  fault   | adapt 10us   | p50=    32.49 us | p99=    74.33 us | mean=    33.77 us | cpu/trap=   33.44 us (warden   12.95 + stub   20.49) | traps/s=    29722 | patched   0%
cpus=2  idle  fault   | adapt 5us    | p50=    32.94 us | p99=   399.54 us | mean=    72.56 us | cpu/trap=   55.68 us (warden   23.02 + stub   32.66) | traps/s=    13768 | patched   0%
cpus=2  idle  mm      | spin 50us    | p50=     3.09 us | p99=    14.39 us | mean=     3.85 us | cpu/trap=    7.09 us (warden    3.54 + stub    3.55) | traps/s=   256872 | patched   0%
cpus=2  idle  mm      | spin 10us    | p50=     3.20 us | p99=    99.68 us | mean=    10.30 us | cpu/trap=   12.94 us (warden    6.22 + stub    6.73) | traps/s=    96712 | patched   0%
cpus=2  idle  mm      | spin 5us     | p50=    20.45 us | p99=    96.80 us | mean=    22.15 us | cpu/trap=   21.59 us (warden   10.33 + stub   11.26) | traps/s=    45022 | patched   0%
cpus=2  idle  mm      | spin 2us     | p50=    14.59 us | p99=    61.50 us | mean=    16.82 us | cpu/trap=   16.74 us (warden    7.66 + stub    9.08) | traps/s=    59238 | patched   0%
cpus=2  idle  mm      | futex        | p50=    11.06 us | p99=    34.90 us | mean=    12.51 us | cpu/trap=   12.16 us (warden    5.22 + stub    6.94) | traps/s=    79575 | patched   0%
cpus=2  idle  mm      | adapt 50us   | p50=    10.88 us | p99=    85.62 us | mean=    14.77 us | cpu/trap=   12.94 us (warden    5.57 + stub    7.36) | traps/s=    67468 | patched   0%
cpus=2  idle  mm      | adapt 20us   | p50=    11.03 us | p99=    59.26 us | mean=    13.44 us | cpu/trap=   12.56 us (warden    5.42 + stub    7.14) | traps/s=    74122 | patched   0%
cpus=2  idle  mm      | adapt 10us   | p50=    11.37 us | p99=   103.10 us | mean=    16.93 us | cpu/trap=   15.61 us (warden    6.79 + stub    8.82) | traps/s=    58845 | patched   0%
cpus=2  idle  mm      | adapt 5us    | p50=    11.61 us | p99=    35.95 us | mean=    12.85 us | cpu/trap=   12.65 us (warden    5.44 + stub    7.21) | traps/s=    77485 | patched   0%
cpus=2  split tight   | spin 50us    | p50=     2.31 us | p99=     8.10 us | mean=     3.30 us | cpu/trap=    5.43 us (warden    2.69 + stub    2.74) | traps/s=   299568 | patched   0%
cpus=2  split tight   | spin 10us    | p50=     2.42 us | p99=    94.19 us | mean=     5.25 us | cpu/trap=    7.35 us (warden    3.63 + stub    3.72) | traps/s=   188998 | patched   0%
cpus=2  split tight   | spin 5us     | p50=     2.35 us | p99=   159.09 us | mean=    12.91 us | cpu/trap=   10.00 us (warden    4.73 + stub    5.27) | traps/s=    77178 | patched   0%
cpus=2  split tight   | spin 2us     | p50=    59.24 us | p99=   690.88 us | mean=    97.65 us | cpu/trap=   45.22 us (warden   21.96 + stub   23.26) | traps/s=    10230 | patched   0%
cpus=2  split tight   | futex        | p50=    58.48 us | p99=   658.58 us | mean=    81.96 us | cpu/trap=   57.14 us (warden   33.33 + stub   23.81) | traps/s=    12182 | patched   0%
cpus=2  split tight   | adapt 50us   | p50=     2.38 us | p99=     6.03 us | mean=     2.77 us | cpu/trap=    5.41 us (warden    2.71 + stub    2.71) | traps/s=   356280 | patched   0%
cpus=2  split tight   | adapt 20us   | p50=     3.56 us | p99=   576.29 us | mean=    65.53 us | cpu/trap=   34.03 us (warden   16.48 + stub   17.56) | traps/s=    15238 | patched   0%
cpus=2  split tight   | adapt 10us   | p50=     2.35 us | p99=   191.55 us | mean=    27.90 us | cpu/trap=    9.48 us (warden    4.67 + stub    4.81) | traps/s=    35868 | patched   0%
cpus=2  split tight   | adapt 5us    | p50=    16.80 us | p99=  2795.80 us | mean=    68.21 us | cpu/trap=   27.54 us (warden   13.18 + stub   14.35) | traps/s=    14645 | patched   0%
cpus=2  split burst   | spin 50us    | p50=     2.35 us | p99=  3076.02 us | mean=    62.15 us | cpu/trap=   57.40 us (warden    4.50 + stub   52.90) | traps/s=    16160 | patched   0%
cpus=2  split burst   | spin 10us    | p50=     2.50 us | p99=  3119.08 us | mean=    73.46 us | cpu/trap=   55.89 us (warden    3.94 + stub   51.95) | traps/s=    13762 | patched   0%
cpus=2  split burst   | spin 5us     | p50=     2.42 us | p99=  3072.99 us | mean=    77.12 us | cpu/trap=   60.18 us (warden    6.98 + stub   53.21) | traps/s=    12960 | patched   0%
cpus=2  split burst   | spin 2us     | p50=    24.87 us | p99=  3861.54 us | mean=   177.38 us | cpu/trap=   96.53 us (warden   22.98 + stub   73.55) | traps/s=     5638 | patched   0%
cpus=2  split burst   | futex        | p50=    52.89 us | p99=  3574.65 us | mean=   149.72 us | cpu/trap=   96.54 us (warden   27.37 + stub   69.17) | traps/s=     6725 | patched   0%
cpus=2  split burst   | adapt 50us   | p50=     2.48 us | p99=  3234.81 us | mean=    73.55 us | cpu/trap=   59.34 us (warden    5.62 + stub   53.71) | traps/s=    13920 | patched   0%
cpus=2  split burst   | adapt 20us   | p50=    65.06 us | p99=  3003.38 us | mean=   109.17 us | cpu/trap=   90.65 us (warden   21.95 + stub   68.70) | traps/s=     9152 | patched   0%
cpus=2  split burst   | adapt 10us   | p50=    67.93 us | p99=  3350.90 us | mean=   162.34 us | cpu/trap=  109.51 us (warden   32.09 + stub   77.42) | traps/s=     6155 | patched   0%
cpus=2  split burst   | adapt 5us    | p50=    84.39 us | p99=  4066.41 us | mean=   224.69 us | cpu/trap=  121.69 us (warden   34.99 + stub   86.70) | traps/s=     4490 | patched   0%
cpus=2  split mm      | spin 50us    | p50=     3.16 us | p99=    13.96 us | mean=     7.01 us | cpu/trap=    7.32 us (warden    3.64 + stub    3.68) | traps/s=   141775 | patched   0%
cpus=2  split mm      | spin 10us    | p50=     2.94 us | p99=    92.03 us | mean=     7.45 us | cpu/trap=    8.20 us (warden    3.97 + stub    4.23) | traps/s=   134005 | patched   0%
cpus=2  split mm      | spin 5us     | p50=     3.22 us | p99=   119.82 us | mean=    17.47 us | cpu/trap=   14.24 us (warden    6.01 + stub    8.23) | traps/s=    57640 | patched   0%
cpus=2  split mm      | spin 2us     | p50=    28.91 us | p99=   356.54 us | mean=    60.90 us | cpu/trap=   47.41 us (warden   21.33 + stub   26.09) | traps/s=    16392 | patched   0%
cpus=2  split mm      | futex        | p50=    96.39 us | p99=   507.28 us | mean=   116.22 us | cpu/trap=   71.68 us (warden   31.97 + stub   39.71) | traps/s=     8592 | patched   0%
cpus=2  split mm      | adapt 50us   | p50=     2.95 us | p99=    54.94 us | mean=     6.67 us | cpu/trap=    7.74 us (warden    3.83 + stub    3.91) | traps/s=   149095 | patched   0%
cpus=2  split mm      | adapt 20us   | p50=     3.07 us | p99=   113.47 us | mean=    15.30 us | cpu/trap=    9.27 us (warden    4.50 + stub    4.78) | traps/s=    65492 | patched   0%
cpus=2  split mm      | adapt 10us   | p50=     3.19 us | p99=   200.19 us | mean=    21.66 us | cpu/trap=   15.50 us (warden    7.53 + stub    7.97) | traps/s=    46048 | patched   0%
cpus=2  split mm      | adapt 5us    | p50=    47.79 us | p99=   475.02 us | mean=    74.91 us | cpu/trap=   51.00 us (warden   21.86 + stub   29.13) | traps/s=    13435 | patched   0%
cpus=2  burn  tight   | spin 50us    | p50=   125.12 us | p99=  3982.02 us | mean=   468.49 us | cpu/trap=  123.42 us (warden   60.85 + stub   62.57) | traps/s=     2135 | patched   0%
cpus=2  burn  tight   | spin 10us    | p50=    35.09 us | p99=  3897.39 us | mean=   128.85 us | cpu/trap=   34.72 us (warden   15.96 + stub   18.76) | traps/s=     7782 | patched   0%
cpus=2  burn  tight   | spin 5us     | p50=    25.13 us | p99=  1521.62 us | mean=    67.13 us | cpu/trap=   23.33 us (warden   10.18 + stub   13.16) | traps/s=    14882 | patched   0%
cpus=2  burn  tight   | spin 2us     | p50=    19.11 us | p99=   824.25 us | mean=    59.65 us | cpu/trap=   22.13 us (warden   10.21 + stub   11.92) | traps/s=    16785 | patched   0%
cpus=2  burn  tight   | futex        | p50=    14.81 us | p99=    62.08 us | mean=    40.53 us | cpu/trap=   15.20 us (warden    6.74 + stub    8.46) | traps/s=    24680 | patched   0%
cpus=2  burn  tight   | adapt 50us   | p50=    11.44 us | p99=    39.28 us | mean=    27.88 us | cpu/trap=   13.49 us (warden    5.88 + stub    7.62) | traps/s=    35800 | patched   0%
cpus=2  burn  tight   | adapt 20us   | p50=    11.52 us | p99=    39.95 us | mean=    31.06 us | cpu/trap=   13.75 us (warden    5.98 + stub    7.78) | traps/s=    32150 | patched   0%
cpus=2  burn  tight   | adapt 10us   | p50=    13.63 us | p99=    52.47 us | mean=    38.68 us | cpu/trap=   14.17 us (warden    6.16 + stub    8.00) | traps/s=    25820 | patched   0%
cpus=2  burn  tight   | adapt 5us    | p50=    15.61 us | p99=    94.63 us | mean=    62.83 us | cpu/trap=   16.72 us (warden    7.44 + stub    9.27) | traps/s=    16060 | patched   0%
cpus=2  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    55.74 us | cpu/trap=   21.94 us (children rusage minus a noop run)
cpus=2  pack  tight   | spin 50us    | p50=     3.09 us | p99=   748.32 us | mean=   120.03 us | cpu/trap=   56.30 us (warden   27.79 + stub   28.51) | traps/s=    33310 | patched   0%
cpus=2  pack  tight   | spin 10us    | p50=    63.52 us | p99=   330.33 us | mean=    66.71 us | cpu/trap=   29.83 us (warden   14.32 + stub   15.51) | traps/s=    59972 | patched   0%
cpus=2  pack  tight   | spin 5us     | p50=    41.66 us | p99=   128.39 us | mean=    40.94 us | cpu/trap=   19.44 us (warden    9.13 + stub   10.32) | traps/s=    97610 | patched   0%
cpus=2  pack  tight   | spin 2us     | p50=    31.65 us | p99=   138.57 us | mean=    40.65 us | cpu/trap=   17.21 us (warden    7.91 + stub    9.30) | traps/s=    98238 | patched   0%
cpus=2  pack  tight   | futex        | p50=    24.43 us | p99=    71.11 us | mean=    26.29 us | cpu/trap=   13.12 us (warden    5.53 + stub    7.59) | traps/s=   151898 | patched   0%
cpus=2  pack  tight   | adapt 50us   | p50=    14.58 us | p99=    90.78 us | mean=    23.79 us | cpu/trap=   11.92 us (warden    5.21 + stub    6.70) | traps/s=   167742 | patched   0%
cpus=2  pack  tight   | adapt 20us   | p50=    24.93 us | p99=   135.24 us | mean=    30.63 us | cpu/trap=   13.14 us (warden    5.65 + stub    7.49) | traps/s=   130370 | patched   0%
cpus=2  pack  tight   | adapt 10us   | p50=    24.51 us | p99=    84.53 us | mean=    26.19 us | cpu/trap=   13.00 us (warden    5.57 + stub    7.44) | traps/s=   152385 | patched   0%
cpus=2  pack  tight   | adapt 5us    | p50=    24.27 us | p99=   137.59 us | mean=    29.38 us | cpu/trap=   13.44 us (warden    5.74 + stub    7.70) | traps/s=   135900 | patched   0%
cpus=2  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    38.51 us | cpu/trap=   20.75 us (children rusage minus a noop run)
cpus=2  done | loadavg 45.73 43.48 65.29
--- 4 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=4  idle  tight   | spin 50us    | p50=     2.35 us | p99=   111.98 us | mean=     5.25 us | cpu/trap=    6.81 us (warden    3.39 + stub    3.42) | traps/s=   188732 | patched   0%
cpus=4  idle  tight   | spin 10us    | p50=    31.53 us | p99=    63.26 us | mean=    30.68 us | cpu/trap=   29.86 us (warden   14.69 + stub   15.17) | traps/s=    32528 | patched   0%
cpus=4  idle  tight   | spin 5us     | p50=    17.88 us | p99=    60.11 us | mean=    20.38 us | cpu/trap=   19.12 us (warden    9.27 + stub    9.84) | traps/s=    48885 | patched   0%
cpus=4  idle  tight   | spin 2us     | p50=    14.31 us | p99=    45.95 us | mean=    14.88 us | cpu/trap=   19.27 us (warden    9.38 + stub    9.89) | traps/s=    66952 | patched   0%
cpus=4  idle  tight   | futex        | p50=     9.86 us | p99=    33.85 us | mean=    11.50 us | cpu/trap=   11.53 us (warden    5.20 + stub    6.34) | traps/s=    86542 | patched   0%
cpus=4  idle  tight   | adapt 50us   | p50=     9.44 us | p99=    39.98 us | mean=    11.87 us | cpu/trap=   10.54 us (warden    4.73 + stub    5.80) | traps/s=    83912 | patched   0%
cpus=4  idle  tight   | adapt 20us   | p50=     9.24 us | p99=    33.04 us | mean=    10.44 us | cpu/trap=   10.31 us (warden    4.63 + stub    5.68) | traps/s=    95305 | patched   0%
cpus=4  idle  tight   | adapt 10us   | p50=    10.16 us | p99=    47.47 us | mean=    13.84 us | cpu/trap=   11.85 us (warden    5.26 + stub    6.59) | traps/s=    71942 | patched   0%
cpus=4  idle  tight   | adapt 5us    | p50=     9.50 us | p99=    32.98 us | mean=    11.82 us | cpu/trap=   10.53 us (warden    4.75 + stub    5.78) | traps/s=    84172 | patched   0%
cpus=4  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    15.09 us | cpu/trap=   14.51 us (children rusage minus a noop run)
cpus=4  idle  compute | spin 50us    | p50=   354.84 us | p99=  3570.63 us | mean=   449.29 us | cpu/trap=  369.56 us (warden   62.92 + stub  306.65) | traps/s=     2245 | patched   0%
cpus=4  idle  compute | spin 10us    | p50=   319.15 us | p99=  1111.05 us | mean=   366.26 us | cpu/trap=  329.99 us (warden   20.59 + stub  309.40) | traps/s=     2740 | patched   0%
cpus=4  idle  compute | spin 5us     | p50=   299.80 us | p99=   893.78 us | mean=   347.84 us | cpu/trap=  315.22 us (warden   14.86 + stub  300.36) | traps/s=     2875 | patched   0%
cpus=4  idle  compute | spin 2us     | p50=   293.71 us | p99=  4593.47 us | mean=   395.61 us | cpu/trap=  311.67 us (warden   12.42 + stub  299.26) | traps/s=     2528 | patched   0%
cpus=4  idle  compute | futex        | p50=   286.44 us | p99=  5520.49 us | mean=   485.08 us | cpu/trap=  301.67 us (warden   10.76 + stub  290.91) | traps/s=     2062 | patched   0%
cpus=4  idle  compute | adapt 50us   | p50=   304.24 us | p99=  1141.14 us | mean=   354.27 us | cpu/trap=  313.05 us (warden    9.92 + stub  303.13) | traps/s=     2822 | patched   0%
cpus=4  idle  compute | adapt 20us   | p50=   291.92 us | p99=  2084.29 us | mean=   389.03 us | cpu/trap=  302.30 us (warden   12.01 + stub  290.29) | traps/s=     2572 | patched   0%
cpus=4  idle  compute | adapt 10us   | p50=   328.55 us | p99=  3108.30 us | mean=   451.95 us | cpu/trap=  336.70 us (warden   11.80 + stub  324.89) | traps/s=     2212 | patched   0%
cpus=4  idle  compute | adapt 5us    | p50=   321.87 us | p99=   897.39 us | mean=   366.69 us | cpu/trap=  327.16 us (warden   14.02 + stub  313.14) | traps/s=     2728 | patched   0%
cpus=4  idle  burst   | spin 50us    | p50=   113.77 us | p99=  3229.26 us | mean=   156.67 us | cpu/trap=  146.99 us (warden   52.40 + stub   94.60) | traps/s=     6380 | patched   0%
cpus=4  idle  burst   | spin 10us    | p50=    22.33 us | p99=  3136.15 us | mean=    84.27 us | cpu/trap=   74.95 us (warden   14.66 + stub   60.29) | traps/s=    12000 | patched   0%
cpus=4  idle  burst   | spin 5us     | p50=    17.20 us | p99=  3130.93 us | mean=    76.86 us | cpu/trap=   69.48 us (warden   10.88 + stub   58.61) | traps/s=    13022 | patched   0%
cpus=4  idle  burst   | spin 2us     | p50=    13.15 us | p99=  2994.79 us | mean=    64.43 us | cpu/trap=   62.00 us (warden    7.73 + stub   54.27) | traps/s=    15520 | patched   0%
cpus=4  idle  burst   | futex        | p50=    10.98 us | p99=  3141.92 us | mean=    73.98 us | cpu/trap=   62.69 us (warden    6.72 + stub   55.98) | traps/s=    13508 | patched   0%
cpus=4  idle  burst   | adapt 50us   | p50=    10.95 us | p99=  3007.40 us | mean=    71.84 us | cpu/trap=   60.32 us (warden    5.62 + stub   54.70) | traps/s=    13920 | patched   0%
cpus=4  idle  burst   | adapt 20us   | p50=    10.31 us | p99=  3129.86 us | mean=    77.41 us | cpu/trap=   62.11 us (warden    6.40 + stub   55.70) | traps/s=    12950 | patched   0%
cpus=4  idle  burst   | adapt 10us   | p50=    10.66 us | p99=  2954.41 us | mean=    63.38 us | cpu/trap=   58.20 us (warden    5.60 + stub   52.60) | traps/s=    15840 | patched   0%
cpus=4  idle  burst   | adapt 5us    | p50=    11.15 us | p99=  3036.38 us | mean=    67.58 us | cpu/trap=   62.02 us (warden    6.26 + stub   55.76) | traps/s=    14898 | patched   0%
cpus=4  idle  wblock  | spin 50us    | p50=     2.75 us | p99=   196.78 us | mean=    48.39 us | cpu/trap=   47.04 us (warden   23.38 + stub   23.66) | traps/s=    12160 | patched   0%
cpus=4  idle  wblock  | spin 10us    | p50=    29.28 us | p99=   119.23 us | mean=    30.08 us | cpu/trap=   25.73 us (warden   12.70 + stub   13.02) | traps/s=    15390 | patched   0%
cpus=4  idle  wblock  | spin 5us     | p50=    20.04 us | p99=    80.04 us | mean=    21.51 us | cpu/trap=   20.98 us (warden   10.33 + stub   10.65) | traps/s=    17922 | patched   0%
cpus=4  idle  wblock  | spin 2us     | p50=    14.49 us | p99=   150.04 us | mean=    24.41 us | cpu/trap=   16.93 us (warden    8.19 + stub    8.73) | traps/s=    17440 | patched   0%
cpus=4  idle  wblock  | futex        | p50=    10.63 us | p99=    45.43 us | mean=    15.22 us | cpu/trap=   12.18 us (warden    5.61 + stub    6.57) | traps/s=    20148 | patched   0%
cpus=4  idle  wblock  | adapt 50us   | p50=    10.35 us | p99=    77.99 us | mean=    15.33 us | cpu/trap=   12.50 us (warden    5.72 + stub    6.78) | traps/s=    19490 | patched   0%
cpus=4  idle  wblock  | adapt 20us   | p50=    10.05 us | p99=    71.83 us | mean=    13.33 us | cpu/trap=   11.96 us (warden    5.45 + stub    6.50) | traps/s=    20750 | patched   0%
cpus=4  idle  wblock  | adapt 10us   | p50=    10.13 us | p99=    61.97 us | mean=    13.21 us | cpu/trap=   11.81 us (warden    5.41 + stub    6.40) | traps/s=    21545 | patched   0%
cpus=4  idle  wblock  | adapt 5us    | p50=    12.11 us | p99=    84.38 us | mean=    23.81 us | cpu/trap=   15.09 us (warden    6.85 + stub    8.23) | traps/s=    17428 | patched   0%
cpus=4  idle  fault   | spin 50us    | p50=   239.81 us | p99=   674.08 us | mean=   230.60 us | cpu/trap=  233.42 us (warden  100.53 + stub  132.89) | traps/s=     4335 | patched   0%
cpus=4  idle  fault   | spin 10us    | p50=    74.24 us | p99=   184.76 us | mean=    81.42 us | cpu/trap=   80.06 us (warden   34.52 + stub   45.54) | traps/s=    12270 | patched   0%
cpus=4  idle  fault   | spin 5us     | p50=    50.59 us | p99=   312.80 us | mean=    87.97 us | cpu/trap=   82.95 us (warden   35.53 + stub   47.42) | traps/s=    11358 | patched   0%
cpus=4  idle  fault   | spin 2us     | p50=    42.75 us | p99=   459.16 us | mean=    75.46 us | cpu/trap=   59.07 us (warden   22.44 + stub   36.63) | traps/s=    13238 | patched   0%
cpus=4  idle  fault   | futex        | p50=    31.98 us | p99=   250.35 us | mean=    44.94 us | cpu/trap=   39.47 us (warden   15.21 + stub   24.27) | traps/s=    22222 | patched   0%
cpus=4  idle  fault   | adapt 50us   | p50=    31.82 us | p99=   392.16 us | mean=    57.49 us | cpu/trap=   42.64 us (warden   16.47 + stub   26.16) | traps/s=    17482 | patched   0%
cpus=4  idle  fault   | adapt 20us   | p50=    32.73 us | p99=   283.82 us | mean=    47.74 us | cpu/trap=   41.94 us (warden   16.49 + stub   25.45) | traps/s=    20925 | patched   0%
cpus=4  idle  fault   | adapt 10us   | p50=    32.77 us | p99=   144.92 us | mean=    39.10 us | cpu/trap=   36.69 us (warden   14.04 + stub   22.66) | traps/s=    25535 | patched   0%
cpus=4  idle  fault   | adapt 5us    | p50=    32.12 us | p99=    89.49 us | mean=    35.90 us | cpu/trap=   35.33 us (warden   13.64 + stub   21.70) | traps/s=    27810 | patched   0%
cpus=4  idle  mm      | spin 50us    | p50=     3.27 us | p99=   147.34 us | mean=    45.90 us | cpu/trap=   44.64 us (warden   22.29 + stub   22.34) | traps/s=    21775 | patched   0%
cpus=4  idle  mm      | spin 10us    | p50=    32.46 us | p99=   158.11 us | mean=    34.95 us | cpu/trap=   31.28 us (warden   15.31 + stub   15.97) | traps/s=    28560 | patched   0%
cpus=4  idle  mm      | spin 5us     | p50=    18.62 us | p99=    52.33 us | mean=    27.12 us | cpu/trap=   18.34 us (warden    8.85 + stub    9.49) | traps/s=    36805 | patched   0%
cpus=4  idle  mm      | spin 2us     | p50=    14.69 us | p99=    48.56 us | mean=    17.17 us | cpu/trap=   15.96 us (warden    7.51 + stub    8.45) | traps/s=    58065 | patched   0%
cpus=4  idle  mm      | futex        | p50=    10.65 us | p99=    46.04 us | mean=    16.12 us | cpu/trap=   14.07 us (warden    6.17 + stub    7.90) | traps/s=    61832 | patched   0%
cpus=4  idle  mm      | adapt 50us   | p50=    10.45 us | p99=    40.54 us | mean=    12.85 us | cpu/trap=   11.84 us (warden    5.07 + stub    6.77) | traps/s=    77740 | patched   0%
cpus=4  idle  mm      | adapt 20us   | p50=    11.01 us | p99=    40.37 us | mean=    12.65 us | cpu/trap=   12.23 us (warden    5.24 + stub    6.99) | traps/s=    78735 | patched   0%
cpus=4  idle  mm      | adapt 10us   | p50=    10.90 us | p99=    51.97 us | mean=    14.83 us | cpu/trap=   12.64 us (warden    5.31 + stub    7.33) | traps/s=    67200 | patched   0%
cpus=4  idle  mm      | adapt 5us    | p50=    11.04 us | p99=    52.35 us | mean=    14.52 us | cpu/trap=   12.71 us (warden    5.43 + stub    7.28) | traps/s=    68600 | patched   0%
cpus=4  split tight   | spin 50us    | p50=     2.23 us | p99=     6.21 us | mean=     3.87 us | cpu/trap=    5.49 us (warden    2.74 + stub    2.75) | traps/s=   255562 | patched   0%
cpus=4  split tight   | spin 10us    | p50=     2.40 us | p99=    33.49 us | mean=     6.14 us | cpu/trap=    6.08 us (warden    2.97 + stub    3.11) | traps/s=   161928 | patched   0%
cpus=4  split tight   | spin 5us     | p50=     2.58 us | p99=    55.13 us | mean=     6.96 us | cpu/trap=    7.28 us (warden    3.69 + stub    3.59) | traps/s=   142938 | patched   0%
cpus=4  split tight   | spin 2us     | p50=    24.95 us | p99=   543.26 us | mean=    72.44 us | cpu/trap=   39.56 us (warden   19.76 + stub   19.80) | traps/s=    13792 | patched   0%
cpus=4  split tight   | futex        | p50=    23.68 us | p99=  2255.91 us | mean=    80.02 us | cpu/trap=   38.54 us (warden   18.89 + stub   19.65) | traps/s=    12608 | patched   0%
cpus=4  split tight   | adapt 50us   | p50=     2.53 us | p99=     6.84 us | mean=     4.73 us | cpu/trap=    5.93 us (warden    2.98 + stub    2.95) | traps/s=   210212 | patched   0%
cpus=4  split tight   | adapt 20us   | p50=     2.24 us | p99=    25.61 us | mean=     6.29 us | cpu/trap=    5.73 us (warden    2.86 + stub    2.87) | traps/s=   159325 | patched   0%
cpus=4  split tight   | adapt 10us   | p50=     2.67 us | p99=    41.60 us | mean=    16.04 us | cpu/trap=    7.00 us (warden    3.49 + stub    3.51) | traps/s=    62780 | patched   0%
cpus=4  split tight   | adapt 5us    | p50=    24.08 us | p99=   502.32 us | mean=    52.42 us | cpu/trap=   37.92 us (warden   18.57 + stub   19.35) | traps/s=    19060 | patched   0%
cpus=4  split burst   | spin 50us    | p50=     2.65 us | p99=  3046.28 us | mean=    57.85 us | cpu/trap=   54.72 us (warden    4.30 + stub   50.42) | traps/s=    17280 | patched   0%
cpus=4  split burst   | spin 10us    | p50=     2.41 us | p99=  3043.23 us | mean=    55.97 us | cpu/trap=   56.33 us (warden    3.68 + stub   52.65) | traps/s=    17920 | patched   0%
cpus=4  split burst   | spin 5us     | p50=     2.42 us | p99=  3074.85 us | mean=    64.14 us | cpu/trap=   57.71 us (warden    5.13 + stub   52.58) | traps/s=    15680 | patched   0%
cpus=4  split burst   | spin 2us     | p50=    35.08 us | p99=  3394.36 us | mean=   153.18 us | cpu/trap=   97.51 us (warden   25.00 + stub   72.51) | traps/s=     6560 | patched   0%
cpus=4  split burst   | futex        | p50=    55.06 us | p99=  3162.59 us | mean=   138.02 us | cpu/trap=  103.05 us (warden   29.31 + stub   73.74) | traps/s=     7250 | patched   0%
cpus=4  split burst   | adapt 50us   | p50=     2.67 us | p99=  3126.88 us | mean=    69.77 us | cpu/trap=   59.12 us (warden    5.40 + stub   53.72) | traps/s=    14400 | patched   0%
cpus=4  split burst   | adapt 20us   | p50=     2.37 us | p99=  3136.68 us | mean=    74.80 us | cpu/trap=   64.96 us (warden    8.72 + stub   56.24) | traps/s=    13440 | patched   0%
cpus=4  split burst   | adapt 10us   | p50=    48.22 us | p99=  3071.70 us | mean=   116.66 us | cpu/trap=   87.27 us (warden   22.16 + stub   65.11) | traps/s=     8615 | patched   0%
cpus=4  split burst   | adapt 5us    | p50=    55.85 us | p99=  3124.47 us | mean=   132.35 us | cpu/trap=   99.98 us (warden   29.65 + stub   70.33) | traps/s=     7555 | patched   0%
cpus=4  split mm      | spin 50us    | p50=     3.16 us | p99=    21.67 us | mean=     4.00 us | cpu/trap=    7.24 us (warden    3.56 + stub    3.69) | traps/s=   247265 | patched   0%
cpus=4  split mm      | spin 10us    | p50=     3.01 us | p99=    31.73 us | mean=    15.38 us | cpu/trap=    7.42 us (warden    3.70 + stub    3.72) | traps/s=    64855 | patched   0%
cpus=4  split mm      | spin 5us     | p50=     3.25 us | p99=    41.84 us | mean=     7.08 us | cpu/trap=    9.40 us (warden    4.59 + stub    4.81) | traps/s=   142445 | patched   0%
cpus=4  split mm      | spin 2us     | p50=    44.97 us | p99=  3671.91 us | mean=   120.92 us | cpu/trap=   55.37 us (warden   22.12 + stub   33.25) | traps/s=     8270 | patched   0%
cpus=4  split mm      | futex        | p50=    30.11 us | p99=  1143.66 us | mean=    82.34 us | cpu/trap=   45.69 us (warden   22.95 + stub   22.75) | traps/s=    12128 | patched   0%
cpus=4  split mm      | adapt 50us   | p50=     3.17 us | p99=    94.88 us | mean=     7.56 us | cpu/trap=   11.22 us (warden    5.33 + stub    5.88) | traps/s=   131175 | patched   0%
cpus=4  split mm      | adapt 20us   | p50=     3.60 us | p99=   317.37 us | mean=    38.40 us | cpu/trap=   25.55 us (warden   11.87 + stub   13.68) | traps/s=    25872 | patched   0%
cpus=4  split mm      | adapt 10us   | p50=    93.34 us | p99=   559.93 us | mean=   112.91 us | cpu/trap=   78.02 us (warden   35.97 + stub   42.05) | traps/s=     8842 | patched   0%
cpus=4  split mm      | adapt 5us    | p50=    92.35 us | p99=   570.84 us | mean=   113.02 us | cpu/trap=   77.78 us (warden   35.74 + stub   42.04) | traps/s=     8838 | patched   0%
cpus=4  burn  tight   | spin 50us    | p50=     2.73 us | p99=   147.42 us | mean=    45.35 us | cpu/trap=   28.87 us (warden   14.61 + stub   14.27) | traps/s=    22025 | patched   0%
cpus=4  burn  tight   | spin 10us    | p50=    21.69 us | p99=    73.36 us | mean=    42.43 us | cpu/trap=   23.66 us (warden   11.31 + stub   12.35) | traps/s=    23768 | patched   0%
cpus=4  burn  tight   | spin 5us     | p50=    18.30 us | p99=    43.62 us | mean=    21.16 us | cpu/trap=   19.11 us (warden    9.22 + stub    9.88) | traps/s=    47132 | patched   0%
cpus=4  burn  tight   | spin 2us     | p50=    12.85 us | p99=    41.76 us | mean=    17.18 us | cpu/trap=   14.14 us (warden    6.58 + stub    7.56) | traps/s=    58152 | patched   0%
cpus=4  burn  tight   | futex        | p50=    10.54 us | p99=    36.98 us | mean=    17.46 us | cpu/trap=   11.82 us (warden    5.13 + stub    6.70) | traps/s=    57115 | patched   0%
cpus=4  burn  tight   | adapt 50us   | p50=    11.18 us | p99=    44.63 us | mean=    26.19 us | cpu/trap=   12.98 us (warden    5.60 + stub    7.38) | traps/s=    38100 | patched   0%
cpus=4  burn  tight   | adapt 20us   | p50=    11.09 us | p99=    36.87 us | mean=    23.71 us | cpu/trap=   12.65 us (warden    5.43 + stub    7.22) | traps/s=    42078 | patched   0%
cpus=4  burn  tight   | adapt 10us   | p50=    10.92 us | p99=   147.19 us | mean=    27.12 us | cpu/trap=   12.78 us (warden    5.49 + stub    7.30) | traps/s=    37025 | patched   0%
cpus=4  burn  tight   | adapt 5us    | p50=    10.24 us | p99=    72.80 us | mean=    16.34 us | cpu/trap=   11.58 us (warden    5.06 + stub    6.52) | traps/s=    61480 | patched   0%
cpus=4  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    60.14 us | cpu/trap=   20.01 us (children rusage minus a noop run)
cpus=4  pack  tight   | spin 50us    | p50=     2.97 us | p99=  1428.73 us | mean=   212.50 us | cpu/trap=   53.53 us (warden   26.44 + stub   27.09) | traps/s=    37685 | patched   0%
cpus=4  pack  tight   | spin 10us    | p50=    30.52 us | p99=   367.45 us | mean=    54.67 us | cpu/trap=   24.66 us (warden   12.04 + stub   12.62) | traps/s=   146422 | patched   0%
cpus=4  pack  tight   | spin 5us     | p50=    21.49 us | p99=   212.25 us | mean=    45.57 us | cpu/trap=   21.66 us (warden   10.23 + stub   11.43) | traps/s=   175368 | patched   0%
cpus=4  pack  tight   | spin 2us     | p50=    15.14 us | p99=   143.36 us | mean=    32.82 us | cpu/trap=   16.07 us (warden    7.41 + stub    8.66) | traps/s=   243388 | patched   0%
cpus=4  pack  tight   | futex        | p50=    28.30 us | p99=   137.04 us | mean=    36.88 us | cpu/trap=   15.23 us (warden    6.51 + stub    8.72) | traps/s=   216578 | patched   0%
cpus=4  pack  tight   | adapt 50us   | p50=    24.46 us | p99=   170.83 us | mean=    33.20 us | cpu/trap=   14.70 us (warden    6.40 + stub    8.29) | traps/s=   240600 | patched   0%
cpus=4  pack  tight   | adapt 20us   | p50=    33.46 us | p99=   216.24 us | mean=    42.87 us | cpu/trap=   15.68 us (warden    6.69 + stub    8.99) | traps/s=   186362 | patched   0%
cpus=4  pack  tight   | adapt 10us   | p50=    19.85 us | p99=   123.35 us | mean=    28.15 us | cpu/trap=   13.03 us (warden    5.63 + stub    7.41) | traps/s=   283782 | patched   0%
cpus=4  pack  tight   | adapt 5us    | p50=    11.14 us | p99=   203.69 us | mean=    43.35 us | cpu/trap=   13.39 us (warden    5.84 + stub    7.55) | traps/s=   184348 | patched   0%
cpus=4  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    49.61 us | cpu/trap=   22.71 us (children rusage minus a noop run)
cpus=4  done | loadavg 51.66 45.43 64.81
--- 32 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=32 idle  tight   | spin 50us    | p50=     2.50 us | p99=    11.84 us | mean=     3.14 us | cpu/trap=    5.92 us (warden    2.96 + stub    2.96) | traps/s=   313828 | patched   0%
cpus=32 idle  tight   | spin 10us    | p50=     2.42 us | p99=    94.84 us | mean=     7.80 us | cpu/trap=   10.00 us (warden    4.88 + stub    5.12) | traps/s=   127390 | patched   0%
cpus=32 idle  tight   | spin 5us     | p50=    15.79 us | p99=   116.16 us | mean=    20.44 us | cpu/trap=   20.23 us (warden    9.82 + stub   10.41) | traps/s=    48780 | patched   0%
cpus=32 idle  tight   | spin 2us     | p50=    17.12 us | p99=   122.97 us | mean=    46.71 us | cpu/trap=   43.55 us (warden   20.90 + stub   22.65) | traps/s=    21365 | patched   0%
cpus=32 idle  tight   | futex        | p50=     9.87 us | p99=    93.90 us | mean=    12.53 us | cpu/trap=   12.20 us (warden    5.53 + stub    6.67) | traps/s=    79455 | patched   0%
cpus=32 idle  tight   | adapt 50us   | p50=     2.52 us | p99=    21.94 us | mean=     4.11 us | cpu/trap=    6.49 us (warden    3.18 + stub    3.31) | traps/s=   240520 | patched   0%
cpus=32 idle  tight   | adapt 20us   | p50=    10.06 us | p99=    32.00 us | mean=    11.53 us | cpu/trap=   10.92 us (warden    4.91 + stub    6.01) | traps/s=    86242 | patched   0%
cpus=32 idle  tight   | adapt 10us   | p50=    10.20 us | p99=    38.72 us | mean=    12.04 us | cpu/trap=   11.46 us (warden    5.16 + stub    6.30) | traps/s=    82708 | patched   0%
cpus=32 idle  tight   | adapt 5us    | p50=     9.93 us | p99=    59.85 us | mean=    12.89 us | cpu/trap=   11.55 us (warden    5.14 + stub    6.41) | traps/s=    77238 | patched   0%
cpus=32 idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    15.31 us | cpu/trap=   15.97 us (children rusage minus a noop run)
cpus=32 idle  compute | spin 50us    | p50=   370.57 us | p99=   723.03 us | mean=   393.92 us | cpu/trap=  386.34 us (warden   60.45 + stub  325.89) | traps/s=     2540 | patched   0%
cpus=32 idle  compute | spin 10us    | p50=   334.22 us | p99=  2773.52 us | mean=   404.00 us | cpu/trap=  346.42 us (warden   23.19 + stub  323.23) | traps/s=     2475 | patched   0%
cpus=32 idle  compute | spin 5us     | p50=   319.82 us | p99=   554.79 us | mean=   341.65 us | cpu/trap=  332.16 us (warden   15.97 + stub  316.19) | traps/s=     2928 | patched   0%
cpus=32 idle  compute | spin 2us     | p50=   303.57 us | p99=  3786.70 us | mean=   463.57 us | cpu/trap=  318.68 us (warden   16.07 + stub  302.61) | traps/s=     2158 | patched   0%
cpus=32 idle  compute | futex        | p50=   322.34 us | p99=  2385.08 us | mean=   385.80 us | cpu/trap=  335.33 us (warden   11.09 + stub  324.25) | traps/s=     2602 | patched   0%
cpus=32 idle  compute | adapt 50us   | p50=   331.12 us | p99=  1913.51 us | mean=   388.84 us | cpu/trap=  336.68 us (warden   11.51 + stub  325.17) | traps/s=     2572 | patched   0%
cpus=32 idle  compute | adapt 20us   | p50=   316.51 us | p99=  2134.59 us | mean=   408.21 us | cpu/trap=  319.80 us (warden   11.26 + stub  308.54) | traps/s=     2450 | patched   0%
cpus=32 idle  compute | adapt 10us   | p50=   328.03 us | p99=  6738.62 us | mean=   646.80 us | cpu/trap=  330.76 us (warden   12.92 + stub  317.84) | traps/s=     1565 | patched   0%
cpus=32 idle  compute | adapt 5us    | p50=   309.07 us | p99=  1301.40 us | mean=   357.67 us | cpu/trap=  334.61 us (warden   11.07 + stub  323.53) | traps/s=     2795 | patched   0%
cpus=32 idle  burst   | spin 50us    | p50=   112.64 us | p99=  3951.88 us | mean=   191.12 us | cpu/trap=  144.72 us (warden   55.03 + stub   89.70) | traps/s=     5230 | patched   0%
cpus=32 idle  burst   | spin 10us    | p50=    22.41 us | p99=  3172.02 us | mean=    80.20 us | cpu/trap=   75.58 us (warden   15.98 + stub   59.60) | traps/s=    12480 | patched   0%
cpus=32 idle  burst   | spin 5us     | p50=    18.00 us | p99=  2988.61 us | mean=    80.39 us | cpu/trap=   69.44 us (warden   12.51 + stub   56.93) | traps/s=    12428 | patched   0%
cpus=32 idle  burst   | spin 2us     | p50=    14.25 us | p99=  3171.54 us | mean=    78.46 us | cpu/trap=   66.74 us (warden    8.85 + stub   57.89) | traps/s=    12792 | patched   0%
cpus=32 idle  burst   | futex        | p50=    11.02 us | p99=  3132.53 us | mean=    69.34 us | cpu/trap=   61.43 us (warden    5.75 + stub   55.68) | traps/s=    14410 | patched   0%
cpus=32 idle  burst   | adapt 50us   | p50=    10.87 us | p99=  3129.34 us | mean=    83.84 us | cpu/trap=   62.53 us (warden    7.08 + stub   55.45) | traps/s=    12000 | patched   0%
cpus=32 idle  burst   | adapt 20us   | p50=    10.80 us | p99=  3071.01 us | mean=    75.96 us | cpu/trap=   60.31 us (warden    5.84 + stub   54.47) | traps/s=    13160 | patched   0%
cpus=32 idle  burst   | adapt 10us   | p50=    10.72 us | p99=  3144.72 us | mean=    92.01 us | cpu/trap=   60.99 us (warden    5.82 + stub   55.17) | traps/s=    10880 | patched   0%
cpus=32 idle  burst   | adapt 5us    | p50=    10.85 us | p99=  3038.57 us | mean=    77.18 us | cpu/trap=   60.06 us (warden    5.80 + stub   54.26) | traps/s=    12948 | patched   0%
cpus=32 idle  wblock  | spin 50us    | p50=   112.97 us | p99=  1037.80 us | mean=   117.96 us | cpu/trap=   79.34 us (warden   39.47 + stub   39.88) | traps/s=     6425 | patched   0%
cpus=32 idle  wblock  | spin 10us    | p50=    31.94 us | p99=   329.85 us | mean=    49.93 us | cpu/trap=   31.63 us (warden   15.65 + stub   15.99) | traps/s=    11578 | patched   0%
cpus=32 idle  wblock  | spin 5us     | p50=    18.34 us | p99=   109.35 us | mean=    29.49 us | cpu/trap=   20.04 us (warden    9.83 + stub   10.21) | traps/s=    16000 | patched   0%
cpus=32 idle  wblock  | spin 2us     | p50=    13.42 us | p99=    67.82 us | mean=    31.99 us | cpu/trap=   15.73 us (warden    7.77 + stub    7.96) | traps/s=    14848 | patched   0%
cpus=32 idle  wblock  | futex        | p50=    10.36 us | p99=    65.83 us | mean=    17.62 us | cpu/trap=   13.18 us (warden    6.14 + stub    7.04) | traps/s=    19040 | patched   0%
cpus=32 idle  wblock  | adapt 50us   | p50=    10.47 us | p99=   124.77 us | mean=    29.06 us | cpu/trap=   14.03 us (warden    6.51 + stub    7.52) | traps/s=    16150 | patched   0%
cpus=32 idle  wblock  | adapt 20us   | p50=    10.26 us | p99=    43.64 us | mean=    17.82 us | cpu/trap=   12.43 us (warden    5.73 + stub    6.70) | traps/s=    18400 | patched   0%
cpus=32 idle  wblock  | adapt 10us   | p50=    10.13 us | p99=    58.66 us | mean=    19.61 us | cpu/trap=   13.76 us (warden    6.24 + stub    7.51) | traps/s=    18080 | patched   0%
cpus=32 idle  wblock  | adapt 5us    | p50=    10.16 us | p99=    40.97 us | mean=    15.05 us | cpu/trap=   11.98 us (warden    5.54 + stub    6.44) | traps/s=    19200 | patched   0%
cpus=32 idle  fault   | spin 50us    | p50=   242.51 us | p99=   358.09 us | mean=   231.69 us | cpu/trap=  239.26 us (warden  107.30 + stub  131.97) | traps/s=     4315 | patched   0%
cpus=32 idle  fault   | spin 10us    | p50=    73.31 us | p99=   198.00 us | mean=    86.34 us | cpu/trap=   78.34 us (warden   33.85 + stub   44.49) | traps/s=    11570 | patched   0%
cpus=32 idle  fault   | spin 5us     | p50=    48.54 us | p99=   190.30 us | mean=    57.53 us | cpu/trap=   57.41 us (warden   21.75 + stub   35.66) | traps/s=    17362 | patched   0%
cpus=32 idle  fault   | spin 2us     | p50=    37.14 us | p99=    93.48 us | mean=    42.98 us | cpu/trap=   40.66 us (warden   15.66 + stub   25.00) | traps/s=    23240 | patched   0%
cpus=32 idle  fault   | futex        | p50=    31.78 us | p99=   282.35 us | mean=    54.60 us | cpu/trap=   40.52 us (warden   15.70 + stub   24.82) | traps/s=    18470 | patched   0%
cpus=32 idle  fault   | adapt 50us   | p50=    29.87 us | p99=   126.36 us | mean=    36.66 us | cpu/trap=   33.84 us (warden   12.35 + stub   21.48) | traps/s=    27628 | patched   0%
cpus=32 idle  fault   | adapt 20us   | p50=    29.57 us | p99=    96.82 us | mean=    33.70 us | cpu/trap=   32.55 us (warden   12.26 + stub   20.29) | traps/s=    29628 | patched   0%
cpus=32 idle  fault   | adapt 10us   | p50=    30.83 us | p99=   102.32 us | mean=    37.96 us | cpu/trap=   33.95 us (warden   13.01 + stub   20.94) | traps/s=    26330 | patched   0%
cpus=32 idle  fault   | adapt 5us    | p50=    29.09 us | p99=    90.93 us | mean=    35.97 us | cpu/trap=   32.16 us (warden   11.99 + stub   20.17) | traps/s=    27758 | patched   0%
cpus=32 idle  mm      | spin 50us    | p50=     3.05 us | p99=   149.30 us | mean=    31.61 us | cpu/trap=   30.12 us (warden   14.88 + stub   15.24) | traps/s=    31590 | patched   0%
cpus=32 idle  mm      | spin 10us    | p50=    29.93 us | p99=    68.62 us | mean=    26.40 us | cpu/trap=   26.08 us (warden   12.78 + stub   13.30) | traps/s=    37805 | patched   0%
cpus=32 idle  mm      | spin 5us     | p50=    19.74 us | p99=    52.91 us | mean=    22.01 us | cpu/trap=   19.73 us (warden    9.49 + stub   10.24) | traps/s=    45420 | patched   0%
cpus=32 idle  mm      | spin 2us     | p50=    14.36 us | p99=    45.49 us | mean=    18.41 us | cpu/trap=   15.82 us (warden    7.35 + stub    8.47) | traps/s=    54140 | patched   0%
cpus=32 idle  mm      | futex        | p50=    11.59 us | p99=    39.04 us | mean=    13.54 us | cpu/trap=   12.90 us (warden    5.54 + stub    7.36) | traps/s=    73548 | patched   0%
cpus=32 idle  mm      | adapt 50us   | p50=     3.57 us | p99=    55.56 us | mean=     7.25 us | cpu/trap=    9.27 us (warden    4.37 + stub    4.90) | traps/s=   137040 | patched   0%
cpus=32 idle  mm      | adapt 20us   | p50=    11.02 us | p99=    50.09 us | mean=    13.38 us | cpu/trap=   12.92 us (warden    5.61 + stub    7.31) | traps/s=    74410 | patched   0%
cpus=32 idle  mm      | adapt 10us   | p50=    11.03 us | p99=    42.72 us | mean=    14.65 us | cpu/trap=   12.47 us (warden    5.34 + stub    7.13) | traps/s=    67990 | patched   0%
cpus=32 idle  mm      | adapt 5us    | p50=    11.20 us | p99=    46.74 us | mean=    13.41 us | cpu/trap=   12.64 us (warden    5.40 + stub    7.24) | traps/s=    74230 | patched   0%
cpus=32 split tight   | spin 50us    | p50=     2.28 us | p99=     6.48 us | mean=     6.63 us | cpu/trap=    5.59 us (warden    2.78 + stub    2.82) | traps/s=   150018 | patched   0%
cpus=32 split tight   | spin 10us    | p50=     2.30 us | p99=    22.10 us | mean=     7.44 us | cpu/trap=    5.75 us (warden    2.86 + stub    2.89) | traps/s=   134385 | patched   0%
cpus=32 split tight   | spin 5us     | p50=     2.31 us | p99=    62.78 us | mean=     6.88 us | cpu/trap=    6.73 us (warden    3.27 + stub    3.46) | traps/s=   144415 | patched   0%
cpus=32 split tight   | spin 2us     | p50=    16.45 us | p99=   144.35 us | mean=    28.66 us | cpu/trap=   24.07 us (warden   11.72 + stub   12.35) | traps/s=    34825 | patched   0%
cpus=32 split tight   | futex        | p50=    24.84 us | p99=   240.22 us | mean=    50.87 us | cpu/trap=   39.86 us (warden   18.79 + stub   21.06) | traps/s=    19632 | patched   0%
cpus=32 split tight   | adapt 50us   | p50=     2.28 us | p99=     5.88 us | mean=     3.92 us | cpu/trap=    5.38 us (warden    2.69 + stub    2.70) | traps/s=   252675 | patched   0%
cpus=32 split tight   | adapt 20us   | p50=     2.46 us | p99=    57.81 us | mean=     8.85 us | cpu/trap=    6.56 us (warden    3.29 + stub    3.27) | traps/s=   112312 | patched   0%
cpus=32 split tight   | adapt 10us   | p50=     2.27 us | p99=    65.65 us | mean=     6.84 us | cpu/trap=    6.92 us (warden    3.25 + stub    3.67) | traps/s=   145190 | patched   0%
cpus=32 split tight   | adapt 5us    | p50=    17.40 us | p99=    82.79 us | mean=    28.93 us | cpu/trap=   30.71 us (warden   14.52 + stub   16.19) | traps/s=    34512 | patched   0%
cpus=32 split burst   | spin 50us    | p50=     2.46 us | p99=  3099.04 us | mean=    57.65 us | cpu/trap=   56.41 us (warden    4.16 + stub   52.25) | traps/s=    17330 | patched   0%
cpus=32 split burst   | spin 10us    | p50=     2.50 us | p99=  3212.75 us | mean=    65.19 us | cpu/trap=   58.80 us (warden    4.23 + stub   54.57) | traps/s=    15520 | patched   0%
cpus=32 split burst   | spin 5us     | p50=     2.60 us | p99=  3073.97 us | mean=    61.48 us | cpu/trap=   59.24 us (warden    5.71 + stub   53.53) | traps/s=    16320 | patched   0%
cpus=32 split burst   | spin 2us     | p50=    82.53 us | p99=  3752.75 us | mean=   199.28 us | cpu/trap=  117.28 us (warden   32.00 + stub   85.28) | traps/s=     5055 | patched   0%
cpus=32 split burst   | futex        | p50=    19.03 us | p99=  3163.01 us | mean=    97.86 us | cpu/trap=   89.09 us (warden   19.62 + stub   69.47) | traps/s=    10265 | patched   0%
cpus=32 split burst   | adapt 50us   | p50=     2.62 us | p99=  3187.13 us | mean=    59.73 us | cpu/trap=   58.82 us (warden    4.92 + stub   53.90) | traps/s=    16800 | patched   0%
cpus=32 split burst   | adapt 20us   | p50=     2.48 us | p99=  3153.73 us | mean=    67.31 us | cpu/trap=   67.71 us (warden    9.78 + stub   57.93) | traps/s=    14880 | patched   0%
cpus=32 split burst   | adapt 10us   | p50=    62.29 us | p99=  3110.70 us | mean=   120.84 us | cpu/trap=  105.92 us (warden   30.58 + stub   75.34) | traps/s=     8265 | patched   0%
cpus=32 split burst   | adapt 5us    | p50=    92.10 us | p99=  3770.67 us | mean=   183.33 us | cpu/trap=  120.82 us (warden   36.85 + stub   83.96) | traps/s=     5450 | patched   0%
cpus=32 split mm      | spin 50us    | p50=     3.15 us | p99=    19.37 us | mean=     5.93 us | cpu/trap=    7.33 us (warden    3.65 + stub    3.68) | traps/s=   167335 | patched   0%
cpus=32 split mm      | spin 10us    | p50=     3.09 us | p99=    41.29 us | mean=    16.44 us | cpu/trap=    7.79 us (warden    3.89 + stub    3.90) | traps/s=    60915 | patched   0%
cpus=32 split mm      | spin 5us     | p50=     3.28 us | p99=    90.43 us | mean=    15.46 us | cpu/trap=   11.88 us (warden    5.30 + stub    6.58) | traps/s=    64528 | patched   0%
cpus=32 split mm      | spin 2us     | p50=    62.21 us | p99=   763.86 us | mean=    96.92 us | cpu/trap=   64.83 us (warden   28.44 + stub   36.39) | traps/s=    10305 | patched   0%
cpus=32 split mm      | futex        | p50=    96.47 us | p99=   339.53 us | mean=   117.52 us | cpu/trap=   81.36 us (warden   37.47 + stub   43.89) | traps/s=     8498 | patched   0%
cpus=32 split mm      | adapt 50us   | p50=     3.14 us | p99=    20.63 us | mean=     5.34 us | cpu/trap=    7.32 us (warden    3.64 + stub    3.68) | traps/s=   185748 | patched   0%
cpus=32 split mm      | adapt 20us   | p50=     3.28 us | p99=    85.07 us | mean=     9.42 us | cpu/trap=   10.19 us (warden    5.19 + stub    5.00) | traps/s=   105620 | patched   0%
cpus=32 split mm      | adapt 10us   | p50=     3.29 us | p99=    86.58 us | mean=    12.14 us | cpu/trap=   10.79 us (warden    5.01 + stub    5.78) | traps/s=    82548 | patched   0%
cpus=32 split mm      | adapt 5us    | p50=    85.41 us | p99=  2772.12 us | mean=   163.95 us | cpu/trap=   69.05 us (warden   31.80 + stub   37.25) | traps/s=     6095 | patched   0%
cpus=32 burn  tight   | spin 50us    | p50=     2.79 us | p99=  7421.54 us | mean=   311.98 us | cpu/trap=   45.51 us (warden   22.46 + stub   23.05) | traps/s=     3205 | patched   0%
cpus=32 burn  tight   | spin 10us    | p50=    30.38 us | p99=   170.39 us | mean=    60.57 us | cpu/trap=   28.79 us (warden   14.13 + stub   14.65) | traps/s=    16562 | patched   0%
cpus=32 burn  tight   | spin 5us     | p50=    18.69 us | p99=    48.75 us | mean=    25.24 us | cpu/trap=   19.42 us (warden    9.47 + stub    9.95) | traps/s=    40008 | patched   0%
cpus=32 burn  tight   | spin 2us     | p50=    13.65 us | p99=    83.04 us | mean=    66.81 us | cpu/trap=   15.61 us (warden    7.21 + stub    8.40) | traps/s=    14955 | patched   0%
cpus=32 burn  tight   | futex        | p50=     9.39 us | p99=    36.42 us | mean=    14.54 us | cpu/trap=   10.84 us (warden    4.81 + stub    6.03) | traps/s=    68538 | patched   0%
cpus=32 burn  tight   | adapt 50us   | p50=    15.21 us | p99=  3885.44 us | mean=   166.95 us | cpu/trap=   17.34 us (warden    7.89 + stub    9.45) | traps/s=     5988 | patched   0%
cpus=32 burn  tight   | adapt 20us   | p50=    10.79 us | p99=    42.25 us | mean=    29.88 us | cpu/trap=   12.44 us (warden    5.35 + stub    7.09) | traps/s=    33408 | patched   0%
cpus=32 burn  tight   | adapt 10us   | p50=     8.68 us | p99=    29.48 us | mean=    11.00 us | cpu/trap=    9.88 us (warden    4.34 + stub    5.54) | traps/s=    90538 | patched   0%
cpus=32 burn  tight   | adapt 5us    | p50=     9.16 us | p99=    40.66 us | mean=    18.10 us | cpu/trap=   10.70 us (warden    4.67 + stub    6.03) | traps/s=    57400 | patched   0%
cpus=32 burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    34.51 us | cpu/trap=   18.36 us (children rusage minus a noop run)
cpus=32 pack  tight   | spin 50us    | p50=     2.60 us | p99=  4641.69 us | mean=   278.74 us | cpu/trap=   38.41 us (warden   19.08 + stub   19.33) | traps/s=   230175 | patched   0%
cpus=32 pack  tight   | spin 10us    | p50=    92.95 us | p99=  2643.64 us | mean=   211.76 us | cpu/trap=   33.70 us (warden   16.23 + stub   17.47) | traps/s=   302462 | patched   0%
cpus=32 pack  tight   | spin 5us     | p50=    22.66 us | p99=   441.91 us | mean=    91.85 us | cpu/trap=   21.68 us (warden   10.31 + stub   11.37) | traps/s=   696815 | patched   0%
cpus=32 pack  tight   | spin 2us     | p50=    22.17 us | p99=   833.77 us | mean=   111.41 us | cpu/trap=   17.23 us (warden    7.93 + stub    9.30) | traps/s=   576085 | patched   0%
cpus=32 pack  tight   | futex        | p50=    58.15 us | p99=   478.11 us | mean=   101.73 us | cpu/trap=   13.78 us (warden    5.92 + stub    7.86) | traps/s=   629675 | patched   0%
cpus=32 pack  tight   | adapt 50us   | p50=    24.16 us | p99=   389.16 us | mean=    72.35 us | cpu/trap=   13.38 us (warden    5.84 + stub    7.54) | traps/s=   884362 | patched   0%
cpus=32 pack  tight   | adapt 20us   | p50=    27.02 us | p99=   323.48 us | mean=    65.00 us | cpu/trap=   13.54 us (warden    5.87 + stub    7.68) | traps/s=   984840 | patched   0%
cpus=32 pack  tight   | adapt 10us   | p50=    26.83 us | p99=   232.23 us | mean=    51.20 us | cpu/trap=   13.14 us (warden    5.67 + stub    7.47) | traps/s=  1249468 | patched   0%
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
cpus=1  idle  tight   | spin 5us     | p50=    18.02 us | p99=    58.14 us | mean=    20.06 us | cpu/trap=   19.73 us (warden    9.56 + stub   10.17) | traps/s=    49710 | patched   0%
cpus=1  idle  tight   | spin 2us     | p50=    12.72 us | p99=    46.80 us | mean=    14.42 us | cpu/trap=   13.96 us (warden    6.69 + stub    7.28) | traps/s=    69055 | patched   0%
cpus=1  idle  tight   | futex        | p50=     9.90 us | p99=    39.01 us | mean=    11.18 us | cpu/trap=   11.01 us (warden    4.96 + stub    6.05) | traps/s=    89038 | patched   0%
cpus=1  idle  tight   | adapt 50us   | p50=     9.81 us | p99=    45.96 us | mean=    12.10 us | cpu/trap=   11.06 us (warden    4.95 + stub    6.11) | traps/s=    82250 | patched   0%
cpus=1  idle  tight   | adapt 20us   | p50=     9.72 us | p99=    34.42 us | mean=    11.15 us | cpu/trap=   10.79 us (warden    4.82 + stub    5.97) | traps/s=    89298 | patched   0%
cpus=1  idle  tight   | adapt 10us   | p50=     9.50 us | p99=    37.81 us | mean=    11.68 us | cpu/trap=   10.84 us (warden    4.78 + stub    6.06) | traps/s=    85248 | patched   0%
cpus=1  idle  tight   | adapt 5us    | p50=    10.03 us | p99=    37.18 us | mean=    11.72 us | cpu/trap=   11.20 us (warden    5.02 + stub    6.19) | traps/s=    84915 | patched   0%
cpus=1  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    13.46 us | cpu/trap=   13.46 us (children rusage minus a noop run)
cpus=1  idle  compute | spin 50us    | p50=   356.16 us | p99=   878.33 us | mean=   391.46 us | cpu/trap=  372.84 us (warden   61.36 + stub  311.48) | traps/s=     2555 | patched   0%
cpus=1  idle  compute | spin 10us    | p50=   315.86 us | p99=   835.91 us | mean=   352.83 us | cpu/trap=  325.82 us (warden   21.45 + stub  304.38) | traps/s=     2835 | patched   0%
cpus=1  idle  compute | spin 5us     | p50=   322.69 us | p99=   685.30 us | mean=   349.71 us | cpu/trap=  339.08 us (warden   15.47 + stub  323.61) | traps/s=     2860 | patched   0%
cpus=1  idle  compute | spin 2us     | p50=   307.47 us | p99=   630.88 us | mean=   333.07 us | cpu/trap=  326.61 us (warden   12.10 + stub  314.51) | traps/s=     3002 | patched   0%
cpus=1  idle  compute | futex        | p50=   308.52 us | p99=   451.11 us | mean=   319.65 us | cpu/trap=  319.51 us (warden    9.36 + stub  310.15) | traps/s=     3130 | patched   0%
cpus=1  idle  compute | adapt 50us   | p50=   323.39 us | p99=   539.06 us | mean=   346.56 us | cpu/trap=  337.65 us (warden   10.07 + stub  327.58) | traps/s=     2888 | patched   0%
cpus=1  idle  compute | adapt 20us   | p50=   306.12 us | p99=   775.61 us | mean=   338.74 us | cpu/trap=  315.10 us (warden   10.05 + stub  305.05) | traps/s=     2952 | patched   0%
cpus=1  idle  compute | adapt 10us   | p50=   340.94 us | p99=   561.80 us | mean=   357.21 us | cpu/trap=  352.45 us (warden   11.38 + stub  341.07) | traps/s=     2800 | patched   0%
cpus=1  idle  compute | adapt 5us    | p50=   337.47 us | p99=   523.35 us | mean=   355.66 us | cpu/trap=  353.82 us (warden   11.13 + stub  342.69) | traps/s=     2812 | patched   0%
cpus=1  idle  burst   | spin 50us    | p50=    75.11 us | p99=  3174.13 us | mean=   143.76 us | cpu/trap=  140.50 us (warden   57.27 + stub   83.23) | traps/s=     6952 | patched   0%
cpus=1  idle  burst   | spin 10us    | p50=    22.44 us | p99=  3349.95 us | mean=    91.03 us | cpu/trap=   81.62 us (warden   16.97 + stub   64.65) | traps/s=    11040 | patched   0%
cpus=1  idle  burst   | spin 5us     | p50=    17.12 us | p99=  3193.65 us | mean=    71.97 us | cpu/trap=   70.03 us (warden   10.81 + stub   59.22) | traps/s=    13920 | patched   0%
cpus=1  idle  burst   | spin 2us     | p50=    13.16 us | p99=  3116.39 us | mean=    70.15 us | cpu/trap=   63.44 us (warden    7.78 + stub   55.67) | traps/s=    14338 | patched   0%
cpus=1  idle  burst   | futex        | p50=    10.42 us | p99=  3068.13 us | mean=    66.92 us | cpu/trap=   59.22 us (warden    5.35 + stub   53.87) | traps/s=    15040 | patched   0%
cpus=1  idle  burst   | adapt 50us   | p50=    10.21 us | p99=  3120.15 us | mean=    66.16 us | cpu/trap=   60.81 us (warden    5.04 + stub   55.76) | traps/s=    15102 | patched   0%
cpus=1  idle  burst   | adapt 20us   | p50=    10.99 us | p99=  3060.11 us | mean=    61.55 us | cpu/trap=   61.20 us (warden    5.49 + stub   55.71) | traps/s=    16320 | patched   0%
cpus=1  idle  burst   | adapt 10us   | p50=    11.28 us | p99=  3226.85 us | mean=    69.02 us | cpu/trap=   63.49 us (warden    5.51 + stub   57.99) | traps/s=    14560 | patched   0%
cpus=1  idle  burst   | adapt 5us    | p50=    10.84 us | p99=  3020.99 us | mean=    60.34 us | cpu/trap=   60.36 us (warden    5.38 + stub   54.98) | traps/s=    16640 | patched   0%
cpus=1  idle  wblock  | spin 50us    | p50=   114.29 us | p99=   263.57 us | mean=   116.36 us | cpu/trap=  113.90 us (warden   56.72 + stub   57.18) | traps/s=     6692 | patched   0%
cpus=1  idle  wblock  | spin 10us    | p50=    30.56 us | p99=    75.29 us | mean=    30.71 us | cpu/trap=   30.88 us (warden   15.34 + stub   15.54) | traps/s=    15680 | patched   0%
cpus=1  idle  wblock  | spin 5us     | p50=    19.70 us | p99=    78.16 us | mean=    23.50 us | cpu/trap=   21.11 us (warden   10.39 + stub   10.73) | traps/s=    17032 | patched   0%
cpus=1  idle  wblock  | spin 2us     | p50=    13.42 us | p99=    96.09 us | mean=    20.50 us | cpu/trap=   15.84 us (warden    7.71 + stub    8.14) | traps/s=    17525 | patched   0%
cpus=1  idle  wblock  | futex        | p50=    10.05 us | p99=    75.35 us | mean=    15.42 us | cpu/trap=   12.11 us (warden    5.55 + stub    6.56) | traps/s=    19982 | patched   0%
cpus=1  idle  wblock  | adapt 50us   | p50=     9.85 us | p99=    95.47 us | mean=    14.62 us | cpu/trap=   12.50 us (warden    5.75 + stub    6.75) | traps/s=    20580 | patched   0%
cpus=1  idle  wblock  | adapt 20us   | p50=    10.09 us | p99=   135.40 us | mean=    17.68 us | cpu/trap=   12.67 us (warden    5.91 + stub    6.75) | traps/s=    19265 | patched   0%
cpus=1  idle  wblock  | adapt 10us   | p50=     9.83 us | p99=    61.49 us | mean=    13.75 us | cpu/trap=   11.90 us (warden    5.47 + stub    6.43) | traps/s=    21440 | patched   0%
cpus=1  idle  wblock  | adapt 5us    | p50=    10.24 us | p99=   123.75 us | mean=    15.77 us | cpu/trap=   12.52 us (warden    5.68 + stub    6.84) | traps/s=    20320 | patched   0%
cpus=1  idle  fault   | spin 50us    | p50=   247.50 us | p99=   374.09 us | mean=   252.30 us | cpu/trap=  249.78 us (warden  117.73 + stub  132.04) | traps/s=     3962 | patched   0%
cpus=1  idle  fault   | spin 10us    | p50=    73.87 us | p99=   123.29 us | mean=    76.46 us | cpu/trap=   75.63 us (warden   32.67 + stub   42.97) | traps/s=    13068 | patched   0%
cpus=1  idle  fault   | spin 5us     | p50=    48.79 us | p99=   148.72 us | mean=    53.15 us | cpu/trap=   50.59 us (warden   19.48 + stub   31.11) | traps/s=    18795 | patched   0%
cpus=1  idle  fault   | spin 2us     | p50=    36.17 us | p99=   141.45 us | mean=    42.73 us | cpu/trap=   39.45 us (warden   15.25 + stub   24.20) | traps/s=    23370 | patched   0%
cpus=1  idle  fault   | futex        | p50=    30.97 us | p99=   115.15 us | mean=    35.40 us | cpu/trap=   34.08 us (warden   12.89 + stub   21.18) | traps/s=    28210 | patched   0%
cpus=1  idle  fault   | adapt 50us   | p50=    30.83 us | p99=    96.44 us | mean=    33.90 us | cpu/trap=   33.43 us (warden   12.65 + stub   20.79) | traps/s=    29448 | patched   0%
cpus=1  idle  fault   | adapt 20us   | p50=    29.58 us | p99=    96.95 us | mean=    33.68 us | cpu/trap=   33.39 us (warden   12.60 + stub   20.79) | traps/s=    29628 | patched   0%
cpus=1  idle  fault   | adapt 10us   | p50=    31.15 us | p99=    94.60 us | mean=    34.24 us | cpu/trap=   33.76 us (warden   12.84 + stub   20.92) | traps/s=    29142 | patched   0%
cpus=1  idle  fault   | adapt 5us    | p50=    30.63 us | p99=    86.67 us | mean=    33.08 us | cpu/trap=   32.79 us (warden   12.41 + stub   20.38) | traps/s=    30175 | patched   0%
cpus=1  idle  mm      | spin 50us    | p50=   116.29 us | p99=   203.50 us | mean=   116.20 us | cpu/trap=  112.96 us (warden   56.40 + stub   56.56) | traps/s=     8600 | patched   0%
cpus=1  idle  mm      | spin 10us    | p50=    32.92 us | p99=    94.46 us | mean=    33.44 us | cpu/trap=   32.23 us (warden   15.83 + stub   16.40) | traps/s=    29848 | patched   0%
cpus=1  idle  mm      | spin 5us     | p50=    21.24 us | p99=    75.89 us | mean=    22.60 us | cpu/trap=   21.85 us (warden   10.50 + stub   11.35) | traps/s=    44145 | patched   0%
cpus=1  idle  mm      | spin 2us     | p50=    14.15 us | p99=    41.59 us | mean=    15.56 us | cpu/trap=   15.42 us (warden    7.25 + stub    8.16) | traps/s=    64060 | patched   0%
cpus=1  idle  mm      | futex        | p50=    10.91 us | p99=    38.12 us | mean=    13.04 us | cpu/trap=   12.45 us (warden    5.44 + stub    7.01) | traps/s=    76990 | patched   0%
cpus=1  idle  mm      | adapt 50us   | p50=    11.34 us | p99=    37.77 us | mean=    12.82 us | cpu/trap=   12.61 us (warden    5.41 + stub    7.20) | traps/s=    77660 | patched   0%
cpus=1  idle  mm      | adapt 20us   | p50=    11.18 us | p99=    47.38 us | mean=    12.73 us | cpu/trap=   12.67 us (warden    5.43 + stub    7.24) | traps/s=    78170 | patched   0%
cpus=1  idle  mm      | adapt 10us   | p50=    11.00 us | p99=    40.35 us | mean=    12.30 us | cpu/trap=   12.26 us (warden    5.28 + stub    6.98) | traps/s=    80990 | patched   0%
cpus=1  idle  mm      | adapt 5us    | p50=    11.06 us | p99=    36.79 us | mean=    12.13 us | cpu/trap=   12.07 us (warden    5.22 + stub    6.85) | traps/s=    82072 | patched   0%
cpus=1  burn  tight   | spin 50us    | p50=   118.58 us | p99=  6171.37 us | mean=   308.38 us | cpu/trap=  117.30 us (warden   58.44 + stub   58.85) | traps/s=     3245 | patched   0%
cpus=1  burn  tight   | spin 10us    | p50=    35.75 us | p99=  2043.06 us | mean=    96.23 us | cpu/trap=   35.47 us (warden   17.40 + stub   18.07) | traps/s=    10428 | patched   0%
cpus=1  burn  tight   | spin 5us     | p50=    25.79 us | p99=   123.10 us | mean=    71.71 us | cpu/trap=   26.20 us (warden   12.28 + stub   13.93) | traps/s=    13995 | patched   0%
cpus=1  burn  tight   | spin 2us     | p50=    19.57 us | p99=    67.77 us | mean=    55.88 us | cpu/trap=   20.29 us (warden    9.40 + stub   10.89) | traps/s=    17878 | patched   0%
cpus=1  burn  tight   | futex        | p50=    14.08 us | p99=    79.06 us | mean=    40.03 us | cpu/trap=   14.43 us (warden    6.39 + stub    8.04) | traps/s=    24942 | patched   0%
cpus=1  burn  tight   | adapt 50us   | p50=    11.62 us | p99=    55.88 us | mean=    37.83 us | cpu/trap=   13.11 us (warden    5.85 + stub    7.26) | traps/s=    26492 | patched   0%
cpus=1  burn  tight   | adapt 20us   | p50=    11.67 us | p99=    36.67 us | mean=    35.92 us | cpu/trap=   12.85 us (warden    5.75 + stub    7.10) | traps/s=    27802 | patched   0%
cpus=1  burn  tight   | adapt 10us   | p50=    10.96 us | p99=    42.30 us | mean=    31.99 us | cpu/trap=   11.34 us (warden    5.01 + stub    6.33) | traps/s=    31220 | patched   0%
cpus=1  burn  tight   | adapt 5us    | p50=    11.15 us | p99=    38.41 us | mean=    35.53 us | cpu/trap=   12.38 us (warden    5.53 + stub    6.85) | traps/s=    28215 | patched   0%
cpus=1  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    76.84 us | cpu/trap=   10.36 us (children rusage minus a noop run)
cpus=1  pack  tight   | spin 50us    | p50=   226.95 us | p99=   390.14 us | mean=   231.22 us | cpu/trap=  115.58 us (warden   56.92 + stub   58.67) | traps/s=     8652 | patched   0%
cpus=1  pack  tight   | spin 10us    | p50=    59.35 us | p99=   117.22 us | mean=    62.01 us | cpu/trap=   31.03 us (warden   14.92 + stub   16.11) | traps/s=    32232 | patched   0%
cpus=1  pack  tight   | spin 5us     | p50=    39.15 us | p99=    81.38 us | mean=    40.98 us | cpu/trap=   20.51 us (warden    9.52 + stub   10.99) | traps/s=    48760 | patched   0%
cpus=1  pack  tight   | spin 2us     | p50=    26.69 us | p99=    62.09 us | mean=    28.68 us | cpu/trap=   14.36 us (warden    6.37 + stub    7.99) | traps/s=    69645 | patched   0%
cpus=1  pack  tight   | futex        | p50=    18.34 us | p99=    46.00 us | mean=    19.31 us | cpu/trap=    9.62 us (warden    3.94 + stub    5.68) | traps/s=   103370 | patched   0%
cpus=1  pack  tight   | adapt 50us   | p50=    18.20 us | p99=    59.41 us | mean=    19.97 us | cpu/trap=    9.96 us (warden    4.13 + stub    5.84) | traps/s=    99948 | patched   0%
cpus=1  pack  tight   | adapt 20us   | p50=    18.17 us | p99=    58.33 us | mean=    19.97 us | cpu/trap=    9.96 us (warden    4.12 + stub    5.85) | traps/s=    99970 | patched   0%
cpus=1  pack  tight   | adapt 10us   | p50=    18.18 us | p99=    54.52 us | mean=    20.14 us | cpu/trap=   10.06 us (warden    4.16 + stub    5.90) | traps/s=    99100 | patched   0%
cpus=1  pack  tight   | adapt 5us    | p50=    18.75 us | p99=    62.40 us | mean=    21.13 us | cpu/trap=   10.45 us (warden    4.32 + stub    6.14) | traps/s=    94465 | patched   0%
cpus=1  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    22.09 us | cpu/trap=    5.02 us (children rusage minus a noop run)
cpus=1  done | loadavg 53.38 51.30 62.40
--- 2 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] ---
cpus=2  idle  tight   | spin 50us    | p50=     2.01 us | p99=     4.17 us | mean=     2.09 us | cpu/trap=    4.25 us (warden    2.13 + stub    2.13) | traps/s=   469378 | patched   0%
cpus=2  idle  tight   | spin 10us    | p50=     1.68 us | p99=    15.85 us | mean=     2.50 us | cpu/trap=    4.49 us (warden    2.23 + stub    2.26) | traps/s=   394635 | patched   0%
cpus=2  idle  tight   | spin 5us     | p50=     3.40 us | p99=   100.25 us | mean=    39.53 us | cpu/trap=   39.62 us (warden   19.23 + stub   20.39) | traps/s=    25245 | patched   0%
cpus=2  idle  tight   | spin 2us     | p50=    78.90 us | p99=   121.86 us | mean=    67.53 us | cpu/trap=   59.80 us (warden   28.87 + stub   30.93) | traps/s=    14782 | patched   0%
cpus=2  idle  tight   | futex        | p50=    71.16 us | p99=   112.93 us | mean=    71.45 us | cpu/trap=   61.79 us (warden   29.67 + stub   32.13) | traps/s=    13970 | patched   0%
cpus=2  idle  tight   | adapt 50us   | p50=     2.02 us | p99=     3.96 us | mean=     2.17 us | cpu/trap=    4.39 us (warden    2.20 + stub    2.19) | traps/s=   454378 | patched   0%
cpus=2  idle  tight   | adapt 20us   | p50=     1.69 us | p99=     8.38 us | mean=     2.19 us | cpu/trap=    4.10 us (warden    2.05 + stub    2.05) | traps/s=   449360 | patched   0%
cpus=2  idle  tight   | adapt 10us   | p50=    66.06 us | p99=   117.45 us | mean=    62.17 us | cpu/trap=   53.03 us (warden   25.28 + stub   27.75) | traps/s=    16052 | patched   0%
cpus=2  idle  tight   | adapt 5us    | p50=    70.36 us | p99=   153.03 us | mean=    65.53 us | cpu/trap=   54.74 us (warden   26.27 + stub   28.46) | traps/s=    15232 | patched   0%
cpus=2  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     2.96 us | cpu/trap=    6.13 us (children rusage minus a noop run)
cpus=2  idle  compute | spin 50us    | p50=   249.84 us | p99=   341.39 us | mean=   256.45 us | cpu/trap=  315.79 us (warden   63.00 + stub  252.80) | traps/s=     3898 | patched   0%
cpus=2  idle  compute | spin 10us    | p50=   275.66 us | p99=   452.63 us | mean=   279.29 us | cpu/trap=  285.12 us (warden   39.21 + stub  245.90) | traps/s=     3580 | patched   0%
cpus=2  idle  compute | spin 5us     | p50=   273.91 us | p99=   451.26 us | mean=   279.25 us | cpu/trap=  271.52 us (warden   33.66 + stub  237.86) | traps/s=     3580 | patched   0%
cpus=2  idle  compute | spin 2us     | p50=   275.16 us | p99=   474.97 us | mean=   279.70 us | cpu/trap=  271.38 us (warden   31.53 + stub  239.84) | traps/s=     3575 | patched   0%
cpus=2  idle  compute | futex        | p50=   281.35 us | p99=   416.67 us | mean=   285.42 us | cpu/trap=  272.68 us (warden   30.90 + stub  241.79) | traps/s=     3502 | patched   0%
cpus=2  idle  compute | adapt 50us   | p50=   282.85 us | p99=   495.86 us | mean=   289.13 us | cpu/trap=  277.31 us (warden   24.31 + stub  253.00) | traps/s=     3458 | patched   0%
cpus=2  idle  compute | adapt 20us   | p50=   285.85 us | p99=   496.81 us | mean=   292.74 us | cpu/trap=  276.33 us (warden   28.38 + stub  247.94) | traps/s=     3415 | patched   0%
cpus=2  idle  compute | adapt 10us   | p50=   270.23 us | p99=   417.83 us | mean=   275.70 us | cpu/trap=  267.58 us (warden   16.22 + stub  251.36) | traps/s=     3628 | patched   0%
cpus=2  idle  compute | adapt 5us    | p50=   274.57 us | p99=   522.46 us | mean=   291.52 us | cpu/trap=  282.52 us (warden   10.18 + stub  272.34) | traps/s=     3432 | patched   0%
cpus=2  idle  burst   | spin 50us    | p50=     2.42 us | p99=  2468.82 us | mean=    79.42 us | cpu/trap=   79.91 us (warden   21.90 + stub   58.01) | traps/s=    12588 | patched   0%
cpus=2  idle  burst   | spin 10us    | p50=     1.78 us | p99=  2126.68 us | mean=    43.24 us | cpu/trap=   45.12 us (warden    5.45 + stub   39.67) | traps/s=    23200 | patched   0%
cpus=2  idle  burst   | spin 5us     | p50=    44.66 us | p99=  2119.82 us | mean=    73.49 us | cpu/trap=   72.84 us (warden   19.06 + stub   53.78) | traps/s=    13600 | patched   0%
cpus=2  idle  burst   | spin 2us     | p50=    69.62 us | p99=  2100.40 us | mean=    94.20 us | cpu/trap=   87.63 us (warden   26.82 + stub   60.80) | traps/s=    10605 | patched   0%
cpus=2  idle  burst   | futex        | p50=    71.02 us | p99=  2091.18 us | mean=    96.28 us | cpu/trap=   85.41 us (warden   25.61 + stub   59.81) | traps/s=    10400 | patched   0%
cpus=2  idle  burst   | adapt 50us   | p50=     9.40 us | p99=  2404.65 us | mean=    48.87 us | cpu/trap=   48.42 us (warden    5.28 + stub   43.13) | traps/s=    20442 | patched   0%
cpus=2  idle  burst   | adapt 20us   | p50=     9.58 us | p99=  2637.98 us | mean=    67.46 us | cpu/trap=   50.86 us (warden    5.22 + stub   45.64) | traps/s=    14880 | patched   0%
cpus=2  idle  burst   | adapt 10us   | p50=    10.03 us | p99=  2543.82 us | mean=    53.88 us | cpu/trap=   51.50 us (warden    5.23 + stub   46.27) | traps/s=    18562 | patched   0%
cpus=2  idle  burst   | adapt 5us    | p50=     9.88 us | p99=  2538.27 us | mean=    55.89 us | cpu/trap=   51.76 us (warden    5.08 + stub   46.67) | traps/s=    17882 | patched   0%
cpus=2  idle  wblock  | spin 50us    | p50=   111.22 us | p99=   271.68 us | mean=    78.69 us | cpu/trap=   75.23 us (warden   36.53 + stub   38.70) | traps/s=     8640 | patched   0%
cpus=2  idle  wblock  | spin 10us    | p50=    31.20 us | p99=   276.43 us | mean=    45.18 us | cpu/trap=   30.74 us (warden   15.07 + stub   15.67) | traps/s=    12805 | patched   0%
cpus=2  idle  wblock  | spin 5us     | p50=    19.43 us | p99=   166.69 us | mean=    26.94 us | cpu/trap=   20.03 us (warden    9.89 + stub   10.14) | traps/s=    16318 | patched   0%
cpus=2  idle  wblock  | spin 2us     | p50=    12.27 us | p99=   191.87 us | mean=    19.17 us | cpu/trap=   14.54 us (warden    6.95 + stub    7.59) | traps/s=    18240 | patched   0%
cpus=2  idle  wblock  | futex        | p50=     8.78 us | p99=   114.32 us | mean=    20.30 us | cpu/trap=   15.71 us (warden    7.13 + stub    8.58) | traps/s=    17452 | patched   0%
cpus=2  idle  wblock  | adapt 50us   | p50=     8.15 us | p99=   111.27 us | mean=    18.31 us | cpu/trap=   15.48 us (warden    7.37 + stub    8.11) | traps/s=    19362 | patched   0%
cpus=2  idle  wblock  | adapt 20us   | p50=     8.70 us | p99=    86.15 us | mean=    12.58 us | cpu/trap=   11.54 us (warden    5.36 + stub    6.18) | traps/s=    21440 | patched   0%
cpus=2  idle  wblock  | adapt 10us   | p50=     9.26 us | p99=   141.73 us | mean=    18.41 us | cpu/trap=   12.78 us (warden    5.79 + stub    6.99) | traps/s=    19098 | patched   0%
cpus=2  idle  wblock  | adapt 5us    | p50=     9.30 us | p99=    81.82 us | mean=    16.38 us | cpu/trap=   11.26 us (warden    5.15 + stub    6.11) | traps/s=    19870 | patched   0%
cpus=2  idle  fault   | spin 50us    | p50=   246.28 us | p99=   507.75 us | mean=   240.73 us | cpu/trap=  245.71 us (warden  111.15 + stub  134.56) | traps/s=     4155 | patched   0%
cpus=2  idle  fault   | spin 10us    | p50=    74.38 us | p99=   242.87 us | mean=    90.65 us | cpu/trap=   92.14 us (warden   40.87 + stub   51.28) | traps/s=    11022 | patched   0%
cpus=2  idle  fault   | spin 5us     | p50=   155.88 us | p99=   380.18 us | mean=   155.64 us | cpu/trap=  146.90 us (warden   67.41 + stub   79.48) | traps/s=     6420 | patched   0%
cpus=2  idle  fault   | spin 2us     | p50=    36.33 us | p99=    97.69 us | mean=    39.54 us | cpu/trap=   39.52 us (warden   15.65 + stub   23.87) | traps/s=    25250 | patched   0%
cpus=2  idle  fault   | futex        | p50=    29.18 us | p99=   231.81 us | mean=    52.40 us | cpu/trap=   47.24 us (warden   19.40 + stub   27.84) | traps/s=    19062 | patched   0%
cpus=2  idle  fault   | adapt 50us   | p50=    13.62 us | p99=   163.50 us | mean=    19.81 us | cpu/trap=   35.40 us (warden   10.81 + stub   24.60) | traps/s=    50382 | patched   0%
cpus=2  idle  fault   | adapt 20us   | p50=    35.27 us | p99=   377.65 us | mean=    88.93 us | cpu/trap=   77.30 us (warden   34.37 + stub   42.93) | traps/s=    11230 | patched   0%
cpus=2  idle  fault   | adapt 10us   | p50=   179.95 us | p99=   425.55 us | mean=   166.39 us | cpu/trap=  145.76 us (warden   68.19 + stub   77.57) | traps/s=     6002 | patched   0%
cpus=2  idle  fault   | adapt 5us    | p50=   167.62 us | p99=   287.70 us | mean=   143.32 us | cpu/trap=  115.99 us (warden   51.00 + stub   64.99) | traps/s=     6972 | patched   0%
cpus=2  idle  mm      | spin 50us    | p50=     2.95 us | p99=    27.06 us | mean=     4.29 us | cpu/trap=    7.64 us (warden    3.80 + stub    3.85) | traps/s=   230952 | patched   0%
cpus=2  idle  mm      | spin 10us    | p50=     4.69 us | p99=   124.06 us | mean=    18.98 us | cpu/trap=   19.44 us (warden    9.44 + stub   10.01) | traps/s=    52510 | patched   0%
cpus=2  idle  mm      | spin 5us     | p50=    20.49 us | p99=   106.69 us | mean=    23.64 us | cpu/trap=   21.67 us (warden   10.46 + stub   11.20) | traps/s=    42210 | patched   0%
cpus=2  idle  mm      | spin 2us     | p50=    14.30 us | p99=   102.56 us | mean=    19.39 us | cpu/trap=   17.86 us (warden    8.48 + stub    9.38) | traps/s=    51390 | patched   0%
cpus=2  idle  mm      | futex        | p50=    11.02 us | p99=    46.17 us | mean=    13.54 us | cpu/trap=   12.37 us (warden    5.26 + stub    7.11) | traps/s=    73540 | patched   0%
cpus=2  idle  mm      | adapt 50us   | p50=    10.28 us | p99=    94.61 us | mean=    14.93 us | cpu/trap=   13.06 us (warden    5.57 + stub    7.49) | traps/s=    66720 | patched   0%
cpus=2  idle  mm      | adapt 20us   | p50=    10.61 us | p99=   102.14 us | mean=    19.01 us | cpu/trap=   13.53 us (warden    5.84 + stub    7.69) | traps/s=    52448 | patched   0%
cpus=2  idle  mm      | adapt 10us   | p50=    10.53 us | p99=    35.83 us | mean=    12.16 us | cpu/trap=   11.75 us (warden    5.02 + stub    6.73) | traps/s=    81898 | patched   0%
cpus=2  idle  mm      | adapt 5us    | p50=    10.82 us | p99=    43.08 us | mean=    13.09 us | cpu/trap=   12.62 us (warden    5.37 + stub    7.25) | traps/s=    76078 | patched   0%
cpus=2  split tight   | spin 50us    | p50=     2.27 us | p99=     6.50 us | mean=     3.18 us | cpu/trap=    5.62 us (warden    2.82 + stub    2.81) | traps/s=   310568 | patched   0%
cpus=2  split tight   | spin 10us    | p50=     2.14 us | p99=    86.98 us | mean=     4.82 us | cpu/trap=    6.72 us (warden    3.31 + stub    3.41) | traps/s=   205508 | patched   0%
cpus=2  split tight   | spin 5us     | p50=     2.20 us | p99=   156.67 us | mean=    21.56 us | cpu/trap=   20.20 us (warden    9.69 + stub   10.51) | traps/s=    46248 | patched   0%
cpus=2  split tight   | spin 2us     | p50=    19.75 us | p99=   168.49 us | mean=    43.04 us | cpu/trap=   39.34 us (warden   19.80 + stub   19.54) | traps/s=    23190 | patched   0%
cpus=2  split tight   | futex        | p50=    71.47 us | p99=   170.85 us | mean=    74.37 us | cpu/trap=   61.42 us (warden   29.19 + stub   32.23) | traps/s=    13422 | patched   0%
cpus=2  split tight   | adapt 50us   | p50=     1.84 us | p99=     7.57 us | mean=     2.27 us | cpu/trap=    4.50 us (warden    2.27 + stub    2.23) | traps/s=   435302 | patched   0%
cpus=2  split tight   | adapt 20us   | p50=     1.56 us | p99=    59.97 us | mean=     3.00 us | cpu/trap=    4.63 us (warden    2.29 + stub    2.34) | traps/s=   330278 | patched   0%
cpus=2  split tight   | adapt 10us   | p50=    74.90 us | p99=   245.87 us | mean=    85.67 us | cpu/trap=   63.31 us (warden   29.86 + stub   33.45) | traps/s=    11655 | patched   0%
cpus=2  split tight   | adapt 5us    | p50=    74.90 us | p99=   309.45 us | mean=    83.09 us | cpu/trap=   63.16 us (warden   30.38 + stub   32.78) | traps/s=    12018 | patched   0%
cpus=2  split burst   | spin 50us    | p50=     2.20 us | p99=  2309.12 us | mean=    40.72 us | cpu/trap=   44.33 us (warden    3.60 + stub   40.73) | traps/s=    24640 | patched   0%
cpus=2  split burst   | spin 10us    | p50=     1.67 us | p99=  2267.35 us | mean=    40.19 us | cpu/trap=   42.60 us (warden    3.53 + stub   39.07) | traps/s=    24960 | patched   0%
cpus=2  split burst   | spin 5us     | p50=     2.35 us | p99=  2298.15 us | mean=    66.63 us | cpu/trap=   66.81 us (warden   14.70 + stub   52.11) | traps/s=    14992 | patched   0%
cpus=2  split burst   | spin 2us     | p50=    67.77 us | p99=  2264.60 us | mean=    95.67 us | cpu/trap=   88.94 us (warden   26.61 + stub   62.33) | traps/s=    10442 | patched   0%
cpus=2  split burst   | futex        | p50=    53.48 us | p99=  2764.75 us | mean=   110.96 us | cpu/trap=   97.34 us (warden   32.24 + stub   65.10) | traps/s=     9025 | patched   0%
cpus=2  split burst   | adapt 50us   | p50=     1.97 us | p99=  2263.71 us | mean=    41.45 us | cpu/trap=   43.86 us (warden    4.08 + stub   39.78) | traps/s=    24160 | patched   0%
cpus=2  split burst   | adapt 20us   | p50=     1.87 us | p99=  2229.95 us | mean=    57.41 us | cpu/trap=   53.98 us (warden    9.76 + stub   44.21) | traps/s=    17440 | patched   0%
cpus=2  split burst   | adapt 10us   | p50=    69.11 us | p99=  2118.66 us | mean=   109.84 us | cpu/trap=   90.35 us (warden   27.96 + stub   62.39) | traps/s=     9098 | patched   0%
cpus=2  split burst   | adapt 5us    | p50=    67.39 us | p99=  2156.60 us | mean=   118.28 us | cpu/trap=   90.82 us (warden   28.06 + stub   62.76) | traps/s=     8485 | patched   0%
cpus=2  split mm      | spin 50us    | p50=     2.03 us | p99=     6.88 us | mean=     2.36 us | cpu/trap=    4.73 us (warden    2.36 + stub    2.37) | traps/s=   418448 | patched   0%
cpus=2  split mm      | spin 10us    | p50=     2.54 us | p99=    69.97 us | mean=     4.19 us | cpu/trap=    6.73 us (warden    3.29 + stub    3.44) | traps/s=   236522 | patched   0%
cpus=2  split mm      | spin 5us     | p50=     2.81 us | p99=   127.12 us | mean=    14.56 us | cpu/trap=   13.07 us (warden    6.25 + stub    6.81) | traps/s=    68472 | patched   0%
cpus=2  split mm      | spin 2us     | p50=    18.19 us | p99=   258.53 us | mean=    41.90 us | cpu/trap=   33.52 us (warden   16.40 + stub   17.12) | traps/s=    23955 | patched   0%
cpus=2  split mm      | futex        | p50=    33.55 us | p99=  2698.60 us | mean=    85.61 us | cpu/trap=   43.94 us (warden   22.37 + stub   21.56) | traps/s=    11670 | patched   0%
cpus=2  split mm      | adapt 50us   | p50=     2.67 us | p99=    17.36 us | mean=     3.99 us | cpu/trap=    6.35 us (warden    3.17 + stub    3.19) | traps/s=   247892 | patched   0%
cpus=2  split mm      | adapt 20us   | p50=     2.98 us | p99=   134.53 us | mean=    18.94 us | cpu/trap=   17.90 us (warden    9.02 + stub    8.88) | traps/s=    52638 | patched   0%
cpus=2  split mm      | adapt 10us   | p50=     3.13 us | p99=   323.89 us | mean=    34.07 us | cpu/trap=   25.38 us (warden   11.21 + stub   14.17) | traps/s=    29288 | patched   0%
cpus=2  split mm      | adapt 5us    | p50=    79.52 us | p99=   413.38 us | mean=    94.12 us | cpu/trap=   69.06 us (warden   34.72 + stub   34.34) | traps/s=    10608 | patched   0%
cpus=2  burn  tight   | spin 50us    | p50=     2.83 us | p99=  5271.50 us | mean=   180.68 us | cpu/trap=   49.79 us (warden   24.75 + stub   25.04) | traps/s=     5588 | patched   0%
cpus=2  burn  tight   | spin 10us    | p50=    31.78 us | p99=   239.45 us | mean=    77.63 us | cpu/trap=   31.31 us (warden   15.95 + stub   15.36) | traps/s=    12952 | patched   0%
cpus=2  burn  tight   | spin 5us     | p50=    22.84 us | p99=   163.34 us | mean=    60.88 us | cpu/trap=   22.22 us (warden    9.99 + stub   12.23) | traps/s=    16470 | patched   0%
cpus=2  burn  tight   | spin 2us     | p50=    18.45 us | p99=   854.84 us | mean=    68.82 us | cpu/trap=   19.34 us (warden    8.90 + stub   10.44) | traps/s=    14725 | patched   0%
cpus=2  burn  tight   | futex        | p50=    10.43 us | p99=    55.80 us | mean=    20.60 us | cpu/trap=   12.49 us (warden    5.56 + stub    6.93) | traps/s=    48402 | patched   0%
cpus=2  burn  tight   | adapt 50us   | p50=    13.66 us | p99=   349.91 us | mean=    38.23 us | cpu/trap=   14.27 us (warden    6.25 + stub    8.03) | traps/s=    26375 | patched   0%
cpus=2  burn  tight   | adapt 20us   | p50=    13.34 us | p99=    63.46 us | mean=    42.72 us | cpu/trap=   13.69 us (warden    6.10 + stub    7.59) | traps/s=    23505 | patched   0%
cpus=2  burn  tight   | adapt 10us   | p50=    10.87 us | p99=    48.03 us | mean=    38.42 us | cpu/trap=   12.23 us (warden    5.38 + stub    6.86) | traps/s=    26112 | patched   0%
cpus=2  burn  tight   | adapt 5us    | p50=    13.09 us | p99=    57.59 us | mean=    48.94 us | cpu/trap=   13.59 us (warden    6.10 + stub    7.49) | traps/s=    20415 | patched   0%
cpus=2  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    73.95 us | cpu/trap=   21.83 us (children rusage minus a noop run)
cpus=2  pack  tight   | spin 50us    | p50=     2.20 us | p99=   378.27 us | mean=    24.39 us | cpu/trap=   11.96 us (warden    5.94 + stub    6.02) | traps/s=   164152 | patched   0%
cpus=2  pack  tight   | spin 10us    | p50=    49.17 us | p99=   199.05 us | mean=    59.47 us | cpu/trap=   29.21 us (warden   14.15 + stub   15.07) | traps/s=    67208 | patched   0%
cpus=2  pack  tight   | spin 5us     | p50=    19.74 us | p99=   193.15 us | mean=    38.75 us | cpu/trap=   18.28 us (warden    8.70 + stub    9.57) | traps/s=   103105 | patched   0%
cpus=2  pack  tight   | spin 2us     | p50=    17.85 us | p99=   151.90 us | mean=    34.73 us | cpu/trap=   15.91 us (warden    7.38 + stub    8.53) | traps/s=   115230 | patched   0%
cpus=2  pack  tight   | futex        | p50=    11.88 us | p99=   109.76 us | mean=    24.67 us | cpu/trap=   11.65 us (warden    5.05 + stub    6.59) | traps/s=   161852 | patched   0%
cpus=2  pack  tight   | adapt 50us   | p50=    11.38 us | p99=   192.52 us | mean=    28.81 us | cpu/trap=   12.12 us (warden    5.29 + stub    6.83) | traps/s=   138610 | patched   0%
cpus=2  pack  tight   | adapt 20us   | p50=    11.35 us | p99=   102.73 us | mean=    24.44 us | cpu/trap=   12.00 us (warden    5.19 + stub    6.81) | traps/s=   163320 | patched   0%
cpus=2  pack  tight   | adapt 10us   | p50=    22.46 us | p99=    80.48 us | mean=    24.30 us | cpu/trap=   11.97 us (warden    5.08 + stub    6.89) | traps/s=   164295 | patched   0%
cpus=2  pack  tight   | adapt 5us    | p50=    22.98 us | p99=   107.97 us | mean=    30.85 us | cpu/trap=   12.62 us (warden    5.41 + stub    7.22) | traps/s=   129450 | patched   0%
cpus=2  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    38.61 us | cpu/trap=   22.03 us (children rusage minus a noop run)
cpus=2  done | loadavg 44.42 48.91 61.05
--- 4 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=4  idle  tight   | spin 50us    | p50=     2.08 us | p99=   176.97 us | mean=    25.06 us | cpu/trap=   21.83 us (warden   10.82 + stub   11.01) | traps/s=    39832 | patched   0%
cpus=4  idle  tight   | spin 10us    | p50=    23.82 us | p99=   136.67 us | mean=    25.98 us | cpu/trap=   22.97 us (warden   11.39 + stub   11.58) | traps/s=    38380 | patched   0%
cpus=4  idle  tight   | spin 5us     | p50=    18.73 us | p99=    53.97 us | mean=    20.07 us | cpu/trap=   19.35 us (warden    9.43 + stub    9.92) | traps/s=    49692 | patched   0%
cpus=4  idle  tight   | spin 2us     | p50=    12.97 us | p99=    41.38 us | mean=    14.48 us | cpu/trap=   14.29 us (warden    6.83 + stub    7.47) | traps/s=    68810 | patched   0%
cpus=4  idle  tight   | futex        | p50=     9.53 us | p99=   158.48 us | mean=    18.77 us | cpu/trap=   14.97 us (warden    6.76 + stub    8.20) | traps/s=    53078 | patched   0%
cpus=4  idle  tight   | adapt 50us   | p50=     2.06 us | p99=     6.04 us | mean=     2.39 us | cpu/trap=    4.82 us (warden    2.41 + stub    2.40) | traps/s=   411178 | patched   0%
cpus=4  idle  tight   | adapt 20us   | p50=    17.73 us | p99=   154.19 us | mean=    47.03 us | cpu/trap=   38.80 us (warden   18.46 + stub   20.34) | traps/s=    21218 | patched   0%
cpus=4  idle  tight   | adapt 10us   | p50=     9.21 us | p99=   117.75 us | mean=    18.42 us | cpu/trap=   16.65 us (warden    7.69 + stub    8.96) | traps/s=    54098 | patched   0%
cpus=4  idle  tight   | adapt 5us    | p50=     8.98 us | p99=    35.94 us | mean=    10.59 us | cpu/trap=    9.98 us (warden    4.49 + stub    5.49) | traps/s=    93988 | patched   0%
cpus=4  idle  tight   | runsc        | p50=        - us | p99=        - us | mean=    14.82 us | cpu/trap=   15.18 us (children rusage minus a noop run)
cpus=4  idle  compute | spin 50us    | p50=   342.54 us | p99=  1069.02 us | mean=   382.63 us | cpu/trap=  363.12 us (warden   64.28 + stub  298.85) | traps/s=     2612 | patched   0%
cpus=4  idle  compute | spin 10us    | p50=   293.27 us | p99=   647.88 us | mean=   322.21 us | cpu/trap=  308.98 us (warden   22.96 + stub  286.02) | traps/s=     3102 | patched   0%
cpus=4  idle  compute | spin 5us     | p50=   289.59 us | p99=  1382.02 us | mean=   342.98 us | cpu/trap=  309.26 us (warden   15.92 + stub  293.34) | traps/s=     2915 | patched   0%
cpus=4  idle  compute | spin 2us     | p50=   295.41 us | p99=  1173.70 us | mean=   345.46 us | cpu/trap=  301.39 us (warden   13.87 + stub  287.53) | traps/s=     2895 | patched   0%
cpus=4  idle  compute | futex        | p50=   287.67 us | p99=   993.72 us | mean=   326.25 us | cpu/trap=  296.04 us (warden   13.09 + stub  282.95) | traps/s=     3065 | patched   0%
cpus=4  idle  compute | adapt 50us   | p50=   296.10 us | p99=   769.78 us | mean=   315.10 us | cpu/trap=  292.00 us (warden   23.67 + stub  268.33) | traps/s=     3172 | patched   0%
cpus=4  idle  compute | adapt 20us   | p50=   297.46 us | p99=   878.96 us | mean=   337.03 us | cpu/trap=  304.02 us (warden   13.90 + stub  290.12) | traps/s=     2968 | patched   0%
cpus=4  idle  compute | adapt 10us   | p50=   291.80 us | p99=   740.72 us | mean=   317.95 us | cpu/trap=  298.07 us (warden   16.46 + stub  281.61) | traps/s=     3145 | patched   0%
cpus=4  idle  compute | adapt 5us    | p50=   290.78 us | p99=   431.32 us | mean=   298.51 us | cpu/trap=  283.11 us (warden   31.95 + stub  251.16) | traps/s=     3350 | patched   0%
cpus=4  idle  burst   | spin 50us    | p50=    60.47 us | p99=  2467.46 us | mean=    98.22 us | cpu/trap=   97.68 us (warden   32.72 + stub   64.96) | traps/s=    10178 | patched   0%
cpus=4  idle  burst   | spin 10us    | p50=    29.99 us | p99=  3013.98 us | mean=    82.52 us | cpu/trap=   72.73 us (warden   14.02 + stub   58.71) | traps/s=    12160 | patched   0%
cpus=4  idle  burst   | spin 5us     | p50=    16.64 us | p99=  2874.69 us | mean=    77.46 us | cpu/trap=   62.24 us (warden   10.36 + stub   51.87) | traps/s=    12910 | patched   0%
cpus=4  idle  burst   | spin 2us     | p50=    12.55 us | p99=  2844.29 us | mean=    76.47 us | cpu/trap=   59.57 us (warden    8.13 + stub   51.43) | traps/s=    13068 | patched   0%
cpus=4  idle  burst   | futex        | p50=    10.01 us | p99=  2814.41 us | mean=    68.20 us | cpu/trap=   57.30 us (warden    5.88 + stub   51.42) | traps/s=    14720 | patched   0%
cpus=4  idle  burst   | adapt 50us   | p50=     2.50 us | p99=  2575.55 us | mean=    59.45 us | cpu/trap=   57.93 us (warden    8.22 + stub   49.71) | traps/s=    16802 | patched   0%
cpus=4  idle  burst   | adapt 20us   | p50=    42.60 us | p99=  2232.25 us | mean=    80.19 us | cpu/trap=   74.40 us (warden   18.95 + stub   55.44) | traps/s=    12490 | patched   0%
cpus=4  idle  burst   | adapt 10us   | p50=    80.91 us | p99=  2223.49 us | mean=   112.90 us | cpu/trap=   99.28 us (warden   31.49 + stub   67.79) | traps/s=     8885 | patched   0%
cpus=4  idle  burst   | adapt 5us    | p50=    76.27 us | p99=  2155.57 us | mean=   105.09 us | cpu/trap=   91.99 us (warden   26.92 + stub   65.07) | traps/s=     9532 | patched   0%
cpus=4  idle  wblock  | spin 50us    | p50=     2.25 us | p99=   144.92 us | mean=    23.56 us | cpu/trap=   25.51 us (warden   12.62 + stub   12.89) | traps/s=    17385 | patched   0%
cpus=4  idle  wblock  | spin 10us    | p50=    18.11 us | p99=   165.89 us | mean=    28.55 us | cpu/trap=   20.49 us (warden   10.17 + stub   10.32) | traps/s=    15330 | patched   0%
cpus=4  idle  wblock  | spin 5us     | p50=    19.93 us | p99=   253.29 us | mean=    36.81 us | cpu/trap=   24.98 us (warden   11.94 + stub   13.04) | traps/s=    13862 | patched   0%
cpus=4  idle  wblock  | spin 2us     | p50=    12.77 us | p99=   142.57 us | mean=    19.99 us | cpu/trap=   14.58 us (warden    7.17 + stub    7.41) | traps/s=    18560 | patched   0%
cpus=4  idle  wblock  | futex        | p50=    10.07 us | p99=   242.80 us | mean=    27.46 us | cpu/trap=   17.67 us (warden    8.15 + stub    9.52) | traps/s=    16205 | patched   0%
cpus=4  idle  wblock  | adapt 50us   | p50=    11.63 us | p99=   241.13 us | mean=    41.66 us | cpu/trap=   30.96 us (warden   14.92 + stub   16.04) | traps/s=    13280 | patched   0%
cpus=4  idle  wblock  | adapt 20us   | p50=     8.46 us | p99=   114.84 us | mean=    23.72 us | cpu/trap=   20.66 us (warden   10.10 + stub   10.56) | traps/s=    17302 | patched   0%
cpus=4  idle  wblock  | adapt 10us   | p50=     9.44 us | p99=   124.61 us | mean=    21.01 us | cpu/trap=   16.98 us (warden    7.71 + stub    9.27) | traps/s=    18388 | patched   0%
cpus=4  idle  wblock  | adapt 5us    | p50=    74.92 us | p99=   128.30 us | mean=    75.84 us | cpu/trap=   63.78 us (warden   31.13 + stub   32.65) | traps/s=     9235 | patched   0%
cpus=4  idle  fault   | spin 50us    | p50=     5.95 us | p99=    49.24 us | mean=     8.28 us | cpu/trap=   23.59 us (warden    7.95 + stub   15.64) | traps/s=   120325 | patched   0%
cpus=4  idle  fault   | spin 10us    | p50=   159.91 us | p99=   255.72 us | mean=   160.87 us | cpu/trap=  176.18 us (warden   79.62 + stub   96.56) | traps/s=     6212 | patched   0%
cpus=4  idle  fault   | spin 5us     | p50=   165.65 us | p99=   283.76 us | mean=   169.69 us | cpu/trap=  164.28 us (warden   74.91 + stub   89.38) | traps/s=     5890 | patched   0%
cpus=4  idle  fault   | spin 2us     | p50=   174.52 us | p99=   529.72 us | mean=   184.56 us | cpu/trap=  152.69 us (warden   69.19 + stub   83.50) | traps/s=     5415 | patched   0%
cpus=4  idle  fault   | futex        | p50=    30.21 us | p99=   875.24 us | mean=    83.41 us | cpu/trap=   56.62 us (warden   23.84 + stub   32.78) | traps/s=    11980 | patched   0%
cpus=4  idle  fault   | adapt 50us   | p50=     6.75 us | p99=   172.21 us | mean=    15.87 us | cpu/trap=   29.80 us (warden   11.04 + stub   18.76) | traps/s=    62840 | patched   0%
cpus=4  idle  fault   | adapt 20us   | p50=    64.85 us | p99=   741.52 us | mean=   109.24 us | cpu/trap=   81.28 us (warden   34.51 + stub   46.78) | traps/s=     9145 | patched   0%
cpus=4  idle  fault   | adapt 10us   | p50=   138.52 us | p99=   532.63 us | mean=   120.43 us | cpu/trap=   92.32 us (warden   40.39 + stub   51.94) | traps/s=     8300 | patched   0%
cpus=4  idle  fault   | adapt 5us    | p50=   139.34 us | p99=   230.59 us | mean=   146.15 us | cpu/trap=  126.33 us (warden   56.73 + stub   69.59) | traps/s=     6838 | patched   0%
cpus=4  idle  mm      | spin 50us    | p50=     2.10 us | p99=     5.35 us | mean=     2.23 us | cpu/trap=    4.50 us (warden    2.25 + stub    2.25) | traps/s=   442332 | patched   0%
cpus=4  idle  mm      | spin 10us    | p50=     2.04 us | p99=    27.39 us | mean=     2.97 us | cpu/trap=    5.28 us (warden    2.60 + stub    2.68) | traps/s=   333640 | patched   0%
cpus=4  idle  mm      | spin 5us     | p50=     2.44 us | p99=    91.80 us | mean=    27.12 us | cpu/trap=   29.90 us (warden   13.70 + stub   16.20) | traps/s=    36792 | patched   0%
cpus=4  idle  mm      | spin 2us     | p50=    64.45 us | p99=   108.22 us | mean=    66.19 us | cpu/trap=   63.22 us (warden   29.24 + stub   33.98) | traps/s=    15082 | patched   0%
cpus=4  idle  mm      | futex        | p50=    67.32 us | p99=   120.97 us | mean=    70.27 us | cpu/trap=   61.33 us (warden   28.29 + stub   33.04) | traps/s=    14208 | patched   0%
cpus=4  idle  mm      | adapt 50us   | p50=     2.18 us | p99=     6.48 us | mean=     2.37 us | cpu/trap=    4.72 us (warden    2.35 + stub    2.36) | traps/s=   417332 | patched   0%
cpus=4  idle  mm      | adapt 20us   | p50=     9.50 us | p99=    95.80 us | mean=    15.30 us | cpu/trap=   14.14 us (warden    6.22 + stub    7.92) | traps/s=    65140 | patched   0%
cpus=4  idle  mm      | adapt 10us   | p50=    60.69 us | p99=   182.63 us | mean=    52.45 us | cpu/trap=   42.34 us (warden   19.20 + stub   23.13) | traps/s=    19030 | patched   0%
cpus=4  idle  mm      | adapt 5us    | p50=    64.12 us | p99=   157.94 us | mean=    68.23 us | cpu/trap=   58.30 us (warden   26.68 + stub   31.62) | traps/s=    14632 | patched   0%
cpus=4  split tight   | spin 50us    | p50=     1.54 us | p99=     7.70 us | mean=     1.71 us | cpu/trap=    3.48 us (warden    1.74 + stub    1.74) | traps/s=   573422 | patched   0%
cpus=4  split tight   | spin 10us    | p50=     1.52 us | p99=     8.23 us | mean=     1.86 us | cpu/trap=    3.61 us (warden    1.80 + stub    1.81) | traps/s=   528842 | patched   0%
cpus=4  split tight   | spin 5us     | p50=     1.55 us | p99=    77.68 us | mean=    10.06 us | cpu/trap=   11.62 us (warden    5.69 + stub    5.94) | traps/s=    99018 | patched   0%
cpus=4  split tight   | spin 2us     | p50=    15.18 us | p99=   134.44 us | mean=    34.92 us | cpu/trap=   31.11 us (warden   15.88 + stub   15.23) | traps/s=    28575 | patched   0%
cpus=4  split tight   | futex        | p50=    48.59 us | p99=   146.73 us | mean=    56.57 us | cpu/trap=   46.64 us (warden   22.89 + stub   23.75) | traps/s=    17650 | patched   0%
cpus=4  split tight   | adapt 50us   | p50=     2.09 us | p99=     5.26 us | mean=     2.55 us | cpu/trap=    4.95 us (warden    2.47 + stub    2.47) | traps/s=   386585 | patched   0%
cpus=4  split tight   | adapt 20us   | p50=     1.96 us | p99=    18.85 us | mean=     2.76 us | cpu/trap=    4.84 us (warden    2.42 + stub    2.42) | traps/s=   358295 | patched   0%
cpus=4  split tight   | adapt 10us   | p50=    50.51 us | p99=   101.67 us | mean=    38.11 us | cpu/trap=   34.27 us (warden   16.06 + stub   18.20) | traps/s=    26190 | patched   0%
cpus=4  split tight   | adapt 5us    | p50=    57.40 us | p99=   104.35 us | mean=    60.72 us | cpu/trap=   53.54 us (warden   25.74 + stub   27.79) | traps/s=    16440 | patched   0%
cpus=4  split burst   | spin 50us    | p50=     1.65 us | p99=  2021.91 us | mean=    33.57 us | cpu/trap=   36.43 us (warden    2.84 + stub   33.60) | traps/s=    29760 | patched   0%
cpus=4  split burst   | spin 10us    | p50=     1.53 us | p99=  2038.05 us | mean=    35.20 us | cpu/trap=   37.25 us (warden    2.79 + stub   34.46) | traps/s=    28480 | patched   0%
cpus=4  split burst   | spin 5us     | p50=    54.49 us | p99=  2039.08 us | mean=    66.63 us | cpu/trap=   69.77 us (warden   18.45 + stub   51.32) | traps/s=    15040 | patched   0%
cpus=4  split burst   | spin 2us     | p50=    56.88 us | p99=  2055.77 us | mean=    89.74 us | cpu/trap=   87.19 us (warden   27.03 + stub   60.16) | traps/s=    11130 | patched   0%
cpus=4  split burst   | futex        | p50=    57.09 us | p99=  2056.48 us | mean=    92.07 us | cpu/trap=   85.00 us (warden   25.38 + stub   59.62) | traps/s=    10880 | patched   0%
cpus=4  split burst   | adapt 50us   | p50=     1.99 us | p99=  2323.11 us | mean=    43.35 us | cpu/trap=   43.63 us (warden    3.93 + stub   39.69) | traps/s=    23200 | patched   0%
cpus=4  split burst   | adapt 20us   | p50=     1.63 us | p99=  2094.57 us | mean=    42.28 us | cpu/trap=   42.41 us (warden    4.32 + stub   38.09) | traps/s=    23680 | patched   0%
cpus=4  split burst   | adapt 10us   | p50=    58.70 us | p99=  2064.09 us | mean=    94.75 us | cpu/trap=   84.97 us (warden   26.16 + stub   58.81) | traps/s=    10542 | patched   0%
cpus=4  split burst   | adapt 5us    | p50=    58.88 us | p99=  2074.32 us | mean=    93.35 us | cpu/trap=   85.70 us (warden   25.42 + stub   60.28) | traps/s=    10700 | patched   0%
cpus=4  split mm      | spin 50us    | p50=     1.95 us | p99=     4.79 us | mean=     2.05 us | cpu/trap=    4.12 us (warden    2.05 + stub    2.06) | traps/s=   481388 | patched   0%
cpus=4  split mm      | spin 10us    | p50=     1.94 us | p99=     5.71 us | mean=     2.26 us | cpu/trap=    4.37 us (warden    2.15 + stub    2.22) | traps/s=   436955 | patched   0%
cpus=4  split mm      | spin 5us     | p50=     2.05 us | p99=    73.31 us | mean=    10.95 us | cpu/trap=   13.26 us (warden    6.14 + stub    7.12) | traps/s=    91008 | patched   0%
cpus=4  split mm      | spin 2us     | p50=    58.25 us | p99=   109.94 us | mean=    59.15 us | cpu/trap=   58.49 us (warden   26.75 + stub   31.73) | traps/s=    16875 | patched   0%
cpus=4  split mm      | futex        | p50=    59.04 us | p99=   109.77 us | mean=    62.55 us | cpu/trap=   56.80 us (warden   25.62 + stub   31.18) | traps/s=    15960 | patched   0%
cpus=4  split mm      | adapt 50us   | p50=     2.25 us | p99=     6.72 us | mean=     2.45 us | cpu/trap=    4.86 us (warden    2.42 + stub    2.43) | traps/s=   402675 | patched   0%
cpus=4  split mm      | adapt 20us   | p50=     1.99 us | p99=     6.29 us | mean=     2.31 us | cpu/trap=    4.46 us (warden    2.22 + stub    2.24) | traps/s=   428125 | patched   0%
cpus=4  split mm      | adapt 10us   | p50=    62.16 us | p99=   166.03 us | mean=    69.33 us | cpu/trap=   62.52 us (warden   26.85 + stub   35.68) | traps/s=    14400 | patched   0%
cpus=4  split mm      | adapt 5us    | p50=    69.00 us | p99=   119.06 us | mean=    70.09 us | cpu/trap=   61.59 us (warden   28.38 + stub   33.22) | traps/s=    14242 | patched   0%
cpus=4  burn  tight   | spin 50us    | p50=     1.55 us | p99=   111.63 us | mean=     9.36 us | cpu/trap=    6.19 us (warden    3.12 + stub    3.07) | traps/s=   104298 | patched   0%
cpus=4  burn  tight   | spin 10us    | p50=    20.87 us | p99=    53.42 us | mean=    43.36 us | cpu/trap=   25.00 us (warden   12.06 + stub   12.94) | traps/s=    23135 | patched   0%
cpus=4  burn  tight   | spin 5us     | p50=    17.51 us | p99=    29.41 us | mean=    15.80 us | cpu/trap=   15.83 us (warden    7.82 + stub    8.01) | traps/s=    63175 | patched   0%
cpus=4  burn  tight   | spin 2us     | p50=     1.54 us | p99=    18.61 us | mean=     8.31 us | cpu/trap=    5.10 us (warden    2.38 + stub    2.72) | traps/s=   120052 | patched   0%
cpus=4  burn  tight   | futex        | p50=    11.66 us | p99=    32.62 us | mean=    28.02 us | cpu/trap=   16.53 us (warden    7.63 + stub    8.90) | traps/s=    35645 | patched   0%
cpus=4  burn  tight   | adapt 50us   | p50=     1.73 us | p99=     2.52 us | mean=     4.19 us | cpu/trap=    3.70 us (warden    1.86 + stub    1.84) | traps/s=   231990 | patched   0%
cpus=4  burn  tight   | adapt 20us   | p50=     1.84 us | p99=    13.44 us | mean=     5.85 us | cpu/trap=    4.75 us (warden    2.29 + stub    2.46) | traps/s=   168280 | patched   0%
cpus=4  burn  tight   | adapt 10us   | p50=     1.91 us | p99=     3.69 us | mean=     6.07 us | cpu/trap=    4.19 us (warden    2.09 + stub    2.10) | traps/s=   163982 | patched   0%
cpus=4  burn  tight   | adapt 5us    | p50=     1.51 us | p99=     9.77 us | mean=     5.34 us | cpu/trap=    3.54 us (warden    1.79 + stub    1.76) | traps/s=   187110 | patched   0%
cpus=4  burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    28.85 us | cpu/trap=   16.72 us (children rusage minus a noop run)
cpus=4  pack  tight   | spin 50us    | p50=     1.57 us | p99=   216.88 us | mean=    14.27 us | cpu/trap=    7.40 us (warden    3.64 + stub    3.76) | traps/s=   559082 | patched   0%
cpus=4  pack  tight   | spin 10us    | p50=    46.97 us | p99=   163.00 us | mean=    49.72 us | cpu/trap=   24.88 us (warden   12.07 + stub   12.81) | traps/s=   160780 | patched   0%
cpus=4  pack  tight   | spin 5us     | p50=    11.46 us | p99=   141.83 us | mean=    22.32 us | cpu/trap=   11.18 us (warden    5.37 + stub    5.81) | traps/s=   357878 | patched   0%
cpus=4  pack  tight   | spin 2us     | p50=    23.49 us | p99=    78.53 us | mean=    23.99 us | cpu/trap=   12.00 us (warden    5.50 + stub    6.50) | traps/s=   333060 | patched   0%
cpus=4  pack  tight   | futex        | p50=    17.33 us | p99=    53.97 us | mean=    18.43 us | cpu/trap=    9.23 us (warden    3.91 + stub    5.32) | traps/s=   433278 | patched   0%
cpus=4  pack  tight   | adapt 50us   | p50=     7.92 us | p99=    50.65 us | mean=    15.38 us | cpu/trap=    7.76 us (warden    3.47 + stub    4.28) | traps/s=   518915 | patched   0%
cpus=4  pack  tight   | adapt 20us   | p50=     7.68 us | p99=    47.36 us | mean=    14.06 us | cpu/trap=    7.09 us (warden    3.09 + stub    4.01) | traps/s=   566115 | patched   0%
cpus=4  pack  tight   | adapt 10us   | p50=    17.01 us | p99=    61.39 us | mean=    18.72 us | cpu/trap=    9.36 us (warden    4.01 + stub    5.35) | traps/s=   426472 | patched   0%
cpus=4  pack  tight   | adapt 5us    | p50=    17.42 us | p99=    67.63 us | mean=    20.78 us | cpu/trap=   10.40 us (warden    4.44 + stub    5.96) | traps/s=   384202 | patched   0%
cpus=4  pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    27.70 us | cpu/trap=   12.47 us (children rusage minus a noop run)
cpus=4  done | loadavg 34.40 45.97 59.44
--- 32 CPU(s); SMT siblings of the first: cpu0:[0-1] cpu1:[0-1] cpu2:[2-3] cpu3:[2-3] ---
cpus=32 idle  tight   | spin 50us    | p50=     1.53 us | p99=     7.76 us | mean=     1.65 us | cpu/trap=    3.37 us (warden    1.68 + stub    1.68) | traps/s=   593862 | patched   0%
cpus=32 idle  tight   | spin 10us    | p50=     1.54 us | p99=     8.04 us | mean=     1.87 us | cpu/trap=    3.65 us (warden    1.82 + stub    1.83) | traps/s=   525332 | patched   0%
cpus=32 idle  tight   | spin 5us     | p50=     1.56 us | p99=    81.56 us | mean=    16.99 us | cpu/trap=   18.83 us (warden    9.10 + stub    9.73) | traps/s=    58685 | patched   0%
cpus=32 idle  tight   | spin 2us     | p50=    54.99 us | p99=    90.78 us | mean=    35.29 us | cpu/trap=   34.24 us (warden   16.36 + stub   17.88) | traps/s=    28272 | patched   0%
cpus=32 idle  tight   | futex        | p50=    64.27 us | p99=   108.29 us | mean=    66.38 us | cpu/trap=   57.50 us (warden   27.83 + stub   29.67) | traps/s=    15038 | patched   0%
cpus=32 idle  tight   | adapt 50us   | p50=     1.53 us | p99=     7.55 us | mean=     1.65 us | cpu/trap=    3.36 us (warden    1.68 + stub    1.68) | traps/s=   595830 | patched   0%
cpus=32 idle  tight   | adapt 20us   | p50=     1.55 us | p99=     7.83 us | mean=     1.71 us | cpu/trap=    3.44 us (warden    1.72 + stub    1.72) | traps/s=   575835 | patched   0%
cpus=32 idle  tight   | adapt 10us   | p50=    63.75 us | p99=   102.14 us | mean=    61.96 us | cpu/trap=   53.44 us (warden   25.51 + stub   27.93) | traps/s=    16110 | patched   0%
cpus=32 idle  tight   | adapt 5us    | p50=    63.87 us | p99=   103.48 us | mean=    65.92 us | cpu/trap=   57.18 us (warden   27.50 + stub   29.68) | traps/s=    15142 | patched   0%
cpus=32 idle  tight   | runsc        | p50=        - us | p99=        - us | mean=     2.49 us | cpu/trap=    2.91 us (children rusage minus a noop run)
cpus=32 idle  compute | spin 50us    | p50=   238.15 us | p99=   297.99 us | mean=   241.02 us | cpu/trap=  302.63 us (warden   61.56 + stub  241.07) | traps/s=     4148 | patched   0%
cpus=32 idle  compute | spin 10us    | p50=   265.52 us | p99=   465.88 us | mean=   270.16 us | cpu/trap=  280.78 us (warden   37.42 + stub  243.37) | traps/s=     3702 | patched   0%
cpus=32 idle  compute | spin 5us     | p50=   269.40 us | p99=   487.04 us | mean=   275.22 us | cpu/trap=  275.37 us (warden   35.55 + stub  239.82) | traps/s=     3632 | patched   0%
cpus=32 idle  compute | spin 2us     | p50=   276.67 us | p99=   401.92 us | mean=   284.67 us | cpu/trap=  277.13 us (warden   34.62 + stub  242.51) | traps/s=     3512 | patched   0%
cpus=32 idle  compute | futex        | p50=   271.19 us | p99=   504.15 us | mean=   278.77 us | cpu/trap=  268.79 us (warden   30.93 + stub  237.86) | traps/s=     3588 | patched   0%
cpus=32 idle  compute | adapt 50us   | p50=   273.48 us | p99=   467.58 us | mean=   279.00 us | cpu/trap=  267.41 us (warden   31.69 + stub  235.72) | traps/s=     3582 | patched   0%
cpus=32 idle  compute | adapt 20us   | p50=   288.94 us | p99=   449.75 us | mean=   298.95 us | cpu/trap=  285.27 us (warden   33.87 + stub  251.39) | traps/s=     3345 | patched   0%
cpus=32 idle  compute | adapt 10us   | p50=   284.49 us | p99=   483.33 us | mean=   296.82 us | cpu/trap=  285.21 us (warden   33.83 + stub  251.39) | traps/s=     3368 | patched   0%
cpus=32 idle  compute | adapt 5us    | p50=   280.04 us | p99=   460.32 us | mean=   289.56 us | cpu/trap=  277.88 us (warden   32.42 + stub  245.46) | traps/s=     3452 | patched   0%
cpus=32 idle  burst   | spin 50us    | p50=     1.72 us | p99=  2041.59 us | mean=    33.97 us | cpu/trap=   36.87 us (warden    2.87 + stub   34.00) | traps/s=    29440 | patched   0%
cpus=32 idle  burst   | spin 10us    | p50=     1.54 us | p99=  2032.44 us | mean=    35.51 us | cpu/trap=   37.74 us (warden    3.09 + stub   34.66) | traps/s=    28160 | patched   0%
cpus=32 idle  burst   | spin 5us     | p50=    57.68 us | p99=  2064.08 us | mean=    75.47 us | cpu/trap=   76.02 us (warden   20.37 + stub   55.64) | traps/s=    13280 | patched   0%
cpus=32 idle  burst   | spin 2us     | p50=    69.54 us | p99=  2081.11 us | mean=    98.93 us | cpu/trap=   92.86 us (warden   29.35 + stub   63.51) | traps/s=    10095 | patched   0%
cpus=32 idle  burst   | futex        | p50=    73.35 us | p99=  2090.09 us | mean=   106.56 us | cpu/trap=   94.99 us (warden   30.11 + stub   64.88) | traps/s=     9370 | patched   0%
cpus=32 idle  burst   | adapt 50us   | p50=     1.57 us | p99=  2041.19 us | mean=    34.80 us | cpu/trap=   37.72 us (warden    3.33 + stub   34.39) | traps/s=    28800 | patched   0%
cpus=32 idle  burst   | adapt 20us   | p50=     1.79 us | p99=  2067.98 us | mean=    42.11 us | cpu/trap=   43.76 us (warden    5.37 + stub   38.39) | traps/s=    23840 | patched   0%
cpus=32 idle  burst   | adapt 10us   | p50=    63.20 us | p99=  2084.20 us | mean=    97.47 us | cpu/trap=   89.37 us (warden   27.44 + stub   61.93) | traps/s=    10248 | patched   0%
cpus=32 idle  burst   | adapt 5us    | p50=    63.34 us | p99=  2084.04 us | mean=    99.01 us | cpu/trap=   90.67 us (warden   27.57 + stub   63.10) | traps/s=    10112 | patched   0%
cpus=32 idle  wblock  | spin 50us    | p50=     1.84 us | p99=    46.16 us | mean=     2.82 us | cpu/trap=    6.20 us (warden    3.06 + stub    3.14) | traps/s=    28160 | patched   0%
cpus=32 idle  wblock  | spin 10us    | p50=     1.53 us | p99=    69.46 us | mean=     3.44 us | cpu/trap=    5.86 us (warden    2.92 + stub    2.94) | traps/s=    27815 | patched   0%
cpus=32 idle  wblock  | spin 5us     | p50=     1.56 us | p99=    89.01 us | mean=    19.12 us | cpu/trap=   21.08 us (warden   10.23 + stub   10.85) | traps/s=    19360 | patched   0%
cpus=32 idle  wblock  | spin 2us     | p50=    60.91 us | p99=   104.97 us | mean=    49.48 us | cpu/trap=   47.06 us (warden   22.85 + stub   24.21) | traps/s=    12165 | patched   0%
cpus=32 idle  wblock  | futex        | p50=    64.56 us | p99=   110.63 us | mean=    67.00 us | cpu/trap=   58.18 us (warden   28.06 + stub   30.12) | traps/s=    10075 | patched   0%
cpus=32 idle  wblock  | adapt 50us   | p50=     1.55 us | p99=    39.13 us | mean=     2.48 us | cpu/trap=    5.54 us (warden    2.68 + stub    2.85) | traps/s=    28480 | patched   0%
cpus=32 idle  wblock  | adapt 20us   | p50=     1.52 us | p99=    60.90 us | mean=     3.41 us | cpu/trap=    5.77 us (warden    3.03 + stub    2.74) | traps/s=    27840 | patched   0%
cpus=32 idle  wblock  | adapt 10us   | p50=    60.95 us | p99=   105.57 us | mean=    62.96 us | cpu/trap=   54.72 us (warden   25.92 + stub   28.80) | traps/s=    10460 | patched   0%
cpus=32 idle  wblock  | adapt 5us    | p50=    61.25 us | p99=   107.45 us | mean=    63.57 us | cpu/trap=   55.24 us (warden   26.47 + stub   28.77) | traps/s=    10378 | patched   0%
cpus=32 idle  fault   | spin 50us    | p50=     4.85 us | p99=    21.73 us | mean=     5.63 us | cpu/trap=   16.90 us (warden    5.65 + stub   11.25) | traps/s=   176568 | patched   0%
cpus=32 idle  fault   | spin 10us    | p50=   126.08 us | p99=   195.62 us | mean=   128.63 us | cpu/trap=  154.36 us (warden   70.41 + stub   83.95) | traps/s=     7768 | patched   0%
cpus=32 idle  fault   | spin 5us     | p50=   129.24 us | p99=   200.61 us | mean=   133.12 us | cpu/trap=  136.65 us (warden   62.33 + stub   74.33) | traps/s=     7505 | patched   0%
cpus=32 idle  fault   | spin 2us     | p50=   123.04 us | p99=   208.80 us | mean=   127.93 us | cpu/trap=  123.18 us (warden   55.31 + stub   67.86) | traps/s=     7810 | patched   0%
cpus=32 idle  fault   | futex        | p50=   128.62 us | p99=   214.06 us | mean=   134.34 us | cpu/trap=  119.41 us (warden   53.35 + stub   66.06) | traps/s=     7438 | patched   0%
cpus=32 idle  fault   | adapt 50us   | p50=     5.01 us | p99=    24.70 us | mean=     5.81 us | cpu/trap=   17.32 us (warden    5.81 + stub   11.51) | traps/s=   171348 | patched   0%
cpus=32 idle  fault   | adapt 20us   | p50=   144.96 us | p99=   217.04 us | mean=   146.06 us | cpu/trap=  128.52 us (warden   59.20 + stub   69.32) | traps/s=     6842 | patched   0%
cpus=32 idle  fault   | adapt 10us   | p50=   138.55 us | p99=   218.42 us | mean=   143.67 us | cpu/trap=  125.59 us (warden   56.33 + stub   69.26) | traps/s=     6955 | patched   0%
cpus=32 idle  fault   | adapt 5us    | p50=   132.92 us | p99=   210.94 us | mean=   137.82 us | cpu/trap=  119.71 us (warden   53.28 + stub   66.44) | traps/s=     7250 | patched   0%
cpus=32 idle  mm      | spin 50us    | p50=     1.96 us | p99=     4.96 us | mean=     2.17 us | cpu/trap=    4.37 us (warden    2.18 + stub    2.19) | traps/s=   455042 | patched   0%
cpus=32 idle  mm      | spin 10us    | p50=     1.94 us | p99=     6.70 us | mean=     2.31 us | cpu/trap=    4.42 us (warden    2.18 + stub    2.24) | traps/s=   427388 | patched   0%
cpus=32 idle  mm      | spin 5us     | p50=     2.31 us | p99=    89.70 us | mean=    24.70 us | cpu/trap=   27.30 us (warden   12.73 + stub   14.56) | traps/s=    40388 | patched   0%
cpus=32 idle  mm      | spin 2us     | p50=    64.02 us | p99=   107.14 us | mean=    65.74 us | cpu/trap=   62.65 us (warden   28.46 + stub   34.19) | traps/s=    15185 | patched   0%
cpus=32 idle  mm      | futex        | p50=    60.58 us | p99=   108.33 us | mean=    63.10 us | cpu/trap=   56.86 us (warden   25.77 + stub   31.09) | traps/s=    15820 | patched   0%
cpus=32 idle  mm      | adapt 50us   | p50=     1.95 us | p99=     4.51 us | mean=     2.06 us | cpu/trap=    4.15 us (warden    2.08 + stub    2.08) | traps/s=   478488 | patched   0%
cpus=32 idle  mm      | adapt 20us   | p50=     1.97 us | p99=   100.60 us | mean=     6.78 us | cpu/trap=    8.06 us (warden    3.86 + stub    4.20) | traps/s=   146720 | patched   0%
cpus=32 idle  mm      | adapt 10us   | p50=    11.38 us | p99=   132.92 us | mean=    36.79 us | cpu/trap=   32.30 us (warden   14.72 + stub   17.58) | traps/s=    27120 | patched   0%
cpus=32 idle  mm      | adapt 5us    | p50=    91.52 us | p99=   146.59 us | mean=    91.44 us | cpu/trap=   78.55 us (warden   36.60 + stub   41.95) | traps/s=    10915 | patched   0%
cpus=32 split tight   | spin 50us    | p50=     1.93 us | p99=     3.89 us | mean=     2.07 us | cpu/trap=    4.18 us (warden    2.09 + stub    2.08) | traps/s=   477262 | patched   0%
cpus=32 split tight   | spin 10us    | p50=     1.55 us | p99=     8.21 us | mean=     1.99 us | cpu/trap=    3.80 us (warden    1.89 + stub    1.91) | traps/s=   494028 | patched   0%
cpus=32 split tight   | spin 5us     | p50=     1.86 us | p99=   110.23 us | mean=    12.51 us | cpu/trap=   13.55 us (warden    7.07 + stub    6.48) | traps/s=    79628 | patched   0%
cpus=32 split tight   | spin 2us     | p50=     3.29 us | p99=   163.76 us | mean=    42.23 us | cpu/trap=   37.90 us (warden   22.99 + stub   14.91) | traps/s=    23635 | patched   0%
cpus=32 split tight   | futex        | p50=    72.96 us | p99=   126.96 us | mean=    73.78 us | cpu/trap=   65.24 us (warden   38.83 + stub   26.41) | traps/s=    13525 | patched   0%
cpus=32 split tight   | adapt 50us   | p50=     1.57 us | p99=     3.84 us | mean=     1.72 us | cpu/trap=    3.47 us (warden    1.73 + stub    1.74) | traps/s=   572942 | patched   0%
cpus=32 split tight   | adapt 20us   | p50=     1.56 us | p99=     7.95 us | mean=     1.95 us | cpu/trap=    3.76 us (warden    1.88 + stub    1.88) | traps/s=   506278 | patched   0%
cpus=32 split tight   | adapt 10us   | p50=    67.36 us | p99=   133.39 us | mean=    72.62 us | cpu/trap=   58.33 us (warden   28.50 + stub   29.84) | traps/s=    13748 | patched   0%
cpus=32 split tight   | adapt 5us    | p50=    72.57 us | p99=   127.71 us | mean=    75.03 us | cpu/trap=   61.53 us (warden   30.11 + stub   31.42) | traps/s=    13305 | patched   0%
cpus=32 split burst   | spin 50us    | p50=     1.59 us | p99=  2043.14 us | mean=    34.93 us | cpu/trap=   37.69 us (warden    3.04 + stub   34.65) | traps/s=    28640 | patched   0%
cpus=32 split burst   | spin 10us    | p50=     1.82 us | p99=  2060.23 us | mean=    39.02 us | cpu/trap=   40.37 us (warden    3.99 + stub   36.38) | traps/s=    25602 | patched   0%
cpus=32 split burst   | spin 5us     | p50=     1.94 us | p99=  2056.54 us | mean=    63.00 us | cpu/trap=   63.02 us (warden   15.43 + stub   47.59) | traps/s=    15858 | patched   0%
cpus=32 split burst   | spin 2us     | p50=    69.67 us | p99=  2126.68 us | mean=   104.74 us | cpu/trap=   87.51 us (warden   27.15 + stub   60.36) | traps/s=     9538 | patched   0%
cpus=32 split burst   | futex        | p50=    70.17 us | p99=  2109.73 us | mean=   111.00 us | cpu/trap=   92.91 us (warden   30.25 + stub   62.65) | traps/s=     8998 | patched   0%
cpus=32 split burst   | adapt 50us   | p50=     1.56 us | p99=  2050.63 us | mean=    36.13 us | cpu/trap=   38.41 us (warden    3.58 + stub   34.83) | traps/s=    27680 | patched   0%
cpus=32 split burst   | adapt 20us   | p50=     2.48 us | p99=  2221.96 us | mean=    80.46 us | cpu/trap=   66.30 us (warden   16.79 + stub   49.51) | traps/s=    12418 | patched   0%
cpus=32 split burst   | adapt 10us   | p50=    79.09 us | p99=  2209.62 us | mean=   123.75 us | cpu/trap=   99.00 us (warden   33.02 + stub   65.98) | traps/s=     8072 | patched   0%
cpus=32 split burst   | adapt 5us    | p50=    79.84 us | p99=  2471.68 us | mean=   133.28 us | cpu/trap=   99.30 us (warden   32.02 + stub   67.27) | traps/s=     7502 | patched   0%
cpus=32 split mm      | spin 50us    | p50=     2.32 us | p99=     8.28 us | mean=     2.67 us | cpu/trap=    5.33 us (warden    2.66 + stub    2.67) | traps/s=   369875 | patched   0%
cpus=32 split mm      | spin 10us    | p50=     2.27 us | p99=    66.53 us | mean=     3.58 us | cpu/trap=    6.12 us (warden    3.02 + stub    3.10) | traps/s=   277010 | patched   0%
cpus=32 split mm      | spin 5us     | p50=     2.31 us | p99=   108.82 us | mean=    16.83 us | cpu/trap=   15.59 us (warden    7.51 + stub    8.08) | traps/s=    59755 | patched   0%
cpus=32 split mm      | spin 2us     | p50=    75.87 us | p99=   135.35 us | mean=    76.23 us | cpu/trap=   68.67 us (warden   32.68 + stub   35.98) | traps/s=    13078 | patched   0%
cpus=32 split mm      | futex        | p50=    66.58 us | p99=   112.91 us | mean=    69.25 us | cpu/trap=   59.99 us (warden   28.00 + stub   31.99) | traps/s=    14418 | patched   0%
cpus=32 split mm      | adapt 50us   | p50=     1.96 us | p99=     5.35 us | mean=     2.15 us | cpu/trap=    4.31 us (warden    2.15 + stub    2.16) | traps/s=   459198 | patched   0%
cpus=32 split mm      | adapt 20us   | p50=     1.96 us | p99=     5.14 us | mean=     2.26 us | cpu/trap=    4.33 us (warden    2.15 + stub    2.17) | traps/s=   436922 | patched   0%
cpus=32 split mm      | adapt 10us   | p50=    65.54 us | p99=   109.66 us | mean=    68.39 us | cpu/trap=   59.79 us (warden   27.41 + stub   32.39) | traps/s=    14598 | patched   0%
cpus=32 split mm      | adapt 5us    | p50=    65.58 us | p99=   112.55 us | mean=    68.34 us | cpu/trap=   59.84 us (warden   28.02 + stub   31.82) | traps/s=    14605 | patched   0%
cpus=32 burn  tight   | spin 50us    | p50=     2.04 us | p99=   483.16 us | mean=    44.61 us | cpu/trap=   25.49 us (warden   12.32 + stub   13.17) | traps/s=    22495 | patched   0%
cpus=32 burn  tight   | spin 10us    | p50=    21.90 us | p99=   559.60 us | mean=    51.24 us | cpu/trap=   26.07 us (warden   12.79 + stub   13.28) | traps/s=    19498 | patched   0%
cpus=32 burn  tight   | spin 5us     | p50=    18.45 us | p99=    68.63 us | mean=    19.58 us | cpu/trap=   17.17 us (warden    8.36 + stub    8.81) | traps/s=    50962 | patched   0%
cpus=32 burn  tight   | spin 2us     | p50=    10.89 us | p99=   114.54 us | mean=    24.42 us | cpu/trap=   13.25 us (warden    5.72 + stub    7.53) | traps/s=    40858 | patched   0%
cpus=32 burn  tight   | futex        | p50=     7.58 us | p99=    26.14 us | mean=     8.83 us | cpu/trap=    8.55 us (warden    3.84 + stub    4.71) | traps/s=   112692 | patched   0%
cpus=32 burn  tight   | adapt 50us   | p50=     8.54 us | p99=    28.60 us | mean=    22.08 us | cpu/trap=    9.96 us (warden    4.18 + stub    5.78) | traps/s=    49722 | patched   0%
cpus=32 burn  tight   | adapt 20us   | p50=    12.21 us | p99=  2099.30 us | mean=    82.07 us | cpu/trap=   13.03 us (warden    5.77 + stub    7.26) | traps/s=    12238 | patched   0%
cpus=32 burn  tight   | adapt 10us   | p50=    11.94 us | p99=  3601.36 us | mean=   122.95 us | cpu/trap=   13.45 us (warden    6.07 + stub    7.37) | traps/s=     8500 | patched   0%
cpus=32 burn  tight   | adapt 5us    | p50=     8.24 us | p99=    27.80 us | mean=    21.68 us | cpu/trap=    9.34 us (warden    4.07 + stub    5.27) | traps/s=    46048 | patched   0%
cpus=32 burn  tight   | runsc        | p50=        - us | p99=        - us | mean=    32.53 us | cpu/trap=   18.44 us (children rusage minus a noop run)
cpus=32 pack  tight   | spin 50us    | p50=     2.24 us | p99=   655.88 us | mean=    27.71 us | cpu/trap=   11.95 us (warden    5.96 + stub    5.99) | traps/s=  2309262 | patched   0%
cpus=32 pack  tight   | spin 10us    | p50=    37.15 us | p99=   465.73 us | mean=    77.35 us | cpu/trap=   27.85 us (warden   13.54 + stub   14.32) | traps/s=   827262 | patched   0%
cpus=32 pack  tight   | spin 5us     | p50=    19.80 us | p99=   303.30 us | mean=    49.04 us | cpu/trap=   19.88 us (warden    9.57 + stub   10.31) | traps/s=  1304540 | patched   0%
cpus=32 pack  tight   | spin 2us     | p50=    21.96 us | p99=   197.76 us | mean=    38.12 us | cpu/trap=   15.11 us (warden    6.96 + stub    8.15) | traps/s=  1677572 | patched   0%
cpus=32 pack  tight   | futex        | p50=     9.73 us | p99=   188.80 us | mean=    26.07 us | cpu/trap=   10.98 us (warden    4.88 + stub    6.11) | traps/s=  2451498 | patched   0%
cpus=32 pack  tight   | adapt 50us   | p50=     9.47 us | p99=   195.59 us | mean=    27.10 us | cpu/trap=   11.31 us (warden    5.05 + stub    6.26) | traps/s=  2357808 | patched   0%
cpus=32 pack  tight   | adapt 20us   | p50=    13.06 us | p99=   246.87 us | mean=    32.53 us | cpu/trap=   11.13 us (warden    4.90 + stub    6.23) | traps/s=  1964742 | patched   0%
cpus=32 pack  tight   | adapt 10us   | p50=    12.02 us | p99=   193.17 us | mean=    30.53 us | cpu/trap=   11.24 us (warden    4.96 + stub    6.28) | traps/s=  2094860 | patched   0%
cpus=32 pack  tight   | adapt 5us    | p50=     9.39 us | p99=   279.07 us | mean=    38.13 us | cpu/trap=   10.92 us (warden    4.83 + stub    6.09) | traps/s=  1677448 | patched   0%
cpus=32 pack  tight   | runsc        | p50=        - us | p99=        - us | mean=    92.93 us | cpu/trap=   24.35 us (children rusage minus a noop run)
cpus=32 done | loadavg 32.26 43.07 57.72
```

</details>
