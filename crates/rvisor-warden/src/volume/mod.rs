#![forbid(unsafe_code)]

//! Shared volume mounting over the sandbox's worker pager session (`rvisor-warden-volume`).
//!
//! Each sandbox gets its own [`VolumeFsRegistry`] and one background recall-polling thread
//! calling [`VolumeFs::poll_and_handle_recalls`] while volumes are mounted. Extent data and
//! volume RPCs share the sandbox's [`WardenPagerBlobStore`] session (replacing the private
//! [`PagerVolumeBridge`] once `rvisor-worker-pager` exports a public bridge).

mod relay;
mod validation;

#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::VolumeMountSpec;
use rvisor_kernel_core::kind::{FsContext, Mount};
use rvisor_kernel_fs::{MountFlags, Vfs};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_snapshot::VolumeMountManifestEntry;
use rvisor_warden_volume::{
    MountConfig, RelayVolumeTransport, SharedVolumeMount, VolumeFs, VolumeFsConfig, VolumeFsHandle,
    VolumeFsRegistry,
};

use crate::error::WardenError;
use crate::pager_session::WardenPagerBlobStore;

use self::relay::{PagerVolumeBridge, ReconnectAwareRelay};
use self::validation::prepare_mountpoint_no_symlinks;

pub(crate) use self::relay::connect_volume_pager;
pub(crate) use self::validation::{
    check_volume_mounts_match, validate_volume_mount_path, validate_volume_mount_specs,
    volume_mount_paths_overlap,
};

/// Interval between `poll_and_handle_recalls(true)` passes on the per-sandbox recall thread.
const RECALL_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Bound on how long a snapshot waits, with the world stopped, for the recall thread to pause.
const RECALL_PAUSE_TIMEOUT: Duration = Duration::from_secs(2);

struct MountedVolume {
    volume_id: u64,
    path: String,
    handle: VolumeFsHandle,
}

#[derive(Default)]
struct RecallState {
    stop: bool,
    pause_requested: bool,
    paused: bool,
}

struct RecallControl {
    state: Mutex<RecallState>,
    cv: Condvar,
}

impl RecallControl {
    fn new() -> Self {
        Self {
            state: Mutex::new(RecallState::default()),
            cv: Condvar::new(),
        }
    }
}

pub(crate) struct MountedVolumeInfo {
    pub(crate) volume_id: u64,
    pub(crate) path: String,
    pub(crate) read_only: bool,
    pub(crate) mount_handle: Handle<Mount>,
    pub(crate) fs_id: u64,
    pub(crate) volume_fs: Arc<VolumeFs>,
}

pub(crate) struct MountedVolumesInner {
    mounts: Vec<MountedVolumeInfo>,
    recall_ctrl: Arc<RecallControl>,
    quiesced_after_commit: AtomicBool,
}

pub(crate) struct RecallPauseGuard {
    inner: Arc<MountedVolumesInner>,
    armed: bool,
}

impl RecallPauseGuard {
    /// Permanently stop recalls and mark volumes quiesced so teardown skips remote publish.
    pub(crate) fn commit_and_stop(mut self) {
        self.inner
            .quiesced_after_commit
            .store(true, Ordering::Release);
        let mut guard = self
            .inner
            .recall_ctrl
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.stop = true;
        guard.pause_requested = false;
        self.inner.recall_ctrl.cv.notify_all();
        self.armed = false;
    }
}

impl Drop for RecallPauseGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut guard = self
            .inner
            .recall_ctrl
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.pause_requested = false;
        guard.paused = false;
        self.inner.recall_ctrl.cv.notify_all();
    }
}

impl MountedVolumesInner {
    pub(crate) fn mounts(&self) -> &[MountedVolumeInfo] {
        &self.mounts
    }

