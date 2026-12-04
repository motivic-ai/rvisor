use super::wire::{read_u32_le, write_u32_le, write_u64_le};
use super::*;

fn write_synthetic_card(
    table: &mut [u8; NV_CARD_INFO_TABLE_SIZE],
    slot_idx: usize,
    valid: u8,
    card: &CardInfoEntry,
) {
    let base = slot_idx * NV_CARD_INFO_ENTRY_SIZE;
    let entry = &mut table[base..base + NV_CARD_INFO_ENTRY_SIZE];
    entry.fill(0);
    entry[0] = valid;
    entry[4..8].copy_from_slice(&card.pci_domain.to_le_bytes());
    entry[8] = card.pci_bus;
    entry[9] = card.pci_slot;
    entry[10] = card.pci_function;
    entry[12..14].copy_from_slice(&card.pci_vendor_id.to_le_bytes());
    entry[14..16].copy_from_slice(&card.pci_device_id.to_le_bytes());
    entry[16..20].copy_from_slice(&card.gpu_id.to_le_bytes());
    entry[56..60].copy_from_slice(&card.minor_number.to_le_bytes());
}

#[test]
fn parse_card_info_table_and_bus_location() {
    let mut table = [0u8; NV_CARD_INFO_TABLE_SIZE];
    let card0 = CardInfoEntry {
        minor_number: 0,
        gpu_id: 0x0000_1800,
        pci_domain: 0x0000,
        pci_bus: 0x18,
        pci_slot: 0x00,
        pci_function: 0,
        pci_vendor_id: 0x10de,
        pci_device_id: 0x2330,
    };
    let invalid_card = CardInfoEntry {
        minor_number: 9,
        gpu_id: 0x0000_2a00,
        pci_domain: 0x0000,
        pci_bus: 0x2a,
        pci_slot: 0x00,
        pci_function: 0,
        pci_vendor_id: 0x10de,
        pci_device_id: 0x20b5,
    };
    let card1 = CardInfoEntry {
        minor_number: 1,
        gpu_id: 0x0001_3b0a,
        pci_domain: 0x0001,
        pci_bus: 0x3b,
        pci_slot: 0x0a,
        pci_function: 2,
        pci_vendor_id: 0x10de,
        pci_device_id: 0x20b5,
    };
    write_synthetic_card(&mut table, 0, 1, &card0);
    // Invalid slot (valid = 0) must be skipped even if fields are populated.
    write_synthetic_card(&mut table, 1, 0, &invalid_card);
    write_synthetic_card(&mut table, 3, 1, &card1);

    let parsed = parse_card_info_table(&table);
    assert_eq!(parsed, vec![card0, card1]);

    let q0 = QueriedNvidiaGpu {
        minor_number: parsed[0].minor_number,
        gpu_id: parsed[0].gpu_id,
        pci_domain: parsed[0].pci_domain,
        pci_bus: parsed[0].pci_bus,
        pci_slot: parsed[0].pci_slot,
        pci_function: parsed[0].pci_function,
        vram_bytes: None,
        uuid_ascii: None,
        uuid_binary: None,
        mig_mode: None,
        nvlink_active_links: 0,
        fabric_probe: None,
    };
    assert_eq!(q0.bus_location(), "0000:18:00.0");

    let q1 = QueriedNvidiaGpu {
        minor_number: parsed[1].minor_number,
        gpu_id: parsed[1].gpu_id,
        pci_domain: parsed[1].pci_domain,
        pci_bus: parsed[1].pci_bus,
        pci_slot: parsed[1].pci_slot,
        pci_function: parsed[1].pci_function,
        vram_bytes: Some(34_359_738_368),
        uuid_ascii: None,
        uuid_binary: None,
        mig_mode: None,
        nvlink_active_links: 0,
        fabric_probe: None,
    };
    assert_eq!(q1.bus_location(), "0001:3b:0a.2");
}

