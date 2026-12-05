#![forbid(unsafe_code)]

//! Per-job pager registration and teardown lifecycle hook (`PagerLifecycleHook`, issue #469).
//!
//! Registers each [`JobRuntime::Warden`] sandbox with `rvisor-worker-pager` over its
//! worker-only `--admin-socket` strictly after the warden process exists (with exact
//! kernel-authenticated `SO_PEERCRED` `(uid, pid)`) and before `StartColdBoot` /
//! `StartFromManifest` is sent, and unregisters it idempotently on `on_exit_committed`
//! so blob pins and per-job cache charges are released.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rvisor_blob::BucketMountGrant;
use rvisor_protocol::{JobId, JobRuntime, PlacementEpoch};
use rvisor_worker_pager::{PagerAdminClient, PagerError, SandboxRegistration};

use crate::hooks::{JobLifecycleHook, JobSpawnContext};

type SocketDevIno = (u64, u64);

struct PagerHookState {
    client: Option<PagerAdminClient>,
    connected_inode: Option<(u64, u64)>,
    registered: HashMap<JobId, (u32, PlacementEpoch, SandboxRegistration)>,
    staged_grants: HashMap<JobId, Vec<BucketMountGrant>>,
    staged_volume_allowlists: HashMap<JobId, Vec<u64>>,
}

