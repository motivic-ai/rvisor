//! Zero-dependency Linux NVIDIA Resource Manager (RM) inventory query helper.
//!
//! Queries per-GPU `gpu_id`, PCI bus location, UUID, MIG mode and total VRAM directly from
//! `/dev/nvidiactl` and `/dev/nvidia<minor>` via Linux `ioctl(2)` without
//! spawning `nvidia-smi` or linking `libnvidia-ml.so`.
//!
//! All wire-format parsers and encoders are pure Rust with zero `unsafe` and
//! compile on every target (including macOS). Only the Linux `ioctl(2)` driver
//! invocation is gated under `#[cfg(target_os = "linux")]`.

use std::io;
use std::path::Path;

/// NVIDIA fixed character major (`NV_MAJOR_DEVICE_NUMBER`).
pub const NVIDIA_FRONTEND_MAJOR: u32 = 195;
/// Minor of `/dev/nvidiactl` (`NV_MINOR_DEVICE_NUMBER_CONTROL_DEVICE`).
pub const NVIDIA_CTL_MINOR: u32 = 255;

/// Character-device metadata returned by `fstat(2)` on an opened descriptor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceStat {
    pub is_char_device: bool,
    pub major: u32,
    pub minor: u32,
}

/// Expected NVIDIA character device identity implied by a device path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpectedNvidiaNode {
    /// `/dev/nvidiactl` -> char `(195, 255)`.
    Ctl,
    /// `/dev/nvidia<minor>` (`0..=254`) -> char `(195, minor)`.
    Card(u32),
    /// `/dev/nvidia-uvm` -> char `(nvidia-uvm major, 0)`.
    Uvm,
    /// `/dev/nvidia-uvm-tools` -> char `(nvidia-uvm major, 1)`.
    UvmTools,
    /// `/dev/nvidia-caps/nvidia-cap<minor>` -> char `(nvidia-caps major, minor)`.
    MigCap(u32),
}

fn parse_strict_decimal_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0'))
    {
        return None;
    }
    s.parse().ok()
}

/// Classifies `path` if its filename names a standard NVIDIA character device node.
#[must_use]
pub fn parse_expected_nvidia_node(path: &Path) -> Option<ExpectedNvidiaNode> {
    let name = path.file_name()?.to_str()?;
    match name {
        "nvidiactl" => Some(ExpectedNvidiaNode::Ctl),
        "nvidia-uvm" => Some(ExpectedNvidiaNode::Uvm),
        "nvidia-uvm-tools" => Some(ExpectedNvidiaNode::UvmTools),
        _ => {
            if let Some(rest) = name.strip_prefix("nvidia")
                && let Some(minor) = parse_strict_decimal_u32(rest)
                && minor < NVIDIA_CTL_MINOR
            {
                return Some(ExpectedNvidiaNode::Card(minor));
            }
            if let Some(rest) = name.strip_prefix("nvidia-cap")
                && path.parent().and_then(|p| p.file_name())
                    == Some(std::ffi::OsStr::new("nvidia-caps"))
                && let Some(minor) = parse_strict_decimal_u32(rest)
            {
                return Some(ExpectedNvidiaNode::MigCap(minor));
            }
            None
        }
    }
}

/// Looks up a dynamic character driver major from the `Character devices:` section of
/// `/proc/devices`.
#[must_use]
pub fn parse_proc_char_major(proc_devices: &str, driver_name: &str) -> Option<u32> {
    for line in proc_devices
        .lines()
        .skip_while(|l| !l.starts_with("Character devices:"))
        .skip(1)
    {
        let mut words = line.split_whitespace();
        let (Some(major), Some(name)) = (words.next(), words.next()) else {
            break;
        };
        if name == driver_name {
            return major.parse().ok();
        }
    }
    None
}

