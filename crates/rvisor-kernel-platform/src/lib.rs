//! Platform backends (`ptrace`, `seccomp-trap`, `kvm`) and Linux/portable
//! [`rvisor_kernel_core::Host`] implementations.

pub mod cpu;
pub mod host;
pub mod kvm;
pub mod ptrace;
pub mod systrap;
pub mod vdso;

pub(crate) mod env;
#[cfg(target_os = "linux")]
pub(crate) mod sys;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod xsave;

pub use host::{BackingEntry, BackingRegistry, ConsoleSink, PortableHost, RegionKind};
pub use systrap::SeccompTrapConfig;

#[cfg(target_os = "linux")]
pub use host::{ExportedRegion, LinuxHost};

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
pub use kvm::arm64::{Arm64BootState, Arm64IrqChip, Arm64VcpuConfig, Arm64VmConfig};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use kvm::x86_64::{
    X86_64BootState, X86_64IrqChip, X86_64LongMode, X86_64VcpuConfig, X86_64VmConfig,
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
