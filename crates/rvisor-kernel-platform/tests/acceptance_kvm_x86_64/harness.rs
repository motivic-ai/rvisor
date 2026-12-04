pub(crate) use core::ffi::{c_int, c_long};
pub(crate) use std::fs::{self, File};
pub(crate) use std::io::Write;
pub(crate) use std::path::PathBuf;
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
pub(crate) use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
pub(crate) use std::sync::{Arc, Mutex};
pub(crate) use std::time::{Duration, Instant};

pub(crate) use rvisor_kernel_abi::signal::{
    BUS_ADRALN, SI_KERNEL, SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGTRAP, SIGUSR1,
};
pub(crate) use rvisor_kernel_arch::x86_64::{
    FpState, PAGE_SIZE, SIGRETURN_TRAMPOLINE, USER_CS, USER_DS, USER32_CS, X86_64, X86_64_LAYOUT,
    XFEATURE_MASK_FPSSE, XFEATURE_MASK_HI16_ZMM, XFEATURE_MASK_OPMASK, XFEATURE_MASK_YMM,
    XFEATURE_MASK_ZMM_HI256, XSAVE_XSTATE_BV_OFFSET, XSTATE_HEADER_SIZE, XSTATE_MIN_SIZE, eflags,
    syscall,
};
pub(crate) use rvisor_kernel_arch::{Arch, ArchKind};
pub(crate) use rvisor_kernel_core::{
    Access, CacheMode, DeviceRange, DirtyRange, Exit, ExtentRun, GuestRange, Host, MapSource,
    Platform, PlatformError, Prot, RegionId, SignalInfo, VcpuConfig, VcpuId,
};
pub(crate) use rvisor_kernel_platform::{
    BackingRegistry, KvmDirtyMode, KvmPageTableStats, KvmPlatform, LinuxHost,
};

pub(crate) const PAGE: usize = PAGE_SIZE as usize;
pub(crate) const HUGE_2M: usize = 2 * 1024 * 1024;
pub(crate) const HUGE_2M_U64: u64 = HUGE_2M as u64;

/// Encode a baseline `FpState` into a `kvm.caps().fp_state.size`-byte XSAVE/FXSAVE buffer.
pub(crate) fn fp_state_to_image(kvm: &KvmPlatform, fp: &FpState) -> Vec<u8> {
    let size = kvm.caps().fp_state.size as usize;
    let mut buf = vec![0u8; size];
    buf[..FpState::FXSAVE_SIZE].copy_from_slice(&fp.to_le_bytes());
    if size >= XSTATE_MIN_SIZE {
        buf[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
            .copy_from_slice(&XFEATURE_MASK_FPSSE.to_le_bytes());
    }
    buf
}

pub(crate) fn fp_state_from_image(buf: &[u8]) -> FpState {
    let fixed: &[u8; FpState::FXSAVE_SIZE] = buf[..FpState::FXSAVE_SIZE].try_into().unwrap();
    FpState::from_le_bytes(fixed)
}

/// Construct a `KvmPlatform`, returning `None` (clean skip) only when `/dev/kvm`
/// is unavailable on the host (`PlatformError::Unsupported`).
pub(crate) fn try_kvm() -> Option<KvmPlatform> {
    match KvmPlatform::new() {
        Ok(p) => Some(p),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            None
        }
        Err(e) => panic!("unexpected KvmPlatform::new() error: {e:?}"),
    }
}

pub(crate) fn write_bytes(base: usize, offset: usize, bytes: &[u8]) {
    // SAFETY: Caller passes an active host backing mapping covering `[offset..offset + bytes.len())`.
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + offset) as *mut u8, bytes.len());
    }
}

pub(crate) fn read_u64(base: usize, offset: usize) -> u64 {
    let mut buf = [0u8; 8];
    // SAFETY: Caller passes an active host backing mapping covering `[offset..offset + 8)`.
    unsafe {
        core::ptr::copy_nonoverlapping((base + offset) as *const u8, buf.as_mut_ptr(), 8);
    }
    u64::from_le_bytes(buf)
}

pub(crate) fn write_u64(base: usize, offset: usize, val: u64) {
    write_bytes(base, offset, &val.to_le_bytes());
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-kvm-{tag}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Runs `body` on its own thread and fails with the step it last noted when it has not
/// returned within `limit`: a wait that never ends fails one test with a diagnostic
/// instead of stalling the whole binary. The stuck thread is left behind.
pub(crate) fn run_bounded(limit: Duration, body: impl FnOnce(&dyn Fn(String)) + Send + 'static) {
    let step = Arc::new(Mutex::new(String::from("start")));
    let (tx, rx) = mpsc::channel();
    let worker = {
        let step = Arc::clone(&step);
        std::thread::spawn(move || {
            body(&|s| *step.lock().unwrap() = s);
            let _ = tx.send(());
        })
    };
    match rx.recv_timeout(limit) {
        Ok(()) => {}
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().expect_err("body dropped its sender"))
        }
        Err(RecvTimeoutError::Timeout) => {
            panic!(
                "not finished after {limit:?}; last step: {}",
                step.lock().unwrap()
            )
        }
    }
}
