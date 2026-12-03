#![forbid(unsafe_code)]

//! Guest CPU feature descriptors, deterministic wire encoding/decoding, restore
//! compatibility validation, and arm64 PAC capture policy (Issue #457 Item 4).
//!
//! A sandbox computes its guest-visible CPU feature view once at boot and records
//! it in [`crate::SnapshotManifest::guest_cpu`]. On restore:
//! - The target host's CPU features must be a superset of the recorded descriptor
//!   (`host.is_superset_of(&recorded)`), including exact cache-line geometry
//!   (`DCZID_EL0` and `CTR_EL0` on arm64, `clflush_size` on x86-64).
//! - Once accepted, the restored sandbox keeps showing and re-recording the
//!   original boot-time descriptor rather than recomputing one from the new host.
//!
//! On arm64 hosts with Pointer Authentication (`HWCAP_PACA`), snapshot capture is
//! refused unless the host kernel disabled guest PAC address keys
//! (`guest_pac_keys_disabled() == true`), because PAC signatures depend on
//! per-process keys that cannot be migrated across processes.

use rvisor_kernel_arch::{FpStateLayout, arm64, x86_64};
use rvisor_kernel_task::{FpExtState, MAX_FP_EXT_TAIL_BYTES, MIN_FP_EXT_TAIL_BYTES};
use rvisor_protocol::HostArch;

use crate::error::SnapshotError;

/// Wire tag identifying an [`arm64::CpuFeatures`] payload inside [`GuestCpuFeatures`].
pub const GUEST_CPU_TAG_ARM64: u8 = 1;

/// Wire tag identifying an [`x86_64::CpuFeatures`] payload inside [`GuestCpuFeatures`].
pub const GUEST_CPU_TAG_X86_64: u8 = 2;

/// Exact byte length of a serialized [`arm64::CpuFeatures`] payload (72 bytes).
pub const ARM64_CPU_FEATURES_WIRE_LEN: usize = 72;

/// Exact byte length of a serialized [`x86_64::CpuFeatures`] payload (72 bytes).
pub const X86_64_CPU_FEATURES_WIRE_LEN: usize = 72;

const _: () = {
    assert!(core::mem::size_of::<arm64::CpuFeatures>() == ARM64_CPU_FEATURES_WIRE_LEN);
    assert!(core::mem::size_of::<x86_64::CpuFeatures>() == X86_64_CPU_FEATURES_WIRE_LEN);
};

/// Architecture-tagged guest-observable CPU feature descriptor stored in
/// [`crate::SnapshotManifest::guest_cpu`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GuestCpuFeatures {
    Arm64(arm64::CpuFeatures),
    X86_64(x86_64::CpuFeatures),
}

impl GuestCpuFeatures {
    /// Returns the [`HostArch`] corresponding to this descriptor.
    #[inline]
    pub const fn arch(&self) -> HostArch {
        match self {
            Self::Arm64(_) => HostArch::Arm64,
            Self::X86_64(_) => HostArch::X86_64,
        }
    }

