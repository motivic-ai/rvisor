# `rvisor-kernel-arch` — Package A1

## Goal

Complete the arm64 (`aarch64`) Linux architecture implementation in `rvisor-kernel-arch`, building on the step-0 register, FP state, syscall-number, and Rule H2 layout contracts:

- **Signal frames:** Build and parse Linux arm64 `rt_sigframe` (`siginfo_t` + `ucontext_t` + `sigcontext` + `fpsimd_context` + end-marker record) preserving general registers, `sp`, `pc`, `pstate`, `tpidr_el0`, signal mask, altstack, and full NEON/FP state (`FpState`). Validate/sanitize `pstate` on `sigreturn` so userspace cannot forge privileged modes or interrupt masks.
- **Signal-return trampoline bytes:** Provide the arm64 machine-code bytes (`mov x8, #139; svc #0`) mapped into the fixed Rule H2 trampoline page (`ARM64_LAYOUT.sigreturn_trampoline_page`) for handlers installed without `SA_RESTORER`.
- **ELF64 and auxv helpers:** Provide arm64 ELF64 header/program-header validation constants and auxiliary vector (`auxv`) initial-stack builder helpers (16-byte aligned stack layout with `argc`, `argv`, `envp`, `auxv`, and `AT_RANDOM` bytes).

Keep the crate `#![forbid(unsafe_code)]`, architecture-agnostic to compile on macOS arm64, Linux arm64, and Linux x86-64, and shaped so an `x86_64` module can later implement `Arch` cleanly.

## Needs Merged First

- Step 0 only (ready in Wave 1).

## Acceptance Command

```sh
cargo xtask test rvisor-kernel-arch acceptance_a1
```

Fill in every test body in `tests/acceptance_a1.rs` against your API, do not drop or weaken any required behaviour, remove `#[ignore]` once passing, and run `cargo xtask check`.

## Known Hazards

- **arm64 has no x86 legacy syscalls:** Do not add or assume `arch_prctl`, `dup2`, `open`, `pipe`, or `fork`; arm64 uses `TPIDR_EL0`, `dup3`, `openat`, `pipe2`, and `clone`.
- **16-byte stack and `sigcontext` alignment:** Linux arm64 requires `sp` and `mcontext`/`__reserved` (`fpsimd_context`) to be 16-byte aligned; misaligned frames break glibc and musl signal handlers.
- **`fpsimd_context` magic and terminator:** An arm64 signal frame's `__reserved` area is a sequence of `_aarch64_ctx` records (`FPSIMD_MAGIC = 0x46508001`, size 528) terminated by a zero `(0, 0)` record; omitting either breaks `rt_sigreturn` parsers and debuggers.
- **`PSTATE` validation on `rt_sigreturn`:** Guest code controls its stack and can edit `ucontext.uc_mcontext.pstate` before calling `rt_sigreturn`; failing to reject or strip non-EL0t mode bits, DAIF interrupt mask bits, or RES0 bits allows privilege or state corruption.
- **Fixed trampoline address (Rule H2):** Signal frames record the return address (`x30`), so the trampoline must sit at `ARM64_LAYOUT.sigreturn_trampoline_addr` on every platform and across restores/upgrades.
