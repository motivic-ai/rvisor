//! Pure-Rust zero-`unsafe` NVIDIA RM ioctl and control-parameter wire encoders/decoders.
//!
//! Compiles on all targets (including macOS) so unit tests exercise every struct layout
//! without requiring a Linux kernel or NVIDIA driver.

use super::{CardInfoEntry, GpuFabricProbeInfo, MigMode, P2pPairCaps};

/// Maximum number of GPU entries in `NV_ESC_CARD_INFO` (`NV_MAX_DEVICES`).
pub const NV_MAX_DEVICES: usize = 32;
/// Size of one `nv_ioctl_card_info_t` entry in bytes (verified against NVIDIA 550–595 ABI).
pub const NV_CARD_INFO_ENTRY_SIZE: usize = 72;
/// Total byte length of the `NV_ESC_CARD_INFO` table (`32 * 72 = 2304`).
pub const NV_CARD_INFO_TABLE_SIZE: usize = NV_MAX_DEVICES * NV_CARD_INFO_ENTRY_SIZE;

/// NVIDIA ioctl magic character (`b'F'`).
pub const NV_IOCTL_MAGIC: u32 = b'F' as u32;
/// Frontend escape ioctl: query card info table (`nv_ioctl_card_info_t[32]`).
pub const NV_ESC_CARD_INFO: u32 = 0x00C8;
/// RM escape ioctl: free RM object (`NVOS00_PARAMETERS`, 16 bytes).
pub const NV_ESC_RM_FREE: u32 = 0x0029;
/// RM escape ioctl: RM control command (`NVOS54_PARAMETERS`, 32 bytes).
pub const NV_ESC_RM_CONTROL: u32 = 0x002A;
/// RM escape ioctl: allocate RM object (`NVOS64_PARAMETERS`, 48 bytes; or `NVOS21_PARAMETERS`, 32 bytes).
pub const NV_ESC_RM_ALLOC: u32 = 0x002B;

/// RM class ID: root client (`NV01_ROOT_CLIENT`).
pub const NV01_ROOT_CLIENT: u32 = 0x0000_0041;
/// RM class ID: logical device (`NV01_DEVICE_0`).
pub const NV01_DEVICE_0: u32 = 0x0000_0080;
/// RM class ID: subdevice (`NV20_SUBDEVICE_0`).
pub const NV20_SUBDEVICE_0: u32 = 0x0000_2080;

/// RM control command: look up `deviceInstance` and `subDeviceInstance` for a `gpu_id`
/// (`NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2`).
pub const NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2: u32 = 0x0000_0205;
/// Wire size of `NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS`.
pub const NV0000_GPU_ID_INFO_V2_SIZE: usize = 32;

/// `ctrl0000gpu.h:631` (615.71.09).
pub const NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID: u32 = 0x275;
/// `ctrl0000gpu.h:572,635-640` (615.71.09), three NvU32s and 256 UUID bytes.
pub const GPU_UUID_PARAMS_SIZE: usize = 4 + 4 + 256 + 4;

/// SHA-1 UUID flags from `ctrl0000gpu.h:643-649` (615.71.09).
#[derive(Clone, Copy, Debug)]
#[repr(u32)]
pub enum UuidFormat {
    Ascii = 0,
    Binary = 2,
}

/// `ctrl2080gpu.h:299` (615.71.09).
pub const NV2080_CTRL_CMD_GPU_GET_INFO_V2: u32 = 0x2080_0102;
/// `ctrl2080gpu.h:89` (615.71.09).
const NV2080_CTRL_GPU_INFO_INDEX_GPU_SMC_MODE: u32 = 0x2a;
/// Wire sizes of `NV2080_CTRL_GPU_GET_INFO_V2_PARAMS`, a count and then index/data pairs,
/// tried in this order: 615 (`ctrl2080gpu.h:61,128,303-306`, 72 pairs), 620 (73), 580 and
/// 595 (70), 550 and 570 (65), as `rvisor-warden-gpu/src/abi/spec_snapshot.json` records them.
pub const GPU_INFO_V2_SIZES: [usize; 4] = [580, 588, 564, 524];
/// Largest of [`GPU_INFO_V2_SIZES`].
pub const GPU_INFO_V2_MAX_SIZE: usize = 588;
/// What a request holds where the driver writes the mode, so that a reply the driver left
/// untouched does not read as [`MigMode::Unsupported`].
const GPU_INFO_UNWRITTEN: u32 = u32::MAX;

