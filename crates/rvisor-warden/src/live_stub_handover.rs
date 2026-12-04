#![forbid(unsafe_code)]

//! Live Stub Descriptor Handover over `RVHO` for `rvisor-warden` (Issue #953).
//!
//! Bridges `rvisor-kernel-platform`'s [`SeccompTrapPlatform`] live stub descriptor
//! handover APIs ([`SeccompTrapPlatform::export_space_live`],
//! [`SeccompTrapPlatform::commit_space_handoff`],
//! [`SeccompTrapPlatform::abort_space_handoff`],
//! [`SeccompTrapPlatform::import_space_live`], and
//! [`SeccompTrapPlatform::activate_live_space`]), along with optional
//! [`LinuxHost`] fd-backed region transfer (`export_regions` / `import_region`)
//! and [`BackingRegistry`] host device FD transfer (`export_devices` /
//! `import_device`), onto `rvisor-warden-snapshot`'s single-commit `RVHO`
//! blue-green handover protocol over [`UnixSocketHandoverTransport`] (`SCM_RIGHTS`).
//!
//! # Safety & Correctness Invariants
//! - **Rollback safety on Blue:** As soon as `export_space_live` succeeds,
//!   [`BlueLiveStubHandoverState::exported`] is marked `true`. Any subsequent error,
//!   pre-commit crash, peer rejection, or unwind panic triggers
//!   `abort_space_handoff` (via `thaw_on_rollback` or the RAII `Drop` guard),
//!   unfreezing Blue's live stub with zero disruption.
//! - **Commit safety on Blue:** In `exit_after_commit`, Blue marks `committed = true`
//!   and calls `commit_space_handoff` strictly before dropping handles or returning,
//!   so Blue's lifeline/drop never tears down the live stub now owned by Green.
//! - **Passive staging on Green:** Before `Commit`, Green validates the envelope,
//!   verifies `stub_abi_digest`, imports optional backing regions/devices, and stages
//!   a [`StagedLiveSpace`] via `import_space_live` (zero stub RPCs). Any pre-commit
//!   rejection, crash, or panic drops `StagedLiveSpace` and unregisters/releases
//!   imported backing resources without disturbing Blue's live stub.
//! - **Lock discipline:** `rvisor_kernel_table::held_lock_count() == 0` is verified
//!   at every Blue and Green handover callback boundary so no kernel lock is held
//!   across `UnixSocketHandoverTransport` I/O.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::OwnedFd;
use std::sync::Arc;

use rvisor_kernel_core::{Host, RegionId, SpaceId};
use rvisor_kernel_platform::{
    BackingRegistry, ExportedRegion, LIVE_STUB_FD_COUNT, LinuxHost, LiveStubExportV1, RegionKind,
    SeccompTrapPlatform, StagedLiveSpace, stub_abi_digest,
};
use rvisor_kernel_table::held_lock_count;
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_snapshot::{
    BlueHandoverCallbacks, BlueHandoverOutcome, CrashInjector, ExtentPayloadDescriptor,
    ExternalFdDescriptor, ExternalFdKind, GreenHandoverCallbacks, GreenHandoverOutcome,
    HandoverEnvelope, HandoverError, HandoverMetadata, PlacementEpochFence, run_blue_handover,
    run_green_handover,
};

use crate::handover_transport::{UnixSocketHandoverTransport, create_payload_fd, read_payload_fd};

/// Binary magic header for the live stub handover inline metadata payload (`"RVLH"`).
pub const LIVE_STUB_HANDOVER_INLINE_MAGIC: [u8; 4] =
    rvisor_protocol::magic::LIVE_STUB_HANDOVER_INLINE_MAGIC;

/// Current wire version for the live stub handover inline metadata payload.
pub const LIVE_STUB_HANDOVER_INLINE_VERSION: u16 = 1;

/// Maximum number of fd-backed [`LinuxHost`] regions carried in a single
/// [`LiveStubHandoverInlineMeta`] frame.
pub const MAX_LIVE_STUB_REGIONS: usize = 65_536;

/// Canonical [`ExtentPayloadDescriptor::label`] for the serialized
/// [`LiveStubExportV1::to_bytes`] payload FD.
pub const EXTENT_LABEL_LIVE_STUB_EXPORT: &str = "live_stub_export_v1";

/// Canonical [`ExternalFdDescriptor::label`] for each transferred live stub
/// descriptor from [`SeccompTrapPlatform::export_space_live`].
pub const EXTERNAL_FD_LABEL_LIVE_STUB_FD: &str = "live_stub_fd";

/// Canonical [`ExternalFdDescriptor::label`] for each transferred fd-backed
/// region descriptor from [`LinuxHost::export_regions`].
pub const EXTERNAL_FD_LABEL_BACKING_REGION: &str = "live_stub_backing_region";

/// Canonical [`ExternalFdDescriptor::label`] for each transferred host device
/// descriptor from [`BackingRegistry::export_devices`].
pub const EXTERNAL_FD_LABEL_BACKING_DEVICE: &str = "live_stub_backing_device";

const REGION_KIND_SHARED_MEMFD: u8 = 0;
const REGION_KIND_PRIVATE_FILE: u8 = 1;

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

fn release_imported_regions(host: Option<&Arc<LinuxHost>>, ids: &[RegionId]) {
    if let Some(host) = host {
        for &region_id in ids {
            let _ = host.release_region(region_id);
        }
    }
}

fn unregister_imported_devices(registry: Option<&Arc<BackingRegistry>>, ids: &[u32]) {
    if let Some(reg) = registry {
        for &device_id in ids {
            let _ = reg.unregister_device(device_id);
        }
    }
}

// ============================================================================
// Inline Live Stub Metadata Codec (`"RVLH"` v1)
// ============================================================================

/// Wire metadata for one fd-backed [`LinuxHost`] region exported alongside a
/// live stub space.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveStubRegionMeta {
    pub region_id: u64,
    pub kind: RegionKind,
    pub fd_offset: u64,
    pub len: u64,
    pub source_id: Option<u64>,
    /// Exact [`ExternalFdDescriptor::logical_id`] matching the transferred
    /// `EXTERNAL_FD_LABEL_BACKING_REGION` descriptor.
    pub logical_id: u32,
}

