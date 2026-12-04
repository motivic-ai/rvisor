# `rvisor-kernel-arch`

Swath: `platform` (shared contract crate; see root `AGENTS.md`).

## Scope

Architecture-specific Linux ABI definitions and pure-Rust helpers for both `arm64` (`aarch64`) and `x86_64`:

- **Register sets, FP/vector state, CPU features, and syscalls (`src/arm64.rs`, `src/x86_64.rs`):** `Arch` trait implementations (`Arm64`, `X86_64`), general-purpose register structs, NEON/FP and XSAVE/FXSAVE state layouts, guest CPU feature masks (`guest_view` / `is_superset_of`), and Linux syscall number tables (`include/uapi/asm-generic/unistd.h` on arm64).
- **Rule H2 address-space layouts (`src/layout.rs`):** Fixed `ARM64_LAYOUT` and `X86_64_LAYOUT` defining `user_mappable`, `low_reserved`, `vdso_reserved` (including the fixed `sigreturn_trampoline_page` / `sigreturn_trampoline_addr`), and `stub_reserved`. Every platform backend enforces these exact boundaries.
- **Signal frames and trampolines (`src/arm64/`, `src/x86_64.rs`):** Builders and parsers for Linux `rt_sigframe` (`siginfo_t` + `ucontext_t` + FP/SIMD context) that validate and sanitize `pstate` / `rflags` on `rt_sigreturn`, plus the fixed signal-return trampoline machine-code bytes for handlers installed without `SA_RESTORER`.
- **ELF64 and initial stack (`src/stack.rs`):** ELF64 header/program-header parsing and validation, plus the 16-byte-aligned initial stack (`argc`, `argv`, `envp`, `auxv`, `AT_RANDOM`) builder.

This crate carries `#![forbid(unsafe_code)]` and compiles cleanly across macOS arm64, Linux arm64, and Linux x86-64.

## Test Commands

```sh
cargo xtask test rvisor-kernel-arch
cargo xtask check
```

Tests cover `tests/arch_contracts.rs`, `tests/acceptance_a1.rs` (arm64), and `tests/acceptance_x86_64.rs` (x86-64).

## Known Hazards

- **arm64 has no x86 legacy syscalls:** Do not assume `arch_prctl`, `dup2`, `open`, `pipe`, or `fork` on arm64; arm64 uses `TPIDR_EL0`, `dup3`, `openat`, `pipe2`, and `clone`.
- **16-byte stack and `sigcontext` alignment:** Both arm64 and x86-64 require 16-byte ABI stack alignment; Linux arm64 also requires `mcontext`/`__reserved` (`fpsimd_context`) to be 16-byte aligned, and x86-64 signal delivery must skip the 128-byte SysV red zone below `rsp`.
- **`fpsimd_context` magic and terminator (arm64):** An arm64 signal frame's `__reserved` area is a sequence of `_aarch64_ctx` records (`FPSIMD_MAGIC = 0x46508001`, size 528) terminated by a zero `(0, 0)` record; omitting either breaks `rt_sigreturn` parsers and debuggers.
- **`PSTATE` / `RFLAGS` validation on `rt_sigreturn`:** Guest code controls its stack and can edit saved flags before calling `rt_sigreturn`; failing to reject or strip privileged/system bits (non-EL0t mode, DAIF, or RES0 bits on arm64; system flags on x86-64) allows privilege or state corruption.
- **Fixed trampoline address (Rule H2):** Signal frames record the return address (`x30` on arm64, return slot on x86-64), so the trampoline must sit at the layout's fixed `sigreturn_trampoline_addr` on every platform and across restores, clones, moves, and upgrades.