/// RM control command: query framebuffer info v2 (`NV2080_CTRL_CMD_FB_GET_INFO_V2`).
pub const NV2080_CTRL_CMD_FB_GET_INFO_V2: u32 = 0x2080_1303;
/// FB info index for usable framebuffer RAM size in KiB (`NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE`,
/// from `NVIDIA/open-gpu-kernel-modules` `ctrl2080fb.h`; matches `nvidia-smi` total memory).
pub const NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE: u32 = 0x0000_0007;
/// FB info index for total framebuffer RAM size in KiB (`NV2080_CTRL_FB_INFO_INDEX_TOTAL_RAM_SIZE`).
pub const NV2080_CTRL_FB_INFO_INDEX_TOTAL_RAM_SIZE: u32 = 0x0000_0008;

/// Wire size of `NVOS00_PARAMETERS` (`NV_ESC_RM_FREE`).
pub const NVOS00_SIZE: usize = 16;
/// Wire size of `NVOS21_PARAMETERS` (`NV_ESC_RM_ALLOC`).
pub const NVOS21_SIZE: usize = 32;
/// Wire size of `NVOS54_PARAMETERS` (`NV_ESC_RM_CONTROL`).
pub const NVOS54_SIZE: usize = 32;
/// Wire size of `NVOS64_PARAMETERS` (`NV_ESC_RM_ALLOC`).
pub const NVOS64_SIZE: usize = 48;
/// Wire size of `NV0080_ALLOC_PARAMETERS`.
pub const NV0080_ALLOC_PARAMS_SIZE: usize = 56;
/// Wire size of `NV2080_ALLOC_PARAMETERS`.
pub const NV2080_ALLOC_PARAMS_SIZE: usize = 4;

/// Known wire sizes of `NV2080_CTRL_FB_GET_INFO_V2_PARAMS` across NVIDIA 550–595 drivers:
/// - 580+: `4 + 128 * 8 = 1028`
/// - 570:  `4 + 57 * 8 = 460`
/// - 550:  `4 + 55 * 8 = 444`
pub const FB_GET_INFO_V2_SIZES: [usize; 3] = [1028, 460, 444];
/// Maximum wire size of `NV2080_CTRL_FB_GET_INFO_V2_PARAMS`.
pub const FB_GET_INFO_V2_MAX_SIZE: usize = 1028;

// ---------------------------------------------------------------------------
// Topology RM controls (verified against NVIDIA open-gpu-kernel-modules 550-620)
// ---------------------------------------------------------------------------

/// RM control command: query pairwise P2P capability matrix
/// (`NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX`).
pub const NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX: u32 = 0x0000_013a;
/// Wire size of `NV0000_CTRL_SYSTEM_GET_P2P_CAPS_MATRIX_PARAMS` (identical across 550–620).
pub const P2P_CAPS_MATRIX_SIZE: usize = 1352;
/// Maximum GPU IDs per group in `NV0000_CTRL_SYSTEM_GET_P2P_CAPS_MATRIX_PARAMS`.
pub const P2P_MATRIX_MAX_GROUP: usize = 8;

/// Verified `NV0000_CTRL_SYSTEM_GET_P2P_CAPS_*` bit flags from `ctrl0000system.h`.
pub const P2P_CAPS_WRITES_SUPPORTED: u32 = 1 << 0;
pub const P2P_CAPS_READS_SUPPORTED: u32 = 1 << 1;
pub const P2P_CAPS_PROP_SUPPORTED: u32 = 1 << 2;
pub const P2P_CAPS_NVLINK_SUPPORTED: u32 = 1 << 3;
pub const P2P_CAPS_ATOMICS_SUPPORTED: u32 = 1 << 4;
pub const P2P_CAPS_LOOPBACK_SUPPORTED: u32 = 1 << 5;
pub const P2P_CAPS_PCI_SUPPORTED: u32 = 1 << 6;
pub const P2P_CAPS_INDIRECT_WRITES_SUPPORTED: u32 = 1 << 7;
pub const P2P_CAPS_INDIRECT_READS_SUPPORTED: u32 = 1 << 8;
pub const P2P_CAPS_INDIRECT_ATOMICS_SUPPORTED: u32 = 1 << 9;
pub const P2P_CAPS_INDIRECT_NVLINK_SUPPORTED: u32 = 1 << 10;
pub const P2P_CAPS_C2C_SUPPORTED: u32 = 1 << 12;
pub const P2P_CAPS_PCI_BAR1_SUPPORTED: u32 = 1 << 13;

