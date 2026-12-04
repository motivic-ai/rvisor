pub(crate) use std::fs::{self, File};
pub(crate) use std::io::Write;
pub(crate) use std::path::PathBuf;
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
pub(crate) use std::sync::{Arc, Barrier};
pub(crate) use std::thread;
pub(crate) use std::time::{Duration, Instant};

pub(crate) use rvisor_kernel_abi::signal::{SI_KERNEL, SIGFPE, SIGILL, SIGSEGV, SIGTRAP};
pub(crate) use rvisor_kernel_arch::x86_64::{
    FXSAVE_FP_LAYOUT, FpState, PAGE_SIZE, SIGRETURN_TRAMPOLINE, X86_64, X86_64_LAYOUT, eflags,
    syscall,
};
pub(crate) use rvisor_kernel_arch::{Arch, ArchKind};
pub(crate) use rvisor_kernel_core::{
    Access, CacheMode, DeviceRange, Exit, ExtentRun, GuestRange, Host, MapSource, Platform,
    PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId,
};
pub(crate) use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform};

/// Bytes enough for any platform's `get_fp_state`.
pub(crate) const FP_BUF: usize = 4096;

/// `fp` as an image of `plat`'s FP layout: x87 and SSE from `fp`, the rest initial.
pub(crate) fn fx_image<P: Platform + ?Sized>(plat: &P, fp: &FpState) -> Vec<u8> {
    rvisor_kernel_arch::x86_64::xsave_image(fp, None, plat.caps().fp_state.size as usize)
}

pub(crate) const PAGE: usize = PAGE_SIZE as usize;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new() -> Self {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-ptrace-x86-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Copy `bytes` into a host region at `offset`.
pub(crate) fn write_host_bytes(base: usize, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller passes an active host region base with sufficient length.
    unsafe {
        let dst = (base + offset) as *mut u8;
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
    }
}

/// Read `len` bytes from a host region at `offset`.
pub(crate) fn read_host_bytes(base: usize, offset: usize, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    // SAFETY: Caller passes an active host region base with sufficient length.
    unsafe {
        let src = (base + offset) as *const u8;
        core::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), len);
    }
    out
}

/// Map a 1-page shareable backing at `guest_addr` with `prot`.
pub(crate) fn map_page(
    plat: &dyn Platform,
    space: SpaceId,
    region: RegionId,
    guest_addr: u64,
    prot: Prot,
) -> Result<(), PlatformError> {
    plat.map(
        space,
        GuestRange::new(guest_addr, PAGE_SIZE),
        MapSource::Extents(ExtentRun {
            region,
            offset: 0,
            len: PAGE_SIZE,
        }),
        prot,
    )
}

/// Verify `/proc/<pid>` is completely gone (not live and not a `Z` zombie).
pub(crate) fn assert_pid_reaped(pid: i32) {
    let proc_dir = format!("/proc/{pid}");
    let stat_path = format!("/proc/{pid}/stat");
    assert!(
        !std::path::Path::new(&proc_dir).exists(),
        "stub PID {pid} still exists in /proc (stat: {:?})",
        fs::read_to_string(&stat_path)
    );
}
