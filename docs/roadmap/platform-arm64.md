# `platform-arm64` Handover Roadmap

Swath scope: arm64 (`aarch64`) side of `rvisor-kernel-arch` (shared contract) and `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, arm64 vDSO, future arm64 `KvmPlatform`), plus arm64 benchmarks and Gate G1 / warden integration seams.

Host where arm64 verification ran: Apple M3 Pro (arm64, 11 cores, 18 GiB, macOS `25.1.0`, `rustc 1.100.0`) running Linux inside Docker Desktop `rvisor-dev:arm64` (`Linux 6.12.54-linuxkit #1 SMP aarch64`, 11 vCPUs, 7.7 GiB RAM, 4 KiB pages, `CNTFRQ_EL0 = 24 MHz`, `transparent_hugepage/enabled = [always]`, default Docker seccomp profile, no `/dev/kvm`, no `CONFIG_USERFAULTFD`, no `runsc`).

---

## State on `main`

- **A1 (`rvisor-kernel-arch`, arm64) — PR #39 (`3821a73`), Issue #20 adapted in PR #46:** Arm64 `Regs`/`FpState`/`CpuFeatures`, 4,688-byte `rt_sigframe` build/parse (`fpsimd_context`, `pstate::FORBIDDEN_MASK = 0xFFFF_FFFF_0CFF_E3FF`, `si_code > 0` `fault_address`), `mov x8, #139; svc #0` trampoline, ELF64 parser + 16B-aligned stack builder.
  - Check: `cargo test -p rvisor-kernel-arch --test acceptance_a1` -> arm64 A1 acceptance suite passes (20/20 verified at PR #39 on macOS + Linux 6.12 arm64 Docker; post-#46 exact test count not re-run locally, verified green on `CI/Linux (arm64)`).
- **R3 (`rvisor-kernel-platform`: `LinuxHost`, `PortableHost`, `BackingRegistry`, arm64 `PtracePlatform`) — PR #40 (`6493af3`), Issue #20 adapted in PR #46, `PAGEMAP_SCAN` in PR #52, `MADV_NOHUGEPAGE` fix in PR #208 (`d38b67b`):** Zero-external-dep raw `svc #0` Linux `Host`, `BackingRegistry` fd pinning, `PAGEMAP_SCAN` + batched `pread64` fallback, `MADV_NOHUGEPAGE` on `alloc_region`/`map_readonly_private` (fixes 512x dirty-page inflation under `THP=always`), and arm64 `PTRACE_SYSEMU` backend with `x7` recovery + unconditional `NT_ARM_SYSTEM_CALL = -1`.
  - Check (Linux 6.12 arm64 Docker): `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 180 cargo test -p rvisor-kernel-platform`
  - Expected: `32 passed, 0 failed, 2 ignored` (`lib`: 4/4 incl. `dirty_pages_pread64_fallback_matches_live_pagemap_scan_byte_for_byte`, `acceptance_r3`: 6/6, `r3_edge_cases`: 11/11 + 1 bench ign, `acceptance_k5_vdso`: 9/9 + 1 bench ign, `acceptance_k5_vdso_x86_64`: 2/2).
- **K5 (`rvisor-kernel-platform`: arm64 ELF64 vDSO + seqlock `vvar`) — PR #82 (`b586417`):** Rule H2 layout inside `ARM64_LAYOUT.vdso_reserved` (Page 0 trampoline, Page 1 unmapped guard, Page 2 `ARM64_VVAR_PAGE`, Page 3 `ARM64_VDSO_PAGE`), 64B `VvarData` + `VvarUpdater` (`from_restored_raw`, `freeze_for_snapshot`, `set_fallback_required`), 4 KiB `linux-vdso.so.1` (`__kernel_rt_sigreturn`, `__kernel_clock_gettime`, `__kernel_clock_getres`, `__kernel_gettimeofday`).
  - Check (tests): `cargo xtask linux-test rvisor-kernel-platform acceptance_k5_vdso` -> `9 passed, 0 failed` (1 bench ignored; 10/10 with `--include-ignored`).
  - Check (bench, `--release`): `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 120 cargo test --release -p rvisor-kernel-platform --test acceptance_k5_vdso bench_k5_arm64_vdso_vs_ptrace_vs_native -- --ignored --nocapture` -> guest vDSO `22.53-22.60 ns/call` (0 traps) vs native kernel vDSO `18.96-18.98 ns/call` vs `PtracePlatform` `svc #0` `111.30-111.91 us/call` (`~4,940x-4,953x`, recorded in `crates/rvisor-kernel-platform/BENCHMARKS_VDSO.md`).
- **Arm64 `dirty_pages` benchmark (`benches/dirty_pages.rs`):** Works on arm64 Linux after PR #208.
  - Check: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 120 cargo bench -p rvisor-kernel-platform --bench dirty_pages` -> single run at `65bec7c`: `64 MiB PrivateAnon 0%_clean` `PAGEMAP_SCAN` `0.6 us` vs `pread64` `60.0 us` (`102.29x`); `64 MiB SharedMemfd 0%_clean` `1.0 us` vs `57.2 us` (`58.17x`); `UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)`. (5-run spread not yet recorded in `BENCHMARKS.md`.)
- **Gate G1 end-to-end on arm64 `PtracePlatform`:** Verified passing on `main` (`b485e69`) in `rvisor-dev:arm64` after rebuilding fixtures (`cargo xtask fixtures --arch arm64`):
  - `cargo test -p rvisor-kernel-sys` -> `40 passed, 0 failed` (incl. live `r6_deliver_handler_without_sa_restorer_uses_rule_h2_trampoline` in `0.09s`).
  - `cargo test -p rvisor-warden` -> `17 passed, 0 failed` (`acceptance_r8` 2/2 in `0.45s`, `warden_cli_and_control` 9/9 in `0.56s`, unit 6/6).
  - `cargo test -p rvisor-conformance --test acceptance_i1` -> `2 passed, 0 failed` (`i1_gate_g1_spinloop_end_to_end`, `i1_gate_g1_raw_sigaction_trampoline_end_to_end`).
- **Swath handbook (`docs/swaths/platform-arm64.md`) — PR #65 (`362dfbb`):** Merged on `main`, covers A1 + R3; stale for K5, PR #208, and K3.
