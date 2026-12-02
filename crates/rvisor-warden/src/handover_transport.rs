#![forbid(unsafe_code)]

//! Safe Linux Unix-socket `SCM_RIGHTS` handover transport and live blue-green
//! handover driver for `rvisor-warden` (M8 Roadmap Step 10, U1–U3).
//!
//! Uses `rustix::net::{sendmsg, recvmsg}` with `SendAncillaryMessage::ScmRights`
//! and `RecvAncillaryMessage::ScmRights` (`MSG_CMSG_CLOEXEC`) under
//! `#![forbid(unsafe_code)]`.

#[cfg(unix)]
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::io::{IoSlice, IoSliceMut, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
#[cfg(unix)]
use rvisor_blob::{BlobId, BlobStore};
#[cfg(unix)]
use rvisor_protocol::{JobId, PlacementEpoch};
#[cfg(unix)]
use rvisor_warden_data::{DataSessionSnapshot, HandoverRestoreResult, LeaseGuardian};
#[cfg(unix)]
use rvisor_warden_gpu::passthrough::BrokerTransport;
#[cfg(unix)]
use rvisor_warden_snapshot::{
    BlueHandoverCallbacks, BlueHandoverOutcome, CaptureOptions, CommittedSnapshot, CrashInjector,
    CrashPoint, ExtentPayloadDescriptor, ExternalFdDescriptor, ExternalFdKind,
    GreenHandoverCallbacks, GreenHandoverOutcome, HandoverEnvelope, HandoverError,
    HandoverMetadata, HandoverTransport, LeaseFence, MAX_HANDOVER_ENVELOPE_BYTES, MAX_HANDOVER_FDS,
    RestoreOptions, SnapshotManifest, TableImageDescriptor, run_blue_handover, run_green_handover,
};

#[cfg(unix)]
use crate::error::WardenError;
#[cfg(unix)]
use crate::fs_mount::SandboxFsConfig;
#[cfg(unix)]
use crate::gpu_handover::{
    BlueGpuHandoverState, CommittedGreenGpuState, EXTENT_LABEL_GPU_CHARDEV,
    EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE, GpuHandoverInlineMeta, GpuHandoverTransport,
    GreenGpuHandoverConfig, StagedGreenGpuState, cleanup_staged_green_gpu, commit_staged_green_gpu,
    prepare_blue_gpu_payload, retire_blue_gpu_after_commit, rollback_blue_gpu,
    stage_green_gpu_from_envelope,
};
#[cfg(unix)]
use crate::runtime::{LiveSnapshotter, PlatformBackend, RunningSandbox, now_unix_ms};
#[cfg(unix)]
use crate::snapshot::LiveRestoreInfo;

/// Extent payload label carrying an encoded [`DataSessionSnapshot`] inside a [`HandoverEnvelope`]
/// during M8 blue-green warden handover (additive, zero wire-format break).
#[cfg(unix)]
pub const DATA_SESSION_SNAPSHOT_EXTENT_LABEL: &str = "data_session_snapshot";

/// Maximum FDs sent per `sendmsg` ancillary batch (well below Linux's `SCM_MAX_FD` = 253).
#[cfg(unix)]
const MAX_SCM_BATCH_FDS: usize = 64;

/// Maximum payload size accepted from a transferred handover payload FD (512 MiB).
#[cfg(unix)]
pub const MAX_HANDOVER_PAYLOAD_FD_BYTES: usize = 512 * 1024 * 1024;

/// Continuation marker byte sent with follow-up `SCM_RIGHTS` batches when a
/// frame carries more than [`MAX_SCM_BATCH_FDS`] file descriptors.
#[cfg(unix)]
const FD_BATCH_CONTINUATION_BYTE: u8 = 0xFD;

/// Safe Unix-domain-socket [`HandoverTransport`] transferring framed handover
/// messages and `OwnedFd` batches via `SCM_RIGHTS`.
#[cfg(unix)]
pub struct UnixSocketHandoverTransport {
    stream: UnixStream,
}

#[cfg(unix)]
impl UnixSocketHandoverTransport {
    /// Wrap an already-connected `UnixStream` (from `UnixStream::pair`, `connect`, or `accept`).
    pub fn new(stream: UnixStream) -> Self {
        Self { stream }
    }

    /// Create a connected `(blue_end, green_end)` Unix socketpair transport.
    pub fn pair() -> Result<(Self, Self), HandoverError> {
        let (a, b) = UnixStream::pair().map_err(|e| {
            HandoverError::Transport(format!("failed to create UnixStream::pair: {e}"))
        })?;
        Ok((Self::new(a), Self::new(b)))
    }

    /// Borrow the underlying `UnixStream`.
    pub fn stream(&self) -> &UnixStream {
        &self.stream
    }

    fn send_with_fds(&mut self, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> Result<(), HandoverError> {
        let mut offset = 0usize;
        let mut fds_sent = false;
        while offset < bytes.len() {
            let iov = [IoSlice::new(&bytes[offset..])];
            let written = if !fds_sent && !fds.is_empty() {
                let mut cmsg_space =
                    vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(fds.len()))];
                let mut cmsg_buf = SendAncillaryBuffer::new(&mut cmsg_space);
                if !cmsg_buf.push(SendAncillaryMessage::ScmRights(fds)) {
                    return Err(HandoverError::Transport(
                        "failed to encode SCM_RIGHTS ancillary buffer".into(),
                    ));
                }
                let n = loop {
                    match sendmsg(&self.stream, &iov, &mut cmsg_buf, SendFlags::NOSIGNAL) {
                        Ok(n) => break n,
                        Err(rustix::io::Errno::INTR) => continue,
                        Err(e) => {
                            return Err(HandoverError::Transport(format!(
                                "sendmsg(SCM_RIGHTS) failed: {e}"
                            )));
                        }
                    }
                };
                fds_sent = true;
                n
            } else {
                let mut empty = SendAncillaryBuffer::default();
                loop {
                    match sendmsg(&self.stream, &iov, &mut empty, SendFlags::NOSIGNAL) {
                        Ok(n) => break n,
                        Err(rustix::io::Errno::INTR) => continue,
                        Err(e) => {
                            return Err(HandoverError::Transport(format!("sendmsg failed: {e}")));
                        }
                    }
                }
            };
            if written == 0 {
                return Err(HandoverError::Transport(
                    "peer closed Unix handover socket during send".into(),
                ));
            }
            offset += written;
        }
        Ok(())
    }

    fn recv_exact_collecting_fds(
        &mut self,
        buf: &mut [u8],
        fds_out: &mut Vec<OwnedFd>,
    ) -> Result<(), HandoverError> {
        let mut offset = 0usize;
        let mut cmsg_space =
            vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_SCM_BATCH_FDS))];
        while offset < buf.len() {
            let res = loop {
                let mut iov = [IoSliceMut::new(&mut buf[offset..])];
                let mut cmsg_buf = RecvAncillaryBuffer::new(&mut cmsg_space);
                match recvmsg(
                    &self.stream,
                    &mut iov,
                    &mut cmsg_buf,
                    RecvFlags::CMSG_CLOEXEC,
                ) {
                    Ok(res) => {
                        // Drain ancillary messages first so any FDs already installed
                        // in our FD table are wrapped in OwnedFd (and cleanly closed on error).
                        for msg in cmsg_buf.drain() {
                            if let RecvAncillaryMessage::ScmRights(iter) = msg {
                                for fd in iter {
                                    fds_out.push(fd);
                                }
                            }
                        }
                        if res.flags.contains(ReturnFlags::CTRUNC) {
                            return Err(HandoverError::Transport(
                                "recvmsg(SCM_RIGHTS) ancillary data truncated (MSG_CTRUNC)".into(),
                            ));
                        }
                        break res;
                    }
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(e) => {
                        return Err(HandoverError::Transport(format!(
                            "recvmsg(SCM_RIGHTS) failed: {e}"
                        )));
                    }
                }
            };

            if res.bytes == 0 {
                return Err(HandoverError::Transport(
                    "peer closed Unix handover socket during recv".into(),
                ));
            }
            offset += res.bytes;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl HandoverTransport for UnixSocketHandoverTransport {
    type Fd = OwnedFd;

    fn send_frame(&mut self, payload: &[u8], fds: &[Self::Fd]) -> Result<(), HandoverError> {
        if payload.len() > MAX_HANDOVER_ENVELOPE_BYTES {
            return Err(HandoverError::Protocol(format!(
                "handover frame exceeds max size: {} > {MAX_HANDOVER_ENVELOPE_BYTES}",
                payload.len()
            )));
        }
        if fds.len() > MAX_HANDOVER_FDS {
            return Err(HandoverError::Protocol(format!(
                "handover FD batch exceeds max size: {} > {MAX_HANDOVER_FDS}",
                fds.len()
            )));
        }

        let mut hdr = [0u8; 8];
        hdr[0..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[4..8].copy_from_slice(&(fds.len() as u32).to_le_bytes());

        let first_batch_len = fds.len().min(MAX_SCM_BATCH_FDS);
        let first_borrowed: Vec<BorrowedFd<'_>> =
            fds[..first_batch_len].iter().map(AsFd::as_fd).collect();
        self.send_with_fds(&hdr, &first_borrowed)?;

        // Send any remaining FDs in batches of up to MAX_SCM_BATCH_FDS.
        let mut cursor = first_batch_len;
        while cursor < fds.len() {
            let end = (cursor + MAX_SCM_BATCH_FDS).min(fds.len());
            let batch: Vec<BorrowedFd<'_>> = fds[cursor..end].iter().map(AsFd::as_fd).collect();
            self.send_with_fds(&[FD_BATCH_CONTINUATION_BYTE], &batch)?;
            cursor = end;
        }

        self.stream
            .write_all(payload)
            .map_err(|e| HandoverError::Transport(format!("write_all payload failed: {e}")))?;
        Ok(())
    }

    fn recv_frame(&mut self) -> Result<(Vec<u8>, Vec<Self::Fd>), HandoverError> {
        let mut hdr = [0u8; 8];
        let mut fds = Vec::new();
        self.recv_exact_collecting_fds(&mut hdr, &mut fds)?;

        let payload_len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let expected_fds = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;

        if payload_len > MAX_HANDOVER_ENVELOPE_BYTES {
            return Err(HandoverError::Protocol(format!(
                "incoming handover frame exceeds max size: {payload_len} > {MAX_HANDOVER_ENVELOPE_BYTES}"
            )));
        }
        if expected_fds > MAX_HANDOVER_FDS {
            return Err(HandoverError::Protocol(format!(
                "incoming handover FD count exceeds max size: {expected_fds} > {MAX_HANDOVER_FDS}"
            )));
        }

        // Read continuation markers for any additional SCM_RIGHTS batches.
        let extra_batches = expected_fds
            .saturating_sub(MAX_SCM_BATCH_FDS)
            .div_ceil(MAX_SCM_BATCH_FDS);
        for _ in 0..extra_batches {
            let mut marker = [0u8; 1];
            self.recv_exact_collecting_fds(&mut marker, &mut fds)?;
            if marker[0] != FD_BATCH_CONTINUATION_BYTE {
                return Err(HandoverError::Protocol(format!(
                    "invalid FD batch continuation byte: {:#x}",
                    marker[0]
                )));
            }
        }

        if fds.len() != expected_fds {
            return Err(HandoverError::Protocol(format!(
                "handover FD count mismatch: header declared {expected_fds}, received {}",
                fds.len()
            )));
        }

        let mut payload = vec![0u8; payload_len];
        self.stream
            .read_exact(&mut payload)
            .map_err(|e| HandoverError::Transport(format!("read_exact payload failed: {e}")))?;
        Ok((payload, fds))
    }

    fn close(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Create an anonymous, immediately-unlinked RAM-backed payload file descriptor
/// containing `bytes` positioned at offset `0`.
///
/// Uses `/dev/shm` (tmpfs on Linux) when writable and falls back to
/// `std::env::temp_dir()`. Because the directory entry is unlinked immediately
/// after creation, no file ever persists on disk and the FD transfers zero-copy
/// over `SCM_RIGHTS`.
#[cfg(unix)]
pub fn create_payload_fd(bytes: &[u8]) -> Result<OwnedFd, HandoverError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let filename = format!("rvisor-handover-{}-{seq}.bin", std::process::id());

    let shm = PathBuf::from("/dev/shm");
    let candidate_dirs = if shm.is_dir() {
        vec![shm, std::env::temp_dir()]
    } else {
        vec![std::env::temp_dir()]
    };

    let mut last_err = None;
    for dir in candidate_dirs {
        let path = dir.join(&filename);
        let mut file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                let _ = fs::remove_file(&path);
                file
            }
            Err(err) => {
                last_err = Some(err);
                continue;
            }
        };

        if let Err(err) = file
            .write_all(bytes)
            .and_then(|()| file.seek(SeekFrom::Start(0)))
        {
            last_err = Some(err);
            continue;
        }

        return Ok(OwnedFd::from(file));
    }

    Err(HandoverError::Transport(format!(
        "failed to create anonymous handover payload FD: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no writable temp dir".into())
    )))
}