/// RM control command: query per-GPU NVLink status
/// (`NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS`).
pub const NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS: u32 = 0x2080_3002;
/// Known wire sizes of `NV2080_CTRL_NVLINK_GET_NVLINK_STATUS_PARAMS` tried in order:
/// 620 (`27704`), 595/615 (`13864`), 580 (`13344`), 570 (`13320`), 550 (`5896`).
pub const NVLINK_STATUS_SIZES: [usize; 5] = [27704, 13864, 13344, 13320, 5896];
/// Largest of [`NVLINK_STATUS_SIZES`].
pub const NVLINK_STATUS_MAX_SIZE: usize = 27704;

/// RM control command: query multi-node NVLink fabric probe identity
/// (`NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO`).
pub const NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO: u32 = 0x2080_01a3;
/// Known wire sizes of `NV2080_CTRL_GPU_GET_FABRIC_PROBE_INFO_PARAMS` tried in order:
/// 615+ (`320`), 580–595 (`56`), 550–570 (`48`).
pub const FABRIC_PROBE_INFO_SIZES: [usize; 3] = [320, 56, 48];
/// Largest of [`FABRIC_PROBE_INFO_SIZES`].
pub const FABRIC_PROBE_INFO_MAX_SIZE: usize = 320;
/// `NV2080_CTRL_GPU_FABRIC_PROBE_STATE_COMPLETE`.
pub const FABRIC_PROBE_STATE_COMPLETE: u8 = 3;

/// Encodes a Linux `_IOWR(type, nr, size)` ioctl request number using the generic
/// Linux `_IOC` layout (valid on `x86_64` and `aarch64`, not `ppc64le`/`mips`).
pub const fn linux_iowr(ioc_type: u32, nr: u32, size: usize) -> u64 {
    ((3u64) << 30)
        | (((size as u64) & 0x3FFF) << 16)
        | (((ioc_type as u64) & 0xFF) << 8)
        | ((nr as u64) & 0xFF)
}

pub(super) fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

pub(super) fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

pub(super) fn read_u64_le(buf: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
        buf[offset + 4],
        buf[offset + 5],
        buf[offset + 6],
        buf[offset + 7],
    ])
}