    /// Encode this descriptor deterministically in explicit little-endian wire order:
    /// 1-byte architecture tag (`1` = `Arm64`, `2` = `X86_64`) followed by the
    /// 72-byte architecture-specific payload.
    pub fn encode_bytes(&self) -> Vec<u8> {
        match self {
            Self::Arm64(f) => {
                let mut out = Vec::with_capacity(1 + ARM64_CPU_FEATURES_WIRE_LEN);
                out.push(GUEST_CPU_TAG_ARM64);
                out.extend_from_slice(&f.hwcap.to_le_bytes());
                out.extend_from_slice(&f.hwcap2.to_le_bytes());
                out.extend_from_slice(&f.id_aa64isar0.to_le_bytes());
                out.extend_from_slice(&f.id_aa64isar1.to_le_bytes());
                out.extend_from_slice(&f.id_aa64pfr0.to_le_bytes());
                out.extend_from_slice(&f.id_aa64pfr1.to_le_bytes());
                out.extend_from_slice(&f.id_aa64mmfr0.to_le_bytes());
                out.extend_from_slice(&f.id_aa64mmfr1.to_le_bytes());
                out.extend_from_slice(&f.dczid_el0.to_le_bytes());
                out.extend_from_slice(&f.ctr_el0.to_le_bytes());
                debug_assert_eq!(out.len(), 1 + ARM64_CPU_FEATURES_WIRE_LEN);
                out
            }
            Self::X86_64(f) => {
                let mut out = Vec::with_capacity(1 + X86_64_CPU_FEATURES_WIRE_LEN);
                out.push(GUEST_CPU_TAG_X86_64);
                out.extend_from_slice(&f.vendor_id);
                out.extend_from_slice(&f.leaf1_ecx.to_le_bytes());
                out.extend_from_slice(&f.leaf1_edx.to_le_bytes());
                out.extend_from_slice(&f.leaf7_ebx.to_le_bytes());
                out.extend_from_slice(&f.leaf7_ecx.to_le_bytes());
                out.extend_from_slice(&f.leaf7_edx.to_le_bytes());
                out.extend_from_slice(&f.leaf7_1_eax.to_le_bytes());
                out.extend_from_slice(&f.ext_leaf1_ecx.to_le_bytes());
                out.extend_from_slice(&f.ext_leaf1_edx.to_le_bytes());
                out.push(f.phys_addr_bits);
                out.push(f.virt_addr_bits);
                out.push(f.clflush_size);
                out.push(f._pad);
                out.extend_from_slice(&f.xcr0.to_le_bytes());
                out.extend_from_slice(&f.reserved[0].to_le_bytes());
                out.extend_from_slice(&f.reserved[1].to_le_bytes());
                debug_assert_eq!(out.len(), 1 + X86_64_CPU_FEATURES_WIRE_LEN);
                out
            }
        }
    }