/// Inline metadata carried in [`HandoverEnvelope::inline_payload`] for live
/// stub descriptor handover (`"RVLH"` v1).
///
/// Wire layout (little-endian):
/// - `[0..4]`   magic = `b"RVLH"`
/// - `[4..6]`   version = `1u16`
/// - `[6..8]`   reserved (`0u16`)
/// - `[8..12]`  `stub_fd_count` (`u32`)
/// - `[12..16]` `region_count` (`u32`, `<= MAX_LIVE_STUB_REGIONS`)
/// - `[16..20]` `device_fd_count` (`u32`)
/// - Followed by `region_count` fixed 40-byte records:
///   - `[0..8]`   `region_id` (`u64`)
///   - `[8]`      `kind` (`0` = `SharedMemfd`, `1` = `PrivateFile`)
///   - `[9]`      `has_source_id` (`0` = `None`, `1` = `Some`)
///   - `[10..12]` reserved (`0u16`)
///   - `[12..16]` `logical_id` (`u32`)
///   - `[16..24]` `fd_offset` (`u64`)
///   - `[24..32]` `len` (`u64`)
///   - `[32..40]` `source_id` (`u64`, must be `0` if `has_source_id == 0`)
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveStubHandoverInlineMeta {
    pub stub_fd_count: u32,
    pub regions: Vec<LiveStubRegionMeta>,
    pub device_fd_count: u32,
}

impl LiveStubHandoverInlineMeta {
    const HEADER_LEN: usize = 4 + 2 + 2 + 4 + 4 + 4;
    const REGION_RECORD_LEN: usize = 8 + 1 + 1 + 2 + 4 + 8 + 8 + 8;

    /// Encode this metadata into a versioned `"RVLH"` v1 wire frame.
    pub fn encode(&self) -> Result<Vec<u8>, HandoverError> {
        if self.regions.len() > MAX_LIVE_STUB_REGIONS {
            return Err(HandoverError::InvalidEnvelope(format!(
                "live stub handover region count {} exceeds limit {MAX_LIVE_STUB_REGIONS}",
                self.regions.len()
            )));
        }
        let region_count = u32::try_from(self.regions.len()).map_err(|_| {
            HandoverError::InvalidEnvelope("live stub handover region count overflows u32".into())
        })?;

        let mut out =
            Vec::with_capacity(Self::HEADER_LEN + self.regions.len() * Self::REGION_RECORD_LEN);
        out.extend_from_slice(&LIVE_STUB_HANDOVER_INLINE_MAGIC);
        out.extend_from_slice(&LIVE_STUB_HANDOVER_INLINE_VERSION.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&self.stub_fd_count.to_le_bytes());
        out.extend_from_slice(&region_count.to_le_bytes());
        out.extend_from_slice(&self.device_fd_count.to_le_bytes());
        debug_assert_eq!(out.len(), Self::HEADER_LEN);

        for region in &self.regions {
            let kind_byte = match region.kind {
                RegionKind::SharedMemfd => REGION_KIND_SHARED_MEMFD,
                RegionKind::PrivateFile => REGION_KIND_PRIVATE_FILE,
                RegionKind::PrivateAnon => {
                    return Err(HandoverError::InvalidEnvelope(
                        "PrivateAnon region cannot be exported for live stub handover".into(),
                    ));
                }
            };
            let (has_source_id, source_id) = match region.source_id {
                Some(id) => (1u8, id),
                None => (0u8, 0u64),
            };
            out.extend_from_slice(&region.region_id.to_le_bytes());
            out.push(kind_byte);
            out.push(has_source_id);
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&region.logical_id.to_le_bytes());
            out.extend_from_slice(&region.fd_offset.to_le_bytes());
            out.extend_from_slice(&region.len.to_le_bytes());
            out.extend_from_slice(&source_id.to_le_bytes());
        }
        Ok(out)
    }

    /// Strictly decode and validate an `"RVLH"` v1 wire frame.
    pub fn decode(bytes: &[u8]) -> Result<Self, HandoverError> {
        if bytes.len() < Self::HEADER_LEN {
            return Err(HandoverError::InvalidEnvelope(format!(
                "truncated live stub handover inline metadata: expected at least {} bytes, got {}",
                Self::HEADER_LEN,
                bytes.len()
            )));
        }
        if bytes[0..4] != LIVE_STUB_HANDOVER_INLINE_MAGIC {
            return Err(HandoverError::InvalidEnvelope(
                "invalid live stub handover inline metadata magic".into(),
            ));
        }
        let ver = u16::from_le_bytes([bytes[4], bytes[5]]);
        if ver != LIVE_STUB_HANDOVER_INLINE_VERSION {
            return Err(HandoverError::Protocol(format!(
                "unsupported live stub handover inline metadata version {ver}"
            )));
        }
        let reserved = u16::from_le_bytes([bytes[6], bytes[7]]);
        if reserved != 0 {
            return Err(HandoverError::Protocol(
                "non-zero reserved field in live stub handover inline metadata".into(),
            ));
        }
        let stub_fd_count = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let region_count =
            u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        let device_fd_count = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);

        if region_count > MAX_LIVE_STUB_REGIONS {
            return Err(HandoverError::InvalidEnvelope(format!(
                "live stub handover region count {region_count} exceeds limit {MAX_LIVE_STUB_REGIONS}"
            )));
        }
        let records_len = region_count
            .checked_mul(Self::REGION_RECORD_LEN)
            .ok_or_else(|| {
                HandoverError::InvalidEnvelope("live stub handover region bytes overflow".into())
            })?;
        let expected_len = Self::HEADER_LEN.checked_add(records_len).ok_or_else(|| {
            HandoverError::InvalidEnvelope(
                "live stub handover inline metadata size overflow".into(),
            )
        })?;
        if bytes.len() != expected_len {
            return Err(HandoverError::InvalidEnvelope(format!(
                "invalid live stub handover inline metadata length: expected {expected_len}, got {}",
                bytes.len()
            )));
        }

        let mut regions = Vec::with_capacity(region_count);
        let mut seen_logical_ids = BTreeSet::new();
        let mut seen_region_ids = BTreeSet::new();
        for i in 0..region_count {
            let off = Self::HEADER_LEN + i * Self::REGION_RECORD_LEN;
            let region_id = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            let kind = match bytes[off + 8] {
                REGION_KIND_SHARED_MEMFD => RegionKind::SharedMemfd,
                REGION_KIND_PRIVATE_FILE => RegionKind::PrivateFile,
                other => {
                    return Err(HandoverError::Protocol(format!(
                        "invalid live stub handover region kind {other}"
                    )));
                }
            };
            let has_source_id = bytes[off + 9];
            if has_source_id > 1 {
                return Err(HandoverError::Protocol(format!(
                    "invalid live stub handover has_source_id flag {has_source_id}"
                )));
            }
            let rec_reserved = u16::from_le_bytes([bytes[off + 10], bytes[off + 11]]);
            if rec_reserved != 0 {
                return Err(HandoverError::Protocol(
                    "non-zero reserved field in live stub handover region record".into(),
                ));
            }
            let logical_id = u32::from_le_bytes(bytes[off + 12..off + 16].try_into().unwrap());
            let fd_offset = u64::from_le_bytes(bytes[off + 16..off + 24].try_into().unwrap());
            let len = u64::from_le_bytes(bytes[off + 24..off + 32].try_into().unwrap());
            let raw_source_id = u64::from_le_bytes(bytes[off + 32..off + 40].try_into().unwrap());
            let source_id = if has_source_id == 1 {
                Some(raw_source_id)
            } else {
                if raw_source_id != 0 {
                    return Err(HandoverError::Protocol(
                        "non-zero source_id when has_source_id is 0".into(),
                    ));
                }
                None
            };
            if !seen_logical_ids.insert(logical_id) {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "duplicate live stub backing region logical_id {logical_id}"
                )));
            }
            if !seen_region_ids.insert(region_id) {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "duplicate live stub backing region_id {region_id}"
                )));
            }
            regions.push(LiveStubRegionMeta {
                region_id,
                kind,
                fd_offset,
                len,
                source_id,
                logical_id,
            });
        }

        Ok(Self {
            stub_fd_count,
            regions,
            device_fd_count,
        })
    }
}

