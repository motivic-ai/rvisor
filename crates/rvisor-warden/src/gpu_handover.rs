#![forbid(unsafe_code)]

//! GPU Roadmap Step 13: `RVHO` Live Blue-Green GPU Handover Integration for `rvisor-warden`.
//!
//! Wires `rvisor-warden-gpu`'s [`NvidiaDeviceFile`] (`"RVGH"` v1 chardev handover state,
//! [`NvidiaDeviceFile::quiesce_and_export_handover`],
//! [`NvidiaDeviceFile::resume_after_aborted_handover`],
//! [`NvidiaDeviceFile::mark_handed_over`], [`NvidiaDeviceFile::commit_active`], and
//! [`install_nvidia_devices_from_handover`]) and `rvisor-kernel-platform`'s
//! [`BackingRegistry`] device FD table (`export_devices` / `import_device` /
//! `unregister_device`) into `rvisor-warden-snapshot`'s single-commit `RVHO`
//! blue-green handover protocol over [`UnixSocketHandoverTransport`] (`SCM_RIGHTS`).
//!
//! # Safety & Correctness Invariants
//! - **Zero premature broker descriptor closure:** On Blue commit (`exit_after_commit`),
//!   Blue calls [`NvidiaDeviceFile::mark_handed_over`] strictly BEFORE dropping its
//!   `NvidiaDeviceFile` so Blue's `FdLease`s never send `close_fd` against descriptors
//!   now owned by Green. On Green abort (`abort_staged`) or any post-install error in
//!   `load_and_upgrade` / `resume_guest`, Green likewise calls `mark_handed_over()`
//!   strictly BEFORE dropping its pre-populated `FdLease`s so Blue's live broker
//!   descriptors remain untouched.
//! - **Standby isolation before `Commit`:** Green installs `NvidiaDeviceFile` in
//!   [`BrokerRole::Standby`](rvisor_warden_gpu::passthrough::BrokerRole::Standby),
//!   which refuses all ioctls and opens until `Commit` arrives, `commit_broker_active()`
//!   succeeds, and `commit_active()` flips the proxy to `Active`.
//! - **Zero leaked device IDs in Green's `BackingRegistry`:** Every `device_id`
//!   imported during `load_and_upgrade` is tracked and unregistered on any error or
//!   pre-commit abort.
//! - **Lock discipline:** `rvisor_kernel_table::held_lock_count() == 0` is verified at
//!   every Blue and Green handover callback boundary so no kernel lock is ever held
//!   across `UnixSocketHandoverTransport` I/O.

#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use rvisor_kernel_fs::{Filesystem, Vfs};
#[cfg(unix)]
use rvisor_kernel_platform::host::BackingRegistry;
#[cfg(unix)]
use rvisor_kernel_table::{RegisteredThread, held_lock_count};
#[cfg(unix)]
use rvisor_protocol::{JobId, PlacementEpoch};
#[cfg(target_os = "linux")]
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
#[cfg(unix)]
use rvisor_warden_gpu::chardev::{
    DeviceRegistry, NvidiaChardevHandoverState, NvidiaDeviceFile,
    install_nvidia_devices_from_handover,
};
#[cfg(unix)]
use rvisor_warden_gpu::passthrough::{BrokerTransport, GuestPin, PassthroughError};
#[cfg(unix)]
use rvisor_warden_gpu::pinned::PinnedExtent;
#[cfg(unix)]
use rvisor_warden_snapshot::{
    BlueHandoverCallbacks, BlueHandoverOutcome, CrashInjector, ExtentPayloadDescriptor,
    ExternalFdDescriptor, ExternalFdKind, GreenHandoverCallbacks, GreenHandoverOutcome,
    HandoverEnvelope, HandoverError, HandoverMetadata, LeaseFence, run_blue_handover,
    run_green_handover,
};

#[cfg(unix)]
use crate::handover_transport::{UnixSocketHandoverTransport, create_payload_fd, read_payload_fd};

/// Binary magic header for the GPU handover inline metadata payload (`"RVGW"`).
#[cfg(unix)]
pub const GPU_HANDOVER_INLINE_MAGIC: [u8; 4] = *b"RVGW";

/// Current wire version for the GPU handover inline metadata payload.
#[cfg(unix)]
pub const GPU_HANDOVER_INLINE_VERSION: u16 = 1;

/// Maximum permitted byte length of `broker_socket_path` in [`GpuHandoverInlineMeta`].
#[cfg(unix)]
pub const MAX_BROKER_SOCKET_PATH_BYTES: usize = 4096;

/// Canonical [`ExtentPayloadDescriptor::label`] for the serialized
/// [`NvidiaChardevHandoverState`] (`"RVGH"` v1) payload FD.
#[cfg(unix)]
pub const EXTENT_LABEL_GPU_CHARDEV: &str = "gpu_chardev_handover";

/// Canonical [`ExternalFdDescriptor::label`] for each transferred host GPU
/// character-device descriptor from [`BackingRegistry::export_devices`].
#[cfg(unix)]
pub const EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE: &str = "gpu_backing_device";

#[cfg(unix)]
fn check_no_held_locks(context: &str, counter: &mut usize) -> Result<(), HandoverError> {
    let held = held_lock_count();
    if held != 0 {
        return Err(HandoverError::Callback(format!(
            "lock discipline violation at {context}: held_lock_count() == {held} (expected 0)"
        )));
    }
    *counter += 1;
    Ok(())
}

