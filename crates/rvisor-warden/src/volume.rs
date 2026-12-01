#![forbid(unsafe_code)]

//! Shared volume mounting over the sandbox's worker pager session (`rvisor-warden-volume`).
//!
//! Each sandbox gets its own [`VolumeFsRegistry`] and one background recall-polling thread
//! calling [`VolumeFs::poll_and_handle_recalls`] while volumes are mounted. Extent data and
//! volume RPCs share the sandbox's [`WardenPagerBlobStore`] session (replacing the private
//! [`PagerVolumeBridge`] once `rvisor-worker-pager` exports a public bridge).

use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_blob::{BlobId, BlobStore, VolumeMountSpec};
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{MountFlags, Vfs};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_volume::{
    BlobReader, BlobUploader, MountConfig, RelayVolumeTransport, SharedVolumeMount,
    VolumeClientError, VolumeFs, VolumeFsConfig, VolumeFsHandle, VolumeFsRegistry,
};
use rvisor_worker_pager::PagerError;

use crate::error::WardenError;
use crate::pager_session::{WardenPagerBlobStore, WardenPagerBudget, WardenPagerReconnectConfig};

/// Reserved guest path prefixes where shared volumes may not be mounted.
const RESERVED_MOUNT_PREFIXES: [&str; 4] = ["/proc", "/sys", "/dev", "/run/rvisor"];

/// Interval between `poll_and_handle_recalls(true)` passes on the per-sandbox recall thread.
const RECALL_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Validate a guest volume mountpoint path.
///
/// Must be absolute, normalized (no trailing `/`, no `//`, no `.` or `..`), not `/`,
/// free of NUL bytes, and not `/proc`, `/sys`, `/dev`, `/run/rvisor`, or under them.
pub(crate) fn validate_volume_mount_path(path: &str) -> Result<(), String> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(format!(
            "volume guest path {path:?} must be an absolute path"
        ));
    }
    if path.as_bytes().contains(&0) {
        return Err(format!(
            "volume guest path {path:?} must not contain NUL bytes"
        ));
    }
    if path == "/" {
        return Err("volume guest path must not be `/`".into());
    }
    if path.ends_with('/') {
        return Err(format!(
            "volume guest path {path:?} must be normalized (no trailing `/`)"
        ));
    }
    for segment in path[1..].split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(format!(
                "volume guest path {path:?} must be normalized (no `//`, `.`, or `..`)"
            ));
        }
    }
    for prefix in RESERVED_MOUNT_PREFIXES {
        if path == prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|r| r.starts_with('/'))
        {
            return Err(format!(
                "volume guest path {path:?} cannot be under reserved path `{prefix}`"
            ));
        }
    }
    Ok(())
}

/// Private extent blob bridge onto [`WardenPagerBlobStore`]; swappable once `rvisor-worker-pager`
/// exports a public bridge (issue #1377).
struct PagerVolumeBridge {
    pager: Arc<WardenPagerBlobStore>,
}

impl BlobUploader for PagerVolumeBridge {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let len = u32::try_from(bytes.len())
            .ok()
            .filter(|len| *len != 0)
            .ok_or_else(|| {
                VolumeClientError::InvalidArgument(format!(
                    "extent upload of {} bytes is empty or exceeds u32",
                    bytes.len()
                ))
            })?;
        let (blob_id, _meta) = self
            .pager
            .put_data_blob(bytes)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        Ok((blob_id, 0, len))
    }
}

impl BlobReader for PagerVolumeBridge {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        let bytes = self
            .pager
            .get_range(blob, u64::from(offset), len as usize)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        if bytes.len() != len as usize {
            return Err(VolumeClientError::BlobIo(format!(
                "extent read at {offset} returned {} of {len} bytes",
                bytes.len()
            )));
        }
        Ok(bytes)
    }
}

/// Connect the pager session a sandbox with shared volumes uses for blobs and volume RPCs.
pub(crate) fn connect_volume_pager(
    job_id: JobId,
    socket: &Path,
) -> Result<Arc<WardenPagerBlobStore>, WardenError> {
    WardenPagerBlobStore::connect_unix(
        job_id,
        socket,
        WardenPagerBudget::default(),
        WardenPagerReconnectConfig::default(),
    )
    .map(Arc::new)
    .map_err(|err| WardenError::Internal(format!("pager connect failed: {err}")))
}

