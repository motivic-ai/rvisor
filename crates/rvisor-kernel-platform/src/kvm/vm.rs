//! Instruction-set-neutral owned KVM system, VM, and `kvm_run` handles.

#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]

use core::ffi::{c_char, c_int, c_long};
use core::sync::atomic::AtomicU8;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use rvisor_kernel_core::PlatformError;

use super::dirty_ring::DIRTY_RING_PREFERRED_BYTES;
use super::sys::{
    EACCES, ENODEV, ENOENT, ENOSYS, ENXIO, EPERM, KVM_API_VERSION, KVM_CAP_DIRTY_LOG_RING,
    KVM_CHECK_EXTENSION, KVM_CREATE_VCPU, KVM_CREATE_VM, KVM_ENABLE_CAP, KVM_GET_API_VERSION,
    KVM_GET_VCPU_MMAP_SIZE, KVM_RUN_OFF_EXIT_REASON, KVM_RUN_OFF_IMMEDIATE_EXIT, KvmEnableCap,
    MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE, errno_to_platform_error, kvm_ioctl, last_errno,
    mmap, unmap_ram,
};

const O_RDWR: c_int = 2;
const O_CLOEXEC: c_int = 0x80000;

unsafe extern "C" {
    fn open(pathname: *const c_char, flags: c_int, ...) -> c_int;
}

/// The KVM system device (`/dev/kvm`), API version checked.
pub(super) struct Kvm {
    fd: OwnedFd,
}

impl Kvm {
    pub(super) fn open() -> Result<Self, PlatformError> {
        // SAFETY: `c"/dev/kvm"` is a static NUL-terminated path.
        let raw_kvm = unsafe { open(c"/dev/kvm".as_ptr(), O_RDWR | O_CLOEXEC) };
        if raw_kvm < 0 {
            let err = last_errno();
            return Err(match err {
                ENOENT | EACCES | EPERM | ENODEV | ENXIO | ENOSYS => PlatformError::Unsupported,
                other => errno_to_platform_error(other),
            });
        }
        // SAFETY: `open` succeeded and returned a fresh owned fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_kvm) };

        let api_ver = kvm_ioctl(fd.as_raw_fd(), KVM_GET_API_VERSION, 0)
            .map_err(|_| PlatformError::Unsupported)?;
        if api_ver != KVM_API_VERSION {
            return Err(PlatformError::Unsupported);
        }

        Ok(Self { fd })
    }

    pub(super) fn check_extension(&self, cap: c_long) -> c_long {
        kvm_ioctl(self.fd.as_raw_fd(), KVM_CHECK_EXTENSION, cap).unwrap_or(0)
    }

    pub(super) fn vcpu_mmap_size(&self) -> Result<usize, PlatformError> {
        let vcpu_mmap_size = kvm_ioctl(self.fd.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0)
            .map_err(errno_to_platform_error)?;
        usize::try_from(vcpu_mmap_size)
            .ok()
            .filter(|&n| n >= crate::sys::host_page_size())
            .ok_or(PlatformError::Unsupported)
    }

    pub(super) fn create_vm(&self, vm_type: c_long) -> Result<Vm, PlatformError> {
        let raw_vm =
            kvm_ioctl(self.fd.as_raw_fd(), KVM_CREATE_VM, vm_type).map_err(|err| match err {
                ENOSYS | EPERM | EACCES | ENODEV => PlatformError::Unsupported,
                other => errno_to_platform_error(other),
            })?;
        // SAFETY: `KVM_CREATE_VM` succeeded and returned a fresh owned VM fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_vm as RawFd) };
        Ok(Vm { fd })
    }

    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// One KVM virtual machine.
pub(super) struct Vm {
    fd: OwnedFd,
}

impl Vm {
    pub(super) fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Enable the per-vCPU dirty ring; returns the ring size in bytes, or `None` if unsupported or refused.
    pub(super) fn enable_dirty_ring(&self, max_bytes: c_long) -> Option<usize> {
        let page_size = crate::sys::host_page_size();
        let candidate_bytes = usize::try_from(max_bytes)
            .ok()
            .filter(|&n| n >= page_size)
            .map(|n| {
                let capped = n.min(DIRTY_RING_PREFERRED_BYTES);
                (1usize << capped.ilog2()).max(page_size)
            });
        candidate_bytes.and_then(|ring_bytes| {
            let cap = KvmEnableCap {
                cap: KVM_CAP_DIRTY_LOG_RING as u32,
                flags: 0,
                args: [ring_bytes as u64, 0, 0, 0],
                pad: [0; 64],
            };
            kvm_ioctl(
                self.fd.as_raw_fd(),
                KVM_ENABLE_CAP,
                (&raw const cap) as c_long,
            )
            .ok()
            .map(|_| ring_bytes)
        })
    }

    pub(super) fn create_vcpu(&self, index: u32) -> Result<OwnedFd, i32> {
        let raw_vcpu = kvm_ioctl(self.fd.as_raw_fd(), KVM_CREATE_VCPU, index as c_long)?;
        // SAFETY: `KVM_CREATE_VCPU` succeeded and returned a fresh owned vCPU fd.
        Ok(unsafe { OwnedFd::from_raw_fd(raw_vcpu as RawFd) })
    }
}

/// Owned mapping of one vCPU's `struct kvm_run`; unmapped on drop.
pub(super) struct RunPage {
    base: usize,
    size: usize,
}

impl Drop for RunPage {
    fn drop(&mut self) {
        unmap_ram(self.base, self.size);
    }
}

impl RunPage {
    pub(super) fn map(vcpu_fd: RawFd, size: usize) -> Result<Self, i32> {
        // SAFETY: `vcpu_fd` is a valid KVM vCPU fd and `size` came from `KVM_GET_VCPU_MMAP_SIZE`.
        let run_ptr = unsafe {
            mmap(
                core::ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                vcpu_fd,
                0,
            )
        };
        if run_ptr == MAP_FAILED {
            return Err(last_errno());
        }
        Ok(Self {
            base: run_ptr as usize,
            size,
        })
    }

    #[inline]
    pub(super) fn base(&self) -> usize {
        self.base
    }

    #[inline]
    pub(super) fn immediate_exit(&self) -> &AtomicU8 {
        // SAFETY: `self` owns the mapped `struct kvm_run` for `&self`'s lifetime;
        // byte offset 1 is `kvm_run.immediate_exit` (`u8`).
        unsafe { &*((self.base + KVM_RUN_OFF_IMMEDIATE_EXIT) as *const AtomicU8) }
    }

    #[inline]
    pub(super) fn exit_reason(&self) -> u32 {
        // SAFETY: `self.base` holds a valid `struct kvm_run`; the caller serialises runs of this vCPU.
        unsafe { core::ptr::read_volatile((self.base + KVM_RUN_OFF_EXIT_REASON) as *const u32) }
    }
}
