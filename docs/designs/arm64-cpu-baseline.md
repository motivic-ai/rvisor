# arm64 guest CPU: what a guest is shown, and what the platform carries

**Status:** on `main`: the hwcap bits and `CpuFeatures::guest_view` (#454), the host probe, `guest_pac_keys_disabled()` and pointer-authentication keys off in every stub (#453). Waiting on the kernel swath (#457): setting `AT_HWCAP`/`AT_HWCAP2` from the guest view at boot and on `execve`, `/proc/cpuinfo`, and the snapshot record and restore check; until then a guest still sees `AT_HWCAP = 0`.
**Measurements:** `crates/rvisor-kernel-platform/BENCHMARKS.md`, "Arm64 guest CPU features" (Apple M3 Pro, Docker) and "Native arm64 (Neoverse-V1, SVE at 256 bits)" (issue 474).
**Tests:** `crates/rvisor-kernel-platform/tests/arm64_cpu_state.rs`.

## What an arm64 guest sees on `main` (run under `rvisor-warden --run`, Apple M3 Pro, Linux 6.12 in Docker)

| | value | from |
|---|---|---|
| `AT_HWCAP`, `AT_HWCAP2` | 0, 0 | `ElfLoadSpec::new` defaults; the warden and `execve` never set them |
| `AT_PLATFORM` | `aarch64` | `build_initial_stack` |
| `/proc/cpuinfo` | not mounted by the warden; `ProcFs` would print a fixed `Features: fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics`, Neoverse-N1 MIDR | `rvisor-kernel-fs/src/procfs.rs` |
| `mrs` of `MIDR_EL1`, `ID_AA64*_EL1` | the host's (the host kernel emulates the read; nothing reaches the warden) | |
| `DCZID_EL0`, `CTR_EL0` | the host's (read directly at EL0) | |
| pointer authentication | live, with the stub process's keys | |

Static glibc 2.36 and static musl start and run with `AT_HWCAP = 0`. glibc then reads no MIDR (it needs `HWCAP_CPUID`), uses no SVE, BTI or MTE, and picks its generic ASIMD string routines; it reads `DCZID_EL0` unconditionally and caches the `dc zva` block size for `memset`. libgcc's outline atomics (on by default in GCC for aarch64, so in most C and C++ binaries) fall back to LL/SC loops. OpenSSL, Go, Rust's `std_detect` and zlib-style CRC code pick crypto and CRC routines from `AT_HWCAP`, so they all take their slow paths. Go and Rust read MIDR only with `HWCAP_CPUID`. (The glibc, libgcc and OpenSSL behaviour is from their sources, except the libgcc fallback and glibc starting, which the `cpu_features` bench shows.)

## Where a guest thread's state goes on arm64

`systrap` = `SeccompTrapPlatform`, `ptrace` = `PtracePlatform`. "Host" means the host kernel keeps the state only because the guest stays in one host thread.

| event | GPRs, `pc`, `pstate`, `TPIDR_EL0` | FPSIMD (V0-V31, FPSR, FPCR) | SVE beyond FPSIMD (Z above 128 bits, P0-P15, FFR) | pointer-auth keys |
|---|---|---|---|---|
| syscall trap | carried in `Regs` | systrap: stays live in the stub thread; ptrace: read and rewritten | discarded by the host at the syscall, as Linux's ABI allows | off in every stub (before #453: the stub process's keys) |
| fault, kick, no FP reload | carried | systrap: stays live; ptrace: rewritten from the platform's copy on every resume | systrap: the host keeps it (the host signal frame's `sve_context`); ptrace: lost on every resume, since writing `NT_PRFPREG` makes Linux zero-pad Z, P and FFR (seen on CI's runner at 128 bits and on Neoverse V1 at 256) | off |
| guest signal delivery and `rt_sigreturn` | in the guest frame | 528-byte `fpsimd_context` | lost: the frame has no `sve_context`, and `set_fp_state` loads FPSIMD only, zeroing the rest | off (as above) |
| stop-the-world park, or any other `set_fp_state` | carried | reloaded | lost | off |
| vCPU moved to another systrap stub thread | carried | `CMD_GET_FP` / `CMD_SET_FP` | lost | off (before #453 the stubs, cloned and never exec'd from the warden, shared its keys, so this case was already safe) |
| `fork` / `clone` into a new address space | copied by `rvisor-kernel-task` | copied | lost (after a syscall, so as on Linux) | off (before: shared, as on Linux) |
| `execve` | fresh (`TPIDR_EL0` = 0) | default | none | off (Linux would give new keys; nothing depends on that) |
| snapshot, restore | in the manifest | in the manifest | not captured | off, so signatures are plain pointers; **before #453 lost**: a restored warden has new keys, so every return address a guest signed before the snapshot failed to authenticate |
| restore on another host | as above | as above | as above | as above, and the guest keeps using the old host's `DCZID_EL0` / `CTR_EL0` geometry and whatever features it was told about |

`TPIDR2_EL0`, ZA and ZT0 exist only with SME, which no target host has; nothing carries them. MTE tags and the tag-check mode are not carried; guest `PROT_MTE` and `PROT_BTI` are refused (`prot_from_abi`), and `prctl(PR_SET_TAGGED_ADDR_CTRL / PR_PAC_* / PR_SVE_*)` return `EINVAL`, as on a kernel without those features.

Pointer authentication is the one loss an auxv-obeying stock guest hits: `paciasp` / `autiasp` are hint-space instructions that run whatever `AT_HWCAP` says, and stock distributions use them (Ubuntu 24.04's `/usr/bin/bash` has 2290 `paciasp`, its `libc.so.6` 10, by `objdump -d`). SVE is lost only for a guest that runs SVE without being told it may.

## Policy

1. **Bits shown** (`rvisor_kernel_arch::arm64::hwcap::GUEST`, `hwcap2::GUEST`, applied by `CpuFeatures::guest_view`): instructions whose only state is the general registers, NZCV/`PSTATE` and FPSIMD, all of which every backend, the signal frame and the snapshot carry. That is the crypto (AES, PMULL, SHA1/2/3/512, SM3/4), CRC32, LSE atomics, RCpc, half-precision, dot product, `FRINT`, `BF16`, `I8MM` and similar bits; the same set gVisor gives (`pkg/cpuid/cpuid_arm64.go`). The bench shows what they buy a stock guest: CRC32C 24x, SHA-256 13x, uncontended atomics 2x on the M3 Pro; 56x, 7.9x and 1.08x on Neoverse V1.
2. **Not shown:** `SVE`, `SVE2` and every SVE/SME bit (state not carried, vector length differs between hosts: 256-bit Neoverse V1, 128-bit N2/V2); `PACA`/`PACG` (keys); `BTI` (guest `PROT_BTI` refused; showing it would make glibc's loader try); `MTE`; `CPUID` (the ID registers a guest would read are the host's, not the baseline); `SSBS`, `SB`, `MOPS`, `RNG` (no target host needs them; revisit when one does).
3. **Pointer authentication off in guests.** Every stub (systrap thread 0 before it clones the vCPU thread; the ptrace stub leader before it clones exec threads) calls `prctl(PR_PAC_SET_ENABLED_KEYS, APIA|APIB|APDA|APDB, 0)`. On a PAC host whose kernel predates 5.13 the call fails and the keys stay on; `guest_pac_keys_disabled()` says so, and the warden should then refuse to take or restore snapshots rather than produce ones that break. PAC instructions then pass pointers through unchanged, so a guest's saved return addresses are valid in any process on any host. gVisor does the same through `NT_ARM_PAC_ENABLED_KEYS`. The cost is the guest's own return-address protection, and about one 41.7 ns counter tick per trap on the M3 Pro in Docker. On native Neoverse-V1, a clean 5-round interleaved A/B from a single commit (`0367bd8a` keys on vs `3df49926` keys off, issue #537, `BENCHMARKS.md`) showed overlapping min–max ranges on every row (syscall p50 2.42 [2.39–2.52] vs 2.47 [2.45–2.56] µs, paired median Δ +0.06 µs; 4 KiB page-fault round trip 5.65 [5.46–5.72] vs 5.60 [5.54–5.77] µs; 4 KiB `map`/`protect`/`unmap` all overlapping), settling that disabling guest PAC keys in every stub costs nothing outside run-to-run spread and **no per-thread variant is needed**. The alternative, recording the keys in the snapshot and writing them into each restored stub with `PTRACE_SETREGSET(NT_ARM_PACA_KEYS)`, needs ptrace on systrap stubs, `CONFIG_CHECKPOINT_RESTORE`, and key material in snapshots; not taken. The generic key (`pacga`) cannot be disabled, which is why `PACG` stays hidden.
4. **SVE is not offered and not saved.** A guest obeying its auxv never runs SVE, so nothing is lost for it. Building SVE support means a VL-sized `FpState`, `sve_context` (and `extra_context` beyond 4 KiB) in the signal frame, `NT_ARM_SVE` on ptrace, SVE records in the systrap stub's frame handling, the vector length in the snapshot and pinned per shape class with `PR_SVE_SET_VL`, and a snapshot format change. What hiding SVE costs a stock guest, measured on Neoverse V1 with Ubuntu 24.04's glibc: 64 KiB `memcpy` at 0.014 ns/B natively (auxv shows SVE) against 0.016 ns/B under the warden (it does not), in every run, a gap of 1 to 3 ps/B at the bench's resolution. Whether glibc picked an SVE routine natively was not checked, the native auxv also shows `CPUID` and PAC, and part of the gap may be the guest's memory backing. A guest that runs SVE anyway keeps it on `SeccompTrapPlatform` until the next FP reload and loses it at every resume on `PtracePlatform` (`arm64_sve_state_survives_a_fault_and_is_dropped_by_an_fp_reload`).
5. **Baseline and fingerprint.** `CpuFeatures::guest_view()` is both what the guest is shown and what its snapshot needs: the shown bits, and `DCZID_EL0` / `CTR_EL0` exactly (glibc caches the `dc zva` size, libgcc caches the cache-line sizes; a host with a different block size would make `memset` zero past its buffer). ID registers stay 0, i.e. unconstrained. A restore is allowed when `host_cpu_features().is_superset_of(&recorded)`; the restored kernel keeps showing the recorded bits (also across `execve`), not the new host's. A worker's CPU fingerprint for scheduling should hash `guest_view()`, not the host's `/proc/cpuinfo` flags, so hosts that differ only in hidden features (SVE, PAC, BTI) match.

What this does not cover: a guest that ignores its auxv (reads ID registers with `mrs`, or is built for `-march=armv8.x` beyond the baseline) runs correctly only on hosts that have what it uses; only a KVM backend could hide features from it.

## Who does what

- `rvisor-kernel-arch` (`[contract]`): `hwcap`, `hwcap2`, `CpuFeatures::guest_view`.
- `rvisor-kernel-platform` (`[platform]`): `host_cpu_features()`, keys off in both stubs, the tests and the bench.
- `rvisor-kernel-sys`, `rvisor-warden`, `rvisor-kernel-fs`, `rvisor-warden-snapshot` (kernel swath): set `AT_HWCAP`/`AT_HWCAP2` from `guest_view()` at boot and on `execve`, print `/proc/cpuinfo` `Features` from the same bits, record `guest_view()` in the snapshot and check it on restore.
- `rvisor-worker` (control swath): fingerprint from `guest_view()`.