#[cfg(target_os = "linux")]
fn unregister_imported_devices(registry: Option<&Arc<BackingRegistry>>, ids: &[u32]) {
    if let Some(reg) = registry {
        for &device_id in ids {
            let _ = reg.unregister_device(device_id);
        }
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn unregister_imported_devices(_registry: Option<&Arc<BackingRegistry>>, _ids: &[u32]) {}

// ============================================================================
// Inline GPU Metadata Codec (`"RVGW"` v1)
// ============================================================================

/// Inline metadata carried in [`HandoverEnvelope::inline_payload`] for GPU handover.
///
/// Wire layout (`"RVGW"` v1, little-endian):
/// - `[0..4]`  magic = `b"RVGW"`
/// - `[4..6]`  version = `1u16`
/// - `[6]`     `has_gpu` (`0` = false, `1` = true)
/// - `[7]`     reserved (`0`)
/// - `[8..12]` `device_fd_count` (`u32`)
/// - `[12..14]` `broker_socket_path.len()` (`u16`, `<= MAX_BROKER_SOCKET_PATH_BYTES`)
/// - `[14..14 + path_len]` `broker_socket_path` raw Unix path bytes
#[cfg(unix)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuHandoverInlineMeta {
    pub has_gpu: bool,
    pub broker_socket_path: Vec<u8>,
    pub device_fd_count: u32,
}

#[cfg(unix)]
impl GpuHandoverInlineMeta {
    const HEADER_LEN: usize = 4 + 2 + 1 + 1 + 4 + 2;

    /// Return the canonical `"RVGW"` v1 metadata for a sandbox with no GPU attached.
    pub fn no_gpu() -> Self {
        Self {
            has_gpu: false,
            broker_socket_path: Vec::new(),
            device_fd_count: 0,
        }
    }

    /// Encode this metadata into a versioned `"RVGW"` v1 wire frame.
    pub fn encode(&self) -> Result<Vec<u8>, HandoverError> {
        if self.broker_socket_path.len() > MAX_BROKER_SOCKET_PATH_BYTES {
            return Err(HandoverError::InvalidEnvelope(format!(
                "gpu handover broker_socket_path length {} exceeds limit {MAX_BROKER_SOCKET_PATH_BYTES}",
                self.broker_socket_path.len()
            )));
        }
        let path_len = u16::try_from(self.broker_socket_path.len()).map_err(|_| {
            HandoverError::InvalidEnvelope("gpu handover broker_socket_path overflows u16".into())
        })?;

        let mut out = Vec::with_capacity(Self::HEADER_LEN + self.broker_socket_path.len());
        out.extend_from_slice(&GPU_HANDOVER_INLINE_MAGIC);
        out.extend_from_slice(&GPU_HANDOVER_INLINE_VERSION.to_le_bytes());
        out.push(u8::from(self.has_gpu));
        out.push(0); // reserved
        out.extend_from_slice(&self.device_fd_count.to_le_bytes());
        out.extend_from_slice(&path_len.to_le_bytes());
        out.extend_from_slice(&self.broker_socket_path);
        Ok(out)
    }

    /// Strictly decode and validate an `"RVGW"` v1 wire frame.
    pub fn decode(bytes: &[u8]) -> Result<Self, HandoverError> {
        if bytes.len() < Self::HEADER_LEN {
            return Err(HandoverError::InvalidEnvelope(format!(
                "truncated gpu handover inline metadata: expected at least {} bytes, got {}",
                Self::HEADER_LEN,
                bytes.len()
            )));
        }
        if bytes[0..4] != GPU_HANDOVER_INLINE_MAGIC {
            return Err(HandoverError::InvalidEnvelope(
                "invalid gpu handover inline metadata magic".into(),
            ));
        }
        let ver = u16::from_le_bytes([bytes[4], bytes[5]]);
        if ver != GPU_HANDOVER_INLINE_VERSION {
            return Err(HandoverError::Protocol(format!(
                "unsupported gpu handover inline metadata version {ver}"
            )));
        }
        let has_gpu = match bytes[6] {
            0 => false,
            1 => true,
            other => {
                return Err(HandoverError::Protocol(format!(
                    "invalid has_gpu flag {other}"
                )));
            }
        };
        if bytes[7] != 0 {
            return Err(HandoverError::Protocol(
                "non-zero reserved byte in gpu handover inline metadata".into(),
            ));
        }
        let device_fd_count = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let path_len = u16::from_le_bytes([bytes[12], bytes[13]]) as usize;
        if path_len > MAX_BROKER_SOCKET_PATH_BYTES {
            return Err(HandoverError::InvalidEnvelope(format!(
                "gpu handover broker_socket_path length {path_len} exceeds limit {MAX_BROKER_SOCKET_PATH_BYTES}"
            )));
        }
        let expected_len = Self::HEADER_LEN + path_len;
        if bytes.len() != expected_len {
            return Err(HandoverError::InvalidEnvelope(format!(
                "invalid gpu handover inline metadata length: expected {expected_len}, got {}",
                bytes.len()
            )));
        }
        let broker_socket_path = bytes[Self::HEADER_LEN..expected_len].to_vec();
        Ok(Self {
            has_gpu,
            broker_socket_path,
            device_fd_count,
        })
    }
}

// ============================================================================
// Transport Handover Trait & Linux `GpuioBrokerTransport` Helper
// ============================================================================

/// Extension of [`BrokerTransport`] supporting atomic standby-to-active promotion
/// on the GPU device broker during `RVHO` handover commit.
#[cfg(unix)]
pub trait GpuHandoverTransport: BrokerTransport + 'static {
    /// Atomically promote this standby transport to `Active` on the broker,
    /// returning the new broker epoch.
    fn commit_broker_active(&self) -> Result<u64, String>;
}

#[cfg(target_os = "linux")]
impl GpuHandoverTransport for GpuioBrokerTransport {
    fn commit_broker_active(&self) -> Result<u64, String> {
        self.commit_active().map_err(|e| e.to_string())
    }
}

/// Convert raw Unix socket path bytes from [`GpuHandoverInlineMeta::broker_socket_path`]
/// and attach a standby [`GpuioBrokerTransport`] to the live GPU device broker.
#[cfg(target_os = "linux")]
pub fn attach_gpuio_standby(socket_path: &[u8]) -> Result<GpuioBrokerTransport, HandoverError> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    if socket_path.is_empty() {
        return Err(HandoverError::InvalidEnvelope(
            "gpu handover broker_socket_path is empty".into(),
        ));
    }
    if socket_path.len() > MAX_BROKER_SOCKET_PATH_BYTES {
        return Err(HandoverError::InvalidEnvelope(format!(
            "gpu handover broker_socket_path length {} exceeds limit {MAX_BROKER_SOCKET_PATH_BYTES}",
            socket_path.len()
        )));
    }
    if socket_path.contains(&0) {
        return Err(HandoverError::InvalidEnvelope(
            "gpu handover broker_socket_path contains interior NUL byte".into(),
        ));
    }

    let path = Path::new(OsStr::from_bytes(socket_path));
    GpuioBrokerTransport::attach_standby(path).map_err(|e| {
        HandoverError::Callback(format!(
            "attach standby GpuioBrokerTransport at `{}` failed: {e}",
            path.display()
        ))
    })
}

// ============================================================================
// Blue Side: Quiesce -> Export Chardev State & Device FDs -> Commit or Rollback
// ============================================================================

/// Configuration for the Blue side of a GPU `RVHO` blue-green handover.
#[cfg(unix)]
pub struct BlueGpuHandoverConfig {
    pub build_id: u32,
    pub min_compatible_build: u32,
    pub schema_epoch: u32,
    pub job_id: JobId,
    pub placement_epoch: PlacementEpoch,
    pub handover_id: u64,
    pub broker_socket_path: Vec<u8>,
    pub quiesce_timeout: Duration,
}