/// Read the entire contents of a transferred payload FD from offset `0` without
/// consuming `fd`, verifying that its length matches `expected_len` and does
/// not exceed [`MAX_HANDOVER_PAYLOAD_FD_BYTES`].
#[cfg(unix)]
pub fn read_payload_fd(
    fd: &OwnedFd,
    label: &str,
    expected_len: usize,
) -> Result<Vec<u8>, HandoverError> {
    if expected_len > MAX_HANDOVER_PAYLOAD_FD_BYTES {
        return Err(HandoverError::Protocol(format!(
            "payload FD `{label}` expected length exceeds max size: {expected_len} > {MAX_HANDOVER_PAYLOAD_FD_BYTES}"
        )));
    }

    let cloned = fd
        .try_clone()
        .map_err(|e| HandoverError::Transport(format!("dup payload FD `{label}` failed: {e}")))?;
    let mut file = File::from(cloned);

    let actual_len = file
        .metadata()
        .map_err(|e| HandoverError::Transport(format!("stat payload FD `{label}` failed: {e}")))?
        .len();
    if actual_len != expected_len as u64 {
        return Err(HandoverError::PayloadLengthMismatch {
            label: label.to_owned(),
            expected: expected_len as u64,
            actual: usize::try_from(actual_len).unwrap_or(usize::MAX),
        });
    }

    file.seek(SeekFrom::Start(0))
        .map_err(|e| HandoverError::Transport(format!("seek payload FD `{label}` failed: {e}")))?;

    let mut buf = Vec::with_capacity(expected_len);
    file.take((expected_len as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| HandoverError::Transport(format!("read payload FD `{label}` failed: {e}")))?;

    if buf.len() != expected_len {
        return Err(HandoverError::PayloadLengthMismatch {
            label: label.to_owned(),
            expected: expected_len as u64,
            actual: buf.len(),
        });
    }
    Ok(buf)
}

// ===========================================================================
// Live Blue-Green Handover Driver (Integrating LiveSnapshotter + RunningSandbox)
// ===========================================================================

/// Configuration for the Blue side of a live blue-green handover.
#[cfg(unix)]
pub struct BlueLiveHandoverConfig {
    pub build_id: u32,
    pub min_compatible_build: u32,
    pub schema_epoch: u32,
    pub job_id: JobId,
    pub placement_epoch: PlacementEpoch,
    pub handover_id: u64,
    pub capture_options: CaptureOptions,
    /// Optional additional kernel table images to transfer via `SCM_RIGHTS`.
    pub table_images: Vec<(TableImageDescriptor, OwnedFd)>,
    /// External host FDs (console pipes, NIC, pager, etc.) to transfer via `SCM_RIGHTS`.
    pub external_fds: Vec<(ExternalFdDescriptor, OwnedFd)>,
}

/// Result returned by [`handover_live_sandbox_blue`].
#[cfg(unix)]
pub struct BlueLiveHandoverResult {
    pub outcome: BlueHandoverOutcome,
    pub committed_snapshot: Option<CommittedSnapshot>,
    /// Measured wall-clock duration of the stop-the-world handover window.
    pub stw_pause: Duration,
}

/// Perform a live blue-green handover from a running Blue sandbox to Green over
/// `transport`.
///
/// Uses [`LiveSnapshotter::snapshot_and_end`] so the guest stays stopped under
/// `StopTheWorldGuard` through the entire handover handshake:
/// - If Blue sends `Commit`, the `end` closure returns `true`, queuing `SIGKILL`
///   before the world resumes so Blue **never** executes past the handover point.
/// - If Green rejects or crashes strictly before `Commit`, the `end` closure
///   returns `false`, thawing Blue's live guest seamlessly with zero data loss.
#[cfg(unix)]
pub fn handover_live_sandbox_blue(
    snapshotter: &LiveSnapshotter,
    store: &Arc<dyn BlobStore>,
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut LeaseFence,
    injector: &CrashInjector,
    config: BlueLiveHandoverConfig,
) -> Result<BlueLiveHandoverResult, WardenError> {
    handover_live_sandbox_blue_with_data(
        snapshotter,
        store,
        transport,
        lease_fence,
        injector,
        config,
        None,
    )
}

/// Same as [`handover_live_sandbox_blue`], optionally attaching an encoded [`DataSessionSnapshot`]
/// (live held distributed leases, Ring cursors, and in-flight Queue claims) as an additive
/// anonymous payload FD (`label = DATA_SESSION_SNAPSHOT_EXTENT_LABEL`) inside `HandoverEnvelope`.
#[cfg(unix)]
pub fn handover_live_sandbox_blue_with_data(
    snapshotter: &LiveSnapshotter,
    store: &Arc<dyn BlobStore>,
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut LeaseFence,
    injector: &CrashInjector,
    config: BlueLiveHandoverConfig,
    data_snapshot: Option<&DataSessionSnapshot>,
) -> Result<BlueLiveHandoverResult, WardenError> {
    let encoded_data_snapshot = match data_snapshot {
        Some(snap) => Some(snap.encode().map_err(|e| {
            WardenError::Internal(format!("encode DataSessionSnapshot for handover: {e}"))
        })?),
        None => None,
    };
    let stw_start = Instant::now();

    // Honor `BlueBeforePrepare` before even stopping the world.
    if let Err(err) = injector.check(CrashPoint::BlueBeforePrepare) {
        transport.close();
        return Ok(BlueLiveHandoverResult {
            outcome: BlueHandoverOutcome {
                final_phase: rvisor_warden_snapshot::HandoverPhase::RolledBack,
                guest_owned_by_blue: true,
                commit_sent: false,
                ack_received: false,
                rolled_back: false,
                exited_without_thaw: false,
                error: Some(err),
            },
            committed_snapshot: None,
            stw_pause: stw_start.elapsed(),
        });
    }

    let BlueLiveHandoverConfig {
        build_id,
        min_compatible_build,
        schema_epoch,
        job_id,
        placement_epoch,
        handover_id,
        capture_options,
        table_images,
        external_fds,
    } = config;

    let mut table_images_opt = Some(table_images);
    let mut external_fds_opt = Some(external_fds);
    let mut data_snapshot_bytes_opt = encoded_data_snapshot;
    let mut outcome_slot: Option<BlueHandoverOutcome> = None;

    let committed = snapshotter.snapshot_and_end(store, capture_options, &mut |committed| {
        struct LiveBlueCallbacks<'a> {
            committed: &'a CommittedSnapshot,
            build_id: u32,
            min_compatible_build: u32,
            schema_epoch: u32,
            job_id: JobId,
            placement_epoch: PlacementEpoch,
            handover_id: u64,
            table_images: Option<Vec<(TableImageDescriptor, OwnedFd)>>,
            external_fds: Option<Vec<(ExternalFdDescriptor, OwnedFd)>>,
            data_snapshot_bytes: Option<Vec<u8>>,
        }

        impl BlueHandoverCallbacks<OwnedFd> for LiveBlueCallbacks<'_> {
            fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<OwnedFd>), HandoverError> {
                let mut fds: Vec<OwnedFd> = Vec::new();

                // 1. Pack the encoded SnapshotManifest into a zero-copy anonymous payload FD.
                let manifest_bytes = self
                    .committed
                    .manifest
                    .encode()
                    .map_err(HandoverError::from)?;
                let manifest_fd = create_payload_fd(&manifest_bytes)?;
                let manifest_fd_idx = fds.len() as u32;
                fds.push(manifest_fd);

                let mut extents = vec![ExtentPayloadDescriptor {
                    object_id: 0,
                    label: "snapshot_manifest".into(),
                    byte_len: manifest_bytes.len() as u64,
                    fd_index: manifest_fd_idx,
                    sha256: None,
                }];

                // 1b. Optionally attach an encoded DataSessionSnapshot payload FD.
                if let Some(data_bytes) = self.data_snapshot_bytes.take() {
                    let data_fd = create_payload_fd(&data_bytes)?;
                    let data_fd_idx = fds.len() as u32;
                    fds.push(data_fd);
                    extents.push(ExtentPayloadDescriptor {
                        object_id: 0,
                        label: DATA_SESSION_SNAPSHOT_EXTENT_LABEL.into(),
                        byte_len: data_bytes.len() as u64,
                        fd_index: data_fd_idx,
                        sha256: None,
                    });
                }

                // 2. Attach any table image FDs.
                let mut tables = Vec::new();
                if let Some(items) = self.table_images.take() {
                    for (mut desc, fd) in items {
                        desc.fd_index = fds.len() as u32;
                        fds.push(fd);
                        tables.push(desc);
                    }
                }

                // 3. Attach any external host FDs (console, pipes, NIC, pager, etc.).
                let mut ext_descs = Vec::new();
                if let Some(items) = self.external_fds.take() {
                    for (mut desc, fd) in items {
                        desc.fd_index = fds.len() as u32;
                        fds.push(fd);
                        ext_descs.push(desc);
                    }
                }

                let envelope = HandoverEnvelope {
                    metadata: HandoverMetadata {
                        build_id: self.build_id,
                        min_compatible_build: self.min_compatible_build,
                        schema_epoch: self.schema_epoch,
                        job_id: self.job_id,
                        placement_epoch: self.placement_epoch,
                        handover_id: self.handover_id,
                    },
                    tables,
                    extents,
                    external_fds: ext_descs,
                    manifest_id: Some(self.committed.manifest_id),
                    inline_payload: Vec::new(),
                    expected_fd_count: fds.len() as u32,
                };
                Ok((envelope, fds))
            }

            fn thaw_on_rollback(&mut self) {
                // `snapshot_and_end` thaws automatically when we return `false`.
            }

            fn exit_after_commit(&mut self) {
                // `snapshot_and_end` queues SIGKILL before unfreezing when we return `true`.
            }
        }

        let mut cb = LiveBlueCallbacks {
            committed,
            build_id,
            min_compatible_build,
            schema_epoch,
            job_id,
            placement_epoch,
            handover_id,
            table_images: table_images_opt.take(),
            external_fds: external_fds_opt.take(),
            data_snapshot_bytes: data_snapshot_bytes_opt.take(),
        };
        let out = run_blue_handover(transport, lease_fence, injector, &mut cb);
        let should_kill_blue = out.commit_sent;
        outcome_slot = Some(out);
        should_kill_blue
    })?;

    let stw_pause = stw_start.elapsed();
    let outcome = outcome_slot.ok_or_else(|| {
        WardenError::Internal("snapshot_and_end did not invoke handover closure".into())
    })?;

    Ok(BlueLiveHandoverResult {
        outcome,
        committed_snapshot: Some(committed),
        stw_pause,
    })
}