/// Verifies that an opened descriptor's `fstat` metadata matches the NVIDIA device node
/// named by `requested` (or `canonical` when `requested` is an alias).
///
/// - Whenever `stat.is_char_device` is true, an NVIDIA node MUST match its expected
///   `(major, minor)` (catching symlinks or misbound nodes such as `nvidia0 -> nvidia1` or
///   `nvidia0 -> /dev/null`).
/// - Non-character files are refused whenever `require_char_devices` is true or either
///   `requested` or `canonical` lives under `/dev`; unprivileged tests opening regular
///   stand-in files outside `/dev` remain allowed when `require_char_devices` is false.
pub fn validate_opened_nvidia_node(
    requested: &Path,
    canonical: &Path,
    stat: DeviceStat,
    require_char_devices: bool,
    proc_devices: Option<&str>,
) -> std::result::Result<(), String> {
    let expected =
        parse_expected_nvidia_node(requested).or_else(|| parse_expected_nvidia_node(canonical));
    let Some(node) = expected else {
        if require_char_devices && !stat.is_char_device {
            return Err(format!(
                "{}: opened descriptor is not a character device",
                requested.display()
            ));
        }
        return Ok(());
    };

    let must_be_char =
        require_char_devices || requested.starts_with("/dev") || canonical.starts_with("/dev");
    if !stat.is_char_device {
        if must_be_char {
            return Err(format!(
                "{}: opened descriptor is not a character device",
                requested.display()
            ));
        }
        return Ok(());
    }

    let dynamic_major = |driver_name: &str| -> std::result::Result<u32, String> {
        let Some(text) = proc_devices else {
            return Err(format!(
                "{}: opened char device ({},{}) but /proc/devices is unavailable to verify `{driver_name}` major",
                requested.display(),
                stat.major,
                stat.minor
            ));
        };
        parse_proc_char_major(text, driver_name).ok_or_else(|| {
            format!(
                "{}: opened char device ({},{}) but /proc/devices lists no `{driver_name}` driver",
                requested.display(),
                stat.major,
                stat.minor
            )
        })
    };

    match node {
        ExpectedNvidiaNode::Ctl => {
            if stat.major != NVIDIA_FRONTEND_MAJOR || stat.minor != NVIDIA_CTL_MINOR {
                return Err(format!(
                    "{}: opened char device ({},{}), expected ({NVIDIA_FRONTEND_MAJOR},{NVIDIA_CTL_MINOR})",
                    requested.display(),
                    stat.major,
                    stat.minor
                ));
            }
        }
        ExpectedNvidiaNode::Card(minor) => {
            if stat.major != NVIDIA_FRONTEND_MAJOR || stat.minor != minor {
                return Err(format!(
                    "{}: opened char device ({},{}), expected ({NVIDIA_FRONTEND_MAJOR},{minor})",
                    requested.display(),
                    stat.major,
                    stat.minor
                ));
            }
        }
        ExpectedNvidiaNode::Uvm => {
            let expected_major = dynamic_major("nvidia-uvm")?;
            if stat.major != expected_major || stat.minor != 0 {
                return Err(format!(
                    "{}: opened char device ({},{}), expected nvidia-uvm ({expected_major},0)",
                    requested.display(),
                    stat.major,
                    stat.minor,
                ));
            }
        }
        ExpectedNvidiaNode::UvmTools => {
            let expected_major = dynamic_major("nvidia-uvm")?;
            if stat.major != expected_major || stat.minor != 1 {
                return Err(format!(
                    "{}: opened char device ({},{}), expected nvidia-uvm-tools ({expected_major},1)",
                    requested.display(),
                    stat.major,
                    stat.minor,
                ));
            }
        }
        ExpectedNvidiaNode::MigCap(cap_minor) => {
            let expected_major = dynamic_major("nvidia-caps")?;
            if stat.major != expected_major || stat.minor != cap_minor {
                return Err(format!(
                    "{}: opened char device ({},{}), expected nvidia-caps ({expected_major},{cap_minor})",
                    requested.display(),
                    stat.major,
                    stat.minor,
                ));
            }
        }
    }
    Ok(())
}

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

/// `NV2080_CTRL_GPU_INFO_GPU_SMC_MODE_*` from `ctrl2080gpu.h:169-173` (615.71.09).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MigMode {
    Unsupported,
    Enabled,
    Disabled,
    EnablePending,
    DisablePending,
    Unknown(u32),
}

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

/// One valid card entry parsed from `NV_ESC_CARD_INFO`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CardInfoEntry {
    pub minor_number: u32,
    pub gpu_id: u32,
    pub pci_domain: u32,
    pub pci_bus: u8,
    pub pci_slot: u8,
    pub pci_function: u8,
    pub pci_vendor_id: u16,
    pub pci_device_id: u16,
}