#[test]
fn gpu_uuid_wire_layout() {
    let mut buf = encode_gpu_uuid_req(0x4433_2211, UuidFormat::Binary);
    assert_eq!(buf.len(), 268);
    assert_eq!(&buf[..8], &[0x11, 0x22, 0x33, 0x44, 2, 0, 0, 0]);
    assert_eq!(&buf[8..], &[0; 260]);
    let raw: [u8; 16] = std::array::from_fn(|i| i as u8);
    buf[8..24].copy_from_slice(&raw);
    buf[264..].copy_from_slice(&16u32.to_le_bytes());
    assert_eq!(decode_gpu_uuid_binary(&buf), Some(raw));
    for len in [0u32, 15, 17, 257] {
        buf[264..].copy_from_slice(&len.to_le_bytes());
        assert_eq!(decode_gpu_uuid_binary(&buf), None);
    }
    let mut buf = encode_gpu_uuid_req(1, UuidFormat::Ascii);
    assert_eq!(&buf[..8], &[1, 0, 0, 0, 0, 0, 0, 0]);
    let uuid = "GPU-00010203-0405-0607-0809-0a0b0c0d0e0f";
    buf[8..48].copy_from_slice(uuid.as_bytes());
    for len in [40u32, 41] {
        buf[264..].copy_from_slice(&len.to_le_bytes());
        assert_eq!(decode_gpu_uuid_ascii(&buf), Some(uuid));
    }
    buf[264..].copy_from_slice(&39u32.to_le_bytes());
    assert_eq!(decode_gpu_uuid_ascii(&buf), None);
}

#[test]
fn gpu_info_v2_mig_mode_wire_layout() {
    assert_eq!(GPU_INFO_V2_SIZES[0], 4 + 0x48 * 8);
    assert_eq!(GPU_INFO_V2_SIZES.iter().max(), Some(&GPU_INFO_V2_MAX_SIZE));
    let mut buf = [0xAAu8; GPU_INFO_V2_MAX_SIZE];
    encode_gpu_mig_mode_req(&mut buf);
    assert_eq!(&buf[..8], &[1, 0, 0, 0, 0x2a, 0, 0, 0]);
    assert_eq!(&buf[8..12], &[0xFF; 4]);
    assert_eq!(&buf[12..], &[0; GPU_INFO_V2_MAX_SIZE - 12]);
    assert_eq!(decode_gpu_mig_mode(&buf), None);
    assert_eq!(decode_gpu_mig_mode(&buf[..11]), None);
    for (value, mode) in [
        (0u32, MigMode::Unsupported),
        (1, MigMode::Enabled),
        (2, MigMode::Disabled),
        (3, MigMode::EnablePending),
        (4, MigMode::DisablePending),
        (0x1122, MigMode::Unknown(0x1122)),
    ] {
        buf[8..12].copy_from_slice(&value.to_le_bytes());
        assert_eq!(decode_gpu_mig_mode(&buf), Some(mode));
    }
    buf[4] = 0;
    assert_eq!(decode_gpu_mig_mode(&buf), None);
    buf[4] = 0x2a;
    buf[0] = 0;
    assert_eq!(decode_gpu_mig_mode(&buf), None);
}

#[test]
fn fb_get_info_v2_encode_and_decode_ram_size() {
    let mut buf = [0xAAu8; FB_GET_INFO_V2_MAX_SIZE];
    encode_fb_get_info_v2_ram_size_req(&mut buf);
    assert_eq!(read_u32_le(&buf, 0), 1);
    assert_eq!(read_u32_le(&buf, 4), NV2080_CTRL_FB_INFO_INDEX_RAM_SIZE);
    assert_eq!(read_u32_le(&buf, 8), 0);
    // Zero-filled beyond header.
    assert!(buf[12..].iter().all(|&b| b == 0));

    // 0 KiB decodes as None.
    assert_eq!(decode_fb_get_info_v2_ram_size_bytes(&buf), None);

    // Simulate RM writing 33_554_432 KiB (32 GiB) into fb_info_list[0].data.
    write_u32_le(&mut buf, 8, 33_554_432);
    assert_eq!(
        decode_fb_get_info_v2_ram_size_bytes(&buf),
        Some(34_359_738_368)
    );

    // Mismatched index returns None.
    write_u32_le(&mut buf, 4, 99);
    assert_eq!(decode_fb_get_info_v2_ram_size_bytes(&buf), None);

    // Short buffer returns None.
    assert_eq!(decode_fb_get_info_v2_ram_size_bytes(&buf[..8]), None);
}

