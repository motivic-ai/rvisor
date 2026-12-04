//! Linux-only NVIDIA RM `ioctl(2)` driver invocation for [`super::query_nvidia_topology`].

use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use super::wire::{
    FABRIC_PROBE_INFO_MAX_SIZE, FABRIC_PROBE_INFO_SIZES, FB_GET_INFO_V2_MAX_SIZE,
    FB_GET_INFO_V2_SIZES, GPU_INFO_V2_MAX_SIZE, GPU_INFO_V2_SIZES, NV_CARD_INFO_TABLE_SIZE,
    NV_ESC_CARD_INFO, NV_ESC_RM_ALLOC, NV_ESC_RM_CONTROL, NV_ESC_RM_FREE, NV_IOCTL_MAGIC,
    NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
    NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX, NV01_DEVICE_0, NV01_ROOT_CLIENT, NV20_SUBDEVICE_0,
    NV2080_CTRL_CMD_FB_GET_INFO_V2, NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO,
    NV2080_CTRL_CMD_GPU_GET_INFO_V2, NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS,
    NVLINK_STATUS_MAX_SIZE, NVLINK_STATUS_SIZES, NVOS00_SIZE, NVOS54_SIZE, NVOS64_SIZE,
    P2P_MATRIX_MAX_GROUP, UuidFormat, decode_fb_get_info_v2_ram_size_bytes,
    decode_gpu_fabric_probe_info, decode_gpu_id_info_v2_instances, decode_gpu_mig_mode,
    decode_gpu_uuid_ascii, decode_gpu_uuid_binary, decode_nvlink_active_link_count,
    decode_nvos54_status, decode_nvos64_reply, decode_p2p_caps_matrix,
    encode_fb_get_info_v2_ram_size_req, encode_gpu_id_info_v2_req, encode_gpu_mig_mode_req,
    encode_gpu_uuid_req, encode_nv0080_alloc_params, encode_nv2080_alloc_params,
    encode_nvos00_free, encode_nvos54_control, encode_nvos64_alloc, encode_p2p_caps_matrix_req,
    linux_iowr, parse_card_info_table,
};
use super::{P2pPairCaps, QueriedNvidiaGpu, QueriedNvidiaTopology, validate_opened_nvidia_node};

pub(super) fn query_nvidia_topology(dev_dir: &Path) -> io::Result<QueriedNvidiaTopology> {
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
    let mut gpus = Vec::with_capacity(cards.len());
    // Allocate the 27 KiB NVLink status buffer once on the heap to avoid blowing the stack.
    let mut nvlink_buf = vec![0u8; NVLINK_STATUS_MAX_SIZE];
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
            nvlink_active_links: 0,
            fabric_probe: None,
        };
        let _ = query_card_details(dev_dir, ctl_fd, &mut gpu, &mut nvlink_buf);
        gpus.push(gpu);
    }

    let p2p_pairs = if gpus.len() >= 2 {
        query_p2p_caps_matrix(ctl_fd, &gpus)
    } else {
        Vec::new()
    };

    Ok(QueriedNvidiaTopology { gpus, p2p_pairs })
}

struct RmClientGuard<'a> {
    ctl_fd: BorrowedFd<'a>,
    h_client: u32,
}

impl Drop for RmClientGuard<'_> {
    fn drop(&mut self) {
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

fn rm_alloc(
    ctl_fd: BorrowedFd<'_>,
    h_root: u32,
    h_object_parent: u32,
    h_object_new: u32,
    h_class: u32,
    params: Option<&mut [u8]>,
) -> Option<u32> {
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

fn rm_control(
    ctl_fd: BorrowedFd<'_>,
    h_client: u32,
    h_object: u32,
    cmd_id: u32,
    params: &mut [u8],
) -> bool {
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

fn query_card_details(
    dev_dir: &Path,
    ctl_fd: BorrowedFd<'_>,
    gpu: &mut QueriedNvidiaGpu,
    nvlink_buf: &mut [u8],
) -> Option<()> {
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
    let dev_stat = crate::sys::fstat_device(gpu_file.as_raw_fd()).ok()?;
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

    // 6. Best-effort NVLink active link count (unsupported on consumer PCIe cards).
    for &params_size in &NVLINK_STATUS_SIZES {
        if nvlink_buf.len() < params_size {
            continue;
        }
        let slice = &mut nvlink_buf[..params_size];
        slice.fill(0);
        if rm_control(
            ctl_fd,
            h_client,
            H_SUBDEVICE,
            NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS,
            slice,
        ) && let Some(links) = decode_nvlink_active_link_count(slice)
        {
            gpu.nvlink_active_links = links;
            break;
        }
    }

    // 7. Best-effort multi-node NVLink fabric probe identity.
    let mut fabric_buf = [0u8; FABRIC_PROBE_INFO_MAX_SIZE];
    for &params_size in &FABRIC_PROBE_INFO_SIZES {
        let slice = &mut fabric_buf[..params_size];
        slice.fill(0);
        if rm_control(
            ctl_fd,
            h_client,
            H_SUBDEVICE,
            NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO,
            slice,
        ) {
            gpu.fabric_probe = decode_gpu_fabric_probe_info(slice);
            break;
        }
    }

    Some(())
}

/// Tiles `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX` over 8-GPU chunks using one root RM client.
///
/// Best-effort: returns an empty vector if root client allocation fails, and skips any
/// individual tile that RM rejects.
fn query_p2p_caps_matrix(ctl_fd: BorrowedFd<'_>, gpus: &[QueriedNvidiaGpu]) -> Vec<P2pPairCaps> {
    let Some(h_client) = rm_alloc(ctl_fd, 0, 0, 0, NV01_ROOT_CLIENT, None) else {
        return Vec::new();
    };
    let _client_guard = RmClientGuard { ctl_fd, h_client };

    let gpu_ids: Vec<u32> = gpus.iter().map(|g| g.gpu_id).collect();
    let chunks: Vec<&[u32]> = gpu_ids.chunks(P2P_MATRIX_MAX_GROUP).collect();
    let mut out = Vec::new();

    for (i, chunk_a) in chunks.iter().enumerate() {
        if chunk_a.len() >= 2
            && let Some(mut buf) = encode_p2p_caps_matrix_req(chunk_a, None)
            && rm_control(
                ctl_fd,
                h_client,
                h_client,
                NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX,
                &mut buf,
            )
        {
            out.extend(decode_p2p_caps_matrix(&buf, chunk_a, None));
        }

        for chunk_b in &chunks[i + 1..] {
            if let Some(mut buf) = encode_p2p_caps_matrix_req(chunk_a, Some(chunk_b))
                && rm_control(
                    ctl_fd,
                    h_client,
                    h_client,
                    NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX,
                    &mut buf,
                )
            {
                out.extend(decode_p2p_caps_matrix(&buf, chunk_a, Some(chunk_b)));
            }
        }
    }

    out
}
