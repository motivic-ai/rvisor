//! Minimal Linux arm64 `/dev/kvm` VM and vCPU mechanics: enough for one vCPU to run guest code.
//!
//! Not a [`rvisor_kernel_core::Platform`]. These handles are provisional: they give way to the
//! cross-ISA `Kvm`, `Vm` and `VcpuFd` once those land (issue #7). No interrupt controller, no
//! MMIO read completion, no kick.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_core::PlatformError;

use crate::sys::{self, AT_FDCWD, O_CLOEXEC, host_page_size};

// ---------------------------------------------------------------------------
// Linux UAPI constants (`include/uapi/linux/kvm.h`, `arch/arm64/include/uapi/asm/kvm.h`)
//
// Generic `_IOC(dir, type, nr, size)` encoding (`uapi/asm-generic/ioctl.h`):
//   `(dir << 30) | (size << 16) | (type << 8) | nr`
// with `IOC_NONE = 0`, `IOC_WRITE = 1`, `IOC_READ = 2`, `KVMIO = 0xae`.
// ---------------------------------------------------------------------------

const O_RDWR: usize = 2;

const KVM_API_VERSION: usize = 12;

// _IO(0xAE, 0x00): dir=NONE(0), type=0xAE, nr=0x00, size=0
const KVM_GET_API_VERSION: usize = 0x0000_ae00;
// _IO(0xAE, 0x01): dir=NONE(0), type=0xAE, nr=0x01, size=0
const KVM_CREATE_VM: usize = 0x0000_ae01;
// _IO(0xAE, 0x04): dir=NONE(0), type=0xAE, nr=0x04, size=0
const KVM_GET_VCPU_MMAP_SIZE: usize = 0x0000_ae04;
// _IO(0xAE, 0x41): dir=NONE(0), type=0xAE, nr=0x41, size=0
const KVM_CREATE_VCPU: usize = 0x0000_ae41;
// _IOW(0xAE, 0x46, struct kvm_userspace_memory_region): dir=WRITE(1), type=0xAE, nr=0x46, size=32(0x20)
const KVM_SET_USER_MEMORY_REGION: usize = 0x4020_ae46;
// _IO(0xAE, 0x80): dir=NONE(0), type=0xAE, nr=0x80, size=0
const KVM_RUN: usize = 0x0000_ae80;
// _IOW(0xAE, 0xab, struct kvm_one_reg): dir=WRITE(1), type=0xAE, nr=0xab, size=16(0x10)
const KVM_GET_ONE_REG: usize = 0x4010_aeab;
// _IOW(0xAE, 0xac, struct kvm_one_reg): dir=WRITE(1), type=0xAE, nr=0xac, size=16(0x10)
const KVM_SET_ONE_REG: usize = 0x4010_aeac;
// _IOW(0xAE, 0xae, struct kvm_vcpu_init): dir=WRITE(1), type=0xAE, nr=0xae, size=32(0x20)
const KVM_ARM_VCPU_INIT: usize = 0x4020_aeae;
// _IOR(0xAE, 0xaf, struct kvm_vcpu_init): dir=READ(2), type=0xAE, nr=0xaf, size=32(0x20)
const KVM_ARM_PREFERRED_TARGET: usize = 0x8020_aeaf;

/// `KVM_ARM_VCPU_PSCI_0_2` feature bit index in `kvm_vcpu_init.features[0]`.
const KVM_ARM_VCPU_PSCI_0_2: u32 = 2;

/// `KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE`.
const KVM_REG_ARM64: u64 = 0x6000_0000_0000_0000;
const KVM_REG_SIZE_U64: u64 = 0x0030_0000_0000_0000;
const KVM_REG_ARM_CORE: u64 = 0x0000_0000_0010_0000;
const KVM_REG_ARM64_CORE_U64: u64 = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE;

// Byte offsets inside `struct kvm_regs` (`struct user_pt_regs` at offset 0).
const KVM_REGS_OFF_SP: u64 = 31 * 8; // 248
const KVM_REGS_OFF_PC: u64 = 32 * 8; // 256
const KVM_REGS_OFF_PSTATE: u64 = 33 * 8; // 264

// `kvm_run.exit_reason` values (`include/uapi/linux/kvm.h`).
const KVM_EXIT_MMIO: u32 = 6;
const KVM_EXIT_SYSTEM_EVENT: u32 = 24;

// `kvm_run.system_event.type` values (`include/uapi/linux/kvm.h`).
const KVM_SYSTEM_EVENT_SHUTDOWN: u32 = 1;
const KVM_SYSTEM_EVENT_RESET: u32 = 2;

