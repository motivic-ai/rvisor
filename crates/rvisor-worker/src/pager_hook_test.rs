use super::*;
use rvisor_protocol::Attempt;

fn sample_ctx(job_id: JobId, pid: u32, runtime: JobRuntime) -> JobSpawnContext {
    JobSpawnContext {
        job_id,
        tenant_id: 42,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        pid,
        uid: 1000,
        cpu_millis: 500,
        memory_mib: 128,
        runtime,
        is_prestarted_pool: false,
    }
}

#[test]
fn bare_runtime_is_skipped_without_contacting_pager() {
    let hook = PagerLifecycleHook::new("/nonexistent/rvisor-pager-admin.sock");
    let ctx = sample_ctx(JobId::new(1, 1), 1234, JobRuntime::Bare);
    hook.after_spawn(&ctx)
        .expect("Bare runtime must skip pager registration");
    assert_eq!(hook.tracked_count(), 0);
    // Teardown for a skipped bare job is also a safe no-op.
    hook.on_exit_committed(ctx.job_id, ctx.attempt.0, ctx.epoch);
    assert_eq!(hook.tracked_count(), 0);
}

#[test]
fn invalid_pids_are_rejected_with_invalid_input() {
    let hook = PagerLifecycleHook::new("/nonexistent/rvisor-pager-admin.sock");
    for bad_pid in [0u32, (i32::MAX as u32) + 1, u32::MAX] {
        let ctx = sample_ctx(JobId::new(1, 2), bad_pid, JobRuntime::Rvisor);
        let err = hook
            .after_spawn(&ctx)
            .expect_err("invalid pid must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "pid={bad_pid}");
    }
    assert_eq!(hook.tracked_count(), 0);
}
