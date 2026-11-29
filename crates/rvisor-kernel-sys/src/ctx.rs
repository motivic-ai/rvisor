//! Non-generic syscall execution context ([`SyscallCtx`]) and object-safe
//! guest memory interface ([`GuestMm`]).
//!
//! [`GuestMm`] erases the `P: Platform` type parameter of [`MmManager<P>`] so
//! the build-time generated `SYSCALL_TABLE_*` arrays store plain non-generic
//! function pointers (`fn(&mut SyscallCtx<'_>, &SyscallArgs) -> SyscallOutcome`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{KernelSigAction, SigSet, SignalStack};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind};
use rvisor_kernel_core::kind::{AddressSpace, Task, ThreadGroup};
use rvisor_kernel_core::{Access, Platform};
use rvisor_kernel_mm::{FaultError, FaultResolution, MmError, MmManager};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::TaskTables;

/// Object-safe interface to guest virtual memory management (`rvisor-kernel-mm`).
///
/// Implemented automatically for [`MmManager<P>`] for every [`Platform`].
pub trait GuestMm: Send + Sync {
    /// Target guest ISA (`ArchKind::Arm64` or `ArchKind::X86_64`).
    fn arch(&self) -> ArchKind;

    /// Fixed Rule H2 guest address-space layout.
    fn layout(&self) -> AddressSpaceLayout;

    /// Linux `brk(2)` with Linux failure semantics (returns unchanged break on failure).
    fn brk(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        new_brk: u64,
    ) -> Result<u64, MmError>;

    /// Query the current program break without modifying it.
    fn current_brk(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError>;

    /// Linux anonymous `mmap(2)` accepting raw `PROT_*` and `MAP_*` bits.
    fn mmap_anonymous_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
    ) -> Result<u64, MmError>;

    /// Linux `munmap(2)` enforcing Rule H2 and alignment.
    fn munmap(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
    ) -> Result<(), MmError>;

    /// Linux `mprotect(2)` accepting raw `PROT_*` bits and protecting immutable regions.
    fn mprotect_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
    ) -> Result<(), MmError>;

    /// Copy bytes from guest virtual memory into `dst`.
    fn copy_in(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        dst: &mut [u8],
    ) -> Result<(), MmError>;

    /// Copy bytes from `src` into guest virtual memory (breaking CoW and marking R2 dirty pages).
    fn copy_out(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        src: &[u8],
    ) -> Result<(), MmError>;

    /// Zero `len` bytes of guest virtual memory (breaking CoW and marking R2 dirty pages).
    fn zero_user(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        len: usize,
    ) -> Result<(), MmError>;

    /// Resolve a guest page fault on `as_handle` (demand-zero allocation or CoW break).
    fn handle_fault(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        access: Access,
    ) -> Result<FaultResolution, FaultError>;
}

impl<P: Platform> GuestMm for MmManager<P> {
    #[inline]
    fn arch(&self) -> ArchKind {
        MmManager::platform(self).caps().arch
    }

    #[inline]
    fn layout(&self) -> AddressSpaceLayout {
        MmManager::layout(self)
    }

    #[inline]
    fn brk(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        new_brk: u64,
    ) -> Result<u64, MmError> {
        MmManager::brk(self, thread, as_handle, new_brk)
    }

    #[inline]
    fn current_brk(&self, as_handle: Handle<AddressSpace>) -> Result<u64, MmError> {
        MmManager::current_brk(self, as_handle)
    }

    #[inline]
    fn mmap_anonymous_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
        flags: u32,
    ) -> Result<u64, MmError> {
        MmManager::mmap_anonymous_abi(self, thread, as_handle, addr, len, prot_bits, flags)
    }

    #[inline]
    fn munmap(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
    ) -> Result<(), MmError> {
        MmManager::munmap(self, thread, as_handle, addr, len)
    }

    #[inline]
    fn mprotect_abi(
        &self,
        thread: &RegisteredThread,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        len: u64,
        prot_bits: u32,
    ) -> Result<(), MmError> {
        MmManager::mprotect_abi(self, thread, as_handle, addr, len, prot_bits)
    }

    #[inline]
    fn copy_in(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        dst: &mut [u8],
    ) -> Result<(), MmError> {
        MmManager::copy_in(self, as_handle, guest_addr, dst)
    }

    #[inline]
    fn copy_out(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        src: &[u8],
    ) -> Result<(), MmError> {
        MmManager::copy_out(self, as_handle, guest_addr, src)
    }

    #[inline]
    fn zero_user(
        &self,
        as_handle: Handle<AddressSpace>,
        guest_addr: u64,
        len: usize,
    ) -> Result<(), MmError> {
        MmManager::zero_user(self, as_handle, guest_addr, len)
    }

    #[inline]
    fn handle_fault(
        &self,
        as_handle: Handle<AddressSpace>,
        addr: u64,
        access: Access,
    ) -> Result<FaultResolution, FaultError> {
        MmManager::handle_fault(self, as_handle, addr, access)
    }
}