// Exact byte offsets inside `struct kvm_run` on Linux arm64 (`include/uapi/linux/kvm.h`).
// Union begins at offset 32 (after request_interrupt_window..apic_base).
const KVM_RUN_OFF_EXIT_REASON: usize = 8;
const KVM_RUN_OFF_MMIO_PHYS_ADDR: usize = 32;
const KVM_RUN_OFF_MMIO_DATA: usize = 40;
const KVM_RUN_OFF_MMIO_LEN: usize = 48;
const KVM_RUN_OFF_MMIO_IS_WRITE: usize = 52;
const KVM_RUN_OFF_SYSTEM_EVENT_TYPE: usize = 32;
const KVM_RUN_MIN_MMAP_SIZE: usize = 64;

// ---------------------------------------------------------------------------
// KVM UAPI structures
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct KvmUserspaceMemoryRegion {
    slot: u32,
    flags: u32,
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct KvmVcpuInit {
    target: u32,
    features: [u32; 7],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct KvmOneReg {
    id: u64,
    addr: u64,
}

const _: () = {
    assert!(core::mem::size_of::<KvmUserspaceMemoryRegion>() == 32);
    assert!(core::mem::size_of::<KvmVcpuInit>() == 32);
    assert!(core::mem::size_of::<KvmOneReg>() == 16);
};

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

#[inline]
fn errno_to_platform_error(errno: i32) -> PlatformError {
    match errno {
        e if e == Errno::ENOMEM.raw() => PlatformError::OutOfMemory,
        e if e == Errno::EINVAL.raw() => PlatformError::InvalidArgument,
        e if e == Errno::ENOSYS.raw() => PlatformError::Unsupported,
        other => PlatformError::Backend(other),
    }
}

// ---------------------------------------------------------------------------
// Internal ownership
// ---------------------------------------------------------------------------

/// Owned anonymous host VMA backing one guest RAM memslot.
///
/// Shared via `Arc` between `VmInner` (kept alive by `Vm` and every `Vcpu`)
/// and the returned [`GuestRam`] handle, so the VMA cannot be unmapped while
/// either KVM or any `GuestRam` handle can still access it.
struct RamMapping {
    base: usize,
    len: usize,
}

impl Drop for RamMapping {
    fn drop(&mut self) {
        // SAFETY: `(self.base, self.len)` came from a successful anonymous `mmap`
        // and this is the final `Arc` drop, after `vm_fd` (and all vCPU fds) and
        // every `GuestRam` handle have already been dropped.
        let _ = unsafe { sys::munmap(self.base, self.len) };
    }
}

struct VmInner {
    // Field drop order is load-bearing: `vm_fd` (and `kvm_fd`) must close before
    // `rams` releases its `Arc<RamMapping>` references so KVM tears down all
    // memslot mappings before any host VMA can be unmapped.
    vm_fd: OwnedFd,
    kvm_fd: OwnedFd,
    rams: Mutex<Vec<Arc<RamMapping>>>,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// An open Linux arm64 KVM virtual machine.
pub struct Vm {
    inner: Arc<VmInner>,
    page_size: usize,
}

/// Handle to a guest RAM mapping registered with a [`Vm`].
///
/// Holds an `Arc` to the underlying anonymous mapping while the VM holds its
/// own `Arc` (kept alive by `Vm` and every `Vcpu`), making use-after-unmap
/// impossible from safe code regardless of drop order.
pub struct GuestRam {
    mapping: Arc<RamMapping>,
}

/// Architectural AArch64 core register addressable via `KVM_GET_ONE_REG` / `KVM_SET_ONE_REG`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CoreReg {
    /// General-purpose register `x0`..`x30`.
    X(u8),
    /// Stack pointer (`sp_el0`).
    Sp,
    /// Program counter (`pc`).
    Pc,
    /// Processor state (`pstate`).
    Pstate,
}

/// Decoded exit reason returned by [`Vcpu::run`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum VcpuExit {
    /// Guest accessed an unmapped guest-physical address.
    Mmio {
        addr: u64,
        data: [u8; 8],
        len: u8,
        write: bool,
    },
    /// Guest requested system power-off (e.g. PSCI `SYSTEM_OFF`).
    Shutdown,
    /// Guest requested system reset (e.g. PSCI `SYSTEM_RESET`).
    Reset,
    /// Any other raw `kvm_run.exit_reason` value.
    Other(u32),
}

/// An initialized arm64 KVM vCPU with its mapped `kvm_run` shared region.
pub struct Vcpu {
    run_base: usize,
    run_size: usize,
    // `fd` must close before `_vm` drops so the kernel drops vCPU references to
    // the VM before `vm_fd` closes.
    fd: OwnedFd,
    _vm: Arc<VmInner>,
}

impl Vm {
    /// Open `/dev/kvm`, verify API version 12, and create a new arm64 VM.
    pub fn new() -> Result<Self, PlatformError> {
        let raw_kvm = sys::openat(AT_FDCWD, b"/dev/kvm\0", O_RDWR | O_CLOEXEC, 0).map_err(
            |err| match err {
                e if e == Errno::ENOENT.raw()
                    || e == Errno::EACCES.raw()
                    || e == Errno::EPERM.raw()
                    || e == Errno::ENODEV.raw()
                    || e == Errno::ENXIO.raw()
                    || e == Errno::ENOSYS.raw() =>
                {
                    PlatformError::Unsupported
                }
                other => errno_to_platform_error(other),
            },
        )?;
        // SAFETY: `openat` succeeded and returned a fresh owned file descriptor.
        let kvm_fd = unsafe { OwnedFd::from_raw_fd(raw_kvm as RawFd) };

        // SAFETY: `KVM_GET_API_VERSION` takes no pointer argument on a valid `/dev/kvm` fd.
        let api_ver = unsafe { sys::ioctl(kvm_fd.as_raw_fd(), KVM_GET_API_VERSION, 0) }
            .map_err(|_| PlatformError::Unsupported)?;
        if api_ver != KVM_API_VERSION {
            return Err(PlatformError::Unsupported);
        }

        // SAFETY: `KVM_CREATE_VM` with machine type 0 creates an arm64 VM on a valid `/dev/kvm` fd.
        let raw_vm = unsafe { sys::ioctl(kvm_fd.as_raw_fd(), KVM_CREATE_VM, 0) }.map_err(
            |err| match err {
                e if e == Errno::ENOSYS.raw()
                    || e == Errno::EPERM.raw()
                    || e == Errno::EACCES.raw()
                    || e == Errno::ENODEV.raw() =>
                {
                    PlatformError::Unsupported
                }
                other => errno_to_platform_error(other),
            },
        )?;
        // SAFETY: `KVM_CREATE_VM` succeeded and returned a fresh owned VM fd.
        let vm_fd = unsafe { OwnedFd::from_raw_fd(raw_vm as RawFd) };

        Ok(Self {
            inner: Arc::new(VmInner {
                vm_fd,
                kvm_fd,
                rams: Mutex::new(Vec::new()),
            }),
            page_size: host_page_size(),
        })
    }

    /// Allocate zeroed host memory and register it as guest RAM at `gpa` in the next free slot.
    pub fn add_ram(&mut self, gpa: u64, len: usize) -> Result<GuestRam, PlatformError> {
        let ps = self.page_size;
        let ps_u64 = ps as u64;
        if len == 0
            || !len.is_multiple_of(ps)
            || !gpa.is_multiple_of(ps_u64)
            || gpa.checked_add(len as u64).is_none()
        {
            return Err(PlatformError::InvalidArgument);
        }

        // SAFETY: `addr == 0` requests a fresh kernel-chosen anonymous private mapping
        // of non-zero page-aligned length `len`.
        let base = unsafe {
            sys::mmap(
                0,
                len,
                (PROT_READ | PROT_WRITE) as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
                -1,
                0,
            )
        }
        .map_err(errno_to_platform_error)?;

        // Wrap immediately so any subsequent error unmaps the VMA cleanly on drop.
        let mapping = Arc::new(RamMapping { base, len });

        let mut rams = self
            .inner
            .rams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = u32::try_from(rams.len()).map_err(|_| PlatformError::OutOfMemory)?;
        let region = KvmUserspaceMemoryRegion {
            slot,
            flags: 0,
            guest_phys_addr: gpa,
            memory_size: len as u64,
            userspace_addr: base as u64,
        };
        // SAFETY: `vm_fd` is a valid KVM VM fd, `region` matches
        // `struct kvm_userspace_memory_region`, and `mapping` stays live in `rams`
        // until after `vm_fd` is closed.
        unsafe {
            sys::ioctl(
                self.inner.vm_fd.as_raw_fd(),
                KVM_SET_USER_MEMORY_REGION,
                (&raw const region) as usize,
            )
        }
        .map_err(errno_to_platform_error)?;

        rams.push(Arc::clone(&mapping));
        Ok(GuestRam { mapping })
    }

    /// Create and initialize an arm64 vCPU with the host's preferred target and PSCI 0.2 enabled.
    pub fn create_vcpu(&self, index: u32) -> Result<Vcpu, PlatformError> {
        // SAFETY: `vm_fd` is a valid KVM VM fd and `KVM_CREATE_VCPU` takes an integer vCPU index.
        let raw_vcpu = unsafe {
            sys::ioctl(
                self.inner.vm_fd.as_raw_fd(),
                KVM_CREATE_VCPU,
                index as usize,
            )
        }
        .map_err(errno_to_platform_error)?;
        // SAFETY: `KVM_CREATE_VCPU` succeeded and returned a fresh owned vCPU fd.
        let vcpu_fd = unsafe { OwnedFd::from_raw_fd(raw_vcpu as RawFd) };

        // SAFETY: `KVM_GET_VCPU_MMAP_SIZE` takes no pointer argument on a valid `/dev/kvm` fd.
        let run_size =
            unsafe { sys::ioctl(self.inner.kvm_fd.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0) }
                .map_err(errno_to_platform_error)?;
        if run_size < KVM_RUN_MIN_MMAP_SIZE {
            return Err(PlatformError::Unsupported);
        }

        // SAFETY: `vcpu_fd` is a valid KVM vCPU fd and `run_size` came from `KVM_GET_VCPU_MMAP_SIZE`.
        let run_base = unsafe {
            sys::mmap(
                0,
                run_size,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                vcpu_fd.as_raw_fd(),
                0,
            )
        }
        .map_err(errno_to_platform_error)?;

        // Construct `Vcpu` before target init so any error path unmaps `kvm_run` on drop.
        let vcpu = Vcpu {
            run_base,
            run_size,
            fd: vcpu_fd,
            _vm: Arc::clone(&self.inner),
        };

        let mut init = KvmVcpuInit::default();
        // SAFETY: `vm_fd` is a valid KVM VM fd and `&raw mut init` points to a valid
        // `struct kvm_vcpu_init`.
        unsafe {
            sys::ioctl(
                self.inner.vm_fd.as_raw_fd(),
                KVM_ARM_PREFERRED_TARGET,
                (&raw mut init) as usize,
            )
        }
        .map_err(errno_to_platform_error)?;

        init.features[0] |= 1u32 << KVM_ARM_VCPU_PSCI_0_2;

        // SAFETY: `vcpu.fd` is a valid KVM vCPU fd and `&raw const init` points to a valid
        // `struct kvm_vcpu_init` populated by `KVM_ARM_PREFERRED_TARGET`.
        unsafe {
            sys::ioctl(
                vcpu.fd.as_raw_fd(),
                KVM_ARM_VCPU_INIT,
                (&raw const init) as usize,
            )
        }
        .map_err(errno_to_platform_error)?;

        Ok(vcpu)
    }
}

impl GuestRam {
    /// Copy `bytes` into guest RAM starting at `offset` (panics if out of bounds).
    ///
    /// `&mut self` keeps two host threads from racing on the bytes; a running vCPU still can.
    pub fn write(&mut self, offset: usize, bytes: &[u8]) {
        let end = offset
            .checked_add(bytes.len())
            .expect("GuestRam::write offset overflow");
        assert!(
            end <= self.mapping.len,
            "GuestRam::write out of bounds: {offset}..{end} exceeds {}",
            self.mapping.len
        );
        if bytes.is_empty() {
            return;
        }
        // SAFETY: `[offset, end)` is within the live anonymous mapping owned by
        // `self.mapping`, no Rust reference is formed over guest-shared memory, and
        // `bytes` cannot overlap the private mapping.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (self.mapping.base + offset) as *mut u8,
                bytes.len(),
            );
        }
    }

    /// Copy bytes from guest RAM starting at `offset` into `out` (panics if out of bounds).
    pub fn read(&self, offset: usize, out: &mut [u8]) {
        let end = offset
            .checked_add(out.len())
            .expect("GuestRam::read offset overflow");
        assert!(
            end <= self.mapping.len,
            "GuestRam::read out of bounds: {offset}..{end} exceeds {}",
            self.mapping.len
        );
        if out.is_empty() {
            return;
        }
        // SAFETY: `[offset, end)` is within the live anonymous mapping owned by
        // `self.mapping`, no Rust reference is formed over guest-shared memory, and
        // `out` cannot overlap the private mapping.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.mapping.base + offset) as *const u8,
                out.as_mut_ptr(),
                out.len(),
            );
        }
    }
}

