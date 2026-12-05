use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, MemoryStore, hash_data};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{ExtentRun, RegionId};
use rvisor_protocol::RuntimeExecResult;
use rvisor_warden_gpu::driver_layer::CHECKPOINT_HELPER_BIN;
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::object_tree::RmObjectTreeSnapshot;
use rvisor_warden_gpu::snapshot::{
    CheckpointStorageMode, DeviceRemapping, GpuExtentRef, GpuHardwareSpec, GpuSnapshotImage,
    GpuSnapshotState,
};
use rvisor_warden_snapshot::SnapshotError;

use crate::exec::ECANCELED;

use super::codec::{
    GPU_COUNT_SHIFT, GPU_EXTENT_TREE_HEADER_LEN, decode_gpu_extent_tree_envelope,
    encode_gpu_extent_tree_envelope,
};
use super::helper::MAX_HELPER_STDOUT_BYTES;
use super::{
    DecodedGpuConfigFlags, GPU_CONFIG_FLAG_CUSTOM_STORAGE, GPU_CONFIG_FLAG_HAS_EXTENT_TREE,
    GPU_CONFIG_FLAG_HAS_MIG_SLICE, build_helper_gpu_snapshot_image, build_resume_argv,
    classify_helper_result, decode_gpu_config_flags, load_gpu_extent_tree, pack_gpu_config_flags,
    sanitize_helper_stdout,
};

fn sample_image(
    storage_mode: CheckpointStorageMode,
    slice_profile: Option<&str>,
    gpu_count: usize,
    extents: Vec<GpuExtentRef>,
) -> GpuSnapshotImage {
    let gpu_uuids = (0..gpu_count)
        .map(|i| GpuUuid([(i as u8).wrapping_add(1); 16]))
        .collect();
    GpuSnapshotImage {
        hardware: GpuHardwareSpec {
            model_name: "NVIDIA H100 80GB HBM3".into(),
            pci_vendor_id: 0x10DE,
            pci_device_id: 0x2330,
            driver_version: "580.65.06".into(),
            slice_profile: slice_profile.map(str::to_string),
            gpu_uuids,
        },
        state: GpuSnapshotState {
            headroom_bytes: 0,
            tracked_vram_bytes: 4096,
            guest_ram_checkpoint_bytes: 0,
            spilled_bytes: 0,
            spill_window_bytes: None,
            storage_mode,
            gate_armed: true,
            parked_tasks: Vec::new(),
            object_tree: RmObjectTreeSnapshot::default(),
        },
        cuda_processes: Vec::new(),
        pinned_extents: Vec::new(),
        custom_storage_extents: extents,
    }
}

#[test]
fn config_flags_round_trip_and_bit_layout() {
    let blob_id = hash_data(b"extent-chunk");
    let ext = GpuExtentRef {
        blob_id,
        extent: ExtentRun {
            region: RegionId(1),
            offset: 0,
            len: 12,
        },
        gpu_uuid: GpuUuid([0xAA; 16]),
        tgid: 100,
        byte_len: 12,
    };

    let img_custom = sample_image(
        CheckpointStorageMode::CustomStorage,
        Some("1g.10gb"),
        2,
        vec![ext],
    );
    let flags = pack_gpu_config_flags(&img_custom).unwrap();
    assert_ne!(flags & GPU_CONFIG_FLAG_CUSTOM_STORAGE, 0);
    assert_ne!(flags & GPU_CONFIG_FLAG_HAS_EXTENT_TREE, 0);
    assert_ne!(flags & GPU_CONFIG_FLAG_HAS_MIG_SLICE, 0);

    let decoded = decode_gpu_config_flags(flags).unwrap();
    assert_eq!(
        decoded,
        DecodedGpuConfigFlags {
            custom_storage: true,
            has_extent_tree: true,
            has_mig_slice: true,
            pci_vendor_id: 0x10DE,
            pci_device_id: 0x2330,
            gpu_count: 2,
        }
    );

    let img_ram = sample_image(CheckpointStorageMode::GuestRam, None, 1, Vec::new());
    let flags_ram = pack_gpu_config_flags(&img_ram).unwrap();
    let decoded_ram = decode_gpu_config_flags(flags_ram).unwrap();
    assert_eq!(
        decoded_ram,
        DecodedGpuConfigFlags {
            custom_storage: false,
            has_extent_tree: false,
            has_mig_slice: false,
            pci_vendor_id: 0x10DE,
            pci_device_id: 0x2330,
            gpu_count: 1,
        }
    );
}