#[test]
fn rm_parameter_wire_encodings() {
    let alloc64 = encode_nvos64_alloc(1, 2, 3, NV01_DEVICE_0, 0x1122_3344_5566_7788, 56);
    assert_eq!(read_u32_le(&alloc64, 0), 1);
    assert_eq!(read_u32_le(&alloc64, 4), 2);
    assert_eq!(read_u32_le(&alloc64, 8), 3);
    assert_eq!(read_u32_le(&alloc64, 12), NV01_DEVICE_0);
    assert_eq!(
        u64::from_le_bytes(alloc64[16..24].try_into().unwrap()),
        0x1122_3344_5566_7788
    );
    assert_eq!(read_u32_le(&alloc64, 32), 56);
    assert_eq!(decode_nvos64_reply(&alloc64), (3, 0));

    let alloc21 = encode_nvos21_alloc(10, 20, 30, NV01_ROOT_CLIENT, 0, 0);
    assert_eq!(decode_nvos21_reply(&alloc21), (30, 0));

    let mut ctrl = encode_nvos54_control(
        0xC1,
        0x5B,
        NV2080_CTRL_CMD_FB_GET_INFO_V2,
        0xDEAD_BEEF,
        1028,
    );
    assert_eq!(read_u32_le(&ctrl, 0), 0xC1);
    assert_eq!(read_u32_le(&ctrl, 4), 0x5B);
    assert_eq!(read_u32_le(&ctrl, 8), NV2080_CTRL_CMD_FB_GET_INFO_V2);
    assert_eq!(read_u32_le(&ctrl, 24), 1028);
    write_u32_le(&mut ctrl, 28, 0x1F);
    assert_eq!(decode_nvos54_status(&ctrl), 0x1F);

    let mut free = encode_nvos00_free(0xC1, 0xC1, 0xC1);
    assert_eq!(read_u32_le(&free, 0), 0xC1);
    assert_eq!(read_u32_le(&free, 4), 0xC1);
    assert_eq!(read_u32_le(&free, 8), 0xC1);
    write_u32_le(&mut free, 12, 0);
    assert_eq!(decode_nvos00_status(&free), 0);

    assert_eq!(
        linux_iowr(NV_IOCTL_MAGIC, NV_ESC_CARD_INFO, NV_CARD_INFO_TABLE_SIZE),
        0xC900_46C8
    );
}

#[test]
fn gpu_id_info_v2_resolves_device_instance_distinct_from_minor() {
    // Multi-GPU host where minor 0 is excluded: minor 1 has gpu_id 0x0003_b000
    // and RM deviceInstance 0 (NOT 1).
    let gpu_id = 0x0003_b000u32;
    let mut buf = encode_gpu_id_info_v2_req(gpu_id);
    assert_eq!(buf.len(), NV0000_GPU_ID_INFO_V2_SIZE);
    assert_eq!(read_u32_le(&buf, 0), gpu_id);
    assert!(buf[4..].iter().all(|&b| b == 0));

    // Simulate RM filling deviceInstance = 0, subDeviceInstance = 2.
    write_u32_le(&mut buf, 8, 0);
    write_u32_le(&mut buf, 12, 2);
    assert_eq!(decode_gpu_id_info_v2_instances(&buf, gpu_id), Some((0, 2)));

    // Mismatched gpuId or truncated buffer must fail closed.
    assert_eq!(decode_gpu_id_info_v2_instances(&buf, gpu_id + 1), None);
    assert_eq!(decode_gpu_id_info_v2_instances(&buf[..16], gpu_id), None);
}

