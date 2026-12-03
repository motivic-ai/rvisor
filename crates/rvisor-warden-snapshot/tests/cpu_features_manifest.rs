#![forbid(unsafe_code)]

//! Unit and wire-format compatibility tests for `SnapshotManifest::guest_cpu`,
//! `GuestCpuFeatures` encode/decode, restore compatibility checks, and arm64
//! PAC capture policy (Issue #457 Item 4).

use rvisor_blob::{IndexEnvelope, IndexKind, MemoryStore};
use rvisor_kernel_arch::{arm64, x86_64};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    ARM64_CPU_FEATURES_WIRE_LEN, GUEST_CPU_TAG_ARM64, GUEST_CPU_TAG_X86_64, GuestCpuFeatures,
    SavedClocks, SnapshotError, SnapshotManifest, SnapshotMode, SnapshotParts,
    X86_64_CPU_FEATURES_WIRE_LEN, validate_capture_pac_policy, validate_pac_capture_allowed,
    validate_restore_cpu_compat,
};

fn sample_arm64_features() -> arm64::CpuFeatures {
    arm64::CpuFeatures {
        hwcap: arm64::hwcap::FP
            | arm64::hwcap::ASIMD
            | arm64::hwcap::AES
            | arm64::hwcap::CRC32
            | arm64::hwcap::ATOMICS
            | arm64::hwcap::SHA512,
        hwcap2: arm64::hwcap2::DCPODP | arm64::hwcap2::FLAGM2 | arm64::hwcap2::BF16,
        id_aa64isar0: 0x0021_1001_1021_2120,
        id_aa64isar1: 0x0000_0001_0000_0010,
        id_aa64pfr0: 0x0001_0000_0011_0011,
        id_aa64pfr1: 0x0000_0000_0000_0001,
        id_aa64mmfr0: 0x0000_0000_0000_0002,
        id_aa64mmfr1: 0x0000_0000_0000_0001,
        dczid_el0: 4,
        ctr_el0: 0x9444_c004,
    }
}

fn sample_x86_64_features() -> x86_64::CpuFeatures {
    x86_64::CpuFeatures {
        vendor_id: *b"GenuineIntel",
        leaf1_ecx: (1 << 0) | (1 << 19) | (1 << 20) | (1 << 25) | (1 << 28),
        leaf1_edx: (1 << 0) | (1 << 24) | (1 << 25) | (1 << 26),
        leaf7_ebx: (1 << 0) | (1 << 3) | (1 << 5) | (1 << 8),
        leaf7_ecx: 1 << 1,
        leaf7_edx: 0,
        leaf7_1_eax: 1 << 4,
        ext_leaf1_ecx: 1 << 0,
        ext_leaf1_edx: (1 << 11) | (1 << 20) | (1 << 29),
        phys_addr_bits: 46,
        virt_addr_bits: 48,
        clflush_size: 8,
        _pad: 0,
        xcr0: 0x7,
        reserved: [0, 0],
    }
}

fn base_manifest(arch: HostArch, guest_cpu: Option<GuestCpuFeatures>) -> SnapshotManifest {
    SnapshotManifest {
        format_version: 3,
        schema_epoch: 1,
        min_build: 1,
        arch,
        job_id: JobId::new(1, 457),
        parts: SnapshotParts::FS_ONLY,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 9,
        parent_manifest: None,
        sandbox_epoch: 3,
        saved_clocks: SavedClocks {
            monotonic_ns: 100,
            realtime_ns: 200,
            boottime_ns: 300,
        },
        table_entries: Vec::new(),
        memory_tree_root: None,
        memory_spaces: Vec::new(),
        file_contents: Vec::new(),
        fs_roots: Vec::new(),
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: Vec::new(),
        guest_cpu,
        guestfs_state: None,
        volume_mounts: Vec::new(),
    }
}