    /// `None` when the recall thread is still inside a poll after [`RECALL_PAUSE_TIMEOUT`].
    pub(crate) fn pause_recalls(self: &Arc<Self>) -> Option<RecallPauseGuard> {
        let ctrl = &self.recall_ctrl;
        let mut guard = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pause_requested = true;
        ctrl.cv.notify_all();
        let deadline = Instant::now() + RECALL_PAUSE_TIMEOUT;
        while !guard.paused && !guard.stop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                guard.pause_requested = false;
                ctrl.cv.notify_all();
                return None;
            }
            guard = ctrl
                .cv
                .wait_timeout(guard, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(guard);
        Some(RecallPauseGuard {
            inner: Arc::clone(self),
            armed: true,
        })
    }

    pub(crate) fn publish_and_release_clean(
        &self,
    ) -> Result<Vec<VolumeMountManifestEntry>, String> {
        let mut entries = Vec::with_capacity(self.mounts.len());
        for m in &self.mounts {
            if let Err(err) = m.volume_fs.flush_all_and_release_idle() {
                return Err(format!(
                    "live snapshot refused: failed to publish/release volume mount {}: {err}",
                    m.path
                ));
            }
            if let Some(err) = m.volume_fs.last_error() {
                return Err(format!(
                    "live snapshot refused: recorded volume client error on mount {}: {err}",
                    m.path
                ));
            }
            let st = m.volume_fs.export_mount_state();
            if !st.open_handles.is_empty() {
                return Err(format!(
                    "live snapshot refused: {} open volume handle(s) remain on volume mount {}",
                    st.open_handles.len(),
                    m.path
                ));
            }
            if !st.dirty_inodes.is_empty() {
                return Err(format!(
                    "live snapshot refused: {} dirty inode(s) remain on volume mount {}",
                    st.dirty_inodes.len(),
                    m.path
                ));
            }
            if !st.local_locks.is_empty() {
                return Err(format!(
                    "live snapshot refused: {} local advisory lock(s) remain on volume mount {}",
                    st.local_locks.len(),
                    m.path
                ));
            }
            if !st.held_file_leases.is_empty() {
                return Err(format!(
                    "live snapshot refused: {} held file lease(s) remain on volume mount {}",
                    st.held_file_leases.len(),
                    m.path
                ));
            }
            if !st.held_dir_leases.is_empty() {
                return Err(format!(
                    "live snapshot refused: {} held directory lease(s) remain on volume mount {}",
                    st.held_dir_leases.len(),
                    m.path
                ));
            }
            entries.push(VolumeMountManifestEntry {
                volume_id: m.volume_id,
                mount_path: m.path.clone(),
                read_only: m.read_only,
                state_blob: None,
            });
        }
        Ok(entries)
    }
}

/// Per-sandbox mounted shared volumes, their private [`VolumeFsRegistry`], and recall driver.
pub(crate) struct MountedVolumes {
    _registry: Arc<VolumeFsRegistry>,
    mounts: Vec<MountedVolume>,
    inner: Arc<MountedVolumesInner>,
    recall_thread: Option<JoinHandle<()>>,
}