#[test]
fn p2p_caps_matrix_encode_and_decode_self_and_cross_groups() {
    // Reject empty or oversized groups.
    assert_eq!(encode_p2p_caps_matrix_req(&[], None), None);
    assert_eq!(encode_p2p_caps_matrix_req(&[1; 9], None), None);
    assert_eq!(encode_p2p_caps_matrix_req(&[1], Some(&[])), None);
    assert_eq!(encode_p2p_caps_matrix_req(&[1], Some(&[2; 9])), None);

    // Self-matrix encoding (`grp_b = None`).
    let grp_a = [0x100, 0x200, 0x300];
    let mut buf = encode_p2p_caps_matrix_req(&grp_a, None).expect("encode self-matrix");
    assert_eq!(read_u32_le(&buf, 0), 3);
    assert_eq!(read_u32_le(&buf, 4), 0);
    assert_eq!(read_u32_le(&buf, 8), 0x100);
    assert_eq!(read_u32_le(&buf, 12), 0x200);
    assert_eq!(read_u32_le(&buf, 16), 0x300);
    assert!(buf[40..].iter().all(|&b| b == 0));

    // Populate p2pCaps[0][1] = NVLINK | WRITES | READS, p2pCaps[1][2] = INDIRECT_NVLINK,
    // p2pCaps[0][2] = PCI | PCI_BAR1, p2pCaps[0][0] = LOOPBACK (must be skipped).
    let set_cap = |b: &mut [u8; P2P_CAPS_MATRIX_SIZE], r: usize, c: usize, mask: u32| {
        write_u32_le(b, 72 + (r * P2P_MATRIX_MAX_GROUP + c) * 4, mask);
    };
    set_cap(&mut buf, 0, 0, P2P_CAPS_LOOPBACK_SUPPORTED);
    set_cap(
        &mut buf,
        0,
        1,
        P2P_CAPS_NVLINK_SUPPORTED | P2P_CAPS_WRITES_SUPPORTED | P2P_CAPS_READS_SUPPORTED,
    );
    set_cap(
        &mut buf,
        0,
        2,
        P2P_CAPS_PCI_SUPPORTED | P2P_CAPS_PCI_BAR1_SUPPORTED,
    );
    set_cap(&mut buf, 1, 2, P2P_CAPS_INDIRECT_NVLINK_SUPPORTED);

    let pairs = decode_p2p_caps_matrix(&buf, &grp_a, None);
    // 3x3 minus 3 diagonal self-pairs = 6 entries.
    assert_eq!(pairs.len(), 6);
    assert!(pairs.iter().all(|p| p.gpu_id_a != p.gpu_id_b));

    let p01 = pairs
        .iter()
        .find(|p| p.gpu_id_a == 0x100 && p.gpu_id_b == 0x200)
        .unwrap();
    assert!(p01.has_nvlink());
    assert!(!p01.has_indirect_nvlink());
    assert!(p01.has_any_nvlink());
    assert!(!p01.has_pcie_p2p());
    assert!(!p01.has_c2c());

    let p02 = pairs
        .iter()
        .find(|p| p.gpu_id_a == 0x100 && p.gpu_id_b == 0x300)
        .unwrap();
    assert!(!p02.has_any_nvlink());
    assert!(p02.has_pcie_p2p());

    let p12 = pairs
        .iter()
        .find(|p| p.gpu_id_a == 0x200 && p.gpu_id_b == 0x300)
        .unwrap();
    assert!(!p12.has_nvlink());
    assert!(p12.has_indirect_nvlink());
    assert!(p12.has_any_nvlink());

    // Cross-group encoding (`grp_b = Some(...)`).
    let grp_b = [0x400, 0x500];
    let mut cross = encode_p2p_caps_matrix_req(&grp_a, Some(&grp_b)).expect("encode cross-group");
    assert_eq!(read_u32_le(&cross, 0), 3);
    assert_eq!(read_u32_le(&cross, 4), 2);
    assert_eq!(read_u32_le(&cross, 40), 0x400);
    assert_eq!(read_u32_le(&cross, 44), 0x500);
    set_cap(&mut cross, 2, 1, P2P_CAPS_C2C_SUPPORTED);

    let cross_pairs = decode_p2p_caps_matrix(&cross, &grp_a, Some(&grp_b));
    assert_eq!(cross_pairs.len(), 6);
    let p_c2c = cross_pairs
        .iter()
        .find(|p| p.gpu_id_a == 0x300 && p.gpu_id_b == 0x500)
        .unwrap();
    assert!(p_c2c.has_c2c());
    assert!(!p_c2c.has_any_nvlink());
}