#[test]
fn arm64_and_x86_64_cpu_features_exact_wire_size_and_round_trip() {
    assert_eq!(
        core::mem::size_of::<arm64::CpuFeatures>(),
        ARM64_CPU_FEATURES_WIRE_LEN
    );
    assert_eq!(ARM64_CPU_FEATURES_WIRE_LEN, 72);
    assert_eq!(
        core::mem::size_of::<x86_64::CpuFeatures>(),
        X86_64_CPU_FEATURES_WIRE_LEN
    );
    assert_eq!(X86_64_CPU_FEATURES_WIRE_LEN, 72);

    let arm = GuestCpuFeatures::Arm64(sample_arm64_features());
    let arm_bytes = arm.encode_bytes();
    assert_eq!(arm_bytes.len(), 1 + 72);
    assert_eq!(arm_bytes[0], GUEST_CPU_TAG_ARM64);
    assert_eq!(GuestCpuFeatures::decode_bytes(&arm_bytes).unwrap(), arm);

    let x86 = GuestCpuFeatures::X86_64(sample_x86_64_features());
    let x86_bytes = x86.encode_bytes();
    assert_eq!(x86_bytes.len(), 1 + 72);
    assert_eq!(x86_bytes[0], GUEST_CPU_TAG_X86_64);
    assert_eq!(GuestCpuFeatures::decode_bytes(&x86_bytes).unwrap(), x86);
}

#[test]
fn manifest_round_trip_with_arm64_x86_64_and_none_guest_cpu() {
    let store = MemoryStore::new();

    // Arm64 manifest with guest_cpu: Some(...)
    let arm_view = sample_arm64_features().guest_view();
    let arm_manifest = base_manifest(HostArch::Arm64, Some(GuestCpuFeatures::Arm64(arm_view)));
    let (arm_id, _) = arm_manifest.commit(&store).unwrap();
    let loaded_arm = SnapshotManifest::load(&store, &arm_id).unwrap();
    assert_eq!(loaded_arm, arm_manifest);

    // X86_64 manifest with guest_cpu: Some(...)
    let x86_manifest = base_manifest(
        HostArch::X86_64,
        Some(GuestCpuFeatures::X86_64(sample_x86_64_features())),
    );
    let (x86_id, _) = x86_manifest.commit(&store).unwrap();
    let loaded_x86 = SnapshotManifest::load(&store, &x86_id).unwrap();
    assert_eq!(loaded_x86, x86_manifest);

    // Legacy-style manifest with guest_cpu: None (no MANIFEST_FLAG_HAS_GUEST_CPU set)
    let none_manifest = base_manifest(HostArch::Arm64, None);
    let env = none_manifest.to_envelope().unwrap();
    // Header layout: magic[0..4], version[4..6], flags[6..8].
    let flags = u16::from_le_bytes([env.payload[6], env.payload[7]]);
    assert_eq!(
        flags & (1 << 2),
        0,
        "MANIFEST_FLAG_HAS_GUEST_CPU must be clear when guest_cpu is None"
    );
    let decoded_none = SnapshotManifest::from_envelope(&env).unwrap();
    assert_eq!(decoded_none, none_manifest);
    assert_eq!(decoded_none.guest_cpu, None);

    // Verify a legacy v1 manifest envelope without the guest_cpu flag or tail still decodes cleanly.
    let mut legacy_v1 = base_manifest(HostArch::Arm64, None);
    legacy_v1.format_version = 1;
    let legacy_wire = legacy_v1.encode().unwrap();
    let decoded_legacy = SnapshotManifest::decode(&legacy_wire).unwrap();
    assert_eq!(decoded_legacy, legacy_v1);
    assert_eq!(decoded_legacy.guest_cpu, None);
}

#[test]
fn manifest_rejects_mismatched_arch_and_guest_cpu() {
    let bad = base_manifest(
        HostArch::Arm64,
        Some(GuestCpuFeatures::X86_64(sample_x86_64_features())),
    );
    let err = bad.validate().unwrap_err();
    assert!(matches!(err, SnapshotError::InvalidManifest(_)));
    assert!(matches!(
        bad.to_envelope(),
        Err(SnapshotError::InvalidManifest(_))
    ));
}