impl MountedVolumes {
    /// Mount every [`VolumeMountSpec`] onto `vfs` over `pager` and start the recall driver.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mount_all(
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        specs: &[VolumeMountSpec],
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        pager: Arc<WardenPagerBlobStore>,
    ) -> Result<Self, WardenError> {
        validate_volume_mount_specs(specs).map_err(WardenError::Volume)?;

        let registry = VolumeFsRegistry::new();
        let bridge = Arc::new(PagerVolumeBridge {
            pager: Arc::clone(&pager),
        });
        let mut mounts: Vec<MountedVolume> = Vec::with_capacity(specs.len());

        for spec in specs {
            if let Err(err) = prepare_mountpoint_no_symlinks(vfs, thread, fs_ctx, &spec.path) {
                Self::rollback_mounts(vfs, thread, fs_ctx, &mut mounts);
                return Err(err);
            }

            let relay = ReconnectAwareRelay::new(Arc::clone(&pager));
            let transport = Arc::new(RelayVolumeTransport::new(
                spec.volume_id,
                move |vid, seq, frame| relay.call(vid, seq, frame),
            ));
            if let Err(err) = transport.handshake() {
                Self::rollback_mounts(vfs, thread, fs_ctx, &mut mounts);
                return Err(WardenError::Volume(format!(
                    "volume {} ({}): relay handshake failed: {err}",
                    spec.volume_id, spec.path
                )));
            }

            let mount_cfg = MountConfig::new(spec.volume_id, job_id, placement_epoch);
            let shared_mount = match SharedVolumeMount::mount(
                mount_cfg,
                transport,
                Arc::clone(&bridge),
                Arc::clone(&bridge),
            ) {
                Ok(m) => Arc::new(m),
                Err(err) => {
                    Self::rollback_mounts(vfs, thread, fs_ctx, &mut mounts);
                    return Err(WardenError::Volume(format!(
                        "volume {} ({}): mount failed: {err}",
                        spec.volume_id, spec.path
                    )));
                }
            };

            let flags = if spec.read_only {
                MountFlags::RDONLY
            } else {
                MountFlags::EMPTY
            };
            let handle = match VolumeFs::mount_shared_at(
                vfs,
                thread,
                fs_ctx,
                spec.path.as_bytes(),
                shared_mount,
                flags,
                VolumeFsConfig::default(),
                Arc::clone(&registry),
            ) {
                Ok(h) => h,
                Err(errno) => {
                    Self::rollback_mounts(vfs, thread, fs_ctx, &mut mounts);
                    return Err(WardenError::Volume(format!(
                        "volume {} ({}): VFS mount failed: {errno:?}",
                        spec.volume_id, spec.path
                    )));
                }
            };

            mounts.push(MountedVolume {
                volume_id: spec.volume_id,
                path: spec.path.clone(),
                handle,
            });
        }

        let mut mount_infos: Vec<MountedVolumeInfo> = Vec::with_capacity(mounts.len());
        for (mounted, spec) in mounts.iter().zip(specs.iter()) {
            let volume_fs = Arc::clone(mounted.handle.volume_fs());
            let fs_id = volume_fs.filesystem().id().raw();
            mount_infos.push(MountedVolumeInfo {
                volume_id: mounted.volume_id,
                path: mounted.path.clone(),
                read_only: spec.read_only,
                mount_handle: mounted.handle.mount_handle(),
                fs_id,
                volume_fs,
            });
        }

        let recall_targets: Vec<Arc<VolumeFs>> = mount_infos
            .iter()
            .map(|m| Arc::clone(&m.volume_fs))
            .collect();
        let recall_ctrl = Arc::new(RecallControl::new());
        let ctrl_clone = Arc::clone(&recall_ctrl);
        let recall_thread = match thread::Builder::new()
            .name("warden-vol-recall".into())
            .spawn(move || recall_loop(recall_targets, ctrl_clone))
        {
            Ok(h) => Some(h),
            Err(err) => {
                Self::rollback_mounts(vfs, thread, fs_ctx, &mut mounts);
                return Err(WardenError::ThreadSpawn(err));
            }
        };

        let inner = Arc::new(MountedVolumesInner {
            mounts: mount_infos,
            recall_ctrl,
            quiesced_after_commit: AtomicBool::new(false),
        });

        Ok(Self {
            _registry: registry,
            mounts,
            inner,
            recall_thread,
        })
    }

    pub(crate) fn shared(&self) -> Arc<MountedVolumesInner> {
        Arc::clone(&self.inner)
    }

    fn rollback_mounts(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mounts: &mut Vec<MountedVolume>,
    ) {
        for mounted in mounts.drain(..).rev() {
            let _ = mounted.handle.unmount(vfs, thread, fs_ctx);
        }
    }

    /// Stop and join the recall driver. Call before the guest's FDs are closed.
    pub(crate) fn stop_recalls(&mut self) {
        {
            let mut guard = self
                .inner
                .recall_ctrl
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.stop = true;
            guard.pause_requested = false;
            self.inner.recall_ctrl.cv.notify_all();
        }
        if let Some(handle) = self.recall_thread.take() {
            let _ = handle.join();
        }
    }

    /// Publish pending data (`sync_mount`), report any final publish error, and unmount
    /// every volume. Call after `vfs.close_all_fds`.
    /// After a committed stop/move snapshot, unmounts locally without contacting the volume service.
    pub(crate) fn sync_and_unmount(
        mut self,
        vfs: &Vfs,
        thread: &RegisteredThread,
    ) -> Option<String> {
        self.stop_recalls();

        let mut publish_errors: Vec<String> = Vec::new();
        if !self.inner.quiesced_after_commit.load(Ordering::Acquire) {
            for mounted in self.mounts.iter().rev() {
                let close_err = mounted.handle.take_last_error();
                let sync_err = mounted
                    .handle
                    .volume_fs()
                    .sync_mount()
                    .err()
                    .map(|err| err.to_string());
                if let Some(err) = close_err {
                    let msg = format!(
                        "volume {} ({}): final close publish failed: {err}",
                        mounted.volume_id, mounted.path
                    );
                    eprintln!("rvisor-warden: {msg}");
                    publish_errors.push(msg);
                }
                if let Some(detail) = sync_err {
                    let msg = format!(
                        "volume {} ({}): sync_mount failed: {detail}",
                        mounted.volume_id, mounted.path
                    );
                    eprintln!("rvisor-warden: {msg}");
                    publish_errors.push(msg);
                }
            }
        }

        // Use a fresh root FsContext so a guest `chdir` inside a volume cannot cause `EBUSY`.
        match vfs.create_root_fs_context(thread, 0) {
            Ok(root_ctx) => {
                for mounted in self.mounts.drain(..).rev() {
                    if let Err(errno) = mounted.handle.unmount(vfs, thread, root_ctx) {
                        eprintln!(
                            "rvisor-warden: unmount shared volume {} ({}) failed: {errno:?}",
                            mounted.volume_id, mounted.path
                        );
                    }
                }
                vfs.unpin_fs_context(thread, root_ctx);
            }
            Err(errno) => {
                eprintln!(
                    "rvisor-warden: failed to create root fs context for volume unmount: {errno:?}"
                );
                self.mounts.clear();
            }
        }

        if publish_errors.is_empty() {
            None
        } else {
            Some(publish_errors.join("; "))
        }
    }

    /// Stop recalls and unmount locally without publishing (used on restore rollback).
    pub(crate) fn unmount_only(self, vfs: &Vfs, thread: &RegisteredThread) {
        self.inner
            .quiesced_after_commit
            .store(true, Ordering::Release);
        let _ = self.sync_and_unmount(vfs, thread);
    }
}