#[test]
fn nvlink_status_decodes_active_link_count_across_all_five_sizes() {
    assert_eq!(
        NVLINK_STATUS_SIZES.iter().max(),
        Some(&NVLINK_STATUS_MAX_SIZE)
    );

    // Unrecognized sizes return None.
    assert_eq!(decode_nvlink_active_link_count(&[]), None);
    let short_buf = vec![0u8; 5895];
    let long_buf = vec![0u8; 27705];
    assert_eq!(decode_nvlink_active_link_count(&short_buf), None);
    assert_eq!(decode_nvlink_active_link_count(&long_buf), None);

    // 550 (5896) and 570 (13320): use legacy enabledLinkMask at +0..4.
    for size in [5896usize, 13320] {
        let mut buf = vec![0u8; size];
        assert_eq!(decode_nvlink_active_link_count(&buf), Some(0));
        write_u32_le(&mut buf, 0, 0b0011_1111_1111_1111_1111); // 18 links
        assert_eq!(decode_nvlink_active_link_count(&buf), Some(18));
    }

    // 580 (13344) and 595/615 (13864): wide mask at +16..24 takes precedence when non-zero;
    // falls back to legacy enabledLinkMask when wide mask is zero.
    for size in [13344usize, 13864] {
        let mut buf = vec![0u8; size];
        write_u32_le(&mut buf, 0, 0x0F); // 4 links in legacy mask
        assert_eq!(decode_nvlink_active_link_count(&buf), Some(4));

        buf[8] = 1; // len_masks
        write_u64_le(&mut buf, 16, (1u64 << 18) - 1); // 18 links in wide mask
        assert_eq!(decode_nvlink_active_link_count(&buf), Some(18));
    }

    // 620 (27704): wide masks at +16..24 and +24..32 are summed.
    let mut buf = vec![0u8; 27704];
    write_u32_le(&mut buf, 0, 0x03); // 2 links legacy fallback
    assert_eq!(decode_nvlink_active_link_count(&buf), Some(2));
    buf[8] = 2; // len_masks
    write_u64_le(&mut buf, 16, 0xFFFF_FFFF_FFFF_FFFF); // 64 links
    write_u64_le(&mut buf, 24, 0x0000_0000_0000_00FF); // +8 = 72 links
    assert_eq!(decode_nvlink_active_link_count(&buf), Some(72));
}

#[test]
fn gpu_fabric_probe_info_decodes_across_all_three_sizes_and_rejects_invalid() {
    assert_eq!(
        FABRIC_PROBE_INFO_SIZES.iter().max(),
        Some(&FABRIC_PROBE_INFO_MAX_SIZE)
    );

    let uuid = [
        0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xa9, 0xba, 0xcb, 0xdc, 0xed, 0xfe,
        0x0f,
    ];

    for size in FABRIC_PROBE_INFO_SIZES {
        let mut buf = vec![0u8; size];
        buf[0] = FABRIC_PROBE_STATE_COMPLETE;
        write_u32_le(&mut buf, 4, 0); // NV_OK
        buf[8..24].copy_from_slice(&uuid);
        buf[24..26].copy_from_slice(&7u16.to_le_bytes());
        write_u64_le(&mut buf, 32, 0x0000_0001_0000_0003);
        write_u32_le(&mut buf, 40, 42);

        let info = decode_gpu_fabric_probe_info(&buf).expect("valid fabric probe");
        assert_eq!(
            info,
            GpuFabricProbeInfo {
                cluster_uuid: uuid,
                fabric_partition_id: 7,
                fabric_clique_id: 42,
                fabric_caps: 0x0000_0001_0000_0003,
            }
        );

        // Incomplete state -> None.
        buf[0] = 2;
        assert_eq!(decode_gpu_fabric_probe_info(&buf), None);
        buf[0] = FABRIC_PROBE_STATE_COMPLETE;

        // Non-zero RM status -> None.
        write_u32_le(&mut buf, 4, 0x0000_0056);
        assert_eq!(decode_gpu_fabric_probe_info(&buf), None);
        write_u32_le(&mut buf, 4, 0);

        // All-zero cluster UUID -> None.
        buf[8..24].fill(0);
        assert_eq!(decode_gpu_fabric_probe_info(&buf), None);
    }

    // Bad sizes -> None.
    let mut bad = vec![0u8; 64];
    bad[0] = FABRIC_PROBE_STATE_COMPLETE;
    bad[8..24].copy_from_slice(&uuid);
    assert_eq!(decode_gpu_fabric_probe_info(&bad), None);
    assert_eq!(decode_gpu_fabric_probe_info(&bad[..47]), None);
}