#[test]
fn arm64_is_compatible_with_host_matrix() {
    let host_base = sample_arm64_features();
    let recorded_view = host_base.guest_view();
    let recorded = GuestCpuFeatures::Arm64(recorded_view);

    // Identical host -> Ok
    assert!(
        recorded
            .is_compatible_with_host(&GuestCpuFeatures::Arm64(host_base))
            .is_ok()
    );
    assert!(
        validate_restore_cpu_compat(&recorded, &GuestCpuFeatures::Arm64(recorded_view)).is_ok()
    );

    // Superset host (extra hwcap/hwcap2 bits, same DCZID_EL0 & CTR_EL0) -> Ok
    let mut superset = host_base;
    superset.hwcap |= arm64::hwcap::SHA3 | arm64::hwcap::SVE | arm64::hwcap::PACA;
    superset.hwcap2 |= arm64::hwcap2::I8MM | arm64::hwcap2::SVE2;
    assert!(
        recorded
            .is_compatible_with_host(&GuestCpuFeatures::Arm64(superset))
            .is_ok()
    );

    // Host missing a required hwcap bit -> Err(IncompatibleGuestCpu)
    let mut missing_hwcap = host_base;
    missing_hwcap.hwcap &= !arm64::hwcap::SHA512;
    let err = recorded
        .is_compatible_with_host(&GuestCpuFeatures::Arm64(missing_hwcap))
        .unwrap_err();
    match err {
        SnapshotError::IncompatibleGuestCpu(msg) => {
            assert!(msg.contains("hwcap"), "unexpected message: {msg}");
        }
        other => panic!("expected IncompatibleGuestCpu, got {other:?}"),
    }

    // Host missing a required hwcap2 bit -> Err(IncompatibleGuestCpu)
    let mut missing_hwcap2 = host_base;
    missing_hwcap2.hwcap2 &= !arm64::hwcap2::BF16;
    let err = recorded
        .is_compatible_with_host(&GuestCpuFeatures::Arm64(missing_hwcap2))
        .unwrap_err();
    match err {
        SnapshotError::IncompatibleGuestCpu(msg) => {
            assert!(msg.contains("hwcap2"), "unexpected message: {msg}");
        }
        other => panic!("expected IncompatibleGuestCpu, got {other:?}"),
    }

    // Host with different DCZID_EL0 -> Err(IncompatibleGuestCpu)
    let mut bad_dczid = host_base;
    bad_dczid.dczid_el0 = 5;
    let err = recorded
        .is_compatible_with_host(&GuestCpuFeatures::Arm64(bad_dczid))
        .unwrap_err();
    match err {
        SnapshotError::IncompatibleGuestCpu(msg) => {
            assert!(msg.contains("DCZID_EL0"), "unexpected message: {msg}");
        }
        other => panic!("expected IncompatibleGuestCpu, got {other:?}"),
    }

    // Host with different CTR_EL0 -> Err(IncompatibleGuestCpu)
    let mut bad_ctr = host_base;
    bad_ctr.ctr_el0 ^= 0x1;
    let err = recorded
        .is_compatible_with_host(&GuestCpuFeatures::Arm64(bad_ctr))
        .unwrap_err();
    match err {
        SnapshotError::IncompatibleGuestCpu(msg) => {
            assert!(msg.contains("CTR_EL0"), "unexpected message: {msg}");
        }
        other => panic!("expected IncompatibleGuestCpu, got {other:?}"),
    }
}