// ============================================================================
// Blue Side: Export Live Stub + Optional Backing Regions/Devices -> Commit/Abort
// ============================================================================

/// Configuration for the Blue side of a live stub `RVHO` blue-green handover.
#[derive(Clone, Debug)]
pub struct BlueLiveStubHandoverConfig {
    pub build_id: u32,
    pub min_compatible_build: u32,
    pub schema_epoch: u32,
    pub job_id: JobId,
    pub placement_epoch: PlacementEpoch,
    pub handover_id: u64,
}

/// Live Blue-side platform state participating in an `RVHO` live stub handover.
pub struct BlueLiveStubHandoverState {
    pub platform: Arc<SeccompTrapPlatform>,
    pub space_id: SpaceId,
    pub linux_host: Option<Arc<LinuxHost>>,
    pub backing_registry: Option<Arc<BackingRegistry>>,
    /// `true` while Blue's space is exported and fenced during the handover window.
    pub exported: bool,
    /// `true` once Blue has committed the handoff via `commit_space_handoff`.
    pub committed: bool,
}

impl BlueLiveStubHandoverState {
    /// Wrap Blue's [`SeccompTrapPlatform`], target [`SpaceId`], and optional
    /// [`LinuxHost`] / [`BackingRegistry`].
    pub fn new(
        platform: Arc<SeccompTrapPlatform>,
        space_id: SpaceId,
        linux_host: Option<Arc<LinuxHost>>,
        backing_registry: Option<Arc<BackingRegistry>>,
    ) -> Self {
        Self {
            platform,
            space_id,
            linux_host,
            backing_registry,
            exported: false,
            committed: false,
        }
    }
}

/// Result returned by [`handover_live_stub_blue`].
#[derive(Debug)]
pub struct BlueLiveStubHandoverResult {
    pub outcome: BlueHandoverOutcome,
    /// Number of `held_lock_count() == 0` assertions verified across Blue callbacks.
    pub lock_checks_passed: usize,
    /// Number of live stub FDs exported from [`SeccompTrapPlatform::export_space_live`].
    pub exported_stub_fds: usize,
    /// Number of fd-backed regions exported from [`LinuxHost::export_regions`].
    pub exported_regions: usize,
    /// Number of host device FDs exported from [`BackingRegistry::export_devices`].
    pub exported_device_fds: usize,
    /// Any platform error encountered while committing or aborting the handoff.
    pub handoff_cleanup_error: Option<String>,
}