impl Drop for MountedVolumes {
    fn drop(&mut self) {
        self.stop_recalls();
    }
}

fn recall_loop(mounts: Vec<Arc<VolumeFs>>, ctrl: Arc<RecallControl>) {
    struct Gone<'a>(&'a RecallControl);
    impl Drop for Gone<'_> {
        fn drop(&mut self) {
            let mut guard = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.stop = true;
            guard.paused = true;
            self.0.cv.notify_all();
        }
    }
    let _gone = Gone(&ctrl);
    loop {
        {
            let mut guard = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if guard.stop {
                    guard.paused = true;
                    ctrl.cv.notify_all();
                    return;
                }
                if guard.pause_requested {
                    guard.paused = true;
                    ctrl.cv.notify_all();
                    guard = ctrl.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                guard.paused = false;
                let (next, _) = ctrl
                    .cv
                    .wait_timeout(guard, RECALL_POLL_INTERVAL)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
                if guard.stop {
                    guard.paused = true;
                    ctrl.cv.notify_all();
                    return;
                }
                if guard.pause_requested {
                    continue;
                }
                break;
            }
        }

        for vol in &mounts {
            {
                let guard = ctrl.state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.stop || guard.pause_requested {
                    break;
                }
            }
            let _ = vol.poll_and_handle_recalls(true);
        }
    }
}