impl CoreReg {
    #[inline]
    fn kvm_reg_id(self) -> Result<u64, PlatformError> {
        let byte_offset = match self {
            Self::X(n) if n <= 30 => u64::from(n) * 8,
            Self::X(_) => return Err(PlatformError::InvalidArgument),
            Self::Sp => KVM_REGS_OFF_SP,
            Self::Pc => KVM_REGS_OFF_PC,
            Self::Pstate => KVM_REGS_OFF_PSTATE,
        };
        Ok(KVM_REG_ARM64_CORE_U64 | (byte_offset / 4))
    }
}

impl Drop for Vcpu {
    fn drop(&mut self) {
        // SAFETY: `(self.run_base, self.run_size)` is this vCPU's `kvm_run` mmap;
        // `Drop::drop` runs before `fd` and `_vm` drop, and no reference into the
        // mapping ever leaves `Vcpu`.
        let _ = unsafe { sys::munmap(self.run_base, self.run_size) };
    }
}

impl Vcpu {
    /// Write a 64-bit AArch64 core register via `KVM_SET_ONE_REG`.
    pub fn set_core_reg(&self, reg: CoreReg, value: u64) -> Result<(), PlatformError> {
        let id = reg.kvm_reg_id()?;
        let req = KvmOneReg {
            id,
            addr: (&raw const value) as usize as u64,
        };
        // SAFETY: `self.fd` is an initialized KVM vCPU fd, `req` matches
        // `struct kvm_one_reg`, and `req.addr` points to live 8-byte `value`.
        unsafe {
            sys::ioctl(
                self.fd.as_raw_fd(),
                KVM_SET_ONE_REG,
                (&raw const req) as usize,
            )
        }
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    /// Read a 64-bit AArch64 core register via `KVM_GET_ONE_REG`.
    pub fn core_reg(&self, reg: CoreReg) -> Result<u64, PlatformError> {
        let id = reg.kvm_reg_id()?;
        let mut value: u64 = 0;
        let req = KvmOneReg {
            id,
            addr: (&raw mut value) as usize as u64,
        };
        // SAFETY: `self.fd` is an initialized KVM vCPU fd, `req` matches
        // `struct kvm_one_reg`, and `req.addr` points to writable 8-byte `value`.
        unsafe {
            sys::ioctl(
                self.fd.as_raw_fd(),
                KVM_GET_ONE_REG,
                (&raw const req) as usize,
            )
        }
        .map_err(errno_to_platform_error)?;
        Ok(value)
    }

    /// Execute guest code via `KVM_RUN` (retrying `EINTR`) and decode the exit reason.
    pub fn run(&mut self) -> Result<VcpuExit, PlatformError> {
        // SAFETY: `self.fd` is an initialized KVM vCPU fd; `sys::ioctl` retries on `EINTR`.
        unsafe { sys::ioctl(self.fd.as_raw_fd(), KVM_RUN, 0) }.map_err(errno_to_platform_error)?;

        // SAFETY: `self.run_base` is page-aligned and maps at least `KVM_RUN_MIN_MMAP_SIZE`
        // bytes of `struct kvm_run`. All accesses use volatile raw-pointer reads so no Rust
        // reference is formed over kernel-shared memory.
        unsafe {
            let exit_reason =
                core::ptr::read_volatile((self.run_base + KVM_RUN_OFF_EXIT_REASON) as *const u32);
            match exit_reason {
                KVM_EXIT_MMIO => {
                    let addr = core::ptr::read_volatile(
                        (self.run_base + KVM_RUN_OFF_MMIO_PHYS_ADDR) as *const u64,
                    );
                    let data = core::ptr::read_volatile(
                        (self.run_base + KVM_RUN_OFF_MMIO_DATA) as *const [u8; 8],
                    );
                    let raw_len = core::ptr::read_volatile(
                        (self.run_base + KVM_RUN_OFF_MMIO_LEN) as *const u32,
                    );
                    let is_write = core::ptr::read_volatile(
                        (self.run_base + KVM_RUN_OFF_MMIO_IS_WRITE) as *const u8,
                    );
                    Ok(VcpuExit::Mmio {
                        addr,
                        data,
                        len: u8::try_from(raw_len).unwrap_or(u8::MAX),
                        write: is_write != 0,
                    })
                }
                KVM_EXIT_SYSTEM_EVENT => {
                    let event_type = core::ptr::read_volatile(
                        (self.run_base + KVM_RUN_OFF_SYSTEM_EVENT_TYPE) as *const u32,
                    );
                    match event_type {
                        KVM_SYSTEM_EVENT_SHUTDOWN => Ok(VcpuExit::Shutdown),
                        KVM_SYSTEM_EVENT_RESET => Ok(VcpuExit::Reset),
                        _ => Ok(VcpuExit::Other(exit_reason)),
                    }
                }
                other => Ok(VcpuExit::Other(other)),
            }
        }
    }
}