#[test]
fn query_nvidia_gpus_empty_dir_returns_clean_result() {
    let dir = tempfile::tempdir().unwrap();
    let result = query_nvidia_gpus(dir.path());

    #[cfg(target_os = "linux")]
    {
        let err = result.expect_err("missing nvidiactl must return NotFound on Linux");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(result.unwrap(), Vec::new());
    }
}

#[test]
fn parse_and_validate_opened_nvidia_device_nodes() {
    assert_eq!(
        parse_expected_nvidia_node(Path::new("/dev/nvidiactl")),
        Some(ExpectedNvidiaNode::Ctl)
    );
    assert_eq!(
        parse_expected_nvidia_node(Path::new("/dev/nvidia0")),
        Some(ExpectedNvidiaNode::Card(0))
    );
    assert_eq!(
        parse_expected_nvidia_node(Path::new("/dev/nvidia254")),
        Some(ExpectedNvidiaNode::Card(254))
    );
    assert_eq!(
        parse_expected_nvidia_node(Path::new("/dev/nvidia255")),
        None
    );
    assert_eq!(parse_expected_nvidia_node(Path::new("/dev/nvidia00")), None);
    assert_eq!(
        parse_expected_nvidia_node(Path::new("/dev/nvidia-uvm")),
        Some(ExpectedNvidiaNode::Uvm)
    );
    assert_eq!(
        parse_expected_nvidia_node(Path::new("/dev/nvidia-uvm-tools")),
        Some(ExpectedNvidiaNode::UvmTools)
    );
    assert_eq!(
        parse_expected_nvidia_node(Path::new("/dev/nvidia-caps/nvidia-cap12")),
        Some(ExpectedNvidiaNode::MigCap(12))
    );
    assert_eq!(
        parse_expected_nvidia_node(Path::new("/dev/nvidia-cap12")),
        None
    );
    assert_eq!(
        parse_expected_nvidia_node(Path::new("/dev/nvidia-caps/nvidia-cap01")),
        None
    );
    assert_eq!(parse_expected_nvidia_node(Path::new("/dev/null")), None);

    let proc = "Character devices:\n195 nvidia-frontend\n234 nvidia-caps\n509 nvidia-uvm\n\nBlock devices:\n8 sd\n";
    assert_eq!(parse_proc_char_major(proc, "nvidia-caps"), Some(234));
    assert_eq!(parse_proc_char_major(proc, "nvidia-uvm"), Some(509));
    assert_eq!(parse_proc_char_major(proc, "sd"), None);

    let chr = |major, minor| DeviceStat {
        is_char_device: true,
        major,
        minor,
    };
    let reg = DeviceStat {
        is_char_device: false,
        major: 0,
        minor: 0,
    };

    // Exact char-device matches pass.
    assert!(
        validate_opened_nvidia_node(
            Path::new("/dev/nvidiactl"),
            Path::new("/dev/nvidiactl"),
            chr(195, 255),
            true,
            Some(proc),
        )
        .is_ok()
    );
    assert!(
        validate_opened_nvidia_node(
            Path::new("/dev/nvidia3"),
            Path::new("/dev/nvidia3"),
            chr(195, 3),
            true,
            Some(proc),
        )
        .is_ok()
    );
    assert!(
        validate_opened_nvidia_node(
            Path::new("/dev/nvidia-uvm"),
            Path::new("/dev/nvidia-uvm"),
            chr(509, 0),
            true,
            Some(proc),
        )
        .is_ok()
    );
    assert!(
        validate_opened_nvidia_node(
            Path::new("/dev/nvidia-caps/nvidia-cap12"),
            Path::new("/dev/nvidia-caps/nvidia-cap12"),
            chr(234, 12),
            true,
            Some(proc),
        )
        .is_ok()
    );

    // Wrong minor or wrong major on char device ALWAYS fails (even outside /dev).
    assert!(
        validate_opened_nvidia_node(
            Path::new("/tmp/dev/nvidia0"),
            Path::new("/dev/nvidia1"),
            chr(195, 1),
            false,
            Some(proc),
        )
        .is_err()
    );
    assert!(
        validate_opened_nvidia_node(
            Path::new("/tmp/dev/nvidia0"),
            Path::new("/dev/null"),
            chr(1, 3),
            false,
            Some(proc),
        )
        .is_err()
    );
    assert!(
        validate_opened_nvidia_node(
            Path::new("/tmp/dev/nvidiactl"),
            Path::new("/dev/null"),
            chr(1, 3),
            false,
            Some(proc),
        )
        .is_err()
    );
    // Spoofed cap minor pointing to /dev/tty12 (major 4, minor 12) when nvidia-caps is absent or major 234.
    assert!(
        validate_opened_nvidia_node(
            Path::new("/dev/nvidia-caps/nvidia-cap12"),
            Path::new("/dev/tty12"),
            chr(4, 12),
            false,
            Some(proc),
        )
        .is_err()
    );
    assert!(
        validate_opened_nvidia_node(
            Path::new("/dev/nvidia-caps/nvidia-cap12"),
            Path::new("/dev/tty12"),
            chr(4, 12),
            false,
            Some("Character devices:\n195 nvidia-frontend\n"),
        )
        .is_err()
    );
    // Unavailable /proc/devices must fail closed on dynamic-major nodes (UVM, UVM-tools, MIG caps).
    for (path, stat) in [
        ("/dev/nvidia-uvm", chr(509, 0)),
        ("/dev/nvidia-uvm-tools", chr(509, 1)),
        ("/dev/nvidia-caps/nvidia-cap12", chr(234, 12)),
    ] {
        let err = validate_opened_nvidia_node(Path::new(path), Path::new(path), stat, true, None)
            .expect_err("unavailable /proc/devices must fail closed");
        assert!(err.contains("/proc/devices is unavailable"), "{err}");
    }
    // Matching dynamic major with wrong minor must fail closed.
    assert!(
        validate_opened_nvidia_node(
            Path::new("/dev/nvidia-uvm-tools"),
            Path::new("/dev/nvidia-uvm-tools"),
            chr(509, 0),
            true,
            Some(proc),
        )
        .is_err()
    );
    assert!(
        validate_opened_nvidia_node(
            Path::new("/dev/nvidia-caps/nvidia-cap12"),
            Path::new("/dev/nvidia-caps/nvidia-cap12"),
            chr(234, 13),
            true,
            Some(proc),
        )
        .is_err()
    );

    // Non-char file under /dev ALWAYS fails, and outside /dev fails when require_char_devices is true.
    assert!(
        validate_opened_nvidia_node(
            Path::new("/dev/nvidia0"),
            Path::new("/dev/nvidia0"),
            reg,
            false,
            Some(proc),
        )
        .is_err()
    );
    assert!(
        validate_opened_nvidia_node(
            Path::new("/tmp/dev/nvidia0"),
            Path::new("/tmp/dev/nvidia0"),
            reg,
            true,
            Some(proc),
        )
        .is_err()
    );
    // Stand-in regular file outside /dev passes when require_char_devices is false.
    assert!(
        validate_opened_nvidia_node(
            Path::new("/tmp/dev/nvidia0"),
            Path::new("/tmp/dev/nvidia0"),
            reg,
            false,
            Some(proc),
        )
        .is_ok()
    );
}

