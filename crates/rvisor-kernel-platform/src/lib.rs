//! Platform backends (`ptrace`, `seccomp-trap`, `kvm`) and Linux/portable
//! [`rvisor_kernel_core::Host`] implementations.

pub mod cpu;
pub mod host;
pub mod kvm;
pub mod ptrace;
pub mod systrap;
pub mod vdso;

#[cfg(target_os = "linux")]
pub(crate) mod sys;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod xsave;

pub use host::{BackingEntry, BackingRegistry, ConsoleSink, PortableHost, RegionKind};
pub use systrap::SeccompTrapConfig;

#[cfg(target_os = "linux")]
pub use host::{ExportedRegion, HUGE_PAGE_SIZE, HugepageAdvice, LinuxHost};

pub use cpu::{
    Arm64HostInfo, X86_64HostInfo, arm64_ami_cpu_caps_mask, decode_clflush_line_bytes,
    decode_ctr_dminline_bytes, decode_ctr_iminline_bytes, decode_dczid_block_bytes,
    x86_64_ami_cpu_caps_mask, x86_64_microarch_level,
};
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use cpu::{arm64_host_info, guest_pac_keys_disabled, host_cpu_features};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use cpu::{host_cpu_features, x86_64_host_info};

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub use ptrace::PtracePlatform;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub use kvm::{
    DirtyPage, EventFd, GuestRam, Kicker, Kvm, Machine, MachineArch, MissingWatch, POLLERR,
    POLLHUP, POLLIN, POLLNVAL, POLLOUT, PollFd, SystemEvent, VcpuFd, Vm, VmExit, dirty_page_bytes,
    poll_fds,
};

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use kvm::arm64::{
    Arm64BootState, Arm64CpuTag, Arm64IdRegSnapshot, Arm64IrqChip, Arm64VcpuConfig, Arm64VmConfig,
    probe_supported_cpu_tags,
};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use kvm::x86_64::{
    CpuGenTag, CpuVendor, X86_64BootState, X86_64IrqChip, X86_64LongMode, X86_64VcpuConfig,
    X86_64VmConfig,
};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use kvm::{KvmDirtyMode, KvmPageTableStats, KvmPlatform};
#[cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub use systrap::SeccompTrapPlatform;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub use systrap::{
    LIVE_STUB_ARCH_ARM64, LIVE_STUB_EXPORT_MAGIC, LIVE_STUB_EXPORT_VERSION, LIVE_STUB_FD_COUNT,
    LIVE_STUB_LIFELINE_SOCKET_PEEK, LiveStubExportV1, LiveStubSlotV1, StagedLiveSpace,
    stub_abi_digest,
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use systrap::{
    LIVE_STUB_ARCH_X86_64, LIVE_STUB_EXPORT_MAGIC, LIVE_STUB_EXPORT_VERSION, LIVE_STUB_FD_COUNT,
    LIVE_STUB_LIFELINE_SOCKET_PEEK, LiveStubExportV1, LiveStubSlotV1, LiveStubUtMapV1,
    StagedLiveSpace, stub_abi_digest,
};

pub use vdso::arm64::{
    ARM64_VDSO_PAGE, ARM64_VDSO_SONAME, ARM64_VDSO_VERSION, ARM64_VVAR_PAGE, InstalledArm64Vdso,
    build_arm64_vdso_image, install_arm64_vdso,
};
pub use vdso::x86_64::{
    InstalledX86_64Vdso, X86_64_VDSO_PAGE, X86_64_VDSO_SONAME, X86_64_VDSO_VERSION,
    X86_64_VVAR_PAGE, build_x86_64_vdso_image, install_x86_64_vdso,
};
pub use vdso::{
    PooledVvar, VDSO_PAGE_SIZE, VdsoInstallError, VvarData, VvarError, VvarPage, VvarUpdater,
    compute_mult_shift, elf_sysv_hash, guest_vdso_for_host, lookup_vdso_soname, lookup_vdso_symbol,
    read_vvar_consistent, ticks_to_nanos, ticks_to_nanos_ceil, try_read_vvar_consistent,
    vdso_page_for_layout, vvar_page_for_layout,
};

/// Platform-independent validation helpers for `RVISOR_*` environment variables.
pub(crate) mod env_parse {
    use std::ffi::OsStr;