/// Non-generic execution context passed to every syscall handler in `src/sys/`.
pub struct SyscallCtx<'a> {
    /// Object-safe guest memory manager (`MmManager<P>`).
    pub mm: &'a dyn GuestMm,
    /// Columnar task, thread-group, signal, and wait tables.
    pub tasks: &'a TaskTables,
    /// Owning private-row token for the currently executing task.
    pub owner: &'a mut PrivateOwner<Task>,
    /// Thread group handle of the executing task.
    pub thread_group: Handle<ThreadGroup>,
    /// Active guest address space of the executing task.
    pub address_space: Handle<AddressSpace>,
    /// Quiescence registration for the current host task thread.
    pub thread: &'a mut RegisteredThread,
    /// Per-thread table-backed deferred work list (drained at syscall exit with zero locks held).
    pub deferred: &'a mut DeferredList,
    /// Guest syscall number currently being dispatched.
    pub syscall_nr: u64,
    /// Original first argument register (`orig_x0`) saved at syscall entry for restart.
    pub orig_arg0: u64,
    /// Set by `handle_rt_sigreturn` only when FP/SIMD state was actually restored into `TaskFpState`.
    pub fp_restored: bool,
}

impl SyscallCtx<'_> {
    /// Copy bytes from guest virtual memory into `dst`, mapping `MmError` to [`Errno`].
    #[inline]
    pub fn copy_in(&self, guest_addr: u64, dst: &mut [u8]) -> Result<(), Errno> {
        self.mm
            .copy_in(self.address_space, guest_addr, dst)
            .map_err(MmError::to_errno)
    }

    /// Copy bytes from `src` into guest virtual memory (marking R2 dirty pages),
    /// mapping `MmError` to [`Errno`].
    #[inline]
    pub fn copy_out(&self, guest_addr: u64, src: &[u8]) -> Result<(), Errno> {
        self.mm
            .copy_out(self.address_space, guest_addr, src)
            .map_err(MmError::to_errno)
    }

    /// Read a little-endian 16-byte Linux `struct timespec` from guest memory.
    pub fn read_timespec(&self, guest_addr: u64) -> Result<Timespec, Errno> {
        let mut buf = [0u8; 16];
        self.copy_in(guest_addr, &mut buf)?;
        Ok(Timespec {
            tv_sec: i64::from_le_bytes(buf[0..8].try_into().unwrap()),
            tv_nsec: i64::from_le_bytes(buf[8..16].try_into().unwrap()),
        })
    }

    /// Write a little-endian 16-byte Linux `struct timespec` to guest memory.
    pub fn write_timespec(&self, guest_addr: u64, ts: Timespec) -> Result<(), Errno> {
        let mut buf = [0u8; 16];
        buf[0..8].copy_from_slice(&ts.tv_sec.to_le_bytes());
        buf[8..16].copy_from_slice(&ts.tv_nsec.to_le_bytes());
        self.copy_out(guest_addr, &buf)
    }

    /// Read a little-endian 32-byte Linux `struct kernel_sigaction` from guest memory.
    pub fn read_sigaction(&self, guest_addr: u64) -> Result<KernelSigAction, Errno> {
        let mut buf = [0u8; 32];
        self.copy_in(guest_addr, &mut buf)?;
        Ok(KernelSigAction {
            handler: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            flags: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            restorer: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
            mask: SigSet(u64::from_le_bytes(buf[24..32].try_into().unwrap())),
        })
    }

    /// Write a little-endian 32-byte Linux `struct kernel_sigaction` to guest memory.
    pub fn write_sigaction(&self, guest_addr: u64, act: KernelSigAction) -> Result<(), Errno> {
        let mut buf = [0u8; 32];
        buf[0..8].copy_from_slice(&act.handler.to_le_bytes());
        buf[8..16].copy_from_slice(&act.flags.to_le_bytes());
        buf[16..24].copy_from_slice(&act.restorer.to_le_bytes());
        buf[24..32].copy_from_slice(&act.mask.0.to_le_bytes());
        self.copy_out(guest_addr, &buf)
    }

    /// Read a little-endian 8-byte Linux kernel `sigset_t` from guest memory.
    pub fn read_sigset(&self, guest_addr: u64) -> Result<SigSet, Errno> {
        let mut buf = [0u8; 8];
        self.copy_in(guest_addr, &mut buf)?;
        Ok(SigSet(u64::from_le_bytes(buf)))
    }

    /// Write a little-endian 8-byte Linux kernel `sigset_t` to guest memory.
    pub fn write_sigset(&self, guest_addr: u64, set: SigSet) -> Result<(), Errno> {
        self.copy_out(guest_addr, &set.0.to_le_bytes())
    }

    /// Read a little-endian 24-byte Linux `stack_t` (`SignalStack`) from guest memory.
    pub fn read_sigaltstack(&self, guest_addr: u64) -> Result<SignalStack, Errno> {
        let mut buf = [0u8; 24];
        self.copy_in(guest_addr, &mut buf)?;
        Ok(SignalStack {
            sp: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            flags: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            _pad: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            size: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
        })
    }

    /// Write a little-endian 24-byte Linux `stack_t` (`SignalStack`) to guest memory.
    pub fn write_sigaltstack(&self, guest_addr: u64, ss: SignalStack) -> Result<(), Errno> {
        let mut buf = [0u8; 24];
        buf[0..8].copy_from_slice(&ss.sp.to_le_bytes());
        buf[8..12].copy_from_slice(&ss.flags.to_le_bytes());
        buf[12..16].copy_from_slice(&0u32.to_le_bytes());
        buf[16..24].copy_from_slice(&ss.size.to_le_bytes());
        self.copy_out(guest_addr, &buf)
    }
}
