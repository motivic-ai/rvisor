#![forbid(unsafe_code)]

//! Acceptance tests for Package R7c (`rt_sigaction`, `rt_sigprocmask`,
//! `rt_sigreturn` in `rvisor-kernel-sys/src/sys/`).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R7c"]
fn r7c_rt_sigaction_installs_queries_validates_sigsetsize_and_rejects_kill_stop() {
    // Required behaviour:
    // Dispatch SYS_RT_SIGACTION (134): install handlers both with and without
    // SA_RESTORER via guest memory copy, read back oldact accurately, return
    // -EINVAL when sigsetsize != 8, and reject SIGKILL and SIGSTOP with -EINVAL.
    unimplemented!("R7c: implement src/sys/rt_sigaction.rs");
}

#[test]
#[ignore = "acceptance: G1 R7c"]
fn r7c_rt_sigprocmask_blocks_unblocks_sets_and_strips_kill_stop() {
    // Required behaviour:
    // Dispatch SYS_RT_SIGPROCMASK (135): verify SIG_BLOCK, SIG_UNBLOCK, and
    // SIG_SETMASK update the task's mask and write oldset into guest memory,
    // silently strip SIGKILL and SIGSTOP, reject sigsetsize != 8 with -EINVAL,
    // and expose pending signals upon unmasking.
    unimplemented!("R7c: implement src/sys/rt_sigprocmask.rs");
}

#[test]
#[ignore = "acceptance: G1 R7c"]
fn r7c_rt_sigreturn_restores_context_without_clobbering_x0() {
    // Required behaviour:
    // Dispatch SYS_RT_SIGRETURN (139) after signal frame delivery: verify full
    // register, FP state, and signal mask restoration, and verify the restored
    // guest x0 is NOT overwritten by a synthetic syscall return value of 0.
    unimplemented!("R7c: implement src/sys/rt_sigreturn.rs");
}
