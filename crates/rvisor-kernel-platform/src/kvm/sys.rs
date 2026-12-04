//! Instruction-set-neutral Linux KVM UAPI definitions and low-level host helpers.
//!
//! Covers KVM ioctl numbers, capability IDs, memory and dirty-log flags, exit
//! reasons, and structures whose encoding is identical on Linux x86-64 and arm64.
//! Also provides the raw `ioctl` and `mmap` helpers shared across KVM backends.

#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]

use core::ffi::{c_int, c_long, c_void};
use std::os::fd::RawFd;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIG_SETMASK;
use rvisor_kernel_core::PlatformError;

pub(super) use crate::sys::{MADV_POPULATE_READ, MAP_FAILED, errno_to_platform_error};

// ---------------------------------------------------------------------------
// Linux errno & mmap constants (sourced from `rvisor-kernel-abi` / `crate::sys`)
// ---------------------------------------------------------------------------

pub(super) const EPERM: i32 = Errno::EPERM.raw();
pub(super) const ENOENT: i32 = Errno::ENOENT.raw();
pub(super) const EINTR: i32 = Errno::EINTR.raw();
pub(super) const EIO: i32 = Errno::EIO.raw();
pub(super) const ENXIO: i32 = Errno::ENXIO.raw();
pub(super) const E2BIG: i32 = Errno::E2BIG.raw();
pub(super) const EAGAIN: i32 = Errno::EAGAIN.raw();
pub(super) const EACCES: i32 = Errno::EACCES.raw();
pub(super) const EFAULT: i32 = Errno::EFAULT.raw();
pub(super) const EEXIST: i32 = Errno::EEXIST.raw();
pub(super) const ENODEV: i32 = Errno::ENODEV.raw();
pub(super) const EINVAL: i32 = Errno::EINVAL.raw();
pub(super) const ENOSYS: i32 = Errno::ENOSYS.raw();

pub(super) const PROT_NONE: usize = crate::sys::PROT_NONE as usize;
pub(super) const PROT_READ: c_int = crate::sys::PROT_READ as c_int;
pub(super) const PROT_WRITE: c_int = crate::sys::PROT_WRITE as c_int;
pub(super) const MAP_SHARED: c_int = crate::sys::MAP_SHARED as c_int;
pub(super) const MAP_PRIVATE: c_int = crate::sys::MAP_PRIVATE as c_int;
pub(super) const MAP_ANONYMOUS: c_int = crate::sys::MAP_ANONYMOUS as c_int;

// ---------------------------------------------------------------------------
// KVM UAPI constants (verified against `/usr/include/linux/kvm.h` & `asm/kvm.h`)
// ---------------------------------------------------------------------------

pub(super) const KVM_API_VERSION: c_long = 12;

pub(super) const KVM_GET_API_VERSION: c_long = 0xae00;
pub(super) const KVM_CREATE_VM: c_long = 0xae01;
pub(super) const KVM_CHECK_EXTENSION: c_long = 0xae03;
pub(super) const KVM_GET_VCPU_MMAP_SIZE: c_long = 0xae04;

pub(super) const KVM_CREATE_VCPU: c_long = 0xae41;
pub(super) const KVM_GET_DIRTY_LOG: c_long = 0x4010_ae42;
pub(super) const KVM_SET_USER_MEMORY_REGION: c_long = 0x4020_ae46;
pub(super) const KVM_IRQFD: c_long = 0x4020_ae76;
pub(super) const KVM_IOEVENTFD: c_long = 0x4040_ae79;

pub(super) const KVM_RUN: c_long = 0xae80;
pub(super) const KVM_GET_MP_STATE: c_long = 0x8004_ae98;
pub(super) const KVM_SET_MP_STATE: c_long = 0x4004_ae99;
pub(super) const KVM_SET_DEVICE_ATTR: c_long = 0x4018_aee1;
pub(super) const KVM_ENABLE_CAP: c_long = 0x4068_aea3;
pub(super) const KVM_RESET_DIRTY_RINGS: c_long = 0xaec7;

pub(super) const KVM_CAP_NR_MEMSLOTS: c_long = 10;
pub(super) const KVM_CAP_READONLY_MEM: c_long = 81;
pub(super) const KVM_CAP_IMMEDIATE_EXIT: c_long = 136;
pub(super) const KVM_CAP_VCPU_ATTRIBUTES: c_long = 127;
pub(super) const KVM_CAP_DIRTY_LOG_RING: c_long = 192;
pub(super) const KVM_CAP_DIRTY_LOG_RING_ACQ_REL: c_long = 223;
pub(super) const KVM_CAP_DIRTY_LOG_RING_WITH_BITMAP: c_long = 225;

pub(super) const KVM_MEM_LOG_DIRTY_PAGES: u32 = 1 << 0;
pub(super) const KVM_MEM_READONLY: u32 = 1 << 1;