    /// Parse a stub-pool target size from a raw string (`RVISOR_SYSTRAP_STUB_POOL`,
    /// `RVISOR_PTRACE_STUB_POOL`), trimming whitespace and capping at `max`.
    ///
    /// Returns `None` for empty, negative, overflowing, or non-numeric strings.
    pub(crate) fn parse_stub_pool_env(val: &str, max: usize) -> Option<usize> {
        let trimmed = val.trim();
        if trimmed.is_empty() {
            return None;
        }
        trimmed.parse::<usize>().ok().map(|n| n.min(max))
    }

    /// Parse a boolean toggle from a raw string (e.g. `RVISOR_SYSTRAP_PATCH`),
    /// trimming whitespace and matching ASCII case-insensitively:
    /// - `"0"` | `"false"` | `"off"` | `"no"` -> `Some(false)`
    /// - `"1"` | `"true"` | `"on"` | `"yes"` -> `Some(true)`
    /// - anything else (including empty) -> `None`
    pub(crate) fn parse_bool_env(val: &str) -> Option<bool> {
        match val.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "no" => Some(false),
            "1" | "true" | "on" | "yes" => Some(true),
            _ => None,
        }
    }

    /// Read and validate a stub-pool size environment variable, warning to stderr
    /// and returning `None` if set to an invalid value.
    pub(crate) fn read_stub_pool_env(name: &str, max: usize) -> Option<usize> {
        let raw = std::env::var_os(name)?;
        match raw.to_str().and_then(|s| parse_stub_pool_env(s, max)) {
            Some(n) => Some(n),
            None => {
                warn_invalid_env(name, &raw);
                None
            }
        }
    }

    /// Read and validate a boolean environment variable, warning to stderr and
    /// returning `None` if set to an invalid value.
    pub(crate) fn read_bool_env(name: &str) -> Option<bool> {
        let raw = std::env::var_os(name)?;
        match raw.to_str().and_then(parse_bool_env) {
            Some(b) => Some(b),
            None => {
                warn_invalid_env(name, &raw);
                None
            }
        }
    }

    fn warn_invalid_env(name: &str, raw: &OsStr) {
        eprintln!("rvisor-kernel-platform: ignoring invalid {name}={raw:?}");
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parse_stub_pool_env_accepts_valid_and_caps_at_max() {
            assert_eq!(parse_stub_pool_env("0", 8), Some(0));
            assert_eq!(parse_stub_pool_env("1", 8), Some(1));
            assert_eq!(parse_stub_pool_env("8", 8), Some(8));
            assert_eq!(parse_stub_pool_env("9", 8), Some(8));
            assert_eq!(parse_stub_pool_env("999", 8), Some(8));
            assert_eq!(parse_stub_pool_env("  3 \t\n", 8), Some(3));
            assert_eq!(parse_stub_pool_env("+1", 8), Some(1));
            assert_eq!(parse_stub_pool_env(" 42 ", 4), Some(4));
            assert_eq!(parse_stub_pool_env("5", 0), Some(0));
        }

        #[test]
        fn parse_stub_pool_env_rejects_invalid_values() {
            assert_eq!(parse_stub_pool_env("", 8), None);
            assert_eq!(parse_stub_pool_env("   \t\n", 8), None);
            assert_eq!(parse_stub_pool_env("-1", 8), None);
            assert_eq!(parse_stub_pool_env("abc", 8), None);
            assert_eq!(parse_stub_pool_env("1.5", 8), None);
            assert_eq!(parse_stub_pool_env("1 2", 8), None);
            assert_eq!(parse_stub_pool_env("true", 8), None);
            assert_eq!(
                parse_stub_pool_env("9999999999999999999999999999999999999999", 8),
                None
            );
        }

        #[test]
        fn parse_bool_env_accepts_standard_spellings() {
            for truthy in [
                "1", "true", "TRUE", "True", "on", "ON", "yes", "YES", "  yes \n",
            ] {
                assert_eq!(parse_bool_env(truthy), Some(true), "input={truthy:?}");
            }
            for falsy in [
                "0", "false", "FALSE", "False", "off", "OFF", "no", "NO", "\t0 ",
            ] {
                assert_eq!(parse_bool_env(falsy), Some(false), "input={falsy:?}");
            }
        }

        #[test]
        fn parse_bool_env_rejects_invalid_values() {
            for bad in ["", "   ", "2", "-1", "maybe", "y", "n", "enabled", "00"] {
                assert_eq!(parse_bool_env(bad), None, "input={bad:?}");
            }
        }
    }
}