#[test]
fn config_flags_rejects_zero_gpus_and_reserved_bits() {
    let zero_gpu = sample_image(CheckpointStorageMode::GuestRam, None, 0, Vec::new());
    assert!(matches!(
        pack_gpu_config_flags(&zero_gpu),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Valid base flags with 1 GPU.
    let valid = pack_gpu_config_flags(&sample_image(
        CheckpointStorageMode::GuestRam,
        None,
        1,
        Vec::new(),
    ))
    .unwrap();

    // Any reserved bit in 3..16 must be rejected.
    for bit in 3..16 {
        let bad = valid | (1u64 << bit);
        assert!(
            matches!(
                decode_gpu_config_flags(bad),
                Err(SnapshotError::InvalidManifest(_))
            ),
            "expected reserved bit {bit} to be rejected"
        );
    }

    // Zero gpu_count must be rejected.
    let zero_count = valid & !(0xFFFFu64 << GPU_COUNT_SHIFT);
    assert!(matches!(
        decode_gpu_config_flags(zero_count),
        Err(SnapshotError::InvalidManifest(_))
    ));
}

#[test]
fn extent_tree_codec_round_trip_and_negative_cases() {
    let store = MemoryStore::new();
    let (b1, _) = store.put_data(b"chunk-one").unwrap();
    let (b2, _) = store.put_data(b"chunk-two").unwrap();
    let extents = vec![
        GpuExtentRef {
            blob_id: b1,
            extent: ExtentRun {
                region: RegionId(1),
                offset: 0,
                len: 9,
            },
            gpu_uuid: GpuUuid([0x11; 16]),
            tgid: 100,
            byte_len: 9,
        },
        GpuExtentRef {
            blob_id: b2,
            extent: ExtentRun {
                region: RegionId(2),
                offset: 0,
                len: 9,
            },
            gpu_uuid: GpuUuid([0x11; 16]),
            tgid: 100,
            byte_len: 9,
        },
        // Duplicate blob reference should deduplicate in envelope.refs.
        GpuExtentRef {
            blob_id: b1,
            extent: ExtentRun {
                region: RegionId(3),
                offset: 0,
                len: 9,
            },
            gpu_uuid: GpuUuid([0x11; 16]),
            tgid: 101,
            byte_len: 9,
        },
    ];

    let env = encode_gpu_extent_tree_envelope(&extents, &store).unwrap();
    assert_eq!(env.kind, IndexKind::ExtentTreeNode);
    assert_eq!(env.refs, vec![b1, b2]);
    let (root_id, _) = store.put_index(&env).unwrap();
    let loaded = load_gpu_extent_tree(&store, &root_id).unwrap();
    assert_eq!(loaded, vec![b1, b2]);

    // Missing extent blob in store fails closed before committing.
    let missing_ext = GpuExtentRef {
        blob_id: hash_data(b"never-stored"),
        extent: ExtentRun {
            region: RegionId(9),
            offset: 0,
            len: 12,
        },
        gpu_uuid: GpuUuid([0x22; 16]),
        tgid: 100,
        byte_len: 12,
    };
    assert!(matches!(
        encode_gpu_extent_tree_envelope(&[missing_ext], &store),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Bad IndexKind.
    let wrong_kind = IndexEnvelope::new(IndexKind::Manifest, env.refs.clone(), env.payload.clone());
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&wrong_kind),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Bad magic.
    let mut bad_magic = env.clone();
    bad_magic.payload[0] = b'X';
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&bad_magic),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Bad version.
    let mut bad_ver = env.clone();
    bad_ver.payload[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&bad_ver),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Non-zero reserved field.
    let mut bad_reserved = env.clone();
    bad_reserved.payload[6..8].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&bad_reserved),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Truncated header.
    let mut trunc_hdr = env.clone();
    trunc_hdr.payload.truncate(8);
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&trunc_hdr),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Truncated body.
    let mut trunc_body = env.clone();
    trunc_body.payload.pop();
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&trunc_body),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Trailing bytes.
    let mut trailing = env.clone();
    trailing.payload.push(0xFF);
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&trailing),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Out-of-bounds ref_index.
    let mut oob_ref = env.clone();
    oob_ref.payload[GPU_EXTENT_TREE_HEADER_LEN..GPU_EXTENT_TREE_HEADER_LEN + 4]
        .copy_from_slice(&99u32.to_le_bytes());
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&oob_ref),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Unreferenced extra BlobId in env.refs must be rejected (no extra GC pins).
    let (b_extra, _) = store.put_data(b"extra-unreferenced").unwrap();
    let mut extra_ref = env.clone();
    extra_ref.refs.push(b_extra);
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&extra_ref),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Duplicate BlobId in env.refs must be rejected.
    let mut dup_ref = env.clone();
    dup_ref.refs.push(b1);
    assert!(matches!(
        decode_gpu_extent_tree_envelope(&dup_ref),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // Pack-time size mismatch against store blob size or extent.len fails closed.
    let mut wrong_size = extents[0];
    wrong_size.byte_len = 5;
    wrong_size.extent.len = 5;
    assert!(matches!(
        encode_gpu_extent_tree_envelope(&[wrong_size], &store),
        Err(SnapshotError::InvalidExtentTree(_))
    ));
    let mut mismatch_extent_len = extents[0];
    mismatch_extent_len.extent.len = 4;
    assert!(matches!(
        encode_gpu_extent_tree_envelope(&[mismatch_extent_len], &store),
        Err(SnapshotError::InvalidExtentTree(_))
    ));
}

#[test]
fn helper_stdout_is_bounded_single_line_and_sanitised() {
    let raw = b"  \x1b[31mrefused:\tmanaged\x00memory\nsecond line ignored\n";
    assert_eq!(sanitize_helper_stdout(raw), "[31mrefused: managedmemory");

    let leading_blank = b"\n  \r\n\tfirst real line\nsecond line\n";
    assert_eq!(sanitize_helper_stdout(leading_blank), "first real line");

    let long = vec![b'a'; 400];
    let out = sanitize_helper_stdout(&long);
    assert!(out.len() <= MAX_HELPER_STDOUT_BYTES);
    assert!(out.ends_with("..."));
}

#[test]
fn classify_helper_result_distinguishes_exit_codes_and_missing_helper() {
    assert!(
        classify_helper_result(
            "quiesce",
            &RuntimeExecResult::Exited {
                exit_code: 0,
                stdout: b"ok pids=1\n".to_vec(),
                stderr: Vec::new(),
            },
        )
        .is_ok()
    );

    let err1 = classify_helper_result(
        "quiesce",
        &RuntimeExecResult::Exited {
            exit_code: 1,
            stdout: b"failed: undo failed\n".to_vec(),
            stderr: Vec::new(),
        },
    )
    .unwrap_err();
    assert!(err1.needs_rollback);
    assert!(err1.message.contains("exit 1"), "{}", err1.message);

    let err2 = classify_helper_result(
        "quiesce",
        &RuntimeExecResult::Exited {
            exit_code: 2,
            stdout: b"usage: bad arg\n".to_vec(),
            stderr: Vec::new(),
        },
    )
    .unwrap_err();
    assert!(!err2.needs_rollback);
    assert!(err2.message.contains("exit 2"), "{}", err2.message);

    let err4 = classify_helper_result(
        "quiesce",
        &RuntimeExecResult::Exited {
            exit_code: 4,
            stdout: b"not_supported: pid 2 managed memory\n".to_vec(),
            stderr: Vec::new(),
        },
    )
    .unwrap_err();
    assert!(!err4.needs_rollback);
    assert!(err4.message.contains("quiesce"), "{}", err4.message);
    assert!(
        err4.message.contains("not checkpointable"),
        "{}",
        err4.message
    );
    assert!(err4.message.contains("exit 4"), "{}", err4.message);
    assert!(err4.message.contains("managed memory"), "{}", err4.message);

    let err3 = classify_helper_result(
        "quiesce",
        &RuntimeExecResult::Exited {
            exit_code: 3,
            stdout: b"timeout: lock\n".to_vec(),
            stderr: Vec::new(),
        },
    )
    .unwrap_err();
    assert!(!err3.needs_rollback);
    assert!(err3.message.contains("lock timeout"), "{}", err3.message);
    assert!(err3.message.contains("exit 3"), "{}", err3.message);
    assert!(err3.message.contains("timeout: lock"), "{}", err3.message);

    let err_sig = classify_helper_result(
        "quiesce",
        &RuntimeExecResult::Exited {
            exit_code: 137,
            stdout: Vec::new(),
            stderr: Vec::new(),
        },
    )
    .unwrap_err();
    assert!(err_sig.needs_rollback);
    assert!(err_sig.message.contains("exit 137"), "{}", err_sig.message);

    let err_missing = classify_helper_result(
        "resume",
        &RuntimeExecResult::Failed {
            code: -Errno::ENOENT.raw(),
            message: "sandbox exec: No such file or directory".into(),
        },
    )
    .unwrap_err();
    assert!(!err_missing.needs_rollback);
    assert!(
        err_missing.message.contains("resume"),
        "{}",
        err_missing.message
    );
    assert!(
        err_missing.message.contains("missing"),
        "{}",
        err_missing.message
    );
    assert!(
        err_missing.message.contains(CHECKPOINT_HELPER_BIN),
        "{}",
        err_missing.message
    );

    let cancelled = classify_helper_result(
        "resume",
        &RuntimeExecResult::Failed {
            code: -ECANCELED.raw(),
            message: "test".into(),
        },
    )
    .unwrap_err();
    assert_eq!(cancelled.message, "GPU resume cancelled (test)");
    assert!(cancelled.needs_rollback);

    let err_timeout = classify_helper_result(
        "quiesce",
        &RuntimeExecResult::Failed {
            code: -Errno::ETIMEDOUT.raw(),
            message: "sandbox exec: Connection timed out".into(),
        },
    )
    .unwrap_err();
    assert!(err_timeout.needs_rollback);
    assert!(
        err_timeout.message.contains("timed out"),
        "{}",
        err_timeout.message
    );

    let err_e2big = classify_helper_result(
        "quiesce",
        &RuntimeExecResult::Failed {
            code: -Errno::E2BIG.raw(),
            message: "sandbox exec: Argument list too long".into(),
        },
    )
    .unwrap_err();
    assert!(err_e2big.needs_rollback);
}

#[test]
fn build_helper_gpu_snapshot_image_refuses_unknown_pci_id() {
    let mut flags = rvisor_warden_gpu::sandbox::GpuFlags::default();
    flags
        .set("--gpu-broker", "/tmp/unused.sock".into())
        .unwrap();
    flags.set("--nvidia-driver", "580.196.11".into()).unwrap();
    flags
        .set(
            "--nvidia-gpu",
            "minor=0,id=0x100,uuid=GPU-01020304-0506-0708-090a-0b0c0d0e0f10,pci=0000:01:00.0"
                .into(),
        )
        .unwrap();
    let gpus = flags.resolve().unwrap().unwrap();
    let err = build_helper_gpu_snapshot_image(&gpus)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown"), "unexpected error: {err}");
}

#[test]
fn build_resume_argv_emits_map_only_for_changed_uuids() {
    let u1 = GpuUuid([0x11; 16]);
    let u2 = GpuUuid([0x22; 16]);
    let u3 = GpuUuid([0x33; 16]);
    let mut remap = DeviceRemapping::default();
    remap.uuid_map.insert(u1, u1);
    remap.uuid_map.insert(u2, u3);
    let argv = build_resume_argv(Some(&remap));
    assert_eq!(
        argv,
        vec![
            "rvisor-gpu-checkpoint".to_owned(),
            "resume".to_owned(),
            "--map".to_owned(),
            format!("{u2}={u3}"),
        ]
    );
    assert_eq!(
        build_resume_argv(None),
        vec!["rvisor-gpu-checkpoint".to_owned(), "resume".to_owned()]
    );
}