/// Configuration for the Green side of a live blue-green handover.
#[cfg(unix)]
pub struct GreenLiveHandoverConfig {
    pub green_build_id: u32,
    pub backend: PlatformBackend,
    pub restore_options: RestoreOptions,
}

/// Result returned by [`handover_live_sandbox_green`].
#[cfg(unix)]
pub struct GreenLiveHandoverResult {
    pub outcome: GreenHandoverOutcome,
    /// Resumed sandbox on Green (present iff `Commit` was received and restore succeeded).
    pub sandbox: Option<(RunningSandbox, LiveRestoreInfo)>,
    /// External FDs received via `SCM_RIGHTS` (console pipes, NIC, pager, etc.).
    pub external_fds: Vec<(ExternalFdDescriptor, OwnedFd)>,
    /// Extent/snapshot payloads received via `SCM_RIGHTS` payload FDs.
    pub extent_payloads: Vec<(ExtentPayloadDescriptor, Vec<u8>)>,
    /// Table image FDs received via `SCM_RIGHTS`.
    pub table_fds: Vec<(TableImageDescriptor, OwnedFd)>,
}

/// Extract and decode a [`DataSessionSnapshot`] transferred in `extent_payloads` under
/// [`DATA_SESSION_SNAPSHOT_EXTENT_LABEL`], if present.
#[cfg(unix)]
pub fn extract_data_session_snapshot(
    extent_payloads: &[(ExtentPayloadDescriptor, Vec<u8>)],
) -> Result<Option<DataSessionSnapshot>, HandoverError> {
    let Some((_, bytes)) = extent_payloads
        .iter()
        .find(|(desc, _)| desc.label == DATA_SESSION_SNAPSHOT_EXTENT_LABEL)
    else {
        return Ok(None);
    };
    DataSessionSnapshot::decode(bytes)
        .map(Some)
        .map_err(|e| HandoverError::InvalidEnvelope(format!("invalid DataSessionSnapshot: {e}")))
}