    /// Decode a [`GuestCpuFeatures`] payload from wire bytes. Rejects empty buffers,
    /// unknown architecture tags, truncated payloads, and trailing bytes with
    /// [`SnapshotError::InvalidManifest`].
    pub fn decode_bytes(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let (&tag, payload) = bytes
            .split_first()
            .ok_or_else(|| SnapshotError::InvalidManifest("guest_cpu payload is empty".into()))?;
        match tag {
            GUEST_CPU_TAG_ARM64 => {
                if payload.len() != ARM64_CPU_FEATURES_WIRE_LEN {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "arm64 guest_cpu payload must be {ARM64_CPU_FEATURES_WIRE_LEN} bytes, got {}",
                        payload.len()
                    )));
                }
                Ok(Self::Arm64(arm64::CpuFeatures {
                    hwcap: read_u64_le(payload, 0),
                    hwcap2: read_u64_le(payload, 8),
                    id_aa64isar0: read_u64_le(payload, 16),
                    id_aa64isar1: read_u64_le(payload, 24),
                    id_aa64pfr0: read_u64_le(payload, 32),
                    id_aa64pfr1: read_u64_le(payload, 40),
                    id_aa64mmfr0: read_u64_le(payload, 48),
                    id_aa64mmfr1: read_u64_le(payload, 56),
                    dczid_el0: read_u32_le(payload, 64),
                    ctr_el0: read_u32_le(payload, 68),
                }))
            }
            GUEST_CPU_TAG_X86_64 => {
                if payload.len() != X86_64_CPU_FEATURES_WIRE_LEN {
                    return Err(SnapshotError::InvalidManifest(format!(
                        "x86_64 guest_cpu payload must be {X86_64_CPU_FEATURES_WIRE_LEN} bytes, got {}",
                        payload.len()
                    )));
                }
                let mut vendor_id = [0u8; 12];
                vendor_id.copy_from_slice(&payload[0..12]);
                Ok(Self::X86_64(x86_64::CpuFeatures {
                    vendor_id,
                    leaf1_ecx: read_u32_le(payload, 12),
                    leaf1_edx: read_u32_le(payload, 16),
                    leaf7_ebx: read_u32_le(payload, 20),
                    leaf7_ecx: read_u32_le(payload, 24),
                    leaf7_edx: read_u32_le(payload, 28),
                    leaf7_1_eax: read_u32_le(payload, 32),
                    ext_leaf1_ecx: read_u32_le(payload, 36),
                    ext_leaf1_edx: read_u32_le(payload, 40),
                    phys_addr_bits: payload[44],
                    virt_addr_bits: payload[45],
                    clflush_size: payload[46],
                    _pad: payload[47],
                    xcr0: read_u64_le(payload, 48),
                    reserved: [read_u64_le(payload, 56), read_u64_le(payload, 64)],
                }))
            }
            other => Err(SnapshotError::InvalidManifest(format!(
                "unknown guest_cpu architecture tag {other}"
            ))),
        }
    }

    /// Verify that `host` can safely restore a snapshot whose guest was booted with `self`.
    ///
    /// Returns `Ok(())` when `host` is the same architecture and satisfies
    /// `host.is_superset_of(self)`. Otherwise returns
    /// [`SnapshotError::IncompatibleGuestCpu`] naming the mismatch.
    pub fn is_compatible_with_host(&self, host: &GuestCpuFeatures) -> Result<(), SnapshotError> {
        match (self, host) {
            (Self::Arm64(recorded), Self::Arm64(host_cpu)) => {
                if host_cpu.is_superset_of(recorded) {
                    return Ok(());
                }
                let mut reasons = Vec::new();
                let missing_hwcap = recorded.hwcap & !host_cpu.hwcap;
                if missing_hwcap != 0 {
                    reasons.push(format!("missing arm64 hwcap bits {missing_hwcap:#x}"));
                }
                let missing_hwcap2 = recorded.hwcap2 & !host_cpu.hwcap2;
                if missing_hwcap2 != 0 {
                    reasons.push(format!("missing arm64 hwcap2 bits {missing_hwcap2:#x}"));
                }
                if recorded.dczid_el0 != 0 && host_cpu.dczid_el0 != recorded.dczid_el0 {
                    reasons.push(format!(
                        "DCZID_EL0 mismatch (recorded {:#x}, host {:#x})",
                        recorded.dczid_el0, host_cpu.dczid_el0
                    ));
                }
                if recorded.ctr_el0 != 0 && host_cpu.ctr_el0 != recorded.ctr_el0 {
                    reasons.push(format!(
                        "CTR_EL0 mismatch (recorded {:#x}, host {:#x})",
                        recorded.ctr_el0, host_cpu.ctr_el0
                    ));
                }
                if reasons.is_empty() {
                    reasons.push("host arm64 ID_AA64* register capabilities are not a superset of recorded guest_cpu".into());
                }
                Err(SnapshotError::IncompatibleGuestCpu(reasons.join("; ")))
            }
            (Self::X86_64(recorded), Self::X86_64(host_cpu)) => {
                if host_cpu.is_superset_of(recorded) {
                    return Ok(());
                }
                let mut reasons = Vec::new();
                if (host_cpu.leaf1_ecx & recorded.leaf1_ecx) != recorded.leaf1_ecx {
                    reasons.push(format!(
                        "missing x86_64 leaf1_ecx bits {:#x}",
                        recorded.leaf1_ecx & !host_cpu.leaf1_ecx
                    ));
                }
                if (host_cpu.leaf1_edx & recorded.leaf1_edx) != recorded.leaf1_edx {
                    reasons.push(format!(
                        "missing x86_64 leaf1_edx bits {:#x}",
                        recorded.leaf1_edx & !host_cpu.leaf1_edx
                    ));
                }
                if (host_cpu.leaf7_ebx & recorded.leaf7_ebx) != recorded.leaf7_ebx {
                    reasons.push(format!(
                        "missing x86_64 leaf7_ebx bits {:#x}",
                        recorded.leaf7_ebx & !host_cpu.leaf7_ebx
                    ));
                }
                if (host_cpu.leaf7_ecx & recorded.leaf7_ecx) != recorded.leaf7_ecx {
                    reasons.push(format!(
                        "missing x86_64 leaf7_ecx bits {:#x}",
                        recorded.leaf7_ecx & !host_cpu.leaf7_ecx
                    ));
                }
                if (host_cpu.leaf7_edx & recorded.leaf7_edx) != recorded.leaf7_edx {
                    reasons.push(format!(
                        "missing x86_64 leaf7_edx bits {:#x}",
                        recorded.leaf7_edx & !host_cpu.leaf7_edx
                    ));
                }
                if (host_cpu.leaf7_1_eax & recorded.leaf7_1_eax) != recorded.leaf7_1_eax {
                    reasons.push(format!(
                        "missing x86_64 leaf7_1_eax bits {:#x}",
                        recorded.leaf7_1_eax & !host_cpu.leaf7_1_eax
                    ));
                }
                if (host_cpu.ext_leaf1_ecx & recorded.ext_leaf1_ecx) != recorded.ext_leaf1_ecx {
                    reasons.push(format!(
                        "missing x86_64 ext_leaf1_ecx bits {:#x}",
                        recorded.ext_leaf1_ecx & !host_cpu.ext_leaf1_ecx
                    ));
                }
                if (host_cpu.ext_leaf1_edx & recorded.ext_leaf1_edx) != recorded.ext_leaf1_edx {
                    reasons.push(format!(
                        "missing x86_64 ext_leaf1_edx bits {:#x}",
                        recorded.ext_leaf1_edx & !host_cpu.ext_leaf1_edx
                    ));
                }
                if (host_cpu.xcr0 & recorded.xcr0) != recorded.xcr0 {
                    reasons.push(format!(
                        "missing x86_64 XCR0 bits {:#x}",
                        recorded.xcr0 & !host_cpu.xcr0
                    ));
                }
                if recorded.clflush_size != 0 && host_cpu.clflush_size != recorded.clflush_size {
                    reasons.push(format!(
                        "clflush_size mismatch (recorded {}, host {})",
                        recorded.clflush_size, host_cpu.clflush_size
                    ));
                }
                if host_cpu.virt_addr_bits < recorded.virt_addr_bits {
                    reasons.push(format!(
                        "virt_addr_bits too narrow (recorded {}, host {})",
                        recorded.virt_addr_bits, host_cpu.virt_addr_bits
                    ));
                }
                if host_cpu.phys_addr_bits < recorded.phys_addr_bits {
                    reasons.push(format!(
                        "phys_addr_bits too narrow (recorded {}, host {})",
                        recorded.phys_addr_bits, host_cpu.phys_addr_bits
                    ));
                }
                if reasons.is_empty() {
                    reasons.push(
                        "host x86_64 CPU features are not a superset of recorded guest_cpu".into(),
                    );
                }
                Err(SnapshotError::IncompatibleGuestCpu(reasons.join("; ")))
            }
            (Self::Arm64(_), Self::X86_64(_)) => Err(SnapshotError::IncompatibleGuestCpu(
                "cross-architecture restore refused: manifest guest_cpu is arm64, host is x86_64"
                    .into(),
            )),
            (Self::X86_64(_), Self::Arm64(_)) => Err(SnapshotError::IncompatibleGuestCpu(
                "cross-architecture restore refused: manifest guest_cpu is x86_64, host is arm64"
                    .into(),
            )),
        }
    }
}

