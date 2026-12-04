use super::*;
use rvisor_kernel_arch::{arm64, x86_64};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{SavedClocks, SnapshotMode, SnapshotParts};

fn test_manifest(arch: HostArch, guest_cpu: Option<GuestCpuFeatures>) -> SnapshotManifest {
    SnapshotManifest {
        format_version: 3,
        schema_epoch: 1,
        min_build: 1,
        arch,
        job_id: JobId::new(1, 42),
        parts: SnapshotParts::FS_ONLY,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 1,
        parent_manifest: None,
        sandbox_epoch: 1,
        saved_clocks: SavedClocks::default(),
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
fn restore_manifest_without_guest_cpu_returns_ok_none() {
    let m = test_manifest(HostArch::Arm64, None);
    assert_eq!(check_host_can_restore_manifest(&m).unwrap(), None);
}

#[test]
fn restore_manifest_preserves_recorded_guest_cpu_over_superset_host() {
    let recorded = GuestCpuFeatures::Arm64(arm64::CpuFeatures {
        hwcap: arm64::hwcap::FP | arm64::hwcap::ASIMD,
        hwcap2: 0,
        dczid_el0: 4,
        ctr_el0: 0x8444_c004,
        ..arm64::CpuFeatures::default()
    });
    let superset_host = GuestCpuFeatures::Arm64(arm64::CpuFeatures {
        hwcap: arm64::hwcap::FP | arm64::hwcap::ASIMD | arm64::hwcap::SHA512,
        hwcap2: arm64::hwcap2::BF16,
        dczid_el0: 4,
        ctr_el0: 0x8444_c004,
        ..arm64::CpuFeatures::default()
    });

    let m = test_manifest(HostArch::Arm64, Some(recorded));
    let kept = check_restore_manifest_against_host(&m, &superset_host).unwrap();
    // Restored sandbox MUST keep the original recorded bits, not the new host's superset!
    assert_eq!(kept, Some(recorded));
}

#[test]
fn restore_manifest_rejects_incompatible_host() {
    let recorded = GuestCpuFeatures::Arm64(arm64::CpuFeatures {
        hwcap: arm64::hwcap::FP | arm64::hwcap::ASIMD | arm64::hwcap::ATOMICS,
        dczid_el0: 4,
        ctr_el0: 0x8444_c004,
        ..arm64::CpuFeatures::default()
    });
    let weaker_host = GuestCpuFeatures::Arm64(arm64::CpuFeatures {
        hwcap: arm64::hwcap::FP | arm64::hwcap::ASIMD,
        dczid_el0: 4,
        ctr_el0: 0x8444_c004,
        ..arm64::CpuFeatures::default()
    });

    let m = test_manifest(HostArch::Arm64, Some(recorded));
    let err = check_restore_manifest_against_host(&m, &weaker_host).unwrap_err();
    assert!(matches!(err, SnapshotError::IncompatibleGuestCpu(_)));

    // Cross-arch mismatch via explicit host helper works on every target.
    let x86_host = GuestCpuFeatures::X86_64(x86_64::CpuFeatures {
        vendor_id: *b"GenuineIntel",
        leaf1_edx: 1 << 26,
        ..x86_64::CpuFeatures::default()
    });
    let err = check_restore_manifest_against_host(&m, &x86_host).unwrap_err();
    assert!(matches!(err, SnapshotError::IncompatibleGuestCpu(_)));
}

#[test]
fn restore_manifest_rejects_cross_arch_on_current_host() {
    #[cfg(target_arch = "x86_64")]
    {
        let arm_cpu = GuestCpuFeatures::Arm64(arm64::CpuFeatures {
            hwcap: arm64::hwcap::FP | arm64::hwcap::ASIMD,
            ..arm64::CpuFeatures::default()
        });
        let m = test_manifest(HostArch::Arm64, Some(arm_cpu));
        let err = check_host_can_restore_manifest(&m).unwrap_err();
        assert!(matches!(err, SnapshotError::IncompatibleGuestCpu(_)));
    }

    #[cfg(target_arch = "aarch64")]
    {
        let x86_cpu = GuestCpuFeatures::X86_64(x86_64::CpuFeatures {
            leaf1_edx: 1 << 26,
            ..x86_64::CpuFeatures::default()
        });
        let m = test_manifest(HostArch::X86_64, Some(x86_cpu));
        let err = check_host_can_restore_manifest(&m).unwrap_err();
        assert!(matches!(err, SnapshotError::IncompatibleGuestCpu(_)));
    }
}

#[test]
fn host_capture_and_restore_self_consistency() {
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        let captured = capture_host_guest_cpu().expect("linux aarch64 captures guest_cpu");
        let m = test_manifest(HostArch::Arm64, Some(captured));
        let restored = check_host_can_restore_manifest(&m).unwrap();
        assert_eq!(restored, Some(captured));
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let captured = capture_host_guest_cpu().expect("linux x86_64 captures guest_cpu");
        assert!(matches!(captured, GuestCpuFeatures::X86_64(_)));
        assert!(check_host_can_capture_snapshot().is_ok());

        let m = test_manifest(HostArch::X86_64, Some(captured));
        let restored = check_host_can_restore_manifest(&m).unwrap();
        assert_eq!(restored, Some(captured));

        // Subset of the current host's guest view is accepted and preserved verbatim.
        let GuestCpuFeatures::X86_64(mut subset) = captured else {
            unreachable!();
        };
        subset.leaf7_ebx = 0;
        subset.leaf7_ecx = 0;
        subset.leaf7_edx = 0;
        subset.leaf7_1_eax = 0;
        let subset_cpu = GuestCpuFeatures::X86_64(subset);
        let m_subset = test_manifest(HostArch::X86_64, Some(subset_cpu));
        assert_eq!(
            check_host_can_restore_manifest(&m_subset).unwrap(),
            Some(subset_cpu)
        );
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn x86_64_restore_manifest_rejects_incompatible_features() {
    let host_raw = rvisor_kernel_platform::host_cpu_features();

    // Synthetic x86_64 feature bit not present on this host (guaranteed via `!host_raw`
    // or reserved bit if every leaf7_ebx bit were somehow set).
    let mut missing_feat = host_raw.guest_view();
    if !host_raw.leaf7_ebx != 0 {
        let missing_bit = 1u32 << (!host_raw.leaf7_ebx).trailing_zeros();
        missing_feat.leaf7_ebx |= missing_bit;
    } else {
        missing_feat.reserved[0] |= 1;
    }
    let m_feat = test_manifest(
        HostArch::X86_64,
        Some(GuestCpuFeatures::X86_64(missing_feat)),
    );
    let err = check_host_can_restore_manifest(&m_feat).unwrap_err();
    assert!(
        matches!(err, SnapshotError::IncompatibleGuestCpu(_)),
        "expected IncompatibleGuestCpu for missing feature bit, got {err:?}"
    );

    // Mismatched clflush_size must also be rejected.
    let mut bad_clflush = host_raw.guest_view();
    bad_clflush.clflush_size = if host_raw.clflush_size == 8 { 16 } else { 8 };
    let m_clflush = test_manifest(
        HostArch::X86_64,
        Some(GuestCpuFeatures::X86_64(bad_clflush)),
    );
    let err = check_host_can_restore_manifest(&m_clflush).unwrap_err();
    assert!(
        matches!(err, SnapshotError::IncompatibleGuestCpu(_)),
        "expected IncompatibleGuestCpu for clflush_size mismatch, got {err:?}"
    );
}
