#![forbid(unsafe_code)]

//! Acceptance tests for Package R6 (sys half: arm64 signal delivery,
//! `rt_sigreturn`, trampoline fallback, and syscall restart in `rvisor-kernel-sys`).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R6"]
fn r6_deliver_handler_with_sa_restorer_and_sigreturn_restores_fp() {
    // Required behaviour:
    // Deliver SIGTERM to a task whose handler was installed WITH SA_RESTORER.
    // Assert x0 == SIGTERM, x1 == siginfo guest addr, x2 == ucontext guest addr,
    // x30 == sa_restorer, sp is 16-byte aligned, pc == handler, and non-zero
    // FpState is saved into the guest frame (marked dirty through R5). Then
    // invoke rt_sigreturn and assert exact restoration of pre-signal general
    // registers, x0, pc, sp, FpState, and blocked signal mask.
    unimplemented!("R6 (sys): implement arm64 signal delivery with SA_RESTORER and rt_sigreturn");
}

#[test]
#[ignore = "acceptance: G1 R6"]
fn r6_deliver_handler_without_sa_restorer_uses_rule_h2_trampoline() {
    // Required behaviour (Linux arm64):
    // Load and run the `spinloop-raw-sigaction` fixture (from RVISOR_FIXTURES_DIR,
    // which installs its SIGTERM handler via raw rt_sigaction with sa_flags=0 and
    // sa_restorer=0). Deliver SIGTERM and assert:
    // (1) x30 is set to ARM64_LAYOUT.sigreturn_trampoline_addr,
    // (2) returning from the handler executes the mapped trampoline page
    //     (`mov x8, #139; svc #0`),
    // (3) rt_sigreturn restores the spinloop context and the guest exits 0.
    unimplemented!("R6 (sys): verify raw rt_sigaction without SA_RESTORER returns via trampoline");
}

#[test]
#[ignore = "acceptance: G1 R6"]
fn r6_syscall_restart_preserves_args_saved_mask_and_reuses_for_stop() {
    // Required behaviour:
    // Interrupt a blocking syscall once via a caught SA_RESTART signal and once
    // via a stop-the-world request. Verify restart rewinds pc by 4, restores
    // orig_x0, does NOT re-read guest memory arguments, restores any temporarily
    // replaced signal mask (as in rt_sigsuspend), preserves absolute deadlines,
    // and marks the restart so a guest seccomp filter would not re-evaluate it.
    unimplemented!("R6 (sys): implement syscall restart shared by signals and stop-the-world");
}
