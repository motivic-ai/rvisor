#![forbid(unsafe_code)]

//! Per-job pager registration and teardown lifecycle hook (`PagerLifecycleHook`, issue #469).
//!
//! Registers each [`JobRuntime::Rvisor`] sandbox with `rvisor-worker-pager` over its
//! worker-only `--admin-socket` strictly after the warden process exists (with exact
//! kernel-authenticated `SO_PEERCRED` `(uid, pid)`) and before `StartColdBoot` /
//! `StartFromManifest` is sent, and unregisters it idempotently on `on_exit_committed`
//! so blob pins and per-job cache charges are released.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rvisor_protocol::{JobId, JobRuntime, PlacementEpoch};
use rvisor_worker_pager::{PagerAdminClient, PagerError, SandboxRegistration};

use crate::hooks::{JobLifecycleHook, JobSpawnContext};

struct PagerHookState {
    client: Option<PagerAdminClient>,
    registered: HashMap<JobId, (u32, PlacementEpoch)>,
}

/// [`JobLifecycleHook`] that registers and unregisters `JobRuntime::Rvisor` sandboxes
/// with `rvisor-worker-pager` over its `--admin-socket`.
///
/// - **Before guest start (`after_spawn`):** validates `ctx.pid`, sends a
///   [`SandboxRegistration`] carrying `(job_id, tenant_id, epoch)` and `SO_PEERCRED`
///   expectations `(Some(ctx.uid), Some(pid))`, and fails closed if the pager is
///   unreachable or rejects the registration.
/// - **Bare jobs:** [`JobRuntime::Bare`] jobs are skipped immediately without contacting
///   the pager.
/// - **Teardown (`on_exit_committed`):** tracks the active `(attempt, epoch)` per
///   `JobId` so delayed or duplicate teardowns for older placements never unregister a
///   newer live placement of the same `JobId`, and unregisters best-effort on teardown.
pub struct PagerLifecycleHook {
    admin_sock: PathBuf,
    state: Mutex<PagerHookState>,
}

impl fmt::Debug for PagerLifecycleHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("PagerLifecycleHook")
            .field("admin_sock", &self.admin_sock)
            .field("connected", &guard.client.is_some())
            .field("tracked_jobs", &guard.registered.len())
            .finish()
    }
}

impl PagerLifecycleHook {
    /// Construct a new [`PagerLifecycleHook`] targeting the pager admin Unix socket at
    /// `admin_sock`.
    pub fn new(admin_sock: impl Into<PathBuf>) -> Self {
        Self {
            admin_sock: admin_sock.into(),
            state: Mutex::new(PagerHookState {
                client: None,
                registered: HashMap::new(),
            }),
        }
    }

    /// Path to the pager admin Unix socket.
    pub fn admin_sock(&self) -> &Path {
        &self.admin_sock
    }

    /// Number of currently tracked live pager registrations.
    pub fn tracked_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .registered
            .len()
    }

    /// Execute `op` against the cached [`PagerAdminClient`], reconnecting once on
    /// transport/EOF errors so a pager restart never wedges a stale socket.
    fn with_client<F>(&self, state: &mut PagerHookState, mut op: F) -> Result<(), PagerError>
    where
        F: FnMut(&mut PagerAdminClient) -> Result<(), PagerError>,
    {
        if let Some(client) = state.client.as_mut() {
            match op(client) {
                Ok(()) => return Ok(()),
                Err(PagerError::Io(_)) | Err(PagerError::Protocol(_)) => {
                    state.client = None;
                }
                Err(err) => return Err(err),
            }
        }

        let mut client = PagerAdminClient::connect(&self.admin_sock)?;
        match op(&mut client) {
            Ok(()) => {
                state.client = Some(client);
                Ok(())
            }
            Err(err @ (PagerError::Io(_) | PagerError::Protocol(_))) => Err(err),
            Err(err) => {
                state.client = Some(client);
                Err(err)
            }
        }
    }
}

impl JobLifecycleHook for PagerLifecycleHook {
    fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
        if ctx.runtime == JobRuntime::Bare {
            return Ok(());
        }

        if ctx.pid == 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("invalid warden pid 0 for job {:?}", ctx.job_id),
            ));
        }
        let pid = i32::try_from(ctx.pid).map_err(|_| {
            io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "warden pid {} exceeds i32::MAX for job {:?}",
                    ctx.pid, ctx.job_id
                ),
            )
        })?;

        let reg = SandboxRegistration::new(ctx.job_id, ctx.tenant_id, ctx.epoch)
            .with_expected_peer_cred(Some(ctx.uid), Some(pid));

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.with_client(&mut state, |client| client.register(&reg))
            .map_err(|err| {
                io::Error::other(format!(
                    "pager register failed for {:?} (pid={}, uid={}): {err}",
                    ctx.job_id, pid, ctx.uid
                ))
            })?;
        state
            .registered
            .insert(ctx.job_id, (ctx.attempt.0, ctx.epoch));
        Ok(())
    }

    fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.registered.get(&job_id) != Some(&(attempt, epoch)) {
            return;
        }
        state.registered.remove(&job_id);
        if let Err(err) = self.with_client(&mut state, |client| client.unregister_sandbox(job_id)) {
            eprintln!(
                "rvisor-worker: pager unregister failed for {job_id:?} \
                 (attempt={attempt}, epoch={}): {err}",
                epoch.0
            );
        }
    }
}

#[cfg(test)]
mod tests {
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
}