/// Live Blue-side GPU state participating in an `RVHO` blue-green handover.
#[cfg(unix)]
pub struct BlueGpuHandoverState<B: BrokerTransport + 'static> {
    pub device_file: Option<Arc<NvidiaDeviceFile<B>>>,
    pub backing_registry: Option<Arc<BackingRegistry>>,
    /// `true` while Blue's [`NvidiaDeviceFile`] is quiesced during the handover window.
    pub quiesced: bool,
    /// `true` once Blue has retired after `Commit` (`mark_handed_over()` called and dropped).
    pub retired: bool,
}

#[cfg(unix)]
impl<B: BrokerTransport + 'static> BlueGpuHandoverState<B> {
    /// Wrap Blue's optional [`NvidiaDeviceFile`] and [`BackingRegistry`].
    pub fn new(
        device_file: Option<Arc<NvidiaDeviceFile<B>>>,
        backing_registry: Option<Arc<BackingRegistry>>,
    ) -> Self {
        Self {
            device_file,
            backing_registry,
            quiesced: false,
            retired: false,
        }
    }
}

/// Result returned by [`handover_gpu_blue`].
#[cfg(unix)]
#[derive(Debug)]
pub struct BlueGpuHandoverResult {
    pub outcome: BlueHandoverOutcome,
    /// Number of `held_lock_count() == 0` assertions verified across Blue callbacks.
    pub lock_checks_passed: usize,
    /// Number of host GPU backing device FDs exported from [`BackingRegistry`].
    pub exported_device_fds: usize,
}

/// Prepare Blue-side GPU handover payloads into `fds`, `extents`, and `external_fds`,
/// returning `(encoded_inline_payload, exported_device_fds)`.
///
/// Marks `state.quiesced = true` immediately after `quiesce_and_export_handover`
/// succeeds so any subsequent error triggers [`rollback_blue_gpu`].
#[cfg(unix)]
pub(crate) fn prepare_blue_gpu_payload<B: BrokerTransport + 'static>(
    state: &mut BlueGpuHandoverState<B>,
    broker_socket_path: &[u8],
    quiesce_timeout: Duration,
    fds: &mut Vec<OwnedFd>,
    extents: &mut Vec<ExtentPayloadDescriptor>,
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] external_fds: &mut Vec<
        ExternalFdDescriptor,
    >,
) -> Result<(Vec<u8>, usize), HandoverError> {
    let (inline_meta, exported_device_fds) = if let Some(ref dev) = state.device_file {
        if broker_socket_path.len() > MAX_BROKER_SOCKET_PATH_BYTES {
            return Err(HandoverError::InvalidEnvelope(format!(
                "gpu handover broker_socket_path length {} exceeds limit {MAX_BROKER_SOCKET_PATH_BYTES}",
                broker_socket_path.len()
            )));
        }

        // 1. Quiesce Blue's NvidiaDeviceFile and export `"RVGH"` v1 chardev state.
        let handover_state = dev
            .quiesce_and_export_handover(quiesce_timeout)
            .map_err(|e| {
                HandoverError::Callback(format!("quiesce_and_export_handover failed: {e}"))
            })?;
        // Mark quiesced immediately so any subsequent error in `prepare` triggers
        // `resume_after_aborted_handover()` via `run_blue_handover`'s `thaw_on_rollback`.
        state.quiesced = true;

        let chardev_bytes = handover_state.encode().map_err(|e| {
            HandoverError::Callback(format!("encode NvidiaChardevHandoverState failed: {e}"))
        })?;
        let chardev_fd = create_payload_fd(&chardev_bytes)?;
        let chardev_fd_idx = u32::try_from(fds.len())
            .map_err(|_| HandoverError::Protocol("handover FD count overflows u32".into()))?;
        fds.push(chardev_fd);
        extents.push(ExtentPayloadDescriptor {
            object_id: 0,
            label: EXTENT_LABEL_GPU_CHARDEV.to_owned(),
            byte_len: chardev_bytes.len() as u64,
            fd_index: chardev_fd_idx,
            sha256: None,
        });

        // 2. Duplicate all registered GPU backing device FDs without removing them
        //    from Blue's BackingRegistry (preserving clean rollback).
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut exported_device_fds = 0usize;
        #[cfg(target_os = "linux")]
        if let Some(ref reg) = state.backing_registry {
            let exported = reg.export_devices().map_err(|e| {
                HandoverError::Callback(format!("export BackingRegistry devices failed: {e}"))
            })?;
            for (device_id, fd) in exported {
                let fd_index = u32::try_from(fds.len()).map_err(|_| {
                    HandoverError::Protocol("handover FD count overflows u32".into())
                })?;
                fds.push(fd);
                external_fds.push(ExternalFdDescriptor {
                    kind: ExternalFdKind::CustomPipe,
                    logical_id: device_id,
                    label: EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE.to_owned(),
                    fd_index,
                });
                exported_device_fds += 1;
            }
        }

        let device_fd_count = u32::try_from(exported_device_fds).map_err(|_| {
            HandoverError::Protocol("exported GPU backing device FD count overflows u32".into())
        })?;

        (
            GpuHandoverInlineMeta {
                has_gpu: true,
                broker_socket_path: broker_socket_path.to_vec(),
                device_fd_count,
            },
            exported_device_fds,
        )
    } else {
        (GpuHandoverInlineMeta::no_gpu(), 0)
    };

    let inline_payload = inline_meta.encode()?;
    Ok((inline_payload, exported_device_fds))
}

/// Resume Blue's quiesced GPU chardevs after an aborted or rejected handover.
#[cfg(unix)]
pub(crate) fn rollback_blue_gpu<B: BrokerTransport + 'static>(state: &mut BlueGpuHandoverState<B>) {
    if state.quiesced {
        if let Some(ref dev) = state.device_file {
            dev.resume_after_aborted_handover();
            assert!(
                !dev.is_handed_over(),
                "Blue NvidiaDeviceFile must not be marked handed_over on rollback"
            );
        }
        state.quiesced = false;
    }
}

/// Mark Blue's GPU devices handed over strictly BEFORE dropping them after `Commit`,
/// ensuring Blue's `FdLease`s never close broker descriptors now owned by Green.
#[cfg(unix)]
pub(crate) fn retire_blue_gpu_after_commit<B: BrokerTransport + 'static>(
    state: &mut BlueGpuHandoverState<B>,
) {
    if let Some(dev) = state.device_file.take() {
        dev.mark_handed_over();
        drop(dev);
    }
    state.quiesced = false;
    state.retired = true;
}