#[test]
fn x86_64_is_compatible_with_host_matrix() {
    let base = sample_x86_64_features();
    let recorded = GuestCpuFeatures::X86_64(base);

    // Identical host -> Ok
    assert!(
        recorded
            .is_compatible_with_host(&GuestCpuFeatures::X86_64(base))
            .is_ok()
    );

    // Superset host -> Ok
    let mut superset = base;
    superset.leaf7_ebx |= 1 << 16; // AVX-512F
    superset.xcr0 |= 0xe0;
    superset.virt_addr_bits = 57;
    assert!(
        recorded
            .is_compatible_with_host(&GuestCpuFeatures::X86_64(superset))
            .is_ok()
    );

    // Host missing required leaf7_ebx bit -> Err(IncompatibleGuestCpu)
    let mut missing = base;
    missing.leaf7_ebx &= !(1 << 5); // drop AVX2
    let err = recorded
        .is_compatible_with_host(&GuestCpuFeatures::X86_64(missing))
        .unwrap_err();
    match err {
        SnapshotError::IncompatibleGuestCpu(msg) => {
            assert!(msg.contains("leaf7_ebx"), "unexpected message: {msg}");
        }
        other => panic!("expected IncompatibleGuestCpu, got {other:?}"),
    }

    // Host with different clflush_size -> Err(IncompatibleGuestCpu)
    let mut bad_clflush = base;
    bad_clflush.clflush_size = 16;
    let err = recorded
        .is_compatible_with_host(&GuestCpuFeatures::X86_64(bad_clflush))
        .unwrap_err();
    match err {
        SnapshotError::IncompatibleGuestCpu(msg) => {
            assert!(msg.contains("clflush_size"), "unexpected message: {msg}");
        }
        other => panic!("expected IncompatibleGuestCpu, got {other:?}"),
    }
}

#[test]
fn cross_arch_restore_is_rejected_both_ways() {
    let arm = GuestCpuFeatures::Arm64(sample_arm64_features().guest_view());
    let x86 = GuestCpuFeatures::X86_64(sample_x86_64_features());

    assert!(matches!(
        arm.is_compatible_with_host(&x86),
        Err(SnapshotError::IncompatibleGuestCpu(_))
    ));
    assert!(matches!(
        x86.is_compatible_with_host(&arm),
        Err(SnapshotError::IncompatibleGuestCpu(_))
    ));
}

#[test]
fn pac_capture_policy_refuses_arm64_when_keys_not_disabled() {
    assert!(matches!(
        validate_pac_capture_allowed(false),
        Err(SnapshotError::PacKeysNotDisabled)
    ));
    assert!(validate_pac_capture_allowed(true).is_ok());

    assert!(matches!(
        validate_capture_pac_policy(HostArch::Arm64, false),
        Err(SnapshotError::PacKeysNotDisabled)
    ));
    assert!(validate_capture_pac_policy(HostArch::Arm64, true).is_ok());
    assert!(validate_capture_pac_policy(HostArch::X86_64, false).is_ok());
}