/// Execute the Blue side of a live stub descriptor `RVHO` blue-green handover
/// over [`UnixSocketHandoverTransport`].
pub fn handover_live_stub_blue(
    state: &mut BlueLiveStubHandoverState,
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut PlacementEpochFence,
    injector: &CrashInjector,
    config: BlueLiveStubHandoverConfig,
) -> BlueLiveStubHandoverResult {
    struct BlueLiveStubCallbacks<'a> {
        state: &'a mut BlueLiveStubHandoverState,
        config: BlueLiveStubHandoverConfig,
        prepared: bool,
        lock_checks_passed: usize,
        exported_stub_fds: usize,
        exported_regions: usize,
        exported_device_fds: usize,
        handoff_cleanup_error: Option<String>,
    }

    impl BlueLiveStubCallbacks<'_> {
        fn rollback_if_needed(&mut self) {
            if self.state.exported && !self.state.committed {
                if let Err(err) = self.state.platform.abort_space_handoff(self.state.space_id) {
                    self.handoff_cleanup_error
                        .get_or_insert_with(|| format!("abort_space_handoff failed: {err:?}"));
                }
                self.state.exported = false;
            }
        }
    }

    impl Drop for BlueLiveStubCallbacks<'_> {
        fn drop(&mut self) {
            self.rollback_if_needed();
        }
    }

    impl BlueHandoverCallbacks<OwnedFd> for BlueLiveStubCallbacks<'_> {
        fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<OwnedFd>), HandoverError> {
            check_no_held_locks(
                "blue::live_stub::prepare::entry",
                &mut self.lock_checks_passed,
            )?;

            // 1. Export the live stub space and immediately mark `exported = true` so
            //    any subsequent error or panic triggers `abort_space_handoff`.
            let (export, stub_fds) = self
                .state
                .platform
                .export_space_live(self.state.space_id)
                .map_err(|e| HandoverError::Callback(format!("export_space_live failed: {e:?}")))?;
            self.state.exported = true;

            if stub_fds.len() != LIVE_STUB_FD_COUNT {
                return Err(HandoverError::Protocol(format!(
                    "export_space_live returned {} FDs, expected {LIVE_STUB_FD_COUNT}",
                    stub_fds.len()
                )));
            }
            let stub_fd_count = u32::try_from(stub_fds.len()).map_err(|_| {
                HandoverError::Protocol("exported live stub FD count overflows u32".into())
            })?;

            let mut fds: Vec<OwnedFd> = Vec::new();
            let mut extents: Vec<ExtentPayloadDescriptor> = Vec::new();
            let mut external_fds: Vec<ExternalFdDescriptor> = Vec::new();

            // 2. Pack `LiveStubExportV1::to_bytes()` into an anonymous payload FD.
            let export_bytes = export.to_bytes();
            let export_fd = create_payload_fd(&export_bytes)?;
            let export_fd_idx = u32::try_from(fds.len())
                .map_err(|_| HandoverError::Protocol("handover FD count overflows u32".into()))?;
            fds.push(export_fd);
            extents.push(ExtentPayloadDescriptor {
                object_id: export.old_space_id,
                label: EXTENT_LABEL_LIVE_STUB_EXPORT.to_owned(),
                byte_len: export_bytes.len() as u64,
                fd_index: export_fd_idx,
                sha256: None,
            });

            // 3. Attach the exported stub FDs preserving exact `0..LIVE_STUB_FD_COUNT` order.
            for (idx, fd) in stub_fds.into_iter().enumerate() {
                let logical_id = u32::try_from(idx).map_err(|_| {
                    HandoverError::Protocol("live stub FD logical_id overflows u32".into())
                })?;
                let fd_index = u32::try_from(fds.len()).map_err(|_| {
                    HandoverError::Protocol("handover FD count overflows u32".into())
                })?;
                fds.push(fd);
                external_fds.push(ExternalFdDescriptor {
                    kind: ExternalFdKind::CustomPipe,
                    logical_id,
                    label: EXTERNAL_FD_LABEL_LIVE_STUB_FD.to_owned(),
                    fd_index,
                });
            }
            self.exported_stub_fds = stub_fd_count as usize;

            // 4. Optionally export fd-backed `LinuxHost` regions (duplicating FDs without
            //    removing them from Blue so rollback stays lossless).
            let mut region_metas = Vec::new();
            if let Some(ref host) = self.state.linux_host {
                let exported_regions = host.export_regions().map_err(|e| {
                    HandoverError::Callback(format!("LinuxHost::export_regions failed: {e:?}"))
                })?;
                region_metas.reserve(exported_regions.len());
                for (idx, region) in exported_regions.into_iter().enumerate() {
                    let logical_id = u32::try_from(idx).map_err(|_| {
                        HandoverError::Protocol("backing region logical_id overflows u32".into())
                    })?;
                    let fd_index = u32::try_from(fds.len()).map_err(|_| {
                        HandoverError::Protocol("handover FD count overflows u32".into())
                    })?;
                    fds.push(region.fd);
                    external_fds.push(ExternalFdDescriptor {
                        kind: ExternalFdKind::CustomPipe,
                        logical_id,
                        label: EXTERNAL_FD_LABEL_BACKING_REGION.to_owned(),
                        fd_index,
                    });
                    region_metas.push(LiveStubRegionMeta {
                        region_id: region.region_id.0,
                        kind: region.kind,
                        fd_offset: region.fd_offset,
                        len: region.len,
                        source_id: region.source_id,
                        logical_id,
                    });
                }
            }
            self.exported_regions = region_metas.len();

            // 5. Optionally export `BackingRegistry` device FDs (duplicating FDs without
            //    removing them from Blue).
            let mut device_fd_count: usize = 0;
            if let Some(ref reg) = self.state.backing_registry {
                let exported_devices = reg.export_devices().map_err(|e| {
                    HandoverError::Callback(format!("BackingRegistry::export_devices failed: {e}"))
                })?;
                for (device_id, fd) in exported_devices {
                    let fd_index = u32::try_from(fds.len()).map_err(|_| {
                        HandoverError::Protocol("handover FD count overflows u32".into())
                    })?;
                    fds.push(fd);
                    external_fds.push(ExternalFdDescriptor {
                        kind: ExternalFdKind::CustomPipe,
                        logical_id: device_id,
                        label: EXTERNAL_FD_LABEL_BACKING_DEVICE.to_owned(),
                        fd_index,
                    });
                    device_fd_count += 1;
                }
            }
            self.exported_device_fds = device_fd_count;

            let device_fd_count_u32 = u32::try_from(device_fd_count).map_err(|_| {
                HandoverError::Protocol("exported backing device FD count overflows u32".into())
            })?;
            let expected_fd_count = u32::try_from(fds.len()).map_err(|_| {
                HandoverError::Protocol("handover expected FD count overflows u32".into())
            })?;

            let inline_meta = LiveStubHandoverInlineMeta {
                stub_fd_count,
                regions: region_metas,
                device_fd_count: device_fd_count_u32,
            };
            let inline_payload = inline_meta.encode()?;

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

            check_no_held_locks(
                "blue::live_stub::prepare::exit",
                &mut self.lock_checks_passed,
            )?;
            self.prepared = true;
            Ok((envelope, fds))
        }

        fn thaw_on_rollback(&mut self) {
            if self.prepared || self.state.exported {
                assert_eq!(
                    held_lock_count(),
                    0,
                    "lock discipline violation at blue::live_stub::thaw_on_rollback"
                );
                self.lock_checks_passed += 1;
            }
            self.rollback_if_needed();
        }

        fn exit_after_commit(&mut self) {
            // Mark committed and detach Blue's space strictly BEFORE any assertion or
            // handle drop so Blue's lifeline/drop NEVER tears down the live stub now
            // owned by Green.
            if self.state.exported && !self.state.committed {
                self.state.committed = true;
                if let Err(err) = self
                    .state
                    .platform
                    .commit_space_handoff(self.state.space_id)
                {
                    self.handoff_cleanup_error
                        .get_or_insert_with(|| format!("commit_space_handoff failed: {err:?}"));
                }
                self.state.exported = false;
            }
            assert_eq!(
                held_lock_count(),
                0,
                "lock discipline violation at blue::live_stub::exit_after_commit"
            );
            self.lock_checks_passed += 1;
        }
    }

    let mut cb = BlueLiveStubCallbacks {
        state,
        config,
        prepared: false,
        lock_checks_passed: 0,
        exported_stub_fds: 0,
        exported_regions: 0,
        exported_device_fds: 0,
        handoff_cleanup_error: None,
    };

    let outcome = run_blue_handover(transport, lease_fence, injector, &mut cb);
    BlueLiveStubHandoverResult {
        outcome,
        lock_checks_passed: cb.lock_checks_passed,
        exported_stub_fds: cb.exported_stub_fds,
        exported_regions: cb.exported_regions,
        exported_device_fds: cb.exported_device_fds,
        handoff_cleanup_error: cb.handoff_cleanup_error.take(),
    }
}

