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
        let ctx = sample_ctx(JobId::new(1, 2), bad_pid, JobRuntime::Warden);
        let err = hook
            .after_spawn(&ctx)
            .expect_err("invalid pid must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidInput, "pid={bad_pid}");
    }
    assert_eq!(hook.tracked_count(), 0);
}

#[test]
fn volume_allowlist_staging_dedups_sorts_and_clears_on_invalid_pid() {
    let hook = PagerLifecycleHook::new("/nonexistent/rvisor-pager-admin.sock");
    let job_id = JobId::new(1, 3);

    hook.set_job_volume_allowlist(job_id, vec![42, 7, 42, 1, 7]);
    assert_eq!(hook.staged_volume_allowlist_len(job_id), 3);

    // Invalid pid must clear staged volume allowlist as well as bucket grants.
    let bad_ctx = sample_ctx(job_id, 0, JobRuntime::Warden);
    let err = hook
        .after_spawn(&bad_ctx)
        .expect_err("pid 0 must fail closed");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert_eq!(hook.staged_volume_allowlist_len(job_id), 0);

    // Empty allowlist clears staged entry.
    hook.set_job_volume_allowlist(job_id, vec![9, 10]);
    assert_eq!(hook.staged_volume_allowlist_len(job_id), 2);
    hook.set_job_volume_allowlist(job_id, Vec::new());
    assert_eq!(hook.staged_volume_allowlist_len(job_id), 0);

    // Explicit clear_job_volume_allowlist clears staged entry.
    hook.set_job_volume_allowlist(job_id, vec![99]);
    hook.clear_job_volume_allowlist(job_id);
    assert_eq!(hook.staged_volume_allowlist_len(job_id), 0);
}

#[test]
fn resync_and_probe_handle_missing_socket_cleanly() {
    let hook = PagerLifecycleHook::new("/nonexistent/rvisor-pager-admin-missing.sock");
    assert!(
        hook.resync_after_restart().is_err(),
        "resync_after_restart must fail when admin socket is unreachable"
    );
    assert_eq!(
        hook.check_and_resync_if_restarted()
            .expect("missing admin socket should return Ok(None)"),
        None
    );
}