pub(super) fn write_u32_le(buf: &mut [u8], offset: usize, val: u32) {
    buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

pub(super) fn write_u64_le(buf: &mut [u8], offset: usize, val: u64) {
    buf[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

/// Parses up to 32 `nv_ioctl_card_info_t` entries from an `NV_ESC_CARD_INFO` response buffer.
///
/// Exact field offsets (verified from NVIDIA open-kernel-module 550–595 `nv_ioctl_card_info_t`):
/// - `0`: `valid: u8`
/// - `4..8`: `pci_info.domain: u32`
/// - `8`: `pci_info.bus: u8`
/// - `9`: `pci_info.slot: u8`
/// - `10`: `pci_info.function: u8`
/// - `12..14`: `pci_info.vendor_id: u16`
/// - `14..16`: `pci_info.device_id: u16`
/// - `16..20`: `gpu_id: u32`
/// - `56..60`: `minor_number: u32`
pub fn parse_card_info_table(buf: &[u8; NV_CARD_INFO_TABLE_SIZE]) -> Vec<CardInfoEntry> {
    let mut entries = Vec::new();
    for slot in buf.as_chunks::<NV_CARD_INFO_ENTRY_SIZE>().0 {
        if slot[0] == 0 {
            continue;
        }
        entries.push(CardInfoEntry {
            minor_number: read_u32_le(slot, 56),
            gpu_id: read_u32_le(slot, 16),
            pci_domain: read_u32_le(slot, 4),
            pci_bus: slot[8],
            pci_slot: slot[9],
            pci_function: slot[10],
            pci_vendor_id: read_u16_le(slot, 12),
            pci_device_id: read_u16_le(slot, 14),
        });
    }
    entries
}

/// Encodes `NVOS64_PARAMETERS` (48 bytes) for `NV_ESC_RM_ALLOC`.
pub fn encode_nvos64_alloc(
    h_root: u32,
    h_object_parent: u32,
    h_object_new: u32,
    h_class: u32,
    p_alloc_parms: u64,
    params_size: u32,
) -> [u8; NVOS64_SIZE] {
    let mut buf = [0u8; NVOS64_SIZE];
    write_u32_le(&mut buf, 0, h_root);
    write_u32_le(&mut buf, 4, h_object_parent);
    write_u32_le(&mut buf, 8, h_object_new);
    write_u32_le(&mut buf, 12, h_class);
    write_u64_le(&mut buf, 16, p_alloc_parms);
    // p_rights_requested at 24..32 stays 0
    write_u32_le(&mut buf, 32, params_size);
    // flags at 36..40, status at 40..44 stay 0
    buf
}

/// Decodes `(h_object_new, status)` from an `NVOS64_PARAMETERS` reply buffer.
pub fn decode_nvos64_reply(buf: &[u8; NVOS64_SIZE]) -> (u32, u32) {
    (read_u32_le(buf, 8), read_u32_le(buf, 40))
}

/// Encodes `NVOS21_PARAMETERS` (32 bytes) for `NV_ESC_RM_ALLOC`.
pub fn encode_nvos21_alloc(
    h_root: u32,
    h_object_parent: u32,
    h_object_new: u32,
    h_class: u32,
    p_alloc_parms: u64,
    params_size: u32,
) -> [u8; NVOS21_SIZE] {
    let mut buf = [0u8; NVOS21_SIZE];
    write_u32_le(&mut buf, 0, h_root);
    write_u32_le(&mut buf, 4, h_object_parent);
    write_u32_le(&mut buf, 8, h_object_new);
    write_u32_le(&mut buf, 12, h_class);
    write_u64_le(&mut buf, 16, p_alloc_parms);
    write_u32_le(&mut buf, 24, params_size);
    buf
}

/// Decodes `(h_object_new, status)` from an `NVOS21_PARAMETERS` reply buffer.
pub fn decode_nvos21_reply(buf: &[u8; NVOS21_SIZE]) -> (u32, u32) {
    (read_u32_le(buf, 8), read_u32_le(buf, 28))
}

/// Encodes `NVOS54_PARAMETERS` (32 bytes) for `NV_ESC_RM_CONTROL`.
pub fn encode_nvos54_control(
    h_client: u32,
    h_object: u32,
    cmd: u32,
    params: u64,
    params_size: u32,
) -> [u8; NVOS54_SIZE] {
    let mut buf = [0u8; NVOS54_SIZE];
    write_u32_le(&mut buf, 0, h_client);
    write_u32_le(&mut buf, 4, h_object);
    write_u32_le(&mut buf, 8, cmd);
    // flags at 12..16 stays 0
    write_u64_le(&mut buf, 16, params);
    write_u32_le(&mut buf, 24, params_size);
    buf
}

/// Decodes `status` from an `NVOS54_PARAMETERS` reply buffer.
pub fn decode_nvos54_status(buf: &[u8; NVOS54_SIZE]) -> u32 {
    read_u32_le(buf, 28)
}

/// Encodes `NVOS00_PARAMETERS` (16 bytes) for `NV_ESC_RM_FREE`.
pub fn encode_nvos00_free(
    h_root: u32,
    h_object_parent: u32,
    h_object_old: u32,
) -> [u8; NVOS00_SIZE] {
    let mut buf = [0u8; NVOS00_SIZE];
    write_u32_le(&mut buf, 0, h_root);
    write_u32_le(&mut buf, 4, h_object_parent);
    write_u32_le(&mut buf, 8, h_object_old);
    buf
}

/// Decodes `status` from an `NVOS00_PARAMETERS` reply buffer.
pub fn decode_nvos00_status(buf: &[u8; NVOS00_SIZE]) -> u32 {
    read_u32_le(buf, 12)
}

/// Encodes `NV0080_ALLOC_PARAMETERS` (56 bytes) for allocating `NV01_DEVICE_0`.
pub fn encode_nv0080_alloc_params(device_id: u32) -> [u8; NV0080_ALLOC_PARAMS_SIZE] {
    let mut buf = [0u8; NV0080_ALLOC_PARAMS_SIZE];
    write_u32_le(&mut buf, 0, device_id);
    buf
}

/// Encodes `NV2080_ALLOC_PARAMETERS` (4 bytes) for allocating `NV20_SUBDEVICE_0`.
pub fn encode_nv2080_alloc_params(sub_device_id: u32) -> [u8; NV2080_ALLOC_PARAMS_SIZE] {
    let mut buf = [0u8; NV2080_ALLOC_PARAMS_SIZE];
    write_u32_le(&mut buf, 0, sub_device_id);
    buf
}

/// Encodes a single-entry `NV2080_CTRL_FB_GET_INFO_V2_PARAMS` request querying
/// `NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE` into `dst` (must be at least 12 bytes).
pub fn encode_fb_get_info_v2_ram_size_req(dst: &mut [u8]) {
    assert!(
        dst.len() >= 12,
        "FB_GET_INFO_V2 buffer must be at least 12 bytes"
    );
    dst.fill(0);
    // fb_info_list_size = 1
    write_u32_le(dst, 0, 1);
    // fb_info_list[0].index = NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE (0x07)
    write_u32_le(dst, 4, NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE);
}

/// Decodes total VRAM in bytes from an `NV2080_CTRL_FB_GET_INFO_V2_PARAMS` reply buffer.
///
/// `NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE` returns `data` in KiB (`u32`), so this returns
/// `Some(u64::from(data_kib) * 1024)` when the list contains at least one entry with
/// `index == NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE` and non-zero `data`.
pub fn decode_fb_get_info_v2_ram_size_bytes(buf: &[u8]) -> Option<u64> {
    if buf.len() < 12 {
        return None;
    }
    let count = read_u32_le(buf, 0);
    if count < 1 {
        return None;
    }
    let index = read_u32_le(buf, 4);
    if index != NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE {
        return None;
    }
    let data_kib = read_u32_le(buf, 8);
    if data_kib == 0 {
        return None;
    }
    u64::from(data_kib).checked_mul(1024)
}

/// Encodes an `NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS` request (32 bytes) for `gpu_id`.
///
/// Layout (`ctrl0000gpu.h`, verified against NVIDIA 550–595):
/// - `0..4`:   `gpuId: u32`
/// - `4..8`:   `gpuFlags: u32`
/// - `8..12`:  `deviceInstance: u32`
/// - `12..16`: `subDeviceInstance: u32`
pub fn encode_gpu_id_info_v2_req(gpu_id: u32) -> [u8; NV0000_GPU_ID_INFO_V2_SIZE] {
    let mut buf = [0u8; NV0000_GPU_ID_INFO_V2_SIZE];
    write_u32_le(&mut buf, 0, gpu_id);
    buf
}

/// Decodes `(device_instance, sub_device_instance)` from an `NV0000_CTRL_GPU_GET_ID_INFO_V2_PARAMS`
/// reply buffer, verifying `gpuId` matches `expected_gpu_id`.
pub fn decode_gpu_id_info_v2_instances(buf: &[u8], expected_gpu_id: u32) -> Option<(u32, u32)> {
    if buf.len() < NV0000_GPU_ID_INFO_V2_SIZE {
        return None;
    }
    if read_u32_le(buf, 0) != expected_gpu_id {
        return None;
    }
    Some((read_u32_le(buf, 8), read_u32_le(buf, 12)))
}

pub fn encode_gpu_uuid_req(gpu_id: u32, format: UuidFormat) -> [u8; GPU_UUID_PARAMS_SIZE] {
    let mut buf = [0; GPU_UUID_PARAMS_SIZE];
    write_u32_le(&mut buf, 0, gpu_id);
    write_u32_le(&mut buf, 4, format as u32);
    buf
}

fn uuid_reply_bytes(buf: &[u8; GPU_UUID_PARAMS_SIZE]) -> Option<&[u8]> {
    let len = read_u32_le(buf, 264) as usize;
    buf[8..264].get(..len)
}

pub fn decode_gpu_uuid_binary(buf: &[u8; GPU_UUID_PARAMS_SIZE]) -> Option<[u8; 16]> {
    uuid_reply_bytes(buf)?.try_into().ok()
}

/// Parses a canonical 8-4-4-4-12 hexadecimal GPU UUID into its 16 raw bytes.
///
/// When `require_gpu_prefix` is `true`, `text` must begin with `"GPU-"`;
/// when `false`, a leading `"GPU-"` prefix is optional.
pub(crate) fn parse_gpu_uuid(text: &str, require_gpu_prefix: bool) -> Option<[u8; 16]> {
    let body = if require_gpu_prefix {
        text.strip_prefix("GPU-")?
    } else {
        text.strip_prefix("GPU-").unwrap_or(text)
    };
    let raw = body.as_bytes();
    if raw.len() != 36 {
        return None;
    }
    if raw[8] != b'-' || raw[13] != b'-' || raw[18] != b'-' || raw[23] != b'-' {
        return None;
    }
    let mut hex_buf = [0u8; 32];
    hex_buf[0..8].copy_from_slice(&raw[0..8]);
    hex_buf[8..12].copy_from_slice(&raw[9..13]);
    hex_buf[12..16].copy_from_slice(&raw[14..18]);
    hex_buf[16..20].copy_from_slice(&raw[19..23]);
    hex_buf[20..32].copy_from_slice(&raw[24..36]);
    let hex_str = std::str::from_utf8(&hex_buf).ok()?;
    rvisor_common::hex::decode_array::<16>(hex_str).ok()
}

pub fn decode_gpu_uuid_ascii(buf: &[u8; GPU_UUID_PARAMS_SIZE]) -> Option<&str> {
    let bytes = uuid_reply_bytes(buf)?;
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    let uuid = std::str::from_utf8(bytes).ok()?;
    parse_gpu_uuid(uuid, true).map(|_| uuid)
}

/// Fills `dst`, one of [`GPU_INFO_V2_SIZES`] long, with a request for the MIG mode alone.
pub fn encode_gpu_mig_mode_req(dst: &mut [u8]) {
    dst.fill(0);
    write_u32_le(dst, 0, 1);
    write_u32_le(dst, 4, NV2080_CTRL_GPU_INFO_INDEX_GPU_SMC_MODE);
    write_u32_le(dst, 8, GPU_INFO_UNWRITTEN);
}

pub fn decode_gpu_mig_mode(buf: &[u8]) -> Option<MigMode> {
    if buf.len() < 12
        || read_u32_le(buf, 0) != 1
        || read_u32_le(buf, 4) != NV2080_CTRL_GPU_INFO_INDEX_GPU_SMC_MODE
        || read_u32_le(buf, 8) == GPU_INFO_UNWRITTEN
    {
        return None;
    }
    Some(match read_u32_le(buf, 8) {
        0 => MigMode::Unsupported,
        1 => MigMode::Enabled,
        2 => MigMode::Disabled,
        3 => MigMode::EnablePending,
        4 => MigMode::DisablePending,
        n => MigMode::Unknown(n),
    })
}

/// Encodes an `NV0000_CTRL_SYSTEM_GET_P2P_CAPS_MATRIX_PARAMS` request (1352 bytes).
///
/// Returns `None` if `grp_a` is empty or exceeds [`P2P_MATRIX_MAX_GROUP`], or if `grp_b`
/// is `Some` with length 0 or exceeding [`P2P_MATRIX_MAX_GROUP`]. When `grp_b` is `None`,
/// sets `grpBCount = 0` so RM fills the self-matrix for `grp_a`.
pub fn encode_p2p_caps_matrix_req(
    grp_a: &[u32],
    grp_b: Option<&[u32]>,
) -> Option<[u8; P2P_CAPS_MATRIX_SIZE]> {
    if grp_a.is_empty() || grp_a.len() > P2P_MATRIX_MAX_GROUP {
        return None;
    }
    if let Some(b) = grp_b
        && (b.is_empty() || b.len() > P2P_MATRIX_MAX_GROUP)
    {
        return None;
    }
    let mut buf = [0u8; P2P_CAPS_MATRIX_SIZE];
    write_u32_le(&mut buf, 0, grp_a.len() as u32);
    write_u32_le(&mut buf, 4, grp_b.map_or(0, |b| b.len() as u32));
    for (idx, &gpu_id) in grp_a.iter().enumerate() {
        write_u32_le(&mut buf, 8 + idx * 4, gpu_id);
    }
    if let Some(b) = grp_b {
        for (idx, &gpu_id) in b.iter().enumerate() {
            write_u32_le(&mut buf, 40 + idx * 4, gpu_id);
        }
    }
    Some(buf)
}

/// Decodes pairwise P2P capabilities from an `NV0000_CTRL_SYSTEM_GET_P2P_CAPS_MATRIX_PARAMS`
/// reply buffer, skipping self-pairs (`gpu_id_a == gpu_id_b`).
///
/// When `grp_b` is `None`, decodes the self-matrix `grp_a x grp_a`.
pub fn decode_p2p_caps_matrix(
    buf: &[u8; P2P_CAPS_MATRIX_SIZE],
    grp_a: &[u32],
    grp_b: Option<&[u32]>,
) -> Vec<P2pPairCaps> {
    if grp_a.is_empty() || grp_a.len() > P2P_MATRIX_MAX_GROUP {
        return Vec::new();
    }
    let cols = match grp_b {
        Some(b) => {
            if b.is_empty() || b.len() > P2P_MATRIX_MAX_GROUP {
                return Vec::new();
            }
            b
        }
        None => grp_a,
    };

    let mut out = Vec::with_capacity(grp_a.len() * cols.len());
    for (a_idx, &gpu_id_a) in grp_a.iter().enumerate() {
        for (b_idx, &gpu_id_b) in cols.iter().enumerate() {
            if gpu_id_a == gpu_id_b {
                continue;
            }
            let offset = 72 + (a_idx * P2P_MATRIX_MAX_GROUP + b_idx) * 4;
            let caps_mask = read_u32_le(buf, offset);
            out.push(P2pPairCaps {
                gpu_id_a,
                gpu_id_b,
                caps_mask,
            });
        }
    }
    out
}

/// Decodes the active NVLink count from an `NV2080_CTRL_NVLINK_GET_NVLINK_STATUS_PARAMS`
/// reply buffer across NVIDIA 550–620 layouts.
///
/// Returns `None` if `buf.len()` is not one of [`NVLINK_STATUS_SIZES`]. When the branch
/// carries a wide `enabledLinks.masks` bitset (`13344`, `13864`, `27704`) and any bit in
/// it is non-zero, returns the sum of `count_ones()` across those mask words; otherwise
/// falls back to `enabledLinkMask.count_ones()`.
pub fn decode_nvlink_active_link_count(buf: &[u8]) -> Option<u16> {
    if !NVLINK_STATUS_SIZES.contains(&buf.len()) {
        return None;
    }
    let legacy_mask = read_u32_le(buf, 0);
    let wide_count: u32 = match buf.len() {
        13344 | 13864 => read_u64_le(buf, 16).count_ones(),
        27704 => read_u64_le(buf, 16).count_ones() + read_u64_le(buf, 24).count_ones(),
        _ => 0,
    };
    if wide_count > 0 {
        Some(wide_count as u16)
    } else {
        Some(legacy_mask.count_ones() as u16)
    }
}

/// Decodes multi-node NVLink fabric probe identity from an
/// `NV2080_CTRL_GPU_GET_FABRIC_PROBE_INFO_PARAMS` reply buffer.
///
/// Returns `Some(GpuFabricProbeInfo)` only when `buf.len()` is one of
/// [`FABRIC_PROBE_INFO_SIZES`], `state == FABRIC_PROBE_STATE_COMPLETE` (`3`),
/// `status == 0` (`NV_OK`), and `cluster_uuid` is not all zeroes.
pub fn decode_gpu_fabric_probe_info(buf: &[u8]) -> Option<GpuFabricProbeInfo> {
    if !FABRIC_PROBE_INFO_SIZES.contains(&buf.len()) {
        return None;
    }
    if buf[0] != FABRIC_PROBE_STATE_COMPLETE {
        return None;
    }
    if read_u32_le(buf, 4) != 0 {
        return None;
    }
    let cluster_uuid: [u8; 16] = buf[8..24].try_into().ok()?;
    if cluster_uuid == [0u8; 16] {
        return None;
    }
    let fabric_partition_id = read_u16_le(buf, 24);
    let fabric_caps = read_u64_le(buf, 32);
    let fabric_clique_id = read_u32_le(buf, 40);
    Some(GpuFabricProbeInfo {
        cluster_uuid,
        fabric_partition_id,
        fabric_clique_id,
        fabric_caps,
    })
}
