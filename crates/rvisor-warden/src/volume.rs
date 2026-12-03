#![forbid(unsafe_code)]

//! Shared volume mounting over the sandbox's worker pager session (`rvisor-warden-volume`).
//!
//! Each sandbox gets its own [`VolumeFsRegistry`] and one background recall-polling thread
//! calling [`VolumeFs::poll_and_handle_recalls`] while volumes are mounted. Extent data and
//! volume RPCs share the sandbox's [`WardenPagerBlobStore`] session (replacing the private
//! [`PagerVolumeBridge`] once `rvisor-worker-pager` exports a public bridge).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, VolumeMountSpec};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, Mount};
use rvisor_kernel_fs::{MountFlags, S_IFDIR, S_IFLNK, S_IFMT, Vfs};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_snapshot::VolumeMountManifestEntry;
use rvisor_warden_volume::{
    BlobReader, BlobUploader, MountConfig, RelayVolumeTransport, SessionId, SharedVolumeMount,
    VolumeClientError, VolumeFs, VolumeFsConfig, VolumeFsHandle, VolumeFsRegistry, VolumeMessage,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse,
};
use rvisor_worker_pager::PagerError;

use crate::error::WardenError;
use crate::pager_session::{WardenPagerBlobStore, WardenPagerBudget, WardenPagerReconnectConfig};

/// Reserved guest path prefixes where shared volumes may not be mounted.
const RESERVED_MOUNT_PREFIXES: [&str; 4] = ["/proc", "/sys", "/dev", "/run/rvisor"];

/// Interval between `poll_and_handle_recalls(true)` passes on the per-sandbox recall thread.
const RECALL_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Bound on how long a snapshot waits, with the world stopped, for the recall thread to pause.
const RECALL_PAUSE_TIMEOUT: Duration = Duration::from_secs(2);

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

/// Return `true` if two normalized absolute mount paths are equal or one is an ancestor of the other.
pub(crate) fn volume_mount_paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('/'))
}

pub(crate) fn validate_volume_mount_specs(specs: &[VolumeMountSpec]) -> Result<(), String> {
    for (i, spec) in specs.iter().enumerate() {
        validate_volume_mount_path(&spec.path)?;
        for prev in &specs[..i] {
            if prev.path == spec.path {
                return Err(format!("duplicate volume guest path {:?}", spec.path));
            }
            if volume_mount_paths_overlap(&prev.path, &spec.path) {
                return Err(format!(
                    "overlapping volume guest paths {:?} and {:?}",
                    prev.path, spec.path
                ));
            }
        }
    }
    Ok(())
}