// ============================================================================
// Green Side: Validate & Stage Passive Space -> Activate on Commit or Abort
// ============================================================================

/// Optional callback invoked on Green right after staging a [`StagedLiveSpace`]
/// (strictly before `Ready` / `Commit`).
pub type OnStagedLiveStubHook<'a> =
    Box<dyn FnMut(&StagedLiveSpace) -> Result<(), HandoverError> + 'a>;

/// Configuration for the Green side of a live stub `RVHO` blue-green handover.
pub struct GreenLiveStubHandoverConfig<'a> {
    pub green_build_id: u32,
    pub platform: Arc<SeccompTrapPlatform>,
    pub linux_host: Option<Arc<LinuxHost>>,
    pub backing_registry: Option<Arc<BackingRegistry>>,
    pub on_staged: Option<OnStagedLiveStubHook<'a>>,
}

/// Result returned by [`handover_live_stub_green`].
#[derive(Debug)]
pub struct GreenLiveStubHandoverResult {
    pub outcome: GreenHandoverOutcome,
    /// Activated [`SpaceId`] on Green's [`SeccompTrapPlatform`] (present iff `Commit` succeeded).
    pub space_id: Option<SpaceId>,
    /// OS PID of the adopted live stub process (present iff `Commit` succeeded).
    pub stub_pid: Option<i32>,
    /// Original Blue [`SpaceId`] from [`LiveStubExportV1::old_space_id`].
    pub old_space_id: Option<SpaceId>,
    /// [`RegionId`]s imported into Green's [`LinuxHost`] (present iff `Commit` succeeded).
    pub imported_region_ids: Vec<RegionId>,
    /// Device IDs imported into Green's [`BackingRegistry`] (present iff `Commit` succeeded).
    pub imported_device_ids: Vec<u32>,
    /// `true` if `abort_staged` ran on pre-commit failure/rejection/crash.
    pub aborted: bool,
    /// Number of `held_lock_count() == 0` assertions verified across Green callbacks.
    pub lock_checks_passed: usize,
}

struct StagedGreenLiveStub {
    staged_space: StagedLiveSpace,
    old_space_id: SpaceId,
    imported_region_ids: Vec<RegionId>,
    imported_device_ids: Vec<u32>,
}