/// Extract a [`DataSessionSnapshot`] from `extent_payloads` (if present) and restore it into
/// `guardian` via [`DataSessionSnapshot::restore_handover`].
#[cfg(unix)]
pub fn restore_data_session_handover(
    extent_payloads: &[(ExtentPayloadDescriptor, Vec<u8>)],
    guardian: &LeaseGuardian,
    now: Instant,
    now_wall_ms: u64,
) -> Result<Option<HandoverRestoreResult>, HandoverError> {
    let Some(snapshot) = extract_data_session_snapshot(extent_payloads)? else {
        return Ok(None);
    };
    snapshot
        .restore_handover(guardian, now, now_wall_ms)
        .map(Some)
        .map_err(|e| HandoverError::Callback(format!("DataSessionSnapshot restore_handover: {e}")))
}

/// Additional Green-side data handover options for [`handover_live_sandbox_green_with_data`].
#[cfg(unix)]
pub struct GreenDataHandoverConfig {
    /// Filesystem/data mount configuration applied to the resumed Green sandbox.
    pub fs_config: SandboxFsConfig,
    /// Optional [`LeaseGuardian`] into which any transferred [`DataSessionSnapshot`] is restored
    /// via [`DataSessionSnapshot::restore_handover`].
    pub guardian: Option<Arc<LeaseGuardian>>,
    /// Wall-clock timestamp (Unix ms) used for expiry checks in `restore_handover`. Defaults to
    /// [`now_unix_ms()`] when `None`.
    pub now_wall_ms: Option<u64>,
}

/// Result returned by [`handover_live_sandbox_green_with_data`].
#[cfg(unix)]
pub struct GreenDataHandoverResult {
    pub handover: GreenLiveHandoverResult,
    /// Result of restoring the transferred [`DataSessionSnapshot`] via
    /// [`DataSessionSnapshot::restore_handover`], if both a snapshot and a `guardian` were present.
    pub data_restore: Option<HandoverRestoreResult>,
}

/// Perform the Green side of a live blue-green handover over `transport`.
///
/// Validates the incoming envelope, reads and verifies all transferred payload
/// FDs, checks manifest/build compatibility, sends `Ready`, and **only after**
/// receiving `Commit` resumes the live sandbox via
/// [`RunningSandbox::restore_on_backend`].
#[cfg(unix)]
pub fn handover_live_sandbox_green(
    store: &Arc<dyn BlobStore>,
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut LeaseFence,
    injector: &CrashInjector,
    config: GreenLiveHandoverConfig,
) -> GreenLiveHandoverResult {
    handover_live_sandbox_green_with_data(
        store,
        transport,
        lease_fence,
        injector,
        config,
        GreenDataHandoverConfig {
            fs_config: SandboxFsConfig::default(),
            guardian: None,
            now_wall_ms: None,
        },
    )
    .handover
}

/// Same as [`handover_live_sandbox_green`], restoring any transferred [`DataSessionSnapshot`]
/// into `data_config.guardian` via [`DataSessionSnapshot::restore_handover`] before sending
/// `Ready`.
///
/// **Fail-closed safety:** If any held distributed lease in the transferred
/// [`DataSessionSnapshot`] has already expired (or entered its safety stop margin) by
/// `now_wall_ms`, `restore_handover` trips `guardian.is_frozen()` and Green aborts handover
/// before `Ready` so Blue rolls back cleanly and Green never resumes with an expired lock.
#[cfg(unix)]
pub fn handover_live_sandbox_green_with_data(
    store: &Arc<dyn BlobStore>,
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut LeaseFence,
    injector: &CrashInjector,
    config: GreenLiveHandoverConfig,
    data_config: GreenDataHandoverConfig,
) -> GreenDataHandoverResult {
    struct LiveGreenCallbacks<'a> {
        store: &'a Arc<dyn BlobStore>,
        backend: PlatformBackend,
        restore_options: Option<RestoreOptions>,
        fs_config: Option<SandboxFsConfig>,
        guardian: Option<Arc<LeaseGuardian>>,
        now_wall_ms: Option<u64>,
        data_restore: Option<HandoverRestoreResult>,
        staged_manifest_id: Option<BlobId>,
        sandbox: Option<(RunningSandbox, LiveRestoreInfo)>,
        external_fds: Vec<(ExternalFdDescriptor, OwnedFd)>,
        extent_payloads: Vec<(ExtentPayloadDescriptor, Vec<u8>)>,
        table_fds: Vec<(TableImageDescriptor, OwnedFd)>,
    }

    impl GreenHandoverCallbacks<OwnedFd> for LiveGreenCallbacks<'_> {
        fn load_and_upgrade(
            &mut self,
            envelope: &HandoverEnvelope,
            fds: Vec<OwnedFd>,
        ) -> Result<(), HandoverError> {
            let manifest_id = envelope.manifest_id.ok_or_else(|| {
                HandoverError::InvalidEnvelope(
                    "live handover envelope is missing manifest_id".into(),
                )
            })?;

            // Verify manifest is readable and compatible before signalling Ready.
            let _manifest = SnapshotManifest::load(self.store.as_ref(), &manifest_id)
                .map_err(HandoverError::from)?;

            let mut fd_slots: Vec<Option<OwnedFd>> = fds.into_iter().map(Some).collect();

            let mut extents_out = Vec::with_capacity(envelope.extents.len());
            for desc in &envelope.extents {
                let fd = fd_slots
                    .get_mut(desc.fd_index as usize)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        HandoverError::InvalidEnvelope(format!(
                            "missing extent fd_index {}",
                            desc.fd_index
                        ))
                    })?;
                let expected_len = usize::try_from(desc.byte_len).map_err(|_| {
                    HandoverError::Protocol(format!(
                        "extent `{}` byte_len exceeds usize: {}",
                        desc.label, desc.byte_len
                    ))
                })?;
                let bytes = read_payload_fd(&fd, &desc.label, expected_len)?;
                extents_out.push((desc.clone(), bytes));
            }

            // If a DataSessionSnapshot was transferred and Green has a LeaseGuardian, restore it
            // via `restore_handover` BEFORE signalling Ready. Fail closed if any held lease has
            // already expired during handover.
            let data_restore = if let Some(ref guardian) = self.guardian {
                let wall_ms = self.now_wall_ms.unwrap_or_else(now_unix_ms);
                let res =
                    restore_data_session_handover(&extents_out, guardian, Instant::now(), wall_ms)?;
                if let Some(ref r) = res
                    && !r.expired_leases.is_empty()
                {
                    let expired_count = r.expired_leases.len();
                    self.data_restore = res;
                    return Err(HandoverError::Callback(format!(
                        "{expired_count} held data lease(s) expired during handover",
                    )));
                }
                res
            } else {
                None
            };

            let mut tables_out = Vec::with_capacity(envelope.tables.len());
            for desc in &envelope.tables {
                let fd = fd_slots
                    .get_mut(desc.fd_index as usize)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        HandoverError::InvalidEnvelope(format!(
                            "missing table fd_index {}",
                            desc.fd_index
                        ))
                    })?;
                tables_out.push((desc.clone(), fd));
            }

            let mut ext_out = Vec::with_capacity(envelope.external_fds.len());
            for desc in &envelope.external_fds {
                let fd = fd_slots
                    .get_mut(desc.fd_index as usize)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        HandoverError::InvalidEnvelope(format!(
                            "missing external fd_index {}",
                            desc.fd_index
                        ))
                    })?;
                ext_out.push((desc.clone(), fd));
            }

            self.data_restore = data_restore;
            self.staged_manifest_id = Some(manifest_id);
            self.extent_payloads = extents_out;
            self.table_fds = tables_out;
            self.external_fds = ext_out;
            Ok(())
        }

        fn resume_guest(&mut self) -> Result<(), HandoverError> {
            let manifest_id = self.staged_manifest_id.ok_or_else(|| {
                HandoverError::Callback("resume_guest called without staged manifest_id".into())
            })?;
            let opts = self.restore_options.take().ok_or_else(|| {
                HandoverError::Callback("resume_guest called more than once".into())
            })?;
            let fs_cfg = self.fs_config.take().unwrap_or_default();
            let (mut sandbox, info) = RunningSandbox::restore_on_backend_with_fs(
                self.backend,
                self.store,
                &manifest_id,
                opts,
                fs_cfg,
            )
            .map_err(|e| HandoverError::Callback(format!("Green restore failed: {e}")))?;
            if let Some(guardian) = self.guardian.as_ref()
                && sandbox.lease_guardian().is_none()
            {
                sandbox
                    .attach_lease_guardian(Arc::clone(guardian))
                    .map_err(|e| {
                        HandoverError::Callback(format!("Green attach_lease_guardian failed: {e}"))
                    })?;
            }
            self.sandbox = Some((sandbox, info));
            Ok(())
        }

        fn abort_staged(&mut self) {
            self.staged_manifest_id = None;
            self.external_fds.clear();
            self.extent_payloads.clear();
            self.table_fds.clear();
        }
    }

    let mut cb = LiveGreenCallbacks {
        store,
        backend: config.backend,
        restore_options: Some(config.restore_options),
        fs_config: Some(data_config.fs_config),
        guardian: data_config.guardian,
        now_wall_ms: data_config.now_wall_ms,
        data_restore: None,
        staged_manifest_id: None,
        sandbox: None,
        external_fds: Vec::new(),
        extent_payloads: Vec::new(),
        table_fds: Vec::new(),
    };

    let outcome = run_green_handover(
        transport,
        config.green_build_id,
        lease_fence,
        injector,
        &mut cb,
    );

    GreenDataHandoverResult {
        handover: GreenLiveHandoverResult {
            outcome,
            sandbox: cb.sandbox,
            external_fds: cb.external_fds,
            extent_payloads: cb.extent_payloads,
            table_fds: cb.table_fds,
        },
        data_restore: cb.data_restore,
    }
}