#[cfg(unix)]
fn socket_dev_ino(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn socket_dev_ino(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// [`JobLifecycleHook`] that registers and unregisters `JobRuntime::Warden` sandboxes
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
            .field("staged_grant_jobs", &guard.staged_grants.len())
            .field(
                "staged_volume_allowlist_jobs",
                &guard.staged_volume_allowlists.len(),
            )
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
                connected_inode: None,
                registered: HashMap::new(),
                staged_grants: HashMap::new(),
                staged_volume_allowlists: HashMap::new(),
            }),
        }
    }

    /// Stage external [`BucketMountGrant`]s to attach when `job_id` is registered in
    /// [`JobLifecycleHook::after_spawn`]. Passing an empty `Vec` clears any staged grants.
    pub fn set_job_bucket_grants(&self, job_id: JobId, grants: Vec<BucketMountGrant>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if grants.is_empty() {
            state.staged_grants.remove(&job_id);
        } else {
            state.staged_grants.insert(job_id, grants);
        }
    }

    /// Clear any staged external bucket grants for `job_id`.
    pub fn clear_job_bucket_grants(&self, job_id: JobId) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .staged_grants
            .remove(&job_id);
    }

    /// Number of staged external bucket grants currently queued for `job_id`.
    pub fn staged_grant_count(&self, job_id: JobId) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .staged_grants
            .get(&job_id)
            .map_or(0, Vec::len)
    }

    /// Stage allowed shared volume IDs (`volume_id: u64`) to attach when `job_id` is
    /// registered in [`JobLifecycleHook::after_spawn`]. Duplicate IDs are deduplicated and
    /// sorted; passing an empty `Vec` clears any staged allowlist.
    pub fn set_job_volume_allowlist(&self, job_id: JobId, mut allowlist: Vec<u64>) {
        allowlist.sort_unstable();
        allowlist.dedup();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if allowlist.is_empty() {
            state.staged_volume_allowlists.remove(&job_id);
        } else {
            state.staged_volume_allowlists.insert(job_id, allowlist);
        }
    }

    /// Clear any staged shared volume allowlist for `job_id`.
    pub fn clear_job_volume_allowlist(&self, job_id: JobId) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .staged_volume_allowlists
            .remove(&job_id);
    }

    /// Number of staged shared volume IDs currently queued for `job_id`.
    pub fn staged_volume_allowlist_len(&self, job_id: JobId) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .staged_volume_allowlists
            .get(&job_id)
            .map_or(0, Vec::len)
    }

    /// Dynamically attach (or replace) an external [`BucketMountGrant`] on an already-registered
    /// sandbox over the pager admin Unix socket.
    pub fn add_live_bucket_grant(&self, job_id: JobId, grant: &BucketMountGrant) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.with_client(&mut state, |client| client.add_bucket_grant(job_id, grant))
            .map_err(|err| {
                io::Error::other(format!(
                    "pager add_bucket_grant failed for {} (grant_id={}): {err}",
                    job_id, grant.grant_id
                ))
            })?;
        if let Some((_, _, reg)) = state.registered.get_mut(&job_id) {
            let mut stored = grant.clone();
            stored.tenant_id = reg.tenant_id;
            if let Some(existing) = reg
                .bucket_grants
                .iter_mut()
                .find(|g| g.grant_id == stored.grant_id)
            {
                *existing = stored;
            } else {
                reg.bucket_grants.push(stored);
            }
        }
        Ok(())
    }

    /// Force a fresh connection to the pager admin socket, replay every currently live
    /// [`SandboxRegistration`], send `READY` (unblocking `--hold-sandbox-socket`), store
    /// the fresh client, and return the count of replayed registrations.
    pub fn resync_after_restart(&self) -> io::Result<usize> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.client = None;
        state.connected_inode = None;
        let (client, inode, replayed) = self.connect_and_replay(&state).map_err(|err| {
            io::Error::other(format!(
                "pager resync_after_restart failed on `{}`: {err}",
                self.admin_sock.display()
            ))
        })?;
        state.client = Some(client);
        state.connected_inode = inode;
        Ok(replayed)
    }

    /// Probe the pager admin socket and, if the pager restarted (socket inode changed or
    /// cached admin connection dropped/absent), reconnect, replay all live registrations,
    /// and send `READY`. Returns `Ok(Some(replayed))` when a resync occurred, or `Ok(None)`
    /// when the existing connection is healthy or the socket is not yet present.
    pub(crate) fn check_and_resync_if_restarted(&self) -> io::Result<Option<usize>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let meta = match fs::metadata(&self.admin_sock) {
            Ok(m) => m,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                state.client = None;
                state.connected_inode = None;
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let current_inode = socket_dev_ino(&meta);
        if state.connected_inode == current_inode
            && let Some(client) = state.client.as_mut()
        {
            match client.ping() {
                Ok(()) => return Ok(None),
                Err(_) => {
                    state.client = None;
                    state.connected_inode = None;
                }
            }
        } else {
            state.client = None;
            state.connected_inode = None;
        }
        let (client, inode, replayed) = self.connect_and_replay(&state).map_err(|err| {
            io::Error::other(format!(
                "pager reconnect resync failed on `{}`: {err}",
                self.admin_sock.display()
            ))
        })?;
        state.client = Some(client);
        state.connected_inode = inode;
        Ok(Some(replayed))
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

    fn connect_and_replay(
        &self,
        state: &PagerHookState,
    ) -> Result<(PagerAdminClient, Option<SocketDevIno>, usize), PagerError> {
        let inode = fs::metadata(&self.admin_sock)
            .ok()
            .and_then(|m| socket_dev_ino(&m));
        let mut client = PagerAdminClient::connect(&self.admin_sock)?;
        let mut regs: Vec<&SandboxRegistration> =
            state.registered.values().map(|(_, _, reg)| reg).collect();
        regs.sort_by_key(|r| r.job_id);
        let count = regs.len();
        for reg in regs {
            client.register(reg)?;
        }
        client.ready()?;
        Ok((client, inode, count))
    }

    /// Execute `op` against the cached [`PagerAdminClient`], reconnecting once on
    /// transport/EOF errors so a pager restart never wedges a stale socket. On every
    /// fresh connect/reconnect, all currently live [`SandboxRegistration`]s are replayed
    /// and `READY` is sent before executing `op`.
    fn with_client<F>(&self, state: &mut PagerHookState, mut op: F) -> Result<(), PagerError>
    where
        F: FnMut(&mut PagerAdminClient) -> Result<(), PagerError>,
    {
        if let Some(client) = state.client.as_mut() {
            match op(client) {
                Ok(()) => return Ok(()),
                Err(PagerError::Io(_)) | Err(PagerError::Protocol(_)) => {
                    state.client = None;
                    state.connected_inode = None;
                }
                Err(err) => return Err(err),
            }
        }

        let (mut client, inode, _) = self.connect_and_replay(state)?;
        match op(&mut client) {
            Ok(()) => {
                state.client = Some(client);
                state.connected_inode = inode;
                Ok(())
            }
            Err(err @ (PagerError::Io(_) | PagerError::Protocol(_))) => Err(err),
            Err(err) => {
                state.client = Some(client);
                state.connected_inode = inode;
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
            self.clear_job_bucket_grants(ctx.job_id);
            self.clear_job_volume_allowlist(ctx.job_id);
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("invalid warden pid 0 for job {}", ctx.job_id),
            ));
        }
        let pid = match i32::try_from(ctx.pid) {
            Ok(pid) => pid,
            Err(_) => {
                self.clear_job_bucket_grants(ctx.job_id);
                self.clear_job_volume_allowlist(ctx.job_id);
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "warden pid {} exceeds i32::MAX for job {}",
                        ctx.pid, ctx.job_id
                    ),
                ));
            }
        };

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let grants = state.staged_grants.remove(&ctx.job_id).unwrap_or_default();
        let volume_allowlist = state
            .staged_volume_allowlists
            .remove(&ctx.job_id)
            .unwrap_or_default();
        let reg = SandboxRegistration::new(ctx.job_id, ctx.tenant_id, ctx.epoch)
            .with_expected_peer_cred(Some(ctx.uid), Some(pid))
            .with_bucket_grants(grants)
            .with_volume_allowlist(volume_allowlist);

        self.with_client(&mut state, |client| client.register(&reg))
            .map_err(|err| {
                io::Error::other(format!(
                    "pager register failed for {} (pid={}, uid={}): {err}",
                    ctx.job_id, pid, ctx.uid
                ))
            })?;
        state
            .registered
            .insert(ctx.job_id, (ctx.attempt.0, ctx.epoch, reg));
        Ok(())
    }

    fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(
            state.registered.get(&job_id),
            Some((a, e, _)) if *a == attempt && *e == epoch
        ) {
            return;
        }
        state.registered.remove(&job_id);
        state.staged_grants.remove(&job_id);
        state.staged_volume_allowlists.remove(&job_id);
        if let Err(err) = self.with_client(&mut state, |client| client.unregister_sandbox(job_id)) {
            eprintln!(
                "rvisor-worker: pager unregister failed for {job_id} \
                 (attempt={attempt}, epoch={}): {err}",
                epoch.0
            );
        }
    }
}

#[cfg(test)]
#[path = "pager_hook_test.rs"]
mod tests;