/// Validate that a restoring host's CPU features are compatible with the snapshot's
/// recorded [`GuestCpuFeatures`].
#[inline]
pub fn validate_restore_cpu_compat(
    recorded: &GuestCpuFeatures,
    host: &GuestCpuFeatures,
) -> Result<(), SnapshotError> {
    recorded.is_compatible_with_host(host)
}

/// Validate that a restoring platform's [`FpStateLayout`] can accept a task's
/// captured [`FpExtState`] (extended x86-64 XSAVE state beyond 512 bytes).
///
/// Refuses restore when:
/// - `fp_ext.feature_mask` has bits not covered by `dst_fp.feature_mask` (e.g.
///   restoring an AVX-512 snapshot onto an AVX-only host),
/// - `XSTATE_BV` in the XSAVE header (`fp_ext.tail[0..8]`) has bits not covered
///   by `dst_fp.feature_mask`, or
/// - `512 + fp_ext.tail.len() > dst_fp.size`.
pub fn validate_fp_ext_compat(
    fp_ext: &FpExtState,
    dst_fp: FpStateLayout,
) -> Result<(), SnapshotError> {
    if fp_ext.feature_mask == 0 {
        return Err(SnapshotError::InvalidManifest(
            "captured extended FP feature_mask must be non-zero when present".into(),
        ));
    }
    if fp_ext.tail.len() < MIN_FP_EXT_TAIL_BYTES {
        return Err(SnapshotError::InvalidManifest(format!(
            "captured extended FP tail length {} is smaller than the {MIN_FP_EXT_TAIL_BYTES}-byte XSAVE header",
            fp_ext.tail.len()
        )));
    }
    if fp_ext.tail.len() > MAX_FP_EXT_TAIL_BYTES {
        return Err(SnapshotError::InvalidManifest(format!(
            "captured extended FP tail length {} exceeds max {MAX_FP_EXT_TAIL_BYTES}",
            fp_ext.tail.len()
        )));
    }
    if (dst_fp.feature_mask & fp_ext.feature_mask) != fp_ext.feature_mask {
        return Err(SnapshotError::IncompatibleGuestCpu(format!(
            "destination fp_state.feature_mask {:#x} does not cover captured extended FP feature_mask {:#x} (missing bits {:#x})",
            dst_fp.feature_mask,
            fp_ext.feature_mask,
            fp_ext.feature_mask & !dst_fp.feature_mask
        )));
    }
    let xstate_bv = read_u64_le(&fp_ext.tail, 0);
    if xstate_bv != 0 && (dst_fp.feature_mask & xstate_bv) != xstate_bv {
        return Err(SnapshotError::IncompatibleGuestCpu(format!(
            "destination fp_state.feature_mask {:#x} does not cover captured XSTATE_BV {:#x} (missing bits {:#x})",
            dst_fp.feature_mask,
            xstate_bv,
            xstate_bv & !dst_fp.feature_mask
        )));
    }
    let required_size = x86_64::FpState::FXSAVE_SIZE.saturating_add(fp_ext.tail.len());
    if required_size > dst_fp.size as usize {
        return Err(SnapshotError::IncompatibleGuestCpu(format!(
            "destination fp_state.size {} is smaller than captured extended FP image size {required_size}",
            dst_fp.size
        )));
    }
    Ok(())
}

/// Enforce the arm64 Pointer Authentication (PAC) snapshot capture policy.
///
/// Returns `Ok(())` when `pac_keys_disabled` is `true`, and
/// [`SnapshotError::PacKeysNotDisabled`] when `false`.
#[inline]
pub const fn validate_pac_capture_allowed(pac_keys_disabled: bool) -> Result<(), SnapshotError> {
    if pac_keys_disabled {
        Ok(())
    } else {
        Err(SnapshotError::PacKeysNotDisabled)
    }
}

/// Architecture-aware wrapper around [`validate_pac_capture_allowed`].
///
/// On [`HostArch::Arm64`], requires `pac_keys_disabled == true`; on
/// [`HostArch::X86_64`], always returns `Ok(())`.
#[inline]
pub const fn validate_capture_pac_policy(
    arch: HostArch,
    pac_keys_disabled: bool,
) -> Result<(), SnapshotError> {
    match arch {
        HostArch::Arm64 => validate_pac_capture_allowed(pac_keys_disabled),
        HostArch::X86_64 => Ok(()),
    }
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().expect("4 bytes"))
}

#[inline]
fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().expect("8 bytes"))
}