// ===========================================================================
// GPU-Aware Live Blue-Green Handover Driver (Step 13)
// ===========================================================================

/// Configuration for the Blue side of a GPU-aware live blue-green handover.
#[cfg(unix)]
pub struct BlueGpuLiveHandoverConfig {
    /// Base live sandbox handover configuration.
    pub base: BlueLiveHandoverConfig,
    /// Optional [`DataSessionSnapshot`] to attach alongside the GPU handover state.
    pub data_snapshot: Option<DataSessionSnapshot>,
    /// Raw Unix socket path bytes for the live `rvisor-warden-gpuio` broker.
    pub broker_socket_path: Vec<u8>,
    /// Timeout for quiescing Blue's GPU chardevs before exporting `"RVGH"` state.
    pub quiesce_timeout: Duration,
}

/// Perform a live blue-green sandbox handover with optional GPU broker & chardev
/// handover state (Step 13).
///
/// When `gpu_state` is `None`, encodes [`GpuHandoverInlineMeta::no_gpu`] into
/// `envelope.inline_payload` and behaves identically to
/// [`handover_live_sandbox_blue_with_data`].
///
/// When `gpu_state` is `Some`:
/// - Inside `prepare()` (while the guest is stopped under `StopTheWorldGuard`),
///   quiesces Blue's `NvidiaDeviceFile`, attaches the `"RVGH"` chardev handover
///   extent (`EXTENT_LABEL_GPU_CHARDEV`), exports `BackingRegistry::export_devices()`
///   FDs as `ExternalFdKind::CustomPipe` with `label = EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE`
///   and `logical_id = device_id`, and encodes `"RVGW"` [`GpuHandoverInlineMeta`]
///   into `envelope.inline_payload`.
/// - On rollback (`thaw_on_rollback`), resumes Blue's GPU chardevs via
///   `resume_after_aborted_handover()` without disrupting the live sandbox or
///   broker connection.
/// - On commit (`exit_after_commit`), calls `mark_handed_over()` on Blue's GPU
///   devices strictly BEFORE dropping them so dropping Blue never revokes Green's
///   active broker descriptors.
#[cfg(unix)]
pub fn handover_live_sandbox_blue_with_gpu<B: BrokerTransport + 'static>(
    snapshotter: &LiveSnapshotter,
    store: &Arc<dyn BlobStore>,
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut LeaseFence,
    injector: &CrashInjector,
    config: BlueGpuLiveHandoverConfig,
    mut gpu_state: Option<&mut BlueGpuHandoverState<B>>,
) -> Result<BlueLiveHandoverResult, WardenError> {
    let encoded_data_snapshot = match config.data_snapshot.as_ref() {
        Some(snap) => Some(snap.encode().map_err(|e| {
            WardenError::Internal(format!("encode DataSessionSnapshot for handover: {e}"))
        })?),
        None => None,
    };
    let stw_start = Instant::now();

    // Honor `BlueBeforePrepare` before even stopping the world.
    if let Err(err) = injector.check(CrashPoint::BlueBeforePrepare) {
        transport.close();
        return Ok(BlueLiveHandoverResult {
            outcome: BlueHandoverOutcome {
                final_phase: rvisor_warden_snapshot::HandoverPhase::RolledBack,
                guest_owned_by_blue: true,
                commit_sent: false,
                ack_received: false,
                rolled_back: false,
                exited_without_thaw: false,
                error: Some(err),
            },
            committed_snapshot: None,
            stw_pause: stw_start.elapsed(),
        });
    }

    let BlueGpuLiveHandoverConfig {
        base:
            BlueLiveHandoverConfig {
                build_id,
                min_compatible_build,
                schema_epoch,
                job_id,
                placement_epoch,
                handover_id,
                capture_options,
                table_images,
                external_fds,
            },
        data_snapshot: _,
        broker_socket_path,
        quiesce_timeout,
    } = config;

    let mut table_images_opt = Some(table_images);
    let mut external_fds_opt = Some(external_fds);
    let mut data_snapshot_bytes_opt = encoded_data_snapshot;
    let mut outcome_slot: Option<BlueHandoverOutcome> = None;

    let allow_gpu_dev_fds = gpu_state.is_some();
    let committed = snapshotter.snapshot_and_end_allowing_gpu_fds(
        store,
        capture_options,
        allow_gpu_dev_fds,
        &mut |committed| {
            struct LiveBlueGpuCallbacks<'a, 'b, B: BrokerTransport + 'static> {
                committed: &'a CommittedSnapshot,
                build_id: u32,
                min_compatible_build: u32,
                schema_epoch: u32,
                job_id: JobId,
                placement_epoch: PlacementEpoch,
                handover_id: u64,
                broker_socket_path: &'a [u8],
                quiesce_timeout: Duration,
                table_images: Option<Vec<(TableImageDescriptor, OwnedFd)>>,
                external_fds: Option<Vec<(ExternalFdDescriptor, OwnedFd)>>,
                data_snapshot_bytes: Option<Vec<u8>>,
                gpu_state: Option<&'b mut BlueGpuHandoverState<B>>,
            }

            impl<B: BrokerTransport + 'static> BlueHandoverCallbacks<OwnedFd>
                for LiveBlueGpuCallbacks<'_, '_, B>
            {
                fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<OwnedFd>), HandoverError> {
                    let mut fds: Vec<OwnedFd> = Vec::new();

                    // 1. Pack the encoded SnapshotManifest into a zero-copy anonymous payload FD.
                    let manifest_bytes = self
                        .committed
                        .manifest
                        .encode()
                        .map_err(HandoverError::from)?;
                    let manifest_fd = create_payload_fd(&manifest_bytes)?;
                    let manifest_fd_idx = u32::try_from(fds.len()).map_err(|_| {
                        HandoverError::Protocol("handover FD count overflows u32".into())
                    })?;
                    fds.push(manifest_fd);

                    let mut extents = vec![ExtentPayloadDescriptor {
                        object_id: 0,
                        label: "snapshot_manifest".into(),
                        byte_len: manifest_bytes.len() as u64,
                        fd_index: manifest_fd_idx,
                        sha256: None,
                    }];

                    // 1b. Optionally attach an encoded DataSessionSnapshot payload FD.
                    if let Some(data_bytes) = self.data_snapshot_bytes.take() {
                        let data_fd = create_payload_fd(&data_bytes)?;
                        let data_fd_idx = u32::try_from(fds.len()).map_err(|_| {
                            HandoverError::Protocol("handover FD count overflows u32".into())
                        })?;
                        fds.push(data_fd);
                        extents.push(ExtentPayloadDescriptor {
                            object_id: 0,
                            label: DATA_SESSION_SNAPSHOT_EXTENT_LABEL.into(),
                            byte_len: data_bytes.len() as u64,
                            fd_index: data_fd_idx,
                            sha256: None,
                        });
                    }

                    // 2. Attach any table image FDs.
                    let mut tables = Vec::new();
                    if let Some(items) = self.table_images.take() {
                        for (mut desc, fd) in items {
                            desc.fd_index = u32::try_from(fds.len()).map_err(|_| {
                                HandoverError::Protocol("handover FD count overflows u32".into())
                            })?;
                            fds.push(fd);
                            tables.push(desc);
                        }
                    }

                    // 3. Attach any caller-supplied external host FDs (console, pipes, NIC, pager).
                    let mut ext_descs = Vec::new();
                    if let Some(items) = self.external_fds.take() {
                        for (mut desc, fd) in items {
                            desc.fd_index = u32::try_from(fds.len()).map_err(|_| {
                                HandoverError::Protocol("handover FD count overflows u32".into())
                            })?;
                            fds.push(fd);
                            ext_descs.push(desc);
                        }
                    }

                    // 4. Attach optional GPU chardev handover state ("RVGH") + GPU backing device FDs
                    //    + "RVGW" inline metadata.
                    let inline_payload = if let Some(ref mut state) = self.gpu_state {
                        let (payload, _exported) = prepare_blue_gpu_payload(
                            state,
                            self.broker_socket_path,
                            self.quiesce_timeout,
                            &mut fds,
                            &mut extents,
                            &mut ext_descs,
                        )?;
                        payload
                    } else {
                        GpuHandoverInlineMeta::no_gpu().encode()?
                    };

                    let expected_fd_count = u32::try_from(fds.len()).map_err(|_| {
                        HandoverError::Protocol("handover expected FD count overflows u32".into())
                    })?;

                    let envelope = HandoverEnvelope {
                        metadata: HandoverMetadata {
                            build_id: self.build_id,
                            min_compatible_build: self.min_compatible_build,
                            schema_epoch: self.schema_epoch,
                            job_id: self.job_id,
                            placement_epoch: self.placement_epoch,
                            handover_id: self.handover_id,
                        },
                        tables,
                        extents,
                        external_fds: ext_descs,
                        manifest_id: Some(self.committed.manifest_id),
                        inline_payload,
                        expected_fd_count,
                    };
                    Ok((envelope, fds))
                }

                fn thaw_on_rollback(&mut self) {
                    if let Some(ref mut state) = self.gpu_state {
                        rollback_blue_gpu(state);
                    }
                    // `snapshot_and_end` thaws automatically when we return `false`.
                }

                fn exit_after_commit(&mut self) {
                    if let Some(ref mut state) = self.gpu_state {
                        retire_blue_gpu_after_commit(state);
                    }
                    // `snapshot_and_end` queues SIGKILL before unfreezing when we return `true`.
                }
            }

            impl<B: BrokerTransport + 'static> Drop for LiveBlueGpuCallbacks<'_, '_, B> {
                fn drop(&mut self) {
                    if let Some(ref mut state) = self.gpu_state {
                        rollback_blue_gpu(state);
                    }
                }
            }

            let mut cb = LiveBlueGpuCallbacks {
                committed,
                build_id,
                min_compatible_build,
                schema_epoch,
                job_id,
                placement_epoch,
                handover_id,
                broker_socket_path: &broker_socket_path,
                quiesce_timeout,
                table_images: table_images_opt.take(),
                external_fds: external_fds_opt.take(),
                data_snapshot_bytes: data_snapshot_bytes_opt.take(),
                gpu_state: gpu_state.as_deref_mut(),
            };
            let out = run_blue_handover(transport, lease_fence, injector, &mut cb);
            let should_kill_blue = out.commit_sent;
            outcome_slot = Some(out);
            should_kill_blue
        },
    )?;

    let stw_pause = stw_start.elapsed();
    let outcome = outcome_slot.ok_or_else(|| {
        WardenError::Internal("snapshot_and_end did not invoke handover closure".into())
    })?;

    Ok(BlueLiveHandoverResult {
        outcome,
        committed_snapshot: Some(committed),
        stw_pause,
    })
}

