# `rvisor-kernel-arch`

Architecture definitions for Linux `aarch64` (`arm64`) and `x86_64` guests, shared across the kernel and platform tiers: register and FP/XSAVE layouts, Linux syscall number tables, Rule H2 fixed `AddressSpaceLayout`, Linux `rt_sigframe` builders/parsers, signal-return trampoline bytes, and ELF64/auxv initial-stack builders.

## Crate Layout

- `src/layout.rs` — Rule H2 `AddressSpaceLayout` invariants shared across platforms, restores, clones, moves, and live upgrades.
- `src/stack.rs` — ELF64 header/program-header validation and 16-byte aligned initial stack (`argc`, `argv`, `envp`, `auxv`, `AT_RANDOM`) builder.
- `src/arm64.rs`, `src/arm64/{signal,syscall,trampoline}.rs` — `aarch64` registers, `CpuFeatures` (`guest_view` / `is_superset_of`), `rt_sigframe`, Linux generic syscall table (`include/uapi/asm-generic/unistd.h`), and `mov x8, #139; svc #0` trampoline.
- `src/x86_64.rs` — `x86_64` registers, XSAVE/FP layouts, `CpuFeatures`, `rt_sigframe`, syscall table, and `rt_sigreturn` trampoline.

This crate carries `#![forbid(unsafe_code)]` and compiles cleanly on macOS arm64, Linux arm64, and Linux x86-64.

## Verification

```sh
cargo test -p rvisor-kernel-arch
cargo xtask check
```

## Known Hazards

- **arm64 has no x86 legacy syscalls:** Do not add or assume `arch_prctl`, `dup2`, `open`, `pipe`, or `fork`; arm64 uses `TPIDR_EL0`, `dup3`, `openat`, `pipe2`, and `clone`.
- **16-byte stack and `sigcontext` alignment:** Linux arm64 requires `sp` and `mcontext`/`__reserved` (`fpsimd_context`) to be 16-byte aligned; misaligned frames break glibc and musl signal handlers.
- **`fpsimd_context` magic and terminator:** An arm64 signal frame's `__reserved` area is a sequence of `_aarch64_ctx` records (`FPSIMD_MAGIC = 0x46508001`, size 528) terminated by a zero `(0, 0)` record; omitting either breaks `rt_sigreturn` parsers and debuggers.
- **`PSTATE` validation on `rt_sigreturn`:** Guest code controls its stack and can edit `ucontext.uc_mcontext.pstate` before calling `rt_sigreturn`; failing to reject or strip non-EL0t mode bits, DAIF interrupt mask bits, or RES0 bits allows privilege or state corruption.
- **Fixed trampoline address (Rule H2):** Signal frames record the return address (`x30` on arm64, return address on stack on x86-64), so the trampoline must sit at `sigreturn_trampoline_page` on every platform and across restores/upgrades.