#[test]
fn parse_gpu_uuid_accepts_valid_and_rejects_malformed_inputs() {
    let expected = [
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ];

    // Lowercase, uppercase, and mixed-case with and without GPU- prefix.
    let lower_bare = "01234567-89ab-cdef-fedc-ba9876543210";
    let upper_bare = "01234567-89AB-CDEF-FEDC-BA9876543210";
    let mixed_bare = "01234567-89Ab-CdEf-fEdC-Ba9876543210";
    let lower_prefixed = format!("GPU-{lower_bare}");
    let upper_prefixed = format!("GPU-{upper_bare}");

    assert_eq!(parse_gpu_uuid(&lower_prefixed, true), Some(expected));
    assert_eq!(parse_gpu_uuid(&upper_prefixed, true), Some(expected));
    assert_eq!(parse_gpu_uuid(&lower_prefixed, false), Some(expected));
    assert_eq!(parse_gpu_uuid(&upper_prefixed, false), Some(expected));
    assert_eq!(parse_gpu_uuid(lower_bare, false), Some(expected));
    assert_eq!(parse_gpu_uuid(upper_bare, false), Some(expected));
    assert_eq!(parse_gpu_uuid(mixed_bare, false), Some(expected));

    // Prefix requirement enforced when `require_gpu_prefix = true`.
    assert_eq!(parse_gpu_uuid(lower_bare, true), None);
    assert_eq!(parse_gpu_uuid(&format!("gpu-{lower_bare}"), true), None);
    assert_eq!(parse_gpu_uuid(&format!("gpu-{lower_bare}"), false), None);
    assert_eq!(parse_gpu_uuid(&format!("GPU-GPU-{lower_bare}"), true), None);

    // Misplaced or missing hyphens (must be exact 8-4-4-4-12 boundaries).
    for bad in [
        "012345678-9ab-cdef-fedc-ba9876543210", // 9-3-4-4-12
        "0123456-789ab-cdef-fedc-ba9876543210", // 7-5-4-4-12
        "01234567-89abc-def-fedc-ba9876543210", // 8-5-3-4-12
        "01234567-89ab-cdeff-edc-ba9876543210", // 8-4-5-3-12
        "01234567-89ab-cdef-fedcb-a9876543210", // 8-4-4-5-11
        "01234567_89ab-cdef-fedc-ba9876543210", // underscore instead of hyphen
        "01234567-89ab-cdef-fedc-ba98765432-0", // extra hyphen in tail
        "0123456789abcdeffedcba9876543210",     // no hyphens
        "01234567089ab0cdef0fedc0ba9876543210", // digits at hyphen positions
    ] {
        assert_eq!(parse_gpu_uuid(bad, false), None, "expected None for {bad}");
        assert_eq!(
            parse_gpu_uuid(&format!("GPU-{bad}"), true),
            None,
            "expected None for GPU-{bad}"
        );
    }

    // Non-hex characters (ASCII and multi-byte UTF-8).
    for bad in [
        "0123456g-89ab-cdef-fedc-ba9876543210",
        "01234567-89ab-cdef-fedc-ba987654321Z",
        "01234567-89ab-cdef-fedc-ba987654321 ",
        "012345é-89ab-cdef-fedc-ba9876543210",
    ] {
        assert_eq!(parse_gpu_uuid(bad, false), None, "expected None for {bad}");
        assert_eq!(
            parse_gpu_uuid(&format!("GPU-{bad}"), true),
            None,
            "expected None for GPU-{bad}"
        );
    }

    // Wrong lengths (empty, prefix-only, too short, too long).
    for bad in [
        "",
        "GPU-",
        "01234567-89ab-cdef-fedc-ba987654321",   // 35 bytes
        "01234567-89ab-cdef-fedc-ba98765432100", // 37 bytes
    ] {
        assert_eq!(parse_gpu_uuid(bad, false), None, "expected None for {bad}");
        assert_eq!(parse_gpu_uuid(bad, true), None, "expected None for {bad}");
    }
}