/// Execute the Blue side of a GPU `RVHO` blue-green handover over
/// [`UnixSocketHandoverTransport`].
#[cfg(unix)]
pub fn handover_gpu_blue<B: BrokerTransport + 'static>(
    state: &mut BlueGpuHandoverState<B>,
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut LeaseFence,
    injector: &CrashInjector,
    config: BlueGpuHandoverConfig,
) -> BlueGpuHandoverResult {
    struct BlueGpuCallbacks<'a, B: BrokerTransport + 'static> {
        state: &'a mut BlueGpuHandoverState<B>,
        config: BlueGpuHandoverConfig,
        prepared: bool,
        lock_checks_passed: usize,
        exported_device_fds: usize,
    }

    impl<B: BrokerTransport + 'static> BlueHandoverCallbacks<OwnedFd> for BlueGpuCallbacks<'_, B> {
        fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<OwnedFd>), HandoverError> {
            check_no_held_locks("blue::gpu::prepare::entry", &mut self.lock_checks_passed)?;

            let mut fds: Vec<OwnedFd> = Vec::new();
            let mut extents: Vec<ExtentPayloadDescriptor> = Vec::new();
            let mut external_fds: Vec<ExternalFdDescriptor> = Vec::new();

            let (inline_payload, exported_device_fds) = prepare_blue_gpu_payload(
                self.state,
                &self.config.broker_socket_path,
                self.config.quiesce_timeout,
                &mut fds,
                &mut extents,
                &mut external_fds,
            )?;
            self.exported_device_fds = exported_device_fds;

            let expected_fd_count = u32::try_from(fds.len()).map_err(|_| {
                HandoverError::Protocol("handover expected FD count overflows u32".into())
            })?;
            let envelope = HandoverEnvelope {
                metadata: HandoverMetadata {
                    build_id: self.config.build_id,
                    min_compatible_build: self.config.min_compatible_build,
                    schema_epoch: self.config.schema_epoch,
                    job_id: self.config.job_id,
                    placement_epoch: self.config.placement_epoch,
                    handover_id: self.config.handover_id,
                },
                tables: Vec::new(),
                extents,
                external_fds,
                manifest_id: None,
                inline_payload,
                expected_fd_count,
            };

            check_no_held_locks("blue::gpu::prepare::exit", &mut self.lock_checks_passed)?;
            self.prepared = true;
            Ok((envelope, fds))
        }

        fn thaw_on_rollback(&mut self) {
            if self.prepared || self.state.quiesced {
                assert_eq!(
                    held_lock_count(),
                    0,
                    "lock discipline violation at blue::gpu::thaw_on_rollback"
                );
                self.lock_checks_passed += 1;
            }
            rollback_blue_gpu(self.state);
        }

        fn exit_after_commit(&mut self) {
            // Mark handed over strictly BEFORE asserting or dropping Blue's
            // `NvidiaDeviceFile` so even an unwind panic can NEVER cause
            // Blue's `FdLease`s to call `proxy.close_fd` on live broker FDs.
            retire_blue_gpu_after_commit(self.state);
            assert_eq!(
                held_lock_count(),
                0,
                "lock discipline violation at blue::gpu::exit_after_commit"
            );
            self.lock_checks_passed += 1;
        }
    }

    let mut cb = BlueGpuCallbacks {
        state,
        config,
        prepared: false,
        lock_checks_passed: 0,
        exported_device_fds: 0,
    };
    let outcome = run_blue_handover(transport, lease_fence, injector, &mut cb);
    BlueGpuHandoverResult {
        outcome,
        lock_checks_passed: cb.lock_checks_passed,
        exported_device_fds: cb.exported_device_fds,
    }
}

// ============================================================================
// Green Side: Load & Stage Standby -> CommitActive or Abort
// ============================================================================

/// Staged Green-side GPU state held strictly in standby until `Commit` arrives.
#[cfg(unix)]
pub struct StagedGreenGpuState<B: BrokerTransport + 'static> {
    /// Installed in `BrokerRole::Standby`: refuses all ioctls/opens until `Commit`.
    pub device_file: Option<Arc<NvidiaDeviceFile<B>>>,
    pub broker_socket_path: Vec<u8>,
    pub imported_device_ids: Vec<u32>,
}

/// Active committed Green-side GPU state produced ONLY after receiving `Commit`.
#[cfg(unix)]
pub struct CommittedGreenGpuState<B: BrokerTransport + 'static> {
    pub device_file: Option<Arc<NvidiaDeviceFile<B>>>,
    /// Broker epoch returned by [`GpuHandoverTransport::commit_broker_active`].
    pub broker_epoch: Option<u64>,
    pub imported_device_ids: Vec<u32>,
}

/// Callback invoked on Green to attach a standby broker transport using the
/// transferred `broker_socket_path` bytes.
#[cfg(unix)]
pub type ConnectStandbyFn<'a, B> = Box<dyn FnMut(&[u8]) -> Result<B, HandoverError> + 'a>;

/// Callback invoked on Green to rebind each pinned guest extent from the
/// handed-over proxy state into Green's guest address space.
#[cfg(unix)]
pub type PinRebindFn<'a> = Box<dyn FnMut(&PinnedExtent) -> Result<GuestPin, PassthroughError> + 'a>;

/// Optional callback invoked on Green right after staging (strictly before `Ready`/`Commit`).
#[cfg(unix)]
pub type OnStagedGpuHook<'a, B> =
    Box<dyn FnMut(&StagedGreenGpuState<B>) -> Result<(), HandoverError> + 'a>;

/// Configuration for the Green side of a GPU `RVHO` blue-green handover.
#[cfg(unix)]
pub struct GreenGpuHandoverConfig<'a, B: GpuHandoverTransport> {
    pub green_build_id: u32,
    pub vfs: &'a Vfs,
    pub thread: &'a RegisteredThread,
    pub dev_fs: Option<&'a Filesystem>,
    pub backing_registry: Option<Arc<BackingRegistry>>,
    pub device_registry: Option<Arc<dyn DeviceRegistry>>,
    pub connect_standby: ConnectStandbyFn<'a, B>,
    pub pin_rebind: PinRebindFn<'a>,
    pub on_staged: Option<OnStagedGpuHook<'a, B>>,
}