pub(super) const KVM_DIRTY_LOG_PAGE_OFFSET: usize = 64;
pub(super) const KVM_DIRTY_GFN_F_DIRTY: u32 = 1 << 0;
pub(super) const KVM_DIRTY_GFN_F_RESET: u32 = 1 << 1;
pub(super) const KVM_DIRTY_GFN_F_MASK: u32 = 0x3;

pub(super) const KVM_EXIT_IO: u32 = 2;
pub(super) const KVM_EXIT_HLT: u32 = 5;
pub(super) const KVM_EXIT_MMIO: u32 = 6;
pub(super) const KVM_EXIT_SHUTDOWN: u32 = 8;
pub(super) const KVM_EXIT_FAIL_ENTRY: u32 = 9;
pub(super) const KVM_EXIT_INTR: u32 = 10;
pub(super) const KVM_EXIT_INTERNAL_ERROR: u32 = 17;
pub(super) const KVM_EXIT_SYSTEM_EVENT: u32 = 24;
#[cfg(target_arch = "aarch64")]
pub(super) const KVM_EXIT_ARM_NISV: u32 = 28;
pub(super) const KVM_EXIT_DIRTY_RING_FULL: u32 = 31;

pub(super) const KVM_EXIT_IO_IN: u8 = 0;
pub(super) const KVM_EXIT_IO_OUT: u8 = 1;

pub(super) const KVM_SYSTEM_EVENT_SHUTDOWN: u32 = 1;
pub(super) const KVM_SYSTEM_EVENT_RESET: u32 = 2;
pub(super) const KVM_SYSTEM_EVENT_CRASH: u32 = 3;
pub(super) const KVM_SYSTEM_EVENT_SUSPEND: u32 = 5;

pub(super) const KVM_RUN_OFF_IMMEDIATE_EXIT: usize = 1;
pub(super) const KVM_RUN_OFF_EXIT_REASON: usize = 8;
pub(super) const KVM_RUN_OFF_IO_DIRECTION: usize = 32;
pub(super) const KVM_RUN_OFF_IO_SIZE: usize = 33;
pub(super) const KVM_RUN_OFF_IO_PORT: usize = 34;
pub(super) const KVM_RUN_OFF_IO_COUNT: usize = 36;
pub(super) const KVM_RUN_OFF_IO_DATA_OFFSET: usize = 40;
pub(super) const KVM_RUN_OFF_MMIO_PHYS_ADDR: usize = 32;
pub(super) const KVM_RUN_OFF_MMIO_DATA: usize = 40;
pub(super) const KVM_RUN_OFF_MMIO_LEN: usize = 48;
pub(super) const KVM_RUN_OFF_MMIO_IS_WRITE: usize = 52;
pub(super) const KVM_RUN_OFF_SYSTEM_EVENT_TYPE: usize = 32;
pub(super) const KVM_RUN_OFF_FAIL_ENTRY_REASON: usize = 32;
pub(super) const KVM_RUN_OFF_INTERNAL_SUBERROR: usize = 32;
#[cfg(target_arch = "aarch64")]
pub(super) const KVM_RUN_OFF_ARM_NISV_ESR_ISS: usize = 32;
#[cfg(target_arch = "aarch64")]
pub(super) const KVM_RUN_OFF_ARM_NISV_FAULT_IPA: usize = 40;
pub(super) const KVM_RUN_MIN_MMAP_SIZE: usize = KVM_RUN_OFF_MMIO_IS_WRITE + 1;