/// Configuration for the Green side of a GPU-aware live blue-green handover.
#[cfg(unix)]
pub struct GreenGpuLiveHandoverConfig<'a, B: GpuHandoverTransport> {
    /// Base live sandbox handover configuration.
    pub base: GreenLiveHandoverConfig,
    /// Data-plane handover configuration (FS mounts + optional `LeaseGuardian`).
    pub data: GreenDataHandoverConfig,
    /// Optional GPU handover staging configuration.
    ///
    /// Required when the incoming envelope carries `has_gpu == true`; may be `None`
    /// for a non-GPU sandbox (an envelope carrying GPU state when `gpu` is `None`
    /// is rejected fail-closed before `Ready`).
    pub gpu: Option<GreenGpuHandoverConfig<'a, B>>,
}

/// Result returned by [`handover_live_sandbox_green_with_gpu`].
#[cfg(unix)]
pub struct GreenGpuLiveHandoverResult<B: BrokerTransport + 'static> {
    /// Live sandbox handover result (outcome, resumed `RunningSandbox`, non-GPU FDs/extents).
    pub handover: GreenLiveHandoverResult,
    /// Result of restoring any transferred [`DataSessionSnapshot`].
    pub data_restore: Option<HandoverRestoreResult>,
    /// Committed active GPU state (present iff `Commit` succeeded and GPU config was supplied).
    pub gpu_committed: Option<CommittedGreenGpuState<B>>,
    /// `true` if `abort_staged` ran on pre-commit failure, rejection, or crash.
    pub aborted: bool,
}