/// Result returned by [`handover_gpu_green`].
#[cfg(unix)]
pub struct GreenGpuHandoverResult<B: BrokerTransport + 'static> {
    pub outcome: GreenHandoverOutcome,
    /// Committed active GPU state (present iff `Commit` succeeded).
    pub committed: Option<CommittedGreenGpuState<B>>,
    /// `true` if `abort_staged` ran on pre-commit failure/rejection/crash.
    pub aborted: bool,
    /// Number of `held_lock_count() == 0` assertions verified across Green callbacks.
    pub lock_checks_passed: usize,
}

/// Validate GPU inline metadata, extract `"RVGH"` chardev state and GPU backing
/// device FDs from `fd_slots`, import backing devices, attach to the broker in
/// `Standby`, and install GPU chardevs in standby mode.
///
/// Consumes only the GPU extent and GPU backing-device FD slots from `fd_slots`,
/// leaving all non-GPU extents, tables, and external FDs intact for the caller.
#[cfg(unix)]
pub(crate) fn stage_green_gpu_from_envelope<B: GpuHandoverTransport>(
    config: &mut GreenGpuHandoverConfig<'_, B>,
    envelope: &HandoverEnvelope,
    fd_slots: &mut [Option<OwnedFd>],
    allow_empty_inline_payload: bool,
) -> Result<StagedGreenGpuState<B>, HandoverError> {
    let inline_meta = if allow_empty_inline_payload && envelope.inline_payload.is_empty() {
        GpuHandoverInlineMeta::no_gpu()
    } else {
        GpuHandoverInlineMeta::decode(&envelope.inline_payload)?
    };

    if !inline_meta.has_gpu {
        if !inline_meta.broker_socket_path.is_empty() {
            return Err(HandoverError::InvalidEnvelope(
                "has_gpu is false, but inline metadata carries a non-empty broker_socket_path"
                    .into(),
            ));
        }
        if envelope
            .extents
            .iter()
            .any(|e| e.label == EXTENT_LABEL_GPU_CHARDEV)
        {
            return Err(HandoverError::InvalidEnvelope(format!(
                "has_gpu is false, but envelope carries `{EXTENT_LABEL_GPU_CHARDEV}` extent"
            )));
        }
        if inline_meta.device_fd_count != 0
            || envelope
                .external_fds
                .iter()
                .any(|e| e.label == EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE)
        {
            return Err(HandoverError::InvalidEnvelope(
                "has_gpu is false, but envelope declares GPU backing device FDs".into(),
            ));
        }

        let staged = StagedGreenGpuState {
            device_file: None,
            broker_socket_path: Vec::new(),
            imported_device_ids: Vec::new(),
        };
        if let Some(ref mut hook) = config.on_staged {
            hook(&staged)?;
        }
        return Ok(staged);
    }

    // 1. Read & decode the `"RVGH"` v1 `NvidiaChardevHandoverState` payload FD.
    let mut chardev_bytes_opt: Option<Vec<u8>> = None;
    for desc in &envelope.extents {
        if desc.label != EXTENT_LABEL_GPU_CHARDEV {
            continue;
        }
        if chardev_bytes_opt.is_some() {
            return Err(HandoverError::InvalidEnvelope(format!(
                "duplicate `{EXTENT_LABEL_GPU_CHARDEV}` extent payload"
            )));
        }
        let fd = fd_slots
            .get_mut(desc.fd_index as usize)
            .and_then(Option::take)
            .ok_or_else(|| {
                HandoverError::InvalidEnvelope(format!("missing extent fd_index {}", desc.fd_index))
            })?;
        let expected_len = usize::try_from(desc.byte_len).map_err(|_| {
            HandoverError::Protocol(format!(
                "extent `{}` byte_len exceeds usize: {}",
                desc.label, desc.byte_len
            ))
        })?;
        chardev_bytes_opt = Some(read_payload_fd(&fd, &desc.label, expected_len)?);
    }

    let chardev_bytes = chardev_bytes_opt.ok_or_else(|| {
        HandoverError::InvalidEnvelope(format!(
            "missing required `{EXTENT_LABEL_GPU_CHARDEV}` extent payload"
        ))
    })?;
    let chardev_state = NvidiaChardevHandoverState::decode(&chardev_bytes).map_err(|e| {
        HandoverError::Protocol(format!("decode NvidiaChardevHandoverState failed: {e}"))
    })?;

    // 2. Validate and collect all transferred GPU backing device FDs.
    let mut seen_device_ids = BTreeSet::new();
    let mut device_fds: Vec<(u32, OwnedFd)> = Vec::new();
    for ext in &envelope.external_fds {
        if ext.kind != ExternalFdKind::CustomPipe
            || ext.label != EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE
        {
            continue;
        }
        if !seen_device_ids.insert(ext.logical_id) {
            return Err(HandoverError::InvalidEnvelope(format!(
                "duplicate GPU backing device logical_id {}",
                ext.logical_id
            )));
        }
        let fd = fd_slots
            .get_mut(ext.fd_index as usize)
            .and_then(Option::take)
            .ok_or_else(|| {
                HandoverError::InvalidEnvelope(format!(
                    "missing GPU backing device fd_index {}",
                    ext.fd_index
                ))
            })?;
        device_fds.push((ext.logical_id, fd));
    }

    if device_fds.len() != inline_meta.device_fd_count as usize {
        return Err(HandoverError::InvalidEnvelope(format!(
            "GPU backing device FD count mismatch: inline metadata declares {}, envelope carries {}",
            inline_meta.device_fd_count,
            device_fds.len()
        )));
    }

    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut imported_device_ids = Vec::with_capacity(device_fds.len());
    if !device_fds.is_empty() {
        let reg = config.backing_registry.as_ref().ok_or_else(|| {
            HandoverError::Callback(
                "envelope carries GPU backing device FDs, but Green has no BackingRegistry".into(),
            )
        })?;
        #[cfg(target_os = "linux")]
        {
            for (device_id, fd) in device_fds {
                if let Err(err) = reg.import_device(device_id, fd) {
                    unregister_imported_devices(Some(reg), &imported_device_ids);
                    return Err(HandoverError::Callback(format!(
                        "import GPU backing device_id {device_id} failed: {err}"
                    )));
                }
                imported_device_ids.push(device_id);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = reg;
            return Err(HandoverError::Callback(
                "GPU backing device FD import is only supported on Linux".into(),
            ));
        }
    }

    // 3. Connect standby broker transport; roll back imported device IDs on error.
    let standby_transport = match (config.connect_standby)(&inline_meta.broker_socket_path) {
        Ok(t) => t,
        Err(err) => {
            unregister_imported_devices(config.backing_registry.as_ref(), &imported_device_ids);
            return Err(err);
        }
    };

    // 4. Install `NvidiaDeviceFile` strictly in `BrokerRole::Standby`.
    let device_file = match install_nvidia_devices_from_handover(
        config.vfs,
        config.thread,
        config.dev_fs,
        standby_transport,
        chardev_state,
        config.device_registry.clone(),
        &mut config.pin_rebind,
    ) {
        Ok(dev) => dev,
        Err(err) => {
            unregister_imported_devices(config.backing_registry.as_ref(), &imported_device_ids);
            return Err(HandoverError::Callback(format!(
                "install_nvidia_devices_from_handover failed: {err}"
            )));
        }
    };

    let staged = StagedGreenGpuState {
        device_file: Some(device_file),
        broker_socket_path: inline_meta.broker_socket_path,
        imported_device_ids,
    };

    // 5. Run optional inspection hook while strictly in standby. If it rejects,
    //    mark handed over BEFORE dropping so `FdLease::drop` never closes Blue's FDs.
    if let Some(ref mut hook) = config.on_staged
        && let Err(err) = hook(&staged)
    {
        cleanup_staged_green_gpu(staged, config.backing_registry.as_ref());
        return Err(err);
    }

    Ok(staged)
}

/// Promote a staged Green GPU handover state from `Standby` to `Active` on `Commit`,
/// advancing the broker epoch.
#[cfg(unix)]
pub(crate) fn commit_staged_green_gpu<B: GpuHandoverTransport>(
    staged: StagedGreenGpuState<B>,
    backing_registry: Option<&Arc<BackingRegistry>>,
) -> Result<CommittedGreenGpuState<B>, HandoverError> {
    let broker_epoch = if let Some(ref dev) = staged.device_file {
        let epoch = match dev.proxy().passthrough().broker().commit_broker_active() {
            Ok(epoch) => epoch,
            Err(err) => {
                dev.mark_handed_over();
                unregister_imported_devices(backing_registry, &staged.imported_device_ids);
                return Err(HandoverError::Callback(format!(
                    "broker commit_active failed: {err}"
                )));
            }
        };
        dev.commit_active();
        Some(epoch)
    } else {
        None
    };

    Ok(CommittedGreenGpuState {
        device_file: staged.device_file,
        broker_epoch,
        imported_device_ids: staged.imported_device_ids,
    })
}

/// Clean up a staged (uncommitted) Green GPU handover state without affecting Blue's
/// live broker descriptors.
#[cfg(unix)]
pub(crate) fn cleanup_staged_green_gpu<B: BrokerTransport + 'static>(
    staged: StagedGreenGpuState<B>,
    backing_registry: Option<&Arc<BackingRegistry>>,
) {
    // CRITICAL SAFETY INVARIANT: mark handed over strictly BEFORE dropping
    // Green's staged `NvidiaDeviceFile` so pre-populated `FdLease`s NEVER
    // send `close_fd` against Blue's still-live broker descriptors.
    if let Some(ref dev) = staged.device_file {
        dev.mark_handed_over();
    }
    unregister_imported_devices(backing_registry, &staged.imported_device_ids);
    drop(staged);
}