/// Walk and create each component of a validated absolute mountpoint without following symlinks.
fn prepare_mountpoint_no_symlinks(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    path: &str,
) -> Result<(), WardenError> {
    let bytes = path.as_bytes();
    let mut i = 1;
    while i <= bytes.len() {
        if i == bytes.len() || bytes[i] == b'/' {
            let prefix = &bytes[..i];
            match vfs.lstat(thread, fs_ctx, prefix) {
                Ok(st) => {
                    let kind = st.mode & S_IFMT;
                    if kind == S_IFLNK {
                        return Err(WardenError::Volume(format!(
                            "volume mount path {path:?} traverses symlink {:?}",
                            String::from_utf8_lossy(prefix)
                        )));
                    }
                    if kind != S_IFDIR {
                        return Err(WardenError::Volume(format!(
                            "volume mount path {path:?}: component {:?} is not a directory ({:?})",
                            String::from_utf8_lossy(prefix),
                            Errno::ENOTDIR
                        )));
                    }
                }
                Err(Errno::ENOENT) => {
                    vfs.mkdir(thread, fs_ctx, prefix, 0o755).map_err(|errno| {
                        WardenError::Volume(format!(
                            "volume mount path {path:?}: mkdir {:?} failed: {errno:?}",
                            String::from_utf8_lossy(prefix)
                        ))
                    })?;
                }
                Err(errno) => {
                    return Err(WardenError::Volume(format!(
                        "volume mount path {path:?}: lstat {:?} failed: {errno:?}",
                        String::from_utf8_lossy(prefix)
                    )));
                }
            }
        }
        i += 1;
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

trait VolumeRelayClient: Send + Sync {
    fn volume_relay_call(
        &self,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<(Vec<u8>, u64), PagerError>;

    fn reconnect_count(&self) -> u64;
}

impl VolumeRelayClient for Arc<WardenPagerBlobStore> {
    fn volume_relay_call(
        &self,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<(Vec<u8>, u64), PagerError> {
        WardenPagerBlobStore::volume_relay_call(self, volume_id, seq, payload)
    }

    fn reconnect_count(&self) -> u64 {
        WardenPagerBlobStore::reconnect_count(self)
    }
}

enum OutboundVolumeFrame {
    OpenSession,
    SessionOp(SessionId),
    Other,
}

fn classify_outbound_frame(frame: &[u8]) -> OutboundVolumeFrame {
    match VolumeMessage::decode_frame(frame) {
        Ok((
            _,
            VolumeMessage::Request(VolumeRequestEnvelope {
                session_id,
                request,
                ..
            }),
        )) => match request {
            VolumeRequest::OpenSession { .. } => OutboundVolumeFrame::OpenSession,
            VolumeRequest::PollRecalls { .. } | VolumeRequest::AnnouncePause { .. } => {
                OutboundVolumeFrame::Other
            }
            VolumeRequest::Lookup { .. }
            | VolumeRequest::Readdir { .. }
            | VolumeRequest::Getattr { .. }
            | VolumeRequest::Setattr { .. }
            | VolumeRequest::Create { .. }
            | VolumeRequest::Mkdir { .. }
            | VolumeRequest::Symlink { .. }
            | VolumeRequest::Unlink { .. }
            | VolumeRequest::Rename { .. }
            | VolumeRequest::Truncate { .. }
            | VolumeRequest::AcquireLease { .. }
            | VolumeRequest::ReleaseLease { .. }
            | VolumeRequest::Publish { .. }
            | VolumeRequest::Lock { .. }
            | VolumeRequest::HandoverLocks { .. }
            | VolumeRequest::AcquireDirLease { .. }
            | VolumeRequest::ReleaseDirLease { .. }
            | VolumeRequest::PublishDirBatch { .. }
            | VolumeRequest::ReportRecallProgress { .. }
            | VolumeRequest::CheckWritableSharedMmap { .. } => {
                OutboundVolumeFrame::SessionOp(session_id)
            }
        },
        _ => OutboundVolumeFrame::Other,
    }
}

fn decode_session_opened(reply: &[u8]) -> Option<SessionId> {
    match VolumeMessage::decode_frame(reply) {
        Ok((_, VolumeMessage::Response(Ok(VolumeResponse::SessionOpened { session_id, .. })))) => {
            Some(session_id)
        }
        _ => None,
    }
}

/// Tracks the last confirmed `(reconnect_gen, session_id)` so stale `SessionOp` frames
/// rejected with `Unauthorized` after a pager restart trigger `VolumeSession` reopen.
struct ReconnectAwareRelay<C> {
    client: C,
    confirmed: Mutex<Option<(u64, SessionId)>>,
}

impl<C: VolumeRelayClient> ReconnectAwareRelay<C> {
    fn new(client: C) -> Self {
        Self {
            client,
            confirmed: Mutex::new(None),
        }
    }

    fn call(&self, volume_id: u64, seq: u64, frame: &[u8]) -> Result<Vec<u8>, VolumeClientError> {
        let opening = seq == 0
            && matches!(
                classify_outbound_frame(frame),
                OutboundVolumeFrame::OpenSession
            );
        // Held across the call so concurrent opens record in the order the pager saw them.
        let mut opened = opening.then(|| self.confirmed.lock().unwrap_or_else(|e| e.into_inner()));
        match self.client.volume_relay_call(volume_id, seq, frame) {
            Ok((reply, sent_gen)) => {
                if let Some(confirmed) = opened.as_mut()
                    && let Some(session_id) = decode_session_opened(&reply)
                {
                    **confirmed = Some((sent_gen, session_id));
                }
                Ok(reply)
            }
            Err(PagerError::Unauthorized(msg)) if opening => {
                Err(VolumeClientError::PermissionDenied(msg))
            }
            Err(PagerError::Unauthorized(msg)) => match classify_outbound_frame(frame) {
                OutboundVolumeFrame::SessionOp(session_id) => {
                    let current_gen = self.client.reconnect_count();
                    let confirmed = *self.confirmed.lock().unwrap_or_else(|e| e.into_inner());
                    if confirmed == Some((current_gen, session_id)) {
                        Err(VolumeClientError::PermissionDenied(msg))
                    } else {
                        Err(VolumeClientError::Disconnected(msg))
                    }
                }
                OutboundVolumeFrame::OpenSession | OutboundVolumeFrame::Other => {
                    Err(VolumeClientError::PermissionDenied(msg))
                }
            },
            Err(other) => Err(map_relay_error(other)),
        }
    }
}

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
            if m.volume_fs.has_local_symlinks() {
                return Err(format!(
                    "live snapshot refused: local symlink on volume mount {}",
                    m.path
                ));
            }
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

pub(crate) fn check_volume_mounts_match(
    manifest_mounts: &[VolumeMountManifestEntry],
    requested: &[VolumeMountSpec],
) -> Result<(), String> {
    if manifest_mounts.is_empty() && requested.is_empty() {
        return Ok(());
    }
    if manifest_mounts.is_empty() {
        let extra: Vec<String> = requested
            .iter()
            .map(|s| format!("{}:{}", s.volume_id, s.path))
            .collect();
        return Err(format!(
            "manifest has no mounted shared volumes, but --volume flags were supplied ({})",
            extra.join(", ")
        ));
    }
    if requested.is_empty() {
        let expected: Vec<String> = manifest_mounts
            .iter()
            .map(|m| format!("{}:{}", m.volume_id, m.mount_path))
            .collect();
        return Err(format!(
            "manifest requires mounted shared volumes ({}), but no --volume flags were supplied",
            expected.join(", ")
        ));
    }
    for entry in manifest_mounts {
        if entry.state_blob.is_some() {
            return Err(format!(
                "volume mount {} carries a state blob that this build does not restore",
                entry.mount_path
            ));
        }
    }
    validate_volume_mount_specs(requested)?;

    let req_by_path: HashMap<&str, &VolumeMountSpec> =
        requested.iter().map(|s| (s.path.as_str(), s)).collect();
    let man_by_path: HashMap<&str, &VolumeMountManifestEntry> = manifest_mounts
        .iter()
        .map(|m| (m.mount_path.as_str(), m))
        .collect();

    for entry in manifest_mounts {
        match req_by_path.get(entry.mount_path.as_str()) {
            None => {
                return Err(format!(
                    "volume mount mismatch: manifest expects volume {} at {} (ro={}), missing from --volume flags",
                    entry.volume_id, entry.mount_path, entry.read_only
                ));
            }
            Some(spec) => {
                if spec.volume_id != entry.volume_id {
                    return Err(format!(
                        "volume mount mismatch at {}: manifest expects volume_id {}, got {}",
                        entry.mount_path, entry.volume_id, spec.volume_id
                    ));
                }
                if spec.read_only != entry.read_only {
                    return Err(format!(
                        "volume mount mismatch at {}: manifest expects read_only={}, got {}",
                        entry.mount_path, entry.read_only, spec.read_only
                    ));
                }
            }
        }
    }
    for spec in requested {
        if !man_by_path.contains_key(spec.path.as_str()) {
            return Err(format!(
                "volume mount mismatch: unexpected --volume {} at {} not present in manifest",
                spec.volume_id, spec.path
            ));
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use rvisor_kernel_fs::{FdTable, OpenFlags, TmpFs, TmpFsConfig};
    use rvisor_kernel_table::QuiescenceDomain;
    use rvisor_kernel_task::TaskTables;
    use rvisor_protocol::LeaderTerm;
    use rvisor_warden_volume::{VOLUME_PROTO_VERSION, WireVolumeError, wire_code};

    fn make_test_vfs(
        q: &Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
    ) -> (Arc<Vfs>, Handle<FsContext>) {
        let tasks = Arc::new(TaskTables::new(Arc::clone(q)).unwrap());
        let vfs = Vfs::with_tasks(tasks).unwrap();
        let root_fs = TmpFs::new(
            Arc::clone(q),
            thread,
            TmpFsConfig {
                root_mode: 0o755,
                ..TmpFsConfig::with_limits(None, None)
            },
            Arc::clone(vfs.mem_store()),
        )
        .unwrap();
        vfs.mount_root(thread, root_fs.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(thread, 0).unwrap();
        (vfs, fs_ctx)
    }

    struct FakeRelayStep {
        bump_before: bool,
        bump_after: bool,
        result: Result<Vec<u8>, PagerError>,
    }

    impl FakeRelayStep {
        fn reply(result: Result<Vec<u8>, PagerError>) -> Self {
            Self {
                bump_before: false,
                bump_after: false,
                result,
            }
        }
    }

    struct FakeRelayClient {
        reconnects: AtomicU64,
        calls: AtomicUsize,
        responses: Mutex<VecDeque<FakeRelayStep>>,
        during_call: Mutex<Option<Box<dyn Fn() + Send>>>,
    }

    impl FakeRelayClient {
        fn new(responses: Vec<Result<Vec<u8>, PagerError>>) -> Arc<Self> {
            Self::with_steps(responses.into_iter().map(FakeRelayStep::reply).collect())
        }

        fn with_steps(steps: Vec<FakeRelayStep>) -> Arc<Self> {
            Arc::new(Self {
                reconnects: AtomicU64::new(0),
                calls: AtomicUsize::new(0),
                responses: Mutex::new(steps.into()),
                during_call: Mutex::new(None),
            })
        }

        fn bump_reconnect(&self) {
            self.reconnects.fetch_add(1, Ordering::Release);
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl VolumeRelayClient for Arc<FakeRelayClient> {
        fn volume_relay_call(
            &self,
            _volume_id: u64,
            _seq: u64,
            _payload: &[u8],
        ) -> Result<(Vec<u8>, u64), PagerError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(probe) = self.during_call.lock().unwrap().as_ref() {
                probe();
            }
            let step = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra relay call");
            if step.bump_before {
                self.bump_reconnect();
            }
            let sent_gen = self.reconnect_count();
            if step.bump_after {
                self.bump_reconnect();
            }
            step.result.map(|reply| (reply, sent_gen))
        }

        fn reconnect_count(&self) -> u64 {
            self.reconnects.load(Ordering::Acquire)
        }
    }

    fn encode_request_frame(session_id: SessionId, seq: u64, req: VolumeRequest) -> Vec<u8> {
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id,
            seq,
            request: req,
        })
        .encode_frame_version(VOLUME_PROTO_VERSION, 1)
        .unwrap()
    }

    fn encode_open_session_frame() -> Vec<u8> {
        encode_request_frame(
            0,
            0,
            VolumeRequest::OpenSession {
                volume_id: 1,
                tenant_id: 0,
                job_id: JobId::new(1, 1),
                placement_epoch: PlacementEpoch(1),
                client_instance: 0,
                held_leases: Vec::new(),
            },
        )
    }

    fn encode_session_op_frame(session_id: SessionId, seq: u64) -> Vec<u8> {
        encode_request_frame(session_id, seq, VolumeRequest::Getattr { inode: 1 })
    }

    fn encode_session_opened_reply(session_id: SessionId) -> Vec<u8> {
        VolumeMessage::Response(Ok(VolumeResponse::SessionOpened {
            session_id,
            leader_term: LeaderTerm(1),
            revoked_leases: Vec::new(),
        }))
        .encode_frame_version(VOLUME_PROTO_VERSION, 1)
        .unwrap()
    }

    fn encode_unit_reply() -> Vec<u8> {
        VolumeMessage::Response(Ok(VolumeResponse::Unit))
            .encode_frame_version(VOLUME_PROTO_VERSION, 1)
            .unwrap()
    }

    fn encode_error_reply(code: u16, msg: &str) -> Vec<u8> {
        VolumeMessage::Response(Err(WireVolumeError {
            code,
            message: msg.into(),
        }))
        .encode_frame_version(VOLUME_PROTO_VERSION, 1)
        .unwrap()
    }

    #[test]
    fn reconnect_aware_relay_concurrent_stale_callers_both_get_disconnected() {
        let open_frame = encode_open_session_frame();
        let s1_op = encode_session_op_frame(11, 1);
        let s2_op = encode_session_op_frame(22, 2);
        let s3_op = encode_session_op_frame(33, 3);

        // Scenario 1a: both stale callers hit Unauthorized before OpenSession succeeds.
        let fake = FakeRelayClient::new(vec![
            Ok(encode_session_opened_reply(11)),
            Err(PagerError::Closed),
            Err(PagerError::Unauthorized("caller 1 stale S1".into())),
            Err(PagerError::Unauthorized("caller 2 stale S1".into())),
            Ok(encode_session_opened_reply(22)),
            Err(PagerError::Unauthorized("denied on confirmed S2".into())),
            // Scenario 1b: caller 1 triggers reopen to S3 first, then caller 2 sends stale S2.
            Err(PagerError::Unauthorized("caller 1 stale S2".into())),
            Ok(encode_session_opened_reply(33)),
            Err(PagerError::Unauthorized("caller 2 stale S2".into())),
            Err(PagerError::Unauthorized("denied on confirmed S3".into())),
        ]);
        let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

        assert!(relay.call(1, 0, &open_frame).is_ok());

        // Transport error is not resent and surfaces Disconnected.
        let err = relay.call(1, 1, &s1_op).unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
        assert_eq!(fake.calls(), 2);

        // Reconnect 0 -> 1: both callers holding S1 get Disconnected before OpenSession runs.
        fake.bump_reconnect();
        let err1 = relay.call(1, 1, &s1_op).unwrap_err();
        let err2 = relay.call(1, 1, &s1_op).unwrap_err();
        assert!(
            matches!(err1, VolumeClientError::Disconnected(_)),
            "{err1:?}"
        );
        assert!(
            matches!(err2, VolumeClientError::Disconnected(_)),
            "{err2:?}"
        );

        // OpenSession confirms (1, 22); Unauthorized on (1, 22) is PermissionDenied.
        assert!(relay.call(1, 0, &open_frame).is_ok());
        let err = relay.call(1, 2, &s2_op).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );

        // Reconnect 1 -> 2: caller 1 reopens (2, 33) before caller 2 sends stale S2.
        fake.bump_reconnect();
        let err1 = relay.call(1, 2, &s2_op).unwrap_err();
        assert!(
            matches!(err1, VolumeClientError::Disconnected(_)),
            "{err1:?}"
        );
        assert!(relay.call(1, 0, &open_frame).is_ok());
        let err2 = relay.call(1, 2, &s2_op).unwrap_err();
        assert!(
            matches!(err2, VolumeClientError::Disconnected(_)),
            "{err2:?}"
        );
        let err_confirmed = relay.call(1, 3, &s3_op).unwrap_err();
        assert!(
            matches!(err_confirmed, VolumeClientError::PermissionDenied(_)),
            "{err_confirmed:?}"
        );
        assert_eq!(fake.calls(), 10);
    }

    #[test]
    fn reconnect_aware_relay_failed_open_session_keeps_stale_ops_disconnected() {
        let open_frame = encode_open_session_frame();
        let s1_op = encode_session_op_frame(11, 1);
        let s2_op = encode_session_op_frame(22, 2);

        let fake = FakeRelayClient::new(vec![
            Ok(encode_session_opened_reply(11)),
            Ok(encode_error_reply(wire_code::NOT_LEADER, "not leader")),
            Err(PagerError::Unauthorized("still stale after error".into())),
            Err(PagerError::Closed),
            Err(PagerError::Unauthorized(
                "still stale after transport error".into(),
            )),
            Ok(encode_session_opened_reply(22)),
            Err(PagerError::Unauthorized("denied on new session".into())),
        ]);
        let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

        assert!(relay.call(1, 0, &open_frame).is_ok());
        fake.bump_reconnect();

        // Error response to OpenSession does not confirm the new generation.
        assert!(relay.call(1, 0, &open_frame).is_ok());
        let err = relay.call(1, 1, &s1_op).unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");

        // Transport error on OpenSession does not confirm the new generation.
        let err = relay.call(1, 0, &open_frame).unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
        let err = relay.call(1, 1, &s1_op).unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");

        // Later successful OpenSession confirms S2; Unauthorized on S2 is PermissionDenied.
        assert!(relay.call(1, 0, &open_frame).is_ok());
        let err = relay.call(1, 2, &s2_op).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );
        assert_eq!(fake.calls(), 7);
    }

    #[test]
    fn reconnect_aware_relay_unauthorized_on_open_and_sessionless_is_permission_denied() {
        let open_frame = encode_open_session_frame();
        let hello_frame = VolumeMessage::Hello {
            min_version: VOLUME_PROTO_VERSION,
            max_version: VOLUME_PROTO_VERSION,
        }
        .encode_frame_version(VOLUME_PROTO_VERSION, 1)
        .unwrap();
        let poll_frame = encode_request_frame(
            11,
            1,
            VolumeRequest::PollRecalls {
                volume_id: 1,
                job_id: JobId::new(1, 1),
            },
        );
        let pause_frame = encode_request_frame(
            11,
            2,
            VolumeRequest::AnnouncePause {
                job_id: JobId::new(1, 1),
                until_unix_ms: 1000,
            },
        );

        let fake = FakeRelayClient::new(vec![
            Err(PagerError::Unauthorized("open denied gen 0".into())),
            Err(PagerError::Unauthorized("open denied gen 1".into())),
            Ok(encode_session_opened_reply(11)),
            Err(PagerError::Unauthorized("open denied gen 2".into())),
            Err(PagerError::Unauthorized("hello denied".into())),
            Err(PagerError::Unauthorized("poll denied".into())),
            Err(PagerError::Unauthorized("pause denied".into())),
        ]);
        let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

        let err = relay.call(1, 0, &open_frame).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );

        fake.bump_reconnect();
        let err = relay.call(1, 0, &open_frame).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );

        assert!(relay.call(1, 0, &open_frame).is_ok());
        fake.bump_reconnect();
        for (seq, frame) in [
            (0, &open_frame),
            (0, &hello_frame),
            (1, &poll_frame),
            (2, &pause_frame),
        ] {
            let err = relay.call(1, seq, frame).unwrap_err();
            assert!(
                matches!(err, VolumeClientError::PermissionDenied(_)),
                "{err:?}"
            );
        }
        assert_eq!(fake.calls(), 7);
    }

    #[test]
    fn reconnect_aware_relay_holds_confirmed_across_an_open_session_call() {
        let open_frame = encode_open_session_frame();
        let s2_op = encode_session_op_frame(22, 1);
        let s3_op = encode_session_op_frame(33, 2);

        let fake = FakeRelayClient::new(vec![
            Ok(encode_session_opened_reply(22)),
            Ok(encode_session_opened_reply(33)),
            Ok(encode_unit_reply()),
            Err(PagerError::Unauthorized("evicted by the later open".into())),
            Err(PagerError::Unauthorized("denied".into())),
        ]);
        let relay = Arc::new(ReconnectAwareRelay::new(Arc::clone(&fake)));
        let locked_during_call = Arc::new(Mutex::new(Vec::new()));
        *fake.during_call.lock().unwrap() = Some(Box::new({
            let relay = Arc::downgrade(&relay);
            let locked_during_call = Arc::clone(&locked_during_call);
            move || {
                let relay = relay.upgrade().unwrap();
                locked_during_call
                    .lock()
                    .unwrap()
                    .push(relay.confirmed.try_lock().is_err());
            }
        }));

        assert!(relay.call(1, 0, &open_frame).is_ok());
        assert!(relay.call(1, 0, &open_frame).is_ok());
        assert_eq!(*relay.confirmed.lock().unwrap(), Some((0, 33)));

        assert!(relay.call(1, 2, &s3_op).is_ok());
        let err = relay.call(1, 1, &s2_op).unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
        let err = relay.call(1, 2, &s3_op).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );

        assert_eq!(
            *locked_during_call.lock().unwrap(),
            [true, true, false, false, false]
        );
    }

    #[test]
    fn reconnect_aware_relay_non_open_replies_never_update_confirmed_session() {
        let open_frame = encode_open_session_frame();
        let s1_op = encode_session_op_frame(11, 1);
        let poll_frame = encode_request_frame(
            11,
            2,
            VolumeRequest::PollRecalls {
                volume_id: 1,
                job_id: JobId::new(1, 1),
            },
        );
        let pause_frame = encode_request_frame(
            11,
            3,
            VolumeRequest::AnnouncePause {
                job_id: JobId::new(1, 1),
                until_unix_ms: 1000,
            },
        );
        let recalls_reply = VolumeMessage::Response(Ok(VolumeResponse::Recalls {
            notices: Vec::new(),
        }))
        .encode_frame_version(VOLUME_PROTO_VERSION, 1)
        .unwrap();

        let fake = FakeRelayClient::new(vec![
            Ok(encode_session_opened_reply(11)),
            Ok(recalls_reply),
            Ok(encode_unit_reply()),
            Ok(encode_session_opened_reply(11)),
            Ok(encode_unit_reply()),
            Err(PagerError::Unauthorized(
                "stale after non-open replies".into(),
            )),
        ]);
        let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

        assert!(relay.call(1, 0, &open_frame).is_ok());
        fake.bump_reconnect();

        assert!(relay.call(1, 2, &poll_frame).is_ok());
        assert!(relay.call(1, 1, &s1_op).is_ok());
        assert!(relay.call(1, 1, &s1_op).is_ok());
        assert!(relay.call(1, 3, &pause_frame).is_ok());

        let err = relay.call(1, 1, &s1_op).unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
        assert_eq!(fake.calls(), 6);
    }

    #[test]
    fn reconnect_aware_relay_blob_reconnect_during_open_session_keeps_send_generation() {
        let open_frame = encode_open_session_frame();
        let s1_op = encode_session_op_frame(11, 1);
        let s2_op = encode_session_op_frame(22, 2);

        // Interleaving pinned:
        // 1) OpenSession runs on gen 0 (sent_gen = 0) and returns SessionOpened(11), while a
        //    concurrent blob-read reconnect bumps reconnect_count 0 -> 1 before confirmed is stored.
        //    Confirmed must record (0, 11), so S1 hitting Unauthorized on gen 1 is Disconnected.
        // 2) Next OpenSession waits behind a blob-read reconnect (1 -> 2) before acquiring the
        //    client lock, so it runs on sent_gen = 2 and confirms (2, 22); Unauthorized on S2 at
        //    gen 2 is then PermissionDenied.
        let fake = FakeRelayClient::with_steps(vec![
            FakeRelayStep {
                bump_before: false,
                bump_after: true,
                result: Ok(encode_session_opened_reply(11)),
            },
            FakeRelayStep::reply(Err(PagerError::Unauthorized(
                "S1 lost on gen 1 after blob reconnect".into(),
            ))),
            FakeRelayStep {
                bump_before: true,
                bump_after: false,
                result: Ok(encode_session_opened_reply(22)),
            },
            FakeRelayStep::reply(Err(PagerError::Unauthorized(
                "genuinely denied on confirmed (2, 22)".into(),
            ))),
        ]);
        let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

        assert!(relay.call(1, 0, &open_frame).is_ok());
        assert_eq!(fake.reconnect_count(), 1);

        let err = relay.call(1, 1, &s1_op).unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");

        assert!(relay.call(1, 0, &open_frame).is_ok());
        assert_eq!(fake.reconnect_count(), 2);

        let err = relay.call(1, 2, &s2_op).unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );
        assert_eq!(fake.calls(), 4);
    }

    #[test]
    fn validate_volume_mount_specs_rejects_overlapping_paths() {
        let spec = |id, path: &str| VolumeMountSpec {
            volume_id: id,
            path: path.into(),
            read_only: false,
        };

        let parent_child =
            validate_volume_mount_specs(&[spec(1, "/mnt/v"), spec(2, "/mnt/v/sub")]).unwrap_err();
        assert!(parent_child.contains("overlapping"), "{parent_child}");

        let child_parent =
            validate_volume_mount_specs(&[spec(1, "/mnt/v/sub"), spec(2, "/mnt/v")]).unwrap_err();
        assert!(child_parent.contains("overlapping"), "{child_parent}");

        let dup = validate_volume_mount_specs(&[spec(1, "/mnt/v"), spec(2, "/mnt/v")]).unwrap_err();
        assert!(dup.contains("duplicate"), "{dup}");

        assert!(validate_volume_mount_specs(&[spec(1, "/mnt/v"), spec(2, "/mnt/v2")]).is_ok());
        assert!(validate_volume_mount_specs(&[spec(1, "/mnt/v2"), spec(2, "/mnt/v")]).is_ok());
    }

    #[test]
    fn prepare_mountpoint_refuses_symlink_without_creating_under_target() {
        let _ = crate::runtime::ensure_host_initialized();
        let q = QuiescenceDomain::new();
        let thread = q.register();
        let (vfs, fs_ctx) = make_test_vfs(&q, &thread);

        vfs.mkdir(&thread, fs_ctx, b"/mnt", 0o755).unwrap();
        vfs.mkdir(&thread, fs_ctx, b"/run", 0o755).unwrap();
        vfs.mkdir(&thread, fs_ctx, b"/run/rvisor", 0o755).unwrap();
        vfs.symlink(&thread, fs_ctx, b"/run/rvisor", b"/mnt/safe")
            .unwrap();
        let fd_table = FdTable::with_default_limit();
        let fd = vfs
            .open(
                &thread,
                fs_ctx,
                &fd_table,
                b"/mnt/reg",
                OpenFlags::CREAT | OpenFlags::WRONLY,
                0o644,
            )
            .unwrap();
        vfs.close(&thread, &fd_table, fd).unwrap();

        // Direct mount on symlink is refused.
        let err = prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/safe").unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");

        // Mount under symlink is refused and creates nothing under /run/rvisor.
        let err =
            prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/safe/sub").unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert_eq!(
            vfs.lstat(&thread, fs_ctx, b"/run/rvisor/sub").unwrap_err(),
            Errno::ENOENT
        );

        // Existing regular file fails with ENOTDIR.
        let err = prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/reg").unwrap_err();
        assert!(err.to_string().contains("not a directory"), "{err}");

        // Missing nested directories are created cleanly.
        prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/new/sub").unwrap();
        let st = vfs.lstat(&thread, fs_ctx, b"/mnt/new/sub").unwrap();
        assert_eq!(st.mode & S_IFMT, S_IFDIR);

        vfs.unpin_fs_context(&thread, fs_ctx);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mount_all_rejects_overlapping_paths() {
        use std::path::PathBuf;

        use rvisor_blob::LocalDirStore;
        use rvisor_worker_pager::{PagerConfig, PagerDaemon, SandboxRegistration};

        struct TestDaemonGuard {
            daemon: Option<PagerDaemon>,
            dir: PathBuf,
        }

        impl Drop for TestDaemonGuard {
            fn drop(&mut self) {
                if let Some(daemon) = self.daemon.take() {
                    daemon.shutdown();
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-warden-vol-overlap-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut guard = TestDaemonGuard {
            daemon: None,
            dir: dir.clone(),
        };
        let blob_dir = dir.join("blobs");
        let cache_dir = dir.join("cache");
        let sock = dir.join("pager.sock");
        std::fs::create_dir_all(&blob_dir).unwrap();
        let backing = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
        let job = JobId::new(1, 9002);
        let daemon = PagerDaemon::new(PagerConfig::new(&cache_dir), backing).unwrap();
        daemon
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
        daemon.bind_unix(&sock).unwrap();
        guard.daemon = Some(daemon);

        let pager = Arc::new(
            WardenPagerBlobStore::connect_unix(
                job,
                &sock,
                WardenPagerBudget::default(),
                WardenPagerReconnectConfig::default(),
            )
            .unwrap(),
        );

        let _ = crate::runtime::ensure_host_initialized();
        let q = QuiescenceDomain::new();
        let thread = q.register();
        let (vfs, fs_ctx) = make_test_vfs(&q, &thread);

        let spec = |id, path: &str| VolumeMountSpec {
            volume_id: id,
            path: path.into(),
            read_only: false,
        };

        for specs in [
            vec![spec(1, "/mnt/v"), spec(2, "/mnt/v/sub")],
            vec![spec(1, "/mnt/v/sub"), spec(2, "/mnt/v")],
        ] {
            let err = MountedVolumes::mount_all(
                &vfs,
                &thread,
                fs_ctx,
                &specs,
                job,
                PlacementEpoch(1),
                Arc::clone(&pager),
            )
            .err()
            .expect("overlapping specs must fail in mount_all");
            assert!(err.to_string().contains("overlapping"), "{err}");
        }

        vfs.unpin_fs_context(&thread, fs_ctx);
        drop(pager);
        drop(guard);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn publish_and_release_clean_flushes_dir_lease_and_publishes_dirty_file() {
        use std::path::PathBuf;

        use rvisor_blob::{BlobStore, LocalDirStore};
        use rvisor_infra_volume::{
            ListenEndpoint, LocalWalVolumeLog, VolumeConfig, VolumeServer, VolumeServerHandle,
            VolumeService,
        };
        use rvisor_warden_volume::{OpenFlags, ROOT_INODE};
        use rvisor_worker_pager::{
            PagerConfig, PagerDaemon, SandboxRegistration, SocketVolumeRelayBackend,
        };

        struct Cleanup {
            pager: Option<PagerDaemon>,
            server: Option<VolumeServerHandle>,
            dir: PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Some(p) = self.pager.take() {
                    p.shutdown();
                }
                if let Some(s) = self.server.take() {
                    s.shutdown();
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-warden-vol-publish-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut cleanup = Cleanup {
            pager: None,
            server: None,
            dir: dir.clone(),
        };
        let blob_dir = dir.join("blobs");
        let vol_state = dir.join("vol-state");
        let cache_dir = dir.join("pager-cache");
        let sock = dir.join("pager.sock");
        std::fs::create_dir_all(&blob_dir).unwrap();
        let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
        let log = Arc::new(LocalWalVolumeLog::open(&vol_state).unwrap());
        let service = Arc::new(
            VolumeService::with_system_clock(Arc::clone(&store) as Arc<dyn BlobStore>, log)
                .unwrap(),
        );
        let volume_id = 42u64;
        service
            .create_volume(
                volume_id,
                VolumeConfig {
                    tenant_id: 1,
                    ..VolumeConfig::default()
                },
            )
            .unwrap();
        let server = VolumeServer::bind(
            ListenEndpoint::Tcp("127.0.0.1:0".into()),
            Arc::clone(&service),
        )
        .unwrap()
        .spawn();
        let vol_addr = server.bound_addr().to_string();
        cleanup.server = Some(server);

        let job = JobId::new(1, 9003);
        let pager_daemon = PagerDaemon::new(PagerConfig::new(&cache_dir), store)
            .unwrap()
            .with_volume_relay(Arc::new(
                SocketVolumeRelayBackend::parse(&vol_addr).unwrap(),
            ));
        pager_daemon
            .register_sandbox(
                SandboxRegistration::new(job, 1, PlacementEpoch(1))
                    .with_volume_allowlist(vec![volume_id]),
            )
            .unwrap();
        pager_daemon.bind_unix(&sock).unwrap();
        cleanup.pager = Some(pager_daemon);

        let pager = Arc::new(
            WardenPagerBlobStore::connect_unix(
                job,
                &sock,
                WardenPagerBudget::default(),
                WardenPagerReconnectConfig::default(),
            )
            .unwrap(),
        );
        let bridge = Arc::new(PagerVolumeBridge {
            pager: Arc::clone(&pager),
        });
        let relay = ReconnectAwareRelay::new(Arc::clone(&pager));
        let transport = Arc::new(RelayVolumeTransport::new(
            volume_id,
            move |vid, seq, frame| relay.call(vid, seq, frame),
        ));
        transport.handshake().unwrap();

        let shared_mount = Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(volume_id, job, PlacementEpoch(1)),
                transport,
                Arc::clone(&bridge),
                Arc::clone(&bridge),
            )
            .unwrap(),
        );

        let _ = crate::runtime::ensure_host_initialized();
        let q = QuiescenceDomain::new();
        let thread = q.register();
        let (vfs, fs_ctx) = make_test_vfs(&q, &thread);
        prepare_mountpoint_no_symlinks(&vfs, &thread, fs_ctx, "/mnt/vol").unwrap();
        let registry = VolumeFsRegistry::new();
        let handle = VolumeFs::mount_shared_at(
            &vfs,
            &thread,
            fs_ctx,
            b"/mnt/vol",
            Arc::clone(&shared_mount),
            MountFlags::EMPTY,
            VolumeFsConfig::default(),
            registry,
        )
        .unwrap();

        // Acquire a directory lease and create+write+close a file locally: zero open handles,
        // but an unpublished dirty inode and a held directory lease remain until quiesced.
        shared_mount.acquire_dir_lease(ROOT_INODE).unwrap();
        let attr = shared_mount
            .create(ROOT_INODE, "batched.bin", 0o644, 0, 0)
            .unwrap();
        let h = shared_mount
            .open(attr.inode, OpenFlags::READ_WRITE)
            .unwrap();
        shared_mount.write(h, 0, b"unpublished-until-stop").unwrap();
        shared_mount.close(h).unwrap();

        let before = shared_mount.export_mount_state();
        assert!(before.open_handles.is_empty());
        assert!(!before.held_dir_leases.is_empty());
        assert!(!before.dirty_inodes.is_empty());

        let volume_fs = Arc::clone(handle.volume_fs());
        let fs_id = volume_fs.filesystem().id().raw();
        let inner = MountedVolumesInner {
            mounts: vec![MountedVolumeInfo {
                volume_id,
                path: "/mnt/vol".into(),
                read_only: false,
                mount_handle: handle.mount_handle(),
                fs_id,
                volume_fs,
            }],
            recall_ctrl: Arc::new(RecallControl::new()),
            quiesced_after_commit: AtomicBool::new(false),
        };

        let entries = inner
            .publish_and_release_clean()
            .expect("publish_and_release_clean must flush dir lease and publish dirty inode");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].volume_id, volume_id);
        assert_eq!(entries[0].mount_path, "/mnt/vol");

        let after = shared_mount.export_mount_state();
        assert!(after.open_handles.is_empty());
        assert!(after.dirty_inodes.is_empty());
        assert!(after.held_file_leases.is_empty());
        assert!(after.held_dir_leases.is_empty());

        let remote = service
            .read_file_bytes(volume_id, attr.inode)
            .expect("published file must be readable on the volume service");
        assert_eq!(remote, b"unpublished-until-stop");

        let _ = handle.unmount(&vfs, &thread, fs_ctx);
        vfs.unpin_fs_context(&thread, fs_ctx);
        drop(inner);
        drop(shared_mount);
        drop(pager);
        drop(cleanup);
    }
}