#[test]
fn corrupt_and_truncated_guest_cpu_wire_payloads_are_rejected() {
    // Empty buffer
    assert!(matches!(
        GuestCpuFeatures::decode_bytes(&[]),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Unknown arch tag
    let mut bad_tag = vec![99u8; 1 + ARM64_CPU_FEATURES_WIRE_LEN];
    assert!(matches!(
        GuestCpuFeatures::decode_bytes(&bad_tag),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Truncated arm64 payload
    bad_tag[0] = GUEST_CPU_TAG_ARM64;
    assert!(matches!(
        GuestCpuFeatures::decode_bytes(&bad_tag[..1 + 71]),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Trailing byte on arm64 payload
    let mut trailing = GuestCpuFeatures::Arm64(sample_arm64_features()).encode_bytes();
    trailing.push(0xAA);
    assert!(matches!(
        GuestCpuFeatures::decode_bytes(&trailing),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Truncated x86_64 payload
    let x86_wire = GuestCpuFeatures::X86_64(sample_x86_64_features()).encode_bytes();
    assert!(matches!(
        GuestCpuFeatures::decode_bytes(&x86_wire[..1 + 40]),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Corrupt guest_cpu inside an encoded SnapshotManifest envelope
    let m = base_manifest(
        HostArch::Arm64,
        Some(GuestCpuFeatures::Arm64(
            sample_arm64_features().guest_view(),
        )),
    );
    let mut env = m.to_envelope().unwrap();
    // Truncate the last 5 bytes of the payload (inside the guest_cpu section).
    let truncated_len = env.payload.len() - 5;
    env.payload.truncate(truncated_len);
    let corrupt_env = IndexEnvelope::new(IndexKind::Manifest, env.refs, env.payload);
    assert!(matches!(
        SnapshotManifest::from_envelope(&corrupt_env),
        Err(SnapshotError::InvalidManifest(_))
    ));
}

#[test]
fn captured_task_fp_ext_manifest_roundtrip_and_restore_compat() {
    use rvisor_kernel_arch::FpStateLayout;
    use rvisor_kernel_task::{
        FpExtState, ProcessSnapshotState, RestartRecord, TaskFpState, TaskGeneralRegs,
        TaskPrivateState,
    };
    use rvisor_warden_snapshot::{CapturedTaskState, validate_fp_ext_compat};

    let make_tail = |len: usize, xstate_bv: u64, seed: u8| -> Vec<u8> {
        let mut tail = vec![0u8; len];
        tail[0..8].copy_from_slice(&xstate_bv.to_le_bytes());
        for (i, b) in tail[64..].iter_mut().enumerate() {
            *b = seed.wrapping_add((i as u8).wrapping_mul(17));
        }
        tail
    };

    let avx_ext = FpExtState {
        feature_mask: 0x7,
        tail: make_tail(320, 0x7, 0x11),
    };
    let avx512_ext = FpExtState {
        feature_mask: 0xe7,
        tail: make_tail(2176, 0xe7, 0x55),
    };

    let make_task = |tid: u32, fp_ext: Option<FpExtState>| CapturedTaskState {
        tid,
        tgid: tid,
        address_space_object_id: 1,
        general_regs: TaskGeneralRegs::default(),
        fp_state: TaskFpState::default(),
        fp_ext,
        restart_record: RestartRecord::default(),
        private_state: TaskPrivateState::initial(),
        process: ProcessSnapshotState::default(),
    };

    // Round-trip manifest with both AVX (832B) and AVX-512 (2688B) tasks plus a None task.
    let mut m = base_manifest(HostArch::X86_64, None);
    m.live_tasks = vec![
        make_task(1, Some(avx_ext.clone())),
        make_task(2, Some(avx512_ext.clone())),
        make_task(3, None),
    ];
    let env = m.to_envelope().expect("encode manifest with fp_ext");
    let decoded = SnapshotManifest::from_envelope(&env).expect("decode manifest with fp_ext");
    assert_eq!(decoded, m);

    // Restore compatibility checks against destination FpStateLayout:
    let fxsave_dst = FpStateLayout {
        size: 512,
        align: 16,
        feature_mask: 0x3,
    };
    let avx_dst = FpStateLayout {
        size: 832,
        align: 64,
        feature_mask: 0x7,
    };
    let avx512_dst = FpStateLayout {
        size: 2688,
        align: 64,
        feature_mask: 0xe7,
    };

    // Same or superset destination succeeds.
    assert!(validate_fp_ext_compat(&avx_ext, avx_dst).is_ok());
    assert!(validate_fp_ext_compat(&avx_ext, avx512_dst).is_ok());
    assert!(validate_fp_ext_compat(&avx512_ext, avx512_dst).is_ok());

    // AVX-512 snapshot refused on AVX-only destination (missing bits 0xe0).
    let err = validate_fp_ext_compat(&avx512_ext, avx_dst).unwrap_err();
    assert!(
        matches!(err, SnapshotError::IncompatibleGuestCpu(_)),
        "expected IncompatibleGuestCpu, got {err:?}"
    );

    // AVX snapshot refused on FXSAVE-only destination.
    let err = validate_fp_ext_compat(&avx_ext, fxsave_dst).unwrap_err();
    assert!(
        matches!(err, SnapshotError::IncompatibleGuestCpu(_)),
        "expected IncompatibleGuestCpu, got {err:?}"
    );

    // Oversized tail (512 + tail.len() > dst.size) refused even if feature_mask matches.
    let too_small_dst = FpStateLayout {
        size: 800,
        align: 64,
        feature_mask: 0x7,
    };
    let err = validate_fp_ext_compat(&avx_ext, too_small_dst).unwrap_err();
    assert!(
        matches!(err, SnapshotError::IncompatibleGuestCpu(_)),
        "expected IncompatibleGuestCpu, got {err:?}"
    );

    // XSTATE_BV mismatch (feature_mask matches destination, but XSTATE_BV sets AVX-512 bits).
    let xstate_bv_mismatch = FpExtState {
        feature_mask: 0x7,
        tail: make_tail(320, 0xe7, 0x22),
    };
    let err = validate_fp_ext_compat(&xstate_bv_mismatch, avx_dst).unwrap_err();
    assert!(
        matches!(err, SnapshotError::IncompatibleGuestCpu(_)),
        "expected IncompatibleGuestCpu for XSTATE_BV mismatch, got {err:?}"
    );

    // Zero feature_mask with non-empty tail must be rejected in both compat and manifest validation.
    let zero_mask = FpExtState {
        feature_mask: 0,
        tail: make_tail(320, 0x7, 0x33),
    };
    assert!(matches!(
        validate_fp_ext_compat(&zero_mask, avx_dst),
        Err(SnapshotError::InvalidManifest(_))
    ));
    let mut bad_zero_mask = base_manifest(HostArch::X86_64, None);
    bad_zero_mask.live_tasks = vec![make_task(1, Some(zero_mask))];
    assert!(matches!(
        bad_zero_mask.validate(),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Truncated XSAVE header (< 64 bytes: 0, 7, and 63 bytes) must be rejected.
    for short_len in [0usize, 7, 63] {
        let short_ext = FpExtState {
            feature_mask: 0x7,
            tail: vec![0x7u8; short_len],
        };
        assert!(
            matches!(
                validate_fp_ext_compat(&short_ext, avx_dst),
                Err(SnapshotError::InvalidManifest(_))
            ),
            "expected InvalidManifest for short tail len={short_len}"
        );
        let mut bad_short = base_manifest(HostArch::X86_64, None);
        bad_short.live_tasks = vec![make_task(1, Some(short_ext))];
        assert!(
            matches!(bad_short.validate(), Err(SnapshotError::InvalidManifest(_))),
            "expected manifest validate error for short tail len={short_len}"
        );
    }

    // Truncated manifest fp_ext payload must fail decode cleanly.
    let trunc_payload = env.payload[..env.payload.len() - 16].to_vec();
    let trunc_env = IndexEnvelope::new(IndexKind::Manifest, env.refs.clone(), trunc_payload);
    assert!(matches!(
        SnapshotManifest::from_envelope(&trunc_env),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // MANIFEST_FLAG_HAS_FP_EXT (1 << 4) without MANIFEST_FLAG_HAS_LIVE_TASKS (1 << 1) refused.
    let no_tasks_env = base_manifest(HostArch::X86_64, None).to_envelope().unwrap();
    let mut bad_flags_payload = no_tasks_env.payload.clone();
    // Header layout: magic(4) + format_version(2) + flags(2)
    let orig_flags = u16::from_le_bytes([bad_flags_payload[6], bad_flags_payload[7]]);
    let forged_flags = (orig_flags & !(1u16 << 1)) | (1u16 << 4);
    bad_flags_payload[6..8].copy_from_slice(&forged_flags.to_le_bytes());
    let bad_flags_env =
        IndexEnvelope::new(IndexKind::Manifest, no_tasks_env.refs, bad_flags_payload);
    assert!(matches!(
        SnapshotManifest::from_envelope(&bad_flags_env),
        Err(SnapshotError::InvalidManifest(_))
    ));
}