/// Execute the Green side of a GPU `RVHO` blue-green handover over
/// [`UnixSocketHandoverTransport`].
#[cfg(unix)]
pub fn handover_gpu_green<B: GpuHandoverTransport>(
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut LeaseFence,
    injector: &CrashInjector,
    config: GreenGpuHandoverConfig<'_, B>,
) -> GreenGpuHandoverResult<B> {
    struct GreenGpuCallbacks<'a, B: GpuHandoverTransport> {
        config: GreenGpuHandoverConfig<'a, B>,
        staged: Option<StagedGreenGpuState<B>>,
        committed: Option<CommittedGreenGpuState<B>>,
        aborted: bool,
        lock_checks_passed: usize,
    }

    impl<B: GpuHandoverTransport> GreenHandoverCallbacks<OwnedFd> for GreenGpuCallbacks<'_, B> {
        fn load_and_upgrade(
            &mut self,
            envelope: &HandoverEnvelope,
            fds: Vec<OwnedFd>,
        ) -> Result<(), HandoverError> {
            check_no_held_locks(
                "green::gpu::load_and_upgrade::entry",
                &mut self.lock_checks_passed,
            )?;

            let mut fd_slots: Vec<Option<OwnedFd>> = fds.into_iter().map(Some).collect();
            let staged =
                stage_green_gpu_from_envelope(&mut self.config, envelope, &mut fd_slots, false)?;
            self.staged = Some(staged);

            check_no_held_locks(
                "green::gpu::load_and_upgrade::exit",
                &mut self.lock_checks_passed,
            )?;
            Ok(())
        }

        fn resume_guest(&mut self) -> Result<(), HandoverError> {
            check_no_held_locks(
                "green::gpu::resume_guest::entry",
                &mut self.lock_checks_passed,
            )?;

            let staged = self.staged.take().ok_or_else(|| {
                HandoverError::Callback("resume_guest called without staged GPU state".into())
            })?;

            let committed = commit_staged_green_gpu(staged, self.config.backing_registry.as_ref())?;
            self.committed = Some(committed);

            check_no_held_locks(
                "green::gpu::resume_guest::exit",
                &mut self.lock_checks_passed,
            )?;
            Ok(())
        }

        fn abort_staged(&mut self) {
            assert_eq!(
                held_lock_count(),
                0,
                "lock discipline violation at green::gpu::abort_staged"
            );
            self.lock_checks_passed += 1;
            self.cleanup_staged();
            self.aborted = true;
        }
    }

    impl<B: GpuHandoverTransport> GreenGpuCallbacks<'_, B> {
        fn cleanup_staged(&mut self) {
            if let Some(staged) = self.staged.take() {
                cleanup_staged_green_gpu(staged, self.config.backing_registry.as_ref());
            }
        }
    }

    impl<B: GpuHandoverTransport> Drop for GreenGpuCallbacks<'_, B> {
        fn drop(&mut self) {
            self.cleanup_staged();
        }
    }

    let green_build_id = config.green_build_id;
    let mut cb = GreenGpuCallbacks {
        config,
        staged: None,
        committed: None,
        aborted: false,
        lock_checks_passed: 0,
    };

    let outcome = run_green_handover(transport, green_build_id, lease_fence, injector, &mut cb);
    GreenGpuHandoverResult {
        outcome,
        committed: cb.committed.take(),
        aborted: cb.aborted,
        lock_checks_passed: cb.lock_checks_passed,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;
    use std::thread;

    use rvisor_kernel_core::{ExtentRun, Prot};
    use rvisor_kernel_fs::{MemFs, MountFlags};
    use rvisor_kernel_table::QuiescenceDomain;
    use rvisor_warden_gpu::nvidia::NvidiaUpgradeState;
    use rvisor_warden_gpu::object_tree::RmObjectTreeSnapshot;
    use rvisor_warden_gpu::passthrough::{
        BrokerFdId, CapabilityMask, TransientMapId, TransientMapping,
    };
    use rvisor_warden_gpu::pinned::PinnedExtentSnapshot;
    use rvisor_warden_snapshot::{HandoverMessage, HandoverPhase, HandoverTransport};

    use super::*;

    struct DummyTransport;

    impl BrokerTransport for DummyTransport {
        fn open_device(&self, _path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
            Err(PassthroughError::BrokerErrno {
                op: "open_device",
                errno: 38,
            })
        }
        fn close_fd(&self, _fd: BrokerFdId) -> Result<(), PassthroughError> {
            Ok(())
        }
        fn ioctl(
            &self,
            _fd: BrokerFdId,
            _request: u64,
            _arena_offset: u64,
            _param_buf: &mut [u8],
        ) -> Result<i32, PassthroughError> {
            Err(PassthroughError::BrokerErrno {
                op: "ioctl",
                errno: 38,
            })
        }
        fn import_fd(&self, _external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
            Err(PassthroughError::BrokerErrno {
                op: "import_fd",
                errno: 38,
            })
        }
        fn export_fd(&self, _fd: BrokerFdId) -> Result<u32, PassthroughError> {
            Err(PassthroughError::BrokerErrno {
                op: "export_fd",
                errno: 38,
            })
        }
        fn map_transient(
            &self,
            _extent: ExtentRun,
            _prot: Prot,
        ) -> Result<TransientMapping, PassthroughError> {
            Err(PassthroughError::BrokerErrno {
                op: "map_transient",
                errno: 38,
            })
        }
        fn unmap_transient(&self, _id: TransientMapId) -> Result<(), PassthroughError> {
            Ok(())
        }
        fn arm_poll(&self, _fd: BrokerFdId, _events: u32) -> Result<(), PassthroughError> {
            Ok(())
        }
        fn take_poll_latch(&self, _fd: BrokerFdId) -> Result<u32, PassthroughError> {
            Ok(0)
        }
        fn arena_base(&self) -> u64 {
            0
        }
        fn arena_capacity(&self) -> usize {
            0
        }
    }

    impl GpuHandoverTransport for DummyTransport {
        fn commit_broker_active(&self) -> Result<u64, String> {
            Ok(2)
        }
    }

    fn init_test_vfs() -> (Arc<Vfs>, RegisteredThread, MemFs) {
        static HOST: std::sync::OnceLock<rvisor_kernel_platform::host::PortableHost> =
            std::sync::OnceLock::new();
        let host = HOST.get_or_init(rvisor_kernel_platform::host::PortableHost::new);
        let _ = rvisor_kernel_core::init_host(host);
        let q = QuiescenceDomain::new();
        let vfs = Vfs::new(Arc::clone(&q)).unwrap();
        let thread = q.register();
        let root = MemFs::new(q, &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        (vfs, thread, root)
    }

    fn empty_chardev_state_bytes() -> Vec<u8> {
        let state = NvidiaChardevHandoverState {
            proxy_state: NvidiaUpgradeState {
                assigned_gpus: Vec::new(),
                capabilities: CapabilityMask::DEFAULT_COMPUTE,
                driver_abi: None,
                open_fds: Vec::new(),
                object_tree: RmObjectTreeSnapshot::default(),
                uvm_initialized_with_sharing: false,
                uvm_sharing_added: Vec::new(),
                dev_dir: "/dev".to_string(),
                device_instances: BTreeMap::new(),
                mmap_contexts: BTreeMap::new(),
                client_fds: BTreeMap::new(),
                pinned_extents: PinnedExtentSnapshot::default(),
                os_desc_pins: Vec::new(),
            },
            open_lease_fds: Vec::new(),
        };
        state.encode().expect("encode empty chardev state")
    }

    #[test]
    fn inline_meta_codec_roundtrip() {
        let no_gpu = GpuHandoverInlineMeta {
            has_gpu: false,
            broker_socket_path: Vec::new(),
            device_fd_count: 0,
        };
        let encoded = no_gpu.encode().expect("encode no_gpu");
        assert_eq!(GpuHandoverInlineMeta::decode(&encoded).unwrap(), no_gpu);

        let with_gpu = GpuHandoverInlineMeta {
            has_gpu: true,
            broker_socket_path: b"/run/rvisor/gpu-broker.sock".to_vec(),
            device_fd_count: 3,
        };
        let encoded = with_gpu.encode().expect("encode with_gpu");
        assert_eq!(GpuHandoverInlineMeta::decode(&encoded).unwrap(), with_gpu);

        // Empty socket path is permitted for in-memory mock transports.
        let mock_gpu = GpuHandoverInlineMeta {
            has_gpu: true,
            broker_socket_path: Vec::new(),
            device_fd_count: 0,
        };
        let encoded = mock_gpu.encode().expect("encode mock_gpu");
        assert_eq!(GpuHandoverInlineMeta::decode(&encoded).unwrap(), mock_gpu);
    }

    #[test]
    fn inline_meta_codec_rejects_malformed_frames() {
        let valid = GpuHandoverInlineMeta {
            has_gpu: true,
            broker_socket_path: b"/tmp/broker.sock".to_vec(),
            device_fd_count: 2,
        }
        .encode()
        .unwrap();

        // Truncated header.
        assert!(GpuHandoverInlineMeta::decode(&[]).is_err());
        assert!(GpuHandoverInlineMeta::decode(&valid[..13]).is_err());

        // Bad magic.
        let mut bad_magic = valid.clone();
        bad_magic[0] ^= 0xFF;
        assert!(GpuHandoverInlineMeta::decode(&bad_magic).is_err());

        // Unsupported version.
        let mut bad_ver = valid.clone();
        bad_ver[4..6].copy_from_slice(&(GPU_HANDOVER_INLINE_VERSION + 1).to_le_bytes());
        assert!(GpuHandoverInlineMeta::decode(&bad_ver).is_err());

        // Invalid bool flag.
        let mut bad_bool = valid.clone();
        bad_bool[6] = 2;
        assert!(GpuHandoverInlineMeta::decode(&bad_bool).is_err());

        // Non-zero reserved byte.
        let mut bad_reserved = valid.clone();
        bad_reserved[7] = 1;
        assert!(GpuHandoverInlineMeta::decode(&bad_reserved).is_err());

        // Oversized path length on decode.
        let mut oversized = valid[..14].to_vec();
        oversized[12..14]
            .copy_from_slice(&((MAX_BROKER_SOCKET_PATH_BYTES + 1) as u16).to_le_bytes());
        oversized.resize(14 + MAX_BROKER_SOCKET_PATH_BYTES + 1, b'a');
        assert!(GpuHandoverInlineMeta::decode(&oversized).is_err());

        // Oversized path length on encode.
        let oversized_meta = GpuHandoverInlineMeta {
            has_gpu: true,
            broker_socket_path: vec![b'x'; MAX_BROKER_SOCKET_PATH_BYTES + 1],
            device_fd_count: 0,
        };
        assert!(oversized_meta.encode().is_err());

        // Truncated path bytes.
        assert!(GpuHandoverInlineMeta::decode(&valid[..valid.len() - 1]).is_err());

        // Trailing bytes.
        let mut trailing = valid.clone();
        trailing.push(0xAA);
        assert!(GpuHandoverInlineMeta::decode(&trailing).is_err());
    }

    #[test]
    fn green_rejects_missing_gpu_chardev_extent() {
        let (mut blue_tx, mut green_rx) = UnixSocketHandoverTransport::pair().unwrap();
        let meta = GpuHandoverInlineMeta {
            has_gpu: true,
            broker_socket_path: Vec::new(),
            device_fd_count: 0,
        };
        let envelope = HandoverEnvelope {
            metadata: HandoverMetadata {
                build_id: 1,
                min_compatible_build: 1,
                schema_epoch: 1,
                job_id: JobId::new(0, 1),
                placement_epoch: PlacementEpoch(1),
                handover_id: 101,
            },
            tables: Vec::new(),
            extents: Vec::new(),
            external_fds: Vec::new(),
            manifest_id: None,
            inline_payload: meta.encode().unwrap(),
            expected_fd_count: 0,
        };

        let sender = thread::spawn(move || {
            blue_tx
                .send_message(&HandoverMessage::Prepare { envelope }, &[])
                .unwrap();
            blue_tx.recv_message().unwrap().0
        });

        let (vfs, thread, _root) = init_test_vfs();
        let mut fence = LeaseFence::new(PlacementEpoch(1));
        let res = handover_gpu_green(
            &mut green_rx,
            &mut fence,
            &CrashInjector::none(),
            GreenGpuHandoverConfig {
                green_build_id: 2,
                vfs: &vfs,
                thread: &thread,
                dev_fs: None,
                backing_registry: None,
                device_registry: None,
                connect_standby: Box::new(|_| Ok(DummyTransport)),
                pin_rebind: Box::new(|_| Err(PassthroughError::InvalidArgument("no pins".into()))),
                on_staged: None,
            },
        );

        let reply = sender.join().unwrap();
        assert!(matches!(reply, HandoverMessage::Reject { .. }));
        assert_eq!(res.outcome.final_phase, HandoverPhase::RolledBack);
        assert!(res.outcome.rejected);
        assert!(res.aborted);
        assert!(res.committed.is_none());
    }

    #[test]
    fn green_rejects_duplicate_backing_device_id() {
        let (mut blue_tx, mut green_rx) = UnixSocketHandoverTransport::pair().unwrap();
        let chardev_bytes = empty_chardev_state_bytes();
        let chardev_fd = create_payload_fd(&chardev_bytes).unwrap();
        let dev_fd_a = create_payload_fd(b"a").unwrap();
        let dev_fd_b = create_payload_fd(b"b").unwrap();

        let meta = GpuHandoverInlineMeta {
            has_gpu: true,
            broker_socket_path: Vec::new(),
            device_fd_count: 2,
        };
        let envelope = HandoverEnvelope {
            metadata: HandoverMetadata {
                build_id: 1,
                min_compatible_build: 1,
                schema_epoch: 1,
                job_id: JobId::new(0, 2),
                placement_epoch: PlacementEpoch(1),
                handover_id: 102,
            },
            tables: Vec::new(),
            extents: vec![ExtentPayloadDescriptor {
                object_id: 0,
                label: EXTENT_LABEL_GPU_CHARDEV.to_owned(),
                byte_len: chardev_bytes.len() as u64,
                fd_index: 0,
                sha256: None,
            }],
            external_fds: vec![
                ExternalFdDescriptor {
                    kind: ExternalFdKind::CustomPipe,
                    logical_id: 7,
                    label: EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE.to_owned(),
                    fd_index: 1,
                },
                ExternalFdDescriptor {
                    kind: ExternalFdKind::CustomPipe,
                    logical_id: 7,
                    label: EXTERNAL_FD_LABEL_GPU_BACKING_DEVICE.to_owned(),
                    fd_index: 2,
                },
            ],
            manifest_id: None,
            inline_payload: meta.encode().unwrap(),
            expected_fd_count: 3,
        };

        let sender = thread::spawn(move || {
            blue_tx
                .send_message(
                    &HandoverMessage::Prepare { envelope },
                    &[chardev_fd, dev_fd_a, dev_fd_b],
                )
                .unwrap();
            blue_tx.recv_message().unwrap().0
        });

        let (vfs, thread, _root) = init_test_vfs();
        let mut fence = LeaseFence::new(PlacementEpoch(1));
        let res = handover_gpu_green(
            &mut green_rx,
            &mut fence,
            &CrashInjector::none(),
            GreenGpuHandoverConfig {
                green_build_id: 2,
                vfs: &vfs,
                thread: &thread,
                dev_fs: None,
                backing_registry: Some(Arc::new(BackingRegistry::new())),
                device_registry: None,
                connect_standby: Box::new(|_| Ok(DummyTransport)),
                pin_rebind: Box::new(|_| Err(PassthroughError::InvalidArgument("no pins".into()))),
                on_staged: None,
            },
        );

        let reply = sender.join().unwrap();
        assert!(
            matches!(reply, HandoverMessage::Reject { ref reason, .. } if reason.contains("duplicate GPU backing device logical_id 7")),
            "expected duplicate device_id rejection, got {reply:?}"
        );
        assert_eq!(res.outcome.final_phase, HandoverPhase::RolledBack);
        assert!(res.outcome.rejected);
        assert!(res.aborted);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn attach_gpuio_standby_rejects_invalid_paths() {
        assert!(attach_gpuio_standby(b"").is_err());
        assert!(attach_gpuio_standby(b"/tmp/foo\0bar.sock").is_err());
        let huge = vec![b'a'; MAX_BROKER_SOCKET_PATH_BYTES + 1];
        assert!(attach_gpuio_standby(&huge).is_err());
    }
}