/// Perform the Green side of a GPU-aware live blue-green handover over `transport`
/// (Step 13).
///
/// - During `load_and_upgrade()`: validates the manifest, stages any incoming GPU
///   handover payload (`"RVGW"` inline metadata, `"RVGH"` chardev state,
///   `EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE` backing FDs imported into Green's
///   `BackingRegistry`, standby broker attachment, and `NvidiaDeviceFile` installed
///   strictly in `BrokerRole::Standby`), and restores any `DataSessionSnapshot`.
/// - During `resume_guest()` (only after receiving `Commit`): promotes Green's
///   standby broker connection to active (`commit_broker_active`, advancing broker
///   epoch) and restores/resumes the live sandbox via
///   [`RunningSandbox::restore_on_backend_with_fs`].
/// - During `abort_staged()` or on any panic/early drop before commit: cleans up
///   staged GPU devices (`mark_handed_over()` strictly before drop), unregisters
///   imported backing device IDs, and releases all staged resources without
///   affecting Blue's active broker.
#[cfg(unix)]
pub fn handover_live_sandbox_green_with_gpu<B: GpuHandoverTransport>(
    store: &Arc<dyn BlobStore>,
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut LeaseFence,
    injector: &CrashInjector,
    config: GreenGpuLiveHandoverConfig<'_, B>,
) -> GreenGpuLiveHandoverResult<B> {
    struct LiveGreenGpuCallbacks<'a, 'b, B: GpuHandoverTransport> {
        store: &'a Arc<dyn BlobStore>,
        backend: PlatformBackend,
        restore_options: Option<RestoreOptions>,
        fs_config: Option<SandboxFsConfig>,
        guardian: Option<Arc<LeaseGuardian>>,
        now_wall_ms: Option<u64>,
        gpu_config: Option<GreenGpuHandoverConfig<'b, B>>,
        staged_gpu: Option<StagedGreenGpuState<B>>,
        gpu_committed: Option<CommittedGreenGpuState<B>>,
        data_restore: Option<HandoverRestoreResult>,
        staged_manifest_id: Option<BlobId>,
        sandbox: Option<(RunningSandbox, LiveRestoreInfo)>,
        external_fds: Vec<(ExternalFdDescriptor, OwnedFd)>,
        extent_payloads: Vec<(ExtentPayloadDescriptor, Vec<u8>)>,
        table_fds: Vec<(TableImageDescriptor, OwnedFd)>,
        aborted: bool,
    }

    impl<B: GpuHandoverTransport> LiveGreenGpuCallbacks<'_, '_, B> {
        fn cleanup_staged(&mut self) {
            if let Some(staged_gpu) = self.staged_gpu.take() {
                let backing_reg = self
                    .gpu_config
                    .as_ref()
                    .and_then(|c| c.backing_registry.as_ref());
                cleanup_staged_green_gpu(staged_gpu, backing_reg);
            }
            self.staged_manifest_id = None;
            self.external_fds.clear();
            self.extent_payloads.clear();
            self.table_fds.clear();
        }
    }

    impl<B: GpuHandoverTransport> Drop for LiveGreenGpuCallbacks<'_, '_, B> {
        fn drop(&mut self) {
            self.cleanup_staged();
        }
    }

    impl<B: GpuHandoverTransport> GreenHandoverCallbacks<OwnedFd> for LiveGreenGpuCallbacks<'_, '_, B> {
        fn load_and_upgrade(
            &mut self,
            envelope: &HandoverEnvelope,
            fds: Vec<OwnedFd>,
        ) -> Result<(), HandoverError> {
            let manifest_id = envelope.manifest_id.ok_or_else(|| {
                HandoverError::InvalidEnvelope(
                    "live handover envelope is missing manifest_id".into(),
                )
            })?;

            // Verify manifest is readable and compatible before signalling Ready.
            let _manifest = SnapshotManifest::load(self.store.as_ref(), &manifest_id)
                .map_err(HandoverError::from)?;

            let mut fd_slots: Vec<Option<OwnedFd>> = fds.into_iter().map(Some).collect();

            // 1. Stage optional GPU handover state (consuming only the GPU extent and
            //    GPU backing-device FD slots from `fd_slots`). Store `self.staged_gpu`
            //    immediately so any subsequent error or panic cleans up via `Drop`.
            if let Some(ref mut gpu_cfg) = self.gpu_config {
                let staged_gpu =
                    stage_green_gpu_from_envelope(gpu_cfg, envelope, &mut fd_slots, true)?;
                self.staged_gpu = Some(staged_gpu);
            } else {
                if !envelope.inline_payload.is_empty() {
                    let meta = GpuHandoverInlineMeta::decode(&envelope.inline_payload)?;
                    if meta.has_gpu {
                        return Err(HandoverError::Callback(
                            "envelope carries GPU handover state, but Green has no GreenGpuHandoverConfig"
                                .into(),
                        ));
                    }
                }
                if envelope
                    .extents
                    .iter()
                    .any(|e| e.label == EXTENT_LABEL_GPU_CHARDEV)
                    || envelope
                        .external_fds
                        .iter()
                        .any(|e| e.label == EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE)
                {
                    return Err(HandoverError::InvalidEnvelope(
                        "envelope carries GPU handover payloads, but Green has no GreenGpuHandoverConfig"
                            .into(),
                    ));
                }
            }

            // 2. Read all non-GPU extent payloads.
            let mut extents_out = Vec::with_capacity(envelope.extents.len());
            for desc in &envelope.extents {
                if desc.label == EXTENT_LABEL_GPU_CHARDEV {
                    continue;
                }
                let fd = fd_slots
                    .get_mut(desc.fd_index as usize)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        HandoverError::InvalidEnvelope(format!(
                            "missing extent fd_index {}",
                            desc.fd_index
                        ))
                    })?;
                let expected_len = usize::try_from(desc.byte_len).map_err(|_| {
                    HandoverError::Protocol(format!(
                        "extent `{}` byte_len exceeds usize: {}",
                        desc.label, desc.byte_len
                    ))
                })?;
                let bytes = read_payload_fd(&fd, &desc.label, expected_len)?;
                extents_out.push((desc.clone(), bytes));
            }

            // 3. Restore any transferred DataSessionSnapshot before signalling Ready.
            let data_restore = if let Some(ref guardian) = self.guardian {
                let wall_ms = self.now_wall_ms.unwrap_or_else(now_unix_ms);
                let res =
                    restore_data_session_handover(&extents_out, guardian, Instant::now(), wall_ms)?;
                if let Some(ref r) = res
                    && !r.expired_leases.is_empty()
                {
                    let expired_count = r.expired_leases.len();
                    self.data_restore = res;
                    return Err(HandoverError::Callback(format!(
                        "{expired_count} held data lease(s) expired during handover",
                    )));
                }
                res
            } else {
                None
            };

            // 4. Collect table FDs.
            let mut tables_out = Vec::with_capacity(envelope.tables.len());
            for desc in &envelope.tables {
                let fd = fd_slots
                    .get_mut(desc.fd_index as usize)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        HandoverError::InvalidEnvelope(format!(
                            "missing table fd_index {}",
                            desc.fd_index
                        ))
                    })?;
                tables_out.push((desc.clone(), fd));
            }

            // 5. Collect all non-GPU external FDs.
            let mut ext_out = Vec::with_capacity(envelope.external_fds.len());
            for desc in &envelope.external_fds {
                if desc.kind == ExternalFdKind::CustomPipe
                    && desc.label == EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE
                {
                    continue;
                }
                let fd = fd_slots
                    .get_mut(desc.fd_index as usize)
                    .and_then(Option::take)
                    .ok_or_else(|| {
                        HandoverError::InvalidEnvelope(format!(
                            "missing external fd_index {}",
                            desc.fd_index
                        ))
                    })?;
                ext_out.push((desc.clone(), fd));
            }

            self.data_restore = data_restore;
            self.staged_manifest_id = Some(manifest_id);
            self.extent_payloads = extents_out;
            self.table_fds = tables_out;
            self.external_fds = ext_out;
            Ok(())
        }

        fn resume_guest(&mut self) -> Result<(), HandoverError> {
            let manifest_id = self.staged_manifest_id.ok_or_else(|| {
                HandoverError::Callback("resume_guest called without staged manifest_id".into())
            })?;
            let opts = self.restore_options.take().ok_or_else(|| {
                HandoverError::Callback("resume_guest called more than once".into())
            })?;
            let fs_cfg = self.fs_config.take().unwrap_or_default();

            // Promote Green's standby GPU broker connection to Active BEFORE resuming the
            // guest so the resumed guest never observes a Standby broker.
            if let Some(staged_gpu) = self.staged_gpu.take() {
                let backing_reg = self
                    .gpu_config
                    .as_ref()
                    .and_then(|c| c.backing_registry.as_ref());
                let committed = commit_staged_green_gpu(staged_gpu, backing_reg)?;
                self.gpu_committed = Some(committed);
            }

            let (mut sandbox, info) = RunningSandbox::restore_on_backend_with_fs(
                self.backend,
                self.store,
                &manifest_id,
                opts,
                fs_cfg,
            )
            .map_err(|e| HandoverError::Callback(format!("Green restore failed: {e}")))?;
            if let Some(guardian) = self.guardian.as_ref()
                && sandbox.lease_guardian().is_none()
            {
                sandbox
                    .attach_lease_guardian(Arc::clone(guardian))
                    .map_err(|e| {
                        HandoverError::Callback(format!("Green attach_lease_guardian failed: {e}"))
                    })?;
            }
            self.sandbox = Some((sandbox, info));
            Ok(())
        }

        fn abort_staged(&mut self) {
            self.cleanup_staged();
            self.aborted = true;
        }
    }

    let green_build_id = config.base.green_build_id;
    let mut cb = LiveGreenGpuCallbacks {
        store,
        backend: config.base.backend,
        restore_options: Some(config.base.restore_options),
        fs_config: Some(config.data.fs_config),
        guardian: config.data.guardian,
        now_wall_ms: config.data.now_wall_ms,
        gpu_config: config.gpu,
        staged_gpu: None,
        gpu_committed: None,
        data_restore: None,
        staged_manifest_id: None,
        sandbox: None,
        external_fds: Vec::new(),
        extent_payloads: Vec::new(),
        table_fds: Vec::new(),
        aborted: false,
    };

    let outcome = run_green_handover(transport, green_build_id, lease_fence, injector, &mut cb);

    GreenGpuLiveHandoverResult {
        handover: GreenLiveHandoverResult {
            outcome,
            sandbox: cb.sandbox.take(),
            external_fds: std::mem::take(&mut cb.external_fds),
            extent_payloads: std::mem::take(&mut cb.extent_payloads),
            table_fds: std::mem::take(&mut cb.table_fds),
        },
        data_restore: cb.data_restore.take(),
        gpu_committed: cb.gpu_committed.take(),
        aborted: cb.aborted,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use super::*;

    #[test]
    fn recv_frame_rejects_fd_count_mismatch() {
        // Case 1: header declares 2 FDs, peer sends only 1 FD.
        let (mut tx, mut rx) = UnixSocketHandoverTransport::pair().expect("pair");
        let fd = create_payload_fd(b"fd-payload").expect("create_payload_fd");
        let payload = b"hello";
        let mut hdr = [0u8; 8];
        hdr[0..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr[4..8].copy_from_slice(&2u32.to_le_bytes());
        tx.send_with_fds(&hdr, &[fd.as_fd()])
            .expect("send header with 1 fd");
        tx.stream.write_all(payload).expect("write payload");

        let err = rx
            .recv_frame()
            .expect_err("must reject fewer FDs than declared");
        assert!(
            matches!(err, HandoverError::Protocol(ref msg) if msg.contains("FD count mismatch")),
            "expected Protocol FD count mismatch error, got {err:?}"
        );

        // Case 2: header declares 0 FDs, peer attaches 1 FD.
        let (mut tx2, mut rx2) = UnixSocketHandoverTransport::pair().expect("pair");
        let mut hdr2 = [0u8; 8];
        hdr2[0..4].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        hdr2[4..8].copy_from_slice(&0u32.to_le_bytes());
        tx2.send_with_fds(&hdr2, &[fd.as_fd()])
            .expect("send header with unexpected fd");
        tx2.stream.write_all(payload).expect("write payload");

        let err2 = rx2
            .recv_frame()
            .expect_err("must reject more FDs than declared");
        assert!(
            matches!(err2, HandoverError::Protocol(ref msg) if msg.contains("FD count mismatch")),
            "expected Protocol FD count mismatch error, got {err2:?}"
        );
    }

    #[test]
    fn read_payload_fd_rejects_size_mismatch_and_oversized() {
        let fd = create_payload_fd(b"0123456789abcdef").expect("create_payload_fd");

        // Larger expected_len than actual file length.
        let err_short = read_payload_fd(&fd, "too_short", 32).expect_err("must reject short FD");
        assert!(
            matches!(
                err_short,
                HandoverError::PayloadLengthMismatch {
                    expected: 32,
                    actual: 16,
                    ..
                }
            ),
            "expected PayloadLengthMismatch(32 vs 16), got {err_short:?}"
        );

        // Smaller expected_len than actual file length.
        let err_long = read_payload_fd(&fd, "too_long", 8).expect_err("must reject long FD");
        assert!(
            matches!(
                err_long,
                HandoverError::PayloadLengthMismatch {
                    expected: 8,
                    actual: 16,
                    ..
                }
            ),
            "expected PayloadLengthMismatch(8 vs 16), got {err_long:?}"
        );

        // Oversized expected_len must fail immediately without allocating.
        let err_max = read_payload_fd(&fd, "oversized", MAX_HANDOVER_PAYLOAD_FD_BYTES + 1)
            .expect_err("must reject expected_len above MAX_HANDOVER_PAYLOAD_FD_BYTES");
        assert!(
            matches!(err_max, HandoverError::Protocol(ref msg) if msg.contains("exceeds max size")),
            "expected Protocol max-size error, got {err_max:?}"
        );

        let err_usize_max = read_payload_fd(&fd, "usize_max", usize::MAX)
            .expect_err("must reject usize::MAX without allocating");
        assert!(
            matches!(err_usize_max, HandoverError::Protocol(_)),
            "expected Protocol error for usize::MAX, got {err_usize_max:?}"
        );
    }

    #[test]
    fn create_payload_fd_is_unlinked_0600_rw_and_round_trips() {
        let payload = b"m8-handover-payload-roundtrip-check";
        let fd = create_payload_fd(payload).expect("create_payload_fd");

        // Verify permissions are 0o600 and the inode is already unlinked (nlink == 0).
        let mut file = File::from(fd.try_clone().expect("try_clone"));
        let meta = file.metadata().expect("metadata");
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o600,
            "payload FD must be created with 0o600 permissions"
        );
        assert_eq!(meta.nlink(), 0, "payload FD must be immediately unlinked");
        assert_eq!(meta.len(), payload.len() as u64);

        // Verify exact round-trip contents.
        let round_tripped = read_payload_fd(&fd, "roundtrip", payload.len()).expect("read_payload");
        assert_eq!(round_tripped.as_slice(), payload);

        // Verify the FD is writable as well as readable.
        file.seek(SeekFrom::End(0)).expect("seek end");
        file.write_all(b"!").expect("write to payload FD");
        let updated = read_payload_fd(&fd, "updated", payload.len() + 1).expect("read updated");
        assert_eq!(&updated[..payload.len()], payload);
        assert_eq!(updated[payload.len()], b'!');
    }

    #[test]
    fn unix_socket_commit_boundary_crashes_have_zero_orphan_and_zero_split_brain() {
        struct NoopBlue {
            handover_id: u64,
            epoch: u64,
            thawed: bool,
            exited: bool,
        }

        impl BlueHandoverCallbacks<OwnedFd> for NoopBlue {
            fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<OwnedFd>), HandoverError> {
                Ok((
                    HandoverEnvelope {
                        metadata: HandoverMetadata {
                            build_id: 1,
                            min_compatible_build: 1,
                            schema_epoch: 1,
                            job_id: JobId::new(1, 900),
                            placement_epoch: PlacementEpoch(self.epoch),
                            handover_id: self.handover_id,
                        },
                        tables: Vec::new(),
                        extents: Vec::new(),
                        external_fds: Vec::new(),
                        manifest_id: None,
                        inline_payload: Vec::new(),
                        expected_fd_count: 0,
                    },
                    Vec::new(),
                ))
            }

            fn thaw_on_rollback(&mut self) {
                self.thawed = true;
            }

            fn exit_after_commit(&mut self) {
                self.exited = true;
            }
        }

        struct NoopGreen {
            resumed: bool,
            aborted: bool,
        }

        impl GreenHandoverCallbacks<OwnedFd> for NoopGreen {
            fn load_and_upgrade(
                &mut self,
                _envelope: &HandoverEnvelope,
                _fds: Vec<OwnedFd>,
            ) -> Result<(), HandoverError> {
                Ok(())
            }

            fn resume_guest(&mut self) -> Result<(), HandoverError> {
                self.resumed = true;
                Ok(())
            }

            fn abort_staged(&mut self) {
                self.aborted = true;
            }
        }

        for iter in 0..32u64 {
            for point in [
                CrashPoint::GreenAfterReadyBeforeCommit,
                CrashPoint::GreenAfterCommitBeforeAck,
                CrashPoint::BlueAfterCommitBeforeExit,
            ] {
                let (mut blue_tx, mut green_tx) =
                    UnixSocketHandoverTransport::pair().expect("pair");
                let injector = CrashInjector::at(point);
                let green_inj = injector.clone();
                let green_handle = std::thread::spawn(move || {
                    let mut fence = LeaseFence::new(PlacementEpoch(100));
                    let mut cb = NoopGreen {
                        resumed: false,
                        aborted: false,
                    };
                    let out = run_green_handover(&mut green_tx, 2, &mut fence, &green_inj, &mut cb);
                    (out, cb.resumed, cb.aborted)
                });

                let mut blue_fence = LeaseFence::new(PlacementEpoch(100));
                let mut blue_cb = NoopBlue {
                    handover_id: 50_000 + iter * 4 + point as u64,
                    epoch: 100,
                    thawed: false,
                    exited: false,
                };
                let blue_out =
                    run_blue_handover(&mut blue_tx, &mut blue_fence, &injector, &mut blue_cb);
                let (green_out, green_resumed, _green_aborted) =
                    green_handle.join().expect("green thread");

                assert!(
                    blue_out.guest_owned_by_blue ^ green_out.guest_owned_by_green,
                    "iter={iter} {point:?}: blue_owns={}, green_owns={}",
                    blue_out.guest_owned_by_blue,
                    green_out.guest_owned_by_green
                );
                if point.is_post_commit() {
                    assert!(
                        !blue_out.guest_owned_by_blue
                            && blue_out.commit_sent
                            && blue_cb.exited
                            && !blue_cb.thawed
                    );
                    assert!(green_out.guest_owned_by_green && green_out.resumed && green_resumed);
                } else {
                    assert!(
                        blue_out.guest_owned_by_blue
                            && !blue_out.commit_sent
                            && blue_cb.thawed
                            && !blue_cb.exited
                    );
                    assert!(
                        !green_out.guest_owned_by_green && !green_out.resumed && !green_resumed
                    );
                }
            }
        }
    }
}