fn map_relay_error(err: PagerError) -> VolumeClientError {
    match err {
        PagerError::Unauthorized(msg) => VolumeClientError::PermissionDenied(msg),
        other => VolumeClientError::Disconnected(other.to_string()),
    }
}

struct MountedVolume {
    volume_id: u64,
    path: String,
    handle: VolumeFsHandle,
}

/// Per-sandbox mounted shared volumes, their private [`VolumeFsRegistry`], and recall driver.
pub(crate) struct MountedVolumes {
    _registry: Arc<VolumeFsRegistry>,
    mounts: Vec<MountedVolume>,
    recall_stop: Arc<(Mutex<bool>, Condvar)>,
    recall_thread: Option<JoinHandle<()>>,
}

impl MountedVolumes {
    /// Mount every [`VolumeMountSpec`] onto `vfs` over `pager` and start the recall driver.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mount_all<F>(
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        specs: &[VolumeMountSpec],
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        pager: Arc<WardenPagerBlobStore>,
        mut mkdir_p: F,
    ) -> Result<Self, WardenError>
    where
        F: FnMut(&[u8]) -> Result<(), WardenError>,
    {
        for (i, spec) in specs.iter().enumerate() {
            validate_volume_mount_path(&spec.path).map_err(WardenError::Volume)?;
            if specs[..i].iter().any(|prev| prev.path == spec.path) {
                return Err(WardenError::Volume(format!(
                    "duplicate volume guest path {:?}",
                    spec.path
                )));
            }
        }

        let registry = VolumeFsRegistry::new();
        let bridge = Arc::new(PagerVolumeBridge {
            pager: Arc::clone(&pager),
        });
        let mut mounts: Vec<MountedVolume> = Vec::with_capacity(specs.len());

        for spec in specs {
            if let Err(err) = mkdir_p(spec.path.as_bytes()) {
                Self::rollback_mounts(vfs, thread, fs_ctx, &mut mounts);
                return Err(err);
            }

            let relay_pager = Arc::clone(&pager);
            let transport = Arc::new(RelayVolumeTransport::new(
                spec.volume_id,
                move |vid, seq, frame| {
                    relay_pager
                        .volume_relay_call(vid, seq, frame)
                        .map_err(map_relay_error)
                },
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

        let recall_targets: Vec<Arc<VolumeFs>> = mounts
            .iter()
            .map(|m| Arc::clone(m.handle.volume_fs()))
            .collect();
        let recall_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_clone = Arc::clone(&recall_stop);
        let recall_thread = match thread::Builder::new()
            .name("warden-vol-recall".into())
            .spawn(move || recall_loop(recall_targets, stop_clone))
        {
            Ok(h) => Some(h),
            Err(err) => {
                Self::rollback_mounts(vfs, thread, fs_ctx, &mut mounts);
                return Err(WardenError::ThreadSpawn(err));
            }
        };

        Ok(Self {
            _registry: registry,
            mounts,
            recall_stop,
            recall_thread,
        })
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
        let (lock, cv) = &*self.recall_stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
        if let Some(handle) = self.recall_thread.take() {
            let _ = handle.join();
        }
    }

    /// Publish pending data (`sync_mount`), report any final publish error, and unmount
    /// every volume. Call after `vfs.close_all_fds`.
    pub(crate) fn sync_and_unmount(
        mut self,
        vfs: &Vfs,
        thread: &RegisteredThread,
    ) -> Option<String> {
        self.stop_recalls();

        let mut publish_errors: Vec<String> = Vec::new();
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
}

impl Drop for MountedVolumes {
    fn drop(&mut self) {
        self.stop_recalls();
    }
}

fn recall_loop(mounts: Vec<Arc<VolumeFs>>, stop: Arc<(Mutex<bool>, Condvar)>) {
    let (lock, cv) = &*stop;
    loop {
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            break;
        }
        let (guard, _) = cv
            .wait_timeout(guard, RECALL_POLL_INTERVAL)
            .unwrap_or_else(|e| e.into_inner());
        if *guard {
            break;
        }
        drop(guard);

        for vol in &mounts {
            let _ = vol.poll_and_handle_recalls(true);
        }
    }
}
