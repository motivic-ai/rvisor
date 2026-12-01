#![forbid(unsafe_code)]

//! Shared volume mounting over the sandbox's worker pager session (`rvisor-warden-volume`).
//!
//! Each sandbox gets its own [`VolumeFsRegistry`] and one background recall-polling thread
//! calling [`VolumeFs::poll_and_handle_recalls`] while volumes are mounted. Extent data and
//! volume RPCs share the sandbox's [`WardenPagerBlobStore`] session (replacing the private
//! [`PagerVolumeBridge`] once `rvisor-worker-pager` exports a public bridge).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_blob::{BlobId, BlobStore, VolumeMountSpec};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{MountFlags, S_IFDIR, S_IFLNK, S_IFMT, Vfs};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_volume::{
    BlobReader, BlobUploader, MountConfig, RelayVolumeTransport, SharedVolumeMount,
    VolumeClientError, VolumeFs, VolumeFsConfig, VolumeFsHandle, VolumeFsRegistry, VolumeMessage,
    VolumeRequest, VolumeRequestEnvelope,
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
    ) -> Result<Vec<u8>, PagerError>;

    fn reconnect_count(&self) -> u64;
}

impl VolumeRelayClient for Arc<WardenPagerBlobStore> {
    fn volume_relay_call(
        &self,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError> {
        WardenPagerBlobStore::volume_relay_call(self, volume_id, seq, payload)
    }

    fn reconnect_count(&self) -> u64 {
        WardenPagerBlobStore::reconnect_count(self)
    }
}

/// Requests that `SocketVolumeRelayBackend` authorizes without checking session ownership;
/// succeeding on them after a pager restart does not mean the volume session was reopened.
fn is_sessionless_volume_request(frame: &[u8]) -> bool {
    matches!(
        VolumeMessage::decode_frame(frame),
        Ok((
            _,
            VolumeMessage::Request(VolumeRequestEnvelope {
                request: VolumeRequest::PollRecalls { .. } | VolumeRequest::AnnouncePause { .. },
                ..
            })
        ))
    )
}

/// Tracks pager reconnects so an `Unauthorized` answer from a restarted pager (which dropped
/// in-memory `session_id` bindings) triggers one `VolumeSession` reopen instead of wedging on `EACCES`.
struct ReconnectAwareRelay<C> {
    client: C,
    last_ok_reconnects: AtomicU64,
}

impl<C: VolumeRelayClient> ReconnectAwareRelay<C> {
    fn new(client: C) -> Self {
        let initial = client.reconnect_count();
        Self {
            client,
            last_ok_reconnects: AtomicU64::new(initial),
        }
    }

    fn call(&self, volume_id: u64, seq: u64, frame: &[u8]) -> Result<Vec<u8>, VolumeClientError> {
        let reconnects_before = self.client.reconnect_count();
        match self.client.volume_relay_call(volume_id, seq, frame) {
            Ok(reply) => {
                if reconnects_before != self.last_ok_reconnects.load(Ordering::Acquire)
                    && !is_sessionless_volume_request(frame)
                {
                    self.last_ok_reconnects
                        .store(reconnects_before, Ordering::Release);
                }
                Ok(reply)
            }
            Err(PagerError::Unauthorized(msg)) => {
                let current = self.client.reconnect_count();
                let prev = self.last_ok_reconnects.swap(current, Ordering::AcqRel);
                if current != prev {
                    Err(VolumeClientError::Disconnected(msg))
                } else {
                    Err(VolumeClientError::PermissionDenied(msg))
                }
            }
            Err(other) => Err(map_relay_error(other)),
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    use rvisor_kernel_fs::{FdTable, OpenFlags, TmpFs, TmpFsConfig};
    use rvisor_kernel_table::QuiescenceDomain;
    use rvisor_kernel_task::TaskTables;
    use rvisor_warden_volume::VOLUME_PROTO_VERSION;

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

    struct FakeRelayClient {
        reconnects: AtomicU64,
        calls: AtomicUsize,
        responses: Mutex<VecDeque<Result<Vec<u8>, PagerError>>>,
    }

    impl FakeRelayClient {
        fn new(responses: Vec<Result<Vec<u8>, PagerError>>) -> Arc<Self> {
            Arc::new(Self {
                reconnects: AtomicU64::new(0),
                calls: AtomicUsize::new(0),
                responses: Mutex::new(responses.into()),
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
        ) -> Result<Vec<u8>, PagerError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra relay call")
        }

        fn reconnect_count(&self) -> u64 {
            self.reconnects.load(Ordering::Acquire)
        }
    }

    fn encode_request_frame(req: VolumeRequest) -> Vec<u8> {
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 7,
            seq: 1,
            request: req,
        })
        .encode_frame_version(VOLUME_PROTO_VERSION, 1)
        .unwrap()
    }

    #[test]
    fn reconnect_aware_relay_handles_transport_and_unauthorized_correctly() {
        let fake = FakeRelayClient::new(vec![
            Err(PagerError::Closed),
            Err(PagerError::Unauthorized("denied initially".into())),
            Err(PagerError::Unauthorized(
                "stale session after blob reconnect".into(),
            )),
            Err(PagerError::Unauthorized(
                "genuinely denied on reopen".into(),
            )),
            Ok(b"poll-ok".to_vec()),
            Err(PagerError::Unauthorized("stale session after poll".into())),
            Ok(b"open-ok".to_vec()),
            Err(PagerError::Unauthorized("denied after reopen".into())),
        ]);
        let relay = ReconnectAwareRelay::new(Arc::clone(&fake));

        // 1. Transport error is not resent and surfaces Disconnected.
        let err = relay.call(1, 1, b"frame").unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
        assert_eq!(fake.calls(), 1);

        // 2. Unauthorized without a counted reconnect stays PermissionDenied.
        let err = relay.call(1, 2, b"frame").unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );
        assert_eq!(fake.calls(), 2);

        // 3. Unauthorized after a counted reconnect is Disconnected once, then PermissionDenied.
        fake.bump_reconnect();
        let err = relay.call(1, 3, b"frame").unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");
        let err = relay.call(1, 4, b"frame").unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );
        assert_eq!(fake.calls(), 4);

        // 4. PollRecalls succeeding after a reconnect must not clear the pending reconnect for SessionOp.
        fake.bump_reconnect();
        let poll_frame = encode_request_frame(VolumeRequest::PollRecalls {
            volume_id: 1,
            job_id: JobId::new(1, 1),
        });
        assert_eq!(relay.call(1, 5, &poll_frame).unwrap(), b"poll-ok");
        let err = relay.call(1, 6, b"session-op").unwrap_err();
        assert!(matches!(err, VolumeClientError::Disconnected(_)), "{err:?}");

        // 5. Successful OpenSession / SessionOp advances the remembered counter, so later Unauthorized is PermissionDenied.
        let open_frame = encode_request_frame(VolumeRequest::OpenSession {
            volume_id: 1,
            job_id: JobId::new(1, 1),
            placement_epoch: PlacementEpoch(1),
            held_leases: Vec::new(),
        });
        assert_eq!(relay.call(1, 0, &open_frame).unwrap(), b"open-ok");
        let err = relay.call(1, 7, b"session-op").unwrap_err();
        assert!(
            matches!(err, VolumeClientError::PermissionDenied(_)),
            "{err:?}"
        );
        assert_eq!(fake.calls(), 8);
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
        use rvisor_blob::LocalDirStore;
        use rvisor_worker_pager::{PagerConfig, PagerDaemon, SandboxRegistration};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-warden-vol-overlap-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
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
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