/// Execute the Green side of a live stub descriptor `RVHO` blue-green handover
/// over [`UnixSocketHandoverTransport`].
pub fn handover_live_stub_green(
    transport: &mut UnixSocketHandoverTransport,
    lease_fence: &mut PlacementEpochFence,
    injector: &CrashInjector,
    config: GreenLiveStubHandoverConfig<'_>,
) -> GreenLiveStubHandoverResult {
    struct GreenLiveStubCallbacks<'a> {
        config: GreenLiveStubHandoverConfig<'a>,
        staged: Option<StagedGreenLiveStub>,
        space_id: Option<SpaceId>,
        stub_pid: Option<i32>,
        old_space_id: Option<SpaceId>,
        imported_region_ids: Vec<RegionId>,
        imported_device_ids: Vec<u32>,
        aborted: bool,
        lock_checks_passed: usize,
    }

    impl GreenLiveStubCallbacks<'_> {
        fn effective_backing_registry(&self) -> Option<Arc<BackingRegistry>> {
            self.config
                .backing_registry
                .clone()
                .or_else(|| self.config.linux_host.as_ref().map(|h| h.registry()))
        }

        fn cleanup_staged(&mut self) {
            if let Some(staged) = self.staged.take() {
                // Dropping `StagedLiveSpace` closes only Green's duplicated FDs and
                // mappings without signalling or killing Blue's live stub.
                drop(staged.staged_space);
                let reg = self.effective_backing_registry();
                unregister_imported_devices(reg.as_ref(), &staged.imported_device_ids);
                release_imported_regions(
                    self.config.linux_host.as_ref(),
                    &staged.imported_region_ids,
                );
            }
        }
    }

    impl Drop for GreenLiveStubCallbacks<'_> {
        fn drop(&mut self) {
            self.cleanup_staged();
        }
    }

    impl GreenHandoverCallbacks<OwnedFd> for GreenLiveStubCallbacks<'_> {
        fn load_and_upgrade(
            &mut self,
            envelope: &HandoverEnvelope,
            fds: Vec<OwnedFd>,
        ) -> Result<(), HandoverError> {
            check_no_held_locks(
                "green::live_stub::load_and_upgrade::entry",
                &mut self.lock_checks_passed,
            )?;

            if envelope.expected_fd_count as usize != fds.len() {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "live stub handover FD count mismatch: expected {}, received {}",
                    envelope.expected_fd_count,
                    fds.len()
                )));
            }
            if !envelope.tables.is_empty() {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "unexpected non-empty tables in live stub handover envelope ({} table descriptors)",
                    envelope.tables.len()
                )));
            }

            let inline_meta = LiveStubHandoverInlineMeta::decode(&envelope.inline_payload)?;
            if inline_meta.stub_fd_count as usize != LIVE_STUB_FD_COUNT {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "live stub FD count mismatch: inline metadata declares {}, platform expects {LIVE_STUB_FD_COUNT}",
                    inline_meta.stub_fd_count
                )));
            }

            let mut fd_slots: Vec<Option<OwnedFd>> = fds.into_iter().map(Some).collect();

            // 1. Read and decode the `LiveStubExportV1` extent payload (rejecting any
            //    unknown extent labels fail-closed).
            let mut export_bytes_opt: Option<Vec<u8>> = None;
            for desc in &envelope.extents {
                if desc.label != EXTENT_LABEL_LIVE_STUB_EXPORT {
                    return Err(HandoverError::InvalidEnvelope(format!(
                        "unexpected extent label `{}` in live stub handover envelope",
                        desc.label
                    )));
                }
                if export_bytes_opt.is_some() {
                    return Err(HandoverError::InvalidEnvelope(format!(
                        "duplicate `{EXTENT_LABEL_LIVE_STUB_EXPORT}` extent payload"
                    )));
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
                export_bytes_opt = Some(read_payload_fd(&fd, &desc.label, expected_len)?);
            }

            let export_bytes = export_bytes_opt.ok_or_else(|| {
                HandoverError::InvalidEnvelope(format!(
                    "missing required `{EXTENT_LABEL_LIVE_STUB_EXPORT}` extent payload"
                ))
            })?;
            let export = LiveStubExportV1::from_bytes(&export_bytes).map_err(|e| {
                HandoverError::Protocol(format!("decode LiveStubExportV1 failed: {e:?}"))
            })?;
            if export.stub_abi_digest != stub_abi_digest() {
                return Err(HandoverError::Protocol(
                    "live stub ABI digest mismatch between Blue and Green".into(),
                ));
            }
            self.old_space_id = Some(SpaceId(export.old_space_id));

            // 2. Collect exported live stub FDs, optional `LinuxHost` fd-backed regions,
            //    and optional `BackingRegistry` device FDs in a single fail-closed pass
            //    rejecting any unknown external FD label.
            let mut stub_fd_slots: Vec<Option<OwnedFd>> =
                (0..LIVE_STUB_FD_COUNT).map(|_| None).collect();
            let mut seen_stub_logical_ids = BTreeSet::new();
            let mut region_fds: BTreeMap<u32, OwnedFd> = BTreeMap::new();
            let mut seen_device_ids = BTreeSet::new();
            let mut device_fds: Vec<(u32, OwnedFd)> = Vec::new();

            for ext in &envelope.external_fds {
                match ext.label.as_str() {
                    EXTERNAL_FD_LABEL_LIVE_STUB_FD => {
                        if ext.kind != ExternalFdKind::CustomPipe {
                            return Err(HandoverError::InvalidEnvelope(format!(
                                "unexpected ExternalFdKind {:?} for `{EXTERNAL_FD_LABEL_LIVE_STUB_FD}`",
                                ext.kind
                            )));
                        }
                        if !seen_stub_logical_ids.insert(ext.logical_id) {
                            return Err(HandoverError::InvalidEnvelope(format!(
                                "duplicate live stub FD logical_id {}",
                                ext.logical_id
                            )));
                        }
                        let slot_idx = ext.logical_id as usize;
                        if slot_idx >= LIVE_STUB_FD_COUNT {
                            return Err(HandoverError::InvalidEnvelope(format!(
                                "live stub FD logical_id {} out of range 0..{LIVE_STUB_FD_COUNT}",
                                ext.logical_id
                            )));
                        }
                        let fd = fd_slots
                            .get_mut(ext.fd_index as usize)
                            .and_then(Option::take)
                            .ok_or_else(|| {
                                HandoverError::InvalidEnvelope(format!(
                                    "missing live stub fd_index {}",
                                    ext.fd_index
                                ))
                            })?;
                        stub_fd_slots[slot_idx] = Some(fd);
                    }
                    EXTERNAL_FD_LABEL_BACKING_REGION => {
                        if ext.kind != ExternalFdKind::CustomPipe {
                            return Err(HandoverError::InvalidEnvelope(format!(
                                "unexpected ExternalFdKind {:?} for `{EXTERNAL_FD_LABEL_BACKING_REGION}`",
                                ext.kind
                            )));
                        }
                        if region_fds.contains_key(&ext.logical_id) {
                            return Err(HandoverError::InvalidEnvelope(format!(
                                "duplicate backing region logical_id {}",
                                ext.logical_id
                            )));
                        }
                        let fd = fd_slots
                            .get_mut(ext.fd_index as usize)
                            .and_then(Option::take)
                            .ok_or_else(|| {
                                HandoverError::InvalidEnvelope(format!(
                                    "missing backing region fd_index {}",
                                    ext.fd_index
                                ))
                            })?;
                        region_fds.insert(ext.logical_id, fd);
                    }
                    EXTERNAL_FD_LABEL_BACKING_DEVICE => {
                        if ext.kind != ExternalFdKind::CustomPipe {
                            return Err(HandoverError::InvalidEnvelope(format!(
                                "unexpected ExternalFdKind {:?} for `{EXTERNAL_FD_LABEL_BACKING_DEVICE}`",
                                ext.kind
                            )));
                        }
                        if !seen_device_ids.insert(ext.logical_id) {
                            return Err(HandoverError::InvalidEnvelope(format!(
                                "duplicate backing device logical_id {}",
                                ext.logical_id
                            )));
                        }
                        let fd = fd_slots
                            .get_mut(ext.fd_index as usize)
                            .and_then(Option::take)
                            .ok_or_else(|| {
                                HandoverError::InvalidEnvelope(format!(
                                    "missing backing device fd_index {}",
                                    ext.fd_index
                                ))
                            })?;
                        device_fds.push((ext.logical_id, fd));
                    }
                    other => {
                        return Err(HandoverError::InvalidEnvelope(format!(
                            "unexpected external FD label `{other}` in live stub handover envelope"
                        )));
                    }
                }
            }

            if seen_stub_logical_ids.len() != LIVE_STUB_FD_COUNT {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "live stub FD count mismatch: expected {LIVE_STUB_FD_COUNT}, envelope carries {}",
                    seen_stub_logical_ids.len()
                )));
            }
            let stub_fds: Vec<OwnedFd> = stub_fd_slots
                .into_iter()
                .enumerate()
                .map(|(i, slot)| {
                    slot.ok_or_else(|| {
                        HandoverError::InvalidEnvelope(format!(
                            "missing live stub FD for logical_id {i}"
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;

            if region_fds.len() != inline_meta.regions.len() {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "backing region FD count mismatch: inline metadata declares {}, envelope carries {}",
                    inline_meta.regions.len(),
                    region_fds.len()
                )));
            }

            if device_fds.len() != inline_meta.device_fd_count as usize {
                return Err(HandoverError::InvalidEnvelope(format!(
                    "backing device FD count mismatch: inline metadata declares {}, envelope carries {}",
                    inline_meta.device_fd_count,
                    device_fds.len()
                )));
            }

            // 3. Verify every transferred FD in `fd_slots` was consumed.
            if !fd_slots.iter().all(Option::is_none) {
                let unconsumed = fd_slots.iter().filter(|slot| slot.is_some()).count();
                return Err(HandoverError::InvalidEnvelope(format!(
                    "live stub handover envelope left {unconsumed} unconsumed FD(s)"
                )));
            }

            // 5. Import regions into Green's `LinuxHost` (tracking IDs for rollback).
            let mut imported_region_ids = Vec::with_capacity(inline_meta.regions.len());
            if !inline_meta.regions.is_empty() {
                let host = self.config.linux_host.as_ref().ok_or_else(|| {
                    HandoverError::Callback(
                        "envelope carries backing regions, but Green has no LinuxHost".into(),
                    )
                })?;
                for meta in &inline_meta.regions {
                    let Some(fd) = region_fds.remove(&meta.logical_id) else {
                        release_imported_regions(Some(host), &imported_region_ids);
                        return Err(HandoverError::InvalidEnvelope(format!(
                            "missing backing region FD for logical_id {}",
                            meta.logical_id
                        )));
                    };
                    let region_id = RegionId(meta.region_id);
                    if let Err(err) = host.import_region(ExportedRegion {
                        region_id,
                        kind: meta.kind,
                        fd_offset: meta.fd_offset,
                        len: meta.len,
                        source_id: meta.source_id,
                        fd,
                    }) {
                        release_imported_regions(Some(host), &imported_region_ids);
                        return Err(HandoverError::Callback(format!(
                            "LinuxHost::import_region({:?}) failed: {err:?}",
                            region_id
                        )));
                    }
                    imported_region_ids.push(region_id);
                }
            }

            // 6. Import device FDs into Green's `BackingRegistry` (tracking IDs for rollback).
            let mut imported_device_ids = Vec::with_capacity(device_fds.len());
            let effective_reg = self.effective_backing_registry();
            if !device_fds.is_empty() {
                let Some(ref reg) = effective_reg else {
                    release_imported_regions(self.config.linux_host.as_ref(), &imported_region_ids);
                    return Err(HandoverError::Callback(
                        "envelope carries backing device FDs, but Green has no BackingRegistry"
                            .into(),
                    ));
                };
                for (device_id, fd) in device_fds {
                    if let Err(err) = reg.import_device(device_id, fd) {
                        unregister_imported_devices(Some(reg), &imported_device_ids);
                        release_imported_regions(
                            self.config.linux_host.as_ref(),
                            &imported_region_ids,
                        );
                        return Err(HandoverError::Callback(format!(
                            "BackingRegistry::import_device({device_id}) failed: {err}"
                        )));
                    }
                    imported_device_ids.push(device_id);
                }
            }

            // 7. Passively validate & stage the live stub space (zero stub RPCs).
            let staged_space = match self.config.platform.import_space_live(&export, stub_fds) {
                Ok(staged) => staged,
                Err(err) => {
                    unregister_imported_devices(effective_reg.as_ref(), &imported_device_ids);
                    release_imported_regions(self.config.linux_host.as_ref(), &imported_region_ids);
                    return Err(HandoverError::Callback(format!(
                        "import_space_live failed: {err:?}"
                    )));
                }
            };

            // Store staged state immediately so any subsequent error or panic cleans up
            // via `abort_staged` / `Drop` without touching Blue's live stub.
            self.staged = Some(StagedGreenLiveStub {
                staged_space,
                old_space_id: SpaceId(export.old_space_id),
                imported_region_ids,
                imported_device_ids,
            });

            if let Some(ref mut hook) = self.config.on_staged
                && let Some(ref staged) = self.staged
                && let Err(err) = hook(&staged.staged_space)
            {
                self.cleanup_staged();
                return Err(err);
            }

            check_no_held_locks(
                "green::live_stub::load_and_upgrade::exit",
                &mut self.lock_checks_passed,
            )?;
            Ok(())
        }

        fn resume_guest(&mut self) -> Result<(), HandoverError> {
            check_no_held_locks(
                "green::live_stub::resume_guest::entry",
                &mut self.lock_checks_passed,
            )?;

            let staged = self.staged.take().ok_or_else(|| {
                HandoverError::Callback("resume_guest called without staged live stub space".into())
            })?;
            let stub_pid = staged.staged_space.stub_pid();

            let space_id = match self
                .config
                .platform
                .activate_live_space(staged.staged_space)
            {
                Ok(id) => id,
                Err(err) => {
                    let reg = self.effective_backing_registry();
                    unregister_imported_devices(reg.as_ref(), &staged.imported_device_ids);
                    release_imported_regions(
                        self.config.linux_host.as_ref(),
                        &staged.imported_region_ids,
                    );
                    return Err(HandoverError::Callback(format!(
                        "activate_live_space failed: {err:?}"
                    )));
                }
            };

            self.space_id = Some(space_id);
            self.stub_pid = Some(stub_pid);
            self.old_space_id = Some(staged.old_space_id);
            self.imported_region_ids = staged.imported_region_ids;
            self.imported_device_ids = staged.imported_device_ids;

            check_no_held_locks(
                "green::live_stub::resume_guest::exit",
                &mut self.lock_checks_passed,
            )?;
            Ok(())
        }

        fn abort_staged(&mut self) {
            assert_eq!(
                held_lock_count(),
                0,
                "lock discipline violation at green::live_stub::abort_staged"
            );
            self.lock_checks_passed += 1;
            self.cleanup_staged();
            self.aborted = true;
        }
    }

    let green_build_id = config.green_build_id;
    let mut cb = GreenLiveStubCallbacks {
        config,
        staged: None,
        space_id: None,
        stub_pid: None,
        old_space_id: None,
        imported_region_ids: Vec::new(),
        imported_device_ids: Vec::new(),
        aborted: false,
        lock_checks_passed: 0,
    };

    let outcome = run_green_handover(transport, green_build_id, lease_fence, injector, &mut cb);
    GreenLiveStubHandoverResult {
        outcome,
        space_id: cb.space_id,
        stub_pid: cb.stub_pid,
        old_space_id: cb.old_space_id,
        imported_region_ids: std::mem::take(&mut cb.imported_region_ids),
        imported_device_ids: std::mem::take(&mut cb.imported_device_ids),
        aborted: cb.aborted,
        lock_checks_passed: cb.lock_checks_passed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_meta_roundtrip_and_rejections() {
        let meta = LiveStubHandoverInlineMeta {
            stub_fd_count: LIVE_STUB_FD_COUNT as u32,
            regions: vec![
                LiveStubRegionMeta {
                    region_id: 1,
                    kind: RegionKind::SharedMemfd,
                    fd_offset: 0,
                    len: 4096,
                    source_id: None,
                    logical_id: 0,
                },
                LiveStubRegionMeta {
                    region_id: 42,
                    kind: RegionKind::PrivateFile,
                    fd_offset: 8192,
                    len: 16384,
                    source_id: Some(7),
                    logical_id: 1,
                },
            ],
            device_fd_count: 2,
        };
        let encoded = meta.encode().expect("encode");
        let decoded = LiveStubHandoverInlineMeta::decode(&encoded).expect("decode");
        assert_eq!(decoded, meta);

        // Truncated header
        assert!(matches!(
            LiveStubHandoverInlineMeta::decode(&encoded[..10]),
            Err(HandoverError::InvalidEnvelope(_))
        ));

        // Bad magic
        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            LiveStubHandoverInlineMeta::decode(&bad_magic),
            Err(HandoverError::InvalidEnvelope(_))
        ));

        // Unsupported version
        let mut bad_ver = encoded.clone();
        bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert!(matches!(
            LiveStubHandoverInlineMeta::decode(&bad_ver),
            Err(HandoverError::Protocol(_))
        ));

        // Non-zero reserved header bytes
        let mut bad_res = encoded.clone();
        bad_res[6] = 1;
        assert!(matches!(
            LiveStubHandoverInlineMeta::decode(&bad_res),
            Err(HandoverError::Protocol(_))
        ));

        // Trailing garbage
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(matches!(
            LiveStubHandoverInlineMeta::decode(&trailing),
            Err(HandoverError::InvalidEnvelope(_))
        ));

        // Invalid region kind
        let mut bad_kind = encoded.clone();
        bad_kind[LiveStubHandoverInlineMeta::HEADER_LEN + 8] = 9;
        assert!(matches!(
            LiveStubHandoverInlineMeta::decode(&bad_kind),
            Err(HandoverError::Protocol(_))
        ));

        // PrivateAnon rejected on encode
        let anon_meta = LiveStubHandoverInlineMeta {
            stub_fd_count: LIVE_STUB_FD_COUNT as u32,
            regions: vec![LiveStubRegionMeta {
                region_id: 99,
                kind: RegionKind::PrivateAnon,
                fd_offset: 0,
                len: 4096,
                source_id: None,
                logical_id: 0,
            }],
            device_fd_count: 0,
        };
        assert!(matches!(
            anon_meta.encode(),
            Err(HandoverError::InvalidEnvelope(_))
        ));

        // Duplicate region_id rejected on decode
        let dup_region_meta = LiveStubHandoverInlineMeta {
            stub_fd_count: LIVE_STUB_FD_COUNT as u32,
            regions: vec![
                LiveStubRegionMeta {
                    region_id: 5,
                    kind: RegionKind::SharedMemfd,
                    fd_offset: 0,
                    len: 4096,
                    source_id: None,
                    logical_id: 0,
                },
                LiveStubRegionMeta {
                    region_id: 5,
                    kind: RegionKind::SharedMemfd,
                    fd_offset: 0,
                    len: 4096,
                    source_id: None,
                    logical_id: 1,
                },
            ],
            device_fd_count: 0,
        };
        let dup_bytes = dup_region_meta.encode().expect("encode dup");
        assert!(matches!(
            LiveStubHandoverInlineMeta::decode(&dup_bytes),
            Err(HandoverError::InvalidEnvelope(_))
        ));
    }
}
