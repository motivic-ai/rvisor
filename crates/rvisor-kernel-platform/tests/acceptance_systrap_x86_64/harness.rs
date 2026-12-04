pub(crate) use std::fs::{self, File, OpenOptions};
pub(crate) use std::io::Write;
pub(crate) use std::path::PathBuf;
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
pub(crate) use std::sync::{Arc, Barrier};
pub(crate) use std::time::{Duration, Instant};

pub(crate) use rvisor_kernel_abi::errno::Errno;
pub(crate) use rvisor_kernel_abi::signal::{
    SI_KERNEL, SIGBUS, SIGFPE, SIGILL, SIGKILL, SIGSEGV, SIGSYS, SIGTRAP,
};
pub(crate) use rvisor_kernel_arch::x86_64::{
    FXSAVE_FP_LAYOUT, FpState, PAGE_SIZE, SIGRETURN_TRAMPOLINE, X86_64, X86_64_LAYOUT, eflags,
    syscall,
};
pub(crate) use rvisor_kernel_arch::{Arch, ArchKind};
pub(crate) use rvisor_kernel_core::{
    Access, CacheMode, DeviceRange, Exit, ExtentRun, GuestRange, Host, MapSource, Platform,
    PlatformError, Prot, RegionId, SignalInfo, SpaceId, VcpuConfig, VcpuId,
};
pub(crate) use rvisor_kernel_platform::{
    BackingRegistry, LinuxHost, SeccompTrapConfig, SeccompTrapPlatform,
};

/// Bytes enough for any platform's `get_fp_state`.
pub(crate) const FP_BUF: usize = 4096;

/// `fp` as an image of `plat`'s FP layout: x87 and SSE from `fp`, the rest initial.
pub(crate) fn fx_image<P: Platform + ?Sized>(plat: &P, fp: &FpState) -> Vec<u8> {
    rvisor_kernel_arch::x86_64::xsave_image(fp, None, plat.caps().fp_state.size as usize)
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-systrap-{tag}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create isolated temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn write_region_bytes(base: usize, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller provides a valid writable `HostRegion` base with sufficient length.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + offset) as *mut u8, bytes.len());
    }
}

pub(crate) fn read_region_u64(base: usize, offset: usize) -> u64 {
    // SAFETY: Caller provides a valid readable `HostRegion` base with sufficient length.
    unsafe { core::ptr::read_volatile((base + offset) as *const u64) }
}

pub(crate) fn write_region_u64(base: usize, offset: usize, val: u64) {
    // SAFETY: Caller provides a valid writable `HostRegion` base with sufficient length.
    unsafe { core::ptr::write_volatile((base + offset) as *mut u64, val) }
}

pub(crate) fn map_backing(
    plat: &dyn Platform,
    space: SpaceId,
    guest_addr: u64,
    region: RegionId,
    offset: u64,
    len: u64,
    prot: Prot,
) -> Result<(), PlatformError> {
    plat.map(
        space,
        GuestRange::new(guest_addr, len),
        MapSource::Extents(ExtentRun {
            region,
            offset,
            len,
        }),
        prot,
    )
}

unsafe extern "C" {
    pub(crate) fn kill(pid: core::ffi::c_int, sig: core::ffi::c_int) -> core::ffi::c_int;
    pub(crate) fn prctl(
        option: core::ffi::c_int,
        arg2: core::ffi::c_ulong,
        arg3: core::ffi::c_ulong,
        arg4: core::ffi::c_ulong,
        arg5: core::ffi::c_ulong,
    ) -> core::ffi::c_int;
    pub(crate) fn waitpid(
        pid: core::ffi::c_int,
        status: *mut core::ffi::c_int,
        options: core::ffi::c_int,
    ) -> core::ffi::c_int;
    pub(crate) fn waitid(
        idtype: core::ffi::c_int,
        id: core::ffi::c_uint,
        infop: *mut [u64; 16],
        options: core::ffi::c_int,
    ) -> core::ffi::c_int;
}
