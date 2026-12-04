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
#[path = "cpu_snapshot_tests.rs"]
mod tests;