// ---------------------------------------------------------------------------
// KVM UAPI structures
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmUserspaceMemoryRegion {
    pub(super) slot: u32,
    pub(super) flags: u32,
    pub(super) guest_phys_addr: u64,
    pub(super) memory_size: u64,
    pub(super) userspace_addr: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmDeviceAttr {
    pub(super) flags: u32,
    pub(super) group: u32,
    pub(super) attr: u64,
    pub(super) addr: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct KvmDirtyLog {
    pub(super) slot: u32,
    pub(super) padding1: u32,
    pub(super) dirty_bitmap: *mut u8,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct KvmEnableCap {
    pub(super) cap: u32,
    pub(super) flags: u32,
    pub(super) args: [u64; 4],
    pub(super) pad: [u8; 64],
}

#[repr(C)]
pub(super) struct KvmDirtyGfn {
    pub(super) flags: u32,
    pub(super) slot: u32,
    pub(super) offset: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmIrqfd {
    pub(super) fd: u32,
    pub(super) gsi: u32,
    pub(super) flags: u32,
    pub(super) resamplefd: u32,
    pub(super) pad: [u8; 16],
}

#[repr(C)]
#[derive(Copy, Clone)]
pub(super) struct KvmIoeventfd {
    pub(super) datamatch: u64,
    pub(super) addr: u64,
    pub(super) len: u32,
    pub(super) fd: i32,
    pub(super) flags: u32,
    pub(super) pad: [u8; 36],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct KvmMpState {
    pub(super) mp_state: u32,
}

const _: () = {
    assert!(core::mem::size_of::<KvmUserspaceMemoryRegion>() == 32);
    assert!(core::mem::size_of::<KvmDirtyLog>() == 16);
    assert!(core::mem::size_of::<KvmEnableCap>() == 104);
    assert!(core::mem::size_of::<KvmDirtyGfn>() == 16);
    assert!(core::mem::size_of::<KvmIrqfd>() == 32);
    assert!(core::mem::size_of::<KvmIoeventfd>() == 64);
    assert!(core::mem::size_of::<KvmMpState>() == 4);
};

// ---------------------------------------------------------------------------
// Direct libc / Linux FFI
// ---------------------------------------------------------------------------

unsafe extern "C" {
    pub(super) fn syscall(num: c_long, ...) -> c_long;
    pub(super) fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> c_int;
}

#[inline]
pub(super) fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[inline]
pub(super) fn kvm_ioctl(fd: RawFd, req: c_long, arg: c_long) -> Result<c_long, i32> {
    loop {
        // SAFETY: Caller supplies a valid KVM fd, ioctl request, and argument.
        let rc = unsafe { syscall(crate::sys::SYS_IOCTL as c_long, fd as c_long, req, arg) };
        if rc >= 0 {
            return Ok(rc);
        }
        let err = last_errno();
        if err == EINTR {
            continue;
        }
        return Err(err);
    }
}

struct SignalBlockGuard {
    old_mask: u64,
}

impl SignalBlockGuard {
    fn block_all() -> Result<Self, i32> {
        let all_masked = !0u64;
        let mut old_mask = 0u64;
        crate::sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask))?;
        Ok(Self { old_mask })
    }
}

impl Drop for SignalBlockGuard {
    fn drop(&mut self) {
        let _ = crate::sys::rt_sigprocmask(SIG_SETMASK, Some(&self.old_mask), None);
    }
}

// Block all signals around KVM_RESET_DIRTY_RINGS: the kernel stops early on a
// pending signal, returns the partial count as success, and can leave entries
// reset without re-write-protecting their pages, so retrying cannot recover
// them.
pub(super) fn reset_dirty_rings(vm_fd: RawFd) -> Result<usize, i32> {
    let _sig_guard = SignalBlockGuard::block_all()?;
    let cleared = kvm_ioctl(vm_fd, KVM_RESET_DIRTY_RINGS, 0)?;
    usize::try_from(cleared).map_err(|_| EIO)
}

pub(super) fn alloc_anon_ram(len: usize) -> Result<usize, PlatformError> {
    // SAFETY: `len` is non-zero and page-aligned; allocates swappable private anonymous memory.
    let ptr = unsafe {
        mmap(
            core::ptr::null_mut(),
            len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if ptr == MAP_FAILED {
        return Err(errno_to_platform_error(last_errno()));
    }
    Ok(ptr as usize)
}

pub(super) fn unmap_ram(base: usize, len: usize) {
    if base != 0 && len != 0 {
        // SAFETY: `(base, len)` was obtained from a successful `mmap` owned by us.
        unsafe {
            let _ = munmap(base as *mut c_void, len);
        }
    }
}

#[cfg(test)]
mod tests {
    use rvisor_kernel_abi::signal::{SIGKILL, SIGSTOP, SIGUSR1, SIGUSR2};

    use super::*;

    fn current_sigmask() -> u64 {
        let mut mask = 0u64;
        crate::sys::rt_sigprocmask(SIG_SETMASK, None, Some(&mut mask))
            .expect("read current signal mask");
        mask
    }

    struct RestoreMaskOnDrop(u64);

    impl Drop for RestoreMaskOnDrop {
        fn drop(&mut self) {
            let _ = crate::sys::rt_sigprocmask(SIG_SETMASK, Some(&self.0), None);
        }
    }

    #[test]
    fn signal_block_guard_blocks_all_and_restores_previous_mask() {
        let all_blockable = !((1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1)));
        let initial_mask = current_sigmask();
        let _restore = RestoreMaskOnDrop(initial_mask);

        {
            let _guard = SignalBlockGuard::block_all().expect("block_all");
            assert_eq!(current_sigmask(), all_blockable);
        }
        assert_eq!(current_sigmask(), initial_mask);

        let preset = (1u64 << (SIGUSR1 - 1)) | (1u64 << (SIGUSR2 - 1));
        crate::sys::rt_sigprocmask(SIG_SETMASK, Some(&preset), None)
            .expect("set preset signal mask");
        assert_eq!(current_sigmask(), preset);

        {
            let _guard = SignalBlockGuard::block_all().expect("block_all with preset");
            assert_eq!(current_sigmask(), all_blockable);
        }
        assert_eq!(current_sigmask(), preset);
    }
}
