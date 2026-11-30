#![forbid(unsafe_code)]

//! Host-side CPU feature capture, restore compatibility validation, and arm64 PAC
//! capture policy helpers for `rvisor-warden` (Issue #457 Item 4).

use rvisor_warden_snapshot::{GuestCpuFeatures, SnapshotError, SnapshotManifest};

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
use rvisor_warden_snapshot::validate_pac_capture_allowed;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
use rvisor_warden_snapshot::validate_restore_cpu_compat;

/// Capture the guest-visible CPU feature descriptor for the current host.
///
/// - On Linux arm64 (`aarch64`), returns `Some(GuestCpuFeatures::Arm64(host.guest_view()))`
///   from [`rvisor_kernel_platform::host_cpu_features`].
/// - On Linux x86-64 (`x86_64`), returns `Some(GuestCpuFeatures::X86_64(host.guest_view()))`
///   from [`rvisor_kernel_platform::host_cpu_features`].
/// - On non-Linux hosts, returns `None`.
pub fn host_guest_cpu_features() -> Option<GuestCpuFeatures> {
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Some(GuestCpuFeatures::Arm64(
            rvisor_kernel_platform::host_cpu_features().guest_view(),
        ))
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some(GuestCpuFeatures::X86_64(
            rvisor_kernel_platform::host_cpu_features().guest_view(),
        ))
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    {
        None
    }
}

/// Alias for [`host_guest_cpu_features`] used at snapshot capture time.
#[inline]
pub fn capture_host_guest_cpu() -> Option<GuestCpuFeatures> {
    host_guest_cpu_features()
}

/// Verify that the current host is permitted to capture a snapshot.
///
/// On Linux arm64 (`aarch64`), consults [`rvisor_kernel_platform::guest_pac_keys_disabled`]
/// and returns [`SnapshotError::PacKeysNotDisabled`] when `false`.
/// On all other targets, returns `Ok(())`.
pub fn check_host_can_capture_snapshot() -> Result<(), SnapshotError> {
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        validate_pac_capture_allowed(rvisor_kernel_platform::guest_pac_keys_disabled())
    }
    #[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
    {
        Ok(())
    }
}

/// Validate that the current host can safely restore `manifest` according to its
/// recorded [`SnapshotManifest::guest_cpu`] descriptor.
///
/// - Returns `Ok(None)` when `manifest.guest_cpu` is `None` (legacy manifests or
///   captures without recorded CPU features).
/// - Returns `Ok(Some(recorded))` when the current host satisfies
///   `host_cpu_features().is_superset_of(&recorded)`, returning the recorded
///   descriptor so the restored sandbox keeps presenting and re-recording the
///   original boot-time bits rather than recomputing them from the new host.
/// - Returns [`SnapshotError::IncompatibleGuestCpu`] on cross-architecture restore
///   or when the host lacks required feature bits or matching cache-line geometry.
pub fn check_host_can_restore_manifest(
    manifest: &SnapshotManifest,
) -> Result<Option<GuestCpuFeatures>, SnapshotError> {
    let Some(recorded) = manifest.guest_cpu else {
        return Ok(None);
    };

    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        let host = GuestCpuFeatures::Arm64(rvisor_kernel_platform::host_cpu_features());
        validate_restore_cpu_compat(&recorded, &host)?;
        Ok(Some(recorded))
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let host = GuestCpuFeatures::X86_64(rvisor_kernel_platform::host_cpu_features());
        validate_restore_cpu_compat(&recorded, &host)?;
        Ok(Some(recorded))
    }

    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    )))]
    {
        match recorded {
            GuestCpuFeatures::Arm64(_) if cfg!(target_arch = "x86_64") => {
                Err(SnapshotError::IncompatibleGuestCpu(
                    "cross-architecture restore refused: manifest guest_cpu is arm64, host is x86_64"
                        .into(),
                ))
            }
            GuestCpuFeatures::X86_64(_) if cfg!(target_arch = "aarch64") => {
                Err(SnapshotError::IncompatibleGuestCpu(
                    "cross-architecture restore refused: manifest guest_cpu is x86_64, host is arm64"
                        .into(),
                ))
            }
            _ => Ok(Some(recorded)),
        }
    }
}

/// Deterministic helper that validates `manifest.guest_cpu` against an explicit
/// `host` descriptor and returns the recorded `GuestCpuFeatures` on success.
pub fn check_restore_manifest_against_host(
    manifest: &SnapshotManifest,
    host: &GuestCpuFeatures,
) -> Result<Option<GuestCpuFeatures>, SnapshotError> {
    let Some(recorded) = manifest.guest_cpu else {
        return Ok(None);
    };
    recorded.is_compatible_with_host(host)?;
    Ok(Some(recorded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_arch::{arm64, x86_64};
    use rvisor_protocol::{HostArch, JobId};
    use rvisor_warden_snapshot::{
        SNAPSHOT_MANIFEST_VERSION, SavedClocks, SnapshotMode, SnapshotParts,
    };

    fn test_manifest(arch: HostArch, guest_cpu: Option<GuestCpuFeatures>) -> SnapshotManifest {
        SnapshotManifest {
            format_version: SNAPSHOT_MANIFEST_VERSION,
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
}
