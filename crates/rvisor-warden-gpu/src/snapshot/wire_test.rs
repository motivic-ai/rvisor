use super::*;

#[test]
fn read_bounded_count_accepts_valid_and_caps_prealloc() {
    let mut w = BinWriter::new();
    w.put_u32(4);
    w.put_bytes(&[0u8; 32]);
    let bytes = w.into_vec();
    let mut r = BinReader::new(&bytes);
    assert_eq!(read_bounded_count(&mut r, 10, 8, "items").unwrap(), (4, 4));

    let mut w = BinWriter::new();
    w.put_u32(2000);
    w.put_bytes(&vec![0u8; 2000]);
    let bytes = w.into_vec();
    let mut r = BinReader::new(&bytes);
    assert_eq!(
        read_bounded_count(&mut r, 5000, 1, "items").unwrap(),
        (2000, 1024)
    );
}

#[test]
fn read_bounded_count_rejects_cap_remaining_and_overflow() {
    // Exceeds max_count
    let bytes = 11u32.to_le_bytes();
    let mut r = BinReader::new(&bytes);
    assert!(matches!(
        read_bounded_count(&mut r, 10, 1, "items"),
        Err(SnapshotError::CodecError(msg)) if msg.contains("exceeds cap")
    ));

    // Exceeds remaining bytes
    let mut w = BinWriter::new();
    w.put_u32(5);
    w.put_bytes(&[0u8; 16]);
    let bytes = w.into_vec();
    let mut r = BinReader::new(&bytes);
    assert!(matches!(
        read_bounded_count(&mut r, 100, 8, "items"),
        Err(SnapshotError::CodecError(msg)) if msg.contains("remaining payload capacity")
    ));

    // Multiplication overflow (count * min_entry_bytes overflows usize)
    let bytes = 10u32.to_le_bytes();
    let mut r = BinReader::new(&bytes);
    assert!(matches!(
        read_bounded_count(&mut r, 100, usize::MAX / 2, "items"),
        Err(SnapshotError::CodecError(msg)) if msg.contains("overflows byte length")
    ));
}

#[test]
fn strict_boolean_byte_decoding_in_snapshot_image() {
    let img = GpuSnapshotImage {
        hardware: GpuHardwareSpec {
            model_name: "Test GPU".into(),
            pci_vendor_id: 0x10DE,
            pci_device_id: 0x2330,
            driver_version: "580.65.06".into(),
            slice_profile: None,
            gpu_uuids: vec![],
        },
        state: GpuSnapshotState {
            headroom_bytes: 0,
            tracked_vram_bytes: 0,
            guest_ram_checkpoint_bytes: 0,
            spilled_bytes: 0,
            spill_window_bytes: None,
            storage_mode: CheckpointStorageMode::GuestRam,
            gate_armed: true,
            parked_tasks: vec![],
            object_tree: RmObjectTreeSnapshot::default(),
        },
        cuda_processes: vec![],
        pinned_extents: vec![],
        custom_storage_extents: vec![],
    };

    let mut wire = img.to_bytes();
    assert_eq!(GpuSnapshotImage::from_bytes(&wire).unwrap(), img);

    // Locate `gate_armed` byte right after:
    // magic(4) + ver(2) + model_name(4+8) + vid(2) + did(2) + driver(4+9) + slice(1) + uuids_len(4)
    // + headroom(8) + tracked(8) + guest_ram(8) + spilled(8) + spill_window(1) + storage_mode(1)
    let gate_armed_offset = 4 + 2 + (4 + 8) + 2 + 2 + (4 + 9) + 1 + 4 + 8 * 4 + 1 + 1;
    assert_eq!(wire[gate_armed_offset], 1);

    wire[gate_armed_offset] = 2;
    assert!(matches!(
        GpuSnapshotImage::from_bytes(&wire),
        Err(SnapshotError::CodecError(msg)) if msg.contains("boolean")
    ));
}