/// Per-GPU driver details returned by [`query_nvidia_gpus`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueriedNvidiaGpu {
    pub minor_number: u32,
    pub gpu_id: u32,
    pub pci_domain: u32,
    pub pci_bus: u8,
    pub pci_slot: u8,
    pub pci_function: u8,
    pub vram_bytes: Option<u64>,
    pub uuid_ascii: Option<String>,
    pub uuid_binary: Option<[u8; 16]>,
    pub mig_mode: Option<MigMode>,
}

impl QueriedNvidiaGpu {
    /// Formats the PCI bus address in NVIDIA procfs lowercase hex format (`dddd:bb:ss.f`).
    pub fn bus_location(&self) -> String {
        format!(
            "{:04x}:{:02x}:{:02x}.{:x}",
            self.pci_domain, self.pci_bus, self.pci_slot, self.pci_function
        )
    }
}

/// Encodes a Linux `_IOWR(type, nr, size)` ioctl request number using the generic
/// Linux `_IOC` layout (valid on `x86_64` and `aarch64`, not `ppc64le`/`mips`).
pub const fn linux_iowr(ioc_type: u32, nr: u32, size: usize) -> u64 {
    ((3u64) << 30)
        | (((size as u64) & 0x3FFF) << 16)
        | (((ioc_type as u64) & 0xFF) << 8)
        | ((nr as u64) & 0xFF)
}

fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn write_u32_le(buf: &mut [u8], offset: usize, val: u32) {
    buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], offset: usize, val: u64) {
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

/// Queries all NVIDIA GPUs visible under `dev_dir` (normally `/dev`).
///
/// On Linux, opens `<dev_dir>/nvidiactl`, issues `NV_ESC_CARD_INFO`, and for each
/// valid card resolves its RM `(deviceInstance, subDeviceInstance)` via
/// `NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2` using `card.gpu_id` before querying total VRAM
/// via `NV2080_CTRL_CMD_FB_GET_INFO_V2`.
/// UUID, MIG mode, and VRAM are queried independently once their RM objects are available.
///
/// On non-Linux targets, returns `Ok(Vec::new())`.
#[cfg(target_os = "linux")]
pub fn query_nvidia_gpus(dev_dir: &Path) -> io::Result<Vec<QueriedNvidiaGpu>> {
    use std::fs::OpenOptions;
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::OpenOptionsExt;

    let ctl_path = dev_dir.join("nvidiactl");
    let ctl_file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(&ctl_path)?;
    let ctl_fd = ctl_file.as_fd();
    let ctl_canon = std::fs::canonicalize(&ctl_path).unwrap_or_else(|_| ctl_path.clone());
    let ctl_stat = crate::sys::fstat_device(ctl_fd.as_raw_fd())
        .map_err(|e| io::Error::other(e.to_string()))?;
    validate_opened_nvidia_node(&ctl_path, &ctl_canon, ctl_stat, true, None)
        .map_err(|detail| io::Error::new(io::ErrorKind::InvalidData, detail))?;

    let mut card_buf = [0u8; NV_CARD_INFO_TABLE_SIZE];
    let card_info_cmd = linux_iowr(NV_IOCTL_MAGIC, NV_ESC_CARD_INFO, NV_CARD_INFO_TABLE_SIZE);
    // SAFETY: `ctl_fd` is a valid open file descriptor and `card_buf` has the exact
    // 2304-byte size encoded in `card_info_cmd`.
    let rc = unsafe {
        libc::ioctl(
            ctl_fd.as_raw_fd(),
            card_info_cmd as libc::Ioctl,
            card_buf.as_mut_ptr().cast::<libc::c_void>(),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }

    let cards = parse_card_info_table(&card_buf);
    let mut out = Vec::with_capacity(cards.len());
    for card in cards {
        let mut gpu = QueriedNvidiaGpu {
            minor_number: card.minor_number,
            gpu_id: card.gpu_id,
            pci_domain: card.pci_domain,
            pci_bus: card.pci_bus,
            pci_slot: card.pci_slot,
            pci_function: card.pci_function,
            vram_bytes: None,
            uuid_ascii: None,
            uuid_binary: None,
            mig_mode: None,
        };
        let _ = query_card_details(dev_dir, ctl_fd, &mut gpu);
        out.push(gpu);
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
struct RmClientGuard<'a> {
    ctl_fd: std::os::fd::BorrowedFd<'a>,
    h_client: u32,
}

#[cfg(target_os = "linux")]
impl Drop for RmClientGuard<'_> {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;

        let mut free_buf = encode_nvos00_free(self.h_client, self.h_client, self.h_client);
        let cmd = linux_iowr(NV_IOCTL_MAGIC, NV_ESC_RM_FREE, NVOS00_SIZE);
        // SAFETY: `BorrowedFd<'a>` guarantees `ctl_fd` outlives `RmClientGuard`,
        // and `free_buf` matches `NVOS00_SIZE`.
        let _ = unsafe {
            libc::ioctl(
                self.ctl_fd.as_raw_fd(),
                cmd as libc::Ioctl,
                free_buf.as_mut_ptr().cast::<libc::c_void>(),
            )
        };
    }
}

#[cfg(target_os = "linux")]
fn rm_alloc(
    ctl_fd: std::os::fd::BorrowedFd<'_>,
    h_root: u32,
    h_object_parent: u32,
    h_object_new: u32,
    h_class: u32,
    params: Option<&mut [u8]>,
) -> Option<u32> {
    use std::os::fd::AsRawFd;

    let (p_alloc_parms, params_size) = match params {
        Some(slice) => (slice.as_mut_ptr() as u64, u32::try_from(slice.len()).ok()?),
        None => (0u64, 0u32),
    };
    let mut buf = encode_nvos64_alloc(
        h_root,
        h_object_parent,
        h_object_new,
        h_class,
        p_alloc_parms,
        params_size,
    );
    let cmd = linux_iowr(NV_IOCTL_MAGIC, NV_ESC_RM_ALLOC, NVOS64_SIZE);
    // SAFETY: `ctl_fd` is valid, `buf` matches `NVOS64_SIZE`, and any `params` pointer
    // remains valid for the duration of the synchronous `ioctl` call.
    let rc = unsafe {
        libc::ioctl(
            ctl_fd.as_raw_fd(),
            cmd as libc::Ioctl,
            buf.as_mut_ptr().cast::<libc::c_void>(),
        )
    };
    if rc < 0 {
        return None;
    }
    let (handle, status) = decode_nvos64_reply(&buf);
    (status == 0 && handle != 0).then_some(handle)
}

#[cfg(target_os = "linux")]
fn rm_control(
    ctl_fd: std::os::fd::BorrowedFd<'_>,
    h_client: u32,
    h_object: u32,
    cmd_id: u32,
    params: &mut [u8],
) -> bool {
    use std::os::fd::AsRawFd;

    let Ok(params_size) = u32::try_from(params.len()) else {
        return false;
    };
    let mut nvos54 = encode_nvos54_control(
        h_client,
        h_object,
        cmd_id,
        params.as_mut_ptr() as u64,
        params_size,
    );
    let ctrl_cmd = linux_iowr(NV_IOCTL_MAGIC, NV_ESC_RM_CONTROL, NVOS54_SIZE);
    // SAFETY: `ctl_fd` is valid, `nvos54` matches `NVOS54_SIZE`, and `params` is a valid
    // mutable buffer of length `params_size` for the duration of the synchronous `ioctl`.
    let rc = unsafe {
        libc::ioctl(
            ctl_fd.as_raw_fd(),
            ctrl_cmd as libc::Ioctl,
            nvos54.as_mut_ptr().cast::<libc::c_void>(),
        )
    };
    rc == 0 && decode_nvos54_status(&nvos54) == 0
}

#[cfg(target_os = "linux")]
fn query_card_details(
    dev_dir: &Path,
    ctl_fd: std::os::fd::BorrowedFd<'_>,
    gpu: &mut QueriedNvidiaGpu,
) -> Option<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    // Open `/dev/nvidia<minor>` so the kernel module wakes and authorizes access to this GPU.
    // The `File` is held open until this function returns and closed automatically on drop.
    let gpu_id = gpu.gpu_id;
    let dev_path = dev_dir.join(format!("nvidia{}", gpu.minor_number));
    let gpu_file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(&dev_path)
        .ok()?;
    let dev_canon = std::fs::canonicalize(&dev_path).unwrap_or_else(|_| dev_path.clone());
    let dev_stat = crate::sys::fstat_device(std::os::fd::AsRawFd::as_raw_fd(&gpu_file)).ok()?;
    validate_opened_nvidia_node(&dev_path, &dev_canon, dev_stat, true, None).ok()?;
    let _gpu_file = gpu_file;

    // 1. Allocate a fresh RM root client; freed on drop via `RmClientGuard`.
    let h_client = rm_alloc(ctl_fd, 0, 0, 0, NV01_ROOT_CLIENT, None)?;
    let _client_guard = RmClientGuard { ctl_fd, h_client };

    let query_uuid = |format| {
        let mut buf = encode_gpu_uuid_req(gpu_id, format);
        rm_control(
            ctl_fd,
            h_client,
            h_client,
            NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
            &mut buf,
        )
        .then_some(buf)
    };
    gpu.uuid_ascii = query_uuid(UuidFormat::Ascii)
        .and_then(|buf| decode_gpu_uuid_ascii(&buf).map(str::to_owned));
    gpu.uuid_binary = query_uuid(UuidFormat::Binary).and_then(|buf| decode_gpu_uuid_binary(&buf));

    // 2. Resolve RM `deviceInstance` and `subDeviceInstance` for `gpu_id` via
    //    `NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2`. RM assigns `deviceInstance` in attach order,
    //    which differs from `minor_number` whenever GPUs are excluded or attached out of order.
    let mut id_info_buf = encode_gpu_id_info_v2_req(gpu_id);
    if !rm_control(
        ctl_fd,
        h_client,
        h_client,
        NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        &mut id_info_buf,
    ) {
        return None;
    }
    let (device_instance, sub_device_instance) =
        decode_gpu_id_info_v2_instances(&id_info_buf, gpu_id)?;

    // 3. Allocate `NV01_DEVICE_0` using RM's `device_instance` (NOT `minor_number`).
    const H_DEVICE: u32 = 0x0001_0001;
    let mut dev_params = encode_nv0080_alloc_params(device_instance);
    rm_alloc(
        ctl_fd,
        h_client,
        h_client,
        H_DEVICE,
        NV01_DEVICE_0,
        Some(&mut dev_params),
    )?;

    // 4. Allocate `NV20_SUBDEVICE_0` using RM's `sub_device_instance` under the device.
    const H_SUBDEVICE: u32 = 0x0001_0002;
    let mut subdev_params = encode_nv2080_alloc_params(sub_device_instance);
    rm_alloc(
        ctl_fd,
        h_client,
        H_DEVICE,
        H_SUBDEVICE,
        NV20_SUBDEVICE_0,
        Some(&mut subdev_params),
    )?;

    let mut info = [0u8; GPU_INFO_V2_MAX_SIZE];
    for &params_size in &GPU_INFO_V2_SIZES {
        let slice = &mut info[..params_size];
        encode_gpu_mig_mode_req(slice);
        if rm_control(
            ctl_fd,
            h_client,
            H_SUBDEVICE,
            NV2080_CTRL_CMD_GPU_GET_INFO_V2,
            slice,
        ) {
            gpu.mig_mode = decode_gpu_mig_mode(slice);
            break;
        }
    }

    // 5. Query `NV2080_CTRL_CMD_FB_GET_INFO_V2` trying known struct sizes across driver generations.
    let mut fb_buf = [0u8; FB_GET_INFO_V2_MAX_SIZE];
    for &params_size in &FB_GET_INFO_V2_SIZES {
        let slice = &mut fb_buf[..params_size];
        encode_fb_get_info_v2_ram_size_req(slice);
        if rm_control(
            ctl_fd,
            h_client,
            H_SUBDEVICE,
            NV2080_CTRL_CMD_FB_GET_INFO_V2,
            slice,
        ) && let Some(bytes) = decode_fb_get_info_v2_ram_size_bytes(slice)
        {
            gpu.vram_bytes = Some(bytes);
            break;
        }
    }
    Some(())
}

/// Non-Linux stub returning an empty list.
#[cfg(not(target_os = "linux"))]
pub fn query_nvidia_gpus(_dev_dir: &Path) -> io::Result<Vec<QueriedNvidiaGpu>> {
    Ok(Vec::new())
}

#[cfg(test)]
#[path = "nv_query_test.rs"]
mod tests;
